//! 把后端、内存、设备和 vCPU 线程组装成一台能跑的虚拟机（arm64 客户机）。

use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use peregrine_hv::{MemPerm, Reg, VcpuExit, Vm, VmConfig};

use crate::arch::aarch64::fdt::{self, FdtConfig, MsiFrame, VirtioSlot};
use crate::arch::aarch64::layout::{self, mpidr, spi_intid};
use crate::arch::aarch64::{loader, psci};
use crate::bus::Bus;
use crate::devices::pl011::Pl011;
use crate::devices::pl031::Pl031;
use crate::devices::gicv2m::GicV2m;
use crate::irq::{IrqLine, IrqSink};
use crate::pci::msix::MsiSink;
use crate::mem::GuestMemory;
use crate::pci::{self, PciHost};
use crate::sampler::{PcSampleConfig, PcSampler};
use crate::virtio::mmio::VirtioMmio;
use crate::virtio::pci::VirtioPci;
use crate::virtio::{GuestMapper, VirtioDevice};
#[cfg(windows)]
use crate::wake::Wake;
use crate::wake::Doorbells;

#[derive(Debug, thiserror::Error)]
pub enum MachineError {
    #[error("虚拟化后端: {0}")]
    Hv(#[from] peregrine_hv::Error),
    #[error("客户机内存: {0}")]
    Mem(#[from] crate::mem::MemError),
    #[error("加载内核: {0}")]
    Load(#[from] loader::LoadError),
    #[error("生成设备树: {0}")]
    Fdt(#[from] vm_fdt::Error),
    #[error("设备地址冲突: {0}")]
    Bus(#[from] crate::bus::Overlap),
    #[error("PCI: {0}")]
    Pci(#[from] pci::PciError),
    #[error("配置无效: {0}")]
    Config(String),
    #[error("vCPU 线程启动失败: {0}")]
    Thread(String),
}

/// virtio 设备挂在哪种传输层上。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VirtioTransport {
    /// virtio-mmio。
    Mmio,
    /// virtio-pci，占 bus 0 上的一个槽位（1..=31，0 号是主桥）。
    /// `slot` 为 `None` 时自动取最小的空槽位。
    Pci { slot: Option<u8> },
}

/// 一个 virtio 设备和它用的传输层。
pub struct VirtioConfig {
    pub device: Box<dyn VirtioDevice>,
    pub transport: VirtioTransport,
}

impl VirtioConfig {
    pub fn mmio(device: Box<dyn VirtioDevice>) -> VirtioConfig {
        VirtioConfig { device, transport: VirtioTransport::Mmio }
    }

    /// virtio-pci，槽位自动分配。
    pub fn pci(device: Box<dyn VirtioDevice>) -> VirtioConfig {
        VirtioConfig { device, transport: VirtioTransport::Pci { slot: None } }
    }

    /// virtio-pci，固定在 `00:<slot>.0`（安卓 Cuttlefish 要求 GPU 在 2 号槽）。
    pub fn pci_at(device: Box<dyn VirtioDevice>, slot: u8) -> VirtioConfig {
        VirtioConfig { device, transport: VirtioTransport::Pci { slot: Some(slot) } }
    }
}


/// 在后台让 hypervisor 把客户机内存提前备好，和开机同时进行。
///
/// Windows 上客户机第一次碰到每一页内存要多花几微秒（实测首次写入只有再次写入的四分之一速度），
/// 开机要碰几十万页，这是开机比 Mac 慢的主要原因之一（真机上做了以后桌面从 16.5 秒提前到 10.9 秒）。
///
/// 先备最低端的 `hot_len` 字节：内核、initrd、设备树都在那里，内核一上来就要读写它们（解压 initrd、
/// 建页表、给自己的代码打补丁）。之前从高地址往低备，内核那几十 MB 最后才轮到，采样看到 Windows 上
/// 内核给自己打补丁一项就慢了 60 毫秒。其余的从高地址往低地址备：Linux 的页分配器先发高地址的页。
/// 几个线程一起备；客户机已经碰过的页再备一次没有代价。后端不需要或做不到时第一块就会停下。
fn prefault_in_background(vm: std::sync::Weak<Vm>, mem: GuestMemory, hot_len: usize) {
    const CHUNK: usize = 32 << 20;
    const THREADS: usize = 4;
    let order = Arc::new(prefault_order(mem.len(), CHUNK, hot_len));
    let chunks = order.len();
    let next = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicU64::new(0));
    // 还在干活的线程数；最后一个收尾的报告结果。
    let running = Arc::new(AtomicU64::new(THREADS as u64));
    let started = Instant::now();
    for index in 0..THREADS {
        let (vm, mem, next, stop, done) = (vm.clone(), mem.clone(), next.clone(), stop.clone(), done.clone());
        let order = order.clone();
        let running_here = running.clone();
        let spawned = std::thread::Builder::new().name(format!("prefault-{index}")).spawn(move || {
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed) as usize;
                if i >= chunks || stop.load(Ordering::Relaxed) {
                    break;
                }
                let (start, end) = order[i];
                // 虚拟机没了就停；`mem` 由本线程持有，备的过程中内存不会被释放。
                let Some(vm) = vm.upgrade() else { break };
                match vm.prefault_memory(mem.base() + start as u64, end - start) {
                    Ok(true) => {
                        done.fetch_add((end - start) as u64, Ordering::Relaxed);
                    }
                    Ok(false) => {
                        stop.store(true, Ordering::Relaxed);
                        break;
                    }
                    Err(e) => {
                        if !stop.swap(true, Ordering::Relaxed) {
                            log::warn!("提前备好客户机内存失败：{e}");
                        }
                        break;
                    }
                }
            }
            if running_here.fetch_sub(1, Ordering::AcqRel) == 1 {
                let bytes = done.load(Ordering::Relaxed);
                if bytes > 0 {
                    log::info!(
                        "提前备好客户机内存 {} MiB，用了 {:.2} 秒",
                        bytes >> 20,
                        started.elapsed().as_secs_f64()
                    );
                }
            }
        });
        if let Err(e) = spawned {
            log::debug!("没能启动备内存的线程：{e}");
            // 没起来的线程不会来减计数，替它们减掉。已经起来的线程会把剩下的块做完。
            running.fetch_sub((THREADS - index) as u64, Ordering::AcqRel);
            break;
        }
    }
}

/// 预备内存的顺序：`(起点, 终点)` 偏移，按块切。先是盖住 `[0, hot_len)` 的那几块（从低到高），
/// 然后其余的从高到低。
fn prefault_order(len: usize, chunk: usize, hot_len: usize) -> Vec<(usize, usize)> {
    let blocks = len.div_ceil(chunk);
    let hot = hot_len.min(len).div_ceil(chunk);
    let block = |i: usize| (i * chunk, ((i + 1) * chunk).min(len));
    (0..hot).chain((hot..blocks).rev()).map(block).collect()
}

pub struct MachineConfig {
    pub cpus: u32,
    pub mem_size: u64,
    /// 内核镜像文件内容（Image / Image.gz / EFI zboot 均可）。
    pub kernel: Vec<u8>,
    pub initrd: Option<Vec<u8>>,
    pub cmdline: String,
    /// 串口输出去向。
    pub serial_out: Box<dyn Write + Send>,
    /// virtio 设备。走 mmio 的按顺序占用 virtio-mmio 插槽；走 pci 的先满足指定了槽位的，
    /// 其余按顺序填进最小的空槽位。只要有一个设备走 pci，机器里就会有 PCI 主桥。
    pub virtio: Vec<VirtioConfig>,
}

/// 给走 pci 的设备定槽位。返回值与 `transports` 一一对应，走 mmio 的是 `None`。
fn assign_pci_slots(transports: &[VirtioTransport]) -> Result<Vec<Option<u8>>, MachineError> {
    let mut taken = [false; pci::SLOTS as usize];
    taken[0] = true; // 主桥自己
    for transport in transports {
        if let VirtioTransport::Pci { slot: Some(slot) } = *transport {
            if slot == 0 || slot >= pci::SLOTS {
                return Err(MachineError::Config(format!("PCI 槽位 {slot} 不可用，只能是 1..={}", pci::SLOTS - 1)));
            }
            if std::mem::replace(&mut taken[slot as usize], true) {
                return Err(MachineError::Config(format!("PCI 槽位 {slot} 被指定了两次")));
            }
        }
    }
    transports
        .iter()
        .map(|transport| match *transport {
            VirtioTransport::Mmio => Ok(None),
            VirtioTransport::Pci { slot: Some(slot) } => Ok(Some(slot)),
            VirtioTransport::Pci { slot: None } => {
                let free = taken.iter().position(|taken| !taken).ok_or_else(|| {
                    MachineError::Config(format!("virtio-pci 设备太多，bus 0 上只有 {} 个槽位", pci::SLOTS - 1))
                })?;
                taken[free] = true;
                Ok(Some(free as u8))
            }
        })
        .collect()
}

/// 虚拟机停下来的原因。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExitReason {
    /// 客户机自己关机。
    Shutdown,
    /// 客户机请求重启。
    Reset,
    /// 被 [`Machine::stop`] 停掉。
    Stopped,
    /// 出错停机。
    Error(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Power {
    Off,
    /// 已收到 CPU_ON，等对应线程取走入口参数。
    Starting { entry: u64, context: u64 },
    On,
}

struct CpuSlot {
    power: Mutex<Power>,
    cv: Condvar,
}

/// 运行统计，用来衡量「陷出」开销——性能优化的主要靶子。
#[derive(Default)]
pub struct Stats {
    pub mmio_reads: AtomicU64,
    pub mmio_writes: AtomicU64,
    pub hypercalls: AtomicU64,
    pub wfi: AtomicU64,
    pub other: AtomicU64,
    /// VMM 处理陷出一共花了多少纳秒（从 hypervisor 把控制权交回来，到再次进入客户机）。
    /// 除以陷出次数就是我们这一侧每次陷出的开销；客户机看到的往返时间减去它，是 hypervisor 那一侧的。
    pub handler_nanos: AtomicU64,
    /// 按地址统计的 MMIO 访问次数：(地址, 是否写) → 次数。
    /// 只在环境变量 `PEREGRINE_MMIO_PROFILE` 非空时才记，用来找出陷出都花在哪个寄存器上。
    profile: Option<Mutex<HashMap<(u64, bool), u64>>>,
}

impl Stats {
    fn new() -> Stats {
        let profile = std::env::var_os("PEREGRINE_MMIO_PROFILE")
            .is_some_and(|v| !v.is_empty())
            .then(|| Mutex::new(HashMap::new()));
        Stats { profile, ..Stats::default() }
    }

    #[inline]
    fn record_mmio(&self, addr: u64, write: bool) {
        let counter = if write { &self.mmio_writes } else { &self.mmio_reads };
        counter.fetch_add(1, Ordering::Relaxed);
        if let Some(profile) = &self.profile {
            *profile.lock().unwrap().entry((addr, write)).or_default() += 1;
        }
    }

    /// 访问最多的那些 MMIO 地址，按次数从多到少；没开统计时是空的。
    pub fn mmio_profile(&self) -> Vec<(u64, bool, u64)> {
        let Some(profile) = &self.profile else { return Vec::new() };
        let mut rows: Vec<_> = profile.lock().unwrap().iter().map(|(&(addr, write), &n)| (addr, write, n)).collect();
        rows.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)));
        rows
    }

