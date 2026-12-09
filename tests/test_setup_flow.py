from dataclasses import replace
from pathlib import Path
from types import SimpleNamespace

from localflow import setup_flow
from localflow.config import Config
from localflow.models import DownloadError, HardwareInfo
from localflow.setup_flow import SetupChoices


def test_initial_choices_use_hardware_recommendations_before_setup(monkeypatch):
    monkeypatch.setattr(setup_flow, "ollama_installed", lambda: True)
    choices = setup_flow.initial_choices(
        Config(),
        HardwareInfo("Linux", "x86_64", 3, False, 50),
    )

    assert choices.stt_id == "fw-tiny"
    assert choices.llm_id is None
    assert choices.hotkey == "alt_l"

    small = setup_flow.initial_choices(
        Config(), HardwareInfo("Linux", "x86_64", 4, False, 50),
    )
    assert (small.stt_id, small.llm_id, small.llm_fast_id) == ("fw-tiny", "qwen2.5:1.5b", "")


def test_first_run_choices_carry_the_recommended_fast_model(monkeypatch):
    # Kept in step with rust `first_run_choices_carry_the_recommended_fast_model`.
    monkeypatch.setattr(setup_flow, "ollama_installed", lambda: True)
    monkeypatch.setattr(setup_flow.platform, "system", lambda: "Linux")

    big = setup_flow.initial_choices(Config(), HardwareInfo("Linux", "x86_64", 16, False, 50))
    assert (big.llm_id, big.llm_fast_id) == ("llama3.2:3b", "qwen2.5:1.5b")
    mid = setup_flow.initial_choices(Config(), HardwareInfo("Linux", "x86_64", 8, False, 50))
    assert (mid.llm_id, mid.llm_fast_id) == ("qwen2.5:1.5b", "")
    cloud = setup_flow.initial_choices(
        Config(llm_provider="openai-compatible"), HardwareInfo("Linux", "x86_64", 16, False, 50),
    )
    assert cloud.llm_fast_id == ""
    again = setup_flow.initial_choices(
        Config(setup_version=1, llm_fast_model="my-fast"),
        HardwareInfo("Linux", "x86_64", 16, False, 50),
    )
    assert again.llm_fast_id == "my-fast"


def test_effective_fast_model_only_when_it_fits_the_primary():
    choices = SetupChoices(
        "fw-base", "llama3.2:3b", "", "alt_l", None, False, llm_fast_id="qwen2.5:1.5b",
    )
    assert setup_flow.effective_fast_model(choices) == "qwen2.5:1.5b"
    assert setup_flow.effective_fast_model(replace(choices, llm_id="qwen2.5:1.5b")) == ""
    assert setup_flow.effective_fast_model(replace(choices, llm_id=None)) == ""
    assert setup_flow.effective_fast_model(
        replace(choices, llm_provider="openai-compatible")
    ) == ""


class _FakeOllama:
    """`OllamaClient` for `ensure_fast_model`: `installed` and `pull`."""

    def __init__(self, models=(), error=None):
        self.models = list(models)
        self.error = error
        self.pulled = []

    def __call__(self, base_url):
        self.base_url = base_url
        return self

    def installed(self):
        if self.error:
            raise self.error
        return list(self.models)

    def pull(self, tag, on_progress, cancel=None):
        self.pulled.append(tag)
        self.models.append(tag)


def _apply_with(monkeypatch, current, client):
    written = []
    monkeypatch.setattr(setup_flow, "load_config", lambda: current)
    monkeypatch.setattr(
        setup_flow, "save_config", lambda config: written.append(config) or Path("config")
    )
    monkeypatch.setattr(setup_flow.platform, "system", lambda: "Linux")
    monkeypatch.setattr(setup_flow, "OllamaClient", client)
    setup_flow.apply(SetupChoices(
        "fw-base", "llama3.2:3b", "", "alt_l", None, False, llm_fast_id="qwen2.5:1.5b",
    ))
    return written[0]


