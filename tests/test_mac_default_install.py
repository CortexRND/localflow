"""The default macOS install (contract C5): install.sh downloads the prebuilt
GPUI app (LocalFlow-<ver>-macos-<arch>.tar.gz), verifies it against the
release's SHA256SUMS, checks the bundle, swaps it in transactionally and keeps
the previous app and login agent in ~/.localflow/app-backup for --rollback.

Runs the real install.sh and the real scripts/macos_launchagent.sh off macOS
against fake macOS tools (uname, sysctl, sw_vers, plutil, codesign, launchctl,
ps, open, xcrun), the real tar and curl, and a file:// release directory.
"""

from __future__ import annotations

import hashlib
import io
import json
import os
import plistlib
import shutil
import subprocess
import sys
import tarfile
import threading
import tomllib
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
BASH = shutil.which("bash") if os.name != "nt" else None
pytestmark = pytest.mark.skipif(BASH is None or shutil.which("curl") is None, reason="requires Bash and curl")

VERSION = tomllib.loads((ROOT / "pyproject.toml").read_text(encoding="utf-8"))["project"]["version"]
APP_ID = "com.cortexrnd.localflow.app"
PREVIEW_ID = "com.cortexrnd.localflow.desktop-preview"
LABEL = "com.cortexrnd.localflow"
HOST_BREW_PROBE = "for brew_dir in /opt/homebrew/bin /usr/local/bin; do"
PERMISSIONS = "macOS may ask again for Microphone, Accessibility and Input Monitoring"

TOOLS = r"""
import json, os, plistlib, sys
from pathlib import Path
name = Path(sys.argv[0]).name
a = sys.argv[1:]
home = Path(os.environ['HOME'])
app = home / 'Applications/LocalFlow.app'
def app_exe():
    try:
        return plistlib.loads((app / 'Contents/Info.plist').read_bytes())['CFBundleExecutable']
    except Exception:
        return None
with open(os.environ['CALLS'], 'a') as log:
    log.write(json.dumps([name, *a, {'app': app_exe()}] if name == 'launchctl' else [name, *a]) + '\n')
if name == 'uname':
    print('Darwin' if a[:1] == ['-s'] else os.environ.get('FAKE_ARCH', 'arm64'))
elif name == 'sysctl':
    print(os.environ.get('FAKE_ARM64', '0'))
elif name == 'sw_vers':
    print(os.environ.get('FAKE_MACOS', '15.1'))
elif name == 'xcode-select':
    sys.exit(0)
elif name == 'xcrun':
    sys.exit(1)  # no full Xcode: no Metal compiler
elif name in ('cargo', 'cmake'):
    sys.exit(0)
elif name == 'plutil':
    p = Path(a[-1])
    if a[0] == '-lint':
        if os.environ.get('FAIL_LINT'):
            print(f'{p}: invalid (test)', file=sys.stderr)
            sys.exit(1)
        plistlib.loads(p.read_bytes())
        print(f'{p}: OK')
    elif a[0] == '-create':
        p.write_bytes(plistlib.dumps({}))
    elif a[0] == '-insert':
        v = plistlib.loads(p.read_bytes())
        v[a[1]] = a[3]
        p.write_bytes(plistlib.dumps(v))
    elif a[0] == '-extract':
        if os.environ.get('FAKE_NO_RAW') and 'raw' in a:
            # macOS 11: no raw output format.
            print("Invalid output format 'raw'", file=sys.stderr)
            sys.exit(1)
        try:
            v = plistlib.loads(p.read_bytes())
            for key in a[1].split('.'):
                v = v[int(key)] if isinstance(v, list) else v[key]
        except Exception:
            sys.exit(1)
        print(('true' if v else 'false') if isinstance(v, bool) else v)
elif name == 'PlistBuddy':
    # PlistBuddy -c 'Print :Key:0' FILE
    assert a[0] == '-c' and a[1].startswith('Print :'), a
    try:
        v = plistlib.loads(Path(a[2]).read_bytes())
        for key in a[1][len('Print :'):].split(':'):
            v = v[int(key)] if isinstance(v, list) else v[key]
    except Exception:
        print('Print: Entry, ":x", Does Not Exist', file=sys.stderr)
        sys.exit(1)
    print(('true' if v else 'false') if isinstance(v, bool) else v)
elif name == 'codesign':
    if '--verify' in a and os.environ.get('FAIL_CODESIGN'):
        print('invalid signature (test)', file=sys.stderr)
        sys.exit(1)
elif name == 'launchctl':
    state = Path(os.environ['PROCESSES'])
    processes = json.loads(state.read_text()) if state.exists() else {}
    agent = home / 'Library/LaunchAgents/com.cortexrnd.localflow.plist'
    if a[0] == 'kickstart':
        # Which other app processes are still running when the new app
        # starts (one still holding the window lock would make it exit).
        alive = []
        for pid, exe in processes.items():
            try:
                os.kill(int(pid), 0)
                alive.append(exe)
            except OSError:
                pass
        with open(os.environ['CALLS'], 'a') as log:
            log.write(json.dumps(['kickstart-alive', *alive]) + '\n')
        processes['4242'] = plistlib.loads(agent.read_bytes())['ProgramArguments'][0]
        state.write_text(json.dumps(processes))
    elif a[0] == 'bootstrap' and os.environ.get('FAIL_BOOTSTRAP'):
        sys.exit(5)
    elif a[0] == 'print':
        if '4242' in processes:
            print('pid = 4242')
elif name == 'ps':
    # Fake 4242 is the job launchd "started"; any other listed pid is a real
    # child process of the test, listed only while it is alive.
    state = Path(os.environ['PROCESSES'])
    for pid, exe in (json.loads(state.read_text()) if state.exists() else {}).items():
        if pid != '4242':
            try:
                os.kill(int(pid), 0)
            except OSError:
                continue
        print(pid, exe)
elif name == 'curl':
    os.execv(os.environ['REAL_CURL'], ['curl', *a])
"""
FAKE_TOOLS = ("uname", "sysctl", "sw_vers", "xcode-select", "xcrun", "plutil", "codesign", "launchctl", "ps", "open",
              "cargo", "cmake", "curl", "PlistBuddy")


# --- bundles and archives -----------------------------------------------------

