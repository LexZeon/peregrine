//! 操作一台正在运行的安卓：截图、点击、按键走控制通道（直接进虚拟设备），
//! shell、装包、传文件走内置的 adb 客户端。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand};
use peregrine_adb::{Adb, ShellChunk};
use peregrine_runtime::control::{Client, Key, KeyAction, Request, RunInfo};
use peregrine_runtime::ime::TypeError;
use peregrine_runtime::location;

#[derive(Args)]
pub struct Target {
    /// 哪台安卓：实例名（~/.peregrine/instances 下的，见 peregrine instance list）或数据目录的路径；
    /// 默认 default
    #[arg(short, long, env = "PEREGRINE_INSTANCE", global = true)]
    instance: Option<PathBuf>,
}

impl Target {
    #[cfg(test)]
    pub(crate) fn at(dir: PathBuf) -> Target {
        Target { instance: Some(dir) }
    }

    /// 这次操作的是哪台虚拟机（它的数据目录）。
    pub fn dir(&self) -> Result<PathBuf> {
        match &self.instance {
            Some(given) => Ok(peregrine_runtime::instances::resolve(given)),
            None => peregrine_runtime::paths::default_instance_dir()
                .context("找不到主目录，请用 --instance（或环境变量 PEREGRINE_INSTANCE）指明虚拟机的数据目录"),
        }
    }

    fn info(&self) -> Result<RunInfo> {
        let dir = self.dir()?;
        RunInfo::read(&dir).with_context(|| format!("{} 里没有正在运行的虚拟机（先用 peregrine boot 启动）", dir.display()))
    }

    pub(crate) fn control(&self) -> Result<Client> {
        let info = self.info()?;
        Client::connect(&info).with_context(|| format!("连不上虚拟机的控制通道 {}（它可能已经退出）", info.control))
    }

    pub(crate) fn adb(&self, timeout: Duration) -> Result<Adb> {
        let info = self.info()?;
        let addr = info.adb.context("这台虚拟机启动时没有开 adb")?;
        Adb::connect_tcp(addr, timeout).with_context(|| format!("连不上 adb {addr}（安卓可能还没启动完，可以先 peregrine wait-boot）"))
    }
}

