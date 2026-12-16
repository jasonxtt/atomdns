#!/usr/bin/env bash
# smokecheck.sh: checks an instance started by smoke.sh (DNS 25353, API 127.0.0.1:29099).
# AUTH=user:pass when it runs with ATOMDNS_WEB_USER/PASS; SOCKS_LOG=<socks5.py log>
# when it runs with SOCKS5=. Prints one line per check; exits non-zero if any failed.
set -u
D=25353; A=http://127.0.0.1:29099; fail=0
ok() { printf 'ok   %s\n' "$*"; }
bad() { printf 'FAIL %s\n' "$*"; fail=1; }
answers() { dig +time=5 +tries=1 "$@" | awk '/^;; ANSWER SECTION/{f=1;next} /^$/{f=0} f' | wc -l; }
rcode() { dig +time=5 +tries=1 "$@" | sed -n 's/.*status: \([A-Z]*\).*/\1/p'; }
api() { curl -s -o /dev/null -w '%{http_code}' ${AUTH:+-u "$AUTH"} "$@"; }
KIT=$(cd "$(dirname "$0")" && pwd)

if [ -n "${AUTH:-}" ]; then
  c=$(curl -s -o /dev/null -w '%{http_code}' $A/api/v1/audit/status)
  [ "$c" = 401 ] && ok "auth: no credentials -> 401" || bad "auth: no credentials -> $c"
  c=$(curl -s -o /dev/null -w '%{http_code}' -u "${AUTH%%:*}:wrong" $A/api/v1/audit/status)
  [ "$c" = 401 ] && ok "auth: wrong password -> 401" || bad "auth: wrong password -> $c"
else
  c=$(curl -s -o /dev/null -w '%{http_code}' $A/api/v1/audit/status)
  [ "$c" = 200 ] && ok "no auth configured -> 200" || bad "no auth configured -> $c"
fi

for n in www.baidu.com www.qq.com; do
  [ "$(answers @127.0.0.1 -p $D $n A)" -gt 0 ] && ok "udp A $n" || bad "udp A $n"
  [ "$(answers @127.0.0.1 -p $D +tcp $n A)" -gt 0 ] && ok "tcp A $n" || bad "tcp A $n"
done
[ "$(rcode @127.0.0.1 -p $D nxdomain-smoke.invalid A)" = NXDOMAIN ] && ok "nxdomain" || bad "nxdomain"

# Foreign names need the local proxy in FakeIP mode; real-IP mode resolves them over DoH.
[ "$(api -X POST -H 'Content-Type: application/json' -d '{"value":"realip"}' $A/api/v1/flags/dns_mode)" = 200 ] && ok "dns_mode realip" || bad "dns_mode realip"
for n in www.google.com www.github.com; do
  [ "$(answers @127.0.0.1 -p $D $n A)" -gt 0 ] && ok "realip A $n" || bad "realip A $n"
  [ "$(rcode @127.0.0.1 -p $D $n AAAA)" = NOERROR ] && ok "realip AAAA $n" || bad "realip AAAA $n"
done
# Cached repeat should be fast (a dns_mode change flushes the caches, so prime first).
dig @127.0.0.1 -p $D www.baidu.com A >/dev/null
t=$(dig @127.0.0.1 -p $D www.baidu.com A | sed -n 's/;; Query time: \([0-9]*\).*/\1/p')
[ "${t:-999}" -le 5 ] && ok "cached repeat ${t} ms" || bad "cached repeat ${t} ms"

for p in v2/audit/stats v2/audit/stats/windows v1/audit/status v1/audit/capacity v2/audit/logs "v2/audit/logs?limit=5&page=2" \
         "v2/audit/logs/domain?domain=www.baidu.com" v2/audit/rank/domain v2/audit/rank/client v2/audit/rank/domain_set \
         v2/audit/rank/effective v2/audit/rank/slowest; do
  c=$(api "$A/api/$p"); [ "$c" = 200 ] && ok "GET $p" || bad "GET $p -> $c"
done

python3 -I "$KIT/smokeaudit.py" --api $A --dns $D ${AUTH:+--auth "$AUTH"} || fail=1
if [ -n "${SOCKS_LOG:-}" ]; then
  n=$(grep -c '^connect' "$SOCKS_LOG" 2>/dev/null || echo 0)
  [ "$n" -gt 0 ] && ok "socks5: $n connections through the proxy ($(sort -u "$SOCKS_LOG" | tr '\n' ' '))" || bad "socks5: no connections through the proxy"
fi

rss=$(awk '/VmRSS/{print $2}' /proc/"$(pgrep -f 'atomdns start -d /tmp/atomdns-smoke' | head -1)"/status 2>/dev/null)
echo "rss_kb ${rss:-?}"
n=$(cat /tmp/atomdns-smoke/stdout.log /tmp/atomdns-smoke/atomdns.log 2>/dev/null | grep -cE 'panicked| ERROR ')
[ "$n" -eq 0 ] && ok "no ERROR/panic lines" || bad "$n ERROR/panic lines"
exit $fail
