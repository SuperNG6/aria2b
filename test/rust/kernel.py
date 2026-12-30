#!/usr/bin/env python3
"""真实 ipset、iptables、ip6tables，合成 RPC，必须在没有外部网卡的新容器执行。"""
import argparse
import contextlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading
import time
from http.server import ThreadingHTTPServer

from daemon import Endpoint, until

V4, V6 = 'bt_blacklist', 'bt_blacklist6'
RULE = ['INPUT', '-m', 'set', '--match-set', V4, 'src', '-j', 'DROP']
IP4, IP6 = '198.51.100.33', '2001:db8::33'


def run(*args):
    return subprocess.check_output(args, text=True, timeout=20)


def contains(name, ip):
    return subprocess.run(['ipset', 'test', name, ip], capture_output=True, timeout=5).returncode == 0


def members(name):
    return run('ipset', 'save', name).count('\nadd ')


def row(ip):
    return dict(ip=ip, peerId='-BN0001-123456789012')


def stress(args, server, child, log):
    # 每轮 10000 个新 IP，十轮循环；重复行和私有地址不允许创建新条目。
    start = time.monotonic()
    proc = Path('/proc', str(child.pid))
    peak = 0
    seen = []
    target = args.rounds
    while True:
        until(lambda: child.poll() is not None or server.frames > len(seen), 30)
        assert child.poll() is None, log.read_text()[-1000:]
        until(lambda: log.read_text().count('扫描耗时=') >= server.frames, 30)
        if server.frames > target:
            break
        count = members(V4)
        peak = max(peak, count)
        assert not contains(V4, '192.168.1.99')
        if not seen:
            assert count == 10000, count
        memory = {k: int(v.split()[0]) for k, v in
                  (s.split(':', 1) for s in (proc / 'status').read_text().splitlines())
                  if k in ('VmRSS', 'VmHWM')}
        observed = dict(frame=server.frames, seconds=round(time.monotonic() - start, 2),
                        entries=count, fds=len(list((proc / 'fd').iterdir())), **memory)
        seen.append(observed)
        print(json.dumps(observed), flush=True)
    until(lambda: members(V4) == 0, 20)
    until(lambda: '封禁=0 ' in log.read_text().splitlines()[-1], 10)
    output = log.read_text()
    print(json.dumps(dict(peak_entries=peak, empty=members(V4), pid=child.pid,
                          batches=output.count('批量封禁 10000'), rounds=target)))
    assert output.count('批量封禁 10000') == target, output[-1000:]
    assert '已暂停扫描' not in output and '扫描失败' not in output


def repair(server, child, log, directory):
    start = time.monotonic()
    run('ipset', 'create', 'unrelated', 'hash:ip')
    run('ipset', 'add', 'unrelated', '198.51.100.88')
    until(lambda: contains(V4, IP4), 10)
    assert '仅启用 IPv4' in log.read_text()
    assert not contains(V6, IP6)
    (directory / 'no-ipv6').unlink()
    for mode in ['flush', 'destroy', 'recreate', 'rule']:
        before = time.monotonic()
        if mode in ('destroy', 'rule', 'recreate'):
            run('iptables', '-D', *RULE)
        if mode in ('destroy', 'recreate'):
            run('ipset', 'destroy', V4)
        if mode == 'recreate':
            run('ipset', 'create', V4, 'hash:ip', 'timeout', '120')
            run('ipset', 'add', V4, '198.51.100.55', 'timeout', '240')
        if mode == 'flush':
            run('ipset', 'flush', V4)
        until(lambda: child.poll() is not None or
              (contains(V4, IP4) and contains(V6, IP6) and 'bt_blacklist src' in run('iptables', '-S', 'INPUT')), 95, 1)
        assert child.poll() is None
        assert run('iptables', '-S', 'INPUT').count('bt_blacklist src') == 1
        assert run('ip6tables', '-S', 'INPUT').count('bt_blacklist6 src') == 1
        assert contains('unrelated', '198.51.100.88')
        if mode in ('recreate', 'rule'):
            assert contains(V4, '198.51.100.55')
        print(json.dumps(dict(mode=mode, pid=child.pid, elapsed=round(time.monotonic() - start, 2),
                              repaired_s=round(time.monotonic() - before, 2))), flush=True)
    assert 'IPv6 封禁已恢复' in log.read_text()
    assert log.read_text().count('已封禁 IP：' + IP4) == 4


def main(args, scope, directory):
    if not Path('/.dockerenv').exists() or os.listdir('/sys/class/net') != ['lo']:
        raise SystemExit('仅限 --network none 临时容器')
    if run('ipset', 'list', '-n').strip():
        raise SystemExit('测试需要空白网络命名空间')
    server = ThreadingHTTPServer(('127.0.0.1', 0), Endpoint)
    server.requests, server.clients, server.frames = [], set(), 0

    def handler(req, msg):
        if msg['method'] == 'aria2.tellActive':
            return [dict(gid='a')]
        server.frames += 1
        if args.mode == 'repair':
            return [[{}], [[row(IP4), row(IP6), row('198.51.100.33'), row('fc00::1')]]]
        if server.frames > args.rounds:
            return [[{}], [[]]]
        start = ((server.frames - 1) % 10) * 10000
        rows = [row(f'198.{18 + (n >> 16)}.{(n >> 8) & 255}.{n & 255}') for n in range(start, start + 10000)]
        return [[{}], [[*rows, rows[1], row('192.168.1.99')]]]

    server.handler = handler
    threading.Thread(target=server.serve_forever, daemon=True).start()
    scope.callback(server.server_close)
    scope.callback(server.shutdown)
    if args.mode == 'repair':
        (directory / 'no-ipv6').touch()
        for bin_name in ('ip6tables', 'ip6tables-legacy'):
            path = directory / bin_name
            path.write_text('#!/bin/sh\n[ ! -e no-ipv6 ] || exit 1\nexec /usr/sbin/' + bin_name + ' "$@"\n')
            path.chmod(0o755)
    log = directory / 'filter.log'
    cmd = [args.bin, '--scan-interval=1000', '--timeout=' + ('600' if args.mode == 'repair' else '8'),
           '-u', f'http://127.0.0.1:{server.server_port}/jsonrpc']
    env = dict(PATH=f'{directory}:/usr/sbin:/usr/bin:/sbin:/bin', HOME=str(directory), DEV='1')
    with log.open('wb') as stream:
        child = subprocess.Popen(cmd, cwd=directory, env=env, stdout=stream, stderr=stream)
    try:
        if args.mode == 'stress':
            stress(args, server, child, log)
        else:
            repair(server, child, log, directory)
    finally:
        child.terminate()
        child.wait(10)
        print(log.read_text()[-1500:])
        assert child.returncode == 0


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('mode', choices=['stress', 'repair'])
    parser.add_argument('--bin', default='/usr/local/bin/aria2b')
    parser.add_argument('--rounds', type=int, default=120)
    with contextlib.ExitStack() as stack:
        main(parser.parse_args(), stack, Path(stack.enter_context(tempfile.TemporaryDirectory())))
