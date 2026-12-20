//! 控制通道：正在运行的虚拟机对外开的一个本机端口，给命令行、agent 和测试脚本用。
//!
//! 截图直接取显卡的帧缓冲、触摸直接进 virtio 触摸屏，不绕 adb：
//! 一次截图是拷一块内存，一次点击是往队列里放几个事件，都在毫秒以内。
//!
//! 协议是一行一个 JSON：
//!
//! ```text
//! → {"token":"…","cmd":"tap","x":360,"y":900}
//! ← {"ok":true}
//! → {"token":"…","cmd":"screenshot"}
//! ← {"ok":true,"width":720,"height":1280,"format":"bgra8","bytes":3686400}
//! ← （紧跟 3686400 字节的像素）
//! ```
//!
//! 端口只监听本机回环。`token` 是启动时随机生成的，写在实例目录的 `run.json` 里（只有本人可读），
//! 这样同一台电脑上的其他用户连得上端口也发不了命令。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

const fn default_tap_ms() -> u64 {
    60
}

const fn default_swipe_ms() -> u64 {
    300
}

/// 一根手指在一帧里的变化。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Finger {
    /// 第几根手指，0..10。
    pub slot: usize,
    pub phase: Phase,
    #[serde(default)]
    pub x: u32,
    #[serde(default)]
    pub y: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Down,
    Move,
    Up,
}

/// 按键：名字（`home`、`back`、`menu`、`power`、`volume_up`、`volume_down`、`app_switch`）
/// 或者 Linux 的按键编码。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Key {
    Code(u16),
    Name(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyAction {
    /// 按一下再松开。
    #[default]
    Tap,
    Down,
    Up,
}

/// 传感器读数的改动；没给的保持原值。
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SensorPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acceleration: Option<[f32; 3]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gyroscope: Option<[f32; 3]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub magnetic: Option<[f32; 3]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proximity: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub light: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pressure: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub humidity: Option<f32>,
}

fn default_speed() -> f64 {
    crate::location::DEFAULT_SPEED_KMH
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    /// 屏幕大小、adb 地址、画面更新次数、陷出次数。
    Info,
    /// 当前画面。应答后面跟着原始像素（每像素 4 字节：蓝、绿、红、不用）。
    Screenshot,
    /// 点一下。`ms` 是按住多久。
    Tap {
        x: u32,
        y: u32,
        #[serde(default = "default_tap_ms")]
        ms: u64,
    },
    /// 从一点滑到另一点，`ms` 是全程用时。
    Swipe {
        x1: u32,
        y1: u32,
        x2: u32,
        y2: u32,
        #[serde(default = "default_swipe_ms")]
        ms: u64,
    },
    /// 一帧多点触控的变化，原样送进触摸屏（缩放、多指手势用）。
    Touch { fingers: Vec<Finger> },
    Key {
        key: Key,
        #[serde(default)]
        action: KeyAction,
    },
    Sensors(SensorPatch),
    /// 开始录屏，写到主机上的 `file`（MP4）。`rotation` 是安卓现在转了几个 90°（同 `Surface.ROTATION_*`），
    /// 记在视频里让播放器转正；不知道就给 0。
    Record {
        file: String,
        #[serde(default)]
        rotation: u8,
    },
    /// 停止录屏，写完文件。应答里有文件、秒数（`seconds`）、帧数（`frames`）、文件大小（`size`）、有没有声音（`audio`）。
    RecordStop,
    /// 定位模拟：停在 `lat`、`lon`（度）、海拔 `alt`（米）。应答是现在的定位状态（同 `info` 的 `location`）。
    Location {
        lat: f64,
        lon: f64,
        #[serde(default)]
        alt: f64,
    },
    /// 定位模拟：从第一个点开始按 `speed_kmh`（千米每小时，默认 5，步行）沿 `points`（`[[纬度, 经度], …]`）走，
    /// `loop` 时走回起点接着绕。走完停在终点。
    LocationRoute {
        points: Vec<(f64, f64)>,
        #[serde(default = "default_speed")]
        speed_kmh: f64,
        #[serde(default, rename = "loop")]
        looped: bool,
        #[serde(default)]
        alt: f64,
    },
    /// 定位模拟：停在路线上现在走到的地方。
    LocationStop,
    /// 停掉虚拟机。默认先让安卓把数据落盘；`force` 是直接拔电源。
    Stop {
        #[serde(default)]
        force: bool,
    },
}

