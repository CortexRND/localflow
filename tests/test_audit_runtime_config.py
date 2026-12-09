"""Regressions for the runtime/config audit fixes: Windows mic names (F6),
non-finite config floats (F9), Windows right Alt (F10), STT sample rate
(F11), setup re-runs with a non-catalog Ollama model (F12), Ollama quote
unwrapping (F13), BOM/unreadable dictionary and hot-phrase stores (F15) and
system-audio resampling drift (F18)."""

import inspect
import json
import logging
import math
import sys
import tomllib
from dataclasses import dataclass, replace
from datetime import datetime
from types import SimpleNamespace
from unittest.mock import Mock

import numpy as np
import pytest
from click.testing import CliRunner

from localflow import (
    app,
    audio,
    config,
    dictionary,
    hotphrases,
    settings_agent,
    setup_flow,
    system_audio,
)
from localflow import cli as cli_module
from localflow import hotkey as hotkey_module
from localflow.config import Config
from localflow.dictionary import DictionaryStore
from localflow.history import HistoryStore
from localflow.hotphrases import HotPhraseStore
from localflow.jobs import Job
from localflow.models import HardwareInfo
from localflow.providers import llm_ollama
from localflow.providers.base import ProviderError

BOM = b"\xef\xbb\xbf"


# ------------------------------------------------- F6: Windows mic by name ---

MIC = "Mic (USB)"
WINDOWS_DEVICES = [
    {"name": "Speakers", "hostapi": 0, "max_input_channels": 0, "max_output_channels": 2},
    {"name": MIC, "hostapi": 0, "max_input_channels": 1, "max_output_channels": 0},
    {"name": MIC, "hostapi": 1, "max_input_channels": 1, "max_output_channels": 0},
    {"name": MIC, "hostapi": 2, "max_input_channels": 1, "max_output_channels": 0},
]
WINDOWS_HOSTAPIS = (
    {"name": "MME"},
    {"name": "Windows DirectSound"},
    {"name": "Windows WASAPI"},
)


@pytest.fixture
def mic_devices(monkeypatch):
    """A PortAudio device table listing one microphone under three host APIs."""
    opened = []

    class FakeInputStream:
        def __init__(self, **kwargs):
            opened.append(kwargs)

        def start(self):
            pass

        def stop(self):
            pass

        def close(self):
            pass

    def query_devices(device=None, kind=None):
        if device is None and kind == "input":
            return {"name": "System Default Mic", "max_input_channels": 1}
        assert device is None and kind is None
        return list(WINDOWS_DEVICES)

    def query_hostapis(index=None):
        return WINDOWS_HOSTAPIS if index is None else WINDOWS_HOSTAPIS[index]

    monkeypatch.setattr(audio.sd, "query_devices", query_devices)
    monkeypatch.setattr(audio.sd, "query_hostapis", query_hostapis)
    monkeypatch.setattr(audio.sd, "default", SimpleNamespace(hostapi=2, device=[-1, -1]))
    monkeypatch.setattr(audio.sd, "InputStream", FakeInputStream)
    monkeypatch.setattr(audio, "sys", SimpleNamespace(platform="win32"), raising=False)
    return opened


def test_windows_duplicate_mic_name_opens_default_hostapi_index(mic_devices):
    audio.Recorder(sample_rate=16000, device=MIC).start()

    assert mic_devices[-1]["device"] == 3


class _DefaultWithoutHostApi:
    device = (2, -1)

    @property
    def hostapi(self):
        raise RuntimeError("no default host API")


@pytest.mark.parametrize(
    ("default", "expected"),
    [
        (SimpleNamespace(hostapi=-1, device=[2, -1]), 2),
        (_DefaultWithoutHostApi(), 2),
        (SimpleNamespace(hostapi=5, device=[-1, -1]), 1),
    ],
)
def test_windows_duplicate_mic_name_host_api_fallbacks(
    mic_devices, monkeypatch, default, expected
):
    monkeypatch.setattr(audio.sd, "default", default)

    audio.Recorder(sample_rate=16000, device=MIC).start()

    assert mic_devices[-1]["device"] == expected


def test_windows_missing_mic_falls_back_to_default_with_warning(mic_devices, caplog):
    with caplog.at_level(logging.WARNING, logger="localflow.audio"):
        audio.Recorder(sample_rate=16000, device="Old Headset").start()

    assert mic_devices[-1]["device"] is None
    assert "'Old Headset' not found; using the system default" in caplog.text


