//! 用户态网络：不需要主机上任何特权的 NAT，接在 [virtio-net](crate::virtio::net) 后面。
//!
//! 客户机看到的是一个只有它自己和一台「路由器」的小局域网（地址沿用安卓模拟器的惯例）：
//!
//! | 地址 | 是什么 |
//! |---|---|
//! | `10.0.2.15/24` | 客户机，由内置的 DHCP 服务器分配 |
//! | `10.0.2.2` | 网关。打开 [`NatConfig::host_loopback`] 后也代表主机的 `127.0.0.1` |
//! | `10.0.2.3` | DNS：查询被转给主机实际在用的 DNS 服务器 |
//!
//! 客户机发往外部的流量在这里终结，再用主机上普通的套接字发出去：
//!
//! - **TCP**：每条连接对应一个主机的非阻塞 TCP 套接字，见 [`tcp`]。
//! - **UDP**：客户机的每个源端口对应一个主机的 UDP 套接字，见 [`udp`]。
//! - **ICMP**：只支持 echo（ping），见 [`icmp`]。
//! - **ARP / DHCP**：NAT 自己回答。
//!
//! # 客户机够得着哪些地址
//!
//! 客户机里跑的是不可信的代码，所以默认情况下它**碰不到主机的回环地址**：发往网关地址的连接
//! 被拒绝，目的地址写成 `127.0.0.0/8` 的包也一样（客户机可以随便伪造目的地址，不能只防网关
//! 那一个）。同样被拒绝的还有 `0.0.0.0/8`、链路本地地址 `169.254.0.0/16`（云主机的元数据服务
//! 在这个网段）、组播和保留地址，以及虚拟网段里除网关和 DNS 以外的地址。
//! 其余地址——包括主机所在局域网里的机器、以及主机自己在局域网上的地址——和主机上任何一个
//! 普通进程能访问的范围相同。
//!
//! # 没有实现的
//!
//! - **IPv6**：客户机的 IPv6 帧被丢弃，也不发路由通告；客户机只会有 IPv4 地址。
//!   （主机的 DNS 服务器是 IPv6 地址没有关系，转发查询用的是主机的套接字。）
//! - **IP 分片**：分片的包被丢弃。客户机的 MTU 很大（默认 65520），正常不会产生分片；
//!   主机发来的、超过客户机 MTU 的 UDP 数据报被丢弃。
//! - **入站连接 / 端口转发**：外面连不进客户机。
//! - **ICMP 差错报文**：被拒绝的 UDP 数据报直接丢弃，不回「端口不可达」；traceroute 用不了。

mod dhcp;
mod dns;
mod frames;
mod icmp;
mod nat;
mod tcp;
mod udp;
mod wire;

#[cfg(test)]
mod tests;

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

pub use nat::Nat;

/// [`Nat`] 的配置。默认值就是上面表格里的那个网络。
#[derive(Clone, Debug)]
pub struct NatConfig {
    /// 客户机网卡的 MAC 地址（创建 virtio-net 设备时要用同一个）。
    pub guest_mac: [u8; 6],
    /// DHCP 分配给客户机的地址。
    pub guest_ip: Ipv4Addr,
    pub gateway: Ipv4Addr,
    /// 虚拟的 DNS 服务器地址。
    pub dns: Ipv4Addr,
    pub prefix_len: u8,
    /// 客户机的 MTU。虚拟链路上没有真正的线缆，MTU 越大每个包搬的数据越多；
    /// 客户机里的 TCP 连接在 NAT 这里就终结了，这个值不会传到真实网络上去。
    pub mtu: u16,
    /// 让客户机通过网关地址访问主机 `127.0.0.1` 上的服务（TCP 和 UDP）。
    ///
    /// **默认关闭**：主机回环上常有只打算给本机用的服务（调试端口、数据库、各种本地代理），
    /// 不应该暴露给客户机里不可信的应用。只在开发调试时打开。
    pub host_loopback: bool,
    /// 上游 DNS 服务器。留空则用主机的系统配置（并跟随它的变化）。
    pub dns_servers: Vec<SocketAddr>,
    /// DHCP 租期（秒）。
    pub lease_secs: u32,
    /// UDP 映射空闲多久后回收。
    pub udp_idle: Duration,
    /// DNS 查询的映射空闲多久后回收（解析器通常每次查询换一个源端口，这类映射要回收得快些）。
    pub dns_idle: Duration,
}

