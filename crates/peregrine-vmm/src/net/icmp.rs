//! ICMP echo（ping）。
//!
//! 发给网关和虚拟 DNS 地址的 ping 由 NAT 自己回答（见 `nat.rs`）。发给外部地址的 ping 用
//! 「不需要特权的 ICMP 数据报套接字」转出去：macOS 一直支持；Linux 要看
//! `net.ipv4.ping_group_range` 是否允许当前用户；Windows 没有这种套接字。开不了套接字时
//! 外部的 ping 就没有回应（不影响 TCP / UDP）。只转 echo 请求和 echo 应答，
//! 「目的不可达」「超时」这类差错报文不转，所以 traceroute 用不了。

use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::{Duration, Instant};

use mio::net::UdpSocket;
use mio::{Interest, Registry};
use socket2::{Domain, Protocol, Socket, Type};

use super::frames::OutQueue;
use super::nat::{token, Kind};
use super::wire::{self, ETH_HLEN, IPV4_HLEN, PROTO_ICMP};

pub(crate) const ECHO_REPLY: u8 = 0;
pub(crate) const ECHO_REQUEST: u8 = 8;
/// ICMP echo 首部：类型、代码、校验和、标识符、序号。
pub(crate) const ECHO_HLEN: usize = 8;

/// ICMP 报文在帧缓冲区里的位置。
const MESSAGE: usize = ETH_HLEN + IPV4_HLEN;
const IDLE: Duration = Duration::from_secs(30);
const MAX_FLOWS: usize = 64;

/// 重新计算 ICMP 报文的校验和。
pub(crate) fn fill_checksum(message: &mut [u8]) {
    message[2..4].fill(0);
    let csum = !wire::fold(wire::sum(message));
    message[2..4].copy_from_slice(&csum.to_be_bytes());
}

/// 一次 ping 会话：客户机用同一个标识符连续向同一个地址发请求。
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    guest: Ipv4Addr,
    remote: Ipv4Addr,
    ident: u16,
}

struct Flow {
    key: Key,
    socket: UdpSocket,
    last_used: Instant,
    readable: bool,
    queued: bool,
}

pub(crate) struct IcmpNat {
    flows: Vec<Option<Flow>>,
    free: Vec<usize>,
    index: HashMap<Key, usize>,
    ready: VecDeque<usize>,
    next_expiry: Option<Instant>,
    /// 这台主机开不了 ICMP 套接字，不必每个请求都再试一次。
    unsupported: bool,
}

/// 开一个 ICMP 数据报套接字。mio 没有对应的类型；它在系统调用层面的用法和 UDP 套接字一样
/// （`sendto` / `recvfrom`），所以借 `UdpSocket` 的壳来用。
fn open() -> io::Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::ICMPV4))?;
    socket.set_nonblocking(true)?;
    Ok(UdpSocket::from_std(std::net::UdpSocket::from(socket)))
}

impl IcmpNat {
    pub fn new() -> IcmpNat {
        IcmpNat { flows: Vec::new(), free: Vec::new(), index: HashMap::new(), ready: VecDeque::new(), next_expiry: None, unsupported: false }
    }

    /// 客户机向外部地址发的 echo 请求。`message` 是整个 ICMP 报文。
    pub fn echo(&mut self, guest: Ipv4Addr, remote: Ipv4Addr, message: &[u8], registry: &Registry, now: Instant) {
        if self.unsupported || message.len() < ECHO_HLEN {
            return;
        }
        let key = Key { guest, remote, ident: wire::be16(message, 4) };
        let id = match self.index.get(&key) {
            Some(&id) => id,
            None => match self.open(key, registry, now) {
                Ok(id) => id,
                Err(e) => {
                    self.unsupported = true;
                    log::info!("net: 这台主机上开不了 ICMP 套接字（{e}），客户机 ping 外部地址不会有回应");
                    return;
                }
            },
        };
        let Some(flow) = self.flows[id].as_mut() else { return };
        flow.last_used = now;
        let _ = flow.socket.send_to(message, SocketAddr::V4(SocketAddrV4::new(remote, 0)));
    }

    fn open(&mut self, key: Key, registry: &Registry, now: Instant) -> io::Result<usize> {
        let mut socket = open()?;
        if self.index.len() >= MAX_FLOWS {
            let oldest = self.flows.iter().enumerate().filter_map(|(id, f)| Some((f.as_ref()?.last_used, id))).min();
            if let Some((_, id)) = oldest {
                self.remove(id, registry);
            }
        }
        let id = self.free.pop().unwrap_or_else(|| {
            self.flows.push(None);
            self.flows.len() - 1
        });
        if let Err(e) = registry.register(&mut socket, token(Kind::Icmp, id), Interest::READABLE) {
            self.free.push(id);
            return Err(e);
        }
        self.flows[id] = Some(Flow { key, socket, last_used: now, readable: false, queued: false });
        self.index.insert(key, id);
        let expiry = now + IDLE;
        self.next_expiry = Some(self.next_expiry.map_or(expiry, |t| t.min(expiry)));
        Ok(id)
    }

    fn remove(&mut self, id: usize, registry: &Registry) {
        let Some(mut flow) = self.flows[id].take() else { return };
        self.index.remove(&flow.key);
        self.free.push(id);
        let _ = registry.deregister(&mut flow.socket);
    }

    pub fn event(&mut self, id: usize) {
        let Some(flow) = self.flows.get_mut(id).and_then(Option::as_mut) else { return };
        flow.readable = true;
        if !flow.queued {
            flow.queued = true;
            self.ready.push_back(id);
        }
    }

