import errno
import hmac
import html
import json
import logging
import os
import re
import secrets
import socket
import subprocess
import sys
import threading
import time
from contextlib import contextmanager
from dataclasses import replace
from datetime import datetime
from pathlib import Path
from urllib.parse import parse_qs, unquote_plus, urlparse

import numpy as np
from fastapi import FastAPI, HTTPException, Request, UploadFile
from fastapi.responses import HTMLResponse, JSONResponse, Response
from pydantic import BaseModel, Field
from starlette.concurrency import run_in_threadpool

from localflow import api as api_logic
from localflow import perf_ledger, sounds, stt_lease
from localflow import recall as recall_logic
from localflow.apitoken import load_or_create
from localflow.audio import rms_dbfs
from localflow.cleanup import Cleaner
from localflow.commands import discover_commands
from localflow.config import (
    Config,
    ConfigError,
    apply_config_update,
    config_path,
    config_to_dict,
    load_config,
    read_config_file,
    save_config,
)
from localflow.context import category_for
from localflow.diarization import models as diar_models
from localflow.dictionary import DictionaryStore, apply_replacements, stt_prompt
from localflow.dispatch import (
    APPROVE_FROM,
    REJECT_FROM,
    PromptQueue,
    PromptTransitionError,
    parse_work_prompts,
    transition_prompt,
    write_prompts,
)
from localflow.formatting import apply_spoken_formatting, apply_style
from localflow.history import HistoryStore
from localflow.hotphrases import HotPhraseStore, render_dictation
from localflow.live_config import (
    AGENT_FIELDS,
    RUNTIME_FIELDS,
    ConfigWatcher,
    adopt_groups,
    merge_live,
    runtime_changes,
)
from localflow.log import SERVER_LOG_PATH, setup_logging
from localflow.logfiles import prepare_process_logs
from localflow.meeting_client import vault_notes_path
from localflow.meeting_templates import load_templates, resolve_template
from localflow.meetings import (
    MeetingSession,
    MeetingSummarizer,
    MeetingWatcher,
    ObsidianWriter,
    TranscriptChanged,
    answer_question,
    clean_speaker_name,
    format_transcript,
    generate_title,
    is_default_title,
    latest_transcript_log,
    read_transcript_log,
    relabel_transcript,
    title_client,
)
from localflow.platform import current
from localflow.providers.factory import (
    build_fast_llm,
    build_llm,
    build_stt,
    build_workprompts_llm,
    fast_model_config,
)
from localflow.secrets import SecretsUnavailable
from localflow.stt import Transcriber
from localflow.symbols import apply_spoken_symbols
from localflow.system_audio import open_system_audio
from localflow.workprompts import WorkPromptGenerator

app = FastAPI()


class _LazyAgentsApi:
    """Serves /api/agents/* from localflow.agents, imported on the first such
    request only: no other route loads the launcher or builds its manager.
    Added before the auth middleware, so it runs inside it (token and Host
    checks apply unchanged)."""

    PREFIX = "/api/agents"

    def __init__(self, inner):
        self.inner = inner
        self._agents = None
        self._lock = threading.Lock()

    def _build(self):
        from localflow.agents import api as agents_api

        agents_api.configure(_agents_config, _request_is_local)
        sub = FastAPI()
        sub.include_router(agents_api.router)
        sub.add_exception_handler(agents_api.AgentApiError, agents_api.agent_error_handler)
        return sub

    async def __call__(self, scope, receive, send):
        path = scope.get("path", "") if scope.get("type") == "http" else ""
        if path == self.PREFIX or path.startswith(self.PREFIX + "/"):
            if self._agents is None:
                with self._lock:
                    if self._agents is None:
                        self._agents = self._build()
            await self._agents(scope, receive, send)
            return
        await self.inner(scope, receive, send)


app.add_middleware(_LazyAgentsApi)


def _agents_config() -> Config:
    """The live config for the agents routes: read at every call, so an
    `[agents]` change (PUT /api/config, or a file edit the watcher adopts)
    applies to the next launch without a restart."""
    return _config

setup_logging(SERVER_LOG_PATH)  # not localflow.log: dictation rotates that one
log = logging.getLogger("localflow.server")
_config = load_config()
# In memory only: importing never writes the token file. The startup hook issues
# the real one, and main() runs that hook only once the port is bound.
_api_token = secrets.token_urlsafe(32)
_commands = discover_commands(_config.command_names, _config.skills_dirs)
_transcriber: Transcriber | None = None
_cleaner: Cleaner | None = None
# Re-entrant: _borrowed_transcriber holds it while _get_transcriber loads.
_lock = threading.RLock()
_config_lock = threading.Lock()
_transcribe_lock = threading.Lock()
# time.monotonic() when main() started serving (the perf ledger's `startup`).
_serving_since: float | None = None

# `_on_meeting_detected` is defined further down; forward it lazily.
_watcher = MeetingWatcher(
    min_busy_seconds=_config.meeting_min_busy_seconds,
    on_detect=lambda platform: _on_meeting_detected(platform),
)
# Meeting state is touched by HTTP handlers AND the watcher thread. Every
# read-modify-write of _session / _session_meta / _session_state goes through
# _session_lock; _session_state is the gate that makes check-then-act atomic
# across the slow, unlocked mic-open and summarize phases.
_session_lock = threading.Lock()
_session_state = "idle"  # idle | starting | running | stopping
_session: MeetingSession | None = None
_session_meta: dict = {}
_last_saved: dict | None = None
_ollama = build_llm(_config)
_summarizer = MeetingSummarizer(
    build_llm(_config, timeout=300, num_ctx=8192)
)
_writer = ObsidianWriter(
    _config.vault_path, _config.notes_folder, _config.logs_folder
)
_prompt_gen = WorkPromptGenerator(build_workprompts_llm(_config))
# One shared instance: PromptQueue's lock is per-instance, so two instances
# racing would be last-writer-wins over the whole queue file.
_queue = PromptQueue()
# Same shared-file pattern as the queue: the desktop app reads this file.
_hot_phrases = HotPhraseStore()
_dictionary = DictionaryStore()
_history: HistoryStore | None = None
# No queue lock here on purpose: PromptQueue serialises across processes itself,
# and status changes go through its compare-and-set. A lock here would only
# guard the server against the server.
# Speaker-label model download: only POST /api/diarization/download starts it,
# and only the shutdown hook sets the cancel event.
_diar_lock = threading.Lock()
_diar_download = {"state": "idle", "done_bytes": 0, "total_bytes": 0, "error": None}
_diar_cancel = threading.Event()
_diar_thread: threading.Thread | None = None  # the last worker started, under _diar_lock
_DIAR_SHUTDOWN_JOIN_SECONDS = 2.0


def _enrollment_staging_root() -> Path:
    """Where enrollment audio is staged (the voiceprint folder); a seam for tests."""
    from localflow.diarization.staging import default_root
    return default_root()


def _sweep_enrollment_staging() -> None:
    """Delete staged enrollment audio a killed server left behind, whatever the speaker
    flags are now. Imports no registry or model code, creates nothing, never raises."""
    try:
        from localflow.diarization.staging import sweep
        sweep(_enrollment_staging_root())
    except Exception as exc:  # noqa: BLE001 - startup must not fail on this
        log.warning("checking for abandoned enrollment audio failed (%s)", type(exc).__name__)


@app.on_event("startup")
def _start_watcher() -> None:
    global _api_token
    _api_token = load_or_create()
    _sweep_enrollment_staging()
    if _config.meetings_enabled and _config.meeting_watch:
        _watcher.start()
    if _serving_since is not None:
        # main() to ready-to-serve, as `lf-rs serve` measures it; tests
        # driving the app through TestClient never call main().
        _record_perf(_config, "startup", True, _serving_since, llm=False)


def _record_perf(config: Config, kind: str, ok: bool, started: float, *, llm: bool) -> None:
    """Time a server request into the perf ledger: numbers and model labels
    only (never the question, transcript or answer). Never raises."""
    elapsed = (time.monotonic() - started) * 1000
    perf_ledger.record_for(
        config,
        kind,
        status="ok" if ok else "error",
        llm_ms=elapsed if llm else None,
        total_ms=elapsed,
        llm=perf_ledger.llm_labels(config) if llm else None,
    )


# Registered before the other shutdown hooks, so it runs first.
@app.on_event("shutdown")
def _checkpoint_active_meeting() -> None:
    """Stop a meeting still running at shutdown and save its transcript as a
    recovery note, with no summary, title, prompts or any other LLM call.
    "stopping" is a /meeting/stop in flight, which saves its own; "starting"
    has no session yet. Never raises."""
    global _session, _session_state
    try:
        _watcher.stop()  # nothing detects or auto-starts a meeting from here on
    except Exception:
        log.warning("stopping the meeting watcher failed", exc_info=True)
    with _session_lock:
        if _session_state != "running" or _session is None:
            return
        session, meta = _session, dict(_session_meta)
        _session = None
        _session_state = "stopping"
    log.info("a meeting is still running at shutdown; saving its transcript")
    try:  # outside the lock
        # The transcript so far first: stopping waits for the last chunk's
        # transcription, which can block or fail; this note stays if it does.
        recovery = _checkpoint_meeting(session, meta)
        try:
            segments = session.stop()
        except Exception:
            log.exception("stopping the meeting failed; its recovery note keeps "
                          "what was transcribed before")
        else:
            _replace_recovery(recovery, _checkpoint_meeting(
                session, meta, segments, session.elapsed_seconds()))
    except Exception:
        log.exception("saving the meeting at shutdown failed")
    finally:
        _close_diarization(session)  # never raises
        with _session_lock:
            _session_state = "idle"


@app.on_event("shutdown")
def _cancel_diarization_download() -> None:
    # Ask the worker to stop and give it a bounded moment to clean up. A read
    # stalled on the network (up to 30 s) can outlast the wait; any partial
    # file left behind is removed by a later explicit download once it is old.
    with _diar_lock:  # a POST holding the lock can't clear the event after this
        _diar_cancel.set()
        worker = _diar_thread
    if worker is not None:
        worker.join(timeout=_DIAR_SHUTDOWN_JOIN_SECONDS)  # not under _diar_lock


@app.on_event("shutdown")
def _shutdown_agents() -> None:
    # Only if an agents route ever ran; never imports the launcher itself.
    agents_api = sys.modules.get("localflow.agents.api")
    if agents_api is not None:
        try:
            agents_api.shutdown()
        except Exception:
            log.warning("stopping agent sessions failed", exc_info=True)


_STATIC_DIR = Path(__file__).parent / "static"


# Only the static shell is public: it holds no secrets and reads the token
# from its own URL. Everything else needs the token, whatever the client IP:
# a local reverse proxy (tailscale serve) makes every peer look like loopback.
_PUBLIC_PATHS = frozenset({"/", "/healthz", "/favicon.ico"})
_LOOPBACK_HOSTS = ("127.0.0.1", "localhost", "::1")
MAX_UPLOAD_BYTES = 25 * 1024 * 1024
FFMPEG_TIMEOUT_SECONDS = 120


