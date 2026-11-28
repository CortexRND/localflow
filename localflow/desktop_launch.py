"""Launch of LocalFlow Preview (`lf-desktop`) from the `lf` CLI.

Only `lf hub`, bare `lf phrases` and the `lf setup` window call `launch`, after
their own validation. The direct window dispatchers (`python -m
localflow.hub_window`, `phrases_window`, `setup_window`) never come here, so
they stay the stable legacy escape paths and can't recurse.

Selection, highest first: `--gpui` / `--legacy`, then `LOCALFLOW_RUNTIME=python`
(legacy; any other value is ignored), then `LOCALFLOW_UI`, then `DEFAULT_UI`
(gpui). There is no config key. Only a GPUI selection looks for a native
binary: an absolute `LOCALFLOW_DESKTOP_BIN`, else the package that
`scripts/install_gpui_preview.sh` owns (Linux, macOS) or the `LocalFlow Preview`
folder unzipped into `%LOCALAPPDATA%\\Programs\\` (Windows). PATH and build trees are never
searched. Anything wrong prints one short notice and opens exactly today's
legacy window once. A sandbox request (`LOCALFLOW_SANDBOX`) is refused rather
than turned into a real-data launch. The Hub routes (`lf hub`, `lf phrases`)
open the preview only once LocalFlow is set up (the active config has the
setup marker), so they never land in the preview's own first-run wizard; only
`lf setup --gpui` opens that.

The default is conditional and covers only configured Hub / phrases windows.
When GPUI comes only from `DEFAULT_UI` (no flag, no
`LOCALFLOW_RUNTIME=python`, blank or absent `LOCALFLOW_UI`), these open the legacy window quietly, as before: a setup
request (`lf setup`, or the Setup page); an unsupported platform, or no
override and nothing at the package root; and a config without the setup
marker in the active config file (`main_app.is_configured`, without its
legacy flat fallback; this launcher never migrates or writes, though the
CLI's own config load may already have migrated a flat file into an active
config, which then counts), because LocalFlow Preview would open its
own first-run wizard, whose native model choices the Python runtime that owns
dictation may not be able to run. Otherwise anything at the package root, or
a non-empty override, is a candidate and goes through the same checks and
notices as `--gpui`. An explicit `--gpui` / `LOCALFLOW_UI=gpui` skips these
quiet checks but not the set-up check above: after the probe, a Hub route that
isn't set up prints `NOTICE_NOT_SET_UP` and opens the legacy window.
"""

from __future__ import annotations

import logging
import os
import plistlib
import re
import stat
import subprocess
import sys
import tempfile
from collections.abc import Callable, Mapping
from pathlib import Path

import click

DEFAULT_UI = "gpui"  # Scope 4b. Rollback: "legacy" here and in lf-rs restores 4a.
UI_CHOICES = ("gpui", "legacy")
UI_ENV = "LOCALFLOW_UI"
RUNTIME_ENV = "LOCALFLOW_RUNTIME"  # the launcher only honours `python`
BIN_ENV = "LOCALFLOW_DESKTOP_BIN"
SANDBOX_ENV = "LOCALFLOW_SANDBOX"
# The interpreter running this `lf`, for History Retry's fallback to this
# install's speech model (`python -m localflow.cli history retry --json`).
PYTHON_ENV = "LOCALFLOW_PYTHON"

# Ownership metadata written by scripts/install_gpui_preview.sh.
LINUX_ROOT = (".local", "share", "localflow-preview")
LINUX_MANIFEST_NAME = "localflow-preview"  # also the Windows MANIFEST.json name
WINDOWS_ROOT = ("Programs", "LocalFlow Preview")  # under %LOCALAPPDATA%
MAC_APP = ("Applications", "LocalFlow Preview.app")
MAC_BUNDLE_ID = "com.cortexrnd.localflow.desktop-preview"

# The `lf-desktop --help` line promising its exit status: 0 only when a window
# opened (then closed) or the request was handed to the open window, 1 when no
# window could open. Scope 3 preview builds (also 0.2.2, with --page/--setup)
# lack it and exit 0 even when no window opens, so they're treated as too old.
# Same marker as lf_ui::desktop_launch::LAUNCH_STATUS_MARKER and lf-desktop's USAGE.
LAUNCH_STATUS_MARKER = "EXIT STATUS (launch-status: 1):"

