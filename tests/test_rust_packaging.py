"""Exercise packaging and launchd migration using fake macOS tools off macOS."""

import json
import os
import plistlib
import shutil
import subprocess
import sys
import textwrap
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
BASH = shutil.which("bash") if os.name != "nt" else None
pytestmark = pytest.mark.skipif(BASH is None, reason="requires Bash")
LABEL = "com.cortexrnd.localflow"

TOOLS = r"""
import json, os, plistlib, sys
from pathlib import Path
name = Path(sys.argv[0]).name
a = sys.argv[1:]
with open(os.environ['CALLS'], 'a') as log:
    log.write(json.dumps([name, *a]) + '\n')
if name == 'uname':
    print('Darwin')
elif name == 'plutil':
    p = Path(a[-1])
    if a[0] == '-create':
        p.write_bytes(plistlib.dumps({}))
    elif a[0] == '-insert':
        v = plistlib.loads(p.read_bytes())
        v[a[1]] = (a[3] == 'YES') if a[2] == '-bool' else a[3]
        p.write_bytes(plistlib.dumps(v))
    else:
        v = plistlib.loads(p.read_bytes())
        if a[0] == '-extract':
            for key in a[1].split('.'):
                v = v[int(key)] if isinstance(v, list) else v[key]
            print(v)
elif name == 'launchctl':
    p = Path(os.environ['HOME']) / 'Library/LaunchAgents/com.cortexrnd.localflow.plist'
    with open(os.environ['CALLS'] + '.agents', 'a') as log:
        log.write(json.dumps([a[0], plistlib.loads(p.read_bytes())['ProgramArguments'][0] if p.exists() else None]) + '\n')
    if a[0] == 'kickstart' and os.environ.get('PROCESSES'):
        if os.environ.get('FAIL_KICKSTART'):
            print('kickstart denied', file=sys.stderr)
            sys.exit(5)
        state = Path(os.environ['PROCESSES'])
        processes = json.loads(state.read_text())
        exe = plistlib.loads(p.read_bytes())['ProgramArguments'][0]
        processes['3333'] = exe if not os.environ.get('WRONG_PID_PATH') else exe + '.other'
        state.write_text(json.dumps(processes))
    if a[0] == 'print' and os.environ.get('NOT_LOADED'):
        sys.exit(113)
    if a[0] == 'print' and os.environ.get('JOB_PROGRAM'):
        print('gui/501/com.cortexrnd.localflow = {\n\tstate = running\n\n\tprogram = ' + os.environ['JOB_PROGRAM'])
    # SLOW_JOB_PID: the loaded job is another runtime (Python) that exits a
    # few process listings after bootout; a bootstrap while it still runs
    # fails, as its lock would make the new app exit.
    slow = os.environ.get('SLOW_JOB_PID')
    listed = json.loads(Path(os.environ['PROCESSES']).read_text()) if os.environ.get('PROCESSES') else {}
    if a[0] == 'bootout' and slow:
        Path(os.environ['CALLS'] + '.bootout').write_text('0')
    if a[0] == 'bootstrap' and slow and slow in listed:
        print('job still running', file=sys.stderr)
        sys.exit(5)
    # BOOTSTRAP_SPAWNS: bootstrap (RunAtLoad) starts pid 3332 running the
    # agent's program; it is still dying (listed, and the job's pid) right
    # after kickstart -k starts 3333 in its place.
    if a[0] == 'bootstrap' and os.environ.get('BOOTSTRAP_SPAWNS'):
        listed['3332'] = plistlib.loads(p.read_bytes())['ProgramArguments'][0]
        Path(os.environ['PROCESSES']).write_text(json.dumps(listed))
    if a[0] == 'print' and os.environ.get('JOB_PID'):
        print('pid = ' + os.environ['JOB_PID'])
    elif a[0] == 'print' and slow and slow in listed:
        print('pid = ' + slow)
    elif a[0] == 'print' and os.environ.get('BOOTSTRAP_SPAWNS') and '3332' in listed:
        dying = Path(os.environ['CALLS'] + '.dying')
        seen = int(dying.read_text()) if dying.exists() else 0
        dying.write_text(str(seen + 1))
        if seen >= 3:
            listed.pop('3332')
            Path(os.environ['PROCESSES']).write_text(json.dumps(listed))
        print('pid = 3332')
    elif a[0] == 'print' and os.environ.get('PROCESSES') and not os.environ.get('NO_PID'):
        print('pid = 3333')
    if a[0] in ('enable', 'disable') and os.environ.get('FAIL_' + a[0].upper()):
        print(a[0] + ' denied by test session', file=sys.stderr)
        sys.exit(5)
    if os.environ.get('FAIL_BOOTSTRAP_ONLY') and a[0] == 'bootstrap':
        sys.exit(5)
    if os.environ.get('FAIL_LAUNCH') and a[0] in ('bootstrap', 'load'):
        p = Path(a[-1])
        if p.exists() and str(plistlib.loads(p.read_bytes())['ProgramArguments'][0]).endswith(('lf-hub', 'lf-desktop')):
            print('denied by test session', file=sys.stderr)
            sys.exit(5)
elif name == 'ps':
    state = Path(os.environ['PROCESSES'])
    processes = json.loads(state.read_text())
    slow, marker = os.environ.get('SLOW_JOB_PID'), Path(os.environ['CALLS'] + '.bootout')
    if slow and slow in processes and marker.exists():
        seen = int(marker.read_text()) + 1
        marker.write_text(str(seen))
        if seen > 3:
            processes.pop(slow)
            state.write_text(json.dumps(processes))
    for pid, exe in processes.items():
        print(pid, exe)
elif name == 'kill':
    if not os.environ.get('IGNORE_KILL') and not (a[0] == '-TERM' and os.environ.get('IGNORE_TERM')):
        state = Path(os.environ['PROCESSES'])
        processes = json.loads(state.read_text())
        processes.pop(a[1], None)
        state.write_text(json.dumps(processes))
elif name == 'cargo' and a[0] == 'build':
    p = Path(os.environ['CARGO_TARGET_DIR']) / 'release'
    p.mkdir(parents=True, exist_ok=True)
    for item in ('lf-hub', 'libsherpa-onnx-c-api.dylib', 'libonnxruntime.dylib'):
        if item == 'libonnxruntime.dylib' and os.environ.get('MISSING_ORT'):
            continue
        (p / item).write_text('native fixture')
elif name == 'otool':
    if a[0] == '-l':
        print('cmd LC_RPATH\n  path @loader_path (offset 12)\ncmd LC_RPATH\n  path /build/native libs (offset 12)')
    else:
        dep = '/build/libsherpa-onnx-c-api.dylib' if Path(a[-1]).name in ('lf-hub', 'lf-desktop') else '@rpath/libonnxruntime.dylib'
        if os.environ.get('BAD_DEP'):
            dep = '/opt/unbundled/libexternal.dylib'
        print(a[-1] + ':\n\t' + dep + ' (compatibility version 1.0.0, current version 1.0.0)')
elif name == 'codesign' and '--verify' in a and os.environ.get('FAIL_VERIFY'):
    print('invalid signature', file=sys.stderr)
    sys.exit(1)
"""


