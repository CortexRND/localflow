#!/bin/bash
# Run the Rust meeting_sim example for every scenario x repeat into $OUT/rK/results/<scenario>.json.
#
# Settings (flag wins over env; env wins over default):
#   --out DIR          / OUT              run dir (default: ~/sim-runs/$(cat ~/sim-runs/CURRENT) if that file exists)
#   --sut DIR          / SIM_SUT          LocalFlow checkout under test (default: this repo)
#   --repeats N        / REPEATS          repeats per scenario (default 3)
#   --bin BIN          / MEETING_SIM_BIN  pre-built meeting_sim binary (default: build via cargo)
#   --scenarios "a b"  / SCENARIOS        scenario ids (default: the seven in scenarios.json)
#   SIM_LLM_URL, SIM_LLM_MODEL are passed through to meeting_sim.
set -u
HERE="$(cd "$(dirname "$0")" && pwd)"
SIM_SUT="${SIM_SUT:-$(cd "$HERE/../.." && pwd)}"
REPEATS="${REPEATS:-3}"
MEETING_SIM_BIN="${MEETING_SIM_BIN:-}"
SCENARIOS="${SCENARIOS:-pricing-review eng-standup one-on-one incident-retro design-standup-nonotes vendor-call-micfallback launch-sync-diarized}"
OUT="${OUT:-}"
while [ $# -gt 0 ]; do
  case "$1" in
    --out) OUT="$2"; shift 2 ;;
    --sut) SIM_SUT="$2"; shift 2 ;;
    --repeats) REPEATS="$2"; shift 2 ;;
    --bin) MEETING_SIM_BIN="$2"; shift 2 ;;
    --scenarios) SCENARIOS="$2"; shift 2 ;;
    *) echo "run_matrix.sh: unknown argument $1" >&2; exit 2 ;;
  esac
done
if [ -z "$OUT" ] && [ -f "$HOME/sim-runs/CURRENT" ]; then
  OUT="$HOME/sim-runs/$(cat "$HOME/sim-runs/CURRENT")"
fi
if [ -z "$OUT" ]; then
  echo "run_matrix.sh: set OUT or pass --out DIR" >&2; exit 2
fi
case "$OUT" in "~") OUT="${HOME:?}" ;; "~/"*) OUT="${HOME:?}/${OUT#~/}" ;; esac
case "$SIM_SUT" in "~") SIM_SUT="${HOME:?}" ;; "~/"*) SIM_SUT="${HOME:?}/${SIM_SUT#~/}" ;; esac
mkdir -p "$OUT" || exit 2
OUT="$(cd "$OUT" && pwd)" || exit 2
SIM_SUT="$(cd "$SIM_SUT" && pwd)" || exit 2
if [ -z "$MEETING_SIM_BIN" ]; then
  cargo build --manifest-path "$SIM_SUT/rust/Cargo.toml" --release -p lf-meetings-backend --example meeting_sim || exit 2
  MEETING_SIM_BIN="$SIM_SUT/rust/target/release/examples/meeting_sim"
fi
export SIM_SUT
cd "$HERE" || exit 2
for k in $(seq 1 "$REPEATS"); do for s in $SCENARIOS; do
  timeout 1800 "$MEETING_SIM_BIN" --sut "$SIM_SUT" --scenario "$s" --out "$OUT/r$k/results/$s.json" >> "$OUT/matrix.log" 2>&1 || echo "NOT_EXERCISED r$k $s exit $?" >> "$OUT/matrix.log"
done; done; echo MATRIX_DONE >> "$OUT/matrix.log"
