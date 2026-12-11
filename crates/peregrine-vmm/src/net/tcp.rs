//! TCP：客户机发起的连接在 VMM 里终结，再用主机的非阻塞套接字转出去。
//!
//! 面向客户机的那一半协议栈是 smoltcp，但只拿它当 TCP 状态机用：每条连接一个只装着一个
//! 套接字的 `SocketSet`，找连接靠我们自己的哈希表，所以收一个段的开销与连接总数无关。
//!
//! 一条连接的一生：
//!
//! 1. 客户机的 SYN 到了：记下这个 SYN，开始连主机那头（非阻塞）。此时不回 SYN|ACK。
//! 2. 主机那头连上了：现建一个监听在「客户机想连的那个地址和端口」上的 smoltcp 套接字，
//!    把记下的 SYN 交给它，它回 SYN|ACK。连不上则让 smoltcp 回 RST，客户机看到的是
//!    「连接被拒绝」而不是「连上了又断」。
//! 3. 两个方向搬数据。两头都靠各自的缓冲区反压：主机写不动时数据留在 smoltcp 的接收缓冲区，
//!    通告给客户机的窗口随之收窄；客户机收不动时数据留在发送缓冲区，我们不再从主机套接字读。
//! 4. 任一方向的 FIN 只关那个方向（半关闭）；RST 和出错则两头都拆。

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4};
use std::time::Duration;

use mio::event::Event;
use mio::net::TcpStream;
use mio::{Interest, Registry};
use smoltcp::iface::{Config, Interface, PollResult, SocketHandle, SocketSet};
use smoltcp::phy::{Checksum, Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp::{Socket, SocketBuffer, State};
use smoltcp::time::{Duration as SmolDuration, Instant as SmolInstant};
use smoltcp::wire::{HardwareAddress, IpAddress, IpCidr, IpListenEndpoint};

use super::frames::OutQueue;
use super::nat::{token, Kind};
use super::wire::{self, ETH_HLEN, IPV4_HLEN, PROTO_TCP};
use crate::virtio::net::PartialCsum;

/// 每条连接两个方向各一个这么大的缓冲区。客户机 → 主机方向的缓冲区同时也是我们向客户机
/// 通告的接收窗口上限。大 MTU 下一个段就有 64 KB，缓冲区太小会让两边走走停停。
/// 内存按需提交：没传过多少数据的连接只占用它碰过的那几页。
const BUFFER: usize = 1 << 20;

const FIN: u8 = 0x01;
const SYN: u8 = 0x02;
const RST: u8 = 0x04;
const ACK: u8 = 0x10;

/// 一条连接：客户机一侧的地址，和它想连的（虚拟网络里看到的）对端地址。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Flow {
    pub guest: SocketAddrV4,
    pub remote: SocketAddrV4,
}

/// 新连接该怎么处理。
pub(crate) enum Route {
    /// 连到这个主机地址。
    Connect(SocketAddr),
    /// 拒绝：给客户机回 RST。
    Refuse,
}