def test_non_windows_device_name_unchanged(mic_devices, monkeypatch):
    monkeypatch.setattr(audio, "sys", SimpleNamespace(platform="linux"), raising=False)

    audio.Recorder(sample_rate=16000, device=MIC).start()

    assert mic_devices[-1]["device"] == MIC


@pytest.mark.parametrize("query", ["USB", "mic (usb", "Mic (USB), Windows WASAPI", "USB WASAPI"])
def test_windows_partial_name_unchanged(mic_devices, query):
    audio.Recorder(sample_rate=16000, device=query).start()

    assert mic_devices[-1]["device"] == query


def test_mic_level_monitor_uses_resolved_index(mic_devices, monkeypatch):
    opened = []

    class FakeMonitorStream:
        def __init__(self, **kwargs):
            opened.append(kwargs)

        def start(self):
            pass

    monkeypatch.setattr(setup_flow.sd, "InputStream", FakeMonitorStream)

    setup_flow.MicLevelMonitor(MIC).start()

    assert opened[-1]["device"] == 3


# ------------------------------------------------ F9: non-finite TOML floats ---

def _same_float(actual, expected):
    if math.isnan(expected):
        return isinstance(actual, float) and math.isnan(actual)
    return actual == expected


@pytest.mark.parametrize("token", ["-inf", "inf", "nan"])
def test_non_finite_floats_round_trip_as_toml(tmp_path, monkeypatch, token):
    path = tmp_path / "config.toml"
    path.write_text(
        f"config_version = 2\n\n[dictation]\nsilence_threshold_dbfs = {token}\n",
        encoding="utf-8",
    )
    monkeypatch.setenv("LOCALFLOW_CONFIG", str(path))
    expected = float(token)
    loaded = config.load_config()
    assert _same_float(loaded.silence_threshold_dbfs, expected)

    config.save_config(
        config.apply_config_update(loaded, {"dictation": {"pause_media": True}}), path
    )

    text = path.read_text(encoding="utf-8")
    assert f"\nsilence_threshold_dbfs = {token}\n" in text
    assert _same_float(tomllib.loads(text)["dictation"]["silence_threshold_dbfs"], expected)
    reloaded = config.load_config()
    assert _same_float(reloaded.silence_threshold_dbfs, expected)
    assert reloaded.pause_media_while_dictating is True
    assert config._toml_value(-50.0) == "-50.0"


@pytest.mark.parametrize(("value", "token"), [(float("-nan"), "nan"), (float("+inf"), "inf")])
def test_non_finite_float_signs_are_written_canonically(tmp_path, value, token):
    path = config.save_config(replace(Config(), silence_threshold_dbfs=value), tmp_path / "c.toml")

    text = path.read_text(encoding="utf-8")
    assert f"\nsilence_threshold_dbfs = {token}\n" in text
    assert "\nsilence_threshold_dbfs = -50.0\n" in config.config_toml(Config())


# --------------------------------------------- F10: Windows right Alt key ---

class _Key:
    alt = object()
    alt_l = object()
    alt_r = object()
    alt_gr = object()
    cmd = object()
    cmd_l = object()
    cmd_r = object()
    ctrl = object()
    ctrl_l = object()
    ctrl_r = object()
    esc = object()
    f19 = object()


@dataclass(frozen=True)
class _KeyCode:
    char: str

    @classmethod
    def from_char(cls, char):
        return cls(char)


class _HotKey:
    def __init__(self, keys, callback):
        self._keys = set(keys)
        self._pressed = set()
        self._callback = callback

    @staticmethod
    def parse(shortcut):
        keys = []
        for part in shortcut.split("+"):
            if part.startswith("<") and part.endswith(">"):
                keys.append(getattr(_Key, part[1:-1]))
            else:
                keys.append(_KeyCode.from_char(part.lower()))
        return keys

    def press(self, key):
        if key in self._keys:
            self._pressed.add(key)
        if self._pressed == self._keys:
            self._callback()

    def release(self, key):
        self._pressed.discard(key)


@pytest.fixture
def alt_gr_keyboard(monkeypatch):
    """A pynput stand-in that, like pynput on Windows, has Key.alt_gr."""
    fake = SimpleNamespace(Key=_Key, KeyCode=_KeyCode, HotKey=_HotKey)
    monkeypatch.setattr(hotkey_module, "keyboard", fake)
    return fake


def _set_hotkey_platform(monkeypatch, name):
    monkeypatch.setattr(hotkey_module, "sys", SimpleNamespace(platform=name, stderr=sys.stderr))


