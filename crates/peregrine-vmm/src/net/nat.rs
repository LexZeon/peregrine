//! NAT 本体：拆客户机发来的以太网帧、按协议分发，以及驱动主机套接字的事件循环。

use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::{Duration, Instant};

use mio::{Events, Poll, Token, Waker};
use smoltcp::time::Instant as SmolInstant;

use super::dns::{Upstreams, DNS_PORT};
use super::frames::OutQueue;
use super::icmp::{self, IcmpNat};
use super::tcp::{self, Flow, Route, TcpNat};
use super::udp::{self, UdpNat};
use super::wire::{self, be16, ETHERTYPE_ARP, ETHERTYPE_IPV4, ETH_HLEN, IPV4_HLEN, PROTO_ICMP, PROTO_TCP, PROTO_UDP, UDP_HLEN};
use super::{dhcp, raise_fd_limit, NatConfig};
use crate::virtio::net::{NetBackend, RxFrame, TxFrame, Wake};

/// NAT 在虚拟局域网里的 MAC 地址（本地管理的单播地址；网关和 DNS 两个地址都解析到它）。
const MAC: [u8; 6] = [0x52, 0x55, 0x0a, 0x00, 0x02, 0x02];

const ARP_LEN: usize = 28;
const ARP_REQUEST: u16 = 1;
const ARP_REPLY: u16 = 2;
/// 以太网帧（不含校验序列）的最小长度，短的帧要补零。
const ETH_MIN: usize = 60;

/// 主机套接字属于哪个模块。和模块内的编号一起编进 mio 的 token。
#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Tcp = 0,
    Udp = 1,
    Icmp = 2,
}

pub(crate) fn token(kind: Kind, id: usize) -> Token {
    Token(id << 2 | kind as usize)
}

const WAKE: Token = Token(usize::MAX);

/// 用户态 NAT。实现了 [`NetBackend`]，交给 [`Net`](crate::virtio::net::Net) 使用。
pub struct Nat {
    cfg: NatConfig,
    poll: Poll,
    events: Events,
    waker: Arc<Waker>,
    out: OutQueue,
    tcp: TcpNat,
    udp: UdpNat,
    icmp: IcmpNat,
    upstreams: Upstreams,
    /// smoltcp 的时钟从这里起算。
    epoch: Instant,
    /// 自己拼的 IP 包的标识字段。
    ip_id: u16,
}

/// 客户机想去的地址该怎么处理。
enum Target {
    Host(SocketAddr),
    /// 主机的 DNS 服务器。
    Dns,
    Refuse,
}

/// 客户机够得着哪些地址，见 [模块文档](super)。
fn route(cfg: &NatConfig, dst: Ipv4Addr, port: u16) -> Target {
    if dst == cfg.gateway {
        return if cfg.host_loopback { Target::Host((Ipv4Addr::LOCALHOST, port).into()) } else { Target::Refuse };
    }
    if dst == cfg.dns {
        return if port == DNS_PORT { Target::Dns } else { Target::Refuse };
    }
    let [a, b, ..] = dst.octets();
    // 本网段、回环、「本网络」、链路本地、组播和保留地址：都不是 NAT 该替客户机去连的。
    // 回环必须在这里拦：客户机可以把包的目的地址直接写成 127.0.0.1 再发给网关。
    if cfg.in_subnet(dst) || a == 0 || a == 127 || a >= 224 || (a == 169 && b == 254) {
        return Target::Refuse;
    }
    Target::Host(SocketAddr::V4(SocketAddrV4::new(dst, port)))
}

