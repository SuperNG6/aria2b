#!/usr/bin/env python3
"""真实时钟的长故障测试，预计约 7 分钟。只启动回环 HTTP 和 PATH 替身。"""
import json
import time

from daemon import DIRECT, Program, reply


def exercise(case):
    elapsed = []
    def handler(req, msg):
        if msg['method'] == 'system.multicall':
            return [[{}], [[DIRECT]]]
        elapsed.append(round(time.monotonic() - started, 3))
        if len(elapsed) == 1:
            req.send_response(200)
            req.send_header('Content-Length', '100')
            req.end_headers()
            req.wfile.write(b'{')
            # 只发开头，等待生产超时。服务端允许新请求独立到达。
            time.sleep(40)
            return None
        if len(elapsed) <= 10:
            reply(req, dict(error=dict(message='token:sensitive-test-value')), 503)
            return None
        return [dict(gid='a')]

    case.endpoint(handler)
    started = time.monotonic()
    case.start()
    case.ready(lambda: len(elapsed) >= 12 and '已加入封禁集合' in case.log(), 450)
    case.stop()
    log = case.log()
    assert 'RPC 请求超时' in log and 'RPC 扫描已恢复' in log
    assert log.count('扫描失败') == 2, log
    checks = case.commands().count('ipset save bt_blacklist')
    assert checks >= 6
    gaps = [round(b - a, 3) for a, b in zip(elapsed, elapsed[1:])]
    for measured, expected in zip(gaps, [32, 4, 8, 16, 32, 60, 60, 60, 60, 60, 1]):
        assert expected - .2 <= measured < expected + 5, gaps
    assert case.commands().count('ipset restore -exist') == 1
    print(json.dumps(dict(pid=case.child.pid, arrivals=elapsed, gaps=gaps, health_checks=checks,
                          warnings=log.count('扫描失败'), recovered=True)))


if __name__ == '__main__':
    fixture = Program()
    fixture.setUp()
    try:
        exercise(fixture)
    finally:
        fixture.doCleanups()
