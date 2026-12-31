#!/usr/bin/env python3
"""隔离网络中的真实 BT 互操作。种子、tracker、所有内容均为本次测试生成。"""
import argparse
import contextlib
import hashlib
import http.client
import json
import os
from pathlib import Path
import select
import socket
import struct
import subprocess
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlsplit

IP = '198.51.100.'
PENDING = IP + "14"
SOURCE, SEED, XL = IP + '2', IP + '1', IP + '12'
BLOCK = 16384
SECRET = '-00#="\\测试-01'


def run(*args):
    return subprocess.check_output(args, text=True).strip()


def rpc(port, method, *params):
    conn = http.client.HTTPConnection('127.0.0.1', port, timeout=3)
    try:
        body = json.dumps(dict(jsonrpc='2.0', id='local', method='aria2.' + method,
                               params=['token:' + SECRET, *params]), ensure_ascii=False)
        conn.request('POST', '/jsonrpc', body.encode(), {'Content-Type': 'application/json'})
        return json.load(conn.getresponse())['result']
    finally:
        conn.close()


class Tracker(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        port = int(parse_qs(urlsplit(self.path).query)['port'][0])
        addr = b''
        if port == 6889 and self.server.downloading:
            addr = socket.inet_aton(SOURCE) + struct.pack('!H', 6888)
        elif port not in (6888, 6889):
            addr = socket.inet_aton(SEED) + struct.pack('!H', 6889)
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b'd8:intervali15e5:peers%d:' % len(addr) + addr + b'e')


def torrent(root, url, size):
    count = 64 * 1024 * 1024 // size
    piece = b'S' * size
    with (root / 'seed.bin').open('wb') as data:
        for _ in range(count):
            data.write(piece)
    info = (b'd6:lengthi%de4:name8:seed.bin12:piece lengthi%de6:pieces%d:' %
            (size * count, size, 20 * count) + hashlib.sha1(piece).digest() * count + b'7:privatei1ee')
    (root / 'local.torrent').write_bytes(b'd8:announce%d:' % len(url) + url +
                                       b'4:info' + info + b'e')
    return hashlib.sha1(info).digest()


class Peer(threading.Thread):
    """普通 BT 握手和请求，不发送 HAVE。仅对已声明可用的块发请求。"""
    def __init__(self, ip, identity, digest, args, stop):
        super().__init__(daemon=True)
        self.ip, self.identity, self.digest = ip, identity, digest
        self.args, self.stop = args, stop
        self.stats = dict(received=0, rotations=0, choked_requests=0, handshake=False)
        self.have = set()
        self.choked = True

    def run(self):
        try:
            with socket.create_connection((SEED, 6889), timeout=3, source_address=(self.ip, 0)) as sock:
                sock.sendall(b'\x13BitTorrent protocol' + bytes(8) + self.digest + self.identity)
                self.interact(sock)
        except OSError as e:
            self.stats['socket_error'] = e.errno

    def interact(self, sock):
        buf = bytearray()
        index, deadline = 0, time.monotonic()
        keep_alive = deadline + 15
        while not self.stop.is_set():
            if select.select([sock], [], [], max(0, min(0.25, deadline - time.monotonic())))[0]:
                chunk = sock.recv(65536)
                if not chunk:
                    return
                buf.extend(chunk)
                if not self.stats['handshake']:
                    if len(buf) < 68:
                        continue
                    if buf[28:48] != self.digest:
                        return
                    self.stats['handshake'] = True
                    del buf[:68]
                    sock.sendall(struct.pack('!IB', 1, 2))  # interested
                while len(buf) >= 4:
                    size, = struct.unpack_from('!I', buf)
                    if len(buf) < size + 4:
                        break
                    if size:
                        self.message(buf[4:4 + size])
                    del buf[:4 + size]
            now = time.monotonic()
            if now < deadline:
                continue
            deadline = now + self.args.block_ms / 1000
            if not self.stats['handshake']:
                continue
            if self.ip == XL or self.choked:
                if now < keep_alive:
                    continue
                keep_alive = now + 15
                if self.ip == XL or self.args.passive:
                    sock.sendall(bytes(4))
                    continue
                # aria2 在 60s 未见 request/piece 时主动断开；激进组在 choke 中仍偶发请求。
                self.stats['choked_requests'] += 1
            if not self.have:
                continue
            piece, offset = divmod(index, self.args.piece)
            piece = sorted(self.have)[piece % len(self.have)]
            sock.sendall(struct.pack('!IBIII', 13, 6, piece, offset, BLOCK))
            index += BLOCK

    def message(self, msg):
        if msg[0] == 0:
            self.choked = True
            self.stats['rotations'] += 1
        elif msg[0] == 1:
            self.choked = False
        elif msg[0] == 4:
            self.have.add(struct.unpack('!I', msg[1:])[0])
        elif msg[0] == 5:
            for i, octet in enumerate(msg[1:]):
                self.have.update(8 * i + b for b in range(8) if octet & (128 >> b))
        elif msg[0] == 7:
            self.stats['received'] += len(msg) - 9


