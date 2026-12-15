#!/usr/bin/env bash
# Home-scale scenarios on one Linux box: SUT pinned to CPU 0, mock upstream + load on CPUs 2-3.
#   scenarios.sh <atomdns binary> <scenario: cold|s2a|s6|loss|down> <label>
# Results: ~/bench/results/<label>-<scenario>.txt
set -euo pipefail
BIN=$1; SCEN=$2; LABEL=$3
KIT=$(cd "$(dirname "$0")" && pwd)
LOAD=${DNSLOAD:-$HOME/dnsload}
SRC=${CONFIG_SRC:-$KIT/../../config/full/config_rust}
WORK=$(mktemp -d /tmp/atomdns-bench-XXXX)
OUT=$HOME/bench/results/$LABEL-$SCEN.txt
mkdir -p "$(dirname "$OUT")"
DNS=15353; API=19099; UP=15300
python3 -I "$KIT/prepare_atomdns.py" "$SRC" "$WORK/root" --upstream 127.0.0.1:$UP --dns-port $DNS >/dev/null
sed -i "s|http: \"0.0.0.0:9099\"|http: \"127.0.0.1:$API\"|; s|file: \"/tmp/mosdns.log\"|file: \"$WORK/atomdns.log\"|" "$WORK/root/config_custom.yaml"
# Optional config edit for experiments, e.g. PREP_HOOK='sed -i ... "$ROOT/sub_config/cache.yaml"'
if [ -n "${PREP_HOOK:-}" ]; then ROOT="$WORK/root" bash -c "$PREP_HOOK"; fi
case $SCEN in
  s6) MOCKARGS="--delay-ms 15 --ttl 60" ;;
  loss) MOCKARGS="--delay-ms 15 --ttl 60 --loss 0.05" ;;
  down) MOCKARGS="--delay-ms 15 --ttl 60 --down-from 20 --down-to 50" ;;
  *) MOCKARGS="--ttl 300" ;;
esac
taskset -c 3 "$LOAD" mock --listen 127.0.0.1:$UP $MOCKARGS > "$WORK/mock.log" 2>&1 &
MOCK=$!
taskset -c 0 "$BIN" start -d "$WORK/root" -c config_custom.yaml > "$WORK/stdout.log" 2>&1 &
SUT=$!
cleanup() { kill $SUT $MOCK 2>/dev/null || true; wait 2>/dev/null || true; rm -rf "$WORK"; }
trap cleanup EXIT
for _ in $(seq 1 120); do
  (exec 3<>/dev/tcp/127.0.0.1/$API) 2>/dev/null && break; sleep 0.5
done
sleep 5
rss() { awk '/VmRSS/{printf "%.1f", $2/1024}' /proc/$SUT/status; }
{
echo "label=$LABEL scenario=$SCEN bin=$BIN"
echo "cold_rss_mb=$(rss) threads=$(ls /proc/$SUT/task | wc -l)"
CACHES=$(for t in cache_all cache_all_noleak cache_cn cache_google cache_google_node cache_cnmihomo; do printf 'http://127.0.0.1:%s/plugins/%s/flush,' $API $t; done)
R="taskset -c 2 $LOAD run --server 127.0.0.1:$DNS --pid $SUT"
case $SCEN in
  cold) sleep 10; echo "idle_rss_mb=$(rss)" ;;
  s2a) $R --workload unique --rate 3000 --secs 120 --flush-at 121 --flush-url "$CACHES" --tail 15 ;;
  s6) $R --workload mixed --rate 10000 --secs 300 ;;
  loss) $R --workload unique --rate 500 --secs 60 ;;
  down) $R --workload unique --rate 500 --secs 80 ;;
  hot) $R --workload hot --rate 1000 --secs 15 >/dev/null; $R --workload hot --rate 150000 --secs 15 ;;
esac
grep -c . "$WORK/mock.log" >/dev/null && { echo "--- mock"; cat "$WORK/mock.log" | awk '{print}' | tail -100; }
} 2>&1 | tee "$OUT" | grep -E 'SUMMARY|cold_rss|idle_rss|flush' || true
