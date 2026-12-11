//! 连接层：握手、包的收发、把一条连接复用成多条流。

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use crate::{Error, Result};

pub(crate) const A_CNXN: u32 = 0x4e58_4e43;
pub(crate) const A_AUTH: u32 = 0x4854_5541;
pub(crate) const A_OPEN: u32 = 0x4e45_504f;
pub(crate) const A_OKAY: u32 = 0x5941_4b4f;
pub(crate) const A_CLSE: u32 = 0x4553_4c43;
pub(crate) const A_WRTE: u32 = 0x4554_5257;
pub(crate) const A_STLS: u32 = 0x534c_5453;

/// 从这个协议版本起，双方都不再计算和检查载荷校验和。
const VERSION_SKIP_CHECKSUM: u32 = 0x0100_0001;
const VERSION: u32 = VERSION_SKIP_CHECKSUM;
pub(crate) const MAX_PAYLOAD: u32 = 1 << 20;
/// 我们实现了的可选功能；只声明真正支持的，否则设备会按没实现的方式和我们说话。
const FEATURES: &str = "shell_v2,cmd,stat_v2";

pub(crate) struct Packet {
    pub command: u32,
    pub arg0: u32,
    pub arg1: u32,
    pub data: Vec<u8>,
}

pub(crate) fn read_packet(reader: &mut dyn Read) -> Result<Packet> {
    let mut header = [0u8; 24];
    reader.read_exact(&mut header)?;
    let word = |i: usize| u32::from_le_bytes(header[i * 4..i * 4 + 4].try_into().unwrap());
    let (command, arg0, arg1, len, magic) = (word(0), word(1), word(2), word(3), word(5));
    if magic != !command {
        return Err(Error::Protocol(format!("包头的校验字段不符（命令 {command:#010x}）")));
    }
    if len > MAX_PAYLOAD {
        return Err(Error::Protocol(format!("载荷 {len} 字节，超过上限")));
    }
    let mut data = vec![0u8; len as usize];
    reader.read_exact(&mut data)?;
    Ok(Packet { command, arg0, arg1, data })
}

pub(crate) fn write_packet(
    writer: &mut dyn Write,
    command: u32,
    arg0: u32,
    arg1: u32,
    data: &[u8],
    checksum: bool,
) -> io::Result<()> {
    const INLINE: usize = 4096;
    let sum = if checksum { data.iter().fold(0u32, |acc, &b| acc.wrapping_add(b as u32)) } else { 0 };
    let mut buf = [0u8; 24 + INLINE];
    for (i, value) in [command, arg0, arg1, data.len() as u32, sum, !command].into_iter().enumerate() {
        buf[i * 4..i * 4 + 4].copy_from_slice(&value.to_le_bytes());
    }
    if data.len() <= INLINE {
        // 小包（确认、关闭、短命令）一次写出去，不让对端先收到半个包。
        buf[24..24 + data.len()].copy_from_slice(data);
        writer.write_all(&buf[..24 + data.len()])
    } else {
        writer.write_all(&buf[..24])?;
        writer.write_all(data)
    }
}

/// 握手时设备报上来的信息。
#[derive(Clone, Debug, Default)]
pub struct DeviceInfo {
    /// 例如 `ro.product.model`。
    pub properties: HashMap<String, String>,
    pub features: HashSet<String>,
    /// 单个数据包最多能带多少字节。
    pub max_payload: usize,
}

fn parse_banner(banner: &[u8], info: &mut DeviceInfo) {
    let text = String::from_utf8_lossy(banner);
    let text = text.trim_end_matches('\0');
    // 形如 `device::ro.product.name=x;ro.product.model=y;features=a,b`。
    let Some(props) = text.splitn(3, ':').nth(2) else { return };
    for item in props.split(';') {
        let Some((key, value)) = item.split_once('=') else { continue };
        if key == "features" {
            info.features = value.split(',').filter(|f| !f.is_empty()).map(str::to_string).collect();
        } else {
            info.properties.insert(key.to_string(), value.to_string());
        }
    }
}

