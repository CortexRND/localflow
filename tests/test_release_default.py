"""Release pins and isolated, network-free macOS prerequisite provisioning."""

import hashlib
import io
import os
import re
import shutil
import subprocess
import tarfile
import textwrap
import tomllib
import zipfile
from pathlib import Path

import pytest

from localflow import appbundle

ROOT = Path(__file__).resolve().parents[1]
BASH = shutil.which("bash") if os.name != "nt" else None


def test_release_versions_and_installer_hashes_are_consistent():
    version = tomllib.loads((ROOT / "pyproject.toml").read_text(encoding="utf-8"))["project"]["version"]
    assert version == "0.2.6"
    assert f'LOCALFLOW_RELEASE="v{version}"' in (ROOT / "install.sh").read_text(encoding="utf-8")
    assert f"$LocalflowRelease = 'v{version}'" in (ROOT / "install.ps1").read_text(encoding="utf-8")
    cmd = (ROOT / "packaging/windows/Install LocalFlow.cmd").read_bytes()
    assert f'set "LF_REF=v{version}"\r\n'.encode() in cmd
    assert b"\n" not in cmd.replace(b"\r\n", b""), "Install LocalFlow.cmd must keep CRLF line endings"
    assert tomllib.loads((ROOT / "rust/Cargo.toml").read_text(encoding="utf-8"))["workspace"]["package"]["version"] == version
    # The default macOS app archive (LocalFlow-<ver>-macos-<arch>.tar.gz) is
    # named after lf-desktop's version, and install.sh downloads it by
    # LOCALFLOW_VERSION: the two must agree (contract C1).
    assert tomllib.loads((ROOT / "rust/lf-desktop/Cargo.toml").read_text(encoding="utf-8"))["package"]["version"] == version
    assert f"<string>{version}</string>" in (ROOT / "scripts/build_mac_installer.sh").read_text(encoding="utf-8")
    readme = (ROOT / "README.md").read_text(encoding="utf-8")
    for filename in ("install.sh", "install.ps1"):
        assert f"/v{version}/{filename}" in readme
    assert f"pinned to release `v{version}`" in readme
    assert f"`localflow-{version}.tar.gz`" in readme and f"`localflow-{version}.zip`" in readme


def test_python_package_metadata_and_lock_share_the_release_version(monkeypatch: pytest.MonkeyPatch):
    version = _release_version()
    assert appbundle._PLIST["CFBundleShortVersionString"] == version

    def missing_metadata(_name: str) -> str:
        raise appbundle.metadata.PackageNotFoundError("localflow")

    monkeypatch.setattr(appbundle.metadata, "version", missing_metadata)
    assert appbundle._version() == version
    lock = tomllib.loads((ROOT / "uv.lock").read_text(encoding="utf-8"))
    local = [p for p in lock["package"] if p["name"] == "localflow"]
    assert len(local) == 1 and local[0]["source"] == {"editable": "."}
    assert local[0]["version"] == version


def test_rust_workspace_crates_share_the_release_version():
    version = tomllib.loads((ROOT / "pyproject.toml").read_text(encoding="utf-8"))["project"]["version"]
    workspace = tomllib.loads((ROOT / "rust/Cargo.toml").read_text(encoding="utf-8"))
    local = set()
    for member in workspace["workspace"]["members"]:
        package = tomllib.loads((ROOT / "rust" / member / "Cargo.toml").read_text(encoding="utf-8"))["package"]
        assert package["version"] in ({"workspace": True}, version), member
        local.add(package["name"])
    lock = tomllib.loads((ROOT / "rust/Cargo.lock").read_text(encoding="utf-8"))
    locked = {p["name"]: p["version"] for p in lock["package"] if p["name"] in local and "source" not in p}
    assert locked == {name: version for name in local}


def _release_version() -> str:
    return tomllib.loads((ROOT / "pyproject.toml").read_text(encoding="utf-8"))["project"]["version"]


def _branch_installer_sha256(filename: str) -> str:
    # The release is not published while it is being prepared, so README digests
    # are the SHA-256 of this branch's installer bytes (pinned to LF endings by
    # .gitattributes); these are what the tag will publish. Regenerate the README
    # digests after every installer change, before tagging (docs/releasing.md).
    return hashlib.sha256((ROOT / filename).read_bytes()).hexdigest()


