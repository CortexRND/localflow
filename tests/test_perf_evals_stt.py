"""Unit tests for the perf-eval STT suite (no network, no models)."""

from __future__ import annotations

import ast
import copy
import hashlib
import io
import json
import os
import statistics
import struct
import subprocess
import sys
import tarfile
import wave
from pathlib import Path
from typing import ClassVar

import sys as _sys
from pathlib import Path as _Path
for _p in (str(_Path(__file__).resolve().parent), str(_Path(__file__).resolve().parents[1])):
    if _p not in _sys.path:
        _sys.path.insert(0, _p)
import _unit
from evals.perf import (
    compare_results,
    load_policy,
    make_result,
    make_run,
    registry,
    validate_result,
)
from evals.perf.corpus import download
from evals.perf.registry import RunContext
from evals.perf.suites import stt
from evals.perf.wer import compute_wer, normalize_text, word_edit_distance

REPO_ROOT = Path(__file__).resolve().parents[1]
PERF_DIR = REPO_ROOT / "evals" / "perf"
STDLIB_OK = set(sys.stdlib_module_names) | {"__future__"}


# --------------------------------------------------------------------------
# Stdlib-only constraint (recursive; benches/ is the one exception)
# --------------------------------------------------------------------------


def _harness_files() -> list[Path]:
    return sorted(p for p in PERF_DIR.rglob("*.py") if "benches" not in p.relative_to(PERF_DIR).parts)


@_unit.mark.parametrize("path", _harness_files(), ids=lambda p: str(p.relative_to(PERF_DIR)))
def test_harness_modules_import_only_stdlib(path):
    tree = ast.parse(path.read_text(encoding="utf-8"))
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            mods = [a.name for a in node.names]
        elif isinstance(node, ast.ImportFrom):
            if node.level:
                continue
            mods = [node.module or ""]
        else:
            continue
        for mod in mods:
            top = mod.split(".")[0]
            assert top != "localflow", f"{path} imports localflow"
            assert top in STDLIB_OK, f"{path} imports non-stdlib {mod}"


def test_suite_registered_via_cli_import():
    from evals.perf import __main__ as cli  # noqa: F401 - import loads built-in suites

    assert registry.SUITES.get("stt") is stt.run_stt


# --------------------------------------------------------------------------
# WER
# --------------------------------------------------------------------------


def test_wer_exact_match():
    assert compute_wer("the cat sat", "the cat sat") == 0.0


def test_wer_ignores_case_punctuation_whitespace():
    assert compute_wer("THE CAT SAT", "  The cat,   sat. ") == 0.0
    ref = "THUS IT IS THAT THE HONOR OF THREE IS SAVED OUR COUNTRY'S OUR MASTER'S AND OUR OWN"
    hyp = "Thus it is that the honor of three is saved: our country's, our master's, and our own."
    assert compute_wer(ref, hyp) == 0.0
    assert normalize_text("Hello, World!") == ["hello", "world"]
    assert normalize_text("country's") == ["country", "s"]


def test_wer_substitution_insertion_deletion():
    assert compute_wer("a b c d", "a x c d") == _unit.approx(0.25)
    assert compute_wer("a b c d", "a b c d e") == _unit.approx(0.25)
    assert compute_wer("a b c d", "a c d") == _unit.approx(0.25)
    assert compute_wer("a b", "c d e f") == _unit.approx(2.0)
    assert word_edit_distance(["a", "b", "c"], ["b", "c", "d"]) == 2
    assert word_edit_distance(list("kitten"), list("sitting")) == 3
    assert word_edit_distance(list("sitting"), list("kitten")) == 3


def test_wer_empty_strings():
    assert compute_wer("", "") == 0.0
    assert compute_wer("  ...  ", "") == 0.0
    assert compute_wer("", "words") == 1.0
    assert compute_wer("two words", "") == 1.0
    assert word_edit_distance([], []) == 0


# --------------------------------------------------------------------------
# Corpus manifest
# --------------------------------------------------------------------------


@_unit.fixture(scope="module")
def corpus():
    return download.load_stt_manifest()


