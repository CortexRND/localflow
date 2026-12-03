"""Meeting lifecycle fixes from the audit: detection stays quiet after Stop or
Dismiss until the mic goes idle (F1), the saved duration is fixed when capture
stops (F17), and a stopped meeting's transcript reaches disk before any
diarization or LLM step, at shutdown too (F2). Also the meeting half of the
STT sample-rate fix (F11): audio captured at another rate reaches STT and
diarization as 16 kHz audio."""

import sys
import threading
import time
from dataclasses import replace
from datetime import datetime
from pathlib import Path
from types import SimpleNamespace
from typing import ClassVar

import numpy as np
import pytest
from fastapi.testclient import TestClient

from localflow import meetings, server
from localflow.config import Config
from localflow.diarization.factory import build_diarization
from localflow.diarization.types import TimedText
from localflow.meetings import (
    MeetingSummarizer,
    MeetingWatcher,
    ObsidianWriter,
    Segment,
)

TOKEN = "test-token"
STARTED = datetime(2026, 11, 14, 10, 0)
SEGMENTS = (
    Segment(0, "we ship the beta on Friday", "me"),
    Segment(15, "Priya drafts the release notes", "others"),
)
LAST_WORDS = Segment(30, "Dana books the launch room", "me")  # what stop() drains last
# "(recovery)" loses its parentheses in file names, so it never meets the final
# note. A stop saves the transcript so far first (EARLY_*), then the whole one,
# which gets " 2" and replaces the first once it is written (RECOVERY_*).
EARLY_NOTE = "2026-11-14 1000 Launch sync recovery.md"
EARLY_LOG = "2026-11-14 1000 Launch sync recovery (transcript).md"
RECOVERY_NOTE = "2026-11-14 1000 Launch sync recovery 2.md"
RECOVERY_LOG = "2026-11-14 1000 Launch sync recovery 2 (transcript).md"
FINAL_FILES = ["2026-11-14 1000 Launch sync (transcript).md", "2026-11-14 1000 Launch sync.md"]


# ------------------------------------------------------------- F1: watcher ---

B, I = True, False  # a busy or an idle observation


def o(busy, seconds, detects=False):
    """An observation at `seconds` and whether it detects (a tick in P1)."""
    return ("observe", busy, seconds, detects)


def quiet(expected):
    return ("quiet", expected)


DISMISS, PAUSE, RESUME, RESUME_QUIET, STOP, START = (
    ("dismiss",), ("pause",), ("resume",), ("resume_quiet",), ("stop",), ("start",))

# The P1 table (min_busy 12 s); S6 (a failed probe) needs the thread, below.
SCENARIOS = {
    "S1-dismiss": [
        o(B, 0), o(B, 12, True), DISMISS, quiet(True),
        o(B, 15), o(B, 40), o(I, 41), quiet(False), o(B, 42), o(B, 54, True),
    ],
    "S2-user-stop": [
        o(B, 0), o(B, 12, True), PAUSE, RESUME_QUIET, quiet(True), ("paused", False),
        o(B, 100), o(B, 200), o(I, 201), quiet(False), o(B, 202), o(B, 214, True),
    ],
    "S3-failed-start": [
        o(B, 0), o(B, 12, True), PAUSE, RESUME, quiet(False), ("paused", False),
        o(B, 13), o(B, 25, True),
    ],
    "S4-plain-resume-keeps-quiet": [
        o(B, 0), o(B, 12, True), DISMISS, PAUSE, RESUME, quiet(True),
        o(B, 30), o(B, 60), o(I, 61), o(B, 62), o(B, 74, True),
    ],
    # The observations alone cannot tell a kept quiet from a cleared one
    # (o(b,30) is under min_busy either way); the flag checks can.
    "S5-stop-start-keep-quiet": [
        o(B, 0), o(B, 12, True), DISMISS, STOP, quiet(True), START, quiet(True),
        o(B, 30), o(I, 31), quiet(False), o(B, 32), o(B, 44, True),
    ],
    "S7-dismiss-before-detection": [
        DISMISS, quiet(True), o(I, 1), quiet(False), o(B, 2), o(B, 14, True),
    ],
    "S8-blips": [
        o(B, 0), o(I, 11), o(B, 12), o(B, 23), o(B, 24, True),
    ],
}


class NeverProbe:
    """The scenario watchers poll once an hour: the test feeds every observation."""

    def mic_in_use(self):
        raise AssertionError("a scenario watcher polled")


@pytest.fixture
def scenario_watcher(monkeypatch):
    monkeypatch.setattr(meetings, "MicUsageProbe", NeverProbe)
    watcher = MeetingWatcher(min_busy_seconds=12, poll_seconds=3600)
    yield watcher
    thread = watcher._thread
    watcher.stop()
    if thread is not None:
        thread.join(5)
        assert not thread.is_alive()


@pytest.mark.parametrize("steps", list(SCENARIOS.values()), ids=list(SCENARIOS))
def test_watcher_quiet_until_idle_scenarios(scenario_watcher, steps):
    watcher = scenario_watcher
    for index, step in enumerate(steps):
        where = f"step {index} {step} of {steps}"
        if step[0] == "observe":
            _, busy, seconds, detects = step
            assert watcher._observe(busy, float(seconds)) is detects, where
            assert watcher.mic_busy is busy, where  # tracked while quiet too
            assert not (watcher._quiet and watcher.detected), where
        elif step[0] == "quiet":
            assert watcher._quiet is step[1], where
        elif step[0] == "paused":
            assert watcher._pause.is_set() is step[1], where
        else:
            getattr(watcher, step[0])()


