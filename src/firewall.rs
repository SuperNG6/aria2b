use crate::{
    Failure,
    config::Config,
    log,
    policy::{self, Ban, Blocked, MAX_BLOCKED_IPS},
};
use std::{io, net::IpAddr, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    time::timeout,
};

const MAX_SAVE: usize = 32 * 1024 * 1024;
const INSTALL: &str =
    "在 Dockerfile 增加 `apk add --no-cache iptables iptables-legacy ipset` 后重启容器";
const PERMISSION: &str = "给容器加上 NET_ADMIN 能力（docker run --cap-add=NET_ADMIN，compose 中 cap_add: [NET_ADMIN]）后重启容器";
const MODULES: &str =
    "确认容器具备 NET_ADMIN 能力、宿主机内核已加载 ip_set / xt_set 模块后重启容器";

#[derive(Debug, PartialEq)]
enum Kind {
    Missing,
    Permission,
    Nft,
    SetMatch,
    Other,
}

#[derive(Debug)]
struct CommandError {
    kind: Kind,
    summary: String,
}

impl CommandError {
    fn from_io(bin: &str, err: io::Error) -> Self {
        match err.kind() {
            io::ErrorKind::NotFound => Self {
                kind: Kind::Missing,
                summary: format!("找不到命令 {bin}"),
            },
            io::ErrorKind::PermissionDenied => Self {
                kind: Kind::Permission,
                summary: format!("没有执行 {bin} 的权限"),
            },
            _ => Self {
                kind: Kind::Other,
                summary: format!("{bin} 执行失败：{err}"),
            },
        }
    }

    fn from_stderr(bin: &str, stderr: &str) -> Self {
        let text = stderr.to_ascii_lowercase();
        let contains = |words: &[&str]| words.iter().any(|w| text.contains(w));
        // 缺 NET_ADMIN 的 nft 同样会报 generation id，优先提示权限。
        let kind = if contains(&[
            "permission denied",
            "operation not permitted",
            "must be root",
        ]) {
            Kind::Permission
        } else if contains(&["nf_tables", "generation id"]) {
            Kind::Nft
        } else if contains(&[
            "extension set",
            "couldn't load match",
            "missing kernel module",
        ]) {
            Kind::SetMatch
        } else {
            Kind::Other
        };
        let mut lines = stderr.lines().map(str::trim).filter(|s| !s.is_empty());
        let line = lines
            .clone()
            .find(|s| {
                !s.starts_with("Warning:") && !s.starts_with("Perhaps ") && !s.starts_with("Try `")
            })
            .or_else(|| lines.next());
        let summary = line.map_or_else(
            || format!("{bin} 执行失败"),
            |s| s.chars().take(512).collect(),
        );
        Self { kind, summary }
    }

    fn fix(&self) -> &'static str {
        match self.kind {
            Kind::Missing => INSTALL,
            Kind::Permission => PERMISSION,
            Kind::SetMatch => "需要宿主机内核提供 xt_set 模块，容器内无法修复",
            _ => MODULES,
        }
    }
}

async fn read_limited(stream: impl AsyncRead + Unpin, limit: usize) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    stream.take(limit as u64 + 1).read_to_end(&mut data).await?;
    if data.len() > limit {
        return Err(io::Error::other("命令输出超出上限"));
    }
    Ok(data)
}

async fn run(bin: &str, args: &[&str]) -> Result<String, CommandError> {
    let save = bin == "ipset" && args == ["save"];
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .stdout(if save { Stdio::piped() } else { Stdio::null() });
    let operation = async {
        let mut child = cmd.spawn()?;
        let output = child.stdout.take();
        let errors = child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("无法读取命令错误输出"))?;
        tokio::try_join!(
            child.wait(),
            async {
                match output {
                    Some(out) => read_limited(out, MAX_SAVE).await,
                    None => Ok(Vec::new()),
                }
            },
            read_limited(errors, 64 * 1024)
        )
    };
    let (status, stdout, stderr) = timeout(Duration::from_secs(30), operation)
        .await
        .map_err(|_| {
            CommandError::from_io(bin, io::Error::new(io::ErrorKind::TimedOut, "命令超时"))
        })?
        .map_err(|e| CommandError::from_io(bin, e))?;
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr);
        log::debug(format_args!("{bin} {args:?}：{stderr}"));
        return Err(CommandError::from_stderr(bin, &stderr));
    }
    Ok(String::from_utf8(stdout)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
}

#[derive(Clone, Copy)]
struct Family {
    set: &'static str,
    default: &'static str,
    legacy: &'static str,
    number: u8,
}
const V4: Family = Family {
    set: "bt_blacklist",
    default: "iptables",
    legacy: "iptables-legacy",
    number: 4,
};
const V6: Family = Family {
    set: "bt_blacklist6",
    default: "ip6tables",
    legacy: "ip6tables-legacy",
    number: 6,
};

struct Backend {
    family: Family,
    bin: &'static str,
    nft_fallback: bool,
}

