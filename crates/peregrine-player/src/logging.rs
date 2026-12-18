//! 播放器的日志：按 `-v` 打到标准错误，另外总是写一份到实例目录的 `player.log`。
//!
//! 普通用户双击打开播放器时没有终端（Windows 上播放器是窗口程序），出了问题只能靠这个文件：信息级别以上都写，
//! 带时间；每次启动接在后面写，超过 2 MiB 时把旧的改名成 `player.old.log`。
//! 别的库直接写标准错误的（MoltenVK 的警告和报错）由 `capture_stderr` 收进同一个文件。

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::atomic::{AtomicI32, Ordering};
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
/// 终端的标准错误。`capture_stderr` 以后 fd 2 换成了管道，这里是原来那个（日志打到终端走它，不绕回管道）。
#[cfg(unix)]
static CONSOLE_FD: AtomicI32 = AtomicI32::new(2);

fn console(line: &str) {
    #[cfg(unix)]
    // SAFETY：写一段有效的字节；fd 无效时只是写失败。
    unsafe {
        libc::write(CONSOLE_FD.load(Ordering::Relaxed), line.as_ptr().cast(), line.len());
    }
    #[cfg(not(unix))]
    eprint!("{line}");
}
static FILE_PATH: Mutex<Option<PathBuf>> = Mutex::new(None);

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
            console(&format!("[{}] {}\n", record.level(), record.args()));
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
        *FILE_PATH.lock().unwrap() = Some(path);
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

/// 把标准错误接到日志文件：别的库（MoltenVK）直接写到 fd 2 的东西，每种第一次出现时记一行，之后只在出现
/// 第 10、100、1000……次时记一次次数，刷屏的警告不会把日志撑大。终端上照样原样打出来。
#[cfg(unix)]
pub fn capture_stderr() {
    use std::os::fd::FromRawFd;
    // SAFETY：只操作这里新建的描述符和 fd 2；每一步失败都把已经开的关掉、保持原样。
    let reader = unsafe {
        let original = libc::dup(2);
        if original < 0 {
            return;
        }
        let mut fds = [0; 2];
        if libc::pipe(fds.as_mut_ptr()) != 0 {
            libc::close(original);
            return;
        }
        libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(original, libc::F_SETFD, libc::FD_CLOEXEC);
        if libc::dup2(fds[1], 2) < 0 {
            libc::close(fds[0]);
            libc::close(fds[1]);
            libc::close(original);
            return;
        }
        libc::close(fds[1]);
        CONSOLE_FD.store(original, Ordering::Relaxed);
        File::from_raw_fd(fds[0])
    };
    let _ = std::thread::Builder::new().name("stderr-log".into()).spawn(move || forward_stderr(reader));
}

#[cfg(not(unix))]
pub fn capture_stderr() {}

/// 把 fd 2 换回原来的终端：马上要退出时调用，之后写的（致命错误）不经过管道，进程退出前一定打得出来。
pub fn restore_stderr() {
    #[cfg(unix)]
    {
        let original = CONSOLE_FD.load(Ordering::Relaxed);
        if original != 2 {
            // SAFETY：original 是 capture_stderr 留着的原 fd 2。
            unsafe { libc::dup2(original, 2) };
        }
    }
}

#[cfg(unix)]
fn forward_stderr(reader: File) {
    use std::collections::HashMap;
    use std::io::BufRead;
    let mut reader = std::io::BufReader::new(reader);
    let mut seen: HashMap<String, u64> = HashMap::new();
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
        let text = String::from_utf8_lossy(&line).trim_end().to_string();
        line.clear();
        console(&format!("{text}\n"));
        if text.is_empty() {
            continue;
        }
        let Some(logger) = LOGGER.get() else { continue };
        // 记不同的行最多记 512 种，再多的每次都写（不会无限占内存）。
        let count = if seen.len() < 512 || seen.contains_key(&text) {
            let n = seen.entry(text.clone()).or_insert(0);
            *n += 1;
            *n
        } else {
            1
        };
        if count == 1 {
            logger.write_file("STDERR", &format_args!("{text}"));
        } else if is_power_of_ten(count) {
            logger.write_file("STDERR", &format_args!("（第 {count} 次）{text}"));
        }
    }
}

#[cfg(unix)]
fn is_power_of_ten(mut n: u64) -> bool {
    while n >= 10 && n.is_multiple_of(10) {
        n /= 10;
    }
    n == 1
}

/// 只写进日志文件（已经用别的方式告诉过用户的，比如致命错误）。
pub fn to_file(message: &str) {
    if let Some(logger) = LOGGER.get() {
        logger.write_file("ERROR", &format_args!("{message}"));
    }
}

/// 日志文件在哪（打开了的话）。
pub fn file_path() -> Option<PathBuf> {
    FILE_PATH.lock().unwrap().clone()
}

/// 改写到另一台安卓的 `player.log`（启动器里换了一台）。
pub fn switch_file(instance: &Path) {
    let path = instance.join("player.log");
    let Some(file) = open(&path) else { return };
    if let Some(logger) = LOGGER.get() {
        logger.write_file("----", &format_args!("换到 {}", instance.display()));
        *logger.file.lock().unwrap() = Some(file);
        logger.write_file("----", &format_args!("peregrine-player {} 启动，UTC {}", env!("CARGO_PKG_VERSION"), utc_now()));
    }
    *FILE_PATH.lock().unwrap() = Some(path);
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

    #[cfg(unix)]
    #[test]
    fn power_of_ten() {
        let hits: Vec<u64> = (1..=10_000).filter(|&n| super::is_power_of_ten(n)).collect();
        assert_eq!(hits, [1, 10, 100, 1000, 10_000]);
    }
}