@pytest.fixture
def mac(tmp_path: Path):
    tools = tmp_path / "tools"
    tools.mkdir()
    for tool in (
        "uname",
        "plutil",
        "launchctl",
        "cargo",
        "otool",
        "install_name_tool",
        "codesign",
    ):
        p = tools / tool
        p.write_text(f"#!{sys.executable}\n" + TOOLS)
        p.chmod(0o755)
    home = tmp_path / "home & <test>"
    home.mkdir()
    env = dict(
        os.environ,
        HOME=str(home),
        CALLS=str(tmp_path / "calls"),
        PATH=str(tools) + os.pathsep + os.environ["PATH"],
        CARGO_TARGET_DIR=str(tmp_path / "target"),
    )
    for key in ("LOCALFLOW_RUNTIME", "LOCALFLOW_SKIP_LAUNCHCTL", "CARGO_BUILD_TARGET"):
        env.pop(key, None)
    return home, env


def executable(path: Path) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text("#!/bin/sh\nexit 0\n")
    path.chmod(0o755)
    return path


def helper(env, *args):
    return subprocess.run(
        [BASH, str(ROOT / "scripts/macos_launchagent.sh"), *map(str, args)],
        check=False,
        env=env,
        text=True,
        capture_output=True,
    )


def agent(home):
    return home / "Library/LaunchAgents" / f"{LABEL}.plist"


def read_agent(home):
    return plistlib.loads(agent(home).read_bytes())


# Both native front ends are the Rust runtime: lf-desktop (GPUI, the default)
# and lf-hub (legacy AppKit, LOCALFLOW_UI=legacy).
APP_EXES = ("lf-hub", "lf-desktop")


@pytest.fixture(params=APP_EXES)
def app_exe(request):
    return request.param


def rust_exe(home, name):
    return executable(home / "Applications/LocalFlow.app/Contents/MacOS" / name)


def login_args(exe):
    """ProgramArguments the helper writes for EXE (contract C4)."""
    return [str(exe), "--background"] if Path(exe).name == "lf-desktop" else [str(exe)]


def test_python_rust_python_round_trip_idempotent_and_ordered(mac, app_exe):
    home, env = mac
    py = executable(home / "venv/bin/localflow")
    rust = rust_exe(home, app_exe)
    assert helper(env, "restore-python", py).returncode == 0
    assert not agent(home).exists()  # Python's default still does not enable autostart.
    original = {
        "Label": LABEL,
        "ProgramArguments": [str(py)],
        "RunAtLoad": True,
        "EnvironmentVariables": {"USER_OPTION": "keep me"},
    }
    agent(home).parent.mkdir(parents=True)
    agent(home).write_bytes(plistlib.dumps(original))
    for _ in range(2):
        result = helper(env, "install-rust", rust)
        assert result.returncode == 0, result.stderr
        assert read_agent(home)["ProgramArguments"] == login_args(rust)
        assert read_agent(home)["KeepAlive"] == {"SuccessfulExit": False}
        assert (
            plistlib.loads(Path(str(agent(home)) + ".python.bak").read_bytes())
            == original
        )
    for _ in range(2):
        result = helper(env, "restore-python", py)
        assert result.returncode == 0, result.stderr
        assert read_agent(home) == original
    calls = [json.loads(line) for line in Path(env["CALLS"]).read_text().splitlines()]
    launches = [
        call[1] for call in calls if call[0] == "launchctl" and call[1] != "print"
    ]
    # Every load first clears a `launchctl disable` override.
    assert launches == ["bootout", "enable", "bootstrap"] * 2
    snapshots = [
        json.loads(line)
        for line in Path(env["CALLS"] + ".agents").read_text().splitlines()
    ]
    assert snapshots[0] == ["bootout", str(py)]
    assert snapshots[1:3] == [["enable", str(rust)], ["bootstrap", str(rust)]]
    assert snapshots[-3:] == [
        ["bootout", str(rust)], ["enable", str(py)], ["bootstrap", str(py)]
    ]
    assert Path(str(agent(home)) + ".rust.bak").is_file()