#[derive(Default)]
struct StreamState {
    /// 对端给这条流起的编号；收到对 OPEN 的确认后才有。
    remote_id: Option<u32>,
    /// 对端发来、还没被读走的数据。对端在收到确认前不会再发，所以正常情况下最多一块。
    incoming: VecDeque<Vec<u8>>,
    /// 上一块我们发出去的数据已被确认，可以发下一块。
    write_ready: bool,
    closed: bool,
}

#[derive(Default)]
struct StreamShared {
    state: Mutex<StreamState>,
    changed: Condvar,
}

impl StreamShared {
    fn close(&self) {
        self.state.lock().unwrap().closed = true;
        self.changed.notify_all();
    }
}

#[derive(Default)]
struct Table {
    streams: HashMap<u32, Arc<StreamShared>>,
    /// 连接已经断了；之后再开流直接失败，而不是永远等下去。
    dead: bool,
}

struct Shared {
    writer: Mutex<Box<dyn Write + Send>>,
    table: Mutex<Table>,
    next_id: AtomicU32,
    max_payload: usize,
    checksum: bool,
}

impl Shared {
    fn send(&self, command: u32, arg0: u32, arg1: u32, data: &[u8]) -> io::Result<()> {
        let mut writer = self.writer.lock().unwrap();
        write_packet(&mut **writer, command, arg0, arg1, data, self.checksum)?;
        writer.flush()
    }

    fn stream(&self, local_id: u32) -> Option<Arc<StreamShared>> {
        self.table.lock().unwrap().streams.get(&local_id).cloned()
    }

    fn dispatch(&self, packet: Packet) {
        // 对端的包里 arg0 是它那边的编号，arg1 是我们这边的。
        // 找不到的流是我们已经关掉的（关的时候通知过对端），它路上的包直接丢弃。
        let Some(stream) = self.stream(packet.arg1) else { return };
        match packet.command {
            A_OKAY => {
                let mut state = stream.state.lock().unwrap();
                state.remote_id.get_or_insert(packet.arg0);
                state.write_ready = true;
            }
            A_WRTE => stream.state.lock().unwrap().incoming.push_back(packet.data),
            A_CLSE => {
                self.table.lock().unwrap().streams.remove(&packet.arg1);
                stream.state.lock().unwrap().closed = true;
            }
            _ => return,
        }
        stream.changed.notify_all();
    }

    fn shut_down(&self) {
        let streams: Vec<_> = {
            let mut table = self.table.lock().unwrap();
            table.dead = true;
            table.streams.drain().map(|(_, s)| s).collect()
        };
        for stream in streams {
            stream.close();
        }
    }
}

fn handshake(reader: &mut dyn Read, writer: &mut dyn Write) -> Result<(DeviceInfo, u32)> {
    let banner = format!("host::features={FEATURES}");
    // 版本还没协商出来，这一包带上校验和，新旧设备都认。
    write_packet(writer, A_CNXN, VERSION, MAX_PAYLOAD, banner.as_bytes(), true)?;
    writer.flush()?;
    loop {
        let packet = read_packet(reader)?;
        match packet.command {
            A_CNXN => {
                let version = packet.arg0.min(VERSION);
                let mut info =
                    DeviceInfo { max_payload: packet.arg1.clamp(4096, MAX_PAYLOAD) as usize, ..Default::default() };
                parse_banner(&packet.data, &mut info);
                return Ok((info, version));
            }
            A_AUTH => return Err(Error::AuthRequired),
            A_STLS => return Err(Error::Protocol("设备要求先升级到 TLS，目前不支持".into())),
            // 握手完成前的其它包不该出现，忽略。
            _ => {}
        }
    }
}

/// 一条到 adbd 的连接。可以同时开多条流，也可以在多个线程里共用（`&Adb` 是 `Sync` 的）。
pub struct Adb {
    shared: Arc<Shared>,
    info: DeviceInfo,
    socket: Option<TcpStream>,
}