def test_install_sh_pins_no_release_commit():
    # The release tag lands on a merge commit containing install.sh, so its hash
    # cannot be embedded; default installs trust the checksummed archive instead.
    script = (ROOT / "install.sh").read_text(encoding="utf-8")
    assert "LOCALFLOW_RELEASE_COMMIT" not in script
    assert "require_release_commit" not in script
    assert not re.search(r"\b[0-9a-f]{40}\b", script)
    readme = (ROOT / "README.md").read_text(encoding="utf-8")
    assert "pinned release commit" not in readme


# Number of README one-liners expected per installer (install.sh has a plain
# and a --with-ollama variant).
README_INSTALLER_COMMANDS = {"install.sh": 2, "install.ps1": 1}


def test_readme_installer_one_liners_pin_branch_installer_digests():
    readme = (ROOT / "README.md").read_text(encoding="utf-8")
    release = f"v{_release_version()}"
    url_re = re.compile(
        r"https://raw\.githubusercontent\.com/CortexRND/localflow/(?P<tag>[^/\s]+)/(?P<file>install\.(?:sh|ps1))\b"
    )
    digest_re = re.compile(r"\b[0-9a-fA-F]{64}\b")
    seen = {name: 0 for name in README_INSTALLER_COMMANDS}
    for lineno, line in enumerate(readme.splitlines(), 1):
        urls = list(url_re.finditer(line))
        if not urls:
            continue
        assert len(urls) == 1, f"README:{lineno}: expected one installer URL per command"
        tag, filename = urls[0]["tag"], urls[0]["file"]
        assert tag == release, f"README:{lineno}: installer URL must use the current release {release}, not {tag}"
        digests = [d.lower() for d in digest_re.findall(line)]
        assert digests == [_branch_installer_sha256(filename)], (
            f"README:{lineno}: {tag}/{filename} must be paired on the same line with the SHA-256 of this "
            f"branch's {filename}; regenerate it after installer changes (docs/releasing.md)"
        )
        seen[filename] += 1
    assert seen == README_INSTALLER_COMMANDS


def test_python_switch_back_example_requires_explicit_runtime():
    readme = (ROOT / "rust/README.md").read_text(encoding="utf-8")
    example = readme.split("To switch back:", 1)[1].split("If the active agent", 1)[0]
    assert "LOCALFLOW_RUNTIME=python ./install.sh --no-launch" in example
    assert "omit LOCALFLOW_RUNTIME" not in example


def _workflow_job(job: str) -> str:
    """Return the text of one top-level job in mac-installer.yml."""
    workflow = (ROOT / ".github/workflows/mac-installer.yml").read_text(encoding="utf-8")
    body = workflow.split(f"\n  {job}:\n", 1)[1]
    return re.split(r"\n  [A-Za-z0-9_-]+:\n", body, maxsplit=1)[0]