enum Phase {
    /// 等主机那头连上。`syn` 是客户机发来的那个 SYN（整个 IP 包）。
    Connecting { syn: Vec<u8> },
    Open { sockets: SocketSet<'static>, handle: SocketHandle },
}

struct Conn {
    flow: Flow,
    stream: TcpStream,
    phase: Phase,
    /// mio 是边沿触发的：事件来了记在这里，读写到 `WouldBlock` 才清掉。
    host_readable: bool,
    host_writable: bool,
    /// 主机那头不再发数据了（读到了 EOF）。
    host_eof: bool,
    /// 已经让 smoltcp 在数据发完后给客户机发 FIN。
    fin_queued: bool,
    /// 见到过客户机的 FIN。
    guest_fin: bool,
    /// 已经关掉主机连接的写方向。
    host_shut_wr: bool,
    /// 主机连接出错了（已经让 smoltcp 给客户机发 RST）。
    host_dead: bool,
    /// TCP 层面已经结束，只剩把客户机最后发来的数据写给主机。
    draining: bool,
    dirty: bool,
    /// smoltcp 要求最迟在这个时刻再处理一次这条连接（重传等定时器）。
    deadline: Option<SmolInstant>,
}

enum Verdict {
    Keep(Option<SmolInstant>),
    /// 还有东西要发给客户机，但输出队列满了。
    Blocked,
    /// 连接结束。`reset` 表示主机那头要用 RST 关闭。
    Remove { reset: bool },
}

pub(crate) struct TcpNat {
    iface: Interface,
    mtu: usize,
    conns: Vec<Option<Conn>>,
    free: Vec<usize>,
    flows: HashMap<Flow, usize>,
    /// 有活要干的连接。
    dirty: VecDeque<usize>,
    /// 空的套接字集合：把不属于任何连接的段交给 smoltcp 时用，它会按规范回 RST。
    nobody: SocketSet<'static>,
    /// 所有连接的 `deadline` 里最早的一个（可能偏早，到时候再重算）。
    next_timer: Option<SmolInstant>,
    /// 同时存在的连接数上限（每条连接占主机一个文件描述符）。超过后新连接直接被拒绝。
    max_conns: usize,
}

impl TcpNat {
    pub fn new(gateway: Ipv4Addr, prefix_len: u8, mtu: usize, seed: u64, max_conns: usize) -> TcpNat {
        let mut config = Config::new(HardwareAddress::Ip);
        config.random_seed = seed;
        let mut iface = Interface::new(config, &mut CapsOnly(mtu), SmolInstant::from_micros(0));
        // 客户机想连的任何地址都由我们来应答。
        iface.set_any_ip(true);
        // 接口地址只用来判断子网广播地址，收发并不依赖它。
        iface.update_ip_addrs(|addrs| {
            let _ = addrs.push(IpCidr::new(IpAddress::Ipv4(gateway), prefix_len));
        });
        TcpNat {
            iface,
            mtu,
            conns: Vec::new(),
            free: Vec::new(),
            flows: HashMap::new(),
            dirty: VecDeque::new(),
            nobody: SocketSet::new(Vec::new()),
            next_timer: None,
            max_conns,
        }
    }

    /// 当前的连接数（含正在连接的）。
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.flows.len()
    }

    /// 客户机发来的一个 TCP 段。`packet` 是整个 IP 包，`flags` 是 TCP 首部里的标志字节。
    /// 只有新连接才会调用 `route`。
    #[allow(clippy::too_many_arguments)]
    pub fn segment(
        &mut self,
        packet: &[u8],
        flow: Flow,
        flags: u8,
        route: impl FnOnce() -> Route,
        registry: &Registry,
        out: &mut OutQueue,
        now: SmolInstant,
    ) {
        if let Some(&id) = self.flows.get(&flow) {
            let Some(conn) = self.conns[id].as_mut() else { return };
            match &mut conn.phase {
                // 还在等主机那头：客户机重传的 SYN 不用理；它要是不想连了（RST），我们也不必再连。
                Phase::Connecting { .. } => {
                    if flags & RST != 0 {
                        self.remove(id, registry, false);
                    }
                }
                Phase::Open { sockets, .. } => {
                    feed(&mut self.iface, packet, sockets, out, self.mtu, now);
                    if !conn.dirty {
                        conn.dirty = true;
                        self.dirty.push_back(id);
                    }
                }
            }
            return;
        }

        if flags & (SYN | ACK | RST | FIN) != SYN {
            // 不属于任何连接、又不是新连接的开头：回 RST（对方自己就是 RST 时 smoltcp 不会再回）。
            self.reject(packet, out, now);
            return;
        }
        let target = match route() {
            Route::Connect(target) if self.flows.len() < self.max_conns && flow.remote.port() != 0 => target,
            _ => {
                self.reject(packet, out, now);
                return;
            }
        };
        let id = self.free.pop().unwrap_or_else(|| {
            self.conns.push(None);
            self.conns.len() - 1
        });
        let registered = TcpStream::connect(target).and_then(|mut stream| {
            registry.register(&mut stream, token(Kind::Tcp, id), Interest::READABLE | Interest::WRITABLE)?;
            Ok(stream)
        });
        match registered {
            Ok(stream) => {
                self.conns[id] = Some(Conn {
                    flow,
                    stream,
                    phase: Phase::Connecting { syn: packet.to_vec() },
                    host_readable: false,
                    host_writable: false,
                    host_eof: false,
                    fin_queued: false,
                    guest_fin: false,
                    host_shut_wr: false,
                    host_dead: false,
                    draining: false,
                    dirty: false,
                    deadline: None,
                });
                self.flows.insert(flow, id);
            }
            Err(e) => {
                // 立刻就失败了（没有路由、文件描述符用完等）。
                log::debug!("net: 连接 {target} 失败: {e}");
                self.free.push(id);
                self.reject(packet, out, now);
            }
        }
    }

