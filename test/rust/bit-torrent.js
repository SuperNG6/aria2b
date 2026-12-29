'use strict'
// 手动验收。只允许使用 --network none 的临时容器。所有数据、tracker 和连接均为本地生成。
const test = require('node:test')
const assert = require('node:assert/strict')
const { spawn, spawnSync, execFileSync } = require('node:child_process')
const { createHash } = require('node:crypto')
const fs = require('node:fs')
const http = require('node:http')
const net = require('node:net')
const { once } = require('node:events')
const { setTimeout: delay } = require('node:timers/promises')

const seedAddress = '198.51.100.1'
const normalAddress = '198.51.100.11'
const xlAddress = '198.51.100.12'
const stalledAddress = '198.51.100.13'
const seedPort = 6889
const pieceLength = 16384
const count = 1024
const secret = 'local-test-only'

function run(command, ...args) {
    return execFileSync(command, args, { encoding: 'utf8' }).trim()
}

function sha1(data) {
    return createHash('sha1').update(data).digest()
}

function createTorrent(dir, announce) {
    const piece = Buffer.alloc(pieceLength, 0x53)
    const size = pieceLength * count
    fs.writeFileSync(dir + '/seed.bin', Buffer.alloc(size, 0x53))
    const info = Buffer.concat([
        Buffer.from('d6:lengthi' + size + 'e4:name8:seed.bin12:piece lengthi' + pieceLength +
            'e6:pieces' + count * 20 + ':'),
        ...Array(count).fill(sha1(piece)), Buffer.from('7:privatei1ee')
    ])
    fs.writeFileSync(dir + '/local.torrent', Buffer.concat([
        Buffer.from('d8:announce' + announce.length + ':' + announce + '4:info'), info, Buffer.from('e')
    ]))
    return sha1(info)
}

async function tracker(t) {
    const address = Buffer.alloc(6)
    address.set(seedAddress.split('.').map(Number))
    address.writeUInt16BE(seedPort, 4)
    const server = http.createServer((req, res) => {
        const port = new URL(req.url, 'http://localhost').searchParams.get('port')
        if (Number(port) === seedPort) res.end('d8:intervali60e5:peers0:e')
        else res.end(Buffer.concat([Buffer.from('d8:intervali60e5:peers6:'), address, Buffer.from('e')]))
    })
    server.listen(0, '127.0.0.1')
    await once(server, 'listening')
    t.after(() => server.close())
    return 'http://127.0.0.1:' + server.address().port + '/announce'
}

function launch(t, dir, name, command, args) {
    const log = dir + '/' + name + '.log'
    const fd = fs.openSync(log, 'w')
    const proc = spawn(command, args, { cwd: dir, stdio: ['ignore', fd, fd] })
    fs.closeSync(fd)
    const exit = once(proc, 'close')
    t.after(async () => {
        if (proc.exitCode === null && !proc.signalCode) proc.kill()
        const timer = setTimeout(() => proc.kill('SIGKILL'), 5000)
        try { await exit } finally { clearTimeout(timer) }
    })
    return () => fs.readFileSync(log, 'utf8')
}

function simulate(t, hash, address, prefix, requestPieces) {
    const socket = net.createConnection({ port: seedPort, host: seedAddress, localAddress: address })
    let handshake = false
    let unchoked = false
    let buffer = Buffer.alloc(0)
    let index = 0
    socket.on('connect', () => socket.write(Buffer.concat([
        Buffer.from('\x13BitTorrent protocol'), Buffer.alloc(8), hash, Buffer.from(prefix.padEnd(20, 'X'))
    ])))
    socket.on('data', chunk => {
        buffer = Buffer.concat([buffer, chunk])
        if (!handshake && buffer.length >= 68) {
            handshake = true
            buffer = buffer.subarray(68)
            socket.write(Buffer.from([0, 0, 0, 1, 2])) // interested
        }
        while (handshake && buffer.length >= 4) {
            const length = buffer.readUInt32BE()
            if (buffer.length < length + 4) break
            if (length && buffer[4] === 1) unchoked = true
            if (length && buffer[4] === 0) unchoked = false
            buffer = buffer.subarray(4 + length)
        }
    })
    // 只请求分片，不通告 bitfield 或 have。封禁后继续发送以验证 DROP 计数。
    const timer = setInterval(() => {
        if (!handshake) return
        if (!requestPieces || !unchoked) return socket.write(Buffer.alloc(4))
        const packet = Buffer.alloc(17)
        packet.writeUInt32BE(13)
        packet[4] = 6
        packet.writeUInt32BE(index++ % count, 5)
        packet.writeUInt32BE(pieceLength, 13)
        socket.write(packet)
    }, 300)
    socket.on('error', e => t.diagnostic(address + ' ' + e.message))
    socket.on('close', () => clearInterval(timer))
    t.after(() => { clearInterval(timer); socket.destroy() })
}

