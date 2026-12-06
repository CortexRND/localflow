"""Regression tests for the packaging and perf-eval audit findings.

F5 and F19 (``install.ps1``) are structural: this host has no PowerShell.
F21 drives ``scripts/run_gpui.sh`` with a stub ``cargo``. F22 checks the perf
trend's Rust/Python pairing. F23 checks that the Python install commands leave
a native (lf-rs) LocalFlow.app and its login agent alone, by lf-rs's rule.
"""

from __future__ import annotations

import os
import plistlib
import re
import shutil
import subprocess
import sys
from pathlib import Path

import click
import pytest

# Sibling test module (pytest puts tests/ on sys.path): the install.sh stub harness.
from test_installer_stubs import STUB_TOOL, Sandbox

from evals.perf import trend
from localflow import appbundle, launchagent

ROOT = Path(__file__).resolve().parents[1]
INSTALL_PS1 = ROOT / "install.ps1"
RUN_GPUI = ROOT / "scripts" / "run_gpui.sh"
BASH = shutil.which("bash") if os.name != "nt" else None

SWITCH_BACK = "To switch back to Python run: LOCALFLOW_RUNTIME=python ./install.sh"
NATIVE_APP_MESSAGE = (
    "~/Applications/LocalFlow.app is the native LocalFlow app; lf will not replace it. "
    + SWITCH_BACK
)
NATIVE_AGENT_MESSAGE = (
    "the LocalFlow login agent belongs to the native LocalFlow app; lf will not replace it. "
    + SWITCH_BACK
)


# --------------------------------------------------------------------------
# F5 / F19: install.ps1 (structural; NOT EXERCISED under PowerShell)
# --------------------------------------------------------------------------


def _ps_lines() -> list[str]:
    return INSTALL_PS1.read_text(encoding="utf-8").splitlines()


def _ps_function(name: str) -> tuple[int, list[str]]:
    """(first line index, lines) of ``function <name> { ... }`` in install.ps1."""
    lines = _ps_lines()
    start = lines.index(f"function {name} {{")
    end = lines.index("}", start)  # functions close at column 0
    return start, lines[start : end + 1]


def _at(lines: list[str], line: str, start: int = 0) -> int:
    assert line in lines[start:], f"missing line: {line!r}"
    return lines.index(line, start)


def test_invoke_checked_tolerates_native_stderr_but_checks_exit_code() -> None:
    _, body = _ps_function("Invoke-Checked")
    stripped = [line.strip() for line in body]
    call = next(i for i, line in enumerate(stripped) if line.startswith("& $FilePath @ArgumentList 2>&1"))

    # Function-local 'Continue' before the call; stderr records become text.
    assert "$ErrorActionPreference = 'Continue'" in stripped[:call]
    assert stripped[call] == '& $FilePath @ArgumentList 2>&1 | ForEach-Object { "$_" }'
    # Under 'Continue' a command that cannot start would only end its own
    # statement; it is caught and still stops the install.
    assert stripped[call - 1 : call + 2] == ["try {", "& $FilePath @ArgumentList 2>&1 | ForEach-Object { \"$_\" }", "} catch {"]
    assert stripped[call + 2].startswith('throw "$FilePath could not be run: ')
    # 'Continue' is still in force at the call: it is the function's only
    # error-action setting (PowerShell names ignore case), right before `try`.
    code = [line for line in stripped if not line.startswith("#")]
    settings = [line for line in code if re.search(r"(?i)erroraction|(?<![\w-])-ea\b", line)]
    assert settings == ["$ErrorActionPreference = 'Continue'"]
    assert stripped[call - 2 : call] == ["$ErrorActionPreference = 'Continue'", "try {"]
    # The exit code still decides, with the same throw.
    check = _at(stripped, "if ($LASTEXITCODE -ne 0) {", call)
    assert stripped[check + 1] == (
        "throw \"$FilePath $($ArgumentList -join ' ') failed with exit code $LASTEXITCODE.\""
    )
    # The script-wide preference is still 'Stop', set once, before any function.
    lines = _ps_lines()
    script_level = [line for line in lines if line.startswith("$ErrorActionPreference")]
    assert script_level == ["$ErrorActionPreference = 'Stop'"]
    assert lines.index(script_level[0]) < lines.index("function Invoke-Checked {")


def test_redirected_native_probes_run_with_continue() -> None:
    start, body = _ps_function("Invoke-Checked")
    inside_invoke = range(start, start + len(body))
    # Any redirection of the error stream or of all streams, whatever its
    # target or spacing: `2>$null`, `2> $null`, `2>&1`, `2>>log`, `*>&1`, `*> $null`.
    redirect = re.compile(r"(?<![\w$])[2*]>")
    wrapper = re.compile(r"^& \{ \$ErrorActionPreference = 'Continue'; (?P<command>.+) \}$")
    sites = [
        line.strip()
        for index, line in enumerate(_ps_lines())
        if index not in inside_invoke
        and not line.lstrip().startswith("#")
        and redirect.search(line)
    ]

    unwrapped = [site for site in sites if not wrapper.match(site)]
    assert not unwrapped, f"redirected native calls outside a 'Continue' scope: {unwrapped}"
    # The three known probes, each command and redirect unchanged.
    assert [wrapper.match(site)["command"] for site in sites] == [
        "& $GitPath -C $RepositoryPath rev-parse --verify --quiet $refObject *> $null",
        "& $candidate.Command @probeArguments 2>$null | Out-Null",
        "& $venvPython -c 'import tkinter' 2>$null",
    ]
    # Each probe's exit code is still checked right after it.
    lines = [line.strip() for line in _ps_lines()]
    for site, check in zip(
        sites,
        ("if ($LASTEXITCODE -ne 0) {", "if ($LASTEXITCODE -eq 0) {", "if ($LASTEXITCODE -ne 0) {"),
        strict=True,
    ):
        assert lines[lines.index(site) + 1] == check


