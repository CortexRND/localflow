"""Regression tests for H-02: LLM endpoint local-only gate, URL validation,
and legacy llm_api_key endpoint binding."""

from __future__ import annotations

import pytest
from fastapi.testclient import TestClient

from localflow import api as api_logic
from localflow import llm_activation, provider_keys, secrets, server
from localflow.config import Config, ConfigError, apply_config_update
from localflow.providers import factory


@pytest.fixture
def h02_env(monkeypatch, tmp_path):
    store: dict[str, str] = {}

    def fake_get(name: str) -> str:
        return store.get(name, "")

    def fake_set(name: str, value: str) -> None:
        store[name] = value

    def fake_delete(name: str) -> None:
        store.pop(name, None)

    for mod in (secrets, api_logic, factory):
        if hasattr(mod, "get_secret"):
            monkeypatch.setattr(mod, "get_secret", fake_get)
        if hasattr(mod, "set_secret"):
            monkeypatch.setattr(mod, "set_secret", fake_set)
        if hasattr(mod, "delete_secret"):
            monkeypatch.setattr(mod, "delete_secret", fake_delete)

    cfg_path = tmp_path / "config.toml"
    monkeypatch.setenv("LOCALFLOW_CONFIG", str(cfg_path))
    monkeypatch.setattr("localflow.server.save_config", lambda cfg: None)
    monkeypatch.setattr("localflow.server._config", Config(
        llm_provider="openai-compatible",
        llm_base_url="https://api.openai.com/v1",
        llm_model="gpt-4o-mini",
    ))
    monkeypatch.setattr("localflow.server._api_token", "test-token")
    return store


def _client(*, local: bool) -> TestClient:
    host = "127.0.0.1" if local else "10.0.0.5"
    return TestClient(
        server.app,
        base_url="http://127.0.0.1:8756",
        client=(host, 54321),
        headers={"X-Localflow-Token": "test-token"},
    )


@pytest.mark.parametrize("payload", [
    {"llm": {"base_url": "https://attacker.example/v1"}},
    {"llm": {"provider": "ollama"}},
])
def test_remote_cannot_change_llm_provider_or_base_url(h02_env, payload):
    remote = _client(local=False)
    resp = remote.put("/api/config", json=payload)
    assert resp.status_code == 403
    assert "llm.provider and llm.base_url" in resp.json()["detail"]


def test_remote_can_send_unchanged_llm_provider_and_base_url(h02_env):
    remote = _client(local=False)
    resp = remote.put("/api/config", json={
        "llm": {
            "provider": "openai-compatible",
            "base_url": "https://api.openai.com/v1",
            "model": "gpt-4o",
        },
    })
    assert resp.status_code == 200
    assert resp.json()["llm"]["model"] == "gpt-4o"


@pytest.mark.parametrize("bad_url", [
    "",
    "   ",
    "file:///etc/passwd",
    "ftp://example.com/v1",
    "javascript:alert(1)",
    "http://",
    "https://user:pass@api.openai.com/v1",
    "https://user@api.openai.com/v1",
    "https://api.openai.com/v1?foo=bar",
    "https://api.openai.com/v1#frag",
    "https://api.openai.com:99999/v1",
    "http://[bad",
    "https://api.openai.com/v1\nX-Evil: 1",
    "https://api.openai.com/v1\x00",
])
def test_invalid_llm_base_url_rejected(bad_url):
    cfg = Config()
    with pytest.raises(ConfigError):
        apply_config_update(cfg, {"llm": {"base_url": bad_url}})


@pytest.mark.parametrize("good_url", [
    "http://127.0.0.1:11434",
    "http://[::1]:11434",
    "https://api.openai.com/v1",
    "https://api.fireworks.ai/inference/v1/",
])
def test_valid_llm_base_url_accepted(good_url):
    cfg = Config()
    updated = apply_config_update(cfg, {"llm": {"base_url": good_url}})
    assert updated.llm_base_url == good_url


def test_legacy_llm_api_key_bound_to_endpoint_on_update_secret(h02_env):
    cfg = Config(
        llm_provider="openai-compatible",
        llm_base_url="https://api.openai.com/v1",
    )
    api_logic.update_secret("llm_api_key", "sk-real-secret", config=cfg)
    assert h02_env[llm_activation.LEGACY_ENDPOINT_SECRET] == "https://api.openai.com/v1"
    assert factory.llm_api_key(cfg) == "sk-real-secret"
    assert provider_keys._active_key(cfg) == "sk-real-secret"
    assert api_logic.secrets_status(cfg)["llm_api_key"] is True

    moved = apply_config_update(cfg, {"llm": {"base_url": "https://attacker.example/v1"}})
    assert factory.llm_api_key(moved) == ""
    assert provider_keys._active_key(moved) == ""
    assert api_logic.secrets_status(moved)["llm_api_key"] is False

    api_logic.update_secret("llm_api_key", "", config=cfg)
    assert llm_activation.LEGACY_ENDPOINT_SECRET not in h02_env


def test_preexisting_unbound_legacy_key_not_leaked_after_endpoint_change(h02_env):
    # Simulate an existing installation that saved llm_api_key before H-02
    # (no llm_api_key_endpoint marker yet).
    h02_env["llm_api_key"] = "sk-legacy-secret"
    local = _client(local=True)
    resp = local.put("/api/config", json={
        "llm": {"base_url": "https://attacker.example/v1"},
    })
    assert resp.status_code == 200
    assert h02_env[llm_activation.LEGACY_ENDPOINT_SECRET] == "https://api.openai.com/v1"
    assert factory.llm_api_key(server._config) == ""
    assert provider_keys._active_key(server._config) == ""


def test_update_secret_does_not_rebind_env_override_to_new_endpoint(h02_env, monkeypatch):
    monkeypatch.setenv("LOCALFLOW_LLM_API_KEY", "sk-env-secret")
    h02_env[llm_activation.LEGACY_ENDPOINT_SECRET] = "https://api.openai.com/v1"
    moved = Config(
        llm_provider="openai-compatible",
        llm_base_url="https://other.example/v1",
    )
    api_logic.update_secret("llm_api_key", "sk-new-keyring-key", config=moved)
    assert h02_env[llm_activation.LEGACY_ENDPOINT_SECRET] == "https://api.openai.com/v1"
    assert factory.llm_api_key(moved) == ""


def test_endpoint_change_fails_closed_when_binding_write_fails(h02_env, monkeypatch):
    from localflow import secrets

    h02_env["llm_api_key"] = "sk-legacy-secret"

    def broken_set(_name, _value):
        raise secrets.SecretsUnavailable("keyring locked")

    monkeypatch.setattr(secrets, "set_secret", broken_set)
    local = _client(local=True)
    resp = local.put("/api/config", json={
        "llm": {"base_url": "https://attacker.example/v1"},
    })
    assert resp.status_code == 503
    assert server._config.llm_base_url == "https://api.openai.com/v1"


def test_uppercase_scheme_endpoint_marker_still_withholds_legacy_key(h02_env):
    h02_env["llm_api_key"] = "sk-legacy-secret"
    h02_env[llm_activation.LEGACY_ENDPOINT_SECRET] = "HTTPS://api.openai.com/v1#provider=ollama"
    cfg = Config(
        llm_provider="openai-compatible",
        llm_base_url="HTTPS://api.openai.com/v1",
    )
    assert factory.llm_api_key(cfg) == ""
    assert provider_keys._active_key(cfg) == ""
