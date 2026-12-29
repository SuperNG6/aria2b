'use strict'
// Linux 基线对照。固定数据、独立回环端口、纯模拟防火墙，不需要 NET_ADMIN。
const { spawn, execFileSync } = require('node:child_process')
const { once } = require('node:events')
const fs = require('node:fs')
const http = require('node:http')
const os = require('node:os')
const path = require('node:path')
const { setTimeout: delay } = require('node:timers/promises')

const seconds = Number(process.argv[2] || 1800)
const binary = path.resolve(process.env.ARIA2B_TEST_BIN || 'target/release/aria2b')
const ticks = Number(execFileSync('getconf', ['CLK_TCK']))
const peers = Array.from({ length: 1000 }, (_, i) => ({
    peerId: '-ZZ1234-123456789012', ip: '198.18.' + (i >> 8) + '.' + (i & 255),
    uploadSpeed: '4096', downloadSpeed: '64', bitfield: '0000000000000000'
}))
const batch = JSON.stringify({ result: [[{ numPieces: '64', pieceLength: '1048576' }], [peers]] })

function readProc(pid) {
    const proc = '/proc/' + pid + '/'
    const stat = fs.readFileSync(proc + 'stat', 'utf8').split(' ')
    const status = fs.readFileSync(proc + 'status', 'utf8')
    return {
        rssKiB: Number(status.match(/VmRSS:\s+(\d+)/)[1]),
        peakKiB: Number(status.match(/VmHWM:\s+(\d+)/)[1]),
        cpuSeconds: (+stat[13] + +stat[14]) / ticks
    }
}

async function bench(dir, rust, count) {
    const name = (rust ? 'rust' : 'node') + '-' + count
    const times = []
    const rss = []
    let batches = 0
    const server = http.createServer(async (req, res) => {
        let data = ''
        for await (const chunk of req) data += chunk
        const { method } = JSON.parse(data)
        if (method === 'aria2.tellActive') {
            times.push(performance.now())
            res.end(count ? '{"result":[{"gid":"task1"}]}' : '{"result":[]}')
        } else if (method === 'system.multicall') {
            batches++
            res.end(batch)
        } else {
            res.writeHead(400).end()
        }
    })
    server.listen(0, '127.0.0.1')
    await once(server, 'listening')
    const start = performance.now()
    const child = spawn(rust ? binary : process.execPath, [
        ...(rust ? [] : [path.resolve(__dirname, '../../app.js')]),
        '-c', dir + '/aria2.conf', '-u', 'http://127.0.0.1:' + server.address().port + '/jsonrpc'
    ], { cwd: dir, env: { HOME: dir, PATH: dir }, stdio: ['ignore', 'ignore', 'inherit'] })
    const done = once(child, 'exit')
    try {
        for (let s = 0; s < seconds; s += 30) {
            await delay(Math.min(seconds - s, 30) * 1000)
            rss.push(readProc(child.pid).rssKiB)
        }
        const stats = readProc(child.pid)
        const cpuPercent = 100000 * stats.cpuSeconds / (performance.now() - start)
        // 两轮 tellActive 到达时间差减去配置的 5 秒等待，包含调度抖动。
        const costs = times.slice(1).map((t, i) => t - times[i] - 5000).sort((a, b) => a - b)
        if (!costs.length || (count ? Math.abs(times.length - batches) > 1 : batches)) {
            throw new Error(name + ' 扫描次数异常')
        }
        return { name, seconds, scans: times.length, batches, ...stats, cpuPercent,
            scanP95ms: costs[Math.ceil(costs.length * 0.95) - 1], rss }
    } finally {
        child.kill()
        server.closeAllConnections()
        server.close()
        await done
    }
}

async function main() {
    fs.accessSync(binary, fs.constants.X_OK)
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'aria2b-bench-'))
    try {
        fs.writeFileSync(dir + '/aria2.conf', 'disable-ipv6=true\n')
        fs.writeFileSync(dir + '/ipset', '#!/bin/sh\necho "create bt_blacklist hash:ip"\n', { mode: 0o755 })
        fs.writeFileSync(dir + '/iptables', '#!/bin/sh\nexit 0\n', { mode: 0o755 })
        const jobs = [0, 1000].flatMap(count => [true, false].map(rust => bench(dir, rust, count)))
        console.log(JSON.stringify(await Promise.all(jobs), null, 2))
    } finally {
        fs.rmSync(dir, { recursive: true, force: true })
    }
}
// 不让 node --test 的自动发现意外启动 30 分钟基准测试。
if (!process.env.NODE_TEST_CONTEXT) main().catch(e => { console.error(e); process.exitCode = 1 })