    /// 让 smoltcp 对这个段回 RST。
    fn reject(&mut self, packet: &[u8], out: &mut OutQueue, now: SmolInstant) {
        feed(&mut self.iface, packet, &mut self.nobody, out, self.mtu, now);
    }

    /// 主机套接字上来了事件。
    pub fn event(&mut self, id: usize, ev: &Event, registry: &Registry, out: &mut OutQueue, now: SmolInstant) {
        let Some(conn) = self.conns.get_mut(id).and_then(Option::as_mut) else { return };
        // 出错或对端关闭时两个方向都去试一下，读写调用会把具体情况告诉我们。
        let closed = ev.is_error() || ev.is_read_closed() || ev.is_write_closed();
        conn.host_readable |= ev.is_readable() || closed;
        conn.host_writable |= ev.is_writable() || closed;
        if matches!(conn.phase, Phase::Connecting { .. }) {
            self.finish_connect(id, closed, registry, out, now);
        } else if !conn.dirty {
            conn.dirty = true;
            self.dirty.push_back(id);
        }
    }

    /// 主机那头的连接有了结果。
    fn finish_connect(&mut self, id: usize, closed: bool, registry: &Registry, out: &mut OutQueue, now: SmolInstant) {
        let Some(conn) = self.conns[id].as_mut() else { return };
        let Phase::Connecting { syn } = &mut conn.phase else { return };
        let result = match conn.stream.take_error() {
            Ok(None) => match conn.stream.peer_addr() {
                Ok(_) => Ok(()),
                // 事件是别的原因触发的，连接还在进行中，接着等。
                Err(e) if still_connecting(&e) && !closed => return,
                Err(e) => Err(e),
            },
            Ok(Some(e)) | Err(e) => Err(e),
        };
        let syn = std::mem::take(syn);
        if let Err(e) = result {
            log::debug!("net: 连接 {} 失败: {e}", conn.flow.remote);
            self.remove(id, registry, false);
            self.reject(&syn, out, now);
            return;
        }

        // 我们只是转发，什么时候发、发多大由两头的应用和内核决定，不要再攒一道。
        let _ = conn.stream.set_nodelay(true);
        let mut socket = Socket::new(SocketBuffer::new(vec![0u8; BUFFER]), SocketBuffer::new(vec![0u8; BUFFER]));
        socket.set_nagle_enabled(false);
        // 每处理完一批客户机的段就回一次 ACK（见 `pump`），不需要再靠定时器延迟。
        socket.set_ack_delay(None);
        let endpoint = IpListenEndpoint { addr: Some(IpAddress::Ipv4(*conn.flow.remote.ip())), port: conn.flow.remote.port() };
        if socket.listen(endpoint).is_err() {
            self.remove(id, registry, false);
            return;
        }
        let mut sockets = SocketSet::new(Vec::with_capacity(1));
        let handle = sockets.add(socket);
        // 套接字收到当初记下的 SYN，进入 SYN-RECEIVED；SYN|ACK 在接下来的 `pump` 里发出。
        feed(&mut self.iface, &syn, &mut sockets, out, self.mtu, now);
        conn.phase = Phase::Open { sockets, handle };
        // 连上了就一定可写；可读与否试一次便知。
        conn.host_writable = true;
        conn.host_readable = true;
        if !conn.dirty {
            conn.dirty = true;
            self.dirty.push_back(id);
        }
    }

