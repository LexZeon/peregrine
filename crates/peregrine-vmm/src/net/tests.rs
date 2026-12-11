//! NAT 的帧级测试：测试扮演客户机，直接和 [`Nat`] 交换以太网帧；主机那一头是回环地址上的真套接字。
//!
//! 客户机一侧的 TCP 是这里手写的一个小实现（[`GuestTcp`]），不借用 smoltcp：
//! 两头用同一个协议栈的话，它对协议的误解会互相抵消，测不出来。

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddrV4, TcpListener, TcpStream, UdpSocket};
use std::thread;
use std::time::{Duration, Instant};

use super::wire::testing::checksums_ok;
use super::wire::{self, be16, BROADCAST_MAC, ETHERTYPE_ARP, ETHERTYPE_IPV4, ETH_HLEN, IPV4_HLEN, PROTO_ICMP, PROTO_TCP, PROTO_UDP, UDP_HLEN};
use super::{dhcp, Nat, NatConfig};
use crate::virtio::net::{NetBackend, PartialCsum, TxFrame};

const GUEST_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
const NAT_MAC: [u8; 6] = [0x52, 0x55, 0x0a, 0x00, 0x02, 0x02];
const GUEST: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 15);
const GATEWAY: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
const DNS: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 3);
const TIMEOUT: Duration = Duration::from_secs(10);

const FIN: u8 = 0x01;
const SYN: u8 = 0x02;
const RST: u8 = 0x04;
const PSH: u8 = 0x08;
const ACK: u8 = 0x10;

/// 反复调用 `f` 直到它给出结果。
fn wait<T>(mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < deadline, "等待超时");
        thread::sleep(Duration::from_micros(200));
    }
}

/// 可以校验的测试数据：第 `offset` 个字节起的 `len` 个字节。
fn pattern(offset: usize, len: usize) -> Vec<u8> {
    (offset..offset + len).map(|i| (i % 251 + (i >> 12) % 5) as u8).collect()
}

struct Harness {
    nat: Nat,
}

impl Harness {
    fn new(cfg: NatConfig) -> Harness {
        Harness { nat: Nat::new(cfg).unwrap() }
    }

    /// 打开了回环映射的 NAT：网关地址通向本机回环上的测试套接字。
    fn loopback() -> Harness {
        Harness::new(NatConfig { host_loopback: true, ..NatConfig::default() })
    }

    fn send_frame(&mut self, frame: &[u8]) {
        self.nat.send(TxFrame { data: frame, csum: None });
    }

    fn send_ip(&mut self, packet: &[u8]) {
        self.send_frame(&eth(NAT_MAC, ETHERTYPE_IPV4, packet));
    }

    /// 下一个发给客户机的帧。像网卡那样把只算了伪首部的校验和补完。
    fn try_recv_frame(&mut self) -> Option<Vec<u8>> {
        self.nat.poll(false);
        let frame = self.nat.recv()?;
        let mut data = frame.data.to_vec();
        if let Some(c) = frame.csum {
            complete_csum(&mut data, c);
        }
        self.nat.recv_done();
        Some(data)
    }

    /// 下一个发给客户机的 IP 包；顺便检查以太网首部和所有校验和。
    fn try_recv_ip(&mut self) -> Option<Vec<u8>> {
        let frame = self.try_recv_frame()?;
        assert_eq!(frame[..6], GUEST_MAC);
        assert_eq!(frame[6..12], NAT_MAC);
        assert_eq!(be16(&frame, 12), ETHERTYPE_IPV4);
        let packet = frame[ETH_HLEN..].to_vec();
        assert!(checksums_ok(&packet), "发给客户机的包校验和不对");
        Some(packet)
    }

    fn recv_ip(&mut self) -> Vec<u8> {
        wait(|| self.try_recv_ip())
    }

    /// 这段时间里 NAT 不应该给客户机发任何东西。
    fn expect_silence(&mut self, how_long: Duration) {
        let until = Instant::now() + how_long;
        while Instant::now() < until {
            if let Some(frame) = self.try_recv_frame() {
                panic!("不该有帧，却收到 {} 字节: {:02x?}", frame.len(), &frame[..frame.len().min(64)]);
            }
            thread::sleep(Duration::from_millis(1));
        }
    }
}

fn eth(dst: [u8; 6], ethertype: u16, payload: &[u8]) -> Vec<u8> {
    let mut frame = vec![0u8; ETH_HLEN + payload.len()];
    wire::write_eth(&mut frame, dst, GUEST_MAC, ethertype);
    frame[ETH_HLEN..].copy_from_slice(payload);
    frame
}

fn complete_csum(frame: &mut [u8], c: PartialCsum) {
    let (start, field) = (c.start as usize, (c.start + c.offset) as usize);
    let csum = !wire::fold(wire::sum(&frame[start..]));
    frame[field..field + 2].copy_from_slice(&csum.to_be_bytes());
}

fn udp_packet(src: SocketAddrV4, dst: SocketAddrV4, payload: &[u8]) -> Vec<u8> {
    let mut packet = vec![0u8; IPV4_HLEN + UDP_HLEN + payload.len()];
    packet[IPV4_HLEN + UDP_HLEN..].copy_from_slice(payload);
    wire::write_udp(&mut packet, src, dst, payload.len(), 1);
    packet
}

/// 拆一个 UDP 包：（源，目的，载荷）。
fn parse_udp(packet: &[u8]) -> (SocketAddrV4, SocketAddrV4, Vec<u8>) {
    let ip = wire::parse_ipv4(packet).unwrap();
    assert_eq!(ip.proto, PROTO_UDP);
    let udp = ip.payload;
    assert_eq!(be16(udp, 4) as usize, udp.len());
    (SocketAddrV4::new(ip.src, be16(udp, 0)), SocketAddrV4::new(ip.dst, be16(udp, 2)), udp[UDP_HLEN..].to_vec())
}

