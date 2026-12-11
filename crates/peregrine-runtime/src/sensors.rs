//! 传感器：主机这一头。
//!
//! 安卓镜像里的传感器服务不自己产生数据，它通过两路控制台问主机要：
//!
//! - 控制通道（hvc18）：服务启动时发 `list-sensors`，主机回一个十进制的位掩码说明有哪些传感器。
//!   之后服务还会发 `set:<名字>:<0|1>`、`set-delay:<毫秒>`、`time:<纳秒>`，这些不需要回答。
//! - 数据通道（hvc19）：主机每隔一段时间把各传感器的读数发过去，一条消息一个传感器，
//!   内容是 `<名字>:<值>[:<值>:<值>]\n`。
//!
//! 两个通道上的消息都带 8 字节的头：第一个 32 位字的低 31 位是命令号、最高位标记「这是应答」，
//! 第二个字是正文长度；都是小端。
//!
//! 没有这一头的话传感器服务会一直卡在等 `list-sensors` 的应答上，而安卓的系统服务又会一直等它，
//! 整机就停在开机动画。

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// 主机发给传感器服务的消息统一用这个命令号（「更新硬件抽象层」）。
const CMD_UPDATE_HAL: u32 = 2;
const RESPONSE_FLAG: u32 = 1 << 31;
const HEADER_LEN: usize = 8;
/// 正文长度的上限：正常的命令只有几十字节，超过这个数说明流已经错位了。
const MAX_PAYLOAD: usize = 4096;
/// 持续型传感器的上报间隔。服务自己会按应用要的频率插值重采样，主机这边不必发得更快。
const REPORT_INTERVAL: Duration = Duration::from_secs(1);

/// 标准重力加速度，米每二次方秒。
pub const GRAVITY: f32 = 9.80665;

/// 传感器编号，也是位掩码里的位号。和镜像里传感器服务的编号表一致。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SensorId {
    Acceleration = 0,
    Gyroscope = 1,
    Magnetic = 2,
    Temperature = 4,
    Proximity = 5,
    Light = 6,
    Pressure = 7,
    Humidity = 8,
}

impl SensorId {
    const ALL: [SensorId; 8] = [
        SensorId::Acceleration,
        SensorId::Gyroscope,
        SensorId::Magnetic,
        SensorId::Temperature,
        SensorId::Proximity,
        SensorId::Light,
        SensorId::Pressure,
        SensorId::Humidity,
    ];

    fn name(self) -> &'static str {
        match self {
            SensorId::Acceleration => "acceleration",
            SensorId::Gyroscope => "gyroscope",
            SensorId::Magnetic => "magnetic",
            SensorId::Temperature => "temperature",
            SensorId::Proximity => "proximity",
            SensorId::Light => "light",
            SensorId::Pressure => "pressure",
            SensorId::Humidity => "humidity",
        }
    }

    /// 持续型传感器要周期性上报；其余的只在数值变化时报一次。
    fn continuous(self) -> bool {
        matches!(
            self,
            SensorId::Acceleration | SensorId::Gyroscope | SensorId::Magnetic | SensorId::Light | SensorId::Pressure
        )
    }

    const fn bit(self) -> u32 {
        1 << self as u32
    }
}

/// 所有传感器的掩码。
const MASK: u32 = {
    let mut mask = 0;
    let mut i = 0;
    while i < SensorId::ALL.len() {
        mask |= SensorId::ALL[i].bit();
        i += 1;
    }
    mask
};

/// 各传感器当前的读数。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Readings {
    /// 加速度（含重力），米每二次方秒。坐标系是安卓的：x 向右、y 向上、z 垂直屏幕向外。
    pub acceleration: [f32; 3],
    /// 角速度，弧度每秒。
    pub gyroscope: [f32; 3],
    /// 地磁场，微特斯拉。
    pub magnetic: [f32; 3],
    /// 环境温度，摄氏度。
    pub temperature: f32,
    /// 距离，厘米。
    pub proximity: f32,
    /// 照度，勒克斯。
    pub light: f32,
    /// 气压，百帕。
    pub pressure: f32,
    /// 相对湿度，百分比。
    pub humidity: f32,
}

impl Default for Readings {
    /// 一台竖着立在桌上、屏幕朝人的手机，放在普通的室内。
    fn default() -> Self {
        Readings {
            acceleration: [0.0, GRAVITY, 0.0],
            gyroscope: [0.0; 3],
            magnetic: [0.0, 48.4, 5.9],
            temperature: 25.0,
            proximity: 1.0,
            light: 1000.0,
            pressure: 1013.25,
            humidity: 40.0,
        }
    }
}

