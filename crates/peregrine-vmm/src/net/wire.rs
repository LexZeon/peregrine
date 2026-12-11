//! 以太网 / IPv4 / UDP 头部的最小读写，以及 Internet 校验和。
//!
//! TCP 的报文由 smoltcp 处理，这里只有 NAT 自己要拆、要拼的那几种。

use std::net::{Ipv4Addr, SocketAddrV4};

pub(crate) const ETH_HLEN: usize = 14;
pub(crate) const ETHERTYPE_IPV4: u16 = 0x0800;
pub(crate) const ETHERTYPE_ARP: u16 = 0x0806;
pub(crate) const BROADCAST_MAC: [u8; 6] = [0xff; 6];

pub(crate) const IPV4_HLEN: usize = 20;
pub(crate) const UDP_HLEN: usize = 8;
pub(crate) const PROTO_ICMP: u8 = 1;
pub(crate) const PROTO_TCP: u8 = 6;
pub(crate) const PROTO_UDP: u8 = 17;

/// 一个 IP 包最长 65535 字节。
pub(crate) const MAX_IP_LEN: usize = 65535;

/// 把 `data` 当作一串 16 位大端字累加（奇数长度时末尾补零）。结果交给 [`fold`]。
pub(crate) fn sum(data: &[u8]) -> u64 {
    // 一次加 32 位：2^16 ≡ 1 (mod 2^16 - 1)，折叠后与逐个 16 位字相加等价，但快一倍。
    let mut acc = 0u64;
    let mut words = data.chunks_exact(4);
    for w in &mut words {
        acc += u32::from_be_bytes([w[0], w[1], w[2], w[3]]) as u64;
    }
    let rest = words.remainder();
    let mut tail = [0u8; 4];
    tail[..rest.len()].copy_from_slice(rest);
    acc + u32::from_be_bytes(tail) as u64
}

/// 把累加和折叠成 16 位（还没取反）。
pub(crate) fn fold(mut acc: u64) -> u16 {
    while acc >> 16 != 0 {
        acc = (acc & 0xffff) + (acc >> 16);
    }
    acc as u16
}

/// TCP / UDP 伪首部的累加和。`len` 是传输层段（头 + 数据）的长度。
pub(crate) fn pseudo_sum(src: Ipv4Addr, dst: Ipv4Addr, proto: u8, len: usize) -> u64 {
    sum(&src.octets()) + sum(&dst.octets()) + proto as u64 + len as u64
}

pub(crate) fn be16(data: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([data[at], data[at + 1]])
}

fn ipv4_at(data: &[u8], at: usize) -> Ipv4Addr {
    Ipv4Addr::new(data[at], data[at + 1], data[at + 2], data[at + 3])
}

/// 解析出来的 IPv4 包。
pub(crate) struct Ipv4<'a> {
    pub src: Ipv4Addr,
    pub dst: Ipv4Addr,
    pub proto: u8,
    /// 整个 IP 包（按首部里的总长度截断，去掉了以太网的填充）。
    pub packet: &'a [u8],
    /// 首部之后的部分。
    pub payload: &'a [u8],
}

/// 解析 IPv4 首部。不认识的、截断的、分片的包都返回 `None`（不支持 IP 分片）。
pub(crate) fn parse_ipv4(data: &[u8]) -> Option<Ipv4<'_>> {
    if data.len() < IPV4_HLEN || data[0] >> 4 != 4 {
        return None;
    }
    let header_len = (data[0] & 0x0f) as usize * 4;
    let total_len = be16(data, 2) as usize;
    if header_len < IPV4_HLEN || total_len < header_len || total_len > data.len() {
        return None;
    }
    // MF 位或片偏移非零：这是一个分片。
    if be16(data, 6) & 0x3fff != 0 {
        return None;
    }
    Some(Ipv4 {
        src: ipv4_at(data, 12),
        dst: ipv4_at(data, 16),
        proto: data[9],
        packet: &data[..total_len],
        payload: &data[header_len..total_len],
    })
}

/// 写一个不带选项的 IPv4 首部（含首部校验和）。
pub(crate) fn write_ipv4(buf: &mut [u8], src: Ipv4Addr, dst: Ipv4Addr, proto: u8, payload_len: usize, id: u16) {
    let total = (IPV4_HLEN + payload_len) as u16;
    buf[0] = 0x45;
    buf[1] = 0;
    buf[2..4].copy_from_slice(&total.to_be_bytes());
    buf[4..6].copy_from_slice(&id.to_be_bytes());
    // 不分片。
    buf[6..8].copy_from_slice(&0x4000u16.to_be_bytes());
    buf[8] = 64;
    buf[9] = proto;
    buf[10..12].fill(0);
    buf[12..16].copy_from_slice(&src.octets());
    buf[16..20].copy_from_slice(&dst.octets());
    let csum = !fold(sum(&buf[..IPV4_HLEN]));
    buf[10..12].copy_from_slice(&csum.to_be_bytes());
}