# Single-use codes that let a browser open /settings or / without the API
# token ever appearing in a URL (process lists, browser history). The
# launcher POSTs the code from a private file; a code presented twice means
# someone else saw it, so the token is rotated.
LAUNCH_CODE_TTL_SECONDS = 60
_MAX_LAUNCH_CODES = 32
_MAX_LAUNCH_BODY_BYTES = 1024
_launch_codes: dict[str, float] = {}
_used_launch_codes: dict[str, float] = {}
_launch_lock = threading.Lock()
_LAUNCH_PATHS = frozenset({"/", "/settings"})
# Pages that may embed the token must not outlive the request in any cache.
_NO_STORE = {"Cache-Control": "no-store"}


def _prune(codes: dict[str, float], now: float) -> None:
    for stale in [c for c, expiry in codes.items() if expiry <= now]:
        del codes[stale]
    while len(codes) >= _MAX_LAUNCH_CODES:
        del codes[next(iter(codes))]


def _issue_launch_code() -> str:
    code = secrets.token_urlsafe(32)
    now = time.monotonic()
    with _launch_lock:
        _prune(_launch_codes, now)
        _launch_codes[code] = now + LAUNCH_CODE_TTL_SECONDS
    return code


def _redeem_launch_code(code: str | None) -> tuple[str, str]:
    """Return ("ok", token at redemption), ("reused", "") or ("invalid", "").

    "reused" means the code was already redeemed: treat it as theft. The token
    is read under the same lock rotation takes, so a redeemer never sees the
    replacement token.
    """
    if not code:
        return "invalid", ""
    now = time.monotonic()
    with _launch_lock:
        expiry = _launch_codes.pop(code, None)
        if expiry is not None and expiry > now:
            _prune(_used_launch_codes, now)
            _used_launch_codes[code] = now + LAUNCH_CODE_TTL_SECONDS
            return "ok", _api_token
        if _used_launch_codes.pop(code, 0.0) > now:
            return "reused", ""
    return "invalid", ""


def _rotate_api_token() -> None:
    global _api_token
    with _launch_lock:
        _launch_codes.clear()
        _used_launch_codes.clear()
        _api_token = load_or_create()
    log.warning("launch code presented twice; API token rotated")


async def _launch_code_from_form(request: Request) -> str | None:
    content_type = request.headers.get("Content-Type", "").split(";")[0].strip().lower()
    if content_type != "application/x-www-form-urlencoded":
        return None
    body = b""
    async for chunk in request.stream():
        body += chunk
        if len(body) > _MAX_LAUNCH_BODY_BYTES:
            return None
    values = parse_qs(body.decode("utf-8", "replace")).get("launch") or [None]
    return values[0]


def _token_ok(supplied: str | None) -> bool:
    return bool(supplied) and bool(_api_token) and hmac.compare_digest(
        supplied.encode(), _api_token.encode()
    )


def _host_is_loopback(host_header: str) -> bool:
    try:
        host = urlparse(f"//{host_header}").hostname
    except ValueError:
        return False
    return (host or "").lower() in _LOOPBACK_HOSTS


@app.middleware("http")
async def _api_auth(request: Request, call_next):
    path = request.scope["path"]
    # Pages embed the token this request proved, never a later (rotated) one.
    request.state.page_token = ""
    if request.method == "POST" and path in _LAUNCH_PATHS:
        result, token = _redeem_launch_code(await _launch_code_from_form(request))
        if result == "ok":
            request.state.page_token = token
            return await call_next(request)
        if result == "reused":
            _rotate_api_token()
        return JSONResponse({"detail": "launch link expired or already used"}, status_code=401)
    if path in _PUBLIC_PATHS:
        return await call_next(request)
    supplied = request.headers.get("X-Localflow-Token") or request.query_params.get("token")
    if not _token_ok(supplied):
        if not _host_is_loopback(request.headers.get("Host", "")):
            return JSONResponse({"detail": "invalid host"}, status_code=403)
        return JSONResponse({"detail": "invalid API token"}, status_code=401)
    request.state.page_token = supplied
    if path == "/transcribe":
        try:
            length = int(request.headers.get("Content-Length") or 0)
        except ValueError:
            length = 0
        if length > MAX_UPLOAD_BYTES:
            return JSONResponse({"detail": "upload too large"}, status_code=413)
    return await call_next(request)


def _get_transcriber() -> Transcriber:
    current = _transcriber
    if current is not None:
        return current
    with _lock:
        return _load_transcriber_locked()


def _load_transcriber_locked() -> Transcriber:
    """The current speech model, loading it if needed. Caller holds _lock."""
    global _transcriber
    if _transcriber is None:
        # One config for lease, build and final lease: a reload may replace
        # _config while a slow load runs, and the lease must name what loaded.
        config = _config
        # Protect the selected model while it downloads/loads (an unknown or
        # automatic engine protects every cached model), until the real
        # lease below names what actually loaded.
        selection = stt_lease.record(
            stt_lease.selection_backend(config.stt_backend), config.model_size,
            scoped=True,
        )
        try:
            _transcriber = build_stt(config)
            loaded_size = getattr(_transcriber, "model_size", None) or config.model_size
            # What actually loaded (auto may have fallen back): Free up
            # space must never delete it while this process runs.
            stt_lease.record(_transcriber.backend, loaded_size)
        finally:
            if selection is not None:
                stt_lease.release(selection)
    return _transcriber


@contextmanager
def _borrowed_transcriber():
    """The current speech model for one transcription, leased until it ends.

    Taking the model and its scoped lease happen together under _lock, the
    lock a speech-model reload takes to drop the old model, so a reload can
    never retire (and Free up space never delete) a model that an in-flight
    phone /transcribe call is still using.
    """
    lease = None
    with _lock:
        transcriber = _get_transcriber()
        if isinstance(transcriber, Transcriber):
            lease = stt_lease.record(
                str(transcriber.backend), str(transcriber.model_size), scoped=True,
            )
    try:
        yield transcriber
    finally:
        if lease is not None:
            stt_lease.release(lease)


def _get_cleaner() -> Cleaner:
    global _cleaner
    if _cleaner is None:
        with _config_lock:
            if _cleaner is None:
                _cleaner = Cleaner(_ollama, build_fast_llm(_config, builder=build_llm))
    return _cleaner


def _get_history() -> HistoryStore:
    global _history
    if _history is None:
        _history = HistoryStore(enabled=_config.history_enabled)
    return _history


def _record_phone_history(
    audio: np.ndarray, raw_text: str, final_text: str, status: str
) -> None:
    try:
        _get_history().add(
            kind="dictate",
            app_name="phone",
            category="other",
            duration_s=len(audio) / 16000,
            raw_text=raw_text,
            final_text=final_text,
            status=status,
        )
    except Exception:
        log.exception("could not save server dictation history")


def _decode_audio(data: bytes) -> np.ndarray:
    try:
        proc = _run_ffmpeg(data, max_seconds=_config.max_recording_seconds)
    except FileNotFoundError:
        raise HTTPException(
            status_code=500, detail="ffmpeg not installed (brew install ffmpeg)"
        )
    except subprocess.TimeoutExpired:
        raise HTTPException(status_code=400, detail="audio decode timed out")
    if proc.returncode != 0 or not proc.stdout:
        stderr = proc.stderr.decode(errors="replace").strip()
        message = stderr.splitlines()[-1] if stderr else "ffmpeg failed to decode audio"
        raise HTTPException(status_code=400, detail=message[:300])
    return np.frombuffer(proc.stdout, dtype=np.float32)


# Demuxers for what browsers' MediaRecorder and iOS Shortcuts produce. Keeps
# playlist/concat demuxers (which open other URLs or files) out of reach.
_FFMPEG_INPUT_FORMATS = "matroska,webm,ogg,mov,mp4,m4a,wav,mp3,aac,flac,caf"


def _run_ffmpeg(data: bytes, max_seconds: int = 1200, *,
                source: str | None = None) -> subprocess.CompletedProcess:
    """Decode ``data`` from stdin; or, with ``source``, that one local ISO BMFF (M4A/MP4)
    file: only the file protocol, the mov demuxer forced and external data references off."""
    if source is None:
        input_args = ["-protocol_whitelist", "pipe",
                      "-format_whitelist", _FFMPEG_INPUT_FORMATS,
                      "-i", "pipe:0"]
    else:
        input_args = ["-protocol_whitelist", "file",
                      "-format_whitelist", _FFMPEG_INPUT_FORMATS,
                      "-f", "mov", "-enable_drefs", "0",
                      "-i", f"file:{source}"]
    return subprocess.run(
        [
            "ffmpeg",
            "-nostdin",
            *input_args,
            "-t", str(max(1, int(max_seconds))),
            "-f", "f32le",
            "-ac", "1",
            "-ar", "16000",
            "pipe:1",
        ],
        input=data,
        capture_output=True,
        timeout=FFMPEG_TIMEOUT_SECONDS,
        check=False,
    )


def _transcribe_sync(audio: np.ndarray, clean: bool) -> str:
    if rms_dbfs(audio) < _config.silence_threshold_dbfs:
        log.info("silence gate: audio below %.1f dBFS", _config.silence_threshold_dbfs)
        _record_phone_history(audio, "", "", "silent")
        return ""
    words = _dictionary.words()
    replacements = _dictionary.replacements()
    raw_text = ""
    try:
        with _borrowed_transcriber() as transcriber:
            raw_text = transcriber.transcribe(audio, prompt=stt_prompt(words))
        if not raw_text:
            _record_phone_history(audio, raw_text, "", "silent")
            return raw_text
        phrases = _hot_phrases.enabled() if _config.hot_phrases else []
        category = category_for(None, _config.app_category_overrides)
        style_name = (
            getattr(_config, f"style_{category}") if _config.styles_enabled else None
        )
        level = _config.cleanup_level if _config.cleanup_enabled else "none"
        should_clean = clean and level != "none"
        clean_step = (
            lambda value: _get_cleaner().clean(
                value,
                level=level,
                style=style_name,
                vocabulary=words,
            )
        ) if should_clean else None
        style = (
            (lambda value: apply_style(value, style_name, words))
            if style_name
            else None
        )
        final_text = render_dictation(
            raw_text,
            phrases,
            replace=lambda value: apply_replacements(value, replacements),
            fmt=apply_spoken_formatting if _config.spoken_punctuation else None,
            clean=clean_step,
            symbols=(lambda t: apply_spoken_symbols(t, _commands))
            if _config.spoken_symbols
            else None,
            style=style,
        )
    except Exception:
        _record_phone_history(audio, raw_text, "", "failed")
        raise
    _record_phone_history(
        audio,
        raw_text,
        final_text,
        "ok" if final_text else "silent",
    )
    return final_text


@app.get("/healthz")
def healthz() -> dict:
    return {"ok": True}


@app.api_route("/", methods=["GET", "POST"])
def index(request: Request) -> HTMLResponse:
    page = (_STATIC_DIR / "index.html").read_text(encoding="utf-8")
    return HTMLResponse(
        page.replace("__LOCALFLOW_LAUNCH_TOKEN__", html.escape(request.state.page_token)),
        headers=_NO_STORE,
    )


@app.api_route("/settings", methods=["GET", "POST"])
def settings(request: Request) -> HTMLResponse:
    page = (_STATIC_DIR / "settings.html").read_text(encoding="utf-8")
    return HTMLResponse(
        page.replace("__LOCALFLOW_TOKEN__", html.escape(request.state.page_token)),
        headers=_NO_STORE,
    )


@app.post("/api/launch-code")
def api_launch_code() -> dict:
    return {"code": _issue_launch_code(), "expires_in": LAUNCH_CODE_TTL_SECONDS}


