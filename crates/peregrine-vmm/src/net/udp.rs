//! UDP：客户机的每个源端口对应主机上的一个 UDP 套接字。
//!
//! 映射只看客户机一侧的地址（端点无关映射），同一个源端口发往不同目的地的数据报共用一个
//! 主机套接字，回来的数据报不论来自谁都转给客户机——STUN、QUIC 连接迁移这类协议需要这种行为。
//! 一段时间没有收发的映射会被回收。
//!
//! 发往虚拟 DNS 地址的查询是另一类映射：它们被转给主机实际使用的 DNS 服务器，
//! 回答的源地址改写回虚拟 DNS 地址；一个服务器没回答时，重试的查询换下一个服务器。

use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4};
use std::time::{Duration, Instant};

use mio::net::UdpSocket;
use mio::{Interest, Registry};

use super::dns::DNS_PORT;
use super::frames::OutQueue;
use super::nat::{token, Kind};
use super::wire::{self, ETH_HLEN, IPV4_HLEN, UDP_HLEN};

/// UDP 载荷在帧缓冲区里的位置。
const PAYLOAD: usize = ETH_HLEN + IPV4_HLEN + UDP_HLEN;

/// 一个映射一轮最多收这么多数据报，然后让给别的映射。
const BURST: usize = 16;

/// 数据报要发到哪儿去。
pub(crate) enum Dest<'a> {
    Host(SocketAddr),
    /// 主机的 DNS 服务器（按优先顺序）。
    Dns(&'a [SocketAddr]),
}

/// 把主机收到的数据报翻译成客户机看到的样子所需的参数。
pub(crate) struct View {
    pub gateway: Ipv4Addr,
    pub dns: Ipv4Addr,
    pub host_loopback: bool,
    pub mtu: usize,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    guest: SocketAddrV4,
    dns: bool,
}

struct Flow {
    key: Key,
    socket: UdpSocket,
    /// 主机套接字是不是 IPv4 的（DNS 上游可能只有 IPv6 地址）。
    v4: bool,
    last_used: Instant,
    /// 主机套接字里可能还有没读的数据报（边沿触发：读到 `WouldBlock` 才清掉）。
    readable: bool,
    queued: bool,
    /// DNS 映射：可用的上游服务器，和连续几次查询没等到回答。
    upstreams: Vec<SocketAddr>,
    unanswered: usize,
}

pub(crate) struct UdpNat {
    flows: Vec<Option<Flow>>,
    free: Vec<usize>,
    index: HashMap<Key, usize>,
    ready: VecDeque<usize>,
    idle: Duration,
    dns_idle: Duration,
    max_flows: usize,
    /// 最早可能有映射过期的时刻（可能偏早，到时候再重算）。
    next_expiry: Option<Instant>,
}