    /// 处理所有有活要干的连接，直到干完或输出队列满。
    pub fn service(&mut self, registry: &Registry, out: &mut OutQueue, now: SmolInstant) {
        // 每条连接一轮只处理一次，被队列挡住的留到下一轮，保证这里一定会返回。
        let mut budget = self.dirty.len();
        while budget > 0 && out.has_bulk_room() {
            budget -= 1;
            let Some(id) = self.dirty.pop_front() else { break };
            let Some(conn) = self.conns[id].as_mut() else { continue };
            conn.dirty = false;
            match pump(&mut self.iface, conn, out, self.mtu, now) {
                Verdict::Keep(deadline) => {
                    conn.deadline = deadline;
                    if let Some(t) = deadline {
                        self.next_timer = Some(self.next_timer.map_or(t, |n| n.min(t)));
                    }
                }
                Verdict::Blocked => {
                    conn.dirty = true;
                    self.dirty.push_back(id);
                }
                Verdict::Remove { reset } => self.remove(id, registry, reset),
            }
        }
    }

    /// 把定时器到期的连接标记为待处理。
    pub fn run_timers(&mut self, now: SmolInstant) {
        if self.next_timer.is_none_or(|t| t > now) {
            return;
        }
        let mut next: Option<SmolInstant> = None;
        for (id, slot) in self.conns.iter_mut().enumerate() {
            let Some(conn) = slot else { continue };
            match conn.deadline {
                Some(t) if t <= now => {
                    conn.deadline = None;
                    if !conn.dirty {
                        conn.dirty = true;
                        self.dirty.push_back(id);
                    }
                }
                Some(t) => next = Some(next.map_or(t, |n| n.min(t))),
                None => {}
            }
        }
        self.next_timer = next;
    }

    /// 最早的定时器还有多久到期。
    pub fn next_timeout(&self, now: SmolInstant) -> Option<Duration> {
        let t = self.next_timer?;
        Some(Duration::from_micros((t.total_micros() - now.total_micros()).max(0) as u64))
    }

    fn remove(&mut self, id: usize, registry: &Registry, reset: bool) {
        let Some(mut conn) = self.conns[id].take() else { return };
        self.flows.remove(&conn.flow);
        self.free.push(id);
        let _ = registry.deregister(&mut conn.stream);
        if reset {
            // 关闭时发 RST 而不是 FIN，让对端知道这不是一次正常结束。
            let _ = socket2::SockRef::from(&conn.stream).set_linger(Some(Duration::ZERO));
        }
    }

    /// 客户机复位了：它那边的连接都没了，主机这边的也全部拆掉。
    pub fn clear(&mut self, registry: &Registry) {
        for id in 0..self.conns.len() {
            self.remove(id, registry, true);
        }
        self.dirty.clear();
        self.next_timer = None;
    }
}

/// 非阻塞 connect 还没出结果时 `peer_addr` 返回的错误。
fn still_connecting(e: &io::Error) -> bool {
    if e.kind() == io::ErrorKind::NotConnected {
        return true;
    }
    #[cfg(unix)]
    if e.raw_os_error() == Some(libc::EINPROGRESS) {
        return true;
    }
    false
}

/// 把客户机来的一个 IP 包交给 smoltcp。它可能当场产生应答（RST、对乱序段的 ACK）。
fn feed(iface: &mut Interface, packet: &[u8], sockets: &mut SocketSet<'static>, out: &mut OutQueue, mtu: usize, now: SmolInstant) {
    let mut link = Link { rx: Some(packet), out, mtu, full: false };
    iface.poll_ingress_single(now, &mut link, sockets);
}

