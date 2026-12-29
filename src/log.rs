use std::{
    env,
    fmt::Display,
    io::{self, Write},
};

fn write(mut out: impl Write, message: impl Display) {
    // 守护进程的日志管道断开时仍应继续工作。
    let line = message.to_string().replace(['\r', '\n', '\0', '\x1b'], " ");
    let _ = writeln!(out, "[aria2b] {line}");
}

pub fn info(message: impl Display) {
    write(io::stdout(), message);
}

pub fn warn(message: impl Display) {
    write(io::stderr(), message);
}

pub fn debug(message: impl Display) {
    if env::var_os("DEV").is_some_and(|v| !v.is_empty()) {
        info(message);
    }
}

pub fn event(message: impl Display) {
    if env::var_os("HIDE_TIME_PREFIX").is_some_and(|v| !v.is_empty()) {
        info(message);
    } else {
        let now = jiff::ZonedDateTime::now();
        info(format_args!(
            "{} {message}",
            now.strftime("%Y/%m/%d %H:%M:%S")
        ));
    }
}
