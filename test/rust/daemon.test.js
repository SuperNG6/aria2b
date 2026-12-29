'use strict'
// 在隔离 PATH 中同时运行 v2 与 Rust，检查真实进程对 RPC、信号和防火墙命令的处理。
const nodeTest = require('node:test')
const assert = require('node:assert/strict')
const fs = require('node:fs')
const os = require('node:os')
const path = require('node:path')
const http = require('node:http')
const https = require('node:https')
const { execFileSync, spawn } = require('node:child_process')
const { once } = require('node:events')
const { setTimeout: delay } = require('node:timers/promises')
const { program, rust } = require('../program.js')

// 未选择 Rust 可执行文件时，node --test 仍可独立跑原版基线。
const test = rust ? nodeTest : nodeTest.skip
const secret = '001234'
const fake = `#!/bin/sh
name=\${0##*/}
echo "$name $*" >> commands
case "$name:$1" in
  ipset:save)
    if [ "$MODE" = "deny" ]; then echo "Operation not permitted" >&2; exit 1; fi
    if [ "$MODE" != "new" ] && [ "$MODE" != "slow-create" ]; then
      echo "create bt_blacklist hash:ip timeout 60"
      echo "add bt_blacklist 198.51.100.20 timeout 55"
      echo "create bt_blacklist6 hash:ip family inet6 timeout 60"
    fi ;;
  ipset:create)
    if [ "$MODE" = "slow-create" ]; then /bin/sleep 0.4; echo created >> commands; fi ;;
  ipset:add)
    if [ "$MODE" = "slow-add" ]; then /bin/sleep 0.4; echo added >> commands; fi
    if [ "$MODE" = "retry" ] && [ ! -f retried ]; then
      : > retried
      echo "transient failure" >&2
      exit 1
    fi ;;
  iptables:-C) [ "$MODE" != "repair" ] || exit 1 ;;
  iptables:-I) [ "$MODE" != "setup-failure" ] || exit 1 ;;
  ip6tables:-L|ip6tables-legacy:-L) [ "$MODE" != "v6-failure" ] || exit 1 ;;
esac
exit 0
`

function temp(t) {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'aria2b-test-'))
    t.after(() => fs.rmSync(dir, { recursive: true, force: true }))
    return dir
}

async function start(t, { handler, mode = '', args = [], js = false, tls, tz, host = '127.0.0.1', conf = '' }) {
    const dir = temp(t)
    for (const name of ['ipset', 'iptables', 'ip6tables', 'iptables-legacy', 'ip6tables-legacy']) {
        fs.writeFileSync(path.join(dir, name), fake, { mode: 0o755 })
    }
    fs.writeFileSync(path.join(dir, 'aria2.conf'), 'rpc-secret=overridden\n' + conf)
    const requests = []
    const sockets = new Set()
    const server = tls ? https.createServer(tls) : http.createServer()
    server.on('request', async (req, res) => {
        sockets.add(req.socket)
        let data = ''
        for await (const chunk of req) data += chunk
        const msg = JSON.parse(data)
        requests.push(msg)
        const result = handler?.(msg, res, requests.length)
        if (result !== undefined) res.end(JSON.stringify({ jsonrpc: '2.0', id: msg.id, result }))
    })
    server.listen(0, host)
    await once(server, 'listening')
    const url = (tls ? 'https://' : 'http://') + (host === '::1' ? '[::1]' : host) +
        ':' + server.address().port + '/jsonrpc'
    const child = spawn(js ? process.execPath : program, [
        ...(js ? [path.resolve(__dirname, '../../app.js')] : []),
        '-c', 'aria2.conf', '-s', secret, '-u', url, '--scan-interval', '1000', ...args
    ], { cwd: dir, env: { HOME: dir, PATH: dir, MODE: mode, ...(tz ? { TZ: tz } : { HIDE_TIME_PREFIX: '1' }) } })
    const exit = once(child, 'close')
    let log = ''
    for (const stream of [child.stdout, child.stderr]) stream.setEncoding('utf8').on('data', chunk => { log += chunk })
    const commands = () => fs.existsSync(dir + '/commands') ?
        fs.readFileSync(dir + '/commands', 'utf8').trim().split('\n') : []
    async function until(predicate, ms = 6000) {
        const deadline = Date.now() + ms
        while (!predicate(log)) {
            if (Date.now() > deadline || child.exitCode !== null || child.signalCode) {
                assert.fail('未等到预期事件，进程日志\n' + log + '\n' + commands().join('\n'))
            }
            await delay(15)
        }
    }
    t.after(async () => {
        if (child.exitCode === null && !child.signalCode) child.kill('SIGKILL')
        await exit
        server.closeAllConnections()
        server.close()
    })
    async function stop(signal = 'SIGTERM') {
        child.kill(signal)
        assert.deepEqual(await exit, [0, null])
        assert.ok(!log.includes(secret) && !log.includes('token:'), '日志泄漏凭据')
    }
    return { requests, sockets, exit, commands, until, stop, child, log: () => log }
}