#[derive(Subcommand)]
pub enum Ctl {
    /// 虚拟机的基本信息（屏幕大小、adb 地址……）
    Info,
    /// 把当前画面存成 PNG（直接读显存，不经过安卓）
    Screenshot { out: PathBuf },
    /// 录屏成 MP4（画面和声音；用 Mac 的硬件编码器，不经过安卓）。默认录到按 Ctrl-C 为止
    Record {
        /// 存成哪个文件（.mp4）。和 --stop 一起用时不用给
        out: Option<PathBuf>,
        /// 录多少秒后自己停
        #[arg(long)]
        secs: Option<f64>,
        /// 开始录就返回，之后用 `record --stop` 停
        #[arg(long)]
        detach: bool,
        /// 停掉正在录的那一段
        #[arg(long, conflicts_with_all = ["secs", "detach"])]
        stop: bool,
        /// 安卓转了几个 90°（0..3）；不给就问安卓
        #[arg(long)]
        rotation: Option<u8>,
    },
    /// 定位模拟：让安卓里的 GPS 报这个位置（存在实例里，下次开机接着用）。不给参数时显示现在的位置
    Location {
        /// 「纬度,经度」（地图上复制来的那种）或者纬度、经度两个数，比如 31.2304,121.4737
        #[arg(allow_negative_numbers = true, num_args = 0..=2, value_name = "纬度,经度")]
        point: Vec<String>,
        /// 海拔，米
        #[arg(long, default_value_t = 0.0, allow_negative_numbers = true)]
        alt: f64,
        /// 沿路线走：几个「纬度,经度」，从第一个走到最后一个
        #[arg(long, num_args = 2.., value_name = "纬度,经度", allow_negative_numbers = true, conflicts_with = "point")]
        route: Vec<String>,
        /// 沿 GPX 文件里的轨迹（或路线、航点）走
        #[arg(long, conflicts_with_all = ["point", "route"])]
        gpx: Option<PathBuf>,
        /// 走多快，千米每小时（步行 5、跑步 10、骑车 15、开车 60）
        #[arg(long, default_value_t = location::DEFAULT_SPEED_KMH)]
        speed: f64,
        /// 走完回到起点接着绕
        #[arg(long = "loop")]
        looped: bool,
        /// 停在路线上现在走到的地方
        #[arg(long, conflicts_with_all = ["point", "route", "gpx"])]
        stop: bool,
    },
    /// 点一下屏幕
    Tap {
        x: u32,
        y: u32,
        /// 按住多少毫秒
        #[arg(long, default_value_t = 60)]
        ms: u64,
    },
    /// 从一点滑到另一点
    Swipe {
        x1: u32,
        y1: u32,
        x2: u32,
        y2: u32,
        /// 全程多少毫秒
        #[arg(long, default_value_t = 300)]
        ms: u64,
    },
    /// 按一个键：home、back、menu、power、volume_up、volume_down、app_switch，或 Linux 按键编码
    Key { key: String },
    /// 往当前有焦点的输入框里打字，中文等任何语言都行（先点一下输入框）
    Type { text: String },
    /// 显示安卓剪贴板里的文字；给了文字就把安卓的剪贴板设成它
    Clipboard { text: Option<String> },
    /// 停掉虚拟机：先让安卓把数据写到磁盘，再断电（一般不到一秒）
    Stop {
        /// 直接拔电源，不等安卓落盘（刚写的数据可能丢）
        #[arg(long)]
        force: bool,
    },
    /// 等安卓启动完成：桌面可用，网络也通了
    WaitBoot {
        /// 最多等多少秒
        #[arg(long, default_value_t = 180)]
        timeout: u64,
        /// 桌面可用就返回，不等联网（联网比桌面晚大约 4 秒）
        #[arg(long)]
        no_network: bool,
    },
    /// 在安卓里执行一条 shell 命令
    Shell {
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// 安装一个 APK，或者分包（.xapk / .apks / .apkm，里面的 OBB 数据包一起放好）
    Install {
        apk: PathBuf,
        /// 覆盖安装
        #[arg(short = 'r', long)]
        replace: bool,
        /// 授予清单里声明的全部运行时权限
        #[arg(short = 'g', long)]
        grant: bool,
    },
    /// 把本机的文件传到安卓里
    Push { local: PathBuf, remote: String },
    /// 把安卓里的文件取回本机（本机路径是已有的文件夹时放进去；取回失败时本机原来的同名文件不动）
    Pull { remote: String, local: PathBuf },
}

/// 安卓现在转了几个 90°：问窗口管理器（`mCurrentRotation=ROTATION_90` 这样的一行）。问不到就当没转。
pub(crate) fn android_rotation(target: &Target) -> u8 {
    let Ok(adb) = target.adb(Duration::from_secs(3)) else { return 0 };
    let Ok(out) = adb.shell("dumpsys window displays 2>/dev/null | grep -m1 mCurrentRotation") else { return 0 };
    parse_rotation(&out.stdout_text())
}

fn parse_rotation(text: &str) -> u8 {
    let Some(at) = text.find("mCurrentRotation=") else { return 0 };
    let value = &text[at + "mCurrentRotation=".len()..];
    let value = value.split(|c: char| c.is_whitespace()).next().unwrap_or("");
    match value.trim_start_matches("ROTATION_") {
        "1" | "90" => 1,
        "2" | "180" => 2,
        "3" | "270" => 3,
        _ => 0,
    }
}

/// 打印定位状态（`info` 的 `location`）。
fn print_location(status: &serde_json::Value) {
    if status.is_null() {
        println!("还没设过位置：安卓里的 GPS 报的是镜像自带的假位置（美国山景城）。设一个：peregrine location 31.2304,121.4737");
        return;
    }
    let f = |k: &str| status[k].as_f64().unwrap_or(0.0);
    println!("纬度 {:.6}，经度 {:.6}，海拔 {:.0} 米", f("lat"), f("lon"), f("alt"));
    if status["moving"].as_bool() == Some(true) {
        let left = status["remaining_m"].as_f64().map_or_else(|| "绕圈走".to_string(), |m| format!("还剩 {:.0} 米", m));
        println!("正沿路线走：{:.1} 千米每小时，朝 {:.0}°，{left}（停下：peregrine location --stop）", f("speed_kmh"), f("bearing"));
    }
    match status["asked_secs_ago"].as_f64() {
        Some(s) if s < 3.0 => println!("安卓里有应用正在用定位"),
        _ => println!("安卓里现在没有应用在用定位；打开地图、游戏这类要位置的应用时就会拿到这个位置"),
    }
}

fn record(target: &Target, out: Option<PathBuf>, secs: Option<f64>, detach: bool, stop: bool, rotation: Option<u8>) -> Result<()> {
    let stop_and_report = |client: &mut Client| -> Result<()> {
        let reply = client.call(&Request::RecordStop)?;
        let j = &reply.json;
        println!(
            "{}（{:.1} 秒，{} 帧，{:.1} MB{}）",
            j["file"].as_str().unwrap_or("?"),
            j["seconds"].as_f64().unwrap_or(0.0),
            j["frames"].as_u64().unwrap_or(0),
            j["size"].as_u64().unwrap_or(0) as f64 / 1e6,
            if j["audio"].as_bool() == Some(true) { "，有声音" } else { "，没有声音（虚拟机启动时没开声卡：boot 加 --audio silent）" }
        );
        Ok(())
    };
    if stop {
        return stop_and_report(&mut target.control()?);
    }
    let out = out.context("要给录屏文件的路径，比如 peregrine record out.mp4")?;
    let out = std::path::absolute(&out).with_context(|| format!("解析 {}", out.display()))?;
    let rotation = rotation.unwrap_or_else(|| android_rotation(target)) & 3;
    let mut client = target.control()?;
    client.call(&Request::Record { file: out.to_string_lossy().into_owned(), rotation })?;
    if detach {
        println!("开始录屏：{}（停的时候运行 peregrine record --stop）", out.display());
        return Ok(());
    }
    let (tx, rx) = std::sync::mpsc::channel();
    // Ctrl-C 只是让这里停下来去收尾，不杀掉进程：文件要写完才能打开。
    let _ = ctrlc::set_handler(move || {
        let _ = tx.send(());
    });
    match secs {
        Some(secs) => {
            eprintln!("录屏中，{secs} 秒后停（Ctrl-C 提前停）……");
            let _ = rx.recv_timeout(Duration::from_secs_f64(secs.max(0.0)));
        }
        None => {
            eprintln!("录屏中，按 Ctrl-C 停……");
            let _ = rx.recv();
        }
    }
    stop_and_report(&mut client)
}

/// 把一帧 `bgra8` 像素存成 PNG。
pub fn save_png(path: &Path, width: u32, height: u32, bgra: &[u8]) -> Result<()> {
    let png = encode_png(width, height, bgra)?;
    std::fs::write(path, png).with_context(|| format!("写 {}", path.display()))
}

/// 把一帧 `bgra8` 像素编码成 PNG。
pub fn encode_png(width: u32, height: u32, bgra: &[u8]) -> Result<Vec<u8>> {
    if width == 0 || height == 0 {
        bail!("屏幕还没点亮，没有画面");
    }
    let mut out = Vec::with_capacity(bgra.len() / 8);
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    // 截图常常是给程序看的，存得快比文件小要紧。
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header()?;
    let mut rgb = Vec::with_capacity(bgra.len() / 4 * 3);
    for pixel in bgra.chunks_exact(4) {
        rgb.extend_from_slice(&[pixel[2], pixel[1], pixel[0]]);
    }
    writer.write_image_data(&rgb)?;
    writer.finish()?;
    Ok(out)
}

/// 停掉虚拟机，并等它的进程真的退出（之后马上再启动同一台不会撞上）。
pub(crate) fn stop(target: &Target, force: bool) -> Result<()> {
    use std::io::ErrorKind::{BrokenPipe, ConnectionAborted, ConnectionReset, UnexpectedEof};
    match target.control()?.call(&Request::Stop { force }) {
        Ok(_) => {}
        // 虚拟机一停进程就退出，应答可能来不及发回来（Windows 上表现为连接被重置）：都算成功。
        Err(e) if matches!(e.kind(), UnexpectedEof | ConnectionReset | ConnectionAborted | BrokenPipe) => {}
        Err(e) => return Err(e.into()),
    }
    let started = Instant::now();
    while state(target) != State::NotRunning && started.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

/// 这台安卓现在的状态。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum State {
    /// 没有虚拟机在跑（或者还没来得及把自己登记到实例目录里）。
    NotRunning,
    /// 虚拟机在跑，安卓还在开机。
    Booting,
    /// 安卓开机完成，开机整备（关锁屏……）也做完了：桌面可以用了，网络还没通。
    Booted,
    /// 网络也通了。
    Ready,
}

pub(crate) fn state(target: &Target) -> State {
    let Ok(mut control) = target.control() else { return State::NotRunning };
    match control.call(&Request::Info) {
        Ok(reply) if reply.json["ready"] == true => State::Ready,
        Ok(reply) if reply.json["booted"] == true => State::Booted,
        Ok(_) => State::Booting,
        Err(_) => State::NotRunning,
    }
}

pub fn run(target: Target, command: Ctl) -> Result<i32> {
    match command {
        Ctl::Info => {
            let reply = target.control()?.call(&Request::Info)?;
            println!("{}", serde_json::to_string_pretty(&reply.json)?);
        }
        Ctl::Screenshot { out } => {
            let started = Instant::now();
            let reply = target.control()?.call(&Request::Screenshot)?;
            let fetched = started.elapsed();
            let (width, height) = (reply.json["width"].as_u64().unwrap_or(0), reply.json["height"].as_u64().unwrap_or(0));
            save_png(&out, width as u32, height as u32, &reply.blob)?;
            log::info!("取帧 {:.1} ms，编码 {:.1} ms", fetched.as_secs_f64() * 1e3, (started.elapsed() - fetched).as_secs_f64() * 1e3);
            println!("{}（{width}x{height}）", out.display());
        }
        Ctl::Record { out, secs, detach, stop, rotation } => record(&target, out, secs, detach, stop, rotation)?,
        Ctl::Location { point, alt, route, gpx, speed, looped, stop } => {
            let mut client = target.control()?;
            let status = if stop {
                client.call(&Request::LocationStop)?.json
            } else if let Some(gpx) = gpx {
                let text = std::fs::read_to_string(&gpx).with_context(|| format!("读 {}", gpx.display()))?;
                let points = location::parse_gpx(&text).map_err(anyhow::Error::msg)?;
                let points = if points.len() == 1 { vec![points[0], points[0]] } else { points };
                client.call(&Request::LocationRoute { points, speed_kmh: speed, looped, alt })?.json
            } else if !route.is_empty() {
                let points = route.iter().map(|p| location::parse_point(p)).collect::<Result<Vec<_>, _>>().map_err(anyhow::Error::msg)?;
                client.call(&Request::LocationRoute { points, speed_kmh: speed, looped, alt })?.json
            } else if !point.is_empty() {
                let (lat, lon) = location::parse_point(&point.join(",")).map_err(anyhow::Error::msg)?;
                client.call(&Request::Location { lat, lon, alt })?.json
            } else {
                client.call(&Request::Info)?.json["location"].clone()
            };
            print_location(&status);
        }
        Ctl::Tap { x, y, ms } => {
            target.control()?.call(&Request::Tap { x, y, ms })?;
        }
        Ctl::Swipe { x1, y1, x2, y2, ms } => {
            target.control()?.call(&Request::Swipe { x1, y1, x2, y2, ms })?;
        }
        Ctl::Key { key } => {
            let key = key.parse::<u16>().map(Key::Code).unwrap_or(Key::Name(key));
            target.control()?.call(&Request::Key { key, action: KeyAction::Tap })?;
        }
        Ctl::Type { text } => type_text(&target, &text)?,
        Ctl::Clipboard { text } => match text {
            Some(text) => set_clipboard(&target, &text)?,
            None => println!("{}", clipboard(&target)?),
        },
        Ctl::Stop { force } => stop(&target, force)?,
        Ctl::WaitBoot { timeout, no_network } => return wait_boot(&target, Duration::from_secs(timeout), !no_network),
        Ctl::Shell { command } => {
            let adb = target.adb(Duration::from_secs(5))?;
            let (mut out, mut err) = (std::io::stdout().lock(), std::io::stderr().lock());
            let code = adb.shell_streaming(&command.join(" "), &mut |chunk| {
                let _ = match chunk {
                    ShellChunk::Stdout(data) => out.write_all(data).and_then(|()| out.flush()),
                    ShellChunk::Stderr(data) => err.write_all(data),
                };
            })?;
            return Ok(code.unwrap_or(0));
        }
        Ctl::Install { apk, replace, grant } => {
            let mut options = Vec::new();
            if replace {
                options.push("-r");
            }
            if grant {
                options.push("-g");
            }
            let started = Instant::now();
            let adb = target.adb(Duration::from_secs(5))?;
            let done = peregrine_adb::package::install_file(&adb, &apk, &options, &mut |_, _| {})?;
            println!(
                "已安装 {}（{}，{:.1} 秒）",
                apk.display(),
                describe_installed(&done),
                started.elapsed().as_secs_f64()
            );
        }
        Ctl::Push { local, remote } => {
            let mut file = std::fs::File::open(&local).with_context(|| format!("打开 {}", local.display()))?;
            let mtime = file
                .metadata()?
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs() as u32);
            let bytes = target.adb(Duration::from_secs(5))?.push(&mut file, &remote, 0o644, mtime)?;
            println!("{} → {remote}（{bytes} 字节）", local.display());
        }
        Ctl::Pull { remote, local } => {
            let (bytes, local) = pull_file(&target, &remote, &local)?;
            println!("{remote} → {}（{bytes} 字节）", local.display());
        }
    }
    Ok(0)
}