/// `buf` 是一个 IP 包的缓冲区，UDP 载荷已经放在 `buf[28..28 + payload_len]`；
/// 补上 IPv4 和 UDP 首部（校验和算全），返回 IP 包的总长度。
///
/// 自己拼的 UDP 包不用部分校验和：DHCP 客户端常用原始套接字收包并自己验校验和，
/// 遇到「等网卡补完」的校验和会当成坏包丢掉。
pub(crate) fn write_udp(buf: &mut [u8], src: SocketAddrV4, dst: SocketAddrV4, payload_len: usize, id: u16) -> usize {
    let udp_len = UDP_HLEN + payload_len;
    write_ipv4(buf, *src.ip(), *dst.ip(), PROTO_UDP, udp_len, id);
    let udp = &mut buf[IPV4_HLEN..IPV4_HLEN + udp_len];
    udp[0..2].copy_from_slice(&src.port().to_be_bytes());
    udp[2..4].copy_from_slice(&dst.port().to_be_bytes());
    udp[4..6].copy_from_slice(&(udp_len as u16).to_be_bytes());
    udp[6..8].fill(0);
    let mut csum = !fold(pseudo_sum(*src.ip(), *dst.ip(), PROTO_UDP, udp_len) + sum(udp));
    if csum == 0 {
        // UDP 里 0 表示「没有校验和」，算出来恰好是 0 时要写成全 1。
        csum = 0xffff;
    }
    udp[6..8].copy_from_slice(&csum.to_be_bytes());
    IPV4_HLEN + udp_len
}

/// 写以太网首部。
pub(crate) fn write_eth(buf: &mut [u8], dst: [u8; 6], src: [u8; 6], ethertype: u16) {
    buf[0..6].copy_from_slice(&dst);
    buf[6..12].copy_from_slice(&src);
    buf[12..14].copy_from_slice(&ethertype.to_be_bytes());
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    /// 校验一个 IPv4 包的首部校验和，以及 TCP / UDP / ICMP 的校验和。
    pub(crate) fn checksums_ok(packet: &[u8]) -> bool {
        let Some(ip) = parse_ipv4(packet) else { return false };
        let header_len = packet.len() - ip.payload.len();
        if fold(sum(&packet[..header_len])) != 0xffff {
            return false;
        }
        match ip.proto {
            PROTO_ICMP => fold(sum(ip.payload)) == 0xffff,
            PROTO_UDP if be16(ip.payload, 6) == 0 => true,
            PROTO_TCP | PROTO_UDP => {
                fold(pseudo_sum(ip.src, ip.dst, ip.proto, ip.payload.len()) + sum(ip.payload)) == 0xffff
            }
            _ => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_matches_rfc1071_example() {
        // RFC 1071 第 3 节的例子：00 01 f2 03 f4 f5 f6 f7 的和折叠后是 ddf2。
        let data = [0x00, 0x01, 0xf2, 0x03, 0xf4, 0xf5, 0xf6, 0xf7];
        assert_eq!(fold(sum(&data)), 0xddf2);
        // 奇数长度按末尾补零处理，且与逐字节拆开相加的结果一致。
        for len in 0..data.len() {
            let mut reference = 0u64;
            for (i, b) in data[..len].iter().enumerate() {
                reference += if i % 2 == 0 { (*b as u64) << 8 } else { *b as u64 };
            }
            assert_eq!(fold(sum(&data[..len])), fold(reference), "长度 {len}");
        }
    }

    #[test]
    fn udp_packet_round_trips_and_verifies() {
        let mut buf = [0u8; 128];
        let payload = b"peregrine";
        buf[28..28 + payload.len()].copy_from_slice(payload);
        let src = SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 3), 53);
        let dst = SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 15), 40000);
        let len = write_udp(&mut buf, src, dst, payload.len(), 7);
        assert_eq!(len, 28 + payload.len());
        let ip = parse_ipv4(&buf[..len]).unwrap();
        assert_eq!((ip.src, ip.dst, ip.proto), (*src.ip(), *dst.ip(), PROTO_UDP));
        assert_eq!(&ip.payload[8..], payload);
        assert!(testing::checksums_ok(&buf[..len]));
        buf[30] ^= 1;
        assert!(!testing::checksums_ok(&buf[..len]), "改了载荷校验和就该对不上");
    }

    #[test]
    fn rejects_fragments_and_truncated_packets() {
        let mut buf = [0u8; 64];
        write_ipv4(&mut buf, Ipv4Addr::new(10, 0, 2, 15), Ipv4Addr::new(1, 1, 1, 1), PROTO_UDP, 20, 1);
        assert!(parse_ipv4(&buf).is_some(), "以太网填充出来的多余字节不影响解析");
        assert_eq!(parse_ipv4(&buf).unwrap().packet.len(), 40);
        assert!(parse_ipv4(&buf[..39]).is_none(), "比首部声明的长度短");
        buf[6] = 0x20; // MF
        assert!(parse_ipv4(&buf).is_none());
        buf[6] = 0;
        buf[7] = 8; // 片偏移
        assert!(parse_ipv4(&buf).is_none());
        buf[7] = 0;
        buf[0] = 0x65;
        assert!(parse_ipv4(&buf).is_none(), "不是 IPv4");
    }
}