impl Family {
    fn failure(self, d: CommandError, l: CommandError) -> Failure {
        let Self {
            default, legacy, ..
        } = self;
        if let Some(e) = [&d, &l].into_iter().find(|e| e.kind == Kind::Permission) {
            return Failure::new(format!("没有操作防火墙的权限（{}）", e.summary), PERMISSION);
        }
        if l.kind == Kind::Missing {
            if d.kind == Kind::Missing {
                return Failure::new(format!("找不到 {default} 命令"), INSTALL);
            }
            if d.kind == Kind::Nft {
                return Failure::new(
                    format!("当前内核不支持默认 {default} 使用的 nft 后端，镜像里也没有 {legacy}"),
                    INSTALL,
                );
            }
        }
        Failure::new(
            format!(
                "{default} 和 {legacy} 都无法使用（{default}：{}；{legacy}：{}）",
                d.summary, l.summary
            ),
            MODULES,
        )
    }

    async fn probe(self) -> Result<Backend, Failure> {
        let args = ["-L", "INPUT", "-n"];
        let Err(default_error) = run(self.default, &args).await else {
            return Ok(Backend {
                family: self,
                bin: self.default,
                nft_fallback: false,
            });
        };
        if let Err(e) = run(self.legacy, &args).await {
            return Err(self.failure(default_error, e));
        }
        let nft_fallback = default_error.kind == Kind::Nft;
        if !nft_fallback {
            log::info(format_args!(
                "默认的 {} 无法使用（{}），已切换到 {}",
                self.default, default_error.summary, self.legacy
            ));
        }
        Ok(Backend {
            family: self,
            bin: self.legacy,
            nft_fallback,
        })
    }
}

impl Backend {
    async fn rule(&self, action: &str) -> Result<String, CommandError> {
        run(
            self.bin,
            &[
                action,
                "INPUT",
                "-m",
                "set",
                "--match-set",
                self.family.set,
                "src",
                "-j",
                "DROP",
            ],
        )
        .await
    }

    async fn setup(&self, existing: bool, seconds: u64) -> Result<(), CommandError> {
        let Family { set, number, .. } = self.family;
        let bin = self.bin;
        if existing {
            // 上次在 create 和 -I 之间退出时，只补规则，不动集合。
            if self.rule("-C").await.is_err() {
                self.rule("-I").await?;
                log::info(format_args!(
                    "已补装 {bin} 规则（{set} 引用，前次启动可能被中断）"
                ));
            }
        } else {
            let _ = self.rule("-D").await;
            let _ = run("ipset", &["destroy", set]).await;
            let timeout = seconds.to_string();
            let limit = MAX_BLOCKED_IPS.to_string();
            let mut args = vec![
                "create", set, "hash:ip", "timeout", &timeout, "maxelem", &limit,
            ];
            if number == 6 {
                args.extend(["family", "inet6"]);
            }
            run("ipset", &args).await?;
            self.rule("-I").await?;
            log::info(format_args!("已初始化 {set}（IPv{number}，使用 {bin}）"));
        }
        Ok(())
    }

    async fn initialize(
        &self,
        config: &Config,
        flush: bool,
        snapshot: &str,
    ) -> Result<bool, Failure> {
        let existing = !flush
            && snapshot.lines().any(|line| {
                let mut fields = line.split_ascii_whitespace();
                fields.next() == Some("create") && fields.next() == Some(self.family.set)
            });
        self.setup(existing, config.timeout).await.map_err(|e| {
            let fix = e.fix();
            let reason = match e.kind {
                Kind::Permission => format!("没有操作防火墙的权限（{}）", e.summary),
                Kind::SetMatch => format!("当前内核不支持 {} 的 ipset 匹配（xt_set）", self.bin),
                _ => e.summary,
            };
            Failure::new(reason, fix)
        })?;
        Ok(existing)
    }
}

fn disable_ipv6(config: &mut Config, failure: Failure) {
    config.ipv6 = false;
    if failure.fix == INSTALL {
        log::warn(format_args!(
            "IPv6 封禁未启用（IPv4 不受影响）：{}。如需 IPv6 封禁，{}。",
            failure.reason, failure.fix
        ));
    } else {
        log::info(format_args!(
            "IPv6 封禁未启用：{}，仅启用 IPv4 封禁",
            failure.reason
        ));
    }
}

fn restore(snapshot: &str, v4: bool, v6: bool, seconds: u64) -> Blocked {
    let mut blocked = Blocked::default();
    for line in snapshot.lines() {
        if blocked.len() >= MAX_BLOCKED_IPS {
            break;
        }
        let mut fields = line.split_ascii_whitespace();
        if fields.next() != Some("add") {
            continue;
        }
        let set = fields.next();
        if !(v4 && set == Some(V4.set) || v6 && set == Some(V6.set)) {
            continue;
        }
        let Some(ip) = fields.next().and_then(|s| s.parse::<IpAddr>().ok()) else {
            continue;
        };
        let remain = fields
            .skip_while(|&s| s != "timeout")
            .nth(1)
            .and_then(|s| s.parse().ok())
            .filter(|&n| n > 0)
            .unwrap_or(seconds);
        blocked.remember(ip, remain);
    }
    blocked
}