/// 往当前有焦点的输入框里打字：经安卓里的「用电脑的输入法」交给输入框，任何语言都行。
/// 用户在安卓里换成了别的输入法时，英文、数字和常见符号退回用安卓的 `input text` 打（它只会这些）。
pub(crate) fn type_text(target: &Target, text: &str) -> Result<()> {
    let adb = target.adb(Duration::from_secs(5))?;
    match peregrine_runtime::ime::type_text(&adb, text) {
        Ok(()) => Ok(()),
        Err(TypeError::NotActive) if text.chars().all(|c| c == ' ' || c.is_ascii_graphic()) => {
            // input text 把 %s 当空格；整段再用单引号包起来交给 shell。
            let escaped = text.replace('%', "%%").replace(' ', "%s").replace('\'', "'\\''");
            let output = adb.shell(&format!("input text '{escaped}'"))?;
            match output.exit_code {
                Some(0) | None => Ok(()),
                Some(code) => bail!("input text 失败（{code}）：{}", String::from_utf8_lossy(&output.stderr).trim()),
            }
        }
        Err(e) => Err(e.into()),
    }
}

/// 安卓剪贴板里的文字（经「用电脑的输入法」：安卓 10 起只有默认输入法能在后台读剪贴板）。
pub(crate) fn clipboard(target: &Target) -> Result<String> {
    Ok(peregrine_runtime::ime::clipboard(&target.adb(Duration::from_secs(5))?)?)
}

