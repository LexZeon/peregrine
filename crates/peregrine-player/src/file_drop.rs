//! 把文件拖进窗口：APK 直接装进安卓，游戏的 OBB 数据包放到它该在的 `Android/obb/<包名>/` 下，
//! 别的文件放进安卓的「下载」目录（安卓会自动把它收进媒体库，相册、文件管理里马上能看到）。
//!
//! 全部在一个后台线程里按拖进来的顺序一个个做，窗口不会卡；安卓还没启动完时先等它。

use std::io::Read;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use peregrine_adb::Adb;

/// 安卓的「下载」目录。
const DOWNLOADS: &str = "/sdcard/Download";
/// 拖进来时安卓还没启动完的话最多等多久。
const BOOT_WAIT: Duration = Duration::from_secs(300);
/// 进度多久报一次。
const PROGRESS_EVERY: Duration = Duration::from_millis(250);

/// 装包时给 `pm install` 的选项。
/// - `-r`：已经装过就覆盖（更新），保留数据。
/// - `-t`：允许测试包（Android Studio 直接运行时打出来的调试包带 testOnly 标记，不加装不上）。
/// - `--bypass-low-target-sdk-block`：安卓 14 起默认拒绝 targetSdk 低于 23 的老应用；
///   模拟器要能跑老游戏，所以放行（只是不再拦，权限照样按运行时权限的规则来）。
const INSTALL_OPTIONS: &[&str] = &["-r", "-t", "--bypass-low-target-sdk-block"];

/// 拖进来的一个文件会被怎么处理。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Install,
    /// 放进安卓的这个目录（不存在就建）。
    Push {
        dir: String,
    },
    /// 处理不了，附带原因。
    Unsupported(String),
}

/// 按文件名决定怎么处理。
pub fn action_for(path: &Path) -> Action {
    if path.is_dir() {
        return Action::Unsupported("不支持拖入文件夹，请拖文件".into());
    }
    let name = file_name(path);
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".apk") {
        return Action::Install;
    }
    if let Some(package) = obb_package(&name) {
        return Action::Push { dir: format!("/sdcard/Android/obb/{package}") };
    }
    Action::Push { dir: DOWNLOADS.into() }
}

/// 游戏数据包的文件名是 `main.<版本号>.<包名>.obb` 或 `patch.<版本号>.<包名>.obb`，游戏只在
/// `Android/obb/<包名>/` 下找它。
fn obb_package(name: &str) -> Option<&str> {
    let rest = name.strip_suffix(".obb")?;
    let rest = rest.strip_prefix("main.").or_else(|| rest.strip_prefix("patch."))?;
    let (version, package) = rest.split_once('.')?;
    let valid = !version.is_empty()
        && version.bytes().all(|b| b.is_ascii_digit())
        && package.contains('.')
        && package.split('.').all(|part| !part.is_empty())
        && package.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.');
    valid.then_some(package)
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned())
}

/// 给窗口看的进度。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    /// 正在做，一直显示到下一条。
    Busy(String),
    /// 做完了（成功或失败），显示一会儿就消失。
    Done(String),
}

/// 见模块说明。丢掉时后台线程做完手上的这个文件后退出。
pub struct Dropper {
    tx: mpsc::Sender<PathBuf>,
    pending: Arc<AtomicUsize>,
}

impl Dropper {
    pub fn start(adb: SocketAddr, report: impl Fn(Status) + Send + 'static) -> Dropper {
        let (tx, rx) = mpsc::channel();
        let pending = Arc::new(AtomicUsize::new(0));
        let counter = pending.clone();
        let spawned = std::thread::Builder::new()
            .name("drop".into())
            .spawn(move || Worker { addr: adb, adb: None, pending: counter, report: Box::new(report) }.run(rx));
        if let Err(e) = spawned {
            log::warn!("拖入文件的后台线程没建起来：{e}");
        }
        Dropper { tx, pending }
    }

