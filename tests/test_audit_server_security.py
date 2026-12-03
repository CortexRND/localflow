"""Regression tests for the audit's server-security findings (fix lane A).

F25: the api-token file is created 0600; the token is never on disk in a file
     other accounts can read, not even until a later chmod.
F7:  importing the server, or a second server on a busy port, never rotates the
     running server's token: main() binds the port before the startup hook
     (which issues the token) runs.
F3:  `token` and `launch` query values never reach the access log, and the
     app's app.log is created 0600.
F8:  removing or revoking a provider key stops already-built clients from
     sending it; the work-prompts client then sends nothing at all.

Everything is under tmp_path, on loopback, or in memory (secrets, HTTP): no
keyring, no network, and never the real api-token file.
"""

import copy
import errno
import logging
import logging.config
import os
import socket
import stat
import subprocess
import sys
import time
import types
from contextlib import contextmanager
from pathlib import Path
from urllib.request import Request, urlopen

import pytest

from localflow import apitoken, llm_activation, secrets, server
from localflow import provider_keys as keys
from localflow.config import Config
from localflow.meetings import title_client
from localflow.providers import factory, llm_openai_compat
from localflow.providers.base import ProviderError
from localflow.workprompts import WorkPromptGenerator

ROOT = Path(__file__).resolve().parent.parent
posix_only = pytest.mark.skipif(os.name != "posix", reason="POSIX file modes")


# ---- F25: the token file is private from creation ---------------------------


def _neutralise_path_chmod(monkeypatch):
    """The trailing best-effort Path.chmod must not be what makes the file private."""
    monkeypatch.setattr(Path, "chmod", lambda self, mode, **kwargs: None)


@contextmanager
def _umask(mask):
    old = os.umask(mask)
    try:
        yield
    finally:
        os.umask(old)


@posix_only
def test_api_token_created_private_without_chmod(monkeypatch, tmp_path):
    path = tmp_path / "cfg" / "api-token"
    monkeypatch.setattr(apitoken, "token_path", lambda: path)
    _neutralise_path_chmod(monkeypatch)

    with _umask(0o022):
        token = apitoken.load_or_create()

    assert stat.S_IMODE(path.stat().st_mode) == 0o600
    assert path.read_text(encoding="utf-8") == token + "\n"


def _watch_mode_changes(monkeypatch, path):
    """Snapshot `path` (mode, bytes) just before every chmod variant runs: os.chmod,
    os.fchmod and os.lchmod (also under another name in apitoken) and Path.chmod,
    which stays a no-op as in _neutralise_path_chmod. A file's mode changes only
    through such a call, so bytes written while it is 0644 are still there under
    0644 when the next one runs (or at the end, if none does)."""
    seen = []

    def snapshot(how):
        try:
            seen.append((how, stat.S_IMODE(os.stat(path).st_mode), path.read_bytes()))
        except OSError:
            seen.append((how, None, b""))

    def watched(how, real):
        def call(*args, **kwargs):
            snapshot(how)
            return real(*args, **kwargs)
        return call

    for name in ("chmod", "fchmod", "lchmod"):
        real = getattr(os, name, None)
        if real is None:
            continue
        spy = watched(f"os.{name}", real)
        monkeypatch.setattr(os, name, spy)
        for alias, value in list(vars(apitoken).items()):
            if value is real:
                monkeypatch.setattr(apitoken, alias, spy)
    monkeypatch.setattr(Path, "chmod", lambda self, mode, **kwargs: snapshot("Path.chmod"))
    return seen


@posix_only
def test_existing_token_file_narrowed_before_rewrite(monkeypatch, tmp_path):
    path = tmp_path / "cfg" / "api-token"
    path.parent.mkdir()
    path.write_text("old\n", encoding="utf-8")
    os.chmod(path, 0o644)
    monkeypatch.setattr(apitoken, "token_path", lambda: path)
    seen = _watch_mode_changes(monkeypatch, path)

    with _umask(0o022):
        token = apitoken.load_or_create()

    assert stat.S_IMODE(path.stat().st_mode) == 0o600
    assert path.read_text(encoding="utf-8") == token + "\n"
    # (call, mode, new token already on disk) at each chmod: a write before the
    # narrowing, whichever chmod narrows, finds the token in the 0644 file.
    trace = [(how, None if mode is None else oct(mode), token.encode() in data)
             for how, mode, data in seen]
    assert [step for step in trace if step[2] and step[1] != oct(0o600)] == [], trace