def test_tag_workflow_publishes_complete_release_and_checksums():
    workflow = (ROOT / ".github/workflows/mac-installer.yml").read_text(encoding="utf-8")
    assert "tags:" in workflow and "'v*'" in workflow
    # The DMG build uploads nothing; one tag-only release job publishes after
    # the installer and every native package leg succeeded.
    build = _workflow_job("build")
    assert "gh release" not in build and "Upload to release" not in build
    release = _workflow_job("release")
    assert "needs: [build, gpui-package]" in release
    # A tag PUSH only: a manual run on a tag must never publish (it has the
    # same github.ref), and only this job holds a write token.
    assert "if: github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v')" in release
    assert "permissions:\n      contents: write" in release
    top = workflow.split("\njobs:\n", 1)[0]
    assert "permissions:\n  contents: read" in top and "contents: write" not in top
    assert "contents: write" not in build
    assert "- name: Upload to release" in release
    step = _workflow_step_run("Upload to release")
    assert 'scripts/release-assets.sh "$GITHUB_REF_NAME"' in step
    assert 'cp dist/LocalFlow-Installer.dmg dist/release/LocalFlow-Installer.dmg' in step
    # GitHub publishes "Install LocalFlow.cmd" as "Install.LocalFlow.cmd"; the
    # checksum must name the uploaded asset, not the local spaced file.
    assert 'cp "packaging/windows/Install LocalFlow.cmd" dist/release/Install.LocalFlow.cmd' in step
    assert 'shasum -a 256 LocalFlow-Installer.dmg Install.LocalFlow.cmd >> SHA256SUMS' in step
    assert '"Install LocalFlow.cmd" >> SHA256SUMS' not in workflow
    # The default macOS app archives join install.sh's one trust file (C7).
    assert 'bash scripts/mac_app_assets.sh "$GITHUB_REF_NAME" dist/mac-app-artifacts dist/mac-app-release' in step
    assert '"LocalFlow-$version-macos-arm64.tar.gz" "LocalFlow-$version-macos-x86_64.tar.gz" >> SHA256SUMS' in step
    assert 'shasum -a 256 -c SHA256SUMS' in step
    assert 'scripts/gpui_preview_assets.sh "$GITHUB_REF_NAME"' in step
    # Draft first, one upload of everything, publish last.
    assert 'gh release create "$GITHUB_REF_NAME" --verify-tag --generate-notes --draft' in step
    assert 'gh release upload "$GITHUB_REF_NAME" dist/release/* --clobber' in step
    assert step.rstrip().endswith('gh release edit "$GITHUB_REF_NAME" --draft=false')
    assert (ROOT / "packaging/windows/Install LocalFlow.cmd").is_file()


def _workflow_step_run(step_name: str) -> str:
    """Return the dedented `run: |` script of a step in mac-installer.yml."""
    lines = (ROOT / ".github/workflows/mac-installer.yml").read_text(encoding="utf-8").splitlines()
    indent = lambda line: len(line) - len(line.lstrip())
    start = next(i for i, line in enumerate(lines) if line.strip() == f"- name: {step_name}")
    step_indent = indent(lines[start])
    body: list[str] = []
    run_indent = None
    for line in lines[start + 1:]:
        if line.strip() and indent(line) <= step_indent:
            break
        if run_indent is None:
            if line.strip() == "run: |":
                run_indent = indent(line)
            continue
        if line.strip() and indent(line) <= run_indent:
            break
        body.append(line)
    assert body, f"step {step_name!r} has no run script"
    block_indent = min(indent(line) for line in body if line.strip())
    return "\n".join(line[block_indent:] for line in body) + "\n"


def _write_stub(path: Path, body: str) -> None:
    path.write_text(f"#!/bin/bash\n{body}\n", encoding="utf-8")
    path.chmod(0o755)


MAC_APP_ARCHES = ("arm64", "x86_64")


def _sha256_sidecar(archive: Path) -> None:
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    Path(f"{archive}.sha256").write_text(f"{digest}  {archive.name}\n", encoding="utf-8")


def _tar_gz(path: Path, members: dict[str, bytes]) -> None:
    with tarfile.open(path, "w:gz") as archive:
        dirs = sorted({"/".join(name.split("/")[:i]) for name in members for i in range(1, name.count("/") + 1)})
        for directory in dirs:
            info = tarfile.TarInfo(directory)
            info.type, info.mode = tarfile.DIRTYPE, 0o755
            archive.addfile(info)
        for name, data in members.items():
            info = tarfile.TarInfo(name)
            info.size, info.mode = len(data), 0o755
            archive.addfile(info, io.BytesIO(data))


