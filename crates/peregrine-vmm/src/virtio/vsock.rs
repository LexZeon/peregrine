//! virtio-vsock：主机和客户机之间不依赖网络配置的套接字通道。
//!
//! 主要用途是 adb：安卓里有个代理监听 vsock 端口并转到 adbd，主机这边把一个本地 TCP 端口
//! 桥接过去，`adb connect 127.0.0.1:<端口>` 就能用，客户机不需要有 IP 地址。
//!
//! 目前只支持主机发起的流式连接（[`VsockHandle::forward_tcp`]）；客户机发起的连接一律拒绝。

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard, Weak};
use std::thread;

use super::queue::{Chain, Queue};
use super::{device_type, read_config_bytes, Activation, VirtioDevice, VirtioIrq};
use crate::mem::GuestMemory;

/// 主机在 vsock 里的地址。
pub const HOST_CID: u64 = 2;

const RX_QUEUE: u16 = 0;
const TX_QUEUE: u16 = 1;

const HDR: usize = 44;
const TYPE_STREAM: u16 = 1;

const OP_REQUEST: u16 = 1;
const OP_RESPONSE: u16 = 2;
const OP_RST: u16 = 3;
const OP_SHUTDOWN: u16 = 4;
const OP_RW: u16 = 5;
const OP_CREDIT_UPDATE: u16 = 6;
const OP_CREDIT_REQUEST: u16 = 7;

const SHUTDOWN_RCV: u32 = 1;
const SHUTDOWN_SEND: u32 = 2;

/// 我们为每条连接准备的接收缓冲（客户机最多能欠我们这么多还没转给 TCP 的数据）。
const BUF_ALLOC: u32 = 1 << 20;
/// 单个数据包的载荷上限；超过的包是驱动出错，丢弃其多余部分。
const MAX_PAYLOAD: usize = 1 << 20;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Header {
    src_cid: u64,
    dst_cid: u64,
    src_port: u32,
    dst_port: u32,
    len: u32,
    kind: u16,
    op: u16,
    flags: u32,
    buf_alloc: u32,
    fwd_cnt: u32,
}

impl Header {
    fn parse(b: &[u8; HDR]) -> Header {
        let u32_at = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
        Header {
            src_cid: u64::from_le_bytes(b[0..8].try_into().unwrap()),
            dst_cid: u64::from_le_bytes(b[8..16].try_into().unwrap()),
            src_port: u32_at(16),
            dst_port: u32_at(20),
            len: u32_at(24),
            kind: u16::from_le_bytes(b[28..30].try_into().unwrap()),
            op: u16::from_le_bytes(b[30..32].try_into().unwrap()),
            flags: u32_at(32),
            buf_alloc: u32_at(36),
            fwd_cnt: u32_at(40),
        }
    }

    fn bytes(&self) -> [u8; HDR] {
        let mut b = [0u8; HDR];
        b[0..8].copy_from_slice(&self.src_cid.to_le_bytes());
        b[8..16].copy_from_slice(&self.dst_cid.to_le_bytes());
        b[16..20].copy_from_slice(&self.src_port.to_le_bytes());
        b[20..24].copy_from_slice(&self.dst_port.to_le_bytes());
        b[24..28].copy_from_slice(&self.len.to_le_bytes());
        b[28..30].copy_from_slice(&self.kind.to_le_bytes());
        b[30..32].copy_from_slice(&self.op.to_le_bytes());
        b[32..36].copy_from_slice(&self.flags.to_le_bytes());
        b[36..40].copy_from_slice(&self.buf_alloc.to_le_bytes());
        b[40..44].copy_from_slice(&self.fwd_cnt.to_le_bytes());
        b
    }
}

/// 一条连接由（主机端口，客户机端口）标识。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ConnKey {
    host_port: u32,
    guest_port: u32,
}