def _info(**override) -> bytes:
    info = {
        "CFBundleIdentifier": APP_ID, "CFBundleName": "LocalFlow", "CFBundleDisplayName": "LocalFlow",
        "CFBundleExecutable": "lf-desktop", "CFBundleIconFile": "LocalFlow.icns", "CFBundlePackageType": "APPL",
        "CFBundleVersion": VERSION, "CFBundleShortVersionString": VERSION, "LSMinimumSystemVersion": "13.0",
        "LSUIElement": False, "NSHighResolutionCapable": True, "LocalFlowRuntime": "rust",
    }
    for key, value in override.items():
        if value is None:
            info.pop(key, None)
        else:
            info[key] = value
    return plistlib.dumps(info)


def _lf_desktop(version: str = VERSION, fail: bool = False) -> bytes:
    if fail:
        return b"#!/bin/sh\necho 'dyld: Library not loaded (test)' >&2\nexit 134\n"
    return f'#!/bin/sh\nif [ "$1" = --version ]; then echo "lf-desktop {version}"; fi\nexit 0\n'.encode()


def _app_files(arch: str = "arm64", **changes) -> dict[str, bytes | None]:
    files: dict[str, bytes | None] = {
        "LocalFlow.app/Contents/Info.plist": _info(**changes.pop("info", {})),
        "LocalFlow.app/Contents/MacOS/lf-desktop": _lf_desktop(**changes.pop("exe", {})),
        "LocalFlow.app/Contents/Frameworks/libsherpa-onnx-c-api.dylib": b"sherpa",
        "LocalFlow.app/Contents/Frameworks/libonnxruntime.dylib": b"ort",
        "LocalFlow.app/Contents/Resources/LocalFlow.icns": b"icns",
        "LocalFlow.app/Contents/Resources/macos_launchagent.sh": (ROOT / "scripts/macos_launchagent.sh").read_bytes(),
        "LocalFlow.app/Contents/Resources/arch.txt": arch.encode(),
        "LocalFlow.app/Contents/_CodeSignature/CodeResources": b"seal",
    }
    assert not changes, changes
    return files


EXECUTABLE = ("lf-desktop", "lf-hub", "macos_launchagent.sh")


def _write_tar(path: Path, files: dict[str, bytes | None], specials: tuple[tarfile.TarInfo, ...] = ()) -> Path:
    with tarfile.open(path, "w:gz") as archive:
        dirs = sorted({"/".join(n.split("/")[:i]) for n in files for i in range(1, n.count("/") + 1)})
        for directory in dirs:
            info = tarfile.TarInfo(directory)
            info.type, info.mode = tarfile.DIRTYPE, 0o755
            archive.addfile(info)
        for name, data in files.items():
            if data is None:
                continue
            info = tarfile.TarInfo(name)
            info.size = len(data)
            info.mode = 0o755 if name.endswith(EXECUTABLE) else 0o644
            archive.addfile(info, io.BytesIO(data))
        for info in specials:
            archive.addfile(info)
    return path


def _asset(arch: str, version: str = VERSION) -> str:
    return f"LocalFlow-{version}-macos-{arch}.tar.gz"