impl Nat {
    pub fn new(cfg: NatConfig) -> io::Result<Nat> {
        cfg.validate().map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let poll = Poll::new()?;
        let waker = Arc::new(Waker::new(poll.registry(), WAKE)?);
        // 给 VMM 的其他部分（磁盘、日志、标准输入输出……）留出一些描述符，剩下的分给连接和映射。
        let fds = raise_fd_limit().saturating_sub(128).max(96);
        let (max_conns, max_udp) = (fds * 2 / 3, fds / 4);
        let mut seed = [0u8; 8];
        // 种子决定 TCP 的初始序号；取不到随机数就退回用时间，只是可预测一些。
        if getrandom::fill(&mut seed).is_err() {
            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
            seed = nanos.to_le_bytes();
        }
        Ok(Nat {
            tcp: TcpNat::new(cfg.gateway, cfg.prefix_len, cfg.mtu as usize, u64::from_le_bytes(seed), max_conns),
            udp: UdpNat::new(cfg.udp_idle, cfg.dns_idle, max_udp),
            icmp: IcmpNat::new(),
            upstreams: Upstreams::new(cfg.dns_servers.clone()),
            out: OutQueue::new(MAC, cfg.guest_mac),
            events: Events::with_capacity(256),
            poll,
            waker,
            epoch: Instant::now(),
            ip_id: 0,
            cfg,
        })
    }

    pub fn config(&self) -> &NatConfig {
        &self.cfg
    }

    fn smol(&self, now: Instant) -> SmolInstant {
        SmolInstant::from_micros(now.duration_since(self.epoch).as_micros() as i64)
    }

    fn arp(&mut self, arp: &[u8]) {
        // 以太网上的 IPv4 地址解析：硬件类型 1、协议 0x0800、地址长度 6 和 4。
        if arp.len() < ARP_LEN || arp[..6] != [0, 1, 8, 0, 6, 4] || be16(arp, 6) != ARP_REQUEST {
            return;
        }
        let sender_ip = Ipv4Addr::new(arp[14], arp[15], arp[16], arp[17]);
        let target_ip = Ipv4Addr::new(arp[24], arp[25], arp[26], arp[27]);
        // 只替我们自己的两个地址回答。客户机探测它自己的地址有没有人用时，不回答就是「没人用」。
        if target_ip != self.cfg.gateway && target_ip != self.cfg.dns {
            return;
        }
        let mut sender_mac = [0u8; 6];
        sender_mac.copy_from_slice(&arp[8..14]);
        let mut buf = self.out.take_buf();
        buf[..ETH_MIN].fill(0);
        wire::write_eth(&mut buf, sender_mac, MAC, ETHERTYPE_ARP);
        let reply = &mut buf[ETH_HLEN..ETH_HLEN + ARP_LEN];
        reply[..6].copy_from_slice(&[0, 1, 8, 0, 6, 4]);
        reply[6..8].copy_from_slice(&ARP_REPLY.to_be_bytes());
        reply[8..14].copy_from_slice(&MAC);
        reply[14..18].copy_from_slice(&target_ip.octets());
        reply[18..24].copy_from_slice(&sender_mac);
        reply[24..28].copy_from_slice(&sender_ip.octets());
        self.out.push_frame(buf, ETH_MIN, None);
    }

