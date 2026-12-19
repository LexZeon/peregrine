//! virtio-balloon，只用「空闲页上报」（free page reporting）：把安卓用不着的内存还给主机。
//!
//! 客户机的内存是一整块匿名映射，安卓碰过的页就一直占着主机的物理内存，哪怕安卓后来不用了
//! （玩完一局大型游戏，安卓里空出几个 GB，主机上一点不少）。打开这个特性后，安卓内核把攒够的空闲大块
//! （4 MiB 一块，每次最多 32 块）放进上报队列，这里把它们换成全新的空白页，原来的页当场还给系统。
//! 安卓之后再用到这些页时内容是什么都行（空闲页本来就没有内容可言），拿到的是 0，按需重新分配、照常记账。
//!
//! 换页要先从虚拟机里拿掉这段映射、换完再映射回去：macOS 上 `madvise` 对已经被客户机碰过的、映射给
//! Hypervisor.framework 的页不起作用（实测 `MADV_FREE_REUSABLE` 和 `MADV_FREE` 前后占用一点不变）。
//! 拿掉的这一会儿客户机不会碰它们：在上报完成之前，内核把这些页隔离在空闲链表之外。换一块 4 MiB 约 24 微秒。
//!
//! 不做传统的「充气 / 放气」：那要主机决定给安卓多少内存，空闲页上报已经按安卓的实际用量自动还了。
//! 充气、放气两个队列照规范留着，驱动不会往里放东西（`num_pages` 一直是 0）。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use super::queue::{Chain, Queue};
use super::worker::Worker;
use super::{device_type, read_config_bytes, Activation, GuestMapper, VirtioDevice, VirtioIrq};
use crate::mem::GuestMemory;
use crate::wake::Wake;

/// 规范 5.5.3：驱动把空闲页报给设备。
const F_REPORTING: u64 = 1 << 5;
const INFLATE_QUEUE: u16 = 0;
const DEFLATE_QUEUE: u16 = 1;
/// 没有协商统计队列和空闲页提示队列时，上报队列紧跟在放气队列后面（驱动按出现的队列依次编号）。
const REPORTING_QUEUE: u16 = 2;

/// 还给主机的量（给 `info` 看）。同一块用完又空出来会再报、再还，所以是累计值。
#[derive(Default)]
pub struct BalloonStats {
    /// 一共还了多少字节。
    pub returned: AtomicU64,
    /// 报了多少次（每次最多 32 块）。
    pub reports: AtomicU64,
    /// 没能还掉的字节数（地址不对、换页失败）：应该一直是 0。
    pub failed: AtomicU64,
}

pub struct Balloon {
    stats: Arc<BalloonStats>,
    worker: Option<Worker>,
    /// 充气、放气队列：驱动不会用，万一放了东西就原样还回去。
    idle: Option<(GuestMemory, Vec<Queue>, VirtioIrq)>,
    chain: Chain,
}

impl Balloon {
    pub fn new() -> (Balloon, Arc<BalloonStats>) {
        let stats = Arc::new(BalloonStats::default());
        (Balloon { stats: stats.clone(), worker: None, idle: None, chain: Chain::default() }, stats)
    }
}

impl VirtioDevice for Balloon {
    fn device_type(&self) -> u32 {
        device_type::BALLOON
    }

    fn features(&self) -> u64 {
        F_REPORTING
    }

    fn queue_sizes(&self) -> &[u16] {
        // 一次上报最多 32 段；给足描述符，没有间接描述符时也放得下。
        &[16, 16, 64]
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // num_pages（主机要安卓交出多少页）和 actual 都是 0，后面两个字段只在没协商的特性里用。
        read_config_bytes(&[0u8; 16], offset, data);
    }

    fn activate(&mut self, mut a: Activation) {
        self.reset();
        if a.features & F_REPORTING != 0 && a.queues.len() > REPORTING_QUEUE as usize {
            let reporting = a.queues.remove(REPORTING_QUEUE as usize);
            let (mem, irq, stats, mapper) = (a.mem.clone(), a.irq.clone(), self.stats.clone(), a.mapper.clone());
            if mapper.is_none() {
                log::warn!("内存气球：传输层不给改内存映射，安卓报上来的空闲内存还不回去");
            }
            self.worker = Worker::spawn("virtio-balloon", move |stop, wake| {
                report_loop(mem, mapper, reporting, irq, stats, stop, wake);
            });
        }
        self.idle = Some((a.mem, a.queues, a.irq));
    }

