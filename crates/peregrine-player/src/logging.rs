//! 播放器的日志：按 `-v` 打到标准错误，另外总是写一份到实例目录的 `player.log`。
//!
//! 普通用户双击打开播放器时没有终端（Windows 上播放器是窗口程序），出了问题只能靠这个文件：信息级别以上都写，
//! 带时间；每次启动接在后面写，超过 2 MiB 时把旧的改名成 `player.old.log`。

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use log::{Level, LevelFilter, Log, Metadata, Record};

const ROTATE_BYTES: u64 = 2 << 20;

struct Logger {
    console: LevelFilter,
    file: Mutex<Option<File>>,
    started: Instant,
}

static LOGGER: OnceLock<Logger> = OnceLock::new();
static FILE_PATH: OnceLock<PathBuf> = OnceLock::new();

impl Logger {
    fn write_file(&self, level: &str, message: &std::fmt::Arguments) {
        let Ok(mut file) = self.file.lock() else { return };
        if let Some(file) = file.as_mut() {
            // 先拼成一行再一次写出：几个线程同时写也不会交错，进程随时退出也不丢半行。
            let line = format!("[{:9.3} {level}] {message}\n", self.started.elapsed().as_secs_f64());
            let _ = file.write_all(line.as_bytes());
        }
    }
}

impl Log for Logger {
    fn enabled(&self, _: &Metadata) -> bool {
        true
    }

    fn log(&self, record: &Record) {
        if record.level() <= self.console {
            eprintln!("[{}] {}", record.level(), record.args());
        }
        if record.level() <= Level::Info {
            self.write_file(record.level().as_str(), record.args());
        }
    }

    fn flush(&self) {}
}

/// 在 `main` 里尽早调用。`instance` 是实例目录（没有实例时，比如调试用的 `--kernel`，就不写文件）。
pub fn init(verbose: u8, instance: Option<&Path>) {
    let console = match verbose {
        0 => LevelFilter::Warn,
        1 => LevelFilter::Info,
        _ => LevelFilter::Debug,
    };
    let path = instance.map(|dir| dir.join("player.log"));
    let file = path.as_deref().and_then(open);
    if let (Some(path), Some(_)) = (path, &file) {
        let _ = FILE_PATH.set(path);
    }
    let logger = LOGGER.get_or_init(|| Logger { console, file: Mutex::new(file), started: Instant::now() });
    let _ = log::set_logger(logger);
    log::set_max_level(console.max(LevelFilter::Info));
    logger.write_file("----", &format_args!("peregrine-player {} 启动，UTC {}", env!("CARGO_PKG_VERSION"), utc_now()));

    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Some(logger) = LOGGER.get() {
            logger.write_file("PANIC", &format_args!("{info}"));
        }
        default_hook(info);
    }));
}

/// 只写进日志文件（已经用别的方式告诉过用户的，比如致命错误）。
pub fn to_file(message: &str) {
    if let Some(logger) = LOGGER.get() {
        logger.write_file("ERROR", &format_args!("{message}"));
    }
}

/// 日志文件在哪（打开了的话）。
pub fn file_path() -> Option<&'static Path> {
    FILE_PATH.get().map(PathBuf::as_path)
}

fn open(path: &Path) -> Option<File> {
    std::fs::create_dir_all(path.parent()?).ok()?;
    if std::fs::metadata(path).is_ok_and(|m| m.len() > ROTATE_BYTES) {
        let _ = std::fs::rename(path, path.with_file_name("player.old.log"));
    }
    OpenOptions::new().create(true).append(true).open(path).ok()
}

/// 现在的 UTC 时间，形如 2026-12-11 09:55:59（不为这一行引入日期库）。
pub fn utc_now() -> String {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (days, rest) = (secs / 86_400, secs % 86_400);
    let (y, m, d) = civil_from_days(days as i64);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}", rest / 3600, rest % 3600 / 60, rest % 60)
}

/// 1970-01-01 起的天数 → 公历年月日（Howard Hinnant 的算法）。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::civil_from_days;

    #[test]
    fn dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
        assert_eq!(civil_from_days(20_433), (2025, 12, 11));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
    }
}