def test_fresh_rust_restore_without_backup_and_uninstall(mac, app_exe):
    home, env = mac
    rust = rust_exe(home, app_exe)
    py = executable(home / "venv/bin/localflow")
    assert helper(env, "install-rust", rust).returncode == 0
    assert read_agent(home)["ProgramArguments"] == login_args(rust)
    # restore-python recognises either native agent and replaces it.
    assert helper(env, "restore-python", py).returncode == 0
    assert read_agent(home)["ProgramArguments"] == [str(py)]
    for _ in range(2):
        assert helper(env, "uninstall").returncode == 0
        assert not agent(home).exists()


@pytest.mark.parametrize("entrypoint", ["helper", "installer"])
def test_uninstall_removes_agent_before_launchctl_can_kill_caller(mac, entrypoint):
    home, env = mac
    agent(home).parent.mkdir(parents=True)
    agent(home).write_bytes(plistlib.dumps({"Label": LABEL, "ProgramArguments": ["lf-hub"]}))
    if entrypoint == "helper":
        result = helper(env, "uninstall")
    else:
        result = subprocess.run(
            [BASH, str(ROOT / "install.sh"), "--uninstall"],
            env=env, capture_output=True, text=True, check=False,
        )
    assert result.returncode == 0, result.stderr
    snapshots = [json.loads(line) for line in Path(env["CALLS"] + ".agents").read_text().splitlines()]
    assert snapshots == [["bootout", None]]


def test_failed_load_reports_both_errors_and_rolls_back(mac, app_exe):
    home, env = mac
    rust = rust_exe(home, app_exe)
    py = executable(home / "venv/bin/localflow")
    agent(home).parent.mkdir(parents=True)
    original = plistlib.dumps({"Label": LABEL, "ProgramArguments": [str(py)]})
    agent(home).write_bytes(original)
    env["FAIL_LAUNCH"] = "1"
    result = helper(env, "install-rust", rust)
    assert result.returncode == 1
    assert "bootstrap failed: denied by test session" in result.stderr
    assert "load fallback also failed: denied by test session" in result.stderr
    assert agent(home).read_bytes() == original


def test_missing_executable_does_not_replace_agent(mac):
    home, env = mac
    result = helper(env, "install-rust", home / "missing")
    assert result.returncode != 0
    assert "Runtime executable is missing" in result.stderr
    assert not agent(home).exists()


def test_bootstrap_failure_falls_back_to_load(mac, app_exe):
    home, env = mac
    env["FAIL_BOOTSTRAP_ONLY"] = "1"
    rust = rust_exe(home, app_exe)
    result = helper(env, "install-rust", rust)
    assert result.returncode == 0, result.stderr
    assert read_agent(home)["ProgramArguments"] == login_args(rust)


def test_failed_fresh_install_removes_unloadable_agent(mac, app_exe):
    home, env = mac
    env["FAIL_LAUNCH"] = "1"
    rust = rust_exe(home, app_exe)
    result = helper(env, "install-rust", rust)
    assert result.returncode == 1
    assert not agent(home).exists()


def launchctl_calls(env):
    calls = Path(env["CALLS"])
    if not calls.exists():
        return []
    return [
        call[1:] for call in map(json.loads, calls.read_text().splitlines())
        if call[0] == "launchctl"
    ]


def target():
    return f"gui/{os.getuid()}/{LABEL}"


def test_disable_autostart_removes_agent_and_disables_without_bootout(mac, app_exe):
    home, env = mac
    rust = rust_exe(home, app_exe)
    agent(home).parent.mkdir(parents=True)
    agent(home).write_bytes(plistlib.dumps({"Label": LABEL, "ProgramArguments": login_args(rust)}))
    for _ in range(2):
        result = helper(env, "disable-autostart")
        assert result.returncode == 0, result.stderr
        assert not agent(home).exists()
    # The running job (possibly the caller) is never booted out.
    assert launchctl_calls(env) == [["disable", target()]] * 2


def test_disable_autostart_failure_still_removes_agent_and_warns(mac):
    home, env = mac
    agent(home).parent.mkdir(parents=True)
    agent(home).write_bytes(plistlib.dumps({"Label": LABEL, "ProgramArguments": ["lf-hub"]}))
    env["FAIL_DISABLE"] = "1"
    result = helper(env, "disable-autostart")
    assert result.returncode == 0, result.stderr
    assert "launchctl disable failed" in result.stderr
    assert not agent(home).exists()
    assert [call[0] for call in launchctl_calls(env)] == ["disable"]