PROBE_TIMEOUT = 5.0  # seconds; only this `--help` probe is ever killed
STARTUP_WAIT = 1.5  # seconds a launched window is watched for an early exit
_MAX_METADATA_BYTES = 1 << 20
_MAX_HELP_BYTES = 64 * 1024

_PREFIX = "lf: "
_LEGACY = "; opening the legacy window."
NOTICE_INVALID_ENV = f"{_PREFIX}{UI_ENV} must be gpui or legacy{_LEGACY}"
NOTICE_PLATFORM = f"{_PREFIX}LocalFlow Preview has no package for this platform{_LEGACY}"
NOTICE_NOT_INSTALLED = (
    f"{_PREFIX}LocalFlow Preview isn't installed (see scripts/install_gpui_preview.sh){_LEGACY}"
)
NOTICE_NOT_INSTALLED_WINDOWS = (
    f"{_PREFIX}LocalFlow Preview isn't installed (unzip the LocalFlow Preview folder "
    f"into %LOCALAPPDATA%\\Programs){_LEGACY}"
)
NOTICE_NOT_OWNED = (
    f"{_PREFIX}the LocalFlow Preview install location holds something the preview "
    f"installer didn't install{_LEGACY}"
)
NOTICE_BAD_OVERRIDE = (
    f"{_PREFIX}{BIN_ENV} must be an absolute path to an executable lf-desktop{_LEGACY}"
)
NOTICE_PROBE = (
    f"{_PREFIX}that lf-desktop is too old (update LocalFlow Preview) or isn't "
    f"LocalFlow Preview{_LEGACY}"
)
NOTICE_SPAWN = f"{_PREFIX}couldn't start LocalFlow Preview{_LEGACY}"
NOTICE_NOT_SET_UP = f"{_PREFIX}LocalFlow isn't set up yet (run lf setup){_LEGACY}"
NOTICE_EARLY_EXIT = f"{_PREFIX}LocalFlow Preview exited during startup (code {{code}}){_LEGACY}"
SANDBOX_REFUSAL = (
    f"{SANDBOX_ENV} is set, and `lf` opens LocalFlow Preview only on your real data. "
    "Run the preview directly instead: lf-desktop --sandbox "
    '(Linux: localflow-preview --sandbox; macOS: open -a "LocalFlow Preview" --args --sandbox), '
    f"or use --legacy."
)

GPUI_HELP = (
    "Open LocalFlow Preview (native GPUI app) instead of the legacy window. "
    "Without this flag, only lf hub and lf phrases use it, on Linux, macOS and Windows, "
    "once LocalFlow is set up and the preview is installed; setup and first run "
    "stay legacy. No screen-reader support yet: use --legacy (or lf-hub on macOS)."
)
LEGACY_HELP = (
    "Open the legacy window (also used when LocalFlow Preview isn't installed)."
)


def ui_options(func):
    """`--gpui` / `--legacy` for the three window commands (mutually exclusive)."""
    func = click.option("--legacy", "ui_legacy", is_flag=True, help=LEGACY_HELP)(func)
    return click.option("--gpui", "ui_gpui", is_flag=True, help=GPUI_HELP)(func)


def flag_choice(gpui: bool, legacy: bool) -> str | None:
    if gpui and legacy:
        raise click.UsageError("--gpui and --legacy can't be used together")
    return "gpui" if gpui else "legacy" if legacy else None


def choose_ui(flag: str | None, env: Mapping[str, str]) -> tuple[str, str | None]:
    """(choice, notice): flag, `LOCALFLOW_RUNTIME=python`, `LOCALFLOW_UI`, `DEFAULT_UI`."""
    if flag is not None:
        return flag, None
    if _runtime_python(env):
        return "legacy", None
    value = env.get(UI_ENV, "").strip().lower()
    if not value:
        return DEFAULT_UI, None
    if value in UI_CHOICES:
        return value, None
    return "legacy", NOTICE_INVALID_ENV