def test_apply_pulls_a_new_fast_model_or_drops_it(monkeypatch):
    # Kept in step with rust `apply_pulls_a_new_fast_model_or_drops_it`.
    missing = _FakeOllama(["llama3.2:3b"])
    saved = _apply_with(monkeypatch, Config(), missing)
    assert missing.pulled == ["qwen2.5:1.5b"]
    assert (saved.llm_model, saved.llm_fast_model) == ("llama3.2:3b", "qwen2.5:1.5b")

    present = _FakeOllama(["llama3.2:3b", "qwen2.5:1.5b"])
    saved = _apply_with(monkeypatch, Config(), present)
    assert present.pulled == []
    assert saved.llm_fast_model == "qwen2.5:1.5b"

    offline = _FakeOllama(error=DownloadError("Could not list Ollama models"))
    saved = _apply_with(monkeypatch, Config(), offline)
    assert (saved.llm_model, saved.llm_fast_model) == ("llama3.2:3b", "")

    def never(_base_url):
        raise AssertionError("must not probe Ollama")

    saved = _apply_with(monkeypatch, Config(llm_fast_model="qwen2.5:1.5b"), never)
    assert saved.llm_fast_model == "qwen2.5:1.5b"


def test_initial_choices_reuse_existing_config_after_setup(monkeypatch):
    monkeypatch.setattr(setup_flow.platform, "system", lambda: "Linux")

    choices = setup_flow.initial_choices(
        Config(
            setup_version=1,
            model_size="small",
            stt_backend="faster-whisper",
            llm_model="qwen2.5:3b",
            input_device="Studio Mic",
            hotkey="f19",
            language="fr",
            paste_last_hotkey="<ctrl>+<shift>+v",
            command_hotkey="f18",
            polish_hotkey="f16",
            prompt_hotkey="f17",
            pause_media_while_dictating=True,
            max_recording_seconds=600,
        ),
        HardwareInfo("Linux", "x86_64", 16, False, 50),
    )

    assert (
        choices.stt_id,
        choices.llm_id,
        choices.input_device,
        choices.hotkey,
        choices.language,
        choices.start_on_login,
    ) == ("fw-small", "qwen2.5:3b", "Studio Mic", "f19", "fr", False)
    assert choices.paste_last_hotkey == "<ctrl>+<shift>+v"
    assert choices.command_hotkey == "f18"
    assert choices.polish_hotkey == "f16"
    assert choices.prompt_hotkey == "f17"
    assert choices.pause_media_while_dictating is True
    assert choices.max_recording_seconds == 600


def test_initial_choices_replaces_models_unavailable_on_current_hardware():
    choices = setup_flow.initial_choices(
        Config(setup_version=1, stt_backend="mlx", model_size="small"),
        HardwareInfo("Linux", "x86_64", 8, False, 50),
    )

    assert choices.stt_id == "fw-base"


def test_initial_choices_skips_ollama_recommendation_for_other_provider():
    choices = setup_flow.initial_choices(
        Config(llm_provider="openai-compatible"),
        HardwareInfo("Linux", "x86_64", 8, False, 50),
    )

    assert choices.llm_id is None
    assert choices.llm_provider == "openai-compatible"


def test_initial_choices_skips_ollama_default_when_not_installed(monkeypatch):
    monkeypatch.setattr(setup_flow, "ollama_installed", lambda: False)

    choices = setup_flow.initial_choices(
        Config(),
        HardwareInfo("Linux", "x86_64", 16, False, 50),
    )

    assert choices.llm_id is None


def test_initial_choices_uses_ollama_recommendation_when_installed(monkeypatch):
    monkeypatch.setattr(setup_flow, "ollama_installed", lambda: True)

    choices = setup_flow.initial_choices(
        Config(),
        HardwareInfo("Linux", "x86_64", 16, False, 50),
    )

    assert choices.llm_id == "llama3.2:3b"