def test_disable_autostart_skip_launchctl_touches_only_the_file(mac):
    home, env = mac
    agent(home).parent.mkdir(parents=True)
    agent(home).write_bytes(plistlib.dumps({"Label": LABEL, "ProgramArguments": ["lf-hub"]}))
    env["LOCALFLOW_SKIP_LAUNCHCTL"] = "1"
    assert helper(env, "disable-autostart").returncode == 0
    assert not agent(home).exists()
    assert launchctl_calls(env) == []


def test_reenabling_from_running_app_keeps_its_job_and_defers_load(mac, app_exe):
    home, env = mac
    rust = rust_exe(home, app_exe)
    env["JOB_PID"] = "4242"  # the loaded job is running the caller
    assert helper(env, "disable-autostart").returncode == 0
    result = helper(env, "install-rust", rust, 4242)
    assert result.returncode == 0, result.stderr
    assert read_agent(home)["ProgramArguments"] == login_args(rust)
    assert read_agent(home)["RunAtLoad"] is True
    # Disabled, then re-enabled for the next login; never stopped or doubled.
    assert launchctl_calls(env) == [
        ["disable", target()], ["print", target()], ["enable", target()]
    ]


@pytest.mark.parametrize("state", ["other-runtime", "not-loaded"])
def test_enabling_from_running_app_stops_only_other_jobs_and_never_loads(mac, state, app_exe):
    home, env = mac
    rust = rust_exe(home, app_exe)
    py = executable(home / "venv/bin/localflow")
    agent(home).parent.mkdir(parents=True)
    agent(home).write_bytes(plistlib.dumps({"Label": LABEL, "ProgramArguments": [str(py)]}))
    if state == "other-runtime":
        env["JOB_PID"] = "999"
    else:
        env["NOT_LOADED"] = "1"
    result = helper(env, "install-rust", rust, 4242)
    assert result.returncode == 0, result.stderr
    assert read_agent(home)["ProgramArguments"] == login_args(rust)
    assert Path(str(agent(home)) + ".python.bak").is_file()
    kinds = [call[0] for call in launchctl_calls(env)]
    # Loading now would start a second LocalFlow (RunAtLoad) next to the caller.
    assert kinds == ["print", "bootout", "enable"]


@pytest.mark.parametrize("had_agent", [False, True])
def test_failed_enable_from_running_app_restores_without_stopping_it(mac, had_agent, app_exe):
    home, env = mac
    rust = rust_exe(home, app_exe)
    agent(home).parent.mkdir(parents=True)
    original = plistlib.dumps({"Label": LABEL, "ProgramArguments": ["/old/lf-hub"]})
    if had_agent:
        agent(home).write_bytes(original)
    env.update(JOB_PID="4242", FAIL_ENABLE="1")
    result = helper(env, "install-rust", rust, 4242)
    assert result.returncode == 1
    assert "launchctl enable failed: enable denied by test session" in result.stderr
    if had_agent:
        assert agent(home).read_bytes() == original
    else:
        assert not agent(home).exists()
    assert [call[0] for call in launchctl_calls(env)] == ["print", "enable"]


@pytest.mark.parametrize("mode,pid", [("install-rust", "abc"), ("restart-rust", "4242")])
def test_running_pid_is_only_accepted_numerically_for_install_rust(mac, mode, pid, app_exe):
    home, env = mac
    rust = rust_exe(home, app_exe)
    result = helper(env, mode, rust, pid)
    assert result.returncode == 2
    assert "RUNNING_PID" in result.stderr
    assert not agent(home).exists()
    assert launchctl_calls(env) == []


@pytest.fixture
def restart_mac(mac, app_exe):
    home, env = mac
    tools = Path(env['PATH'].split(os.pathsep)[0])
    for tool in ('ps', 'kill', 'sleep'):
        path = tools / tool
        path.write_text(f'#!{sys.executable}\n' + TOOLS)
        path.chmod(0o755)
    bash_env = home / 'bash-env'
    bash_env.write_text('kill() { "$KILL_STUB" "$@"; }\n')
    env.update(BASH_ENV=str(bash_env), KILL_STUB=str(tools / 'kill'))
    rust = rust_exe(home, app_exe)
    state = home / 'processes.json'
    state.write_text(json.dumps({
        '1111': str(rust), '2222': str(rust),
        '4444': str(rust) + '.other',
        '5555': '/Applications/Other.app/Contents/MacOS/lf-hub',
        '6666': '/Applications/Other.app/Contents/MacOS/lf-desktop',
    }))
    env['PROCESSES'] = str(state)
    agent(home).parent.mkdir(parents=True)
    agent(home).write_bytes(plistlib.dumps({'Label': LABEL, 'ProgramArguments': [str(rust)]}))
    return home, env, rust, state