def test_corpus_manifest(corpus):
    clips = corpus["clips"]
    assert len(clips) == 11
    ids = [c["id"] for c in clips]
    assert len(set(ids)) == 11 and "parakeet-0" in ids
    libri = [c for c in clips if c.get("archive_url")]
    assert len(libri) == 10
    for clip in libri:
        assert clip["archive_url"].endswith("/test-clean.tar.gz")
        assert clip["archive_member"] == "LibriSpeech/test-clean/{}/{}/{}.flac".format(
            *clip["id"].split("-")[:2], clip["id"]
        )
    (parakeet,) = [c for c in clips if c.get("url")]
    assert parakeet["id"] == "parakeet-0" and parakeet["url"].endswith("test_wavs/0.wav")
    for clip in clips:
        assert len(clip["sha256"]) == 64 and int(clip["sha256"], 16) >= 0
        assert 3.0 <= clip["duration_s"] <= 15.0
        assert clip["reference"].strip() and clip["reference"] == clip["reference"].upper()
    assert [c["id"] for c in clips if c["smoke"]] == ["6930-75918-0000", "6930-75918-0007", "6930-75918-0010"]
    assert "CC BY 4.0" in corpus["license"]


def test_load_manifest_rejects_bad(tmp_path):
    good = {"id": "a", "sha256": "0" * 64, "url": "http://x/a.wav", "reference": "A"}
    cases = [
        {"clips": []},
        {"clips": [good | {"sha256": "abc"}]},
        {"clips": [good, good]},
        {"clips": [good | {"archive_url": "http://x/a.tgz", "archive_member": "a.flac"}]},
        {"clips": [good | {"reference": " "}]},
        {"clips": [good | {"id": "../evil"}]},
    ]
    for idx, data in enumerate(cases):
        path = tmp_path / f"m{idx}.json"
        path.write_text(json.dumps(data))
        with _unit.raises(ValueError):
            download.load_stt_manifest(path)


# --------------------------------------------------------------------------
# Downloader (mocked HTTP and ffmpeg)
# --------------------------------------------------------------------------