    pub fn total_exits(&self) -> u64 {
        self.mmio_reads.load(Ordering::Relaxed)
            + self.mmio_writes.load(Ordering::Relaxed)
            + self.hypercalls.load(Ordering::Relaxed)
            + self.wfi.load(Ordering::Relaxed)
            + self.other.load(Ordering::Relaxed)
    }
}

struct Shared {
    vm: Arc<Vm>,
    bus: Bus,
    cpus: Vec<CpuSlot>,
    stopping: AtomicBool,
    exit: Mutex<Option<ExitReason>>,
    exit_cv: Condvar,
    stats: Stats,
    entry: u64,
    fdt_addr: u64,
    /// 开了 PC 采样时才有（[`Machine::sample_pcs`]）。
    sampler: OnceLock<PcSampler>,
}

impl Shared {
    fn request_exit(&self, reason: ExitReason) {
        {
            let mut exit = self.exit.lock().unwrap();
            if exit.is_none() {
                *exit = Some(reason);
            }
        }
        self.stopping.store(true, Ordering::SeqCst);
        self.exit_cv.notify_all();
        for cpu in &self.cpus {
            // 拿一下锁再通知，避免线程刚检查完 stopping 还没睡下时错过唤醒。
            drop(cpu.power.lock().unwrap());
            cpu.cv.notify_all();
        }
        self.vm.kick_all();
    }
}