struct Conn {
    stream: TcpStream,
    established: bool,
    /// 客户机的接收缓冲大小，以及它已经消费掉的字节数（两者一起决定我们还能发多少）。
    peer_buf_alloc: u32,
    peer_fwd_cnt: u32,
    /// 我们已经发给客户机的字节数。
    tx_cnt: u32,
    /// 从客户机收到的字节数，和其中已经写给 TCP 的字节数。
    rx_cnt: u32,
    forwarded: Arc<AtomicU32>,
    /// 上次告诉客户机的 `forwarded`。
    reported: u32,
    /// 通往「写 TCP」线程的管道；丢掉它，线程把剩下的写完就关闭 TCP 的写方向。
    to_host: Option<mpsc::Sender<Vec<u8>>>,
}

impl Conn {
    /// 还能往客户机发多少字节。
    fn credit(&self) -> u32 {
        self.peer_buf_alloc.saturating_sub(self.tx_cnt.wrapping_sub(self.peer_fwd_cnt))
    }
}

/// 等着写进客户机接收队列的东西。
enum Outgoing {
    Control { key: ConnKey, op: u16, flags: u32 },
    Data { key: ConnKey, data: Vec<u8>, sent: usize },
}

struct Active {
    mem: GuestMemory,
    rx: Queue,
    tx: Queue,
    irq: VirtioIrq,
}

struct State {
    active: Option<Active>,
    conns: HashMap<ConnKey, Conn>,
    outbox: VecDeque<Outgoing>,
    next_host_port: u32,
    chain: Chain,
}

struct Core {
    guest_cid: u64,
    state: Mutex<State>,
    /// 任何连接的额度变化或连接消失时唤醒，读 TCP 的线程在这上面等额度。
    credit_changed: Condvar,
}

impl Core {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn header(&self, state: &State, key: ConnKey, op: u16, flags: u32, len: u32) -> Header {
        Header {
            src_cid: HOST_CID,
            dst_cid: self.guest_cid,
            src_port: key.host_port,
            dst_port: key.guest_port,
            len,
            kind: TYPE_STREAM,
            op,
            flags,
            buf_alloc: BUF_ALLOC,
            fwd_cnt: state.conns.get(&key).map_or(0, |c| c.forwarded.load(Ordering::Acquire)),
        }
    }

    /// 把待发的包尽量写进客户机给的接收缓冲区。
    fn flush(&self, state: &mut State) {
        let mut delivered = false;
        loop {
            let Some(front) = state.outbox.front() else { break };
            let (key, op, flags, want) = match front {
                Outgoing::Control { key, op, flags } => (*key, *op, *flags, 0),
                Outgoing::Data { key, data, sent } => (*key, OP_RW, 0, data.len() - *sent),
            };
            let Some(a) = &mut state.active else { break };
            match a.rx.pop_or_arm(&a.mem, &mut state.chain) {
                Ok(true) => {}
                Ok(false) => {
                    log::trace!("vsock: 客户机的接收队列空了，还有 {} 个包等着", state.outbox.len());
                    break;
                }
                Err(e) => {
                    log::warn!("vsock: 接收队列出错：{e:?}");
                    break;
                }
            }
            let capacity: usize = state.chain.writable().map(|b| b.len as usize).sum();
            log::trace!("vsock: 发出 op={op} 端口 {}→{} 载荷 {want} 字节，缓冲区 {capacity} 字节", key.host_port, key.guest_port);
            if capacity < HDR || (want > 0 && capacity == HDR) {
                // 放不下任何有用内容的缓冲区，原样还回去。
                let _ = a.rx.push_used(&a.mem, state.chain.head, 0);
                continue;
            }
            let payload_len = want.min(capacity - HDR);
            let header = self.header(state, key, op, flags, payload_len as u32).bytes();
            let a = state.active.as_mut().unwrap();
            let payload: &[u8] = match state.outbox.front() {
                Some(Outgoing::Data { data, sent, .. }) => &data[*sent..*sent + payload_len],
                _ => &[],
            };
            // 包头和载荷依次铺进这条链的各段缓冲区。
            let mut source = header.iter().chain(payload.iter()).copied();
            let mut written = 0u32;
            let mut scratch = Vec::new();
            for buf in state.chain.writable() {
                scratch.clear();
                scratch.extend(source.by_ref().take(buf.len as usize));
                if scratch.is_empty() {
                    break;
                }
                if a.mem.write(buf.addr, &scratch).is_err() {
                    break;
                }
                written += scratch.len() as u32;
            }
            let _ = a.rx.push_used(&a.mem, state.chain.head, written);
            delivered = true;
            match state.outbox.front_mut() {
                Some(Outgoing::Data { data, sent, .. }) if *sent + payload_len < data.len() => *sent += payload_len,
                _ => {
                    state.outbox.pop_front();
                }
            }
        }
        if delivered {
            if let Some(a) = &mut state.active {
                if a.rx.needs_interrupt(&a.mem).unwrap_or(true) {
                    a.irq.signal_used(RX_QUEUE);
                }
            }
        }
    }