#[derive(Serialize, Deserialize)]
struct Envelope {
    token: String,
    #[serde(flatten)]
    request: Request,
}

/// 一台正在运行的虚拟机留在实例目录里的名片。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunInfo {
    pub pid: u32,
    pub control: SocketAddr,
    pub token: String,
    /// adb 在主机上的地址。
    pub adb: Option<SocketAddr>,
}

impl RunInfo {
    pub fn path(instance_dir: &Path) -> PathBuf {
        instance_dir.join("run.json")
    }

    pub fn write(&self, instance_dir: &Path) -> std::io::Result<()> {
        let path = Self::path(instance_dir);
        let text = serde_json::to_string_pretty(self).expect("RunInfo 一定能序列化");
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        // 先删再建：文件已经存在时 mode 不生效。
        let _ = std::fs::remove_file(&path);
        options.open(&path)?.write_all(text.as_bytes())
    }

    pub fn read(instance_dir: &Path) -> std::io::Result<RunInfo> {
        let text = std::fs::read_to_string(Self::path(instance_dir))?;
        serde_json::from_str(&text).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
    }

    pub fn remove(instance_dir: &Path) {
        let _ = std::fs::remove_file(Self::path(instance_dir));
    }
}

/// 应答：一个 JSON 对象，截图时后面还带着像素。
#[derive(Debug)]
pub struct Reply {
    pub json: Value,
    pub blob: Vec<u8>,
}

/// 控制通道的客户端。
pub struct Client {
    reader: BufReader<TcpStream>,
    token: String,
}

impl Client {
    pub fn connect(info: &RunInfo) -> std::io::Result<Client> {
        let stream = TcpStream::connect_timeout(&info.control, Duration::from_secs(3))?;
        stream.set_nodelay(true)?;
        Ok(Client { reader: BufReader::new(stream), token: info.token.clone() })
    }

    /// 发一条命令并等应答。连接出问题和虚拟机那头拒绝命令都以 `io::Error` 返回：
    /// 调用方一般都是把原因原样报给用户。
    pub fn call(&mut self, request: &Request) -> std::io::Result<Reply> {
        let envelope = Envelope { token: self.token.clone(), request: request.clone() };
        let mut line = serde_json::to_string(&envelope).expect("请求一定能序列化");
        line.push('\n');
        self.reader.get_mut().write_all(line.as_bytes())?;

        let mut answer = String::new();
        if self.reader.read_line(&mut answer)? == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "虚拟机关闭了连接"));
        }
        let json: Value =
            serde_json::from_str(&answer).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        if json["ok"] != Value::Bool(true) {
            let message = json["error"].as_str().unwrap_or("未知错误").to_string();
            return Err(std::io::Error::other(message));
        }
        let mut blob = vec![0u8; json["bytes"].as_u64().unwrap_or(0) as usize];
        self.reader.read_exact(&mut blob)?;
        Ok(Reply { json, blob })
    }
}

#[cfg(target_arch = "aarch64")]
pub use server::{serve, Targets};