def test_replace_repository_files_preserves_git_checkout() -> None:
    _, body = _ps_function("Replace-RepositoryFiles")
    removes = [i for i, line in enumerate(body) if "Remove-Item" in line]
    moves = [i for i, line in enumerate(body) if "Move-Item" in line]
    copies = [i for i, line in enumerate(body) if "Copy-Item" in line]

    # A .git FILE (linked worktree or submodule) is refused before anything changes.
    leaf_if = _at(body, "    if (Test-Path -LiteralPath (Join-Path $Destination '.git') -PathType Leaf) {")
    refuse = leaf_if + 1
    assert body[refuse] == (
        '        throw "Refusing to replace ${Destination}: its .git is a file,'
        ' so it is a linked git worktree or submodule."'
    )
    assert removes and moves and copies
    assert min(removes + moves + copies) > refuse

    # A .git directory: the whole checkout moves aside to a unique sibling.
    exists_if = _at(body, "    if (Test-Path -LiteralPath (Join-Path $Destination '.git')) {", refuse)
    else_line = _at(body, "    } else {", exists_if)
    end_if = _at(body, "    }", else_line)
    branch = "\n".join(body[exists_if:else_line])
    assert ".git-backup-" in branch and "$PID" in branch
    assert "Get-Date -Format 'yyyyMMdd-HHmmss'" in branch
    assert "while (Test-Path -LiteralPath $backup) {" in branch
    # The suffix counter grows until a name is free (else the loop never ends).
    loop = _at(body, "        while (Test-Path -LiteralPath $backup) {", exists_if)
    assert body[loop - 2 : loop + 4] == [
        "        $backup = $backupStem",
        "        $backupNumber = 1",
        "        while (Test-Path -LiteralPath $backup) {",
        "            $backupNumber++",
        '            $backup = "$backupStem-$backupNumber"',
        "        }",
    ]
    move = next(i for i in moves if "Move-Item -LiteralPath $Destination -Destination $backup" in body[i])
    assert exists_if < loop < move < else_line
    # The backup path is printed before anything moves, as install.sh does.
    backing_up = _at(body, '        Write-Host "Backing up the existing git checkout at $Destination to $backup."')
    assert exists_if < backing_up < move
    # A failed move stops the install: nothing is copied over the live checkout.
    assert body[move - 1 : move + 3] == [
        "        try {",
        "            Move-Item -LiteralPath $Destination -Destination $backup -ErrorAction Stop",
        "        } catch {",
        (
            '            throw "Could not move $Destination aside to $backup; $Destination was left unchanged.'
            ' $($_.Exception.Message)"'
        ),
    ]
    code = "\n".join(line for line in body if not line.lstrip().startswith("#"))
    assert re.findall(r"(?i)(?<![\w-])-(?:ErrorAction|EA)\s+(\S+)", code) == ["Stop"]
    assert "erroractionpreference" not in code.lower()
    assert "Move-Item -LiteralPath $backupVenv -Destination (Join-Path $Destination '.venv')" in branch

    # The old delete-everything-but-.venv pipeline runs only without .git.
    assert all(else_line < i < end_if for i in removes)
    assert body[else_line + 1 : else_line + 4] == [
        "        Get-ChildItem -LiteralPath $Destination -Force |",
        "            Where-Object { $_.Name -ne '.venv' } |",
        "            Remove-Item -Recurse -Force",
    ]

    # Announced once the new tree is in place.
    preserved = _at(body, '        Write-Host "Previous git checkout preserved at: $backup"')
    assert preserved > max(copies) > end_if


# --------------------------------------------------------------------------
# F21: scripts/run_gpui.sh
# --------------------------------------------------------------------------

CARGO_STUB = "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$ARGV_OUT\"\nexit 7\n"
GUARDED_BUILD_ARGS = '${build_args[@]+"${build_args[@]}"}'


def _assert_bash32_safe(script: Path) -> None:
    """The script expands build_args only through the guard: on bash < 4.4
    (macOS's /bin/bash is 3.2) `set -u` calls every other expansion of an empty
    array unbound, quoted or not, `[@]` or `[*]`. This host's bash 5.1 cannot
    show that by running the script, so the text is checked."""
    code = [
        line.strip()
        for line in script.read_text(encoding="utf-8").splitlines()
        if not line.lstrip().startswith("#")
    ]
    assert sum(line.count(GUARDED_BUILD_ARGS) for line in code) == 1
    others = [line for line in code if "build_args" in line.replace(GUARDED_BUILD_ARGS, "")]
    assert others == ["build_args=()", "build_args+=(--release)"], others


def _run_gpui(
    tmp_path: Path,
    run: str,
    *args: str,
    script: Path = RUN_GPUI,
    stub: str = CARGO_STUB,
    **env: str,
) -> tuple[subprocess.CompletedProcess, list[str] | None]:
    """Run run_gpui.sh with a stub ``cargo`` first on PATH; return (result, cargo argv)."""
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir(exist_ok=True)
    cargo = bin_dir / "cargo"
    cargo.write_text(stub, encoding="utf-8")
    os.chmod(cargo, 0o755)
    argv_out = tmp_path / f"cargo-argv-{run}"
    environment = {
        "PATH": f"{bin_dir}{os.pathsep}{os.environ.get('PATH', '')}",
        "HOME": str(tmp_path),
        "DISPLAY": ":0",
        "ARGV_OUT": str(argv_out),
        **env,
    }
    result = subprocess.run(
        [BASH, str(script), *args],
        env=environment,
        capture_output=True,
        text=True,
        timeout=60,
        check=False,
    )
    argv = argv_out.read_text(encoding="utf-8").splitlines() if argv_out.exists() else None
    return result, argv


@pytest.mark.skipif(BASH is None, reason="requires bash")
def test_run_gpui_uses_cargo_run(tmp_path: Path) -> None:
    manifest = f"{ROOT}/rust/lf-desktop/Cargo.toml"

    result, argv = _run_gpui(tmp_path, "debug", "--sandbox")
    assert argv == ["run", "--manifest-path", manifest, "--", "--sandbox"], result.stderr
    assert result.returncode == 7, result.stderr

    result, argv = _run_gpui(tmp_path, "release", "--sandbox", LF_DESKTOP_RELEASE="1")
    assert argv == ["run", "--manifest-path", manifest, "--release", "--", "--sandbox"], result.stderr
    assert result.returncode == 7, result.stderr

    # No arguments: the (empty) build_args array and "$@" expand to nothing.
    result, argv = _run_gpui(tmp_path, "bare")
    assert argv == ["run", "--manifest-path", manifest, "--"], result.stderr
    assert result.returncode == 7, result.stderr

    if sys.platform.startswith("linux"):
        # The graphical-session check still comes first.
        result, argv = _run_gpui(tmp_path, "headless", "--sandbox", DISPLAY="")
        assert (result.returncode, argv) == (1, None)
        assert "no DISPLAY or WAYLAND_DISPLAY" in result.stderr
    # What ran here with bash 5.1 also runs with bash 3.2.
    _assert_bash32_safe(RUN_GPUI)


