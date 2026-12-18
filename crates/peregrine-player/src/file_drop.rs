//! 把文件拖进窗口：APK 和分包（.xapk、.apks、.apkm）直接装进安卓（分包里的 OBB 一起放好），
//! 游戏的 OBB 数据包放到它该在的 `Android/obb/<包名>/` 下（同名的覆盖：游戏只认这个名字），
//! 别的文件放进安卓的「下载」目录（安卓会自动把它收进媒体库，相册、文件管理里马上能看到）。
//!
//! 全部在一个后台线程里按拖进来的顺序一个个做，窗口不会卡；安卓还没启动完时先等它。

use std::io::Read;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use peregrine_adb::package::{self, obb_package};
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
    /// 放进安卓的这个目录（不存在就建）。`replace`：同名文件覆盖；否则另起一个名字。
    Push {
        dir: String,
        replace: bool,
    },
    /// 处理不了，附带原因。
    Unsupported(String),
}

fn no_folders() -> &'static str {
    t!("不支持拖入文件夹，请拖文件", "Folders can't be dropped; drop files instead")
}

/// 按文件名决定怎么处理。
pub fn action_for(path: &Path) -> Action {
    if path.is_dir() {
        return Action::Unsupported(no_folders().into());
    }
    if package::is_package(path) {
        return Action::Install;
    }
    let name = file_name(path);
    if let Some(package) = obb_package(&name) {
        return Action::Push { dir: format!("/sdcard/Android/obb/{package}"), replace: true };
    }
    Action::Push { dir: DOWNLOADS.into(), replace: false }
}

/// 拖着文件还没松手时的提示：松开后会怎样。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hint {
    pub kind: HintKind,
    pub headline: String,
    /// 文件名、大小这类补充，可以为空。
    pub detail: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HintKind {
    Install,
    File,
    /// 处理不了，松手也没用。
    Refuse,
}

impl Hint {
    /// 一行字的说法（标题栏）。
    pub fn text(&self) -> String {
        if self.detail.is_empty() {
            self.headline.clone()
        } else {
            format!("{}：{}", self.headline, self.detail)
        }
    }
}

/// 拖着 `paths` 时该提示什么；`can_drop` 为假时这台虚拟机收不了文件（没开 adb）。
pub fn hint(paths: &[PathBuf], can_drop: bool) -> Option<Hint> {
    let refuse = |headline: String, detail: String| Hint { kind: HintKind::Refuse, headline, detail };
    match paths {
        [] => None,
        _ if !can_drop => Some(refuse(
            t!("这台虚拟机没开 adb，不能拖入文件", "adb isn't enabled for this machine, so files can't be dropped").into(),
            String::new(),
        )),
        [one] => {
            let name = shorten(&file_name(one), 48);
            let sized = || match std::fs::metadata(one) {
                Ok(meta) => format!("{name} · {}", human_size(meta.len())),
                Err(_) => name.clone(),
            };
            Some(match action_for(one) {
                Action::Install => {
                    Hint { kind: HintKind::Install, headline: t!("松开鼠标安装", "Release to install").into(), detail: sized() }
                }
                Action::Push { dir, .. } if dir != DOWNLOADS => Hint {
                    kind: HintKind::File,
                    headline: t!("松开鼠标放好游戏数据包", "Release to put the game data in place").into(),
                    detail: format!("{} → {}", sized(), dir.trim_start_matches("/sdcard/")),
                },
                Action::Push { .. } => {
                    Hint {
                        kind: HintKind::File,
                        headline: t!("松开鼠标放进安卓的「下载」", "Release to copy into Android's Download folder").into(),
                        detail: sized(),
                    }
                }
                Action::Unsupported(why) => refuse(why, name),
            })
        }
        many => {
            let (mut packages, mut files, mut refused) = (0, 0, 0);
            for path in many {
                match action_for(path) {
                    Action::Install => packages += 1,
                    Action::Push { .. } => files += 1,
                    Action::Unsupported(_) => refused += 1,
                }
            }
            if packages + files == 0 {
                let n = many.len();
                return Some(refuse(t!(format!("这 {n} 个都处理不了"), format!("None of these {n} can be handled")), no_folders().into()));
            }
            let parts = [
                (packages, t!("个安装包直接安装", "app packages to install")),
                (files, t!("个文件放进安卓", "files to copy into Android")),
                (refused, t!("个处理不了，会跳过", "can't be handled and will be skipped")),
            ];
            let detail: Vec<String> =
                parts.iter().filter(|(n, _)| *n > 0).map(|(n, what)| format!("{n} {what}")).collect();
            let n = many.len();
            Some(Hint {
                kind: if packages > 0 { HintKind::Install } else { HintKind::File },
                headline: t!(format!("松开鼠标处理这 {n} 个"), format!("Release to handle these {n}")),
                detail: detail.join(t!("，", ", ")),
            })
        }
    }
}