#[cfg(target_arch = "aarch64")]
mod server {
    use std::io::{BufRead, BufReader, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::{Arc, Mutex, Weak};
    use std::time::{Duration, Instant};

    use peregrine_vmm::display::Display;
    use peregrine_vmm::machine::Machine;
    use peregrine_vmm::virtio::input::{codes, Keyboard, TouchPhase, TouchPoint, TouchScreen};
    use serde_json::{json, Value};

    use super::{Envelope, Key, KeyAction, Phase, Request, RunInfo};
    use crate::sensors::Sensors;

    /// 手势用的那根手指：最后一个槽位，尽量不和键位映射占用的前几个撞上。
    const GESTURE_SLOT: usize = TouchScreen::SLOTS as usize - 1;
    /// 滑动时两次上报之间的间隔（约 120 Hz）。
    const SWIPE_STEP: Duration = Duration::from_millis(8);
    /// 一次手势最长多久，免得一条写错的命令把连接占住。
    const MAX_GESTURE_MS: u64 = 60_000;

    /// 控制通道要操作的那些东西。
    #[derive(Clone)]
    pub struct Targets {
        pub machine: Weak<Machine>,
        pub display: Display,
        pub touch: Arc<Mutex<TouchScreen>>,
        pub keyboard: Arc<Keyboard>,
        pub sensors: Sensors,
        pub adb: Option<SocketAddr>,
        /// 安卓启动到哪一级了（`provision::STAGE_*`）。没开 adb 时没法知道，一直是 0。
        pub stage: Arc<std::sync::atomic::AtomicU8>,
        /// 实际用的渲染方式（`"gfxstream"` 或 `"software"`）。
        pub gpu: &'static str,
        /// 声音的去向（`"off"`、`"speaker"`、`"silent"`、`"wav"`）。
        pub audio: &'static str,
        pub boost: Arc<peregrine_hv::HostBoost>,
        /// 内存气球（空闲页上报）的计数；没有这个设备时是 `None`。
        pub balloon: Option<Arc<peregrine_vmm::virtio::balloon::BalloonStats>>,
        pub recorder: crate::record::Recorder,
        pub gnss: crate::location::Gnss,
    }

    /// `info` 的 `memory`：进程占了多少，安卓一共还回来多少（累计，都是 MiB）。
    fn memory(t: &Targets) -> serde_json::Value {
        use std::sync::atomic::Ordering::Relaxed;
        let mb = |bytes: u64| bytes >> 20;
        json!({
            "footprint_mb": peregrine_vmm::mem::process_footprint().map(mb),
            "balloon": t.balloon.as_ref().map(|b| json!({
                "returned_mb": mb(b.returned.load(Relaxed)),
                "reports": b.reports.load(Relaxed),
                "failed_mb": mb(b.failed.load(Relaxed)),
            })),
        })
    }

    /// 开始监听。返回的 [`RunInfo`] 由调用方写进实例目录。
    pub fn serve(targets: Targets) -> std::io::Result<RunInfo> {
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))?;
        let control = listener.local_addr()?;
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(|e| std::io::Error::other(format!("取随机数失败：{e}")))?;
        let token: String = random.iter().map(|b| format!("{b:02x}")).collect();
        let info = RunInfo { pid: std::process::id(), control, token: token.clone(), adb: targets.adb };