pub struct Machine {
    shared: Arc<Shared>,
    mem: GuestMemory,
    uart: Arc<Pl011>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl Machine {
    pub fn new(cfg: MachineConfig) -> Result<Machine, MachineError> {
        if cfg.cpus == 0 {
            return Err(MachineError::Config("至少需要 1 个 vCPU".into()));
        }
        let transports: Vec<VirtioTransport> = cfg.virtio.iter().map(|v| v.transport).collect();
        let mmio_count = transports.iter().filter(|t| **t == VirtioTransport::Mmio).count();
        if mmio_count > layout::VIRTIO_SLOTS as usize {
            return Err(MachineError::Config(format!(
                "virtio-mmio 设备数 {mmio_count} 超过插槽数 {}",
                layout::VIRTIO_SLOTS
            )));
        }
        let pci_slots = assign_pci_slots(&transports)?;
        let has_pci = pci_slots.iter().any(Option::is_some);
        // 有 PCI 设备要共享内存区时才开 64 位窗口：客户机物理地址空间因此变大，
        // 虚拟化层可能要用更宽的 IPA。
        let has_mmio64 =
            cfg.virtio.iter().zip(&pci_slots).any(|(v, slot)| slot.is_some() && v.device.shared_memory().is_some());

        let mem = GuestMemory::new(layout::RAM_BASE, cfg.mem_size as usize)?;
        if has_mmio64 && mem.end() > layout::PCI_MMIO64_BASE {
            return Err(MachineError::Config(format!(
                "内存太大：有 GPU 共享内存区时客户机内存最多 {} MiB",
                (layout::PCI_MMIO64_BASE - layout::RAM_BASE) >> 20
            )));
        }
        let max_guest_addr = if has_mmio64 { layout::PCI_MMIO64_BASE + layout::PCI_MMIO64_SIZE } else { mem.end() };
        let vm = Vm::new(&VmConfig {
            vcpu_count: cfg.cpus,
            max_guest_addr,
            gic_dist_base: layout::GIC_DIST_BASE,
            gic_redist_base: layout::GIC_REDIST_BASE,
        })?;
        let gic = vm.gic_info();
        // redistributor 区域往上最先碰到的东西：有 PCI 时是它的内存窗口，否则是内存。
        let (ceiling, what) = if has_pci { (layout::PCI_MMIO_BASE, "PCI 内存窗口") } else { (layout::RAM_BASE, "内存") };
        if gic.redist_base + gic.redist_region_size > ceiling {
            return Err(MachineError::Config(format!("GIC redistributor 区域与{what}重叠")));
        }
        // 用到的最高一条中断线必须在后端的中断控制器支持的范围内。
        let spi_needed = if has_pci {
            layout::PCI_FIRST_SPI + pci::INTX_LINES as u32
        } else {
            layout::VIRTIO_FIRST_SPI + layout::VIRTIO_SLOTS
        };
        if spi_needed > gic.spi_count {
            return Err(MachineError::Config(format!(
                "中断控制器只有 {} 条 SPI，机器布局需要 {spi_needed} 条",
                gic.spi_count
            )));
        }
        // 内存整块映射进客户机。内存句柄会被 Machine 和各设备持有，活得比虚拟机久。
        unsafe { vm.map_memory(mem.base(), mem.host_ptr(), mem.len(), MemPerm::RWX)? };

        let sink: Arc<dyn IrqSink> = vm.clone();
        let mut bus = Bus::new();
        // PCI 设备的 MSI-X 经 GICv2m 帧落到一段 SPI 上。中断控制器的 SPI 不够、帧的位置和 distributor
        // 冲突，或者 PEREGRINE_MSIX=0（对照用）时不提供，设备只用 INTx。
        let msi_spis = gic.spi_count.saturating_sub(layout::PCI_MSI_FIRST_SPI).min(layout::PCI_MSI_SPIS);
        let msix_wanted = std::env::var("PEREGRINE_MSIX").map_or(true, |v| v != "0");
        let frame_fits = gic.dist_base + gic.dist_size <= layout::GIC_V2M_BASE;
        let msi_frame = (has_pci && msix_wanted && frame_fits && msi_spis >= 16).then_some(MsiFrame {
            base: layout::GIC_V2M_BASE,
            size: layout::GIC_V2M_SIZE,
            first_intid: spi_intid(layout::PCI_MSI_FIRST_SPI),
            count: msi_spis,
        });
        let msi: Option<Arc<dyn MsiSink>> = match msi_frame {
            Some(f) => {
                let v2m = Arc::new(GicV2m::new(f.base, f.first_intid..f.first_intid + f.count, sink.clone()));
                bus.insert(f.base, f.size, v2m.clone())?;
                Some(v2m)
            }
            None => None,
        };

        let uart = Arc::new(Pl011::new(
            IrqLine::new(sink.clone(), spi_intid(layout::UART_SPI)),
            cfg.serial_out,
        ));
        bus.insert(layout::UART_BASE, layout::UART_SIZE, uart.clone())?;
        bus.insert(layout::RTC_BASE, layout::RTC_SIZE, Arc::new(Pl031::new()))?;

        let doorbells = doorbells_for(&vm);
        // 共享内存区要 64 位窗口才有地方放；内存气球换页不需要，总是给。
        let mapper: Option<Arc<dyn GuestMapper>> = Some(Arc::new(VmMapper(Arc::downgrade(&vm))));
        let mut slots = Vec::new();
        let mut pci_host = None;
        for (VirtioConfig { device, .. }, pci_slot) in cfg.virtio.into_iter().zip(pci_slots) {
            match pci_slot {
                None => {
                    let i = slots.len();
                    let base = layout::VIRTIO_BASE + i as u64 * layout::VIRTIO_SLOT_SIZE;
                    let spi = layout::VIRTIO_FIRST_SPI + i as u32;
                    let transport = VirtioMmio::new(device, mem.clone(), IrqLine::new(sink.clone(), spi_intid(spi)));
                    bus.insert(base, layout::VIRTIO_SLOT_SIZE, Arc::new(transport))?;
                    slots.push(VirtioSlot { base, spi });
                }
                Some(slot) => {
                    let host = pci_host.get_or_insert_with(|| {
                        let lines = std::array::from_fn(|i| {
                            IrqLine::new(sink.clone(), spi_intid(layout::PCI_FIRST_SPI + i as u32))
                        });
                        let host = PciHost::new(layout::PCI_MMIO_BASE, layout::PCI_MMIO_SIZE, lines);
                        if has_mmio64 {
                            host.with_window64(layout::PCI_MMIO64_BASE, layout::PCI_MMIO64_SIZE)
                        } else {
                            host
                        }
                    });
                    log::debug!("virtio 设备（类型 {}）挂在 PCI 00:{slot:02x}.0", device.device_type());
                    let transport = Arc::new(
                        VirtioPci::new(device, mem.clone(), host.intx(slot)?, msi.clone())
                            .with_doorbells(doorbells.clone())
                            .with_mapper(mapper.clone()),
                    );
                    host.add_device(slot, transport.config_space(), transport)?;
                }
            }
        }
        if let Some(host) = pci_host {
            let regions = host.into_regions();
            bus.insert(layout::PCI_ECAM_BASE, layout::PCI_ECAM_SIZE, regions.ecam)?;
            bus.insert(layout::PCI_MMIO_BASE, layout::PCI_MMIO_SIZE, regions.window)?;
            if let Some(window64) = regions.window64 {
                bus.insert(layout::PCI_MMIO64_BASE, layout::PCI_MMIO64_SIZE, window64)?;
            }
        }

        // 内核、initrd、设备树。
        let image = loader::unpack_kernel(&cfg.kernel)?;
        let loaded = loader::load_kernel(&mem, &image)?;
        drop(image);
        let initrd_len = cfg.initrd.as_ref().map_or(0, |d| d.len() as u64);
        let place = loader::place_after_kernel(&mem, loaded.kernel_end, initrd_len)?;
        if let (Some((start, _)), Some(data)) = (place.initrd, &cfg.initrd) {
            mem.write(start, data)?;
        }

        let mut rng_seed = [0u8; 32];
        let mut kaslr = [0u8; 8];
        let _ = getrandom::fill(&mut rng_seed);
        let _ = getrandom::fill(&mut kaslr);
        let blob = fdt::build(&FdtConfig {
            cpus: cfg.cpus,
            ram_base: mem.base(),
            ram_size: mem.len() as u64,
            cmdline: &cfg.cmdline,
            initrd: place.initrd,
            gic,
            virtio: &slots,
            pci: has_pci,
            pci_mmio64: has_mmio64,
            msi: msi_frame,
            rng_seed,
            kaslr_seed: u64::from_le_bytes(kaslr),
        })?;
        loader::write_fdt(&mem, place.fdt_addr, &blob)?;
        // 内核、initrd、设备树（预留 2 MiB）以下的部分先备。
        let hot_len = (place.fdt_addr + (2 << 20) - mem.base()) as usize;
        prefault_in_background(Arc::downgrade(&vm), mem.clone(), hot_len);

        let cpus = (0..cfg.cpus)
            .map(|_| CpuSlot { power: Mutex::new(Power::Off), cv: Condvar::new() })
            .collect();
        Ok(Machine {
            shared: Arc::new(Shared {
                vm,
                bus,
                cpus,
                stopping: AtomicBool::new(false),
                exit: Mutex::new(None),
                exit_cv: Condvar::new(),
                stats: Stats::new(),
                entry: loaded.entry,
                fdt_addr: place.fdt_addr,
                sampler: OnceLock::new(),
            }),
            mem,
            uart,
            threads: Mutex::new(Vec::new()),
        })
    }

    pub fn memory(&self) -> &GuestMemory {
        &self.mem
    }

    pub fn stats(&self) -> &Stats {
        &self.shared.stats
    }

    /// 所有 vCPU 一共在物理核上跑了多久（hypervisor 记的）；后端读不到时返回 `None`。
    pub fn vcpu_runtime(&self) -> Option<std::time::Duration> {
        self.shared.vm.vcpu_runtime()
    }

    /// 向客户机串口送输入。
    pub fn serial_input(&self, bytes: &[u8]) {
        self.uart.push_input(bytes);
    }

    /// 开机后定时采样各个 vCPU 正在执行的地址，看客户机的时间花在哪（见 [`crate::sampler`]）。
    /// 要在 [`Machine::start`] 之前调用。
    pub fn sample_pcs(&self, config: PcSampleConfig) -> Result<(), MachineError> {
        if !self.threads.lock().unwrap().is_empty() {
            return Err(MachineError::Config("虚拟机已经启动，不能再开 PC 采样".into()));
        }
        let sampler = PcSampler::new(config, self.shared.cpus.len());
        self.shared.sampler.set(sampler).map_err(|_| MachineError::Config("PC 采样已经设置过了".into()))
    }

    /// 启动所有 vCPU 线程。第 0 个立刻从内核入口开始跑，其余等待 PSCI CPU_ON。
    pub fn start(&self) -> Result<(), MachineError> {
        let mut threads = self.threads.lock().unwrap();
        if !threads.is_empty() {
            return Err(MachineError::Config("虚拟机已经启动".into()));
        }
        *self.shared.cpus[0].power.lock().unwrap() =
            Power::Starting { entry: self.shared.entry, context: self.shared.fdt_addr };

        let (tx, rx) = mpsc::channel::<Result<(), peregrine_hv::Error>>();
        for index in 0..self.shared.cpus.len() as u32 {
            let shared = self.shared.clone();
            let tx = tx.clone();
            let handle = std::thread::Builder::new()
                .name(format!("vcpu{index}"))
                .spawn(move || vcpu_thread(shared, index, tx))
                .map_err(|e| MachineError::Thread(e.to_string()))?;
            threads.push(handle);
        }
        drop(tx);
        // 等每个线程报告 vCPU 创建结果，创建失败要在这里暴露出来。
        for _ in 0..threads.len() {
            match rx.recv() {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    self.shared.request_exit(ExitReason::Error(e.to_string()));
                    return Err(e.into());
                }
                Err(_) => return Err(MachineError::Thread("vCPU 线程异常退出".into())),
            }
        }
        // 所有 vCPU 都报到之后再起采样线程（上面按线程数等报到）。
        if self.shared.sampler.get().is_some() {
            let shared = self.shared.clone();
            let handle = std::thread::Builder::new()
                .name("pc-sampler".into())
                .spawn(move || sampler_thread(&shared))
                .map_err(|e| MachineError::Thread(e.to_string()))?;
            threads.push(handle);
        }
        Ok(())
    }