/// 太长的文件名从中间省略（最多 `max` 个字），留住开头和扩展名：版本号、`.apkm` 这些在两头。
pub fn shorten(name: &str, max: usize) -> String {
    let chars: Vec<char> = name.chars().collect();
    if chars.len() <= max || max < 3 {
        return name.to_string();
    }
    let tail = max / 3;
    let head = max - tail - 1;
    let mut out: String = chars[..head].iter().collect();
    out.push('…');
    out.extend(&chars[chars.len() - tail..]);
    out
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned())
}

/// 给窗口看的进度：画面上的卡片按它画，标题栏上是 [`Status::text`]。
#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    /// 正在做，一直显示到下一条。
    Busy(Busy),
    /// 做完了（成功或失败），显示一会儿就消失。
    Done(Done),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Busy {
    /// 在做什么：「正在安装」「正在传进安卓」……
    pub doing: &'static str,
    /// 是安装包（否则是传进安卓的普通文件）。
    pub package: bool,
    pub name: String,
    pub size: u64,
    /// 做了多少（0 到 1）；`None` 是说不准还要多久（等安卓启动完、安卓在处理安装包）。
    pub fraction: Option<f32>,
    /// 后面还排着几个文件。
    pub queued: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Done {
    pub ok: bool,
    /// 一句话的结果：「已安装」「没装上」「3 个文件都处理好了」……
    pub headline: String,
    /// 是哪个文件（一批的汇总时为空）。
    pub name: String,
    /// 补充：用时、失败的原因。
    pub note: String,
}

impl Status {
    /// 一行字的说法（标题栏、日志）。
    pub fn text(&self) -> String {
        match self {
            Status::Busy(b) => {
                let progress = b.fraction.map_or_else(|| "…".to_string(), |f| format!(" {}%", percent(f)));
                let q = b.queued;
                let queued = match q {
                    0 => String::new(),
                    _ => t!(format!("（后面还有 {q} 个）"), format!(" ({q} more queued)")),
                };
                let size = human_size(b.size);
                t!(
                    format!("{} {}（{size}）{progress}{queued}", b.doing, b.name),
                    format!("{} {} ({size}){progress}{queued}", b.doing, b.name)
                )
            }
            Status::Done(d) => {
                let mut text = d.headline.clone();
                if !d.name.is_empty() {
                    text = format!("{text} {}", d.name);
                }
                match (d.note.is_empty(), d.ok) {
                    (true, _) => text,
                    (false, true) => t!(format!("{text}（{}）", d.note), format!("{text} ({})", d.note)),
                    (false, false) => t!(format!("{text}：{}", d.note), format!("{text}: {}", d.note)),
                }
            }
        }
    }
}

/// 0 到 1 换成整数百分比（不到 100% 时不显示 100）。
pub fn percent(fraction: f32) -> u32 {
    ((fraction.clamp(0.0, 1.0) * 100.0) as u32).min(if fraction < 1.0 { 99 } else { 100 })
}

/// 见模块说明。丢掉时后台线程做完手上的这个文件后退出。
pub struct Dropper {
    /// 后台线程没建起来时是 `None`。
    tx: Option<mpsc::Sender<PathBuf>>,
    pending: Arc<AtomicUsize>,
    /// 和后台线程共用：线程没建起来、已经退出时，拖进来的文件在这里直接报失败。
    report: Report,
}

/// 窗口给的报告函数。加锁是为了能在窗口线程和后台线程之间共用（报告函数本身不一定能跨线程共享）。
type Report = Arc<std::sync::Mutex<Box<dyn Fn(Status) + Send>>>;

impl Dropper {
    pub fn start(adb: SocketAddr, report: impl Fn(Status) + Send + 'static) -> Dropper {
        Self::start_with(report, move |rx, reporter| Worker { addr: adb, adb: None, reporter }.run(rx))
    }

    /// `work` 在后台线程里处理拖进来的文件（测试时换成假的）。
    fn start_with(
        report: impl Fn(Status) + Send + 'static,
        work: impl FnOnce(mpsc::Receiver<PathBuf>, Reporter) + Send + 'static,
    ) -> Dropper {
        let (tx, rx) = mpsc::channel();
        let pending = Arc::new(AtomicUsize::new(0));
        let report: Report = Arc::new(std::sync::Mutex::new(Box::new(report)));
        let reporter = Reporter { pending: pending.clone(), report: report.clone() };
        let spawned = std::thread::Builder::new().name("drop".into()).spawn(move || work(rx, reporter));
        let tx = match spawned {
            Ok(_) => Some(tx),
            Err(e) => {
                log::error!("拖入文件的后台线程没建起来：{e}");
                None
            }
        };
        Dropper { tx, pending, report }
    }

    /// 交给后台线程。交不出去（线程没建起来、已经退出）时马上报一个失败，不让拖进来的文件没有下文。
    pub fn drop_file(&self, path: PathBuf) {
        self.pending.fetch_add(1, Ordering::AcqRel);
        let Some(path) = (match &self.tx {
            Some(tx) => tx.send(path).err().map(|e| e.0),
            None => Some(path),
        }) else {
            return;
        };
        self.pending.fetch_sub(1, Ordering::AcqRel);
        log::error!("拖入的 {}：后台线程不在了，没处理", path.display());
        // 只给文件名：卡片可能被截图分享出去，不带电脑上的目录。
        let done = Done {
            ok: false,
            headline: t!("没处理", "Not handled").into(),
            name: file_name(&path),
            note: t!(
                "处理拖入文件的后台线程不在了，重新打开播放器再试（详情在 player.log）",
                "the background worker for dropped files isn't running; reopen the player and try again (details in player.log)"
            )
            .into(),
        };
        call(&self.report, Status::Done(done));
    }
}

fn call(report: &Report, status: Status) {
    // 报告函数 panic 过也照样用：里面只是往窗口发个事件。
    let report = report.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    report(status);
}

struct Worker {
    addr: SocketAddr,
    adb: Option<Adb>,
    reporter: Reporter,
}

/// 往窗口报进度。
struct Reporter {
    /// 还没做完的文件数（包括手上这个）。
    pending: Arc<AtomicUsize>,
    report: Report,
}

impl Reporter {
    fn busy(&self, doing: &'static str, package: bool, name: &str, size: u64, fraction: Option<f32>) {
        let queued = self.pending.load(Ordering::Acquire).saturating_sub(1);
        self.report(Status::Busy(Busy { doing, package, name: name.to_string(), size, fraction, queued }));
    }

    fn report(&self, status: Status) {
        call(&self.report, status);
    }
}

/// 一批（连着拖进来、中间没断过）文件的结果，批里不止一个时最后汇总一次。
#[derive(Default)]
struct Batch {
    done: usize,
    failed: Vec<String>,
}

fn seconds(started: Instant) -> String {
    let secs = started.elapsed().as_secs_f64();
    t!(format!("用时 {secs:.1} 秒"), format!("took {secs:.1} s"))
}

impl Worker {
    fn run(mut self, rx: mpsc::Receiver<PathBuf>) {
        let mut batch = Batch::default();
        while let Ok(path) = rx.recv() {
            let name = file_name(&path);
            let done = self.handle(&path, &name);
            let left = self.reporter.pending.fetch_sub(1, Ordering::AcqRel) - 1;
            batch.done += 1;
            if !done.ok {
                log::warn!("拖入的 {}：{}", path.display(), done.note);
                batch.failed.push(t!(format!("{name}：{}", done.note), format!("{name}: {}", done.note)));
            }
            if left > 0 {
                // 下一个文件马上会报它自己的进度。
                continue;
            }
            let summary = match (batch.done, batch.failed.len()) {
                (1, _) => done,
                (n, 0) => Done {
                    ok: true,
                    headline: t!(format!("{n} 个文件都处理好了"), format!("All {n} files done")),
                    ..Done::default()
                },
                (n, failed) => Done {
                    ok: false,
                    headline: t!(format!("{n} 个文件，{failed} 个没成功"), format!("{failed} of {n} files failed")),
                    note: batch.failed.join(t!("；", "; ")),
                    ..Done::default()
                },
            };
            self.reporter.report(Status::Done(summary));
            batch = Batch::default();
        }
    }

    fn handle(&mut self, path: &Path, name: &str) -> Done {
        let action = action_for(path);
        let headline = match &action {
            Action::Install => t!("没装上", "Not installed"),
            Action::Push { .. } => t!("没放进去", "Not copied"),
            Action::Unsupported(_) => t!("处理不了", "Can't handle"),
        };
        match self.try_handle(path, name, action) {
            Ok(done) => done,
            Err(why) => Done { ok: false, headline: headline.into(), name: name.into(), note: why },
        }
    }

    fn try_handle(&mut self, path: &Path, name: &str, action: Action) -> Result<Done, String> {
        if let Action::Unsupported(why) = action {
            return Err(why);
        }
        let mut file =
            std::fs::File::open(path).map_err(|e| t!(format!("打不开：{e}"), format!("can't open it: {e}")))?;
        let meta = file.metadata().map_err(|e| t!(format!("读不了：{e}"), format!("can't read it: {e}")))?;
        let size = meta.len();
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs() as u32);
        self.connect(name, size, action == Action::Install)?;
        let result = match action {
            Action::Install => self.install(path, size, name),
            Action::Push { dir, replace } => self.push(&mut file, size, mtime, name, &dir, replace),
            Action::Unsupported(_) => unreachable!(),
        };
        if !result.as_ref().is_ok_and(|done| done.ok) {
            // 连接可能已经坏了（比如虚拟机重启），下一个文件重新连。
            self.adb = None;
        }
        result
    }

    /// 连上 adb，并且等到安卓启动完成。
    fn connect(&mut self, name: &str, size: u64, package: bool) -> Result<(), String> {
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
                let secs = BOOT_WAIT.as_secs();
                return Err(t!(
                    format!("等了 {secs} 秒安卓还没启动完"),
                    format!("Android still hadn't finished starting after {secs} s")
                ));
            }
            if !told {
                let doing = t!("等安卓启动完再处理", "Waiting for Android to finish starting:");
                self.reporter.busy(doing, package, name, size, None);
                told = true;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    fn install(&self, path: &Path, size: u64, name: &str) -> Result<Done, String> {
        let adb = self.adb.as_ref().expect("connect 之后才调用");
        let reporter = &self.reporter;
        reporter.busy(installing(), true, name, size, Some(0.0));
        let started = Instant::now();
        let mut last = Instant::now();
        let mut finishing = false;
        let mut progress = |done: u64, total: u64| {
            if total == 0 || finishing {
                return;
            }
            if done >= total {
                // 传完了，安卓还要校验、解压、优化一会儿（大游戏几秒），这段时间说不准进度。
                finishing = true;
                reporter.busy(t!("正在完成安装", "Finishing install of"), true, name, size, None);
            } else if last.elapsed() >= PROGRESS_EVERY {
                last = Instant::now();
                reporter.busy(installing(), true, name, size, Some(done as f32 / total as f32));
            }
        };
        let installed = match package::install_file(adb, path, INSTALL_OPTIONS, &mut progress) {
            Ok(installed) => installed,
            // 应用装上了，只是数据包没放全：不能说「没装上」，要说清楚再拖一次会补上。
            Err(peregrine_adb::Error::ObbIncomplete { placed, total, file, cause }) => {
                return Ok(Done {
                    ok: false,
                    headline: t!("已安装，但数据包没放全", "Installed, but game data incomplete").into(),
                    name: name.into(),
                    note: t!(
                        format!("{placed} / {total} 个放好了，{file} 没放好（{cause}）。再拖一次同一个文件会补上，已经放好的不再传"),
                        format!(
                            "{placed} of {total} in place, {file} failed ({cause}). Drop the same file again to finish; \
                             what's already in place won't be copied again"
                        )
                    ),
                })
            }
            Err(peregrine_adb::Error::InstallFailed(reply)) => return Err(explain_install_failure(&reply)),
            Err(other) => return Err(other.to_string()),
        };
        let obbs = match (installed.obbs, installed.reused) {
            (0, _) => String::new(),
            (n, 0) => t!(format!("，{n} 个数据包已放好"), format!(", {n} data packs in place")),
            (n, r) => t!(
                format!("，{n} 个数据包已放好（{r} 个本来就在，没再传）"),
                format!(", {n} data packs in place ({r} were already there)")
            ),
        };
        Ok(Done {
            ok: true,
            headline: t!("已安装", "Installed").into(),
            name: name.into(),
            note: format!("{}{obbs}", seconds(started)),
        })
    }

    fn push(
        &self,
        file: &mut std::fs::File,
        size: u64,
        mtime: u32,
        name: &str,
        dir: &str,
        replace: bool,
    ) -> Result<Done, String> {
        let adb = self.adb.as_ref().expect("connect 之后才调用");
        // 同名文件已经在了就另起一个名字（照桌面系统的习惯加「 (1)」），不覆盖安卓里已有的东西；
        // 要覆盖的（游戏数据包）就用原名。
        let name_script = if replace { format!("echo {}", quote(name)) } else { free_name_script(name) };
        let probe = format!("mkdir -p {dir} && cd {dir} && {name_script}", dir = quote(dir));
        let output = adb.shell(&probe).map_err(|e| e.to_string())?;
        let target = output.stdout_text().trim().to_string();
        if output.exit_code.is_some_and(|code| code != 0) || target.is_empty() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let why = if stderr.is_empty() { String::new() } else { t!(format!("：{stderr}"), format!(": {stderr}")) };
            return Err(t!(format!("在安卓的 {dir} 里建不了文件{why}"), format!("Can't create files in {dir} in Android{why}")));
        }
        let started = Instant::now();
        let mut reader = Progress::new(file, size, name, &self.reporter);
        adb.push(&mut reader, &format!("{dir}/{target}"), 0o644, mtime).map_err(|e| e.to_string())?;
        let headline = if dir == DOWNLOADS {
            t!("已放进安卓的「下载」", "Copied into Android's Download folder:").to_string()
        } else {
            let dir = dir.trim_start_matches("/sdcard/");
            t!(format!("已放进 {dir}"), format!("Copied into {dir}:"))
        };
        Ok(Done { ok: true, headline, name: target, note: seconds(started) })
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

fn installing() -> &'static str {
    t!("正在安装", "Installing")
}

/// 包成安卓的 shell 不会再拆分、展开的一个参数。
fn quote(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', r"'\''"))
}

/// `pm install` 的失败原因换成用户看得懂的话；认不出来的原样给出。
fn explain_install_failure(reply: &str) -> String {
    const KNOWN: &[(&str, &str, &str)] = &[
        (
            "INSTALL_FAILED_NO_MATCHING_ABIS",
            "这个应用没有 64 位 ARM 的版本（只有 32 位或 x86 的），这个安卓镜像跑不了",
            "This app has no 64-bit ARM version (only 32-bit or x86), which this Android image can't run",
        ),
        ("INSTALL_FAILED_INSUFFICIENT_STORAGE", "安卓里的存储空间不够", "Not enough storage in Android"),
        (
            "INSTALL_FAILED_UPDATE_INCOMPATIBLE",
            "已经装了一个签名不同的同名应用，先把它卸载",
            "An app with the same name but a different signature is installed; uninstall it first",
        ),
        ("INSTALL_FAILED_VERSION_DOWNGRADE", "已经装了更新的版本", "A newer version is already installed"),
        ("INSTALL_FAILED_OLDER_SDK", "这个应用要求更新的安卓版本", "This app needs a newer Android version"),
        (
            "INSTALL_FAILED_MISSING_SPLIT",
            "这个应用拆成了好几个安装包，只拖进来一个装不了：请拖整个 .xapk / .apks",
            "This app comes in several packages and one alone can't be installed: drop the whole .xapk / .apks",
        ),
        ("INSTALL_PARSE_FAILED_NO_CERTIFICATES", "安装包没有签名", "The package isn't signed"),
        ("INSTALL_PARSE_FAILED_NOT_APK", "不是有效的安装包", "Not a valid app package"),
        ("INSTALL_FAILED_INVALID_APK", "不是有效的安装包", "Not a valid app package"),
        ("INSTALL_PARSE_FAILED", "安装包解析不了，可能已经损坏", "The package can't be read; it may be damaged"),
    ];
    KNOWN
        .iter()
        .find(|(code, _, _)| reply.contains(code))
        .map_or_else(|| reply.to_string(), |(_, zh, en)| t!(*zh, *en).to_string())
}

pub fn human_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    let b = bytes as f64;
    if b >= KIB * KIB * KIB {
        format!("{:.1} GiB", b / (KIB * KIB * KIB))
    } else if b >= KIB * KIB {
        format!("{:.1} MiB", b / (KIB * KIB))
    } else if b >= KIB {
        format!("{:.0} KiB", b / KIB)
    } else {
        t!(format!("{bytes} 字节"), format!("{bytes} bytes"))
    }
}

