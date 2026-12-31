# aria2b 维护约定

## 定位

`rust` 分支以 aria2b v3.0.0 为目标。先看 [PRD](docs/rust-prd.md)、[CHANGELOG](CHANGELOG.md) 和 [验收记录](docs/rust-validation.md)。优先顺序为正确性、长期稳定性、安全性、低资源、简洁、兼容。面向用户的日志和文档用中文，定位代码用函数或常量名。

开发和评审优先考虑 docker-aria2 普通用户的实际操作，例如首次启动、修改端口或密钥、下载中重启 aria2c。判断恢复时看下载进度和后续扫描是否正常，避免只看进程存活或连接条数。

v2.2.9 在 `15b13b4`，可用 `git show 15b13b4:app.js`、`git show 15b13b4:AGENTS.md` 和 `git archive 15b13b4` 查阅。旧版 Node.js 行为只作对照，修复错误时同步写回归用例、文档和版本记录。保留 MIT 与 peerId 识别代码的版权声明。

## 运行路径

- `src/main.rs` 注册退出信号，启动唯一的前台服务任务，串行安排健康检查、扫描、写入与退避。s6-overlay v2/v3、systemd 负责监管，不能添加自我重启或定时看门狗。扫描异常退出必须传递至主进程。v2 曾因空闲定时器失去引用静默退出，也曾在永久暂停中表现为假活。
- `src/config.rs` 处理 CLI、环境密钥和寄生配置。显式配置丢失不得静默回落。只在启动阶段重试配置，未指定时保留原查找顺序。对 `-s`、`--secret` 原样消费下一个参数，即使是 `--flush`。严禁记录 URL、密钥、请求体、私钥、错误链或子命令任意 stderr。配置和 TLS 文件有大小与文件类型限制。
- `src/rpc.rs` 禁止代理和重定向。HTTP 连接、头、体共用绝对期限。响应字节数、任务、单组数量和整轮时间均有上限。HTTP 400 仍需识别 Unauthorized。部分任务异常时保留可用结果，不允许错位配对、扫空所有状态或拖慢健康任务。未确定为回环的 HTTPS 不能自动豁免校验。
- `src/peer_id.rs` 按二进制偏移解码，Az 表外也保留 origin。业务层只接受完整 20 字节 ID，Unknown 仅匹配未知身份。保持默认名单在配置、README 和测试中的定义一致。TT 会误中 HTTP Seed。LT 的某些版本需要地理信息，RN 需要精确版本，均不默认加入。
- `src/policy.rs` 负责地址筛选、会话身份、上传预算、无进度观察与队列去重。以成功的 tellActive 和各任务的有效结果清理消失的会话。部分失败仅为结果不确定的任务保留历史，并受过期和容量限制。跨任务、重连、分片参数改变、累计量回退不得继承不相关证据。状态满时优先保留在监控的活跃会话，逐个 FIFO 淘汰会导致固定顺序的超长列表永远无法累计。
- `src/firewall.rs` 只管理 bt_blacklist、bt_blacklist6 和引用它们的 INPUT DROP 规则。核对类型和地址族，权限错误优先于 nft 诊断。只在确认缺规则时插入。锁冲突不能视作缺失。内核校准应重读剩余时长，不恢复人工删除的历史条目。批量 restore 失败可能部分生效，成功才更新缓存和清理证据。普通启动、健康检查和升级不得 destroy、flush 或改动 Docker 链。`--flush=false` 和 `--` 之后的选项不得触发清空。IPv6 故障隔离且应重探。
- `src/command.rs` 不调用 shell 执行业务命令。只传可信命令和参数，清除继承凭据，限制双向管道和执行时间。超时或中断须终止命令组、回收直接子进程。Linux 的进程组和子收割器代码要保留安全注释与卡死场景测试。
- `src/log.rs` 不因日志管道断开退出。普通日志要克制，频繁错误和大量封禁要限频或汇总。DEV 模式也不能泄漏凭据。

## 容易误判的实际行为

aria2 1.37.0 的 getPeers 在握手完成前可返回 20 个 %00。不能仅凭该值触发 Unknown，也不能对白名单之外的全零身份永久免检。uploadSpeed 取决于入发送队列时刻、约 10 秒窗口和最早时间槽，分母可短到 1 毫秒。uploadLength 是任务级累计量。速度不能直接外推为每个 Peer 的实际传输量。保留相邻采样、实际时间、任务总量和多轮证据约束。choke 轮换不得清空会话或把残余速度当作新上传。下载速度和 bitfield 无效时不能当成零进度。

本地、私网、链路本地、IPv6 ULA 和对应 IPv4 映射地址必须跳过，写入前再次检查。100.64.0.0/10 不在排除范围内。测试使用保留的文档地址或基准地址。真实防火墙、真实 BT、s6 脚本只能运行在一次性 `--network none --cap-add NET_ADMIN` 容器。不要改宿主防火墙、清全局集合或访问公网 tracker。按实际接收字节、RPC 记录、ipset 和 DROP 计数报告结果，区分没有获得上传机会、被 aria2 断开和真正封禁。

## 验证与发布

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --release --locked
ARIA2B_TEST_BIN=target/release/aria2b python3 test/rust/daemon.py
shellcheck docker/*.sh docker/aria2b.run test/rust/*.sh
actionlint
```

完整构建、对照试验及命令见 [运维与验证指南](docs/rust.md)。真实 ARM 和 QEMU 分开说明。连续运行用单个 PID 与启动时钟验证，不能将不同构建和不同进程的时长相加。若改变二进制，重新核对 SHA-256、实测样本和对应报告。缺失的实测要标明。

版本来源为 Cargo.toml 和 Cargo.lock。使用官方最新稳定 Rust 镜像的固定索引摘要，更新时核对三个目标的 musl 静态链接、帮助、版本、测试和许可。CHANGELOG.md 中用 `## vX.Y.Z` 对应标签。CI 普通分支仅上传构建产物。只有推送已有意图的 v3 标签才触发候选草稿流程，绝不自动替代 latest。下游还有按旧单文件名下载的用户，切换前核对迁移状态。提交、推送、合并 master、标签和 Release 均遵循用户明确授权。
