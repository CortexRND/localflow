import requests

from localflow.providers.base import Health, ModelInfo, ProviderError

_QUOTES = "\"'"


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

    def complete(
        self, system: str, user: str, *, max_tokens: int | None = None
    ) -> str:
        try:
            prompt = f"{system}\n\n{user}" if system else user
            response = requests.post(
                f"{self.base_url}/api/generate",
                json={
                    "model": self.model,
                    "prompt": prompt,
                    "options": {
                        "num_ctx": self.num_ctx,
                        "num_predict": max_tokens if max_tokens is not None else -1,
                    },
                    "stream": False,
                },
                timeout=self.timeout,
            )
            response.raise_for_status()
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