#[allow(clippy::too_many_arguments)]
fn tcp_packet(src: SocketAddrV4, dst: SocketAddrV4, seq: u32, ack: u32, flags: u8, window: u16, options: &[u8], payload: &[u8]) -> Vec<u8> {
    assert_eq!(options.len() % 4, 0);
    let header_len = 20 + options.len();
    let mut packet = vec![0u8; IPV4_HLEN + header_len + payload.len()];
    wire::write_ipv4(&mut packet, *src.ip(), *dst.ip(), PROTO_TCP, header_len + payload.len(), 1);
    let tcp = &mut packet[IPV4_HLEN..];
    tcp[0..2].copy_from_slice(&src.port().to_be_bytes());
    tcp[2..4].copy_from_slice(&dst.port().to_be_bytes());
    tcp[4..8].copy_from_slice(&seq.to_be_bytes());
    tcp[8..12].copy_from_slice(&ack.to_be_bytes());
    tcp[12] = ((header_len / 4) as u8) << 4;
    tcp[13] = flags;
    tcp[14..16].copy_from_slice(&window.to_be_bytes());
    tcp[20..header_len].copy_from_slice(options);
    tcp[header_len..].copy_from_slice(payload);
    let csum = !wire::fold(wire::pseudo_sum(*src.ip(), *dst.ip(), PROTO_TCP, tcp.len()) + wire::sum(tcp));
    tcp[16..18].copy_from_slice(&csum.to_be_bytes());
    packet
}

#[derive(Debug)]
struct Seg {
    src: SocketAddrV4,
    dst: SocketAddrV4,
    seq: u32,
    ack: u32,
    flags: u8,
    window: u16,
    mss: Option<u16>,
    wscale: Option<u8>,
    payload: Vec<u8>,
}

fn parse_seg(packet: &[u8]) -> Seg {
    let ip = wire::parse_ipv4(packet).unwrap();
    assert_eq!(ip.proto, PROTO_TCP, "不是 TCP 包");
    let tcp = ip.payload;
    let header_len = (tcp[12] >> 4) as usize * 4;
    let (mut mss, mut wscale) = (None, None);
    let mut options = &tcp[20..header_len];
    while let Some(&kind) = options.first() {
        match kind {
            0 => break,
            1 => options = &options[1..],
            _ => {
                let len = options[1] as usize;
                match kind {
                    2 => mss = Some(be16(options, 2)),
                    3 => wscale = Some(options[2]),
                    _ => {}
                }
                options = &options[len..];
            }
        }
    }
    Seg {
        src: SocketAddrV4::new(ip.src, be16(tcp, 0)),
        dst: SocketAddrV4::new(ip.dst, be16(tcp, 2)),
        seq: u32::from_be_bytes(tcp[4..8].try_into().unwrap()),
        ack: u32::from_be_bytes(tcp[8..12].try_into().unwrap()),
        flags: tcp[13] & 0x3f,
        window: be16(tcp, 14),
        mss,
        wscale,
        payload: tcp[header_len..].to_vec(),
    }
}

/// 客户机一侧的 TCP 连接。只实现测试用得着的：按序收、发了不重传（虚拟链路不丢包）。
#[derive(Debug)]
struct GuestTcp {
    local: SocketAddrV4,
    remote: SocketAddrV4,
    snd_nxt: u32,
    snd_una: u32,
    rcv_nxt: u32,
    /// NAT 通告的接收窗口（已按窗口缩放换算成字节）。
    peer_window: u32,
    peer_wscale: u8,
    peer_mss: usize,
    /// 收到数据后是否回 ACK。关掉用来模拟一个不理人的客户机。
    acking: bool,
    received: Vec<u8>,
    fin: bool,
    rst: bool,
}

/// 客户机通告的窗口：65535 << 7，约 8 MB，也就是「客户机永远收得下」。
const GUEST_WSCALE: u8 = 7;
const GUEST_MSS: u16 = 65480;

impl GuestTcp {
    fn initial_seq(port: u16) -> u32 {
        0xfff0_0000u32.wrapping_add(port as u32 * 4096)
    }

    /// 三次握手。对方用 RST 拒绝时返回那个 RST。
    fn connect(h: &mut Harness, port: u16, remote: SocketAddrV4) -> Result<GuestTcp, Seg> {
        let local = SocketAddrV4::new(GUEST, port);
        let iss = GuestTcp::initial_seq(port);
        let [mss_hi, mss_lo] = GUEST_MSS.to_be_bytes();
        let options = [2, 4, mss_hi, mss_lo, 1, 3, 3, GUEST_WSCALE];
        h.send_ip(&tcp_packet(local, remote, iss, 0, SYN, 65535, &options, &[]));
        let reply = parse_seg(&h.recv_ip());
        assert_eq!((reply.src, reply.dst), (remote, local));
        if reply.flags & RST != 0 {
            return Err(reply);
        }
        assert_eq!(reply.flags, SYN | ACK);
        assert_eq!(reply.ack, iss.wrapping_add(1));
        let conn = GuestTcp {
            local,
            remote,
            snd_nxt: iss.wrapping_add(1),
            snd_una: iss.wrapping_add(1),
            rcv_nxt: reply.seq.wrapping_add(1),
            // SYN 段里的窗口不缩放。
            peer_window: reply.window as u32,
            peer_wscale: reply.wscale.unwrap_or(0),
            peer_mss: reply.mss.unwrap_or(536) as usize,
            acking: true,
            received: Vec::new(),
            fin: false,
            rst: false,
        };
        conn.send_ack(h);
        Ok(conn)
    }

