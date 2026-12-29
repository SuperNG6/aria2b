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
    time::sleep,
};

const VERSION: &str = concat!("aria2b v", env!("CARGO_PKG_VERSION"), " by huggy");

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

fn install_signals() -> std::io::Result<watch::Receiver<bool>> {
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut hup = signal(SignalKind::hangup())?;
    let (tx, rx) = watch::channel(false);
    tokio::spawn(async move {
        let name = tokio::select! {
            _ = term.recv() => "SIGTERM",
            _ = interrupt.recv() => "SIGINT",
            _ = hup.recv() => "SIGHUP",
        };
        log::info(format_args!("收到 {name}，等待当前操作结束后退出"));
        let _ = tx.send(true);
    });
    Ok(rx)
}

async fn idle(failure: Failure, mut stop: watch::Receiver<bool>) {
    log::warn("aria2b 无法正常工作，已暂停扫描并保持进程运行，避免容器反复重启。");
    log::warn(format_args!("原因：{}", failure.reason));
    log::warn("影响：aria2b 暂时不会封禁 peer；aria2c / AriaNg 不受影响。");
    log::warn(format_args!("处理：{}", failure.fix));
    while !*stop.borrow() {
        tokio::select! {
            _ = stop.changed() => break,
            _ = sleep(Duration::from_secs(3600)) => {
                log::warn(format_args!("aria2b 仍处于暂停扫描状态。原因：{}。处理：{}", failure.reason, failure.fix));
            }
        }
    }
}

fn backoff(interval: Duration, failures: u32) -> Duration {
    (interval * (1 << failures.min(6))).min(Duration::from_secs(60))
}

async fn serve(args: Args, mut stop: watch::Receiver<bool>) -> Result<(), Failure> {
    let mut config = Config::load(&args)?;
    let mut rpc = rpc::Rpc::new(&config)?;
    let flush = args.flag("flush");
    // 完成一组初始化命令后再退出，避免留下只创建集合、未安装规则的中间状态。
    let mut blocked = firewall::initialize(&mut config, flush).await?;
    if flush {
        log::info("已清空 ipset/iptables 规则");
        return Ok(());
    }
    if *stop.borrow() {
        return Ok(());
    }

    log::info(format_args!("屏蔽客户端：{}", config.block.join(", ")));
    log::info(format_args!(
        "无进度上传监控：{}（累计上传 >{} 个分片且进度仍为 0，连续命中超过 {} 次后封禁）",
        config.monitor.join(", "),
        config.pieces,
        config.wait
    ));
    log::info(format_args!(
        "扫描间隔 {}ms，封禁时长 {}s，IPv6 {}",
        config.interval.as_millis(),
        config.timeout,
        if config.ipv6 { "启用" } else { "禁用" }
    ));
    log::event("aria2b 已启动，开始扫描 aria2 peer");

    let mut policy = policy::Policy::default();
    let mut failures = 0u32;
    loop {
        let result = tokio::select! {
            biased;
            _ = stop.changed() => break,
            result = rpc.scan(&config, &mut policy, &blocked) => result,
        };
        match result {
            Ok(queue) => {
                failures = 0;
                // 串行写入。同一 IP 可能跨任务重复出现，仅成功后才去重。
                for ban in queue {
                    if *stop.borrow() {
                        return Ok(());
                    }
                    firewall::block(&config, &mut blocked, ban).await;
                }
            }
            Err(e) => {
                failures = failures.saturating_add(1);
                if matches!(failures, 1 | 2 | 5) || failures.is_multiple_of(10) {
                    log::warn(format_args!("扫描失败（连续 {failures} 次）：{e}"));
                }
            }
        }
        blocked.prune();
        tokio::select! {
            _ = stop.changed() => break,
            _ = sleep(backoff(config.interval, failures)) => {}
        }
    }
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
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
    let stop = match install_signals() {
        Ok(rx) => rx,
        Err(_) => {
            log::warn("无法安装退出信号处理器，请检查系统资源后重启容器");
            if flush {
                return ExitCode::FAILURE;
            }
            return std::future::pending().await;
        }
    };
    // 任务 panic 同样进入暂停状态，避免 s6 反复拉起。不要把含密钥的上下文打印出来。
    std::panic::set_hook(Box::new(|info| {
        if let Some(loc) = info.location() {
            log::warn(format_args!("程序异常：{loc}"));
        }
    }));
    let failure = match tokio::spawn(serve(args, stop.clone())).await {
        Ok(Ok(())) => return ExitCode::SUCCESS,
        Ok(Err(e)) => e,
        Err(_) => Failure::new(
            "aria2b 内部程序错误",
            "请反馈日志给维护者，重启容器可暂时恢复",
        ),
    };
    if flush {
        log::warn(format_args!("--flush 失败：{}", failure.reason));
        log::warn(format_args!("处理：{}", failure.fix));
        return ExitCode::FAILURE;
    }
    idle(failure, stop).await;
    ExitCode::SUCCESS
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