/// 推进一条已建立的连接：两个方向各搬一轮数据，再让 smoltcp 把该发的段发出去。
fn pump(iface: &mut Interface, conn: &mut Conn, out: &mut OutQueue, mtu: usize, now: SmolInstant) -> Verdict {
    let Phase::Open { sockets, handle } = &mut conn.phase else { return Verdict::Keep(None) };
    let socket = sockets.get_mut::<Socket>(*handle);
    let mut stream = &conn.stream;
    let mut host_failed = false;

    // 客户机 → 主机。主机写不动时数据就留在 smoltcp 的接收缓冲区里，窗口自然收窄。
    while conn.host_writable && socket.can_recv() {
        let wrote = socket.recv(|data| match stream.write(data) {
            Ok(n) => (n, Ok(n)),
            Err(e) => (0, Err(e)),
        });
        match wrote {
            Ok(Ok(n)) if n > 0 => {}
            Ok(Ok(_)) => conn.host_writable = false,
            Ok(Err(e)) if e.kind() == io::ErrorKind::WouldBlock => conn.host_writable = false,
            Ok(Err(e)) if e.kind() == io::ErrorKind::Interrupted => {}
            Ok(Err(_)) => {
                host_failed = true;
                break;
            }
            Err(_) => break,
        }
    }

    if conn.draining {
        // TCP 层面早已结束，客户机最后的数据写完（或者写不成了）就收场。
        return if host_failed || !socket.can_recv() { Verdict::Remove { reset: false } } else { Verdict::Keep(None) };
    }

    if matches!(socket.state(), State::CloseWait | State::LastAck | State::Closing | State::TimeWait) {
        conn.guest_fin = true;
    }
    // 客户机不再发了，且它之前发的都已转给主机：关掉主机连接的写方向，对端会读到 EOF。
    // 另一个方向不受影响（半关闭）。
    if conn.guest_fin && !conn.host_shut_wr && !socket.can_recv() && !host_failed {
        let _ = stream.shutdown(Shutdown::Write);
        conn.host_shut_wr = true;
    }

    // 主机 → 客户机。发送缓冲区满了（客户机收得慢）就不再从主机套接字读，让主机内核去反压对端。
    while conn.host_readable && !conn.host_eof && !host_failed && socket.can_send() {
        let read = socket.send(|buf| {
            if buf.is_empty() {
                // 没有可写的空间时读到的 0 字节不是 EOF。
                return (0, None);
            }
            match stream.read(buf) {
                Ok(n) => (n, Some(Ok(n))),
                Err(e) => (0, Some(Err(e))),
            }
        });
        match read {
            Ok(Some(Ok(0))) => conn.host_eof = true,
            Ok(Some(Ok(_))) => {}
            Ok(Some(Err(e))) if e.kind() == io::ErrorKind::WouldBlock => conn.host_readable = false,
            Ok(Some(Err(e))) if e.kind() == io::ErrorKind::Interrupted => {}
            Ok(Some(Err(_))) => host_failed = true,
            Ok(None) | Err(_) => break,
        }
    }
    if conn.host_eof && !conn.fin_queued {
        // FIN 排在已经进缓冲区的数据之后。
        socket.close();
        conn.fin_queued = true;
    }
    if host_failed && !conn.host_dead {
        // 主机连接被复位或出了别的错：客户机那头也用 RST 结束。
        conn.host_dead = true;
        socket.abort();
    }

    let mut link = Link { rx: None, out, mtu, full: false };
    while iface.poll_egress(now, &mut link, sockets) == PollResult::SocketStateChanged {}
    let blocked = link.full;

    let socket = sockets.get_mut::<Socket>(*handle);
    let finished = match socket.state() {
        // 回到 CLOSED 且没有欠着要发的 RST（发出去之后对端地址会被清掉）。
        State::Closed => socket.remote_endpoint().is_none(),
        // 双方的 FIN 都确认了。最后那个 ACK 已经发出去就可以收场，不必守满 TIME-WAIT：
        // 虚拟链路不丢包，客户机即便重传 FIN 也只会收到一个 RST。
        State::TimeWait => !blocked,
        // 握手还没完成客户机就发来 RST（smoltcp 会让套接字回到监听状态），或者记下的那个 SYN
        // 它根本不认：这条连接不会再有下文了。
        State::Listen => true,
        _ => false,
    };
    if !finished {
        if blocked {
            return Verdict::Blocked;
        }
        // smoltcp 说「现在就该再来」而我们刚刚才让它发完，按理不会出现；万一出现也别空转。
        let floor = now + SmolDuration::from_millis(1);
        return Verdict::Keep(iface.poll_at(now, sockets).map(|t| if t <= now { floor } else { t }));
    }
    if conn.host_dead {
        return Verdict::Remove { reset: false };
    }
    if !(conn.guest_fin && conn.fin_queued) {
        // 不是双方正常关闭走到这里的，那就是客户机中途放弃了（发了 RST）：把复位传给对端。
        return Verdict::Remove { reset: true };
    }
    if socket.can_recv() {
        // 正常关闭，但主机写得慢，客户机最后的数据还在缓冲区里。
        // 从这里起不再让 smoltcp 处理这个套接字的出口（它的 TIME-WAIT 定时器到期会清空缓冲区）。
        conn.draining = true;
        return Verdict::Keep(None);
    }
    Verdict::Remove { reset: false }
}