test('对照 v2：批量请求、子调用失败、累计状态、重复 IP 重试与封禁缓存', { timeout: 16000 }, async t => {
    async function replay(js) {
        let round = 0
        const direct = { peerId: '%2DXL1234%2Dabcdef012345', ip: '198.51.100.10' }
        const proc = await start(t, {
            js, mode: 'retry',
            conf: 'ab-bt-noprogress-piece=1\nab-bt-noprogress-wait=1\nab-bt-ban-timeout=120',
            handler(msg) {
                if (msg.method === 'aria2.tellActive') return [{ gid: 'a' }, { gid: 'b' }]
                round++
                const status = [{ pieceLength: '1024', numPieces: '100' }]
                return [status, [[direct, { ...direct, ip: '198.51.100.20' },
                    { ...direct, ip: '10.1.1.1' }, { ...direct, ip: '::ffff:192.168.1.2' },
                    { ...direct, ip: '198.51.100.11', peerId: '-BN0000-' }]],
                status, round === 2 ? { code: 1, message: 'gone' } : [[direct, direct, {
                    ip: '198.51.100.12', peerId: '-ZZ1234-', uploadSpeed: '4096', downloadSpeed: 0, bitfield: '00'
                }]]]
            }
        })
        await proc.until(log => log.includes('已封禁 IP：198.51.100.12'))
        await proc.stop()
        assert.equal(proc.sockets.size, 1)
        assert.equal(round, 3)
        assert.equal(proc.requests.length, 6)
        assert.deepEqual(proc.requests[0].params, ['token:' + secret, ['gid']])
        assert.deepEqual(proc.requests[1].params, [['a', 'b'].flatMap(gid => [
            { methodName: 'aria2.tellStatus', params: ['token:' + secret, gid, ['numPieces', 'pieceLength']] },
            { methodName: 'aria2.getPeers', params: ['token:' + secret, gid] }
        ])])
        const adds = proc.commands().filter(s => s.startsWith('ipset add'))
        assert.deepEqual(adds, [10, 11, 10, 12].map(n => 'ipset add -exist bt_blacklist 198.51.100.' + n + ' timeout 120'))
        return { adds, requests: proc.requests }
    }
    const [old, current] = await Promise.all([replay(true), replay(false)])
    assert.deepEqual(current, old)
})

test('重启只补缺失规则，SIGTERM 中断挂起的 RPC', { timeout: 5000 }, async t => {
    const p = await start(t, { mode: 'repair', handler(_, res) {
        res.writeHead(200, { 'Content-Length': '200' })
        res.write('{')
    } })
    await p.until(() => p.requests.length)
    assert.deepEqual(p.commands().filter(s => s.startsWith('iptables ')), [
        'iptables -L INPUT -n',
        'iptables -C INPUT -m set --match-set bt_blacklist src -j DROP',
        'iptables -I INPUT -m set --match-set bt_blacklist src -j DROP'
    ])
    assert.ok(!p.commands().some(s => /destroy|create/.test(s)))
    await p.stop()
})

test('启动失败保活，缺权限和缺配置不会触发 RPC', { timeout: 8000 }, async t => {
    for (const options of [{ mode: 'deny' }, { args: ['-c', 'missing'] }]) {
        const p = await start(t, options)
        await p.until(log => log.includes('处理：'))
        await delay(150)
        assert.match(p.log(), /已暂停扫描并保持进程运行/)
        assert.deepEqual(p.commands(), options.mode ? ['ipset save'] : [])
        assert.equal(p.requests.length, 0)
        await p.stop('SIGHUP')
    }
})

test('一次性 --flush 只操作受管集合，失败时退出 1', { timeout: 10000 }, async t => {
    const p = await start(t, { args: ['--flush', '--timeout=3000000'], conf: 'disable-ipv6=true' })
    assert.deepEqual(await p.exit, [0, null])
    assert.deepEqual(p.commands(), [
        'ipset save', 'iptables -L INPUT -n',
        'iptables -D INPUT -m set --match-set bt_blacklist src -j DROP',
        'ipset destroy bt_blacklist',
        'ipset create bt_blacklist hash:ip timeout 2147483 maxelem 200000',
        'iptables -I INPUT -m set --match-set bt_blacklist src -j DROP'
    ])
    for (const mode of ['deny', 'setup-failure']) {
        const bad = await start(t, { args: ['--flush'], mode })
        assert.deepEqual(await bad.exit, [1, null])
        assert.equal(bad.requests.length, 0)
        assert.match(bad.log(), /--flush 失败/)
    }
})

