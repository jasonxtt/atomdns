#!/usr/bin/env bash
# smoke.sh <bin> [config_rust dir]: real config, real upstreams, DNS on 25353, API on 127.0.0.1:29099,
# local proxy DNS moved to 26666/21053 (nothing listens there, so FakeIP-mode foreign names fail). Leaves it running; prints pid.
set -euo pipefail
BIN=$1; CFG=${2:-$HOME/atomdns-work/config/full/config_rust}; W=/tmp/atomdns-smoke
rm -rf $W; mkdir -p $W
cp -r "$CFG" $W/root
sed -i "s|listen: \":53\"|listen: \":25353\"|; s|http: \"0.0.0.0:9099\"|http: \"127.0.0.1:29099\"|; s|file: \"/tmp/mosdns.log\"|file: \"$W/atomdns.log\"|" $W/root/config_custom.yaml
# Keep clear of a proxy that may already serve the smoke host: local proxy DNS (6666, 1053) goes to unused
# ports, and the requery hooks call this instance's API.
grep -rlE '127\.0\.0\.1:(9099|6666|1053)' $W/root | xargs -r sed -i 's|127\.0\.0\.1:9099|127.0.0.1:29099|g; s|127\.0\.0\.1:6666|127.0.0.1:26666|g; s|127\.0\.0\.1:1053|127.0.0.1:21053|g'
# SOCKS5=host:port routes the proxied upstreams (use_proxy) and rule downloads through it.
if [ -n "${SOCKS5:-}" ]; then
  sed -i "0,/addr: \"\"/s||addr: \"$SOCKS5\"|" $W/root/sub_config/settings.yaml
  grep -c "addr: \"$SOCKS5\"" $W/root/sub_config/settings.yaml
fi
grep -c 25353 $W/root/config_custom.yaml
cd $W && nohup $BIN start -d $W/root -c config_custom.yaml < /dev/null > $W/stdout.log 2>&1 &
echo pid $!
