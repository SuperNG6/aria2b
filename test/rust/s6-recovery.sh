#!/bin/sh
# 只能在 --network none、CRA2B=false 的临时 docker-aria2 容器内执行。
set -eu
[ -f /.dockerenv ] && [ "$(ls /sys/class/net)" = lo ] || exit 1
if crontab -l 2>/dev/null | grep -q 'restart-aria2b'; then echo '仍有定时重启任务'; exit 1; fi
pid=$(pidof aria2b)
service=/var/run/s6/services/aria2
trap 's6-svc -u "$service"' EXIT
check() {
    [ "$(pidof aria2b)" = "$pid" ] || exit 1
    iptables -C INPUT -m set --match-set bt_blacklist src -j DROP 2>/dev/null
}
stamp() { echo "$(date +%s) $*"; }
check
stamp "start $pid"
ipset create probe_unrelated hash:ip
ipset add probe_unrelated 198.51.100.190
ipset add bt_blacklist 198.51.100.191 timeout 300
for mode in delete flush destroy; do
    if [ "$mode" = flush ]; then
        ipset flush bt_blacklist
    else
        iptables -D INPUT -m set --match-set bt_blacklist src -j DROP
        if [ "$mode" = destroy ]; then ipset destroy bt_blacklist; fi
    fi
    stamp "$mode"
    s6-svc -d "$service"
    sleep 12
    [ -z "$(pidof aria2c || true)" ]
    [ "$(pidof aria2b)" = "$pid" ]
    s6-svc -u "$service"
    for _ in $(seq 1 90); do
        if pidof aria2c >/dev/null && check; then break; fi
        sleep 1
    done
    check
    [ "$(iptables -S INPUT | grep -c 'match-set bt_blacklist src')" = 1 ]
    ipset test probe_unrelated 198.51.100.190
    if [ "$mode" = delete ]; then ipset test bt_blacklist 198.51.100.191; fi
    stamp "repaired $mode pid=$pid aria2c=$(pidof aria2c)"
    sleep 70
done
ipset destroy probe_unrelated
stamp "ok"
