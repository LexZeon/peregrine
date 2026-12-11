//! 只服务一个客户机的 DHCP 服务器：永远发同一个地址。
//!
//! 安卓靠 DHCP 拿地址、网关、DNS，所以这里要把这几样（外加 MTU 和租期）都给全。

use std::net::Ipv4Addr;

use super::wire::BROADCAST_MAC;

pub(crate) const SERVER_PORT: u16 = 67;
pub(crate) const CLIENT_PORT: u16 = 68;

const BOOTREQUEST: u8 = 1;
const BOOTREPLY: u8 = 2;
const MAGIC: [u8; 4] = [99, 130, 83, 99];
const OPTIONS: usize = 240;
/// BOOTP 报文至少这么长，有的客户端会丢掉更短的。
const MIN_LEN: usize = 300;

const DISCOVER: u8 = 1;
const OFFER: u8 = 2;
const REQUEST: u8 = 3;
const ACK: u8 = 5;
const NAK: u8 = 6;
const INFORM: u8 = 8;

const OPT_PAD: u8 = 0;
const OPT_SUBNET_MASK: u8 = 1;
const OPT_ROUTER: u8 = 3;
const OPT_DNS: u8 = 6;
const OPT_MTU: u8 = 26;
const OPT_BROADCAST: u8 = 28;
const OPT_REQUESTED_IP: u8 = 50;
const OPT_LEASE_TIME: u8 = 51;
const OPT_MESSAGE_TYPE: u8 = 53;
const OPT_SERVER_ID: u8 = 54;
const OPT_RENEWAL: u8 = 58;
const OPT_REBINDING: u8 = 59;
const OPT_END: u8 = 255;

pub(crate) struct Params {
    /// 服务器（也就是网关）的地址。
    pub server: Ipv4Addr,
    /// 发给客户机的地址。
    pub client: Ipv4Addr,
    pub mask: Ipv4Addr,
    pub broadcast: Ipv4Addr,
    pub dns: Ipv4Addr,
    pub mtu: u16,
    pub lease_secs: u32,
}

pub(crate) struct Reply {
    /// IP 层的目的地址。
    pub dst: Ipv4Addr,
    /// 以太网层的目的地址。
    pub mac: [u8; 6],
    /// 写进输出缓冲区的 BOOTP 报文长度。
    pub len: usize,
}

fn ipv4_at(data: &[u8], at: usize) -> Ipv4Addr {
    Ipv4Addr::new(data[at], data[at + 1], data[at + 2], data[at + 3])
}

/// 在选项区里找一个选项的内容。
fn option(options: &[u8], code: u8) -> Option<&[u8]> {
    let mut rest = options;
    loop {
        match *rest.first()? {
            OPT_PAD => rest = &rest[1..],
            OPT_END => return None,
            c => {
                let len = *rest.get(1)? as usize;
                let value = rest.get(2..2 + len)?;
                if c == code {
                    return Some(value);
                }
                rest = &rest[2 + len..];
            }
        }
    }
}

