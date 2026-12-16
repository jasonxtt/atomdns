#!/usr/bin/env bash
# benchrun.sh <bin> <label> [scenarios...]: runs the scenarios into a fresh
# results directory, stops at the first failed one, prints the summary lines.
set -euo pipefail
BIN=$1; LABEL=$2; shift 2
KIT=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$HOME/bench/results"
OUTDIR=$HOME/bench/results/$LABEL-$(date +%Y%m%d-%H%M%S)
mkdir "$OUTDIR"
for s in "$@"; do
  if ! OUTDIR=$OUTDIR "$KIT/scenarios.sh" "$BIN" "$s" "$LABEL" > "$OUTDIR/$s.log" 2>&1; then
    echo "$LABEL-$s FAILED:"; tail -20 "$OUTDIR/$s.log"; exit 1
  fi
done
for s in "$@"; do
  printf '%s-%s ' "$LABEL" "$s"; grep -h -E "SUMMARY|PHASE|cold_rss|idle_rss" "$OUTDIR/$s.txt" | tr '\n' ' '; echo
done
echo "results: $OUTDIR"
