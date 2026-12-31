use crate::{Failure, log};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{
    collections::HashMap,
    env, fs,
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::Duration,
};

pub const MAX_TIMEOUT: u64 = 2_147_483;
const DEFAULT_BLOCK: &str = "XL,SD,XF,QD,BN,DL,TS,DT,HP,XM,FG,NX";

pub const HELP: &str = "\
用法：aria2b [选项]
  -c, --config <路径>          读取 aria2.conf
  -u, --url <RPC URL>          默认 http://127.0.0.1:6800/jsonrpc，别名 --rpc-url
  -s, --secret <密钥>          RPC 密钥（优先使用 ARIA2B_RPC_SECRET）
  -b, --block-keywords <列表>  直接封禁的客户端代码，逗号分隔，传空关闭
      --noprogress-keywords <列表>  监控无进度上传的客户端代码，传空关闭
      --noprogress-piece <个数>     保守估算的上传分片阈值，默认 5
      --noprogress-wait <次数>      越过阈值后的观察次数，默认 10
      --scan-interval <毫秒>   默认 5000，范围 1000–60000
      --timeout <秒>           默认 86400，最大 2147483
      --flush                  清空受管 ipset 并确保 DROP 规则存在后退出
      --rpc-no-verify [true|false]  跳过 TLS 校验，本地 HTTPS 默认跳过
      --rpc-ca <路径或 Base64>      自定义 CA
      --rpc-cert <路径或 Base64>    客户端证书
      --rpc-key <路径或 Base64>     客户端私钥
  -h, --help                   显示帮助
  -v, --version                显示版本

DEV=1 输出调试日志，HIDE_TIME_PREFIX=1 隐藏时间前缀
https://github.com/SuperNG6/aria2b";

// None 表示选项出现但缺值，Some("") 表示显式传空字符串。
#[derive(Default)]
pub struct Args(HashMap<String, Option<String>>);

impl Args {
    pub fn parse(args: impl IntoIterator<Item = String>) -> Self {
        let mut options = Self::default();
        let mut args = args.into_iter().peekable();
        while let Some(arg) = args.next() {
            let name = match arg.as_str() {
                "-" => continue,
                "--" => break,
                "-h" => "help",
                "-v" => "version",
                "-c" => "config",
                "-s" => "secret",
                "-u" => "url",
                "-b" => "block-keywords",
                _ if arg.starts_with("--") => {
                    let key = &arg[2..];
                    if let Some((k, v)) = key.split_once('=') {
                        options.0.insert(k.into(), Some(v.into()));
                        continue;
                    }
                    key
                }
                _ if arg.starts_with('-') && &arg[1..] != "flush" => &arg[1..],
                _ => continue,
            };
            // s6 使用 -s "$SECRET"。值可能恰好是 --flush，绝不能将其作为命令执行。
            let value = if name == "secret" {
                args.next()
            } else {
                args.next_if(|s| !s.starts_with('-'))
            };
            options.0.insert(name.into(), value);
        }
        options
    }

    pub fn flag(&self, key: &str) -> bool {
        self.0
            .get(key)
            .is_some_and(|v| v.as_deref().is_none_or(|s| boolean(s, false)))
    }

    fn value(&self, key: &str) -> Option<&str> {
        match self.0.get(key)? {
            Some(v) => Some(v),
            None => {
                log::warn(format_args!("--{key} 缺少参数值，已忽略"));
                None
            }
        }
    }
}

pub struct Config {
    pub url: String,
    pub secret: String,
    pub no_verify: Option<bool>,
    pub ca: String,
    pub cert: String,
    pub key: String,
    pub ipv6: bool,
    pub timeout: u64,
    pub interval: Duration,
    pub block: Vec<String>,
    pub monitor: Vec<String>,
    pub pieces: u64,
    pub wait: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            url: "http://127.0.0.1:6800/jsonrpc".into(),
            secret: String::new(),
            no_verify: None,
            ca: String::new(),
            cert: String::new(),
            key: String::new(),
            ipv6: true, // 是否允许；系统是否支持由防火墙每轮健康检查重新判断。
            timeout: 86_400,
            interval: Duration::from_secs(5),
            block: list(DEFAULT_BLOCK),
            monitor: list(&format!("{DEFAULT_BLOCK},Unknown")),
            pieces: 5,
            wait: 10,
        }
    }
}

fn list(s: &str) -> Vec<String> {
    s.split(',')
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(str::to_owned)
        .collect()
}

fn boolean(s: &str, fallback: bool) -> bool {
    match s.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => true,
        "0" | "false" | "no" | "off" => false,
        _ => fallback,
    }
}

