import logging
import sys
import threading

import numpy as np
import sounddevice as sd

log = logging.getLogger("localflow.audio")


def rms_dbfs(audio: np.ndarray) -> float:
    samples = np.asarray(audio, dtype=np.float64)
    if samples.size == 0:
        return float("-inf")
    rms = float(np.sqrt(np.mean(np.square(samples))))
    if rms == 0:
        return float("-inf")
    return 20.0 * np.log10(rms)


class Recorder:
    def __init__(self, sample_rate: int = 16000, device: str | None = None):
        self.sample_rate = sample_rate
        self.device = device
        self._chunks: list[np.ndarray] = []
        self._lock = threading.Lock()
        self._stream: sd.InputStream | None = None
        self._recording = False

    def _callback(self, indata, frames, time, status) -> None:
        with self._lock:
            self._chunks.append(indata[:, 0].copy())

    def start(self) -> None:
        """Begin capturing mono float32 from default mic via sounddevice.InputStream."""
        with self._lock:
            self._chunks = []
        try:
            resolved = resolve_input_device(self.device)
            device = resolved
            if device is None:
                device = sd.query_devices(kind="input").get("name")
            elif isinstance(device, int):
                device = f"{self.device} (index {device})"
            log.info("opening input stream on device: %s", device or "system default")
            self._stream = sd.InputStream(
                samplerate=self.sample_rate,
                channels=1,
                dtype="float32",
                callback=self._callback,
                device=resolved,
            )
            self._stream.start()
        except Exception:
            log.exception("failed to open mic input stream")
            raise
        self._recording = True
        log.info("recording started")

    def stop(self) -> np.ndarray:
        """Stop capture, return full clip as 1-D float32 np array at sample_rate."""
        if self._stream is not None:
            self._stream.stop()
            self._stream.close()
            self._stream = None
        self._recording = False
        with self._lock:
            if self._chunks:
                audio = np.concatenate(self._chunks)
            else:
                audio = np.array([], dtype=np.float32)
            self._chunks = []
        log.info(
            "recording stopped: %.2fs captured, peak amplitude %.4f",
            len(audio) / self.sample_rate,
            float(np.abs(audio).max()) if len(audio) else 0.0,
        )
        return audio.astype(np.float32)

    @property
    def recording(self) -> bool:
        return self._recording


def list_input_devices() -> list[str]:
    try:
        devices = sd.query_devices()
    except sd.PortAudioError:
        return []
    return sorted({
        str(device["name"])
        for device in devices
        if device.get("max_input_channels", 0) > 0 and device.get("name")
    })


def resolve_input_device(name):
    """What to hand `sd.InputStream(device=...)` for a saved input device name.

    Windows PortAudio lists one microphone under several host APIs (MME,
    DirectSound, WASAPI, WDM-KS) and refuses to open an ambiguous name, so an
    exact name becomes one device index, preferring the default host API.
    Other names PortAudio can match pass through unchanged; a name nothing
    matches falls back to the system default (None) with a warning. Config
    keeps the name. Other platforms always get the name unchanged.
    """
    if not isinstance(name, str) or not name or sys.platform != "win32":
        return name
    try:
        devices = list(sd.query_devices())
    except Exception:
        log.debug("could not list audio devices; opening %r by name", name, exc_info=True)
        return name
    inputs = [
        (index, device)
        for index, device in enumerate(devices)
        if device.get("max_input_channels", 0) > 0
    ]
    wanted = name.strip().lower()
    exact = [
        index for index, device in inputs
        if str(device.get("name", "")).strip().lower() == wanted
    ]
    if exact:
        hostapi = _default_hostapi(devices)
        preferred = [index for index in exact if devices[index].get("hostapi") == hostapi]
        return min(preferred or exact)
    hostapis = _hostapi_names()
    for _, device in inputs:
        hostapi = device.get("hostapi", -1)
        hostapi_name = hostapis[hostapi] if 0 <= hostapi < len(hostapis) else ""
        if _portaudio_matches(name, f"{device.get('name', '')}, {hostapi_name}"):
            return name
    log.warning("input device %r not found; using the system default", name)
    return None


def _default_hostapi(devices) -> int:
    """PortAudio's default host API, else the default input device's; -1 if neither."""
    try:
        hostapi = sd.default.hostapi
    except Exception:
        log.debug("no default host API", exc_info=True)
        hostapi = -1
    if isinstance(hostapi, int) and hostapi >= 0:
        return hostapi
    try:
        index = sd.default.device[0]
    except Exception:
        log.debug("no default input device", exc_info=True)
        return -1
    if isinstance(index, int) and 0 <= index < len(devices):
        return devices[index].get("hostapi", -1)
    return -1


def _hostapi_names() -> list[str]:
    try:
        return [str(api.get("name", "")) for api in sd.query_hostapis()]
    except Exception:
        log.debug("could not list audio host APIs", exc_info=True)
        return []


def _portaudio_matches(query: str, label: str) -> bool:
    """sounddevice's own lookup: each word of `query`, in order, inside `label`
    ("<device name>, <host API name>"), ignoring case."""
    label = label.lower()
    position = 0
    for part in query.lower().split():
        position = label.find(part, position)
        if position < 0:
            return False
        position += len(part)
    return True