@pytest.mark.parametrize('running,ignore_term', [(True, False), (False, False), (True, True)])
def test_restart_stops_external_main_and_helper_before_launching(restart_mac, running, ignore_term):
    _, env, rust, state = restart_mac
    if not running:
        state.write_text('{}')
    if ignore_term:
        env['IGNORE_TERM'] = '1'
    result = helper(env, 'restart-rust', rust)
    assert result.returncode == 0, result.stderr
    assert 'Restarted Rust LocalFlow (PID 3333)' in result.stdout
    assert read_agent(Path(env['HOME']))['ProgramArguments'] == login_args(rust)
    processes = json.loads(state.read_text())
    assert '1111' not in processes and '2222' not in processes
    assert processes['3333'] == str(rust)
    calls = [json.loads(line) for line in Path(env['CALLS']).read_text().splitlines()]
    # (`print` only reads: the job's pid, waited for after bootout.)
    launches = [call[1] for call in calls if call[0] == 'launchctl' and call[1] != 'print']
    assert launches[:4] == ['bootout', 'enable', 'bootstrap', 'kickstart']
    assert calls.index(['launchctl', 'print', f'gui/{os.getuid()}/{LABEL}']) < calls.index(
        ['launchctl', 'bootout', f'gui/{os.getuid()}/{LABEL}'])
    kills = [call for call in calls if call[0] == 'kill']
    if running:
        assert processes['4444'] == str(rust) + '.other'
        assert '5555' in processes and '6666' in processes
        assert [call[2] for call in kills if call[1] == '-TERM'] == ['1111', '2222']
        assert all(call[2] in ('1111', '2222') for call in kills)
        if ignore_term:
            first_kill = next(i for i, call in enumerate(calls) if call[:2] == ['kill', '-KILL'])
            assert sum(call == ['sleep', '1'] for call in calls[:first_kill]) == 75
        else:
            assert not any(call[:2] == ['kill', '-KILL'] for call in calls)
        assert calls.index(kills[-1]) < next(i for i, call in enumerate(calls) if call[:2] == ['launchctl', 'bootstrap'])
    else:
        assert not kills


def test_restart_waits_for_a_replaced_runtime_job_to_exit_before_loading(restart_mac):
    # Upgrading from the Python runtime: its job is neither lf-hub nor
    # lf-desktop, so only bootout ends it. The new agent must not load while
    # it still runs (it holds the dictation lock the new app needs).
    _, env, rust, state = restart_mac
    processes = json.loads(state.read_text())
    processes['7777'] = '/Users/me/.localflow/app/.venv/bin/localflow'
    state.write_text(json.dumps(processes))
    env['SLOW_JOB_PID'] = '7777'
    result = helper(env, 'restart-rust', rust)
    assert result.returncode == 0, result.stderr
    assert 'Restarted Rust LocalFlow (PID 3333)' in result.stdout
    assert '7777' not in json.loads(state.read_text())
    calls = [json.loads(line) for line in Path(env['CALLS']).read_text().splitlines()]
    bootout = calls.index(['launchctl', 'bootout', f'gui/{os.getuid()}/{LABEL}'])
    bootstrap = next(i for i, call in enumerate(calls) if call[:2] == ['launchctl', 'bootstrap'])
    assert ['sleep', '0.25'] in calls[bootout:bootstrap]


def test_restart_ignores_the_copy_bootstrap_started_and_kickstart_ends(restart_mac):
    # bootstrap's RunAtLoad copy (3332) is still the job's pid and still
    # listed right after kickstart -k replaces it: it is not the restart.
    _, env, rust, state = restart_mac
    env['BOOTSTRAP_SPAWNS'] = '1'
    result = helper(env, 'restart-rust', rust)
    assert result.returncode == 0, result.stderr
    assert 'Restarted Rust LocalFlow (PID 3333)' in result.stdout
    assert 'PID 3332' not in result.stdout


def test_installer_restarts_the_executable_chosen_by_ui():
    # Contract C5: one restart line serves lf-desktop (default) and lf-hub
    # (LOCALFLOW_UI=legacy).
    assert 'restart-rust "$HOME/Applications/LocalFlow.app/Contents/MacOS/$app_exe"' in (ROOT / 'install.sh').read_text(encoding='utf-8')


@pytest.mark.parametrize('new_exe', APP_EXES)
def test_restart_switching_front_end_stops_the_sibling_executable(restart_mac, app_exe, new_exe):
    home, env, old, state = restart_mac
    new = rust_exe(home, new_exe)
    processes = json.loads(state.read_text())
    processes['7777'] = str(new)  # e.g. a speech helper of the other front end
    state.write_text(json.dumps(processes))
    result = helper(env, 'restart-rust', new)
    assert result.returncode == 0, result.stderr
    processes = json.loads(state.read_text())
    assert not {'1111', '2222', '7777'} & set(processes)
    assert processes['3333'] == str(new)
    assert {'4444', '5555', '6666'} <= set(processes)
    assert read_agent(home)['ProgramArguments'] == login_args(new)
    assert old.exists()


def test_install_rust_rewrites_desktop_agent_missing_background(mac):
    home, env = mac
    rust = rust_exe(home, "lf-desktop")
    agent(home).parent.mkdir(parents=True)
    agent(home).write_bytes(plistlib.dumps({"Label": LABEL, "ProgramArguments": [str(rust)]}))
    result = helper(env, "install-rust", rust)
    assert result.returncode == 0, result.stderr
    assert "already installed" not in result.stdout
    assert read_agent(home)["ProgramArguments"] == [str(rust), "--background"]
    # Now current: a second run leaves the loaded job alone.
    before = launchctl_calls(env)
    result = helper(env, "install-rust", rust)
    assert result.returncode == 0, result.stderr
    assert "Rust LaunchAgent already installed" in result.stdout
    assert [call[0] for call in launchctl_calls(env)[len(before):]] == ["print"]