async function rpc(method, ...params) {
    const body = JSON.stringify({ jsonrpc: '2.0', id: 'test', method: 'aria2.' + method,
        params: ['token:' + secret, ...params] })
    const res = await fetch('http://127.0.0.1:6800/jsonrpc', {
        method: 'POST', body, signal: AbortSignal.timeout(3000)
    })
    return (await res.json()).result
}

test('真实 aria2c 做种，屏蔽 XL 和持续无进度 peer，保留正常下载', {
    timeout: 180000,
    skip: process.env.NODE_TEST_CONTEXT ? '需要在隔离容器里直接运行脚本' : false
}, async t => {
    assert.ok(fs.existsSync('/.dockerenv'))
    assert.deepEqual(fs.readdirSync('/sys/class/net'), ['lo'], '必须使用 --network none')
    const dir = fs.mkdtempSync('/tmp/aria2b-bt-')
    fs.mkdirSync(dir + '/download')
    for (const ip of [seedAddress, normalAddress, xlAddress, stalledAddress]) {
        run('ip', 'addr', 'add', ip + '/32', 'dev', 'lo')
    }
    const hash = createTorrent(dir, await tracker(t))
    const common = ['--no-conf', '--enable-dht=false', '--enable-dht6=false', '--disable-ipv6=true',
        '--enable-peer-exchange=false', '--seed-time=10', '--seed-ratio=0', '--file-allocation=none',
        '--summary-interval=0', '--log-level=warn', 'local.torrent']
    const seedLog = launch(t, dir, 'seed', 'aria2c', [
        '--enable-rpc', '--rpc-secret=' + secret, '--check-integrity=true', '--listen-port=' + seedPort, ...common
    ])
    let task
    for (let i = 0; i < 50; i++) {
        await delay(200)
        task = (await rpc('tellActive').catch(() => []))[0]
        if (task?.seeder === 'true') break
    }
    assert.equal(task?.seeder, 'true', seedLog())
    launch(t, dir, 'normal', 'aria2c', ['--peer-id-prefix=-qB4600-', '--interface=' + normalAddress,
        '--dir=download', '--listen-port=6890', '--max-download-limit=32K', ...common])
    const log = launch(t, dir, 'aria2b', '/usr/local/bin/aria2b', [
        '-s', secret, '--scan-interval', '1000', '--timeout', '300'
    ])
    simulate(t, hash, xlAddress, '-XL1234-', false)
    simulate(t, hash, stalledAddress, '-ZZ1234-', true)
    let normalAfterBans = false
    for (let i = 0; i < 25; i++) {
        await delay(5000)
        const peers = await rpc('getPeers', task.gid)
        if (log().includes('已封禁 IP：' + stalledAddress) &&
            peers.some(p => p.ip === normalAddress && Number(p.uploadSpeed) > 0)) normalAfterBans = true
    }
    t.diagnostic(log())
    assert.match(log(), /连续异常 11 次/)
    assert.ok(!log().includes(secret))
    assert.ok(normalAfterBans, '封禁后未观察到第二个 aria2c 继续正常下载')
    for (const ip of [xlAddress, stalledAddress, normalAddress]) {
        const r = spawnSync('ipset', ['test', 'bt_blacklist', ip])
        assert.equal(r.status, ip === normalAddress ? 1 : 0, ip)
    }
    const rules = run('iptables', '-L', 'INPUT', '-n', '-v', '-x')
    t.diagnostic(rules)
    assert.match(rules, /^\s*[1-9]\d*\s+\d+\s+DROP.*bt_blacklist src/m)
})
