import sys
from types import ModuleType, SimpleNamespace

import numpy as np
import pytest
import requests

from localflow.cleanup import Cleaner, cleanup_max_tokens
from localflow.config import Config
from localflow.providers.base import (
    LLMProvider,
    ModelInfo,
    ProviderError,
    STTProvider,
)
from localflow.providers.factory import build_fast_llm, build_llm
from localflow.providers.llm_ollama import OllamaLLM
from localflow.providers.llm_openai_compat import OpenAICompatLLM
from localflow.providers.registry import (
    list_llm_ids,
    list_stt_ids,
    llm_provider_class,
    stt_provider_class,
)
from localflow.providers.stt_faster_whisper import FasterWhisperSTT
from localflow.providers.stt_mlx_whisper import MlxWhisperSTT
from localflow.providers.stt_parakeet import ParakeetSTT
from localflow.stt import Transcriber
from localflow.workprompts import WorkPromptGenerator


class FakeResponse:
    def __init__(self, payload, status=200, text=""):
        self.payload = payload
        self.status = status
        self.status_code = status
        self.text = text

    def raise_for_status(self):
        if self.status >= 400:
            raise requests.HTTPError(f"status {self.status}")

    def json(self):
        return self.payload


def test_registry_resolves_builtins_and_lists_ids():
    assert stt_provider_class("faster-whisper") is FasterWhisperSTT
    assert llm_provider_class("ollama") is OllamaLLM
    assert set(list_stt_ids()) >= {"faster-whisper", "mlx-whisper", "parakeet"}
    assert set(list_llm_ids()) >= {"ollama", "openai-compatible"}


def test_registry_unknown_id_lists_valid_ids():
    with pytest.raises(KeyError) as stt_error:
        stt_provider_class("missing")
    assert all(
        provider_id in str(stt_error.value)
        for provider_id in ("faster-whisper", "mlx-whisper", "parakeet")
    )

    with pytest.raises(KeyError) as llm_error:
        llm_provider_class("missing")
    assert all(
        provider_id in str(llm_error.value)
        for provider_id in ("ollama", "openai-compatible")
    )


def test_registry_discovers_entry_point(monkeypatch):
    provider = type("FakeSTT", (), {})
    entry_point = SimpleNamespace(name="fake", load=lambda: provider)
    monkeypatch.setattr(
        "importlib.metadata.entry_points",
        lambda *, group: [entry_point] if group == "localflow.stt_providers" else [],
    )

    assert stt_provider_class("fake") is provider
    assert "fake" in list_stt_ids()


def test_transcriber_discovers_entry_point_backend(monkeypatch):
    class FakeProvider:
        def load(self, model, language, device="auto"):
            assert (model, language, device) == ("x", None, "auto")

        def transcribe(self, audio, *, prompt=None):
            return ""

    entry_point = SimpleNamespace(name="fake", load=lambda: FakeProvider)
    monkeypatch.setattr(
        "importlib.metadata.entry_points",
        lambda *, group: [entry_point] if group == "localflow.stt_providers" else [],
    )

    transcriber = Transcriber("x", None, backend="fake")

    assert isinstance(transcriber.provider, FakeProvider)
    assert transcriber.backend == "fake"


def test_transcriber_forwards_stt_device_to_entry_point(monkeypatch):
    seen = []

    class FakeProvider:
        def load(self, model, language, device="auto"):
            seen.append((model, language, device))

        def transcribe(self, audio, *, prompt=None):
            return ""

    entry_point = SimpleNamespace(name="fake", load=lambda: FakeProvider)
    monkeypatch.setattr(
        "importlib.metadata.entry_points",
        lambda *, group: [entry_point] if group == "localflow.stt_providers" else [],
    )

    Transcriber("x", None, backend="fake", device="cuda")

    assert seen == [("x", None, "cuda")]


def test_transcriber_auto_cpu_skips_mlx(monkeypatch):
    calls = []

    def fail_mlx(*args, **kwargs):
        raise AssertionError("MLX should not load for an explicit CPU device")

    monkeypatch.setattr(MlxWhisperSTT, "load", fail_mlx)
    monkeypatch.setattr(
        FasterWhisperSTT,
        "load",
        lambda self, model, language, device="auto": calls.append(
            (model, language, device)
        ),
    )

    transcriber = Transcriber("small", None, backend="auto", device="cpu")

    assert transcriber.backend == "faster-whisper"
    assert calls == [("small", None, "cpu")]


@pytest.mark.parametrize(
    ("backend", "message"),
    (("mlx", "mlx"), ("mlx-whisper", "mlx-whisper"), ("parakeet", "parakeet")),
)
def test_transcriber_rejects_unsupported_accelerator(backend, message):
    with pytest.raises(ValueError, match=f"{message} does not support device"):
        Transcriber("small", None, backend=backend, device="cpu")


