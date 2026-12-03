from collections.abc import Callable

import requests

from localflow.providers.base import Health, ModelInfo, ProviderError


class OpenAICompatLLM:
    id = "openai-compatible"
    offline = False
    # Set by the factory: the key is then read again for every request, so a
    # removed or revoked key stops being sent at once. `api_key` stays the value
    # read at construction; without a source it is what is sent.
    api_key_source: Callable[[], str] | None = None

    def __init__(
        self,
        base_url: str,
        model: str,
        api_key: str = "",
        timeout: int = 120,
        temperature: float | None = None,
    ) -> None:
        self.base_url = base_url.rstrip("/")
        self.model = model
        self.api_key = api_key
        self.timeout = timeout
        self.temperature = temperature

    def _current_key(self) -> str:
        source = self.api_key_source
        if source is not None:
            return source() or ""
        return self.api_key or ""

    def complete(
        self, system: str, user: str, *, max_tokens: int | None = None
    ) -> str:
        body = {
            "model": self.model,
            "messages": [
                {"role": "system", "content": system},
                {"role": "user", "content": user},
            ],
        }
        if max_tokens is not None:
            body["max_tokens"] = max_tokens
        if self.temperature is not None:
            body["temperature"] = self.temperature
        try:
            headers = {"Content-Type": "application/json"}
            key = self._current_key()
            if key:
                headers["Authorization"] = f"Bearer {key}"
            response = requests.post(
                f"{self.base_url}/chat/completions",
                headers=headers,
                json=body,
                timeout=self.timeout,
            )
            response.raise_for_status()
            text = response.json()["choices"][0]["message"]["content"].strip()
            if not text:
                raise ProviderError("OpenAI-compatible provider returned an empty response")
            return text
        except ProviderError:
            raise
        except Exception as exc:
            raise ProviderError(f"OpenAI-compatible completion failed: {exc}") from exc

    def list_models(self) -> list[ModelInfo]:
        try:
            headers = {}
            key = self._current_key()
            if key:
                headers["Authorization"] = f"Bearer {key}"
            response = requests.get(
                f"{self.base_url}/models",
                headers=headers,
                timeout=self.timeout,
            )
            response.raise_for_status()
            return [
                ModelInfo(id=model["id"], label=model.get("id", ""))
                for model in response.json().get("data", [])
            ]
        except Exception as exc:
            raise ProviderError(f"OpenAI-compatible model listing failed: {exc}") from exc

    def healthcheck(self) -> Health:
        try:
            self.list_models()
            return Health(ok=True)
        except Exception as exc:
            return Health(ok=False, detail=str(exc))