def test_run_checks_reports_all_cross_platform_requirements(monkeypatch):
    monkeypatch.setattr(setup_flow.shutil, "which", lambda command: "/usr/bin/" + command)
    monkeypatch.setattr(setup_flow, "ollama_installed", lambda: True)
    monkeypatch.setattr(setup_flow.OllamaClient, "is_running", lambda _self: False)
    monkeypatch.setattr(setup_flow, "list_input_devices", lambda: ["USB mic"])
    monkeypatch.setattr(setup_flow.sys, "platform", "linux")

    checks = setup_flow.run_checks(Config())

    assert [check.key for check in checks] == [
        "ffmpeg", "ollama-installed", "ollama-running", "microphone-device",
    ]
    assert [check.ok for check in checks] == [True, True, False, True]
    assert checks[0].fix_url == "https://ffmpeg.org/download.html"


def test_run_checks_gives_a_platform_specific_ffmpeg_install_hint(monkeypatch):
    monkeypatch.setattr(setup_flow.shutil, "which", lambda _command: None)
    monkeypatch.setattr(setup_flow, "ollama_installed", lambda: False)
    monkeypatch.setattr(setup_flow.OllamaClient, "is_running", lambda _self: False)
    monkeypatch.setattr(setup_flow, "list_input_devices", list)
    monkeypatch.setattr(setup_flow, "_mac_permission_checks", list)
    cases = [
        ("darwin", "Not found — run: brew install ffmpeg",
         "https://formulae.brew.sh/formula/ffmpeg"),
        ("win32", "Not found — run: winget install Gyan.FFmpeg",
         "https://ffmpeg.org/download.html"),
        ("linux",
         "Not found — install it with your package manager (e.g. sudo apt install ffmpeg)",
         "https://ffmpeg.org/download.html"),
    ]
    for platform_name, detail, url in cases:
        monkeypatch.setattr(setup_flow, "sys", SimpleNamespace(platform=platform_name))

        ffmpeg = setup_flow.run_checks(Config())[0]

        assert ffmpeg == setup_flow.Check(
            "ffmpeg", "ffmpeg", False, detail, "Install ffmpeg", url,
        )


def test_run_checks_uses_provider_info_without_ollama_checks(monkeypatch):
    monkeypatch.setattr(setup_flow.shutil, "which", lambda _command: None)
    monkeypatch.setattr(
        setup_flow, "ollama_installed",
        lambda: (_ for _ in ()).throw(AssertionError("must not probe Ollama")),
    )
    monkeypatch.setattr(
        setup_flow.OllamaClient,
        "is_running",
        lambda _self: (_ for _ in ()).throw(AssertionError("must not probe Ollama")),
    )
    monkeypatch.setattr(setup_flow, "sys", SimpleNamespace(platform="darwin"))
    monkeypatch.setattr(setup_flow, "_mac_permission_checks", list)
    monkeypatch.setattr(setup_flow, "list_input_devices", list)

    checks = setup_flow.run_checks(
        Config(llm_provider="openai-compatible", llm_model="gpt-local")
    )

    assert [check.key for check in checks] == [
        "ffmpeg", "llm-provider", "microphone-device",
    ]
    assert checks[0].detail == "Not found — run: brew install ffmpeg"
    assert checks[1] == setup_flow.Check(
        "llm-provider", "Cleanup model", None,
        "Using openai-compatible (gpt-local)", "Open settings", "",
    )


def test_apply_writes_configuration_and_can_install_launchagent(tmp_path, monkeypatch):
    written = []
    monkeypatch.setattr(setup_flow, "load_config", Config)
    monkeypatch.setattr(
        setup_flow,
        "save_config",
        lambda config: written.append(config) or tmp_path / "config.toml",
    )
    installed = []
    monkeypatch.setattr(setup_flow.platform, "system", lambda: "Darwin")
    monkeypatch.setattr("localflow.launchagent.install", lambda: installed.append(True))
    choices = SetupChoices(
        "fw-small", "qwen2.5:3b", "USB mic", "f19", "en", True,
        cleanup_level="medium",
        pause_media_while_dictating=True,
        max_recording_seconds=600,
    )

    result = setup_flow.apply(choices)

    assert result == tmp_path / "config.toml"
    saved = written[0]
    assert saved.stt_backend == "faster-whisper"
    assert saved.model_size == "small"
    assert saved.llm_model == "qwen2.5:3b"
    assert saved.cleanup_enabled is True
    assert saved.input_device == "USB mic"
    assert saved.hotkey == "f19"
    assert saved.language == "en"
    assert saved.setup_version == 1
    assert saved.cleanup_level == "medium"
    assert saved.paste_last_hotkey == Config().paste_last_hotkey
    assert saved.command_hotkey == "alt_r"
    assert saved.pause_media_while_dictating is True
    assert saved.max_recording_seconds == 600
    assert installed == [True]


