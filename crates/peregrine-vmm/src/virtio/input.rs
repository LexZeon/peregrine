//! virtio-input：把主机的输入（触摸、按键）作为 Linux 输入事件送给客户机。

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use super::queue::{Chain, Queue};
use super::{device_type, Activation, VirtioDevice, VirtioIrq};
use crate::mem::GuestMemory;

/// Linux 输入事件类型与常用编码（取自内核的 input-event-codes.h）。
pub mod codes {
    pub const EV_SYN: u16 = 0x00;
    pub const EV_KEY: u16 = 0x01;
    pub const EV_ABS: u16 = 0x03;

    pub const SYN_REPORT: u16 = 0;

    pub const BTN_TOUCH: u16 = 0x14a;

    pub const ABS_X: u16 = 0x00;
    pub const ABS_Y: u16 = 0x01;
    pub const ABS_MT_SLOT: u16 = 0x2f;
    pub const ABS_MT_POSITION_X: u16 = 0x35;
    pub const ABS_MT_POSITION_Y: u16 = 0x36;
    pub const ABS_MT_TRACKING_ID: u16 = 0x39;

    pub const INPUT_PROP_DIRECT: u16 = 0x01;

    pub const KEY_VOLUMEDOWN: u16 = 114;
    pub const KEY_VOLUMEUP: u16 = 115;
    pub const KEY_POWER: u16 = 116;
    pub const KEY_MENU: u16 = 139;
    pub const KEY_BACK: u16 = 158;
    pub const KEY_HOMEPAGE: u16 = 172;
    pub const KEY_APPSELECT: u16 = 0x244;
}

const CFG_ID_NAME: u8 = 0x01;
const CFG_ID_SERIAL: u8 = 0x02;
const CFG_ID_DEVIDS: u8 = 0x03;
const CFG_PROP_BITS: u8 = 0x10;
const CFG_EV_BITS: u8 = 0x11;
const CFG_ABS_INFO: u8 = 0x12;

/// 客户机来不及收时最多积压这么多事件，再多就丢最旧的（输入宁可丢也不能无限延迟）。
const MAX_PENDING: usize = 4096;

const EVENT_QUEUE: u16 = 0;
const STATUS_QUEUE: u16 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputEvent {
    pub kind: u16,
    pub code: u16,
    pub value: i32,
}

impl InputEvent {
    pub const fn new(kind: u16, code: u16, value: i32) -> InputEvent {
        InputEvent { kind, code, value }
    }