def _write_package_artifacts(dist: Path, version: str, fault: str | None) -> None:
    """What download-artifact writes for gpui-package.yml's legs (contract C7)."""
    for arch in MAC_APP_ARCHES:
        if fault == "missing-app" and arch == "x86_64":
            continue
        folder = dist / "mac-app-artifacts" / f"localflow-app-macos-{arch}"
        folder.mkdir(parents=True)
        archive = folder / f"LocalFlow-{version}-macos-{arch}.tar.gz"
        _tar_gz(archive, {
            "LocalFlow.app/Contents/Info.plist": b"<plist/>",
            "LocalFlow.app/Contents/MacOS/lf-desktop": f"lf-desktop {arch}".encode(),
        })
        _sha256_sidecar(archive)
        if fault == "tampered-app" and arch == "arm64":
            archive.write_bytes(archive.read_bytes() + b"x")
    previews = dist / "gpui-preview-artifacts"
    linux = previews / "gpui-preview-linux-x86_64"
    linux.mkdir(parents=True)
    _tar_gz(linux / f"LocalFlow-Preview-{version}-linux-x86_64.tar.gz", {"localflow-preview/bin/lf-desktop": b"linux"})
    _sha256_sidecar(linux / f"LocalFlow-Preview-{version}-linux-x86_64.tar.gz")
    windows = previews / "gpui-preview-windows-x86_64"
    windows.mkdir(parents=True)
    with zipfile.ZipFile(windows / f"LocalFlow-Preview-{version}-windows-x86_64.zip", "w") as archive:
        archive.writestr("LocalFlow Preview/lf-desktop.exe", "windows")
    _sha256_sidecar(windows / f"LocalFlow-Preview-{version}-windows-x86_64.zip")


def _run_release_publisher(tmp_path: Path, fault: str | None = None):
    """Run the workflow's upload step against stubbed release-assets.sh and gh."""
    version = _release_version()
    tag = f"v{version}"
    work = tmp_path / "work"
    bin_dir = tmp_path / "bin"
    (work / "scripts").mkdir(parents=True)
    (work / "packaging/windows").mkdir(parents=True)
    bin_dir.mkdir()
    gh_log = tmp_path / "gh.log"
    if shutil.which("shasum") is None:
        _write_stub(bin_dir / "shasum", '[ "$1" = -a ] && shift 2\nexec sha256sum "$@"')
    # Every gh call appends its argv (one per line) and a terminator; `release
    # view` fails so the create path is exercised. No network is touched.
    _write_stub(bin_dir / "gh", 'printf \'%s\\n\' "$@" "<<end>>" >> "$GH_LOG"\n[ "$1 $2" != "release view" ]')
    assets = textwrap.dedent(f"""\
        set -euo pipefail
        [ "$1" = {tag} ]
        mkdir -p dist/release
        printf 'tarball' > dist/release/localflow-{version}.tar.gz
        printf 'zipball' > dist/release/localflow-{version}.zip
        (cd dist/release && shasum -a 256 localflow-{version}.tar.gz localflow-{version}.zip > SHA256SUMS)
    """)
    if fault == "tampered":
        assets += f"printf 'changed' > dist/release/localflow-{version}.zip\n"
    if fault == "unlisted":
        assets += "printf 'extra' > 'dist/release/ExtraAsset.txt'\n"
    _write_stub(work / "scripts/release-assets.sh", assets)
    # The real stagers for the macOS app archives and the Linux/Windows
    # previews; they read lf-desktop's version relative to their own path.
    for script in ("mac_app_assets.sh", "gpui_preview_assets.sh"):
        shutil.copyfile(ROOT / "scripts" / script, work / "scripts" / script)
        (work / "scripts" / script).chmod(0o755)
    (work / "rust/lf-desktop").mkdir(parents=True)
    shutil.copyfile(ROOT / "rust/lf-desktop/Cargo.toml", work / "rust/lf-desktop/Cargo.toml")
    (work / "dist").mkdir()
    _write_package_artifacts(work / "dist", version, fault)
    if fault != "missing-dmg":
        (work / "dist/LocalFlow-Installer.dmg").write_bytes(b"fake dmg bytes")
    if fault != "missing-cmd":
        shutil.copyfile(ROOT / "packaging/windows/Install LocalFlow.cmd", work / "packaging/windows/Install LocalFlow.cmd")
    env = {**os.environ, "PATH": f"{bin_dir}{os.pathsep}{os.environ.get('PATH', '')}",
           "GITHUB_REF_NAME": tag, "GH_TOKEN": "unused", "GH_LOG": str(gh_log)}
    result = subprocess.run([BASH, "--noprofile", "--norc", "-eo", "pipefail", "-c", _workflow_step_run("Upload to release")],
                            cwd=work, env=env, capture_output=True, text=True, check=False)
    calls = []
    if gh_log.exists():
        current: list[str] = []
        for arg in gh_log.read_text(encoding="utf-8").splitlines():
            if arg == "<<end>>":
                calls.append(current)
                current = []
            else:
                current.append(arg)
    return result, work, calls