fn find_config() -> Option<PathBuf> {
    let home = env::home_dir().map(|h| h.join(".aria2/aria2.conf"));
    home.into_iter()
        .chain([
            PathBuf::from("/tmp/etc/aria2/aria2.conf.main"),
            PathBuf::from("/etc/aria2/aria2.conf"),
            PathBuf::from("aria2.conf"),
        ])
        .find(|path| path.exists())
}

// 避免 FIFO 在单线程运行时中永久阻塞，限制配置与 TLS 文件的读取量。
fn read_regular(path: &Path) -> io::Result<Vec<u8>> {
    const LIMIT: u64 = 4 * 1024 * 1024;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("需要普通文件"));
    }
    let mut data = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut data)?;
    if data.len() as u64 > LIMIT {
        return Err(io::Error::other("文件超过 4 MiB"));
    }
    Ok(data)
}

impl Config {
    pub fn load(args: &Args) -> Result<Self, Failure> {
        const FIX: &str = "检查 -c 参数指定的 aria2 配置文件";
        let mut config = Self::default();
        let path = match args.0.get("config") {
            Some(Some(s)) if !s.is_empty() => Some(PathBuf::from(s)),
            Some(_) => return Err(Failure::new("显式指定的配置文件路径为空", FIX)),
            None => find_config(),
        };
        if let Some(path) = path {
            let data = read_regular(&path).map_err(|_| {
                let reason = if args.0.contains_key("config") {
                    "显式指定的配置文件不可用"
                } else {
                    "配置文件不可用"
                };
                Failure::new(reason, FIX)
            })?;
            let contents = std::str::from_utf8(&data)
                .map_err(|_| Failure::new("配置文件需要 UTF-8 编码", FIX))?;
            config.read_conf(contents);
        }
        if let Ok(secret) = env::var("ARIA2B_RPC_SECRET") {
            config.secret = secret;
        }
        config.apply_cli(args);
        Ok(config)
    }

    fn read_conf(&mut self, contents: &str) {
        let mut port = 6800;
        let mut secure = false;
        for line in contents
            .lines()
            .map(str::trim)
            .filter(|s| !s.starts_with('#'))
        {
            let Some((name, raw)) = line.split_once('=') else {
                continue;
            };
            let value = raw.trim();
            match name.trim() {
                "rpc-secret" => self.secret = value.into(),
                "rpc-secure" => secure = boolean(value, false),
                "rpc-listen-port" => {
                    if let Ok(n @ 1..) = value.parse::<u64>() {
                        port = n;
                    }
                }
                "disable-ipv6" if boolean(value, false) => self.ipv6 = false,
                "ab-bt-ban-client-keywords" => self.block = list(value),
                "ab-bt-ban-timeout" => self.apply("timeout", value),
                key @ ("ab-rpc-ca" | "ab-rpc-key" | "ab-rpc-cert" | "ab-rpc-no-verify") => {
                    self.apply(&key[3..], value)
                }
                key @ ("ab-bt-noprogress-keywords"
                | "ab-bt-noprogress-piece"
                | "ab-bt-noprogress-wait"
                | "ab-bt-scan-interval") => self.apply(&key[6..], value),
                _ => {}
            }
        }
        self.url = format!(
            "http{}://127.0.0.1:{port}/jsonrpc",
            if secure { "s" } else { "" }
        );
    }

    fn apply(&mut self, key: &str, value: &str) {
        match key {
            "block-keywords" => self.block = list(value),
            "noprogress-keywords" => self.monitor = list(value),
            "rpc-no-verify" => self.no_verify = Some(boolean(value, false)),
            "rpc-ca" => self.ca = value.into(),
            "rpc-cert" => self.cert = value.into(),
            "rpc-key" => self.key = value.into(),
            "noprogress-piece" | "noprogress-wait" | "scan-interval" | "timeout" => {
                let Ok(n @ 1..) = value.trim().parse::<u64>() else {
                    log::warn(format_args!("{key} 不是有效正整数，已忽略"));
                    return;
                };
                match key {
                    "noprogress-piece" => self.pieces = n,
                    "noprogress-wait" => self.wait = n,
                    "scan-interval" => self.interval = Duration::from_millis(n.clamp(1000, 60000)),
                    _ => self.timeout = n,
                }
            }
            _ => {}
        }
    }