@pytest.mark.skipif(BASH is None, reason="requires bash")
def test_run_gpui_honours_cargo_target_dir(tmp_path: Path) -> None:
    # A copy of the script, so a build-then-exec of a fixed target path can
    # only reach this empty tree, never a real lf-desktop binary.
    repo = tmp_path / "repo"
    (repo / "scripts").mkdir(parents=True)
    script = repo / "scripts" / "run_gpui.sh"
    shutil.copyfile(RUN_GPUI, script)
    # `cargo build` "succeeds" into CARGO_TARGET_DIR; `cargo run` exits 7.
    stub = (
        "#!/bin/sh\n"
        "printf '%s\\n' \"$@\" > \"$ARGV_OUT\"\n"
        "printf '%s\\n' \"${CARGO_TARGET_DIR-unset}\" > \"$ARGV_OUT.target\"\n"
        '[ "$1" = build ] && exit 0\n'
        "exit 7\n"
    )
    target = tmp_path / "t"

    result, argv = _run_gpui(
        tmp_path, "target", "--sandbox", script=script, stub=stub, CARGO_TARGET_DIR=str(target)
    )

    assert argv == ["run", "--manifest-path", f"{repo}/rust/lf-desktop/Cargo.toml", "--", "--sandbox"], (
        result.returncode,
        result.stderr,
    )
    assert result.returncode == 7, result.stderr
    seen = (tmp_path / "cargo-argv-target.target").read_text(encoding="utf-8").strip()
    assert seen == str(target)
    # What ran here with bash 5.1 also runs with bash 3.2.
    _assert_bash32_safe(script)


def test_run_gpui_empty_array_guard() -> None:
    text = RUN_GPUI.read_text(encoding="utf-8")

    _assert_bash32_safe(RUN_GPUI)
    assert "set -euo pipefail" in text
    assert 'exec cargo run --manifest-path "$manifest" ' + GUARDED_BUILD_ARGS + ' -- "$@"' in text
    assert "/target/" not in text


# --------------------------------------------------------------------------
# F22: perf trend pairs Rust whisper.cpp with Python faster-whisper
# --------------------------------------------------------------------------


def _index_entry(runtime: str, case: str, latency_ms: float) -> dict:
    return {
        "ts": "2026-11-02T07:00:00Z",
        "runner_label": "ubuntu-latest",
        "runtime": runtime,
        "suite": "stt",
        "case": case,
        "status": "ok",
        "metrics": {"latency_ms": {"value": latency_ms, "unit": "ms", "better": "lower"}},
    }


def test_whisper_cpp_rows_pair_with_faster_whisper() -> None:
    base = "whisper-tiny.en-cpu/clip-01"
    assert trend.case_base("whisper-cpp-tiny.en-cpu/clip-01", "rust") == base
    assert trend.case_base("faster-whisper-tiny.en-cpu/clip-01", "python") == base

    rows = trend.ratio_rows([
        _index_entry("python", "faster-whisper-tiny.en-cpu/clip-01", 100.0),
        _index_entry("rust", "whisper-cpp-tiny.en-cpu/clip-01", 150.0),
    ])

    stt = [row for row in rows if row["suite"] == "stt"]
    assert len(stt) == 1, rows
    row = stt[0]
    assert (row["case"], row["metric"]) == (base, "latency_ms")
    assert row["ratio"] == pytest.approx(1.5)
    assert row["status"] == "slower"
    assert (row["rust_case"], row["python_case"]) == (
        "whisper-cpp-tiny.en-cpu/clip-01",
        "faster-whisper-tiny.en-cpu/clip-01",
    )


def test_planned_whisper_cases_pair_across_runtimes() -> None:
    from evals.perf.suites import stt as stt_suite

    for tier in ("smoke", "nightly"):
        bases = {
            runtime: {
                trend.case_base(stt_suite.case_name(entry, "clip-01"), runtime)
                for entry in stt_suite.plan_stt_matrix(tier, runtime, "linux")
                if entry["engine"] in ("faster-whisper", "whisper-cpp")
            }
            for runtime in ("python", "rust")
        }
        assert bases["python"], tier
        assert bases["python"] == bases["rust"], tier


# --------------------------------------------------------------------------
# F23: Python install commands leave a native install alone
# --------------------------------------------------------------------------


def _tree(root: Path) -> dict[str, object]:
    """Every entry under ``root``: file bytes, or a marker for a directory."""
    if not root.exists():
        return {}
    return {
        path.relative_to(root).as_posix(): "<dir>" if path.is_dir() else path.read_bytes()
        for path in sorted(root.rglob("*"))
    }


def _native_bundle(
    app: Path, *, executable: bool = True, marker: bool = True, native_exe: str = "lf-hub"
) -> None:
    """A LocalFlow.app as scripts/build_rust_app.sh (``lf-hub``) or
    scripts/build_gpui_package.sh (``native_exe="lf-desktop"``) builds it."""
    macos = app / "Contents" / "MacOS"
    macos.mkdir(parents=True)
    name = native_exe if executable else "launcher"
    (macos / name).write_bytes(f"\xcf\xfa\xed\xfe native {native_exe}".encode())
    info = {"CFBundleIdentifier": "com.cortexrnd.localflow.app", "CFBundleExecutable": name}
    if marker:
        info["LocalFlowRuntime"] = "rust"
    (app / "Contents" / "Info.plist").write_bytes(plistlib.dumps(info))
    signature = app / "Contents" / "_CodeSignature"
    signature.mkdir()
    (signature / "CodeResources").write_bytes(b"signed")


def _native_agent_plist(plist: Path, program: Path, logs: Path) -> None:
    """The LaunchAgent scripts/macos_launchagent.sh writes for the native Hub."""
    plist.parent.mkdir(parents=True, exist_ok=True)
    plist.write_bytes((
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN"'
        ' "http://www.apple.com/DTDs/PropertyList-1.0.dtd">\n'
        '<plist version="1.0"><dict>\n'
        "<key>Label</key><string>com.cortexrnd.localflow</string>\n"
        # A macOS path even on a Windows test host: the rule matches "/Contents/MacOS/lf-hub".
        f"<key>ProgramArguments</key><array><string>{program.as_posix()}</string></array>\n"
        "<key>RunAtLoad</key><true/>\n"
        f"<key>StandardOutPath</key><string>{logs / 'agent.out.log'}</string>\n"
        "</dict></plist>\n"
    ).encode())