    fn segment(&self, flags: u8, payload: &[u8]) -> Vec<u8> {
        tcp_packet(self.local, self.remote, self.snd_nxt, self.rcv_nxt, flags, 65535, &[], payload)
    }

    fn send_ack(&self, h: &mut Harness) {
        h.send_ip(&self.segment(ACK, &[]));
    }

    fn send(&mut self, h: &mut Harness, data: &[u8]) {
        assert!(data.len() <= self.peer_mss);
        h.send_ip(&self.segment(ACK | PSH, data));
        self.snd_nxt = self.snd_nxt.wrapping_add(data.len() as u32);
    }

    fn send_fin(&mut self, h: &mut Harness) {
        h.send_ip(&self.segment(ACK | FIN, &[]));
        self.snd_nxt = self.snd_nxt.wrapping_add(1);
    }

    fn send_rst(&mut self, h: &mut Harness) {
        h.send_ip(&tcp_packet(self.local, self.remote, self.snd_nxt, 0, RST, 0, &[], &[]));
    }

    /// 还没被确认的字节数。
    fn in_flight(&self) -> u32 {
        self.snd_nxt.wrapping_sub(self.snd_una)
    }

    /// 处理 NAT 已经发来的所有段。
    fn poll(&mut self, h: &mut Harness) {
        while let Some(packet) = h.try_recv_ip() {
            let seg = parse_seg(&packet);
            assert_eq!((seg.src, seg.dst), (self.remote, self.local));
            self.on_segment(h, &seg);
        }
    }

    fn on_segment(&mut self, h: &mut Harness, seg: &Seg) {
        if seg.flags & RST != 0 {
            self.rst = true;
            return;
        }
        if seg.flags & ACK != 0 {
            if (seg.ack.wrapping_sub(self.snd_una) as i32) > 0 {
                self.snd_una = seg.ack;
            }
            self.peer_window = (seg.window as u32) << self.peer_wscale;
        }
        let fin = seg.flags & FIN != 0;
        if seg.payload.is_empty() && !fin {
            return;
        }
        assert!(seg.payload.len() <= GUEST_MSS as usize, "段超过了客户机声明的 MSS");
        // 只收按序到达的；重传来的旧数据不要，但照样回 ACK。
        if seg.seq == self.rcv_nxt {
            self.received.extend_from_slice(&seg.payload);
            self.rcv_nxt = self.rcv_nxt.wrapping_add(seg.payload.len() as u32);
            if fin {
                self.rcv_nxt = self.rcv_nxt.wrapping_add(1);
                self.fin = true;
            }
        }
        if self.acking {
            self.send_ack(h);
        }
    }

    fn until(&mut self, h: &mut Harness, mut done: impl FnMut(&GuestTcp) -> bool) {
        wait(|| {
            self.poll(h);
            done(self).then_some(())
        });
    }
}

/// 回环地址上的监听套接字和它的端口。
fn listener() -> (TcpListener, u16) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

/// 取出主机这头已经连上的连接。NAT 是先连上主机才给客户机回 SYN|ACK 的，所以握手完成后它一定在。
fn accept(listener: &TcpListener) -> TcpStream {
    let (stream, _) = wait(|| listener.accept().ok());
    stream.set_nonblocking(true).unwrap();
    stream
}

/// 把主机套接字里现有的数据读进 `into`。返回是否读到了 EOF。
fn read_available(stream: &mut TcpStream, into: &mut Vec<u8>) -> io::Result<bool> {
    let mut buf = [0u8; 65536];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => return Ok(true),
            Ok(n) => into.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// 建一条客户机经网关地址到主机回环的连接。
fn connected(h: &mut Harness, guest_port: u16) -> (GuestTcp, TcpStream) {
    let (listener, port) = listener();
    let conn = GuestTcp::connect(h, guest_port, SocketAddrV4::new(GATEWAY, port)).unwrap();
    (conn, accept(&listener))
}

fn arp_request(sender: Ipv4Addr, target: Ipv4Addr) -> Vec<u8> {
    let mut arp = vec![0, 1, 8, 0, 6, 4, 0, 1];
    arp.extend_from_slice(&GUEST_MAC);
    arp.extend_from_slice(&sender.octets());
    arp.extend_from_slice(&[0; 6]);
    arp.extend_from_slice(&target.octets());
    eth(BROADCAST_MAC, ETHERTYPE_ARP, &arp)
}

#[test]
fn arp_answers_for_gateway_and_dns_only() {
    let mut h = Harness::new(NatConfig::default());
    for target in [GATEWAY, DNS] {
        h.send_frame(&arp_request(GUEST, target));
        let frame = wait(|| h.try_recv_frame());
        assert_eq!(frame.len(), 60, "短帧要补到以太网的最小长度");
        assert_eq!(frame[..6], GUEST_MAC);
        assert_eq!(frame[6..12], NAT_MAC);
        assert_eq!(be16(&frame, 12), ETHERTYPE_ARP);
        let arp = &frame[ETH_HLEN..];
        assert_eq!(arp[..8], [0, 1, 8, 0, 6, 4, 0, 2], "ARP 应答");
        assert_eq!(arp[8..14], NAT_MAC);
        assert_eq!(arp[14..18], target.octets());
        assert_eq!(arp[18..24], GUEST_MAC);
        assert_eq!(arp[24..28], GUEST.octets());
    }
    // 客户机探测自己的地址有没有冲突、问网段里不存在的机器、问外网地址：都不回答。
    h.send_frame(&arp_request(Ipv4Addr::UNSPECIFIED, GUEST));
    h.send_frame(&arp_request(GUEST, Ipv4Addr::new(10, 0, 2, 99)));
    h.send_frame(&arp_request(GUEST, Ipv4Addr::new(8, 8, 8, 8)));
    h.expect_silence(Duration::from_millis(20));
}

#[test]
fn dhcp_hands_out_the_guest_address() {
    let mut h = Harness::new(NatConfig::default());
    let client = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, dhcp::CLIENT_PORT);
    let everyone = SocketAddrV4::new(Ipv4Addr::BROADCAST, dhcp::SERVER_PORT);

    let expect = |kind: u8, xid: u32| dhcp::testing::Lease {
        kind,
        xid,
        yiaddr: GUEST,
        server: Some(GATEWAY),
        mask: Some(Ipv4Addr::new(255, 255, 255, 0)),
        router: Some(GATEWAY),
        dns: Some(DNS),
        mtu: Some(65520),
        lease_secs: Some(86400),
    };

    let discover = dhcp::testing::discover(0xabcd_0001, GUEST_MAC);
    h.send_frame(&eth(BROADCAST_MAC, ETHERTYPE_IPV4, &udp_packet(client, everyone, &discover)));
    // 应答按硬件地址直接送到将要分配的地址，UDP 校验和是算全了的（DHCP 客户端会自己验）。
    let (src, dst, reply) = parse_udp(&h.recv_ip());
    assert_eq!(src, SocketAddrV4::new(GATEWAY, dhcp::SERVER_PORT));
    assert_eq!(dst, SocketAddrV4::new(GUEST, dhcp::CLIENT_PORT));
    assert_eq!(dhcp::testing::parse_reply(&reply), expect(dhcp::testing::KIND_OFFER, 0xabcd_0001));

    let request = dhcp::testing::request_for(0xabcd_0002, GUEST_MAC, GUEST, GATEWAY);
    h.send_frame(&eth(BROADCAST_MAC, ETHERTYPE_IPV4, &udp_packet(client, everyone, &request)));
    let (_, _, reply) = parse_udp(&h.recv_ip());
    assert_eq!(dhcp::testing::parse_reply(&reply), expect(dhcp::testing::KIND_ACK, 0xabcd_0002));
}