@pytest.mark.skipif(BASH is None, reason="requires Bash")
def test_release_publisher_checksums_every_asset_under_its_upload_name(tmp_path):
    version = _release_version()
    result, work, calls = _run_release_publisher(tmp_path)
    assert result.returncode == 0, result.stderr
    tag = f"v{version}"
    # Draft first, then one upload of everything, then publish (last call).
    assert [c for c in calls if c[:2] == ["release", "create"]] == [
        ["release", "create", tag, "--verify-tag", "--generate-notes", "--draft"]
    ]
    uploads = [c for c in calls if c[:2] == ["release", "upload"]]
    assert len(uploads) == 1, calls
    assert calls[-1] == ["release", "edit", tag, "--draft=false"]
    kinds = [c[:2] for c in calls]
    assert kinds.index(["release", "create"]) < kinds.index(["release", "upload"]) < len(calls) - 1
    upload = uploads[0]
    assert upload[2] == tag and upload[-1] == "--clobber"
    uploaded = {Path(p).name: work / p for p in upload[3:-1]}
    # Contract C7: install.sh's one trust file covers the source archives, the
    # DMG, the Windows launcher and both macOS app archives.
    release_assets = {
        f"localflow-{version}.tar.gz", f"localflow-{version}.zip",
        "LocalFlow-Installer.dmg", "Install.LocalFlow.cmd",
        *(f"LocalFlow-{version}-macos-{arch}.tar.gz" for arch in MAC_APP_ARCHES),
    }
    preview_assets = {
        f"LocalFlow-Preview-{version}-linux-x86_64.tar.gz", f"LocalFlow-Preview-{version}-windows-x86_64.zip",
    }
    assert set(uploaded) == release_assets | preview_assets | {"SHA256SUMS", "SHA256SUMS-gpui-preview"}

    def entries(sums_file: Path) -> dict[str, str]:
        sums = {}
        for line in sums_file.read_text(encoding="utf-8").splitlines():
            digest, name = line.split(maxsplit=1)
            name = name.lstrip("*")
            assert name not in sums, f"duplicate checksum entry for {name}"
            sums[name] = digest
        return sums

    sums = entries(uploaded["SHA256SUMS"])
    assert set(sums) == release_assets
    preview_sums = entries(uploaded["SHA256SUMS-gpui-preview"])
    assert set(preview_sums) == preview_assets
    for name, digest in {**sums, **preview_sums}.items():
        assert uploaded[name].is_file(), f"{name} is checksummed but not uploaded under that name"
        assert hashlib.sha256(uploaded[name].read_bytes()).hexdigest() == digest, name
    for arch in MAC_APP_ARCHES:
        name = f"LocalFlow-{version}-macos-{arch}.tar.gz"
        built = work / "dist/mac-app-artifacts" / f"localflow-app-macos-{arch}" / name
        assert uploaded[name].read_bytes() == built.read_bytes()
    assert uploaded["Install.LocalFlow.cmd"].read_bytes() == (ROOT / "packaging/windows/Install LocalFlow.cmd").read_bytes()
    assert (work / "packaging/windows/Install LocalFlow.cmd").is_file()


@pytest.mark.skipif(BASH is None, reason="requires Bash")
@pytest.mark.parametrize("fault", ["missing-dmg", "missing-cmd", "tampered", "unlisted", "missing-app", "tampered-app"])
def test_release_publisher_fails_closed_before_upload(tmp_path, fault):
    result, _, calls = _run_release_publisher(tmp_path, fault)
    assert result.returncode != 0, result.stdout
    assert not [c for c in calls if c[:2] in (["release", "upload"], ["release", "create"], ["release", "edit"])], calls


def _local_manifest_version(manifest: Path) -> str:
    version = tomllib.loads(manifest.read_text(encoding="utf-8"))["package"]["version"]
    if version != {"workspace": True}:
        return version
    for directory in manifest.parent.parents:
        candidate = directory / "Cargo.toml"
        if candidate.is_file():
            data = tomllib.loads(candidate.read_text(encoding="utf-8"))
            if "workspace" in data:
                return data["workspace"]["package"]["version"]
    raise AssertionError(f"{manifest} inherits a version but has no workspace root")