def test_dismiss_and_resume_quiet_set_the_p1_fields():
    def detected():
        watcher = MeetingWatcher(min_busy_seconds=0)
        assert watcher._observe(True, 5.0) is True
        watcher._notified = True
        watcher.pause()
        return watcher

    watcher = detected()
    watcher.dismiss()
    assert watcher._quiet and not watcher.detected and watcher._busy_since is None
    # A dismissal keeps the notification and the pause.
    assert watcher._notified and watcher._pause.is_set() and watcher.mic_busy

    watcher = detected()
    at_unpause = []

    class PauseSpy(threading.Event):
        def clear(self):
            at_unpause.append(
                (watcher._quiet, watcher.detected, watcher._busy_since, watcher._notified))
            super().clear()

    watcher._pause = PauseSpy()
    watcher._pause.set()
    watcher.resume_quiet()
    assert at_unpause == [(True, False, None, False)]  # unpaused last
    assert watcher._quiet and not watcher._pause.is_set() and watcher.mic_busy


def test_watcher_thread_stays_quiet_until_idle(monkeypatch):
    """The polling thread end to end, min_busy 0 so every busy poll could detect.
    After a dismissal, or the resume_quiet of a user Stop, an always-busy mic
    never detects again; a failed probe observes nothing (P1 S6); one idle poll
    re-arms, and the next detection notifies and calls on_detect again."""
    script = [B, B, B, OSError("probe failed"), B, I, B, B, B, I, B, B]
    polls = []
    done = threading.Event()

    class ScriptedProbe:
        def mic_in_use(self):
            polls.append(len(polls))
            if len(polls) > len(script):
                done.set()
                raise OSError("script over")
            step = script[len(polls) - 1]
            if isinstance(step, Exception):
                raise step
            return step

    detections, notices = [], []
    monkeypatch.setattr(meetings, "MicUsageProbe", ScriptedProbe)
    monkeypatch.setattr(meetings, "detect_platform", lambda: "Zoom")
    monkeypatch.setattr(meetings, "notify", lambda title, message: notices.append(polls[-1]))
    watcher = MeetingWatcher(min_busy_seconds=0, poll_seconds=0.001)

    def on_detect(platform):
        detections.append(polls[-1])
        if len(detections) == 1:
            watcher.dismiss()
        elif len(detections) == 2:  # what /meeting/stop does once it stopped recording
            watcher.pause()
            watcher.resume_quiet()

    watcher.on_detect = on_detect
    watcher.start()
    thread = watcher._thread
    try:
        done.wait(5)
    finally:
        watcher.stop()
        thread.join(5)
    assert detections == [0, 6, 10]
    assert notices == [0, 6, 10]
    assert not thread.is_alive()


# -------------------------------------------------------- server fixtures ---


class FakeLLM:
    """Every summary and title call; `on_call` runs inside each, like a slow model."""

    id = "fake"
    offline = True

    def __init__(self):
        self.calls: list[str] = []
        self.on_call = None

    def complete(self, system, user, *, max_tokens=None):
        self.calls.append(system)
        if self.on_call is not None:
            self.on_call()
        return "## Summary\nnotes"


class FakePromptGen:
    def __init__(self):
        self.calls: list[str] = []

    def generate(self, notes_md):
        self.calls.append(notes_md)
        return ""


class SpyWatcher:
    """Records the server's watcher calls; has what /meeting/status reads."""

    platform = ""
    error = ""
    mic_busy = False
    detected = False

    def __init__(self):
        self.calls: list[str] = []
        self.stop_error = None

    def _record(self, name):
        self.calls.append(name)

    def start(self):
        self._record("start")

    def stop(self):
        self._record("stop")
        if self.stop_error is not None:
            raise self.stop_error

    def pause(self):
        self._record("pause")

    def resume(self):
        self._record("resume")

    def resume_quiet(self):
        self._record("resume_quiet")

    def dismiss(self):
        self._record("dismiss")


class FakeSession:
    """Stands in for MeetingSession. `clock` is what elapsed_seconds() reports.
    `on_stop(session)` runs inside stop(), where the real one transcribes the
    last chunk after freezing its capture duration."""

    instances: ClassVar[list["FakeSession"]] = []

    def __init__(self, transcriber, lock, sample_rate=16000, chunk_seconds=30,
                 system_audio=None):
        self.system_audio = system_audio
        self.system_audio_error = ""
        self.active = False
        self.started_at = STARTED
        self.segments = list(SEGMENTS)
        self.clock = [75.0]
        self.stop_calls = 0
        self.stop_error = None
        self.on_stop = None
        FakeSession.instances.append(self)

    @property
    def system_audio_status(self):
        return "on" if self.system_audio is not None else "off"

    def start(self):
        self.active = True

    def elapsed_seconds(self):
        return self.clock[0]

    def stop(self):
        self.stop_calls += 1
        self.active = False
        if self.on_stop is not None:
            self.on_stop(self)
        if self.stop_error is not None:
            raise self.stop_error
        return self.segments


def drain_last_words(session):
    session.segments.append(LAST_WORDS)


@pytest.fixture
def env(monkeypatch, tmp_path):
    """The meeting routes on fakes; every file they write lands under tmp_path."""
    home = tmp_path / "home"
    home.mkdir()
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setenv("USERPROFILE", str(home))
    # Meeting starts re-read the speaker flags; never from the developer's own file.
    monkeypatch.setenv("LOCALFLOW_CONFIG", str(tmp_path / "config.toml"))
    config = Config(
        meetings_enabled=False, meeting_watch=False, sounds_enabled=False,
        work_prompts=False, capture_system_audio=False, speaker_diarization=False,
        vault_path=str(tmp_path / "vault"),
    )
    llm = FakeLLM()
    watcher = SpyWatcher()
    prompts = FakePromptGen()
    recovery = tmp_path / "recovery"
    monkeypatch.setattr(server, "_config", config)
    monkeypatch.setattr(server, "_summarizer", MeetingSummarizer(llm))
    monkeypatch.setattr(server, "_writer", ObsidianWriter(
        config.vault_path, config.notes_folder, config.logs_folder))
    monkeypatch.setattr(server, "_prompt_gen", prompts)
    monkeypatch.setattr(server, "_watcher", watcher)
    monkeypatch.setattr(server, "_recovery_root", lambda: recovery, raising=False)
    monkeypatch.setattr(server, "MeetingSession", FakeSession)
    monkeypatch.setattr(server, "_get_transcriber", lambda: object())
    monkeypatch.setattr(server, "_session", None)
    monkeypatch.setattr(server, "_session_meta", {})
    monkeypatch.setattr(server, "_session_state", "idle")
    monkeypatch.setattr(server, "_last_saved", None)
    monkeypatch.setattr(server, "_api_token", TOKEN)
    monkeypatch.setattr(server, "load_or_create", lambda: TOKEN)
    monkeypatch.setattr(server, "_enrollment_staging_root", lambda: tmp_path / "staging")
    FakeSession.instances = []
    yield SimpleNamespace(tmp=tmp_path, vault=tmp_path / "vault", recovery=recovery,
                          llm=llm, watcher=watcher, prompts=prompts)
    # No recovery note ever reaches the home folder: they all went under tmp_path.
    assert Path.home() == home
    assert list(home.rglob("*recovery*")) == []


