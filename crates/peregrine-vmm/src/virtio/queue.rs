//! split virtqueue（virtio 1.x）。
//!
//! 支持间接描述符和 EVENT_IDX：前者让一个请求只占一个环位，后者让双方都能
//! 精确抑制不必要的通知——每省掉一次通知就是省掉一次陷出或一次中断注入。

use std::sync::atomic::{fence, Ordering};

use crate::mem::{GuestMemory, MemError, Pod};

const DESC_F_NEXT: u16 = 1;
const DESC_F_WRITE: u16 = 2;
const DESC_F_INDIRECT: u16 = 4;

const AVAIL_F_NO_INTERRUPT: u16 = 1;

#[repr(C)]
#[derive(Clone, Copy)]
struct Desc {
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
}
unsafe impl Pod for Desc {}

#[repr(C)]
#[derive(Clone, Copy)]
struct UsedElem {
    id: u32,
    len: u32,
}
unsafe impl Pod for UsedElem {}

#[derive(Debug, thiserror::Error)]
pub enum QueueError {
    #[error(transparent)]
    Mem(#[from] MemError),
    #[error("描述符链非法: {0}")]
    BadChain(&'static str),
}

/// 请求里的一段缓冲区。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Buf {
    pub addr: u64,
    pub len: u32,
    /// 设备可写（否则是驱动给设备的只读数据）。
    pub writable: bool,
}

/// 一个请求：一串缓冲区。结构体可重复使用以避免每个请求都分配内存。
#[derive(Default, Debug)]
pub struct Chain {
    pub head: u16,
    pub bufs: Vec<Buf>,
}

impl Chain {
    pub fn readable(&self) -> impl Iterator<Item = &Buf> {
        self.bufs.iter().filter(|b| !b.writable)
    }

    pub fn writable(&self) -> impl Iterator<Item = &Buf> {
        self.bufs.iter().filter(|b| b.writable)
    }
}

/// 驱动通过传输层寄存器配置出来的一个队列。
#[derive(Clone, Debug)]
pub struct Queue {
    size: u16,
    ready: bool,
    desc: u64,
    avail: u64,
    used: u64,
    event_idx: bool,
    next_avail: u16,
    next_used: u16,
    /// 上次发中断时的 used 下标，EVENT_IDX 判断要用。
    signalled_used: u16,
}

impl Queue {
    pub fn new(size: u16, ready: bool, desc: u64, avail: u64, used: u64, event_idx: bool) -> Queue {
        Queue { size, ready, desc, avail, used, event_idx, next_avail: 0, next_used: 0, signalled_used: 0 }
    }

    pub fn ready(&self) -> bool {
        self.ready && self.size != 0
    }

    pub fn size(&self) -> u16 {
        self.size
    }

    fn avail_idx(&self, mem: &GuestMemory) -> Result<u16, MemError> {
        mem.read_obj::<u16>(self.avail + 2)
    }

    /// 取出下一个请求填进 `chain`。没有新请求返回 `Ok(false)`。
    pub fn pop(&mut self, mem: &GuestMemory, chain: &mut Chain) -> Result<bool, QueueError> {
        if !self.ready() {
            return Ok(false);
        }
        fence(Ordering::SeqCst);
        if self.avail_idx(mem)? == self.next_avail {
            return Ok(false);
        }
        // 驱动是先写环位、再推进下标的。我们必须先看到新下标、再读环位，这两次读之间要有屏障：
        // 在弱内存序的 CPU（ARM）上，没有屏障时后一次读可以先执行，于是看到新下标却读到那个环位
        // 上一圈留下的旧内容，把一条不相干的链当成新请求处理并归还，驱动随即判定队列损坏
        // （Linux 报 `id N is not a head!`，之后这个队列再也不能用）。一直轮询队列的设备（网卡）
        // 实测每传几个 GB 就会撞上一次。Linux 的 vhost 在同一处也有一道 smp_rmb()。
        fence(Ordering::SeqCst);
        let slot = (self.next_avail % self.size) as u64;
        let head = mem.read_obj::<u16>(self.avail + 4 + slot * 2)?;
        self.next_avail = self.next_avail.wrapping_add(1);

        chain.head = head;
        chain.bufs.clear();
        self.walk(mem, self.desc, self.size as u32, head, true, &mut chain.bufs)?;
        Ok(true)
    }