impl Readings {
    fn format(&self, id: SensorId) -> String {
        let vec3 = |v: [f32; 3]| format!("{}:{}:{}", v[0], v[1], v[2]);
        let values = match id {
            SensorId::Acceleration => vec3(self.acceleration),
            SensorId::Gyroscope => vec3(self.gyroscope),
            SensorId::Magnetic => vec3(self.magnetic),
            SensorId::Temperature => self.temperature.to_string(),
            SensorId::Proximity => self.proximity.to_string(),
            SensorId::Light => self.light.to_string(),
            SensorId::Pressure => self.pressure.to_string(),
            SensorId::Humidity => self.humidity.to_string(),
        };
        format!("{}:{values}\n", id.name())
    }
}

/// 给一段正文加上消息头。
fn frame(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend((CMD_UPDATE_HAL | RESPONSE_FLAG).to_le_bytes());
    out.extend((payload.len() as u32).to_le_bytes());
    out.extend(payload);
    out
}

/// 从字节流里切出一条条消息的正文。
#[derive(Default)]
struct Deframer {
    buf: Vec<u8>,
}

impl Deframer {
    fn push(&mut self, bytes: &[u8]) -> Vec<Vec<u8>> {
        self.buf.extend(bytes);
        let mut messages = Vec::new();
        loop {
            if self.buf.len() < HEADER_LEN {
                break;
            }
            let len = u32::from_le_bytes(self.buf[4..8].try_into().unwrap()) as usize;
            if len > MAX_PAYLOAD {
                // 错位了（比如客户机重启时终端回显了一些字节）：全丢掉，等下一条完整的消息。
                log::warn!("传感器控制通道收到长度为 {len} 的消息，丢弃缓冲区里的 {} 字节", self.buf.len());
                self.buf.clear();
                break;
            }
            if self.buf.len() < HEADER_LEN + len {
                break;
            }
            messages.push(self.buf[HEADER_LEN..HEADER_LEN + len].to_vec());
            self.buf.drain(..HEADER_LEN + len);
        }
        messages
    }
}

struct State {
    readings: Readings,
    /// 上次发给客户机的读数；`None` 表示还没发过，下一轮全部要发。
    sent: Option<Readings>,
}

/// 改传感器读数用的句柄。
#[derive(Clone)]
pub struct Sensors(Arc<Mutex<State>>);

impl Sensors {
    pub fn readings(&self) -> Readings {
        self.0.lock().unwrap().readings
    }

    /// 修改读数。持续型传感器在下一个上报周期生效，其余的也是在那时发出变化。
    pub fn update(&self, change: impl FnOnce(&mut Readings)) {
        change(&mut self.0.lock().unwrap().readings);
    }
}

/// 两个通道上往客户机发字节的出口。
pub(crate) trait Outlet: Send + 'static {
    fn send(&self, bytes: &[u8]);
}

impl Outlet for peregrine_vmm::virtio::console::ConsoleInput {
    fn send(&self, bytes: &[u8]) {
        peregrine_vmm::virtio::console::ConsoleInput::send(self, bytes)
    }
}

/// 控制通道那路控制台的输出端：把客户机写来的字节转给处理线程。
pub(crate) struct ControlTap(Sender<Vec<u8>>);

