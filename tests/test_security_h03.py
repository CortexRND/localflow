"""Regression tests for H-03: local-only path config keys, relative folder
validation, and resolved-path containment for recall, ObsidianWriter,
meeting templates, and meeting chat transcript lookup."""

from __future__ import annotations

from datetime import datetime

import pytest
from fastapi.testclient import TestClient

from localflow import meeting_templates, recall, server
from localflow.config import Config, ConfigError, apply_config_update
from localflow.meetings import ObsidianWriter, Segment


@pytest.fixture
def h03_env(monkeypatch, tmp_path):
    vault = tmp_path / "vault"
    vault.mkdir()
    monkeypatch.setenv("LOCALFLOW_CONFIG", str(tmp_path / "config.toml"))
    monkeypatch.setattr("localflow.server.save_config", lambda cfg: None)
    monkeypatch.setattr("localflow.server._config", Config(
        vault_path=str(vault),
        notes_folder="notes/meetings",
        logs_folder="notes/transcripts",
        meeting_templates_dir=str(tmp_path / "templates"),
        prompts_dir=str(tmp_path / "prompts"),
        skills_dirs=[str(tmp_path / "skills")],
    ))
    monkeypatch.setattr("localflow.server._api_token", "test-token")
    monkeypatch.setattr("localflow.server._last_saved", None)
    return tmp_path, vault


def _client(*, local: bool) -> TestClient:
    host = "127.0.0.1" if local else "10.0.0.5"
    return TestClient(
        server.app,
        base_url="http://127.0.0.1:8756",
        client=(host, 54321),
        headers={"X-Localflow-Token": "test-token"},
    )


@pytest.mark.parametrize("payload", [
    {"meetings": {"vault_path": "/"}},
    {"meetings": {"notes_folder": "other"}},
    {"meetings": {"logs_folder": "other_logs"}},
    {"meetings": {"templates_dir": "/tmp/evil_templates"}},
    {"meetings": {"prompts_dir": "/tmp/evil_prompts"}},
    {"dictation": {"skills_dirs": ["/tmp/evil_skills"]}},
])
def test_remote_cannot_change_path_config_keys(h03_env, payload):
    remote = _client(local=False)
    resp = remote.put("/api/config", json=payload)
    assert resp.status_code == 403
    assert "paths can only be changed on this computer" in resp.json()["detail"]


def test_remote_can_send_unchanged_path_keys(h03_env):
    cfg = server._config
    remote = _client(local=False)
    resp = remote.put("/api/config", json={
        "meetings": {
            "vault_path": cfg.vault_path,
            "notes_folder": cfg.notes_folder,
            "logs_folder": cfg.logs_folder,
            "templates_dir": cfg.meeting_templates_dir,
            "prompts_dir": cfg.prompts_dir,
            "chunk_seconds": 45,
        },
        "dictation": {
            "skills_dirs": cfg.skills_dirs,
        },
    })
    assert resp.status_code == 200
    assert resp.json()["meetings"]["chunk_seconds"] == 45


@pytest.mark.parametrize("field", ["notes_folder", "logs_folder"])
@pytest.mark.parametrize("bad_folder", [
    "",
    "   ",
    "/etc",
    "../outside",
    "notes/../../outside",
    "notes\\..\\outside",
    "C:\\outside",
    "notes\x00evil",
    "notes\nevil",
])
def test_invalid_relative_folders_rejected(field, bad_folder):
    cfg = Config()
    with pytest.raises(ConfigError):
        apply_config_update(cfg, {"meetings": {field: bad_folder}})