    fn send_control(&self, state: &mut State, key: ConnKey, op: u16, flags: u32) {
        state.outbox.push_back(Outgoing::Control { key, op, flags });
        self.flush(state);
    }

    /// 彻底拆掉一条连接。
    fn remove(&self, state: &mut State, key: ConnKey) {
        if let Some(conn) = state.conns.remove(&key) {
            let _ = conn.stream.shutdown(Shutdown::Both);
        }
        state.outbox.retain(|o| !matches!(o, Outgoing::Data { key: k, .. } if *k == key));
        self.credit_changed.notify_all();
    }

    /// 主机这边来了一条 TCP 连接，要接到客户机的 `guest_port` 上。
    fn connect(self: &Arc<Self>, stream: TcpStream, guest_port: u32) {
        let mut state = self.lock();
        if state.active.is_none() {
            // 客户机的驱动还没起来，连了也没人应。
            log::debug!("vsock: 客户机的驱动还没就绪，拒绝到端口 {guest_port} 的连接");
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }
        let key = loop {
            let host_port = state.next_host_port;
            // 主机端口从 1024 以上循环分配。
            state.next_host_port = if host_port == u32::MAX { 1024 } else { host_port + 1 };
            let key = ConnKey { host_port, guest_port };
            if !state.conns.contains_key(&key) {
                break key;
            }
        };
        state.conns.insert(
            key,
            Conn {
                stream,
                established: false,
                peer_buf_alloc: 0,
                peer_fwd_cnt: 0,
                tx_cnt: 0,
                rx_cnt: 0,
                forwarded: Arc::new(AtomicU32::new(0)),
                reported: 0,
                to_host: None,
            },
        );
        log::debug!("vsock: 请求连接 主机端口 {} → 客户机端口 {}", key.host_port, key.guest_port);
        self.send_control(&mut state, key, OP_REQUEST, 0);
    }

    /// 客户机接受了连接：开始双向搬数据。
    fn establish(self: &Arc<Self>, state: &mut State, key: ConnKey) {
        let Some(conn) = state.conns.get_mut(&key) else { return };
        if conn.established {
            return;
        }
        let (Ok(reader), Ok(mut writer)) = (conn.stream.try_clone(), conn.stream.try_clone()) else {
            self.send_control(state, key, OP_RST, 0);
            self.remove(state, key);
            return;
        };
        conn.established = true;
        let (to_host, from_guest) = mpsc::channel::<Vec<u8>>();
        conn.to_host = Some(to_host);
        let forwarded = conn.forwarded.clone();

        // 客户机 → TCP。
        let core = Arc::downgrade(self);
        let _ = thread::Builder::new().name("vsock-out".into()).spawn(move || {
            for data in from_guest {
                if writer.write_all(&data).is_err() {
                    break;
                }
                forwarded.fetch_add(data.len() as u32, Ordering::AcqRel);
                let Some(core) = core.upgrade() else { return };
                core.report_credit(key);
            }
            let _ = writer.shutdown(Shutdown::Write);
        });

        // TCP → 客户机。
        let core = Arc::downgrade(self);
        let _ = thread::Builder::new().name("vsock-in".into()).spawn(move || pump_from_host(core, key, reader));
    }