@pytest.mark.parametrize("app_exe", ["lf-desktop"])
def test_restore_python_replaces_desktop_agent(mac, app_exe):
    home, env = mac
    rust = rust_exe(home, app_exe)
    py = executable(home / "venv/bin/localflow")
    agent(home).parent.mkdir(parents=True)
    original = {"Label": LABEL, "ProgramArguments": [str(py)]}
    agent(home).write_bytes(plistlib.dumps(original))
    assert helper(env, "install-rust", rust).returncode == 0
    # Before, restore-python exited early for an lf-desktop agent and left a
    # job pointing at a removed app.
    result = helper(env, "restore-python", py)
    assert result.returncode == 0, result.stderr
    assert read_agent(home) == original
    assert plistlib.loads(Path(str(agent(home)) + ".rust.bak").read_bytes())["ProgramArguments"] == login_args(rust)


def stop_calls(env):
    calls = Path(env['CALLS'])
    if not calls.exists():
        return []
    return [json.loads(line) for line in calls.read_text().splitlines()]


@pytest.mark.parametrize('ignore_term', [False, True])
def test_stop_app_boots_out_and_stops_both_executables(restart_mac, ignore_term):
    home, env, rust, state = restart_mac
    app = home / 'Applications/LocalFlow.app'
    processes = json.loads(state.read_text())
    sibling = 'lf-desktop' if rust.name == 'lf-hub' else 'lf-hub'
    processes['7777'] = str(app / 'Contents/MacOS' / sibling)
    state.write_text(json.dumps(processes))
    if ignore_term:
        env['IGNORE_TERM'] = '1'
    before = agent(home).read_bytes()
    result = helper(env, 'stop-app', app)
    assert result.returncode == 0, result.stderr
    processes = json.loads(state.read_text())
    assert not {'1111', '2222', '7777'} & set(processes)
    assert {'4444', '5555', '6666'} <= set(processes)
    calls = stop_calls(env)
    launches = [call[1] for call in calls if call[0] == 'launchctl']
    assert launches == ['bootout']  # never reloads or kickstarts
    bootout = calls.index(['launchctl', 'bootout', target()])
    kills = [i for i, call in enumerate(calls) if call[0] == 'kill']
    assert kills and bootout < kills[0]
    assert any(call[:2] == ['kill', '-KILL'] for call in calls) == ignore_term
    assert agent(home).read_bytes() == before  # the agent file is left alone


def test_stop_app_leaves_a_job_running_another_program(restart_mac):
    home, env, rust, state = restart_mac
    py = executable(home / 'venv/bin/localflow')
    agent(home).write_bytes(plistlib.dumps({'Label': LABEL, 'ProgramArguments': [str(py)]}))
    env['JOB_PROGRAM'] = str(py)
    result = helper(env, 'stop-app', home / 'Applications/LocalFlow.app')
    assert result.returncode == 0, result.stderr
    # It may ask launchd what the job runs, but never boots it out.
    assert [call[1] for call in stop_calls(env) if call[0] == 'launchctl'] in ([], ['print'])
    assert not {'1111', '2222'} & set(json.loads(state.read_text()))


@pytest.mark.parametrize('job', ['app', 'unknown', 'other', 'not-loaded'])
def test_stop_app_boots_out_a_loaded_job_whose_agent_file_is_gone(restart_mac, job):
    # --uninstall removes the agent file before stop-app; a job still loaded
    # for this app must be booted out first, or launchd's KeepAlive respawns
    # the app it TERMs.
    home, env, rust, state = restart_mac
    app = home / 'Applications/LocalFlow.app'
    agent(home).unlink()
    env['NO_PID'] = '1'
    if job == 'app':
        env['JOB_PROGRAM'] = str(rust)
    elif job == 'other':
        env['JOB_PROGRAM'] = str(executable(home / 'venv/bin/localflow'))
    elif job == 'not-loaded':
        env['NOT_LOADED'] = '1'
    result = helper(env, 'stop-app', app)
    assert result.returncode == 0, result.stderr
    calls = stop_calls(env)
    launches = [call[1] for call in calls if call[0] == 'launchctl']
    if job in ('app', 'unknown'):
        assert launches == ['print', 'bootout']
        bootout = calls.index(['launchctl', 'bootout', target()])
        kills = [i for i, call in enumerate(calls) if call[0] == 'kill']
        assert kills and bootout < kills[0]
    else:
        assert launches == ['print']
    assert not {'1111', '2222'} & set(json.loads(state.read_text()))


def test_stop_app_boots_out_a_loaded_job_for_this_app_despite_a_stale_agent_file(restart_mac):
    home, env, rust, state = restart_mac
    agent(home).write_bytes(plistlib.dumps({'Label': LABEL, 'ProgramArguments': ['/elsewhere/localflow']}))
    env['JOB_PROGRAM'] = str(rust)
    result = helper(env, 'stop-app', home / 'Applications/LocalFlow.app')
    assert result.returncode == 0, result.stderr
    assert [call[1] for call in stop_calls(env) if call[0] == 'launchctl'] == ['print', 'bootout']