def test_standalone_desktop_lock_matches_local_manifest_versions():
    # rust/lf-desktop is its own workspace with its own Cargo.lock, so bumping
    # rust/Cargo.toml (or any local manifest) leaves that lock stale until it is
    # refreshed (docs/releasing.md).
    desktop = ROOT / "rust/lf-desktop"
    local = {}
    for manifest in [*(ROOT / "rust").glob("*/Cargo.toml"), *(desktop / "vendor").glob("*/Cargo.toml")]:
        data = tomllib.loads(manifest.read_text(encoding="utf-8"))
        if "package" in data:
            name = data["package"]["name"]
            assert name not in local, f"duplicate local package {name}"
            local[name] = _local_manifest_version(manifest)
    manifest = tomllib.loads((desktop / "Cargo.toml").read_text(encoding="utf-8"))
    expected = {manifest["package"]["name"]}
    for table in (manifest["dependencies"], manifest["patch"]["crates-io"]):
        expected |= {name for name, spec in table.items() if isinstance(spec, dict) and "path" in spec}
    assert {"lf-desktop", "lf-core", "lf-ui", "lf-providers", "lf-audio", "xattr"} <= expected
    lock = tomllib.loads((desktop / "Cargo.lock").read_text(encoding="utf-8"))
    locked = {p["name"]: p["version"] for p in lock["package"] if "source" not in p}
    assert expected <= set(locked), f"path packages missing from rust/lf-desktop/Cargo.lock: {expected - set(locked)}"
    assert set(locked) <= set(local), f"unknown path packages in lock: {set(locked) - set(local)}"
    stale = {name: (version, local[name]) for name, version in locked.items() if version != local[name]}
    assert not stale, f"rust/lf-desktop/Cargo.lock is stale (locked, manifest): {stale}"
    # Every LocalFlow crate, including the standalone desktop app, carries the
    # release version; vendored third-party shims keep their upstream versions.
    vendored = {
        tomllib.loads(m.read_text(encoding="utf-8"))["package"]["name"]
        for m in (desktop / "vendor").glob("*/Cargo.toml")
    }
    release = _release_version()
    assert manifest["package"]["version"] == release
    off_release = {name: v for name, v in locked.items() if name not in vendored and v != release}
    assert not off_release, f"LocalFlow path packages not at {release}: {off_release}"


@pytest.mark.skipif(BASH is None, reason="requires Bash")
@pytest.mark.parametrize("system,runtime,expected", [
    ("Darwin", None, "rust"), ("Linux", None, "python"),
    ("Darwin", "python", "python"), ("Darwin", "rust", "rust"),
])
def test_platform_runtime_selection(tmp_path, system, runtime, expected):
    uname = tmp_path / "uname"
    uname.write_text(f"#!/bin/sh\necho {system}\n")
    uname.chmod(0o755)
    script = (ROOT / "install.sh").read_text(encoding="utf-8").split('\nPYTHON=""', 1)[0]
    env = {"PATH": str(tmp_path)}
    if runtime is not None:
        env["LOCALFLOW_RUNTIME"] = runtime
    result = subprocess.run([BASH, "-c", script + '\nprintf "%s" "$RUNTIME"'], env=env, capture_output=True, text=True, check=False)
    assert result.returncode == 0, result.stderr
    assert result.stdout == expected