def _sha(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def _wav_bytes(samples: list[int] | bytes, rate: int = 16000, channels: int = 1, width: int = 2) -> bytes:
    buf = io.BytesIO()
    with wave.open(buf, "wb") as wav:
        wav.setnchannels(channels)
        wav.setsampwidth(width)
        wav.setframerate(rate)
        raw = samples if isinstance(samples, (bytes, bytearray)) else struct.pack(f"<{len(samples)}h", *samples)
        wav.writeframes(raw)
    return buf.getvalue()


class _Opener:
    def __init__(self, payloads: dict[str, bytes]):
        self.payloads = payloads
        self.calls: list[str] = []

    def __call__(self, request, timeout=None):
        url = request.full_url
        self.calls.append(url)
        assert request.get_header("User-agent") == download.USER_AGENT
        return io.BytesIO(self.payloads[url])


def test_direct_download_and_cache_hit(tmp_path):
    data = _wav_bytes([0] * 1600)
    manifest = {"clips": [{"id": "clip-a", "sha256": _sha(data), "url": "https://x/a.wav",
                           "reference": "HELLO", "duration_s": 0.1, "smoke": True}]}
    opener = _Opener({"https://x/a.wav": data})
    clips = download.ensure_stt_clips(manifest, tmp_path, urlopen=opener)
    assert clips == [{"id": "clip-a", "path": str(tmp_path / "clip-a.wav"), "reference": "HELLO",
                      "duration_s": 0.1, "smoke": True}]
    assert (tmp_path / "clip-a.wav").read_bytes() == data
    assert (tmp_path / "clip-a.sha256").read_text().strip() == _sha(data)
    assert opener.calls == ["https://x/a.wav"]

    def no_network(*a, **kw):
        raise AssertionError("cache hit must not touch the network")

    assert download.ensure_stt_clips(manifest, tmp_path, urlopen=no_network) == clips
    # A changed pin invalidates the cache.
    stale = copy.deepcopy(manifest)
    stale["clips"][0]["sha256"] = "f" * 64
    with _unit.raises(ValueError, match="sha256 mismatch"):
        download.ensure_stt_clips(stale, tmp_path, urlopen=opener)


def test_direct_download_sha_mismatch(tmp_path):
    manifest = {"clips": [{"id": "clip-a", "sha256": "0" * 64, "url": "https://x/a.wav", "reference": "A"}]}
    with _unit.raises(ValueError, match="sha256 mismatch for clip clip-a"):
        download.ensure_stt_clips(manifest, tmp_path, urlopen=_Opener({"https://x/a.wav": b"tampered"}))
    assert not (tmp_path / "clip-a.wav").exists()
    assert not (tmp_path / "clip-a.sha256").exists()
    assert list(tmp_path.iterdir()) == []  # temp file removed


def _targz(members: dict[str, bytes]) -> bytes:
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:gz") as tar:
        for name, data in members.items():
            info = tarfile.TarInfo(name)
            info.size = len(data)
            tar.addfile(info, io.BytesIO(data))
    return buf.getvalue()


@_unit.fixture
def fake_ffmpeg(monkeypatch):
    calls: list[list[str]] = []

    def run(cmd, **kwargs):
        calls.append(cmd)
        src = Path(cmd[cmd.index("-i") + 1])
        # "decode": a WAV whose samples encode the source length, so tests can tell clips apart
        n = len(src.read_bytes())
        Path(cmd[-1]).write_bytes(_wav_bytes([7] * n))
        return subprocess.CompletedProcess(cmd, 0, "", "")

    monkeypatch.setattr(download.subprocess, "run", run)
    return calls


def _archive_manifest(flacs: dict[str, bytes], url: str = "https://x/test-clean.tar.gz") -> dict:
    return {"clips": [
        {"id": cid, "sha256": _sha(data), "archive_url": url, "archive_member": f"LibriSpeech/{cid}.flac",
         "reference": cid.upper(), "duration_s": 3.0, "smoke": cid == "a"}
        for cid, data in flacs.items()
    ]}


def test_archive_extraction_and_conversion(tmp_path, fake_ffmpeg):
    flacs = {"a": b"fLaC-a", "b": b"fLaC-bbbb"}
    manifest = _archive_manifest(flacs)
    archive = _targz({"LibriSpeech/README.txt": b"x", "LibriSpeech/a.flac": flacs["a"],
                      "LibriSpeech/b.flac": flacs["b"], "LibriSpeech/zzz.flac": b"unused"})
    opener = _Opener({"https://x/test-clean.tar.gz": archive})
    clips = download.ensure_stt_clips(manifest, tmp_path, urlopen=opener)
    assert [c["id"] for c in clips] == ["a", "b"]
    assert opener.calls == ["https://x/test-clean.tar.gz"]  # one stream for both clips
    assert len(fake_ffmpeg) == 2
    cmd = fake_ffmpeg[0]
    assert cmd[0] == "ffmpeg" and cmd[cmd.index("-ar") + 1] == "16000" and cmd[cmd.index("-ac") + 1] == "1"
    assert cmd[cmd.index("-c:a") + 1] == "pcm_s16le"
    for cid, data in flacs.items():
        with wave.open(str(tmp_path / f"{cid}.wav")) as wav:
            assert wav.getnframes() == len(data)
        assert (tmp_path / f"{cid}.sha256").read_text().strip() == _sha(data)
    # cache hit
    assert download.ensure_stt_clips(manifest, tmp_path, urlopen=lambda *a, **k: 1 / 0) == clips
    # smoke selection and explicit ids
    assert [c["id"] for c in download.ensure_stt_clips(manifest, tmp_path, smoke_only=True)] == ["a"]
    assert [c["id"] for c in download.ensure_stt_clips(manifest, tmp_path, clip_ids=["b"])] == ["b"]
    with _unit.raises(ValueError, match="unknown clip ids"):
        download.ensure_stt_clips(manifest, tmp_path, clip_ids=["nope"])


def test_archive_member_sha_mismatch_and_missing(tmp_path, fake_ffmpeg):
    manifest = _archive_manifest({"a": b"fLaC-a", "b": b"fLaC-b"})
    archive = _targz({"LibriSpeech/a.flac": b"tampered"})
    with _unit.raises(ValueError) as err:
        download.ensure_stt_clips(manifest, tmp_path, urlopen=_Opener({"https://x/test-clean.tar.gz": archive}))
    assert "sha256 mismatch for clip a" in str(err.value)
    assert "not found: LibriSpeech/b.flac" in str(err.value)
    assert not fake_ffmpeg
    assert not list(tmp_path.glob("*.wav"))


def test_flac_to_wav_reports_ffmpeg_errors(tmp_path, monkeypatch):
    def missing(cmd, **kw):
        raise FileNotFoundError(cmd[0])

    monkeypatch.setattr(download.subprocess, "run", missing)
    with _unit.raises(RuntimeError, match="ffmpeg not found"):
        download.flac_to_wav(b"x", tmp_path / "o.wav")
    monkeypatch.setattr(download.subprocess, "run",
                        lambda cmd, **kw: subprocess.CompletedProcess(cmd, 1, "", "Invalid data"))
    with _unit.raises(RuntimeError, match="Invalid data"):
        download.flac_to_wav(b"x", tmp_path / "o.wav")
    assert not (tmp_path / "o.wav").exists()


# --------------------------------------------------------------------------
# Matrix
# --------------------------------------------------------------------------


def _keys(plan):
    return [(e["engine"], e["model"], e["provider"]) for e in plan]


@_unit.mark.parametrize("os_name", ["linux", "darwin", "win32"])
def test_matrix_smoke(os_name):
    (entry,) = stt.plan_stt_matrix("smoke", "rust", os_name)
    assert entry == {"engine": "whisper-cpp", "model": "tiny.en", "provider": "cpu", "runs": 3, "warmup": 1,
                     "smoke_only": True, "not_exercised": None}
    (py_entry,) = stt.plan_stt_matrix("smoke", "python", os_name)
    assert py_entry["not_exercised"] == stt.PYTHON_RETIRED_REASON


def test_matrix_nightly_linux():
    models = ["tiny.en", "base.en", "small"]
    assert _keys(stt.plan_stt_matrix("nightly", "rust", "linux")) == [
        ("whisper-cpp", m, "cpu") for m in models] + [("parakeet-onnx", "base", "cpu")]
    for e in stt.plan_stt_matrix("nightly", "rust", "linux"):
        assert (e["runs"], e["warmup"], e["smoke_only"], e["not_exercised"]) == (5, 1, False, None)


def test_matrix_nightly_macos():
    models = ["tiny.en", "base.en", "small"]
    assert _keys(stt.plan_stt_matrix("nightly", "rust", "macos")) == (
        [("whisper-cpp", m, "cpu") for m in models] + [("parakeet-onnx", "base", "cpu")]
        + [("whisper-cpp", m, "metal") for m in models] + [("parakeet-onnx", "base", "coreml")])


def test_matrix_nightly_windows():
    models = ["tiny.en", "base.en", "small"]
    assert _keys(stt.plan_stt_matrix("nightly", "rust", "win32")) == [("whisper-cpp", m, "cpu") for m in models]


def test_matrix_deep():
    models = ["tiny.en", "base.en", "small", "medium", "large-v3"]
    rs = stt.plan_stt_matrix("deep", "rust", "linux")
    cuda = [e for e in rs if e["provider"] == "cuda"]
    assert _keys(cuda) == [("whisper-cpp", m, "cuda") for m in models]
    assert all(e["not_exercised"] == "Rust has no CUDA STT path" for e in cuda)
    assert ("parakeet-onnx", "base", "cpu") in _keys(rs)
    mac = stt.plan_stt_matrix("deep", "rust", "macos")
    assert ("whisper-cpp", "large-v3", "metal") in _keys(mac)
    assert not [e for e in mac if e["provider"] == "cuda"]


def test_matrix_rejects_bad_input():
    with _unit.raises(ValueError):
        stt.plan_stt_matrix("weekly", "rust", "linux")
    with _unit.raises(ValueError):
        stt.plan_stt_matrix("smoke", "go", "linux")
    with _unit.raises(ValueError):
        stt.plan_stt_matrix("smoke", "rust", "beos")


# --------------------------------------------------------------------------
# Suite runner (mocked subprocess and corpus)
# --------------------------------------------------------------------------


def _resolved(corpus, tmp_path) -> list[dict]:
    return [{"id": c["id"], "path": str(tmp_path / f"{c['id']}.wav"), "reference": c["reference"],
             "duration_s": c["duration_s"], "smoke": c["smoke"]} for c in corpus["clips"]]


class FakeBench:
    """Stands in for ``subprocess.run`` of stt_bench / py_stt.py."""

    def __init__(self, corpus, *, corrupt: set[str] = frozenset(), returncode: int = 0,
                 stderr: str = "", latency: float = 100.0, drop: set[str] = frozenset()):
        self.refs = {c["id"]: c["reference"] for c in corpus["clips"]}
        self.corrupt, self.returncode, self.stderr = corrupt, returncode, stderr
        self.latency, self.drop = latency, drop
        self.commands: list[list[str]] = []

    def __call__(self, cmd, **kwargs):
        self.commands.append(cmd)
        if self.returncode != 0:
            return subprocess.CompletedProcess(cmd, self.returncode, "", self.stderr)
        arg = lambda flag: cmd[cmd.index(flag) + 1]
        clips = json.loads(Path(arg("--manifest")).read_text())["clips"]
        runs = int(arg("--runs"))
        lat = [self.latency + i for i in range(runs)]
        report = {"mode": "manifest", "runs": runs, "warmup": int(arg("--warmup")), "os": "linux",
                  "arch": "x86_64", "results": [{
                      "engine": arg("--engines"), "model": arg("--model"), "requested_provider": arg("--provider"),
                      "effective_provider": "cpu", "download_ms": 0.5, "load_ms": 250.0,
                      "rss_before_bytes": 100_000_000, "rss_after_bytes": 300_000_000,
                      "rss_after_unload_bytes": 120_000_000,
                      "clips": [{
                          "id": c["id"], "clip": c["path"], "audio_seconds": 4.0, "original_sample_rate": 16000,
                          "latencies_ms": lat, "first_ms": lat[0], "median_ms": float(statistics.median(lat)),
                          "p95_ms": lat[-1], "real_time_factor": float(statistics.median(lat)) / 4000.0,
                          "transcript": ("garbled words here" if c["id"] in self.corrupt
                                         else self.refs[c["id"]].lower().capitalize() + "."),
                      } for c in clips if c["id"] not in self.drop],
                  }]}
        Path(arg("--json")).write_text(json.dumps(report))
        return subprocess.CompletedProcess(cmd, 0, json.dumps(report), "")


@_unit.fixture
def suite_env(monkeypatch, tmp_path, corpus):
    monkeypatch.setattr(stt, "ensure_stt_clips", lambda manifest, cache_dir, **kw: [
        c for c in _resolved(corpus, tmp_path) if kw.get("clip_ids") is None or c["id"] in kw["clip_ids"]])
    binary = tmp_path / "stt_bench"
    binary.write_text("#!/bin/sh\n")
    monkeypatch.delenv("LF_PERF_STT_BENCH_BIN", raising=False)

    def run(runtime: str, bench: FakeBench, tier: str = "smoke", **options):
        monkeypatch.setattr(stt.subprocess, "run", bench)
        opts = {"os": "linux", "bench_bin": str(binary), "cache_dir": str(tmp_path / "cache")} | options
        ctx = RunContext(tier=tier, runtime=runtime, repo_root=REPO_ROOT, options=opts)
        return stt.run_stt(ctx)

    return run


def _wrap(runtime: str, cases: list[dict], tier: str = "smoke") -> dict:
    run = make_run(tier=tier, runtime=runtime, sha="abc", ref="main", os_name="linux", arch="x86_64",
                   runner={"label": "test", "cpu": "x", "cores": 1, "ram_gb": 1})
    return make_result(run, cases)


def test_suite_smoke_produces_valid_result(suite_env, corpus):
    bench = FakeBench(corpus)
    cases = suite_env("rust", bench)
    assert validate_result(_wrap("rust", cases)) == []
    smoke_ids = [c["id"] for c in corpus["clips"] if c["smoke"]]
    assert [c["case"] for c in cases] == [f"whisper-cpp-tiny.en-cpu/{cid}" for cid in smoke_ids]
    (cmd,) = bench.commands
    assert cmd[0].endswith("stt_bench")
    for flag, value in [("--engines", "whisper-cpp"), ("--model", "tiny.en"), ("--provider", "cpu"),
                        ("--runs", "3"), ("--warmup", "1")]:
        assert cmd[cmd.index(flag) + 1] == value
    case = cases[0]
    assert case["status"] == "ok" and case["error"] is None
    assert case["dims"] == {"engine": "whisper-cpp", "model": "tiny.en", "provider": "cpu", "clip": smoke_ids[0]}
    m = case["metrics"]
    assert set(m) == {"download_ms", "load_ms", "first_ms", "latency_ms", "rtf", "rss_before", "rss_loaded",
                      "rss_after_unload", "wer"}
    assert m["latency_ms"]["samples"] == [100.0, 101.0, 102.0] and m["latency_ms"]["median"] == 101.0
    assert m["rss_loaded"] == {"unit": "bytes", "better": "lower", "value": 300_000_000}
    assert m["rss_after_unload"]["value"] == 120_000_000
    assert m["wer"] == {"unit": "ratio", "better": "lower", "value": 0.0}  # case/punct normalised in harness
    assert m["rtf"]["unit"] == "ratio" and m["load_ms"]["value"] == 250.0
    assert case["evidence"]["effective_provider"] == "cpu"
    assert case["evidence"]["transcript"].endswith(".")


def test_suite_nightly_covers_every_clip(suite_env, corpus):
    cases = suite_env("rust", FakeBench(corpus), tier="nightly")
    assert validate_result(_wrap("rust", cases, "nightly")) == []
    assert len(cases) == 4 * 11 and all(c["status"] == "ok" for c in cases)
    assert "parakeet-onnx-base-cpu/parakeet-0" in {c["case"] for c in cases}


def test_suite_wer_computed_in_harness(suite_env, corpus):
    bad = "6930-75918-0007"
    cases = {c["dims"]["clip"]: c for c in suite_env("rust", FakeBench(corpus, corrupt={bad}))}
    expected = compute_wer(corpus["clips"][2]["reference"], "garbled words here")
    assert expected > 0.5
    assert cases[bad]["metrics"]["wer"]["value"] == _unit.approx(expected)
    assert cases["6930-75918-0000"]["metrics"]["wer"]["value"] == 0.0


def test_suite_missing_rust_binary_is_not_exercised(suite_env, corpus, monkeypatch, tmp_path):
    monkeypatch.setattr(stt, "ensure_stt_clips", lambda *a, **k: _unit.fail("must not download"))
    bench = FakeBench(corpus)
    cases = suite_env("rust", bench, bench_bin=str(tmp_path / "missing"))
    assert len(cases) == 3 and not bench.commands
    assert all(c["status"] == "not_exercised" for c in cases)
    assert "cargo build --release -p lf-stt --example stt_bench" in cases[0]["error"]
    assert validate_result(_wrap("rust", cases)) == []


def test_find_rust_bench(tmp_path, monkeypatch):
    monkeypatch.delenv("LF_PERF_STT_BENCH_BIN", raising=False)
    assert stt.find_rust_bench(tmp_path) is None
    debug = tmp_path / "rust" / "target" / "debug" / "examples"
    debug.mkdir(parents=True)
    exe = "stt_bench.exe" if sys.platform == "win32" else "stt_bench"
    (debug / exe).write_text("")
    assert stt.find_rust_bench(tmp_path) == debug / exe
    release = tmp_path / "rust" / "target" / "release" / "examples"
    release.mkdir(parents=True)
    (release / exe).write_text("")
    assert stt.find_rust_bench(tmp_path) == release / exe
    monkeypatch.setenv("LF_PERF_STT_BENCH_BIN", str(tmp_path / "nope"))
    assert stt.find_rust_bench(tmp_path) is None
    monkeypatch.setenv("LF_PERF_STT_BENCH_BIN", str(debug / exe))
    assert stt.find_rust_bench(tmp_path) == debug / exe


def test_suite_deep_rust_cuda_not_exercised(suite_env, corpus):
    cases = suite_env("rust", FakeBench(corpus), tier="deep")
    cuda = [c for c in cases if c["dims"]["provider"] == "cuda"]
    assert len(cuda) == 5 * 11
    assert all(c["status"] == "not_exercised" and c["error"] == "Rust has no CUDA STT path" for c in cuda)
    assert all(c["status"] == "ok" for c in cases if c["dims"]["provider"] != "cuda")
    assert validate_result(_wrap("rust", cases, "deep")) == []


def test_suite_subprocess_error_is_failed(suite_env, corpus):
    stderr = "x" * 5000 + "Error: model download failed"
    cases = suite_env("rust", FakeBench(corpus, returncode=1, stderr=stderr))
    assert len(cases) == 3 and all(c["status"] == "failed" for c in cases)
    assert cases[0]["error"].startswith("bench exited 1: ")
    assert cases[0]["error"].endswith("model download failed")
    assert len(cases[0]["error"]) < 1000
    assert validate_result(_wrap("rust", cases)) == []


def test_suite_python_runtime_is_not_exercised(suite_env, corpus):
    cases = suite_env("python", FakeBench(corpus))
    assert all(c["status"] == "not_exercised" and c["error"] == stt.PYTHON_RETIRED_REASON for c in cases)


def test_suite_missing_clip_in_output_is_failed(suite_env, corpus):
    cases = {c["dims"]["clip"]: c for c in suite_env("rust", FakeBench(corpus, drop={"6930-75918-0010"}))}
    assert cases["6930-75918-0010"]["status"] == "failed"
    assert cases["6930-75918-0000"]["status"] == "ok"


def test_suite_timeout_and_bad_json(suite_env, corpus):
    def timeout(cmd, **kw):
        raise subprocess.TimeoutExpired(cmd, 5, stderr=b"stuck")

    cases = suite_env("rust", timeout)
    assert all(c["status"] == "failed" and "timed out" in c["error"] for c in cases)
    cases = suite_env("rust", lambda cmd, **kw: subprocess.CompletedProcess(cmd, 0, "", ""))
    assert all(c["status"] == "failed" and "bench JSON" in c["error"] for c in cases)


def test_suite_corpus_failure_is_failed(suite_env, corpus, monkeypatch):
    def offline(*a, **k):
        raise OSError("network unreachable")

    monkeypatch.setattr(stt, "ensure_stt_clips", offline)
    cases = suite_env("rust", FakeBench(corpus))
    assert len(cases) == 3
    assert all(c["status"] == "failed" and "network unreachable" in c["error"] for c in cases)


def test_corrupted_transcript_fails_wer_gate(suite_env, corpus):
    policy = load_policy()
    baseline = _wrap("rust", suite_env("rust", FakeBench(corpus)))
    same = _wrap("rust", suite_env("rust", FakeBench(corpus)))
    assert compare_results(baseline, same, policy).exit_code == 0
    candidate = _wrap("rust", suite_env("rust", FakeBench(corpus, corrupt={"6930-75918-0000"})))
    report = compare_results(baseline, candidate, policy)
    assert report.exit_code == 1
    (row,) = [r for r in report.rows if r.blocking]
    assert row.metric == "wer" and row.verdict == "regressed"
    assert row.case == "whisper-cpp-tiny.en-cpu/6930-75918-0000"


def test_injected_slowdown_is_flagged(suite_env, corpus):
    policy = load_policy()
    baseline = _wrap("rust", suite_env("rust", FakeBench(corpus, latency=100.0)))
    slow = _wrap("rust", suite_env("rust", FakeBench(corpus, latency=250.0)))
    report = compare_results(baseline, slow, policy)
    assert report.exit_code == 1
    assert {r.metric for r in report.rows if r.blocking} >= {"latency_ms"}


def test_cli_runs_stt_suite_without_binary(tmp_path):
    out = tmp_path / "r.json"
    env = dict(os.environ, LF_PERF_STT_BENCH_BIN=str(tmp_path / "missing-bench"))
    proc = subprocess.run(
        [sys.executable, "-m", "evals.perf", "run", "--tier", "nightly", "--runtime", "rust", "--suite", "stt",
         "--output", str(out)], cwd=REPO_ROOT, env=env, capture_output=True, text=True, timeout=60, check=False)
    assert proc.returncode == 0, proc.stderr
    data = json.loads(out.read_text())
    assert validate_result(data) == []
    assert all(c["suite"] == "stt" and c["status"] == "not_exercised" for c in data["cases"])



_unit.register(globals())