fn capabilities(mtu: usize) -> DeviceCapabilities {
    let mut caps = DeviceCapabilities::default();
    caps.medium = Medium::Ip;
    caps.max_transmission_unit = mtu;
    // 虚拟链路不会出错：收到的段不验 TCP 校验和（客户机开了校验和卸载，本来也没算完），
    // 发出的段只填伪首部的和（见 `partial_tcp_csum`），由网卡设备交给客户机免验或补完。
    caps.checksum.tcp = Checksum::None;
    caps
}

/// smoltcp 眼里的「网卡」：收的是手头这一个包，发的全进输出队列。
struct Link<'a> {
    rx: Option<&'a [u8]>,
    out: &'a mut OutQueue,
    mtu: usize,
    /// 输出队列满了，有段没发出去。
    full: bool,
}

struct RxTok<'a>(&'a [u8]);

struct TxTok<'a>(&'a mut OutQueue);

impl Device for Link<'_> {
    type RxToken<'b>
        = RxTok<'b>
    where
        Self: 'b;
    type TxToken<'b>
        = TxTok<'b>
    where
        Self: 'b;

    fn receive(&mut self, _now: SmolInstant) -> Option<(RxTok<'_>, TxTok<'_>)> {
        // 对入站包的直接应答不受队列上限约束：一个入站包最多换来一个应答，数量有界。
        Some((RxTok(self.rx.take()?), TxTok(self.out)))
    }

    fn transmit(&mut self, _now: SmolInstant) -> Option<TxTok<'_>> {
        if !self.out.has_bulk_room() {
            self.full = true;
            return None;
        }
        Some(TxTok(self.out))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        capabilities(self.mtu)
    }
}

impl RxToken for RxTok<'_> {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(self.0)
    }
}

impl TxToken for TxTok<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut buf = self.0.take_buf();
        let packet = &mut buf[ETH_HLEN..ETH_HLEN + len];
        let result = f(packet);
        let csum = partial_tcp_csum(packet);
        self.0.push_ip(buf, len, csum);
        result
    }
}

/// 只用来在创建接口时告诉 smoltcp 链路的参数。
struct CapsOnly(usize);

impl Device for CapsOnly {
    type RxToken<'b> = RxTok<'b>;
    type TxToken<'b> = TxTok<'b>;

    fn receive(&mut self, _now: SmolInstant) -> Option<(RxTok<'_>, TxTok<'_>)> {
        None
    }

    fn transmit(&mut self, _now: SmolInstant) -> Option<TxTok<'_>> {
        None
    }

    fn capabilities(&self) -> DeviceCapabilities {
        capabilities(self.0)
    }
}

/// smoltcp 没算 TCP 校验和（字段是 0）：填上伪首部的和，并告诉网卡「从 TCP 首部起求和就能补完」。
fn partial_tcp_csum(packet: &mut [u8]) -> Option<PartialCsum> {
    let ip = wire::parse_ipv4(packet)?;
    if ip.proto != PROTO_TCP || ip.payload.len() < 20 {
        return None;
    }
    let header_len = packet.len() - ip.payload.len();
    let pseudo = wire::fold(wire::pseudo_sum(ip.src, ip.dst, PROTO_TCP, ip.payload.len()));
    packet[header_len + 16..header_len + 18].copy_from_slice(&pseudo.to_be_bytes());
    debug_assert_eq!(header_len, IPV4_HLEN);
    Some(PartialCsum { start: (ETH_HLEN + header_len) as u16, offset: 16 })
}

/// 取 TCP 首部里的（源端口，目的端口，标志）。
pub(crate) fn peek_header(segment: &[u8]) -> Option<(u16, u16, u8)> {
    if segment.len() < 20 {
        return None;
    }
    Some((wire::be16(segment, 0), wire::be16(segment, 2), segment[13]))
}
