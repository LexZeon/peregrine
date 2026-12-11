//! 主机实际在用的 DNS 服务器。
//!
//! 客户机发往虚拟 DNS 地址的查询原样转给这里找到的服务器，NAT 自己不解析也不缓存。

use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

pub(crate) const DNS_PORT: u16 = 53;

/// 主机的 DNS 配置会变（换 Wi-Fi、连 VPN），隔这么久重新读一次。
const REFRESH: Duration = Duration::from_secs(5);

pub(crate) struct Upstreams {
    /// 配置里写死的服务器；非空时不再看系统配置。
    fixed: Vec<SocketAddr>,
    cached: Vec<SocketAddr>,
    checked: Option<Instant>,
    warned: bool,
}

impl Upstreams {
    pub fn new(fixed: Vec<SocketAddr>) -> Upstreams {
        Upstreams { fixed, cached: Vec::new(), checked: None, warned: false }
    }

    /// 当前可用的上游服务器，按优先顺序。可能为空（主机没有网络）。
    pub fn get(&mut self, now: Instant) -> &[SocketAddr] {
        if !self.fixed.is_empty() {
            return &self.fixed;
        }
        if self.checked.is_none_or(|t| now.duration_since(t) >= REFRESH) {
            self.checked = Some(now);
            self.cached = system_servers().into_iter().map(|ip| SocketAddr::new(ip, DNS_PORT)).collect();
            if self.cached.is_empty() && !self.warned {
                self.warned = true;
                log::warn!("net: 没找到主机的 DNS 服务器，客户机的域名解析会失败");
            }
        }
        &self.cached
    }
}

/// 从 resolv.conf 的内容里取出 nameserver。
///
/// 带作用域的链路本地 IPv6 地址（`fe80::1%en0`）用不了——转发用的套接字不知道该走哪块网卡——跳过。
#[cfg(any(unix, test))]
pub(crate) fn parse_resolv_conf(text: &str) -> Vec<IpAddr> {
    let mut servers = Vec::new();
    for line in text.lines() {
        let line = line.split(['#', ';']).next().unwrap_or("");
        let mut words = line.split_whitespace();
        if words.next() != Some("nameserver") {
            continue;
        }
        if let Some(ip) = words.next().and_then(|w| w.parse::<IpAddr>().ok()) {
            if usable(&ip) && !servers.contains(&ip) {
                servers.push(ip);
            }
        }
    }
    servers
}

fn usable(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => !v4.is_unspecified() && !v4.is_broadcast() && !v4.is_multicast(),
        // 链路本地地址没有作用域就没法用；fec0::/10 是 Windows 给没配 DNS 的网卡填的占位地址。
        IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            !v6.is_unspecified() && !v6.is_multicast() && first & 0xffc0 != 0xfe80 && first & 0xffc0 != 0xfec0
        }
    }
}

/// IPv4 的排前面：客户机这一侧只有 IPv4，主机的 IPv4 通路多半也更可靠。
fn prefer_v4(mut servers: Vec<IpAddr>) -> Vec<IpAddr> {
    servers.sort_by_key(|ip| ip.is_ipv6());
    servers
}

#[cfg(unix)]
fn system_servers() -> Vec<IpAddr> {
    // macOS 上这个文件由系统按当前的首选网络维护；Linux 上就是解析器配置本身。
    match std::fs::read_to_string("/etc/resolv.conf") {
        Ok(text) => prefer_v4(parse_resolv_conf(&text)),
        Err(_) => Vec::new(),
    }
}

#[cfg(windows)]
fn system_servers() -> Vec<IpAddr> {
    let Ok(adapters) = ipconfig::get_adapters() else { return Vec::new() };
    let mut candidates: Vec<&ipconfig::Adapter> = adapters
        .iter()
        .filter(|a| a.oper_status() == ipconfig::OperStatus::IfOperStatusUp)
        .filter(|a| a.if_type() != ipconfig::IfType::SoftwareLoopback)
        // 没有网关的网卡（虚拟交换机、仅主机网络）上的 DNS 通常解析不了公网域名。
        .filter(|a| !a.gateways().is_empty())
        .collect();
    // 跃点数小的网卡是系统首选的出口。
    candidates.sort_by_key(|a| a.ipv4_metric());
    let mut servers = Vec::new();
    for adapter in candidates {
        for ip in adapter.dns_servers() {
            if usable(ip) && !servers.contains(ip) {
                servers.push(*ip);
            }
        }
    }
    prefer_v4(servers)
}

#[cfg(not(any(unix, windows)))]
fn system_servers() -> Vec<IpAddr> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_resolv_conf() {
        let text = "\
# 由系统生成
search lan example.com
nameserver 192.168.1.1
nameserver fe80::1%en0
nameserver   2001:4860:4860::8888   # 行尾注释
nameserver 192.168.1.1
nameserver not-an-address
nameserver 0.0.0.0
options ndots:1
; nameserver 9.9.9.9
";
        let servers = parse_resolv_conf(text);
        assert_eq!(servers, vec!["192.168.1.1".parse::<IpAddr>().unwrap(), "2001:4860:4860::8888".parse().unwrap()]);
        assert!(parse_resolv_conf("").is_empty());
    }

    #[test]
    fn filters_unusable_and_orders_v4_first() {
        assert!(!usable(&"fe80::1".parse().unwrap()));
        assert!(!usable(&"fec0:0:0:ffff::1".parse().unwrap()));
        assert!(usable(&"127.0.0.53".parse().unwrap()), "本机解析器（systemd-resolved 等）是合法的上游");
        let ordered = prefer_v4(vec!["2001:db8::1".parse().unwrap(), "1.1.1.1".parse().unwrap(), "2001:db8::2".parse().unwrap()]);
        assert_eq!(ordered[0], "1.1.1.1".parse::<IpAddr>().unwrap());
        assert_eq!(ordered[1], "2001:db8::1".parse::<IpAddr>().unwrap(), "同族之间保持原来的顺序");
    }

    #[test]
    fn fixed_servers_override_the_system() {
        let fixed: SocketAddr = "127.0.0.1:5353".parse().unwrap();
        let mut up = Upstreams::new(vec![fixed]);
        assert_eq!(up.get(Instant::now()), &[fixed]);
    }

    #[test]
    fn reads_system_configuration_without_panicking() {
        // 结果取决于运行测试的机器，这里只确认能读、且返回的都是可用地址。
        let mut up = Upstreams::new(Vec::new());
        for server in up.get(Instant::now()) {
            assert!(usable(&server.ip()));
            assert_eq!(server.port(), DNS_PORT);
        }
    }
}
