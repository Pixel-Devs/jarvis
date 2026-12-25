import asyncio
import logging
from collections.abc import Awaitable, Callable

import grpc

from jarvis_ml.audio_store import AudioStore
from jarvis_ml.proto import audio_pb2, audio_pb2_grpc

CHUNK_BYTES = 16 * 1024


class AudioPipelineServicer(audio_pb2_grpc.AudioPipelineServicer):
    """gRPC server for raw PCM STT streaming and synthesized TTS playback."""

    def __init__(
        self,
        stt,
        audio_store: AudioStore,
        publish_text: Callable[[str, str, str, float], Awaitable[None]],
        logger: logging.Logger,
        is_cancelled: Callable[[str], bool] | None = None,
    ) -> None:
        self._stt = stt
        self._audio_store = audio_store
        self._publish_text = publish_text
        self._logger = logger
        self._is_cancelled = is_cancelled

    async def TranscribeStream(self, request_iterator, context):
        trace_id = ""
        sample_rate = 16000
        pcm_buffer = bytearray()

        async for chunk in request_iterator:
            if chunk.trace_id and not trace_id:
                trace_id = chunk.trace_id.strip()
            if chunk.sample_rate > 0:
                sample_rate = chunk.sample_rate
            if chunk.pcm_data:
                pcm_buffer.extend(chunk.pcm_data)

        if not trace_id:
            await context.abort(grpc.StatusCode.INVALID_ARGUMENT, "trace_id is required")

        if self._is_cancelled and self._is_cancelled(trace_id):
            self._logger.info("skipped stt for cancelled trace", extra={"trace_id": trace_id})
            return audio_pb2.TranscriptResponse(
                trace_id=trace_id,
                text="",
                language="",
                duration_ms=0.0,
            )

        text, language, duration_ms = await asyncio.to_thread(
            self._stt.transcribe, bytes(pcm_buffer), sample_rate
        )
        self._logger.info(
            "stt transcription completed",
            extra={
                "trace_id": trace_id,
                "language": language,
                "duration_ms": round(duration_ms, 2),
                "chars": len(text),
            },
        )

        if self._is_cancelled and self._is_cancelled(trace_id):
            self._logger.info(
                "dropped stt transcript for cancelled trace",
                extra={"trace_id": trace_id},
            )
            return audio_pb2.TranscriptResponse(
                trace_id=trace_id,
                text="",
                language=language,
                duration_ms=float(duration_ms),
            )

        if text:
            await self._publish_text(trace_id, text, language, duration_ms)

        return audio_pb2.TranscriptResponse(
            trace_id=trace_id,
            text=text,
            language=language,
            duration_ms=float(duration_ms),
        )

    async def StreamAudio(self, request, context):
        clip = self._audio_store.get(request.audio_id)
        if clip is None:
            await context.abort(
                grpc.StatusCode.NOT_FOUND,
                f"audio clip {request.audio_id!r} not found",
            )
            return

        if self._is_cancelled and self._is_cancelled(clip.trace_id):
            await context.abort(
                grpc.StatusCode.CANCELLED,
                f"audio trace {clip.trace_id!r} was cancelled",
            )
            return

        total = len(clip.pcm_data)
        if total == 0:
            yield audio_pb2.AudioChunk(
                trace_id=request.trace_id or clip.trace_id,
                pcm_data=b"",
                sample_rate=clip.sample_rate,
                is_final=True,
            )
            return

        for offset in range(0, total, CHUNK_BYTES):
            if self._is_cancelled and self._is_cancelled(clip.trace_id):
                await context.abort(
                    grpc.StatusCode.CANCELLED,
                    f"audio trace {clip.trace_id!r} was cancelled",
                )
                return
            end = min(offset + CHUNK_BYTES, total)
            yield audio_pb2.AudioChunk(
                trace_id=request.trace_id or clip.trace_id,
                pcm_data=clip.pcm_data[offset:end],
                sample_rate=clip.sample_rate,
                is_final=(end >= total),
            )
