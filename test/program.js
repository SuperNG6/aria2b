'use strict'
// CLI 与启动测试默认跑 v2，也能原样检查编译好的 Rust 二进制。
const path = require('node:path')

const rust = process.env.ARIA2B_TEST_BIN
module.exports = {
    rust: !!rust,
    program: rust ? path.resolve(rust) : process.execPath,
    prefix: rust ? [] : [path.resolve(__dirname, '..', 'app.js')]
}