def _runtime_python(env: Mapping[str, str]) -> bool:
    """Any other `LOCALFLOW_RUNTIME` value is ignored here (the installers validate it)."""
    return env.get(RUNTIME_ENV, "").strip().lower() == "python"


def implicit_choice(flag: str | None, env: Mapping[str, str]) -> bool:
    """True when the choice comes only from `DEFAULT_UI` (no flag, no runtime, blank env)."""
    return flag is None and not _runtime_python(env) and not env.get(UI_ENV, "").strip()


def sandbox_requested(env: Mapping[str, str]) -> bool:
    """`lf-desktop`'s own rule: `LOCALFLOW_SANDBOX` is exactly `1` or `true`."""
    return env.get(SANDBOX_ENV) in ("1", "true")


def platform_key(platform: str | None = None) -> str | None:
    platform = sys.platform if platform is None else platform
    if platform.startswith("linux"):
        return "linux"
    if platform == "darwin":
        return "macos"
    if platform == "win32":
        return "windows"
    return None


def _real_dir(path: Path) -> bool:
    try:
        return stat.S_ISDIR(os.lstat(path).st_mode)
    except OSError:
        return False


def _small_regular_file(path: Path) -> bytes | None:
    """Contents of a non-symlink regular file of bounded size, else None."""
    try:
        info = os.lstat(path)
        if not stat.S_ISREG(info.st_mode) or info.st_size > _MAX_METADATA_BYTES:
            return None
        return path.read_bytes()[:_MAX_METADATA_BYTES]
    except OSError:
        return None


def _executable_file(path: Path, *, follow_symlinks: bool) -> bool:
    try:
        info = os.stat(path) if follow_symlinks else os.lstat(path)
    except OSError:
        return False
    return stat.S_ISREG(info.st_mode) and os.access(path, os.X_OK)


def _manifest_owned(root: Path) -> bool:
    import json

    raw = _small_regular_file(root / "MANIFEST.json")
    if raw is None:
        return False
    try:
        manifest = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, ValueError):
        return False
    return isinstance(manifest, dict) and manifest.get("name") == LINUX_MANIFEST_NAME


def _mac_owned(app: Path) -> bool:
    raw = _small_regular_file(app / "Contents" / "Info.plist")
    if raw is None:
        return False
    try:
        info = plistlib.loads(raw)
    except Exception:  # noqa: BLE001 - any malformed plist means "not ours"
        return False
    return isinstance(info, dict) and info.get("CFBundleIdentifier") == MAC_BUNDLE_ID


def local_appdata(env: Mapping[str, str], home: Path) -> Path:
    """`LOCALAPPDATA` when it's an absolute path, else `<home>/AppData/Local`."""
    value = env.get("LOCALAPPDATA", "")
    if value and Path(value).is_absolute():
        return Path(value)
    return home.joinpath("AppData", "Local")


def _package_root(key: str, env: Mapping[str, str], home: Path) -> Path:
    if key == "linux":
        return home.joinpath(*LINUX_ROOT)
    if key == "windows":
        return local_appdata(env, home).joinpath(*WINDOWS_ROOT)
    return home.joinpath(*MAC_APP)


def not_installed_notice(key: str | None) -> str:
    """Windows has no installer script, only the unzipped folder."""
    return NOTICE_NOT_INSTALLED_WINDOWS if key == "windows" else NOTICE_NOT_INSTALLED


def owned_install(
    key: str, home: Path, env: Mapping[str, str] | None = None
) -> tuple[Path | None, str | None]:
    """The preview package's `lf-desktop`, only if its metadata says it's ours."""
    root = _package_root(key, {} if env is None else env, home)
    if key == "linux":
        exe = root / "bin" / "lf-desktop"
        owned = _manifest_owned
    elif key == "windows":
        exe = root / "lf-desktop.exe"
        owned = _manifest_owned
    else:
        exe = root / "Contents" / "MacOS" / "lf-desktop"
        owned = _mac_owned
    if not os.path.lexists(root):
        return None, not_installed_notice(key)
    if not _real_dir(root) or not owned(root):
        return None, NOTICE_NOT_OWNED
    if not _executable_file(exe, follow_symlinks=False):
        return None, not_installed_notice(key)
    return exe, None