@app.get("/api/status")
def api_status() -> dict:
    return api_logic.status(_config, current(), _transcriber is not None)


@app.get("/api/config")
def api_config() -> dict:
    return config_to_dict(_config)


# These decide what binary an agent runs, where it runs, and who may launch one.
_LOCAL_ONLY_AGENT_KEYS = ("claude_bin", "repos", "allow_remote")
_LOCAL_ONLY_LLM_KEYS = {"provider": "llm_provider", "base_url": "llm_base_url"}
_LOCAL_ONLY_PATH_KEYS = {
    "meetings": {
        "vault_path": "vault_path",
        "notes_folder": "notes_folder",
        "logs_folder": "logs_folder",
        "templates_dir": "meeting_templates_dir",
        "prompts_dir": "prompts_dir",
    },
    "dictation": {
        "skills_dirs": "skills_dirs",
    },
}


def _changes_local_only_agent_keys(body: dict) -> bool:
    values = body.get("agents") if isinstance(body, dict) else None
    if not isinstance(values, dict):
        return False
    return any(
        key in values and values[key] != getattr(_config, f"agent_{key}")
        for key in _LOCAL_ONLY_AGENT_KEYS
    )


def _changes_local_only_llm_keys(body: dict) -> bool:
    values = body.get("llm") if isinstance(body, dict) else None
    if not isinstance(values, dict):
        return False
    return any(
        key in values and values[key] != getattr(_config, field)
        for key, field in _LOCAL_ONLY_LLM_KEYS.items()
    )


def _changes_local_only_path_keys(body: dict) -> bool:
    if not isinstance(body, dict):
        return False
    for section, key_map in _LOCAL_ONLY_PATH_KEYS.items():
        values = body.get(section)
        if not isinstance(values, dict):
            continue
        if any(
            key in values and values[key] != getattr(_config, field)
            for key, field in key_map.items()
        ):
            return True
    return False


def _bind_legacy_llm_key_on_endpoint_change(old_config: Config, new_config: Config) -> bool:
    """Ensure changing the LLM endpoint never lets the new endpoint inherit an
    unbound legacy `llm_api_key` saved for a previous endpoint."""
    from localflow import llm_activation
    from localflow.secrets import SecretsUnavailable, get_secret, set_secret

    old_ep = llm_activation.endpoint(old_config.llm_base_url)
    new_ep = llm_activation.endpoint(new_config.llm_base_url)
    if old_config.llm_provider == new_config.llm_provider and old_ep == new_ep:
        return False
    if not get_secret("llm_api_key"):
        return False
    if get_secret(llm_activation.LEGACY_ENDPOINT_SECRET):
        return False
    bound = old_ep if old_ep != new_ep else f"{old_ep}#provider={old_config.llm_provider}"
    try:
        set_secret(llm_activation.LEGACY_ENDPOINT_SECRET, bound)
    except SecretsUnavailable as exc:
        raise HTTPException(
            status_code=503,
            detail="could not bind existing llm_api_key to previous endpoint",
        ) from exc
    return True


@app.put("/api/config")
def api_config_update(body: dict, request: Request = None) -> dict:
    global _config, _transcriber, _cleaner, _ollama, _commands, _history, _summarizer
    with _config_lock:
        if (request is not None and _changes_local_only_agent_keys(body)
                and not _request_is_local(request)):
            raise HTTPException(
                status_code=403,
                detail="agents.claude_bin, agents.repos and agents.allow_remote can only be "
                       "changed on this computer",
            )
        if (request is not None and _changes_local_only_llm_keys(body)
                and not _request_is_local(request)):
            raise HTTPException(
                status_code=403,
                detail="llm.provider and llm.base_url can only be changed on this computer",
            )
        if (request is not None and _changes_local_only_path_keys(body)
                and not _request_is_local(request)):
            raise HTTPException(
                status_code=403,
                detail="vault, folder, template, prompt and skills paths can only be "
                       "changed on this computer",
            )
        try:
            updated = apply_config_update(_config, body)
            new_llm = api_logic.validate_runtime(updated)
        except ConfigError as exc:
            raise HTTPException(status_code=400, detail=str(exc)) from exc
        bound_legacy_key = _bind_legacy_llm_key_on_endpoint_change(_config, updated)
        commands_changed = (
            updated.command_names != _config.command_names
            or updated.skills_dirs != _config.skills_dirs
        )
        try:
            save_config(updated)
        except Exception:
            if bound_legacy_key:
                from localflow import llm_activation
                from localflow.secrets import SecretsUnavailable, delete_secret

                try:
                    delete_secret(llm_activation.LEGACY_ENDPOINT_SECRET)
                except SecretsUnavailable:
                    pass
            raise
        _config = updated
        if commands_changed:
            _commands = discover_commands(_config.command_names, _config.skills_dirs)
        _transcriber = None
        _cleaner = None
        _ollama = new_llm
        _summarizer = MeetingSummarizer(build_llm(_config, timeout=300, num_ctx=8192))
        _history = None
        result = config_to_dict(_config)
    return {**result, "restart_required": api_logic.restart_required(body)}


def _diar_snapshot() -> dict:
    with _diar_lock:
        return dict(_diar_download)


def _diar_progress(done: int, total: int) -> None:
    with _diar_lock:
        _diar_download.update(done_bytes=done, total_bytes=total)


def _diar_worker() -> None:
    from localflow.models import DownloadCancelled, friendly_download_error

    state, error = "failed", "Download failed."
    try:
        diar_models.download_diarization_models(_diar_progress, _diar_cancel)
        state, error = "idle", None
    except DownloadCancelled:
        state, error = "cancelled", None
    except Exception as exc:  # noqa: BLE001
        error = friendly_download_error(exc)
    finally:  # never left "downloading", whatever was raised
        with _diar_lock:
            _diar_download.update(state=state, error=error)


@app.get("/api/diarization/status")
def api_diarization_status() -> dict:
    # Plain def: FastAPI runs it in the threadpool, so hashing never blocks the loop.
    # Snapshot the download first: a download finishing while the files are
    # hashed then reads "downloading" (poll again), never "idle" and not ready.
    download = _diar_snapshot()
    return {
        **diar_models.status(),
        **diar_models.flags(_config),
        "download": download,
    }


@app.post("/api/diarization/download", status_code=202)
def api_diarization_download() -> dict:
    global _diar_thread
    with _diar_lock:
        if _diar_download["state"] == "downloading":
            return {"started": False, "download": dict(_diar_download)}
        _diar_download.update(
            state="downloading",
            done_bytes=0,
            total_bytes=sum(model.size_bytes for model in diar_models.DIAR_MODELS),
            error=None,
        )
        _diar_cancel.clear()
        snapshot = dict(_diar_download)
        try:
            worker = threading.Thread(
                target=_diar_worker, name="diarization-download", daemon=True
            )
            worker.start()
        except Exception as exc:  # noqa: BLE001 - e.g. RuntimeError: can't start new thread
            log.warning("Could not start the speaker model download: %s", exc)
            message = "Could not start the speaker model download. Try again."
            _diar_download.update(state="failed", error=message)
            raise HTTPException(status_code=503, detail=message) from None
        _diar_thread = worker
    return {"started": True, "download": snapshot}


@app.get("/api/providers/stt")
def api_stt_providers() -> list[dict]:
    return api_logic.stt_providers()


@app.get("/api/providers/llm")
def api_llm_providers() -> list[dict]:
    return api_logic.llm_providers()


@app.get("/api/models")
def api_models(
    kind: str,
    provider: str,
    base_url: str | None = None,
) -> dict:
    return api_logic.models(_config, kind, provider, base_url)


@app.post("/api/test/llm")
def api_test_llm(body: dict | None = None) -> dict:
    body = body or {}
    return api_logic.test_llm(
        _config,
        body.get("provider"),
        body.get("base_url"),
        body.get("model"),
    )


@app.get("/api/secrets")
def api_secrets() -> dict[str, bool]:
    return api_logic.secrets_status(_config)


@app.put("/api/secrets/{name}")
def api_secret_update(name: str, body: dict, request: Request = None) -> dict[str, bool]:
    global _ollama, _cleaner, _prompt_gen, _summarizer
    if name not in api_logic.SECRET_NAMES:
        raise HTTPException(status_code=404, detail="unknown secret")
    # Agent keys follow the same rule as /api/agents/providers/{id}/secret.
    if (request is not None and name.startswith("agent_")
            and not getattr(_config, "agent_allow_remote", False)
            and not _request_is_local(request)):
        raise HTTPException(status_code=403,
                            detail="agent keys can only be changed on this computer")
    value = body.get("value", "")
    if not isinstance(value, str):
        raise HTTPException(status_code=400, detail="value must be a string")
    with _config_lock:
        try:
            # An activated config's key is rotated in its own endpoint-bound
            # slot; the generic llm_api_key stays with legacy configs.
            api_logic.update_secret(name, value, _config)
            if name == "llm_api_key":
                _ollama = build_llm(_config)
                _summarizer = MeetingSummarizer(build_llm(_config, timeout=300, num_ctx=8192))
                _cleaner = None
            elif name == "fireworks_api_key":
                _prompt_gen = WorkPromptGenerator(build_workprompts_llm(_config))
        except api_logic.InvalidKeyRef as exc:  # raised before any write
            raise HTTPException(status_code=400, detail=str(exc)) from exc
        except SecretsUnavailable as exc:
            raise HTTPException(status_code=503, detail=str(exc)) from exc
    agents_api = sys.modules.get("localflow.agents.api")
    manager = agents_api.manager_if_built() if agents_api is not None else None
    if manager is not None and name.startswith("agent_"):
        manager.redactor.add(name, value)
        manager.redactor.refresh()
    return api_logic.secrets_status(_config)


@app.get("/api/perf")
def api_perf(window: str = perf_ledger.DEFAULT_WINDOW) -> Response:
    """Local speed summary from the perf ledger: numbers and labels only.

    The body is `perf_ledger.summary_json`, byte-identical to `lf-rs serve`.
    """
    try:
        summary = perf_ledger.summarize(window=window)
    except ValueError as exc:
        raise HTTPException(status_code=400, detail=str(exc)) from exc
    return Response(perf_ledger.summary_json(summary), media_type="application/json")


@app.get("/api/autostart")
def api_autostart() -> dict[str, str]:
    try:
        status = current().autostart_status()
    except (RuntimeError, OSError):
        status = "unavailable"
    return {"status": status}


@app.post("/api/autostart")
def api_autostart_update(body: dict) -> dict[str, str]:
    enabled = body.get("enabled")
    if type(enabled) is not bool:
        raise HTTPException(status_code=400, detail="enabled must be a boolean")
    try:
        if enabled:
            current().autostart_install()
        else:
            current().autostart_uninstall()
    except (RuntimeError, OSError) as exc:
        raise HTTPException(status_code=500, detail=str(exc)) from exc
    try:
        status = current().autostart_status()
    except (RuntimeError, OSError) as exc:
        raise HTTPException(status_code=500, detail=str(exc)) from exc
    return {"status": status}


@app.post("/transcribe")
async def transcribe(file: UploadFile, clean: int = 0) -> dict:
    start = time.monotonic()
    data = await file.read(MAX_UPLOAD_BYTES + 1)
    if len(data) > MAX_UPLOAD_BYTES:
        raise HTTPException(status_code=413, detail="upload too large")
    audio = await run_in_threadpool(_decode_audio, data)
    if audio.size == 0:
        raise HTTPException(status_code=400, detail="decoded audio is empty")
    text = await run_in_threadpool(_transcribe_sync, audio, bool(clean))
    elapsed_ms = int((time.monotonic() - start) * 1000)
    return {"text": text, "ms": elapsed_ms}