# ---- F7: only a server that holds the port issues a token -------------------


@contextmanager
def _listening(host="127.0.0.1"):
    """A port held by a listening loopback socket for the duration."""
    holder = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        holder.bind((host, 0))
        holder.listen(1)
        yield holder.getsockname()[1]
    finally:
        holder.close()


def _free_port():
    probe = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]
    finally:
        probe.close()


def _close_all(sockets):
    for sock in sockets:
        sock.close()


def _isolated_token(monkeypatch, tmp_path, port):
    """Env for a child server whose config, HOME and api-token all live under
    tmp_path; the token file is pre-written with a known value."""
    home = tmp_path / "home"
    home.mkdir()
    config = tmp_path / "config.toml"
    config.write_text(f'[server]\nhost = "127.0.0.1"\nport = {port}\n', encoding="utf-8")
    overrides = {
        "HOME": home, "USERPROFILE": home, "XDG_CONFIG_HOME": tmp_path / "xdg",
        "XDG_DATA_HOME": tmp_path / "data", "XDG_CACHE_HOME": tmp_path / "cache",
        "XDG_STATE_HOME": tmp_path / "state", "LOCALFLOW_CONFIG": config,
    }
    for name, value in overrides.items():
        monkeypatch.setenv(name, str(value))
    token = apitoken.token_path()  # where the child will look, under this env
    if not token.resolve().is_relative_to(tmp_path.resolve()):
        pytest.skip("the api-token path cannot be redirected under tmp_path here")
    token.parent.mkdir(parents=True, exist_ok=True)
    token.write_text("original-token\n", encoding="utf-8")
    return dict(os.environ), token


def _python(code, env):
    return subprocess.run([sys.executable, "-c", code], env=env, cwd=ROOT,
                          capture_output=True, text=True, timeout=120, check=False)


def test_failed_bind_does_not_rotate_token_subprocess(monkeypatch, tmp_path):
    with _listening() as port:
        env, token = _isolated_token(monkeypatch, tmp_path, port)
        proc = _python("from localflow.server import main; main()", env)

    assert proc.returncode == 3, proc.stdout + proc.stderr
    assert f"error while attempting to bind on address ('127.0.0.1', {port})" in proc.stderr
    assert token.read_text(encoding="utf-8") == "original-token\n"


def test_import_does_not_touch_token_file_subprocess(monkeypatch, tmp_path):
    env, token = _isolated_token(monkeypatch, tmp_path, 8756)

    proc = _python("import localflow.server", env)

    assert proc.returncode == 0, proc.stdout + proc.stderr
    assert token.read_text(encoding="utf-8") == "original-token\n"


def test_main_holds_the_port_before_issuing_the_token_subprocess(monkeypatch, tmp_path):
    """The real main() and uvicorn: the port is bound before the startup hook issues
    the token, and the issued token then authenticates requests."""
    port = _free_port()
    env, token = _isolated_token(monkeypatch, tmp_path, port)
    output = tmp_path / "server-output.log"
    with output.open("wb") as log:
        child = subprocess.Popen([sys.executable, "-c", "from localflow.server import main; main()"],
                                 env=env, cwd=ROOT, stdout=log, stderr=subprocess.STDOUT)
        try:
            deadline = time.monotonic() + 60
            while True:
                assert child.poll() is None, output.read_text(errors="replace")
                try:
                    with urlopen(f"http://127.0.0.1:{port}/healthz", timeout=2) as response:
                        if response.status == 200:
                            break
                except OSError:
                    pass
                assert time.monotonic() < deadline, output.read_text(errors="replace")
                time.sleep(0.05)
            issued = token.read_text(encoding="utf-8").strip()
            assert issued and issued != "original-token"
            with urlopen(Request(f"http://127.0.0.1:{port}/api/config?token={issued}"),
                         timeout=5) as response:  # the phone-URL style of auth
                assert response.status == 200
        finally:
            child.terminate()
            try:
                child.wait(timeout=30)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait(timeout=10)

    text = output.read_text(errors="replace")
    bound = text.find(f"Uvicorn running on http://127.0.0.1:{port}")
    issued_at = text.find("Application startup complete")  # the hook that issues the token
    assert -1 < bound < issued_at, text
    assert '"GET /api/config?token=<redacted> HTTP/1.1" 200' in text, text
    assert issued not in text