def test_mlx_and_parakeet_providers_reject_explicit_device():
    with pytest.raises(ValueError, match="mlx-whisper does not support device"):
        MlxWhisperSTT().load("small", None, device="cpu")
    with pytest.raises(ValueError, match="parakeet does not support device"):
        ParakeetSTT().load("small", None, device="cpu")


def test_faster_whisper_uses_cuda_device(monkeypatch):
    calls = []

    class WhisperModel:
        def __init__(self, *args, **kwargs):
            calls.append((args, kwargs))

        def transcribe(self, audio, initial_prompt=None):
            return [], None

    module = ModuleType("faster_whisper")
    module.WhisperModel = WhisperModel
    monkeypatch.setitem(sys.modules, "faster_whisper", module)

    FasterWhisperSTT().load("small", "en", device="cuda")

    assert calls == [
        (("small",), {"device": "cuda", "compute_type": "float16"})
    ]


def _session_posts(monkeypatch, *responses):
    """Answer `requests.Session.post` with `responses` in order; return the calls."""
    calls = []
    pending = list(responses)

    def post(session, url, **kwargs):
        calls.append((session, url, kwargs))
        return pending.pop(0) if len(pending) > 1 else pending[0]

    monkeypatch.setattr("requests.Session.post", post)
    return calls


def test_ollama_complete_payload_and_quote_stripping(monkeypatch):
    calls = _session_posts(monkeypatch, FakeResponse({"response": '  "Cleaned text"  '}))
    llm = OllamaLLM("http://ollama/", "llama", timeout=17, num_ctx=4096)

    assert llm.complete("System", "User") == "Cleaned text"
    assert [(url, kwargs) for _session, url, kwargs in calls] == [
        (
            "http://ollama/api/generate",
            {
                "json": {
                    "model": "llama",
                    "prompt": "System\n\nUser",
                    "options": {"num_ctx": 4096, "num_predict": -1, "temperature": 0},
                    "stream": False,
                    "keep_alive": "30m",
                    "think": False,
                },
                "timeout": 17,
            },
        )
    ]


def test_ollama_reuses_one_session_across_calls(monkeypatch):
    calls = _session_posts(monkeypatch, FakeResponse({"response": "ok"}))
    llm = OllamaLLM("http://ollama", "llama")

    llm.complete("s", "one", max_tokens=70)
    llm.complete("s", "two")

    assert calls[0][0] is calls[1][0] is llm._session
    assert calls[0][2]["json"]["options"]["num_predict"] == 70
    assert calls[1][2]["json"]["options"]["num_predict"] == -1


def test_ollama_retries_once_without_think_for_an_older_ollama(monkeypatch):
    calls = _session_posts(
        monkeypatch,
        FakeResponse({}, status=400, text='{"error":"invalid option provided: think"}'),
        FakeResponse({"response": "ok"}),
    )

    assert OllamaLLM("http://ollama", "llama").complete("s", "t", max_tokens=70) == "ok"
    assert len(calls) == 2
    assert calls[0][2]["json"]["think"] is False
    retry = calls[1][2]["json"]
    assert "think" not in retry
    assert retry["keep_alive"] == "30m"
    assert retry["options"] == {"num_ctx": 8192, "num_predict": 70, "temperature": 0}


def test_ollama_does_not_retry_other_bad_requests(monkeypatch):
    calls = _session_posts(
        monkeypatch,
        FakeResponse({}, status=400, text='{"error":"model is required"}'),
        FakeResponse({"response": "unused"}),
    )

    with pytest.raises(ProviderError, match="status 400"):
        OllamaLLM("http://ollama", "llama").complete("s", "t")
    assert len(calls) == 1


def test_ollama_warm_up_loads_the_model_with_the_cleanup_context(monkeypatch):
    calls = _session_posts(monkeypatch, FakeResponse({"response": ""}))
    llm = OllamaLLM("http://ollama/", "llama3.2:3b", timeout=5, num_ctx=2048)

    assert llm.warm_up() is True
    assert [(url, kwargs) for _session, url, kwargs in calls] == [
        (
            "http://ollama/api/generate",
            {
                "json": {
                    "model": "llama3.2:3b",
                    "prompt": "",
                    "options": {"num_ctx": 2048},
                    "stream": False,
                    "keep_alive": "30m",
                },
                "timeout": 5,
            },
        )
    ]
    assert llm.warm_up("5m") is True
    assert calls[1][2]["json"]["keep_alive"] == "5m"