    /// 阻塞到虚拟机停下。
    pub fn wait(&self) -> ExitReason {
        let reason = {
            let mut exit = self.shared.exit.lock().unwrap();
            loop {
                if let Some(r) = exit.clone() {
                    break r;
                }
                exit = self.shared.exit_cv.wait(exit).unwrap();
            }
        };
        self.join();
        reason
    }

    /// 最多等 `timeout`，期间虚拟机没停则返回 `None`。
    pub fn wait_timeout(&self, timeout: Duration) -> Option<ExitReason> {
        let exit = self.shared.exit.lock().unwrap();
        let (exit, _) = self.shared.exit_cv.wait_timeout_while(exit, timeout, |e| e.is_none()).unwrap();
        exit.clone()
    }

    /// 强制停机。
    pub fn stop(&self) {
        self.shared.request_exit(ExitReason::Stopped);
        self.join();
    }

    /// 等所有 vCPU 线程退出。只在已经请求停机之后调用。
    fn join(&self) {
        let handles: Vec<_> = self.threads.lock().unwrap().drain(..).collect();
        // 「踢出客户机」的请求如果恰好落在 vCPU 线程检查完停机标志、还没进客户机的空档里，
        // 有的后端会把它丢掉。所以在线程全部退出之前反复踢，而不是踢一次就死等。
        let mut pause = Duration::from_micros(200);
        while handles.iter().any(|h| !h.is_finished()) {
            self.shared.vm.kick_all();
            std::thread::sleep(pause);
            pause = (pause * 2).min(Duration::from_millis(20));
        }
        for h in handles {
            let _ = h.join();
        }
    }
}

