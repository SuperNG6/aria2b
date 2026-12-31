mod command;
mod config;
mod firewall;
mod log;
mod peer_id;
mod policy;
mod rpc;

use config::{Args, Config};
use std::{env, process::ExitCode, time::Duration};
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::watch,
    time::{Instant, sleep, sleep_until},
};

const VERSION: &str = concat!("aria2b v", env!("CARGO_PKG_VERSION"), " by huggy");
const HEALTH: Duration = Duration::from_secs(60);
#[derive(Debug)]
struct Failure {
    reason: String,
    fix: &'static str,
}

impl Failure {
    fn new(reason: impl Into<String>, fix: &'static str) -> Self {
        Self {
            reason: reason.into(),
            fix,
        }
    }

    fn context(self, context: &str) -> Self {
        Self::new(format!("{context}：{}", self.reason), self.fix)
    }
}

fn backoff(interval: Duration, failures: u32) -> Duration {
    (interval * (1 << failures.min(6))).min(Duration::from_secs(60))
}

#[derive(Default)]
struct Retry {
    failures: u32,
    last_log: Option<Instant>,
}

impl Retry {
    fn failed(&mut self) -> bool {
        self.failures = self.failures.saturating_add(1);
        if self
            .last_log
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(300))
        {
            self.last_log = Some(Instant::now());
            true
        } else {
            false
        }
    }

    fn recovered(&mut self, what: &str) {
        if self.failures > 0 {
            log::info(format_args!("{what}已恢复"));
            *self = Self::default();
        }
    }

    fn pause(&mut self, e: &Failure) -> Duration {
        if self.failed() {
            log::warn(format_args!(
                "已暂停扫描，将自动重试。原因：{}。处理：{}",
                e.reason, e.fix
            ));
        }
        backoff(Duration::from_secs(1), self.failures)
    }
}

async fn serve(args: Args, mut stop: watch::Receiver<bool>) -> Result<(), Failure> {
    let mut firewall = firewall::Firewall::new(stop.clone());
    if args.flag("flush") {
        let config = Config::load(&args)?;
        firewall.reconcile(&config, true).await?;
        log::info(if firewall.ipv6() {
            "已清空 bt_blacklist 和 bt_blacklist6"
        } else {
            "已清空 bt_blacklist（IPv4）"
        });
        return Ok(());
    }

    let mut init = Retry::default();
    let (config, mut rpc) = loop {
        match Config::load(&args).and_then(|c| rpc::Rpc::new(&c).map(|rpc| (c, rpc))) {
            Ok(ready) => break ready,
            Err(e) => tokio::select! {
                _ = stop.changed() => return Ok(()),
                _ = sleep(init.pause(&e)) => {}
            },
        }
    };
    let mut policy = policy::Policy::default();
    let mut rpc_retry = Retry::default();
    let mut partial_retry = Retry::default();
    let mut health_retry = Retry::default();
    let mut write_retry = Retry::default();
    let mut health_due = Instant::now();
    let mut scan_due = health_due;
    let mut started = false;

    while !*stop.borrow() {
        tokio::select! {
            biased;
            _ = stop.changed() => break,
            _ = sleep_until(health_due.min(scan_due)) => {}
        }
        if Instant::now() >= health_due {
            if let Err(e) = firewall.reconcile(&config, false).await {
                if *stop.borrow() {
                    break;
                }
                health_due = Instant::now() + health_retry.pause(&e);
                scan_due = scan_due.max(health_due);
                continue;
            }
            health_due = Instant::now() + HEALTH;
            health_retry.recovered("防火墙");
            policy.confirmed(&firewall.blocked);
            if !started {
                started = true;
                log::event(format_args!(
                    "aria2b 已启动，扫描间隔 {}ms，已同步 {} 个封禁 IP，IPv6 {}",
                    config.interval.as_millis(),
                    firewall.blocked.len(),
                    if firewall.ipv6() {
                        "启用"
                    } else {
                        "未启用"
                    }
                ));
            }
            if Instant::now() < scan_due || *stop.borrow() {
                continue;
            }
        }
        let start = Instant::now();
        firewall.blocked.prune();
        let batch = tokio::select! {
            biased;
            _ = stop.changed() => break,
            batch = rpc.scan(&config, &mut policy, &firewall.blocked, firewall.ipv6()) => batch,
        };
        match batch.result {
            Ok(completion) => {
                rpc_retry.recovered("RPC 扫描");
                match completion {
                    rpc::Completion::Full => partial_retry.recovered("任务查询"),
                    rpc::Completion::Partial => {
                        if partial_retry.failed() {
                            log::warn("部分任务的 RPC 返回异常，已保留有效结果，按正常间隔重试");
                        }
                    }
                }
            }
            Err(e) => {
                if rpc_retry.failed() {
                    log::warn(format_args!(
                        "扫描失败（连续 {} 次）：{e}，将自动重试",
                        rpc_retry.failures
                    ));
                }
            }
        }
        if !batch.bans.is_empty() {
            let result = firewall.block(&config, &batch.bans).await;
            policy.confirmed(&firewall.blocked);
            match result {
                Ok(()) => write_retry.recovered("封禁写入"),
                Err(e) => {
                    if *stop.borrow() {
                        break;
                    }
                    // restore 非原子，部分条目可能已写入，重新读取后再扫描。
                    health_due = Instant::now() + write_retry.pause(&e);
                    scan_due = health_due;
                    continue;
                }
            }
        }
        log::debug(format_args!(
            "扫描耗时={}us 监控={} 封禁={} RPC连续异常={}",
            start.elapsed().as_micros(),
            policy.len(),
            firewall.blocked.len(),
            rpc_retry.failures
        ));
        scan_due = Instant::now() + backoff(config.interval, rpc_retry.failures);
    }
    Ok(())
}

