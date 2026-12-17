"""``meetings`` suite: meeting notes/chat quality gates and latency (``evals/meeting_sim``).

Stdlib only; never imports ``localflow`` (``docs/plans/PLAN-perf-evals.md`` §5.3).
Cases come from :mod:`evals.perf.adapters.meeting_gates`: ``meetings/gate/M1``
… ``M14`` (pooled rate + Wilson interval) and ``meetings/timings/<runtime>``
(``stop_to_notes_ms``, ``chat_ms``, ``llm_call_ms``, ``llm_calls_per_meeting``).

* **Rust**, existing run: ``options["rust_run_dir"]`` (env
  ``LF_PERF_MEETING_RUST_RUN_DIR``) or ``options["run_dir"]`` (env
  ``LF_PERF_MEETING_RUN_DIR``) adapts an existing run directory's ``gates.json``
  and ``rK/results/*.json``. A run dir without ``gates.json`` is scored with
  ``gates.py`` first (pure Python 3.11+ stdlib).
* **Rust**, live: runs the eval-only example binary
  ``rust/lf-meetings-backend/examples/meeting_sim`` (or ``options["driver_cmd"]``)
  over the scenario matrix, then scores with ``gates.py``. The binary is
  ``options["meeting_sim_bin"]`` (env ``LF_PERF_MEETING_SIM_BIN``), else
  ``rust/target/{release,debug}/examples/meeting_sim``; build it with
  ``cargo build -p lf-meetings-backend --example meeting_sim``. A missing binary
  or unreachable Ollama/model makes every case ``not_exercised``.

``RunContext.options`` (all optional): ``run_dir``, ``rust_run_dir``,
``ollama_url``, ``llm_model``, ``driver_cmd``, ``meeting_sim_bin``,
``python`` (env ``LF_PERF_PYTHON``), ``sut`` (env ``SIM_SUT``, default the
repo root), ``scenarios`` (list or comma string of ids; default all),
``repeats`` (default 1 on smoke, 3 on nightly/deep), ``output_dir`` (env
``LF_PERF_MEETING_OUT``; default a new temp dir, kept for inspection),
``timeout_s`` (per driver run, default 1800), ``ollama_timeout_s``.
"""

from __future__ import annotations

import json
import os
import shlex
import shutil
import subprocess
import sys
import tempfile
import urllib.error
import urllib.request
from pathlib import Path

from ..adapters.meeting_gates import failed_cases, load_run_dir, not_exercised_cases
from ..registry import RunContext, register_suite

SUITE = "meetings"
SIM_DIR = Path(__file__).resolve().parents[2] / "meeting_sim"
GATES = SIM_DIR / "gates.py"
SCENARIOS = SIM_DIR / "scenarios.json"
DEFAULT_OLLAMA_URL = "http://127.0.0.1:11434"
DEFAULT_MODEL = "llama3.2:3b"
TIER_REPEATS = {"smoke": 1, "nightly": 3, "deep": 3}
DEFAULT_TIMEOUT_S = 1800
GATES_TIMEOUT_S = 300
OLLAMA_TIMEOUT_S = 2.0
ERROR_TAIL = 800
RUST_BIN_ENV = "LF_PERF_MEETING_SIM_BIN"
RUST_RUN_DIR_ENV = "LF_PERF_MEETING_RUST_RUN_DIR"
RUST_BUILD_HINT = "cargo build --manifest-path rust/Cargo.toml -p lf-meetings-backend --example meeting_sim"
RUST_REASON = f"Rust meeting_sim example binary not found (build it: `{RUST_BUILD_HINT}`, or set {RUST_BIN_ENV})"
PYTHON_RETIRED_REASON = "Python runtime has been retired"


# --------------------------------------------------------------------------
# Environment checks
# --------------------------------------------------------------------------


def model_available(names: list[str], model: str) -> bool:
    """True if ``model`` is among Ollama's tag names (``x`` matches ``x:latest``)."""
    if model in names:
        return True
    if ":" not in model:
        return f"{model}:latest" in names
    base, _, tag = model.partition(":")
    return tag == "latest" and base in names