/// 用虚拟化层的内存映射实现 [`GuestMapper`]。拿弱引用：设备活得可能比虚拟机久（关机时）。
struct VmMapper(std::sync::Weak<Vm>);

impl GuestMapper for VmMapper {
    unsafe fn map(&self, gpa: u64, host: *mut u8, len: usize) -> Result<(), String> {
        let vm = self.0.upgrade().ok_or("虚拟机已经关了")?;
        vm.map_memory(gpa, host, len, MemPerm { read: true, write: true, exec: false }).map_err(|e| e.to_string())
    }

    fn unmap(&self, gpa: u64, len: usize) -> Result<(), String> {
        let vm = self.0.upgrade().ok_or("虚拟机已经关了")?;
        vm.unmap_memory(gpa, len).map_err(|e| e.to_string())
    }

    unsafe fn map_ram(&self, gpa: u64, host: *mut u8, len: usize) -> Result<(), String> {
        let vm = self.0.upgrade().ok_or("虚拟机已经关了")?;
        vm.map_memory(gpa, host, len, MemPerm::RWX).map_err(|e| e.to_string())
    }

    fn granule(&self) -> u64 {
        host_page_size()
    }
}

/// 主机的页大小：Apple Silicon 的 macOS 是 16 KiB，Windows 是 4 KiB。
fn host_page_size() -> u64 {
    #[cfg(unix)]
    {
        (unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).max(4096) as u64
    }
    #[cfg(not(unix))]
    {
        4096
    }
}