pub async fn initialize(config: &mut Config, flush: bool) -> Result<Blocked, Failure> {
    let snapshot = run("ipset", &["save"])
        .await
        .map_err(|e| Failure::new(format!("ipset 无法使用：{}", e.summary), e.fix()))?;
    let v4 = V4
        .probe()
        .await
        .map_err(|e| e.context("IPv4 防火墙不可用"))?;
    let v6 = if config.ipv6 {
        match V6.probe().await {
            Ok(b) => Some(b),
            Err(e) => {
                disable_ipv6(config, e);
                None
            }
        }
    } else {
        None
    };
    let switched = std::iter::once(&v4)
        .chain(&v6)
        .filter(|b| b.nft_fallback)
        .map(|b| b.bin)
        .collect::<Vec<_>>();
    if !switched.is_empty() {
        log::info(format_args!(
            "检测到当前内核不支持 nft 防火墙后端，已切换到 {}",
            switched.join(" / ")
        ));
    }

    let keep4 = v4
        .initialize(config, flush, &snapshot)
        .await
        .map_err(|e| e.context("IPv4 防火墙初始化失败"))?;
    let keep6 = if let Some(b) = v6 {
        match b.initialize(config, flush, &snapshot).await {
            Ok(keep) => keep,
            Err(e) => {
                disable_ipv6(config, e);
                false
            }
        }
    } else {
        false
    };
    let blocked = restore(&snapshot, keep4, keep6, config.timeout);
    if blocked.len() > 0 {
        log::info(format_args!(
            "已从 ipset 同步 {} 个已封禁 IP 到本地缓存",
            blocked.len()
        ));
    }
    Ok(blocked)
}

pub async fn block(config: &Config, blocked: &mut Blocked, ban: Ban) {
    let ip = ban.ip;
    if !policy::eligible(ip, config.ipv6) || blocked.contains(ip) {
        return;
    }
    let set = if ip.is_ipv6() { V6.set } else { V4.set };
    let seconds = config.timeout;
    match run(
        "ipset",
        &[
            "add",
            "-exist",
            set,
            &ip.to_string(),
            "timeout",
            &seconds.to_string(),
        ],
    )
    .await
    {
        Ok(_) => {
            blocked.remember(ip, seconds);
            log::event(format_args!(
                "已封禁 IP：{ip}（客户端：{}，时长：{seconds}s）",
                ban.label
            ));
        }
        Err(e) => log::warn(format_args!("封禁失败：{ip} {}", e.summary)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_only_kept_sets_and_valid_ips() {
        let snapshot = "create bt_blacklist hash:ip
            add unrelated 198.51.100.1 timeout 60
            add bt_blacklist6 2001:db8::1 timeout 600
            add bt_blacklist 198.51.100.2 timeout 0
            add bt_blacklist invalid timeout 20
            add bt_blacklist 198.51.100.3 timeout 12
            add bt_blacklist_suffix 198.51.100.4 timeout 5";
        for (v4, v6, n) in [
            (false, false, 0),
            (true, false, 2),
            (false, true, 1),
            (true, true, 3),
        ] {
            let b = restore(snapshot, v4, v6, 7200);
            assert_eq!(b.len(), n);
            assert_eq!(b.contains("2001:db8::1".parse().unwrap()), v6);
            assert_eq!(b.contains("198.51.100.2".parse().unwrap()), v4);
            assert_eq!(b.contains("198.51.100.3".parse().unwrap()), v4);
        }
    }

    #[test]
    fn permission_precedes_nft_and_installation_advice() {
        let err = |text| CommandError::from_stderr("iptables", text);
        let missing = || CommandError::from_io("iptables-legacy", io::ErrorKind::NotFound.into());
        let nft = || {
            err(
                "Warning: missing kernel module?\n(nf_tables): Could not fetch rule set generation id\nTry `iptables -h'",
            )
        };
        let denied =
            || err("(nf_tables): Could not fetch rule set generation id: Permission denied");
        assert_eq!(
            nft().summary,
            "(nf_tables): Could not fetch rule set generation id"
        );
        assert_eq!(V4.failure(nft(), missing()).fix, INSTALL);
        assert_eq!(V4.failure(denied(), missing()).fix, PERMISSION);
        assert_eq!(V4.failure(nft(), denied()).fix, PERMISSION);
        assert_ne!(V6.failure(nft(), err("unknown")).fix, INSTALL);
        assert!(err("Couldn't load match `set'").fix().contains("xt_set"));
        assert_eq!(err("Operation not permitted").kind, Kind::Permission);
    }

    #[tokio::test]
    async fn snapshot_limit_is_inclusive() {
        assert_eq!(MAX_SAVE, 32 * 1024 * 1024);
        let input = vec![b'x'; 2 * 1024 * 1024];
        assert_eq!(
            read_limited(input.as_slice(), input.len())
                .await
                .unwrap()
                .len(),
            input.len()
        );
        assert!(
            read_limited(input.as_slice(), input.len() - 1)
                .await
                .is_err()
        );
    }
}
