#!/usr/bin/env bash
# benchrun.sh <bin> <label> [scenarios...]  -- runs scenarios sequentially, prints summary lines
BIN=$1; LABEL=$2; shift 2
cd ~/atomdns-work/tools/bench
for s in "$@"; do ./scenarios.sh "$BIN" "$s" "$LABEL" >/dev/null 2>&1; done
cd ~/bench/results
for s in "$@"; do printf "%s-%s " $LABEL $s; grep -h -E "SUMMARY|cold_rss|idle_rss" $LABEL-$s.txt | tr "\n" " "; echo; done