impl UdpNat {
    pub fn new(idle: Duration, dns_idle: Duration, max_flows: usize) -> UdpNat {
        UdpNat {
            flows: Vec::new(),
            free: Vec::new(),
            index: HashMap::new(),
            ready: VecDeque::new(),
            idle,
            dns_idle,
            max_flows: max_flows.max(1),
            next_expiry: None,
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.index.len()
    }

    /// 客户机发出的一个数据报。发不出去就丢掉（UDP 本来就不保证送达）。
    pub fn send(&mut self, guest: SocketAddrV4, dest: Dest<'_>, payload: &[u8], registry: &Registry, now: Instant) {
        let key = Key { guest, dns: matches!(dest, Dest::Dns(_)) };
        let id = match self.index.get(&key) {
            Some(&id) => id,
            None => match self.open(key, &dest, registry, now) {
                Ok(id) => id,
                Err(e) => {
                    log::debug!("net: 建不了 UDP 映射: {e}");
                    return;
                }
            },
        };
        let Some(flow) = self.flows[id].as_mut() else { return };
        flow.last_used = now;
        let target = match dest {
            Dest::Host(addr) => addr,
            Dest::Dns(_) => {
                // 前面的查询没人回答：这一次换下一个服务器。
                let Some(&addr) = flow.upstreams.get(flow.unanswered % flow.upstreams.len().max(1)) else { return };
                flow.unanswered += 1;
                addr
            }
        };
        // 主机套接字是哪一族的就只能发往哪一族。
        if target.is_ipv4() != flow.v4 {
            return;
        }
        let _ = flow.socket.send_to(payload, target);
    }

    fn open(&mut self, key: Key, dest: &Dest<'_>, registry: &Registry, now: Instant) -> io::Result<usize> {
        // DNS 映射的套接字跟第一个上游用同一个地址族，之后只在同族的上游之间轮换。
        let (v4, upstreams) = match dest {
            Dest::Host(addr) => (addr.is_ipv4(), Vec::new()),
            Dest::Dns(servers) => {
                let first = servers.first().ok_or_else(|| io::Error::other("主机没有 DNS 服务器"))?;
                (first.is_ipv4(), servers.iter().copied().filter(|s| s.is_ipv4() == first.is_ipv4()).collect())
            }
        };
        if self.index.len() >= self.max_flows {
            self.evict_oldest(registry);
        }
        let bind: SocketAddr = if v4 { (Ipv4Addr::UNSPECIFIED, 0).into() } else { (Ipv6Addr::UNSPECIFIED, 0).into() };
        let mut socket = UdpSocket::bind(bind)?;
        let id = self.free.pop().unwrap_or_else(|| {
            self.flows.push(None);
            self.flows.len() - 1
        });
        if let Err(e) = registry.register(&mut socket, token(Kind::Udp, id), Interest::READABLE) {
            self.free.push(id);
            return Err(e);
        }
        self.flows[id] = Some(Flow { key, socket, v4, last_used: now, readable: false, queued: false, upstreams, unanswered: 0 });
        self.index.insert(key, id);
        let expiry = now + self.timeout(key.dns);
        self.next_expiry = Some(self.next_expiry.map_or(expiry, |t| t.min(expiry)));
        Ok(id)
    }

    fn timeout(&self, dns: bool) -> Duration {
        if dns {
            self.dns_idle
        } else {
            self.idle
        }
    }

    fn evict_oldest(&mut self, registry: &Registry) {
        let oldest = self.flows.iter().enumerate().filter_map(|(id, f)| Some((f.as_ref()?.last_used, id))).min();
        if let Some((_, id)) = oldest {
            self.remove(id, registry);
        }
    }

    fn remove(&mut self, id: usize, registry: &Registry) {
        let Some(mut flow) = self.flows[id].take() else { return };
        self.index.remove(&flow.key);
        self.free.push(id);
        let _ = registry.deregister(&mut flow.socket);
    }

    /// 主机套接字可读了。
    pub fn event(&mut self, id: usize) {
        let Some(flow) = self.flows.get_mut(id).and_then(Option::as_mut) else { return };
        flow.readable = true;
        if !flow.queued {
            flow.queued = true;
            self.ready.push_back(id);
        }
    }

    /// 把主机收到的数据报转给客户机，直到读完或输出队列满（满了就留在主机内核里）。
    pub fn service(&mut self, out: &mut OutQueue, view: &View, ip_id: &mut u16, now: Instant) {
        let mut budget = self.ready.len();
        while budget > 0 && out.has_room() {
            budget -= 1;
            let Some(id) = self.ready.pop_front() else { break };
            let Some(flow) = self.flows[id].as_mut() else { continue };
            flow.queued = false;
            for _ in 0..BURST {
                if !flow.readable || !out.has_room() {
                    break;
                }
                let mut buf = out.take_buf();
                match flow.socket.recv_from(&mut buf[PAYLOAD..]) {
                    Ok((len, from)) => {
                        flow.last_used = now;
                        match translate(flow, from, view) {
                            Some(src) if IPV4_HLEN + UDP_HLEN + len <= view.mtu => {
                                *ip_id = ip_id.wrapping_add(1);
                                let ip_len = wire::write_udp(&mut buf[ETH_HLEN..], src, flow.key.guest, len, *ip_id);
                                out.push_ip(buf, ip_len, None);
                            }
                            // 来源不对，或者大得客户机收不下（我们不做 IP 分片）。
                            _ => out.give_back(buf),
                        }
                    }
                    Err(e) => {
                        out.give_back(buf);
                        match e.kind() {
                            io::ErrorKind::Interrupted => {}
                            // Windows 用这个错误报告「之前发出的某个数据报被对方拒收了」，套接字本身没事。
                            io::ErrorKind::ConnectionReset => {}
                            _ => flow.readable = false,
                        }
                    }
                }
            }
            if flow.readable {
                flow.queued = true;
                self.ready.push_back(id);
            }
        }
    }

    /// 回收空闲太久的映射。
    pub fn expire(&mut self, registry: &Registry, now: Instant) {
        if self.next_expiry.is_none_or(|t| t > now) {
            return;
        }
        let mut next: Option<Instant> = None;
        for id in 0..self.flows.len() {
            let Some(flow) = &self.flows[id] else { continue };
            let expiry = flow.last_used + self.timeout(flow.key.dns);
            if expiry <= now {
                self.remove(id, registry);
            } else {
                next = Some(next.map_or(expiry, |t| t.min(expiry)));
            }
        }
        self.next_expiry = next;
    }

    pub fn next_timeout(&self, now: Instant) -> Option<Duration> {
        Some(self.next_expiry?.saturating_duration_since(now))
    }

    pub fn clear(&mut self, registry: &Registry) {
        for id in 0..self.flows.len() {
            self.remove(id, registry);
        }
        self.ready.clear();
        self.next_expiry = None;
    }
}

/// 主机上从 `from` 收到的数据报，在客户机眼里应该来自哪个地址。`None` 表示不该转给客户机。
fn translate(flow: &mut Flow, from: SocketAddr, view: &View) -> Option<SocketAddrV4> {
    if flow.key.dns {
        // 只认我们问过的那些服务器的回答。
        if !flow.upstreams.contains(&from) {
            return None;
        }
        flow.unanswered = 0;
        return Some(SocketAddrV4::new(view.dns, DNS_PORT));
    }
    match from {
        // 主机本机回环上的服务，在客户机眼里位于网关地址。回环映射没开时客户机不该看到它们
        // （我们也不会往那儿发，这只可能是主机上别的进程主动发来的）。
        SocketAddr::V4(a) if a.ip().is_loopback() => view.host_loopback.then(|| SocketAddrV4::new(view.gateway, a.port())),
        SocketAddr::V4(a) => Some(a),
        SocketAddr::V6(_) => None,
    }
}
