import sys as _sys
from pathlib import Path as _Path
for _p in (str(_Path(__file__).resolve().parent), str(_Path(__file__).resolve().parents[1])):
    if _p not in _sys.path:
        _sys.path.insert(0, _p)
import _unit
import struct
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def test_committed_icon_has_png_source_and_multiple_icns_sizes() -> None:
    source = (ROOT / "packaging/macos/LocalFlow.png").read_bytes()
    assert source[:8] == b"\x89PNG\r\n\x1a\n"
    assert struct.unpack(">II", source[16:24]) == (1024, 1024)
    icon = (ROOT / "packaging/macos/LocalFlow.icns").read_bytes()
    assert icon[:4] == b"icns"
    assert struct.unpack(">I", icon[4:8])[0] == len(icon)
    chunks = set()
    offset = 8
    while offset < len(icon):
        kind, length = struct.unpack(">4sI", icon[offset:offset + 8])
        assert length > 8
        assert offset + length <= len(icon)
        chunks.add(kind)
        offset += length
    assert offset == len(icon)
    assert {b"icp4", b"icp5", b"icp6", b"ic07", b"ic08", b"ic09", b"ic10"} <= chunks


def test_piped_installer_home_is_defined_at_step_scope() -> None:
    workflow = (ROOT / ".github" / "workflows" / "installers.yml").read_text(
        encoding="utf-8"
    )
    piped_job = workflow.split("\n  piped:\n", 1)[1]
    job_env = piped_job.split("\n    env:\n", 1)[1].split("\n    steps:\n", 1)[0]
    assert "runner." not in job_env

    for name in ("Install from piped shell script", "Install from piped PowerShell script"):
        step = piped_job.split(f"      - name: {name}\n", 1)[1].split("\n      - ", 1)[0]
        assert "\n        env:\n          LOCALFLOW_HOME: ${{ runner.temp }}/lfhome\n" in step


def test_installer_workflow_uses_stdlib_unittest_and_no_python_package_install() -> None:
    workflow = (ROOT / ".github" / "workflows" / "installers.yml").read_text(
        encoding="utf-8"
    )
    assert "pyproject.toml" not in workflow
    assert "pip install" not in workflow
    assert "pytest" not in workflow
    assert "python -m unittest " in workflow
    assert "rust/Cargo.toml" in workflow


def test_installer_workflow_retires_legacy_rust_macos_job() -> None:
    workflow = (ROOT / ".github/workflows/installers.yml").read_text(encoding="utf-8")
    assert "\n  rust-macos:\n" not in workflow
    assert "build_rust_app.sh" not in workflow


def test_installer_runtime_defaults_to_rust_and_rejects_python_and_unknown_values() -> None:
    script = (ROOT / "install.sh").read_text(encoding="utf-8")
    assert 'RUNTIME="${LOCALFLOW_RUNTIME-rust}"' in script
    assert "Invalid LOCALFLOW_RUNTIME" in script
    assert "Python runtime has been retired" in script
    assert "build_rust_app.sh" not in script
    assert 'UI="${LOCALFLOW_UI-gpui}"' in script
    assert "gpui) ;;" in script
    assert "Invalid LOCALFLOW_UI: $UI (expected gpui; the legacy AppKit app has been retired)." in script

_unit.register(globals())
