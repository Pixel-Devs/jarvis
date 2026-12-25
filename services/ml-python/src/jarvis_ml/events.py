import json
from dataclasses import dataclass
from datetime import UTC, datetime
from typing import Any

SUBJECT_INPUT_TEXT = "jarvis.input.text"
SUBJECT_AGENT_RESPONSE = "jarvis.agent.response"
SUBJECT_AGENT_CANCEL = "jarvis.agent.cancel"
SUBJECT_AUDIO_PLAY = "jarvis.audio.play"
SUBJECT_SYS_STATE_ML = "jarvis.sys.state.ml-python"

VALID_PRIORITIES = frozenset({"low", "normal", "high"})
REQUIRED_ENVELOPE_KEYS = frozenset({"trace_id", "timestamp", "source", "priority", "payload"})
VALID_CANCEL_REASONS = frozenset({"barge_in", "user_stop", "new_input"})


def make_envelope(
    trace_id: str,
    source: str,
    priority: str,
    payload: dict[str, Any],
) -> bytes:
    env = {
        "trace_id": trace_id,
        "timestamp": datetime.now(UTC).isoformat().replace("+00:00", "Z"),
        "source": source,
        "priority": priority,
        "payload": payload,
    }
    return json.dumps(env, ensure_ascii=False).encode("utf-8")


def make_input_text_envelope(
    trace_id: str,
    text: str,
    language: str,
    duration_ms: float,
) -> bytes:
    return make_envelope(
        trace_id=trace_id,
        source="ml-python/stt",
        priority="normal",
        payload={
            "text": text,
            "language": language,
            "duration_ms": round(duration_ms, 2),
        },
    )


def make_audio_play_envelope(
    trace_id: str,
    audio_id: str,
    sample_rate: int,
    channels: int,
    duration_ms: float,
    text: str,
    seq: int = 0,
    is_final: bool = True,
) -> bytes:
    # Metadata only: raw PCM audio never travels over NATS.
    return make_envelope(
        trace_id=trace_id,
        source="ml-python/tts",
        priority="normal",
        payload={
            "audio_id": audio_id,
            "seq": seq,
            "is_final": is_final,
            "sample_rate": sample_rate,
            "channels": channels,
            "duration_ms": round(duration_ms, 2),
            "text": text,
        },
    )


def make_sys_state_envelope(
    service: str,
    status: str,
    uptime_sec: int,
    metadata: dict[str, Any] | None = None,
) -> bytes:
    payload: dict[str, Any] = {
        "status": status,
        "service": service,
        "uptime_sec": max(0, int(uptime_sec)),
    }
    if metadata:
        payload.update(metadata)
    return make_envelope(
        trace_id=f"{service}-heartbeat",
        source=f"{service}/worker",
        priority="low",
        payload=payload,
    )


@dataclass(frozen=True)
class AgentResponseChunk:
    trace_id: str
    text: str
    seq: int = 0
    is_final: bool = True


def parse_agent_response(raw: bytes) -> AgentResponseChunk | None:
    try:
        env = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError):
        return None

    if not isinstance(env, dict):
        return None

    trace_id = env.get("trace_id")
    payload = env.get("payload")
    if not isinstance(trace_id, str) or not trace_id.strip():
        return None
    clean_trace_id = trace_id.strip()
    if not isinstance(payload, dict):
        return None

    if payload.get("error"):
        return None

    raw_seq = payload.get("seq", 0)
    if isinstance(raw_seq, bool) or not isinstance(raw_seq, int) or raw_seq < 0:
        seq = 0
    else:
        seq = raw_seq

    raw_is_final = payload.get("is_final", True)
    is_final = raw_is_final if isinstance(raw_is_final, bool) else True

    text = payload.get("text")
    clean_text = text.strip() if isinstance(text, str) else ""
    if not clean_text:
        if is_final:
            return AgentResponseChunk(trace_id=clean_trace_id, text="", seq=seq, is_final=True)
        return None

    return AgentResponseChunk(
        trace_id=clean_trace_id,
        text=clean_text,
        seq=seq,
        is_final=is_final,
    )


@dataclass(frozen=True)
class CancelEvent:
    trace_id: str
    target_trace_id: str
    reason: str


def parse_cancel_event(raw: bytes) -> CancelEvent | None:
    try:
        env = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError):
        return None

    if not isinstance(env, dict):
        return None

    if set(env.keys()) != REQUIRED_ENVELOPE_KEYS:
        return None

    trace_id = env.get("trace_id")
    timestamp = env.get("timestamp")
    source = env.get("source")
    priority = env.get("priority")
    payload = env.get("payload")

    if not isinstance(trace_id, str) or not trace_id.strip():
        return None
    if not isinstance(timestamp, str) or not timestamp.strip():
        return None
    if not isinstance(source, str) or not source.strip():
        return None
    if not isinstance(priority, str) or priority not in VALID_PRIORITIES:
        return None
    if not isinstance(payload, dict):
        return None

    target_trace_id = payload.get("target_trace_id")
    if not isinstance(target_trace_id, str) or not target_trace_id.strip():
        return None

    reason = payload.get("reason")
    if not isinstance(reason, str) or reason not in VALID_CANCEL_REASONS:
        return None

    return CancelEvent(
        trace_id=trace_id.strip(),
        target_trace_id=target_trace_id.strip(),
        reason=reason,
    )