test('IPv6 独立初始化，失败只禁用 IPv6', { timeout: 10000 }, async t => {
    if (!fs.existsSync('/proc/net/if_inet6')) return t.skip('系统未启用 IPv6')
    for (const mode of ['new', 'v6-failure']) {
        const p = await start(t, { mode, handler(msg) {
            if (msg.method === 'aria2.tellActive') return [{ gid: 'only' }]
            return [[{}], [['2001:db8::10', '198.51.100.9'].map(ip => ({ peerId: '-XL1234-', ip }))]]
        } })
        await p.until(log => log.includes('已封禁 IP：198.51.100.9'))
        await p.stop('SIGINT')
        const adds = p.commands().filter(s => s.startsWith('ipset add'))
        assert.equal(adds.length, mode === 'new' ? 2 : 1)
        if (mode === 'new') {
            assert.ok(p.commands().includes('ipset create bt_blacklist6 hash:ip timeout 86400 maxelem 200000 family inet6'))
            assert.equal(adds[0], 'ipset add -exist bt_blacklist6 2001:db8::10 timeout 86400')
        } else {
            assert.match(p.log(), /仅启用 IPv4/)
        }
    }
})

test('HTTP 400 显示 Unauthorized，其他错误隐藏认证信息', { timeout: 6000 }, async t => {
    for (const message of ['Unauthorized', 'token:' + secret]) {
        const p = await start(t, { handler(_, res) {
            res.writeHead(400).end(JSON.stringify({ error: { code: 1, message } }))
        } })
        await p.until(log => log.includes('扫描失败'))
        await p.stop()
        assert.match(p.log(), message === 'Unauthorized' ? /Unauthorized.*rpc-secret/ : /敏感信息/)
    }
})

function certificates(t) {
    const dir = temp(t)
    const openssl = args => execFileSync('openssl', args, { cwd: dir, stdio: 'ignore' })
    const key = ['-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:prime256v1', '-nodes']
    openssl(['req', '-x509', ...key, '-days', '1', '-subj', '/CN=Test CA', '-keyout', 'ca.key',
        '-out', 'ca.pem', '-addext', 'basicConstraints=critical,CA:TRUE'])
    openssl(['req', '-new', ...key, '-subj', '/CN=localhost', '-keyout', 'key.pem', '-out', 'req.pem'])
    fs.writeFileSync(dir + '/ext', 'subjectAltName=IP:127.0.0.1,IP:::1\nextendedKeyUsage=serverAuth,clientAuth\n')
    openssl(['x509', '-req', '-in', 'req.pem', '-CA', 'ca.pem', '-CAkey', 'ca.key',
        '-CAcreateserial', '-out', 'cert.pem', '-days', '1', '-extfile', 'ext'])
    const pem = name => fs.readFileSync(path.join(dir, name + '.pem'))
    return { dir, ca: pem('ca'), cert: pem('cert'), key: pem('key') }
}

test('HTTPS 回环默认值、配置显式校验、自定义 CA 与双向 TLS', { timeout: 20000 }, async t => {
    const { dir, ca, cert, key } = certificates(t)
    const tls = { cert, key }
    const handler = () => []
    const local = await start(t, { tls, handler })
    await local.until(() => local.requests.length === 1)
    await local.stop()
    const verify = await start(t, { tls, handler, conf: 'ab-rpc-no-verify=false' })
    await verify.until(log => log.includes('扫描失败'))
    assert.equal(verify.requests.length, 0)
    await verify.stop()
    const mutual = await start(t, {
        tls: { ...tls, ca, requestCert: true, rejectUnauthorized: true },
        handler,
        args: ['--rpc-no-verify=false', '--rpc-ca', dir + '/ca.pem',
            '--rpc-cert', cert.toString('base64'), '--rpc-key', key.toString('base64')]
    })
    await mutual.until(() => mutual.requests.length === 1)
    assert.ok(!mutual.log().includes('PRIVATE KEY') && !mutual.log().includes(key.toString('base64')))
    await mutual.stop()
    try {
        const v6 = await start(t, { tls, handler, host: '::1' })
        await v6.until(() => v6.requests.length === 1)
        await v6.stop()
    } catch (e) {
        if (!['EADDRNOTAVAIL', 'EAFNOSUPPORT'].includes(e.code)) throw e
        t.diagnostic('当前环境无 IPv6 回环地址')
    }
})