    /// 数据转给 TCP 之后，及时告诉客户机我们腾出了多少，免得它用完额度停下来等。
    ///
    /// 客户机能连着发多少不只看我们给的 `buf_alloc`：新一些的 Linux 把发送额度封顶在它自己的
    /// 缓冲区大小上（默认 256 KiB），所以回报的间隔要按两者中较小的那个来算。攒到窗口的四分之一
    /// 就报一次：再勤也只是多几个包，报晚了两头会互相等。
    fn report_credit(&self, key: ConnKey) {
        let mut state = self.lock();
        let Some(conn) = state.conns.get_mut(&key) else { return };
        let forwarded = conn.forwarded.load(Ordering::Acquire);
        let window = BUF_ALLOC.min(conn.peer_buf_alloc);
        if forwarded.wrapping_sub(conn.reported) >= (window / 4).max(1) {
            conn.reported = forwarded;
            self.send_control(&mut state, key, OP_CREDIT_UPDATE, 0);
        }
    }

    /// 处理客户机发来的一个包。
    fn receive(self: &Arc<Self>, state: &mut State, hdr: Header, payload: Vec<u8>) {
        let key = ConnKey { host_port: hdr.dst_port, guest_port: hdr.src_port };
        log::trace!(
            "vsock: 收到 op={} {}:{} → {}:{} len={} flags={:#x} buf_alloc={} fwd_cnt={}",
            hdr.op, hdr.src_cid, hdr.src_port, hdr.dst_cid, hdr.dst_port, hdr.len, hdr.flags, hdr.buf_alloc, hdr.fwd_cnt
        );
        if hdr.dst_cid != HOST_CID || hdr.kind != TYPE_STREAM {
            if hdr.op != OP_RST {
                self.send_control(state, key, OP_RST, 0);
            }
            return;
        }
        let Some(conn) = state.conns.get_mut(&key) else {
            // 不认识的连接（包括客户机主动发起的）：拒绝。
            if hdr.op != OP_RST {
                self.send_control(state, key, OP_RST, 0);
            }
            return;
        };
        conn.peer_buf_alloc = hdr.buf_alloc;
        conn.peer_fwd_cnt = hdr.fwd_cnt;
        self.credit_changed.notify_all();

        match hdr.op {
            OP_RESPONSE => self.establish(state, key),
            OP_RW => {
                conn.rx_cnt = conn.rx_cnt.wrapping_add(payload.len() as u32);
                let alive = conn.to_host.as_ref().is_some_and(|tx| tx.send(payload).is_ok());
                if !alive {
                    self.send_control(state, key, OP_RST, 0);
                    self.remove(state, key);
                }
            }
            OP_CREDIT_REQUEST => {
                conn.reported = conn.forwarded.load(Ordering::Acquire);
                self.send_control(state, key, OP_CREDIT_UPDATE, 0);
            }
            OP_CREDIT_UPDATE => {}
            OP_SHUTDOWN => {
                if hdr.flags & SHUTDOWN_SEND != 0 {
                    // 客户机不再发了：把已经收到的写完，然后关掉 TCP 的写方向。
                    conn.to_host = None;
                }
                if hdr.flags & SHUTDOWN_RCV != 0 {
                    let _ = conn.stream.shutdown(Shutdown::Read);
                }
                if hdr.flags & (SHUTDOWN_SEND | SHUTDOWN_RCV) == SHUTDOWN_SEND | SHUTDOWN_RCV {
                    self.send_control(state, key, OP_RST, 0);
                    // 连接记录可以删了；写线程手里有自己的套接字副本，会把剩余数据写完。
                    if let Some(conn) = state.conns.remove(&key) {
                        drop(conn);
                    }
                    self.credit_changed.notify_all();
                }
            }
            OP_RST => self.remove(state, key),
            _ => {
                self.send_control(state, key, OP_RST, 0);
                self.remove(state, key);
            }
        }
    }
}