        std::thread::Builder::new().name("control".into()).spawn(move || {
            for stream in listener.incoming() {
                if targets.machine.strong_count() == 0 {
                    break;
                }
                let Ok(stream) = stream else { continue };
                let (targets, token) = (targets.clone(), token.clone());
                let _ = std::thread::Builder::new().name("control-conn".into()).spawn(move || {
                    if let Err(e) = connection(stream, &targets, &token) {
                        log::debug!("控制连接结束：{e}");
                    }
                });
            }
        })?;
        Ok(info)
    }

    fn connection(stream: TcpStream, targets: &Targets, token: &str) -> std::io::Result<()> {
        stream.set_nodelay(true)?;
        let mut writer = stream.try_clone()?;
        for line in BufReader::new(stream).lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let (answer, blob) = match serde_json::from_str::<Envelope>(&line) {
                Err(e) => (json!({"ok": false, "error": format!("看不懂这条命令：{e}")}), Vec::new()),
                Ok(envelope) if !same(envelope.token.as_bytes(), token.as_bytes()) => {
                    (json!({"ok": false, "error": "token 不对"}), Vec::new())
                }
                Ok(envelope) => match handle(envelope.request, targets) {
                    Ok((mut fields, blob)) => {
                        fields["ok"] = Value::Bool(true);
                        (fields, blob)
                    }
                    Err(message) => (json!({"ok": false, "error": message}), Vec::new()),
                },
            };
            let mut out = serde_json::to_vec(&answer).expect("应答一定能序列化");
            out.push(b'\n');
            out.extend(blob);
            writer.write_all(&out)?;
        }
        Ok(())
    }

    /// 比较 token：用时不随「前几个字节对了」而变。
    fn same(a: &[u8], b: &[u8]) -> bool {
        a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
    }

    fn key_code(key: &Key) -> Result<u16, String> {
        match key {
            Key::Code(code) => Ok(*code),
            Key::Name(name) => Ok(match name.to_ascii_lowercase().as_str() {
                "home" => codes::KEY_HOMEPAGE,
                "back" => codes::KEY_BACK,
                "menu" => codes::KEY_MENU,
                "power" => codes::KEY_POWER,
                "volume_up" => codes::KEY_VOLUMEUP,
                "volume_down" => codes::KEY_VOLUMEDOWN,
                "app_switch" => codes::KEY_APPSELECT,
                other => return Err(format!("不认识的按键名 {other:?}")),
            }),
        }
    }

    fn handle(request: Request, t: &Targets) -> Result<(Value, Vec<u8>), String> {
        let done = || Ok((json!({}), Vec::new()));
        let input = matches!(
            request,
            Request::Tap { .. } | Request::Swipe { .. } | Request::Touch { .. } | Request::Key { .. }
        );
        if input {
            t.boost.poke();
        }
        match request {
            Request::Info => {
                let machine = t.machine.upgrade();
                let exits = machine.as_ref().map(|m| m.stats().total_exits());
                let handler_ns =
                    machine.as_ref().map(|m| m.stats().handler_nanos.load(std::sync::atomic::Ordering::Relaxed));
                let stage = t.stage.load(std::sync::atomic::Ordering::Acquire);
                let p = peregrine_vmm::virtio::blk::profile::snapshot();
                let blk = json!({
                    "requests": p.requests, "io_ns": p.io_nanos,
                    "wakeups": p.wakeups, "wake_ns": p.wake_nanos,
                    "irqs": p.irqs, "irq_ns": p.irq_nanos,
                    "writes": p.writes, "write_ns": p.write_nanos,
                    "flushes": p.flushes, "flush_ns": p.flush_nanos,
                    "discards": p.discards, "discard_ns": p.discard_nanos,
                });
                let b = t.boost.status();
                let ms = |d: std::time::Duration| d.as_millis() as u64;
                let boost = json!({
                    "mode": b.mode.as_str(),
                    "allowed": b.allowed,
                    "active": b.active,
                    "load": (b.load * 100.0).round() / 100.0,
                    "active_secs": (b.active_time.as_secs_f64() * 10.0).round() / 10.0,
                    "switches": b.switches,
                    "history": t.boost.history().iter().map(|l| (l * 100.0).round() / 100.0).collect::<Vec<_>>(),
                    // 两个累计量：进程用掉的 CPU（Windows 上按时钟中断抽样），hypervisor 记的 vCPU 运行时间。
                    "host_cpu_ms": ms(peregrine_hv::process_cpu_time()),
                    "vcpu_runtime_ms": machine.as_ref().and_then(|m| m.vcpu_runtime()).map(ms),
                });
                Ok((
                    json!({
                        "width": t.display.width(),
                        "height": t.display.height(),
                        "refresh_hz": t.display.refresh_hz(),
                        "frames": t.display.generation(),
                        "adb": t.adb.map(|a| a.to_string()),
                        "gpu": t.gpu,
                        "audio": t.audio,
                        "host_boost": boost,
                        "booted": stage >= crate::provision::STAGE_BOOTED,
                        "ready": stage >= crate::provision::STAGE_READY,
                        "pid": std::process::id(),
                        "exits": exits,
                        "handler_ns": handler_ns,
                        "blk": blk,
                        "memory": memory(t),
                        "location": t.gnss.status(),
                        "recording": t.recorder.status().map(|(file, elapsed)| json!({
                            "file": file.to_string_lossy(),
                            "seconds": (elapsed.as_secs_f64() * 10.0).round() / 10.0,
                        })),
                    }),
                    Vec::new(),
                ))
            }
            Request::Screenshot => {
                let (width, height, blob) = {
                    // 显卡渲染时像素是按需读的：这里让显卡侧读一次最新的。
                    let frame = t.display.fresh_frame(std::time::Duration::from_secs(1));
                    let mut blob = Vec::with_capacity(frame.pixels.len() * 4);
                    for pixel in &frame.pixels {
                        blob.extend_from_slice(&pixel.to_le_bytes());
                    }
                    (frame.width, frame.height, blob)
                };
                Ok((json!({"width": width, "height": height, "format": "bgra8", "bytes": blob.len()}), blob))
            }
            Request::Tap { x, y, ms } => {
                gesture(t, (x, y), (x, y), ms);
                done()
            }
            Request::Swipe { x1, y1, x2, y2, ms } => {
                gesture(t, (x1, y1), (x2, y2), ms);
                done()
            }
            Request::Touch { fingers } => {
                if let Some(bad) = fingers.iter().find(|f| f.slot >= TouchScreen::SLOTS as usize) {
                    return Err(format!("slot {} 超出范围（0..{}）", bad.slot, TouchScreen::SLOTS));
                }
                let points: Vec<TouchPoint> = fingers
                    .iter()
                    .map(|f| TouchPoint {
                        slot: f.slot,
                        phase: match f.phase {
                            Phase::Down => TouchPhase::Down,
                            Phase::Move => TouchPhase::Move,
                            Phase::Up => TouchPhase::Up,
                        },
                        x: f.x,
                        y: f.y,
                    })
                    .collect();
                t.touch.lock().unwrap().submit(&points);
                done()
            }
            Request::Key { key, action } => {
                let code = key_code(&key)?;
                match action {
                    KeyAction::Tap => t.keyboard.tap(code),
                    KeyAction::Down => t.keyboard.key(code, true),
                    KeyAction::Up => t.keyboard.key(code, false),
                }
                done()
            }
            Request::Sensors(patch) => {
                t.sensors.update(|r| {
                    macro_rules! apply {
                        ($($field:ident),*) => { $( if let Some(v) = patch.$field { r.$field = v; } )* };
                    }
                    apply!(acceleration, gyroscope, magnetic, temperature, proximity, light, pressure, humidity);
                });
                done()
            }
            Request::Record { file, rotation } => {
                let path = std::path::Path::new(&file);
                if !path.is_absolute() {
                    return Err("录屏文件要给绝对路径（虚拟机进程的当前目录和你的不一样）".into());
                }
                t.recorder.start(path, rotation)?;
                Ok((json!({"file": file}), Vec::new()))
            }
            Request::RecordStop => {
                let s = t.recorder.stop()?;
                Ok((
                    json!({
                        "file": s.path.to_string_lossy(),
                        "seconds": (s.seconds * 100.0).round() / 100.0,
                        "frames": s.frames,
                        // 不能叫 bytes：那是「应答后面跟着多少字节」。
                        "size": s.bytes,
                        "audio": s.audio,
                    }),
                    Vec::new(),
                ))
            }
            Request::Location { lat, lon, alt } => {
                let status = t.gnss.set(crate::location::Fix { alt, ..crate::location::Fix::at(lat, lon) })?;
                Ok((json!(status), Vec::new()))
            }
            Request::LocationRoute { points, speed_kmh, looped, alt } => {
                let status = t.gnss.walk(points, speed_kmh, looped, alt)?;
                Ok((json!(status), Vec::new()))
            }
            Request::LocationStop => Ok((json!(t.gnss.halt()), Vec::new())),
            Request::Stop { force } => {
                if let Some(machine) = t.machine.upgrade() {
                    if force {
                        machine.stop();
                    } else {
                        crate::shutdown::shutdown(&machine, t.adb);
                    }
                }
                done()
            }
        }
    }

    /// 一根手指按下、（可选地）沿直线移动、抬起。
    fn gesture(t: &Targets, from: (u32, u32), to: (u32, u32), ms: u64) {
        let total = Duration::from_millis(ms.min(MAX_GESTURE_MS));
        let point = |phase, (x, y): (u32, u32)| [TouchPoint { slot: GESTURE_SLOT, phase, x, y }];
        let submit = |points: &[TouchPoint]| t.touch.lock().unwrap().submit(points);

        submit(&point(TouchPhase::Down, from));
        let started = Instant::now();
        if from == to {
            std::thread::sleep(total);
        } else {
            loop {
                std::thread::sleep(SWIPE_STEP.min(total.saturating_sub(started.elapsed())));
                let elapsed = started.elapsed();
                if elapsed >= total {
                    break;
                }
                let k = elapsed.as_secs_f64() / total.as_secs_f64();
                let lerp = |a: u32, b: u32| (a as f64 + (b as f64 - a as f64) * k).round() as u32;
                submit(&point(TouchPhase::Move, (lerp(from.0, to.0), lerp(from.1, to.1))));
            }
            // 终点先停一拍再抬手，免得被当成甩动。
            submit(&point(TouchPhase::Move, to));
            std::thread::sleep(SWIPE_STEP);
        }
        submit(&point(TouchPhase::Up, to));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_use_a_flat_tagged_json_shape() {
        let parse = |text: &str| serde_json::from_str::<Envelope>(text).unwrap().request;
        assert_eq!(parse(r#"{"token":"t","cmd":"tap","x":1,"y":2}"#), Request::Tap { x: 1, y: 2, ms: 60 });
        assert_eq!(
            parse(r#"{"token":"t","cmd":"swipe","x1":1,"y1":2,"x2":3,"y2":4,"ms":500}"#),
            Request::Swipe { x1: 1, y1: 2, x2: 3, y2: 4, ms: 500 }
        );
        assert_eq!(
            parse(r#"{"token":"t","cmd":"key","key":"home"}"#),
            Request::Key { key: Key::Name("home".into()), action: KeyAction::Tap }
        );
        assert_eq!(
            parse(r#"{"token":"t","cmd":"key","key":116,"action":"down"}"#),
            Request::Key { key: Key::Code(116), action: KeyAction::Down }
        );
        assert_eq!(
            parse(r#"{"token":"t","cmd":"sensors","light":3.5}"#),
            Request::Sensors(SensorPatch { light: Some(3.5), ..Default::default() })
        );
        assert_eq!(
            parse(r#"{"token":"t","cmd":"touch","fingers":[{"slot":0,"phase":"down","x":5,"y":6},{"slot":1,"phase":"up"}]}"#),
            Request::Touch {
                fingers: vec![
                    Finger { slot: 0, phase: Phase::Down, x: 5, y: 6 },
                    Finger { slot: 1, phase: Phase::Up, x: 0, y: 0 }
                ]
            }
        );
        assert_eq!(parse(r#"{"token":"t","cmd":"screenshot"}"#), Request::Screenshot);
        assert_eq!(
            parse(r#"{"token":"t","cmd":"record","file":"/tmp/a.mp4"}"#),
            Request::Record { file: "/tmp/a.mp4".into(), rotation: 0 }
        );
        assert_eq!(parse(r#"{"token":"t","cmd":"record_stop"}"#), Request::RecordStop);
        assert_eq!(
            parse(r#"{"token":"t","cmd":"location","lat":31.2,"lon":121.5}"#),
            Request::Location { lat: 31.2, lon: 121.5, alt: 0.0 }
        );
        assert_eq!(
            parse(r#"{"token":"t","cmd":"location_route","points":[[1,2],[3,4]],"loop":true}"#),
            Request::LocationRoute { points: vec![(1.0, 2.0), (3.0, 4.0)], speed_kmh: 5.0, looped: true, alt: 0.0 }
        );
        assert_eq!(parse(r#"{"token":"t","cmd":"location_stop"}"#), Request::LocationStop);
        // 没有 token 的命令不接受。
        assert!(serde_json::from_str::<Envelope>(r#"{"cmd":"stop"}"#).is_err());
    }

    #[test]
    fn run_info_round_trips_and_is_private() {
        let dir = std::env::temp_dir().join(format!("peregrine-runinfo-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let info = RunInfo {
            pid: 42,
            control: "127.0.0.1:5000".parse().unwrap(),
            token: "abc".into(),
            adb: Some("127.0.0.1:5555".parse().unwrap()),
        };
        info.write(&dir).unwrap();
        info.write(&dir).unwrap();
        assert_eq!(RunInfo::read(&dir).unwrap(), info);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(RunInfo::path(&dir)).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        RunInfo::remove(&dir);
        assert!(RunInfo::read(&dir).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
