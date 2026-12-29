# aria2b Rust 试用版验收记录

2026-12-29 · `2.2.9-rust.1` · 对照版本 [Node.js v2.2.9](https://github.com/SuperNG6/aria2b/tree/15b13b4)

[构建与复现步骤](rust.md) · [原始需求](rust-prd.md)

## 构建条件

使用 Docker Hub 官方 Rust 镜像，索引摘要见 [Dockerfile](../Dockerfile)。rustc 和 Cargo 均为 1.101.0。构建主机为 Linux amd64。每个目标都启用 `RUN_TESTS=1`，执行 `cargo build --locked --release` 和目标平台测试。用 `readelf` 检查静态链接，运行帮助和版本命令，再回读每个二进制的 SHA-256。

- Rust 源码通过 rustfmt 和启用 `-D warnings` 的 Clippy。Cargo Audit 0.23.0 使用 RustSec 数据库 `a55cc7f` 检查 Cargo.lock，未报告已知漏洞或警告。日志时间使用 Jiff 1.1.1，已移除停止维护的 chrono。
- Node.js 22.24.0 和 24.24.0 各通过语法检查、ESLint、141 项原版测试以及 19 项针对 amd64 Rust 程序的进程测试。
- ShellCheck 检查构建和防火墙脚本，actionlint 检查两份 CI 配置。Docker Buildx 的构建检查通过。
- 提交 `a4f3463` 的 [Node.js CI](https://github.com/SuperNG6/aria2b/actions/runs/52553867581) 和 [Rust CI](https://github.com/SuperNG6/aria2b/actions/runs/52553867772) 均通过。下载并校验三份 GitHub Actions 压缩包，解压后的可执行文件均与本地 Docker 构建逐字节一致。未创建正式 Release。

| 平台 | 文件 | 大小 | Rust 测试 | 进程测试 |
|---|---|---:|---:|---:|
| linux/amd64 | `aria2b-linux-amd64` | 3,938,560 字节 | 25/25 | 19/19 |
| linux/arm64 | `aria2b-linux-arm64` | 3,412,600 字节 | 25/25 | 19/19 |
| linux/arm/v7 | `aria2b-linux-armv7` | 3,082,860 字节 | 25/25 | 19/19 |

amd64 原生执行。ARM 程序通过 QEMU 执行，分别在对应架构的 Alpine 根文件系统中验证帮助和版本。涉及内核的测试均使用同一台 amd64 主机的独立网络命名空间、宿主内核和原生防火墙工具。尚未在 ARM 实机、OpenWrt 或群晖内核上验证。

## 兼容性对照

| 旧版测试入口 | Rust 验证内容 |
|---|---|
| `config`、`parseargv`、`cli` | 默认值、配置优先级、前导零、缺值和显式空值、布尔解析、间隔与超时边界、一次性退出码 |
| `unit` | 94 项 Az 代码、表外代码、Unknown、二进制 peerId、特殊识别格式、白名单和过期处理 |
| `cron` | 新旧进程回放同一组 RPC 响应，对比连续三轮请求及 ipset 命令，包括部分失败、同轮重试和成功去重 |
| `rpc` | HTTP 长连接、400 鉴权错误、拒绝 3xx、断流、超时、非法 JSON、分块响应超过 64 MiB、自签 HTTPS、自定义 CA、双向 TLS 和 IPv6 地址 |
| `iptables`、`startup` | nft 与 legacy 后端切换、权限提示、缺少 xt_set、IPv6 降级、补装规则、快照恢复、暂停保活和信号退出 |

Rust 测试按用户可观察到的行为组织。Node.js 的 Agent、计时器引用和模块导出等实现细节通过对应的连接复用、进程存活和状态清理行为验证。Rust 日志不输出 RPC 密钥和带认证信息的 URL。安装提示已去掉 nodejs。

### 策略边界

- 默认配置下，每轮恰好上传一个分片，进度位全零且没有下载速度。第 5 轮累计恰等于阈值，第 6 轮开始计数，第 16 轮才封禁。插入一轮该任务的 RPC 子调用失败后，封禁延至第 17 轮。
- 一次模拟扫描覆盖坏记录与正常 peer 并存的情况。失败的子调用不会抹去已有累计，有效记录仍可触发封禁。
- 压力用例超过 50000 个监控状态和 200000 个已封地址，验证容量上限和按插入顺序淘汰。回环、私网、链路本地和对应的 IPv4 映射地址均跳过。
- 在防火墙建表期间和写入第一条封禁时分别发送 SIGTERM。前者完成初始化，后者完成当前写入后停止。挂起的 RPC 可直接中断。

### 容器与回滚

在仅有回环网卡的独立容器内运行测试，未改宿主机防火墙。

1. 无 Node.js 的 Alpine 3.25 使用模拟 RPC 和真实 ipset、iptables、ip6tables。IPv4 和 IPv6 各命中一个地址，两个受保护地址均被跳过。检查 INPUT 规则后执行 `--flush`，另建的无关集合仍保留原条目。
2. 下游 `superng6/aria2:a2b-latest` 和 `a2b-latest-s6v3` 分别运行 s6 v2 和 v3。移除受管规则再重启服务，程序只补装一条规则，恢复两条封禁。9 秒的记录正常失效，120 秒的记录在切回 v2.2.9 后仍生效。切换期间保持单实例。核对了镜像注册的定时重启命令，手动执行同一条 `s6-svc -r` 命令验证恢复行为，未等待两小时的定时周期。
3. 移除容器的 NET_ADMIN 后，aria2b 输出权限诊断并保持暂停。两次检查进程号一致，aria2c 仍通过 RPC 返回版本 1.37.0。

### 真实 BT 下载

使用 [隔离测试脚本](../test/rust/bit-torrent.js) 为最终三个目标文件各运行一组测试，每组观察 125 秒。容器使用 aria2c 1.37.0 做种，第二个 aria2c 正常下载，另外建立一个带 XL 前缀的 peer 和一个只请求数据、不报告进度的未知 peer。扫描间隔 1 秒，封禁时长 300 秒，分片大小 16 KiB。只使用容器内的 tracker 和测试数据。

| 目标程序 | XL | 无进度 peer | 正常下载 | INPUT DROP 包数 |
|---|---|---|---|---:|
| amd64 | 直接封禁 | 第 11 次异常封禁 | 继续 | 40 |
| arm64（QEMU） | 直接封禁 | 第 11 次异常封禁 | 继续 | 40 |
| armv7（QEMU） | 直接封禁 | 第 11 次异常封禁 | 继续 | 40 |

ARM 两组在 amd64 容器内由 QEMU 运行对应的 aria2b 可执行文件，aria2c、ipset 和 iptables 使用主机架构。三组均通过实际的 `ipset test` 确认两条命中地址和一条未封禁地址，且在封禁后仍能从 RPC 观察到正常客户端接收数据。

## 资源测量

在同一台 Linux amd64 主机的隔离容器中，同时运行 Rust 试用版和 Node.js 24.24.0 下的 v2.2.9。使用 [回放脚本](../test/rust/bench.js)，分别测量空闲和 1000 个 peer 的固定负载，每组 30 分钟，扫描间隔 5 秒。活跃组有一个任务，1000 个不同地址持续参与无进度监控，但未达到封禁条件。测试使用本地模拟 RPC 和防火墙。[查看原始测量数据](rust-benchmark.json)。

| 场景 | 版本 | 扫描轮数 | 峰值 RSS（MiB） | CPU 时间（秒） | 每轮额外耗时 P95（毫秒） |
|---|---|---:|---:|---:|---:|
| 空闲 | Node.js | 359 | 60.68 | 2.42 | 55.15 |
| 空闲 | Rust | 360 | 3.13 | 0.52 | 21.95 |
| 1000 个 peer | Node.js | 358 | 77.53 | 7.34 | 87.48 |
| 1000 个 peer | Rust | 359 | 4.02 | 2.31 | 50.06 |

1000 个 peer 下，Rust 进程每 30 秒采样一次，前 5 分钟和最后 5 分钟的 RSS 中位数分别为 3.34 MiB 和 3.38 MiB。

峰值 RSS 取进程结束测量时的 VmHWM（原始数据的 `peakKiB`）和全部 60 次 RSS 采样中的较大值。CPU 时间为进程用户态与内核态时间之和，不含模拟服务器。每轮额外耗时按相邻两次 tellActive 到达时间差减去 5 秒估算，包括通信、计时器和系统调度延迟。测量期间主机也在执行构建和测试。这是单机单次对照，不代表 NAS、ARM 实机或大量防火墙写入时的性能。