/// 把 TCP 来的数据按客户机给的额度喂给它。
fn pump_from_host(core: Weak<Core>, key: ConnKey, mut reader: TcpStream) {
    let mut buf = vec![0u8; 64 << 10];
    loop {
        // 等到有额度。
        let allowed = {
            let Some(core) = core.upgrade() else { return };
            let mut state = core.lock();
            loop {
                match state.conns.get(&key) {
                    None => return,
                    Some(conn) if conn.credit() > 0 => break conn.credit() as usize,
                    Some(_) => state = core.credit_changed.wait(state).unwrap(),
                }
            }
        };
        let n = match reader.read(&mut buf[..allowed.min(64 << 10)]) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => 0,
        };
        let Some(core) = core.upgrade() else { return };
        let mut state = core.lock();
        let Some(conn) = state.conns.get_mut(&key) else { return };
        if n == 0 {
            // 主机这边不再发了；告诉客户机，等它那边收尾后发 RST 回来再拆连接。
            core.send_control(&mut state, key, OP_SHUTDOWN, SHUTDOWN_SEND);
            return;
        }
        conn.tx_cnt = conn.tx_cnt.wrapping_add(n as u32);
        state.outbox.push_back(Outgoing::Data { key, data: buf[..n].to_vec(), sent: 0 });
        core.flush(&mut state);
    }
}

/// 主机侧操作 vsock 的句柄。
#[derive(Clone)]
pub struct VsockHandle {
    core: Arc<Core>,
}

impl VsockHandle {
    /// 在主机上监听 `listen`（端口填 0 表示让系统挑），每来一条 TCP 连接就接到客户机的
    /// vsock 端口 `guest_port`。返回实际监听的地址。
    pub fn forward_tcp(&self, listen: SocketAddr, guest_port: u32) -> io::Result<SocketAddr> {
        let listener = TcpListener::bind(listen)?;
        let local = listener.local_addr()?;
        let core = Arc::downgrade(&self.core);
        thread::Builder::new().name("vsock-listen".into()).spawn(move || {
            for stream in listener.incoming() {
                let Some(core) = core.upgrade() else { return };
                if let Ok(stream) = stream {
                    // 这是交互式流量（adb shell），不要攒包。
                    let _ = stream.set_nodelay(true);
                    core.connect(stream, guest_port);
                }
            }
        })?;
        Ok(local)
    }
}

pub struct Vsock {
    core: Arc<Core>,
    config: [u8; 8],
}

impl Vsock {
    /// `guest_cid` 是客户机在 vsock 里的地址，通常取 3。
    pub fn new(guest_cid: u64) -> (Vsock, VsockHandle) {
        let core = Arc::new(Core {
            guest_cid,
            state: Mutex::new(State {
                active: None,
                conns: HashMap::new(),
                outbox: VecDeque::new(),
                next_host_port: 1024,
                chain: Chain::default(),
            }),
            credit_changed: Condvar::new(),
        });
        (Vsock { core: core.clone(), config: guest_cid.to_le_bytes() }, VsockHandle { core })
    }

    fn drop_everything(&self) {
        let mut state = self.core.lock();
        state.active = None;
        for (_, conn) in state.conns.drain() {
            let _ = conn.stream.shutdown(Shutdown::Both);
        }
        state.outbox.clear();
        self.core.credit_changed.notify_all();
    }
}

impl VirtioDevice for Vsock {
    fn device_type(&self) -> u32 {
        device_type::VSOCK
    }

    fn features(&self) -> u64 {
        0
    }

    fn queue_sizes(&self) -> &[u16] {
        // 接收（主机 → 客户机）、发送、事件。
        &[256, 256, 16]
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        read_config_bytes(&self.config, offset, data);
    }

    fn activate(&mut self, mut a: Activation) {
        self.drop_everything();
        let tx = a.queues.remove(TX_QUEUE as usize);
        let rx = a.queues.remove(RX_QUEUE as usize);
        self.core.lock().active = Some(Active { mem: a.mem, rx, tx, irq: a.irq });
    }