def _client(*, raise_server_exceptions=True):
    return TestClient(
        server.app, base_url="http://127.0.0.1:8756", client=("127.0.0.1", 1234),
        headers={"X-Localflow-Token": TOKEN}, raise_server_exceptions=raise_server_exceptions,
    )


def _recovery_texts(root: Path) -> dict[str, str]:
    """{file name: text} for every recovery note and transcript under `root`."""
    return {p.name: p.read_text(encoding="utf-8")
            for p in root.rglob("*recovery*") if p.is_file()}


def _holds_the_transcript(files: dict[str, str], log=RECOVERY_LOG, segments=SEGMENTS) -> bool:
    return all(segment.text in files[log] for segment in segments)


def _vault_files(env) -> list[str]:
    return sorted(p.name for p in env.vault.rglob("*") if p.is_file())


def wait_for(predicate, timeout=5.0) -> bool:
    deadline = time.monotonic() + timeout
    while not predicate():
        if time.monotonic() > deadline:
            return False
        time.sleep(0.01)
    return True


class FakeStream:
    """The mic: tests feed it audio; `stop_error` makes stopping it fail."""

    instances: ClassVar[list["FakeStream"]] = []
    stop_error: Exception | None = None

    def __init__(self, **kwargs):
        self.callback = kwargs["callback"]
        FakeStream.instances.append(self)

    def start(self):
        pass

    def stop(self):
        if self.stop_error is not None:
            raise self.stop_error

    def close(self):
        pass

    def feed(self, seconds=2):
        audio = np.full((int(seconds * 16000), 1), 0.1, dtype=np.float32)
        self.callback(audio, len(audio), None, None)


class Model:
    """The speech model: one reply per chunk, in order. With `gate` set, the next
    call waits for it while holding the transcription lock, as a stuck model does."""

    def __init__(self, *replies):
        self.replies = list(replies)
        self.gate: threading.Event | None = None
        self.entered = threading.Event()

    def transcribe(self, audio):
        gate, self.gate = self.gate, None
        if gate is not None:
            self.entered.set()
            assert gate.wait(10)
        return self.replies.pop(0)


class FixedNow(datetime):
    @classmethod
    def now(cls, tz=None):
        return cls(2026, 11, 14, 10, 0)


@pytest.fixture
def real(env, monkeypatch):
    """`env` with the real MeetingSession on a fake mic; tests set `real.model`."""
    FakeStream.instances = []
    monkeypatch.setattr(meetings.sd, "InputStream", FakeStream)
    monkeypatch.setattr(meetings, "datetime", FixedNow)
    monkeypatch.setattr(server, "MeetingSession", meetings.MeetingSession)
    monkeypatch.setattr(server, "_get_transcriber", lambda: env.model)
    env.model = Model()
    return env


def _stuck_chunk(session, model):
    """A chunk whose transcription hangs holding the lock, then one more chunk:
    stop() blocks on draining it until the returned event is set."""
    release = threading.Event()
    model.gate = release
    FakeStream.instances[0].feed()
    stuck = threading.Thread(target=session._drain_once, daemon=True)
    stuck.start()
    assert model.entered.wait(5)
    FakeStream.instances[0].feed()
    return release, stuck


# ------------------------------------------------------- F1: server calls ---


def test_meeting_stop_resumes_watcher_quietly(env):
    at_summary = []
    env.llm.on_call = lambda: at_summary.append(list(env.watcher.calls))
    with _client() as client:
        assert client.post("/meeting/start", json={"title": "Launch sync"}).status_code == 200
        assert env.watcher.calls == ["pause"]
        assert client.post("/meeting/stop").status_code == 200
        # Quiet again as soon as capture stopped, before the summary runs.
        assert at_summary == [["pause", "resume_quiet"]]
        assert env.watcher.calls == ["pause", "resume_quiet"]
        assert client.post("/meeting/dismiss").json() == {"ok": True}
        assert env.watcher.calls == ["pause", "resume_quiet", "dismiss"]


def test_failed_start_resumes_watcher_normally(env, monkeypatch):
    class NoMic(FakeSession):
        def start(self):
            raise OSError("no input device")

    monkeypatch.setattr(server, "MeetingSession", NoMic)
    with _client() as client:
        resp = client.post("/meeting/start", json={"title": "Launch sync"})
        assert resp.status_code == 500 and "no input device" in resp.json()["detail"]
        # A start that never recorded re-arms detection at once (P1 rule 6).
        assert env.watcher.calls == ["pause", "resume"]
        assert server._session_state == "idle"


# ---------------------------------------------------------- F17: duration ---


