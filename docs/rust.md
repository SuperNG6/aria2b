# 构建、部署与回滚

适用于 [v3.0.0](https://github.com/SuperNG6/aria2b/releases/tag/v3.0.0)。此分支不向 docker-aria2 仓库写入变更。下载名由架构决定，旧 `releases/latest/download/aria2b` 是 v2 脚本入口，不可直接替换成某个架构的 ELF。

## 构建

在仓库根目录用 Docker Buildx 构建。三个目标使用同一份源码、[Dockerfile](../Dockerfile) 中固定索引的官方 Rust 和 Cargo.lock。运行时不需要 Rust、Node.js、Python、OpenSSL 动态库或数据库。使用 systemd 或容器提供 ipset、iptables、按需的 legacy/IPv6、时区和可信 CA。单独运行程序不需要 Docker。

```sh
set -eu
for spec in amd64:amd64 arm64:arm64 arm/v7:armv7; do
    platform=${spec%:*}
    name=aria2b-linux-${spec#*:}
    docker buildx build --platform "linux/$platform" --build-arg RUN_TESTS=1 \
        --output "type=local,dest=artifacts/$name" .
    (cd "artifacts/$name" && sha256sum -c "$name.sha256")
done
sh docker/package.sh v3.0.0 artifacts dist
(cd dist && sha256sum -c SHA256SUMS)
```

打包要求输出目录尚未创建，避免把旧文件混入同一版本。仅构建单平台时可直接运行 `docker buildx build --platform linux/amd64 --build-arg RUN_TESTS=1 --output type=local,dest=dist .`，检查同名校验文件。CI 下载的压缩包解压后需恢复可执行权限。

| 平台 | Rust 目标 | 目标程序执行方式 |
|---|---|---|
| linux/amd64 | x86_64-unknown-linux-musl | 在 amd64 原生运行 |
| linux/arm64 | aarch64-unknown-linux-musl | 原生或 qemu-aarch64 |
| linux/arm/v7 | armv7-unknown-linux-musleabihf | 原生或 qemu-arm，要求硬浮点 ABI |

构建使用本机编译器。跨架构时，C 依赖用目标 GCC，最终链接使用 Rust 的 musl 和 LLD。检查 ELF Machine、INTERP、NEEDED，执行帮助、版本与目标测试。每个二进制配同名 SHA-256，记录编译器、目标、基础镜像、锁文件及 Debian 工具版本。重新分发时带上 LICENSE 和 licenses.tar.gz。

升级工具链前运行 `docker buildx imagetools inspect docker.io/library/rust:latest`，核对稳定版本和多架构索引，再同时更改三个目标的构建基准。固定基础镜像和锁文件并未冻结 Debian 镜像站。复现时还要核对 build-*.txt 和文件摘要。企业代理可传 `--secret id=ca_bundle,src=/etc/ssl/certs/ca-certificates.crt`，构建不会把该文件打入分发包。

## docker-aria2 试装

下游核对基线为 [SuperNG6/docker-aria2@6653a99](https://github.com/SuperNG6/docker-aria2/tree/6653a993b2672c3179adaca1ee81c5eaa8a4113c)。`40-config` 在容器初始化时处理 CRA2B，`false` 会清除带 restart-aria2b 标记的任务。只在正在运行的 shell 里设置变量不会更新 crontab。

### 只读挂载验证

先记录在用镜像的不可变摘要、Compose 配置、原服务路径和版本，备份配置目录并保护密钥。校验目标文件，确认没有同一网络命名空间中的第二个实例。将下列片段合并到原服务，保留其余配置、网络和数据卷，重建容器。

```yaml
services:
  aria2:
    cap_add: [NET_ADMIN]
    environment:
      A2B: "true"
      CRA2B: "false"
      A2B_DISABLE_LOG: "false"
    volumes:
      - ./dist/aria2b-linux-amd64:/usr/local/bin/aria2b:ro
```

沿用原 s6 脚本时仍会通过 `-s` 传参，进程列表可能暴露密钥，镜像也仍有 Node.js。试装时不要把容器环境、完整进程参数、RPC 请求或全量日志贴到公开渠道。

### 移除 Node.js 的试验镜像

[Dockerfile.aria2](../docker/Dockerfile.aria2) 以固定的 a2b 变体为基础，校验本地文件、卸载 nodejs、替换服务入口并设 CRA2B=false，不需要创建 GitHub Release。请先确认当前镜像中的其他扩展不依赖 Node.js。下例在 amd64 上运行，其他架构构建时需原生主机或配置好对应构建模拟器。

```sh
docker buildx build --platform linux/amd64 --build-context artifacts=./dist \
  -f docker/Dockerfile.aria2 --load -t local/aria2b:s6v2 .
docker buildx build --platform linux/amd64 --build-context artifacts=./dist \
  --build-arg ARIA2_IMAGE=superng6/aria2:a2b-latest-s6v3@sha256:471743adbbc02898f325e201a647cd3e68d47bc22860022f7f82bc604d7281a9 \
  -f docker/Dockerfile.aria2 --load -t local/aria2b:s6v3 .
```

[服务入口](../docker/aria2b.run) 保留 A2B 和 A2B_DISABLE_LOG。下游 `30-config` 将 PORT 写入 `rpc-listen-port`，Rust 统一读取端口和 `rpc-secure`。与 aria2c 一致，只有非空 SECRET 才通过 ARIA2B_RPC_SECRET 覆盖配置文件。独立运行时，显式设置 `ARIA2B_RPC_SECRET=` 仍会传空密钥。启动时无需 curl 探测，RPC 未就绪由程序自动恢复。下游正式集成时直接从 a2b 变体的安装列表移除 nodejs，以免将旧运行时保留在基础镜像层。按 TARGETARCH、TARGETVARIANT 选择受信任的固定版本文件和摘要，未知架构构建失败。standard 变体保持不变。更新下游的构建版本戳、Compose 示例、启动说明和断言。保持旧 v2 镜像可用，待下游迁移完成再评估 GitHub latest。

### 验收与回滚

```sh
docker exec aria2 aria2b -v
docker exec aria2 s6-svstat /var/run/s6/services/aria2b
docker exec aria2 sh -c 'crontab -l 2>/dev/null | grep restart-aria2b || true'
docker exec aria2 iptables -S INPUT
docker exec aria2 ipset list bt_blacklist -t
```

1. 无重启任务、仅一个受管实例、INPUT 对应规则恰好一条。启用 IPv6 时同样检查 ip6tables 和 bt_blacklist6。不要把进程存活或单条启动提示当成有效扫描证明，临时开启 DEV，确认连续成功、真实 Peer 转移、没有异常重试。记录 PID 与 /proc 启动时钟。
2. 先在隔离容器验证规则丢失、集合清空和 aria2c 重启。生产环境不要为测试而删除规则。保留灰度期间的 RSS、FD、扫描耗时、误封、实际流量、恢复时间和异常日志，检查至少跨过两小时窗口。
3. 遇到误封、流量中断、扫描停止或进程反复重启时，停掉候选服务，取消只读覆盖或恢复此前保存的镜像摘要和配置。恢复 v2.2.9 原脚本、Node.js 和原先的 CRA2B 值，重建容器。若原脚本使用 `-s` 而密钥以连字符开头，应改为 `--secret="$SECRET"` 或受控配置文件。
4. 原位切换可以保留有效的内核封禁。**重建容器且使用独立网络命名空间时，旧命名空间销毁会丢失集合**。不要把测试中的原位回滚当成跨命名空间持久化保证。检查规则、首轮 RPC 和剩余期限。回滚不自动清空名单，确认误封后单独 `ipset del`。需修订同名集合类型或容量时先评估其他使用者，程序不会自行销毁。

## 封禁排查

在运行 aria2c 的容器或同一网络命名空间内检查。下例 IP 请换成日志中的地址。IPv6 使用 `bt_blacklist6` 和 `ip6tables`。若启动日志提示切换到了 legacy，使用对应的 `iptables-legacy` 或 `ip6tables-legacy`。

```sh
ipset test bt_blacklist 198.51.100.8
ipset list bt_blacklist -t
iptables -vnxL INPUT --line-numbers
```

1. 先确认 IP 在集合内、条目尚未过期，且实际流量经过该 INPUT 链。通过 RPC 连接远端 aria2c 不会让防火墙规则自动生效在远端。
2. 若新连接被挡住而已有连接仍传输，检查受管 DROP 之前是否有匹配的 ACCEPT，例如 `ESTABLISHED,RELATED`。在有流量时对比两次计数。DROP 计数是整条规则的汇总。aria2b 只补缺失规则，不重排已有规则，请通过原防火墙管理工具确认优先级。
3. 同名集合应为对应地址族的 `hash:ip`，支持 timeout 且不聚合地址。启动、每次校准和清空前都会检查集合头。检查失败时 IPv4 暂停扫描，IPv6 单独降级。请先停服务、确认集合用途并备份，迁移为单 IP 集合后再启动。避免在服务运行时替换同名集合。

## 普通 Linux 与 systemd

例如将下列内容保存为 `/etc/systemd/system/aria2b.service`。按实际路径调整。非 root 服务帐号还需有读配置、命令执行与 xtables 锁权限。将 RPC 限制在可信网络，配置文件建议仅服务帐号可读。

```ini
[Unit]
Description=aria2b BT peer filter
After=network.target

[Service]
Type=simple
ExecStart=/usr/local/bin/aria2b -c /etc/aria2/aria2.conf
Restart=on-failure
RestartSec=15s
TimeoutStopSec=10s
CapabilityBoundingSet=CAP_NET_ADMIN CAP_NET_RAW
NoNewPrivileges=yes

[Install]
WantedBy=multi-user.target
```

用 `systemctl daemon-reload` 和 `systemctl enable --now aria2b` 启用。不要再叠加 cron 或独立守护程序。

## 本地测试

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
export ARIA2B_TEST_BIN="$PWD/dist/aria2b-linux-amd64"
python3 test/rust/daemon.py
python3 test/rust/outage.py
python3 test/rust/soak.py "$ARIA2B_TEST_BIN" /path/to/new-results --seconds 86400 --peers 10000 --churn --faults
```

主机测试仅用 Python 标准库、本地 OpenSSL 工具、/proc 与隔离的 PATH 替身。soak 要求结果目录不存在，定时输出 metrics.csv 和 scan.log。其他负载使用 0、1000、5000，固定负载去掉 churn 和 faults。用 `python3 test/rust/report.py soak /path/to/new-results` 独立重算内存、时钟、FD、扫描与恢复统计。仅重放历史性能对照需要另备 Node.js 和 `git show 15b13b4:app.js`，两端都加 `--compare`，v2 将二进制位置改成 app.js 并加 `--node "$(command -v node)"`。

下列操作仅用于**一次性、无外部网卡的新测试容器**。脚本会在该网络命名空间内修改规则。不要改成 host 网络，也不需要 privileged。

```sh
docker build -t a2-test -f test/rust/Dockerfile .
run_isolated() {
  docker run --rm --network none --cap-add NET_ADMIN \
    -v "$PWD/test/rust:/tests:ro" -v "$ARIA2B_TEST_BIN:/usr/local/bin/aria2b:ro" a2-test "$@"
}
run_isolated sh /tests/netfilter.sh /usr/local/bin/aria2b
run_isolated python3 /tests/kernel.py repair
run_isolated python3 /tests/kernel.py stress --rounds 120
run_isolated python3 /tests/bit_torrent.py --rates 32 --stalled 20 --piece 262144 --seconds 720 --trace
sh test/rust/s6.sh "$ARIA2B_TEST_BIN"
```

`s6.sh` 先在隔离容器中验证新入口的空 SECRET 和文件端口，再使用原镜像入口创建 v2/v3 演练容器，注入故障后故意杀死测试服务再回滚，不得用作连续运行样本。长期验证可在独立测试容器内执行 `sh sample.sh 86400 60`，保存 CSV 和带时间的 aria2b 调试日志，确认启动时钟及 PID 不变。

## CI 与发布边界

[CI](../.github/workflows/ci.yml) 检查 Rust、Shell 和 Python，构建三个架构并上传独立产物。手动选择 extended 可在隔离容器中执行真实测试，需要 runner 内核支持 ipset 与 xt_set。[发布工作流](../.github/workflows/release.yml) 仅响应 v3 标签，复用完整检查并校验标签、Cargo 版本、CHANGELOG、三套文件和摘要。只创建非 latest 草稿，需人工审核后才可公开。推送到 rust 分支只会触发 CI。发布 v3 时保留 v2 的 latest 下载入口。
