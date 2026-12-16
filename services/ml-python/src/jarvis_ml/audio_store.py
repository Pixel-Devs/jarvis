from collections import OrderedDict
from dataclasses import dataclass
from threading import Lock


@dataclass(frozen=True)
class AudioClip:
    trace_id: str
    pcm_data: bytes
    sample_rate: int
    channels: int
    duration_ms: float


class AudioStore:
    """Thread-safe bounded LRU cache for synthesized TTS clips fetched via gRPC."""

    def __init__(self, max_items: int = 32) -> None:
        self._max_items = max(1, max_items)
        self._items: OrderedDict[str, AudioClip] = OrderedDict()
        self._lock = Lock()

    def put(self, audio_id: str, clip: AudioClip) -> None:
        with self._lock:
            if audio_id in self._items:
                self._items.move_to_end(audio_id)
            self._items[audio_id] = clip
            while len(self._items) > self._max_items:
                self._items.popitem(last=False)

    def get(self, audio_id: str) -> AudioClip | None:
        with self._lock:
            clip = self._items.get(audio_id)
            if clip is not None:
                self._items.move_to_end(audio_id)
            return clip
