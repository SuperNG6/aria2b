# aria2b Rust 重构产品需求文档

草案 · 2026-12-29 · 开发分支 `rust` · 兼容基线 [v2.2.9（15b13b4）](https://github.com/SuperNG6/aria2b/tree/15b13b4)

## 1. 用户与交付目标

让 docker-aria2 维护者能够移除 aria2b 对 Node.js 的运行时依赖，让 NAS、OpenWrt 和 Linux 用户沿用原有的 aria2.conf、启动参数和内核封禁记录。Rust 版仍作为独立守护进程，与 aria2c 共用网络命名空间。它通过 JSON-RPC 读取 BT peer，按现有策略决定封禁对象，再调用系统防火墙执行封禁。

首版以**相同输入产生相同封禁决定、升级可回退**为发布条件。交付按架构区分的静态可执行文件、校验文件、构建用 Dockerfile、测试和迁移说明。本阶段交付 PRD，后续按第 6 节实施。首版不新增封禁策略、数据库、管理界面或独立常驻容器，不改动现有 npm 分发和 v2 发布流程。

用户升级后仍能执行以下命令，现有 s6 服务可沿用原来的路径和参数。

```sh
/usr/local/bin/aria2b -c /config/aria2.conf -u "$RPC_URL" -s "$SECRET"
```

## 2. 构建与安装

### 官方构建镜像

以 Docker Hub [官方 rust:latest](https://hub.docker.com/_/rust) 为构建源。2026-12-29 查询 [标签元数据](https://hub.docker.com/v2/repositories/library/rust/tags/latest) 并用 Buildx 核对，当前为 Debian Trixie，amd64 和 arm64 镜像配置均声明 `RUST_VERSION=1.101.0`。本次多架构索引快照如下。

```dockerfile
ARG RUST_IMAGE=docker.io/library/rust:latest@sha256:6b610a3d7898d4531aee71ec90b7ac072f128c323e5719af8ff8a97fd1fbe663
FROM ${RUST_IMAGE} AS builder
```

上面是拟用的构建阶段。每次升级工具链，先运行 `docker buildx imagetools inspect docker.io/library/rust:latest`，将解析出的索引摘要用于同批所有平台，记录 `rustc -Vv`、`cargo -V` 和源码提交。提交 Cargo.lock，使用 `cargo build --locked --release --target <目标>`。重建已发布版本时沿用该版本的摘要和锁文件。

### 平台和产物

对齐 [docker-aria2 构建矩阵](https://github.com/SuperNG6/docker-aria2/blob/HEAD/.github/workflows/Build%20Image.yml)。首版建议分平台构建，使用目标架构的官方 Rust 镜像，安装对应 musl 工具链和标准库。优先原生 runner，缺少时使用 Buildx + QEMU。构建镜像基于 glibc，直接复制默认编译产物到 Alpine 会有动态加载器兼容风险。

| Docker 平台 | Rust 目标 | 下载文件 |
|---|---|---|
| linux/amd64 | x86_64-unknown-linux-musl | aria2b-linux-amd64 |
| linux/arm64 | aarch64-unknown-linux-musl | aria2b-linux-arm64 |
| linux/arm/v7 | armv7-unknown-linux-musleabihf | aria2b-linux-armv7 |

每个产物附同名 `.sha256`。用 `readelf` 验证架构且无动态解释器和共享库依赖，在无 Node.js 的对应 Alpine 容器中运行帮助、版本和模拟扫描。仅导出二进制和校验文件供安装，保留 MIT 及 peerId 识别代码的原始版权声明。运行环境继续提供 ipset、iptables、按需使用的 legacy 后端、CA 证书和时区数据。容器仅需额外授予 `NET_ADMIN`，不要求特权模式。

## 3. 必须兼容的用户行为

以 [app.js](../app.js)、[现有测试](../test/) 和 [维护约定](../AGENTS.md) 为基线。遇到说明与实现不一致，先固定可复现用例，记录差异再决定是否变更。

### 3.1 配置与命令行

按默认值、系统 IPv6 探测、aria2.conf、CLI 的顺序合并。未指定 `-c` 时依次查找 `$HOME/.aria2/aria2.conf`、`/tmp/etc/aria2/aria2.conf.main`、`/etc/aria2/aria2.conf`、`./aria2.conf`，取首个存在的文件。只跳过整行注释，按首个等号分隔键值。显式配置不可读或路径为空时禁止悄悄切换到默认 RPC。

| CLI | aria2.conf | 默认值及约束 |
|---|---|---|
| `-c, --config` | — | 自动查找 |
| `-u, --url, --rpc-url` | `rpc-secure`、`rpc-listen-port` | `http://127.0.0.1:6800/jsonrpc` |
| `-s, --secret` | `rpc-secret` | 空字符串，保留前导零 |
| `-b, --block-keywords` | `ab-bt-ban-client-keywords` | XL,SD,XF,QD,BN,DL,TS,DT,HP,XM,FG,NX |
| `--noprogress-keywords` | `ab-bt-noprogress-keywords` | 上述默认名单加 Unknown |
| `--noprogress-piece`、`--noprogress-wait` | `ab-bt-noprogress-piece`、`ab-bt-noprogress-wait` | 5 个分片、10 次 |
| `--scan-interval` | `ab-bt-scan-interval` | 5000 毫秒，限制在 1000–60000 |
| `--timeout` | `ab-bt-ban-timeout` | 86400 秒，超过 2147483 秒时下调并警告 |
| `--rpc-no-verify` | `ab-rpc-no-verify` | 显式布尔值优先 |
| `--rpc-ca`、`--rpc-cert`、`--rpc-key` | 对应 `ab-rpc-*` | 文件或 Base64 内容 |
| — | `disable-ipv6` | 由 `/proc/net/if_inet6` 是否存在决定，配置只能关闭 |

兼容 `--key=value`、`--key value`、短选项与独立值。缺值不得变成字符串 true 或数字 1，非法正整数告警并忽略。`-h/--help`、`-v/--version` 不访问 RPC 和防火墙，退出码为 0。`--flush` 单次重建受管集合和规则后退出，不启动扫描。配置、ipset 或 IPv4 初始化失败时返回 1，IPv6 单独失败沿用降级行为。

### 3.2 RPC 与扫描周期

- 使用 HTTP(S) 长连接。每轮先调用 `aria2.tellActive` 取 gid，空列表即完成。有任务时只追加一次 `system.multicall`，按 gid 成对请求 `aria2.tellStatus` 的 numPieces、pieceLength 和 `aria2.getPeers`。认证参数放在普通调用和各子调用的首位。
- 每次请求从连接到响应体结束共用 30 秒期限，流式限制响应体为 64 MiB。禁止自动重定向。3xx、无效 JSON、tellActive 非数组均算失败。HTTP 400 中的 RPC 错误要保留可读原因，Unauthorized 提示核对密钥。
- HTTPS 默认校验证书，仅 localhost、合法 127.0.0.0/8 字面量和 ::1 默认豁免，显式 `--rpc-no-verify=false` 或配置文件中的 false 可恢复校验。覆盖 IPv6 URL、自签证书、客户端证书及伪装成本机的域名。TLS 材料以 `readTlsMaterial` 的文件优先、一次 Base64 解码为准，迁移说明澄清旧 README 的两次编码说法。
- 单轮完成后再计时，绝不重叠。整轮失败时延迟逐次翻倍，最高 60 秒，仅第 1、2、5 次及 10 的倍数记录失败。子调用报错、数量不符或结构异常时处理完整的 gid，保留缺失状态，按正常间隔继续。仅完整成功才清理消失的 peer，成功空列表也要清理。每轮淘汰过期封禁缓存。

### 3.3 封禁决定

1. 跳过已封 IP、关闭 IPv6 时的 IPv6 peer 和受保护地址。保护范围包括 127.0.0.0/8、RFC1918、169.254.0.0/16、::1、fc00::/7、fe80::/10 及映射到受保护 IPv4 的 IPv6 地址。100.64.0.0/10 仍参与判断。写入前再次验证地址及保护范围。
2. 按字节解码百分号编码的 peerId，保留已有客户端表和表外 Az 格式的两字符 origin。普通关键词按大小写做 origin 子串匹配。Unknown 仅匹配未知客户端，关键词本身忽略大小写。直接封禁优先于无进度监控。
3. 用原始 `(gid, peerId, ip)` 区分状态。仅监控名单命中、上传速度大于 1024 B/s、分片长度为正且 bitfield 无非零十六进制位时，累加「上传速度 × 配置间隔秒数」。条件失效清除该状态。累计量严格超过分片阈值后，下载速度为零则等待计数加一，否则计数归零。严格超过等待阈值才入队。保留原有估算方法，日志注明估算值。
4. 入队即删除对应监控状态。按顺序调用 `ipset add`，携带 timeout 和 `-exist`。成功后才写缓存并跳过同轮重复 IP，失败允许后续条目重试。监控状态上限 50000，封禁缓存上限 200000，达到容量后淘汰最早插入项。

**边界验收样例**　默认参数下，未知公网 peer 的分片长度为 10240 字节，上传速度恒为 2048 B/s，下载速度与 bitfield 均为零。每轮累计一个分片，第 5 轮尚未计数，第 6 轮首次计数，第 15 轮仍不封，第 16 轮才封。中途插入一次该 gid 子调用失败，计数应保留，封禁顺延一轮。

### 3.4 防火墙与进程生命周期

- 只管理 `bt_blacklist`、`bt_blacklist6` 及引用它们的 INPUT DROP 规则。使用参数数组直接启动系统命令。禁止清空全局表、修改 Docker 链、变更默认策略或自动安装软件。
- 启动读取一次 `ipset save`，支持 32 MiB 输出。IPv4、IPv6 分别用 `-L INPUT -n` 探测默认后端，再尝试 legacy。已有集合保留条目，仍以 `-C` 检查、缺失时 `-I` 补规则。新建集合用 `hash:ip` 和 `maxelem 200000`。仅从未重建且可用的集合恢复剩余有效期，不恢复监控计数。
- IPv6 单独不可用时继续 IPv4。守护模式下显式配置错误、ipset 读取失败或 IPv4 不可用时停止扫描、释放连接并保持进程存活，避免 s6 循环拉起。用四行中文说明暂停、原因、aria2c 不受影响及修复办法。优先判断权限，再区分缺包、后端不兼容和内核缺模块。修复后由用户重启服务。
- 初始化前安装 SIGTERM/SIGINT 处理器。停止时取消后续调度和在途 RPC，等待当前防火墙操作安全完成，停止继续出队，正常退出。暂停期间同样响应退出信号。
- 保留中文日志和下游识别的「aria2b 已启动」提示，仅在初始化成功进入扫描时输出。验证 RPC 连通性需单独检查实际请求。保留本地时间 `YYYY/MM/DD HH:mm:ss`、`HIDE_TIME_PREFIX=1` 和 `DEV=1`。所有日志包括错误链及调试输出都不得泄漏完整 secret、认证令牌或私钥。

## 4. 验收方案

基线在 Node.js 22.24.0 和 24.24.0 下分别通过语法检查、ESLint 和全部 141 项测试。以下是 Rust 版待执行的验收计划。测试输入使用合成密钥和脱敏数据。

| 验收项 | 测试方法 | 通过条件 |
|---|---|---|
| 行为对照 | 将 [test](../test/) 中的用例映射到 Rust 测试，两个版本回放相同的配置、RPC 响应序列和模拟命令结果 | 每项都有对应断言或差异说明。封禁 IP、轮次、集合、有效期和退出码无未解释差异 |
| 误封与漏封 | 覆盖全部默认代码、正常客户端、表外 BN、Unknown、空 peerId、私网、映射地址、CGNAT、阈值相等和等待中断 | 受保护地址零写入，命中样例均在预期轮次入队 |
| RPC 故障 | 模拟 302、400、慢连接、只发响应头、超大响应、单个 gid 失败及恢复 | 无跳转、无永久挂起，状态保留和退避符合第 3 节，日志搜索不到测试凭据 |
| 重启与权限 | 模拟缺 NET_ADMIN、缺 legacy、缺 xt_set、IPv6 失败、已有集合缺规则、重启及手动清理 | 正确暂停或降级，重复启动无重复规则，不误清其他集合，暂停时无扫描或重启风暴 |
| 真实环境 | 在隔离网络命名空间内运行 Alpine、s6 和真实 aria2c，以正常 peer 和命中 peer 各测至少 2 分钟 | 核对 RPC、集合条目、DROP 计数、到期和信号退出。保留前后规则差异。QEMU 缺内核模块时单列未验证项 |
| 资源占用 | 同机对照空闲和固定 1000 peer 回放，各运行 30 分钟，另做超过两张缓存容量的压力测试 | 报告产物体积、峰值 RSS、CPU 和每轮耗时 P95。无扫描重叠，缓存不超限，固定负载下内存不持续增长 |

真实防火墙测试只在隔离环境执行，不向宿主机网络写入规则。合成 peer 可使用文档地址 198.51.100.0/24，避免触发私网保护。没有实测数据前不承诺性能提升比例。

## 5. 迁移与回滚

[下游 Dockerfile](https://github.com/SuperNG6/docker-aria2/blob/HEAD/Dockerfile) 当前从最新正式 Release 下载通用文件 `aria2b`。直接用某一架构的 ELF 替换该文件会破坏其他架构的安装。

1. **并行验证**　在 `rust` 分支使用独立 CI 构建候选产物，沿用 v2 的通用下载入口。若需预发布，使用不触发既有 `v*` 工作流的标签，并标记为预发布，避免改变 latest。未经确认不推标签或发布。
2. **试装**　下游试验镜像固定候选版本，按 TARGETARCH 和 TARGETVARIANT 下载对应文件，校验 SHA-256 后安装为 `/usr/local/bin/aria2b`。未知架构明确报错。先验证 s6 v2/v3 的启动、暂停与定时重启，再评估移除 nodejs。禁止两个版本同时操作相同集合。
3. **切换**　三平台产物均通过验收且旧下载入口有兼容方案后再调整正式发布。旧脚本仍依赖 latest 时，继续维持 v2 为最新正式版。
4. **回滚**　出现误封、无法启动或规则异常时，停止 Rust 服务，恢复固定的 v2.2.9 镜像或原脚本及 Node.js，沿用原配置重启。检查集合、剩余有效期、INPUT 规则和首轮 RPC。回滚不自动执行 `--flush`，已误封的条目需单独核实并解除。

## 6. 实施顺序

| 阶段 | 交付物 | 完成条件 |
|---|---|---|
| M1 构建验证 | 独立 Cargo 二进制项目、Dockerfile、锁文件、三平台构建任务 | 三种 musl 产物在 Alpine 通过架构、依赖、帮助和版本检查 |
| M2 离线策略 | 配置解析、peerId 识别、状态机和对照样例 | 无需系统权限即可复现第 3 节的封禁决定 |
| M3 守护进程 | RPC、TLS、系统命令、信号处理、暂停和恢复提示 | 按第 4 节完成故障注入、日志脱敏及隔离环境实测 |
| M4 候选版本 | 校验文件、资源对照报告、安装与回滚指南 | 试装和回滚演练通过，记录未覆盖的平台限制和所有行为差异 |

Rust CI 从 M1 起执行 `cargo fmt --check`、`cargo clippy --locked --all-targets -- -D warnings` 和 `cargo test --locked`。迁移期间保留 Node.js 22/24 的现有检查和测试，维持可独立运行的对照基线。
