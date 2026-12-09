import requests

from localflow.providers.base import Health, ModelInfo, ProviderError

_QUOTES = "\"'"
# How long Ollama keeps the model loaded after a request (rust
# `ollama::KEEP_ALIVE`, `warmup::WARM_KEEP_ALIVE`).
KEEP_ALIVE = "30m"


def _rejects_think(response) -> bool:
    """An older Ollama's 400 for the unknown `think` field."""
    if getattr(response, "status_code", None) != 400:
        return False
    try:
        return "think" in str(response.text).lower()
    except Exception:
        return False


def _unwrap_quotes(text: str) -> str:
    """Strip whitespace and at most one ASCII quote pair wrapping the whole reply.

    Quotes that belong to the text (a closing quotation, a trailing
    apostrophe) stay: nothing is removed when the same quote character also
    appears inside. Keep in step with rust/lf-providers/src/ollama.rs.
    """
    text = text.strip()
    if (
        len(text) >= 2
        and text[0] == text[-1]
        and text[0] in _QUOTES
        and text[0] not in text[1:-1]
    ):
        return text[1:-1].strip()
    return text


class OllamaLLM:
    id = "ollama"
    offline = True

    def __init__(
        self,
        base_url: str,
        model: str,
        timeout: int = 120,
        num_ctx: int = 8192,
    ) -> None:
        self.base_url = base_url.rstrip("/")
        self.model = model
        self.timeout = timeout
        self.num_ctx = num_ctx
        # One keep-alive HTTP connection pool for every request of this client.
        self._session = requests.Session()

    def generate_body(
        self, system: str, user: str, max_tokens: int | None = None
    ) -> dict:
        """The `/api/generate` body (rust `OllamaLlm::generate_body`).

        The system prompt and text stay one combined `prompt`; small models
        follow it better than a separate `system` field.
        """
        return {
            "model": self.model,
            "prompt": f"{system}\n\n{user}" if system else user,
            "options": {
                "num_ctx": self.num_ctx,
                "num_predict": max_tokens if max_tokens is not None else -1,
                "temperature": 0,
            },
            "stream": False,
            "keep_alive": KEEP_ALIVE,
            "think": False,
        }

    def _generate(self, body: dict):
        """POST `body`; an Ollama too old for `think` answers 400 naming it,
        then the request is sent once more without it."""
        url = f"{self.base_url}/api/generate"
        response = self._session.post(url, json=body, timeout=self.timeout)
        if "think" in body and _rejects_think(response):
            body = {key: value for key, value in body.items() if key != "think"}
            response = self._session.post(url, json=body, timeout=self.timeout)
        response.raise_for_status()
        return response

    def warm_up(self, keep_alive: str = KEEP_ALIVE) -> bool:
        """Load the model into memory without generating (rust `warm_up`).

        Uses the cleanup `num_ctx` so the real request does not reload the
        runner. Returns whether Ollama accepted the request.
        """
        if not self.model.strip():
            return False
        try:
            self._session.post(
                f"{self.base_url}/api/generate",
                json={
                    "model": self.model,
                    "prompt": "",
                    "options": {"num_ctx": self.num_ctx},
                    "stream": False,
                    "keep_alive": keep_alive,
                },
                timeout=self.timeout,
            ).raise_for_status()
            return True
        except Exception:
            return False

    def complete(
        self, system: str, user: str, *, max_tokens: int | None = None
    ) -> str:
        try:
            response = self._generate(self.generate_body(system, user, max_tokens))
            text = _unwrap_quotes(response.json().get("response", ""))
            if not text:
                raise ProviderError("Ollama returned an empty response")
            return text
        except ProviderError:
            raise
        except Exception as exc:
            raise ProviderError(f"Ollama completion failed: {exc}") from exc

    def list_models(self) -> list[ModelInfo]:
        try:
            response = requests.get(
                f"{self.base_url}/api/tags",
                timeout=self.timeout,
            )
            response.raise_for_status()
            models = response.json().get("models", [])
            return [
                ModelInfo(id=model["name"], label=model["name"], installed=True)
                for model in models
            ]
        except Exception as exc:
            raise ProviderError(f"Ollama model listing failed: {exc}") from exc

    def healthcheck(self) -> Health:
        try:
            response = requests.get(f"{self.base_url}/api/tags", timeout=3)
            response.raise_for_status()
            return Health(ok=True)
        except Exception as exc:
            return Health(ok=False, detail=str(exc))
