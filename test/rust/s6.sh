#!/bin/sh
# 使用新的无网络容器，保留镜像内 v2.2.9 作原位回滚。不能指定已有容器。
set -eu
binary=$1
test -x "$binary"
run_test() (
    set -eu
    c=$(docker run -d --network none --cap-add NET_ADMIN \
        -e CRA2B=false -e A2B=true -e DEV=1 -e RUT=false -e UT=false -e SECRET=local-test-only "$1")
    trap 'docker rm -fv "$c" >/dev/null' EXIT
    docker cp "$binary" "$c:/tmp/v3"
    docker exec -i "$c" sh -es <<'SETUP'
test "$(ls /sys/class/net)" = lo
service=/var/run/s6/services/aria2b
for _ in $(seq 1 75); do
    if iptables -C INPUT -m set --match-set bt_blacklist src -j DROP 2>/dev/null; then break; fi
    sleep 1
done
aria2b -v | grep 'v2.2.9'
iptables -C INPUT -m set --match-set bt_blacklist src -j DROP
ipset add bt_blacklist 198.51.100.99 timeout 1800
s6-svc -d "$service"
s6-svwait -D -t 15000 "$service"
mv /usr/local/bin/aria2b /tmp/old
cp /tmp/v3 /usr/local/bin/aria2b
chmod +x /usr/local/bin/aria2b
aria2b -v | grep 'v3\.'
s6-svc -u "$service"
for _ in $(seq 1 45); do
    if pidof aria2b >/dev/null; then break; fi
    sleep 1
done
pidof aria2b
ipset test bt_blacklist 198.51.100.99
SETUP
    docker exec -i "$c" sh -s < test/rust/s6-recovery.sh
    docker logs "$c" 2>&1 | grep -q 'RPC连续异常=0'
    docker exec -i "$c" sh -es <<'ROLLBACK'
service=/var/run/s6/services/aria2b
before=$(pidof aria2b)
other=$(pidof aria2c)
ipset add bt_blacklist 198.51.100.98 timeout 1800
ipset add bt_blacklist 198.51.100.97 timeout 6
kill -KILL "$before"
for _ in $(seq 1 45); do
    if pidof aria2b >/dev/null && [ "$(pidof aria2b)" != "$before" ]; then break; fi
    sleep 1
done
after=$(pidof aria2b)
[ "$before" != "$after" ]
echo "s6 recovered aria2b $before -> $after"
sleep 8
[ "$(pidof aria2b)" = "$after" ]
if ipset test bt_blacklist 198.51.100.97 2>/dev/null; then exit 1; fi
s6-svc -d "$service"
s6-svwait -D -t 15000 "$service"
mv /tmp/old /usr/local/bin/aria2b
aria2b -v | grep 'v2.2.9'
s6-svc -u "$service"
sleep 6
s6-svstat "$service" | grep '^up '
[ "$(pidof aria2c)" = "$other" ]
ipset test bt_blacklist 198.51.100.98
[ "$(iptables -S INPUT | grep -c 'match-set bt_blacklist src')" = 1 ]
echo "rollback ok"
ROLLBACK
)
run_test superng6/aria2:a2b-latest@sha256:0ee750a39c2897f9e939003a5cdee4f5fa71444cb53af9039dd7b60d6129f258
run_test superng6/aria2:a2b-latest-s6v3@sha256:471743adbbc02898f325e201a647cd3e68d47bc22860022f7f82bc604d7281a9