class _FakeSocket:
    def __init__(self, address=("127.0.0.1", 8756)):
        self.address = address
        self.closed = False

    def getsockname(self):
        return self.address

    def close(self):
        self.closed = True


@pytest.fixture
def fake_main(monkeypatch):
    """Everything main() reaches outside this process, replaced and recorded in
    `events`. uvicorn.run is a tripwire: it runs the startup hook before binding."""
    import uvicorn

    state = types.SimpleNamespace(events=[], config=None, server=None)
    events = state.events

    def tripwire(*args, **kwargs):
        raise AssertionError("main() must not use uvicorn.run")

    class Watcher:
        def __init__(self, *args, **kwargs):
            pass

        def start(self):
            events.append("watcher")
            return self

    class FakeConfig:
        def __init__(self, app, **kwargs):
            events.append("config")
            self.app, self.kwargs = app, kwargs
            self.host, self.port, self.backlog = kwargs["host"], kwargs["port"], 2048
            state.config = self

    class FakeServer:
        def __init__(self, config):
            events.append("server")
            self.config, self.started, self.sockets = config, False, None
            state.server = self

        def run(self, sockets=None):
            events.append("run")
            self.sockets = sockets
            state.on_run(self)

    def serve(srv):
        srv.started = True

    state.on_run = serve
    monkeypatch.setattr(uvicorn, "run", tripwire)
    monkeypatch.setattr(uvicorn, "Config", FakeConfig)
    monkeypatch.setattr(uvicorn, "Server", FakeServer)
    monkeypatch.setattr(server, "_serving_since", None)
    monkeypatch.setattr(server, "prepare_process_logs", lambda: events.append("logs"))
    monkeypatch.setattr(server, "ConfigWatcher", Watcher)
    monkeypatch.setattr(server, "load_or_create", lambda: events.append("rotate") or "spy")
    return state


class _Lines(logging.Handler):
    def __init__(self):
        super().__init__(logging.DEBUG)
        self.lines = []

    def emit(self, record):
        self.lines.append(record.getMessage())


@pytest.fixture
def uvicorn_error_lines():
    logger = logging.getLogger("uvicorn.error")
    handler = _Lines()
    saved = (logger.level, logger.disabled)
    logger.addHandler(handler)
    logger.setLevel(logging.INFO)
    logger.disabled = False
    try:
        yield handler.lines
    finally:
        logger.removeHandler(handler)
        logger.setLevel(saved[0])
        logger.disabled = saved[1]


def test_main_binds_then_hands_sockets_to_uvicorn(fake_main, monkeypatch, uvicorn_error_lines):
    sockets = [_FakeSocket(), _FakeSocket(("::1", 8756, 0, 0))]

    def binder(host, port, backlog):
        fake_main.events.append(("bind", host, port, backlog))
        return sockets

    monkeypatch.setattr(server, "_bind_listen_sockets", binder)

    server.main()

    kwargs = fake_main.config.kwargs
    assert (kwargs["host"], kwargs["port"]) == (server._config.server_host,
                                                server._config.server_port)
    assert fake_main.server.sockets is sockets
    bind = ("bind", server._config.server_host, server._config.server_port, 2048)
    assert fake_main.events == ["logs", "config", bind, "watcher", "server", "run"]
    assert "rotate" not in fake_main.events  # main() itself never issues a token
    log_config = kwargs["log_config"]
    for filters in (log_config["handlers"]["access"]["filters"],
                    log_config["loggers"]["uvicorn.access"]["filters"]):
        assert filters[-2:] == ["localflow_speaker_paths", "localflow_query_secrets"]
    assert all(sock.closed for sock in sockets)
    assert "Uvicorn running on http://127.0.0.1:8756 (Press CTRL+C to quit)" in uvicorn_error_lines
    assert "Uvicorn running on http://[::1]:8756 (Press CTRL+C to quit)" in uvicorn_error_lines


def test_main_bind_failure_exits_3_without_rotation_or_watcher(
        fake_main, monkeypatch, uvicorn_error_lines):
    def busy(host, port, backlog):
        fake_main.events.append("bind")
        raise OSError(errno.EADDRINUSE, "Address already in use")

    monkeypatch.setattr(server, "_bind_listen_sockets", busy)

    with pytest.raises(SystemExit) as exited:
        server.main()

    assert exited.value.code == 3
    assert fake_main.events == ["logs", "config", "bind"]  # no rotate, watcher or server
    assert fake_main.server is None
    assert any("Address already in use" in line for line in uvicorn_error_lines)