def test_meeting_session_elapsed_stops_at_capture_stop(monkeypatch):
    """The last chunk's transcription happens after capture stops, but does not
    add meeting time: elapsed_seconds is frozen before draining starts."""
    times = iter([60.0])
    monkeypatch.setattr(meetings.time, "monotonic", lambda: next(times, 660.0))
    session = meetings.MeetingSession(object(), threading.Lock())
    session.started_at = STARTED
    session._start_monotonic = 0.0

    session.stop()

    assert session.elapsed_seconds() == 60.0
    assert session.elapsed_seconds() == 60.0  # later monotonic time is not added


def test_duration_frozen_at_capture_stop(env, monkeypatch):
    """Only the reading right after stop() gives one minute: the clock is under
    a minute before stop(), reaches one inside it, then moves on through the
    speaker labels and every model call."""
    real_finalize = server._finalize_diarization

    def nine_minutes_of_speaker_labels(session, segments):
        session.clock[0] += 540.0
        return real_finalize(session, segments)

    def capture_ends(session):
        session.clock[0] = 60.0

    monkeypatch.setattr(server, "_finalize_diarization", nine_minutes_of_speaker_labels)
    with _client() as client:
        assert client.post("/meeting/start", json={"title": "Launch sync"}).status_code == 200
        session = FakeSession.instances[-1]
        session.clock[0] = 30.0  # what a reading before stop() sees
        session.on_stop = capture_ends

        def nine_minute_model():
            session.clock[0] += 540.0

        env.llm.on_call = nine_minute_model
        stop = client.post("/meeting/stop")
    assert stop.status_code == 200
    assert len(env.llm.calls) == 1 and session.clock[0] == 1140.0  # it kept running
    for path in (stop.json()["notes_path"], stop.json()["log_path"]):
        assert "\nduration_minutes: 1\n" in Path(path).read_text(encoding="utf-8")


# ---------------------------------------------------------- F2: recovery ---


def test_stop_checkpoints_transcript_before_llm(env, monkeypatch):
    seen = {}
    real_finalize = server._finalize_diarization

    def finalize(session, segments):
        seen["finalize"] = _recovery_texts(env.vault)
        return real_finalize(session, segments)

    def model_call():
        seen.setdefault("summarize", _recovery_texts(env.vault))

    monkeypatch.setattr(server, "_finalize_diarization", finalize)
    env.llm.on_call = model_call
    with _client() as client:
        assert client.post("/meeting/start", json={"title": "Launch sync"}).status_code == 200
        client.post("/meeting/notes", json={"notes": "- beta on Friday?"})
        FakeSession.instances[-1].on_stop = drain_last_words
        stop = client.post("/meeting/stop")
        status = client.get("/meeting/status").json()
    assert stop.status_code == 200
    for moment in ("finalize", "summarize"):
        files = seen[moment]
        # Only the whole transcript: it replaced the one saved before stop().
        assert sorted(files) == [RECOVERY_LOG, RECOVERY_NOTE], moment
        assert _holds_the_transcript(files, segments=(*SEGMENTS, LAST_WORDS)), moment
        assert "- beta on Friday?" in files[RECOVERY_NOTE], moment
        assert "\nduration_minutes: 1\n" in files[RECOVERY_LOG], moment
    body = stop.json()
    # Exactly the final note is left, on disk and as the last save.
    assert _vault_files(env) == FINAL_FILES
    assert Path(body["notes_path"]).name == FINAL_FILES[1]
    assert _recovery_texts(env.tmp) == {}
    assert status["last_saved"] == body and "recovery" not in body
    assert server._session_state == "idle"


def test_unwritable_vault_recovery_falls_back_outside_vault(env, monkeypatch):
    blocker = env.tmp / "vault-is-a-file"  # mkdir fails under it, even as root
    blocker.write_text("not a folder", encoding="utf-8")
    cfg = server._config
    monkeypatch.setattr(server, "_writer", ObsidianWriter(
        str(blocker), cfg.notes_folder, cfg.logs_folder))
    with _client(raise_server_exceptions=False) as client:
        assert client.post("/meeting/start", json={"title": "Launch sync"}).status_code == 200
        client.post("/meeting/notes", json={"notes": "- beta on Friday?"})
        stop = client.post("/meeting/stop")
        status = client.get("/meeting/status").json()
        assert env.watcher.calls == ["pause", "resume_quiet"]  # although the save failed
    assert stop.status_code == 500
    files = _recovery_texts(env.recovery)
    assert sorted(files) == [RECOVERY_LOG, RECOVERY_NOTE]
    assert _holds_the_transcript(files)
    assert "- beta on Friday?" in files[RECOVERY_NOTE]
    # Fixed folders under the private root, never the configured ones.
    assert status["last_saved"] == {
        "title": "Launch sync recovery",
        "notes_path": str(env.recovery / "notes" / "Other" / RECOVERY_NOTE),
        "log_path": str(env.recovery / "transcripts" / "Other" / RECOVERY_LOG),
        "recovery": True,
    }
    if sys.platform != "win32":
        assert env.recovery.stat().st_mode & 0o777 == 0o700
    assert blocker.read_text(encoding="utf-8") == "not a folder"
    assert server._session_state == "idle"


def test_final_write_failure_keeps_recovery(env, monkeypatch):
    real_write = server._writer.write
    titles = []

    def write(**kwargs):
        titles.append(kwargs["title"])
        if not kwargs["title"].endswith("(recovery)"):
            raise OSError("disk full")
        return real_write(**kwargs)

    monkeypatch.setattr(server._writer, "write", write)
    with _client(raise_server_exceptions=False) as client:
        assert client.post("/meeting/start", json={"title": "Launch sync"}).status_code == 200
        FakeSession.instances[-1].on_stop = drain_last_words
        stop = client.post("/meeting/stop")
        status = client.get("/meeting/status").json()
        assert env.watcher.calls == ["pause", "resume_quiet"]  # although the save failed
    assert stop.status_code == 500
    assert titles == ["Launch sync (recovery)", "Launch sync (recovery)", "Launch sync"]
    files = _recovery_texts(env.vault)
    # One note: the whole transcript, which replaced the one saved before stop().
    assert sorted(files) == [RECOVERY_LOG, RECOVERY_NOTE]
    assert _holds_the_transcript(files, segments=(*SEGMENTS, LAST_WORDS))
    assert server._last_saved["recovery"] is True
    assert status["last_saved"] == server._last_saved
    assert Path(server._last_saved["log_path"]).name == RECOVERY_LOG
    assert _recovery_texts(env.recovery) == {}  # the vault took it


