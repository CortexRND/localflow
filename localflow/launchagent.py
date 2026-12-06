"""launchd LaunchAgent management — run localflow on login, always on.

Installs a per-user LaunchAgent that starts the `localflow` console script at
login and relaunches it on a crash (nonzero exit) but not after a clean exit
0 — see `plist_content` for why. Scoped to the Aqua session type because
dictation needs a GUI session for the microphone, Accessibility (paste
injection), and clipboard.
"""

import os
import plistlib
import subprocess
import sys
from pathlib import Path

LABEL = "com.cortexrnd.localflow"
# A native agent's program (scripts/macos_launchagent.sh's is_rust).
NATIVE_AGENT_SUFFIXES = ("/Contents/MacOS/lf-hub", "/Contents/MacOS/lf-desktop")

# lf-rs's refusal (rust/lf/src/native.rs), naming this command.
NATIVE_AGENT = (
    "the LocalFlow login agent belongs to the native LocalFlow app; lf will not replace it. "
    "To switch back to Python run: LOCALFLOW_RUNTIME=python ./install.sh"
)


def is_native_agent(plist: Path) -> bool:
    """Whether the agent at ``plist`` is the native app's: its
    ``ProgramArguments[0]`` ends with ``/Contents/MacOS/lf-hub`` or
    ``/Contents/MacOS/lf-desktop`` (lf-rs's rule)."""
    try:
        agent = plistlib.loads(Path(plist).read_bytes())
    except Exception:  # noqa: BLE001 - an unreadable plist is not native, as in lf-rs
        return False
    arguments = agent.get("ProgramArguments") if isinstance(agent, dict) else None
    program = arguments[0] if isinstance(arguments, list) and arguments else None
    return isinstance(program, str) and program.endswith(NATIVE_AGENT_SUFFIXES)


def _default_program() -> str:
    """Path to the `localflow` console script next to the current Python.

    `sys.executable`'s directory is the venv's bin dir, where `pip install -e .`
    puts the `localflow` entry-point script alongside python/pip.
    """
    return str(Path(sys.executable).parent / "localflow")


def _log_dir() -> Path:
    return Path.home() / ".localflow"


def _plist_path() -> Path:
    return Path.home() / "Library" / "LaunchAgents" / f"{LABEL}.plist"


def _gui_target() -> str:
    return f"gui/{os.getuid()}/{LABEL}"


def _gui_domain() -> str:
    return f"gui/{os.getuid()}"


def trim_agent_logs() -> list[Path]:
    """Cap the StandardOutPath/StandardErrorPath files launchd appends to.

    launchd never rotates them; the running agent also trims them at start
    (app.main -> logfiles.prepare_process_logs). In place, so launchd's open
    descriptors stay valid.
    """
    from localflow.logfiles import AGENT_LOGS, trim_in_place

    base = _log_dir()
    return [
        base / name for name in AGENT_LOGS if trim_in_place(base / name, root=base)
    ]


def plist_content(program: str | None = None) -> str:
    """XML plist text for the LaunchAgent.

    `program` defaults to the `localflow` console script next to
    `sys.executable` (see `_default_program`). Log paths are expanded to
    absolute paths under `~/.localflow/`.

    KeepAlive only restarts on a nonzero exit (crash), not a clean exit 0: a
    single-instance lock elsewhere means a manually-started localflow holding
    the lock makes the launchd copy exit 0, and KeepAlive=true would
    relaunch-loop it forever.
    """
    if program is None:
        program = _default_program()
    log_dir = _log_dir()
    plist = {
        "Label": LABEL,
        "ProgramArguments": [program],
        "RunAtLoad": True,
        "KeepAlive": {"SuccessfulExit": False},
        "LimitLoadToSessionType": "Aqua",
        "StandardOutPath": str(log_dir / "agent.out.log"),
        "StandardErrorPath": str(log_dir / "agent.err.log"),
    }
    return plistlib.dumps(plist).decode("utf-8")


def install(program: str | None = None) -> Path:
    """Write the plist and load it into launchd. Returns the plist path.

    If the agent is already loaded, it is booted out first so `bootstrap`
    doesn't fail with "already loaded". `bootstrap` failures are not
    diagnosed by matching stderr text — on real macOS, permission-denied,
    TCC/session issues, and "already bootstrapped" all produce a "Bootstrap
    failed" prefix too, so that string tells us nothing. Instead, ANY
    bootstrap failure falls back to `launchctl load -w`; if that also fails,
    both error outputs are raised together so the real cause isn't masked.

    Like lf-rs, raises RuntimeError(NATIVE_AGENT) before writing anything when
    the agent or ~/Applications/LocalFlow.app is native: the native app owns
    the shared label and manages start on login itself.
    """
    from localflow.appbundle import MAIN_APP_NAME, is_native_app

    path = _plist_path()
    if is_native_agent(path) or is_native_app(Path.home() / "Applications" / MAIN_APP_NAME):
        raise RuntimeError(NATIVE_AGENT)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(plist_content(program))
    _log_dir().mkdir(parents=True, exist_ok=True)
    trim_agent_logs()

    # Unload any existing copy first; a clean "not loaded" failure here is
    # expected and ignored.
    subprocess.run(["launchctl", "bootout", _gui_target()], capture_output=True, text=True, check=False)

    result = subprocess.run(
        ["launchctl", "bootstrap", _gui_domain(), str(path)],
        capture_output=True, text=True, check=False,
    )
    if result.returncode != 0:
        bootstrap_err = (result.stderr or "").strip()
        fallback = subprocess.run(
            ["launchctl", "load", "-w", str(path)],
            capture_output=True, text=True, check=False,
        )
        if fallback.returncode != 0:
            load_err = (fallback.stderr or "").strip()
            raise RuntimeError(
                f"launchctl bootstrap failed: {bootstrap_err}; "
                f"launchctl load fallback also failed: {load_err}"
            )
    return path


def uninstall() -> None:
    """Boot the agent out of launchd and remove its plist."""
    subprocess.run(["launchctl", "bootout", _gui_target()], capture_output=True, text=True, check=False)
    path = _plist_path()
    if path.exists():
        path.unlink()


def status() -> str:
    """One-line running/not-loaded summary from `launchctl print`."""
    if not _plist_path().exists():
        return "not installed"
    result = subprocess.run(
        ["launchctl", "print", _gui_target()],
        capture_output=True, text=True, check=False,
    )
    if result.returncode != 0:
        return f"not loaded ({LABEL})"
    out = result.stdout or ""
    if "state = running" in out:
        return f"running ({LABEL})"
    return f"loaded, not running ({LABEL})"