def _hub(**overrides):
    arguments = {
        "hold_key": None,
        "toggle_combo": None,
        "combos": [],
        "on_down": lambda: None,
        "on_up": lambda: None,
        "on_toggle": lambda: None,
        "on_cancel": lambda: None,
        "command_key": None,
        "on_command_down": lambda: None,
        "on_command_up": lambda: None,
    }
    arguments.update(overrides)
    return hotkey_module.KeyboardHub(**arguments)


def test_windows_alt_gr_triggers_alt_r_command_hotkey(alt_gr_keyboard, monkeypatch):
    _set_hotkey_platform(monkeypatch, "win32")
    called = []
    hub = _hub(
        command_key="alt_r",
        on_command_down=lambda: called.append("command-down"),
        on_command_up=lambda: called.append("command-up"),
    )

    hub._press(alt_gr_keyboard.Key.alt_gr)
    timer = hub._command_timer
    assert timer is not None
    timer.cancel()
    hub._command_down_fire()
    hub._release(alt_gr_keyboard.Key.alt_gr)

    assert called == ["command-down", "command-up"]


def test_windows_alt_gr_triggers_alt_r_hold_key(alt_gr_keyboard, monkeypatch):
    _set_hotkey_platform(monkeypatch, "win32")
    called = []
    hub = _hub(
        hold_key="alt_r",
        on_down=lambda: called.append("dictation-down"),
        on_up=lambda: called.append("dictation-up"),
    )

    hub._press(alt_gr_keyboard.Key.alt_gr)
    hub._release(alt_gr_keyboard.Key.alt_gr)

    assert called == ["dictation-down", "dictation-up"]


# A saved `alt_gr` (HOLD_KEYS accepts it) worked on Windows before the fix
# because pynput reports Right Alt as alt_gr; the mapping must keep it working,
# so it has to apply to the saved key too, not only to the incoming one.
def test_windows_saved_alt_gr_command_hotkey_still_fires(alt_gr_keyboard, monkeypatch):
    _set_hotkey_platform(monkeypatch, "win32")
    called = []
    hub = _hub(
        command_key="alt_gr",
        on_command_down=lambda: called.append("command-down"),
        on_command_up=lambda: called.append("command-up"),
    )

    hub._press(alt_gr_keyboard.Key.alt_gr)
    timer = hub._command_timer
    assert timer is not None
    timer.cancel()
    hub._command_down_fire()
    hub._release(alt_gr_keyboard.Key.alt_gr)

    assert called == ["command-down", "command-up"]


def test_windows_saved_alt_gr_hold_key_still_fires(alt_gr_keyboard, monkeypatch):
    _set_hotkey_platform(monkeypatch, "win32")
    called = []
    hub = _hub(
        hold_key="alt_gr",
        on_down=lambda: called.append("dictation-down"),
        on_up=lambda: called.append("dictation-up"),
    )

    hub._press(alt_gr_keyboard.Key.alt_gr)
    hub._release(alt_gr_keyboard.Key.alt_gr)

    assert called == ["dictation-down", "dictation-up"]


def test_linux_alt_gr_does_not_match_alt_r(alt_gr_keyboard, monkeypatch):
    _set_hotkey_platform(monkeypatch, "linux")
    called = []
    hub = _hub(
        hold_key="alt_r",
        command_key="f19",
        on_down=lambda: called.append("dictation-down"),
        on_up=lambda: called.append("dictation-up"),
    )
    command_hub = _hub(
        command_key="alt_r",
        on_command_down=lambda: called.append("command-down"),
        on_command_up=lambda: called.append("command-up"),
    )

    for target in (hub, command_hub):
        target._press(alt_gr_keyboard.Key.alt_gr)
        assert target._command_timer is None
        target._command_down_fire()
        target._release(alt_gr_keyboard.Key.alt_gr)

    assert called == []


def _hold_clashes(monkeypatch, platform, hold, command):
    """Shortcut keys the settings validator refuses for this hold/command pair."""
    monkeypatch.setitem(sys.modules, "pynput", None)  # the check must stay pure
    monkeypatch.setitem(sys.modules, "pynput.keyboard", None)
    validator = settings_agent.Validator(platform, templates=lambda _config: ())
    pair = replace(Config(), hotkey=hold, command_hotkey=command)
    return {key for key, _reason in validator.conflicts(pair, ["hotkey", "command_hotkey"])}


@pytest.mark.parametrize(("hold", "command"), [("alt_gr", "alt_r"), ("alt_r", "alt_gr")])
def test_windows_validator_refuses_alt_gr_with_alt_r(monkeypatch, hold, command):
    assert _hold_clashes(monkeypatch, "win32", hold, command) == {"hotkey", "command_hotkey"}


