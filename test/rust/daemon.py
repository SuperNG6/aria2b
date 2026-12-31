#!/usr/bin/env python3
"""面向已编译程序的黑盒测试。PATH 只有替身，绝不访问宿主机防火墙。"""
import base64
import contextlib
import json
import os
from pathlib import Path
import signal
import socket
import ssl
import subprocess
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

BIN = Path(os.getenv('ARIA2B_TEST_BIN', 'target/debug/aria2b')).resolve()
SECRET = '-00=\\"#中文\nsensitive-test-value'
DIRECT = dict(ip='198.51.100.10', peerId='%2DXL1234%2Dabcdef012345')
FAKE = """#!/bin/sh
name=${0##*/}
echo "$name $*" >> commands
if [ -n "$ARIA2B_RPC_SECRET$SECRET" ]; then echo leak >> commands; exit 1; fi
case "$name:$1" in
    ipset:save)
        if [ -f deny ]; then echo "Operation not permitted" >&2; exit 1; fi
        if [ -f hang ]; then
            echo "$$" > leader
            /bin/sleep 90 &
            echo "$!" > descendant
            wait
        fi
        if [ -f absent ]; then echo "The set with the given name does not exist" >&2; exit 1; fi
        if [ -f wrong ]; then echo "create $2 hash:net"; exit 0; fi
        if [ "$2" = bt_blacklist6 ]; then
            echo "create $2 hash:ip family inet6 timeout 900"
        else
            echo "create $2 hash:ip family inet timeout 900"
            echo "add $2 198.51.100.20 timeout 55"
        fi ;;
    ipset:restore)
        while read -r row; do
            echo "$row" >> commands
            case "$row" in
                "add bt_blacklist6 "*) if [ -f fail6 ]; then echo "token:sensitive-test-value" >&2; exit 1; fi ;;
            esac
        done
        if [ -f fail ] && [ ! -f retried ]; then
            : > retried; echo "transient failure" >&2; exit 1
        fi
        if [ -f slow ]; then /bin/sleep 0.4; echo added >> commands; fi ;;
    iptables:-L|ip6tables:-L)
        if [ -f nft ]; then echo "(nf_tables): Could not fetch rule set generation id" >&2; exit 4; fi ;;
    *:-C)
        if [ -f lock ]; then echo 'xtables lock' >&2; exit 4; fi
        if [ -f repair ] || [ -f absent ]; then echo "Bad rule" >&2; exit 1; fi ;;
    *:-I)
        if [ -f module ]; then echo "Couldn't load match set" >&2; exit 2; fi ;;
esac
case "$name" in ip6tables*) if [ -f v6 ]; then exit 1; fi;; esac
exit 0
"""


def reply(request, value, code=200):
    data = json.dumps(value).encode()
    request.send_response(code)
    request.send_header('Content-Length', str(len(data)))
    request.end_headers()
    request.wfile.write(data)