#[test]
fn gateway_and_dns_answer_ping() {
    let mut h = Harness::new(NatConfig::default());
    for target in [GATEWAY, DNS] {
        let mut message = vec![8, 0, 0, 0, 0x42, 0x42, 0, 3];
        message.extend_from_slice(b"peregrine ping payload");
        super::icmp::fill_checksum(&mut message);
        let mut packet = vec![0u8; IPV4_HLEN + message.len()];
        packet[IPV4_HLEN..].copy_from_slice(&message);
        wire::write_ipv4(&mut packet, GUEST, target, PROTO_ICMP, message.len(), 9);
        h.send_ip(&packet);

        let reply = h.recv_ip();
        let ip = wire::parse_ipv4(&reply).unwrap();
        assert_eq!((ip.src, ip.dst, ip.proto), (target, GUEST, PROTO_ICMP));
        assert_eq!(ip.payload[0], 0, "echo 应答");
        assert_eq!(ip.payload[4..], message[4..], "标识符、序号和数据原样带回");
    }
}

#[test]
fn tcp_connects_transfers_and_half_closes() {
    let mut h = Harness::loopback();
    let (mut conn, mut host) = connected(&mut h, 40001);
    assert_eq!(conn.peer_mss, 65480, "MSS 要跟着大 MTU 走");
    assert!(conn.peer_wscale > 0, "要协商窗口缩放，否则窗口最大只有 64 KB");
    assert_eq!(h.nat.tcp_conns(), 1);

    // 客户机 → 主机。
    conn.send(&mut h, b"hello from the guest");
    let mut got = Vec::new();
    wait(|| {
        conn.poll(&mut h);
        read_available(&mut host, &mut got).unwrap();
        (got.len() >= 20).then_some(())
    });
    assert_eq!(got, b"hello from the guest");
    conn.until(&mut h, |c| c.in_flight() == 0);

    // 主机 → 客户机。
    host.write_all(b"hello from the host").unwrap();
    conn.until(&mut h, |c| c.received == b"hello from the host");

    // 客户机关掉它的发送方向：主机读到 EOF，但反方向还能继续传。
    conn.send_fin(&mut h);
    wait(|| {
        conn.poll(&mut h);
        read_available(&mut host, &mut got).unwrap().then_some(())
    });
    assert_eq!(got.len(), 20, "EOF 之前不该多出数据");
    host.write_all(b", and goodbye").unwrap();
    conn.until(&mut h, |c| c.received.ends_with(b", and goodbye"));
    assert!(!conn.fin && !conn.rst);

    // 主机也关闭：客户机收到 FIN，两边都结束，NAT 里不留东西。
    drop(host);
    conn.until(&mut h, |c| c.fin);
    assert!(!conn.rst);
    wait(|| {
        conn.poll(&mut h);
        (h.nat.tcp_conns() == 0).then_some(())
    });
}

#[test]
fn tcp_host_can_close_first() {
    let mut h = Harness::loopback();
    let (mut conn, mut host) = connected(&mut h, 40002);
    host.write_all(b"bye").unwrap();
    host.shutdown(Shutdown::Write).unwrap();
    conn.until(&mut h, |c| c.fin);
    assert_eq!(conn.received, b"bye");

    // 主机只是不再发了，客户机还可以接着发。
    conn.send(&mut h, b"one more thing");
    let mut got = Vec::new();
    wait(|| {
        conn.poll(&mut h);
        read_available(&mut host, &mut got).unwrap();
        (got == b"one more thing").then_some(())
    });
    conn.send_fin(&mut h);
    wait(|| {
        conn.poll(&mut h);
        read_available(&mut host, &mut got).unwrap().then_some(())
    });
    assert!(!conn.rst);
    wait(|| {
        conn.poll(&mut h);
        (h.nat.tcp_conns() == 0).then_some(())
    });
}