def ollama_status(url: str, model: str, *, timeout: float = OLLAMA_TIMEOUT_S) -> tuple[bool, str]:
    """``(ok, reason)``: is Ollama at ``url`` up and serving ``model``?"""
    tags = url.rstrip("/") + "/api/tags"
    try:
        with urllib.request.urlopen(tags, timeout=timeout) as resp:
            data = json.loads(resp.read().decode("utf-8"))
    except (OSError, ValueError, urllib.error.URLError) as exc:
        return False, f"Ollama not reachable at {url} ({type(exc).__name__}: {exc})"
    models = data.get("models") if isinstance(data, dict) else None
    if not isinstance(models, list):
        return False, f"Ollama at {url}: unexpected /api/tags response"
    names = [str(m.get("name") or m.get("model") or "") for m in models if isinstance(m, dict)]
    if not model_available(names, model):
        return False, f"Ollama model {model!r} not available at {url} (`ollama pull {model}`)"
    return True, "ok"


def rust_sim_binary(ctx: RunContext) -> Path | None:
    """The ``meeting_sim`` example binary (option, env, then SUT release/debug build), or ``None``."""
    chosen = ctx.options.get("meeting_sim_bin") or os.environ.get(RUST_BIN_ENV)
    if chosen:
        path = Path(chosen).expanduser()
        return path.resolve() if path.is_file() else None
    exe = "meeting_sim.exe" if sys.platform == "win32" else "meeting_sim"
    sut = _sut(ctx)
    for profile in ("release", "debug"):
        path = sut / "rust" / "target" / profile / "examples" / exe
        if path.is_file():
            return path.resolve()
    return None


# --------------------------------------------------------------------------
# Matrix
# --------------------------------------------------------------------------


def plan_repeats(tier: str, override: object = None) -> int:
    if override not in (None, ""):
        n = int(override)  # type: ignore[call-overload]
        if n < 1:
            raise ValueError(f"meetings repeats must be >= 1, got {override!r}")
        return n
    if tier not in TIER_REPEATS:
        raise ValueError(f"unknown tier {tier!r}")
    return TIER_REPEATS[tier]


def load_scenarios(path: Path = SCENARIOS) -> list[dict]:
    with Path(path).open(encoding="utf-8") as fh:
        return list(json.load(fh)["scenarios"])


def plan_scenarios(all_scenarios: list[dict], override: object = None) -> list[dict]:
    """Scenarios to run (``override``: list or comma string of ids, default all)."""
    if override in (None, "", []):
        return list(all_scenarios)
    ids = override.split(",") if isinstance(override, str) else list(override)  # type: ignore[arg-type]
    ids = [str(x).strip() for x in ids if str(x).strip()]
    by_id = {s["id"]: s for s in all_scenarios}
    unknown = [x for x in ids if x not in by_id]
    if unknown:
        raise ValueError(f"unknown meeting scenario(s): {', '.join(unknown)}")
    return [by_id[x] for x in dict.fromkeys(ids)]


def _python(ctx: RunContext) -> str:
    return str(ctx.options.get("python") or os.environ.get("LF_PERF_PYTHON") or sys.executable)


def _sut(ctx: RunContext) -> Path:
    return Path(ctx.options.get("sut") or os.environ.get("SIM_SUT") or ctx.repo_root).expanduser().resolve()


def driver_command(ctx: RunContext) -> list[str] | None:
    custom = ctx.options.get("driver_cmd")
    if custom:
        return shlex.split(custom) if isinstance(custom, str) else [str(x) for x in custom]
    binary = rust_sim_binary(ctx)
    return [str(binary)] if binary is not None else None


def _tail(text: str | bytes | None) -> str:
    if isinstance(text, bytes):
        text = text.decode("utf-8", errors="replace")
    return (text or "").strip()[-ERROR_TAIL:]


def _env(sut: Path, url: str | None = None, model: str | None = None) -> dict:
    env = dict(os.environ)
    env.update(SIM_SUT=str(sut), PYTHONUTF8="1")
    if url:
        env["SIM_LLM_URL"] = url
    if model:
        env["SIM_LLM_MODEL"] = model
    return env


