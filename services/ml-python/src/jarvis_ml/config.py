import os
from dataclasses import dataclass


@dataclass(frozen=True)
class Config:
    nats_url: str
    grpc_bind: str
    stt_model: str
    stt_compute_type: str
    stt_language: str | None
    tts_engine: str
    piper_voice: str
    model_cache_dir: str
    audio_cache_max_items: int
    nats_auth_token: str | None = None

    @classmethod
    def from_env(cls) -> "Config":
        return cls(
            nats_url=os.getenv("NATS_URL", "nats://nats:4222"),
            grpc_bind=os.getenv("GRPC_BIND", "0.0.0.0:50051"),
            stt_model=os.getenv("STT_MODEL", "small"),
            stt_compute_type=os.getenv("STT_COMPUTE_TYPE", "int8"),
            stt_language=os.getenv("STT_LANGUAGE", "").strip() or None,
            tts_engine=os.getenv("TTS_ENGINE", "piper"),
            piper_voice=os.getenv("PIPER_VOICE", "en_US-lessac-medium"),
            model_cache_dir=os.getenv("MODEL_CACHE_DIR", "/root/.cache/jarvis-ml"),
            audio_cache_max_items=max(1, int(os.getenv("AUDIO_CACHE_MAX_ITEMS", "32"))),
            nats_auth_token=os.getenv("NATS_AUTH_TOKEN", "").strip() or None,
        )