class Endpoint(BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'
    disable_nagle_algorithm = True

    def log_message(self, *args):
        pass

    def do_POST(self):
        msg = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        self.server.requests.append(msg)
        value = self.server.handler(self, msg)
        if value is not None:
            reply(self, dict(jsonrpc='2.0', id=msg['id'], result=value))


class V6Server(ThreadingHTTPServer):
    address_family = socket.AF_INET6


def until(predicate, seconds=7, interval=.025):
    end = time.monotonic() + seconds
    while not predicate():
        if time.monotonic() > end:
            raise AssertionError('等待超时')
        time.sleep(interval)


def scan(peers, status=None):
    def handle(req, msg):
        if msg['method'] == 'aria2.tellActive':
            return [dict(gid='a')]
        return [[status or {}], [peers]]
    return handle


class Program(unittest.TestCase):
    def setUp(self):
        self.stack = contextlib.ExitStack()
        self.addCleanup(self.stack.close)
        self.d = Path(self.stack.enter_context(tempfile.TemporaryDirectory()))
        self.env = dict(HOME=str(self.d), PATH=str(self.d), HIDE_TIME_PREFIX='1', DEV='1',
                        ARIA2B_RPC_SECRET=SECRET, SECRET='must-not-inherit')
        for name in ('iptables', 'ip6tables', 'ipset', 'iptables-legacy', 'ip6tables-legacy'):
            exe = self.d / name
            exe.write_text(FAKE)
            exe.chmod(0o755)
        (self.d / 'aria2.conf').write_text('rpc-secret=overridden\ndisable-ipv6=true\n')
        self.logs = self.d / 'output'

    def mode(self, *modes):
        for name in modes:
            (self.d / name).touch()

    def read(self, name):
        file = self.d / name
        return file.read_text() if file.exists() else ''

    def log(self):
        return self.read('output')

    def commands(self):
        return self.read('commands').splitlines()

    def ready(self, predicate, seconds=7):
        try:
            until(lambda: predicate() or self.child.poll() is not None, seconds)
            self.assertTrue(predicate())
        except AssertionError:
            self.fail(self.log()[-1200:] + str(self.commands()[-10:]))

    def cli(self, *args, code=0):
        res = subprocess.run([BIN, *args], cwd=self.d, env=self.env, capture_output=True,
                             text=True, timeout=8)
        self.assertEqual(res.returncode, code, res.stderr)
        return res.stdout + res.stderr

    def endpoint(self, handler=lambda req, msg: [], tls=None, ipv6=False):
        host = '::1' if ipv6 else '127.0.0.1'
        server = (V6Server if ipv6 else ThreadingHTTPServer)((host, 0), Endpoint)
        server.handler, server.requests = handler, []
        if tls:
            server.socket = tls.wrap_socket(server.socket, server_side=True)
        self.stack.callback(server.server_close)
        threading.Thread(target=server.serve_forever, args=(.05,), daemon=True).start()
        self.stack.callback(server.shutdown)
        literal = '[::1]' if ipv6 else host
        self.url = f'http{"s" if tls else ""}://{literal}:{server.server_port}/jsonrpc'
        return server

    def start(self, *args):
        with self.logs.open('w') as stream:
            self.child = subprocess.Popen([BIN, '-c', 'aria2.conf', '-u', self.url,
                                           '--scan-interval=1000', *args], cwd=self.d, env=self.env,
                                          stdout=stream, stderr=stream)
        self.stack.callback(self.cleanup, self.child)

    @staticmethod
    def cleanup(child):
        if child.poll() is None:
            child.kill()
            child.wait()

    def stop(self, sig=signal.SIGTERM):
        self.child.send_signal(sig)
        self.assertEqual(self.child.wait(4), 0, self.log())
        for text in ('sensitive-test-value', 'token:', 'PRIVATE KEY', 'must-not-inherit'):
            self.assertNotIn(text, self.log())
        self.assertNotIn('leak', self.commands())

    def test_cli_and_missing_config(self):
        for opt in ('-v', '--version', '-h', '--help'):
            self.assertIn('aria2b v3.', self.cli(opt))
        self.assertIn('路径为空', self.cli('--flush', '-c', code=1))
        self.assertIn('配置文件不可用', self.cli('--flush', '-c', 'missing', code=1))
        self.assertFalse(self.commands())

    def test_flush_has_no_rpc_or_destructive_rebuild(self):
        self.cli('--flush', '-u', 'invalid')
        self.assertEqual(self.commands(), ['ipset save bt_blacklist', 'iptables -L INPUT -n',
            'ipset flush bt_blacklist', 'iptables -C INPUT -m set --match-set bt_blacklist src -j DROP'])
        self.mode('wrong')
        self.assertIn('不兼容', self.cli('--flush', code=1))
        self.mode('deny')
        failure = self.cli('--flush', code=1)
        self.assertIn('NET_ADMIN', failure)
        self.assertNotIn('apk add', failure)

    @unittest.skipUnless(Path('/proc/net/if_inet6').exists(), '内核无 IPv6')
    def test_flush_reports_ipv6_failure_without_promising_a_retry(self):
        self.mode('v6')
        (self.d / 'aria2.conf').write_text('disable-ipv6=false\n')
        log = self.cli('--flush')
        self.assertIn('已清空 bt_blacklist（IPv4）', log)
        self.assertIn('bt_blacklist6 维护未完成', log)
        self.assertNotIn('自动重试', log)
        self.assertNotIn('ipset flush bt_blacklist6', self.commands())

    def test_false_and_terminator_never_clear_the_set(self):
        server = self.endpoint()
        for number, argv in enumerate((['--flush=false'], ['--flush', '0'], ['--', '--flush']), 1):
            self.start(*argv)
            self.ready(lambda: len(server.requests) >= number)
            self.stop()
        self.assertFalse(any(' flush ' in s for s in self.commands()))

    def test_backend_repair_vs_lock(self):
        self.mode('nft', 'repair', 'absent')
        self.assertIn('已切换到 iptables-legacy', self.cli('--flush', '--timeout=9999999'))
        self.assertIn('ipset create bt_blacklist hash:ip timeout 2147483 maxelem 200000', self.commands())
        self.assertIn('iptables-legacy -I INPUT -m set --match-set bt_blacklist src -j DROP', self.commands())
        self.mode('lock')
        self.cli('--flush', code=1)
        self.assertEqual(sum(' -I ' in c for c in self.commands()), 1)
        (self.d / 'lock').unlink()
        self.mode('module')
        self.assertIn('xt_set', self.cli('--flush', code=1))
        (self.d / 'iptables-legacy').unlink()
        self.assertIn('apk add', self.cli('--flush', code=1))

    def test_config_appears_and_sigint_during_rpc(self):
        event = threading.Event()
        def hang(req, msg):
            req.send_response(200)
            req.send_header('Content-Length', '150')
            req.end_headers()
            req.wfile.write(b'{')
            event.wait(10)
        server = self.endpoint(hang)
        self.stack.callback(event.set)
        self.start('-c', 'pending')
        self.ready(lambda: '已暂停扫描' in self.log())
        self.assertFalse(server.requests)
        self.assertFalse(self.commands())
        (self.d / 'pending').write_text('disable-ipv6=true\n')
        self.ready(lambda: bool(server.requests))
        self.stop(signal.SIGINT)

    def test_fifo_does_not_block(self):
        os.mkfifo(self.d / 'fifo')
        self.assertIn('配置文件不可用', self.cli('--flush', '-c', 'fifo', code=1))
        self.assertIn('无法读取 rpc-ca', self.start_error('--rpc-ca', 'fifo'))

    def start_error(self, *args):
        self.endpoint()
        self.start(*args)
        self.ready(lambda: '已暂停扫描' in self.log())
        self.stop()
        return self.log()

    def test_permissions_recover(self):
        self.mode('deny')
        server = self.endpoint()
        self.start()
        self.ready(lambda: 'NET_ADMIN' in self.log())
        self.assertFalse(server.requests)
        (self.d / 'deny').unlink()
        self.ready(lambda: bool(server.requests))
        self.stop(signal.SIGHUP)
        self.assertIn('防火墙已恢复', self.log())

    def test_timeout_kills_and_reaps_command_group(self):
        self.mode('hang')
        server = self.endpoint()
        self.start()
        self.ready(lambda: bool(self.read('descendant')))
        pids = [self.read(p).strip() for p in ('leader', 'descendant')]
        (self.d / 'hang').unlink()
        self.ready(lambda: '命令超时' in self.log())
        for pid in pids:
            self.assertFalse(Path('/proc', pid).exists(), pid)
        self.ready(lambda: bool(server.requests))
        self.stop()

    def test_shutdown_interrupts_hanging_command(self):
        self.mode('hang')
        self.endpoint()
        self.start()
        self.ready(lambda: bool(self.read('descendant')))
        self.stop()
        for name in ('leader', 'descendant'):
            self.assertFalse(Path('/proc', self.read(name).strip()).exists())

    def test_invalid_replies_backoff_and_recover(self):
        def handle(req, msg):
            n = len(req.server.requests)
            if n == 1:
                req.send_response(302)
                req.send_header('Location', '/unsafe')
                req.send_header('Content-Length', '0')
                req.end_headers()
            elif n == 2:
                return {'not': 'an array'}
            elif n == 3:
                reply(req, dict(id='stale', result=[]))
            else:
                return []
        server = self.endpoint(handle)
        self.start()
        started = time.monotonic()
        self.ready(lambda: len(server.requests) >= 4 and 'RPC 扫描已恢复' in self.log(), 22)
        self.stop()
        self.assertGreaterEqual(time.monotonic() - started, 13.9)
        self.assertIn('HTTP 302', self.log())
        self.assertEqual(self.log().count('扫描失败'), 1)
        self.assertIn('RPC连续异常=3', self.log())

    def test_oversized_chunked_body(self):
        def handle(req, msg):
            req.send_response(200)
            req.send_header('Transfer-Encoding', 'chunked')
            req.end_headers()
            chunk = b'100000\r\n' + b' ' * (1 << 20) + b'\r\n'
            try:
                for _ in range(65):
                    req.wfile.write(chunk)
                req.wfile.write(b'0\r\n\r\n')
            except (BrokenPipeError, ConnectionResetError):
                pass
        self.endpoint(handle)
        self.start()
        self.ready(lambda: '响应体超出上限' in self.log(), 25)
        self.stop()

    @unittest.skipUnless(Path('/proc/net/if_inet6').exists(), '内核无 IPv6')
    def test_set_write_failure_isolated_to_ipv6(self):
        self.mode('fail6')
        (self.d / 'aria2.conf').write_text('disable-ipv6=false\n')
        server = self.endpoint(scan([dict(DIRECT, ip='2001:db8::1'), DIRECT]))
        self.start()
        self.ready(lambda: len(server.requests) >= 6)
        self.stop()
        self.assertIn('仅启用 IPv4', self.log())
        self.assertNotIn('已暂停扫描', self.log())
        self.assertEqual(self.commands().count('ipset restore -exist'), 2)
        self.assertIn('已加入封禁集合：198.51.100.10', self.log())

    def test_special_secret_kept_literal_and_auth_failure_redacted(self):
        for opt in ('-s', '--secret'):
            def reject(req, msg):
                reply(req, dict(error=dict(message="Basic must-not-inherit " + SECRET)), 400)
            server = self.endpoint(reject)
            self.start(opt, '--flush')
            self.ready(lambda: '已隐藏' in self.log())
            self.stop()
            self.assertEqual(server.requests[0]['params'][0], 'token:--flush')
            self.assertFalse(any(' flush ' in s for s in self.commands()))
        server = self.endpoint(lambda r, m: reply(r, dict(error=dict(message='Unauthorized')), 400))
        self.start()
        self.ready(lambda: 'Unauthorized' in self.log())
        self.stop()
        self.assertEqual(server.requests[0]['params'][0], 'token:' + SECRET)
        self.assertIn('rpc-secret', self.log())

    def test_idle_connection_reuse_and_server_close(self):
        # 每轮只有一条请求，第二个响应明确要求关闭该连接。
        clients = []

        def handle(req, msg):
            clients.append(req.client_address)
            if len(clients) != 2:
                return []
            payload = json.dumps(dict(jsonrpc='2.0', id=msg['id'], result=[])).encode()
            req.send_response(200)
            req.send_header('Connection', 'close')
            req.send_header('Content-Length', str(len(payload)))
            req.end_headers()
            req.wfile.write(payload)
            return None

        self.endpoint(handle)
        self.start()
        self.ready(lambda: self.log().count('扫描耗时=') >= 4)
        self.stop()
        self.assertEqual(clients[0], clients[1])
        self.assertNotEqual(clients[1], clients[2])
        self.assertEqual(clients[2], clients[3])
        self.assertNotIn('扫描失败', self.log())

    def test_batch_dedup_partial_failure_and_retry(self):
        self.mode('fail')
        def handle(req, msg):
            if msg['method'] == 'aria2.tellActive':
                return [dict(gid='a'), dict(gid='b')]
            return [[{}], [[DIRECT, DIRECT, None, dict(DIRECT, ip='198.51.100.20'),
                            dict(DIRECT, ip='10.0.0.1'), dict(DIRECT, ip='::ffff:192.168.0.1'),
                            dict(DIRECT, ip='198.51.100.11')]], {'code': 1}, [[]]]
        server = self.endpoint(handle)
        self.start()
        # 等写入恢复且下一轮也完成，避免在最后一条 RPC 尚未处理时提前退出。
        self.ready(lambda: '封禁写入已恢复' in self.log() and self.log().count('扫描耗时=') >= 2)
        self.stop()
        self.assertEqual(server.requests[0]['params'], ['token:' + SECRET, ['gid']])
        self.assertEqual(server.requests[1]['params'], [[call for gid in ('a', 'b') for call in (
            dict(methodName='aria2.tellStatus', params=['token:' + SECRET, gid,
                 ['numPieces', 'pieceLength', 'uploadLength', 'infoHash']]),
            dict(methodName='aria2.getPeers', params=['token:' + SECRET, gid]))]])
        self.assertEqual([s for s in self.commands() if s.startswith('add ')],
                         [f'add bt_blacklist 198.51.100.{i} timeout 86400' for i in (10, 11, 10, 11)])
        self.assertEqual(self.commands().count('ipset restore -exist'), 2)
        self.assertEqual(self.commands().count('ipset save bt_blacklist'), 2)
        self.assertIn('已加入封禁集合', self.log())

    def test_empty_cli_lists_override_config(self):
        (self.d / 'aria2.conf').write_text(
            'disable-ipv6=true\nab-bt-ban-client-keywords=XL\nab-bt-noprogress-keywords=Unknown\n')
        peer = dict(ip='198.51.100.12', peerId='-ZZ1234-123456789012', bitfield='00',
                    amChoking='false', uploadSpeed='8192', downloadSpeed='0')
        status = dict(numPieces='8', pieceLength='1024', uploadLength='5120')
        self.endpoint(scan([DIRECT, peer], status))
        self.start('--block-keywords=', '--noprogress-keywords=')
        self.ready(lambda: '扫描耗时=' in self.log())
        self.stop()
        self.assertIn(' 监控=0 ', self.log())
        self.assertIn('RPC连续异常=0', self.log())
        self.assertNotIn('ipset restore -exist', self.commands())

    def test_historical_client_codes(self):
        # v2.2.9 (15b13b4) detectPeerClient 对 94 个 Az 前缀及 3 个表外样本的输出。
        table = [line.split() for line in Path(__file__).with_name('az.tsv').read_text().splitlines()]
        self.assertEqual(len(table), 97)
        peers = [dict(peerId='-' + code + '1234-012345678901', ip='203.0.113.' + str(i + 1))
                 for i, (code, _, _) in enumerate(table)]
        keywords = [t[0] for t in table]
        for rules in (keywords, ['Unknown']):
            if (self.d / 'commands').exists():
                (self.d / 'commands').unlink()
            server = self.endpoint(scan(peers))
            self.start('-b', ','.join(rules))
            self.ready(lambda: len(server.requests) >= 3)
            self.stop()
            hits = [cmd.split()[2] for cmd in self.commands() if cmd.startswith('add ')]
            expected = [p['ip'] for p, (_, origin, name) in zip(peers, table)
                        if any((name == 'unknown' if w == 'Unknown' else w in origin) for w in rules)]
            self.assertEqual(hits, expected)

    def test_large_multicall_split_and_command_batch(self):
        peers = [dict(DIRECT, ip=f'198.18.{n // 256}.{n % 256}') for n in range(2050)]
        def handle(req, msg):
            if msg['method'] == 'aria2.tellActive':
                return [dict(gid=str(i)) for i in range(65)]
            return [pair for call in msg['params'][0][::2]
                    for pair in ([{}], [peers if call['params'][1] in ('0', '64') else []])]
        server = self.endpoint(handle)
        self.start()
        self.ready(lambda: '批量加入封禁集合 2050' in self.log())
        self.stop()
        self.assertEqual([len(msg['params'][0]) for msg in server.requests[1:]], [128, 2])
        self.assertEqual(self.commands().count('ipset restore -exist'), 3)
        self.assertEqual(len(set(c for c in self.commands() if c.startswith('add '))), 2050)

    def test_finish_inflight_batch(self):
        self.mode('slow')
        self.endpoint(scan([DIRECT]))
        self.start()
        self.ready(lambda: 'ipset restore -exist' in self.commands())
        self.stop()
        self.assertEqual(self.commands()[-1], 'added')

    def test_no_progress_with_real_timing(self):
        def handle(req, msg):
            if msg['method'] == 'aria2.tellActive':
                return [dict(gid='a')]
            total = len(req.server.requests) * 4096
            p = dict(peerId='%00' * 20, ip='198.51.100.12', uploadSpeed='8192', bitfield='00',
                     amChoking='false', downloadSpeed='0')
            return [[dict(numPieces='8', pieceLength='1024', uploadLength=str(total))], [[p]]]
        server = self.endpoint(handle)
        self.start('--noprogress-piece=1', '--noprogress-wait=1')
        self.ready(lambda: '持续无进度' in self.log(), 12)
        self.stop()
        # 首次采样、两个正增量和等待轮次。调度延迟可能让某轮无法计量。
        self.assertGreaterEqual(sum(m['method'] == 'system.multicall' for m in server.requests), 4)
        self.assertEqual([c for c in self.commands() if c.startswith('add ')],
                         ['add bt_blacklist 198.51.100.12 timeout 86400'])

    def test_time_prefix_and_unknown_handshake(self):
        self.env.pop('HIDE_TIME_PREFIX')
        self.env['TZ'] = 'UTC'
        server = self.endpoint(scan([dict(DIRECT, peerId='%00' * 20, uploadSpeed='0')]))
        self.start('-b', 'Unknown')
        self.ready(lambda: len(server.requests) >= 3)
        self.stop()
        self.assertRegex(self.log(), r'\d{4}/\d\d/\d\d \d\d:\d\d:\d\d aria2b 已启动')
        self.assertNotIn('ipset restore -exist', self.commands())

    def test_custom_ca_mutual_tls_and_loopback_defaults(self):
        def openssl(*args):
            subprocess.run(['openssl', *args], cwd=self.d, check=True,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        key = ['-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:prime256v1', '-nodes']
        openssl('req', '-x509', *key, '-days', '2', '-subj', '/CN=TestCA', '-keyout', 'ca.key',
                '-out', 'ca.pem', '-addext', 'basicConstraints=critical,CA:TRUE')
        openssl('req', *key, '-subj', '/CN=localhost', '-keyout', 'key.pem', '-out', 'req.pem')
        (self.d / 'ext').write_text('subjectAltName=IP:127.0.0.1,IP:::1\nextendedKeyUsage=serverAuth,clientAuth\n')
        openssl('x509', '-req', '-in', 'req.pem', '-CA', 'ca.pem', '-CAkey', 'ca.key',
                '-CAcreateserial', '-out', 'cert.pem', '-days', '2', '-extfile', 'ext')
        tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        tls.load_cert_chain(self.d / 'cert.pem', self.d / 'key.pem')
        local = self.endpoint(tls=tls)
        self.start()
        self.ready(lambda: bool(local.requests))
        self.stop()
        self.start('--rpc-no-verify=false')
        self.ready(lambda: '扫描失败' in self.log())
        self.stop()
        self.assertEqual(len(local.requests), 1)
        tls.load_verify_locations(self.d / 'ca.pem')
        tls.verify_mode = ssl.CERT_REQUIRED
        mutual = self.endpoint(tls=tls)
        key_data = base64.b64encode((self.d / 'key.pem').read_bytes()).decode()
        self.start('--rpc-ca', 'ca.pem', '--rpc-cert', 'cert.pem', '--rpc-key', key_data)
        self.ready(lambda: bool(mutual.requests))
        self.stop()
        self.assertNotIn(key_data, self.log())

    @unittest.skipUnless(Path('/proc/net/if_inet6').exists(), '内核无 IPv6')
    def test_ipv6_failure_does_not_disable_ipv4(self):
        self.mode('v6')
        (self.d / 'aria2.conf').write_text('disable-ipv6=false\n')
        self.endpoint(scan([dict(DIRECT, ip='2001:db8::1'), DIRECT]), ipv6=True)
        self.start()
        self.ready(lambda: '已加入封禁集合' in self.log())
        self.stop()
        self.assertIn('仅启用 IPv4', self.log())
        self.assertFalse(any('add bt_blacklist6 ' in s for s in self.commands()))


if __name__ == '__main__':
    unittest.main(verbosity=2)