@pytest.mark.parametrize("interrupt,started", [(True, True), (True, False), (False, False)])
def test_main_closes_sockets_and_exits_3_only_if_uvicorn_never_started(
        fake_main, monkeypatch, interrupt, started):
    sockets = [_FakeSocket()]
    monkeypatch.setattr(server, "_bind_listen_sockets", lambda host, port, backlog: sockets)

    def run(srv):
        srv.started = started
        if interrupt:
            raise KeyboardInterrupt

    fake_main.on_run = run

    if started:
        server.main()
    else:
        with pytest.raises(SystemExit) as exited:
            server.main()
        assert exited.value.code == 3
    assert sockets[0].closed


def test_bind_listen_sockets_busy_and_free_port():
    with _listening() as busy:
        with pytest.raises(OSError) as raised:
            server._bind_listen_sockets("127.0.0.1", busy, 8)
        assert raised.value.errno in {errno.EADDRINUSE,
                                      getattr(errno, "WSAEADDRINUSE", errno.EADDRINUSE)}

    sockets = server._bind_listen_sockets("127.0.0.1", 0, 8)
    try:
        assert [sock.family for sock in sockets] == [socket.AF_INET]
        port = sockets[0].getsockname()[1]
        with socket.create_connection(("127.0.0.1", port), timeout=5):
            pass  # accepted into the backlog: the socket is listening
        if os.name == "posix":
            assert sockets[0].getsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR)
        if hasattr(socket, "SO_REUSEPORT"):
            assert not sockets[0].getsockopt(socket.SOL_SOCKET, socket.SO_REUSEPORT)
    finally:
        _close_all(sockets)


def test_bind_listen_sockets_never_sets_reuseaddr_on_windows(monkeypatch):
    monkeypatch.setattr(server, "os", types.SimpleNamespace(name="nt"))

    sockets = server._bind_listen_sockets("127.0.0.1", 0, 8)
    try:
        assert not sockets[0].getsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR)
    finally:
        _close_all(sockets)


def _fake_resolver(monkeypatch, table):
    """getaddrinfo answers the made-up names in `table` (IPv4 TCP entries)."""
    real = socket.getaddrinfo

    def getaddrinfo(host, *args, **kwargs):
        if host in table:
            return [(socket.AF_INET, socket.SOCK_STREAM, socket.IPPROTO_TCP, "", address)
                    for address in table[host]]
        return real(host, *args, **kwargs)

    monkeypatch.setattr(server.socket, "getaddrinfo", getaddrinfo)


def test_bind_listen_sockets_binds_a_repeated_address_once(monkeypatch):
    port = _free_port()
    _fake_resolver(monkeypatch, {"twice.invalid": [("127.0.0.1", port)] * 2})

    sockets = server._bind_listen_sockets("twice.invalid", port, 8)
    try:
        assert [sock.getsockname() for sock in sockets] == [("127.0.0.1", port)]
    finally:
        _close_all(sockets)


def test_bind_listen_sockets_closes_what_it_bound_when_another_address_fails(monkeypatch):
    free = _free_port()
    with _listening() as busy:
        _fake_resolver(monkeypatch, {"two.invalid": [("127.0.0.1", free), ("127.0.0.1", busy)]})
        with pytest.raises(OSError):
            server._bind_listen_sockets("two.invalid", 0, 8)

    probe = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        probe.bind(("127.0.0.1", free))  # fails if the first socket were left bound
    finally:
        probe.close()


def _address_unavailable(address):
    probe = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        probe.bind((address, 0))
    except OSError as exc:
        return exc.errno == errno.EADDRNOTAVAIL
    finally:
        probe.close()
    return False


def test_bind_listen_sockets_skips_an_address_this_host_does_not_have(monkeypatch):
    if not _address_unavailable("192.0.2.1"):
        pytest.skip("this host can bind the TEST-NET address")
    _fake_resolver(monkeypatch, {"mixed.invalid": [("192.0.2.1", 0), ("127.0.0.1", 0)],
                                 "absent.invalid": [("192.0.2.1", 0)]})

    sockets = server._bind_listen_sockets("mixed.invalid", 0, 8)
    try:
        assert [sock.getsockname()[0] for sock in sockets] == ["127.0.0.1"]
    finally:
        _close_all(sockets)
    with pytest.raises(OSError, match="could not bind on any address"):
        server._bind_listen_sockets("absent.invalid", 0, 8)