def test_stop_app_fails_when_processes_survive(restart_mac):
    home, env, _rust, state = restart_mac
    env['IGNORE_KILL'] = '1'
    result = helper(env, 'stop-app', home / 'Applications/LocalFlow.app')
    assert result.returncode != 0
    assert 'Could not stop running Rust LocalFlow processes' in result.stderr
    assert {'1111', '2222'} <= set(json.loads(state.read_text()))


def test_stop_app_skip_launchctl_is_a_noop(restart_mac):
    home, env, _rust, state = restart_mac
    before = state.read_bytes()
    env['LOCALFLOW_SKIP_LAUNCHCTL'] = '1'
    result = helper(env, 'stop-app', home / 'Applications/LocalFlow.app')
    assert result.returncode == 0, result.stderr
    assert 'Skipping launchctl (LOCALFLOW_SKIP_LAUNCHCTL=1; installer testing only).' in result.stdout
    assert state.read_bytes() == before
    assert not any(call[0] in ('ps', 'kill', 'launchctl') for call in stop_calls(env))


@pytest.mark.parametrize('path', ['', 'relative/LocalFlow.app', '/Users/x/Applications', '/Users/x/LocalFlow.app/Contents'])
def test_stop_app_refuses_a_non_app_path(mac, path):
    home, env = mac
    env['LOCALFLOW_SKIP_LAUNCHCTL'] = '1'
    result = helper(env, 'stop-app', path)
    assert result.returncode == 2
    assert 'stop-app needs an absolute path to a .app bundle' in result.stderr
    assert launchctl_calls(env) == []


def test_usage_lists_stop_app(mac):
    _home, env = mac
    result = helper(env, 'bogus')
    assert result.returncode == 2
    assert 'stop-app APP' in result.stderr


@pytest.mark.parametrize('mode,skip', [('install-rust', False), ('restart-rust', True)])
def test_restart_is_not_used_for_self_enabling_or_skip_launchctl(restart_mac, mode, skip):
    _, env, rust, state = restart_mac
    before = state.read_bytes()
    if skip:
        env['LOCALFLOW_SKIP_LAUNCHCTL'] = '1'
    result = helper(env, mode, rust)
    assert result.returncode == 0, result.stderr
    assert state.read_bytes() == before
    calls = [json.loads(line) for line in Path(env['CALLS']).read_text().splitlines()]
    assert not any(call[0] in ('ps', 'kill') for call in calls)
    assert not any(call[:2] == ['launchctl', 'kickstart'] for call in calls)


@pytest.mark.parametrize('failure', ['FAIL_KICKSTART', 'NO_PID', 'WRONG_PID_PATH', 'IGNORE_KILL'])
def test_restart_reports_failure_instead_of_claiming_success(restart_mac, failure):
    _, env, rust, _ = restart_mac
    env[failure] = '1'
    result = helper(env, 'restart-rust', rust)
    assert result.returncode != 0
    assert 'Restarted Rust LocalFlow' not in result.stdout
    if failure == 'FAIL_KICKSTART':
        assert 'kickstart denied' in result.stderr
    elif failure == 'IGNORE_KILL':
        assert 'Could not stop running Rust LocalFlow' in result.stderr
    else:
        assert 'Rust LaunchAgent did not start a new LocalFlow process: ' + str(rust) in result.stderr


@pytest.mark.parametrize("failure", [None, "MISSING_ORT", "BAD_DEP", "FAIL_VERIFY"])
def test_builder_bundles_rewrites_and_verifies_before_replacing(mac, failure):
    home, env = mac
    app = home / "Applications/LocalFlow.app"
    app.mkdir(parents=True)
    sentinel = app / "previous-app"
    sentinel.touch()
    if failure:
        env[failure] = "1"
    result = subprocess.run(
        [BASH, str(ROOT / "scripts/build_rust_app.sh"), str(app)],
        check=False,
        env=env,
        text=True,
        capture_output=True,
    )
    if failure:
        assert result.returncode != 0
        assert sentinel.exists()
        return
    assert result.returncode == 0, result.stderr
    assert not sentinel.exists()
    plist = plistlib.loads((app / "Contents/Info.plist").read_bytes())
    assert plist["CFBundleIdentifier"] == "com.cortexrnd.localflow.app"
    assert plist["CFBundleExecutable"] == "lf-hub"
    assert plist["CFBundleIconFile"] == "LocalFlow.icns"
    assert (app / "Contents/Resources/LocalFlow.icns").read_bytes() == (ROOT / "packaging/macos/LocalFlow.icns").read_bytes()
    assert plist["LSUIElement"] is False
    for key in (
        "NSMicrophoneUsageDescription",
        "NSAccessibilityUsageDescription",
        "NSInputMonitoringUsageDescription",
    ):
        assert plist[key]
    assert (app / "Contents/Frameworks/libonnxruntime.dylib").exists()
    assert (app / "Contents/Resources/macos_launchagent.sh").exists()
    calls = [json.loads(line) for line in Path(env["CALLS"]).read_text().splitlines()]
    assert any(
        call[:3]
        == ["install_name_tool", "-add_rpath", "@executable_path/../Frameworks"]
        for call in calls
    )
    assert any(
        call[:3] == ["install_name_tool", "-delete_rpath", "/build/native libs"]
        for call in calls
    )
    assert any(
        call[:3] == ["install_name_tool", "-delete_rpath", "@loader_path"]
        for call in calls
    )
    assert any(
        call[:6] == ["codesign", "--force", "-s", "-", "--identifier", plist["CFBundleIdentifier"]]
        and "--requirements" not in call
        for call in calls
    )
    assert any(call[:2] == ["codesign", "--verify"] for call in calls)