#[test]
fn tcp_refused_connection_gets_a_reset() {
    let mut h = Harness::loopback();
    // 找一个没人监听的端口。
    let (listener, port) = listener();
    drop(listener);
    let rst = GuestTcp::connect(&mut h, 40003, SocketAddrV4::new(GATEWAY, port)).unwrap_err();
    // 对 SYN 的拒绝：RST|ACK，确认号是 SYN 的下一个序号，客户机才会认。
    assert_eq!(rst.flags, RST | ACK);
    assert_eq!(rst.ack, GuestTcp::initial_seq(40003).wrapping_add(1));
    assert_eq!(h.nat.tcp_conns(), 0);

    // 不属于任何连接的段也回 RST。
    let stray = SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 80);
    h.send_ip(&tcp_packet(SocketAddrV4::new(GUEST, 40004), stray, 1000, 2000, ACK, 65535, &[], b"stale"));
    let rst = parse_seg(&h.recv_ip());
    assert_eq!((rst.src, rst.flags & RST, rst.seq), (stray, RST, 2000));
}

#[test]
fn host_loopback_is_unreachable_by_default() {
    // 默认配置：回环映射是关着的。
    let mut h = Harness::new(NatConfig::default());
    assert!(!h.nat.config().host_loopback);
    let (listener, port) = listener();
    let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    udp.set_nonblocking(true).unwrap();
    let udp_port = udp.local_addr().unwrap().port();

    // 网关地址；直接把目的地址写成回环（客户机可以随便伪造）；链路本地；网段里别的地址；DNS 地址的别的端口。
    let targets = [
        SocketAddrV4::new(GATEWAY, port),
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
        SocketAddrV4::new(Ipv4Addr::new(127, 8, 9, 10), port),
        SocketAddrV4::new(Ipv4Addr::new(169, 254, 169, 254), 80),
        SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 99), port),
        SocketAddrV4::new(DNS, port),
    ];
    for (i, target) in targets.into_iter().enumerate() {
        let rst = GuestTcp::connect(&mut h, 41000 + i as u16, target).expect_err("应该被拒绝");
        assert_eq!(rst.flags, RST | ACK, "{target}");
    }
    assert_eq!(h.nat.tcp_conns(), 0);

    for (i, target) in [GATEWAY, Ipv4Addr::LOCALHOST, Ipv4Addr::new(127, 8, 9, 10)].into_iter().enumerate() {
        let from = SocketAddrV4::new(GUEST, 42000 + i as u16);
        h.send_ip(&udp_packet(from, SocketAddrV4::new(target, udp_port), b"let me in"));
    }
    // 组播、广播、「本网络」地址：不转发也不回应。
    for target in [Ipv4Addr::new(224, 0, 0, 251), Ipv4Addr::BROADCAST, Ipv4Addr::new(0, 0, 0, 1), Ipv4Addr::new(10, 0, 2, 255)] {
        h.send_ip(&udp_packet(SocketAddrV4::new(GUEST, 42100), SocketAddrV4::new(target, udp_port), b"anyone?"));
    }
    // 冒用别的源地址的包直接丢掉。
    for source in [Ipv4Addr::new(192, 168, 1, 5), GATEWAY, Ipv4Addr::LOCALHOST] {
        h.send_ip(&udp_packet(SocketAddrV4::new(source, 42200), SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 9), b"spoof"));
        h.send_ip(&tcp_packet(SocketAddrV4::new(source, 42201), SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 9), 1, 0, SYN, 65535, &[], &[]));
    }
    h.expect_silence(Duration::from_millis(50));
    assert_eq!(h.nat.udp_flows(), 0);
    assert_eq!(h.nat.tcp_conns(), 0);

    // 主机回环上的服务什么也没收到。
    assert_eq!(listener.accept().unwrap_err().kind(), io::ErrorKind::WouldBlock);
    assert_eq!(udp.recv_from(&mut [0u8; 64]).unwrap_err().kind(), io::ErrorKind::WouldBlock);
}

#[test]
fn tcp_reset_from_the_host_reaches_the_guest() {
    let mut h = Harness::loopback();
    let (mut conn, host) = connected(&mut h, 40005);
    // 关闭时发 RST 而不是 FIN。
    socket2::SockRef::from(&host).set_linger(Some(Duration::ZERO)).unwrap();
    drop(host);
    conn.until(&mut h, |c| c.rst);
    assert!(!conn.fin, "异常结束不能伪装成正常关闭");
    wait(|| {
        h.nat.poll(false);
        (h.nat.tcp_conns() == 0).then_some(())
    });
}

#[test]
fn tcp_reset_from_the_guest_reaches_the_host() {
    let mut h = Harness::loopback();
    let (mut conn, mut host) = connected(&mut h, 40006);
    conn.send_rst(&mut h);
    let result = wait(|| {
        h.nat.poll(false);
        match host.read(&mut [0u8; 16]) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => None,
            other => Some(other),
        }
    });
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::ConnectionReset);
    assert_eq!(h.nat.tcp_conns(), 0);
}

