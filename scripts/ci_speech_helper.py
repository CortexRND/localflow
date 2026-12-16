"""Measure lf-desktop, its embedded runtime, and its same-binary speech helper."""

import argparse
import json
import os
import shutil
import subprocess
import time
from pathlib import Path

REFERENCE = (
    "Well, I don't wish to see it any more, observed Phebe, turning away her eyes. "
    "It is certainly very like the old portrait."
)

MINIMAL_INFO_PLIST = """<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key>
    <string>com.cortexrnd.localflow.app</string>
    <key>CFBundleExecutable</key>
    <string>lf-desktop</string>
    <key>LocalFlowRuntime</key>
    <string>rust</string>
</dict>
</plist>
"""


def validate(result, mode):
    if mode == "whisper":
        assert isinstance(result["transcript"], str) and result["transcript"].strip()
    else:
        assert result["transcript"] == REFERENCE, result["transcript"]
    rows = {row["stage"]: row for row in result["rows"]}
    assert set(rows) == {
        "idle",
        "loaded",
        "transcribed",
        "unloaded",
        "reloaded",
        "dictation_off",
    }
    for stage, row in rows.items():
        expected = mode != "inprocess" and stage in {
            "loaded",
            "transcribed",
            "reloaded",
        }
        assert bool(row["helper_pid"]) == expected, (mode, stage, row)
        assert (row["helper"] is not None) == expected
        for metric in ("rss", "footprint"):
            assert row["main"][metric] > 0
            assert row[f"total_{metric}"] == row["main"][metric] + (
                row["helper"][metric] if expected else 0
            )
    if mode != "inprocess":
        assert rows["loaded"]["helper_pid"] != rows["reloaded"]["helper_pid"]
        assert (
            rows["unloaded"]["main"]["footprint"] - rows["idle"]["main"]["footprint"]
            < 64 * 1024**2
        )


def stage_desktop_bundle(root: Path, output: Path) -> Path:
    """Stage a minimal LocalFlow.app so `capabilities::owns_dictation` enables autostart."""
    bundle = output / "LocalFlow.app"
    contents = bundle / "Contents"
    macos = contents / "MacOS"
    resources = contents / "Resources"
    macos.mkdir(parents=True, exist_ok=True)
    resources.mkdir(parents=True, exist_ok=True)

    (contents / "Info.plist").write_text(MINIMAL_INFO_PLIST, encoding="utf-8")
    helper_dst = resources / "macos_launchagent.sh"
    helper_src = root / "scripts/macos_launchagent.sh"
    if helper_src.is_file():
        shutil.copy2(helper_src, helper_dst)
    else:
        helper_dst.write_text("#!/bin/bash\nexit 0\n", encoding="utf-8")
        helper_dst.chmod(0o755)

    release_dir = root / "rust/lf-desktop/target/release"
    exe_src = release_dir / "lf-desktop"
    exe_dst = macos / "lf-desktop"
    if exe_src.is_file():
        shutil.copy2(exe_src, exe_dst)
        exe_dst.chmod(0o755)
        for dylib in release_dir.glob("*.dylib"):
            shutil.copy2(dylib, macos / dylib.name)
    return exe_dst


def run(root, output, mode):
    output.mkdir(parents=True, exist_ok=True)
    config = output / "config.toml"
    backend, model = (
        ("auto", "tiny.en") if mode == "whisper" else ("parakeet-onnx", "parakeet")
    )
    config.write_text(
        f'config_version = 2\n[setup]\nversion = 1\n[stt]\nprovider = "{backend}"\nmodel = "{model}"\ndevice = "cpu"\n'
    )
    config.with_name("runtime.toml").write_text("[stt]\nidle_timeout_seconds = 0\n")
    destination = output / "result.json"
    home = output / "home"
    home.mkdir(parents=True, exist_ok=True)
    env = dict(
        os.environ,
        HOME=str(home),
        LOCALFLOW_CONFIG=str(config),
        LF_HUB_SPEECH_PROFILE=str(destination),
        LF_HUB_SPEECH_PCM=str(output.parent / "parakeet/clip.f32"),
    )
    env.pop("LOCALFLOW_SPEECH_IN_PROCESS", None)
    if mode == "inprocess":
        env["LOCALFLOW_SPEECH_IN_PROCESS"] = "1"
    exe = stage_desktop_bundle(root, output)
    with (output / "hub.log").open("w") as log:
        process = subprocess.Popen(
            [str(exe), "--background"],
            env=env,
            stdout=log,
            stderr=log,
        )
        try:
            deadline = time.monotonic() + 240
            while not destination.exists():
                error = destination.with_suffix(".error")
                if error.exists():
                    raise RuntimeError(error.read_text())
                assert process.poll() is None, (
                    mode,
                    "lf-desktop exited",
                    process.returncode,
                )
                assert time.monotonic() < deadline, (mode, "measurement timeout")
                time.sleep(0.1)
            result = json.loads(destination.read_text())
            validate(result, mode)
            return result
        finally:
            process.terminate()
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()


