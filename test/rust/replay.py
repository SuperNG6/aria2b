#!/usr/bin/env python3
"""同轨迹回放。按 5 种采样起点测试真实 getPeers 记录，回环 RPC，防火墙全为替身。"""
import argparse
import concurrent.futures
import contextlib
import hashlib
import json
from pathlib import Path
import subprocess
import tempfile
import threading
from http.server import ThreadingHTTPServer

from daemon import Endpoint, until

FAKE = """#!/bin/sh
case "$1" in
    save) echo 'create bt_blacklist hash:ip family inet timeout 86400' ;;
    add) echo "$4" >> hits ;;
    restore) while read -r _ _ ip _; do echo "$ip" >> hits; done ;;
esac
exit 0
"""


def run_one(command, sequence, directory):
    for name in ('iptables', 'ipset'):
        exe = directory / name
        exe.write_text(FAKE)
        exe.chmod(0o755)
    (directory / 'aria2.conf').write_text('disable-ipv6=true\n')
    with contextlib.ExitStack() as scope:
        server = ThreadingHTTPServer(('127.0.0.1', 0), Endpoint)
        server.requests, server.clients, server.pos = [], set(), 0
        end = threading.Event()

        def handler(req, msg):
            if msg['method'] == 'aria2.tellActive':
                if server.pos == len(sequence):
                    end.set()
                    return []
                return [dict(gid='recorded')]
            sample = sequence[server.pos]
            server.pos += 1
            return [[sample['task']], [list(sample['peers'].values())]]

        server.handler = handler
        threading.Thread(target=server.serve_forever, args=(.05,), daemon=True).start()
        scope.callback(server.server_close)
        scope.callback(server.shutdown)
        args = command + ['-c', 'aria2.conf', '--scan-interval=5000',
                          '-u', f'http://127.0.0.1:{server.server_port}/jsonrpc']
        with (directory / 'filter.log').open('wb') as log:
            proc = subprocess.Popen(args, cwd=directory, env=dict(PATH=str(directory), HOME=str(directory)),
                                    stdout=log, stderr=log)
        try:
            until(lambda: end.is_set() or proc.poll() is not None, 5 * len(sequence) + 30)
            assert end.is_set() and proc.poll() is None
        finally:
            proc.terminate()
            try:
                proc.wait(10)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
                raise
        assert proc.returncode == 0 and '扫描失败' not in (directory / 'filter.log').read_text()
        hits = (directory / 'hits').read_text().splitlines() if (directory / 'hits').exists() else []
        normal = sequence[-1]['normal']
        return dict(scans=server.pos, hits=hits, false_positives=sorted(set(normal) & set(hits)))


def main(args):
    rows = [json.loads(line) for line in args.trace.read_text().splitlines() if line.startswith('{"elapsed"')]
    if len(rows) < 125:
        raise ValueError('需要 bit_torrent.py --trace 生成的至少 125 个采样点')
    rows = rows[:125]
    commands = {'v3': [str(args.binary.resolve())]}
    if args.v2:
        commands['v2'] = [str(args.node.resolve()), str(args.v2.resolve())]
    result = dict(trace=hashlib.sha256(args.trace.read_bytes()).hexdigest(), phases=[])
    with tempfile.TemporaryDirectory() as root, concurrent.futures.ThreadPoolExecutor(max_workers=10) as pool:
        for phase in range(5):
            sequence = rows[phase::5]
            jobs = {}
            for label, command in commands.items():
                d = Path(root) / f'{label}-{phase}'
                d.mkdir()
                jobs[label] = pool.submit(run_one, command, sequence, d)
            result['phases'].append(jobs)
        result['phases'] = [{name: job.result() for name, job in jobs.items()} for jobs in result['phases']]
    print(json.dumps(result, indent=2))
    assert all(not phase['v3']['false_positives'] for phase in result['phases'])


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('binary', type=Path)
    parser.add_argument('trace', type=Path)
    parser.add_argument('--v2', type=Path)
    parser.add_argument('--node', type=Path)
    options = parser.parse_args()
    if bool(options.v2) != bool(options.node):
        parser.error('--v2 与 --node 需要成对提供')
    main(options)