#[test]
fn tcp_reset_during_the_handshake_does_not_leak_the_connection() {
    let mut h = Harness::loopback();
    let (listener, port) = listener();
    let local = SocketAddrV4::new(GUEST, 40009);
    let remote = SocketAddrV4::new(GATEWAY, port);
    // 客户机发了 SYN，等到 SYN|ACK 时却已经不想要这条连接了（比如应用超时放弃了）。
    h.send_ip(&tcp_packet(local, remote, 7000, 0, SYN, 65535, &[], &[]));
    let syn_ack = parse_seg(&h.recv_ip());
    assert_eq!(syn_ack.flags, SYN | ACK);
    let mut host = accept(&listener);
    assert_eq!(h.nat.tcp_conns(), 1);
    h.send_ip(&tcp_packet(local, remote, 7001, 0, RST, 0, &[], &[]));
    let result = wait(|| {
        h.nat.poll(false);
        match host.read(&mut [0u8; 16]) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => None,
            other => Some(other),
        }
    });
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::ConnectionReset);
    assert_eq!(h.nat.tcp_conns(), 0, "主机那头的连接和 NAT 里的状态都要收回");
}

#[test]
fn tcp_guest_to_host_backpressure_closes_the_window() {
    let mut h = Harness::loopback();
    let (mut conn, mut host) = connected(&mut h, 40007);
    assert!(conn.peer_window > 0);

    // 主机这头不读。客户机按 NAT 通告的窗口尽量发，直到窗口关上、发出去的都被确认。
    const CHUNK: usize = 32 * 1024;
    const LIMIT: usize = 64 << 20;
    let mut sent = 0usize;
    wait(|| {
        conn.poll(&mut h);
        let room = conn.peer_window.saturating_sub(conn.in_flight()) as usize;
        if room == 0 {
            return (conn.in_flight() == 0).then_some(());
        }
        let n = room.min(CHUNK);
        conn.send(&mut h, &pattern(sent, n));
        sent += n;
        assert!(sent < LIMIT, "发了 {sent} 字节窗口还开着：NAT 在无限缓存");
        None
    });
    assert_eq!(conn.peer_window, 0);
    // 窗口关着的时候 NAT 手里最多攥着一个接收缓冲区（1 MB）的数据，其余的在主机内核的套接字缓冲区里。
    assert!(sent >= 1 << 20, "至少应该收下一个缓冲区那么多，实际 {sent}");

    // 主机开始读：数据一个字节不差，窗口重新打开。
    let mut got = Vec::new();
    wait(|| {
        conn.poll(&mut h);
        read_available(&mut host, &mut got).unwrap();
        (got.len() >= sent).then_some(())
    });
    assert!(got == pattern(0, sent), "数据在背压前后出了错");
    conn.until(&mut h, |c| c.peer_window as usize >= CHUNK);

    // 之后还能照常传。
    conn.send(&mut h, &pattern(sent, CHUNK));
    wait(|| {
        conn.poll(&mut h);
        read_available(&mut host, &mut got).unwrap();
        (got.len() >= sent + CHUNK).then_some(())
    });
    assert!(got == pattern(0, sent + CHUNK));
}

#[test]
fn tcp_host_to_guest_backpressure_stops_reading_the_host() {
    let mut h = Harness::loopback();
    let (mut conn, mut host) = connected(&mut h, 40008);

    // 客户机收了数据但不确认。主机一直写，直到写不动为止：NAT 的发送缓冲区满了以后
    // 不再读主机套接字，主机内核的缓冲区随后也满。
    conn.acking = false;
    const LIMIT: usize = 64 << 20;
    let mut written = 0usize;
    let mut last_progress = Instant::now();
    while last_progress.elapsed() < Duration::from_millis(300) {
        conn.poll(&mut h);
        match host.write(&pattern(written, 64 * 1024)) {
            Ok(n) => {
                written += n;
                last_progress = Instant::now();
                assert!(written < LIMIT, "写了 {written} 字节还没被挡住：NAT 在无限缓存");
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(1)),
            Err(e) => panic!("主机写失败: {e}"),
        }
    }
    // 没确认之前，NAT 发给客户机的不会超过它的发送缓冲区（1 MB）。
    assert!(conn.received.len() <= 1 << 20, "没等确认就发了 {} 字节", conn.received.len());
    assert!(conn.received.len() >= 64 * 1024);

    // 客户机恢复确认：剩下的数据全部到达，内容正确。
    conn.acking = true;
    conn.send_ack(&mut h);
    conn.until(&mut h, |c| c.received.len() >= written);
    assert!(conn.received == pattern(0, written), "数据在背压前后出了错");
    assert!(!conn.rst && !conn.fin);
}

#[test]
fn tcp_many_connections_at_once() {
    let mut h = Harness::loopback();
    let (listener, port) = listener();
    let mut conns = Vec::new();
    for i in 0..64u16 {
        let conn = GuestTcp::connect(&mut h, 43000 + i, SocketAddrV4::new(GATEWAY, port)).unwrap();
        conns.push((conn, accept(&listener)));
    }
    assert_eq!(h.nat.tcp_conns(), 64);
    // 每条连接各传各的，互不串线。
    for (i, (conn, _)) in conns.iter_mut().enumerate() {
        conn.send(&mut h, format!("connection {i}").as_bytes());
    }
    for (i, (_, host)) in conns.iter_mut().enumerate() {
        let want = format!("connection {i}");
        let mut got = Vec::new();
        wait(|| {
            // NAT 的确认要有人收走，输出队列满了它就不再处理别的连接。
            while h.try_recv_ip().is_some() {}
            read_available(host, &mut got).unwrap();
            (got.len() >= want.len()).then_some(())
        });
        assert_eq!(got, want.as_bytes());
    }
    // 客户机复位网卡：所有连接都拆掉。
    h.nat.reset();
    assert_eq!(h.nat.tcp_conns(), 0);
    for (_, host) in conns.iter_mut() {
        let result = wait(|| match host.read(&mut [0u8; 16]) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => None,
            other => Some(other),
        });
        assert!(matches!(result, Err(ref e) if e.kind() == io::ErrorKind::ConnectionReset), "{result:?}");
    }
}