    fn ipv4(&mut self, data: &[u8]) {
        let Some(ip) = wire::parse_ipv4(data) else { return };
        match ip.proto {
            PROTO_UDP => {
                let udp = ip.payload;
                if udp.len() < UDP_HLEN {
                    return;
                }
                let (src_port, dst_port, len) = (be16(udp, 0), be16(udp, 2), be16(udp, 4) as usize);
                if len < UDP_HLEN || len > udp.len() {
                    return;
                }
                let payload = &udp[UDP_HLEN..len];
                if src_port == dhcp::CLIENT_PORT && dst_port == dhcp::SERVER_PORT {
                    // 还没有地址的客户机用 0.0.0.0 广播；续租时直接发给服务器。
                    if ip.dst == Ipv4Addr::BROADCAST || ip.dst == self.cfg.gateway || ip.dst == self.cfg.broadcast() {
                        self.dhcp(payload);
                    }
                    return;
                }
                if !self.from_guest(ip.src) {
                    return;
                }
                let guest = SocketAddrV4::new(ip.src, src_port);
                let now = Instant::now();
                let dest = match route(&self.cfg, ip.dst, dst_port) {
                    Target::Host(addr) => udp::Dest::Host(addr),
                    Target::Dns => udp::Dest::Dns(self.upstreams.get(now)),
                    Target::Refuse => return,
                };
                self.udp.send(guest, dest, payload, self.poll.registry(), now);
            }
            PROTO_TCP => {
                let Some((src_port, dst_port, flags)) = tcp::peek_header(ip.payload) else { return };
                if !self.from_guest(ip.src) {
                    return;
                }
                let flow = Flow { guest: SocketAddrV4::new(ip.src, src_port), remote: SocketAddrV4::new(ip.dst, dst_port) };
                let now = Instant::now();
                let smol = self.smol(now);
                let (cfg, upstreams) = (&self.cfg, &mut self.upstreams);
                let decide = || match route(cfg, ip.dst, dst_port) {
                    Target::Host(addr) => Route::Connect(addr),
                    // DNS 也可以走 TCP（回答太长时解析器会改用 TCP 重问）。
                    Target::Dns => upstreams.get(now).first().map_or(Route::Refuse, |&addr| Route::Connect(addr)),
                    Target::Refuse => Route::Refuse,
                };
                self.tcp.segment(ip.packet, flow, flags, decide, self.poll.registry(), &mut self.out, smol);
            }
            PROTO_ICMP => {
                let message = ip.payload;
                if message.len() < icmp::ECHO_HLEN || message[0] != icmp::ECHO_REQUEST || message[1] != 0 || !self.from_guest(ip.src) {
                    return;
                }
                if ip.dst == self.cfg.gateway || ip.dst == self.cfg.dns {
                    self.echo_reply(ip.dst, ip.src, message);
                } else if let Target::Host(_) = route(&self.cfg, ip.dst, 0) {
                    self.icmp.echo(ip.src, ip.dst, message, self.poll.registry(), Instant::now());
                }
            }
            _ => {}
        }
    }

    /// 源地址是不是客户机可以用的地址：虚拟网段里除了我们自己那两个以外的主机地址。
    /// （不强求就是 DHCP 发的那个，客户机可以静态配置别的。）
    fn from_guest(&self, src: Ipv4Addr) -> bool {
        let c = &self.cfg;
        c.in_subnet(src) && src != c.gateway && src != c.dns && src != c.broadcast() && u32::from(src) & !c.mask() != 0
    }

    fn dhcp(&mut self, request: &[u8]) {
        let c = &self.cfg;
        let params = dhcp::Params {
            server: c.gateway,
            client: c.guest_ip,
            mask: Ipv4Addr::from(c.mask()),
            broadcast: c.broadcast(),
            dns: c.dns,
            mtu: c.mtu,
            lease_secs: c.lease_secs,
        };
        let server = SocketAddrV4::new(c.gateway, dhcp::SERVER_PORT);
        let mut buf = self.out.take_buf();
        let Some(reply) = dhcp::handle(&params, request, &mut buf[ETH_HLEN + IPV4_HLEN + UDP_HLEN..]) else {
            self.out.give_back(buf);
            return;
        };
        self.ip_id = self.ip_id.wrapping_add(1);
        let client = SocketAddrV4::new(reply.dst, dhcp::CLIENT_PORT);
        let ip_len = wire::write_udp(&mut buf[ETH_HLEN..], server, client, reply.len, self.ip_id);
        wire::write_eth(&mut buf, reply.mac, MAC, ETHERTYPE_IPV4);
        self.out.push_frame(buf, ETH_HLEN + ip_len, None);
    }

    /// 替 `us`（网关或 DNS 地址）回答客户机的 ping。
    fn echo_reply(&mut self, us: Ipv4Addr, guest: Ipv4Addr, request: &[u8]) {
        let mut buf = self.out.take_buf();
        let message = &mut buf[ETH_HLEN + IPV4_HLEN..ETH_HLEN + IPV4_HLEN + request.len()];
        message.copy_from_slice(request);
        message[0] = icmp::ECHO_REPLY;
        icmp::fill_checksum(message);
        self.ip_id = self.ip_id.wrapping_add(1);
        wire::write_ipv4(&mut buf[ETH_HLEN..], us, guest, PROTO_ICMP, request.len(), self.ip_id);
        self.out.push_ip(buf, IPV4_HLEN + request.len(), None);
    }