    fn notify(&mut self, queue: u16) {
        let mut guard = self.core.lock();
        let state = &mut *guard;
        match queue {
            // 客户机补充了接收缓冲区。
            0 => self.core.flush(state),
            1 => {
                let mut header = [0u8; HDR];
                loop {
                    let Some(a) = &mut state.active else { return };
                    match a.tx.pop_or_arm(&a.mem, &mut state.chain) {
                        Ok(true) => {}
                        _ => break,
                    }
                    // 包头在前，载荷在后，两者都可能跨多段缓冲区。
                    let mut filled = 0usize;
                    let mut payload = Vec::new();
                    let mut ok = true;
                    for b in state.chain.readable() {
                        let (mut addr, mut len) = (b.addr, b.len as usize);
                        if filled < HDR {
                            let n = (HDR - filled).min(len);
                            ok &= a.mem.read(addr, &mut header[filled..filled + n]).is_ok();
                            filled += n;
                            addr += n as u64;
                            len -= n;
                        }
                        let room = MAX_PAYLOAD - payload.len();
                        let n = len.min(room);
                        if n > 0 {
                            let at = payload.len();
                            payload.resize(at + n, 0);
                            ok &= a.mem.read(addr, &mut payload[at..]).is_ok();
                        }
                    }
                    let _ = a.tx.push_used(&a.mem, state.chain.head, 0);
                    if ok && filled == HDR {
                        let hdr = Header::parse(&header);
                        payload.truncate(hdr.len as usize);
                        self.core.receive(state, hdr, payload);
                    }
                }
                if let Some(a) = &mut state.active {
                    if a.tx.needs_interrupt(&a.mem).unwrap_or(true) {
                        a.irq.signal_used(TX_QUEUE);
                    }
                }
            }
            _ => {}
        }
    }

    fn reset(&mut self) {
        self.drop_everything();
    }
}

impl Drop for Vsock {
    fn drop(&mut self) {
        self.drop_everything();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::irq::testing::RecordingSink;
    use crate::virtio::mmio::{testing as t, VirtioMmio};
    use crate::virtio::queue::testing::Driver;
    use crate::virtio::queue::Buf;
    use std::time::{Duration, Instant};

    const RX_BUFS: u64 = 0x4010_0000;
    const TX_BUF: u64 = 0x4020_0000;
    const RX_BUF_SIZE: u32 = 4096;

    /// 扮演客户机里的 vsock 驱动。
    struct Guest {
        mem: GuestMemory,
        dev: VirtioMmio,
        rx: Driver,
        tx: Driver,
        next_rx: u64,
    }

    impl Guest {
        fn new() -> (Guest, VsockHandle) {
            let mem = GuestMemory::new(0x4000_0000, 8 << 20).unwrap();
            let sink = Arc::new(RecordingSink::default());
            let (device, handle) = Vsock::new(3);
            let dev = VirtioMmio::new(Box::new(device), mem.clone(), sink.line(55));
            let rx = Driver::new(&mem, 0x4000_0000, 64);
            let tx = Driver::new(&mem, 0x4000_8000, 64);
            let event = Driver::new(&mem, 0x4001_0000, 16);
            t::init(&dev, &[&rx, &tx, &event], 0);
            assert_eq!(t::config(&dev, 0, 8), 3, "配置空间里是客户机的 CID");
            let mut guest = Guest { mem, dev, rx, tx, next_rx: 0 };
            guest.refill(32);
            (guest, handle)
        }

        fn refill(&mut self, count: u64) {
            for _ in 0..count {
                let addr = RX_BUFS + (self.next_rx % 512) * RX_BUF_SIZE as u64;
                self.next_rx += 1;
                self.rx.submit(&[Buf { addr, len: RX_BUF_SIZE, writable: true }]);
            }
            t::notify(&self.dev, 0);
        }

        /// 等主机发来下一个包。
        fn recv(&mut self) -> (Header, Vec<u8>) {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Some((head, written)) = self.rx.take_used() {
                    // 链头下标与提交顺序一一对应（每条链只有一个描述符）。
                    let index = self.rx.last_used.wrapping_sub(1) as u64;
                    let _ = head;
                    let addr = RX_BUFS + (index % 512) * RX_BUF_SIZE as u64;
                    let mut raw = vec![0u8; written as usize];
                    self.mem.read(addr, &mut raw).unwrap();
                    let hdr = Header::parse(raw[..HDR].try_into().unwrap());
                    assert_eq!(hdr.len as usize, raw.len() - HDR);
                    return (hdr, raw[HDR..].to_vec());
                }
                assert!(Instant::now() < deadline, "等主机的包超时");
                thread::sleep(Duration::from_millis(1));
            }
        }

        fn send(&mut self, hdr: Header, payload: &[u8]) {
            self.mem.write(TX_BUF, &hdr.bytes()).unwrap();
            self.mem.write(TX_BUF + HDR as u64, payload).unwrap();
            self.tx.submit(&[
                Buf { addr: TX_BUF, len: HDR as u32, writable: false },
                Buf { addr: TX_BUF + HDR as u64, len: payload.len() as u32, writable: false },
            ]);
            t::notify(&self.dev, 1);
            assert!(self.tx.take_used().is_some());
        }

        fn reply(&mut self, to: &Header, op: u16, flags: u32, payload: &[u8], fwd_cnt: u32) {
            let hdr = Header {
                src_cid: 3,
                dst_cid: HOST_CID,
                src_port: to.dst_port,
                dst_port: to.src_port,
                len: payload.len() as u32,
                kind: TYPE_STREAM,
                op,
                flags,
                buf_alloc: 8192,
                fwd_cnt,
            };
            self.send(hdr, payload);
        }
    }