def find_desktop(
    env: Mapping[str, str], platform: str | None = None, home: Path | None = None
) -> tuple[Path | None, str | None]:
    """(executable, notice). An explicit override never falls through to the package."""
    key = platform_key(platform)
    if key is None:
        return None, NOTICE_PLATFORM
    override = env.get(BIN_ENV, "")
    if override:
        path = Path(override)
        if not path.is_absolute() or not _executable_file(path, follow_symlinks=True):
            return None, NOTICE_BAD_OVERRIDE
        return path, None
    home = home if home is not None else Path.home()
    if not home.is_absolute():  # same as the Rust helper: absolute paths only
        return None, not_installed_notice(key)
    return owned_install(key, home, env)


def candidate_absent(
    env: Mapping[str, str], platform: str | None = None, home: Path | None = None
) -> bool:
    """For the implicit default only: nothing to try, so stay quiet.

    True on an unsupported platform, or with no override and nothing at the
    package root (or no absolute HOME). Anything at the root, owned or not,
    is a candidate that `find_desktop` then checks and reports.
    """
    key = platform_key(platform)
    if key is None:
        return True
    if env.get(BIN_ENV, ""):
        return False
    if home is None:
        try:
            home = Path.home()
        except RuntimeError:  # no HOME and no passwd entry: nothing to find (as in lf-rs)
            return True
    if not home.is_absolute():
        return True
    return not os.path.lexists(_package_root(key, env, home))


def setup_route(page: str | None, setup: bool) -> bool:
    """A setup request: `lf setup`'s window, or the Setup page."""
    return setup or (page is not None and page.strip() == "Setup")


def configured() -> bool:
    """An active config that passes `main_app.is_configured()`, read-only and quiet.

    The same marker LocalFlow Preview and the legacy app use to skip the
    first-run wizard: `[setup] version > 0` or an explicit STT provider/model,
    but only in the active config file. Deliberately stricter than
    `main_app.is_configured`, which falls back to the legacy flat file: native
    checks only the active file. This helper never writes or migrates
    anything on disk. A flat file the CLI's eager `load_config()` already
    migrated is an active config like any other; when that migration is
    deferred or fails, no active file exists and the legacy window opens,
    which handles its migration as before. Config warnings are silenced here so that the implicit default stays
    quiet, as in lf-rs; a home that can't be resolved counts as not configured.
    """
    try:
        return set_up(quiet=True)
    except RuntimeError:  # no HOME and no passwd entry (Path.home)
        return False


# Exact tokens, as in lf_ui::desktop_launch::help_has_interface: the identity
# can't continue with a word character or `-`, and each flag line is the exact
# token followed by whitespace or the end of the line.
_HELP_IDENTITY = re.compile(r"\A\s*lf-desktop(?![\w-])")
_HELP_PAGE = re.compile(r"^[ \t]*--page <PAGE>(?:[ \t]|$)", re.MULTILINE)
_HELP_SETUP = re.compile(r"^[ \t]*--setup(?:[ \t]|$)", re.MULTILINE)
_HELP_LAUNCH_STATUS = re.compile(rf"^[ \t]*{re.escape(LAUNCH_STATUS_MARKER)}[ \t]*$", re.MULTILINE)


def probe(exe: Path, timeout: float | None = None) -> bool:
    """True when `exe --help` is an lf-desktop with `--page`/`--setup` and the
    launch-status promise.

    A version number alone isn't enough: early unpackaged 0.2.2 builds have no
    Setup, and Scope 3 packages exit 0 when no window opens. Output goes to a
    temporary file (no pipe to fill); only this probe is killed when it hangs.
    """
    try:
        with tempfile.TemporaryFile() as out:
            proc = subprocess.Popen(
                [str(exe), "--help"],
                stdin=subprocess.DEVNULL,
                stdout=out,
                stderr=subprocess.DEVNULL,
                close_fds=True,
            )
            try:
                code = proc.wait(timeout=PROBE_TIMEOUT if timeout is None else timeout)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
                return False
            out.seek(0)
            text = out.read(_MAX_HELP_BYTES).decode("utf-8", errors="replace")
    except OSError:
        return False
    return (
        code == 0
        and bool(_HELP_IDENTITY.match(text))
        and bool(_HELP_PAGE.search(text))
        and bool(_HELP_SETUP.search(text))
        and bool(_HELP_LAUNCH_STATUS.search(text))
    )


