import asyncio
import json
import logging
import signal
import sys
import time
from collections import OrderedDict
from collections.abc import Awaitable, Callable

import grpc
import nats

from jarvis_ml.audio_store import AudioClip, AudioStore
from jarvis_ml.config import Config
from jarvis_ml.events import (
    SUBJECT_AGENT_CANCEL,
    SUBJECT_AGENT_RESPONSE,
    SUBJECT_AUDIO_PLAY,
    SUBJECT_INPUT_TEXT,
    SUBJECT_SYS_STATE_ML,
    AgentResponseChunk,
    make_audio_play_envelope,
    make_input_text_envelope,
    make_sys_state_envelope,
    parse_agent_response,
    parse_cancel_event,
)
from jarvis_ml.grpc_server import AudioPipelineServicer
from jarvis_ml.proto import audio_pb2_grpc
from jarvis_ml.stt import WhisperSTT
from jarvis_ml.tts import PiperTTS

HEARTBEAT_INTERVAL_SEC = 10.0


class JsonFormatter(logging.Formatter):
    def format(self, record: logging.LogRecord) -> str:
        payload = {
            "level": record.levelname,
            "msg": record.getMessage(),
            "logger": record.name,
        }
        for key in (
            "trace_id",
            "target_trace_id",
            "reason",
            "language",
            "duration_ms",
            "chars",
            "audio_id",
            "sample_rate",
        ):
            val = getattr(record, key, None)
            if val is not None:
                payload[key] = val
        if record.exc_info:
            payload["error"] = self.formatException(record.exc_info)
        return json.dumps(payload, ensure_ascii=False)


def setup_logger() -> logging.Logger:
    logger = logging.getLogger("jarvis-ml")
    logger.setLevel(logging.INFO)
    handler = logging.StreamHandler(sys.stdout)
    handler.setFormatter(JsonFormatter())
    logger.handlers = [handler]
    return logger


class TTSDispatcher:
    """Synthesizes and publishes TTS chunks sequentially per trace_id to preserve seq order."""

    def __init__(
        self,
        tts,
        audio_store: AudioStore,
        publish_audio: Callable[[bytes], Awaitable[None]],
        logger: logging.Logger,
        idle_timeout_sec: float = 60.0,
        max_cancelled: int = 64,
        cancelled_ttl_sec: float = 300.0,
    ) -> None:
        self._tts = tts
        self._audio_store = audio_store
        self._publish_audio = publish_audio
        self._logger = logger
        self._idle_timeout_sec = idle_timeout_sec
        self._max_cancelled = max(1, max_cancelled)
        self._cancelled_ttl_sec = cancelled_ttl_sec
        self._queues: dict[str, asyncio.Queue[AgentResponseChunk | None]] = {}
        self._workers: dict[str, asyncio.Task[None]] = {}
        self._cancelled_traces: OrderedDict[str, float] = OrderedDict()

    def is_cancelled(self, trace_id: str) -> bool:
        ts = self._cancelled_traces.get(trace_id)
        if ts is None:
            return False
        if (time.monotonic() - ts) > self._cancelled_ttl_sec:
            self._cancelled_traces.pop(trace_id, None)
            return False
        self._cancelled_traces.move_to_end(trace_id)
        return True

    def cancel_trace(self, trace_id: str) -> bool:
        trace_id = trace_id.strip()
        if not trace_id:
            return False
        self._cancelled_traces[trace_id] = time.monotonic()
        self._cancelled_traces.move_to_end(trace_id)
        while len(self._cancelled_traces) > self._max_cancelled:
            self._cancelled_traces.popitem(last=False)

        evicted = self._audio_store.delete_by_trace(trace_id)

        drained = False
        queue = self._queues.get(trace_id)
        if queue is not None:
            while not queue.empty():
                try:
                    queue.get_nowait()
                    queue.task_done()
                    drained = True
                except asyncio.QueueEmpty:
                    break
            # Wake up a worker blocked on queue.get() so it exits immediately
            # instead of waiting for idle_timeout_sec (60s).
            queue.put_nowait(None)

        worker = self._workers.get(trace_id)
        return drained or evicted > 0 or (worker is not None and not worker.done())

    async def enqueue(self, chunk: AgentResponseChunk) -> None:
        if self.is_cancelled(chunk.trace_id):
            return
        queue = self._queues.get(chunk.trace_id)
        if queue is None:
            queue = asyncio.Queue()
            self._queues[chunk.trace_id] = queue
            self._workers[chunk.trace_id] = asyncio.create_task(
                self._run_trace_worker(chunk.trace_id, queue)
            )
        await queue.put(chunk)

    async def _run_trace_worker(
        self, trace_id: str, queue: asyncio.Queue[AgentResponseChunk | None]
    ) -> None:
        try:
            while True:
                if self.is_cancelled(trace_id):
                    break
                try:
                    chunk = await asyncio.wait_for(queue.get(), timeout=self._idle_timeout_sec)
                except TimeoutError:
                    break

                try:
                    if chunk is None:
                        break
                    if not self.is_cancelled(trace_id) and chunk.text:
                        await self._process_chunk(chunk)
                finally:
                    queue.task_done()

                if chunk.is_final or self.is_cancelled(trace_id):
                    break
        finally:
            self._queues.pop(trace_id, None)
            self._workers.pop(trace_id, None)

    async def _process_chunk(self, chunk: AgentResponseChunk) -> None:
        if self.is_cancelled(chunk.trace_id):
            return
        try:
            pcm_bytes, sample_rate, channels, duration_ms = await asyncio.to_thread(
                self._tts.synthesize, chunk.text
            )
        except Exception:
            self._logger.exception("tts synthesis failed", extra={"trace_id": chunk.trace_id})
            return

        if self.is_cancelled(chunk.trace_id):
            return

        audio_id = f"{chunk.trace_id}:{chunk.seq}"
        self._audio_store.put(
            audio_id,
            AudioClip(
                trace_id=chunk.trace_id,
                pcm_data=pcm_bytes,
                sample_rate=sample_rate,
                channels=channels,
                duration_ms=duration_ms,
            ),
        )

        meta_env = make_audio_play_envelope(
            trace_id=chunk.trace_id,
            audio_id=audio_id,
            sample_rate=sample_rate,
            channels=channels,
            duration_ms=duration_ms,
            text=chunk.text,
            seq=chunk.seq,
            is_final=chunk.is_final,
        )
        await self._publish_audio(meta_env)
        self._logger.info(
            "published tts audio metadata",
            extra={
                "trace_id": chunk.trace_id,
                "audio_id": audio_id,
                "sample_rate": sample_rate,
                "duration_ms": round(duration_ms, 2),
            },
        )

    async def wait_idle(self) -> None:
        while self._workers:
            tasks = list(self._workers.values())
            await asyncio.gather(*tasks, return_exceptions=True)

    async def close(self) -> None:
        tasks = list(self._workers.values())
        for task in tasks:
            task.cancel()
        if tasks:
            await asyncio.gather(*tasks, return_exceptions=True)
        self._queues.clear()
        self._workers.clear()