def test_shutdown_checkpoints_active_meeting_without_llm(env, monkeypatch):
    monkeypatch.setattr(server._config, "work_prompts", True)
    with _client() as client:
        assert client.post("/meeting/start", json={}).status_code == 200  # auto title
        client.post("/meeting/notes", json={"notes": "- beta on Friday?"})
        session = FakeSession.instances[-1]
        session.on_stop = drain_last_words
        assert session.active
    # Leaving the context ran the shutdown hooks with the meeting still running.
    assert session.stop_calls == 1
    assert env.llm.calls == [] and env.prompts.calls == []  # no summary, title or prompts
    assert (server._session_state, server._session) == ("idle", None)
    assert env.watcher.calls == ["pause", "stop"]
    files = _recovery_texts(env.vault)
    # The whole transcript replaced the one saved before stop().
    log_name = "2026-11-14 1000 Meeting recovery 2 (transcript).md"
    assert sorted(files) == [log_name, "2026-11-14 1000 Meeting recovery 2.md"]
    assert _holds_the_transcript(files, log_name, (*SEGMENTS, LAST_WORDS))
    assert "- beta on Friday?" in files[log_name]
    assert server._last_saved["recovery"] is True
    assert Path(server._last_saved["log_path"]).name == log_name


def test_shutdown_saves_a_real_sessions_untranscribed_audio(real, monkeypatch):
    """The real MeetingSession: nothing is transcribed yet (chunks are 30 s), so
    the note saved before stop() holds no speech; stop() drains the audio and
    the whole transcript replaces that note."""
    real.model = Model("we keep Friday for the beta")
    before_stop = {}
    with _client() as client:
        assert client.post("/meeting/start", json={"title": "Launch sync"}).status_code == 200
        session = server._session
        FakeStream.instances[0].feed()
        assert session.segments == []
        real_stop = session.stop

        def stop():
            before_stop.update(_recovery_texts(real.vault))
            return real_stop()

        monkeypatch.setattr(session, "stop", stop)
    assert sorted(before_stop) == [EARLY_LOG, EARLY_NOTE]
    assert "(no speech captured)" in before_stop[EARLY_LOG]
    assert not session.active
    assert [s.text for s in session.segments] == ["we keep Friday for the beta"]
    files = _recovery_texts(real.vault)
    assert sorted(files) == [RECOVERY_LOG, RECOVERY_NOTE]
    assert "we keep Friday for the beta" in files[RECOVERY_LOG]
    assert (server._session_state, server._session) == ("idle", None)


def test_stop_that_raises_keeps_the_transcript_so_far(real, monkeypatch):
    """The mic stream fails to stop: /meeting/stop answers 500, what was
    transcribed before it is on disk, and detection is not left paused."""
    monkeypatch.setattr(FakeStream, "stop_error", meetings.sd.PortAudioError(
        "Error stopping stream: Unanticipated host error"))
    real.model = Model("we keep Friday for the beta")
    with _client(raise_server_exceptions=False) as client:
        assert client.post("/meeting/start", json={"title": "Launch sync"}).status_code == 200
        FakeStream.instances[0].feed()
        server._session._drain_once()  # as the 30 s worker does
        stop = client.post("/meeting/stop")
        retry = client.post("/meeting/stop")
        status = client.get("/meeting/status").json()
        files = _recovery_texts(real.tmp)
        watcher_calls = list(real.watcher.calls)
    assert (stop.status_code, retry.status_code) == (500, 409)
    assert sorted(files) == [EARLY_LOG, EARLY_NOTE]
    assert "we keep Friday for the beta" in files[EARLY_LOG]
    assert status["last_saved"]["recovery"] is True
    assert Path(status["last_saved"]["log_path"]).name == EARLY_LOG
    assert watcher_calls == ["pause", "resume_quiet"]
    assert server._session_state == "idle"


def test_stop_blocked_in_capture_has_the_transcript_on_disk(real):
    """stop() waits for the last chunk while a stuck model holds the lock: the
    transcript so far is on disk all that time; once it finishes, exactly the
    final note is left."""
    real.model = Model("early words", "late words", "last words")
    result = {}
    with _client() as client:
        assert client.post("/meeting/start", json={"title": "Launch sync"}).status_code == 200
        session = server._session
        FakeStream.instances[0].feed()
        session._drain_once()
        release, stuck = _stuck_chunk(session, real.model)
        stopper = threading.Thread(
            target=lambda: result.update(stop=client.post("/meeting/stop")), daemon=True)
        try:
            stopper.start()
            assert wait_for(
                lambda: "early words" in _recovery_texts(real.vault).get(EARLY_LOG, "")), \
                "no transcript on disk while stop() is blocked"
            assert stopper.is_alive()  # still blocked in stop()
            files = _recovery_texts(real.vault)
            assert sorted(files) == [EARLY_LOG, EARLY_NOTE]
            assert "early words" in files[EARLY_LOG] and "late words" not in files[EARLY_LOG]
        finally:
            release.set()
            stopper.join(10)
            stuck.join(10)
    assert result["stop"].status_code == 200
    assert _vault_files(real) == FINAL_FILES
    assert _recovery_texts(real.tmp) == {}
    log_text = Path(result["stop"].json()["log_path"]).read_text(encoding="utf-8")
    assert all(words in log_text for words in ("early words", "late words", "last words"))


