"""UI-independent onboarding choices, checks, and local audio helpers."""

import ctypes
import platform
import shutil
import sys
import threading
import time
from dataclasses import dataclass, replace
from typing import Callable

import numpy as np
import sounddevice as sd

from localflow.audio import Recorder, list_input_devices, resolve_input_device
from localflow.config import Config, apply_config_update, load_config, save_config
from localflow.models import (
    HardwareInfo,
    STT_MODELS,
    OllamaClient,
    available_stt_models,
    current_stt_id,
    detect_hardware,
    fast_llm_fits,
    ollama_installed,
    recommend,
    recommend_fast_llm,
    stt_config,
)


@dataclass(frozen=True)
class Check:
    key: str
    label: str
    ok: bool | None
    detail: str
    fix_label: str
    fix_url: str


@dataclass(frozen=True)
class SetupChoices:
    stt_id: str
    llm_id: str | None
    input_device: str
    hotkey: str
    language: str | None
    start_on_login: bool
    llm_provider: str = "ollama"
    cleanup_level: str = "light"
    paste_last_hotkey: str = (
        "<ctrl>+<cmd>+v" if sys.platform == "darwin" else "<ctrl>+<shift>+v"
    )
    command_hotkey: str = "alt_r"
    polish_hotkey: str = "<ctrl>+<alt>+1"
    prompt_hotkey: str = "<ctrl>+<alt>+2"
    pause_media_while_dictating: bool = False
    max_recording_seconds: int = 1200
    # The light-dictation model (`llm.fast_model`); written only when it fits
    # the chosen primary (`effective_fast_model`).
    llm_fast_id: str = ""


HOTKEY_OPTIONS = [
    ("alt_l", "Hold Left Option"),
    ("alt_r", "Hold Right Option"),
    ("cmd_r", "Hold Right Command"),
    ("ctrl_r", "Hold Right Control"),
    ("f19", "Hold F19"),
    ("<cmd>+<shift>+<space>", "Press ⌘⇧Space to start/stop"),
]


def _mac_permission_checks() -> list[Check]:
    checks = []
    try:
        import AVFoundation

        from AVFoundation import AVCaptureDevice, AVMediaTypeAudio
    except ImportError:
        checks.append(Check(
            "microphone", "Microphone permission", None, "Unknown (PyObjC unavailable)",
            "Open settings", "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone",
        ))
    else:
        status = AVCaptureDevice.authorizationStatusForMediaType_(AVMediaTypeAudio)
        authorized = getattr(AVFoundation, "AVAuthorizationStatusAuthorized", 3)
        granted = status == authorized
        pending = status == getattr(AVFoundation, "AVAuthorizationStatusNotDetermined", 0)
        checks.append(Check(
            "microphone", "Microphone permission", None if pending else granted,
            "Unknown" if pending else ("Granted" if granted else "Not granted"),
            "Open settings", "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone",
        ))

    try:
        application_services = ctypes.CDLL(
            "/System/Library/Frameworks/ApplicationServices.framework/ApplicationServices"
        )
        accessible = bool(application_services.AXIsProcessTrusted())
        accessibility = Check(
            "accessibility", "Accessibility permission", accessible,
            "Granted" if accessible else "Not granted", "Open settings",
            "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility",
        )
    except (AttributeError, OSError):
        accessibility = Check(
            "accessibility", "Accessibility permission", None, "Unknown",
            "Open settings", "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility",
        )
    checks.append(accessibility)

    try:
        iokit = ctypes.CDLL("/System/Library/Frameworks/IOKit.framework/IOKit")
        iokit.IOHIDCheckAccess.argtypes = [ctypes.c_uint32]
        iokit.IOHIDCheckAccess.restype = ctypes.c_int
        granted = iokit.IOHIDCheckAccess(1) == 0
        input_monitoring = Check(
            "input-monitoring", "Input Monitoring permission", granted,
            "Granted" if granted else "Not granted", "Open settings",
            "x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent",
        )
    except (AttributeError, OSError):
        input_monitoring = Check(
            "input-monitoring", "Input Monitoring permission", None, "Unknown",
            "Open settings", "x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent",
        )
    checks.append(input_monitoring)
    return checks