@pytest.mark.parametrize(("hold", "command"), [("alt_gr", "alt_r"), ("alt_r", "alt_gr")])
def test_linux_validator_keeps_alt_gr_and_alt_r_apart(monkeypatch, hold, command):
    assert _hold_clashes(monkeypatch, "linux", hold, command) == set()


# ------------------------------------------- F11: STT always gets 16 kHz ---

def _job_config(sample_rate):
    return SimpleNamespace(
        cleanup_enabled=True, cleanup_level="light", styles_enabled=False,
        style_work="formal", style_email="formal", style_personal="casual",
        style_other="formal", app_category_overrides=[], spoken_symbols=True,
        spoken_punctuation=True, silence_threshold_dbfs=-50.0, paste_method="auto",
        hot_phrases=True, sample_rate=sample_rate, keep_audio_clips=5,
        history_enabled=True, sounds_enabled=False, command_names=(), skills_dirs=(),
        llm_provider="ollama", llm_model="x", agents_enabled=False,
        agent_hot_commands=False, perf_metrics=False,
    )


def _run_job(tmp_path, kind, audio_samples, sample_rate):
    heard = []

    def transcribe(samples, prompt=None):
        heard.append(samples)
        return "hello there"

    history = HistoryStore(tmp_path / "history.sqlite", tmp_path / "clips")
    app._process_job(
        Job(kind=kind, audio=audio_samples, selection="sel" if kind == "command" else ""),
        _job_config(sample_rate),
        Mock(transcribe=Mock(side_effect=transcribe)),
        Mock(clean=Mock(side_effect=lambda value, **_kwargs: value)),
        Mock(run=Mock(return_value="transformed")),
        (),
        HotPhraseStore(tmp_path / "phrases.json"),
        DictionaryStore(tmp_path / "dictionary.json"),
        history,
    )
    return heard, history


TONE_HZ = 440.0
TONE_PEAK = 0.5
CAPTURE_RATES = [48000, 44100, 22050, 8000]


def _tone(rate):
    """One second of a 440 Hz sine captured at `rate`."""
    t = np.arange(rate) / rate
    return (TONE_PEAK * np.sin(2 * np.pi * TONE_HZ * t)).astype(np.float32)


def _assert_one_second_tone_at_16k(samples):
    """STT got the same tone as 16 kHz audio. Tolerances: the spectrum has
    1 Hz bins, so the dominant bin must be 440 Hz within 2 Hz; the peak must
    be within 1% of 0.5 (linear interpolation measured at most 0.035% off)."""
    samples = np.asarray(samples, dtype=np.float64)
    assert len(samples) == 16000
    dominant_hz = np.argmax(np.abs(np.fft.rfft(samples))) * 16000 / len(samples)
    assert abs(dominant_hz - TONE_HZ) <= 2.0
    assert abs(np.max(np.abs(samples)) - TONE_PEAK) <= 0.01 * TONE_PEAK


@pytest.mark.parametrize("rate", CAPTURE_RATES)
def test_dictation_reaches_stt_as_16k_audio(tmp_path, rate):
    heard, history = _run_job(tmp_path, "dictate", _tone(rate), rate)

    assert len(heard) == 1
    _assert_one_second_tone_at_16k(heard[0])
    row = history.recent()[0]
    assert row["status"] == "ok"
    assert row["duration_s"] == pytest.approx(1.0)


@pytest.mark.parametrize("rate", CAPTURE_RATES)
def test_command_reaches_stt_as_16k_audio(tmp_path, rate):
    heard, _history = _run_job(tmp_path, "command", _tone(rate), rate)

    assert len(heard) == 1
    _assert_one_second_tone_at_16k(heard[0])


@pytest.mark.parametrize("kind", ["dictate", "command"])
def test_16k_audio_reaches_stt_unchanged(tmp_path, kind):
    samples = _tone(16000)

    heard, _history = _run_job(tmp_path, kind, samples, 16000)

    assert len(heard) == 1 and heard[0] is samples


# ---------------------------- F12: setup keeps a non-catalog Ollama model ---

GEMMA = "gemma4:latest"


def _gemma_config():
    return Config(setup_version=1, llm_provider="ollama", cleanup_enabled=True, llm_model=GEMMA)