    #[test]
    fn credit_is_reported_before_the_guest_runs_out() {
        let (mut guest, handle) = Guest::new();
        let addr = handle.forward_tcp("127.0.0.1:0".parse().unwrap(), 5555).unwrap();
        let mut tcp = TcpStream::connect(addr).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (request, _) = guest.recv();
        guest.reply(&request, OP_RESPONSE, 0, &[], 0);

        // 这个客户机自己的缓冲区是 8192 字节：它连着发的量以此为限，所以每转出 2048 字节就该报一次。
        // 一口气发 3 个 1000 字节，期间不给主机任何别的机会带回 fwd_cnt。
        let chunk = [0x5au8; 1000];
        for _ in 0..3 {
            guest.reply(&request, OP_RW, 0, &chunk, 0);
        }
        let (update, _) = guest.recv();
        assert_eq!((update.op, update.fwd_cnt, update.buf_alloc), (OP_CREDIT_UPDATE, 3000, BUF_ALLOC));
        let mut buf = [0u8; 3000];
        tcp.read_exact(&mut buf).unwrap();
        assert!(buf.iter().all(|b| *b == 0x5a));

        // 再发两块：累计只多了 2000，还不到下一次回报的门槛。
        for _ in 0..2 {
            guest.reply(&request, OP_RW, 0, &chunk, 0);
        }
        tcp.read_exact(&mut buf[..2000]).unwrap();
        thread::sleep(Duration::from_millis(50));
        assert!(guest.rx.take_used().is_none());
        guest.reply(&request, OP_RW, 0, &chunk, 0);
        assert_eq!(guest.recv().0.fwd_cnt, 6000);
    }