def test_is_native_app_rule_matches_lf_rs(tmp_path: Path) -> None:
    """The vectors of rust/lf/src/native.rs `native_app_by_marker_then_executable_then_file`."""
    app = tmp_path / "LocalFlow.app"
    assert appbundle.is_native_app(app) is False  # no bundle
    app.mkdir()
    assert appbundle.is_native_app(app) is False  # an empty bundle
    contents = app / "Contents"
    info = contents / "Info.plist"
    hub = contents / "MacOS" / "lf-hub"
    desktop = contents / "MacOS" / "lf-desktop"
    hub.parent.mkdir(parents=True)
    assert appbundle.is_native_app(app) is False
    assert appbundle.NATIVE_EXECUTABLES == ("lf-hub", "lf-desktop")

    def write(
        plist: object = None, *, raw: bytes | None = None, file: bool = False, left: Path = hub
    ) -> None:
        info.unlink(missing_ok=True)
        hub.unlink(missing_ok=True)
        desktop.unlink(missing_ok=True)
        if raw is not None:
            info.write_bytes(raw)
        elif plist is not None:
            info.write_bytes(plistlib.dumps(plist))
        if file:
            left.write_bytes(b"")

    # (CFBundleExecutable, LocalFlowRuntime, native file left) -> native
    for executable, runtime, left, native in [
        ("launcher", None, None, False),
        ("launcher", "python", None, False),
        ("launcher", "rust", None, True),
        ("lf-hub", None, None, True),
        ("lf-hub", "python", None, True),
        ("lf-desktop", None, None, True),
        ("lf-desktop", "python", None, True),
        ("lf-desktop", "rust", None, True),
        ("lf-desktop-x", None, None, False),
        ("LF-DESKTOP", None, None, False),
        # A Python bundle written over a native one, a native file left behind.
        ("launcher", None, hub, False),
        ("launcher", None, desktop, False),
        (None, None, hub, True),
        (None, None, desktop, True),
        (None, None, None, False),
    ]:
        plist = {"CFBundleIdentifier": "com.cortexrnd.localflow.app"}
        if executable is not None:
            plist["CFBundleExecutable"] = executable
        if runtime is not None:
            plist["LocalFlowRuntime"] = runtime
        write(plist, file=left is not None, left=left or hub)
        assert appbundle.is_native_app(app) is native, (executable, runtime, left)

    # A binary Info.plist (`plutil -convert binary1`) is read too.
    for runtime, native in (("python", False), ("rust", True)):
        info.write_bytes(plistlib.dumps(
            {"CFBundleExecutable": "launcher", "LocalFlowRuntime": runtime}, fmt=plistlib.FMT_BINARY
        ))
        assert appbundle.is_native_app(app) is native, runtime

    # Unreadable, garbage or non-dict Info.plist counts as empty: lf-hub decides.
    for raw in (b"not a plist", b"<?xml version='1.0'?><plist><dict><key>x</key>"):
        for file in (False, True):
            write(raw=raw, file=file)
            assert appbundle.is_native_app(app) is file, (raw, file)
    for root in (["rust"], "lf-hub", "lf-desktop"):
        for file in (False, True):
            for left in (hub, desktop):
                write(root, file=file, left=left)
                assert appbundle.is_native_app(app) is file, (root, file, left)
    # Only a str marker or executable counts; anything else falls through to lf-hub.
    for plist in ({"CFBundleExecutable": 5}, {"CFBundleExecutable": ["lf-hub"]},
                  {"LocalFlowRuntime": ["rust"], "CFBundleExecutable": b"lf-hub"}):
        for file in (False, True):
            write(plist, file=file)
            assert appbundle.is_native_app(app) is file, (plist, file)
    write({"LocalFlowRuntime": ["rust"], "CFBundleExecutable": "launcher"}, file=True)
    assert appbundle.is_native_app(app) is False

    # No Info.plist at all: a native file, or a dangling native link, decides.
    write(None)
    assert appbundle.is_native_app(app) is False
    write(None, file=True, left=desktop)
    assert appbundle.is_native_app(app) is True
    write(None, file=True)
    assert appbundle.is_native_app(app) is True
    hub.unlink()
    try:
        hub.symlink_to(tmp_path / "missing-lf-hub")
    except OSError:
        pytest.skip("symlinks are not available")
    assert appbundle.is_native_app(app) is True
    info.mkdir()  # an Info.plist that cannot be read as a file
    assert appbundle.is_native_app(app) is True


def test_is_native_agent_rule_matches_lf_rs(tmp_path: Path) -> None:
    """The vectors of rust/lf/src/native.rs `native_agent_by_program`."""
    plist = tmp_path / "com.cortexrnd.localflow.plist"
    assert launchagent.is_native_agent(plist) is False

    def heredoc(program: str) -> str:
        return (
            '<?xml version="1.0" encoding="UTF-8"?>\n<plist version="1.0"><dict>\n'
            "<key>Label</key><string>com.cortexrnd.localflow</string>\n"
            f"<key>ProgramArguments</key><array><string>{program}</string></array>\n"
            "<key>StandardOutPath</key><string>/Users/a/.localflow/agent.out.log</string>\n"
            "</dict></plist>\n"
        )

    hub = "/Users/a/Applications/LocalFlow.app/Contents/MacOS/lf-hub"
    desktop = "/Users/a/Applications/LocalFlow.app/Contents/MacOS/lf-desktop"
    assert launchagent.NATIVE_AGENT_SUFFIXES == (
        "/Contents/MacOS/lf-hub",
        "/Contents/MacOS/lf-desktop",
    )
    for xml, native in [
        (heredoc(hub), True),
        # The default GPUI app's agent: `[EXE, --background]` (C4).
        (heredoc(f"{desktop}</string><string>--background"), True),
        (heredoc(f"{desktop}-x"), False),
        (heredoc("/Users/a/bin/lf-desktop"), False),
        (launchagent.plist_content(desktop), True),
        (heredoc("/Users/a &amp; b/LocalFlow.app/Contents/MacOS/lf-hub"), True),
        (heredoc("/Users/a/LocalFlow.app/Contents/MacOS/lf-hub &lt;x&gt;"), False),
        (heredoc("/Users/a/.venv/bin/localflow"), False),
        (launchagent.plist_content(hub), True),
        (launchagent.plist_content("/Users/a/.venv/bin/localflow"), False),
        ("<plist><dict><key>ProgramArguments</key><array/></dict></plist>", False),
        (f"<plist><dict><key>ProgramArguments</key><string>{hub}</string></dict></plist>", False),
        ("<plist><dict><key>ProgramArguments</key><array><integer>1</integer></array></dict></plist>", False),
        (f"<plist><array><string>{hub}</string></array></plist>", False),
        ("not a plist", False),
    ]:
        plist.write_text(xml, encoding="utf-8")
        assert launchagent.is_native_agent(plist) is native, xml
    for program, native in ((hub, True), (desktop, True), ("/Users/a/.venv/bin/localflow", False)):
        plist.write_bytes(plistlib.dumps(
            {"Label": "com.cortexrnd.localflow", "ProgramArguments": [program]}, fmt=plistlib.FMT_BINARY
        ))
        assert launchagent.is_native_agent(plist) is native, program