test('不允许重定向、分块响应超限和无效 RPC 引起扫空', { timeout: 15000 }, async t => {
    for (const [response, expected] of [
        [res => res.writeHead(302, { Location: '/redirect' }).end(), /HTTP 302/],
        [res => res.end('{"result":"invalid"}'), /返回格式异常/],
        [res => {
            res.writeHead(200, { 'Transfer-Encoding': 'chunked' })
            const chunk = Buffer.alloc(1024 * 1024, 32)
            let remaining = 65
            const write = () => {
                while (remaining-- > 0) {
                    if (!res.write(chunk)) {
                        res.once('drain', write)
                        return
                    }
                }
                res.end()
            }
            write()
        }, /响应体超出上限/]
    ]) {
        const p = await start(t, { handler(_, res) { response(res) } })
        await p.until(log => log.includes('扫描失败'))
        assert.match(p.log(), expected)
        assert.equal(p.requests.length, 1)
        await p.stop()
    }
})

test('v2 的全部 Az 代码、表外代码和 Unknown 的判定保持一致', { timeout: 20000 }, async t => {
    const { detectPeerClient } = require('../../app.js')._internal
    const source = fs.readFileSync(path.resolve(__dirname, '../../app.js'), 'utf8')
    const codes = [...source.matchAll(/^\s*addAzStyle\('([^']+)'/gm)].map(m => m[1])
    assert.equal(codes.length, 94)
    const peers = [...codes, 'BN', 'QQ', 'ZZ'].map((code, i) => ({
        ip: '198.51.100.' + (i + 1),
        peerId: '-' + code + '1234-012345678901'
    }))
    const handler = msg => msg.method === 'aria2.tellActive' ? [{ gid: 'one' }] : [[{}], [peers]]
    for (const words of [codes, ['Unknown']]) {
        const p = await start(t, { mode: 'new', args: ['-b', words.join(',')], handler })
        // 等第二轮开始，证明第一轮已完成全部串行写入。
        await p.until(() => p.requests.length >= 3, 10000)
        await p.stop()
        const actual = p.commands().filter(s => s.startsWith('ipset add')).map(s => s.split(' ')[4])
        const expected = peers.filter(peer => {
            const { origin, client } = detectPeerClient(peer.peerId)
            return words.some(w => w === 'Unknown' ? client === 'unknown' : origin?.includes(w))
        }).map(peer => peer.ip)
        assert.deepEqual(actual, expected)
    }
})

test('收到停止信号后完成初始化或当前写入，不再处理下一个 IP', { timeout: 10000 }, async t => {
    for (const mode of ['slow-create', 'slow-add']) {
        const p = await start(t, {
            mode, conf: 'disable-ipv6=true',
            handler(msg) {
                if (msg.method === 'aria2.tellActive') return [{ gid: 'only' }]
                return [[{}], [['198.51.100.11', '198.51.100.12'].map(ip => ({ peerId: '-XL1234-', ip }))]]
            }
        })
        const prefix = mode === 'slow-add' ? 'ipset add' : 'ipset create'
        await p.until(() => p.commands().some(cmd => cmd.startsWith(prefix)))
        await p.stop()
        const commands = p.commands()
        if (mode === 'slow-create') {
            assert.deepEqual(commands.slice(-2), ['created', 'iptables -I INPUT -m set --match-set bt_blacklist src -j DROP'])
            assert.equal(p.requests.length, 0)
        } else {
            assert.equal(commands.at(-1), 'added')
            assert.equal(commands.filter(cmd => cmd.startsWith('ipset add')).length, 1)
        }
    }
})

test('启动日志使用本地时区，HIDE_TIME_PREFIX 可隐藏时间', { timeout: 12000 }, async t => {
    for (const tz of ['UTC', 'Asia/Shanghai', null]) {
        const before = Date.now()
        const p = await start(t, { tz, handler: () => [] })
        await p.until(log => log.includes('aria2b 已启动'))
        const after = Date.now()
        await p.stop()
        if (!tz) {
            assert.match(p.log(), /^\[aria2b\] aria2b 已启动/m)
            continue
        }
        const time = p.log().match(/^\[aria2b\] (\d{4}\/\d{2}\/\d{2} \d{2}:\d{2}:\d{2}) aria2b 已启动/m)
        assert.ok(time, p.log())
        const offset = tz === 'UTC' ? 'Z' : '+08:00'
        const instant = Date.parse(time[1].replaceAll('/', '-').replace(' ', 'T') + offset)
        assert.ok(instant >= before - 1000 && instant <= after, tz + ' 本地时间不符：' + time[1])
    }
})