impl Adb {
    /// 连到 TCP 上的 adbd（模拟器把客户机里的 adbd 转到了主机的一个本地端口）。
    /// `timeout` 同时限制建立连接和握手各自最多等多久。
    pub fn connect_tcp(addr: SocketAddr, timeout: Duration) -> Result<Adb> {
        let socket = TcpStream::connect_timeout(&addr, timeout)?;
        // 协议是一问一答的小包，攒包只会增加延迟。
        socket.set_nodelay(true)?;
        let (mut reader, mut writer) = (socket.try_clone()?, socket.try_clone()?);
        // 超时设在真正用来读的那个句柄上。Windows 上 try_clone 出来的是另一个句柄，在原句柄上
        // 设、清超时管不到它：握手时的超时会一直留着，连接空闲超过 `timeout` 读线程就当它断了。
        reader.set_read_timeout(Some(timeout))?;
        let (info, version) = handshake(&mut reader, &mut writer)?;
        // 握手之后的读是长期阻塞的，不能再超时。
        reader.set_read_timeout(None)?;
        let mut adb = Adb::start(reader, writer, info, version);
        adb.socket = Some(socket);
        Ok(adb)
    }

    /// 在任意一对读写端上握手。读端返回错误或结束时连接视为断开。
    pub fn new<R, W>(mut reader: R, mut writer: W) -> Result<Adb>
    where
        R: Read + Send + 'static,
        W: Write + Send + 'static,
    {
        let (info, version) = handshake(&mut reader, &mut writer)?;
        Ok(Adb::start(reader, writer, info, version))
    }

    fn start<R, W>(mut reader: R, writer: W, info: DeviceInfo, version: u32) -> Adb
    where
        R: Read + Send + 'static,
        W: Write + Send + 'static,
    {
        let shared = Arc::new(Shared {
            writer: Mutex::new(Box::new(writer)),
            table: Mutex::new(Table::default()),
            next_id: AtomicU32::new(1),
            max_payload: info.max_payload,
            checksum: version < VERSION_SKIP_CHECKSUM,
        });
        let for_reader = shared.clone();
        let spawned = thread::Builder::new().name("adb-read".into()).spawn(move || {
            while let Ok(packet) = read_packet(&mut reader) {
                for_reader.dispatch(packet);
            }
            for_reader.shut_down();
        });
        if spawned.is_err() {
            shared.shut_down();
        }
        Adb { shared, info, socket: None }
    }

    pub fn info(&self) -> &DeviceInfo {
        &self.info
    }

    /// 打开设备上的一个服务，例如 `shell:ls`、`sync:`。
    pub fn open(&self, service: &str) -> Result<AdbStream> {
        let mut payload = Vec::with_capacity(service.len() + 1);
        payload.extend_from_slice(service.as_bytes());
        payload.push(0);
        if payload.len() > self.shared.max_payload {
            return Err(Error::Protocol("服务名太长".into()));
        }
        let stream = Arc::new(StreamShared::default());
        let local_id = {
            let mut table = self.shared.table.lock().unwrap();
            if table.dead {
                return Err(io::Error::new(io::ErrorKind::NotConnected, "连接已断开").into());
            }
            // 编号 0 在协议里表示「没有」，跳过。
            let id = loop {
                let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
                if id != 0 && !table.streams.contains_key(&id) {
                    break id;
                }
            };
            table.streams.insert(id, stream.clone());
            id
        };
        if let Err(e) = self.shared.send(A_OPEN, local_id, 0, &payload) {
            self.shared.table.lock().unwrap().streams.remove(&local_id);
            return Err(e.into());
        }
        let mut state = stream.state.lock().unwrap();
        loop {
            if let Some(remote_id) = state.remote_id {
                drop(state);
                return Ok(AdbStream {
                    shared: self.shared.clone(),
                    stream,
                    local_id,
                    remote_id,
                    pending: Vec::new(),
                    pos: 0,
                });
            }
            if state.closed {
                return Err(Error::OpenRefused(service.to_string()));
            }
            state = stream.changed.wait(state).unwrap();
        }
    }
}