def test_rerun_setup_keeps_non_catalog_ollama_model(tmp_path, monkeypatch):
    path = tmp_path / "config.toml"
    monkeypatch.setenv("LOCALFLOW_CONFIG", str(path))
    monkeypatch.setattr(setup_flow.platform, "system", lambda: "Linux")
    config.save_config(_gemma_config(), path)

    choices = setup_flow.initial_choices(
        config.load_config(), HardwareInfo("Linux", "x86_64", 16, False, 50)
    )
    assert choices.llm_id == GEMMA
    setup_flow.apply(choices)

    saved = config.load_config()
    assert saved.llm_model == GEMMA
    assert saved.cleanup_enabled is True


def test_rerun_setup_explicit_none_still_disables_cleanup(tmp_path, monkeypatch):
    path = tmp_path / "config.toml"
    monkeypatch.setenv("LOCALFLOW_CONFIG", str(path))
    monkeypatch.setattr(setup_flow.platform, "system", lambda: "Linux")
    config.save_config(_gemma_config(), path)
    choices = setup_flow.initial_choices(
        config.load_config(), HardwareInfo("Linux", "x86_64", 16, False, 50)
    )

    setup_flow.apply(replace(choices, llm_id=None))

    saved = config.load_config()
    assert saved.cleanup_enabled is False
    assert saved.llm_model == GEMMA


def test_rerun_setup_keeps_cleanup_off_for_a_non_catalog_ollama_model(tmp_path, monkeypatch):
    path = tmp_path / "config.toml"
    monkeypatch.setenv("LOCALFLOW_CONFIG", str(path))
    monkeypatch.setattr(setup_flow.platform, "system", lambda: "Linux")
    config.save_config(replace(_gemma_config(), cleanup_enabled=False), path)

    choices = setup_flow.initial_choices(
        config.load_config(), HardwareInfo("Linux", "x86_64", 16, False, 50)
    )
    assert choices.llm_id is None
    setup_flow.apply(choices)

    saved = config.load_config()
    assert saved.cleanup_enabled is False
    assert saved.llm_model == GEMMA


class _RunningOllama:
    def __init__(self, url):
        self.url = url

    def is_running(self):
        return True

    def installed(self):
        return [GEMMA]


def _setup_yes(monkeypatch, tmp_path, *extra):
    choices = []
    monkeypatch.setattr(cli_module, "load_config", _gemma_config)
    monkeypatch.setattr(
        "localflow.models.detect_hardware",
        lambda: HardwareInfo("Linux", "x86_64", 4, False, 50),
    )
    monkeypatch.setattr("localflow.models.is_stt_downloaded", lambda _model: True)
    monkeypatch.setattr("localflow.models.OllamaClient", _RunningOllama)
    monkeypatch.setattr(
        cli_module, "_pull_llm_cli",
        lambda *_args: (_ for _ in ()).throw(AssertionError("must not pull")),
    )
    monkeypatch.setattr(
        "localflow.setup_flow.apply",
        lambda selected: choices.append(selected) or tmp_path / "config.toml",
    )
    result = CliRunner().invoke(
        cli_module.cli, ["setup", "--cli", "--yes", "--stt", "fw-tiny", *extra]
    )
    assert result.exit_code == 0, result.output
    return choices


def test_setup_yes_keeps_non_catalog_ollama_model(monkeypatch, tmp_path):
    choices = _setup_yes(monkeypatch, tmp_path)

    assert choices[0].llm_id == GEMMA


def test_setup_yes_explicit_none_still_disables_cleanup(monkeypatch, tmp_path):
    choices = _setup_yes(monkeypatch, tmp_path, "--llm", "none")

    assert choices[0].llm_id is None


def _setup_interactive(monkeypatch, tmp_path, cleanup_answer):
    """The terminal wizard without --yes; every prompt but "Cleanup model"
    takes its default."""
    choices = []
    monkeypatch.setattr(cli_module, "load_config", _gemma_config)
    monkeypatch.setattr(
        "localflow.models.detect_hardware",
        lambda: HardwareInfo("Linux", "x86_64", 4, False, 50),
    )
    monkeypatch.setattr("localflow.models.is_stt_downloaded", lambda _model: True)
    monkeypatch.setattr("localflow.models.OllamaClient", _RunningOllama)
    monkeypatch.setattr("localflow.audio.list_input_devices", list)
    monkeypatch.setattr("localflow.setup_flow.run_checks", lambda _cfg: [])
    monkeypatch.setattr(
        cli_module, "_pull_llm_cli",
        lambda *_args: (_ for _ in ()).throw(AssertionError("must not pull")),
    )
    monkeypatch.setattr(
        "localflow.setup_flow.apply",
        lambda selected: choices.append(selected) or tmp_path / "config.toml",
    )
    # One line per prompt: Speech model, Cleanup model, then level, microphone,
    # hotkey, pause music, language and the practice dictation.
    answers = f"\n{cleanup_answer}\n" + "\n" * 6
    result = CliRunner().invoke(
        cli_module.cli, ["setup", "--cli", "--stt", "fw-tiny"], input=answers
    )
    return result, choices