def set_up(*, quiet: bool = False) -> bool:
    """The active config file has the setup marker (`main_app.is_configured`).

    Only the active config is read: an unmigrated legacy flat file stays on the
    legacy window (which migrates it) and counts from the next launch. `quiet`
    silences `localflow.config` warnings (the implicit default).
    """
    # Config readers only; no GUI, audio or runtime.
    from localflow.config import config_path
    from localflow.main_app import is_configured

    logger = logging.getLogger("localflow.config")
    disabled = logger.disabled
    logger.disabled = disabled or quiet
    try:
        return config_path().exists() and is_configured()
    except OSError:  # e.g. an untraversable config directory
        return False
    finally:
        logger.disabled = disabled


def desktop_argv(exe: Path, *, page: str | None = None, setup: bool = False) -> list[str]:
    """Closed argv: nothing from the user's command line, never --engine/--sandbox."""
    from localflow.hub_route import canonical_page

    if setup:
        return [str(exe), "--setup"]
    if page is None:
        return [str(exe)]  # lf-desktop keeps its own first-run wizard policy
    canonical = canonical_page(page)
    if canonical is None:
        raise ValueError(f"not a Hub page: {page!r}")
    return [str(exe), "--page", canonical]


def spawn(argv: list[str], wait: float | None = None) -> tuple[bool, str | None]:
    """Start the window detached; (started, notice). Never kills the window.

    Exit 0 within `wait` is a hand-off to an already open window. A crash after
    `wait` isn't seen here. stderr is inherited (nothing captured or logged).
    """
    # posix: its own session, so a hang-up of the terminal that ran `lf` doesn't
    # reach the window. Windows: its own process group, so a Ctrl+C typed in the
    # console that ran `lf` doesn't reach it.
    if os.name == "posix":
        popen_kwargs = {"start_new_session": True}
    else:
        popen_kwargs = {"creationflags": getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0)}
    env = dict(os.environ)
    if sys.executable:
        env[PYTHON_ENV] = sys.executable
    try:
        proc = subprocess.Popen(
            argv,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            close_fds=True,
            env=env,
            **popen_kwargs,
        )
    except OSError:
        return False, NOTICE_SPAWN
    try:
        code = proc.wait(timeout=STARTUP_WAIT if wait is None else wait)
    except subprocess.TimeoutExpired:
        return True, None
    if code == 0:
        return True, None
    return False, NOTICE_EARLY_EXIT.format(code=code)


def _notice(message: str) -> None:
    click.echo(message, err=True)


def launch(
    flag: str | None,
    legacy: Callable[[], object],
    *,
    page: str | None = None,
    setup: bool = False,
    env: Mapping[str, str] | None = None,
) -> None:
    """Open the selected window: LocalFlow Preview, or `legacy()` exactly once."""
    env = os.environ if env is None else env
    choice, notice = choose_ui(flag, env)
    if notice:
        _notice(notice)
    if choice != "gpui":
        legacy()
        return
    # The conditional default covers configured Hub / phrases only: setup and
    # first run stay on the legacy wizard, and nothing installed stays legacy.
    # Cheapest first, so a setup request inspects nothing.
    implicit = implicit_choice(flag, env)
    if implicit and (setup_route(page, setup) or candidate_absent(env) or not configured()):
        legacy()
        return
    if sandbox_requested(env):
        raise click.ClickException(SANDBOX_REFUSAL)
    exe, notice = find_desktop(env)
    if exe is not None and not probe(exe):
        exe, notice = None, NOTICE_PROBE
    if exe is not None and not setup and not set_up(quiet=implicit):
        exe, notice = None, NOTICE_NOT_SET_UP  # never the preview's own wizard
    if exe is not None:
        started, notice = spawn(desktop_argv(exe, page=page, setup=setup))
        if started:
            return
    _notice(notice or NOTICE_SPAWN)
    legacy()