#[test]
fn udp_round_trip_shares_one_mapping_and_expires() {
    let mut h = Harness::new(NatConfig { host_loopback: true, udp_idle: Duration::from_millis(150), ..NatConfig::default() });
    let bind = || {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        socket.set_nonblocking(true).unwrap();
        let port = socket.local_addr().unwrap().port();
        (socket, port)
    };
    let (first, first_port) = bind();
    let (second, second_port) = bind();
    let guest = SocketAddrV4::new(GUEST, 5000);
    let mut buf = [0u8; 65536];

    h.send_ip(&udp_packet(guest, SocketAddrV4::new(GATEWAY, first_port), b"ping"));
    let (len, mapped) = wait(|| {
        h.nat.poll(false);
        first.recv_from(&mut buf).ok()
    });
    assert_eq!(&buf[..len], b"ping");

    // 回程：在客户机眼里来自网关地址上的那个端口。
    first.send_to(b"pong", mapped).unwrap();
    let (src, dst, payload) = parse_udp(&h.recv_ip());
    assert_eq!((src, dst), (SocketAddrV4::new(GATEWAY, first_port), guest));
    assert_eq!(payload, b"pong");

    // 同一个源端口发往别处，主机上看到的还是同一个源地址（端点无关映射）；
    // 没被客户机联系过的对端发来的数据报也转给它。大一点的数据报也能过。
    let big = pattern(0, 8000);
    h.send_ip(&udp_packet(guest, SocketAddrV4::new(GATEWAY, second_port), &big));
    let (len, mapped_again) = wait(|| {
        h.nat.poll(false);
        second.recv_from(&mut buf).ok()
    });
    assert_eq!(buf[..len], big[..]);
    assert_eq!(mapped_again, mapped);
    assert_eq!(h.nat.udp_flows(), 1);
    second.send_to(&big, mapped).unwrap();
    let (src, _, payload) = parse_udp(&h.recv_ip());
    assert_eq!(src, SocketAddrV4::new(GATEWAY, second_port));
    assert_eq!(payload, big);

    // 空闲一阵之后映射被回收，主机套接字随之关闭。
    wait(|| {
        h.nat.poll(false);
        (h.nat.udp_flows() == 0).then_some(())
    });
    first.send_to(b"too late", mapped).unwrap();
    h.expect_silence(Duration::from_millis(30));
}

#[test]
fn dns_queries_are_forwarded_to_the_host_resolver() {
    // 假的上游 DNS：同一个端口上的 UDP 和 TCP。
    let upstream = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    upstream.set_nonblocking(true).unwrap();
    let upstream_addr = upstream.local_addr().unwrap();
    let tcp_upstream = TcpListener::bind(upstream_addr).unwrap();
    tcp_upstream.set_nonblocking(true).unwrap();
    // 回环映射关着也不影响：上游是配置里明确给出的。
    let mut h = Harness::new(NatConfig { dns_servers: vec![upstream_addr], ..NatConfig::default() });
    let guest = SocketAddrV4::new(GUEST, 33333);
    let resolver = SocketAddrV4::new(DNS, 53);
    let mut buf = [0u8; 1500];

    h.send_ip(&udp_packet(guest, resolver, b"query: example.org A"));
    let (len, mapped) = wait(|| {
        h.nat.poll(false);
        upstream.recv_from(&mut buf).ok()
    });
    assert_eq!(&buf[..len], b"query: example.org A");
    upstream.send_to(b"answer: 93.184.216.34", mapped).unwrap();
    let (src, dst, payload) = parse_udp(&h.recv_ip());
    assert_eq!((src, dst), (resolver, guest), "回答要显得来自虚拟 DNS 地址");
    assert_eq!(payload, b"answer: 93.184.216.34");

    // 不是上游发来的数据报不能冒充 DNS 的回答。
    let stranger = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    stranger.send_to(b"forged answer", mapped).unwrap();
    h.expect_silence(Duration::from_millis(30));

    // TCP 53 端口同样转给上游。
    let mut conn = GuestTcp::connect(&mut h, 33334, resolver).unwrap();
    let mut host = accept(&tcp_upstream);
    conn.send(&mut h, b"\x00\x05query");
    let mut got = Vec::new();
    wait(|| {
        conn.poll(&mut h);
        read_available(&mut host, &mut got).unwrap();
        (got == b"\x00\x05query").then_some(())
    });
    host.write_all(b"\x00\x06answer").unwrap();
    conn.until(&mut h, |c| c.received == b"\x00\x06answer");
}

#[test]
fn dns_retries_move_on_to_the_next_server() {
    let bind = || {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        socket.set_nonblocking(true).unwrap();
        let addr = socket.local_addr().unwrap();
        (socket, addr)
    };
    let (dead, dead_addr) = bind();
    let (live, live_addr) = bind();
    let mut h = Harness::new(NatConfig { dns_servers: vec![dead_addr, live_addr], ..NatConfig::default() });
    let guest = SocketAddrV4::new(GUEST, 33400);
    let resolver = SocketAddrV4::new(DNS, 53);
    let mut buf = [0u8; 1500];
    let mut recv = |h: &mut Harness, socket: &UdpSocket| {
        wait(|| {
            h.nat.poll(false);
            socket.recv_from(&mut buf).ok()
        })
    };

    // 第一个上游收到查询但不回答；解析器超时后从同一个端口重试，这次问的是第二个上游。
    h.send_ip(&udp_packet(guest, resolver, b"q1"));
    recv(&mut h, &dead);
    h.send_ip(&udp_packet(guest, resolver, b"q1"));
    let (_, mapped) = recv(&mut h, &live);
    live.send_to(b"a1", mapped).unwrap();
    let (src, _, payload) = parse_udp(&h.recv_ip());
    assert_eq!((src, payload.as_slice()), (resolver, &b"a1"[..]));

    // 有了回答，下一次查询重新从首选的上游问起。
    h.send_ip(&udp_packet(guest, resolver, b"q2"));
    recv(&mut h, &dead);
    assert_eq!(live.recv_from(&mut [0u8; 16]).unwrap_err().kind(), io::ErrorKind::WouldBlock);
}