MAX_USER_NOTES_CHARS = 100_000
MAX_CHAT_QUESTION_CHARS = 2_000


MAX_TITLE_CHARS = 200


class MeetingStart(BaseModel):
    title: str = Field("Meeting", max_length=MAX_TITLE_CHARS)
    category: str = ""
    template: str = ""     # template id; empty = [meetings] default_template
    user_notes: str = ""   # notes typed before pressing start
    # True: name the notes automatically on save; False: the user typed the
    # title (kept as is, even "Meeting"); omitted: decided from the title
    # (empty or "Meeting" = automatic), as for older callers.
    auto_title: bool | None = None


class MeetingNotes(BaseModel):
    notes: str


class MeetingChat(BaseModel):
    question: str


def _templates() -> dict:
    return load_templates(_config.meeting_templates_dir)


@app.get("/meeting/templates")
def meeting_templates() -> dict:
    templates = _templates()
    default = _config.meeting_default_template
    if default not in templates:
        default = resolve_template(None, _config.meeting_templates_dir).id
    return {
        "default": default,
        "templates": [
            {"id": t.id, "name": t.name, "description": t.description,
             "sections": t.section_names()}
            for t in templates.values()
        ],
    }


@app.get("/meeting/status")
def meeting_status() -> dict:
    with _session_lock:  # snapshot so session and its meta can't disagree
        session, meta, last_saved = _session, dict(_session_meta), _last_saved
    live = None
    if session is not None and session.active:
        live = {
            "title": meta.get("title", "Meeting"),
            # True while the title is a stand-in that is named on save.
            "title_auto": bool(meta.get("title_auto")),
            "category": meta.get("category", "Other"),
            "template": meta.get("template", ""),
            "user_notes": meta.get("user_notes", ""),
            "system_audio": session.system_audio_status,
            "system_audio_error": session.system_audio_error,
            **_diarization_payload(session),
            "seconds": int(session.elapsed_seconds()),
            "segments": [
                {"stamp": s.stamp, "text": s.text, "source": s.source}
                for s in session.segments[-8:]
            ],
            "segment_count": len(session.segments),
        }
    return {
        "watching": (
            _config.meetings_enabled
            and _watcher.error == ""
            and _config.meeting_watch
        ),
        "watch_error": _watcher.error,
        "mic_busy": _watcher.mic_busy,
        "detected": _watcher.detected,
        "platform": _watcher.platform,
        "auto_start": _config.meeting_auto_start,
        "capture_system_audio": _config.capture_system_audio,
        "speaker_diarization": bool(_config.speaker_diarization),
        "session": live,
        "last_saved": last_saved,
        "chat_available": _chat_transcript_path() is not None,
    }


def _open_system_audio():
    """System audio source per config, or (None, reason). Never raises."""
    if not _config.capture_system_audio:
        return None, ""
    try:
        return open_system_audio(_config.sample_rate, _config.system_audio_device), ""
    except Exception as exc:  # noqa: BLE001 - a missing source means mic-only
        log.warning("system audio unavailable; mic only: %s", exc)
        return None, str(exc) or type(exc).__name__


def _open_diarization(config: Config | None = None):
    """Diarization collector per config (default: the live one), or (None, reason).
    Never raises. With the flag off nothing from localflow.diarization is imported."""
    if config is None:
        config = _config
    if not config.speaker_diarization:
        return None, ""
    try:
        from localflow.diarization.factory import build_diarization
        collector, reason = build_diarization(config)
    except Exception as exc:  # noqa: BLE001 - diarization is optional
        log.warning("speaker diarization unavailable: %s", exc)
        return None, str(exc) or type(exc).__name__
    # Attach per the snapshot the meeting starts with. Constructing the registry does no
    # I/O; every voiceprint read re-checks the live gate below (and in finalize/sidecar).
    if collector is not None and config.speaker_recognition:
        try:
            collector.registry = _speaker_registry()
            # The live gate, re-read by finalize after the queue drains and before each match.
            collector.recognition_allowed = _recognition_on
        except Exception as exc:  # noqa: BLE001 - labels still work without names
            log.warning("speaker recognition unavailable (%s)", type(exc).__name__)
    return collector, reason


def _diarization_state(session) -> tuple[str, str]:
    """(status, error) for a session; tolerant of sessions without the attributes."""
    error = getattr(session, "diarization_error", "") or ""
    status = getattr(session, "diarization_status", None)
    if status not in ("off", "collecting", "unavailable"):
        status = "unavailable" if error else "off"
    return status, error


def _diarization_payload(session) -> dict:
    status, error = _diarization_state(session)
    return {"diarization": status, "diarization_error": error}


def _close_diarization(session) -> None:
    """Stop a session's collector without finalizing. Never raises."""
    collector = getattr(session, "diarization", None)
    if collector is None:
        return
    try:
        collector.close()
    except Exception:
        log.exception("closing speaker diarization failed")


def _recognition_on() -> bool:
    """The one gate for every voiceprint read or write (design §4): both flags on."""
    return bool(_config.speaker_diarization and _config.speaker_recognition)


def _speaker_registry():
    """The voiceprint registry; imported on first use only (recognition on)."""
    from localflow.diarization.registry import FileSpeakerRegistry
    return FileSpeakerRegistry(meetings=_meeting_store())


def _require_recognition() -> None:
    if not _recognition_on():
        raise HTTPException(status_code=403, detail="speaker recognition is off")


def _finalize_diarization(session, segments) -> tuple[list, str, list[dict], dict, int | None]:
    """(segments, status, public speakers, private voice data, forget epoch).

    ``private`` maps speaker id to ``{"voiceprint_id", "centroid"}`` and is only non-empty
    when recognition was on through finalize; ``epoch`` is the registry's forget epoch read
    before finalize (None without recognition). Never raises; any problem keeps the original
    segments.
    """
    collector = getattr(session, "diarization", None)
    if collector is None:
        return segments, "off", [], {}, None
    epoch = None
    try:
        if getattr(collector, "registry", None) is not None:
            if _recognition_on():
                from localflow.diarization.registry import forget_epoch
                epoch = forget_epoch()
            else:  # turned off during the meeting: no voiceprint reads from here on
                collector.registry = None
        result = collector.finalize(segments)
        if result.status == "ok":
            speakers = [
                {"id": s.id, "label": s.label, "name": s.name, "source": s.source,
                 "seconds": round(float(s.seconds), 1)}
                for s in result.speakers
            ]
            private: dict = {}
            centroids = getattr(result, "centroids", None) or {}
            if epoch is not None and centroids:
                links = {s.id: s.voiceprint_id for s in result.speakers}
                private = {
                    sid: {"voiceprint_id": links.get(sid),
                          "centroid": [round(float(x), 6) for x in vec]}
                    for sid, vec in centroids.items() if sid in links
                }
            return list(result.segments), "ok", speakers, private, epoch
        status = result.status if result.status in ("channel", "failed", "timeout") else "failed"
    except Exception:
        log.exception("speaker diarization finalize failed; keeping channel labels")
        return segments, "failed", [], {}, None
    return segments, status, [], {}, None


def _meeting_store():
    """The meeting speaker sidecar store; imported on first use only."""
    from localflow.diarization.store import MeetingSpeakerStore
    return MeetingSpeakerStore()


def _write_speaker_sidecar(saved, session, segments, status: str, speakers: list[dict],
                           private: dict | None = None, epoch: int | None = None) -> None:
    """Persist the saved meeting's speaker record. Never raises; the save already succeeded.

    Voice data (``private``) is stored only if recognition is still on and no forget ran
    since finalize; the check and the save share the sidecar lock that forget holds.
    """
    try:
        from localflow.diarization.store import build_record
        rendered = {s.speaker_id: s.speaker for s in reversed(segments) if s.speaker_id is not None}
        speakers = [{**sp, "label": rendered.get(sp["id"], sp["label"])} for sp in speakers]
        embedder = getattr(getattr(getattr(session, "diarization", None), "embedder", None),
                           "id", None)
        if not isinstance(embedder, str):
            embedder = None
        store = _meeting_store()
        with store.lock:
            if private and epoch is not None and _recognition_on():
                from localflow.diarization.registry import forget_epoch
                if forget_epoch() == epoch:
                    speakers = [{**sp, **private.get(sp["id"], {})} for sp in speakers]
            record = build_record(
                meeting_id=saved.meeting_id,
                log_path=str(saved.log_path),
                notes_path=str(saved.notes_path),
                started_at=session.started_at.isoformat(timespec="seconds"),
                embedder=embedder,
                status=status,
                speakers=speakers,
                segments=segments,
            )
            store.save(record)
    except Exception:
        log.exception("writing meeting speaker data failed; notes still saved")


def _refresh_speaker_flags() -> Config:
    """Adopt the on-disk speaker flags now, ahead of the watcher's next poll, and return
    the config this meeting starts with. Only _LIVE_SPEAKER_FLAGS are read; every other
    setting keeps the watcher's path. A missing file (no legacy migration), an unreadable
    or an invalid one keeps the current settings, as the watcher does. Never raises."""
    global _config
    with _config_lock:
        try:
            # Read-only: only the active v2 file, never defaults or legacy migration.
            fresh = read_config_file(config_path())
        except FileNotFoundError:
            fresh = None
        # TypeError: valid TOML with a wrongly typed value, e.g. config_version = "2".
        except (ConfigError, OSError, ValueError, TypeError) as exc:
            log.warning("config reload skipped: %s", exc)
            fresh = None
        if fresh is not None:
            speaker = {name: getattr(fresh, name) for name in sorted(_LIVE_SPEAKER_FLAGS)
                       if getattr(_config, name) != getattr(fresh, name)}
            if speaker:
                _config = replace(_config, **speaker)
                log.info("settings updated without restart: %s", ", ".join(speaker))
        return _config


def _start_session(title: str, category: str, template: str = "",
                   user_notes: str = "", *, auto_title: bool | None = None) -> dict:
    """Claim the session slot, then open the mic. Shared by HTTP and the watcher.

    `auto_title`: the title is a placeholder to be replaced by a generated one
    when the notes are saved. By default that is decided from the title itself
    (empty or the "Meeting" the Hub and web page fill in); the watcher passes
    True for its "<Platform> meeting". A title the user typed is kept as is.
    """
    global _session, _session_meta, _last_saved, _session_state
    if not (title or "").strip():
        auto_title, title = True, ""  # nothing typed: always name it on save
    elif auto_title is None:
        auto_title = is_default_title(title)
    template_id = template or _config.meeting_default_template
    if template and template not in _templates():
        raise HTTPException(status_code=400, detail=f"unknown template {template!r}")
    if len(user_notes) > MAX_USER_NOTES_CHARS:
        raise HTTPException(status_code=413, detail="notes too long")
    with _session_lock:
        if _session_state != "idle":
            raise HTTPException(
                status_code=409, detail="a meeting session is already running"
            )
        _session_state = "starting"  # slot claimed; nobody else can start or stop

    # Outside the lock: the first _get_transcriber() loads a whisper model and
    # the mic open can block. "starting" already excludes everyone else.
    category = category or _watcher.platform or "Other"
    _watcher.pause()  # we hold the mic now; don't self-detect
    try:
        system_audio, system_error = _open_system_audio()
        collector, diarization_error = _open_diarization(_refresh_speaker_flags())
        extra = {"diarization": collector} if collector is not None else {}
        session = MeetingSession(
            _get_transcriber(),
            _transcribe_lock,
            sample_rate=_config.sample_rate,
            chunk_seconds=_config.meeting_chunk_seconds,
            system_audio=system_audio,
            **extra,
        )
        session.system_audio_error = system_error
        if diarization_error:
            session.diarization_error = diarization_error
        session.start()
    except Exception as exc:  # noqa: BLE001 - cleanup boundary: always release the slot
        _watcher.resume()
        with _session_lock:
            _session_state = "idle"
        raise HTTPException(status_code=500, detail=f"mic open failed: {exc}")

    with _session_lock:
        _session = session
        _session_meta = {
            "title": title or "Meeting",
            "title_auto": bool(auto_title),
            "category": category,
            "template": template_id,
            "user_notes": user_notes,
        }
        _last_saved = None
        _session_state = "running"
    if _config.sounds_enabled:
        sounds.play("start")
    return {
        "ok": True,
        "category": category,
        "template": template_id,
        "system_audio": session.system_audio_status,
        "system_audio_error": session.system_audio_error,
        **_diarization_payload(session),
    }