/// 读文件的同时报进度。
struct Progress<'a> {
    inner: &'a mut std::fs::File,
    done: u64,
    total: u64,
    name: &'a str,
    reporter: &'a Reporter,
    last: Instant,
}

impl<'a> Progress<'a> {
    fn doing() -> &'static str {
        t!("正在传进安卓", "Copying into Android:")
    }

    fn new(inner: &'a mut std::fs::File, total: u64, name: &'a str, reporter: &'a Reporter) -> Progress<'a> {
        reporter.busy(Self::doing(), false, name, total, Some(0.0));
        Progress { inner, done: 0, total, name, reporter, last: Instant::now() }
    }
}

impl Read for Progress<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.done += n as u64;
        if self.last.elapsed() >= PROGRESS_EVERY && self.total > 0 {
            self.last = Instant::now();
            let fraction = self.done as f32 / self.total as f32;
            self.reporter.busy(Self::doing(), false, self.name, self.total, Some(fraction));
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
        for bundle in ["/x/game.xapk", "/x/backup.APKS", "/x/app.apkm"] {
            assert_eq!(action_for(Path::new(bundle)), Action::Install, "{bundle}");
        }
        let obb_dir = Action::Push { dir: "/sdcard/Android/obb/com.example.game".into(), replace: true };
        assert_eq!(action_for(Path::new("/x/main.1042.com.example.game.obb")), obb_dir);
        assert_eq!(action_for(Path::new("/x/patch.7.com.example.game.obb")), obb_dir);
        // 不是游戏数据包命名规则的 obb、普通文件：都放进下载目录，不覆盖同名的。
        let downloads = Action::Push { dir: DOWNLOADS.into(), replace: false };
        assert_eq!(action_for(Path::new("/x/data.obb")), downloads);
        assert_eq!(action_for(Path::new("/x/main.v1.com.example.obb")), downloads);
        assert_eq!(action_for(Path::new("/x/照片 1.png")), downloads);
        assert!(matches!(action_for(&std::env::temp_dir()), Action::Unsupported(_)));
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
    fn long_names_keep_both_ends() {
        assert_eq!(shorten("short.apk", 20), "short.apk");
        let long = "com.HoYoverse.Nap_3.4.0-388_1arch_3feat_549912ee8b8e8f5e283fdb3bbd4d2871_apkmirror.com.apkm";
        let short = shorten(long, 30);
        assert_eq!(short.chars().count(), 30);
        assert!(short.starts_with("com.HoYoverse.Nap_3") && short.ends_with("r.com.apkm"), "{short}");
        assert_eq!(shorten("绝区零国际服安装包最新版本", 7), "绝区零国…版本");
    }

    #[test]
    fn every_drop_gets_an_outcome_even_when_the_worker_is_gone() {
        // 后台线程一启动就退出（相当于线程没了）：之后每个拖进来的文件都马上有失败的结果，计数归零。
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = seen.clone();
        let (ready_tx, ready_rx) = mpsc::channel();
        let dropper = Dropper::start_with(
            move |status| sink.lock().unwrap().push(status),
            move |rx, _reporter| {
                drop(rx);
                ready_tx.send(()).unwrap();
            },
        );
        ready_rx.recv().unwrap();
        dropper.drop_file(PathBuf::from("/某个用户/的目录/game.apk"));
        dropper.drop_file(PathBuf::from("/某个用户/的目录/照片.png"));
        assert_eq!(dropper.pending.load(Ordering::Acquire), 0);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        for (status, name) in seen.iter().zip(["game.apk", "照片.png"]) {
            let Status::Done(done) = status else { panic!("应该是结果：{status:?}") };
            assert!(!done.ok);
            assert_eq!(done.name, name);
            // 卡片上不出现电脑上的目录。
            assert!(!status.text().contains("某个用户"), "{}", status.text());
        }

        // 线程根本没建起来时也一样（tx 是 None）。
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = seen.clone();
        let report: Report = Arc::new(std::sync::Mutex::new(Box::new(move |s| sink.lock().unwrap().push(s))));
        let dropper = Dropper { tx: None, pending: Arc::new(AtomicUsize::new(0)), report };
        dropper.drop_file(PathBuf::from("a.txt"));
        assert_eq!(dropper.pending.load(Ordering::Acquire), 0);
        assert!(matches!(&seen.lock().unwrap()[..], [Status::Done(Done { ok: false, .. })]));
    }

    #[test]
    fn hints_say_what_letting_go_does() {
        let apk = PathBuf::from("/没有这个目录/game.apk");
        let photo = PathBuf::from("/没有这个目录/照片.png");
        let one = hint(std::slice::from_ref(&apk), true).unwrap();
        assert_eq!(
            (one.kind, one.headline.as_str(), one.detail.as_str()),
            (HintKind::Install, "松开鼠标安装", "game.apk")
        );
        assert_eq!(hint(&[], true), None);
        assert_eq!(hint(std::slice::from_ref(&apk), false).unwrap().kind, HintKind::Refuse);
        let both = hint(&[apk, photo, std::env::temp_dir()], true).unwrap();
        assert_eq!(both.headline, "松开鼠标处理这 3 个");
        assert_eq!(both.detail, "1 个安装包直接安装，1 个文件放进安卓，1 个处理不了，会跳过");
    }

    #[test]
    fn status_reads_as_one_line() {
        let busy = Status::Busy(Busy {
            doing: "正在安装",
            package: true,
            name: "a.apk".into(),
            size: 2 << 20,
            fraction: Some(0.999),
            queued: 1,
        });
        assert_eq!(busy.text(), "正在安装 a.apk（2.0 MiB） 99%（后面还有 1 个）");
        let failed =
            Status::Done(Done { ok: false, headline: "没装上".into(), name: "a.apk".into(), note: "坏了".into() });
        assert_eq!(failed.text(), "没装上 a.apk：坏了");
        let ok = Status::Done(Done {
            ok: true,
            headline: "已安装".into(),
            name: "a.apk".into(),
            note: "用时 1.0 秒".into(),
        });
        assert_eq!(ok.text(), "已安装 a.apk（用时 1.0 秒）");
    }

    #[test]
    fn sizes_read_naturally() {
        assert_eq!(human_size(512), "512 字节");
        assert_eq!(human_size(7_447_648), "7.1 MiB");
        assert_eq!(human_size(3 << 30), "3.0 GiB");
    }
}
