# aria2b Rust 版使用指南

`2.2.9-rust.1` 是针对 Linux 的试用版。守护进程和扫描策略均由 Rust 实现。它与原来的 aria2c 共享网络命名空间，沿用同一份 aria2.conf。无需安装 Node.js、npm、Rust 运行时或 OpenSSL 动态库。

## 构建

在仓库根目录执行。Dockerfile 最后一阶段用于导出文件，使用 Buildx 的本地输出即可。

| 设备 | Buildx 平台 | 文件 |
|---|---|---|
| x86-64 Linux、常见 Intel/AMD NAS | `linux/amd64` | `aria2b-linux-amd64` |
| 64 位 ARM Linux | `linux/arm64` | `aria2b-linux-arm64` |
| 32 位 ARMv7，硬浮点 ABI | `linux/arm/v7` | `aria2b-linux-armv7` |

```sh
# 仅构建本机所需平台时，保留对应的一项即可。
for platform in linux/amd64 linux/arm64 linux/arm/v7; do
    docker buildx build --platform "$platform" --build-arg RUN_TESTS=1 \
        --output type=local,dest=dist . || exit 1
done
(cd dist && sha256sum -c aria2b-linux-*.sha256)
```

导出目录中包含可执行文件、同名 SHA-256 校验文件、项目许可 `LICENSE` 和依赖声明 `licenses/`。运行时只需安装对应架构的一个可执行文件。重新分发时附上许可和声明。