    /// 把收到的 echo 应答转给客户机。
    pub fn service(&mut self, out: &mut OutQueue, mtu: usize, ip_id: &mut u16, now: Instant) {
        let mut budget = self.ready.len();
        while budget > 0 && out.has_room() {
            budget -= 1;
            let Some(id) = self.ready.pop_front() else { break };
            let Some(flow) = self.flows[id].as_mut() else { continue };
            flow.queued = false;
            for _ in 0..4 {
                if !flow.readable || !out.has_room() {
                    break;
                }
                let mut buf = out.take_buf();
                match flow.socket.recv_from(&mut buf[MESSAGE..]) {
                    Ok((len, from)) => match reply_for(flow.key, &mut buf[MESSAGE..], len, from) {
                        Some(len) if IPV4_HLEN + len <= mtu => {
                            flow.last_used = now;
                            *ip_id = ip_id.wrapping_add(1);
                            wire::write_ipv4(&mut buf[ETH_HLEN..], flow.key.remote, flow.key.guest, PROTO_ICMP, len, *ip_id);
                            out.push_ip(buf, IPV4_HLEN + len, None);
                        }
                        _ => out.give_back(buf),
                    },
                    Err(e) => {
                        out.give_back(buf);
                        if e.kind() != io::ErrorKind::Interrupted {
                            flow.readable = false;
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

    pub fn expire(&mut self, registry: &Registry, now: Instant) {
        if self.next_expiry.is_none_or(|t| t > now) {
            return;
        }
        let mut next: Option<Instant> = None;
        for id in 0..self.flows.len() {
            let Some(flow) = &self.flows[id] else { continue };
            let expiry = flow.last_used + IDLE;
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

/// `data[..len]` 是从 ICMP 套接字收到的东西。如果它是这个会话的 echo 应答，把它整理成
/// 客户机该看到的 ICMP 报文（放在 `data` 开头），返回报文长度。
fn reply_for(key: Key, data: &mut [u8], len: usize, from: SocketAddr) -> Option<usize> {
    if from.ip() != key.remote {
        return None;
    }
    // macOS 连 IP 首部一起给，Linux 只给 ICMP 报文。ICMP 的类型里没有高四位是 4 的，
    // 所以开头是 0x4_ 的一定是带着 IPv4 首部。
    let mut start = 0;
    if len >= IPV4_HLEN && data[0] >> 4 == 4 {
        start = (data[0] & 0x0f) as usize * 4;
    }
    if len < start + ECHO_HLEN || data[start] != ECHO_REPLY {
        return None;
    }
    // Linux 的内核会把请求里的标识符换成它给套接字分配的那个，并且只把对得上的应答交给我们；
    // 别的系统原样发出标识符，但所有 ICMP 套接字都能收到所有应答，要自己筛。
    if !cfg!(any(target_os = "linux", target_os = "android")) && wire::be16(data, start + 4) != key.ident {
        return None;
    }
    data.copy_within(start..len, 0);
    let message = &mut data[..len - start];
    message[4..6].copy_from_slice(&key.ident.to_be_bytes());
    fill_checksum(message);
    Some(message.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> Key {
        Key { guest: Ipv4Addr::new(10, 0, 2, 15), remote: Ipv4Addr::new(192, 0, 2, 1), ident: 0x1234 }
    }

    fn echo_reply(ident: u16, seq: u16, payload: &[u8]) -> Vec<u8> {
        let mut m = vec![ECHO_REPLY, 0, 0, 0];
        m.extend_from_slice(&ident.to_be_bytes());
        m.extend_from_slice(&seq.to_be_bytes());
        m.extend_from_slice(payload);
        fill_checksum(&mut m);
        m
    }

    #[test]
    fn strips_ip_header_and_restores_identifier() {
        let from: SocketAddr = "192.0.2.1:0".parse().unwrap();
        // Linux 的形态：只有 ICMP 报文，标识符被内核换过。
        let ident = if cfg!(any(target_os = "linux", target_os = "android")) { 0x9999 } else { 0x1234 };
        let message = echo_reply(ident, 7, b"ping");
        let mut buf = [0u8; 128];
        buf[..message.len()].copy_from_slice(&message);
        let len = reply_for(key(), &mut buf, message.len(), from).unwrap();
        assert_eq!(buf[..len], echo_reply(0x1234, 7, b"ping")[..]);

        // macOS 的形态：前面带着 IPv4 首部（这里还带了 4 字节选项）。
        let mut buf = [0u8; 128];
        buf[0] = 0x46;
        buf[24..24 + message.len()].copy_from_slice(&message);
        let len = reply_for(key(), &mut buf, 24 + message.len(), from).unwrap();
        assert_eq!(buf[..len], echo_reply(0x1234, 7, b"ping")[..]);
        assert_eq!(wire::fold(wire::sum(&buf[..len])), 0xffff, "校验和要重新算过");
    }

    #[test]
    fn ignores_everything_that_is_not_our_reply() {
        let from: SocketAddr = "192.0.2.1:0".parse().unwrap();
        let message = echo_reply(0x1234, 1, b"x");
        let mut buf = [0u8; 64];
        buf[..message.len()].copy_from_slice(&message);
        let other: SocketAddr = "192.0.2.2:0".parse().unwrap();
        assert!(reply_for(key(), &mut buf, message.len(), other).is_none(), "来自别的地址");
        assert!(reply_for(key(), &mut buf, 4, from).is_none(), "截断");
        buf[0] = 3; // 目的不可达
        assert!(reply_for(key(), &mut buf, message.len(), from).is_none());
        if !cfg!(any(target_os = "linux", target_os = "android")) {
            let stranger = echo_reply(0x4321, 1, b"x");
            buf[..stranger.len()].copy_from_slice(&stranger);
            assert!(reply_for(key(), &mut buf, stranger.len(), from).is_none(), "别的 ping 会话的应答");
        }
    }
}