    fn notify(&mut self, queue: u16) {
        if queue == REPORTING_QUEUE {
            if let Some(w) = &self.worker {
                w.wake();
            }
            return;
        }
        let Some((mem, queues, irq)) = &mut self.idle else { return };
        let Some(q) = queues.get_mut(queue as usize).filter(|_| queue == INFLATE_QUEUE || queue == DEFLATE_QUEUE)
        else {
            return;
        };
        while let Ok(true) = q.pop(mem, &mut self.chain) {
            let _ = q.push_used(mem, self.chain.head, 0);
        }
        if q.needs_interrupt(mem).unwrap_or(true) {
            irq.signal_used(queue);
        }
    }

    fn queue_wake(&self, queue: u16) -> Option<Arc<Wake>> {
        if queue == REPORTING_QUEUE {
            self.worker.as_ref().map(|w| w.signal().clone())
        } else {
            None
        }
    }

    fn reset(&mut self) {
        if let Some(w) = self.worker.take() {
            w.stop();
        }
        self.idle = None;
    }
}

/// 上报队列的工作线程：把每段空闲内存换成空白页，再把请求还给驱动。
fn report_loop(
    mem: GuestMemory,
    mapper: Option<Arc<dyn GuestMapper>>,
    mut queue: Queue,
    irq: VirtioIrq,
    stats: Arc<BalloonStats>,
    stop: &AtomicBool,
    wake: &Arc<Wake>,
) {
    let mut chain = Chain::default();
    while !stop.load(Ordering::SeqCst) {
        let mut done = false;
        while let Ok(true) = queue.pop(&mem, &mut chain) {
            for buf in chain.readable().chain(chain.writable()) {
                let returned = match &mapper {
                    Some(mapper) => give_back(&mem, mapper.as_ref(), buf.addr, buf.len as u64),
                    None => 0,
                };
                stats.returned.fetch_add(returned, Ordering::Relaxed);
                stats.failed.fetch_add(buf.len as u64 - returned, Ordering::Relaxed);
            }
            stats.reports.fetch_add(1, Ordering::Relaxed);
            let _ = queue.push_used(&mem, chain.head, 0);
            done = true;
        }
        if done && queue.needs_interrupt(&mem).unwrap_or(true) {
            irq.signal_used(REPORTING_QUEUE);
        }
        if !queue.enable_notify(&mem).unwrap_or(false) {
            wake.wait();
        }
    }
}

/// 把 `[addr, addr+len)` 里整页的部分换成空白页，返回换掉了多少字节。
fn give_back(mem: &GuestMemory, mapper: &dyn GuestMapper, addr: u64, len: u64) -> u64 {
    let granule = mapper.granule();
    let (start, end) = (addr.next_multiple_of(granule), (addr.saturating_add(len)) / granule * granule);
    if start >= end {
        return 0;
    }
    let len = (end - start) as usize;
    let Ok(host) = mem.ptr(start, len) else {
        log::warn!("内存气球：安卓报了不在内存里的地址 {start:#x}+{len:#x}");
        return 0;
    };
    if let Err(e) = mapper.unmap(start, len) {
        log::warn!("内存气球：拿掉 {start:#x}+{len:#x} 的映射失败：{e}");
        return 0;
    }
    // SAFETY：刚从虚拟机里拿掉；在这次上报完成之前客户机和设备都不会碰这些页。
    let replaced = unsafe { mem.replace_pages(start, len) };
    // 不管换没换成都要映射回去，不然客户机之后一碰就出错。
    // SAFETY：`host` 是客户机内存里的一段，和虚拟机活得一样久。
    if let Err(e) = unsafe { mapper.map_ram(start, host, len) } {
        log::error!("内存气球：把 {start:#x}+{len:#x} 映射回虚拟机失败：{e}");
        return 0;
    }
    match replaced {
        Ok(()) => len as u64,
        Err(e) => {
            log::warn!("内存气球：换页失败：{e}");
            0
        }
    }
}

