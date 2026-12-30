#!/usr/bin/env python3
"""用标准库重算压力、资源对照、s6 与真实 BT 记录。只读取本地证据，不启动服务。"""
import argparse
import csv
import json
import math
import re
from pathlib import Path
from statistics import median

SCAN = re.compile(r'扫描耗时=(\d+)us 监控=(\d+) 封禁=(\d+) RPC连续异常=(\d+)')
XL = '198.51.100.12'


def p95(values):
    if not values:
        return None
    return round(sorted(values)[math.ceil(.95 * len(values)) - 1], 3)


def resource_rows(path):
    with path.open(newline='') as source:
        rows = list(csv.DictReader(source))
    if len(rows) < 2:
        raise ValueError(f'{path}: 不足两次采样')
    if len({(r['pid'], r['start_ticks']) for r in rows}) != 1:
        raise ValueError(f'{path}: PID 或启动时钟发生变化')
    gaps = [int(b['epoch']) - int(a['epoch']) for a, b in zip(rows, rows[1:])]
    if min(gaps) < 0:
        raise ValueError(f'{path}: 采样时钟倒退')
    rss = [int(r['rss_kib']) for r in rows]
    fds = [int(r['fds']) for r in rows]
    span = max(1, len(rows) // 4)
    result = dict(pid=int(rows[0]['pid']), start_ticks=int(rows[0]['start_ticks']),
                  samples=len(rows), max_sample_gap_s=max(gaps), start_epoch=int(rows[0]['epoch']),
                  end_epoch=int(rows[-1]['epoch']), rss_median_kib=median(rss),
                  rss_first_quarter_kib=median(rss[:span]), rss_last_quarter_kib=median(rss[-span:]),
                  rss_last_kib=rss[-1], rss_max_kib=max(rss),
                  peak_kib=max(int(r.get('peak_kib', r.get('hwm_kib'))) for r in rows),
                  fd_min=min(fds), fd_max=max(fds), fd_last=fds[-1])
    return result, rows


def scans(log):
    events = [tuple(map(int, m.groups())) for m in SCAN.finditer(log)]
    if not events:
        return {}
    failures = [event[3] for event in events]
    return dict(scans=len(events), failed=sum(n > 0 for n in failures),
                max_consecutive=max(failures), recovered=sum(a > 0 and b == 0
                                                            for a, b in zip(failures, failures[1:])),
                final_errors=failures[-1], monitored_max=max(e[1] for e in events),
                blocked_max=max(e[2] for e in events),
                scan_p95_ms=p95([e[0] / 1000 for e in events if not e[3]]))


def soak(directory):
    result, rows = resource_rows(directory / 'metrics.csv')
    meta = json.loads((directory / 'meta.json').read_text())
    last = rows[-1]
    duration = float(last['elapsed_s'])
    cpu = float(last['cpu_s'])
    total = cpu + float(last['child_cpu_s'])
    result.update(peers=meta['peers'], elapsed_s=duration,
                  sha256=meta['sha256'], cpu_percent=round(100 * cpu / duration, 5),
                  incl_children_percent=round(100 * total / duration, 5),
                  requests=int(last['requests']), injected=int(last['injected']),
                  batches=int(last['batches']), duration_met=duration >= meta['seconds'])
    result.update(scans((directory / 'scan.log').read_text()))
    arrivals = directory / 'arrivals.json'
    if arrivals.exists():
        times = json.loads(arrivals.read_text())
        cost = [(b - a) / 1_000_000 - meta['interval'] for a, b in zip(times, times[1:])]
        result.update(period_overhead_p95_ms=p95(cost), arrival_count=len(times))
    return result


def s6(directory):
    result, rows = resource_rows(directory / 'metrics.csv')
    duration = result['end_epoch'] - result['start_epoch']
    ticks = int((directory / 'hz').read_text())
    def elapsed(column):
        return (int(rows[-1][column]) - int(rows[0][column])) / ticks
    cpu = elapsed('cpu_ticks')
    total = cpu + elapsed('child_ticks')
    result.update(elapsed_s=duration, cpu_percent=round(100 * cpu / duration, 5),
                  incl_children_percent=round(100 * total / duration, 5),
                  aria2c_pids=sorted({int(r['aria2c_pid']) for r in rows if r['aria2c_pid']}))
    result.update(scans((directory / 'scan.log').read_text()))
    return result


def bt(path):
    data = None
    with path.open() as stream:
        for line in stream:
            if line.startswith('{"args"'):
                data = json.loads(line)
    if not data:
        raise ValueError(f'{path}: 没有完整的 BT 结束记录')
    bans = data['bans']
    actors = {ip: s for ip, s in data['stats'].items() if ip != XL}
    served = {ip for ip, s in actors.items() if s['received'] > 0}
    times = [bans[ip] for ip in served if ip in bans]
    normal = data['normal']
    return dict(version=data['version'], elapsed_s=data['elapsed'], normal=len(normal),
                normal_transferring=sum(s['received'] > 0 for s in normal.values()),
                false_positives=sorted(set(normal) & set(bans)), stalled=len(actors),
                served=len(served), detected=len(times), unserved_bans=sorted(bans.keys() & (actors.keys() - served)),
                detected_300s=sum(t <= 300 for t in times), detected_p95_s=p95(times),
                detected_max_s=max(times, default=None), xl_s=bans.get(XL),
                pending_samples=data.get('pending'), pending_banned='198.51.100.14' in bans,
                drop_packets=data['dropped'], rotations=sum(s['rotations'] for s in actors.values()),
                received_bytes=sum(s['received'] for s in actors.values()))


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('kind', choices=['soak', 's6', 'bt'])
    parser.add_argument('paths', type=Path, nargs='+')
    args = parser.parse_args()
    analyze = {'soak': soak, 's6': s6, 'bt': bt}[args.kind]
    print(json.dumps({str(p): analyze(p) for p in args.paths}, indent=2))