def _on_meeting_detected(platform: str) -> None:
    """Watcher-thread callback: auto-start a session on detection."""
    if not _config.meeting_auto_start or not _config.meeting_watch:
        return
    with _session_lock:
        if _session_state != "idle":
            return  # cheap pre-check; _start_session re-checks atomically
    title = f"{platform} meeting" if platform and platform != "Other" else "Meeting"
    try:
        _start_session(title, "", auto_title=True)
        log.info("auto-started meeting session (platform=%s)", platform)
    except HTTPException as exc:
        log.warning("auto-start skipped: %s", exc.detail)


@app.post("/meeting/start")
def meeting_start(body: MeetingStart) -> dict:
    return _start_session(
        body.title, body.category, body.template, body.user_notes,
        auto_title=body.auto_title,
    )


@app.post("/meeting/notes")
def meeting_notes(body: MeetingNotes) -> dict:
    """Save the in-meeting notepad; the latest save is what gets enhanced on stop."""
    if len(body.notes) > MAX_USER_NOTES_CHARS:
        raise HTTPException(status_code=413, detail="notes too long")
    with _session_lock:
        if _session_state != "running":
            raise HTTPException(status_code=409, detail="no meeting session running")
        _session_meta["user_notes"] = body.notes
    return {"ok": True, "chars": len(body.notes)}


def _chat_transcript_path() -> Path | None:
    with _session_lock:
        last_saved = _last_saved
    if last_saved and last_saved.get("log_path"):
        path = Path(last_saved["log_path"])
        if path.is_file() and not path.is_symlink():
            return path
    # After a restart _last_saved is gone; fall back to the newest log on disk,
    # confined to the configured vault.
    vault_root = Path(_config.vault_path).expanduser().resolve()
    logs_dir = Path(_config.vault_path).expanduser() / _config.logs_folder
    try:
        if not logs_dir.resolve().is_relative_to(vault_root):
            return None
    except OSError:
        return None
    candidate = latest_transcript_log(logs_dir)
    if candidate is None:
        return None
    try:
        if candidate.is_symlink() or not candidate.resolve().is_relative_to(vault_root):
            return None
    except OSError:
        return None
    return candidate


@app.post("/meeting/chat")
async def meeting_chat(body: MeetingChat) -> dict:
    """Answer a question about the last saved meeting from its transcript."""
    question = body.question.strip()
    if not question:
        raise HTTPException(status_code=400, detail="question is empty")
    if len(question) > MAX_CHAT_QUESTION_CHARS:
        raise HTTPException(status_code=413, detail="question too long")
    path = _chat_transcript_path()
    if path is None:
        raise HTTPException(status_code=404, detail="no saved meeting transcript yet")
    transcript = read_transcript_log(path)

    def _answer() -> str:
        return answer_question(_summarizer.llm, transcript, question)

    config = _config
    started = time.monotonic()
    try:
        answer = await run_in_threadpool(_answer)
    except Exception as exc:
        _record_perf(config, "meeting_chat", False, started, llm=True)
        log.exception("meeting chat failed")
        raise HTTPException(status_code=502, detail=f"LLM error: {exc}")
    _record_perf(config, "meeting_chat", True, started, llm=True)
    return {"answer": answer, "log_path": str(path)}


MAX_RECALL_QUESTION_CHARS = 1_000


class RecallRequest(BaseModel):
    question: str
    since: str | None = None
    k: int = 8
    llm: bool = True


@app.post("/api/recall")
async def api_recall(body: RecallRequest) -> dict:
    """Search dictation history, transcripts and notes; optionally answer with the LLM.

    Lives under /api/ so the token middleware applies even to loopback POSTs: this
    exposes everything the user has said.
    """
    question = body.question.strip()
    if not question:
        raise HTTPException(status_code=400, detail="question is empty")
    if len(question) > MAX_RECALL_QUESTION_CHARS:
        raise HTTPException(status_code=413, detail="question too long")
    if not 1 <= body.k <= 20:
        raise HTTPException(status_code=400, detail="k must be between 1 and 20")
    try:
        recall_logic.parse_since(body.since)
    except ValueError as exc:
        raise HTTPException(status_code=400, detail=str(exc))
    kwargs = {
        "store": _get_history() if _config.history_enabled else None,
        "vault_path": _config.vault_path,
        "notes_folder": _config.notes_folder,
        "logs_folder": _config.logs_folder,
        "k": body.k,
        "since": body.since,
        "cite_speakers": bool(_config.speaker_diarization),
    }

    def _run():
        if not body.llm:
            return recall_logic.search(question, **kwargs)
        return recall_logic.recall(question, llm=_summarizer.llm, **kwargs)

    config = _config
    started = time.monotonic()
    try:
        result = await run_in_threadpool(_run)
    except Exception as exc:
        _record_perf(config, "recall", False, started, llm=body.llm)
        log.exception("recall failed")
        raise HTTPException(status_code=500, detail=f"recall failed: {exc}")
    _record_perf(config, "recall", True, started, llm=body.llm)
    return result.to_dict()


def _write_prompt_files(prompts_md: str, title: str, started_at: datetime) -> dict:
    """Extract work prompts to files + queue. Never fails the meeting save."""
    prompts_dir = Path(_config.prompts_dir).expanduser()
    prompts = parse_work_prompts(prompts_md)
    if not prompts:
        return {}
    paths = write_prompts(prompts, title, started_at, prompts_dir)
    _queue.add(prompts, paths, title)
    return {"prompts": len(paths), "prompts_dir": str(prompts_dir)}


def _recovery_root() -> Path:
    """Where a recovery note goes when the vault cannot take it: outside the
    vault, and apart from the speaker sidecars in ~/.localflow/meetings.
    Resolved at every call (a seam for tests); creates nothing."""
    return Path.home() / ".localflow" / "meeting-recovery"


def _checkpoint_meeting(session, meta: dict, segments=None,
                        duration_seconds: float | None = None):
    """Save the meeting's transcript and the user's notes as a "<title> (recovery)"
    note, in the vault or else under _recovery_root(). Without `segments` and
    `duration_seconds` it saves what the session holds now: the note written
    before capture stops, as stopping can block or fail. After the stop it is
    written again with the whole transcript, before diarization and every LLM
    step (_replace_recovery); the final note replaces it (_remove_recovery).
    Returns the SavedNote, or None when nothing could be saved. Never raises."""
    global _last_saved
    try:
        started_at = getattr(session, "started_at", None)
        if started_at is None:
            log.warning("meeting recovery note skipped: the session has no start time")
            return None
        if segments is None:  # capture still runs: a copy of what is transcribed so far
            segments = list(getattr(session, "segments", None) or [])
        if duration_seconds is None:
            duration_seconds = session.elapsed_seconds()
        user_notes = meta.get("user_notes", "")
        note = {
            "title": f"{meta.get('title') or 'Meeting'} (recovery)",
            "category": meta.get("category") or "Other",
            "started_at": started_at,
            "duration_seconds": duration_seconds,
            "notes_md": user_notes,
            "segments": segments,
            "user_notes": user_notes,
            "template": str(meta.get("template") or ""),
            "generated_title": False,
        }
        try:
            saved = _writer.write(**note)
        except Exception:
            log.warning("could not save the meeting recovery note in the vault; "
                        "saving it outside the vault", exc_info=True)
            root = _recovery_root()
            root.mkdir(parents=True, exist_ok=True)
            try:
                root.chmod(0o700)  # a transcript outside the vault: owner only
            except OSError as exc:
                log.warning("could not make the meeting recovery folder private: %s", exc)
            # Fixed folders, never the configured ones: an absolute or ".." folder
            # would put the transcript outside this private root.
            saved = ObsidianWriter(str(root), "notes", "transcripts").write(**note)
        with _session_lock:
            _last_saved = {"title": saved.title, "notes_path": str(saved.notes_path),
                           "log_path": str(saved.log_path), "recovery": True}
        return saved
    except Exception:
        log.exception("could not save the meeting recovery note")
        return None


def _remove_recovery(saved) -> None:
    """Delete a recovery note once a newer one or the final note is saved.
    Best effort."""
    if saved is None:
        return
    for path in (saved.notes_path, saved.log_path):
        try:
            Path(path).unlink()
        except OSError as exc:
            log.warning("could not remove completed meeting recovery: %s", exc)


def _replace_recovery(previous, current):
    """The newer recovery note, once written, replaces the older one; when it
    could not be written (None) the older one stays. Returns the one kept."""
    if current is None:
        return previous
    _remove_recovery(previous)
    return current


