import asyncio
import json
import logging
import time

from jarvis_ml.audio_store import AudioClip, AudioStore
from jarvis_ml.events import (
    AgentResponseChunk,
    CancelEvent,
    make_audio_play_envelope,
    make_input_text_envelope,
    make_sys_state_envelope,
    parse_agent_response,
    parse_cancel_event,
)
from jarvis_ml.grpc_server import AudioPipelineServicer
from jarvis_ml.main import TTSDispatcher
from jarvis_ml.proto import audio_pb2


class _StubSTT:
    def transcribe(self, pcm_bytes: bytes, sample_rate: int = 16000) -> tuple[str, str, float]:
        assert len(pcm_bytes) > 0
        assert sample_rate == 16000
        return "hello jarvis", "en", 250.0


class _DummyContext:
    async def abort(self, code, details):
        raise RuntimeError(f"aborted: {code}: {details}")


def test_events_round_trip_and_no_raw_pcm_in_nats():
    raw_in = make_input_text_envelope("trace-1", "hello", "en", 120.5)
    parsed_in = json.loads(raw_in.decode("utf-8"))
    assert parsed_in["trace_id"] == "trace-1"
    assert parsed_in["source"] == "ml-python/stt"
    assert parsed_in["payload"]["text"] == "hello"

    raw_play = make_audio_play_envelope(
        "trace-1", "trace-1:0", 22050, 1, 500.0, "Hello!", seq=0, is_final=False
    )
    parsed_play = json.loads(raw_play.decode("utf-8"))
    assert "pcm_data" not in parsed_play["payload"]
    assert parsed_play["payload"]["audio_id"] == "trace-1:0"
    assert parsed_play["payload"]["seq"] == 0
    assert parsed_play["payload"]["is_final"] is False
    assert parsed_play["payload"]["sample_rate"] == 22050

    agent_msg = json.dumps(
        {
            "trace_id": "trace-1",
            "timestamp": "2026-12-06T21:00:00Z",
            "source": "core-go/agent",
            "priority": "normal",
            "payload": {"text": "Hello!", "model": "jarvis-fast"},
        }
    ).encode("utf-8")
    assert parse_agent_response(agent_msg) == AgentResponseChunk("trace-1", "Hello!", 0, True)

    chunk_msg = json.dumps(
        {
            "trace_id": "trace-1",
            "timestamp": "2026-12-06T21:00:00Z",
            "source": "core-go/agent",
            "priority": "normal",
            "payload": {"text": "First sentence.", "seq": 0, "is_final": False},
        }
    ).encode("utf-8")
    assert parse_agent_response(chunk_msg) == AgentResponseChunk(
        "trace-1", "First sentence.", 0, False
    )

    empty_final_msg = json.dumps(
        {
            "trace_id": "trace-1",
            "timestamp": "2026-12-06T21:00:00Z",
            "source": "core-go/agent",
            "priority": "normal",
            "payload": {"text": "", "seq": 2, "is_final": True},
        }
    ).encode("utf-8")
    assert parse_agent_response(empty_final_msg) == AgentResponseChunk("trace-1", "", 2, True)

    state_raw = make_sys_state_envelope("ml-python", "ready", 15, {"tts_engine": "piper"})
    state_parsed = json.loads(state_raw.decode("utf-8"))
    assert state_parsed["payload"]["service"] == "ml-python"
    assert state_parsed["payload"]["status"] == "ready"
    assert state_parsed["payload"]["uptime_sec"] == 15

    err_msg = json.dumps(
        {
            "trace_id": "trace-1",
            "timestamp": "2026-12-06T21:00:00Z",
            "source": "core-go/agent",
            "priority": "normal",
            "payload": {"text": "", "error": "boom"},
        }
    ).encode("utf-8")
    assert parse_agent_response(err_msg) is None


def test_audio_store_lru_eviction():
    store = AudioStore(max_items=2)
    store.put("a", AudioClip("t1", b"1", 22050, 1, 10.0))
    store.put("b", AudioClip("t2", b"2", 22050, 1, 10.0))
    assert store.get("a") is not None  # 'a' is now MRU
    store.put("c", AudioClip("t3", b"3", 22050, 1, 10.0))
    assert store.get("b") is None
    assert store.get("a") is not None
    assert store.get("c") is not None


def test_grpc_transcribe_and_stream_audio():
    async def _run():
        store = AudioStore(max_items=4)
        published: list[tuple[str, str, str, float]] = []

        async def publish_text(trace_id: str, text: str, language: str, duration_ms: float) -> None:
            published.append((trace_id, text, language, duration_ms))

        servicer = AudioPipelineServicer(
            _StubSTT(),
            store,
            publish_text,
            logging.getLogger("test"),
        )

        async def chunk_iter():
            yield audio_pb2.AudioChunk(
                trace_id="trace-grpc-1",
                pcm_data=b"\x01\x00" * 1600,
                sample_rate=16000,
                is_final=True,
            )

        resp = await servicer.TranscribeStream(chunk_iter(), _DummyContext())
        assert resp.trace_id == "trace-grpc-1"
        assert resp.text == "hello jarvis"
        assert published == [("trace-grpc-1", "hello jarvis", "en", 250.0)]

        store.put(
            "trace-grpc-1",
            AudioClip("trace-grpc-1", b"abcd" * 5000, 22050, 1, 450.0),
        )
        chunks = []
        async for chunk in servicer.StreamAudio(
            audio_pb2.AudioRequest(trace_id="trace-grpc-1", audio_id="trace-grpc-1"),
            _DummyContext(),
        ):
            chunks.append(chunk)

        assert len(chunks) == 2
        assert chunks[-1].is_final is True
        assert b"".join(c.pcm_data for c in chunks) == b"abcd" * 5000

    asyncio.run(_run())