    /// 一组事件的结束标记：客户机收到它才把这组事件当作一次完整的输入处理。
    pub const fn sync() -> InputEvent {
        InputEvent::new(codes::EV_SYN, codes::SYN_REPORT, 0)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct AbsInfo {
    pub min: u32,
    pub max: u32,
    pub fuzz: u32,
    pub flat: u32,
    pub res: u32,
}

/// 一个输入设备向客户机声明的「我是什么、能发哪些事件」。
#[derive(Clone, Debug)]
pub struct InputSpec {
    pub name: String,
    pub serial: String,
    /// 设备具备的属性（`INPUT_PROP_*`）。
    pub props: Vec<u16>,
    /// 事件类型 → 该类型下支持的编码。
    pub events: BTreeMap<u16, Vec<u16>>,
    /// 绝对坐标轴的取值范围。
    pub abs: BTreeMap<u16, AbsInfo>,
}

impl InputSpec {
    /// 多点触摸屏（Linux 多点触控协议 B），坐标范围是屏幕像素。
    ///
    /// 名称和能力集照搬 Cuttlefish 的触摸屏：安卓镜像里有按这个名称匹配的配置文件，
    /// 把它标成「直接触摸设备」并绑到内置屏幕上。
    pub fn multitouch(width: u32, height: u32, slots: u32) -> InputSpec {
        use codes::*;
        let axis = |max: u32| AbsInfo { min: 0, max, ..AbsInfo::default() };
        let mut abs = BTreeMap::new();
        abs.insert(ABS_X, axis(width));
        abs.insert(ABS_Y, axis(height));
        abs.insert(ABS_MT_SLOT, axis(slots.saturating_sub(1)));
        abs.insert(ABS_MT_POSITION_X, axis(width));
        abs.insert(ABS_MT_POSITION_Y, axis(height));
        abs.insert(ABS_MT_TRACKING_ID, axis(u16::MAX as u32));
        let mut events = BTreeMap::new();
        events.insert(EV_KEY, vec![BTN_TOUCH]);
        events.insert(EV_ABS, abs.keys().copied().collect());
        InputSpec {
            name: "Cuttlefish Vhost User Multitouch Touchscreen 0".into(),
            serial: "virtio-touchscreen-0".into(),
            props: vec![INPUT_PROP_DIRECT],
            events,
            abs,
        }
    }

    /// 键盘：标准按键加上安卓的导航键、电源键和音量键。
    pub fn keyboard() -> InputSpec {
        use codes::*;
        let mut keys: Vec<u16> = (1..=248).collect();
        keys.push(KEY_APPSELECT);
        let mut events = BTreeMap::new();
        events.insert(EV_KEY, keys);
        InputSpec {
            name: "Peregrine Keyboard".into(),
            serial: "virtio-keyboard-0".into(),
            props: Vec::new(),
            events,
            abs: BTreeMap::new(),
        }
    }

    fn bitmap(codes: &[u16]) -> Vec<u8> {
        let mut bits = Vec::new();
        for &code in codes {
            let byte = code as usize / 8;
            if byte >= 128 {
                continue;
            }
            if bits.len() <= byte {
                bits.resize(byte + 1, 0);
            }
            bits[byte] |= 1 << (code % 8);
        }
        bits
    }

    /// 驱动用 select / subsel 提问，这里给出回答（至多 128 字节）。
    fn answer(&self, select: u8, subsel: u8) -> Vec<u8> {
        let mut out = match select {
            CFG_ID_NAME => self.name.as_bytes().to_vec(),
            CFG_ID_SERIAL => self.serial.as_bytes().to_vec(),
            // 总线类型 BUS_VIRTUAL(6)，厂商 / 产品 / 版本号留默认。
            CFG_ID_DEVIDS => [6u16, 0, 0, 0].iter().flat_map(|v| v.to_le_bytes()).collect(),
            CFG_PROP_BITS => Self::bitmap(&self.props),
            CFG_EV_BITS => self.events.get(&(subsel as u16)).map(|c| Self::bitmap(c)).unwrap_or_default(),
            CFG_ABS_INFO => match self.abs.get(&(subsel as u16)) {
                Some(a) => [a.min, a.max, a.fuzz, a.flat, a.res].iter().flat_map(|v| v.to_le_bytes()).collect(),
                None => Vec::new(),
            },
            _ => Vec::new(),
        };
        out.truncate(128);
        out
    }
}

struct Active {
    mem: GuestMemory,
    events: Queue,
    status: Queue,
    irq: VirtioIrq,
}

#[derive(Default)]
struct Shared {
    active: Option<Active>,
    pending: VecDeque<InputEvent>,
    chain: Chain,
}

impl Shared {
    /// 把积压的事件尽量写进客户机给的缓冲区（每个缓冲区装一个 8 字节的事件）。
    fn flush(&mut self) {
        let Some(a) = &mut self.active else { return };
        let mut delivered = false;
        while let Some(event) = self.pending.front().copied() {
            match a.events.pop_or_arm(&a.mem, &mut self.chain) {
                Ok(true) => {}
                _ => break,
            }
            let mut bytes = [0u8; 8];
            bytes[0..2].copy_from_slice(&event.kind.to_le_bytes());
            bytes[2..4].copy_from_slice(&event.code.to_le_bytes());
            bytes[4..8].copy_from_slice(&event.value.to_le_bytes());
            let written = match self.chain.writable().next() {
                Some(buf) if buf.len >= 8 && a.mem.write(buf.addr, &bytes).is_ok() => 8,
                _ => 0,
            };
            let _ = a.events.push_used(&a.mem, self.chain.head, written);
            self.pending.pop_front();
            delivered = true;
        }
        if delivered && a.events.needs_interrupt(&a.mem).unwrap_or(true) {
            a.irq.signal_used(EVENT_QUEUE);
        }
    }
}

/// 主机侧注入输入事件用的句柄，可克隆、可跨线程。
#[derive(Clone)]
pub struct InputHandle(Arc<Mutex<Shared>>);

impl InputHandle {
    /// 送一组事件。通常以 [`InputEvent::sync`] 结尾。
    pub fn send(&self, events: &[InputEvent]) {
        let mut s = self.0.lock().unwrap();
        for &event in events {
            if s.pending.len() >= MAX_PENDING {
                s.pending.pop_front();
            }
            s.pending.push_back(event);
        }
        s.flush();
    }
}

pub struct Input {
    spec: InputSpec,
    select: u8,
    subsel: u8,
    shared: Arc<Mutex<Shared>>,
}

impl Input {
    pub fn new(spec: InputSpec) -> (Input, InputHandle) {
        let shared = Arc::new(Mutex::new(Shared::default()));
        (Input { spec, select: 0, subsel: 0, shared: shared.clone() }, InputHandle(shared))
    }
}

impl VirtioDevice for Input {
    fn device_type(&self) -> u32 {
        device_type::INPUT
    }

    fn features(&self) -> u64 {
        0
    }

    fn queue_sizes(&self) -> &[u16] {
        // 事件队列（设备 → 驱动）、状态队列（驱动 → 设备，比如键盘指示灯）。
        &[64, 64]
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // 配置空间：select、subsel、size、5 字节保留，然后是 128 字节的回答。
        let answer = self.spec.answer(self.select, self.subsel);
        let mut config = [0u8; 136];
        config[0] = self.select;
        config[1] = self.subsel;
        config[2] = answer.len() as u8;
        config[8..8 + answer.len()].copy_from_slice(&answer);
        super::read_config_bytes(&config, offset, data);
    }

    fn write_config(&mut self, offset: u64, data: &[u8]) {
        for (i, &byte) in data.iter().enumerate() {
            match offset + i as u64 {
                0 => self.select = byte,
                1 => self.subsel = byte,
                _ => {}
            }
        }
    }

    fn activate(&mut self, mut a: Activation) {
        let status = a.queues.remove(STATUS_QUEUE as usize);
        let events = a.queues.remove(EVENT_QUEUE as usize);
        let mut s = self.shared.lock().unwrap();
        // 开机前积压的事件对刚启动的系统没有意义。
        s.pending.clear();
        s.active = Some(Active { mem: a.mem, events, status, irq: a.irq });
    }

    fn notify(&mut self, queue: u16) {
        let mut s = self.shared.lock().unwrap();
        if queue == EVENT_QUEUE {
            // 驱动补充了事件缓冲区。
            s.flush();
            return;
        }
        // 状态队列：收下就还回去，内容（指示灯状态）用不上。
        let s = &mut *s;
        let Some(a) = &mut s.active else { return };
        while let Ok(true) = a.status.pop_or_arm(&a.mem, &mut s.chain) {
            let _ = a.status.push_used(&a.mem, s.chain.head, 0);
        }
        if a.status.needs_interrupt(&a.mem).unwrap_or(true) {
            a.irq.signal_used(STATUS_QUEUE);
        }
    }

    fn reset(&mut self) {
        let mut s = self.shared.lock().unwrap();
        s.active = None;
        s.pending.clear();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TouchPhase {
    Down,
    Move,
    Up,
}

/// 一根手指在一帧里的变化。坐标是屏幕像素。
#[derive(Clone, Copy, Debug)]
pub struct TouchPoint {
    pub slot: usize,
    pub phase: TouchPhase,
    pub x: u32,
    pub y: u32,
}

/// 把「第几根手指按下 / 移动 / 抬起」翻译成多点触控协议 B 的事件序列。
pub struct TouchScreen {
    handle: InputHandle,
    width: u32,
    height: u32,
    /// 每个槽位当前的跟踪号；`None` 表示这根手指没按着。
    slots: Vec<Option<i32>>,
    next_id: i32,
    events: Vec<InputEvent>,
}

impl TouchScreen {
    pub const SLOTS: u32 = 10;

    /// 创建一块触摸屏，返回（要挂到虚拟机上的设备，注入触摸用的对象）。
    pub fn new(width: u32, height: u32) -> (Input, TouchScreen) {
        let (device, handle) = Input::new(InputSpec::multitouch(width, height, Self::SLOTS));
        let screen = TouchScreen {
            handle,
            width,
            height,
            slots: vec![None; Self::SLOTS as usize],
            next_id: 0,
            events: Vec::new(),
        };
        (device, screen)
    }

    /// 提交一帧触摸变化；这些变化会作为一次原子更新到达客户机。
    pub fn submit(&mut self, points: &[TouchPoint]) {
        use codes::*;
        self.events.clear();
        let was_touching = self.slots.iter().any(|s| s.is_some());
        for p in points {
            let Some(slot) = self.slots.get_mut(p.slot) else { continue };
            let (x, y) = (p.x.min(self.width) as i32, p.y.min(self.height) as i32);
            match (p.phase, *slot) {
                // 已经按着又来一次「按下」，或没按着就「移动」：都当成合理的那一种处理，不让状态错乱。
                (TouchPhase::Down | TouchPhase::Move, None) if p.phase == TouchPhase::Down => {
                    let id = self.next_id;
                    self.next_id = (self.next_id + 1) & 0xffff;
                    *slot = Some(id);
                    self.events.extend([
                        InputEvent::new(EV_ABS, ABS_MT_SLOT, p.slot as i32),
                        InputEvent::new(EV_ABS, ABS_MT_TRACKING_ID, id),
                        InputEvent::new(EV_ABS, ABS_MT_POSITION_X, x),
                        InputEvent::new(EV_ABS, ABS_MT_POSITION_Y, y),
                    ]);
                }
                (TouchPhase::Down | TouchPhase::Move, Some(_)) => {
                    self.events.extend([
                        InputEvent::new(EV_ABS, ABS_MT_SLOT, p.slot as i32),
                        InputEvent::new(EV_ABS, ABS_MT_POSITION_X, x),
                        InputEvent::new(EV_ABS, ABS_MT_POSITION_Y, y),
                    ]);
                }
                (TouchPhase::Up, Some(_)) => {
                    *slot = None;
                    self.events.extend([
                        InputEvent::new(EV_ABS, ABS_MT_SLOT, p.slot as i32),
                        InputEvent::new(EV_ABS, ABS_MT_TRACKING_ID, -1),
                    ]);
                }
                _ => {}
            }
        }
        if self.events.is_empty() {
            return;
        }
        let touching = self.slots.iter().any(|s| s.is_some());
        if touching != was_touching {
            self.events.push(InputEvent::new(EV_KEY, BTN_TOUCH, touching as i32));
        }
        self.events.push(InputEvent::sync());
        self.handle.send(&self.events);
    }

    /// 抬起所有手指（窗口失去焦点、切换键位方案时用，避免客户机里留下「粘住」的触点）。
    pub fn release_all(&mut self) {
        let points: Vec<TouchPoint> = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, s)| s.is_some())
            .map(|(slot, _)| TouchPoint { slot, phase: TouchPhase::Up, x: 0, y: 0 })
            .collect();
        self.submit(&points);
    }
}

/// 键盘：按键按下 / 抬起。
pub struct Keyboard {
    handle: InputHandle,
}

impl Keyboard {
    pub fn new() -> (Input, Keyboard) {
        let (device, handle) = Input::new(InputSpec::keyboard());
        (device, Keyboard { handle })
    }

    /// `code` 是 Linux 按键编码（`KEY_*`）。
    pub fn key(&self, code: u16, pressed: bool) {
        self.handle.send(&[InputEvent::new(codes::EV_KEY, code, pressed as i32), InputEvent::sync()]);
    }

    /// 按一下再松开。
    pub fn tap(&self, code: u16) {
        self.key(code, true);
        self.key(code, false);
    }
}

#[cfg(test)]
mod tests {
    use super::codes::*;
    use super::*;
    use crate::bus::MmioDevice;
    use crate::irq::testing::RecordingSink;
    use crate::virtio::mmio::{testing as t, VirtioMmio};
    use crate::virtio::queue::testing::Driver;
    use crate::virtio::queue::Buf;

    const BUFS: u64 = 0x4002_0000;

    fn ask(dev: &VirtioMmio, select: u8, subsel: u8) -> Vec<u8> {
        dev.write(0x100, 1, select as u64);
        dev.write(0x101, 1, subsel as u64);
        let size = t::config(dev, 2, 1) as usize;
        (0..size).map(|i| t::config(dev, 8 + i as u64, 1) as u8).collect()
    }

    fn has_bit(bits: &[u8], code: u16) -> bool {
        bits.get(code as usize / 8).is_some_and(|b| b & (1 << (code % 8)) != 0)
    }

    fn drain(mem: &GuestMemory, drv: &mut Driver) -> Vec<InputEvent> {
        let mut out = Vec::new();
        while let Some((head, written)) = drv.take_used() {
            assert_eq!(written, 8);
            let addr = BUFS + head as u64 * 8;
            out.push(InputEvent::new(
                mem.read_obj::<u16>(addr).unwrap(),
                mem.read_obj::<u16>(addr + 2).unwrap(),
                mem.read_obj::<u32>(addr + 4).unwrap() as i32,
            ));
        }
        out
    }

    #[test]
    fn touchscreen_describes_itself_and_delivers_protocol_b() {
        let mem = GuestMemory::new(0x4000_0000, 1 << 20).unwrap();
        let sink = Arc::new(RecordingSink::default());
        let (device, mut screen) = TouchScreen::new(1080, 2400);
        let dev = VirtioMmio::new(Box::new(device), mem.clone(), sink.line(53));

        assert_eq!(ask(&dev, CFG_ID_NAME, 0), b"Cuttlefish Vhost User Multitouch Touchscreen 0");
        assert!(has_bit(&ask(&dev, CFG_PROP_BITS, 0), INPUT_PROP_DIRECT));
        assert!(has_bit(&ask(&dev, CFG_EV_BITS, EV_KEY as u8), BTN_TOUCH));
        let abs = ask(&dev, CFG_EV_BITS, EV_ABS as u8);
        assert!(has_bit(&abs, ABS_MT_SLOT) && has_bit(&abs, ABS_MT_POSITION_X) && has_bit(&abs, ABS_MT_TRACKING_ID));
        let info = ask(&dev, CFG_ABS_INFO, ABS_MT_POSITION_Y as u8);
        assert_eq!(u32::from_le_bytes(info[4..8].try_into().unwrap()), 2400, "Y 轴最大值是屏幕高度");
        assert!(ask(&dev, CFG_ABS_INFO, 0x20).is_empty(), "没声明的轴不应有范围");

        let mut events = Driver::new(&mem, 0x4000_0000, 32);
        let status = Driver::new(&mem, 0x4000_8000, 32);
        t::init(&dev, &[&events, &status], 0);
        // 驱动先放 16 个 8 字节的缓冲区（链头下标 i 对应 BUFS + i×8）。
        for i in 0..16u64 {
            events.submit(&[Buf { addr: BUFS + i * 8, len: 8, writable: true }]);
        }
        t::notify(&dev, 0);

        // 第一根手指按下，第二根手指按下，第一根移动，然后全部抬起。
        screen.submit(&[TouchPoint { slot: 0, phase: TouchPhase::Down, x: 100, y: 200 }]);
        assert_eq!(
            drain(&mem, &mut events),
            vec![
                InputEvent::new(EV_ABS, ABS_MT_SLOT, 0),
                InputEvent::new(EV_ABS, ABS_MT_TRACKING_ID, 0),
                InputEvent::new(EV_ABS, ABS_MT_POSITION_X, 100),
                InputEvent::new(EV_ABS, ABS_MT_POSITION_Y, 200),
                InputEvent::new(EV_KEY, BTN_TOUCH, 1),
                InputEvent::sync(),
            ]
        );
        assert!(sink.level(53));
        screen.submit(&[
            TouchPoint { slot: 1, phase: TouchPhase::Down, x: 500, y: 600 },
            TouchPoint { slot: 0, phase: TouchPhase::Move, x: 110, y: 210 },
        ]);
        let got = drain(&mem, &mut events);
        assert_eq!(got.len(), 8, "第二根手指 4 个事件 + 第一根移动 3 个 + 同步；BTN_TOUCH 不应重复发");
        assert_eq!(got[1], InputEvent::new(EV_ABS, ABS_MT_TRACKING_ID, 1));
        assert_eq!(*got.last().unwrap(), InputEvent::sync());

        // 缓冲区只剩 2 个：抬起两根手指需要 6 个事件，多出来的要等驱动补充缓冲区后再送。
        screen.release_all();
        assert_eq!(drain(&mem, &mut events).len(), 2);
        for i in 16..24u64 {
            events.submit(&[Buf { addr: BUFS + i * 8, len: 8, writable: true }]);
        }
        t::notify(&dev, 0);
        let rest = drain(&mem, &mut events);
        assert_eq!(
            rest,
            vec![
                InputEvent::new(EV_ABS, ABS_MT_SLOT, 1),
                InputEvent::new(EV_ABS, ABS_MT_TRACKING_ID, -1),
                InputEvent::new(EV_KEY, BTN_TOUCH, 0),
                InputEvent::sync(),
            ]
        );
    }

    #[test]
    fn keyboard_reports_keys() {
        let mem = GuestMemory::new(0x4000_0000, 1 << 20).unwrap();
        let sink = Arc::new(RecordingSink::default());
        let (device, keyboard) = Keyboard::new();
        let dev = VirtioMmio::new(Box::new(device), mem.clone(), sink.line(54));
        let keys = ask(&dev, CFG_EV_BITS, EV_KEY as u8);
        assert!(has_bit(&keys, KEY_BACK) && has_bit(&keys, KEY_POWER) && has_bit(&keys, KEY_APPSELECT));
        assert!(!has_bit(&keys, BTN_TOUCH));

        let mut events = Driver::new(&mem, 0x4000_0000, 32);
        let status = Driver::new(&mem, 0x4000_8000, 32);
        t::init(&dev, &[&events, &status], 0);
        for i in 0..8u64 {
            events.submit(&[Buf { addr: BUFS + i * 8, len: 8, writable: true }]);
        }
        t::notify(&dev, 0);
        keyboard.tap(KEY_BACK);
        assert_eq!(
            drain(&mem, &mut events),
            vec![
                InputEvent::new(EV_KEY, KEY_BACK, 1),
                InputEvent::sync(),
                InputEvent::new(EV_KEY, KEY_BACK, 0),
                InputEvent::sync(),
            ]
        );
    }
}
