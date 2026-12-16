#!/usr/bin/env bash
# coldprobe.sh <bin>: start atomdns on CPU 1 with the bench config on spare ports, print memory composition.
set -euo pipefail
BIN=$1; KIT=$(cd "$(dirname "$0")" && pwd)
W=$(mktemp -d /tmp/coldprobe-XXXX)
python3 -I $KIT/prepare_atomdns.py $KIT/../../config/full/config_rust $W/root --upstream 127.0.0.1:25300 --dns-port 25353 >/dev/null
sed -i "s|http: \"0.0.0.0:9099\"|http: \"127.0.0.1:29099\"|; s|file: \"/tmp/mosdns.log\"|file: \"$W/atomdns.log\"|" $W/root/config_custom.yaml
if [ -n "${PREP_HOOK:-}" ]; then ROOT="$W/root" bash -c "$PREP_HOOK"; fi
taskset -c 1 $BIN start -d $W/root -c config_custom.yaml > $W/out.log 2>&1 &
P=$!
for _ in $(seq 1 120); do (exec 3<>/dev/tcp/127.0.0.1/29099) 2>/dev/null && break; sleep 0.5; done
sleep 8
grep -E "^(Rss|Pss_Anon|Pss_File|Anonymous)" /proc/$P/smaps_rollup
awk "/^[0-9a-f]+-/{name=\$6} /^Rss:/{r[name]+=\$2} END{for(n in r) if(r[n]>500) printf \"%8d kB %s\n\", r[n], n}" /proc/$P/smaps | sort -rn | head -12
kill $P; wait $P 2>/dev/null || true; rm -rf $W