impl std::io::Write for ControlTap {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        // 处理线程退出以后（不应该发生）就当作没人听。
        let _ = self.0.send(bytes.to_vec());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// 控制通道的收发两端：`tap` 交给那路控制台当输出，`rx` 交给 [`spawn`]。
pub(crate) fn control_channel() -> (ControlTap, Receiver<Vec<u8>>) {
    let (tx, rx) = std::sync::mpsc::channel();
    (ControlTap(tx), rx)
}

/// 启动处理线程。控制台设备（也就是虚拟机）销毁后 `from_guest` 断开，线程随之退出。
pub(crate) fn spawn(
    from_guest: Receiver<Vec<u8>>,
    control: impl Outlet,
    data: impl Outlet,
) -> std::io::Result<Sensors> {
    let state = Arc::new(Mutex::new(State { readings: Readings::default(), sent: None }));
    let sensors = Sensors(state.clone());
    std::thread::Builder::new().name("sensors".into()).spawn(move || {
        let mut deframer = Deframer::default();
        // 传感器服务问过 list-sensors 之后才开始发数据：在那之前它还没把终端设成原始模式。
        let mut activated = false;
        loop {
            match from_guest.recv_timeout(REPORT_INTERVAL) {
                Ok(bytes) => {
                    for message in deframer.push(&bytes) {
                        let text = String::from_utf8_lossy(&message);
                        if text.starts_with("list-sensors") {
                            control.send(&frame(format!("{MASK}\n").as_bytes()));
                            // 服务（重新）启动了：所有读数重新发一遍。
                            state.lock().unwrap().sent = None;
                            activated = true;
                            log::debug!("传感器服务已连接，掩码 {MASK:#x}");
                        } else {
                            log::trace!("传感器服务: {text}");
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    if activated {
                        report(&state, &data);
                    }
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
    })?;
    Ok(sensors)
}

/// 发一轮读数：持续型的全发，其余的只发变了的。一轮合成一次写出，免得半条消息卡在缓冲区上限上。
fn report(state: &Mutex<State>, data: &impl Outlet) {
    let (now, before) = {
        let mut s = state.lock().unwrap();
        let now = s.readings;
        (now, s.sent.replace(now))
    };
    let mut out = Vec::new();
    for id in SensorId::ALL {
        let text = now.format(id);
        if id.continuous() || before.is_none_or(|b| b.format(id) != text) {
            out.extend(frame(text.as_bytes()));
        }
    }
    data.send(&out);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    struct Capture(Mutex<mpsc::Sender<Vec<u8>>>);

    impl Outlet for Capture {
        fn send(&self, bytes: &[u8]) {
            let _ = self.0.lock().unwrap().send(bytes.to_vec());
        }
    }

    fn capture() -> (Capture, mpsc::Receiver<Vec<u8>>) {
        let (tx, rx) = mpsc::channel();
        (Capture(Mutex::new(tx)), rx)
    }

    /// 客户机发来的请求：命令号 0、不带应答标记。
    fn request(payload: &str) -> Vec<u8> {
        let mut out = vec![0u8; 4];
        out.extend((payload.len() as u32).to_le_bytes());
        out.extend(payload.as_bytes());
        out
    }

    /// 把主机发出的字节拆回一条条正文，顺便检查消息头。
    fn payloads(mut bytes: &[u8]) -> Vec<String> {
        let mut out = Vec::new();
        while !bytes.is_empty() {
            assert_eq!(u32::from_le_bytes(bytes[0..4].try_into().unwrap()), CMD_UPDATE_HAL | RESPONSE_FLAG);
            let len = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
            out.push(String::from_utf8(bytes[8..8 + len].to_vec()).unwrap());
            bytes = &bytes[8 + len..];
        }
        out
    }

    #[test]
    fn mask_matches_the_sensor_numbering() {
        // 0、1、2、4、5、6、7、8 号。
        assert_eq!(MASK, 0b1_1111_0111);
    }

    #[test]
    fn deframer_handles_split_and_coalesced_messages() {
        let mut d = Deframer::default();
        let mut stream = request("list-sensors");
        stream.extend(request("set:acceleration:1"));
        let (a, b) = stream.split_at(5);
        assert!(d.push(a).is_empty());
        assert_eq!(d.push(b), vec![b"list-sensors".to_vec(), b"set:acceleration:1".to_vec()]);
        // 明显错位的长度：丢掉，之后还能接着收。
        assert!(d.push(&[0xff; 16]).is_empty());
        assert_eq!(d.push(&request("time:1")), vec![b"time:1".to_vec()]);
    }

    #[test]
    fn readings_are_formatted_the_way_the_guest_parses_them() {
        let r = Readings::default();
        assert_eq!(r.format(SensorId::Acceleration), "acceleration:0:9.80665:0\n");
        assert_eq!(r.format(SensorId::Pressure), "pressure:1013.25\n");
        assert_eq!(r.format(SensorId::Proximity), "proximity:1\n");
    }

    #[test]
    fn answers_list_sensors_then_reports_readings() {
        let (tap, rx) = control_channel();
        let (control, control_rx) = capture();
        let (data, data_rx) = capture();
        let sensors = spawn(rx, control, data).unwrap();
        let wait = Duration::from_secs(5);

        // 握手之前不发数据。
        assert!(data_rx.recv_timeout(REPORT_INTERVAL + Duration::from_millis(300)).is_err());

        use std::io::Write;
        let mut tap = tap;
        tap.write_all(&request("list-sensors")).unwrap();
        assert_eq!(payloads(&control_rx.recv_timeout(wait).unwrap()), vec![format!("{MASK}\n")]);

        // 第一轮：全部八个传感器。
        let first = payloads(&data_rx.recv_timeout(wait).unwrap());
        assert_eq!(first.len(), 8);
        assert_eq!(first[0], "acceleration:0:9.80665:0\n");
        assert!(first.contains(&"temperature:25\n".to_string()));

        // 之后只有持续型的，加上变了的。
        sensors.update(|r| {
            r.acceleration = [GRAVITY, 0.0, 0.0];
            r.proximity = 0.0;
        });
        let next = loop {
            let round = payloads(&data_rx.recv_timeout(wait).unwrap());
            if round[0] != first[0] {
                break round;
            }
            assert_eq!(round.len(), 5, "读数没变时只发持续型传感器");
        };
        assert_eq!(next[0], "acceleration:9.80665:0:0\n");
        assert!(next.contains(&"proximity:0\n".to_string()));
        assert!(!next.iter().any(|p| p.starts_with("temperature")));
        assert_eq!(next.len(), 6);

        // 服务重启后再问一次：读数全部重发。
        tap.write_all(&request("list-sensors")).unwrap();
        control_rx.recv_timeout(wait).unwrap();
        let again = loop {
            let round = payloads(&data_rx.recv_timeout(wait).unwrap());
            if round.len() == 8 {
                break round;
            }
        };
        assert!(again.contains(&"humidity:40\n".to_string()));
    }
}