def launch(stack, root, name, command):
    log = root / (name + '.log')
    with log.open('wb') as stream:
        proc = subprocess.Popen(command, cwd=root, stdout=stream, stderr=stream)

    def cleanup():
        proc.terminate()
        try:
            proc.wait(5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
    stack.callback(cleanup)
    return proc


def wait_task(port, seed):
    for _ in range(150):
        try:
            tasks = rpc(port, 'tellActive')
            if tasks and (not seed or tasks[0]['seeder'] == 'true'):
                return tasks[0]['gid']
        except (OSError, http.client.HTTPException):
            pass
        time.sleep(.1)
    raise RuntimeError('未等到 aria2c 启动或完成校验')


def exercise(args, stack, root):
    normal = {IP + str(20 + i): dict(limit_kib=rate, received=0, peak=0, first_have=0)
              for i, rate in enumerate(args.rates)}
    stalled = [IP + str(60 + i) for i in range(args.stalled)]
    for ip in [SEED, SOURCE, XL, PENDING, *normal, *stalled]:
        run('ip', 'addr', 'add', ip + '/32', 'dev', 'lo')
    tracker = ThreadingHTTPServer(('127.0.0.1', 0), Tracker)
    tracker.downloading = args.downloading
    threading.Thread(target=tracker.serve_forever, daemon=True).start()
    stack.callback(tracker.server_close)
    stack.callback(tracker.shutdown)
    url = f'http://127.0.0.1:{tracker.server_port}/announce'.encode()
    digest = torrent(root, url, args.piece)

    def aria(ip, port, rpc_port, src=False, speed=None):
        command = ['aria2c', '--no-conf', '--enable-dht=false', '--enable-dht6=false',
                   '--disable-ipv6=true', '--enable-peer-exchange=false', '--seed-time=120',
                   '--seed-ratio=0', '--file-allocation=none', '--summary-interval=0',
                   '--log-level=warn', '--enable-rpc', '--rpc-secret=' + SECRET,
                   '--rpc-listen-port=' + str(rpc_port), '--listen-port=' + str(port)]
        if args.pending and not src:
            command += ['--peer-id-prefix=-qB4600-']
        if src:
            command += ['--check-integrity=true']
        else:
            (root / ip).mkdir()
            command += ['--interface=' + ip, '--dir=' + ip, f'--max-download-limit={speed}K']
        launch(stack, root, ip, command + ['local.torrent'])

    if args.downloading:
        aria(SOURCE, 6888, 6799, src=True)
        wait_task(6799, True)
    aria(SEED, 6889, 6800, src=not args.downloading, speed=256)
    gid = wait_task(6800, not args.downloading)
    for i, (ip, state) in enumerate(normal.items()):
        aria(ip, 6890 + i, 7001 + i, speed=state['limit_kib'])
    # 所有下载端先并行启动，等各自的 RPC 任务可见后再开始取样。
    for i in range(len(normal)):
        wait_task(7001 + i, False)
    if args.first_upload:
        for _ in range(500):
            if any(p['ip'] in normal and int(p['uploadSpeed']) for p in rpc(6800, 'getPeers', gid)):
                break
            time.sleep(.02)
        else:
            raise RuntimeError('未等到首次上传')

    command = [args.bin, '--secret=' + SECRET, '--scan-interval', str(args.interval), '--timeout', '3600']
    if args.pending:
        command += ['--block-keywords=Unknown,XL']
    proc = launch(stack, root, 'filter', command)
    pending_observations = 0
    if args.pending:
        half = stack.enter_context(socket.create_connection((SEED, 6889), source_address=(PENDING, 0)))
        half.sendall(b'\x13BitTorrent protocol' + bytes(8) + digest)  # 不发送握手最后的 20 字节

    stop = threading.Event()
    stack.callback(stop.set)
    actors = [Peer(XL, b'-XL1234-'.ljust(20, b'X'), digest, args, stop)]
    for i, ip in enumerate(stalled):
        identity = bytes(20) if i == 0 and args.zero else f'-ZZ1234-{i}'.encode().ljust(20, b'X')
        actors.append(Peer(ip, identity, digest, args, stop))
    for actor in actors:
        actor.start()
    start = time.monotonic()
    bans, stats = {}, {actor.ip: actor.stats for actor in actors}
    zero_observed = False
    example = None
    while time.monotonic() - start < args.seconds:
        time.sleep(1)
        assert proc.poll() is None
        elapsed = round(time.monotonic() - start, 2)
        peers = {p['ip']: p for p in rpc(6800, 'getPeers', gid)}
        status = rpc(6800, 'tellStatus', gid, ['seeder', 'uploadLength', 'pieceLength', 'numPieces'])
        for line in run('ipset', 'save', 'bt_blacklist').splitlines():
            if line.startswith('add bt_blacklist '):
                bans.setdefault(line.split()[2], elapsed)
        if PENDING in peers and peers[PENDING]['peerId'] == '%00' * 20:
            pending_observations += 1
        if any(p['peerId'] == '%00' * 20 and int(p['uploadSpeed']) for p in peers.values()):
            zero_observed = True
        for i, (ip, state) in enumerate(normal.items()):
            tasks = rpc(7001 + i, 'tellActive', ['completedLength'])
            if tasks:
                state['received'] = int(tasks[0]['completedLength'])
            if ip in peers:
                p = peers[ip]
                speed = int(p['uploadSpeed'])
                if speed and not example:
                    example = p
                state['peak'] = max(state['peak'], speed)
                if int(p['bitfield'] or '0', 16) and not state['first_have']:
                    state['first_have'] = elapsed
        if args.trace:
            print(json.dumps(dict(elapsed=elapsed, peers=peers, task=status, normal=normal,
                                  stats=stats, bans=bans)), flush=True)
    stop.set()
    for actor in actors:
        actor.join(4)
    log = (root / 'filter.log').read_text()
    assert SECRET not in log and 'token:' not in log
    rules = run('iptables', '-L', 'INPUT', '-n', '-v', '-x')
    dropped = sum(int(line.split()[0]) for line in rules.splitlines() if 'bt_blacklist src' in line)
    print(json.dumps(dict(args=vars(args), elapsed=elapsed, task=status, normal=normal, stats=stats,
                          bans=bans, dropped=dropped, zero_observed=zero_observed, pending=pending_observations, example=example,
                          version=run(args.bin, '-v'), aria=run('aria2c', '-v').splitlines()[0])))
    assert XL in bans and dropped
    if args.baseline:
        return
    assert all(s['received'] > 0 and ip not in bans for ip, s in normal.items()), normal
    assert set(bans).issubset({XL, *stalled})
    assert all(s['handshake'] for s in stats.values()), stats
    if not args.passive:
        for ip in stalled:
            if args.zero and ip == stalled[0] and not zero_observed:
                # 上游 1.37.0 对已使用 ID 的检查可能在真正传输前关闭此连接。
                assert stats[ip]['received'] == 0 and ip not in bans
            else:
                assert ip in bans and stats[ip]['received'] > 0, stats
    if args.pending:
        assert pending_observations >= 2 and PENDING not in bans


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('--bin', default='/usr/local/bin/aria2b')
    parser.add_argument('--rates', type=lambda s: list(map(int, s.split(','))), default=[10, 32, 64, 128, 200])
    parser.add_argument('--stalled', type=int, default=3)
    parser.add_argument('--seconds', type=int, default=360)
    parser.add_argument('--piece', type=int, default=1048576)
    parser.add_argument('--interval', type=int, default=5000)
    parser.add_argument('--block-ms', type=int, default=40)
    for flag in ('zero', 'pending', 'first-upload', 'passive', 'trace', 'downloading', 'baseline'):
        parser.add_argument('--' + flag, action='store_true')
    options = parser.parse_args()
    if not Path('/.dockerenv').exists() or os.listdir('/sys/class/net') != ['lo']:
        raise SystemExit('只允许在 --network none 临时测试容器中运行')
    if not 0 <= options.stalled <= 100 or len(options.rates) > 30 or options.piece not in (
            BLOCK, 262144, 1048576, 4194304):
        raise SystemExit('测试参数超出范围')
    with contextlib.ExitStack() as scope:
        exercise(options, scope, Path(scope.enter_context(tempfile.TemporaryDirectory())))