class _OrderedStubTTS:
    def synthesize(self, text: str) -> tuple[bytes, int, int, float]:
        # Make seq=0 slower than seq=1 to verify per-trace sequential ordering.
        if "First" in text:
            time.sleep(0.03)
        return f"pcm:{text}".encode(), 22050, 1, 120.0


def test_tts_dispatcher_preserves_seq_order_and_no_pcm_in_nats():
    async def _run():
        store = AudioStore(max_items=32)
        published: list[dict] = []

        async def publish_audio(raw: bytes) -> None:
            published.append(json.loads(raw.decode("utf-8")))

        dispatcher = TTSDispatcher(
            _OrderedStubTTS(),
            store,
            publish_audio,
            logging.getLogger("test-tts-dispatcher"),
        )

        await dispatcher.enqueue(AgentResponseChunk("trace-seq-1", "First.", seq=0, is_final=False))
        await dispatcher.enqueue(
            AgentResponseChunk("trace-seq-1", "Second.", seq=1, is_final=False)
        )
        await dispatcher.enqueue(AgentResponseChunk("trace-seq-1", "", seq=2, is_final=True))
        await dispatcher.wait_idle()

        assert len(published) == 2
        assert [p["payload"]["seq"] for p in published] == [0, 1]
        assert [p["payload"]["audio_id"] for p in published] == ["trace-seq-1:0", "trace-seq-1:1"]
        assert [p["payload"]["is_final"] for p in published] == [False, False]
        assert all("pcm_data" not in p["payload"] for p in published)

        assert store.get("trace-seq-1:0") is not None
        assert store.get("trace-seq-1:1") is not None
        assert store.get("trace-seq-1:2") is None

    asyncio.run(_run())


def test_parse_cancel_event():
    for reason in ("barge_in", "user_stop", "new_input"):
        raw = json.dumps(
            {
                "trace_id": "evt-1",
                "timestamp": "2026-12-24T19:00:00Z",
                "source": "edge-rust/tui",
                "priority": "high",
                "payload": {"target_trace_id": "trace-abc", "reason": reason},
            }
        ).encode("utf-8")
        assert parse_cancel_event(raw) == CancelEvent("evt-1", "trace-abc", reason)

    for bad_payload in (
        {},
        {"target_trace_id": "", "reason": "barge_in"},
        {"target_trace_id": "trace-abc", "reason": "unknown"},
        {"target_trace_id": "trace-abc", "reason": " barge_in "},
    ):
        raw = json.dumps(
            {
                "trace_id": "evt",
                "timestamp": "2026-12-24T19:00:00Z",
                "source": "edge-rust/tui",
                "priority": "high",
                "payload": bad_payload,
            }
        ).encode("utf-8")
        assert parse_cancel_event(raw) is None

    # Reject envelopes missing required top-level fields or with unknown top-level keys.
    missing_fields = json.dumps(
        {"trace_id": "evt", "payload": {"target_trace_id": "trace-abc", "reason": "barge_in"}}
    ).encode("utf-8")
    assert parse_cancel_event(missing_fields) is None

    extra_field = json.dumps(
        {
            "trace_id": "evt",
            "timestamp": "2026-12-24T19:00:00Z",
            "source": "edge-rust/tui",
            "priority": "high",
            "payload": {"target_trace_id": "trace-abc", "reason": "barge_in"},
            "unexpected": True,
        }
    ).encode("utf-8")
    assert parse_cancel_event(extra_field) is None

    assert parse_cancel_event(b"not-json") is None


class _RecordingStubTTS:
    def __init__(self) -> None:
        self.calls: list[str] = []

    def synthesize(self, text: str) -> tuple[bytes, int, int, float]:
        self.calls.append(text)
        if "First" in text:
            time.sleep(0.04)
        return f"pcm:{text}".encode(), 22050, 1, 100.0