默认使用 [Docker Hub 官方 rust:latest](https://hub.docker.com/_/rust) 的固定快照。首次构建需联网下载 Debian 软件包、Rust 标准库和 Cargo.lock 中的依赖。构建机使用本机编译器，跨架构时由目标 GCC 编译 C 依赖，由 Rust 自带的 LLD 和 musl 完成静态链接。QEMU 只运行目标程序和测试。所有构建都会检查 ELF 动态依赖和 `-h`、`-v`，`RUN_TESTS=1` 额外运行目标平台的 Rust 测试。

如需主动更新工具链，先运行 `docker buildx imagetools inspect docker.io/library/rust:latest`，核对新版本和多架构索引摘要。在三个构建中传入相同的 `--build-arg RUST_IMAGE=docker.io/library/rust:latest@sha256:<索引摘要>`，验证后再更新 Dockerfile。若企业代理使用私有 CA，可传 `--secret id=ca_bundle,src=/etc/ssl/certs/ca-certificates.crt` 指定包含该 CA 的 PEM 信任库，仅供构建阶段使用。

## 安装与试运行

1. 在与 aria2c 相同的网络命名空间准备 ipset、iptables、IPv6 所需的 ip6tables 和宿主机内核模块。Alpine 可用 `apk add --no-cache ipset iptables iptables-legacy ca-certificates tzdata`。容器授予 `NET_ADMIN`，不需要特权模式。使用 host 网络时会影响宿主机的 INPUT 流量。
2. 校验对应的 SHA-256。若从 CI 的压缩包取出文件，安装时恢复执行权限。保留原有镜像或可执行文件及 Node.js 环境，停止旧版服务。以下命令以 amd64 为例。

   ```sh
   (cd dist && sha256sum -c aria2b-linux-amd64.sha256)
   install -m 755 dist/aria2b-linux-amd64 /usr/local/bin/aria2b
   aria2b -v
   aria2b -h
   ```

3. 继续使用原来的启动命令。配置中包含 RPC 信息时，使用 `aria2b -c /config/aria2.conf`。若密钥由容器环境提供，使用下面的形式，以免开头的连字符被当成参数名。

   ```sh
   aria2b -c /config/aria2.conf -u "$RPC_URL" --secret="$SECRET"
   ```

4. 确认日志出现「aria2b 已启动」，并检查后续是否有 RPC 错误。启动提示表明防火墙初始化已完成。正常情况下，`ipset list bt_blacklist` 能看到集合，`iptables -S INPUT` 中存在引用它的 DROP 规则。启用 IPv6 时再检查 `bt_blacklist6` 和 `ip6tables -S INPUT`。无命中时集合可以为空。

### docker-aria2 集成

试用现有镜像时，先校验二进制，然后把对应平台的文件只读挂载到 `/usr/local/bin/aria2b`。例如，以下片段加入现有 Compose 服务，保留它的其他挂载和环境变量。

```yaml
services:
  aria2:
    cap_add:
      - NET_ADMIN
    volumes:
      - ./dist/aria2b-linux-amd64:/usr/local/bin/aria2b:ro
```

s6 的服务路径和参数可以保持不变。构建自己的多架构镜像时，按 Docker 的 `TARGETARCH` 选包，`arm` 且 `TARGETVARIANT=v7` 选择 `armv7`。其他未列出架构要报错，避免装错文件。确认其他服务不再依赖 Node.js 后，才从镜像的安装列表中移除 nodejs。当前分支没有修改下游仓库或正式发布入口。

### 配置、故障和回滚

- 完整参数见 [README 配置表](../README.md#配置)。默认值、系统 IPv6 探测、aria2.conf、CLI 依次生效。每轮扫描结束后默认等待 5 秒再启动下一轮，不需要额外的数据库。
- HTTPS 默认验证非本地服务端。localhost、合法的 127.0.0.0/8 和 ::1 自签环境默认跳过校验。可设 `ab-rpc-no-verify=false` 强制校验。TLS 材料使用 PEM 文件路径或整份 PEM 的一次 Base64 编码。使用双向 TLS 时同时提供证书和私钥。Rust 版使用 rustls，若旧服务器仅支持过时的 TLS 版本，应先升级并验证连接。
- 时间和计数参数请使用十进制正整数。无进度判定继续按上传速度和配置间隔估算上传量，日志中的分片数量不代表实际传输字节数。
- RPC 故障按指数退避，最长 60 秒。显式配置错误、ipset 不可用或 IPv4 初始化失败会暂停扫描并保持进程存活，避免 s6 重启循环。根据中文提示修复后重启服务。IPv6 单独失败时 IPv4 仍可用。
- 用 SIGTERM、SIGINT 或 SIGHUP 让进程退出。重启会同步已有集合及剩余有效期，并补装缺失规则。未触发封禁的无进度计数只保存在内存。
- `aria2b --flush` 是**清空并重建受管集合和规则**的一次性维护操作，失败返回非零。仅在确实需要清空封禁时使用。升级和回滚无需执行它。
- 回滚时停止 Rust 服务，移除挂载或恢复 v2.2.9 镜像、脚本和 Node.js。用原配置重新启动，核对同步日志、规则和 RPC。回滚会保留尚未过期的封禁。

## 开发与验证

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked --release

# 进程级兼容测试需要 Node.js 22 或 24 和 openssl，使用临时目录中的模拟命令。
ARIA2B_TEST_BIN=target/release/aria2b node --test \
    test/cli.test.js test/startup.test.js test/rust/daemon.test.js

# 运行原版基线
npm ci
npm run check && npm run lint && npm test
```

需要验证内核规则时，可在支持 IPv4、IPv6、ip_set 和 xt_set 的 Linux 主机上运行以下隔离测试。示例使用 amd64 产物，适合相同架构的 Docker 主机。只把测试脚本和构建目录挂载到容器。

```sh
docker build -t aria2b-netfilter-test - <<'DOCKER'
FROM alpine:3.25
RUN apk add --no-cache ipset iptables iptables-legacy
DOCKER

docker run --rm --network none --cap-add NET_ADMIN \
    -v "$PWD/dist:/dist:ro" -v "$PWD/test/rust/netfilter.sh:/verify.sh:ro" \
    aria2b-netfilter-test sh /verify.sh /dist/aria2b-linux-amd64
```

### 真实 BT 下载对照

以下测试使用下游镜像内的两个 aria2c、测试生成的种子和本地 tracker。Node.js 只用于驱动测试。运行约两分钟，期望两个目标 peer 被封禁、正常下载继续且 DROP 计数增长。所有通信均在临时容器内完成。

```sh
docker run --rm --network none --cap-add NET_ADMIN --entrypoint node \
    -v "$PWD/dist/aria2b-linux-amd64:/usr/local/bin/aria2b:ro" \
    -v "$PWD/test/rust/bit-torrent.js:/verify.cjs:ro" \
    superng6/aria2:a2b-latest /verify.cjs
```

### 资源对照

在 Linux 上用同一份模拟数据分别回放空闲和 1000 个活跃 peer。此命令只运行临时的模拟防火墙，普通用户即可执行。最后一个参数为持续秒数。

```sh
ARIA2B_TEST_BIN=dist/aria2b-linux-amd64 node test/rust/bench.js 1800
```

[验收记录](rust-validation.md) 说明覆盖场景、资源测量方法和平台限制。[Rust 工作流](../.github/workflows/rust.yml) 只上传 CI 构建产物，不推送标签或创建 Release。