    fn walk(
        &self,
        mem: &GuestMemory,
        table: u64,
        table_len: u32,
        first: u16,
        allow_indirect: bool,
        out: &mut Vec<Buf>,
    ) -> Result<(), QueueError> {
        let mut index = first as u32;
        // 链最长不会超过表长，超过就是成环了。
        for _ in 0..table_len {
            if index >= table_len {
                return Err(QueueError::BadChain("描述符下标越界"));
            }
            let d: Desc = mem.read_obj(table + index as u64 * 16)?;
            if d.flags & DESC_F_INDIRECT != 0 {
                if !allow_indirect || d.len % 16 != 0 || d.len == 0 {
                    return Err(QueueError::BadChain("间接描述符表非法"));
                }
                self.walk(mem, d.addr, d.len / 16, 0, false, out)?;
            } else {
                out.push(Buf { addr: d.addr, len: d.len, writable: d.flags & DESC_F_WRITE != 0 });
            }
            if d.flags & DESC_F_NEXT == 0 {
                return Ok(());
            }
            index = d.next as u32;
        }
        Err(QueueError::BadChain("描述符链成环"))
    }

    /// 把处理完的请求放进 used ring。`written` 是设备写进可写缓冲区的字节数。
    pub fn push_used(&mut self, mem: &GuestMemory, head: u16, written: u32) -> Result<(), MemError> {
        let slot = (self.next_used % self.size) as u64;
        mem.write_obj(self.used + 4 + slot * 8, UsedElem { id: head as u32, len: written })?;
        self.next_used = self.next_used.wrapping_add(1);
        fence(Ordering::SeqCst);
        mem.write_obj::<u16>(self.used + 2, self.next_used)?;
        fence(Ordering::SeqCst);
        Ok(())
    }

    /// 自上次调用以来放进 used ring 的请求，驱动是否要求为它们发中断。
    pub fn needs_interrupt(&mut self, mem: &GuestMemory) -> Result<bool, MemError> {
        let old = self.signalled_used;
        let new = self.next_used;
        if old == new {
            return Ok(false);
        }
        self.signalled_used = new;
        if self.event_idx {
            // used_event 紧跟在 avail ring 之后。
            let used_event = mem.read_obj::<u16>(self.avail + 4 + self.size as u64 * 2)?;
            Ok(new.wrapping_sub(used_event).wrapping_sub(1) < new.wrapping_sub(old))
        } else {
            Ok(mem.read_obj::<u16>(self.avail)? & AVAIL_F_NO_INTERRUPT == 0)
        }
    }

    /// 和 [`Queue::pop`] 一样，但队列空了的时候顺便告诉驱动「再放进请求时通知我」，
    /// 并复查一次，免得漏掉恰好这时放进来的。
    ///
    /// 等着驱动来喂的队列（它发给我们的包、它补给我们的接收缓冲区）都应该用这个取：
    /// 协商了 EVENT_IDX 以后，不重新登记的话驱动只会在第一个请求时通知一次，之后的就没人取了。
    pub fn pop_or_arm(&mut self, mem: &GuestMemory, chain: &mut Chain) -> Result<bool, QueueError> {
        if self.pop(mem, chain)? {
            return Ok(true);
        }
        if self.enable_notify(mem)? {
            return self.pop(mem, chain);
        }
        Ok(false)
    }

    /// 处理完一批后调用：告诉驱动「再有新请求请通知我」，并复查这期间是否已经来了新请求。
    /// 返回真表示还有请求要处理（调用方应继续循环，不要去睡）。
    pub fn enable_notify(&mut self, mem: &GuestMemory) -> Result<bool, MemError> {
        if !self.ready() {
            return Ok(false);
        }
        if self.event_idx {
            // avail_event 紧跟在 used ring 之后。
            mem.write_obj::<u16>(self.used + 4 + self.size as u64 * 8, self.next_avail)?;
        } else {
            mem.write_obj::<u16>(self.used, 0)?;
        }
        fence(Ordering::SeqCst);
        Ok(self.avail_idx(mem)? != self.next_avail)
    }

    /// 驱动是否已经放了还没取走的请求（不改变任何状态）。
    pub fn has_pending(&self, mem: &GuestMemory) -> Result<bool, MemError> {
        Ok(self.ready() && self.avail_idx(mem)? != self.next_avail)
    }

