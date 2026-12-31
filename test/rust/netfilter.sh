#!/bin/sh
# 仅在 --network none 的临时 Alpine 测试容器内运行。调用方式见 docs/rust.md。
set -eu
if [ ! -f /.dockerenv ] || [ "$(ls /sys/class/net)" != lo ] || command -v node >/dev/null; then
    echo '需要无 Node.js 且仅有回环网卡的隔离容器' >&2
    exit 1
fi
if [ "$#" -eq 0 ]; then echo '需要 aria2b 可执行文件路径' >&2; exit 1; fi

cd "$(mktemp -d)"
# BusyBox nc 为每个请求创建一个处理进程。返回两条目标地址和两条受保护地址。
cat > reply <<'MOCK'
#!/bin/sh
set -eu
cr=$(printf '\r')
while IFS= read -r header; do
    [ "$header" != "$cr" ] || break
    case "$header" in
        [Cc]ontent-[Ll]ength:*) size=$(echo "$header" | tr -cd 0-9) ;;
    esac
done
body=$(dd bs=1 count="$size" 2>/dev/null)
case "$body" in
    *aria2.tellActive*) result='[{"gid":"test"}]' ;;
    *system.multicall*) result='[[{}],[[{"peerId":"-XL1234-123456789012","ip":"198.51.100.8"},{"peerId":"-BN1234-123456789012","ip":"2001:db8::8"},{"peerId":"-SD1234-123456789012","ip":"192.168.0.1"},{"peerId":"-QD1234-123456789012","ip":"::1"}]]]' ;;
    *) exit 1 ;;
esac
printf 'HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\n\r\n{"result":%s}' "$result"
MOCK
chmod +x reply
nc -lk -p 6800 -e "$PWD/reply" &
server=$!
trap 'kill "$server" 2>/dev/null || true' EXIT

"$@" -v
"$@" -h >/dev/null
ipset create unrelated hash:ip
ipset add unrelated 198.51.100.122
# 同名 hash:ip 若带网段掩码，连 --flush 也不能接管。
ipset create bt_blacklist hash:ip netmask 24 timeout 600
ipset add bt_blacklist 203.0.113.8
if "$@" --flush >masked.log 2>&1; then exit 1; fi
grep -q '扩大封禁范围' masked.log
ipset test bt_blacklist 203.0.113.8
ipset rename bt_blacklist protected
"$@" --timeout=90 --flush
"$@" --timeout=90 --scan-interval=1000 >daemon.log 2>&1 &
pid=$!
trap 'kill "$pid" "$server" 2>/dev/null || true' EXIT
for _ in $(seq 1 100); do
    grep -q '已加入封禁集合：2001:db8::8' daemon.log && break
    sleep 0.1
done
cat daemon.log
kill -TERM "$pid"
wait "$pid"
trap 'kill "$server" 2>/dev/null || true' EXIT
ipset test bt_blacklist 198.51.100.8
ipset test bt_blacklist6 2001:db8::8
[ "$(ipset save | grep -c '^add bt_blacklist')" = 2 ]
iptables -C INPUT -m set --match-set bt_blacklist src -j DROP
ip6tables -C INPUT -m set --match-set bt_blacklist6 src -j DROP
"$@" --flush
[ "$(ipset save | grep -c '^add bt_blacklist')" = 0 ]
ipset test unrelated 198.51.100.122
echo '双栈封禁与受管集合清理通过'