impl Drop for Adb {
    fn drop(&mut self) {
        // 读线程阻塞在读上，关掉套接字它才会退出。
        if let Some(socket) = &self.socket {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }
}

/// 一条打开的流。读到 0 字节表示对端关闭了它；丢弃它就是从我们这边关闭。
pub struct AdbStream {
    shared: Arc<Shared>,
    stream: Arc<StreamShared>,
    local_id: u32,
    remote_id: u32,
    pending: Vec<u8>,
    pos: usize,
}

impl AdbStream {
    /// 一次写入最多带多少字节；大块数据按这个大小攒好再写最省往返。
    pub fn max_payload(&self) -> usize {
        self.shared.max_payload
    }
}

impl Read for AdbStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.pos == self.pending.len() {
            let (next, still_open) = {
                let mut state = self.stream.state.lock().unwrap();
                loop {
                    if let Some(data) = state.incoming.pop_front() {
                        break (Some(data), !state.closed);
                    }
                    if state.closed {
                        break (None, false);
                    }
                    state = self.stream.changed.wait(state).unwrap();
                }
            };
            let Some(data) = next else { return Ok(0) };
            if still_open {
                // 数据被取走之后才确认：对端收到确认前不会再发，读得慢就自然形成背压。
                let _ = self.shared.send(A_OKAY, self.local_id, self.remote_id, &[]);
            }
            self.pending = data;
            self.pos = 0;
        }
        let n = buf.len().min(self.pending.len() - self.pos);
        buf[..n].copy_from_slice(&self.pending[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl AdbStream {
    /// 同一条流的写端，给另一个线程用（一个线程一直读、另一个线程随时写时）。
    /// 丢弃它不关闭流；流在 [`AdbStream`] 丢弃时关闭，之后再写会出错。
    pub fn writer(&self) -> AdbWriter {
        AdbWriter {
            shared: self.shared.clone(),
            stream: self.stream.clone(),
            local_id: self.local_id,
            remote_id: self.remote_id,
        }
    }

    fn wait_writable(&self) -> io::Result<()> {
        wait_writable(&self.stream)
    }
}

fn wait_writable(stream: &StreamShared) -> io::Result<()> {
    let mut state = stream.state.lock().unwrap();
    loop {
        if state.closed {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "流已关闭"));
        }
        if state.write_ready {
            return Ok(());
        }
        state = stream.changed.wait(state).unwrap();
    }
}

fn write_chunks(
    shared: &Shared,
    stream: &StreamShared,
    local_id: u32,
    remote_id: u32,
    buf: &[u8],
) -> io::Result<usize> {
    for chunk in buf.chunks(shared.max_payload) {
        // 协议规定上一块被确认之前不能发下一块。
        wait_writable(stream)?;
        stream.state.lock().unwrap().write_ready = false;
        shared.send(A_WRTE, local_id, remote_id, chunk)?;
    }
    Ok(buf.len())
}

impl Write for AdbStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        write_chunks(&self.shared, &self.stream, self.local_id, self.remote_id, buf)
    }

    /// 等到已发出的数据被对端确认。
    fn flush(&mut self) -> io::Result<()> {
        self.wait_writable()
    }
}

/// [`AdbStream::writer`] 给出的写端。
pub struct AdbWriter {
    shared: Arc<Shared>,
    stream: Arc<StreamShared>,
    local_id: u32,
    remote_id: u32,
}

impl Write for AdbWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        write_chunks(&self.shared, &self.stream, self.local_id, self.remote_id, buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        wait_writable(&self.stream)
    }
}

impl Drop for AdbStream {
    fn drop(&mut self) {
        self.shared.table.lock().unwrap().streams.remove(&self.local_id);
        if !self.stream.state.lock().unwrap().closed {
            let _ = self.shared.send(A_CLSE, self.local_id, self.remote_id, &[]);
        }
    }
}