def test_setup_interactive_default_keeps_non_catalog_ollama_model(monkeypatch, tmp_path):
    result, choices = _setup_interactive(monkeypatch, tmp_path, "")

    assert result.exit_code == 0, result.output
    assert f"Cleanup model [{GEMMA}]" in result.output
    assert choices[0].llm_id == GEMMA


def test_setup_interactive_explicit_none_still_disables_cleanup(monkeypatch, tmp_path):
    result, choices = _setup_interactive(monkeypatch, tmp_path, "none")

    assert result.exit_code == 0, result.output
    assert choices[0].llm_id is None


def test_setup_interactive_still_rejects_other_unknown_models(monkeypatch, tmp_path):
    result, choices = _setup_interactive(monkeypatch, tmp_path, "not-a-model:latest")

    assert result.exit_code == 1
    assert "unknown cleanup model: not-a-model:latest" in result.output
    assert choices == []


# ------------------------------------------------ F13: Ollama quote pairs ---

# P3 vectors: the same (input, output) table as clean_text_unwraps_one_enclosing_pair
# in rust/lf-providers/src/ollama.rs. An empty output means complete() raises
# "Ollama returned an empty response".
P3_TABLE = [
    ('He told me "I will be there."', 'He told me "I will be there."'),
    ("Those are the students'", "Those are the students'"),
    ('"Cleaned text"', "Cleaned text"),
    ('  "Cleaned text"  ', "Cleaned text"),
    ('"  padded  "', "padded"),
    ("'single'", "single"),
    ('"It\'s fine"', "It's fine"),
    ("'It's fine'", "'It's fine'"),
    ('"Hi," she said, "bye."', '"Hi," she said, "bye."'),
    ('"Quote', '"Quote'),
    ('Quote"', 'Quote"'),
    ("\"text'", "\"text'"),
    ("\"'text'\"", "'text'"),
    ("'\"text\"'", '"text"'),
    ('""text""', '""text""'),
    ('"a"b"', '"a"b"'),
    ('"line1\nline2"', "line1\nline2"),
    ("“curly”", "“curly”"),
    ('"', '"'),
    ('""', ""),
    ("''", ""),
    ('"   "', ""),
    ("", ""),
    (" \t\n ", ""),
]


class _OllamaResponse:
    def __init__(self, text):
        self._text = text

    def raise_for_status(self):
        pass

    def json(self):
        return {"response": self._text}


def _ollama_complete(monkeypatch, reply):
    session = SimpleNamespace(post=lambda *_args, **_kwargs: _OllamaResponse(reply))
    monkeypatch.setattr(llm_ollama, "requests", SimpleNamespace(Session=lambda: session))
    return llm_ollama.OllamaLLM("http://localhost:11434", "model").complete("system", "user")


def test_ollama_unwraps_only_one_enclosing_quote_pair(monkeypatch):
    for reply, expected in P3_TABLE:
        assert llm_ollama._unwrap_quotes(reply) == expected, repr(reply)
        if expected:
            assert _ollama_complete(monkeypatch, reply) == expected, repr(reply)
        else:
            with pytest.raises(ProviderError, match="Ollama returned an empty response"):
                _ollama_complete(monkeypatch, reply)


def test_ollama_keeps_sentence_final_quote(monkeypatch):
    assert _ollama_complete(monkeypatch, 'He told me "I will be there."') == (
        'He told me "I will be there."'
    )
    assert _ollama_complete(monkeypatch, "Those are the students'") == "Those are the students'"


# ------------------------------- F15: BOM and unreadable stores on write ---

class _FrozenDatetime(datetime):
    @classmethod
    def now(cls, tz=None):
        return datetime(2026, 12, 3, 9, 30, 0)


def _backups(path):
    return sorted(path.parent.glob(f"{path.name}.unreadable-*"))


def test_bom_dictionary_keeps_entries_on_write(tmp_path):
    store = DictionaryStore(tmp_path / "dictionary.json")
    data = {"words": ["Ada", "Grace"], "replacements": [{"from": "teh", "to": "the"}]}
    store.path.write_bytes(BOM + json.dumps(data).encode("utf-8"))

    assert store.add_word("Beta")

    assert store.list() == {
        "words": ["Ada", "Grace", "Beta"],
        "replacements": [{"from": "teh", "to": "the"}],
    }
    assert not store.path.read_bytes().startswith(BOM)
    assert _backups(store.path) == []