impl Default for NatConfig {
    fn default() -> NatConfig {
        NatConfig {
            guest_mac: [0x52, 0x54, 0x00, 0x12, 0x34, 0x56],
            guest_ip: Ipv4Addr::new(10, 0, 2, 15),
            gateway: Ipv4Addr::new(10, 0, 2, 2),
            dns: Ipv4Addr::new(10, 0, 2, 3),
            prefix_len: 24,
            mtu: 65520,
            host_loopback: false,
            dns_servers: Vec::new(),
            lease_secs: 86400,
            udp_idle: Duration::from_secs(120),
            dns_idle: Duration::from_secs(15),
        }
    }
}

impl NatConfig {
    pub(crate) fn mask(&self) -> u32 {
        u32::MAX << (32 - self.prefix_len as u32)
    }

    /// `ip` 是否在虚拟网段里。
    pub(crate) fn in_subnet(&self, ip: Ipv4Addr) -> bool {
        (u32::from(ip) ^ u32::from(self.gateway)) & self.mask() == 0
    }

    pub(crate) fn broadcast(&self) -> Ipv4Addr {
        Ipv4Addr::from(u32::from(self.gateway) | !self.mask())
    }

    fn validate(&self) -> Result<(), &'static str> {
        if !(8..=30).contains(&self.prefix_len) {
            return Err("前缀长度要在 8 到 30 之间");
        }
        let network = Ipv4Addr::from(u32::from(self.gateway) & self.mask());
        let hosts = [self.guest_ip, self.gateway, self.dns];
        if hosts.iter().any(|&ip| !self.in_subnet(ip) || ip == network || ip == self.broadcast()) {
            return Err("客户机、网关和 DNS 的地址要是同一个网段里的主机地址");
        }
        if self.guest_ip == self.gateway || self.guest_ip == self.dns || self.gateway == self.dns {
            return Err("客户机、网关和 DNS 的地址不能相同");
        }
        // 576 是 IPv4 要求每台主机都能收下的包长，DHCP 报文也按这个大小设计。
        if self.mtu < 576 {
            return Err("MTU 不能小于 576");
        }
        Ok(())
    }
}

/// 一个进程能同时打开多少文件描述符（每条 TCP 连接、每个 UDP 映射各占一个）。
/// macOS 的默认软上限只有 256，对一台跑着安卓的虚拟机来说太少，这里把软上限提到硬上限。
#[cfg(unix)]
fn raise_fd_limit() -> usize {
    // macOS 上硬上限可能是「无限」，但内核实际只接受到 OPEN_MAX。
    const CAP: libc::rlim_t = 10240;
    // SAFETY: 只是把一个合法的 rlimit 结构体传给内核读写。
    unsafe {
        let mut limit: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) != 0 {
            return 256;
        }
        let want = limit.rlim_max.min(CAP);
        if limit.rlim_cur < want {
            let raised = libc::rlimit { rlim_cur: want, rlim_max: limit.rlim_max };
            if libc::setrlimit(libc::RLIMIT_NOFILE, &raised) == 0 {
                limit.rlim_cur = want;
            }
        }
        limit.rlim_cur.min(CAP) as usize
    }
}

/// Windows 的套接字不占 C 运行时的文件描述符，没有这么紧的上限。
#[cfg(not(unix))]
fn raise_fd_limit() -> usize {
    10240
}
