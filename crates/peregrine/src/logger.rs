//! 把 `log` 的输出写到标准错误。

use log::{Level, LevelFilter, Log, Metadata, Record};

struct Stderr;

impl Log for Stderr {
    fn enabled(&self, _: &Metadata) -> bool {
        true
    }

    fn log(&self, record: &Record) {
        let tag = match record.level() {
            Level::Error => "错误",
            Level::Warn => "警告",
            Level::Info => "信息",
            Level::Debug | Level::Trace => "调试",
        };
        // 终端处于原始模式时换行不会自动回到行首。
        let newline = if crate::term::is_raw() { "\r\n" } else { "\n" };
        eprint!("[{tag}] {}{newline}", record.args());
    }

    fn flush(&self) {}
}

pub fn init(verbosity: u8) {
    let _ = log::set_logger(&Stderr);
    log::set_max_level(match verbosity {
        0 => LevelFilter::Warn,
        1 => LevelFilter::Info,
        2 => LevelFilter::Debug,
        _ => LevelFilter::Trace,
    });
}
