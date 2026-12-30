#!/bin/sh
# 在隔离的 s6 容器内采样。仅观察，不发送信号、不写防火墙。
set -eu
[ -f /.dockerenv ] && [ "$(ls /sys/class/net)" = lo ] || exit 1
echo 'epoch,pid,start_ticks,rss_kib,hwm_kib,cpu_ticks,child_ticks,fds,aria2c_pid'
end=$(($(date +%s) + $1))
while [ "$(date +%s)" -le "$end" ]; do
  pid=$(pidof aria2b)
  cd "/proc/$pid"
  record=$(awk '{print $22","$14+$15","$16+$17}' stat)
  memory=$(awk '/VmRSS/{rss=$2}/VmHWM/{peak=$2}END{print rss","peak}' status)
  fds=$(find fd -mindepth 1 -maxdepth 1 | wc -l)
  echo "$(date +%s),$pid,$(echo "$record" | cut -d, -f1),$memory,$(echo "$record" | cut -d, -f2-),$fds,$(pidof aria2c || true)"
  sleep "${2:-60}"
done