@app.post("/meeting/stop")
async def meeting_stop() -> dict:
    global _session, _session_state
    with _session_lock:
        if _session_state != "running" or _session is None:
            raise HTTPException(status_code=409, detail="no meeting session running")
        session = _session
        meta = dict(_session_meta)
        # Release the slot and mark it draining before the slow work below, so a
        # second /meeting/stop or an auto-start sees "stopping" and bounces.
        _session = None
        _session_state = "stopping"

    def _finish() -> dict:
        global _last_saved
        # The transcript so far, on disk before capture stops: stopping waits for
        # the last chunk's transcription, which can block or fail.
        recovery = _checkpoint_meeting(session, meta)
        finalized = False
        try:
            try:
                segments = session.stop()
                # Fixed when capture stops: the steps below are not meeting time.
                duration_seconds = session.elapsed_seconds()
                if _config.sounds_enabled:
                    sounds.play("stop")
            finally:
                # The call may still hold the mic: stay quiet until it goes idle
                # rather than detecting it again and starting another recording.
                # Also when stopping failed, which would leave detection paused.
                _watcher.resume_quiet()
            # The whole transcript, on disk before diarization and every LLM step:
            # if one of them or the final write fails, it is still saved. It
            # replaces the first note once written; otherwise that one stays.
            recovery = _replace_recovery(
                recovery, _checkpoint_meeting(session, meta, segments, duration_seconds))
            segments, diarization_status, speakers, private, epoch = _finalize_diarization(
                session, segments)
            finalized = True
        finally:
            if not finalized:  # capture shutdown failed: don't leave the worker running
                _close_diarization(session)
        # Snapshot the summary client and config together before a reload can
        # change the provider or model for the title.
        with _config_lock:
            summarizer = _summarizer
            config = _config
        transcript = format_transcript(segments)
        template = resolve_template(meta.get("template"), config.meeting_templates_dir)
        user_notes = meta.get("user_notes", "")
        summarize_started = time.monotonic()
        try:
            notes_md = summarizer.summarize(transcript, user_notes=user_notes, template=template)
        except Exception:
            _record_perf(config, "meeting_summarize", False, summarize_started, llm=True)
            raise
        _record_perf(config, "meeting_summarize", True, summarize_started, llm=True)
        title = meta.get("title", "Meeting")
        title_from_model = False
        auto_title = bool(meta.get("title_auto"))
        if auto_title:
            # Never fails the save: any problem gives "Meeting Nov 16, 10:30 AM".
            title_llm = summarizer.llm
            fast_config = fast_model_config(config)
            if fast_config is not None:
                try:
                    title_llm = build_llm(fast_config, timeout=300, num_ctx=8192)
                except Exception as exc:
                    log.warning("meeting title client unavailable (%s); using the date",
                                type(exc).__name__)
                    title_llm = None
            title, title_from_model = generate_title(
                title_client(title_llm), transcript, user_notes, session.started_at,
            )
        extra: dict = {}
        if config.work_prompts:
            prompts_md = _prompt_gen.generate(notes_md)
            if prompts_md:
                notes_md += f"\n\n## Suggested Work Prompts\n\n{prompts_md}"
                try:
                    extra = _write_prompt_files(prompts_md, title, session.started_at)
                except Exception:
                    log.exception("writing work prompts failed; notes still saved")
        saved = _writer.write(
            title=title,
            category=meta.get("category", "Other"),
            started_at=session.started_at,
            duration_seconds=duration_seconds,
            notes_md=notes_md,
            segments=segments,
            user_notes=user_notes,
            template=template.id,
            generated_title=auto_title,
        )
        if getattr(saved, "meeting_id", None) and speakers:
            _write_speaker_sidecar(saved, session, segments, diarization_status, speakers,
                                   private, epoch)
        _remove_recovery(recovery)  # the final note is saved
        payload = {
            "title": saved.title,
            "title_generated": title_from_model,
            "notes_path": str(saved.notes_path),
            "log_path": str(saved.log_path),
            "segments": len(segments),
            "template": template.id,
            "enhanced": bool(user_notes.strip()),
            "meeting_id": getattr(saved, "meeting_id", None),
            "diarization": diarization_status,
            "speakers": speakers,
            **extra,
        }
        with _session_lock:
            _last_saved = payload
        return payload

    try:
        return await run_in_threadpool(_finish)
    finally:
        with _session_lock:
            _session_state = "idle"
        _release_stale_transcriber()  # a speech model change waited for this meeting


@app.post("/meeting/dismiss")
def meeting_dismiss() -> dict:
    _watcher.dismiss()
    return {"ok": True}


# ---- meeting speakers: rename/merge on a saved meeting's sidecar + transcript.
# Under /api/ so the token always applies; the notes file is never touched.

def _speakers_response(meeting_id: str, record: dict) -> dict:
    from localflow.diarization.store import public_speakers
    return {"meeting_id": meeting_id, "speakers": public_speakers(record)}


def _speaker_record(store, meeting_id: str) -> dict:
    record = store.load(meeting_id)
    if record is None:
        raise HTTPException(status_code=404, detail="no speaker data for this meeting")
    return record


def _sidecar_transcript(record: dict) -> Path:
    log_path = record.get("log_path")
    resolved = vault_notes_path(log_path, _config.vault_path)
    if resolved:
        notes_path = record.get("notes_path")
        try:
            is_notes = isinstance(notes_path, str) and (
                Path(notes_path).expanduser().resolve() == Path(resolved))
        except (OSError, RuntimeError, ValueError):
            is_notes = False
        if is_notes:
            raise HTTPException(status_code=409, detail="transcript is the meeting notes file")
        return Path(resolved)
    try:
        exists = isinstance(log_path, str) and Path(log_path).expanduser().is_file()
    except (OSError, ValueError):
        exists = False
    if not exists:
        raise HTTPException(status_code=404, detail="transcript file not found")
    raise HTTPException(status_code=409, detail="transcript is outside the meeting vault")


def _apply_speaker_edit(store, meeting_id: str, record: dict, updated: dict,
                        lines, old: str, new: str) -> dict:
    """Rewrite the transcript, then save the sidecar. Caller holds ``store.lock``."""
    global _last_saved
    from localflow.diarization.store import frontmatter_speakers, public_speakers
    path = _sidecar_transcript(record)
    try:
        changed = relabel_transcript(path, lines, old, new,
                                     speakers=frontmatter_speakers(updated),
                                     meeting_id=meeting_id)
    except FileNotFoundError:
        raise HTTPException(status_code=404, detail="transcript file not found") from None
    except TranscriptChanged as exc:
        raise HTTPException(status_code=409, detail=str(exc)) from None
    except UnicodeError:
        raise HTTPException(status_code=409, detail="transcript is not readable") from None
    except OSError:
        log.exception("rewriting transcript failed")
        raise HTTPException(status_code=500, detail="could not rewrite the transcript") from None
    try:
        store.save(updated)
    except Exception:
        log.exception("saving meeting speaker data failed")
        raise HTTPException(
            status_code=500, detail="transcript updated but speaker data could not be saved",
        ) from None
    log.info("meeting speakers updated: %d transcript lines, %d speakers",
             changed, len(updated["speakers"]))
    with _session_lock:
        if _last_saved and _last_saved.get("meeting_id") == meeting_id:
            _last_saved = {**_last_saved, "speakers": public_speakers(updated)}
    return _speakers_response(meeting_id, updated)


@app.get("/api/meetings/{meeting_id}/speakers")
def api_meeting_speakers(meeting_id: str) -> dict:
    """A saved meeting's speakers (no voiceprint data). Under /api/ so the token always applies."""
    store = _meeting_store()
    return _speakers_response(meeting_id, _speaker_record(store, meeting_id))


@app.put("/api/meetings/{meeting_id}/speakers/{speaker_id}")
def api_meeting_speaker_rename(meeting_id: str, speaker_id: str, body: dict) -> dict:
    """Rename one speaker in a saved meeting's transcript and sidecar."""
    from localflow.diarization.store import find_speaker, rename_speaker, speaker_lines
    name = clean_speaker_name(body.get("name"))
    if name is None:
        raise HTTPException(status_code=400, detail="invalid speaker name")
    store = _meeting_store()
    with store.lock:
        record = _speaker_record(store, meeting_id)
        speaker = find_speaker(record, speaker_id)
        if speaker is None:
            raise HTTPException(status_code=404, detail="unknown speaker")
        if speaker["label"] == name:
            return _speakers_response(meeting_id, record)
        return _apply_speaker_edit(store, meeting_id, record,
                                   rename_speaker(record, speaker_id, name),
                                   speaker_lines(record, speaker_id), speaker["label"], name)


@app.post("/api/meetings/{meeting_id}/speakers/merge")
def api_meeting_speakers_merge(meeting_id: str, body: dict) -> dict:
    """Merge one speaker of a saved meeting into another."""
    from localflow.diarization.store import find_speaker, merge_speakers, speaker_lines
    from_id, into_id = body.get("from"), body.get("into")
    if not (isinstance(from_id, str) and isinstance(into_id, str) and from_id and into_id) \
            or from_id == into_id:
        raise HTTPException(status_code=400,
                            detail="from and into must be two different speaker ids")
    store = _meeting_store()
    with store.lock:
        record = _speaker_record(store, meeting_id)
        source, target = find_speaker(record, from_id), find_speaker(record, into_id)
        if source is None or target is None:
            raise HTTPException(status_code=404, detail="unknown speaker")
        new = clean_speaker_name(target["label"])
        if new is None:
            raise HTTPException(status_code=409, detail="speaker data is not usable")
        return _apply_speaker_edit(store, meeting_id, record,
                                   merge_speakers(record, from_id, into_id),
                                   speaker_lines(record, from_id), source["label"], new)


# ---- enrolled voiceprints (slice B9). Every route needs the token (/api/) AND both
# speaker flags: with recognition off nothing here reads or writes voice data, the
# forget routes included; turning recognition off deletes nothing. Raw enrollment audio
# and the export (the only response holding vectors) are additionally loopback-only.

MAX_SPEAKER_JSON_BYTES = 64 * 1024
# Headers a reverse proxy (tailscale serve, nginx, ...) adds; their presence means the
# loopback peer is relaying someone else.
_PROXY_HEADERS = ("forwarded", "via", "x-real-ip", "true-client-ip", "cf-connecting-ip")
_PROXY_HEADER_PREFIXES = ("x-forwarded-", "x-original-", "tailscale-")


def _peer_is_loopback(host: object) -> bool:
    import ipaddress
    try:
        ip = ipaddress.ip_address(str(host))
    except ValueError:
        return False  # TestClient's default "testclient", a hostname, or nothing
    mapped = getattr(ip, "ipv4_mapped", None)
    return (mapped or ip).is_loopback


def _host_header_is_loopback(host_header: str) -> bool:
    """``localhost`` or any loopback IP literal (127.0.0.0/8, ::1, IPv4-mapped), judged
    like the peer; the shared ``_host_is_loopback`` used by the token middleware is unchanged."""
    try:
        host = urlparse(f"//{host_header}").hostname
    except ValueError:
        return False
    return (host or "").lower() == "localhost" or _peer_is_loopback(host)


def _request_is_local(request: Request) -> bool:
    """True only for a direct request from this computer: loopback peer, loopback Host,
    and no proxy/forwarding headers (a local proxy makes every peer look like loopback)."""
    if not _peer_is_loopback(request.client.host if request.client else None):
        return False
    if not _host_header_is_loopback(request.headers.get("Host", "")):
        return False
    names = {k.decode("latin-1").lower() for k, _ in request.headers.raw}
    return not any(n in _PROXY_HEADERS or n.startswith(_PROXY_HEADER_PREFIXES) for n in names)


def _require_local(request: Request, what: str) -> None:
    if not _request_is_local(request):
        raise HTTPException(status_code=403, detail=f"{what} is only available on this computer")


@contextmanager
def _registry_errors():
    """Map registry errors to safe HTTP errors (fixed messages; never a name or a vector)."""
    from localflow.diarization import registry as reg
    try:
        yield
    except reg.InvalidName:
        raise HTTPException(status_code=400, detail="invalid speaker name") from None
    except reg.UnknownVoiceprint:
        raise HTTPException(status_code=404, detail="unknown speaker") from None
    except (reg.AmbiguousName, reg.EnrollmentInterrupted, reg.RegistryUnreadable) as exc:
        raise HTTPException(status_code=409, detail=str(exc)) from None
    except (reg.BadVector, reg.UnsupportedModel) as exc:
        raise HTTPException(status_code=400, detail=str(exc)) from None
    except reg.ErasureIncomplete as exc:
        parts = [f"voice data in {exc.failed} meeting file(s)"] if exc.failed else []
        if getattr(exc, "audio_failed", 0):
            parts.append(f"{exc.audio_failed} voice-data file(s)")
        raise HTTPException(
            status_code=500,
            detail=f"forgot {exc.forgotten} speaker(s), but {' and '.join(parts)} "
                   "could not be erased",
        ) from None
    except (reg.RegistryError, OSError) as exc:
        log.warning("speaker registry error (%s)", type(exc).__name__)
        raise HTTPException(status_code=500, detail="speaker registry error") from None