def _sha(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def _bundle(path: Path, executable: str, bundle_id: str = APP_ID, helper: bool = False, runtime: str | None = "rust") -> Path:
    """A bundle as an earlier install left it (lf-hub, lf-desktop, Python launcher, Preview)."""
    (path / "Contents/MacOS").mkdir(parents=True)
    info = {"CFBundleIdentifier": bundle_id, "CFBundleExecutable": executable}
    if runtime:
        info["LocalFlowRuntime"] = runtime
    (path / "Contents/Info.plist").write_bytes(plistlib.dumps(info))
    exe = path / "Contents/MacOS" / executable
    exe.write_text("#!/bin/sh\nexit 0\n")
    exe.chmod(0o755)
    if helper:
        (path / "Contents/Resources").mkdir(parents=True)
        shutil.copy(ROOT / "scripts/macos_launchagent.sh", path / "Contents/Resources/macos_launchagent.sh")
    return path


def _tree(path: Path) -> dict[str, tuple[int, bytes]] | None:
    if not path.exists():
        return None
    if path.is_file():
        return {"": (path.stat().st_mode, path.read_bytes())}
    return {
        str(p.relative_to(path)): (p.stat().st_mode, p.read_bytes() if p.is_file() else b"<dir>")
        for p in sorted(path.rglob("*"))
    }


# --- the sandbox --------------------------------------------------------------

class Mac:
    def __init__(self, tmp_path: Path):
        self.root = tmp_path
        self.home = tmp_path / "home & <test>"
        self.home.mkdir()
        self.tools = tmp_path / "tools"
        self.tools.mkdir()
        # One copy per tool, so each sees its own name in argv[0].
        for name in FAKE_TOOLS:
            (self.tools / name).write_text(f"#!{sys.executable}\n{TOOLS}", encoding="utf-8")
            (self.tools / name).chmod(0o755)
        self.calls_log = tmp_path / "calls"
        self.release = tmp_path / "release"
        self.release.mkdir()
        self.installer = tmp_path / "installer" / "install.sh"
        self.installer.parent.mkdir()
        source = (ROOT / "install.sh").read_text(encoding="utf-8")
        assert source.count(HOST_BREW_PROBE) == 1
        self.installer.write_text(source.replace(HOST_BREW_PROBE, "for brew_dir in; do"), encoding="utf-8")
        self.app = self.home / "Applications/LocalFlow.app"
        self.preview = self.home / "Applications/LocalFlow Preview.app"
        self.agent = self.home / f"Library/LaunchAgents/{LABEL}.plist"
        self.backup = self.home / ".localflow/app-backup"
        self.legacy_template = tmp_path / "legacy-template/LocalFlow.app"
        _bundle(self.legacy_template, "lf-hub", helper=True)
        self.publish_source()
        for arch in ("arm64", "x86_64"):
            self.publish_app(arch)
        self.write_sums()

    # The release directory: source tarball, both app archives, SHA256SUMS.
    def publish_source(self) -> None:
        src = self.root / "src" / f"localflow-{VERSION}"
        (src / "scripts").mkdir(parents=True)
        (src / "pyproject.toml").write_text("[project]\nname = 'localflow'\n")
        # The legacy build, reached only with LOCALFLOW_UI=legacy: records the
        # call and writes an lf-hub bundle where install.sh asks.
        build = src / "scripts/build_rust_app.sh"
        build.write_text(
            '#!/bin/bash\nset -euo pipefail\necho \'["build_rust_app.sh", "\'"$1"\'"]\' >> "$CALLS"\n'
            'mkdir -p "$(dirname "$1")"\ncp -R "$LEGACY_TEMPLATE" "$1"\n'
        )
        build.chmod(0o755)
        with tarfile.open(self.release / f"localflow-{VERSION}.tar.gz", "w:gz") as archive:
            archive.add(src, arcname=src.name)

    def publish_app(self, arch: str, files: dict[str, bytes | None] | None = None,
                    specials: tuple[tarfile.TarInfo, ...] = ()) -> Path:
        return _write_tar(self.release / _asset(arch), files or _app_files(arch), specials)

    def write_sums(self, skip: str | None = None, override: dict[str, str] | None = None) -> None:
        lines = []
        for path in sorted(self.release.iterdir()):
            if path.name in ("SHA256SUMS", skip):
                continue
            lines.append(f"{(override or {}).get(path.name, _sha(path))}  {path.name}\n")
        (self.release / "SHA256SUMS").write_text("".join(lines))

    def seed_hub(self) -> bytes:
        """An existing v0.2.5 install: lf-hub (no helper) and its login agent."""
        _bundle(self.app, "lf-hub")
        self.agent.parent.mkdir(parents=True, exist_ok=True)
        data = plistlib.dumps({"Label": LABEL, "ProgramArguments": [str(self.app / "Contents/MacOS/lf-hub")],
                               "RunAtLoad": True})
        self.agent.write_bytes(data)
        return data

    def run(self, *args: str, launchctl: bool = False, script: Path | None = None, **env: str):
        environment = {
            "HOME": str(self.home),
            "PATH": os.pathsep.join([str(self.tools), "/usr/bin", "/bin"]),
            "CALLS": str(self.calls_log),
            "PROCESSES": str(self.root / "processes.json"),
            "LEGACY_TEMPLATE": str(self.legacy_template),
            "LOCALFLOW_RELEASE_BASE_URL": self.release.as_uri(),
            "REAL_CURL": shutil.which("curl") or "curl",
            "LANG": "C",
            # Ollama provisioning is on by default; these tests cover the app.
            "LOCALFLOW_NO_OLLAMA": "1",
            **env,
        }
        if not launchctl:
            environment["LOCALFLOW_SKIP_LAUNCHCTL"] = "1"
        return subprocess.run([BASH, str(script or self.installer), *args], env=environment,
                              capture_output=True, text=True, check=False, cwd=self.root)

    def calls(self) -> list[list]:
        if not self.calls_log.exists():
            return []
        return [json.loads(line) for line in self.calls_log.read_text().splitlines()]

    def downloads(self) -> list[str]:
        return [c for c in self.calls() if c[0] == "curl"]

    def exe(self, app: Path | None = None) -> str:
        return plistlib.loads(((app or self.app) / "Contents/Info.plist").read_bytes())["CFBundleExecutable"]

    def agent_args(self, path: Path | None = None) -> list[str]:
        return plistlib.loads((path or self.agent).read_bytes())["ProgramArguments"]

    def state(self) -> tuple:
        return (_tree(self.app), _tree(self.agent), _tree(self.backup), _tree(self.preview))

    def leftovers(self) -> list[str]:
        apps = self.home / "Applications"
        found = [p.name for p in apps.iterdir() if p.name.startswith(".localflow")] if apps.exists() else []
        dot = self.home / ".localflow"
        found += [p.name for p in dot.iterdir() if p.name.startswith(".app-backup")] if dot.exists() else []
        return found


@pytest.fixture
def mac(tmp_path: Path) -> Mac:
    return Mac(tmp_path)


def _assert_default_app(mac: Mac, arch: str = "arm64") -> None:
    assert mac.exe() == "lf-desktop"
    assert (mac.app / "Contents/Resources/arch.txt").read_text() == arch
    assert (mac.app / "Contents/Resources/macos_launchagent.sh").read_bytes() == (ROOT / "scripts/macos_launchagent.sh").read_bytes()
    assert mac.agent_args() == [str(mac.app / "Contents/MacOS/lf-desktop"), "--background"]
    assert not mac.leftovers()


# --- good installs ------------------------------------------------------------

def test_fresh_default_install_downloads_verifies_and_installs_the_app(mac):
    result = mac.run("--no-launch")
    assert result.returncode == 0, result.stderr
    _assert_default_app(mac)
    assert f"Verified SHA-256 of {_asset('arm64')}." in result.stdout + result.stderr
    assert PERMISSIONS in result.stdout
    # Nothing replaced, so no backup; the release source is installed too.
    assert not mac.backup.exists()
    assert (mac.home / ".localflow/app/pyproject.toml").is_file()
    urls = [next(a for a in c if a.startswith("file:")) for c in mac.downloads()]
    assert [u.rsplit("/", 1)[1] for u in urls] == [f"localflow-{VERSION}.tar.gz", "SHA256SUMS", "SHA256SUMS", _asset("arm64")]
    # No developer tool on the default path; the bundle was checked first.
    names = [c[0] for c in mac.calls()]
    assert not {"xcode-select", "cargo", "cmake", "xcrun"} & set(names)
    assert any(c[:4] == ["codesign", "--verify", "--deep", "--strict"] for c in mac.calls())
    assert ["open"] not in [c[:1] for c in mac.calls()]


def test_default_install_opens_the_app_unless_no_launch(mac):
    result = mac.run()
    assert result.returncode == 0, result.stderr
    assert ["open", str(mac.app)] in mac.calls()


@pytest.mark.parametrize("uname_arch,arm64,expected", [
    ("arm64", "0", "arm64"), ("x86_64", "0", "x86_64"), ("x86_64", "1", "arm64"),
])
def test_architecture_selection_including_rosetta(mac, uname_arch, arm64, expected):
    result = mac.run("--no-launch", FAKE_ARCH=uname_arch, FAKE_ARM64=arm64)
    assert result.returncode == 0, result.stderr
    _assert_default_app(mac, expected)


def test_unsupported_architecture_fails_with_alternatives(mac):
    before = mac.state()
    result = mac.run("--no-launch", FAKE_ARCH="ppc")
    assert result.returncode == 1
    assert "arm64 and x86_64 Macs only" in result.stderr
    assert "LOCALFLOW_UI=legacy" in result.stderr and "LOCALFLOW_RUNTIME=python" in result.stderr
    assert mac.state() == before and not mac.leftovers()


def test_upgrade_from_lf_hub_keeps_previous_app_and_agent_in_backup(mac):
    old_agent = mac.seed_hub()
    old_app = _tree(mac.app)
    result = mac.run("--no-launch")
    assert result.returncode == 0, result.stderr
    _assert_default_app(mac)
    assert _tree(mac.backup / "LocalFlow.app") == old_app
    assert (mac.backup / f"{LABEL}.plist").read_bytes() == old_agent
    assert "--rollback" in result.stdout and PERMISSIONS in result.stdout
    # Reinstalling over itself: the backup now holds the previous lf-desktop.
    result = mac.run("--no-launch")
    assert result.returncode == 0, result.stderr
    _assert_default_app(mac)
    assert mac.exe(mac.backup / "LocalFlow.app") == "lf-desktop"
    assert mac.agent_args(mac.backup / f"{LABEL}.plist")[1:] == ["--background"]


def test_stops_the_old_app_before_the_swap_and_restarts_the_new_one(mac):
    mac.seed_hub()
    hub = str(mac.app / "Contents/MacOS/lf-hub")
    # A real child process stands in for the running lf-hub (so the helper's
    # TERM reaches only it); a thread reaps it as soon as it exits.
    old = subprocess.Popen(["sleep", "120"])
    reaper = threading.Thread(target=old.wait, daemon=True)
    reaper.start()
    (mac.root / "processes.json").write_text(json.dumps({str(old.pid): hub}))
    try:
        result = mac.run("--no-launch", launchctl=True)
    finally:
        if old.poll() is None:
            old.kill()
    assert result.returncode == 0, result.stderr
    assert old.wait(timeout=5) is not None
    _assert_default_app(mac)
    launchctl = [c for c in mac.calls() if c[0] == "launchctl"]
    # stop-app boots out the old job while lf-hub is still the live app; the
    # new agent is loaded and kickstarted only after the swap.
    first_bootout = next(c for c in launchctl if c[1] == "bootout")
    assert first_bootout[-1] == {"app": "lf-hub"}
    bootstrap = next(c for c in launchctl if c[1] == "bootstrap")
    assert bootstrap[-1] == {"app": "lf-desktop"}
    assert launchctl.index(first_bootout) < launchctl.index(bootstrap)
    assert any(c[1] == "kickstart" for c in launchctl)
    assert "Restarted Rust LocalFlow (PID 4242)" in result.stdout
    processes = json.loads((mac.root / "processes.json").read_text())
    assert processes["4242"] == str(mac.app / "Contents/MacOS/lf-desktop")
    # The old app was terminated (TERM), not left holding the locks.
    assert old.returncode == -15


def test_owned_preview_moves_to_the_backup_and_a_foreign_one_stays(mac):
    _bundle(mac.preview, "lf-desktop", PREVIEW_ID, runtime=None)
    preview = _tree(mac.preview)
    result = mac.run("--no-launch")
    assert result.returncode == 0, result.stderr
    assert not mac.preview.exists()
    assert _tree(mac.backup / "LocalFlow Preview.app") == preview
    assert "Moved LocalFlow Preview.app" in result.stdout
    # Not ours: left where it is.
    _bundle(mac.preview, "other", "org.example.other", runtime=None)
    foreign = _tree(mac.preview)
    result = mac.run("--no-launch")
    assert result.returncode == 0, result.stderr
    assert _tree(mac.preview) == foreign


def _running(mac: Mac, exe: Path) -> subprocess.Popen:
    """A real child process standing in for `exe` (fake ps lists it while it
    lives); a thread reaps it as soon as it exits."""
    process = subprocess.Popen(["sleep", "120"])
    threading.Thread(target=process.wait, daemon=True).start()
    state = mac.root / "processes.json"
    processes = json.loads(state.read_text()) if state.exists() else {}
    processes[str(process.pid)] = str(exe)
    state.write_text(json.dumps(processes))
    return process


def test_a_running_preview_is_stopped_before_the_new_app_starts(mac):
    # LocalFlow Preview.app runs lf-desktop too and holds the same window
    # lock: still running at the new app's login start, it would make that
    # start exit (and the install roll back).
    mac.seed_hub()
    _bundle(mac.preview, "lf-desktop", PREVIEW_ID, runtime=None)
    preview = _running(mac, mac.preview / "Contents/MacOS/lf-desktop")
    try:
        result = mac.run("--no-launch", launchctl=True)
    finally:
        if preview.poll() is None:
            preview.kill()
    assert result.returncode == 0, result.stderr
    assert preview.wait(timeout=5) == -15
    assert [c for c in mac.calls() if c[0] == "kickstart-alive"] == [["kickstart-alive"]]
    assert (mac.backup / "LocalFlow Preview.app/Contents/Info.plist").is_file()
    _assert_default_app(mac)


def test_a_failed_swap_leaves_the_preview_in_place(mac):
    mac.seed_hub()
    _bundle(mac.preview, "lf-desktop", PREVIEW_ID, runtime=None)
    before = mac.state()
    result = mac.run("--no-launch", FAIL_LINT="1")
    assert result.returncode == 1
    assert mac.state() == before and not mac.leftovers()


def test_an_old_staged_helper_without_stop_app_uses_the_newest_one(mac):
    # LOCALFLOW_REF=<pre-v0.2.6> with LOCALFLOW_UI=legacy builds an lf-hub
    # bundle whose helper predates stop-app; the live app's helper stops the
    # old app instead, and the old helper still restarts its own agent.
    assert mac.run("--no-launch").returncode == 0
    old_helper = mac.legacy_template / "Contents/Resources/macos_launchagent.sh"
    old_helper.write_text(
        '#!/bin/bash\nset -euo pipefail\ncase "${1:-}" in\n'
        '    restart-rust) echo "old helper restart-rust $2" ;;\n'
        '    *) echo "Usage: $0 install-rust EXE | restart-rust EXE | restore-python EXE | uninstall" >&2; exit 2 ;;\n'
        'esac\n'
    )
    result = mac.run("--no-launch", LOCALFLOW_UI="legacy")
    assert result.returncode == 0, result.stderr
    assert mac.exe() == "lf-hub"
    assert f"old helper restart-rust {mac.app}/Contents/MacOS/lf-hub" in result.stdout
    assert mac.exe(mac.backup / "LocalFlow.app") == "lf-desktop"
    assert not mac.leftovers()
    # No helper with stop-app anywhere (a v0.2.5 lf-hub without one): the old
    # helper's restart-rust stops the old app after the swap, as before.
    shutil.rmtree(mac.app)
    shutil.rmtree(mac.backup)
    mac.seed_hub()
    result = mac.run("--no-launch", LOCALFLOW_UI="legacy")
    assert result.returncode == 0, result.stderr
    assert mac.exe() == "lf-hub" and "old helper restart-rust" in result.stdout
    assert not mac.leftovers()


def test_a_failure_after_stopping_the_app_reloads_its_agent(mac):
    # The old app was stopped (its job booted out); the agent backup then
    # fails. Nothing changed, so the stopped app's agent is loaded again.
    old_agent = mac.seed_hub()
    mode = mac.agent.stat().st_mode
    mac.agent.chmod(0)
    try:
        if os.access(mac.agent, os.R_OK):
            pytest.skip("running as root: an unreadable file stays readable")
        result = mac.run("--no-launch", launchctl=True)
    finally:
        mac.agent.chmod(mode)
    assert result.returncode == 1
    assert "Could not back up" in result.stderr and "its login agent was reloaded" in result.stderr
    assert mac.exe() == "lf-hub" and mac.agent.read_bytes() == old_agent
    assert not mac.leftovers() and not mac.backup.exists()
    launchctl = [c[1] for c in mac.calls() if c[0] == "launchctl"]
    assert launchctl[-2:] == ["enable", "bootstrap"], launchctl


# --- rejections leave everything as it was --------------------------------------

def _special(name: str, kind: bytes, target: str = "") -> tarfile.TarInfo:
    info = tarfile.TarInfo(name)
    info.type, info.linkname = kind, target
    return info


REJECTIONS = {
    "bad-digest": ({}, "SHA-256 mismatch"),
    "no-entry": ({}, "SHA256SUMS has no valid entry"),
    "preview-id": ({"info": {"CFBundleIdentifier": PREVIEW_ID}}, "is not the LocalFlow app"),
    "no-runtime-key": ({"info": {"LocalFlowRuntime": None}}, "does not carry LocalFlowRuntime=rust"),
    "python-runtime": ({"info": {"LocalFlowRuntime": "python"}}, "does not carry LocalFlowRuntime=rust"),
    "lf-hub-executable": ({"info": {"CFBundleExecutable": "lf-hub"}}, "does not run lf-desktop"),
    "bundle-version": ({"info": {"CFBundleShortVersionString": "0.0.1"}}, "bundle version does not match"),
    "exe-version": ({"exe": {"version": "0.0.1"}}, "lf-desktop reports 'lf-desktop 0.0.1'"),
    "does-not-start": ({"exe": {"fail": True}}, "does not start on this Mac"),
    "macos-too-old": ({"info": {"LSMinimumSystemVersion": "99.0"}}, "LocalFlow's default app needs macOS 99.0 or later; this Mac runs 15.1. Use LOCALFLOW_UI=legacy or LOCALFLOW_RUNTIME=python."),
    "no-helper": ({}, "has no executable login-agent helper"),
    "no-plist": ({}, "has no Info.plist"),
    "extra-root": ({}, "has an unexpected member: Other.app"),
    "parent-path": ({}, "unsafe member path"),
    "symlink": ({}, "not a regular file or directory"),
    "hardlink": ({}, "not a regular file or directory"),
    "bad-signature": ({}, "code signature does not verify"),
}


@pytest.mark.parametrize("fault", sorted(REJECTIONS))
@pytest.mark.parametrize("existing", ["fresh", "lf-hub"])
def test_every_rejection_leaves_the_previous_install_untouched(mac, fault, existing):
    changes, message = REJECTIONS[fault]
    files = _app_files(**changes)
    specials: tuple[tarfile.TarInfo, ...] = ()
    env = {}
    if fault == "no-helper":
        files["LocalFlow.app/Contents/Resources/macos_launchagent.sh"] = None
    elif fault == "no-plist":
        files["LocalFlow.app/Contents/Info.plist"] = None
    elif fault == "extra-root":
        files["Other.app/Contents/x"] = b"x"
    elif fault == "parent-path":
        files["LocalFlow.app/../escape"] = b"x"
    elif fault == "symlink":
        specials = (_special("LocalFlow.app/Contents/link", tarfile.SYMTYPE, "/etc/passwd"),)
    elif fault == "hardlink":
        specials = (_special("LocalFlow.app/Contents/hard", tarfile.LNKTYPE, "LocalFlow.app/Contents/Info.plist"),)
    elif fault == "bad-signature":
        env["FAIL_CODESIGN"] = "1"
    archive = mac.publish_app("arm64", files, specials)
    if fault == "bad-digest":
        mac.write_sums(override={archive.name: "0" * 64})
    elif fault == "no-entry":
        mac.write_sums(skip=archive.name)
    else:
        mac.write_sums()
    if existing == "lf-hub":
        mac.seed_hub()
    _bundle(mac.backup / "LocalFlow.app", "lf-hub")  # an earlier backup survives too
    before = mac.state()
    result = mac.run("--no-launch", **env)
    assert result.returncode == 1, result.stdout
    assert message in result.stderr
    assert mac.state() == before
    assert not mac.leftovers()


def test_offline_or_missing_asset_names_the_url_and_changes_nothing(mac):
    mac.seed_hub()
    (mac.release / _asset("arm64")).unlink()
    mac.write_sums()
    before = mac.state()
    result = mac.run("--no-launch")
    assert result.returncode == 1
    assert f"Could not download {mac.release.as_uri()}/{_asset('arm64')}" in result.stderr
    assert mac.state() == before and not mac.leftovers()


def test_failure_after_the_swap_restores_the_previous_app_and_agent(mac):
    old_agent = mac.seed_hub()
    before = mac.state()
    # The new bundle's helper cannot write the login agent (plutil -lint fails).
    result = mac.run("--no-launch", FAIL_LINT="1")
    assert result.returncode == 1
    assert "the previous app and login agent were restored" in result.stderr
    assert mac.state() == before
    assert mac.agent.read_bytes() == old_agent
    assert not mac.leftovers()


@pytest.mark.parametrize("kind", ["symlink", "file", "foreign-id"])
def test_foreign_destination_is_refused_before_download(mac, kind):
    mac.app.parent.mkdir(parents=True)
    if kind == "symlink":
        target = mac.root / "elsewhere.app"
        target.mkdir()
        mac.app.symlink_to(target)
    elif kind == "file":
        mac.app.write_text("not a bundle")
    else:
        _bundle(mac.app, "lf-desktop", "org.example.other")
    before = mac.state()
    result = mac.run("--no-launch")
    assert result.returncode == 1
    assert f"Refusing to replace {mac.app}" in result.stderr
    assert mac.state() == before and not mac.leftovers()
    assert not mac.downloads()
    assert not (mac.home / ".localflow").exists()


# --- rollback -----------------------------------------------------------------

def test_rollback_swaps_both_ways_and_restores_login(mac):
    old_agent = mac.seed_hub()
    assert mac.run("--no-launch").returncode == 0
    result = mac.run("--rollback")
    assert result.returncode == 0, result.stderr
    assert mac.exe() == "lf-hub"
    assert mac.agent_args() == [str(mac.app / "Contents/MacOS/lf-hub")]
    assert mac.exe(mac.backup / "LocalFlow.app") == "lf-desktop"
    assert mac.agent_args(mac.backup / f"{LABEL}.plist") == [str(mac.app / "Contents/MacOS/lf-desktop"), "--background"]
    # Rolling back again undoes the rollback.
    result = mac.run("--rollback")
    assert result.returncode == 0, result.stderr
    _assert_default_app(mac)
    assert mac.exe(mac.backup / "LocalFlow.app") == "lf-hub"
    assert plistlib.loads((mac.backup / f"{LABEL}.plist").read_bytes())["ProgramArguments"] == plistlib.loads(old_agent)["ProgramArguments"]
    assert not mac.downloads()[4:], "rollback must not download anything"
    assert not mac.leftovers()


def test_rollback_to_a_native_app_saved_without_an_agent_keeps_login_off(mac):
    # The backed-up lf-hub had start at login turned off (no agent file): the
    # rollback starts it, then removes and disables its login agent again.
    mac.seed_hub()
    mac.agent.unlink()
    assert mac.run("--no-launch").returncode == 0
    assert not (mac.backup / f"{LABEL}.plist").exists()
    mac.calls_log.unlink()
    result = mac.run("--rollback", launchctl=True)
    assert result.returncode == 0, result.stderr
    assert mac.exe() == "lf-hub"
    assert not mac.agent.exists()
    launchctl = [c[1:-1] for c in mac.calls() if c[0] == "launchctl"]
    names = [c[0] for c in launchctl]
    assert names[-1] == "disable" and "kickstart" in names, launchctl
    assert "Restarted Rust LocalFlow (PID 4242)" in result.stdout
    assert launchctl[-1][1] == f"gui/{os.getuid()}/{LABEL}"
    # The live lf-desktop's agent went to the backup; rolling back again
    # restores it.
    assert mac.agent_args(mac.backup / f"{LABEL}.plist")[1:] == ["--background"]
    assert mac.run("--rollback").returncode == 0
    _assert_default_app(mac)


def test_rollback_to_a_python_app_restores_its_saved_agent(mac):
    _bundle(mac.app, "launcher", runtime=None)
    mac.agent.parent.mkdir(parents=True)
    python_agent = plistlib.dumps({"Label": LABEL, "ProgramArguments": [str(mac.home / ".localflow/app/.venv/bin/localflow")]})
    mac.agent.write_bytes(python_agent)
    assert mac.run("--no-launch").returncode == 0
    _assert_default_app(mac)
    result = mac.run("--rollback")
    assert result.returncode == 0, result.stderr
    assert mac.exe() == "launcher"
    assert mac.agent.read_bytes() == python_agent


@pytest.mark.parametrize("fail_bootstrap", [False, True])
def test_rollback_to_a_python_app_reenables_and_loads_its_agent(mac, fail_bootstrap):
    # Turning start at login off leaves a `launchctl disable` override, and
    # launchd then refuses to bootstrap the agent: the restored agent is
    # enabled first, with `launchctl load -w` as the fallback.
    _bundle(mac.app, "launcher", runtime=None)
    mac.agent.parent.mkdir(parents=True)
    python_agent = plistlib.dumps({"Label": LABEL, "ProgramArguments": [str(mac.home / ".localflow/app/.venv/bin/localflow")]})
    mac.agent.write_bytes(python_agent)
    assert mac.run("--no-launch").returncode == 0
    mac.calls_log.unlink()
    env = {"FAIL_BOOTSTRAP": "1"} if fail_bootstrap else {}
    result = mac.run("--rollback", launchctl=True, **env)
    assert result.returncode == 0, result.stderr
    assert mac.exe() == "launcher" and mac.agent.read_bytes() == python_agent
    calls = [c[1:-1] for c in mac.calls() if c[0] == "launchctl"]
    tail = calls[-3:] if fail_bootstrap else calls[-2:]
    assert [c[0] for c in tail] == (["enable", "bootstrap", "load"] if fail_bootstrap else ["enable", "bootstrap"])
    assert tail[0][1] == f"gui/{os.getuid()}/{LABEL}"
    if fail_bootstrap:
        assert tail[-1] == ["load", "-w", str(mac.agent)]


def test_rollback_keeps_the_backup_preview_when_it_cannot_start(mac):
    # A failure before the live app is moved aside (here: its agent cannot
    # be backed up) leaves the backup, Preview included, untouched.
    mac.seed_hub()
    _bundle(mac.preview, "lf-desktop", PREVIEW_ID, runtime=None)
    assert mac.run("--no-launch").returncode == 0
    before = mac.state()
    mode = mac.agent.stat().st_mode
    mac.agent.chmod(0)
    try:
        if os.access(mac.agent, os.R_OK):
            pytest.skip("running as root: an unreadable file stays readable")
        result = mac.run("--rollback")
    finally:
        mac.agent.chmod(mode)
    assert result.returncode == 1
    assert "Could not back up" in result.stderr
    assert mac.state() == before and not mac.leftovers()


def test_a_rollback_that_cannot_return_the_backup_deletes_neither_app(mac):
    # The restored lf-hub's agent fails to start, and the lf-hub bundle can't
    # be moved back into the backup: both apps are kept and the way back is
    # printed, instead of the restore deleting the bundle at $APP.
    mac.seed_hub()
    assert mac.run("--no-launch").returncode == 0
    saved = mac.backup / "LocalFlow.app"
    fake_mv = mac.tools / "mv"
    fake_mv.write_text('#!/bin/bash\nif [[ "${*: -1}" == "$FAIL_MV_TO" ]]; then exit 1; fi\nexec /bin/mv "$@"\n')
    fake_mv.chmod(0o755)
    result = mac.run("--rollback", FAIL_LINT="1", FAIL_MV_TO=str(saved))
    assert result.returncode == 1
    assert "Could not roll back" in result.stderr
    assert mac.exe() == "lf-hub"
    kept = [p for p in (mac.home / "Applications").glob(".localflow-app-install.*/previous.app")]
    assert len(kept) == 1 and mac.exe(kept[0]) == "lf-desktop"
    assert f"The app from before the rollback is at: {kept[0]}" in result.stderr


def test_rollback_without_a_backup_fails_and_changes_nothing(mac):
    assert mac.run("--no-launch").returncode == 0
    before = mac.state()
    result = mac.run("--rollback")
    assert result.returncode == 1
    assert "No previous LocalFlow app to roll back to" in result.stderr
    assert mac.state() == before and not mac.leftovers()


def test_rollback_keeps_the_preview_in_the_backup(mac):
    mac.seed_hub()
    _bundle(mac.preview, "lf-desktop", PREVIEW_ID, runtime=None)
    assert mac.run("--no-launch").returncode == 0
    assert mac.run("--rollback").returncode == 0
    assert mac.exe() == "lf-hub"
    assert (mac.backup / "LocalFlow Preview.app/Contents/Info.plist").is_file()
    assert not mac.preview.exists()


def test_uninstall_after_install_removes_app_agent_and_backup(mac):
    mac.seed_hub()
    assert mac.run("--no-launch").returncode == 0
    settings = mac.home / ".localflow/config.toml"
    settings.write_text("kept")
    result = mac.run("--uninstall")
    assert result.returncode == 0, result.stderr
    assert not mac.app.exists() and not mac.agent.exists() and not mac.backup.exists()
    assert settings.read_text() == "kept"


# --- other sources ------------------------------------------------------------

def _local_archive(mac: Mac, sidecar: str | None = "good", arch: str = "arm64") -> Path:
    folder = mac.root / "local build"
    folder.mkdir()
    archive = _write_tar(folder / _asset(arch), _app_files("local"))
    if sidecar == "good":
        Path(f"{archive}.sha256").write_text(f"{_sha(archive)}  {archive.name}\n")
    elif sidecar == "wrong":
        Path(f"{archive}.sha256").write_text(f"{'0' * 64}  {archive.name}\n")
    return archive


def test_local_archive_installs_with_its_sidecar_and_never_downloads_the_app(mac):
    archive = _local_archive(mac)
    result = mac.run("--no-launch", LOCALFLOW_APP_ARCHIVE=str(archive))
    assert result.returncode == 0, result.stderr
    _assert_default_app(mac, "local")
    assert "not release-verified" in result.stderr
    assert not [c for c in mac.downloads() if "macos" in " ".join(c)]


@pytest.mark.parametrize("uname_arch,arm64,archive_arch", [
    ("arm64", "0", "x86_64"), ("x86_64", "1", "x86_64"), ("x86_64", "0", "arm64"),
])
def test_local_archive_for_the_other_architecture_is_refused(mac, uname_arch, arm64, archive_arch):
    # An x86_64 app on Apple silicon would pass its --version check under
    # Rosetta; the archive's architecture must be this Mac's.
    mac.seed_hub()
    archive = _local_archive(mac, arch=archive_arch)
    before = mac.state()
    result = mac.run("--no-launch", LOCALFLOW_APP_ARCHIVE=str(archive), FAKE_ARCH=uname_arch, FAKE_ARM64=arm64)
    assert result.returncode == 1
    assert f"LOCALFLOW_APP_ARCHIVE is built for {archive_arch}, but this Mac needs the" in result.stderr
    assert mac.state() == before and not mac.leftovers()


@pytest.mark.parametrize("sidecar", [None, "wrong"])
def test_local_archive_without_a_valid_sidecar_is_refused(mac, sidecar):
    mac.seed_hub()
    archive = _local_archive(mac, sidecar)
    before = mac.state()
    result = mac.run("--no-launch", LOCALFLOW_APP_ARCHIVE=str(archive))
    assert result.returncode == 1
    assert ("checksum file" in result.stderr) if sidecar is None else ("SHA-256 mismatch" in result.stderr)
    assert mac.state() == before and not mac.leftovers()


def test_checkout_install_without_xcode_fails_with_guidance(mac):
    # install.sh run from this git checkout builds the app from that source;
    # it never downloads the release's app, and without full Xcode it stops.
    mac.seed_hub()
    before = mac.state()
    result = mac.run("--no-launch", script=ROOT / "install.sh")
    assert result.returncode == 1, result.stdout
    assert "needs full Xcode" in result.stderr
    assert "LOCALFLOW_UI=legacy" in result.stderr and "LOCALFLOW_APP_ARCHIVE" in result.stderr
    assert mac.state() == before and not mac.leftovers()
    assert not mac.downloads()


def test_legacy_ui_builds_lf_hub_and_never_downloads_the_app(mac):
    for arch in ("arm64", "x86_64"):
        (mac.release / _asset(arch)).unlink()
    mac.write_sums()
    old_agent = mac.seed_hub()
    result = mac.run("--no-launch", LOCALFLOW_UI="legacy")
    assert result.returncode == 0, result.stderr
    builds = [c for c in mac.calls() if c[0] == "build_rust_app.sh"]
    # Built into a staging directory beside the app, never over the live bundle.
    assert len(builds) == 1 and Path(builds[0][1]).parent.parent == mac.app.parent
    assert Path(builds[0][1]).parent.name.startswith(".localflow-app-install.")
    assert mac.exe() == "lf-hub"
    assert mac.agent_args() == [str(mac.app / "Contents/MacOS/lf-hub")]
    assert (mac.backup / f"{LABEL}.plist").read_bytes() == old_agent
    assert not [c for c in mac.downloads() if "macos" in " ".join(c)]
    assert not mac.leftovers()


@pytest.mark.parametrize("value", ["typo", "", "GPUI"])
def test_ui_is_only_validated_for_the_macos_rust_runtime(value):
    # Contract C5: LOCALFLOW_UI is ignored by the Python runtime and on Linux.
    script = (ROOT / "install.sh").read_text(encoding="utf-8").split('\nPYTHON=""', 1)[0]
    for system, runtime, status in (("Darwin", "python", 0), ("Linux", None, 0), ("Darwin", "rust", 2)):
        env = {"PATH": "/usr/bin:/bin", "LOCALFLOW_UI": value, "FAKE_SYSTEM": system}
        if runtime:
            env["LOCALFLOW_RUNTIME"] = runtime
        patched = script.replace('OS="$(uname -s)"', 'OS="$FAKE_SYSTEM"')
        result = subprocess.run([BASH, "-c", patched], env=env, capture_output=True, text=True, check=False)
        assert result.returncode == status, (system, runtime, result.stderr)
        if status:
            assert f"Invalid LOCALFLOW_UI: {value} (expected gpui or legacy)." in result.stderr


# --- older macOS ---------------------------------------------------------------

@pytest.mark.parametrize("system", ["11.7.10", "12.7"])
def test_macos_below_13_is_told_before_any_download(mac, system):
    mac.seed_hub()
    before = mac.state()
    result = mac.run("--no-launch", FAKE_MACOS=system, FAKE_NO_RAW="1" if system.startswith("11") else "")
    assert result.returncode == 1
    assert (f"LocalFlow's default app needs macOS 13.0 or later; this Mac runs {system}. "
            "Use LOCALFLOW_UI=legacy or LOCALFLOW_RUNTIME=python.") in result.stderr
    assert "is not the LocalFlow app" not in result.stderr and "bundle identifier" not in result.stderr
    assert not mac.downloads() and mac.state() == before and not mac.leftovers()


def test_macos_11_without_plutil_raw_still_reads_bundles_through_plistbuddy(mac):
    # `plutil -extract ... raw` is macOS 12+. An lf-hub user on macOS 11 using
    # the legacy app must not be refused as a foreign bundle.
    old_agent = mac.seed_hub()
    result = mac.run("--no-launch", LOCALFLOW_UI="legacy", FAKE_MACOS="11.7.10", FAKE_NO_RAW="1")
    assert result.returncode == 0, result.stderr
    assert "bundle identifier" not in result.stderr
    assert mac.exe() == "lf-hub"
    assert (mac.backup / f"{LABEL}.plist").read_bytes() == old_agent
    # install.sh prefers the system PlistBuddy, which bypasses the fake on a real Mac.
    if not Path("/usr/libexec/PlistBuddy").exists():
        assert any(c[0] == "PlistBuddy" for c in mac.calls())
    # ...and a foreign bundle is still refused on that path.
    shutil.rmtree(mac.app)
    _bundle(mac.app, "lf-hub", "org.example.other")
    result = mac.run("--no-launch", LOCALFLOW_UI="legacy", FAKE_MACOS="11.7.10", FAKE_NO_RAW="1")
    assert result.returncode == 1
    assert "its bundle identifier is not" in result.stderr


def test_default_install_on_a_mac_without_plutil_raw_checks_the_bundle_through_plistbuddy(mac):
    result = mac.run("--no-launch", FAKE_MACOS="13.6", FAKE_NO_RAW="1")
    assert result.returncode == 0, result.stderr
    _assert_default_app(mac)


# --- uninstall, invalid UI, failed stop ---------------------------------------

def test_uninstall_boots_out_the_loaded_job_before_stopping_the_app(mac):
    # The agent file is removed first; the job launchd still has loaded must
    # be booted out before the app is TERMed, or KeepAlive respawns it.
    mac.seed_hub()
    assert mac.run("--no-launch").returncode == 0
    exe = str(mac.app / "Contents/MacOS/lf-desktop")
    running = subprocess.Popen(["sleep", "120"])
    reaper = threading.Thread(target=running.wait, daemon=True)
    reaper.start()
    (mac.root / "processes.json").write_text(json.dumps({str(running.pid): exe}))
    mac.calls_log.unlink()
    try:
        result = mac.run("--uninstall", launchctl=True)
    finally:
        if running.poll() is None:
            running.kill()
    assert result.returncode == 0, result.stderr
    assert "could not stop" not in result.stderr
    assert running.wait(timeout=5) == -15
    calls = mac.calls()
    bootouts = [i for i, c in enumerate(calls) if c[:2] == ["launchctl", "bootout"]]
    kills = [i for i, c in enumerate(calls) if c[0] == "ps"]
    assert bootouts and kills and bootouts[0] < kills[0]
    assert not mac.app.exists() and not mac.agent.exists()


def test_uninstall_removes_an_owned_preview_but_never_a_foreign_one(mac):
    _bundle(mac.preview, "lf-desktop", PREVIEW_ID, runtime=None)
    result = mac.run("--uninstall")
    assert result.returncode == 0, result.stderr
    assert not mac.preview.exists()
    _bundle(mac.preview, "other", "org.example.other", runtime=None)
    foreign = _tree(mac.preview)
    result = mac.run("--uninstall")
    assert result.returncode == 0, result.stderr
    assert _tree(mac.preview) == foreign


@pytest.mark.parametrize("value", ["typo", "GPUI"])
def test_an_invalid_ui_does_not_block_uninstall_or_rollback(mac, value):
    mac.seed_hub()
    assert mac.run("--no-launch").returncode == 0
    result = mac.run("--rollback", LOCALFLOW_UI=value)
    assert result.returncode == 0, result.stderr
    assert mac.exe() == "lf-hub"
    result = mac.run("--uninstall", LOCALFLOW_UI=value)
    assert result.returncode == 0, result.stderr
    assert not mac.app.exists()
    # An install still refuses it.
    result = mac.run("--no-launch", LOCALFLOW_UI=value)
    assert result.returncode == 2


def test_a_failed_stop_reloads_the_login_agent_and_changes_nothing(mac):
    mac.seed_hub()
    # launchd's job pid 4242 is always listed by the fake ps and cannot be
    # killed, so stop-app fails after booting the job out.
    (mac.root / "processes.json").write_text(json.dumps({"4242": str(mac.app / "Contents/MacOS/lf-hub")}))
    before = mac.state()
    result = mac.run("--no-launch", launchctl=True)
    assert result.returncode == 1
    assert "Could not stop the running LocalFlow app; nothing was changed (its login agent was reloaded)." in result.stderr
    assert mac.state() == before and not mac.leftovers()
    launchctl = [c[1] for c in mac.calls() if c[0] == "launchctl"]
    assert "bootout" in launchctl
    assert launchctl[-1] == "bootstrap", launchctl
    # A disabled label (start at login turned off) is cleared before the load.
    assert launchctl[-2] == "enable", launchctl


def test_rollback_hint_names_an_installer_that_exists(mac):
    mac.seed_hub()
    result = mac.run("--no-launch")
    assert result.returncode == 0, result.stderr
    # The test release source carries no install.sh, so the hint names the
    # script that ran.
    assert f'undo with: bash "{mac.installer}" --rollback' in result.stdout


def test_rollback_and_uninstall_cannot_be_combined(mac):
    result = mac.run("--rollback", "--uninstall")
    assert result.returncode == 2
    assert "cannot be combined" in result.stderr