    fn apply_cli(&mut self, args: &Args) {
        if let Some(url) = args
            .value("url")
            .filter(|s| !s.is_empty())
            .or_else(|| args.value("rpc-url").filter(|s| !s.is_empty()))
        {
            self.url = url.into();
        }
        if let Some(secret) = args.value("secret") {
            self.secret = secret.into();
        }
        // 空名单是显式关闭，缺少参数值则继续沿用原配置。
        for key in ["block-keywords", "noprogress-keywords"] {
            if let Some(value) = args.value(key) {
                self.apply(key, value);
            }
        }
        for key in [
            "noprogress-piece",
            "noprogress-wait",
            "scan-interval",
            "timeout",
            "rpc-ca",
            "rpc-cert",
            "rpc-key",
        ] {
            if let Some(value) = args.value(key).filter(|s| !s.is_empty()) {
                self.apply(key, value);
            }
        }
        if let Some(value) = args.0.get("rpc-no-verify") {
            self.apply("rpc-no-verify", value.as_deref().unwrap_or("true"));
        }
        if self.timeout > MAX_TIMEOUT {
            log::warn(format_args!(
                "封禁时长 {}s 超过 ipset 上限，已调整为 {MAX_TIMEOUT}s",
                self.timeout
            ));
            self.timeout = MAX_TIMEOUT;
        }
    }

    pub fn ca(&self) -> Result<Option<Vec<u8>>, Failure> {
        tls_material(&self.ca, "rpc-ca")
    }

    pub fn identity(&self) -> Result<Option<Vec<u8>>, Failure> {
        match (
            tls_material(&self.cert, "rpc-cert")?,
            tls_material(&self.key, "rpc-key")?,
        ) {
            (None, None) => Ok(None),
            (Some(mut cert), Some(key)) => {
                cert.push(b'\n');
                cert.extend(key);
                Ok(Some(cert))
            }
            _ => Err(Failure::new(
                "客户端证书或私钥缺失",
                "同时配置 rpc-cert 和 rpc-key ",
            )),
        }
    }
}