def test_tts_dispatcher_drops_cancelled_trace_and_preserves_other_traces():
    async def _run():
        store = AudioStore(max_items=32)
        published: list[dict] = []
        tts = _RecordingStubTTS()

        async def publish_audio(raw: bytes) -> None:
            published.append(json.loads(raw.decode("utf-8")))

        dispatcher = TTSDispatcher(
            tts,
            store,
            publish_audio,
            logging.getLogger("test-tts-cancel"),
            max_cancelled=2,
        )

        await dispatcher.enqueue(AgentResponseChunk("trace-a", "First.", seq=0, is_final=False))
        await dispatcher.enqueue(AgentResponseChunk("trace-a", "Second.", seq=1, is_final=False))
        await dispatcher.enqueue(AgentResponseChunk("trace-a", "Third.", seq=2, is_final=True))
        await dispatcher.enqueue(AgentResponseChunk("trace-b", "Keep me.", seq=0, is_final=True))

        # Let trace-a seq=0 enter synthesize, then cancel trace-a.
        await asyncio.sleep(0.01)
        dispatcher.cancel_trace("trace-a")
        await dispatcher.enqueue(AgentResponseChunk("trace-a", "Late.", seq=3, is_final=True))
        await dispatcher.wait_idle()

        assert [p["trace_id"] for p in published] == ["trace-b"]
        assert "Second." not in tts.calls
        assert "Third." not in tts.calls
        assert "Late." not in tts.calls
        assert store.get("trace-a:0") is None
        assert store.get("trace-b:0") is not None

        # Verify bounded LRU eviction on cancelled_traces (max_cancelled=2).
        dispatcher.cancel_trace("trace-c")
        dispatcher.cancel_trace("trace-d")
        assert dispatcher.is_cancelled("trace-a") is False
        assert dispatcher.is_cancelled("trace-c") is True
        assert dispatcher.is_cancelled("trace-d") is True

    asyncio.run(_run())


def test_tts_dispatcher_cancel_wakes_idle_worker_immediately():
    async def _run():
        store = AudioStore(max_items=8)
        published: list[dict] = []

        async def publish_audio(raw: bytes) -> None:
            published.append(json.loads(raw.decode("utf-8")))

        dispatcher = TTSDispatcher(
            _RecordingStubTTS(),
            store,
            publish_audio,
            logging.getLogger("test-tts-wake"),
            idle_timeout_sec=60.0,
        )

        # Enqueue a non-final chunk so the worker finishes seq=0 and waits for seq=1.
        await dispatcher.enqueue(AgentResponseChunk("trace-wait", "Hello.", seq=0, is_final=False))
        await asyncio.sleep(0.05)

        start = time.monotonic()
        assert dispatcher.cancel_trace("trace-wait") is True
        await asyncio.wait_for(dispatcher.wait_idle(), timeout=1.0)
        elapsed = time.monotonic() - start

        assert elapsed < 0.5
        assert len(published) == 1
        # Evicted from AudioStore when trace-wait was cancelled.
        assert store.get("trace-wait:0") is None

        # Duplicate cancel and pre-chunk cancel are safe and drop late chunks.
        dispatcher.cancel_trace("trace-wait")
        dispatcher.cancel_trace("trace-pre")
        await dispatcher.enqueue(AgentResponseChunk("trace-pre", "Never.", seq=0, is_final=True))
        await dispatcher.wait_idle()
        assert store.get("trace-pre:0") is None

    asyncio.run(_run())


def test_grpc_transcribe_skips_cancelled_trace_before_and_during_stt():
    async def _run():
        store = AudioStore(max_items=4)
        published: list[tuple[str, str, str, float]] = []
        cancelled: set[str] = {"trace-pre-cancelled"}
        stt_calls: list[int] = []

        class _SlowSTT:
            def transcribe(self, pcm_bytes: bytes, sample_rate: int = 16000):
                stt_calls.append(len(pcm_bytes))
                time.sleep(0.04)
                return "should be dropped", "en", 200.0

        async def publish_text(trace_id: str, text: str, language: str, duration_ms: float) -> None:
            published.append((trace_id, text, language, duration_ms))

        servicer = AudioPipelineServicer(
            _SlowSTT(),
            store,
            publish_text,
            logging.getLogger("test-cancel-stt"),
            is_cancelled=lambda tid: tid in cancelled,
        )

        async def chunk_iter(tid: str):
            yield audio_pb2.AudioChunk(
                trace_id=tid,
                pcm_data=b"\x01\x00" * 1600,
                sample_rate=16000,
                is_final=True,
            )

        # Case 1: already cancelled before Whisper runs -> skips STT entirely.
        resp1 = await servicer.TranscribeStream(chunk_iter("trace-pre-cancelled"), _DummyContext())
        assert resp1.text == ""
        assert stt_calls == []
        assert published == []

        # Case 2: cancelled while Whisper is executing -> drops transcript before publish_text.
        task = asyncio.create_task(
            servicer.TranscribeStream(chunk_iter("trace-mid-cancelled"), _DummyContext())
        )
        await asyncio.sleep(0.01)
        cancelled.add("trace-mid-cancelled")
        resp2 = await task
        assert resp2.text == ""
        assert len(stt_calls) == 1
        assert published == []

    asyncio.run(_run())


def test_config_nats_auth_token(monkeypatch):
    from jarvis_ml.config import Config

    monkeypatch.delenv("NATS_AUTH_TOKEN", raising=False)
    assert Config.from_env().nats_auth_token is None

    monkeypatch.setenv("NATS_AUTH_TOKEN", "   ")
    assert Config.from_env().nats_auth_token is None

    monkeypatch.setenv("NATS_AUTH_TOKEN", "  secret-homelab-token  ")
    assert Config.from_env().nats_auth_token == "secret-homelab-token"