def run_drivers(ctx: RunContext, run_dir: Path, scenarios_file: Path, ids: list[str], repeats: int,
                *, sut: Path, url: str, model: str, timeout: float, base: list[str] | None = None) -> list[dict]:
    """Run the driver (``base``, default :func:`driver_command`) for every repeat × scenario.

    Returns the failed runs. A failed run leaves no result file, which
    ``gates.py`` counts against M1.
    """
    base = base or driver_command(ctx) or []
    env = _env(sut, url, model)
    failures: list[dict] = []
    with (run_dir / "matrix.log").open("a", encoding="utf-8") as log:
        for k in range(1, repeats + 1):
            # Created up front so gates.py sees the repeat even if every driver run in it fails.
            (run_dir / f"r{k}" / "results").mkdir(parents=True, exist_ok=True)
            for sid in ids:
                out = run_dir / f"r{k}" / "results" / f"{sid}.json"
                cmd = [*base, "--scenario", sid, "--out", str(out), "--sut", str(sut),
                       "--scenarios", str(scenarios_file), "--llm-url", url, "--llm-model", model, "--cleanup"]
                try:
                    proc = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout,
                                          cwd=str(SIM_DIR), env=env, check=False)
                except subprocess.TimeoutExpired as exc:
                    log.write(f"NOT_EXERCISED r{k} {sid} timeout {timeout:g}s\n")
                    failures.append({"repeat": f"r{k}", "scenario": sid, "error": f"timeout after {timeout:g}s",
                                     "tail": _tail(exc.stderr)})
                    continue
                except OSError as exc:
                    failures.append({"repeat": f"r{k}", "scenario": sid, "error": f"cannot run driver: {exc}"})
                    continue
                log.write(proc.stdout + proc.stderr)
                if proc.returncode != 0 or not out.is_file():
                    log.write(f"NOT_EXERCISED r{k} {sid} exit {proc.returncode}\n")
                    failures.append({"repeat": f"r{k}", "scenario": sid, "error": f"exit {proc.returncode}",
                                     "tail": _tail(proc.stderr or proc.stdout)})
        log.write("MATRIX_DONE\n")
    return failures


def run_gates(ctx: RunContext, run_dir: Path, *, sut: Path, scenarios_file: Path = SCENARIOS) -> None:
    """Score ``run_dir`` with ``gates.py`` (writes ``run_dir/gates.json``); raises on failure."""
    cmd = [_python(ctx), str(GATES), str(run_dir), "--sut", str(sut), "--scenarios", str(scenarios_file),
           "--json", str(run_dir / "gates.json")]
    proc = subprocess.run(cmd, capture_output=True, text=True, timeout=GATES_TIMEOUT_S,
                          cwd=str(SIM_DIR), env=_env(sut), check=False)
    if proc.returncode != 0:
        raise RuntimeError(f"gates.py exit {proc.returncode}: {_tail(proc.stderr or proc.stdout)}")


def _output_dir(opts: dict) -> Path:
    chosen = opts.get("output_dir") or os.environ.get("LF_PERF_MEETING_OUT")
    if chosen:
        path = Path(chosen).expanduser().resolve()
        path.mkdir(parents=True, exist_ok=True)
        return path
    return Path(tempfile.mkdtemp(prefix="lf-perf-meetings-")).resolve()


# --------------------------------------------------------------------------
# Entry points
# --------------------------------------------------------------------------


def adapt_run_dir(ctx: RunContext, run_dir: Path, evidence: dict | None = None) -> list[dict]:
    runtime = ctx.runtime
    if not run_dir.is_dir():
        return failed_cases(runtime, f"meeting run dir {run_dir} does not exist")
    ev = {"run_dir": str(run_dir), **(evidence or {})}
    if not (run_dir / "gates.json").is_file():
        if not any(run_dir.glob("r*/results/*.json")):
            return failed_cases(runtime, f"{run_dir}: no gates.json and no rK/results/*.json")
        scen = run_dir / "scenarios.json"
        try:
            run_gates(ctx, run_dir, sut=_sut(ctx), scenarios_file=scen if scen.is_file() else SCENARIOS)
        except (OSError, RuntimeError, subprocess.SubprocessError) as exc:
            cases = failed_cases(runtime, f"gates.py failed: {exc}", timings=False)
            return cases + load_run_dir(run_dir, runtime=runtime, evidence=ev)[-1:]
    return load_run_dir(run_dir, runtime=runtime, evidence=ev)