/// 处理客户机发来的一个 DHCP 报文（UDP 载荷），应答写进 `out`（至少 [`MIN_LEN`] 字节）。
/// 不需要应答时返回 `None`。
pub(crate) fn handle(p: &Params, request: &[u8], out: &mut [u8]) -> Option<Reply> {
    if request.len() < OPTIONS || request[0] != BOOTREQUEST || request[236..240] != MAGIC {
        return None;
    }
    // 只认以太网硬件地址。
    if request[1] != 1 || request[2] != 6 {
        return None;
    }
    let options = &request[OPTIONS..];
    let kind = *option(options, OPT_MESSAGE_TYPE)?.first()?;
    let ciaddr = ipv4_at(request, 12);
    let broadcast_flag = request[10] & 0x80 != 0;

    let reply_kind = match kind {
        DISCOVER => OFFER,
        REQUEST => {
            // 客户端选了别的服务器（理论上不存在）：不关我们的事。
            if let Some(id) = option(options, OPT_SERVER_ID) {
                if id != p.server.octets() {
                    return None;
                }
            }
            let wanted = match option(options, OPT_REQUESTED_IP) {
                Some(ip) if ip.len() == 4 => ipv4_at(ip, 0),
                _ => ciaddr,
            };
            // 客户机想续用别的网络留下的旧地址：明确拒绝，它才会马上重新 DISCOVER，而不是干等超时。
            if wanted != p.client && !wanted.is_unspecified() {
                NAK
            } else {
                ACK
            }
        }
        INFORM => ACK,
        _ => return None,
    };

    let out = out.get_mut(..MIN_LEN)?;
    out.fill(0);
    out[0] = BOOTREPLY;
    out[1] = 1;
    out[2] = 6;
    out[4..8].copy_from_slice(&request[4..8]); // xid
    out[10..12].copy_from_slice(&request[10..12]); // flags
    out[28..44].copy_from_slice(&request[28..44]); // chaddr
    out[236..240].copy_from_slice(&MAGIC);

    let mut at = OPTIONS;
    let mut put = |code: u8, value: &[u8]| {
        out[at] = code;
        out[at + 1] = value.len() as u8;
        out[at + 2..at + 2 + value.len()].copy_from_slice(value);
        at += 2 + value.len();
    };
    put(OPT_MESSAGE_TYPE, &[reply_kind]);
    put(OPT_SERVER_ID, &p.server.octets());
    if reply_kind != NAK {
        // INFORM 的客户端已经有地址了，只要其余配置，不给地址和租期。
        if kind != INFORM {
            put(OPT_LEASE_TIME, &p.lease_secs.to_be_bytes());
            put(OPT_RENEWAL, &(p.lease_secs / 2).to_be_bytes());
            put(OPT_REBINDING, &(p.lease_secs / 8 * 7).to_be_bytes());
        }
        put(OPT_SUBNET_MASK, &p.mask.octets());
        put(OPT_BROADCAST, &p.broadcast.octets());
        put(OPT_ROUTER, &p.server.octets());
        put(OPT_DNS, &p.dns.octets());
        put(OPT_MTU, &p.mtu.to_be_bytes());
    }
    out[at] = OPT_END;

    if reply_kind != NAK {
        out[12..16].copy_from_slice(&ciaddr.octets());
        if kind != INFORM {
            out[16..20].copy_from_slice(&p.client.octets()); // yiaddr
        }
        out[20..24].copy_from_slice(&p.server.octets()); // siaddr
    }

    let mut client_mac = [0u8; 6];
    client_mac.copy_from_slice(&request[28..34]);
    // RFC 2131 4.1：NAK 一律广播；客户端已有地址就单播给它；它要求广播就广播；
    // 否则按它的硬件地址把包直接送到将要分配的地址上。
    let (dst, mac) = if reply_kind == NAK {
        (Ipv4Addr::BROADCAST, BROADCAST_MAC)
    } else if !ciaddr.is_unspecified() {
        (ciaddr, client_mac)
    } else if broadcast_flag {
        (Ipv4Addr::BROADCAST, BROADCAST_MAC)
    } else {
        (p.client, client_mac)
    };
    Some(Reply { dst, mac, len: MIN_LEN })
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    /// 拼一个客户端报文。
    pub(crate) fn request(kind: u8, xid: u32, mac: [u8; 6], ciaddr: Ipv4Addr, broadcast: bool, extra: &[(u8, &[u8])]) -> Vec<u8> {
        let mut m = vec![0u8; OPTIONS];
        m[0] = BOOTREQUEST;
        m[1] = 1;
        m[2] = 6;
        m[4..8].copy_from_slice(&xid.to_be_bytes());
        if broadcast {
            m[10] = 0x80;
        }
        m[12..16].copy_from_slice(&ciaddr.octets());
        m[28..34].copy_from_slice(&mac);
        m[236..240].copy_from_slice(&MAGIC);
        m.extend_from_slice(&[OPT_MESSAGE_TYPE, 1, kind]);
        for (code, value) in extra {
            m.push(*code);
            m.push(value.len() as u8);
            m.extend_from_slice(value);
        }
        m.push(OPT_END);
        m
    }

    pub(crate) fn discover(xid: u32, mac: [u8; 6]) -> Vec<u8> {
        request(DISCOVER, xid, mac, Ipv4Addr::UNSPECIFIED, false, &[])
    }

    pub(crate) fn request_for(xid: u32, mac: [u8; 6], ip: Ipv4Addr, server: Ipv4Addr) -> Vec<u8> {
        request(REQUEST, xid, mac, Ipv4Addr::UNSPECIFIED, false, &[(OPT_REQUESTED_IP, &ip.octets()), (OPT_SERVER_ID, &server.octets())])
    }

    /// 应答里的关键内容。
    #[derive(Debug, PartialEq, Eq)]
    pub(crate) struct Lease {
        pub kind: u8,
        pub xid: u32,
        pub yiaddr: Ipv4Addr,
        pub server: Option<Ipv4Addr>,
        pub mask: Option<Ipv4Addr>,
        pub router: Option<Ipv4Addr>,
        pub dns: Option<Ipv4Addr>,
        pub mtu: Option<u16>,
        pub lease_secs: Option<u32>,
    }

    pub(crate) const KIND_OFFER: u8 = OFFER;
    pub(crate) const KIND_ACK: u8 = ACK;
    pub(crate) const KIND_NAK: u8 = NAK;
    pub(crate) const KIND_REQUEST: u8 = REQUEST;
    pub(crate) const KIND_INFORM: u8 = INFORM;
    pub(crate) const REQUESTED_IP: u8 = OPT_REQUESTED_IP;

    pub(crate) fn parse_reply(m: &[u8]) -> Lease {
        assert!(m.len() >= MIN_LEN && m[0] == BOOTREPLY && m[236..240] == MAGIC);
        let options = &m[OPTIONS..];
        let ip = |code| option(options, code).map(|v| ipv4_at(v, 0));
        Lease {
            kind: option(options, OPT_MESSAGE_TYPE).unwrap()[0],
            xid: u32::from_be_bytes(m[4..8].try_into().unwrap()),
            yiaddr: ipv4_at(m, 16),
            server: ip(OPT_SERVER_ID),
            mask: ip(OPT_SUBNET_MASK),
            router: ip(OPT_ROUTER),
            dns: ip(OPT_DNS),
            mtu: option(options, OPT_MTU).map(|v| u16::from_be_bytes([v[0], v[1]])),
            lease_secs: option(options, OPT_LEASE_TIME).map(|v| u32::from_be_bytes(v.try_into().unwrap())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;

    const MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
    const SERVER: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
    const CLIENT: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 15);

    fn params() -> Params {
        Params {
            server: SERVER,
            client: CLIENT,
            mask: Ipv4Addr::new(255, 255, 255, 0),
            broadcast: Ipv4Addr::new(10, 0, 2, 255),
            dns: Ipv4Addr::new(10, 0, 2, 3),
            mtu: 65520,
            lease_secs: 86400,
        }
    }

    fn full_lease(kind: u8, xid: u32) -> Lease {
        Lease {
            kind,
            xid,
            yiaddr: CLIENT,
            server: Some(SERVER),
            mask: Some(Ipv4Addr::new(255, 255, 255, 0)),
            router: Some(SERVER),
            dns: Some(Ipv4Addr::new(10, 0, 2, 3)),
            mtu: Some(65520),
            lease_secs: Some(86400),
        }
    }

    #[test]
    fn discover_offer_request_ack() {
        let mut out = [0u8; 576];
        let reply = handle(&params(), &discover(0x1234, MAC), &mut out).unwrap();
        // 客户端还没有地址、也没要求广播：按硬件地址直接送到将要分配的地址。
        assert_eq!((reply.dst, reply.mac), (CLIENT, MAC));
        assert_eq!(parse_reply(&out[..reply.len]), full_lease(KIND_OFFER, 0x1234));
        assert_eq!(out[28..34], MAC, "chaddr 要原样带回");

        let reply = handle(&params(), &request_for(0x1235, MAC, CLIENT, SERVER), &mut out).unwrap();
        assert_eq!(parse_reply(&out[..reply.len]), full_lease(KIND_ACK, 0x1235));
    }

    #[test]
    fn honours_broadcast_flag_and_renewals() {
        let mut out = [0u8; 576];
        let m = request(1, 1, MAC, Ipv4Addr::UNSPECIFIED, true, &[]);
        let reply = handle(&params(), &m, &mut out).unwrap();
        assert_eq!((reply.dst, reply.mac), (Ipv4Addr::BROADCAST, BROADCAST_MAC));
        assert_eq!(out[10], 0x80, "flags 原样带回");

        // 续租：客户端已经在用这个地址，直接单播，没有 server id 和 requested ip 选项。
        let m = request(KIND_REQUEST, 2, MAC, CLIENT, false, &[]);
        let reply = handle(&params(), &m, &mut out).unwrap();
        assert_eq!((reply.dst, reply.mac), (CLIENT, MAC));
        assert_eq!(parse_reply(&out[..reply.len]).kind, KIND_ACK);
    }

    #[test]
    fn naks_foreign_addresses_and_ignores_other_servers() {
        let mut out = [0u8; 576];
        // 重启后想续用在别的网络拿到的地址。
        let stale = Ipv4Addr::new(192, 168, 1, 77);
        let m = request(KIND_REQUEST, 3, MAC, Ipv4Addr::UNSPECIFIED, false, &[(REQUESTED_IP, &stale.octets())]);
        let reply = handle(&params(), &m, &mut out).unwrap();
        let lease = parse_reply(&out[..reply.len]);
        assert_eq!((lease.kind, lease.yiaddr, lease.router), (KIND_NAK, Ipv4Addr::UNSPECIFIED, None));
        assert_eq!((reply.dst, reply.mac), (Ipv4Addr::BROADCAST, BROADCAST_MAC));

        // 明确选了另一台服务器。
        let m = request_for(4, MAC, CLIENT, Ipv4Addr::new(10, 0, 2, 99));
        assert!(handle(&params(), &m, &mut out).is_none());
    }

    #[test]
    fn inform_gets_configuration_without_a_lease() {
        let mut out = [0u8; 576];
        let m = request(KIND_INFORM, 5, MAC, CLIENT, false, &[]);
        let reply = handle(&params(), &m, &mut out).unwrap();
        let lease = parse_reply(&out[..reply.len]);
        assert_eq!((lease.kind, lease.yiaddr, lease.lease_secs), (KIND_ACK, Ipv4Addr::UNSPECIFIED, None));
        assert_eq!(lease.dns, Some(Ipv4Addr::new(10, 0, 2, 3)));
    }

    #[test]
    fn malformed_requests_are_ignored() {
        let mut out = [0u8; 576];
        let good = discover(1, MAC);
        assert!(handle(&params(), &good[..200], &mut out).is_none(), "截断");
        let mut bad = good.clone();
        bad[236] = 0;
        assert!(handle(&params(), &bad, &mut out).is_none(), "魔数不对");
        let mut bad = good.clone();
        bad[0] = 2;
        assert!(handle(&params(), &bad, &mut out).is_none(), "不是请求");
        // 选项长度指到报文外面去了。
        let mut bad = good[..240].to_vec();
        bad.extend_from_slice(&[53, 200, 1]);
        assert!(handle(&params(), &bad, &mut out).is_none());
        // 没有消息类型。
        let mut bad = good[..240].to_vec();
        bad.push(255);
        assert!(handle(&params(), &bad, &mut out).is_none());
    }
}