    /// 干所有不用等的活：到期的定时器、有数据要搬的连接和映射。
    fn service(&mut self) {
        let now = Instant::now();
        let smol = self.smol(now);
        let registry = self.poll.registry();
        self.tcp.run_timers(smol);
        self.tcp.service(registry, &mut self.out, smol);
        let view = udp::View { gateway: self.cfg.gateway, dns: self.cfg.dns, host_loopback: self.cfg.host_loopback, mtu: self.cfg.mtu as usize };
        self.udp.service(&mut self.out, &view, &mut self.ip_id, now);
        self.icmp.service(&mut self.out, self.cfg.mtu as usize, &mut self.ip_id, now);
        self.udp.expire(registry, now);
        self.icmp.expire(registry, now);
    }

    /// 最近的定时器还有多久到期。`None` 表示没有定时器，可以一直睡到有事件为止。
    fn next_timeout(&self) -> Option<Duration> {
        let now = Instant::now();
        [self.tcp.next_timeout(self.smol(now)), self.udp.next_timeout(now), self.icmp.next_timeout(now)].into_iter().flatten().min()
    }

    #[cfg(test)]
    pub(crate) fn tcp_conns(&self) -> usize {
        self.tcp.len()
    }

    #[cfg(test)]
    pub(crate) fn udp_flows(&self) -> usize {
        self.udp.len()
    }
}

impl NetBackend for Nat {
    fn mtu(&self) -> u16 {
        self.cfg.mtu
    }

    fn waker(&self) -> Wake {
        let waker = self.waker.clone();
        Arc::new(move || {
            let _ = waker.wake();
        })
    }

    fn send(&mut self, frame: TxFrame<'_>) {
        // 校验和卸载的信息用不上：TCP 段交给 smoltcp 时不验校验和，UDP 只取载荷。
        let data = frame.data;
        if data.len() < ETH_HLEN {
            return;
        }
        // 只收发给我们的和广播 / 组播的帧。
        if data[..6] != MAC && data[0] & 1 == 0 {
            return;
        }
        // 记住客户机的 MAC（单播的源地址），回包就发往它。
        if data[6] & 1 == 0 {
            self.out.guest_mac.copy_from_slice(&data[6..12]);
        }
        match be16(data, 12) {
            ETHERTYPE_ARP => self.arp(&data[ETH_HLEN..]),
            ETHERTYPE_IPV4 => self.ipv4(&data[ETH_HLEN..]),
            // 其余的（主要是 IPv6）不支持。
            _ => {}
        }
    }

    fn poll(&mut self, block: bool) {
        let before = self.out.pushed();
        self.service();
        // 只有调用方愿意等、而且刚才没有产生要它去搬的新帧时才真的睡。
        let timeout = if block && self.out.pushed() == before { self.next_timeout() } else { Some(Duration::ZERO) };
        if let Err(e) = self.poll.poll(&mut self.events, timeout) {
            if e.kind() != io::ErrorKind::Interrupted {
                log::error!("net: 轮询主机套接字失败: {e}");
            }
            return;
        }
        let smol = self.smol(Instant::now());
        let mut woke = false;
        for event in self.events.iter() {
            let Token(t) = event.token();
            if t == WAKE.0 {
                continue;
            }
            woke = true;
            let id = t >> 2;
            match t & 3 {
                0 => self.tcp.event(id, event, self.poll.registry(), &mut self.out, smol),
                1 => self.udp.event(id),
                2 => self.icmp.event(id),
                _ => {}
            }
        }
        // 有套接字事件，或者是睡到定时器到期了：再干一轮。
        if woke || block {
            self.service();
        }
    }

    fn recv(&mut self) -> Option<RxFrame<'_>> {
        self.out.front_mut().map(|(data, csum)| RxFrame { data, csum })
    }

    fn recv_done(&mut self) {
        self.out.pop();
    }

    fn reset(&mut self) {
        let registry = self.poll.registry();
        self.tcp.clear(registry);
        self.udp.clear(registry);
        self.icmp.clear(registry);
        self.out.clear();
        self.out.guest_mac = self.cfg.guest_mac;
    }
}
