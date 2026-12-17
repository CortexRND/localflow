"""``diarization`` suite: speaker-label quality (DER), speed (RTF) and memory.

Stdlib only; never imports ``localflow`` or ``numpy``. Provides the planned
matrix, DER scoring (:func:`evals.perf.der.compute_der`), and report parsing.
The Python diarization bench has been retired and Rust does not yet expose a
standalone diarization perf bench binary here, so live runs report planned
cases as ``not_exercised`` unless a custom report is scored via
:func:`cases_from_report`.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

from .. import der
from ..corpus.download import default_cache_dir, ensure_stt_clips
from ..corpus.mixes import (
    DEFAULT_DIARIZATION_MANIFEST_PATH,
    build_mix,
    load_diarization_manifest,
    write_synthetic_mix,
)
from ..registry import RunContext, register_suite
from ..schema import make_case, make_metric

SUITE = "diarization"
COLLAR_S = 0.25
RUST_REASON = "Rust has no standalone diarization perf bench yet"
PYTHON_RETIRED_REASON = "Python runtime has been retired"
SYNTHETIC_MIX_ID = "synthetic-tones"
DEFAULT_TIMEOUT_S = 1800
ERROR_TAIL = 800
MIX_SETS = ("synthetic", "smoke", "all")
QUALITY_RATIOS = ("der", "missed_speech", "false_alarm", "speaker_confusion")
#: Bench flags taken from ``RunContext.options`` for real-backend entries.
BENCH_OPTIONS = {
    "threshold": "--threshold",
    "cluster_threshold": "--cluster-threshold",
    "max_speakers": "--max-speakers",
    "num_threads": "--num-threads",
    "chunk_seconds": "--chunk-seconds",
}


# --------------------------------------------------------------------------
# Matrix
# --------------------------------------------------------------------------


def _entry(backend: str, pipeline: str, *, runs: int, warmup: int, mixes: str,
           not_exercised: str | None = None) -> dict:
    return {"backend": backend, "pipeline": pipeline, "runs": runs, "warmup": warmup,
            "mixes": mixes, "not_exercised": not_exercised}


def plan_diarization_matrix(tier: str, runtime: str) -> list[dict]:
    """The (backend, pipeline, mix set) entries for one tier/runtime. Pure function."""
    if runtime not in ("python", "rust"):
        raise ValueError(f"unknown runtime {runtime!r}")
    if tier not in ("smoke", "nightly", "deep"):
        raise ValueError(f"unknown tier {tier!r}")
    skip = RUST_REASON if runtime == "rust" else PYTHON_RETIRED_REASON
    plan = [
        _entry("mock", "whole", runs=1, warmup=0, mixes="synthetic", not_exercised=skip),
        _entry("mock", "chunked", runs=1, warmup=0, mixes="synthetic", not_exercised=skip),
    ]
    if tier == "smoke":
        plan.append(_entry("sherpa-onnx", "chunked", runs=3, warmup=1, mixes="smoke", not_exercised=skip))
    else:
        plan.append(_entry("sherpa-onnx", "chunked", runs=5, warmup=1, mixes="all", not_exercised=skip))
        plan.append(_entry("sherpa-onnx", "whole", runs=5, warmup=1, mixes="all", not_exercised=skip))
    return plan


def case_name(entry: dict, mix_id: str) -> str:
    return f"{entry['backend']}-{entry['pipeline']}/{mix_id}"


def _dims(entry: dict, mix_id: str, kind: str) -> dict:
    return {"backend": entry["backend"], "pipeline": entry["pipeline"], "mix": mix_id, "kind": kind}


def _non_ok(entry: dict, mix_ids: list[str], status: str, reason: str) -> list[dict]:
    """Every mix case of ``entry`` plus its aggregate with one status and reason."""
    cases = [
        make_case(suite=SUITE, case=case_name(entry, mid), dims=_dims(entry, mid, "mix"),
                  status=status, error=reason)
        for mid in mix_ids
    ]
    cases.append(make_case(suite=SUITE, case=case_name(entry, "all"), dims=_dims(entry, "all", "aggregate"),
                           status=status, error=reason))
    return cases


def _is_mock(entry: dict) -> bool:
    return entry["backend"] == "mock"


# --------------------------------------------------------------------------
# Result conversion
# --------------------------------------------------------------------------


def _ratio(value: float, better: str = "lower") -> dict:
    return make_metric(unit="ratio", better=better, value=round(float(value), 6))


def _quality_metrics(scored: dict) -> dict:
    metrics = {name: _ratio(scored[name]) for name in QUALITY_RATIOS}
    count = scored["speaker_count_error"]  # int per mix, mean (float) for an aggregate
    if isinstance(count, bool) or not isinstance(count, (int, float)):
        raise TypeError(f"speaker_count_error must be a number, got {count!r}")
    metrics["speaker_count_error"] = make_metric(
        unit="count", better="lower", value=count if isinstance(count, int) else round(float(count), 6))
    metrics["speaker_count_exact"] = _ratio(float(scored["speaker_count_exact"]), "higher")  # 1.0/0.0
    return metrics


def _score(mix_result: dict, mix: dict) -> dict:
    turns = mix_result["turns"]
    if not isinstance(turns, list):
        raise TypeError("turns must be a list")
    return der.compute_der(mix["reference"], turns, collar=COLLAR_S)


def mix_case(entry: dict, report: dict, mix_result: dict, mix: dict, *, scored: dict | None = None) -> dict:
    """One ``ok`` mix case; raises ``KeyError``/``TypeError``/``ValueError`` on a malformed result."""
    scored = scored if scored is not None else _score(mix_result, mix)
    metrics = _quality_metrics(scored)
    evidence = {
        "ref_speakers": scored["ref_speakers"],
        "hyp_speakers": scored["hyp_speakers"],
        "mapping": scored["mapping"],
        "scored_s": round(scored["scored_s"], 3),
        "missed_s": round(scored["missed_s"], 3),
        "false_alarm_s": round(scored["false_alarm_s"], 3),
        "confusion_s": round(scored["confusion_s"], 3),
        "collar": scored["collar"],
        "unlabelled_turns": int(mix_result.get("unlabelled_turns", 0)),
        "reference_rttm": der.to_rttm(mix["reference"], mix["id"]),
        "hypothesis_rttm": der.to_rttm(mix_result["turns"], mix["id"]),
        "vad": mix.get("vad"),
    }
    if _is_mock(entry):
        evidence["median_ms"] = float(mix_result["median_ms"])
    else:
        metrics["latency_ms"] = make_metric(unit="ms", better="lower",
                                            samples=[float(x) for x in mix_result["latencies_ms"]])
        metrics["first_ms"] = make_metric(unit="ms", better="lower", value=float(mix_result["first_ms"]))
        metrics["rtf"] = make_metric(unit="ratio", better="lower", value=float(mix_result["real_time_factor"]))
    return make_case(suite=SUITE, case=case_name(entry, mix["id"]), dims=_dims(entry, mix["id"], "mix"),
                     metrics=metrics, evidence=evidence)


def aggregate_case(entry: dict, report: dict, scored: list[dict]) -> dict:
    """The ``…/all`` case; ``scored`` items are ``{"id", "der", "median_ms", "audio_seconds"}``."""
    pooled = der.aggregate([s["der"] for s in scored])
    metrics = _quality_metrics(pooled)
    evidence = {
        "mixes": [s["id"] for s in scored],
        "scored_s": round(pooled["scored_s"], 3),
        "missed_s": round(pooled["missed_s"], 3),
        "false_alarm_s": round(pooled["false_alarm_s"], 3),
        "confusion_s": round(pooled["confusion_s"], 3),
        "collar": COLLAR_S,
        "threshold": report.get("threshold"),
        "cluster_threshold": report.get("cluster_threshold"),
        "max_speakers": report.get("max_speakers"),
        "chunk_seconds": report.get("chunk_seconds"),
        "num_threads": report.get("num_threads"),
        "segmentation_model": report.get("segmentation_model"),
        "embedding_model": report.get("embedding_model"),
    }
    if not _is_mock(entry):
        audio_s = sum(float(s["audio_seconds"]) for s in scored)
        if audio_s <= 0:
            raise ValueError("aggregate audio_seconds must be > 0")
        metrics["rtf"] = make_metric(unit="ratio", better="lower",
                                     value=sum(float(s["median_ms"]) for s in scored) / (audio_s * 1000.0))
        metrics["load_ms"] = make_metric(unit="ms", better="lower", value=float(report["load_ms"]))
        for name, key in (("rss_before", "rss_before_bytes"), ("rss_loaded", "rss_loaded_bytes"),
                          ("rss_peak", "rss_peak_bytes"), ("rss_delta_bytes", "rss_delta_bytes")):
            metrics[name] = make_metric(unit="bytes", better="lower", value=int(report[key]))
    return make_case(suite=SUITE, case=case_name(entry, "all"), dims=_dims(entry, "all", "aggregate"),
                     metrics=metrics, evidence=evidence)


def cases_from_report(entry: dict, report: dict, mixes: list[dict]) -> list[dict]:
    """One case per expected mix plus the aggregate, from a bench report."""
    results = report.get("mixes") if isinstance(report, dict) else None
    if not isinstance(results, list):
        return _non_ok(entry, [m["id"] for m in mixes], "failed", "bench report must hold a 'mixes' list")
    by_id = {r.get("id"): r for r in results if isinstance(r, dict)}
    cases: list[dict] = []
    scored: list[dict] = []
    for mix in mixes:
        found = by_id.get(mix["id"])
        if found is None:
            cases += _non_ok(entry, [mix["id"]], "failed", "bench report has no result for this mix")[:1]
            continue
        try:
            result = _score(found, mix)
            cases.append(mix_case(entry, report, found, mix, scored=result))
            scored.append({"id": mix["id"], "der": result, "median_ms": found["median_ms"],
                           "audio_seconds": found["audio_seconds"]})
        except (KeyError, TypeError, ValueError) as exc:
            reason = f"malformed bench result: {type(exc).__name__}: {exc}"
            cases += _non_ok(entry, [mix["id"]], "failed", reason)[:1]
    agg_name, agg_dims = case_name(entry, "all"), _dims(entry, "all", "aggregate")
    if len(scored) != len(mixes):
        cases.append(make_case(suite=SUITE, case=agg_name, dims=agg_dims, status="failed",
                               error="aggregate needs every mix"))
        return cases
    try:
        cases.append(aggregate_case(entry, report, scored))
    except (KeyError, TypeError, ValueError) as exc:
        cases.append(make_case(suite=SUITE, case=agg_name, dims=agg_dims, status="failed",
                               error=f"malformed bench result: {type(exc).__name__}: {exc}"))
    return cases


def _planned_mix_ids(manifest: dict, entry: dict) -> list[str]:
    if entry["mixes"] == "synthetic":
        return [SYNTHETIC_MIX_ID]
    return [m["id"] for m in manifest["mixes"] if m["smoke"] or entry["mixes"] == "all"]


@register_suite(SUITE)
def run_diarization(ctx: RunContext) -> list[dict]:
    opts = ctx.options
    plan = plan_diarization_matrix(ctx.tier, ctx.runtime)
    manifest = load_diarization_manifest(Path(opts.get("manifest") or DEFAULT_DIARIZATION_MANIFEST_PATH))
    ids = [_planned_mix_ids(manifest, e) for e in plan]

    cases: list[dict] = []
    for idx, entry in enumerate(plan):
        reason = entry["not_exercised"] or RUST_REASON
        cases.extend(_non_ok(entry, ids[idx], "not_exercised", reason))
    return cases