def test_bind_listen_sockets_localhost_listens_on_each_family_separately():
    sockets = server._bind_listen_sockets("localhost", 0, 8)
    try:
        assert sockets
        for sock in sockets:
            assert sock.family in (socket.AF_INET, socket.AF_INET6)
            if sock.family == socket.AF_INET6:
                assert sock.getsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY) == 1
            with socket.create_connection(sock.getsockname()[:2], timeout=5):
                pass
    finally:
        _close_all(sockets)


def _require_ipv6_loopback():
    """Skip unless this host can bind, and so connect to, the IPv6 loopback."""
    if not socket.has_ipv6:
        pytest.skip("this Python has no IPv6 support")
    try:
        with socket.socket(socket.AF_INET6, socket.SOCK_STREAM) as probe:
            probe.bind(("::1", 0))
    except OSError as exc:
        pytest.skip(f"no IPv6 loopback on this host ({exc})")


def test_bind_listen_sockets_ipv6_loopback_is_v6_only():
    _require_ipv6_loopback()

    sockets = server._bind_listen_sockets("::1", 0, 8)
    try:
        assert [sock.family for sock in sockets] == [socket.AF_INET6]
        assert sockets[0].getsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY) == 1
        with socket.create_connection(("::1", sockets[0].getsockname()[1]), timeout=5):
            pass
    finally:
        _close_all(sockets)


def test_bind_listen_sockets_wildcard_listens_on_both_families_on_one_port():
    """Host "" is 0.0.0.0 and :: on one port. Without IPV6_V6ONLY the :: socket
    would claim IPv4 too, and the two would collide (EADDRINUSE)."""
    _require_ipv6_loopback()
    port = _free_port()

    sockets = server._bind_listen_sockets("", port, 8)
    try:
        assert sorted(sock.family for sock in sockets) == sorted(
            [socket.AF_INET, socket.AF_INET6])
        assert {sock.getsockname()[1] for sock in sockets} == {port}
        for sock in sockets:
            if sock.family == socket.AF_INET6:
                assert sock.getsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY) == 1
        for address in ("127.0.0.1", "::1"):
            with socket.create_connection((address, port), timeout=5):
                pass  # accepted by that family's own listening socket
    finally:
        _close_all(sockets)


# ---- F3: no token or launch code in the access log; app.log is private ------

SECRET = "S3cr3t-T0ken-q9"
CODE = "L4unch-C0de-z7"


def _access_record(path, method="GET"):
    return logging.LogRecord(
        "uvicorn.access", logging.INFO, __file__, 1, '%s - "%s %s HTTP/%s" %d',
        ("127.0.0.1:50000", method, path, "1.1", 200), None)


@pytest.mark.parametrize("path,expected", [
    (f"/?token={SECRET}", "/?token=<redacted>"),
    (f"/api/config?token={SECRET}", "/api/config?token=<redacted>"),
    (f"/?launch={CODE}", "/?launch=<redacted>"),
    (f"/launch?launch={CODE}&x=1", "/launch?launch=<redacted>&x=1"),
    (f"/x?a=1&token={SECRET}&b=2", "/x?a=1&token=<redacted>&b=2"),
    (f"/x?TOKEN={SECRET}", "/x?TOKEN=<redacted>"),
    (f"/x?%74oken={SECRET}", "/x?%74oken=<redacted>"),
    (f"/x?token={SECRET};x=1", "/x?token=<redacted>;x=1"),
    (f"/x?x=1;token={SECRET}", "/x?x=1;token=<redacted>"),
    (f"/x?token=a={SECRET}", "/x?token=<redacted>"),
    ("/transcribe?clean=1", "/transcribe?clean=1"),
    (f"/api/speakers?token={SECRET}", "/api/speakers/<redacted>"),
])
def test_access_log_redacts_token_and_launch_query_values(path, expected):
    record = _access_record(path)

    assert server._SpeakerPathFilter().filter(record) is True
    assert server._QuerySecretFilter().filter(record) is True

    line = record.getMessage()
    assert line == f'127.0.0.1:50000 - "GET {expected} HTTP/1.1" 200'
    assert SECRET not in line and CODE not in line


