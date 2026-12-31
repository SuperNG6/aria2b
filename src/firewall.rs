use crate::command::Runner;
use crate::{
    Failure,
    config::Config,
    log,
    policy::{self, Ban, Blocked, MAX_BLOCKED_IPS},
};
use std::{fmt::Write, io, net::IpAddr, path::Path};
use tokio::sync::watch;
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
    NoSet,
    NoRule,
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
        } else if contains(&["set with the given name does not exist"]) {
            Kind::NoSet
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
        // 绝不把子进程可控的原文带入日志，连 DEV 模式也只输出固定分类。
        let detail = match kind {
            Kind::Permission => "权限不足",
            Kind::SetMatch => "缺少 xt_set 匹配模块",
            Kind::Nft => "nft 后端不可用",
            Kind::NoSet => "找不到指定集合",
            _ if contains(&["set is full", "hash is full"]) => "集合已满，请核查 maxelem",
            _ if contains(&["xtables lock"]) => "防火墙正忙",
            _ => "执行失败",
        };
        let summary = format!("{bin} {detail}");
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

async fn run(runner: &Runner, bin: &str, args: &[&str]) -> Result<String, CommandError> {
    let out = runner
        .execute(bin, args, None)
        .await
        .map_err(|e| CommandError::from_io(bin, e))?;
    if out.status.success() {
        return Ok(out.stdout);
    }
    let mut e = CommandError::from_stderr(bin, &out.stderr);
    // -C 还可能是权限、xtables 锁、参数或内核错误，不能一律当作缺规则。
    if args.first() == Some(&"-C")
        && out.status.code() == Some(1)
        && (out.stderr.trim().is_empty()
            || out.stderr.contains("Bad rule")
            || out.stderr.contains("does a matching rule exist"))
    {
        e.kind = Kind::NoRule;
    }
    Err(e)
}

impl From<CommandError> for Failure {
    fn from(e: CommandError) -> Self {
        let fix = e.fix();
        Self::new(e.summary, fix)
    }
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

    async fn probe(self, runner: &Runner) -> Result<Backend, Failure> {
        let args = ["-L", "INPUT", "-n"];
        let Err(default_error) = run(runner, self.default, &args).await else {
            return Ok(Backend {
                family: self,
                bin: self.default,
            });
        };
        if let Err(e) = run(runner, self.legacy, &args).await {
            return Err(self.failure(default_error, e));
        }
        Ok(Backend {
            family: self,
            bin: self.legacy,
        })
    }
}

impl Backend {
    async fn rule(&self, runner: &Runner, action: &str) -> Result<String, CommandError> {
        run(
            runner,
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

    async fn ensure(
        &self,
        runner: &Runner,
        existing: bool,
        flush: bool,
        seconds: u64,
    ) -> Result<(), CommandError> {
        let Family { set, number, .. } = self.family;
        let bin = self.bin;
        if !existing {
            let timeout = seconds.to_string();
            let limit = MAX_BLOCKED_IPS.to_string();
            let mut args = vec![
                "create", set, "hash:ip", "timeout", &timeout, "maxelem", &limit,
            ];
            if number == 6 {
                args.extend(["family", "inet6"]);
            }
            run(runner, "ipset", &args).await?;
        } else if flush {
            run(runner, "ipset", &["flush", set]).await?;
        }
        if let Err(e) = self.rule(runner, "-C").await {
            if e.kind != Kind::NoRule {
                return Err(e);
            }
            self.rule(runner, "-I").await?;
            if existing {
                log::info(format_args!("已补装 {bin} 规则（{set}）"));
            }
        }
        if !existing {
            log::info(format_args!("已初始化 {set}（IPv{number}，使用 {bin}）"));
        }
        Ok(())
    }
}

impl Family {
    async fn reconcile(
        self,
        runner: &Runner,
        backend: &mut Option<Backend>,
        config: &Config,
        flush: bool,
        cache: &mut Blocked,
    ) -> Result<(), Failure> {
        let snapshot = match run(runner, "ipset", &["save", self.set]).await {
            Ok(raw) => Some(raw),
            Err(e) if e.kind == Kind::NoSet => None,
            Err(e) => {
                return Err(Failure::new(
                    format!("ipset 无法使用：{}", e.summary),
                    e.fix(),
                ));
            }
        };
        if let Some(raw) = &snapshot {
            self.validate(raw)?;
        }
        let probing = backend.is_none();
        let b = match backend.take() {
            Some(b) => b,
            None => self
                .probe(runner)
                .await
                .map_err(|e| e.context(&format!("IPv{} 防火墙不可用", self.number)))?,
        };
        b.ensure(runner, snapshot.is_some(), flush, config.timeout)
            .await
            .map_err(|e| {
                if e.kind == Kind::SetMatch {
                    Failure::new(
                        format!("当前内核不支持 {} 的 ipset 匹配（xt_set）", b.bin),
                        e.fix(),
                    )
                } else {
                    Failure::from(e)
                }
            })?;
        if probing && b.bin == self.legacy {
            log::info(format_args!("已切换到 {}", b.bin));
        }
        *backend = Some(b);
        if !flush && let Some(raw) = snapshot {
            self.restore(&raw, cache);
        }
        Ok(())
    }

    fn validate(self, raw: &str) -> Result<(), Failure> {
        let mut fields = raw
            .lines()
            .next()
            .unwrap_or_default()
            .split_ascii_whitespace();
        let (family, bits, mask) = if self.number == 6 {
            ("inet6", "128", "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff")
        } else {
            ("inet", "32", "255.255.255.255")
        };
        let option = |key| fields.clone().skip_while(|s| *s != key).nth(1);
        if !fields.clone().take(3).eq(["create", self.set, "hash:ip"])
            || option("family").unwrap_or("inet") != family
            || option("timeout").is_none()
        {
            return Err(Failure::new(
                format!("{} 类型、地址族或 timeout 不兼容", self.set),
                "检查同名集合，确认用途后手动迁移，程序不会销毁已有集合",
            ));
        }
        // hash:ip 也可能按网段存储。只接受保持每一位的掩码。
        while let Some(field) = fields.next() {
            let expected = match field {
                "netmask" => bits,
                "bitmask" => mask,
                _ => continue,
            };
            if fields.next() != Some(expected) {
                return Err(Failure::new(
                    format!("{} 的 {field} 不兼容，可能扩大封禁范围", self.set),
                    "请手动迁移到按单个 IP 存储的集合，程序不会清空或销毁已有集合",
                ));
            }
        }
        Ok(())
    }

    fn restore(self, raw: &str, cache: &mut Blocked) {
        for line in raw.lines() {
            if cache.len() >= MAX_BLOCKED_IPS {
                break;
            }
            let mut fields = line.split_ascii_whitespace();
            if fields.next() != Some("add") || fields.next() != Some(self.set) {
                continue;
            }
            let Some(ip) = fields.next().and_then(|s| s.parse::<IpAddr>().ok()) else {
                continue;
            };
            if ip.is_ipv6() != (self.number == 6) {
                continue;
            }
            if let Some(seconds) = fields
                .skip_while(|&s| s != "timeout")
                .nth(1)
                .and_then(|s| s.parse::<u64>().ok())
            {
                // 0 是永久条目，只在下一轮校准前缓存。
                cache.remember(ip, if seconds == 0 { 120 } else { seconds });
            }
        }
    }
}

pub struct Firewall {
    runner: Runner,
    pub blocked: Blocked,
    v4: Option<Backend>,
    v6: Option<Backend>,
    degraded: bool,
}

impl Firewall {
    pub fn new(stop: watch::Receiver<bool>) -> Self {
        Self {
            runner: Runner(stop),
            blocked: Blocked::default(),
            v4: None,
            v6: None,
            degraded: false,
        }
    }

    pub fn ipv6(&self) -> bool {
        self.v6.is_some()
    }

    pub async fn reconcile(&mut self, config: &Config, flush: bool) -> Result<(), Failure> {
        let mut cache = Blocked::default();
        V4.reconcile(&self.runner, &mut self.v4, config, flush, &mut cache)
            .await?;
        if config.ipv6 && Path::new("/proc/net/if_inet6").exists() {
            match V6
                .reconcile(&self.runner, &mut self.v6, config, flush, &mut cache)
                .await
            {
                Ok(()) => {
                    if self.degraded {
                        log::info("IPv6 封禁已恢复");
                    }
                    self.degraded = false;
                }
                Err(e) if flush => log::warn(format_args!(
                    "bt_blacklist6 维护未完成：{}。处理：{}",
                    e.reason, e.fix
                )),
                Err(e) => self.degrade(e),
            }
        } else {
            self.v6 = None;
        }
        self.blocked = cache;
        Ok(())
    }

    fn degrade(&mut self, e: Failure) {
        self.v6 = None;
        if !self.degraded && !self.runner.stopping() {
            log::info(format_args!(
                "IPv6 封禁未启用：{}，仅启用 IPv4，稍后自动重试。{}",
                e.reason, e.fix
            ));
        }
        self.degraded = true;
    }

    pub async fn block(&mut self, config: &Config, bans: &[Ban]) -> Result<(), Failure> {
        if bans.is_empty() {
            return Ok(());
        }
        let v4 = self.write_family(config, bans, V4).await;
        if self.ipv6()
            && let Err(e) = self.write_family(config, bans, V6).await
        {
            // IPv6 集合可能在两次健康检查之间被删除。继续 IPv4，重探时再同步。
            self.degrade(e);
        }
        v4
    }

    async fn write_family(
        &mut self,
        config: &Config,
        bans: &[Ban],
        family: Family,
    ) -> Result<(), Failure> {
        let mut count = 0;
        for chunk in bans.chunks(1024) {
            if self.runner.stopping() {
                break;
            }
            let mut input = String::new();
            let mut accepted = Vec::new();
            for ban in chunk {
                let ip = ban.ip;
                if ip.is_ipv6() != (family.number == 6)
                    || !policy::eligible(ip, self.ipv6())
                    || self.blocked.contains(ip)
                {
                    continue;
                }
                let set = family.set;
                let _ = writeln!(&mut input, "add {set} {ip} timeout {}", config.timeout);
                accepted.push(ban);
            }
            if accepted.is_empty() {
                continue;
            }
            let out = self
                .runner
                .execute("ipset", &["restore", "-exist"], Some(input.as_bytes()))
                .await
                .map_err(|e| CommandError::from_io("ipset", e))?;
            if !out.status.success() {
                return Err(CommandError::from_stderr("ipset", &out.stderr).into());
            }
            for ban in accepted {
                self.blocked.remember(ban.ip, config.timeout);
                count += 1;
                if bans.len() <= 8 {
                    log::event(format_args!(
                        "已加入封禁集合：{}（客户端：{}，时长：{}s）",
                        ban.ip,
                        ban.label(),
                        config.timeout
                    ));
                }
            }
        }
        if bans.len() > 8 && count > 0 {
            log::event(format_args!(
                "批量加入封禁集合 {count} 个 IPv{} 地址，时长 {}s",
                family.number, config.timeout
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_restore_the_right_family_and_reject_incompatible_headers() {
        let mut cache = Blocked::default();
        let snapshot = "create bt_blacklist hash:ip family inet timeout 60
add unrelated 198.51.100.1 timeout 60
add bt_blacklist6 2001:db8::1 timeout 600
add bt_blacklist 198.51.100.2 timeout 0
add bt_blacklist invalid timeout 20
add bt_blacklist 198.51.100.3 timeout 12
add bt_blacklist 2001:db8::2 timeout 12
add bt_blacklist_suffix 198.51.100.4 timeout 5";
        V4.validate(snapshot).unwrap();
        assert!(V6.validate(snapshot).is_err());
        assert!(
            V4.validate("create bt_blacklist hash:net timeout 60")
                .is_err()
        );
        assert!(
            V4.validate("create bt_blacklist hash:ip family inet6 timeout 60")
                .is_err()
        );
        assert!(V4.validate("create bt_blacklist hash:ip").is_err());
        V4.restore(snapshot, &mut cache);
        assert_eq!(cache.len(), 2);
        assert!(cache.contains("198.51.100.2".parse().unwrap()));
        assert!(cache.contains("198.51.100.3".parse().unwrap()));
    }

    #[test]
    fn reject_masks_that_merge_distinct_addresses() {
        for (family, header, full, subnet) in [
            (
                V4,
                "create bt_blacklist hash:ip",
                "netmask 32",
                "netmask 24",
            ),
            (
                V4,
                "create bt_blacklist hash:ip",
                "bitmask 255.255.255.255",
                "bitmask 255.255.255.0",
            ),
            (
                V6,
                "create bt_blacklist6 hash:ip family inet6",
                "netmask 128",
                "netmask 64",
            ),
            (
                V6,
                "create bt_blacklist6 hash:ip family inet6",
                "bitmask ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
                "bitmask ffff:ffff:ffff:ffff::",
            ),
        ] {
            family
                .validate(&format!("{header} {full} timeout 60"))
                .unwrap();
            assert!(
                family
                    .validate(&format!("{header} timeout 60 {subnet}"))
                    .is_err()
            );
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
        assert_eq!(nft().summary, "iptables nft 后端不可用");
        assert!(!err("token:must-not-leak").summary.contains("must-not-leak"));
        assert_eq!(V4.failure(nft(), missing()).fix, INSTALL);
        assert_eq!(V4.failure(denied(), missing()).fix, PERMISSION);
        assert_eq!(V4.failure(nft(), denied()).fix, PERMISSION);
        assert_ne!(V6.failure(nft(), err("unknown")).fix, INSTALL);
        assert!(err("Couldn't load match `set'").fix().contains("xt_set"));
        assert_eq!(err("Operation not permitted").kind, Kind::Permission);
    }
}
