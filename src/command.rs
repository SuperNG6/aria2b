//! 系统命令不经过 shell；并行读写管道，覆盖整个命令的绝对超时。
use std::{
    io,
    process::{ExitStatus, Stdio},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::watch,
    time::{sleep, timeout},
};

pub const MAX_SAVE: usize = 32 * 1024 * 1024;
const DEADLINE: Duration = Duration::from_secs(5);

pub struct Output {
    pub status: ExitStatus,
    pub stdout: String,
    pub stderr: String,
}

async fn read_limited(stream: impl AsyncRead + Unpin, limit: usize) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    stream.take(limit as u64 + 1).read_to_end(&mut data).await?;
    if data.len() > limit {
        return Err(io::Error::other("命令输出超出上限"));
    }
    Ok(data)
}

// 实际 ipset/iptables 通常没有后代。兼容包装脚本，防止超时杀组后留下孤儿僵尸。
pub fn adopt_descendants() {
    // SAFETY: Linux prctl 的该操作仅设置本进程标志，参数均为整数。
    let result = unsafe {
        libc::prctl(
            libc::PR_SET_CHILD_SUBREAPER,
            1 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
        )
    };
    if result != 0 {
        crate::log::debug("系统不支持接管孤儿子进程，将由 init 回收");
    }
}

async fn reap_group(group: i32) {
    for _ in 0..20 {
        // SAFETY: 只取对应命令组，直接子进程由 tokio wait 完成后才进入此处。
        let pid = unsafe { libc::waitpid(-group, std::ptr::null_mut(), libc::WNOHANG) };
        if pid < 0 {
            break;
        }
        if pid == 0 {
            sleep(Duration::from_millis(10)).await;
        }
    }
}

pub struct Runner(pub watch::Receiver<bool>);

impl Runner {
    pub fn stopping(&self) -> bool {
        *self.0.borrow()
    }

    pub async fn execute(
        &self,
        bin: &str,
        args: &[&str],
        input: Option<&[u8]>,
    ) -> io::Result<Output> {
        let mut stop = self.0.clone();
        let interrupted = || io::Error::new(io::ErrorKind::Interrupted, "正在退出");
        if *stop.borrow() {
            return Err(interrupted());
        }
        let save = bin == "ipset" && args.first() == Some(&"save");
        let mut cmd = Command::new(bin);
        cmd.args(args)
            .process_group(0)
            .kill_on_drop(true)
            .env_clear()
            .env(
                "PATH",
                std::env::var_os("PATH").unwrap_or_else(|| "/usr/sbin:/usr/bin:/sbin:/bin".into()),
            )
            .env("LC_ALL", "C")
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stderr(Stdio::piped())
            .stdout(if save { Stdio::piped() } else { Stdio::null() });
        let mut child = cmd.spawn()?;
        let group = child
            .id()
            .and_then(|pid| i32::try_from(pid).ok())
            .filter(|&pid| pid > 1);
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("无法读取命令错误输出"))?;
        let operation = async {
            tokio::try_join!(
                child.wait(),
                async move {
                    if let (Some(mut pipe), Some(bytes)) = (stdin, input) {
                        pipe.write_all(bytes).await?;
                    }
                    Ok(())
                },
                async move {
                    match stdout {
                        Some(pipe) => read_limited(pipe, MAX_SAVE).await,
                        None => Ok(Vec::new()),
                    }
                },
                read_limited(stderr, 64 * 1024)
            )
        };
        let result = tokio::select! {
            result = timeout(DEADLINE, operation) => {
                result.unwrap_or_else(|_| Err(io::Error::new(io::ErrorKind::TimedOut, "命令超时")))
            },
            _ = async {
                let _ = stop.changed().await;
                sleep(Duration::from_millis(750)).await;
            } => Err(interrupted()),
        };
        match result {
            Ok((status, (), stdout, stderr)) => Ok(Output {
                status,
                stdout: String::from_utf8(stdout)
                    .map_err(|_| io::Error::other("命令输出编码异常"))?,
                stderr: String::from_utf8_lossy(&stderr).into_owned(),
            }),
            Err(e) => {
                if let Some(pid) = group {
                    // SAFETY: process_group(0) 建立独立进程组。负 PID 只指向本次调用及其子进程。
                    unsafe {
                        libc::kill(-pid, libc::SIGKILL);
                    }
                }
                let _ = child.start_kill();
                if matches!(
                    timeout(Duration::from_secs(1), child.wait()).await,
                    Ok(Ok(_))
                ) && let Some(pid) = group
                {
                    reap_group(pid).await;
                }
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