async def run() -> None:
    started_at = time.monotonic()
    logger = setup_logger()
    cfg = Config.from_env()

    nats_kwargs: dict[str, str] = {"name": "jarvis-ml-python"}
    if cfg.nats_auth_token:
        nats_kwargs["token"] = cfg.nats_auth_token
    nc = await nats.connect(cfg.nats_url, **nats_kwargs)
    audio_store = AudioStore(max_items=cfg.audio_cache_max_items)
    stt = WhisperSTT(cfg.stt_model, cfg.stt_compute_type, cfg.model_cache_dir, cfg.stt_language)
    tts = PiperTTS(cfg.piper_voice, cfg.model_cache_dir)

    async def publish_text(trace_id: str, text: str, language: str, duration_ms: float) -> None:
        env = make_input_text_envelope(trace_id, text, language, duration_ms)
        await nc.publish(SUBJECT_INPUT_TEXT, env)
        await nc.flush()

    async def publish_audio(meta_env: bytes) -> None:
        await nc.publish(SUBJECT_AUDIO_PLAY, meta_env)
        await nc.flush()

    dispatcher = TTSDispatcher(tts, audio_store, publish_audio, logger)

    async def on_agent_response(msg) -> None:
        chunk = parse_agent_response(msg.data)
        if chunk is None:
            return
        await dispatcher.enqueue(chunk)

    async def on_agent_cancel(msg) -> None:
        evt = parse_cancel_event(msg.data)
        if evt is None:
            logger.warning("ignored invalid agent.cancel envelope")
            return
        dispatcher.cancel_trace(evt.target_trace_id)
        logger.info(
            "cancelled tts trace",
            extra={
                "trace_id": evt.trace_id,
                "target_trace_id": evt.target_trace_id,
                "reason": evt.reason,
            },
        )

    sub = await nc.subscribe(SUBJECT_AGENT_RESPONSE, cb=on_agent_response)
    cancel_sub = await nc.subscribe(SUBJECT_AGENT_CANCEL, cb=on_agent_cancel)

    server = grpc.aio.server()
    servicer = AudioPipelineServicer(
        stt,
        audio_store,
        publish_text,
        logger,
        is_cancelled=dispatcher.is_cancelled,
    )
    audio_pb2_grpc.add_AudioPipelineServicer_to_server(servicer, server)
    server.add_insecure_port(cfg.grpc_bind)
    await server.start()

    state_meta = {
        "stt_model": cfg.stt_model,
        "tts_engine": cfg.tts_engine,
        "piper_voice": cfg.piper_voice,
        "grpc_bind": cfg.grpc_bind,
    }
    startup_env = make_sys_state_envelope("ml-python", "ready", 0, state_meta)
    await nc.publish(SUBJECT_SYS_STATE_ML, startup_env)
    await nc.flush()

    logger.info(
        f"ml-python worker started on {cfg.grpc_bind} (stt={cfg.stt_model}, tts={cfg.tts_engine})"
    )

    stop_event = asyncio.Event()
    loop = asyncio.get_running_loop()
    for sig in (signal.SIGINT, signal.SIGTERM):
        loop.add_signal_handler(sig, stop_event.set)

    async def heartbeat_loop() -> None:
        while not stop_event.is_set():
            try:
                await asyncio.wait_for(stop_event.wait(), timeout=HEARTBEAT_INTERVAL_SEC)
                break
            except TimeoutError:
                uptime_sec = int(time.monotonic() - started_at)
                hb_env = make_sys_state_envelope("ml-python", "ready", uptime_sec, state_meta)
                await nc.publish(SUBJECT_SYS_STATE_ML, hb_env)

    hb_task = asyncio.create_task(heartbeat_loop())

    await stop_event.wait()
    logger.info("shutting down ml-python worker")
    await sub.unsubscribe()
    await cancel_sub.unsubscribe()
    hb_task.cancel()
    await asyncio.gather(hb_task, return_exceptions=True)
    await dispatcher.close()
    await server.stop(grace=5)
    await nc.drain()


def main() -> None:
    asyncio.run(run())


if __name__ == "__main__":
    main()