def test_shutdown_blocked_in_capture_has_the_transcript_on_disk(real):
    """The same stuck model when the shutdown hook stops the meeting: the
    transcript so far is on disk while stop() waits, then the whole transcript
    replaces it."""
    real.model = Model("early words", "late words", "last words")
    with _client() as client:
        assert client.post("/meeting/start", json={"title": "Launch sync"}).status_code == 200
        session = server._session
        FakeStream.instances[0].feed()
        session._drain_once()
        release, stuck = _stuck_chunk(session, real.model)
        hook = threading.Thread(target=server._checkpoint_active_meeting, daemon=True)
        try:
            hook.start()
            assert wait_for(
                lambda: "early words" in _recovery_texts(real.vault).get(EARLY_LOG, "")), \
                "no transcript on disk while the shutdown hook is blocked"
            assert hook.is_alive()  # still blocked in stop()
            files = _recovery_texts(real.vault)
            assert sorted(files) == [EARLY_LOG, EARLY_NOTE]
            assert "early words" in files[EARLY_LOG] and "late words" not in files[EARLY_LOG]
        finally:
            release.set()
            hook.join(10)
            stuck.join(10)
        assert not hook.is_alive()
        assert (server._session_state, server._session) == ("idle", None)
    files = _recovery_texts(real.vault)
    assert sorted(files) == [RECOVERY_LOG, RECOVERY_NOTE]
    assert all(words in files[RECOVERY_LOG]
               for words in ("early words", "late words", "last words"))
    assert real.llm.calls == []


def test_failed_complete_checkpoint_keeps_the_early_one(env, monkeypatch):
    """The whole transcript cannot be saved, in the vault or outside it: the note
    with the transcript so far stays until the final note is saved."""
    real_write = server._writer.write
    recovery_writes = []

    def write(**kwargs):
        if kwargs["title"].endswith("(recovery)"):
            recovery_writes.append(kwargs["title"])
            if len(recovery_writes) == 2:
                raise OSError("disk full")
        return real_write(**kwargs)

    blocker = env.tmp / "blocker"  # the fallback fails too: mkdir under a file
    blocker.write_text("x", encoding="utf-8")
    monkeypatch.setattr(server._writer, "write", write)
    monkeypatch.setattr(server, "_recovery_root", lambda: blocker / "recovery")
    seen = {}
    env.llm.on_call = lambda: seen.setdefault(
        "summary", (_recovery_texts(env.vault), dict(server._last_saved)))
    with _client() as client:
        assert client.post("/meeting/start", json={"title": "Launch sync"}).status_code == 200
        FakeSession.instances[-1].on_stop = drain_last_words
        stop = client.post("/meeting/stop")
    assert stop.status_code == 200
    assert len(recovery_writes) == 2
    files, last_saved = seen["summary"]
    assert sorted(files) == [EARLY_LOG, EARLY_NOTE]  # kept: the whole one was not saved
    assert _holds_the_transcript(files, EARLY_LOG)
    assert LAST_WORDS.text not in files[EARLY_LOG]
    assert last_saved["recovery"] is True and Path(last_saved["log_path"]).name == EARLY_LOG
    assert _vault_files(env) == FINAL_FILES  # the final note removed it
    assert _recovery_texts(env.tmp) == {}


@pytest.mark.parametrize("folders", ["dotdot", "absolute"])
def test_recovery_fallback_ignores_configured_folders(env, monkeypatch, folders):
    """Configured folders that leave the vault ("..") or name another volume
    (absolute) never steer the fallback: both files land in the private root."""
    drive = env.tmp / "external-drive"  # unmounted: a file, so nothing is made under it
    drive.write_text("not mounted", encoding="utf-8")
    if folders == "dotdot":
        notes, logs = "../notes", "../transcripts"
    else:
        notes, logs = str(drive / "Notes"), str(drive / "Transcripts")
    config = replace(server._config, vault_path=str(drive / "Vault"),
                     notes_folder=notes, logs_folder=logs)
    monkeypatch.setattr(server, "_config", config)
    monkeypatch.setattr(server, "_writer", ObsidianWriter(config.vault_path, notes, logs))
    saved = server._checkpoint_meeting(
        FakeSession(None, None), {"title": "Launch sync"}, list(SEGMENTS), 60.0)
    assert saved is not None
    assert (saved.notes_path, saved.log_path) == (
        env.recovery / "notes" / "Other" / EARLY_NOTE,
        env.recovery / "transcripts" / "Other" / EARLY_LOG)
    root = env.recovery.resolve()
    outside = [p for p in env.tmp.rglob("*") if p.is_file() and root not in p.resolve().parents]
    assert outside == [drive]
    assert _holds_the_transcript(_recovery_texts(env.recovery), EARLY_LOG)
    if sys.platform != "win32":
        assert env.recovery.stat().st_mode & 0o777 == 0o700


@pytest.mark.parametrize("state", ["idle", "starting", "stopping"])
def test_shutdown_hook_leaves_a_meeting_it_does_not_own(env, monkeypatch, state):
    # "stopping": an in-flight /meeting/stop saves it; "starting": no session yet.
    session = FakeSession(None, None)
    monkeypatch.setattr(server, "_session", session)
    monkeypatch.setattr(server, "_session_state", state)
    assert server._checkpoint_active_meeting() is None
    assert (server._session_state, server._session) == (state, session)
    assert session.stop_calls == 0 and env.watcher.calls == ["stop"]
    assert _recovery_texts(env.tmp) == {} and server._last_saved is None