@pytest.mark.parametrize("args", [
    None, {"token": SECRET}, ("127.0.0.1:1", "GET"),
    ("127.0.0.1:1", "GET", 7, "1.1", 200),
], ids=["none", "mapping", "short", "non-str-path"])
def test_query_filter_leaves_other_records_untouched(args):
    record = logging.LogRecord("uvicorn.access", logging.INFO, __file__, 1, "x", None, None)
    record.args = args

    assert server._QuerySecretFilter().filter(record) is True
    assert record.args is args


def test_query_filter_is_idempotent():
    record = _access_record(f"/?token={SECRET}&launch={CODE}")

    for _ in range(2):
        assert server._QuerySecretFilter().filter(record) is True

    assert record.args[2] == "/?token=<redacted>&launch=<redacted>"


def test_uvicorn_log_config_chains_query_filter_after_speaker_filter():
    config = server._uvicorn_log_config()

    assert config["filters"]["localflow_query_secrets"] == {"()": server._QuerySecretFilter}
    assert config["filters"]["localflow_speaker_paths"] == {"()": server._SpeakerPathFilter}
    for filters in (config["handlers"]["access"]["filters"],
                    config["loggers"]["uvicorn.access"]["filters"]):
        assert filters[-2:] == ["localflow_speaker_paths", "localflow_query_secrets"]


def test_access_log_end_to_end_redacts_phone_url(capsys):
    loggers = [logging.getLogger(n) for n in ("uvicorn", "uvicorn.error", "uvicorn.access")]
    saved = [(lg.handlers[:], lg.filters[:], lg.level, lg.propagate) for lg in loggers]
    access = loggers[2]
    try:
        logging.config.dictConfig(server._uvicorn_log_config())
        access.info('%s - "%s %s HTTP/%s" %d', "127.0.0.1:1", "GET", f"/?token={SECRET}",
                    "1.1", 200)
        access.info('%s - "%s %s HTTP/%s" %d', "127.0.0.1:1", "GET",
                    f"/settings?launch={CODE}&x=1", "1.1", 200)
        for handler in access.handlers:
            handler.flush()
    finally:
        for lg, (handlers, filters, level, propagate) in zip(loggers, saved):
            lg.handlers[:], lg.filters[:] = handlers, filters
            lg.setLevel(level)
            lg.propagate = propagate

    out = capsys.readouterr().out
    assert "GET /?token=<redacted> HTTP/1.1" in out
    assert "GET /settings?launch=<redacted>&x=1 HTTP/1.1" in out
    assert SECRET not in out and CODE not in out


@posix_only
def test_app_log_created_0600(monkeypatch, tmp_path):
    from localflow import main_app

    monkeypatch.setenv("HOME", str(tmp_path))

    with _umask(0o022):
        with main_app._log_file() as log:
            log.write(b"first\n")
        with main_app._log_file() as log:  # an existing log is appended to
            log.write(b"second\n")

    path = tmp_path / ".localflow" / "app.log"
    assert stat.S_IMODE(path.stat().st_mode) == 0o600
    assert path.read_bytes() == b"first\nsecond\n"


# ---- F8: a removed or revoked key stops at once -----------------------------

OPENAI_URL = "https://api.openai.com/v1"
KEY = "fake-openai-key-KEY-8f3a"
FK = "fake-fireworks-key-FK-77c1"


@pytest.fixture
def vault(monkeypatch):
    """In-memory secrets shared by provider_keys, llm_activation and the factory."""
    store = {}

    def get_secret(name):
        return store.get(name, "")

    def set_secret(name, value):
        store[name] = value

    def delete_secret(name):
        store.pop(name, None)

    monkeypatch.setattr(secrets, "get_secret", get_secret)
    monkeypatch.setattr(secrets, "set_secret", set_secret)
    monkeypatch.setattr(secrets, "delete_secret", delete_secret)
    monkeypatch.setattr(factory, "get_secret", get_secret)
    return store


class _Response:
    def __init__(self, payload):
        self._payload = payload

    def raise_for_status(self):
        pass

    def json(self):
        return self._payload


@pytest.fixture
def http(monkeypatch):
    """(method, url, headers) of every OpenAI-compatible request; nothing leaves."""
    sent = []

    def post(url, **kwargs):
        sent.append(("POST", url, dict(kwargs.get("headers") or {})))
        return _Response({"choices": [{"message": {"content": "ok"}}]})

    def get(url, **kwargs):
        sent.append(("GET", url, dict(kwargs.get("headers") or {})))
        return _Response({"data": [{"id": "gpt-test"}]})

    monkeypatch.setattr(llm_openai_compat.requests, "post", post)
    monkeypatch.setattr(llm_openai_compat.requests, "get", get)
    return sent