def _install_error(**kwargs: object) -> click.ClickException | None:
    """The click error ``install_app`` raised, or None when it installed."""
    try:
        appbundle.install_app(**kwargs)
    except click.ClickException as exc:
        return exc
    return None


def test_install_app_refuses_native_bundle(tmp_path: Path) -> None:
    # dest_dir is explicit: its default is bound when appbundle is imported.
    apps = tmp_path / "Applications"
    native = apps / appbundle.MAIN_APP_NAME
    _native_bundle(native)
    before = _tree(apps)

    error = _install_error(
        dest_dir=apps,
        python="/usr/bin/python3",
        name=appbundle.MAIN_APP_NAME,
        bundle_id=appbundle.MAIN_BUNDLE_ID,
        module=appbundle.MAIN_MODULE,
        icon=True,
        full_plist=True,
    )
    assert _tree(apps) == before, "the native LocalFlow.app was rewritten"
    assert not (native / "Contents" / "MacOS" / "launcher").exists()
    assert type(error) is appbundle.NativeInstallError
    assert str(error) == appbundle.NATIVE_APP == NATIVE_APP_MESSAGE
    assert error.exit_code == 1

    # `setup install-app` writes the Setup app first: it is refused too.
    error = _install_error(
        dest_dir=apps,
        python="/usr/bin/python3",
        name="LocalFlow Setup.app",
        bundle_id="com.cortexrnd.localflow.setup",
        module="localflow.setup_window",
    )
    assert type(error) is appbundle.NativeInstallError
    assert _tree(apps) == before
    assert not (apps / "LocalFlow Setup.app").exists()

    # Hot Phrases is not guarded (as in lf-rs) and leaves the native app alone.
    phrases = appbundle.install_app(dest_dir=apps, python="/usr/bin/python3")
    assert phrases == apps / appbundle.APP_NAME
    assert (phrases / "Contents" / "MacOS" / "launcher").is_file()
    assert _tree(native) == {
        key.removeprefix(f"{appbundle.MAIN_APP_NAME}/"): value
        for key, value in before.items()
        if key.startswith(f"{appbundle.MAIN_APP_NAME}/")
    }

    # Over a Python bundle, also one with an lf-hub or lf-desktop left behind, both install.
    for left in ("lf-hub", "lf-desktop"):
        python_apps = tmp_path / f"python-apps-{left}"
        for leftover in (False, True):
            for name in ("LocalFlow Setup.app", appbundle.MAIN_APP_NAME):
                bundle = appbundle.install_app(dest_dir=python_apps, python="/usr/bin/python3", name=name)
                assert (bundle / "Contents" / "MacOS" / "launcher").is_file()
            if not leftover:
                (python_apps / appbundle.MAIN_APP_NAME / "Contents" / "MacOS" / left).write_bytes(b"old")


@pytest.mark.parametrize("marker", [True, False], ids=["marker", "executable-only"])
def test_install_app_refuses_the_default_gpui_bundle(tmp_path: Path, marker: bool) -> None:
    """The default macOS app (`lf-desktop`, C2) is native to `setup install-app` too."""
    apps = tmp_path / "Applications"
    _native_bundle(apps / appbundle.MAIN_APP_NAME, marker=marker, native_exe="lf-desktop")
    before = _tree(apps)
    for name, bundle_id, module in (
        ("LocalFlow Setup.app", "com.cortexrnd.localflow.setup", "localflow.setup_window"),
        (appbundle.MAIN_APP_NAME, appbundle.MAIN_BUNDLE_ID, appbundle.MAIN_MODULE),
    ):
        error = _install_error(
            dest_dir=apps, python="/usr/bin/python3", name=name, bundle_id=bundle_id, module=module
        )
        assert type(error) is appbundle.NativeInstallError
        assert str(error) == NATIVE_APP_MESSAGE
    assert _tree(apps) == before


def test_appbundle_loads_stdlib_only_for_the_mac_installer_icon() -> None:
    """scripts/build_mac_installer.sh loads appbundle.py with a bare python3
    (no LocalFlow dependencies) to reuse its icon generator."""
    code = (
        "import importlib.util, sys\n"
        "spec = importlib.util.spec_from_file_location('lf_appbundle', sys.argv[1])\n"
        "module = importlib.util.module_from_spec(spec)\n"
        "spec.loader.exec_module(module)\n"
        "print(importlib.util.find_spec('click') is None, callable(module._make_icns),\n"
        "      callable(module.is_native_app), issubclass(module.NativeInstallError, Exception))\n"
    )
    result = subprocess.run(
        [sys.executable, "-I", "-S", "-c", code, str(ROOT / "localflow" / "appbundle.py")],
        capture_output=True,
        text=True,
        timeout=60,
        check=False,
    )
    assert result.returncode == 0, result.stderr
    assert result.stdout.split() == ["True", "True", "True", "True"]