def test_bom_hot_phrases_keep_entries_on_write(tmp_path):
    store = HotPhraseStore(tmp_path / "hot_phrases.json")
    entry = {
        "id": "abcd1234", "trigger": "review checklist", "text": "the checklist",
        "enabled": True, "created_at": "2026-12-01T09:00:00",
        "updated_at": "2026-12-01T09:00:00",
    }
    store.path.write_bytes(BOM + json.dumps([entry]).encode("utf-8"))

    store.add("deploy steps", "run the deploy runbook")

    assert [item["trigger"] for item in store.list()] == ["review checklist", "deploy steps"]
    assert not store.path.read_bytes().startswith(BOM)
    assert _backups(store.path) == []


def test_corrupt_dictionary_moved_aside_before_write(tmp_path, caplog):
    store = DictionaryStore(tmp_path / "dictionary.json")
    original = b"{not json"
    store.path.write_bytes(original)

    with caplog.at_level(logging.WARNING, logger="localflow.dictionary"):
        assert store.add_word("Gamma")

    assert store.list() == {"words": ["Gamma"], "replacements": []}
    backups = _backups(store.path)
    assert len(backups) == 1 and backups[0].read_bytes() == original
    warnings = [r.getMessage() for r in caplog.records if r.levelno == logging.WARNING]
    assert any(str(store.path) in m and str(backups[0]) in m for m in warnings)


@pytest.mark.parametrize("original", [b"{not json", b'{"a": 1}'])
def test_corrupt_hot_phrases_moved_aside_before_write(tmp_path, caplog, original):
    store = HotPhraseStore(tmp_path / "hot_phrases.json")
    store.path.write_bytes(original)

    with caplog.at_level(logging.WARNING, logger="localflow.hotphrases"):
        store.add("deploy steps", "run the deploy runbook")

    assert [item["trigger"] for item in store.list()] == ["deploy steps"]
    backups = _backups(store.path)
    assert len(backups) == 1 and backups[0].read_bytes() == original
    warnings = [r.getMessage() for r in caplog.records if r.levelno == logging.WARNING]
    assert any(str(store.path) in m and str(backups[0]) in m for m in warnings)


def test_reads_never_move_files(tmp_path):
    words = DictionaryStore(tmp_path / "dictionary.json")
    phrases = HotPhraseStore(tmp_path / "hot_phrases.json")
    words.path.write_bytes(b"{not json")
    phrases.path.write_bytes(b'{"a": 1}')

    assert words.list() == {"words": [], "replacements": []}
    assert words.words() == [] and words.replacements() == []
    assert phrases.list() == [] and phrases.enabled() == []

    assert words.path.read_bytes() == b"{not json"
    assert phrases.path.read_bytes() == b'{"a": 1}'
    assert list(tmp_path.glob("*.unreadable-*")) == []


def test_unreadable_backup_names_are_unique(tmp_path, monkeypatch):
    monkeypatch.setattr(dictionary, "datetime", _FrozenDatetime, raising=False)
    monkeypatch.setattr(hotphrases, "datetime", _FrozenDatetime)
    words = DictionaryStore(tmp_path / "dictionary.json")
    phrases = HotPhraseStore(tmp_path / "hot_phrases.json")
    originals = [b"{one", b"{two", b"{three"]

    for index, raw in enumerate(originals):
        words.path.write_bytes(raw)
        words.add_word(f"Word{index}")
        phrases.path.write_bytes(raw)
        phrases.add(f"phrase {index}", "text")

    for path in (words.path, phrases.path):
        stamp = f"{path.name}.unreadable-20261203-093000"
        backups = _backups(path)
        assert [p.name for p in backups] == [stamp, f"{stamp}-2", f"{stamp}-3"]
        assert [p.read_bytes() for p in backups] == originals


def test_store_write_aborts_when_existing_file_cannot_be_read(tmp_path, monkeypatch):
    words = DictionaryStore(tmp_path / "dictionary.json")
    phrases = HotPhraseStore(tmp_path / "hot_phrases.json")
    words.add_word("Ada")
    phrases.add("deploy steps", "run the deploy runbook")
    kept = {path: path.read_bytes() for path in (words.path, phrases.path)}
    real_read_bytes = type(words.path).read_bytes

    def denied(path):
        if path in kept:
            raise PermissionError(f"denied: {path}")
        return real_read_bytes(path)

    monkeypatch.setattr(type(words.path), "read_bytes", denied)

    with pytest.raises(PermissionError):
        words.add_word("Grace")
    with pytest.raises(PermissionError):
        phrases.add("standup", "notes")

    monkeypatch.undo()
    assert {path: path.read_bytes() for path in kept} == kept
    assert sorted(p.name for p in tmp_path.iterdir() if p.suffix == ".tmp") == []


