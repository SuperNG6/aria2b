#!/usr/bin/env python3
"""单实例持续回放，Linux /proc 取样，PATH 只包含测试替身。标准库即可。"""
import argparse
import csv
import hashlib
import json
import os
from pathlib import Path
import signal
import subprocess
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

TICKS = os.sysconf('SC_CLK_TCK')


def make_batch(count, offset):
    rows = []
    for n in range(offset, offset + count):
        rows.append(dict(ip=f'198.18.{n >> 8}.{n & 255}', port='0',
                         peerId='%2DZZ1234%2D123456789012', bitfield='0' * 16,
                         amChoking='false', peerChoking='true', seeder='false',
                         uploadSpeed='4096', downloadSpeed='0'))
    status = dict(pieceLength='1048576', numPieces='64', uploadLength='0', infoHash='0' * 40)
    return json.dumps({'result': [[status], [rows]]}, separators=(',', ':')).encode()


class Replay(BaseHTTPRequestHandler):
    disable_nagle_algorithm = True
    protocol_version = 'HTTP/1.1'

    def log_message(self, *args):
        pass

    def do_POST(self):
        msg = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        s = self.server
        code = 200
        if msg['method'] == 'aria2.tellActive':
            s.round += 1
            s.arrivals.append(time.monotonic_ns())
            data = b'{"result":[{"gid":"study"}]}' if s.count else b'{"result":[]}'
            if s.faults and s.round % 120 in (8, 9, 10):
                s.errors += 1
                data, code = b'{"error":{"message":"injected"}}', 503
        elif msg['method'] == 'system.multicall':
            s.batches += 1
            data = s.payloads[s.round % len(s.payloads)]
        else:
            self.send_error(400)
            return
        self.send_response(code)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def measure(child, s, start):
    proc = Path('/proc') / str(child.pid)
    fields = (proc / 'stat').read_text().split()
    memory = {k: int(v.split()[0]) for k, v in
              (row.split(':', 1) for row in (proc / 'status').read_text().splitlines())
              if k in ('VmRSS', 'VmHWM')}
    return dict(epoch=int(time.time()), elapsed_s=round(time.monotonic() - start, 3),
                pid=child.pid, start_ticks=fields[21], rss_kib=memory['VmRSS'],
                peak_kib=memory['VmHWM'], cpu_s=(int(fields[13]) + int(fields[14])) / TICKS,
                child_cpu_s=(int(fields[15]) + int(fields[16])) / TICKS,
                fds=len(list((proc / 'fd').iterdir())), requests=s.round,
                batches=s.batches, injected=s.errors)


def run(args, d):
    s = ThreadingHTTPServer(('127.0.0.1', 0), Replay)
    s.arrivals = []
    s.count = args.peers
    s.errors = s.round = s.batches = 0
    s.faults = args.faults
    s.payloads = [make_batch(s.count, offset) for offset in
                  ([0, s.count // 2, s.count, s.count * 3 // 2] if args.churn else [0])]
    threading.Thread(target=s.serve_forever, daemon=True).start()
    (d / 'aria2.conf').write_text('disable-ipv6=true\n')
    for command in ('ipset', 'iptables'):
        script = d / command
        script.write_text('#!/bin/sh\ncase "$1" in\nsave) echo "create bt_blacklist hash:ip timeout 90";;\n'
                          'restore|add) echo unexpected >>unexpected; exit 1;;\nesac\nexit 0\n')
        script.chmod(0o755)
    exe = args.binary.resolve()
    out = args.output.resolve()
    out.mkdir(parents=True, exist_ok=False)
    (out / 'meta.json').write_text(json.dumps(dict(vars(args), sha256=hashlib.sha256(
        exe.read_bytes()).hexdigest()), default=str, indent=2))
    cmd = [str(exe), '-c', 'aria2.conf', '-u', f'http://127.0.0.1:{s.server_port}/jsonrpc',
           '--scan-interval', str(args.interval)]
    env = dict(PATH=str(d), HOME=str(d))
    if args.compare:
        # 同一批无进度会话持续在线，两端均不越过阈值，隔离写内核的开销。
        cmd += ['--noprogress-piece=1000000']
    else:
        env['DEV'] = '1'
    if args.node:
        cmd.insert(0, str(args.node.resolve()))
    with (out / 'metrics.csv').open('w', buffering=1) as f, (out / 'scan.log').open('w') as log:
        start = time.monotonic()
        child = subprocess.Popen(cmd, cwd=d, env=env,
                                 stdout=log, stderr=log)
        try:
            writer = None
            while True:
                remaining = args.seconds - (time.monotonic() - start)
                time.sleep(max(0, min(remaining, args.sample if writer else 2)))
                if child.poll() is not None:
                    raise RuntimeError(f'process exited early: {child.returncode}')
                row = measure(child, s, start)
                if not writer:
                    writer = csv.DictWriter(f, fieldnames=row.keys())
                    writer.writeheader()
                writer.writerow(row)
                if row['elapsed_s'] >= args.seconds:
                    break
        finally:
            child.send_signal(signal.SIGTERM)
            try:
                child.wait(10)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait()
                raise
            s.shutdown()
            s.server_close()
        (out / 'arrivals.json').write_text(json.dumps(s.arrivals))
        assert child.returncode == 0 and s.round and (not args.peers or s.batches)
        assert not (d / 'unexpected').exists()


if __name__ == '__main__':
    p = argparse.ArgumentParser()
    p.add_argument('binary', type=Path)
    p.add_argument('output', type=Path)
    p.add_argument('--peers', type=int, choices=(0, 1000, 5000, 10000), default=1000)
    p.add_argument('--seconds', type=int, default=86400)
    p.add_argument('--interval', type=int, default=5000)
    p.add_argument('--sample', type=int, default=30)
    p.add_argument('--churn', action='store_true')
    p.add_argument('--faults', action='store_true')
    p.add_argument('--compare', action='store_true')
    p.add_argument('--node', type=Path, help='仅在对照 v2.x 历史脚本时使用')
    with tempfile.TemporaryDirectory() as directory:
        run(p.parse_args(), Path(directory))
