# aria2b v3.0.0

**[下载 v3.0.0](https://github.com/SuperNG6/aria2b/releases/tag/v3.0.0) · Rust 重构版**

aria2b 通过 aria2 的 JSON-RPC 查看 BT Peer，将命中规则的 IP 写入带过期时间的 ipset，由 iptables 在 INPUT 链丢弃流量。适用于 Linux、NAS 和 docker-aria2。

每个架构安装一个静态二进制。程序在前台运行，由 s6 或 systemd 管理。运行、编译和 v3 常规测试不需要 Node.js。v2 用户可查看 [v2.2.9 历史说明](https://github.com/SuperNG6/aria2b/blob/15b13b4/README.md) 和 [升级与回滚](docs/rust.md)。

[变更清单](CHANGELOG.md) · [PRD](docs/rust-prd.md) · [资源与稳定性报告](docs/rust-validation.md) · [真实 BT 报告](docs/bt-validation.md)

## 安装与启动

需要可访问的 aria2c RPC、ipset、iptables，IPv6 还需 ip6tables。内核须支持 ip_set、hash:ip 和 xt_set。Alpine 可安装 `apk add --no-cache ipset iptables iptables-legacy ca-certificates tzdata`。容器只需额外授予 `NET_ADMIN`。使用 host 网络会修改宿主网络命名空间内的受管规则，先在隔离环境验证。

| Docker 平台 | 文件 |
|---|---|
| linux/amd64 | `aria2b-linux-amd64` |
| linux/arm64 | `aria2b-linux-arm64` |
| linux/arm/v7，硬浮点 | `aria2b-linux-armv7` |

用 `uname -m` 确认架构，从 [v3.0.0 发布页](https://github.com/SuperNG6/aria2b/releases/tag/v3.0.0) 下载对应文件和同名 `.sha256`，也可[自行构建](docs/rust.md#构建)。仍使用 Node.js 的用户请从 [v2.2.9 发布页](https://github.com/SuperNG6/aria2b/releases/tag/v2.2.9) 下载 `aria2b`。以下以 amd64 为例，停止旧服务后运行。

```sh
cd dist
sha256sum -c aria2b-linux-amd64.sha256
install -m 755 aria2b-linux-amd64 /usr/local/bin/aria2b
aria2b --version
aria2b -c /config/aria2.conf
```

docker-aria2 初始化时会把端口写入配置文件。下面的入口从同一文件读取端口和 HTTPS 设置，仅在 `SECRET` 非空时覆盖文件密钥。不要开启 shell 的 `set -x`，优先使用权限受控的配置文件。

```sh
if [ -n "${SECRET:-}" ]; then
    export ARIA2B_RPC_SECRET="$SECRET"
fi
unset SECRET
exec aria2b -c /config/aria2.conf
```

日志中「aria2b 已启动」表示已完成防火墙准备。先排查后续 RPC 错误，再确认 `ipset list bt_blacklist` 和 `iptables -S INPUT`。可临时设 `DEV=1` 查看扫描耗时、监控会话数、封禁缓存数和连续 RPC 异常数。正常运行无需打开。设 `HIDE_TIME_PREFIX=1` 隐藏事件时间。

## 配置

优先级从高到低为 CLI、`ARIA2B_RPC_SECRET`（仅密钥）、aria2.conf、内置值。未传 `-c` 时依次查找 `$HOME/.aria2/aria2.conf`、`/tmp/etc/aria2/aria2.conf.main`、`/etc/aria2/aria2.conf`、`./aria2.conf`。显式配置不可读时暂停重试，不会误连默认 RPC。启动成功后修改配置需重启服务。

按首个等号拆分，行首 `#` 表示注释。不要写行尾注释，`#` 可能是密钥的一部分。以下是写入 aria2.conf 的示例。

```ini
rpc-listen-port=6800
ab-bt-ban-client-keywords=XL,SD,XF,QD,BN,DL,TS,DT,HP,XM,FG,NX
ab-bt-noprogress-keywords=XL,SD,XF,QD,BN,DL,TS,DT,HP,XM,FG,NX,Unknown
ab-bt-noprogress-piece=5
ab-bt-noprogress-wait=10
ab-bt-scan-interval=5000
ab-bt-ban-timeout=86400
```

| 选项 | 配置键 | 默认值或用途 |
|---|---|---|
| `-c, --config` | — | 自动查找配置 |
| `-u, --url, --rpc-url` | `rpc-secure`、`rpc-listen-port` | `http://127.0.0.1:6800/jsonrpc` |
| `-s, --secret` | `rpc-secret` | 空。选项后的一个参数原样作为密钥，支持前导零和连字符 |
| `-b, --block-keywords` | `ab-bt-ban-client-keywords` | 直接封禁名单，见示例 |
| `--noprogress-keywords` | `ab-bt-noprogress-keywords` | 监控名单，默认另含 Unknown |
| `--noprogress-piece` | `ab-bt-noprogress-piece` | 5 个分片 |
| `--noprogress-wait` | `ab-bt-noprogress-wait` | 10 次，超过才判定 |
| `--scan-interval` | `ab-bt-scan-interval` | 5000 ms，限制在 1000–60000 |
| `--timeout` | `ab-bt-ban-timeout` | 86400 秒，最大 2147483 秒 |
| `--rpc-no-verify` | `ab-rpc-no-verify` | 跳过证书校验。显式 false 强制校验 |
| `--rpc-ca` | `ab-rpc-ca` | 信任指定 CA |
| `--rpc-cert`、`--rpc-key` | `ab-rpc-cert`、`ab-rpc-key` | 客户端证书和私钥需成对提供 |
| — | `disable-ipv6=true` | 禁用 IPv6 封禁，默认自动探测 |
| `--flush` | — | 清空可用的受管集合，确认 DROP 规则后退出 |
| `-h, --help`、`-v, --version` | — | 查看帮助、版本 |

**关闭某种判定**可传 `--block-keywords=` 关闭直接封禁，或传 `--noprogress-keywords=` 关闭无进度监控。两项独立生效，不清除已有封禁。配置文件中也可将对应键留空。若要沿用默认值或文件设置，请省略该选项。

长选项支持 `--key=value`。单独的 `--` 结束选项解析。只有 `--flush` 或显式肯定值才会清空集合，`--flush=false` 和 `--flush 0` 继续正常启动。密钥参数会消费下一个值，即使是 `--flush`。传空密钥使用 `--secret=`。若必须使用 CLI，注意参数会显示在进程列表。配置和证书只读取普通文件，每份最大 4 MiB，RPC 密钥最多 4096 字节。TLS 材料使用 PEM 路径或内容的一次 Base64 编码。HTTPS 默认校验，未提供自定义 CA 时仅 localhost、127/8 和 ::1 默认兼容自签名。非本机请使用可信 HTTPS。

## 封禁判定

- **直接封禁**按 peerId 解码后的 origin 区分大小写做子串匹配。Unknown 只匹配未知客户端，关键字本身忽略大小写。开启 Unknown 直接封禁可能误伤正常客户端，包括未识别的 aria2 版本。全零 ID 且没有传输或有效进度证据时，暂不判断身份。
- **无进度监控**只对监控名单生效。以相邻有效样本的较低速度、实际时间及任务上传总增量限制估算。单次尖峰不计为持续吸血。choke 轮换保留证据，报告分片或向本机回传数据即撤销怀疑。达到阈值后仍要观察，具体条件见[算法说明](docs/bt-validation.md)。
- **范围**跳过回环、私网、链路本地、IPv6 ULA、映射到受保护 IPv4 的地址、未指定和组播地址等。运营商共享地址 100.64.0.0/10 仍可命中。封禁按 IP 作用于 INPUT，可能影响共享同一出口的其他用户和服务。peerId 可伪造，RPC 无法提供精确的每个 Peer 实传量。

### 默认名单参考

| 代码 | 常见归属 |
|---|---|
| XL、SD、DT、HP | 迅雷及相关内核 |
| XF、QD、BN | 影音先锋、QQ 旋风、疑似百度网盘 |
| DL、TS、XM | DL、TorrentStorm、xm/torrent |
| FG、NX | FlashGet、Net Transport |

名单参考 [qBittorrent Enhanced Edition](https://github.com/c0re100/qBittorrent-Enhanced-Edition/blob/v5_1_x/src/base/bittorrent/peer_blacklist.hpp) 和 [PeerBanHelper](https://github.com/PBH-BTN/PeerBanHelper/blob/dev/src/main/resources/profile.yml)。不默认添加 TT、LT、RN，以免误伤 HTTP Seed、常见 libtorrent 或 Rain 客户端。

## 恢复与维护

- RPC、配置和防火墙故障会自动重试，退避上限 60 秒。持续故障限制重复提醒，恢复后再次失败会立即提示。大约每分钟核对受管集合和规则，独立重试 IPv6。只操作 `bt_blacklist`、`bt_blacklist6` 及对应 INPUT DROP 规则。集合缺失会补建，外部清空后按实际内核内容同步，仍命中的活跃 Peer 会重新封禁。
- 日志「已加入封禁集合」表示 ipset 写入成功。若传输仍在继续，请在 aria2c 所在网络命名空间核对 [INPUT 规则顺序和 DROP 计数](docs/rust.md#封禁排查)。
- 同名集合必须按单个 IP 存储。发现会合并多个地址的 `netmask` 或 `bitmask` 时，程序拒绝接管该集合，`--flush` 也会保留它。
- SIGTERM、SIGINT、SIGHUP 触发退出。进程意外退出由管理器拉起。不要同时运行两个实例管理同一组规则。手动解封可执行 `ipset del bt_blacklist 198.51.100.8`。清空全部受管封禁前先停服务，执行 `aria2b -c /config/aria2.conf --flush`。命令列出已清空的集合，IPv6 单独失败会提示并退出，不会后台重试。升级和回滚不需要清空。
- docker-aria2 试运行设置 `CRA2B=false`。全量取消定时重启的建议和限制见[验收结论](docs/rust-validation.md)。

## 许可

[MIT](LICENSE)。重新分发时请保留项目、peerId 识别代码和构建产物附带的第三方许可。