@pytest.mark.parametrize(
    "runtime,exe_name",
    [("rust", "lf-hub"), ("rust", "lf-desktop"), ("python", "launcher")],
)
def test_installer_uninstalls_both_app_layouts_without_deleting_settings(mac, runtime, exe_name):
    home, env = mac
    exe = executable(home / "Applications/LocalFlow.app/Contents/MacOS" / exe_name)
    agent(home).parent.mkdir(parents=True)
    agent(home).write_bytes(
        plistlib.dumps({"Label": LABEL, "ProgramArguments": [str(exe)]})
    )
    config = home / ".localflow/config.toml"
    config.parent.mkdir()
    config.write_text("user settings")
    env["LOCALFLOW_RUNTIME"] = runtime
    result = subprocess.run(
        [BASH, str(ROOT / "install.sh"), "--uninstall"],
        check=False,
        env=env,
        text=True,
        capture_output=True,
    )
    assert result.returncode == 0, result.stderr
    assert not exe.exists()
    assert not agent(home).exists()
    assert config.read_text() == "user settings"


def test_installer_uninstall_removes_app_backup_but_keeps_settings(mac):
    # Contract C5 / plan E: --uninstall also removes ~/.localflow/app-backup/.
    home, env = mac
    exe = executable(home / "Applications/LocalFlow.app/Contents/MacOS/lf-desktop")
    backup = home / ".localflow/app-backup"
    executable(backup / "LocalFlow.app/Contents/MacOS/lf-hub")
    (backup / f"{LABEL}.plist").write_bytes(
        plistlib.dumps({"Label": LABEL, "ProgramArguments": ["/old/lf-hub"]})
    )
    config = home / ".localflow/config.toml"
    config.write_text("user settings")
    env["LOCALFLOW_SKIP_LAUNCHCTL"] = "1"
    result = subprocess.run(
        [BASH, str(ROOT / "install.sh"), "--uninstall"],
        check=False, env=env, text=True, capture_output=True,
    )
    assert result.returncode == 0, result.stderr
    assert not exe.exists()
    assert not backup.exists()
    assert config.read_text() == "user settings"


@pytest.mark.parametrize("value", ["typo", "", "RUST"])
def test_invalid_runtime_rejected_before_any_install(mac, value):
    _home, env = mac
    env["LOCALFLOW_RUNTIME"] = value
    result = subprocess.run(
        [BASH, str(ROOT / "install.sh")], check=False, env=env, text=True, capture_output=True
    )
    assert result.returncode == 2
    assert "Invalid LOCALFLOW_RUNTIME" in result.stderr
    assert not Path(env["CALLS"]).exists()


@pytest.mark.parametrize("value", ["typo", "", "GPUI", "hub"])
def test_invalid_ui_rejected_before_any_install(mac, value):
    # Contract C5: validated on Darwin with the Rust runtime, exit 2, nothing
    # installed (no tool, download or launchctl call).
    home, env = mac
    env["LOCALFLOW_UI"] = value
    result = subprocess.run(
        [BASH, str(ROOT / "install.sh")], check=False, env=env, text=True, capture_output=True
    )
    assert result.returncode == 2, result.stderr
    assert f"Invalid LOCALFLOW_UI: {value} (expected gpui or legacy)." in result.stderr
    calls = Path(env["CALLS"])
    assert not calls.exists() or all(
        json.loads(line)[0] == "uname" for line in calls.read_text().splitlines()
    )
    assert not (home / "Applications").exists()
    assert not (home / ".localflow").exists()


@pytest.mark.parametrize("present", [(), ("sherpa",), ("onnx",), ("sherpa", "onnx")])
def test_installer_cache_guard_reextracts_only_incomplete_sdk(tmp_path, present):
    workflow = (ROOT / ".github/workflows/installers.yml").read_text(encoding="utf-8")
    step = workflow.split("      - name: Restore complete sherpa SDK cache\n", 1)[1].split("\n      - ", 1)[0]
    script = textwrap.dedent(step.split("        run: |\n", 1)[1])
    cache = tmp_path / "rust/target/sherpa-onnx-prebuilt"
    sdk = cache / "sherpa-onnx-v2.0.1-osx-arm64-shared-lib"
    lib = sdk / "lib"
    lib.mkdir(parents=True)
    archive = cache / "sdk.tar.bz2"
    archive.touch()
    for kind, name in (("sherpa", "libsherpa-onnx-c-api.dylib"), ("onnx", "libonnxruntime.dylib")):
        if kind in present:
            (lib / name).touch()
    subprocess.run([BASH, "-eu", "-c", script], cwd=tmp_path, check=True)
    assert sdk.exists() == (len(present) == 2)
    assert archive.exists()