    #[test]
    fn tcp_connection_is_bridged_both_ways_with_flow_control() {
        let (mut guest, handle) = Guest::new();
        let addr = handle.forward_tcp("127.0.0.1:0".parse().unwrap(), 6520).unwrap();
        let mut tcp = TcpStream::connect(addr).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();

        // 主机发起连接。
        let (request, _) = guest.recv();
        assert_eq!((request.op, request.dst_port, request.dst_cid, request.src_cid), (OP_REQUEST, 6520, 3, HOST_CID));
        assert_eq!(request.buf_alloc, BUF_ALLOC);
        guest.reply(&request, OP_RESPONSE, 0, &[], 0);

        // 主机 → 客户机：发 20000 字节，但客户机只给了 8192 的额度，而且每个接收缓冲区只有 4096。
        let sent: Vec<u8> = (0..20000u32).map(|i| (i % 251) as u8).collect();
        tcp.write_all(&sent).unwrap();
        let mut got = Vec::new();
        while got.len() < 8192 {
            let (hdr, data) = guest.recv();
            assert_eq!(hdr.op, OP_RW);
            assert!(data.len() <= RX_BUF_SIZE as usize - HDR, "载荷必须装得进一个接收缓冲区");
            got.extend(data);
        }
        assert_eq!(got.len(), 8192, "额度用完前不能多发");
        thread::sleep(Duration::from_millis(50));
        assert!(guest.rx.take_used().is_none(), "没有额度时主机必须停下来等");
        // 客户机消费完了，给出新的额度；剩下的数据陆续到达。
        guest.reply(&request, OP_CREDIT_UPDATE, 0, &[], 8192);
        while got.len() < 16384 {
            got.extend(guest.recv().1);
        }
        guest.reply(&request, OP_CREDIT_UPDATE, 0, &[], 16384);
        while got.len() < sent.len() {
            got.extend(guest.recv().1);
        }
        assert_eq!(got, sent);

        // 客户机 → 主机。
        guest.reply(&request, OP_RW, 0, b"hello from guest", 20000);
        let mut buf = [0u8; 16];
        tcp.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"hello from guest");

        // 客户机问额度，主机如实回答已经转出去的字节数。转发线程是先把数据写进 TCP、再记账的，
        // 上面读到数据时那笔账可能还差一步没记上（Windows 真机上撞到过），所以给它一点时间。
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            guest.reply(&request, OP_CREDIT_REQUEST, 0, &[], 20000);
            let (update, _) = guest.recv();
            assert_eq!((update.op, update.buf_alloc), (OP_CREDIT_UPDATE, BUF_ALLOC));
            if update.fwd_cnt == 16 {
                break;
            }
            assert_eq!(update.fwd_cnt, 0, "转出去的字节数只能是 0（还没记账）或 16");
            assert!(std::time::Instant::now() < deadline, "转发了 16 字节，账却一直没记上");
            thread::sleep(Duration::from_millis(5));
        }

        // 主机关闭写方向 → 客户机收到 SHUTDOWN；客户机回 RST → TCP 这边读到结束。
        tcp.shutdown(Shutdown::Write).unwrap();
        let (shutdown, _) = guest.recv();
        assert_eq!((shutdown.op, shutdown.flags), (OP_SHUTDOWN, SHUTDOWN_SEND));
        guest.reply(&request, OP_RST, 0, &[], 20000);
        assert_eq!(tcp.read(&mut buf).unwrap(), 0);
    }

    #[test]
    fn guest_refusal_closes_the_tcp_side_and_unknown_packets_get_reset() {
        let (mut guest, handle) = Guest::new();
        let addr = handle.forward_tcp("127.0.0.1:0".parse().unwrap(), 6520).unwrap();
        let mut tcp = TcpStream::connect(addr).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (request, _) = guest.recv();
        // 客户机那个端口没人监听。
        guest.reply(&request, OP_RST, 0, &[], 0);
        assert_eq!(tcp.read(&mut [0u8; 8]).unwrap_or(0), 0, "TCP 连接应被关闭");

        // 客户机主动发起的连接目前一律拒绝。
        let stray = Header {
            src_cid: 3,
            dst_cid: HOST_CID,
            src_port: 4444,
            dst_port: 9999,
            kind: TYPE_STREAM,
            op: OP_REQUEST,
            ..Header::default()
        };
        guest.send(stray, &[]);
        let (reset, _) = guest.recv();
        assert_eq!((reset.op, reset.src_port, reset.dst_port), (OP_RST, 9999, 4444));
    }
}