def _llm(opts: dict) -> tuple[str, str]:
    url = str(opts.get("ollama_url") or os.environ.get("LF_PERF_OLLAMA_URL") or DEFAULT_OLLAMA_URL)
    model = str(opts.get("llm_model") or os.environ.get("LF_PERF_OLLAMA_MODEL") or DEFAULT_MODEL)
    return url, model


def run_rust(ctx: RunContext) -> list[dict]:
    """Rust: a recorded run dir, else ``driver_cmd`` / the ``meeting_sim`` example binary."""
    opts = ctx.options
    run_dir = (
        opts.get("rust_run_dir")
        or os.environ.get(RUST_RUN_DIR_ENV)
        or opts.get("run_dir")
        or os.environ.get("LF_PERF_MEETING_RUN_DIR")
    )
    if run_dir:
        return adapt_run_dir(ctx, Path(run_dir).expanduser().resolve())
    url, model = _llm(opts)
    sut = _sut(ctx)
    if opts.get("driver_cmd"):
        base = driver_command(ctx)
        assert base is not None
        return run_matrix(ctx, base, url=url, model=model, sut=sut)
    binary = rust_sim_binary(ctx)
    if binary is None:
        chosen = opts.get("meeting_sim_bin") or os.environ.get(RUST_BIN_ENV)
        reason = f"{RUST_BIN_ENV}={chosen} is not a file" if chosen else RUST_REASON
        return not_exercised_cases(ctx.runtime, reason)
    ok, reason = ollama_status(url, model, timeout=float(opts.get("ollama_timeout_s", OLLAMA_TIMEOUT_S)))
    if not ok:
        return not_exercised_cases(ctx.runtime, reason)
    return run_matrix(ctx, [str(binary)], url=url, model=model, sut=sut, evidence={"meeting_sim_bin": str(binary)})


def run_matrix(ctx: RunContext, base: list[str], *, url: str, model: str, sut: Path,
               evidence: dict | None = None) -> list[dict]:
    """Run ``base`` (the Rust ``meeting_sim`` binary or custom driver) over the matrix, then score it."""
    opts = ctx.options
    runtime = ctx.runtime
    scenarios = plan_scenarios(load_scenarios(), opts.get("scenarios"))
    repeats = plan_repeats(ctx.tier, opts.get("repeats"))
    run_dir = _output_dir(opts)
    # Clear stale outputs if reusing an existing output directory so gates.py / adapt_run_dir
    # never score leftover rK/results/*.json or an old gates.json.
    for stale in (run_dir / "gates.json", run_dir / "matrix.log"):
        if stale.is_file() and not stale.is_symlink():
            stale.unlink()
    for stale_repeat in run_dir.glob("r*"):
        if stale_repeat.is_dir() and not stale_repeat.is_symlink() and stale_repeat.name[1:].isdigit():
            shutil.rmtree(stale_repeat)
    # gates.py counts every scenario in the file, so a subset run gets its own file.
    scenarios_file = run_dir / "scenarios.json"
    scenarios_file.write_text(json.dumps({"scenarios": scenarios}, indent=1), encoding="utf-8")
    ids = [s["id"] for s in scenarios]
    failures = run_drivers(ctx, run_dir, scenarios_file, ids, repeats, sut=sut, url=url, model=model,
                           timeout=float(opts.get("timeout_s", DEFAULT_TIMEOUT_S)), base=base)
    if len(failures) == repeats * len(ids):
        first = failures[0]
        return failed_cases(runtime, f"every driver run failed (first: {first['scenario']} {first['error']}: "
                                     f"{first.get('tail', '')})".strip())
    ev = {"repeats": repeats, "scenarios": ids, "llm_model": model, "driver_failures": failures, **(evidence or {})}
    return adapt_run_dir(ctx, run_dir, ev)


@register_suite(SUITE)
def run_meetings(ctx: RunContext) -> list[dict]:
    if ctx.runtime == "rust":
        return run_rust(ctx)
    run_dir = ctx.options.get("run_dir") or os.environ.get("LF_PERF_MEETING_RUN_DIR")
    if run_dir:
        return adapt_run_dir(ctx, Path(run_dir).expanduser().resolve())
    return not_exercised_cases(ctx.runtime, PYTHON_RETIRED_REASON)