    pub fn drop_file(&self, path: PathBuf) {
        self.pending.fetch_add(1, Ordering::AcqRel);
        if self.tx.send(path).is_err() {
            self.pending.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

struct Worker {
    addr: SocketAddr,
    adb: Option<Adb>,
    pending: Arc<AtomicUsize>,
    report: Box<dyn Fn(Status) + Send>,
}

/// 一批（连着拖进来、中间没断过）文件的结果，批里不止一个时最后汇总一次。
#[derive(Default)]
struct Batch {
    done: usize,
    failed: Vec<String>,
}

impl Worker {
    fn run(mut self, rx: mpsc::Receiver<PathBuf>) {
        let mut batch = Batch::default();
        while let Ok(path) = rx.recv() {
            let name = file_name(&path);
            let result = self.handle(&path, &name);
            let left = self.pending.fetch_sub(1, Ordering::AcqRel) - 1;
            batch.done += 1;
            let message = match result {
                Ok(message) => message,
                Err(why) => {
                    log::warn!("拖入的 {}：{why}", path.display());
                    batch.failed.push(format!("{name}：{why}"));
                    format!("{name} 没成功：{why}")
                }
            };
            if left > 0 {
                (self.report)(Status::Busy(format!("{message}（后面还有 {left} 个）")));
                continue;
            }
            let summary = match (batch.done, batch.failed.len()) {
                (1, _) => message,
                (n, 0) => format!("{n} 个文件都处理好了"),
                (n, failed) => format!("{n} 个文件，{failed} 个没成功（{}）", batch.failed.join("；")),
            };
            (self.report)(Status::Done(summary));
            batch = Batch::default();
        }
    }

    fn handle(&mut self, path: &Path, name: &str) -> Result<String, String> {
        let action = action_for(path);
        if let Action::Unsupported(why) = action {
            return Err(why);
        }
        let mut file = std::fs::File::open(path).map_err(|e| format!("打不开：{e}"))?;
        let meta = file.metadata().map_err(|e| format!("读不了：{e}"))?;
        let size = meta.len();
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs() as u32);
        self.connect(name)?;
        let result = match action {
            Action::Install => self.install(&mut file, size, name),
            Action::Push { dir } => self.push(&mut file, size, mtime, name, &dir),
            Action::Unsupported(_) => unreachable!(),
        };
        if result.is_err() {
            // 连接可能已经坏了（比如虚拟机重启），下一个文件重新连。
            self.adb = None;
        }
        result
    }

    /// 连上 adb，并且等到安卓启动完成。
    fn connect(&mut self, name: &str) -> Result<(), String> {
        if self.adb.is_some() {
            return Ok(());
        }
        let started = Instant::now();
        let mut told = false;
        loop {
            if let Ok(adb) = Adb::connect_tcp(self.addr, Duration::from_secs(2)) {
                if adb.shell("getprop sys.boot_completed").is_ok_and(|out| out.stdout_text().trim() == "1") {
                    self.adb = Some(adb);
                    return Ok(());
                }
            }
            if started.elapsed() >= BOOT_WAIT {
                return Err(format!("等了 {} 秒安卓还没启动完", BOOT_WAIT.as_secs()));
            }
            if !told {
                (self.report)(Status::Busy(format!("等安卓启动完再处理 {name}…")));
                told = true;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    fn install(&self, file: &mut std::fs::File, size: u64, name: &str) -> Result<String, String> {
        let adb = self.adb.as_ref().expect("connect 之后才调用");
        let label = format!("正在安装 {name}（{}）", human_size(size));
        let started = Instant::now();
        let mut reader = Progress::new(file, size, &label, &*self.report);
        adb.install(&mut reader, size, INSTALL_OPTIONS).map_err(|e| match e {
            peregrine_adb::Error::InstallFailed(reply) => explain_install_failure(&reply),
            other => other.to_string(),
        })?;
        Ok(format!("已安装 {name}（{:.1} 秒）", started.elapsed().as_secs_f64()))
    }

    fn push(&self, file: &mut std::fs::File, size: u64, mtime: u32, name: &str, dir: &str) -> Result<String, String> {
        let adb = self.adb.as_ref().expect("connect 之后才调用");
        // 同名文件已经在了就另起一个名字（照桌面系统的习惯加「 (1)」），不覆盖安卓里已有的东西。
        let probe = format!("mkdir -p {dir} && cd {dir} && {}", free_name_script(name), dir = quote(dir));
        let output = adb.shell(&probe).map_err(|e| e.to_string())?;
        let target = output.stdout_text().trim().to_string();
        if output.exit_code.is_some_and(|code| code != 0) || target.is_empty() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(format!(
                "在安卓的 {dir} 里建不了文件{}",
                if stderr.is_empty() { String::new() } else { format!("：{stderr}") }
            ));
        }
        let label = format!("正在把 {name}（{}）传进安卓", human_size(size));
        let started = Instant::now();
        let mut reader = Progress::new(file, size, &label, &*self.report);
        adb.push(&mut reader, &format!("{dir}/{target}"), 0o644, mtime).map_err(|e| e.to_string())?;
        let place =
            if dir == DOWNLOADS { "「下载」".to_string() } else { dir.trim_start_matches("/sdcard/").to_string() };
        Ok(format!("{target} 已放进安卓的{place}（{:.1} 秒）", started.elapsed().as_secs_f64()))
    }
}

/// 在当前目录下给 `name` 找一个还没被占用的名字并打印出来：`a.png` → `a (1).png` → `a (2).png`……
fn free_name_script(name: &str) -> String {
    let (stem, ext) = match name.rfind('.') {
        Some(dot) if dot > 0 => name.split_at(dot),
        _ => (name, ""),
    };
    format!(
        "n={}; i=1; while [ -e \"$n\" ]; do n={}\" ($i)\"{}; i=$((i+1)); done; echo \"$n\"",
        quote(name),
        quote(stem),
        quote(ext)
    )
}

/// 包成安卓的 shell 不会再拆分、展开的一个参数。
fn quote(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', r"'\''"))
}

/// `pm install` 的失败原因换成用户看得懂的话；认不出来的原样给出。
fn explain_install_failure(reply: &str) -> String {
    const KNOWN: &[(&str, &str)] = &[
        ("INSTALL_FAILED_NO_MATCHING_ABIS", "这个应用没有 64 位 ARM 的版本（只有 32 位或 x86 的），这个安卓镜像跑不了"),
        ("INSTALL_FAILED_INSUFFICIENT_STORAGE", "安卓里的存储空间不够"),
        ("INSTALL_FAILED_UPDATE_INCOMPATIBLE", "已经装了一个签名不同的同名应用，先把它卸载"),
        ("INSTALL_FAILED_VERSION_DOWNGRADE", "已经装了更新的版本"),
        ("INSTALL_FAILED_OLDER_SDK", "这个应用要求更新的安卓版本"),
        ("INSTALL_FAILED_MISSING_SPLIT", "这个应用拆成了好几个安装包，只拖进来一个装不了"),
        ("INSTALL_PARSE_FAILED_NO_CERTIFICATES", "安装包没有签名"),
        ("INSTALL_PARSE_FAILED_NOT_APK", "不是有效的安装包"),
        ("INSTALL_FAILED_INVALID_APK", "不是有效的安装包"),
        ("INSTALL_PARSE_FAILED", "安装包解析不了，可能已经损坏"),
    ];
    KNOWN
        .iter()
        .find(|(code, _)| reply.contains(code))
        .map_or_else(|| reply.to_string(), |(_, text)| (*text).to_string())
}

fn human_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    let b = bytes as f64;
    if b >= KIB * KIB * KIB {
        format!("{:.1} GiB", b / (KIB * KIB * KIB))
    } else if b >= KIB * KIB {
        format!("{:.1} MiB", b / (KIB * KIB))
    } else if b >= KIB {
        format!("{:.0} KiB", b / KIB)
    } else {
        format!("{bytes} 字节")
    }
}

/// 读文件的同时报进度。
struct Progress<'a> {
    inner: &'a mut std::fs::File,
    done: u64,
    total: u64,
    label: &'a str,
    report: &'a dyn Fn(Status),
    last: Instant,
}

impl<'a> Progress<'a> {
    fn new(inner: &'a mut std::fs::File, total: u64, label: &'a str, report: &'a dyn Fn(Status)) -> Progress<'a> {
        report(Status::Busy(format!("{label}…")));
        Progress { inner, done: 0, total, label, report, last: Instant::now() }
    }
}

impl Read for Progress<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.done += n as u64;
        if self.last.elapsed() >= PROGRESS_EVERY && self.total > 0 {
            self.last = Instant::now();
            let percent = (self.done * 100 / self.total).min(100);
            (self.report)(Status::Busy(format!("{} {percent}%", self.label)));
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_are_routed_by_name() {
        assert_eq!(action_for(Path::new("/x/Game.APK")), Action::Install);
        assert_eq!(
            action_for(Path::new("/x/main.1042.com.example.game.obb")),
            Action::Push { dir: "/sdcard/Android/obb/com.example.game".into() }
        );
        assert_eq!(
            action_for(Path::new("/x/patch.7.com.example.game.obb")),
            Action::Push { dir: "/sdcard/Android/obb/com.example.game".into() }
        );
        // 不是游戏数据包命名规则的 obb、普通文件：都放进下载目录。
        assert_eq!(action_for(Path::new("/x/data.obb")), Action::Push { dir: DOWNLOADS.into() });
        assert_eq!(action_for(Path::new("/x/main.v1.com.example.obb")), Action::Push { dir: DOWNLOADS.into() });
        assert_eq!(action_for(Path::new("/x/照片 1.png")), Action::Push { dir: DOWNLOADS.into() });
        assert!(matches!(action_for(&std::env::temp_dir()), Action::Unsupported(_)));
    }

    #[test]
    fn obb_package_names_must_look_like_packages() {
        assert_eq!(obb_package("main.1.com.a.b.obb"), Some("com.a.b"));
        assert_eq!(obb_package("main.1.com..b.obb"), None);
        assert_eq!(obb_package("main.1.single.obb"), None);
        assert_eq!(obb_package("main.1.com.a;rm -rf.obb"), None);
    }

    #[test]
    fn free_name_script_quotes_every_part() {
        assert_eq!(
            free_name_script("it's 1.png"),
            r#"n='it'\''s 1.png'; i=1; while [ -e "$n" ]; do n='it'\''s 1'" ($i)"'.png'; i=$((i+1)); done; echo "$n""#
        );
        assert!(free_name_script("README").contains("n='README'\" ($i)\"''"));
    }

    #[test]
    fn known_install_failures_are_explained() {
        assert!(explain_install_failure(
            "Failure [INSTALL_FAILED_NO_MATCHING_ABIS: Failed to extract native libraries]"
        )
        .contains("64 位 ARM"));
        assert_eq!(explain_install_failure("Failure [SOMETHING_NEW]"), "Failure [SOMETHING_NEW]");
    }

    #[test]
    fn sizes_read_naturally() {
        assert_eq!(human_size(512), "512 字节");
        assert_eq!(human_size(7_447_648), "7.1 MiB");
        assert_eq!(human_size(3 << 30), "3.0 GiB");
    }
}