pub(crate) fn set_clipboard(target: &Target, text: &str) -> Result<()> {
    if text.len() > peregrine_runtime::ime::MAX_CLIP {
        bail!("文字太长：剪贴板最多放 {} 字节", peregrine_runtime::ime::MAX_CLIP);
    }
    Ok(peregrine_runtime::ime::set_clipboard(&target.adb(Duration::from_secs(5))?, text)?)
}

/// 等到安卓可以用了：开机完成，开机整备也做完了；`network` 为真时还要等网络通。
///
/// 可以紧跟在后台启动的 `peregrine boot` 后面调用：虚拟机还没来得及登记自己时接着等，
/// 不算错；但它出现过又没了（启动失败、被停掉），就不再等。
fn wait_boot(target: &Target, timeout: Duration, network: bool) -> Result<i32> {
    let started = Instant::now();
    let mut seen = false;
    let mut desktop = None;
    loop {
        let now = state(target);
        if matches!(now, State::Booted | State::Ready) && desktop.is_none() {
            desktop = Some(started.elapsed().as_secs_f64());
        }
        match now {
            State::Ready => {
                let total = started.elapsed().as_secs_f64();
                match desktop {
                    Some(desktop) if total - desktop > 0.3 => {
                        println!("安卓已启动完成（等了 {total:.1} 秒：桌面 {desktop:.1} 秒，联网又 {:.1} 秒）", total - desktop)
                    }
                    _ => println!("安卓已启动完成（等了 {total:.1} 秒）"),
                }
                return Ok(0);
            }
            State::Booted if !network => {
                println!("安卓桌面可用（等了 {:.1} 秒，没有等联网）", started.elapsed().as_secs_f64());
                return Ok(0);
            }
            State::Booting | State::Booted => seen = true,
            State::NotRunning if seen => bail!("虚拟机退出了，安卓没有启动完"),
            State::NotRunning => {}
        }
        if started.elapsed() >= timeout {
            if seen {
                eprintln!("等了 {} 秒安卓还没启动完", timeout.as_secs());
            } else {
                eprintln!("等了 {} 秒，{} 里一直没有虚拟机在运行（先用 peregrine boot 启动）", timeout.as_secs(), target.dir()?.display());
            }
            return Ok(1);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// 把安卓里的 `remote` 取回到本机的 `local`（`pull` 命令和 MCP 的 `pull_file` 共用）。`local` 是已有的目录时
/// 放进这个目录、用安卓里的文件名。取回失败时本机原来的同名文件不动。返回字节数和实际存到哪。
pub(crate) fn pull_file(target: &Target, remote: &str, local: &Path) -> Result<(u64, PathBuf)> {
    let local = if local.is_dir() {
        let name = remote.trim_end_matches('/').rsplit('/').next().unwrap_or_default();
        if name.is_empty() {
            bail!("{remote} 不是文件路径");
        }
        local.join(name)
    } else {
        local.to_path_buf()
    };
    let bytes = target
        .adb(Duration::from_secs(5))?
        .pull_to_file(remote, &local)
        .with_context(|| format!("取回 {remote} 到 {}", local.display()))?;
    Ok((bytes, local))
}

/// 「12.3 MiB」或「3 个 APK、1 个数据包，812.0 MiB」。
pub fn describe_installed(done: &peregrine_adb::package::Installed) -> String {
    let size = format!("{:.1} MiB", done.bytes as f64 / 1048576.0);
    match (done.apks, done.obbs) {
        (1, 0) => size,
        (apks, 0) => format!("{apks} 个 APK，{size}"),
        (apks, obbs) if done.reused == 0 => format!("{apks} 个 APK、{obbs} 个数据包，{size}"),
        (apks, obbs) => format!("{apks} 个 APK、{obbs} 个数据包（{} 个本来就放好了，没再传），{size}", done.reused),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn rotation_from_window_manager() {
        assert_eq!(super::parse_rotation("    mCurrentRotation=ROTATION_90 mLastOrientation=-1\n"), 1);
        assert_eq!(super::parse_rotation("mCurrentRotation=ROTATION_270"), 3);
        assert_eq!(super::parse_rotation("mCurrentRotation=ROTATION_0"), 0);
        assert_eq!(super::parse_rotation(""), 0);
    }
}