@pytest.mark.skipif(BASH is None, reason="requires Bash")
@pytest.mark.parametrize("clt,rust,expected", [
    ("ready", "ready", None), ("install", "install", None),
    ("fail", "ready", "Could not start Xcode"),
    ("timeout", "ready", "Timed out waiting"),
    ("ready", "download-fail", "Rust installation failed"),
    ("ready", "install-fail", "Rust installation failed"),
    ("ready", "missing", "Cargo is unavailable"),
])
def test_rust_preflight_provisions_or_reports_failure(tmp_path, clt, rust, expected):
    tools = tmp_path / "bin"
    tools.mkdir()
    for name in ("sh", "mktemp", "rm", "mkdir", "chmod"):
        (tools / name).symlink_to(shutil.which(name))
    stubs = {
        "uname": "echo Darwin",
        "sleep": 'echo wait >> "$HOME/waits"',
        "cmake": "exit 0",
        "uv": "exit 99",
        "xcode-select": '''if [ "$1" = --install ]; then
echo install > "$HOME/clt-request"
[ "$CLT" != fail ] || exit 1
[ "$CLT" != install ] || echo ready > "$HOME/clt-ready"
exit 0
fi
[ "$CLT" = ready ] || [ -f "$HOME/clt-ready" ]''',
        "curl": '''[ "$RUST" != download-fail ] || exit 22
while [ "$1" != -o ]; do shift; done
printf '%s\\n' 'echo "$*" > "$HOME/rustup-args"' '[ "$RUST" != install-fail ] || exit 1' '[ "$RUST" != missing ] || exit 0' 'mkdir -p "$HOME/.cargo/bin"' 'printf "#!/bin/sh\\nexit 0\\n" > "$HOME/.cargo/bin/cargo"' 'chmod +x "$HOME/.cargo/bin/cargo"' > "$2"''',
    }
    if rust == "ready":
        stubs["cargo"] = "exit 0"
    for name, body in stubs.items():
        path = tools / name
        path.write_text(f"#!/bin/sh\n{body}\n")
        path.chmod(0o755)
    script = (ROOT / "install.sh").read_text(encoding="utf-8").split("\nSCRIPT_SOURCE=", 1)[0]
    script = script.replace(
        "for brew_dir in /opt/homebrew/bin /usr/local/bin; do",
        "for brew_dir in; do",
    )
    # Provisioning belongs to the legacy AppKit app, built on the Mac.
    env = {"PATH": str(tools), "HOME": str(tmp_path), "CLT": clt, "RUST": rust, "LOCALFLOW_UI": "legacy"}
    result = subprocess.run([BASH, "-c", script], env=env, capture_output=True, text=True, check=False)
    assert result.returncode == (1 if expected else 0), result.stderr
    if expected:
        assert expected in result.stderr
    if clt == "install":
        assert (tmp_path / "clt-request").exists()
    if rust == "install":
        assert (tmp_path / "rustup-args").read_text(encoding="utf-8").strip() == "-y --profile minimal --default-toolchain stable"
        assert (tmp_path / ".cargo/bin/cargo").exists()
    if clt == "timeout":
        assert len((tmp_path / "waits").read_text(encoding="utf-8").splitlines()) == 180


@pytest.mark.skipif(BASH is None, reason="requires Bash")
@pytest.mark.parametrize("ui", [None, "gpui"])
def test_default_macos_prefix_provisions_no_developer_tools(tmp_path, ui):
    # The default app is prebuilt and checksum-verified, so the macOS prefix of
    # install.sh (before the source install) calls none of the Command Line
    # Tools, Rust, CMake or a download; every one of them would fail here.
    tools = tmp_path / "bin"
    tools.mkdir()
    for name in ("sh", "mktemp", "rm", "mkdir", "chmod"):
        (tools / name).symlink_to(shutil.which(name))
    stubs = {"uname": "echo Darwin"}
    for name in ("xcode-select", "cargo", "cmake", "curl", "brew", "rustup", "sleep"):
        stubs[name] = f'echo {name} >> "$HOME/called"\nexit 1'
    for name, body in stubs.items():
        path = tools / name
        path.write_text(f"#!/bin/sh\n{body}\n")
        path.chmod(0o755)
    script = (ROOT / "install.sh").read_text(encoding="utf-8").split("\nSCRIPT_SOURCE=", 1)[0]
    script = script.replace("for brew_dir in /opt/homebrew/bin /usr/local/bin; do", "for brew_dir in; do")
    env = {"PATH": str(tools), "HOME": str(tmp_path)}
    if ui is not None:
        env["LOCALFLOW_UI"] = ui
    result = subprocess.run([BASH, "-c", script], env=env, capture_output=True, text=True, check=False)
    assert result.returncode == 0, result.stderr
    assert not (tmp_path / "called").exists(), (tmp_path / "called").read_text()