async fn run(args: Args) -> std::io::Result<Result<(), Failure>> {
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut hup = signal(SignalKind::hangup())?;
    let (tx, rx) = watch::channel(false);
    command::adopt_descendants();
    let mut service = tokio::spawn(serve(args, rx));
    let result = tokio::select! {
        biased;
        r = &mut service => Some(r),
        _ = term.recv() => None,
        _ = interrupt.recv() => None,
        _ = hup.recv() => None,
    };
    let result = match result {
        Some(r) => r,
        None => {
            log::info("收到停止信号，正在退出");
            let _ = tx.send(true);
            service.await
        }
    };
    result.map_err(|_| std::io::Error::other("扫描任务异常终止"))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    std::panic::set_hook(Box::new(|info| {
        if let Some(loc) = info.location() {
            log::warn(format_args!("程序异常：{loc}"));
        }
    }));
    let args = Args::parse(
        env::args_os()
            .skip(1)
            .map(|s| s.to_string_lossy().into_owned()),
    );
    if args.flag("help") || args.flag("version") {
        println!("{VERSION}");
        if args.flag("help") {
            println!("\n{}", config::HELP);
        }
        return ExitCode::SUCCESS;
    }
    let flush = args.flag("flush");
    match run(args).await {
        Ok(Ok(())) => return ExitCode::SUCCESS,
        Ok(Err(e)) => log::warn(format_args!("--flush 失败：{}。处理：{}", e.reason, e.fix)),
        Err(_) => {
            log::warn("无法继续扫描，程序将退出，请检查系统资源和错误日志");
            if !flush {
                sleep(Duration::from_secs(10)).await;
            }
        }
    }
    ExitCode::FAILURE
}
#[test]
fn exponential_backoff_caps_at_a_minute() {
    let base = Duration::from_secs(5);
    for (i, seconds) in [5, 10, 20, 40, 60, 60].into_iter().enumerate() {
        assert_eq!(backoff(base, i as u32), Duration::from_secs(seconds));
    }
    assert_eq!(
        backoff(Duration::from_secs(1), u32::MAX),
        Duration::from_secs(60)
    );
}

#[test]
fn retry_throttles_only_until_recovery() {
    let mut retry = Retry::default();
    assert!(retry.failed());
    assert!(!retry.failed());
    retry.recovered("RPC 扫描");
    assert_eq!(retry.failures, 0);
    assert!(retry.failed());
    assert_eq!(retry.failures, 1);
}