def test_ollama_warm_up_reports_failures_and_needs_a_model(monkeypatch):
    calls = _session_posts(monkeypatch, FakeResponse({}, status=500))

    assert OllamaLLM("http://ollama", "llama").warm_up() is False
    assert OllamaLLM("http://ollama", "  ").warm_up() is False
    assert len(calls) == 1


def test_ollama_empty_system_uses_raw_user_prompt(monkeypatch):
    calls = _session_posts(monkeypatch, FakeResponse({"response": "result"}))

    OllamaLLM("http://ollama", "llama").complete("", "raw prompt")

    assert calls[0][2]["json"]["prompt"] == "raw prompt"


@pytest.mark.parametrize(
    "response",
    [FakeResponse({"response": "  "}), FakeResponse({}, status=500)],
)
def test_ollama_complete_errors(monkeypatch, response):
    _session_posts(monkeypatch, response)

    with pytest.raises(ProviderError):
        OllamaLLM("http://ollama", "llama").complete("", "text")


def test_ollama_list_models(monkeypatch):
    monkeypatch.setattr(
        "requests.get",
        lambda *args, **kwargs: FakeResponse(
            {"models": [{"name": "llama3"}, {"name": "qwen"}]}
        ),
    )

    assert OllamaLLM("http://ollama", "llama").list_models() == [
        ModelInfo(id="llama3", label="llama3", installed=True),
        ModelInfo(id="qwen", label="qwen", installed=True),
    ]


def test_openai_compat_complete_and_bearer(monkeypatch):
    calls = []

    def post(url, **kwargs):
        calls.append((url, kwargs))
        return FakeResponse({"choices": [{"message": {"content": " result "}}]})

    monkeypatch.setattr("requests.post", post)
    llm = OpenAICompatLLM(
        "https://example/v1/", "model", api_key="secret", temperature=0.3
    )

    assert llm.complete("system", "user", max_tokens=123) == "result"
    url, kwargs = calls[0]
    assert url == "https://example/v1/chat/completions"
    assert kwargs["headers"]["Authorization"] == "Bearer secret"
    assert kwargs["json"] == {
        "model": "model",
        "messages": [
            {"role": "system", "content": "system"},
            {"role": "user", "content": "user"},
        ],
        "max_tokens": 123,
        "temperature": 0.3,
    }

    calls.clear()
    OpenAICompatLLM("https://example/v1", "model").complete("s", "u")
    assert "Authorization" not in calls[0][1]["headers"]
    assert "max_tokens" not in calls[0][1]["json"]


def test_openai_compat_list_models(monkeypatch):
    monkeypatch.setattr(
        "requests.get",
        lambda *args, **kwargs: FakeResponse(
            {"data": [{"id": "model-a"}, {"id": "model-b"}]}
        ),
    )

    models = OpenAICompatLLM("https://example/v1", "model").list_models()
    assert [model.id for model in models] == ["model-a", "model-b"]


class FakeLLM:
    id = "fake"
    offline = True

    def __init__(self, result="cleaned", error=None):
        self.result = result
        self.error = error
        self.calls = []

    def complete(self, system, user, *, max_tokens=None):
        self.calls.append((system, user, max_tokens))
        if self.error:
            raise self.error
        return self.result

    def list_models(self):
        return []

    def healthcheck(self):
        return None


def test_cleaner_uses_provider_and_preserves_fallback():
    llm = FakeLLM()
    assert Cleaner(llm).clean("um hello") == "cleaned"
    assert llm.calls[0][1] == "Text:\num hello"
    assert isinstance(llm, LLMProvider)

    assert Cleaner(FakeLLM(error=RuntimeError("failed"))).clean("input") == "input"
    assert Cleaner(FakeLLM(result="")).clean("input") == "input"


def test_cleanup_max_tokens_is_bounded():
    # The vectors shared with rust `max_tokens_is_bounded_by_the_utf8_length`.
    assert cleanup_max_tokens("") == 64
    assert cleanup_max_tokens("a") == 65
    assert cleanup_max_tokens("hello world") == 70  # 11 bytes -> 4 -> 6 + 64
    assert cleanup_max_tokens("日本語") == 68  # 9 bytes -> 3 -> 4 + 64
    assert cleanup_max_tokens("x" * 3000) == 1564  # 1000 -> 1500 + 64

    ollama = FakeLLM(result="Hello, world.")
    ollama.id = "ollama"
    Cleaner(ollama).clean("hello world")
    Cleaner(ollama).clean("hello world", level="medium", style="casual")
    assert [call[2] for call in ollama.calls] == [70, 70]

    cloud = FakeLLM(result="Hello, world.")
    cloud.id = "openai"
    Cleaner(cloud).clean("hello world")
    assert [call[2] for call in cloud.calls] == [None]


