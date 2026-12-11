//! 操作一台正在运行的安卓：截图、点击、按键走控制通道（直接进虚拟设备），
//! shell、装包、传文件走内置的 adb 客户端。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand};
use peregrine_adb::{Adb, ShellChunk};
use peregrine_runtime::control::{Client, Key, KeyAction, Request, RunInfo};

#[derive(Args)]
pub struct Target {
    /// 虚拟机的数据目录（用户数据、日志），一个目录就是一台虚拟机；
    /// 默认 ~/.peregrine/instances/default
    #[arg(short, long, env = "PEREGRINE_INSTANCE", global = true)]
    instance: Option<PathBuf>,
}

impl Target {
    /// 这次操作的是哪台虚拟机（它的数据目录）。
    pub fn dir(&self) -> Result<PathBuf> {
        match &self.instance {
            Some(dir) => Ok(dir.clone()),
            None => peregrine_runtime::paths::default_instance_dir()
                .context("找不到主目录，请用 --instance（或环境变量 PEREGRINE_INSTANCE）指明虚拟机的数据目录"),
        }
    }

    fn info(&self) -> Result<RunInfo> {
        let dir = self.dir()?;
        RunInfo::read(&dir).with_context(|| format!("{} 里没有正在运行的虚拟机（先用 peregrine boot 启动）", dir.display()))
    }

    fn control(&self) -> Result<Client> {
        let info = self.info()?;
        Client::connect(&info).with_context(|| format!("连不上虚拟机的控制通道 {}（它可能已经退出）", info.control))
    }

    fn adb(&self, timeout: Duration) -> Result<Adb> {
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
    /// 立刻停掉虚拟机（相当于拔电源；正常关机请用 shell reboot -p）
    Stop,
    /// 等安卓启动完成
    WaitBoot {
        /// 最多等多少秒
        #[arg(long, default_value_t = 180)]
        timeout: u64,
    },
    /// 在安卓里执行一条 shell 命令
    Shell {
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// 安装一个 APK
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
    /// 把安卓里的文件取回本机
    Pull { remote: String, local: PathBuf },
}

/// 把一帧 `bgra8` 像素存成 PNG。
pub fn save_png(path: &Path, width: u32, height: u32, bgra: &[u8]) -> Result<()> {
    if width == 0 || height == 0 {
        bail!("屏幕还没点亮，没有画面可存");
    }
    let file = std::fs::File::create(path).with_context(|| format!("创建 {}", path.display()))?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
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
    Ok(())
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
        Ctl::Stop => {
            // 虚拟机一停进程就退出，应答可能来不及发回来：连接断了也算成功。
            match target.control()?.call(&Request::Stop) {
                Err(e) if e.kind() != std::io::ErrorKind::UnexpectedEof => return Err(e.into()),
                _ => {}
            }
        }
        Ctl::WaitBoot { timeout } => return wait_boot(&target, Duration::from_secs(timeout)),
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
            let mut file = std::fs::File::open(&apk).with_context(|| format!("打开 {}", apk.display()))?;
            let size = file.metadata()?.len();
            let mut options = Vec::new();
            if replace {
                options.push("-r");
            }
            if grant {
                options.push("-g");
            }
            let started = Instant::now();
            target.adb(Duration::from_secs(5))?.install(&mut file, size, &options)?;
            println!("已安装 {}（{:.1} MiB，{:.1} 秒）", apk.display(), size as f64 / 1048576.0, started.elapsed().as_secs_f64());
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
            let mut file = std::fs::File::create(&local).with_context(|| format!("创建 {}", local.display()))?;
            let bytes = target.adb(Duration::from_secs(5))?.pull(&remote, &mut file)?;
            println!("{remote} → {}（{bytes} 字节）", local.display());
        }
    }
    Ok(0)
}

/// 反复问安卓 `sys.boot_completed`，直到它说启动完了。
fn wait_boot(target: &Target, timeout: Duration) -> Result<i32> {
    let started = Instant::now();
    loop {
        // 虚拟机没了就不用等了。
        target.control()?;
        let booted = target
            .adb(Duration::from_secs(2))
            .ok()
            .and_then(|adb| adb.shell("getprop sys.boot_completed").ok())
            .is_some_and(|output| output.stdout_text().trim() == "1");
        if booted {
            println!("安卓已启动完成（等了 {:.1} 秒）", started.elapsed().as_secs_f64());
            return Ok(0);
        }
        if started.elapsed() >= timeout {
            eprintln!("等了 {} 秒安卓还没启动完", timeout.as_secs());
            return Ok(1);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}
