#!/usr/bin/env bash
# Home-scale scenarios on one Linux box: SUT pinned to CPU 0, mock upstream + load on CPUs 2-3.
#   OUTDIR=<fresh dir> scenarios.sh <atomdns binary> <scenario: cold|s2a|s6|loss|down|down2> <label>
# down: the only upstream is silent 20-50 s. down2: upstream entries alternate between two
# mocks and the second is silent 20-50 s (its "mock2" lines show it gets queries again).
# Results: $OUTDIR/<scenario>.txt (never overwritten). Fails (non-zero) when the
# program does not come up, dies, a flush fails or no summary is produced.
# RUN_ID (default 1) fixes the generated names so runs compare like for like.
set -euo pipefail
BIN=$1; SCEN=$2; LABEL=$3
RUN_ID=${RUN_ID:-1}
KIT=$(cd "$(dirname "$0")" && pwd)
LOAD=${DNSLOAD:-$HOME/dnsload}
SRC=${CONFIG_SRC:-$KIT/../../config/full/config_rust}
WORK=$(mktemp -d /tmp/atomdns-bench-XXXX)
OUT=${OUTDIR:?set OUTDIR to a fresh results directory}/$SCEN.txt
mkdir -p "$OUTDIR"
if [ -e "$OUT" ]; then echo "$OUT exists" >&2; exit 1; fi
DNS=15353; API=19099; UP=15300; UP2=15301
SECOND=; [ "$SCEN" = down2 ] && SECOND="--upstream2 127.0.0.1:$UP2"
python3 -I "$KIT/prepare_atomdns.py" "$SRC" "$WORK/root" --upstream 127.0.0.1:$UP $SECOND --dns-port $DNS >/dev/null
sed -i "s|http: \"0.0.0.0:9099\"|http: \"127.0.0.1:$API\"|; s|file: \"/tmp/mosdns.log\"|file: \"$WORK/atomdns.log\"|" "$WORK/root/config_custom.yaml"
# Optional config edit for experiments, e.g. PREP_HOOK='sed -i ... "$ROOT/sub_config/cache.yaml"'
if [ -n "${PREP_HOOK:-}" ]; then ROOT="$WORK/root" bash -c "$PREP_HOOK"; fi
case $SCEN in
  s6) MOCKARGS="--delay-ms 15 --ttl 60" ;;
  loss) MOCKARGS="--delay-ms 15 --ttl 60 --loss 0.05" ;;
  down) MOCKARGS="--delay-ms 15 --ttl 60 --down-from 20 --down-to 50" ;;
  down2) MOCKARGS="--delay-ms 15 --ttl 60" ;;
  *) MOCKARGS="--ttl 300" ;;
esac
MOCK=; MOCK2=
taskset -c 0 "$BIN" start -d "$WORK/root" -c config_custom.yaml > "$WORK/stdout.log" 2>&1 &
SUT=$!
cleanup() { kill $SUT $MOCK $MOCK2 2>/dev/null || true; wait 2>/dev/null || true; rm -rf "$WORK"; }
trap cleanup EXIT
up=0
for _ in $(seq 1 120); do
  if (exec 3<>/dev/tcp/127.0.0.1/$API) 2>/dev/null && ss -lun | grep -q ":$DNS\b"; then up=1; break; fi
  kill -0 $SUT 2>/dev/null || break
  sleep 0.5
done
if [ $up != 1 ]; then echo "SUT did not come up on DNS $DNS / API $API" >&2; tail -20 "$WORK/stdout.log" >&2; exit 1; fi
sleep 5
# The mocks start right before the load so their outage windows line up with its phases.
taskset -c 3 "$LOAD" mock --listen 127.0.0.1:$UP $MOCKARGS > "$WORK/mock.log" 2>&1 &
MOCK=$!
if [ "$SCEN" = down2 ]; then
  taskset -c 3 "$LOAD" mock --listen 127.0.0.1:$UP2 --delay-ms 15 --ttl 60 --down-from 20 --down-to 50 > "$WORK/mock2.log" 2>&1 &
  MOCK2=$!
fi
rss() { awk '/VmRSS/{printf "%.1f", $2/1024}' /proc/$SUT/status; }
{
echo "label=$LABEL scenario=$SCEN bin=$BIN"
echo "cold_rss_mb=$(rss) threads=$(ls /proc/$SUT/task | wc -l)"
CACHES=$(for t in cache_all cache_all_noleak cache_cn cache_google cache_google_node cache_cnmihomo; do printf 'http://127.0.0.1:%s/plugins/%s/flush,' $API $t; done)
R="taskset -c 2 $LOAD run --server 127.0.0.1:$DNS --pid $SUT --run-id $RUN_ID"
case $SCEN in
  cold) sleep 10; echo "idle_rss_mb=$(rss)" ;;
  s2a) $R --workload unique --rate 3000 --secs 120 --flush-at 121 --flush-url "$CACHES" --tail 15 ;;
  s6) $R --workload mixed --rate 10000 --secs 300 ;;
  loss) $R --workload unique --rate 500 --secs 60 ;;
  down|down2) $R --workload unique --rate 500 --secs 80 --phases 20,50 --recover-at 50 ;;
  hot) $R --workload hot --rate 1000 --secs 15 >/dev/null; $R --workload hot --rate 150000 --secs 15 ;;
esac
kill -0 $SUT 2>/dev/null || { echo "SUT exited during the run" >&2; exit 1; }
# Optional look at the live program, e.g. AFTER_HOOK='curl -s "$API/api/v2/audit/rank/slowest"'
if [ -n "${AFTER_HOOK:-}" ]; then echo "--- after hook"; API="http://127.0.0.1:$API" bash -c "$AFTER_HOOK"; fi
echo "--- mock"; tail -100 "$WORK/mock.log"
if [ -n "$MOCK2" ]; then echo "--- mock2"; sed 's/^mock /mock2 /' "$WORK/mock2.log" | tail -100; fi
} 2>&1 | tee "$OUT" | grep -E 'SUMMARY|PHASE|cold_rss|idle_rss|flush'
grep -qE 'SUMMARY|idle_rss' "$OUT" || { echo "no summary in $OUT" >&2; exit 1; }