fn tls_material(value: &str, name: &str) -> Result<Option<Vec<u8>>, Failure> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    if let Ok(data) = read_regular(Path::new(value)) {
        return Ok(Some(data));
    }
    if value.len() > 100
        && let Ok(data) = STANDARD.decode(value.replace(['\r', '\n'], ""))
    {
        return Ok(Some(data));
    }
    Err(Failure::new(
        format!("无法读取 {name}"),
        "检查 TLS 文件路径和权限或 Base64 内容",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &[&str]) -> Args {
        Args::parse(s.iter().map(|s| s.to_string()))
    }

    #[test]
    fn aliases_repeat_and_preserve_strings() {
        let opts = args(&[
            "-c",
            "00123",
            "-s",
            "0.12",
            "--secret=001234",
            "-u",
            "https://localhost",
            "-b",
            "Q,XL",
            "--scan-interval",
            "--timeout=2",
            "-v",
            "-h",
            "--",
        ]);
        assert!(opts.flag("help") && opts.flag("version"));
        assert_eq!(opts.value("config"), Some("00123"));
        assert_eq!(opts.value("secret"), Some("001234"));
        assert_eq!(opts.value("block-keywords"), Some("Q,XL"));
        assert_eq!(opts.value("url"), Some("https://localhost"));
        assert_eq!(opts.value("timeout"), Some("2"));
        assert_eq!(opts.0["scan-interval"], None);
    }

    #[test]
    fn flush_requires_a_deliberate_request() {
        for raw in ["false", "off", "0", "no", "typo", ""] {
            assert!(!args(&[&format!("--flush={raw}")]).flag("flush"));
            assert!(!args(&["--flush", raw]).flag("flush"));
        }
        assert!(!args(&["--", "--flush"]).flag("flush"));
        assert!(!args(&["-flush"]).flag("flush"));
        assert!(args(&["--flush", "-c", "path"]).flag("flush"));
        assert!(args(&["--flush=yes"]).flag("flush"));
    }

    #[test]
    fn missing_is_not_true_or_one() {
        let mut c = Config::default();
        c.read_conf("rpc-secret=stored\nab-bt-ban-timeout=7000");
        c.apply_cli(&args(&[
            "--url",
            "-b",
            "--noprogress-piece",
            "--timeout",
            "-1",
            "--secret",
        ]));
        assert_eq!(c.secret, "stored");
        assert_eq!(c.timeout, 7000);
        assert_eq!(c.pieces, 5);
        assert_eq!(c.block, list(DEFAULT_BLOCK));
        c.apply_cli(&args(&["--secret="]));
        assert!(c.secret.is_empty());
        c.apply_cli(&args(&["--secret=-00123"]));
        assert_eq!(c.secret, "-00123");
        assert!(Config::load(&args(&["-c"])).is_err());
    }

    #[test]
    fn empty_lists_disable_only_the_requested_rule() {
        let mut c = Config::default();
        c.read_conf("ab-bt-ban-client-keywords=XL\nab-bt-noprogress-keywords=Unknown");
        c.apply_cli(&args(&["--block-keywords=", "--noprogress-keywords"]));
        assert!(c.block.is_empty());
        assert_eq!(c.monitor, ["Unknown"]);
        c.apply_cli(&args(&["-b", "SD", "--noprogress-keywords="]));
        assert_eq!(c.block, ["SD"]);
        assert!(c.monitor.is_empty());
        c.apply_cli(&args(&["-b", ""]));
        assert!(c.block.is_empty());
    }

    #[test]
    fn s6_secret_is_always_literal() {
        for secret in ["-", "-01", "--flush", "--version", "x=y# q", "中文\n\\\""] {
            let long = args(&["--secret", secret, "--timeout=8"]);
            assert_eq!(long.value("secret"), Some(secret));
            assert!(!long.flag("flush"));
            let opts = args(&["-s", secret, "--timeout=8"]);
            assert_eq!(opts.value("secret"), Some(secret));
            assert!(!opts.flag("flush") && !opts.flag("version"));
            assert_eq!(opts.value("timeout"), Some("8"));
        }
    }

    #[test]
    fn merge_and_clamp() {
        let mut c = Config {
            ipv6: true,
            ..Config::default()
        };
        c.read_conf(
            "# rpc-secret=not-me
            rpc-secret = 007=token # trailing
            rpc-secure = yes
            rpc-listen-port = 1234
            disable-ipv6 = on
            disable-ipv6 = false
            ab-bt-ban-client-keywords = XL,, SD,
            ab-bt-noprogress-keywords=Unknown, qB
            ab-bt-noprogress-piece=3
            ab-bt-noprogress-wait=9
            ab-bt-ban-timeout=10000000
            ab-bt-scan-interval=1
            ab-rpc-no-verify=false
            ab-rpc-ca=ca
            ab-rpc-cert=cert
            ab-rpc-key=key",
        );
        assert_eq!(c.secret, "007=token # trailing");
        assert_eq!(c.url, "https://127.0.0.1:1234/jsonrpc");
        assert!(!c.ipv6);
        assert_eq!(c.block, ["XL", "SD"]);
        assert_eq!(c.monitor, ["Unknown", "qB"]);
        assert_eq!(c.no_verify, Some(false));
        assert_eq!((&*c.ca, &*c.cert, &*c.key), ("ca", "cert", "key"));
        assert_eq!(c.interval, Duration::from_secs(1));
        c.apply_cli(&args(&[
            "--rpc-url=http://[::1]/test",
            "--noprogress-wait",
            "0",
            "--noprogress-piece=abc",
            "--scan-interval=90000",
            "--rpc-no-verify",
            "-s",
            "0001",
            "-b",
            "BN",
            "--rpc-ca=CA2",
        ]));
        assert_eq!(c.url, "http://[::1]/test");
        assert_eq!(c.no_verify, Some(true));
        assert_eq!(c.ca, "CA2");
        assert_eq!(c.secret, "0001");
        assert_eq!(c.block, ["BN"]);
        assert_eq!((c.pieces, c.wait), (3, 9));
        assert_eq!(c.timeout, MAX_TIMEOUT);
        assert_eq!(c.interval, Duration::from_secs(60));
    }

    #[test]
    fn bool_and_override() {
        for raw in ["yes", "On", "true", "1"] {
            assert!(boolean(raw, false));
        }
        for raw in ["No", "off", "False", "0"] {
            assert!(!boolean(raw, true));
        }
        let mut c = Config {
            ipv6: false,
            ..Config::default()
        };
        c.read_conf("disable-ipv6=false\nab-rpc-no-verify=yes");
        c.apply_cli(&args(&["--rpc-no-verify=false"]));
        assert!(!c.ipv6);
        assert_eq!(c.no_verify, Some(false));
    }

    #[test]
    fn tls_material_file_base64_and_error_redaction() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/LICENSE");
        let data = fs::read(path).unwrap();
        assert_eq!(tls_material(path, "ca").unwrap().unwrap(), data);
        assert_eq!(
            tls_material(&STANDARD.encode(&data), "ca")
                .unwrap()
                .unwrap(),
            data
        );
        let error = tls_material("not-an-inline-private-key", "rpc-key").unwrap_err();
        assert!(!error.reason.contains("not-an-inline"));
    }
}