async def _bounded_body(request: Request, limit: int) -> bytes:
    """The request body, refusing (413) more than ``limit`` bytes before reading them."""
    try:
        declared = int(request.headers.get("Content-Length") or 0)
    except ValueError:
        declared = 0
    if declared > limit:
        raise HTTPException(status_code=413, detail="upload too large")
    body = bytearray()
    async for chunk in request.stream():
        body += chunk
        if len(body) > limit:
            raise HTTPException(status_code=413, detail="upload too large")
    return bytes(body)


async def _json_object(request: Request) -> dict:
    """A bounded JSON object body (400 otherwise)."""
    try:
        body = json.loads(await _bounded_body(request, MAX_SPEAKER_JSON_BYTES))
    except (ValueError, RecursionError):
        raise HTTPException(status_code=400, detail="invalid JSON") from None
    if not isinstance(body, dict):
        raise HTTPException(status_code=400, detail="expected a JSON object")
    return body


async def _enroll_upload(request: Request) -> tuple[object, bytes]:
    """(name field, audio bytes) from a bounded multipart body, parsed in memory only:
    the spool limit exceeds the body cap, so no temporary file is ever written."""
    from starlette.datastructures import Headers, UploadFile
    from starlette.formparsers import MultiPartException, MultiPartParser

    body = await _bounded_body(request, MAX_UPLOAD_BYTES + 64 * 1024)

    class _InMemoryParser(MultiPartParser):
        spool_max_size = len(body) + 1

    async def stream():
        yield body

    try:
        form = await _InMemoryParser(Headers(scope=request.scope), stream(), max_files=1,
                                     max_fields=1, max_part_size=1024).parse()
    except MultiPartException:
        raise HTTPException(status_code=400, detail="invalid upload") from None
    try:
        upload = form.get("file")
        if not isinstance(upload, UploadFile):
            raise HTTPException(status_code=400, detail="missing audio file")
        data = await upload.read(MAX_UPLOAD_BYTES + 1)
        if len(data) > MAX_UPLOAD_BYTES:
            raise HTTPException(status_code=413, detail="upload too large")
        return form.get("name"), data
    finally:
        await form.close()


def _enroll_from_meeting(body: dict):
    from localflow.diarization.store import find_speaker
    _require_recognition()  # recheck: the gate may have closed while the body was read
    name = clean_speaker_name(body.get("name"))
    if name is None:
        raise HTTPException(status_code=400, detail="invalid speaker name")
    meeting_id, speaker_id = body.get("meeting_id"), body.get("speaker_id")
    if not (isinstance(meeting_id, str) and isinstance(speaker_id, str)):
        raise HTTPException(status_code=400, detail="meeting_id and speaker_id are required")
    registry = _speaker_registry()
    store = _meeting_store()
    with store.lock:  # forget takes the same lock first: no enrollment from erased data
        record = _speaker_record(store, meeting_id)
        speaker = find_speaker(record, speaker_id)
        if speaker is None:
            raise HTTPException(status_code=404, detail="unknown speaker")
        centroid, embedder = speaker.get("centroid"), record.get("embedder")
        if not isinstance(embedder, str) or not centroid:
            raise HTTPException(status_code=409, detail="this meeting has no stored voice data")
        _require_recognition()  # last check right before voice data is stored
        with _registry_errors():
            vp = registry.enroll(name, [np.asarray(centroid, dtype=np.float32)], embedder)
        speaker["voiceprint_id"] = vp.id
        try:
            store.save(record)
        except Exception as exc:  # noqa: BLE001 - the voiceprint exists; the link is optional
            log.warning("linking the meeting speaker failed (%s)", type(exc).__name__)
    return vp


# Enrollment clips have their own bound, independent of dictation's max_recording_seconds
# (0 = unlimited there): the longest `lf speakers enroll --record`. Longer is refused, never cut.
ENROLL_MAX_SECONDS = 300


def _run_ffmpeg_seekable(data: bytes, max_seconds: int,
                         expected_epoch: int | None = None) -> subprocess.CompletedProcess:
    """Decode an ISO BMFF clip from a private staged copy in the voiceprint folder (0600 in
    0700), deleted as soon as ffmpeg exits: an M4A/MP4 with its index after the audio needs
    seeking. A copy a killed server leaves is swept at startup and by forget --all."""
    _require_recognition()  # an opt-out during the pipe attempt: never write raw audio
    with _speaker_registry().staged_audio(data, expected_epoch=expected_epoch) as path:
        return _run_ffmpeg(b"", max_seconds, source=path)


_BMFF_PADDING_BOXES = (b"free", b"skip", b"wide")


def _is_iso_bmff(data: bytes) -> bool:
    """True for ISO BMFF (M4A/MP4) bytes: an ``ftyp`` box first, after at most a few
    free/skip/wide padding boxes."""
    offset = 0
    for _ in range(4):
        if len(data) < offset + 8:
            return False
        size = int.from_bytes(data[offset:offset + 4], "big")
        kind = data[offset + 4:offset + 8]
        if kind == b"ftyp":
            return 16 <= size <= len(data) - offset  # major brand + minor version at least
        if kind not in _BMFF_PADDING_BOXES or size < 8:
            return False
        offset += size
    return False


def _decode_enrollment_audio(data: bytes, *, expected_epoch: int | None = None) -> np.ndarray:
    """16 kHz mono float32 of an enrollment clip, at most ENROLL_MAX_SECONDS long.

    Tries the stdin pipe first, as /transcribe does. Only an ISO BMFF (M4A/MP4) clip that
    yields no audio there (its index can follow the audio) is retried from a seekable
    staged copy; nothing else ever touches disk. ``expected_epoch``: the forget epoch read
    before decoding; a forget since then refuses to stage. Errors are fixed messages.
    """
    limit = ENROLL_MAX_SECONDS + 1  # decode one second past the bound to detect overflow
    try:
        proc = _run_ffmpeg(data, limit)
        if not proc.stdout and _is_iso_bmff(data):
            proc = _run_ffmpeg_seekable(data, limit, expected_epoch)
    except FileNotFoundError:
        raise HTTPException(status_code=500,
                            detail="ffmpeg not installed (brew install ffmpeg)") from None
    except subprocess.TimeoutExpired:
        raise HTTPException(status_code=400, detail="audio decode timed out") from None
    if proc.returncode != 0 or not proc.stdout:
        raise HTTPException(status_code=400, detail="could not decode the audio")
    audio = np.frombuffer(proc.stdout, dtype=np.float32)
    if audio.size > ENROLL_MAX_SECONDS * 16000:
        raise HTTPException(
            status_code=400,
            detail=f"recording is longer than {ENROLL_MAX_SECONDS} seconds; use a shorter clip")
    return audio


def _enroll_from_audio(name: str, data: bytes):
    """Decode, embed and enroll. The audio is not retained; only an M4A/MP4 that needs seeking
    is briefly copied to a private temporary file (see _run_ffmpeg_seekable)."""
    from localflow.diarization.factory import build_embedder
    from localflow.diarization.registry import forget_epoch
    from localflow.diarization.types import DiarizationUnavailable
    epoch = forget_epoch()  # a forget during the slow work below voids this enrollment
    with _registry_errors():  # staging refusals/failures: fixed 409/500 messages
        audio = _decode_enrollment_audio(data, expected_epoch=epoch)
    del data
    if audio.size == 0:
        raise HTTPException(status_code=400, detail="decoded audio is empty")
    if rms_dbfs(audio) < _config.silence_threshold_dbfs:
        raise HTTPException(status_code=400, detail="no speech detected")
    try:
        embedder = build_embedder(_config)
        vector = embedder.embed(audio, 16000)
    except DiarizationUnavailable as exc:
        raise HTTPException(status_code=503, detail=str(exc) or "voice model unavailable") \
            from None
    except Exception as exc:  # noqa: BLE001 - backend failure; no audio detail in the log
        log.warning("speaker enrollment embedding failed (%s)", type(exc).__name__)
        raise HTTPException(status_code=500, detail="could not analyse the audio") from None
    del audio
    _require_recognition()  # still on after the slow part
    with _registry_errors():
        return _speaker_registry().enroll(name, [vector], embedder.id, expected_epoch=epoch)


@app.get("/api/speakers")
def api_speakers() -> dict:
    """Enrolled voiceprints (no vectors). 403 while speaker recognition is off."""
    _require_recognition()
    from localflow.diarization.registry import embedder_id_for_backend, public
    with _registry_errors():
        return {"speakers": [public(vp) for vp in _speaker_registry().list()],
                # The embedder this server's config uses (no model load): a voice with
                # another model_id is inert here and needs re-enrollment.
                "embedder": embedder_id_for_backend(_config.diarization_backend)}


@app.post("/api/speakers", status_code=201)
async def api_speakers_enroll(request: Request) -> dict:
    """Enroll a voice: JSON ``{name, meeting_id, speaker_id}`` from a meeting saved with
    recognition on, or multipart ``file`` + ``name`` (local only; the audio is not retained:
    it is decoded in memory, except that an M4A/MP4 needing seeking gets a short-lived private
    temporary copy, deleted right after decoding). The gate is checked before the body is
    read."""
    _require_recognition()
    from localflow.diarization.registry import public
    content_type = request.headers.get("Content-Type", "").split(";")[0].strip().lower()
    if content_type == "application/json":
        vp = await run_in_threadpool(_enroll_from_meeting, await _json_object(request))
    elif content_type == "multipart/form-data":
        _require_local(request, "enrolling from audio")
        raw_name, data = await _enroll_upload(request)
        name = clean_speaker_name(raw_name)
        if name is None:
            raise HTTPException(status_code=400, detail="invalid speaker name")
        vp = await run_in_threadpool(_enroll_from_audio, name, data)
    else:
        raise HTTPException(status_code=415, detail="send JSON or a multipart audio upload")
    return public(vp)


@app.get("/api/speakers/export")
def api_speakers_export(request: Request) -> Response:
    """ZIP of registry.json + <id>.npy: the only response holding vectors. Local only."""
    _require_recognition()
    _require_local(request, "export")
    with _registry_errors():
        data = _speaker_registry().export_zip()
    return Response(content=data, media_type="application/zip", headers={
        **_NO_STORE, "X-Content-Type-Options": "nosniff",
        "Content-Disposition": 'attachment; filename="localflow-speakers.zip"',
    })


def _rename_voiceprint(ref: str, body: dict) -> dict:
    from dataclasses import replace as replace_voiceprint

    from localflow.diarization.registry import public
    _require_recognition()  # recheck: the gate may have closed while the body was read
    name = clean_speaker_name(body.get("name"))
    if name is None:
        raise HTTPException(status_code=400, detail="invalid speaker name")
    registry = _speaker_registry()
    # Lookup + write under one registry lock, so no rename/forget can slip in between;
    # the reply is built from that same lookup (rename() itself returns None).
    with _registry_errors(), registry.lock:
        vp = registry.find(ref)
        registry.rename(vp.id, name)
    return public(replace_voiceprint(vp, name=name))