    /// 正在批量处理时调用：告诉驱动暂时不必通知。
    pub fn disable_notify(&mut self, mem: &GuestMemory) -> Result<(), MemError> {
        if self.ready() && !self.event_idx {
            // VRING_USED_F_NO_NOTIFY
            mem.write_obj::<u16>(self.used, 1)?;
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod testing {
    //! 在客户机内存里扮演驱动，供各设备的单元测试使用。
    use super::*;

    pub struct Driver {
        pub mem: GuestMemory,
        pub size: u16,
        pub desc: u64,
        pub avail: u64,
        pub used: u64,
        next_desc: u16,
        avail_idx: u16,
        pub last_used: u16,
    }

    impl Driver {
        /// 在 `base` 处布置一个长度为 `size` 的队列。
        pub fn new(mem: &GuestMemory, base: u64, size: u16) -> Driver {
            let desc = base;
            let avail = desc + size as u64 * 16;
            let used = (avail + 6 + size as u64 * 2 + 0xfff) & !0xfff;
            mem.fill(base, (used - base) as usize + 6 + size as usize * 8, 0).unwrap();
            Driver { mem: mem.clone(), size, desc, avail, used, next_desc: 0, avail_idx: 0, last_used: 0 }
        }

        pub fn queue(&self, event_idx: bool) -> Queue {
            Queue::new(self.size, true, self.desc, self.avail, self.used, event_idx)
        }

        /// 提交一个请求，返回链头下标。
        pub fn submit(&mut self, bufs: &[Buf]) -> u16 {
            let head = self.next_desc;
            for (i, b) in bufs.iter().enumerate() {
                let idx = self.next_desc;
                self.next_desc = (self.next_desc + 1) % self.size;
                let last = i == bufs.len() - 1;
                let flags = if b.writable { DESC_F_WRITE } else { 0 } | if last { 0 } else { DESC_F_NEXT };
                self.mem
                    .write_obj(self.desc + idx as u64 * 16, Desc { addr: b.addr, len: b.len, flags, next: self.next_desc })
                    .unwrap();
            }
            self.mem.write_obj::<u16>(self.avail + 4 + (self.avail_idx % self.size) as u64 * 2, head).unwrap();
            self.avail_idx = self.avail_idx.wrapping_add(1);
            self.mem.write_obj::<u16>(self.avail + 2, self.avail_idx).unwrap();
            head
        }

        /// 取回一个已完成的请求：(链头, 设备写入的字节数)。
        pub fn take_used(&mut self) -> Option<(u16, u32)> {
            let idx = self.mem.read_obj::<u16>(self.used + 2).unwrap();
            if idx == self.last_used {
                return None;
            }
            let e: UsedElem = self.mem.read_obj(self.used + 4 + (self.last_used % self.size) as u64 * 8).unwrap();
            self.last_used = self.last_used.wrapping_add(1);
            Some((e.id as u16, e.len))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::Driver;
    use super::*;

    fn mem() -> GuestMemory {
        GuestMemory::new(0x4000_0000, 1 << 20).unwrap()
    }

    #[test]
    fn pops_chains_in_order_and_returns_used() {
        let mem = mem();
        let mut drv = Driver::new(&mem, 0x4000_0000, 8);
        let mut q = drv.queue(false);
        let mut chain = Chain::default();
        assert!(!q.pop(&mem, &mut chain).unwrap());

        let h1 = drv.submit(&[
            Buf { addr: 0x4001_0000, len: 16, writable: false },
            Buf { addr: 0x4001_1000, len: 512, writable: true },
            Buf { addr: 0x4001_2000, len: 1, writable: true },
        ]);
        let h2 = drv.submit(&[Buf { addr: 0x4001_3000, len: 8, writable: false }]);

        assert!(q.pop(&mem, &mut chain).unwrap());
        assert_eq!(chain.head, h1);
        assert_eq!(chain.bufs.len(), 3);
        assert_eq!(chain.readable().count(), 1);
        assert_eq!(chain.writable().map(|b| b.len).sum::<u32>(), 513);
        q.push_used(&mem, chain.head, 513).unwrap();

        assert!(q.pop(&mem, &mut chain).unwrap());
        assert_eq!((chain.head, chain.bufs.len()), (h2, 1));
        q.push_used(&mem, chain.head, 0).unwrap();
        assert!(!q.pop(&mem, &mut chain).unwrap());

        assert_eq!(drv.take_used(), Some((h1, 513)));
        assert_eq!(drv.take_used(), Some((h2, 0)));
        assert_eq!(drv.take_used(), None);
        assert!(q.needs_interrupt(&mem).unwrap());
        assert!(!q.needs_interrupt(&mem).unwrap(), "没有新完成的请求时不应再要求中断");
    }

    #[test]
    fn follows_indirect_tables() {
        let mem = mem();
        let drv = Driver::new(&mem, 0x4000_0000, 8);
        let mut q = drv.queue(false);
        // 间接表放在 0x4002_0000：两段缓冲区。
        let table = 0x4002_0000u64;
        mem.write_obj(table, Desc { addr: 0x4003_0000, len: 16, flags: DESC_F_NEXT, next: 1 }).unwrap();
        mem.write_obj(table + 16, Desc { addr: 0x4003_1000, len: 4096, flags: DESC_F_WRITE, next: 0 }).unwrap();
        mem.write_obj(drv.desc, Desc { addr: table, len: 32, flags: DESC_F_INDIRECT, next: 0 }).unwrap();
        mem.write_obj::<u16>(drv.avail + 4, 0).unwrap();
        mem.write_obj::<u16>(drv.avail + 2, 1).unwrap();

        let mut chain = Chain::default();
        assert!(q.pop(&mem, &mut chain).unwrap());
        assert_eq!(
            chain.bufs,
            vec![
                Buf { addr: 0x4003_0000, len: 16, writable: false },
                Buf { addr: 0x4003_1000, len: 4096, writable: true }
            ]
        );
    }

    #[test]
    fn rejects_looping_chains() {
        let mem = mem();
        let drv = Driver::new(&mem, 0x4000_0000, 4);
        let mut q = drv.queue(false);
        mem.write_obj(drv.desc, Desc { addr: 0x4001_0000, len: 1, flags: DESC_F_NEXT, next: 1 }).unwrap();
        mem.write_obj(drv.desc + 16, Desc { addr: 0x4001_0000, len: 1, flags: DESC_F_NEXT, next: 0 }).unwrap();
        mem.write_obj::<u16>(drv.avail + 4, 0).unwrap();
        mem.write_obj::<u16>(drv.avail + 2, 1).unwrap();
        assert!(matches!(q.pop(&mem, &mut Chain::default()), Err(QueueError::BadChain(_))));
    }

    #[test]
    fn event_idx_suppresses_interrupts_until_threshold() {
        let mem = mem();
        let mut drv = Driver::new(&mem, 0x4000_0000, 8);
        let mut q = drv.queue(true);
        let used_event = drv.avail + 4 + 8 * 2;
        // 驱动说：等 used 下标越过 2（即完成第 3 个请求）再中断我。
        mem.write_obj::<u16>(used_event, 2).unwrap();
        let mut chain = Chain::default();
        let mut fired = Vec::new();
        for _ in 0..4 {
            drv.submit(&[Buf { addr: 0x4001_0000, len: 1, writable: false }]);
            assert!(q.pop(&mem, &mut chain).unwrap());
            q.push_used(&mem, chain.head, 0).unwrap();
            fired.push(q.needs_interrupt(&mem).unwrap());
        }
        assert_eq!(fired, vec![false, false, true, false]);

        // enable_notify 把 avail_event 设成已消费到的位置，并报告没有遗漏的请求。
        assert!(!q.enable_notify(&mem).unwrap());
        assert_eq!(mem.read_obj::<u16>(drv.used + 4 + 8 * 8).unwrap(), 4);
        drv.submit(&[Buf { addr: 0x4001_0000, len: 1, writable: false }]);
        assert!(q.enable_notify(&mem).unwrap());
    }

    #[test]
    fn pop_or_arm_asks_for_a_kick_once_the_queue_runs_dry() {
        let mem = mem();
        let mut drv = Driver::new(&mem, 0x4000_0000, 8);
        let mut q = drv.queue(true);
        let avail_event = drv.used + 4 + 8 * 8;
        let buf = [Buf { addr: 0x4001_0000, len: 1, writable: false }];
        let mut chain = Chain::default();

        drv.submit(&buf);
        assert!(q.pop_or_arm(&mem, &mut chain).unwrap());
        assert_eq!(mem.read_obj::<u16>(avail_event).unwrap(), 0, "还有请求时不必登记");
        assert!(!q.pop_or_arm(&mem, &mut chain).unwrap());
        // 登记在「已经取到第 1 个」：驱动放第 2 个时按规则必须通知。
        assert_eq!(mem.read_obj::<u16>(avail_event).unwrap(), 1);
        drv.submit(&buf);
        drv.submit(&buf);
        assert!(q.pop_or_arm(&mem, &mut chain).unwrap());
        assert!(q.pop_or_arm(&mem, &mut chain).unwrap());
        assert!(!q.pop_or_arm(&mem, &mut chain).unwrap());
        assert_eq!(mem.read_obj::<u16>(avail_event).unwrap(), 3);
    }
}
