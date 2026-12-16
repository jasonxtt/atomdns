#!/usr/bin/env bash
# smoke.sh <bin> [config_rust dir]: real config, real upstreams, DNS on 25353, API on 127.0.0.1:29099. Leaves it running; prints pid.
set -euo pipefail
BIN=$1; CFG=${2:-$HOME/atomdns-work/config/full/config_rust}; W=/tmp/atomdns-smoke
rm -rf $W; mkdir -p $W
cp -r "$CFG" $W/root
sed -i "s|listen: \":53\"|listen: \":25353\"|; s|http: \"0.0.0.0:9099\"|http: \"127.0.0.1:29099\"|; s|file: \"/tmp/mosdns.log\"|file: \"$W/atomdns.log\"|" $W/root/config_custom.yaml
grep -c 25353 $W/root/config_custom.yaml
cd $W && nohup $BIN start -d $W/root -c config_custom.yaml > $W/stdout.log 2>&1 &
echo pid $!