def test_shutdown_hook_is_safe_when_idle_or_failing(env, monkeypatch):
    assert server._checkpoint_active_meeting() is None  # idle: nothing to save
    assert server._session_state == "idle" and _recovery_texts(env.tmp) == {}

    class Collector:
        closed = 0

        def close(self):
            Collector.closed += 1

    session = FakeSession(None, None)
    session.stop_error = RuntimeError("PortAudio error")
    session.diarization = Collector()
    env.watcher.stop_error = RuntimeError("watcher stuck")
    monkeypatch.setattr(server, "_session", session)
    monkeypatch.setattr(server, "_session_state", "running")
    monkeypatch.setattr(server, "_session_meta", {
        "title": "Launch sync", "category": "Zoom", "user_notes": "- beta"})
    assert server._checkpoint_active_meeting() is None  # raised nothing
    assert session.stop_calls == 1 and Collector.closed == 1
    assert (server._session_state, server._session) == ("idle", None)
    # The note saved before stop() stays: it holds what was transcribed.
    files = _recovery_texts(env.vault / server._config.logs_folder / "Zoom")
    assert sorted(files) == [EARLY_LOG]
    assert _holds_the_transcript(files, EARLY_LOG)
    assert server._last_saved["recovery"] is True
    assert Path(server._last_saved["log_path"]).name == EARLY_LOG


def test_checkpoint_never_raises_when_nothing_can_be_saved(env, monkeypatch):
    blocker = env.tmp / "blocker"
    blocker.write_text("x", encoding="utf-8")
    cfg = server._config
    monkeypatch.setattr(server, "_writer", ObsidianWriter(
        str(blocker), cfg.notes_folder, cfg.logs_folder))
    monkeypatch.setattr(server, "_recovery_root", lambda: blocker / "recovery")
    meta = {"title": "Launch sync"}
    assert server._checkpoint_meeting(FakeSession(None, None), meta, list(SEGMENTS), 60.0) is None
    never_started = SimpleNamespace(segments=list(SEGMENTS))  # no started_at
    monkeypatch.setattr(server, "_writer", ObsidianWriter(
        cfg.vault_path, cfg.notes_folder, cfg.logs_folder))
    assert server._checkpoint_meeting(never_started, meta, list(SEGMENTS), 60.0) is None
    assert server._last_saved is None and _recovery_texts(env.tmp) == {}


def test_recovery_root_is_resolved_at_call_time(monkeypatch, tmp_path):
    for name in ("first", "second"):
        home = tmp_path / name
        monkeypatch.setenv("HOME", str(home))
        monkeypatch.setenv("USERPROFILE", str(home))
        # Its own folder: ~/.localflow/meetings holds the speaker sidecars.
        assert server._recovery_root() == home / ".localflow" / "meeting-recovery"
    assert list(tmp_path.iterdir()) == []  # resolving the path creates nothing


# ------------------------------- F11: meeting audio reaches STT at 16 kHz ---

CAPTURE_RATES = (48000, 44100, 22050, 8000)
TONE_HZ, TONE_PEAK = 440.0, 0.5


def tone(rate, seconds=2.0):
    """The test tone as a mic or loopback device delivers it at `rate`."""
    times = np.arange(round(seconds * rate)) / rate
    return (TONE_PEAK * np.sin(2 * np.pi * TONE_HZ * times)).astype(np.float32)


def voice(index, rate, seconds=2.0):
    """Speaker `index` as the mock diarization backend tells voices apart: a
    constant level."""
    return np.full(round(seconds * rate), 0.1 + index * 0.001, dtype=np.float32)


def assert_tone_at_16k(audio, seconds):
    """`audio` is `seconds` of the test tone as 16 kHz audio: that many samples,
    the same pitch (dominant spectrum bin within 2 Hz of 440; the bins here are
    at most 0.5 Hz wide) and the same level (peak within 1% of 0.5)."""
    assert isinstance(audio, np.ndarray) and audio.ndim == 1 and audio.dtype == np.float32
    assert len(audio) == round(seconds * 16000)
    spectrum = np.abs(np.fft.rfft(audio.astype(np.float64)))
    assert abs(np.argmax(spectrum) * 16000 / len(audio) - TONE_HZ) <= 2.0
    assert abs(float(np.abs(audio).max()) - TONE_PEAK) <= 0.01 * TONE_PEAK


class HearingModel(Model):
    """A Model that keeps the audio of every call."""

    def __init__(self, *replies):
        super().__init__(*replies)
        self.heard: list[np.ndarray] = []

    def transcribe(self, audio):
        self.heard.append(audio)
        return super().transcribe(audio)


class TimedHearingModel(HearingModel):
    """Also timed, the way the real engines are: they read audio as 16 kHz, so
    a text reply spans len(audio) / 16000 seconds. A list reply is returned as
    it is."""

    def transcribe_timed(self, audio):
        self.heard.append(audio)
        reply = self.replies.pop(0)
        if isinstance(reply, str):
            return [TimedText(0.0, len(audio) / 16000, reply)]
        return reply


class FakeCollector:
    """Stands in for DiarizationCollector: keeps every chunk it is fed. Like
    the real one it would read that audio at its own `sample_rate`."""

    error = ""

    def __init__(self, sample_rate=16000):
        self.sample_rate = sample_rate
        self.fed: list[tuple] = []

    def feed(self, source, offset, audio, timed):
        self.fed.append((source, offset, audio, list(timed)))
        return True


def _session_at(rate, model, collector=None):
    """A real MeetingSession capturing at `rate`. Tests fill its buffers as the
    mic and the system-audio callbacks do, then drain them as the worker does."""
    return meetings.MeetingSession(model, threading.Lock(), sample_rate=rate,
                                   chunk_seconds=3600, diarization=collector)


@pytest.mark.parametrize("rate", CAPTURE_RATES)
def test_meeting_chunk_reaches_stt_as_16k_audio(rate):
    """Mic and system audio captured at `rate` reach the speech model as the
    same sound at 16 kHz, while offsets keep counting capture time."""
    model = HearingModel("mic one", "call one", "mic two")
    session = _session_at(rate, model)
    session._mic.append(tone(rate, 2))
    session._others.append(tone(rate, 3))
    session._drain_once()
    session._mic.append(tone(rate, 2))
    session._drain_once()
    assert len(model.heard) == 3
    for heard, seconds in zip(model.heard, (2, 3, 2), strict=True):
        assert_tone_at_16k(heard, seconds)
    assert [(s.offset_seconds, s.source, s.text) for s in session.segments] == [
        (0.0, "me", "mic one"), (0.0, "others", "call one"), (2.0, "me", "mic two"),
    ]
    assert (session._mic.consumed_seconds, session._others.consumed_seconds) == (4.0, 3.0)