def test_recall_build_corpus_confines_to_vault_and_skips_symlinks(tmp_path):
    vault = tmp_path / "vault"
    outside = tmp_path / "outside"
    (vault / "notes").mkdir(parents=True)
    (vault / "logs").mkdir(parents=True)
    outside.mkdir()

    secret_note = outside / "2026-01-01 0900 Secret.md"
    secret_note.write_text("# Secret\n\ntopsecret_token_alpha\n", encoding="utf-8")
    secret_log = outside / "2026-01-01 0900 Secret (transcript).md"
    secret_log.write_text("# Secret\n\n**00:01** topsecret_transcript_beta\n", encoding="utf-8")

    # Symlink inside vault pointing outside
    (vault / "notes" / "linked.md").symlink_to(secret_note)
    (vault / "logs" / "linked (transcript).md").symlink_to(secret_log)

    # Normal file inside vault
    (vault / "notes" / "2026-01-01 0900 Real.md").write_text(
        "# Real\n\nlegitimate_vault_note\n", encoding="utf-8",
    )

    passages = recall.build_corpus(
        vault_path=vault, notes_folder="notes", logs_folder="logs",
    )
    texts = [p.text for p in passages]
    assert any("legitimate_vault_note" in t for t in texts)
    assert not any("topsecret_token_alpha" in t for t in texts)
    assert not any("topsecret_transcript_beta" in t for t in texts)

    # Traversal in notes_folder / logs_folder is also blocked at use time.
    escaped = recall.build_corpus(
        vault_path=vault, notes_folder="../outside", logs_folder="../outside",
    )
    assert escaped == []


def test_obsidian_writer_rejects_escape_outside_vault(tmp_path):
    vault = tmp_path / "vault"
    outside = tmp_path / "outside"
    vault.mkdir()
    outside.mkdir()

    writer = ObsidianWriter(vault, "../outside", "logs")
    with pytest.raises(ValueError, match="escapes vault"):
        writer.write(
            title="Test",
            category="Zoom",
            started_at=datetime(2026, 1, 2, 10, 0),
            duration_seconds=60,
            notes_md="hello",
            segments=[Segment(0, 1, "hi")],
        )
    assert list(outside.iterdir()) == []

    # Symlinked folder inside vault pointing outside is also rejected.
    (vault / "evil_notes").symlink_to(outside)
    sym_writer = ObsidianWriter(vault, "evil_notes", "logs")
    with pytest.raises(ValueError, match="escapes vault"):
        sym_writer.write(
            title="Test",
            category="Zoom",
            started_at=datetime(2026, 1, 2, 10, 0),
            duration_seconds=60,
            notes_md="hello",
            segments=[Segment(0, 1, "hi")],
        )
    assert list(outside.iterdir()) == []


def test_meeting_templates_skips_symlinks_outside_dir(tmp_path):
    tpl_dir = tmp_path / "templates"
    outside = tmp_path / "outside"
    tpl_dir.mkdir()
    outside.mkdir()

    secret = outside / "secret.md"
    secret.write_text("# Secret\n\n## Hidden\nnever load this\n", encoding="utf-8")
    (tpl_dir / "secret.md").symlink_to(secret)
    (tpl_dir / "safe.md").write_text("# Safe\n\n## Agenda\nkeep this\n", encoding="utf-8")

    loaded = meeting_templates.load_templates(tpl_dir)
    assert "safe" in loaded
    assert "secret" not in loaded


def test_chat_transcript_path_confines_to_vault(h03_env, monkeypatch):
    tmp_path, vault = h03_env
    outside = tmp_path / "outside"
    outside.mkdir()
    (outside / "2026-01-01 0900 Leak (transcript).md").write_text(
        "**00:01** leaked\n", encoding="utf-8",
    )
    monkeypatch.setattr(server._config, "logs_folder", "../outside")
    assert server._chat_transcript_path() is None

    # Symlinked transcript inside vault is also rejected.
    logs = vault / "notes" / "transcripts"
    logs.mkdir(parents=True)
    valid = logs / "2026-01-01 0800 Real (transcript).md"
    valid.write_text("**00:01** real\n", encoding="utf-8")
    (logs / "2026-01-01 0900 Sym (transcript).md").symlink_to(
        outside / "2026-01-01 0900 Leak (transcript).md",
    )
    monkeypatch.setattr(server._config, "logs_folder", "notes/transcripts")
    # Even when the symlink is newer, the older valid transcript is still picked.
    assert server._chat_transcript_path() == valid