@pytest.mark.parametrize("fast_model", ["", "  ", "  fast-model  "])
def test_only_light_cleanup_uses_fast_model(monkeypatch, fast_model):
    calls = []

    def post(_session, url, *, json, timeout):
        calls.append((url, json["model"], timeout))
        return FakeResponse({"response": "cleaned"})

    monkeypatch.setattr(requests.Session, "post", post)
    config = Config(
        llm_base_url="http://localhost:1234", llm_model="main-model",
        llm_fast_model=fast_model, cleanup_timeout=17,
    )
    cleaner = Cleaner(build_llm(config), build_fast_llm(config))
    assert cleaner.clean("light cleanup") == "cleaned"
    assert cleaner.clean("medium cleanup", level="medium") == "cleaned"
    assert cleaner.clean("no cleanup", level="none") == "no cleanup"
    assert calls == [
        ("http://localhost:1234/api/generate", fast_model.strip() or "main-model", 17),
        ("http://localhost:1234/api/generate", "main-model", 17),
    ]


def test_work_prompt_generator_without_provider_is_unavailable():
    generator = WorkPromptGenerator(None)

    assert generator.available is False
    assert generator.generate("notes") == ""


def test_transcriber_faster_whisper_provider(monkeypatch):
    class WhisperModel:
        def __init__(self, model, device, compute_type):
            assert (model, device, compute_type) == ("tiny", "cpu", "int8")

        def transcribe(self, audio, language, vad_filter, initial_prompt=None):
            assert language == "en"
            assert vad_filter is True
            return (
                [SimpleNamespace(text=" first "), SimpleNamespace(text="second ")],
                None,
            )

    module = ModuleType("faster_whisper")
    module.WhisperModel = WhisperModel
    monkeypatch.setitem(sys.modules, "faster_whisper", module)

    transcriber = Transcriber(model_size="tiny", language="en", backend="faster-whisper")
    assert isinstance(transcriber.provider, FasterWhisperSTT)
    assert isinstance(transcriber.provider, STTProvider)
    assert transcriber.transcribe(np.zeros(10, dtype=np.float32)) == "first second"


def test_faster_whisper_passes_initial_prompt_and_supported_hotwords(monkeypatch):
    calls = []

    class WhisperModel:
        def __init__(self, *_args, **_kwargs):
            pass

        def transcribe(
            self,
            audio,
            language=None,
            vad_filter=False,
            initial_prompt=None,
            hotwords=None,
        ):
            calls.append((language, vad_filter, initial_prompt, hotwords))
            return ([SimpleNamespace(text="result")], None)

    module = ModuleType("faster_whisper")
    module.WhisperModel = WhisperModel
    monkeypatch.setitem(sys.modules, "faster_whisper", module)

    transcriber = Transcriber(backend="faster-whisper")
    assert transcriber.transcribe(
        np.zeros(10, dtype=np.float32), prompt="Vocabulary: Ada."
    ) == "result"
    assert calls == [(None, True, "Vocabulary: Ada.", "Vocabulary: Ada.")]


def test_faster_whisper_omits_unsupported_hotwords(monkeypatch):
    calls = []

    class WhisperModel:
        def __init__(self, *_args, **_kwargs):
            pass

        def transcribe(
            self, audio, language=None, vad_filter=False, initial_prompt=None
        ):
            calls.append((language, vad_filter, initial_prompt))
            return ([SimpleNamespace(text="result")], None)

    module = ModuleType("faster_whisper")
    module.WhisperModel = WhisperModel
    monkeypatch.setitem(sys.modules, "faster_whisper", module)

    transcriber = Transcriber(backend="faster-whisper")
    transcriber.transcribe(np.zeros(10, dtype=np.float32), prompt="terms")

    assert calls == [(None, True, "terms")]


def test_mlx_whisper_receives_initial_prompt():
    calls = []
    provider = MlxWhisperSTT()
    provider._mlx = SimpleNamespace(
        transcribe=lambda _audio, **options: calls.append(options)
        or {"text": "result"}
    )
    provider._mlx_repo = "repo"
    provider.language = "en"

    assert provider.transcribe(
        np.zeros(10, dtype=np.float32), prompt="Vocabulary: Ada."
    ) == "result"
    assert calls == [
        {
            "path_or_hf_repo": "repo",
            "language": "en",
            "initial_prompt": "Vocabulary: Ada.",
        }
    ]


def test_builtin_stt_providers_satisfy_protocol():
    assert isinstance(FasterWhisperSTT(), STTProvider)
    assert isinstance(MlxWhisperSTT(), STTProvider)
    assert isinstance(ParakeetSTT(), STTProvider)