def _activated(store):
    """An OpenAI config activated on Models & keys: its own endpoint-bound snapshot."""
    ref = llm_activation.new_ref("openai")
    store["provider_key_openai"] = KEY
    store[ref] = llm_activation.encode(OPENAI_URL, KEY)
    store[llm_activation.INDEX_NAME] = llm_activation.encode_index([ref])
    return Config(llm_provider="openai-compatible", llm_base_url=OPENAI_URL,
                  llm_model="gpt-test", llm_key_ref=ref)


def test_openai_client_drops_revoked_activated_key(vault, http):
    config = _activated(vault)
    llm = factory.build_llm(config)
    assert llm.complete("s", "u") == "ok"
    assert http[-1][2]["Authorization"] == f"Bearer {KEY}"

    keys.remove_key("openai", config=config)  # Models & keys "Remove"

    assert llm.complete("s", "u") == "ok"
    assert "Authorization" not in http[-1][2]


def test_openai_client_drops_removed_legacy_key(vault, http):
    vault["llm_api_key"] = KEY
    llm = factory.build_llm(Config(llm_provider="openai-compatible",
                                   llm_base_url=OPENAI_URL, llm_model="gpt-test"))
    llm.complete("s", "u")
    assert http[-1][2]["Authorization"] == f"Bearer {KEY}"

    vault["llm_api_key"] = ""  # cleared in web Settings

    llm.complete("s", "u")
    assert "Authorization" not in http[-1][2]


def test_legacy_client_never_sends_a_replacement_key_to_its_old_endpoint(vault, http):
    vault["llm_api_key"] = KEY
    llm = factory.build_llm(Config(llm_provider="openai-compatible",
                                   llm_base_url=OPENAI_URL, llm_model="gpt-test"))
    llm.complete("s", "u")
    assert http[-1][2]["Authorization"] == f"Bearer {KEY}"

    vault["llm_api_key"] = "replacement-key-for-another-endpoint"

    llm.complete("s", "u")
    assert "Authorization" not in http[-1][2]


def test_list_models_uses_current_key(vault, http):
    config = _activated(vault)
    llm = factory.build_llm(config)
    llm.list_models()
    assert http[-1][:2] == ("GET", f"{OPENAI_URL}/models")
    assert http[-1][2]["Authorization"] == f"Bearer {KEY}"

    keys.remove_key("openai", config=config)

    llm.list_models()
    assert "Authorization" not in http[-1][2]


def test_workprompts_client_stops_after_fireworks_key_removed(vault, http):
    keys.save_key("fireworks", FK)
    llm = factory.build_workprompts_llm(Config())
    llm.complete("s", "u")
    assert http[-1][2]["Authorization"] == f"Bearer {FK}"
    sent = len(http)

    keys.remove_key("fireworks")

    with pytest.raises(ProviderError):
        llm.complete("s", "u")
    assert WorkPromptGenerator(llm).generate("notes") == ""
    assert len(http) == sent  # no request at all once the key is gone


def test_revoked_key_never_logged(vault, http, caplog):
    caplog.set_level(logging.DEBUG)
    config = _activated(vault)
    keys.save_key("fireworks", FK)
    cleanup = factory.build_llm(config)
    prompts = factory.build_workprompts_llm(Config())
    cleanup.complete("s", "u")
    prompts.complete("s", "u")

    keys.remove_key("openai", config=config)
    keys.remove_key("fireworks")

    cleanup.complete("s", "u")
    cleanup.list_models()
    errors = []
    for call in (lambda: prompts.complete("s", "u"), prompts.list_models):
        try:
            call()
        except ProviderError as exc:
            errors.append(str(exc))
    assert WorkPromptGenerator(prompts).generate("notes") == ""

    assert len(errors) == 2
    assert "activated provider key is missing" in caplog.text
    texts = [caplog.text, *errors, *(record.getMessage() for record in caplog.records)]
    assert not [text for text in texts if KEY in text or FK in text]


def test_copied_client_keeps_key_source(vault, http):
    config = _activated(vault)
    llm = factory.build_llm(config)
    copies = [copy.copy(llm), title_client(llm)]
    assert all(client.api_key_source is not None for client in copies)

    keys.remove_key("openai", config=config)

    for client in copies:
        client.complete("s", "u")
        assert "Authorization" not in http[-1][2]