def _ffmpeg_install_hint() -> tuple[str, str]:
    """(detail when missing, install URL) for this platform's ffmpeg install."""
    if sys.platform == "darwin":
        return "Not found — run: brew install ffmpeg", "https://formulae.brew.sh/formula/ffmpeg"
    if sys.platform == "win32":
        return "Not found — run: winget install Gyan.FFmpeg", "https://ffmpeg.org/download.html"
    return (
        "Not found — install it with your package manager (e.g. sudo apt install ffmpeg)",
        "https://ffmpeg.org/download.html",
    )


def run_checks(cfg: Config) -> list[Check]:
    ffmpeg_installed = shutil.which("ffmpeg") is not None
    missing_detail, install_url = _ffmpeg_install_hint()
    checks = [
        Check(
            "ffmpeg", "ffmpeg", ffmpeg_installed,
            "Installed" if ffmpeg_installed else missing_detail,
            "Install ffmpeg", install_url,
        ),
    ]
    if cfg.llm_provider == "ollama":
        ollama_exists = ollama_installed()
        checks.append(Check(
            "ollama-installed", "Ollama installed", ollama_exists,
            "Installed" if ollama_exists else "Not installed",
            "Get Ollama", "https://ollama.com/download",
        ))
        running = OllamaClient(cfg.llm_base_url).is_running()
        checks.append(Check(
            "ollama-running", "Ollama running", running,
            "Ready" if running else "Not running",
            "Start Ollama", "https://ollama.com/download",
        ))
    else:
        checks.append(Check(
            "llm-provider", "Cleanup model", None,
            f"Using {cfg.llm_provider} ({cfg.llm_model})",
            "Open settings", "",
        ))
    devices = list_input_devices()
    checks.append(Check(
        "microphone-device", "Input device", bool(devices),
        f"{len(devices)} input device(s) found" if devices else "No input devices found",
        "Check microphone", "",
    ))
    if sys.platform == "darwin":
        checks.extend(_mac_permission_checks())
    return checks


def initial_choices(cfg: Config, hw: HardwareInfo) -> SetupChoices:
    recommended_stt, recommended_llm = recommend(hw)
    available_stt = available_stt_models(hw)
    available_stt_ids = {model.id for model in available_stt}
    if recommended_stt not in available_stt_ids:
        recommended_stt = next(
            model.id for model in available_stt if model.backend == "faster-whisper"
        )
    if cfg.setup_version > 0:
        stt_id = current_stt_id(cfg)
        if stt_id not in available_stt_ids:
            stt_id = recommended_stt
        # Any configured Ollama model, catalog or not (`lf llm use`, the Hub
        # picker): re-running setup must not turn cleanup off by itself.
        llm_id = (
            cfg.llm_model
            if cfg.llm_provider == "ollama"
            and cfg.cleanup_enabled
            and cfg.llm_model
            else None
        )
        start_on_login = False
        if hw.system == "Darwin":
            try:
                from localflow.launchagent import status

                start_on_login = status().startswith(("running", "loaded"))
            except (OSError, RuntimeError):
                pass
        return SetupChoices(
            stt_id=stt_id,
            llm_id=llm_id,
            input_device=cfg.input_device,
            hotkey=cfg.hotkey,
            language=cfg.language,
            start_on_login=start_on_login,
            llm_provider=cfg.llm_provider,
            cleanup_level=cfg.cleanup_level,
            paste_last_hotkey=cfg.paste_last_hotkey,
            command_hotkey=cfg.command_hotkey,
            polish_hotkey=cfg.polish_hotkey,
            prompt_hotkey=cfg.prompt_hotkey,
            pause_media_while_dictating=cfg.pause_media_while_dictating,
            max_recording_seconds=cfg.max_recording_seconds,
            llm_fast_id=cfg.llm_fast_model,
        )
    return SetupChoices(
        stt_id=recommended_stt,
        llm_id=(
            recommended_llm
            if cfg.llm_provider == "ollama" and ollama_installed()
            else None
        ),
        input_device=cfg.input_device,
        hotkey=cfg.hotkey,
        language=cfg.language,
        start_on_login=False,
        llm_provider=cfg.llm_provider,
        cleanup_level=cfg.cleanup_level,
        paste_last_hotkey=cfg.paste_last_hotkey,
        command_hotkey=cfg.command_hotkey,
        polish_hotkey=cfg.polish_hotkey,
        prompt_hotkey=cfg.prompt_hotkey,
        pause_media_while_dictating=cfg.pause_media_while_dictating,
        max_recording_seconds=cfg.max_recording_seconds,
        llm_fast_id=(
            recommend_fast_llm(hw.ram_gb, recommended_llm)
            if cfg.llm_provider == "ollama"
            else ""
        ),
    )