def test_48k_chunk_reaches_timed_stt_and_diarization_as_16k_audio():
    """Speaker labels on: the timed speech model and the collector get the same
    16 kHz audio and the timed text spans the real seconds. The collector was
    built for 48 kHz, as the server builds it, and is told the rate it is fed."""
    model = TimedHearingModel("mic one", "call one", "mic two")
    collector = FakeCollector(sample_rate=48000)
    session = _session_at(48000, model, collector)
    session._mic.append(tone(48000, 2))
    session._others.append(tone(48000, 3))
    session._drain_once()
    session._mic.append(tone(48000, 2))
    session._drain_once()
    assert len(model.heard) == 3
    for heard, seconds in zip(model.heard, (2, 3, 2), strict=True):
        assert_tone_at_16k(heard, seconds)
    assert [(source, offset, timed) for source, offset, _, timed in collector.fed] == [
        ("me", 0.0, [TimedText(0.0, 2.0, "mic one")]),
        ("others", 0.0, [TimedText(0.0, 3.0, "call one")]),
        ("me", 2.0, [TimedText(0.0, 2.0, "mic two")]),
    ]
    # The collector got the very audio the speech model heard.
    assert all(fed[2] is heard for fed, heard in zip(collector.fed, model.heard, strict=True))
    assert collector.sample_rate == 16000
    assert [(s.offset_seconds, s.source, s.text) for s in session.segments] == [
        (0.0, "me", "mic one"), (0.0, "others", "call one"), (2.0, "me", "mic two"),
    ]


@pytest.mark.parametrize("rate", [48000, 44100])
def test_untimed_stt_text_spans_the_capture_duration(rate):
    """Speaker labels on with a speech model that has no timings: the one timed
    text the collector gets spans the chunk's capture time. The chunk is one
    sample over two seconds, which its 16 kHz copy rounds away."""
    samples = 2 * rate + 1
    chunk = tone(rate, samples / rate)
    assert len(chunk) == samples
    model, collector = HearingModel("call one"), FakeCollector()
    session = _session_at(rate, model, collector)
    session._others.append(chunk)
    session._drain_once()
    assert len(model.heard) == 1
    assert_tone_at_16k(model.heard[0], 2)
    assert len(collector.fed) == 1
    source, offset, audio, timed = collector.fed[0]
    assert (source, offset) == ("others", 0.0) and audio is model.heard[0]
    assert timed == [TimedText(0.0, samples / rate, "call one")]
    assert session._others.consumed_seconds == samples / rate


@pytest.mark.parametrize("path", ["plain", "untimed with speakers", "timed with speakers"])
def test_16k_meeting_chunk_is_passed_on_untouched(path):
    """At 16 kHz nothing is resampled or copied: the speech model, plain or
    timed, and the collector each get the very chunk the session was given."""
    chunk = tone(16000)
    model = (TimedHearingModel if path == "timed with speakers" else HearingModel)("call one")
    collector = None if path == "plain" else FakeCollector()
    session = _session_at(16000, model, collector)
    session._transcribe_chunk(chunk, session._others)
    assert len(model.heard) == 1 and model.heard[0] is chunk
    if collector is not None:
        assert len(collector.fed) == 1 and collector.fed[0][2] is chunk
        assert collector.fed[0][3] == [TimedText(0.0, 2.0, "call one")]
        assert collector.sample_rate == 16000
    assert [(s.offset_seconds, s.source, s.text) for s in session.segments] == [
        (0.0, "others", "call one"),
    ]
    assert session._others.consumed_seconds == 2.0


def test_48k_meeting_speakers_are_labelled_at_capture_times():
    """Two voices on the call at sample_rate = 48000, with the collector the
    server builds for that config and the mock backend: each line gets its
    speaker at its real time, so the collector read its audio at the right rate."""
    config = Config(speaker_diarization=True, diarization_backend="mock", sample_rate=48000)
    collector, reason = build_diarization(config)
    assert collector is not None, reason
    model = TimedHearingModel([
        TimedText(0.0, 2.0, "we ship the beta on Friday"),
        TimedText(2.0, 4.0, "Priya drafts the release notes"),
    ])
    session = _session_at(48000, model, collector)
    try:
        session._others.append(np.concatenate([voice(0, 48000), voice(1, 48000)]))
        session._drain_once()
        result = collector.finalize(session.segments)
    finally:
        collector.close()
    assert len(model.heard) == 1 and len(model.heard[0]) == 4 * 16000
    assert result.status == "ok"
    assert [(s.offset_seconds, s.end_seconds, s.speaker_label, s.text)
            for s in result.segments] == [
        (0.0, 2.0, "Speaker 1", "we ship the beta on Friday"),
        (2.0, 4.0, "Speaker 2", "Priya drafts the release notes"),
    ]


def test_48k_config_meeting_is_transcribed_from_16k_audio(real, monkeypatch):
    """The whole path at sample_rate = 48000: the server records at 48 kHz, the
    speech model hears the same two seconds at 16 kHz, and the words are saved."""
    monkeypatch.setattr(server._config, "sample_rate", 48000)
    real.model = HearingModel("we keep Friday for the beta")
    chunk = tone(48000)
    with _client() as client:
        assert client.post("/meeting/start", json={"title": "Launch sync"}).status_code == 200
        assert server._session.sample_rate == 48000
        FakeStream.instances[0].callback(chunk[:, None], len(chunk), None, None)
        stop = client.post("/meeting/stop")  # transcribes the chunk
    assert stop.status_code == 200
    assert len(real.model.heard) == 1
    assert_tone_at_16k(real.model.heard[0], 2)
    log_text = Path(stop.json()["log_path"]).read_text(encoding="utf-8")
    assert "we keep Friday for the beta" in log_text