@app.patch("/api/speakers/{ref}")
async def api_speaker_rename(ref: str, request: Request) -> dict:
    """Rename an enrolled voice (by id or name) for later meetings; past transcripts stay.
    The body is only read once the gate passed."""
    _require_recognition()
    body = await _json_object(request)
    return await run_in_threadpool(_rename_voiceprint, ref, body)


@app.delete("/api/speakers/{ref}")
def api_speaker_forget(ref: str) -> dict:
    """Forget one voice (by id or name) and erase every stored centroid from all meeting
    speaker data. Names already in transcripts are left as they are."""
    _require_recognition()
    registry = _speaker_registry()
    with _registry_errors():
        return {"forgotten": registry.forget(registry.find(ref).id)}


@app.delete("/api/speakers")
def api_speakers_forget_all() -> dict:
    """Forget every voice and erase all stored voice data from meeting speaker data."""
    _require_recognition()
    with _registry_errors():
        return {"forgotten": _speaker_registry().forget(None)}


# Prompts are reviewed here but dispatched from the CLI only — no run endpoint.
# The approve/reject rules live in localflow.dispatch so the native hub applies
# exactly the same guards and compare-and-set.


@app.get("/prompts")
def prompts_list(status: str | None = None) -> dict:
    return {"entries": _queue.list(status=status)}


def _transition(entry_id: str, verb: str, status: str, allowed: tuple[str, ...]) -> dict:
    """Guarded status change. 404 if the entry is gone, 409 if the move is invalid."""
    try:
        return transition_prompt(_queue, entry_id, verb, status, allowed)
    except PromptTransitionError as exc:
        raise HTTPException(status_code=exc.status_code, detail=exc.detail)


@app.post("/prompts/{entry_id}/approve")
def prompts_approve(entry_id: str) -> dict:
    return _transition(entry_id, "approve", "approved", APPROVE_FROM)


@app.post("/prompts/{entry_id}/reject")
def prompts_reject(entry_id: str) -> dict:
    return _transition(entry_id, "reject", "rejected", REJECT_FROM)


def _sync_meeting_watcher() -> None:
    """Start or stop mic watching to match the (possibly reloaded) config."""
    if _config.meetings_enabled and _config.meeting_watch:
        _watcher.start()
    else:
        _watcher.stop()


_stt_reload_pending = False


def _release_stale_transcriber() -> bool:
    """Drop the old speech model once no meeting is using it.

    A meeting keeps the model it started with (its audio is never handed to
    a new one mid-meeting); the next transcription or meeting loads the new
    choice lazily through _get_transcriber, which also renews the STT lease.
    Until then the old lease stays, so Free up space keeps both protected.
    """
    global _transcriber, _stt_reload_pending
    with _session_lock:
        if _session_state != "idle":
            return False
        with _lock:
            if not _stt_reload_pending:
                return False
            _transcriber = None
            _stt_reload_pending = False
    log.info("speech model change picked up; the new model loads on next use")
    return True


_LIVE_SPEAKER_FLAGS = frozenset({"speaker_diarization", "speaker_recognition"})


def _apply_live_config(fresh: Config) -> None:
    """ConfigWatcher callback: adopt live settings edited by another process
    (Hub Settings, Models & keys, `lf tweak`, `lf config set`).

    The allowlisted settings are copied (merge_live). The model groups are
    copied whole, never field by field (live_config.adopt_groups): a new
    cleanup provider/model/key ref rebuilds the LLM clients (Ask, cleanup,
    summaries and meeting titles), and a new speech model replaces the
    loaded one once no meeting is running. Host, port and paths stay as
    started; merge_live logs those as restart-only."""
    global _config, _ollama, _cleaner, _summarizer, _stt_reload_pending
    with _config_lock:
        # Saves write the file's own features.meetings back (config_toml);
        # track the file's current value even when nothing live changed.
        _config = replace(_config, _file_meetings_enabled=fresh._file_meetings_enabled)
        merged, changed = merge_live(_config, fresh,
                                     reloaded=RUNTIME_FIELDS | _LIVE_SPEAKER_FLAGS | AGENT_FIELDS)
        # Every [agents] key is read per launch/admission, so all of them apply live.
        agents = {name: getattr(fresh, name) for name in sorted(AGENT_FIELDS)
                  if getattr(merged, name) != getattr(fresh, name)}
        if agents:
            merged = replace(merged, **agents)
            changed = changed | frozenset(agents)
        # The speaker flags gate voiceprint I/O, so turning one off on disk must stop it
        # now: adopt both here (not via live_config). A running meeting keeps the collector
        # it started with; finalize detaches the registry and the sidecar write rechecks.
        speaker = {name: getattr(fresh, name) for name in sorted(_LIVE_SPEAKER_FLAGS)
                   if getattr(merged, name) != getattr(fresh, name)}
        if speaker:
            merged = replace(merged, **speaker)
            changed = changed | frozenset(speaker)
        groups = runtime_changes(merged, fresh)
        if not changed and not groups:
            return
        if groups:
            merged = adopt_groups(merged, fresh, groups)
        _config = merged
        if "llm" in groups:
            try:
                _ollama = build_llm(_config)
                _summarizer = MeetingSummarizer(build_llm(_config, timeout=300, num_ctx=8192))
                _cleaner = None
            except Exception:
                log.exception("could not rebuild the cleanup model client")
        if "stt" in groups:
            with _lock:
                _stt_reload_pending = True
    if "stt" in groups:
        _release_stale_transcriber()
    if "meeting_watch" in changed:
        _sync_meeting_watcher()
    names = sorted(changed) + [f"{group} model" for group in sorted(groups)]
    log.info("settings updated without restart: %s", ", ".join(names))


# /api/speakers/{ref} carries an enrolled name or voiceprint id in the URL; the access log
# must not keep it. Matches the route after any root_path, percent-encoded or not.
_SPEAKER_PATH_RE = re.compile(r"/api/speakers(?=[/?]|$)", re.IGNORECASE)
_REDACTED_SPEAKER_PATH = "/api/speakers/<redacted>"


class _SpeakerPathFilter(logging.Filter):
    """Redacts /api/speakers paths (any suffix or query) in uvicorn access records;
    every other request line is logged unchanged."""

    def filter(self, record: logging.LogRecord) -> bool:
        args = record.args
        if isinstance(args, tuple) and len(args) >= 3 and isinstance(args[2], str):
            from urllib.parse import unquote
            path = args[2]
            if _SPEAKER_PATH_RE.search(unquote(path)) and path != "/api/speakers":
                record.args = (*args[:2], _REDACTED_SPEAKER_PATH, *args[3:])
        return True


# The phone URL (/?token=...) and launch links (?launch=...) carry credentials in the
# query string; the access log (stdout, so app.log for the app's server) keeps only
# the parameter name.
_SECRET_QUERY_NAMES = frozenset({"token", "launch"})


class _QuerySecretFilter(logging.Filter):
    """Redacts `token` and `launch` query values (any case or percent-encoding of
    the name, `&` or `;` separated) in uvicorn access records; runs after
    _SpeakerPathFilter and leaves every other request line unchanged."""

    def filter(self, record: logging.LogRecord) -> bool:
        args = record.args
        if isinstance(args, tuple) and len(args) >= 3 and isinstance(args[2], str):
            path, sep, query = args[2].partition("?")
            if sep:
                parts = re.split(r"([&;])", query)
                for index, part in enumerate(parts):
                    if index % 2 or "=" not in part:
                        continue  # a separator, or a parameter without a value
                    name = part.partition("=")[0]
                    if unquote_plus(name).lower() in _SECRET_QUERY_NAMES:
                        parts[index] = f"{name}=<redacted>"
                rebuilt = f"{path}?{''.join(parts)}"
                if rebuilt != args[2]:
                    record.args = (*args[:2], rebuilt, *args[3:])
        return True


def _uvicorn_log_config() -> dict:
    """uvicorn's default logging config plus the speaker-path and query-secret
    redaction on access logs, in that order."""
    import copy

    from uvicorn.config import LOGGING_CONFIG
    config = copy.deepcopy(LOGGING_CONFIG)
    config.setdefault("filters", {})["localflow_speaker_paths"] = {"()": _SpeakerPathFilter}
    config["filters"]["localflow_query_secrets"] = {"()": _QuerySecretFilter}
    config["handlers"]["access"].setdefault("filters", []).extend(
        ["localflow_speaker_paths", "localflow_query_secrets"])
    config["loggers"]["uvicorn.access"].setdefault("filters", []).extend(
        ["localflow_speaker_paths", "localflow_query_secrets"])
    return config


def _bind_listen_sockets(host: str, port: int, backlog: int) -> list[socket.socket]:
    """Bind and listen on every address `host` resolves to, as asyncio's
    create_server does, before uvicorn runs the startup hook (which issues a new
    API token): a second server on a busy port then fails here and never replaces
    the running server's token. SO_REUSEADDR on POSIX only (on Windows it would let
    this process take a port another one holds); never SO_REUSEPORT. Raises
    OSError when an address cannot be bound, leaving no socket open."""
    infos = dict.fromkeys(socket.getaddrinfo(  # duplicates would bind twice
        host or None, port, socket.AF_UNSPEC, socket.SOCK_STREAM, 0, socket.AI_PASSIVE))
    reuse_address = os.name == "posix" and sys.platform != "cygwin"
    sockets: list[socket.socket] = []
    try:
        for family, kind, proto, _canonname, address in infos:
            try:
                sock = socket.socket(family, kind, proto)
            except OSError:
                continue  # an address family this host cannot open
            sockets.append(sock)
            if reuse_address:
                sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            if family == socket.AF_INET6:
                sock.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 1)
            try:
                sock.bind(address)
            except OSError as exc:
                if exc.errno == errno.EADDRNOTAVAIL:  # the family is not enabled
                    sockets.pop().close()
                    continue
                raise OSError(exc.errno, f"error while attempting to bind on address "
                              f"{address!r}: {str(exc).lower()}") from None
        if not sockets:
            raise OSError("could not bind on any address out of "
                          f"{[info[4] for info in infos]!r}")
        for sock in sockets:
            sock.listen(backlog)
    except BaseException:
        for sock in sockets:
            sock.close()
        raise
    return sockets


def main() -> None:
    import uvicorn

    global _serving_since
    _serving_since = time.monotonic()
    prepare_process_logs()
    config = uvicorn.Config(app, host=_config.server_host, port=_config.server_port,
                            log_config=_uvicorn_log_config())
    errors = logging.getLogger("uvicorn.error")
    try:
        sockets = _bind_listen_sockets(config.host, config.port, config.backlog)
    except OSError as exc:
        errors.error("%s", exc)
        sys.exit(3)  # uvicorn's STARTUP_FAILURE, as when uvicorn.run could not bind
    for sock in sockets:  # what uvicorn logs itself when it binds
        bound_host, bound_port = sock.getsockname()[:2]
        shown = f"[{bound_host}]" if ":" in bound_host else bound_host
        errors.info("Uvicorn running on http://%s:%d (Press CTRL+C to quit)",
                    shown, bound_port)
    # Started here, not in the startup hook, so tests driving the app through
    # TestClient never watch the real config file.
    ConfigWatcher(_apply_live_config, on_tick=_release_stale_transcriber).start()
    server = uvicorn.Server(config)
    try:
        server.run(sockets=sockets)  # the startup hook runs now, port already held
    except KeyboardInterrupt:
        pass
    finally:
        for sock in sockets:
            sock.close()
    if not server.started:
        sys.exit(3)


if __name__ == "__main__":
    main()