def _lf(home: Path, *args: str, **env: str) -> subprocess.CompletedProcess:
    """Run the Python CLI with HOME (and USERPROFILE) at ``home``."""
    environment = {
        key: value
        for key, value in os.environ.items()
        if key not in ("LOCALFLOW_CONFIG", "LOCALFLOW_PLATFORM", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME")
    }
    environment.update(HOME=str(home), USERPROFILE=str(home), XDG_CONFIG_HOME=str(home / "xdg"), **env)
    return subprocess.run(
        [sys.executable, "-c", "from localflow.cli import cli; cli()", *args],
        cwd=ROOT,
        env=environment,
        capture_output=True,
        text=True,
        timeout=120,
        check=False,
    )


def test_setup_install_app_cli_refuses_native_bundle(tmp_path: Path) -> None:
    home = tmp_path / "home"
    apps = home / "Applications"
    _native_bundle(apps / "LocalFlow.app")
    before = _tree(apps)

    result = _lf(home, "setup", "install-app")

    assert result.returncode == 1, result.stdout + result.stderr
    assert (
        "Error: ~/Applications/LocalFlow.app is the native LocalFlow app; lf will not replace it."
        in result.stderr
    )
    assert f"Error: {NATIVE_APP_MESSAGE}" in result.stderr
    assert _tree(apps) == before


@pytest.mark.skipif(os.name == "nt", reason="the launchctl stub is a POSIX shell script")
def test_agent_install_cli_refuses_native_agent(tmp_path: Path) -> None:
    home = tmp_path / "home"
    stubs = tmp_path / "bin"
    stubs.mkdir()
    log = tmp_path / "launchctl.log"
    launchctl = stubs / "launchctl"
    launchctl.write_text(f'#!/bin/sh\necho "$*" >> "{log}"\nexit 0\n', encoding="utf-8")
    os.chmod(launchctl, 0o755)
    hub = home / "Applications" / "LocalFlow.app" / "Contents" / "MacOS" / "lf-hub"
    _native_agent_plist(home / "Library" / "LaunchAgents" / "com.cortexrnd.localflow.plist", hub, home / ".localflow")
    before = _tree(home / "Library")

    result = _lf(
        home,
        "agent",
        "install",
        LOCALFLOW_PLATFORM="darwin",
        PATH=f"{stubs}{os.pathsep}{os.environ.get('PATH', '')}",
    )

    output = " ".join(result.stdout.split())
    assert result.returncode == 1, output + result.stderr
    assert f"error: {NATIVE_AGENT_MESSAGE}" in output
    assert _tree(home / "Library") == before
    assert not log.exists(), log.read_text(encoding="utf-8")
    assert not (home / ".localflow").exists()


class _LaunchdTouched(AssertionError):
    pass


def _launchd_touched(*args: object, **kwargs: object) -> None:
    raise _LaunchdTouched(f"launchd or the agent logs were touched: {args!r}")


def _agent_install_error() -> BaseException | None:
    """What ``launchagent.install`` raised, or None when it installed."""
    try:
        launchagent.install("/opt/venv/bin/localflow")
    except (RuntimeError, _LaunchdTouched) as exc:
        return exc
    return None


def test_launchagent_install_refuses_native_agent_or_app(tmp_path: Path, monkeypatch) -> None:
    monkeypatch.setenv("HOME", str(tmp_path))
    monkeypatch.setenv("USERPROFILE", str(tmp_path))  # Path.home() on Windows
    for name in ("_gui_target", "_gui_domain", "trim_agent_logs"):
        monkeypatch.setattr(launchagent, name, _launchd_touched)
    monkeypatch.setattr(launchagent.subprocess, "run", _launchd_touched)
    plist = tmp_path / "Library" / "LaunchAgents" / f"{launchagent.LABEL}.plist"
    app = tmp_path / "Applications" / appbundle.MAIN_APP_NAME
    hub = app / "Contents" / "MacOS" / "lf-hub"

    # A native agent (its app removed) still owns the label.
    _native_agent_plist(plist, hub, tmp_path / ".localflow")
    agent = plist.read_bytes()
    error = _agent_install_error()
    assert plist.read_bytes() == agent, "the native login agent was rewritten"
    assert type(error) is RuntimeError
    assert str(error) == launchagent.NATIVE_AGENT == NATIVE_AGENT_MESSAGE

    # A native app with a Python agent: the agent is not replaced either.
    _native_bundle(app)
    plist.write_text(launchagent.plist_content("/opt/venv/bin/localflow"), encoding="utf-8")
    agent = plist.read_bytes()
    error = _agent_install_error()
    assert plist.read_bytes() == agent
    assert type(error) is RuntimeError and str(error) == NATIVE_AGENT_MESSAGE

    # A native app and no agent: nothing is written.
    plist.unlink()
    error = _agent_install_error()
    assert type(error) is RuntimeError and str(error) == NATIVE_AGENT_MESSAGE
    assert not plist.exists()
    assert not (tmp_path / ".localflow").exists()

    # The default GPUI app's agent and bundle (`lf-desktop`) own the label too.
    desktop = app / "Contents" / "MacOS" / "lf-desktop"
    _native_agent_plist(plist, desktop, tmp_path / ".localflow")
    agent = plist.read_bytes()
    error = _agent_install_error()
    assert plist.read_bytes() == agent
    assert type(error) is RuntimeError and str(error) == NATIVE_AGENT_MESSAGE
    plist.unlink()
    shutil.rmtree(app)
    _native_bundle(app, marker=False, native_exe="lf-desktop")
    error = _agent_install_error()
    assert type(error) is RuntimeError and str(error) == NATIVE_AGENT_MESSAGE
    assert not plist.exists()

    # Control: a Python bundle (lf-hub left behind) and a Python agent are rewritten.
    shutil.rmtree(app)
    appbundle.install_app(dest_dir=app.parent, python="/usr/bin/python3", name=appbundle.MAIN_APP_NAME)
    hub.write_bytes(b"old")
    calls = []
    monkeypatch.setattr(launchagent, "_gui_target", lambda: "gui/501/com.cortexrnd.localflow")
    monkeypatch.setattr(launchagent, "_gui_domain", lambda: "gui/501")
    monkeypatch.setattr(launchagent, "trim_agent_logs", list)
    monkeypatch.setattr(
        launchagent.subprocess,
        "run",
        lambda argv, **kwargs: calls.append(argv) or subprocess.CompletedProcess(argv, 0, "", ""),
    )
    assert launchagent.install("/opt/venv/bin/localflow") == plist
    assert plistlib.loads(plist.read_bytes())["ProgramArguments"] == ["/opt/venv/bin/localflow"]
    assert [argv[1] for argv in calls] == ["bootout", "bootstrap"]


@pytest.mark.parametrize(
    "args",
    [
        ["setup", "--cli", "--yes", "--stt", "fw-tiny", "--llm", "none"],
        ["setup", "--cli", "--stt", "fw-tiny", "--llm", "none"],
    ],
    ids=["yes", "interactive"],
)
def test_cli_setup_refuses_cleanly_when_the_native_app_owns_the_agent(
    tmp_path: Path, monkeypatch, args: list[str]
) -> None:
    """`lf setup --cli` on macOS, set up before, with the native login agent
    running: `apply` saves the choices, then the agent install is refused."""
    from click.testing import CliRunner

    from localflow import cli as cli_module
    from localflow import setup_flow
    from localflow.config import Config
    from localflow.models import HardwareInfo

    monkeypatch.setenv("HOME", str(tmp_path))
    monkeypatch.setenv("USERPROFILE", str(tmp_path))  # Path.home() on Windows
    plist = tmp_path / "Library" / "LaunchAgents" / f"{launchagent.LABEL}.plist"
    hub = tmp_path / "Applications" / appbundle.MAIN_APP_NAME / "Contents" / "MacOS" / "lf-hub"
    _native_agent_plist(plist, hub, tmp_path / ".localflow")
    agent = plist.read_bytes()
    config = Config(setup_version=1)
    monkeypatch.setattr(cli_module, "load_config", lambda: config)
    monkeypatch.setattr(setup_flow, "load_config", lambda: config)
    monkeypatch.setattr(setup_flow, "save_config", lambda _config: tmp_path / "config.toml")
    monkeypatch.setattr(setup_flow.platform, "system", lambda: "Darwin")
    monkeypatch.setattr(
        "localflow.models.detect_hardware", lambda: HardwareInfo("Darwin", "arm64", 16, True, 50)
    )
    monkeypatch.setattr("localflow.models.is_stt_downloaded", lambda _model: True)
    monkeypatch.setattr("localflow.launchagent.status", lambda: f"running ({launchagent.LABEL})")
    monkeypatch.setattr("localflow.audio.list_input_devices", list)
    monkeypatch.setattr("localflow.setup_flow.run_checks", lambda _config: [])
    monkeypatch.setattr(cli_module.click, "prompt", lambda _text, default=None, **_kw: default)
    monkeypatch.setattr(cli_module.click, "confirm", lambda _text, default=False, **_kw: default)
    for name in ("_gui_target", "_gui_domain", "trim_agent_logs"):
        monkeypatch.setattr(launchagent, name, _launchd_touched)
    monkeypatch.setattr(launchagent.subprocess, "run", _launchd_touched)

    result = CliRunner().invoke(cli_module.cli, args)

    # click's own error, as `setup install-app` gives: no traceback.
    assert isinstance(result.exception, SystemExit), result.exc_info
    assert result.exit_code == 1, result.output
    assert result.stderr == f"Error: {NATIVE_AGENT_MESSAGE}\n"
    assert "setup saved" not in result.output
    assert plist.read_bytes() == agent, "the native login agent was rewritten"


# --------------------------------------------------------------------------
# F23 and install.sh: switching back to Python replaces what lf refuses
# --------------------------------------------------------------------------

# Appended to the harness's stub tool, whose venv tools only record calls: the
# venv's python answers install.sh's native-app probe with the real
# localflow.appbundle, `lf setup install-app` is the real CLI (it refuses a
# native bundle), and plutil reads a key as on macOS (install.sh's former check).
REAL_LF_TOOLS = '''
if name == "plutil":
    import plistlib
    try:
        print(plistlib.loads(Path(args[-1]).read_bytes())[args[1]])
    except Exception:
        sys.exit(1)
elif name == "venv-python" and args[:1] == ["-c"] and "LocalFlowRuntime" in args[1]:
    if os.environ.get("STUB_PROBE_FAIL"):
        print("Traceback (most recent call last): stubbed probe failure", file=sys.stderr)
        sys.exit(1)
    os.environ["PYTHONPATH"] = REPO
    os.execv(PY, [PY, *args])
elif name == "venv-lf" and args[:2] == ["setup", "install-app"]:
    os.environ["PYTHONPATH"] = REPO
    os.execv(PY, [PY, "-c", "import sys, types; sys.modules['sounddevice']=types.ModuleType('sounddevice'); from localflow.cli import cli; cli()", *args])
'''


@pytest.mark.skipif(BASH is None, reason="requires bash")
@pytest.mark.parametrize(
    "shape", ["native", "marker-only", "lf-hub-executable", "lf-hub-no-info-plist", "python"]
)
def test_install_sh_python_runtime_replaces_any_app_lf_refuses(tmp_path: Path, shape: str) -> None:
    """`LOCALFLOW_RUNTIME=python ./install.sh` on macOS (the remedy NATIVE_APP
    names) deletes exactly the LocalFlow.app `lf setup install-app` refuses."""
    sandbox = Sandbox(tmp_path)
    sandbox.stub_tool.write_text(
        f"{STUB_TOOL}\nREPO = {str(ROOT)!r}\n{REAL_LF_TOOLS}", encoding="utf-8"
    )
    sandbox.add("plutil")
    apps = sandbox.home / "Applications"
    app = apps / appbundle.MAIN_APP_NAME
    hub = app / "Contents" / "MacOS" / "lf-hub"
    if shape == "python":  # a Python bundle written over a native one
        appbundle.install_app(dest_dir=apps, python="/usr/bin/python3", name=appbundle.MAIN_APP_NAME)
        hub.write_bytes(b"left behind")
    else:
        _native_bundle(app, executable=shape != "marker-only", marker=shape in ("native", "marker-only"))
        if shape == "lf-hub-no-info-plist":
            (app / "Contents" / "Info.plist").unlink()
    assert appbundle.is_native_app(app) is (shape != "python")

    result = sandbox.run()

    assert result.returncode == 0, result.stdout + result.stderr
    info = plistlib.loads((app / "Contents" / "Info.plist").read_bytes())
    assert (info["CFBundleExecutable"], info.get("LocalFlowRuntime")) == ("launcher", None)
    assert "-m localflow.main_app" in (app / "Contents" / "MacOS" / "launcher").read_text()
    assert (apps / "LocalFlow Setup.app" / "Contents" / "MacOS" / "launcher").is_file()
    # A native bundle went whole (binaries, signature); a Python one was rewritten in place.
    assert not (app / "Contents" / "_CodeSignature").exists()
    assert hub.exists() is (shape == "python")
    # One decision, asked of this install's Python before `lf setup install-app`.
    calls = sandbox.calls()
    probes = [call for call in calls if call.startswith("venv-python -c ") and "LocalFlowRuntime" in call]
    assert len(probes) == 1 and probes[0].endswith(f" {app}"), probes
    assert calls.index(probes[0]) < calls.index("venv-lf setup install-app")
    assert not [call for call in calls if call.startswith("plutil ")]


@pytest.mark.skipif(BASH is None, reason="requires bash")
@pytest.mark.parametrize("native", [True, False], ids=["native", "python"])
def test_install_sh_python_switch_back_stops_the_native_app_before_loading_python(
    tmp_path: Path, native: bool
) -> None:
    """The native app (holding the dictation lock) is stopped before
    `restore-python` loads the Python agent: a Python started while the lock
    is still held exits at once, and launchd does not restart a clean exit.
    The bundle is deleted only after both."""
    sandbox = Sandbox(tmp_path)
    sandbox.stub_tool.write_text(
        f"{STUB_TOOL}\nREPO = {str(ROOT)!r}\n{REAL_LF_TOOLS}", encoding="utf-8"
    )
    src = tmp_path / "src-v1" / "localflow-main"
    helper = src / "scripts" / "macos_launchagent.sh"
    helper.parent.mkdir(parents=True)
    # Records each call and whether the app bundle still existed then.
    helper.write_text(
        '#!/bin/bash\n'
        'state=gone; [[ -d "$HOME/Applications/LocalFlow.app" ]] && state=present\n'
        'echo "helper $1 app-$state" >> "$STUB_LOG"\n'
    )
    sandbox.make_tarball("v1")
    (sandbox.tools / "bash").symlink_to(BASH)  # install.sh runs the helper with bash
    apps = sandbox.home / "Applications"
    app = apps / appbundle.MAIN_APP_NAME
    if native:
        _native_bundle(app, native_exe="lf-desktop")
    else:
        appbundle.install_app(dest_dir=apps, python="/usr/bin/python3", name=appbundle.MAIN_APP_NAME)

    result = sandbox.run()

    assert result.returncode == 0, result.stdout + result.stderr
    helper_calls = [call for call in sandbox.calls() if call.startswith("helper ")]
    if native:
        assert helper_calls == ["helper stop-app app-present", "helper restore-python app-present"]
    else:
        assert helper_calls == ["helper restore-python app-present"]
    info = plistlib.loads((app / "Contents" / "Info.plist").read_bytes())
    assert info["CFBundleExecutable"] == "launcher"


@pytest.mark.skipif(BASH is None, reason="requires bash")
def test_install_sh_python_switch_back_to_an_old_ref_uses_the_live_apps_helper(tmp_path: Path) -> None:
    """LOCALFLOW_REF=<pre-v0.2.6>: that release's helper has no stop-app and
    its restore-python recognises only an lf-hub agent, so an lf-desktop
    agent would be left pointing at the deleted app. The live app's newer
    helper stops the app and restores the Python agent instead."""
    sandbox = Sandbox(tmp_path)
    sandbox.stub_tool.write_text(
        f"{STUB_TOOL}\nREPO = {str(ROOT)!r}\n{REAL_LF_TOOLS}", encoding="utf-8"
    )
    src = tmp_path / "src-v1" / "localflow-main"
    old_helper = src / "scripts" / "macos_launchagent.sh"
    old_helper.parent.mkdir(parents=True)
    old_helper.write_text(
        '#!/bin/bash\n'
        'case "${1:-}" in\n'
        '    restore-python|install-rust|restart-rust|disable-autostart|uninstall) echo "old-helper $1" >> "$STUB_LOG" ;;\n'
        '    *) exit 2 ;;\n'
        'esac\n'
    )
    sandbox.make_tarball("v1")
    (sandbox.tools / "bash").symlink_to(BASH)
    grep = shutil.which("grep")
    assert grep is not None
    (sandbox.tools / "grep").symlink_to(grep)  # tells the helpers apart
    apps = sandbox.home / "Applications"
    app = apps / appbundle.MAIN_APP_NAME
    _native_bundle(app, native_exe="lf-desktop")
    new_helper = app / "Contents" / "Resources" / "macos_launchagent.sh"
    new_helper.parent.mkdir(parents=True)
    new_helper.write_text(
        '#!/bin/bash\n'
        'state=gone; [[ -d "$HOME/Applications/LocalFlow.app" ]] && state=present\n'
        'case "${1:-}" in\n'
        '    stop-app) echo "new-helper stop-app app-$state" >> "$STUB_LOG" ;;\n'
        '    restore-python) echo "new-helper restore-python app-$state" >> "$STUB_LOG" ;;\n'
        'esac\n'
    )

    result = sandbox.run()

    assert result.returncode == 0, result.stdout + result.stderr
    helper_calls = [call for call in sandbox.calls() if "-helper " in call]
    assert helper_calls == ["new-helper stop-app app-present", "new-helper restore-python app-present"]
    info = plistlib.loads((app / "Contents" / "Info.plist").read_bytes())
    assert info["CFBundleExecutable"] == "launcher"


@pytest.mark.skipif(BASH is None, reason="requires bash")
@pytest.mark.parametrize("native", [True, False], ids=["native", "python"])
def test_install_sh_deletes_nothing_when_the_native_probe_fails(tmp_path: Path, native: bool) -> None:
    """A probe that crashes answers nothing: under `set -euo pipefail` the
    install goes on to `lf setup install-app`, and nothing was deleted."""
    sandbox = Sandbox(tmp_path)
    sandbox.stub_tool.write_text(
        f"{STUB_TOOL}\nREPO = {str(ROOT)!r}\n{REAL_LF_TOOLS}", encoding="utf-8"
    )
    apps = sandbox.home / "Applications"
    app = apps / appbundle.MAIN_APP_NAME
    if native:
        _native_bundle(app)
    else:
        appbundle.install_app(dest_dir=apps, python="/usr/bin/python3", name=appbundle.MAIN_APP_NAME)
    (app / "Contents" / "MacOS" / "keep").write_bytes(b"kept")
    before = _tree(app)

    result = sandbox.run(env={"STUB_PROBE_FAIL": "1"})

    assert "venv-lf setup install-app" in sandbox.calls(), result.stderr
    assert (app / "Contents" / "MacOS" / "keep").read_bytes() == b"kept"
    if native:  # lf then refuses the native app it was not asked to delete
        assert result.returncode == 1
        assert f"Error: {NATIVE_APP_MESSAGE}" in result.stderr
        assert _tree(app) == before
    else:  # and rewrites a Python one in place
        assert result.returncode == 0, result.stderr