def report(results):
    lines = [
        "Memory is MiB; sums of process RSS double-count shared clean pages.",
        "",
        "| Mode / stage | Main RSS / footprint | Helper RSS / footprint | Total RSS / footprint |",
        "| --- | ---: | ---: | ---: |",
    ]

    def memory(value):
        return (
            "gone"
            if value is None
            else f"{value['rss'] / 1024**2:.1f} / {value['footprint'] / 1024**2:.1f}"
        )

    for mode, data in results.items():
        for row in data["rows"]:
            lines.append(
                f"| {mode} / {row['stage']} | {memory(row['main'])} | {memory(row['helper'])} | "
                f"{row['total_rss'] / 1024**2:.1f} / {row['total_footprint'] / 1024**2:.1f} |"
            )
    lines += [
        "",
        "| Mode | Cold spawn+load ms | Cold inference ms | Warm inference ms | Reload spawn+load ms | Reload inference ms |",
        "| --- | ---: | ---: | ---: | ---: | ---: |",
    ]
    for mode, data in results.items():
        values = " | ".join(
            f"{data[key]:.1f}"
            for key in (
                "cold_load_ms",
                "cold_inference_ms",
                "warm_inference_ms",
                "reload_ms",
                "reload_inference_ms",
            )
        )
        lines.append(f"| {mode} | {values} |")
    lines += [
        "",
        "6c in-process int8 CPU reference (standalone benchmark, not lf-desktop):",
        "",
        "| Stage | RSS MiB | Footprint MiB |",
        "| --- | ---: | ---: |",
        "| Before load | 13.9 | 4.8 |",
        "| Loaded | 1085.9 | 1074.5 |",
        "| Transcribed | 1140.2 | 1128.2 |",
        "| Unloaded | 704.3 | 486.9 |",
        "",
        "6c load 4580.2 ms; inference 1219.0 ms (single-run, different runner).",
        "",
        "All warm, cold and reload transcripts are identical to the fixed 6c reference:",
        "",
        REFERENCE,
    ]
    return "\n".join(lines) + "\n"


def report_whisper(data):
    lines = [
        "## Real Whisper helper: auto backend, ggml tiny.en, CPU",
        "",
        "| Stage | Helper PID | Main RSS / footprint MiB | Helper RSS / footprint MiB |",
        "| --- | ---: | ---: | ---: |",
    ]
    for row in data["rows"]:
        main, child = row["main"], row["helper"]
        child_text = (
            "gone"
            if child is None
            else f"{child['rss'] / 1024**2:.1f} / {child['footprint'] / 1024**2:.1f}"
        )
        lines.append(
            f"| {row['stage']} | {row['helper_pid'] or 'gone'} | {main['rss'] / 1024**2:.1f} / {main['footprint'] / 1024**2:.1f} | {child_text} |"
        )
    return (
        "\n".join(lines)
        + "\n\nTranscript (nonempty, stable across warm/reload):\n\n"
        + data["transcript"]
        + "\n"
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--whisper", action="store_true")
    args = parser.parse_args()
    root, output = args.root.resolve(), args.output.resolve()
    if args.whisper:
        text = report_whisper(run(root, output / "whisper", "whisper"))
        destination = output / "whisper-helper.md"
    else:
        results = {
            mode: run(root, output / mode, mode) for mode in ("helper", "inprocess")
        }
        text = report(results)
        destination = output / "speech-helper.md"
    destination.write_text(text)
    print(text)
    if os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as summary:
            summary.write(text)


if __name__ == "__main__":
    main()