def effective_fast_model(choices: SetupChoices) -> str:
    """The `llm.fast_model` the choices write: the chosen fast model when
    Ollama cleanup is on and it fits the primary, else ""."""
    if choices.llm_provider != "ollama" or choices.llm_id is None:
        return ""
    return choices.llm_fast_id if fast_llm_fits(choices.llm_id, choices.llm_fast_id) else ""


def ensure_fast_model(choices: SetupChoices, current: Config) -> SetupChoices:
    """Pull a newly chosen fast model that Ollama does not have yet.

    A fast model already in the config is kept as is (no network). A new one
    that cannot be listed or pulled is dropped, so light dictation never
    routes to a model Ollama would answer with 404.
    """
    fast = effective_fast_model(choices)
    if not fast or fast == current.llm_fast_model:
        return choices
    client = OllamaClient(current.llm_base_url)
    try:
        if fast not in client.installed():
            client.pull(fast, lambda _done, _total, _status: None)
    except Exception:  # noqa: BLE001 - any failure only drops the fast model
        return replace(choices, llm_fast_id="")
    return choices


def apply(choices: SetupChoices):
    current = load_config()
    choices = ensure_fast_model(choices, current)
    updates = stt_config_from_id(choices.stt_id)
    updates.update({
        "dictation": {
            "input_device": choices.input_device,
            "pause_media": choices.pause_media_while_dictating,
            "max_recording_seconds": choices.max_recording_seconds,
        },
        "hotkey": {
            "key": choices.hotkey,
            "paste_last": choices.paste_last_hotkey,
            "command": choices.command_hotkey,
            "polish": choices.polish_hotkey,
            "prompt": choices.prompt_hotkey,
        },
        "setup": {"version": 1},
        "cleanup": {"level": choices.cleanup_level},
    })
    updates["stt"]["language"] = choices.language
    if choices.llm_provider == "ollama":
        updates["llm"] = {
            "model": choices.llm_id or current.llm_model,
            "cleanup_enabled": choices.llm_id is not None,
        }
        if choices.llm_id is not None:
            updates["llm"]["fast_model"] = effective_fast_model(choices)
    path = save_config(apply_config_update(current, updates))
    if platform.system() == "Darwin":
        from localflow import launchagent

        if choices.start_on_login:
            launchagent.install()
        elif launchagent.status() != "not installed":
            launchagent.uninstall()
    return path


def stt_config_from_id(model_id: str) -> dict:
    model = next((entry for entry in STT_MODELS if entry.id == model_id), None)
    if model is None:
        raise ValueError(f"unknown speech model: {model_id}")
    return stt_config(model)


class MicLevelMonitor:
    def __init__(self, device: str | None):
        self.device = device or None
        self._stream = None
        self._level = 0.0
        self._lock = threading.Lock()

    def start(self) -> None:
        def callback(indata, _frames, _time_info, _status):
            level = float(np.sqrt(np.mean(np.square(indata))))
            with self._lock:
                self._level = min(1.0, level)

        self._stream = sd.InputStream(
            samplerate=16000,
            channels=1,
            dtype="float32",
            device=resolve_input_device(self.device),
            callback=callback,
        )
        self._stream.start()

    def stop(self) -> None:
        if self._stream is not None:
            self._stream.stop()
            self._stream.close()
            self._stream = None
        with self._lock:
            self._level = 0.0

    def level(self) -> float:
        with self._lock:
            return self._level


def try_dictation(
    seconds: float,
    device: str | None,
    transcriber,
) -> str:
    recorder = Recorder(sample_rate=16000, device=device or None)
    recorder.start()
    try:
        time.sleep(seconds)
    finally:
        audio = recorder.stop()
    return transcriber.transcribe(audio)