/// 门铃（客户机写 virtio 通知寄存器时由 hypervisor 直接叫醒设备的工作线程，不陷出）。只有 WHPX 有。
///
/// 默认不用，环境变量 `PEREGRINE_DOORBELL=1` 才用：在 Windows 11 ARM64（N1X）上实测，门铃确实省掉了
/// 陷出，但 hypervisor 把门铃送到主机要多花约 150 微秒——客户机随机读一次盘从 204 微秒变成 359 微秒，
/// 开机反而慢一点。陷出这条路是 vCPU 线程自己当场叫醒工作线程，快得多。
#[cfg(windows)]
fn doorbells_for(vm: &Arc<Vm>) -> Option<Arc<dyn Doorbells>> {
    if std::env::var("PEREGRINE_DOORBELL").map_or(true, |v| v != "1") {
        return None;
    }
    Some(Arc::new(WhpxDoorbells { vm: Arc::downgrade(vm), registered: AtomicU64::new(0), failed: AtomicBool::new(false) }))
}

#[cfg(not(windows))]
fn doorbells_for(_vm: &Arc<Vm>) -> Option<Arc<dyn Doorbells>> {
    None
}

#[cfg(windows)]
struct WhpxDoorbells {
    /// 不延长虚拟机的寿命（设备活得比 `Shared` 里的那份久）。
    vm: std::sync::Weak<Vm>,
    registered: AtomicU64,
    /// 失败只报一次，之后不再试（每个地址都会照旧陷出）。
    failed: AtomicBool,
}

#[cfg(windows)]
impl Doorbells for WhpxDoorbells {
    fn register(&self, gpa: u64, wake: &Arc<Wake>) -> Option<Box<dyn Send>> {
        if self.failed.load(Ordering::Relaxed) {
            return None;
        }
        let vm = self.vm.upgrade()?;
        match vm.doorbell(gpa, wake.raw_event()) {
            Ok(bell) => {
                if self.registered.fetch_add(1, Ordering::Relaxed) == 0 {
                    log::info!("virtio 通知改走门铃（第一个在 {gpa:#x}），不再陷出");
                }
                // 先撤销登记（元组按顺序丢），再放开事件。
                Some(Box::new((bell, wake.clone())))
            }
            Err(e) => {
                if !self.failed.swap(true, Ordering::Relaxed) {
                    log::info!("登记门铃失败（{e}），virtio 通知照旧陷出");
                }
                None
            }
        }
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        self.shared.request_exit(ExitReason::Stopped);
        self.join();
    }
}

