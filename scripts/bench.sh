#!/usr/bin/env bash
# Runs the standard benchmark matrix (spec section 5) and appends results to a CSV.
#
# Usage:   scripts/bench.sh <label> [target]
# Example: scripts/bench.sh floor                    # loadgen -> mock exchange directly
#          scripts/bench.sh step-1 127.0.0.1:8000    # loadgen -> gateway (start the gateway yourself)
#
# Env overrides: RATES, REPEATS, DURATION, WARMUP, MODE, CSV, EXCHANGE_ARGS
set -euo pipefail

LABEL=${1:?usage: scripts/bench.sh <label> [target]}
TARGET=${2:-127.0.0.1:9000}
RATES=${RATES:-"1000 10000 50000 100000"}
REPEATS=${REPEATS:-3}
DURATION=${DURATION:-30}
WARMUP=${WARMUP:-5}
MODE=${MODE:-open}
CSV=${CSV:-results/bench.csv}
EXCHANGE_ARGS=${EXCHANGE_ARGS:-}

cd "$(dirname "$0")/.."
cargo build --release -q
BIN="$(cargo metadata --format-version 1 --no-deps | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')/release"
mkdir -p "$(dirname "$CSV")"

# shellcheck disable=SC2086 # EXCHANGE_ARGS is intentionally word-split
"$BIN/mock-exchange" --listen 127.0.0.1:9000 $EXCHANGE_ARGS 2>/dev/null &
EXCHANGE_PID=$!
trap 'kill $EXCHANGE_PID 2>/dev/null || true' EXIT
sleep 0.5

for rate in $RATES; do
  for run in $(seq 1 "$REPEATS"); do
    echo "=== $LABEL: rate=$rate run=$run/$REPEATS ==="
    "$BIN/loadgen" --target "$TARGET" --rate "$rate" --duration "$DURATION" --warmup "$WARMUP" \
      --mode "$MODE" --label "$LABEL" --csv "$CSV"
    echo
  done
done
echo "Results appended to $CSV"
