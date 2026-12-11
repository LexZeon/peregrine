//! 等着交给客户机的帧。
//!
//! NAT 里所有要发给客户机的东西（smoltcp 产生的 TCP 段、UDP 回包、DHCP / ARP / ICMP 应答）
//! 都先落在这里，网卡设备再把它们搬进客户机的接收缓冲区。队列有上限：满了之后各个来源
//! 都停下来（TCP 数据留在套接字缓冲区，UDP 数据报留在主机内核里），而不是无限堆积。

use std::collections::VecDeque;

use super::wire::{self, ETHERTYPE_IPV4, ETH_HLEN, MAX_IP_LEN};
use crate::virtio::net::PartialCsum;

/// 每个帧缓冲区的大小：装得下最大的 IP 包。固定大小才能不看内容地反复使用。
pub(crate) const FRAME_BUF: usize = ETH_HLEN + MAX_IP_LEN;

/// 队列里最多攒这么多帧。大 MTU 下这相当于约 2 MB 的在途数据，
/// 足够网卡一轮搬完，又不至于让延迟敏感的小包排在一长串大包后面太久。
const LIMIT: usize = 32;

/// TCP 数据最多占用这么多，剩下的留给 UDP / ICMP：一条跑满的 TCP 连接不能把 DNS 回答饿死。
const BULK_LIMIT: usize = 24;

/// 无论如何不超过这么多帧。对客户机来包的直接应答（ARP、DHCP、ping、RST）不受上面两个
/// 限制，但客户机要是只发不收，这些应答也不能无限堆下去。
const HARD_LIMIT: usize = 256;

struct Frame {
    buf: Box<[u8]>,
    len: usize,
    csum: Option<PartialCsum>,
}

pub(crate) struct OutQueue {
    queue: VecDeque<Frame>,
    /// 用过的缓冲区留着再用，稳定运行时不再分配内存。
    spare: Vec<Box<[u8]>>,
    our_mac: [u8; 6],
    /// 客户机的 MAC，从它发来的帧里学到。
    pub guest_mac: [u8; 6],
    /// 累计入队的帧数（调用方用它判断某一步有没有产生新的帧）。
    pushed: u64,
}

impl OutQueue {
    pub fn new(our_mac: [u8; 6], guest_mac: [u8; 6]) -> OutQueue {
        OutQueue { queue: VecDeque::new(), spare: Vec::new(), our_mac, guest_mac, pushed: 0 }
    }

    /// 还能不能再放帧。
    pub fn has_room(&self) -> bool {
        self.queue.len() < LIMIT
    }

    /// 还能不能再放 TCP 的段。
    pub fn has_bulk_room(&self) -> bool {
        self.queue.len() < BULK_LIMIT
    }

    pub fn pushed(&self) -> u64 {
        self.pushed
    }

    /// 取一个空白缓冲区（长度 [`FRAME_BUF`]，内容未定义）。不用了要 [`give_back`](Self::give_back)。
    pub fn take_buf(&mut self) -> Box<[u8]> {
        self.spare.pop().unwrap_or_else(|| vec![0u8; FRAME_BUF].into_boxed_slice())
    }

    pub fn give_back(&mut self, buf: Box<[u8]>) {
        if self.spare.len() < LIMIT {
            self.spare.push(buf);
        }
    }

    /// `buf[14..14 + ip_len]` 里是一个发给客户机的 IPv4 包；补上以太网首部后入队。
    pub fn push_ip(&mut self, mut buf: Box<[u8]>, ip_len: usize, csum: Option<PartialCsum>) {
        wire::write_eth(&mut buf, self.guest_mac, self.our_mac, ETHERTYPE_IPV4);
        self.push_frame(buf, ETH_HLEN + ip_len, csum);
    }

    /// `buf[..len]` 是一个完整的以太网帧。
    pub fn push_frame(&mut self, buf: Box<[u8]>, len: usize, csum: Option<PartialCsum>) {
        debug_assert!(len <= buf.len());
        if self.queue.len() >= HARD_LIMIT {
            self.give_back(buf);
            return;
        }
        self.queue.push_back(Frame { buf, len, csum });
        self.pushed += 1;
    }

    pub fn front_mut(&mut self) -> Option<(&mut [u8], Option<PartialCsum>)> {
        self.queue.front_mut().map(|f| (&mut f.buf[..f.len], f.csum))
    }

    pub fn pop(&mut self) {
        if let Some(frame) = self.queue.pop_front() {
            self.give_back(frame.buf);
        }
    }

    pub fn clear(&mut self) {
        while !self.queue.is_empty() {
            self.pop();
        }
    }
}