#[test]
fn rejects_nonsense_configuration() {
    let bad = [
        NatConfig { prefix_len: 31, ..NatConfig::default() },
        NatConfig { guest_ip: Ipv4Addr::new(192, 168, 0, 15), ..NatConfig::default() },
        NatConfig { dns: GATEWAY, ..NatConfig::default() },
        NatConfig { guest_ip: Ipv4Addr::new(10, 0, 2, 255), ..NatConfig::default() },
        NatConfig { mtu: 100, ..NatConfig::default() },
    ];
    for cfg in bad {
        assert_eq!(Nat::new(cfg.clone()).err().map(|e| e.kind()), Some(io::ErrorKind::InvalidInput), "{cfg:?}");
    }
}

/// 整条路走一遍：驱动 → virtqueue → 网卡设备的线程 → NAT → 主机套接字，再原路回来。
#[test]
fn works_end_to_end_through_the_virtio_device() {
    use crate::virtio::net::testing::Guest;
    use crate::virtio::net::Net;

    let nat = Nat::new(NatConfig { host_loopback: true, ..NatConfig::default() }).unwrap();
    let mac = nat.config().guest_mac;
    let mut guest = Guest::new(Net::new(Box::new(nat), mac), u64::MAX);
    assert_eq!(guest.config(10, 2), 65520, "设备把 NAT 的 MTU 报给驱动");

    // DHCP：自己拼的 UDP 包带完整的校验和，virtio-net 头里不标 NEEDS_CSUM。
    let client = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, dhcp::CLIENT_PORT);
    let everyone = SocketAddrV4::new(Ipv4Addr::BROADCAST, dhcp::SERVER_PORT);
    let discover = dhcp::testing::discover(7, GUEST_MAC);
    guest.send(&eth(BROADCAST_MAC, ETHERTYPE_IPV4, &udp_packet(client, everyone, &discover)), None);
    let (hdr, frame) = guest.recv();
    assert_eq!(hdr[0], 0);
    assert!(checksums_ok(&frame[ETH_HLEN..]));
    let (_, _, reply) = parse_udp(&frame[ETH_HLEN..]);
    assert_eq!(dhcp::testing::parse_reply(&reply).yiaddr, GUEST);

    // TCP：NAT 发出的段只算了伪首部的校验和，靠 virtio-net 头告诉驱动从哪儿补。
    let (listener, port) = listener();
    let local = SocketAddrV4::new(GUEST, 40100);
    let remote = SocketAddrV4::new(GATEWAY, port);
    let iss = 5000u32;
    guest.send(&eth(NAT_MAC, ETHERTYPE_IPV4, &tcp_packet(local, remote, iss, 0, SYN, 65535, &[2, 4, 0xff, 0xc8], &[])), None);
    let (hdr, mut frame) = guest.recv();
    assert_eq!(hdr[0], 1, "NEEDS_CSUM");
    let csum = PartialCsum { start: u16::from_le_bytes([hdr[6], hdr[7]]), offset: u16::from_le_bytes([hdr[8], hdr[9]]) };
    assert_eq!(csum, PartialCsum { start: (ETH_HLEN + IPV4_HLEN) as u16, offset: 16 });
    complete_csum(&mut frame, csum);
    assert!(checksums_ok(&frame[ETH_HLEN..]));
    let syn_ack = parse_seg(&frame[ETH_HLEN..]);
    assert_eq!((syn_ack.flags, syn_ack.ack), (SYN | ACK, iss + 1));
    let mut host = accept(&listener);

    // 客户机发数据（和 ACK 合在一个段里）。这时网卡线程多半睡在主机套接字的轮询里，要靠通知叫醒。
    let (seq, ack) = (iss + 1, syn_ack.seq + 1);
    guest.send(&eth(NAT_MAC, ETHERTYPE_IPV4, &tcp_packet(local, remote, seq, ack, ACK | PSH, 65535, &[], b"through the queues")), None);
    let mut got = Vec::new();
    wait(|| {
        read_available(&mut host, &mut got).unwrap();
        (got == b"through the queues").then_some(())
    });

    // 主机发数据：网卡线程被套接字事件叫醒，把段送进客户机的接收队列。
    host.set_nonblocking(false).unwrap();
    host.write_all(&pattern(0, 100_000)).unwrap();
    let mut received = Vec::new();
    while received.len() < 100_000 {
        let (_, frame) = guest.recv();
        let seg = parse_seg(&frame[ETH_HLEN..]);
        if seg.payload.is_empty() {
            continue;
        }
        assert_eq!(seg.seq, ack.wrapping_add(received.len() as u32));
        received.extend_from_slice(&seg.payload);
        let reply = tcp_packet(local, remote, seq + 18, ack.wrapping_add(received.len() as u32), ACK, 65535, &[], &[]);
        guest.send(&eth(NAT_MAC, ETHERTYPE_IPV4, &reply), None);
    }
    assert!(received == pattern(0, 100_000));
}