fn vcpu_thread(shared: Arc<Shared>, index: u32, ready: mpsc::Sender<Result<(), peregrine_hv::Error>>) {
    peregrine_hv::prefer_performance_for_vcpu_thread(shared.cpus.len() as u32);
    let mut vcpu = match shared.vm.create_vcpu(index) {
        Ok(v) => {
            let _ = ready.send(Ok(()));
            v
        }
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    drop(ready);

    let slot = &shared.cpus[index as usize];
    // 有的后端（Windows 的 arm64）在 hypervisor 里处理 PSCI：从核一创建就停在「等待启动」，
    // 客户机调 CPU_ON 时由 hypervisor 设好入口放行。这时从核直接进 run() 去等，
    // 我们不能（也不需要）给它设寄存器，也收不到任何 PSCI 调用。
    let started_by_hypervisor = shared.vm.caps().psci && index != 0;
    'power: loop {
        if !started_by_hypervisor {
            // 等上电（启动核立刻就绪，其余核等 CPU_ON）。
            let (entry, context) = {
                let mut power = slot.power.lock().unwrap();
                loop {
                    if shared.stopping.load(Ordering::SeqCst) {
                        return;
                    }
                    if let Power::Starting { entry, context } = *power {
                        *power = Power::On;
                        break (entry, context);
                    }
                    power = slot.cv.wait(power).unwrap();
                }
            };
            let init = (|| {
                vcpu.set_reg(Reg::Pc, entry)?;
                vcpu.set_reg(Reg::X(0), context)?;
                for r in 1..=3 {
                    vcpu.set_reg(Reg::X(r), 0)?;
                }
                vcpu.set_reg(Reg::Pstate, layout::PSTATE_EL1H_MASKED)
            })();
            if let Err(e) = init {
                shared.request_exit(ExitReason::Error(format!("vcpu{index} 初始化寄存器失败: {e}")));
                return;
            }
        }

        loop {
            if shared.stopping.load(Ordering::Relaxed) {
                return;
            }
            let sampler = shared.sampler.get();
            if let Some(sampler) = sampler {
                sampler.entering_guest(index);
            }
            let exit = match vcpu.run() {
                Ok(exit) => exit,
                Err(e) => {
                    shared.request_exit(ExitReason::Error(format!("vcpu{index}: {e}")));
                    return;
                }
            };
            let returned = Instant::now();
            if let Some(sampler) = sampler {
                let mmio = match exit {
                    VcpuExit::MmioRead { addr, .. } | VcpuExit::MmioWrite { addr, .. } => addr,
                    _ => 0,
                };
                sampler.left_guest(index, mmio);
            }
            match exit {
                VcpuExit::MmioRead { addr, len } => {
                    shared.stats.record_mmio(addr, false);
                    let value = shared.bus.read(addr, len).unwrap_or_else(|| {
                        log::debug!("vcpu{index}: 读未映射的 MMIO {addr:#x}");
                        0
                    });
                    if let Err(e) = vcpu.complete_mmio_read(value) {
                        shared.request_exit(ExitReason::Error(format!("vcpu{index}: {e}")));
                        return;
                    }
                }
                VcpuExit::MmioWrite { addr, len, data } => {
                    shared.stats.record_mmio(addr, true);
                    let value = || data.map_or_else(|| vcpu.mmio_write_data(), Ok);
                    match shared.bus.write_with(addr, len, value) {
                        Ok(true) => {}
                        Ok(false) => log::debug!("vcpu{index}: 写未映射的 MMIO {addr:#x}"),
                        Err(e) => {
                            shared.request_exit(ExitReason::Error(format!("vcpu{index}: {e}")));
                            return;
                        }
                    }
                }
                VcpuExit::Hypercall => {
                    shared.stats.hypercalls.fetch_add(1, Ordering::Relaxed);
                    match handle_hypercall(&shared, &mut vcpu, index) {
                        Ok(Flow::Continue) => {}
                        Ok(Flow::PowerOff) => continue 'power,
                        Ok(Flow::Exit) => return,
                        Err(e) => {
                            shared.request_exit(ExitReason::Error(format!("vcpu{index}: {e}")));
                            return;
                        }
                    }
                }
                VcpuExit::WaitForInterrupt { timeout } => {
                    // 内核态中断控制器会自己处理 WFI，正常走不到这里；
                    // 保险起见短暂睡一下再回去，绝不无限阻塞。
                    shared.stats.wfi.fetch_add(1, Ordering::Relaxed);
                    let nap = timeout.unwrap_or(Duration::from_millis(1)).min(Duration::from_millis(1));
                    std::thread::sleep(nap);
                }
                VcpuExit::Canceled | VcpuExit::Continue => {
                    shared.stats.other.fetch_add(1, Ordering::Relaxed);
                    if let Some(sampler) = shared.sampler.get() {
                        sampler.take(index, || Some((vcpu.reg(Reg::Pc).ok()?, vcpu.reg(Reg::Pstate).ok()?)));
                    }
                }
                VcpuExit::Shutdown => {
                    shared.request_exit(ExitReason::Shutdown);
                    return;
                }
                VcpuExit::Reset => {
                    shared.request_exit(ExitReason::Reset);
                    return;
                }
                VcpuExit::IoIn { .. } | VcpuExit::IoOut { .. } => {
                    shared.stats.other.fetch_add(1, Ordering::Relaxed);
                }
                VcpuExit::Unknown { reason, info } => {
                    let pc = vcpu.reg(Reg::Pc).unwrap_or(0);
                    shared.request_exit(ExitReason::Error(format!(
                        "vcpu{index}: 无法处理的退出 reason={reason:#x} info={info:#x} pc={pc:#x}"
                    )));
                    return;
                }
            }
            shared.stats.handler_nanos.fetch_add(returned.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
    }
}

/// PC 采样线程：按间隔给每个 vCPU 置采样标志并把它踢出客户机，采够时间后写文件。
///
/// 间隔通常是 1 毫秒，比 Windows 默认的睡眠精度（15.6 毫秒）细得多，所以最后一小段用
/// 让出 CPU 的忙等补齐：采样期间这个线程会占满一个主机核，只在排查性能时打开。
fn sampler_thread(shared: &Shared) {
    let Some(sampler) = shared.sampler.get() else { return };
    let interval = sampler.config.interval;
    let mut next = sampler.elapsed() + interval;
    while !shared.stopping.load(Ordering::Relaxed) && sampler.elapsed() < sampler.config.duration {
        loop {
            let now = sampler.elapsed();
            if now >= next {
                break;
            }
            if next - now > Duration::from_millis(20) {
                std::thread::sleep(next - now - Duration::from_millis(16));
            } else {
                std::thread::yield_now();
            }
        }
        next += interval;
        for index in 0..shared.cpus.len() {
            sampler.request(index);
            shared.vm.kick(index as u32);
        }
    }
    match sampler.write() {
        Ok(n) => log::info!("PC 采样：{n} 个样本，写到 {}", sampler.config.out.display()),
        Err(e) => log::warn!("PC 采样写文件 {} 失败：{e}", sampler.config.out.display()),
    }
}

enum Flow {
    Continue,
    /// 本 vCPU 被 CPU_OFF 关掉，回去等下一次 CPU_ON。
    PowerOff,
    /// 整机停机。
    Exit,
}

fn handle_hypercall(
    shared: &Shared,
    vcpu: &mut peregrine_hv::Vcpu,
    index: u32,
) -> Result<Flow, peregrine_hv::Error> {
    let function = vcpu.reg(Reg::X(0))? as u32;
    let ret: i64 = match function {
        psci::PSCI_VERSION => psci::VERSION_1_0,
        psci::SMCCC_VERSION => psci::SMCCC_1_1,
        psci::MIGRATE_INFO_TYPE => psci::TOS_NOT_PRESENT,
        psci::PSCI_FEATURES => {
            let queried = vcpu.reg(Reg::X(1))? as u32;
            if psci::is_supported(queried) {
                psci::SUCCESS
            } else {
                psci::NOT_SUPPORTED
            }
        }
        psci::CPU_ON => {
            let target = vcpu.reg(Reg::X(1))? & 0xff_00ff_ffff;
            let entry = vcpu.reg(Reg::X(2))?;
            let context = vcpu.reg(Reg::X(3))?;
            match (0..shared.cpus.len() as u32).find(|i| mpidr(*i) == target) {
                None => psci::INVALID_PARAMETERS,
                Some(t) => {
                    let slot = &shared.cpus[t as usize];
                    let mut power = slot.power.lock().unwrap();
                    if *power == Power::Off {
                        *power = Power::Starting { entry, context };
                        slot.cv.notify_all();
                        psci::SUCCESS
                    } else {
                        psci::ALREADY_ON
                    }
                }
            }
        }
        psci::AFFINITY_INFO => {
            let target = vcpu.reg(Reg::X(1))? & 0xff_00ff_ffff;
            match (0..shared.cpus.len() as u32).find(|i| mpidr(*i) == target) {
                None => psci::INVALID_PARAMETERS,
                Some(t) => match *shared.cpus[t as usize].power.lock().unwrap() {
                    Power::Off => psci::AFFINITY_OFF,
                    _ => psci::AFFINITY_ON,
                },
            }
        }
        // 没有可省电的状态可进，立即返回等价于被中断唤醒。
        psci::CPU_SUSPEND => psci::SUCCESS,
        psci::CPU_OFF => {
            *shared.cpus[index as usize].power.lock().unwrap() = Power::Off;
            return Ok(Flow::PowerOff);
        }
        psci::SYSTEM_OFF => {
            shared.request_exit(ExitReason::Shutdown);
            return Ok(Flow::Exit);
        }
        psci::SYSTEM_RESET => {
            shared.request_exit(ExitReason::Reset);
            return Ok(Flow::Exit);
        }
        other => {
            log::debug!("vcpu{index}: 未实现的 SMCCC 调用 {other:#x}");
            psci::NOT_SUPPORTED
        }
    };
    vcpu.set_reg(Reg::X(0), ret as u64)?;
    Ok(Flow::Continue)
}

#[cfg(test)]
mod tests {
    #[test]
    fn prefault_starts_with_the_low_hot_region_then_goes_high_to_low() {
        let mib = 1 << 20;
        let order = super::prefault_order(100 * mib, 32 * mib, 40 * mib);
        assert_eq!(
            order,
            vec![(0, 32 * mib), (32 * mib, 64 * mib), (96 * mib, 100 * mib), (64 * mib, 96 * mib)]
        );
        // 每块都备到，而且只备一次。
        assert_eq!(order.iter().map(|(a, b)| b - a).sum::<usize>(), 100 * mib);
        assert_eq!(super::prefault_order(64 * mib, 32 * mib, 0), vec![(32 * mib, 64 * mib), (0, 32 * mib)]);
        assert_eq!(super::prefault_order(64 * mib, 32 * mib, 1 << 40).len(), 2);
    }

    use super::*;

    #[test]
    fn pci_slots_honor_fixed_assignments_then_fill_gaps_in_order() {
        use VirtioTransport::{Mmio, Pci};
        let auto = Pci { slot: None };
        // 自动分配的从 1 号槽起按顺序填，绕开主桥（0）和被点名的槽位。
        let slots = assign_pci_slots(&[auto, Mmio, auto, Pci { slot: Some(2) }, auto, Pci { slot: Some(1) }]).unwrap();
        assert_eq!(slots, vec![Some(3), None, Some(4), Some(2), Some(5), Some(1)]);
        assert_eq!(assign_pci_slots(&[Mmio, Mmio]).unwrap(), vec![None, None]);

        for bad in [0, 32] {
            assert!(matches!(assign_pci_slots(&[Pci { slot: Some(bad) }]), Err(MachineError::Config(_))));
        }
        let twice = [Pci { slot: Some(7) }, Pci { slot: Some(7) }];
        assert!(matches!(assign_pci_slots(&twice), Err(MachineError::Config(_))));
        assert_eq!(assign_pci_slots(&[auto; 31]).unwrap().last(), Some(&Some(31)));
        assert!(matches!(assign_pci_slots(&[auto; 32]), Err(MachineError::Config(_))));
    }
}