// 换空白页（mem.rs 的 replace）只在 unix 上实现：Windows 上不加内存气球。
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::irq::testing::RecordingSink;
    use crate::virtio::mmio::{testing as t, VirtioMmio};
    use crate::virtio::queue::testing::Driver;
    use crate::virtio::queue::Buf;
    use std::sync::Mutex;

    const BASE: u64 = 0x4000_0000;

    /// 记下设备怎么改的映射。
    #[derive(Default)]
    struct Recorder(Mutex<Vec<String>>);

    impl GuestMapper for Recorder {
        unsafe fn map(&self, _gpa: u64, _host: *mut u8, _len: usize) -> Result<(), String> {
            unreachable!("内存气球只映射回内存")
        }
        fn unmap(&self, gpa: u64, len: usize) -> Result<(), String> {
            self.0.lock().unwrap().push(format!("unmap {gpa:#x}+{len:#x}"));
            Ok(())
        }
        unsafe fn map_ram(&self, gpa: u64, _host: *mut u8, len: usize) -> Result<(), String> {
            self.0.lock().unwrap().push(format!("map {gpa:#x}+{len:#x}"));
            Ok(())
        }
        fn granule(&self) -> u64 {
            16384
        }
    }

    fn setup(size: usize) -> (GuestMemory, VirtioMmio, Driver, Arc<BalloonStats>, Arc<Recorder>) {
        let mem = GuestMemory::new(BASE, size).unwrap();
        let sink = Arc::new(RecordingSink::default());
        let (balloon, stats) = Balloon::new();
        let recorder = Arc::new(Recorder::default());
        let dev = VirtioMmio::new(Box::new(balloon), mem.clone(), sink.line(48))
            .with_mapper(Some(recorder.clone() as Arc<dyn GuestMapper>));
        let inflate = Driver::new(&mem, BASE, 16);
        let deflate = Driver::new(&mem, BASE + 0x2000, 16);
        let reporting = Driver::new(&mem, BASE + 0x4000, 64);
        t::init(&dev, &[&inflate, &deflate, &reporting], F_REPORTING);
        (mem, dev, reporting, stats, recorder)
    }

    fn wait_used(reporting: &mut Driver) -> (u16, u32) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Some(used) = reporting.take_used() {
                return used;
            }
            assert!(std::time::Instant::now() < deadline, "上报一直没完成");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn reported_blocks_are_swapped_for_blank_pages_and_mapped_back() {
        let (mem, dev, mut reporting, stats, recorder) = setup(16 << 20);
        let (a, b) = (BASE + (4 << 20), BASE + (8 << 20));
        mem.fill(BASE + (2 << 20), 12 << 20, 0x5a).unwrap();
        let head = reporting.submit(&[
            Buf { addr: a, len: 2 << 20, writable: true },
            Buf { addr: b, len: 2 << 20, writable: true },
        ]);
        t::notify(&dev, REPORTING_QUEUE as u32);
        assert_eq!(wait_used(&mut reporting), (head, 0));
        assert_eq!(stats.returned.load(Ordering::Relaxed), 4 << 20);
        assert_eq!(stats.failed.load(Ordering::Relaxed), 0);
        assert_eq!(
            *recorder.0.lock().unwrap(),
            ["unmap 0x40400000+0x200000", "map 0x40400000+0x200000", "unmap 0x40800000+0x200000", "map 0x40800000+0x200000"]
        );
        let mut byte = [0u8; 1];
        mem.read(a + 12345, &mut byte).unwrap();
        assert_eq!(byte[0], 0, "还掉的块换成了空白页");
        mem.read(a - 1, &mut byte).unwrap();
        assert_eq!(byte[0], 0x5a, "旁边没报的原样");
        mem.read(b + (2 << 20), &mut byte).unwrap();
        assert_eq!(byte[0], 0x5a);
        // 安卓再用这块内存：照常读写。
        mem.fill(a, 2 << 20, 0x11).unwrap();
        mem.read(a + 12345, &mut byte).unwrap();
        assert_eq!(byte[0], 0x11);
    }

    #[test]
    fn bad_reports_are_counted_and_unaligned_edges_kept() {
        let (mem, dev, mut reporting, stats, recorder) = setup(4 << 20);
        mem.fill(BASE + (1 << 20), 3 << 20, 0x5a).unwrap();
        // 超出内存的一段，和一段头尾没按 16 KiB 对齐的。
        reporting.submit(&[
            Buf { addr: BASE + (3 << 20), len: 2 << 20, writable: true },
            Buf { addr: BASE + (1 << 20) + 100, len: 65536, writable: true },
        ]);
        t::notify(&dev, REPORTING_QUEUE as u32);
        wait_used(&mut reporting);
        assert_eq!(stats.returned.load(Ordering::Relaxed), 49152, "中间三个整页换掉");
        assert_eq!(stats.failed.load(Ordering::Relaxed), (2 << 20) + 65536 - 49152);
        assert_eq!(*recorder.0.lock().unwrap(), ["unmap 0x40104000+0xc000", "map 0x40104000+0xc000"]);
        let mut byte = [0u8; 1];
        mem.read(BASE + (1 << 20) + 16383, &mut byte).unwrap();
        assert_eq!(byte[0], 0x5a, "不足一页的头留着");
    }
}