# ---------------------------------------- F18: streaming system-audio rate ---

def _rust_streaming_resample(chunks, src, dst):
    """A line-by-line port of StreamingResampler::process in
    rust/lf-meetings/src/system_audio.rs (f64 maths, `as f32` at the end)."""
    phase, previous, outputs = src, None, []
    for chunk in chunks:
        out = []
        for sample in np.asarray(chunk, dtype=np.float32).tolist():
            if previous is not None:
                while phase <= dst:
                    fraction = phase / dst
                    out.append(previous + fraction * (sample - previous))
                    phase += src
                phase -= dst
            else:
                out.append(sample)
            previous = sample
        outputs.append(np.array(out, dtype=np.float32))
    return outputs


@pytest.mark.parametrize(
    ("src", "dst"), [(48000, 16000), (44100, 16000), (16000, 16000), (8000, 16000)]
)
def test_streaming_resampler_matches_rust_loop(src, dst):
    rng = np.random.default_rng(src + dst)
    sizes = [0, 1, 1, 0, 2, 3, 5, 7, 64, 0, 1, 160, 441, 512, 999, 1, 0, 1024]
    sizes += [int(size) for size in rng.integers(0, 600, size=40)]
    chunks = [rng.uniform(-1.0, 1.0, size).astype(np.float32) for size in sizes]
    resampler = system_audio.StreamingResampler(src, dst)

    got = [resampler.process(chunk) for chunk in chunks]

    for mine, rust in zip(got, _rust_streaming_resample(chunks, src, dst), strict=True):
        assert mine.dtype == np.float32
        np.testing.assert_array_equal(mine, rust)
    assert sum(len(chunk) for chunk in got) == (sum(sizes) - 1) * dst // src + 1


def test_streaming_resampler_rejects_non_positive_rates():
    for src, dst in ((0, 16000), (16000, 0), (-48000, 16000)):
        with pytest.raises(ValueError):
            system_audio.StreamingResampler(src, dst)


def test_loopback_10_minutes_has_no_drift(monkeypatch):
    streams = []

    class FakeInputStream:
        def __init__(self, **kwargs):
            self.kwargs = kwargs
            streams.append(self)

        def start(self):
            pass

    monkeypatch.setattr(
        system_audio.sd, "query_devices",
        lambda *_args, **_kwargs: {
            "name": "Loopback", "max_input_channels": 2, "default_samplerate": 48000,
        },
    )
    monkeypatch.setattr(system_audio.sd, "InputStream", FakeInputStream)
    source = system_audio.LoopbackDeviceSource(7, 16000)
    delivered = []
    source.start(lambda chunk: delivered.append(len(chunk)))
    callback = streams[0].kwargs["callback"]
    frames = np.zeros((512, 2), dtype=np.float32)

    for _ in range(56_250):
        callback(frames, 512, None, None)

    assert streams[0].kwargs["samplerate"] == 48000
    assert sum(delivered) == 9_600_000
    assert 0 not in delivered


def test_screencapturekit_buffers_resample_without_drift(monkeypatch):
    fake_core_media = SimpleNamespace(
        CMSampleBufferGetDataBuffer=lambda sample_buffer: sample_buffer,
        CMBlockBufferGetDataLength=len,
        CMBlockBufferCopyDataBytes=lambda block, _offset, _length, _dest: (0, block),
    )
    monkeypatch.setitem(sys.modules, "CoreMedia", fake_core_media)
    source = object.__new__(system_audio.ScreenCaptureKitSource)
    source.sample_rate, source.capture_rate = 16000, 48000
    delivered = []
    source._callback = lambda chunk: delivered.append(len(chunk))
    source._resampler = system_audio.StreamingResampler(48000, 16000)
    buffer = np.zeros(512, dtype=np.float32).tobytes()

    for _ in range(5_625):
        source._on_sample_buffer(buffer)

    assert sum(delivered) == 960_000
    start_source = inspect.getsource(system_audio.ScreenCaptureKitSource.start)
    assert "StreamingResampler(self.capture_rate, self.sample_rate)" in start_source