def test_apply_uninstalls_launchagent_when_startup_is_disabled(monkeypatch, tmp_path):
    monkeypatch.setattr(setup_flow, "load_config", Config)
    monkeypatch.setattr(
        setup_flow, "save_config", lambda _config: tmp_path / "config.toml"
    )
    monkeypatch.setattr(setup_flow.platform, "system", lambda: "Darwin")
    monkeypatch.setattr(
        "localflow.launchagent.status", lambda: "loaded, not running"
    )
    uninstalled = []
    monkeypatch.setattr(
        "localflow.launchagent.uninstall", lambda: uninstalled.append(True)
    )

    setup_flow.apply(SetupChoices("fw-base", None, "", "alt_l", None, False))

    assert uninstalled == [True]


def test_apply_does_not_uninstall_missing_launchagent(monkeypatch, tmp_path):
    monkeypatch.setattr(setup_flow, "load_config", Config)
    monkeypatch.setattr(
        setup_flow, "save_config", lambda _config: tmp_path / "config.toml"
    )
    monkeypatch.setattr(setup_flow.platform, "system", lambda: "Darwin")
    monkeypatch.setattr("localflow.launchagent.status", lambda: "not installed")
    uninstalled = []
    monkeypatch.setattr(
        "localflow.launchagent.uninstall", lambda: uninstalled.append(True)
    )

    setup_flow.apply(SetupChoices("fw-base", None, "", "alt_l", None, False))

    assert uninstalled == []


def test_apply_disables_cleanup_when_no_model_is_selected(monkeypatch):
    written = []
    monkeypatch.setattr(setup_flow, "load_config", Config)
    monkeypatch.setattr(
        setup_flow, "save_config", lambda config: written.append(config) or Path("config")
    )
    monkeypatch.setattr(setup_flow.platform, "system", lambda: "Linux")

    setup_flow.apply(SetupChoices("fw-base", None, "", "alt_l", None, False))

    assert written[0].cleanup_enabled is False
    assert written[0].llm_model == Config().llm_model
    assert written[0].language is None


def test_apply_keeps_non_ollama_provider_configuration(monkeypatch):
    current = Config(
        llm_provider="openai-compatible",
        llm_base_url="https://example.test/v1",
        llm_model="configured-model",
    )
    written = []
    monkeypatch.setattr(setup_flow, "load_config", lambda: current)
    monkeypatch.setattr(
        setup_flow, "save_config", lambda config: written.append(config) or Path("config")
    )
    monkeypatch.setattr(setup_flow.platform, "system", lambda: "Linux")

    setup_flow.apply(
        SetupChoices(
            "fw-base", None, "", "alt_l", None, False,
            llm_provider="openai-compatible",
        )
    )

    assert written[0].llm_provider == "openai-compatible"
    assert written[0].llm_base_url == "https://example.test/v1"
    assert written[0].llm_model == "configured-model"
    assert written[0].cleanup_enabled is True


def test_try_dictation_records_and_transcribes(monkeypatch):
    calls = []

    class FakeRecorder:
        def __init__(self, sample_rate, device):
            calls.append(("init", sample_rate, device))

        def start(self):
            calls.append(("start",))

        def stop(self):
            calls.append(("stop",))
            return "audio"

    monkeypatch.setattr(setup_flow, "Recorder", FakeRecorder)

    class Transcriber:
        def transcribe(self, audio, *, prompt=None):
            calls.append(("transcribe", audio))
            return "hello"

    assert setup_flow.try_dictation(0, "USB mic", Transcriber()) == "hello"
    assert calls == [
        ("init", 16000, "USB mic"), ("start",), ("stop",), ("transcribe", "audio"),
    ]
