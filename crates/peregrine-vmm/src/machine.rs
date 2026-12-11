//! 把后端、内存、设备和 vCPU 线程组装成一台能跑的虚拟机（arm64 客户机）。

use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use peregrine_hv::{MemPerm, Reg, VcpuExit, Vm, VmConfig};

use crate::arch::aarch64::fdt::{self, FdtConfig, VirtioSlot};
use crate::arch::aarch64::layout::{self, mpidr, spi_intid};
use crate::arch::aarch64::{loader, psci};
use crate::bus::Bus;
use crate::devices::pl011::Pl011;
use crate::devices::pl031::Pl031;
use crate::irq::{IrqLine, IrqSink};
use crate::mem::GuestMemory;
use crate::virtio::mmio::VirtioMmio;
use crate::virtio::VirtioDevice;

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
    #[error("配置无效: {0}")]
    Config(String),
    #[error("vCPU 线程启动失败: {0}")]
    Thread(String),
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
    /// 按顺序占用 virtio-mmio 插槽的设备。
    pub virtio: Vec<Box<dyn VirtioDevice>>,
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
}

impl Stats {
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
        if cfg.virtio.len() > layout::VIRTIO_SLOTS as usize {
            return Err(MachineError::Config(format!(
                "virtio 设备数 {} 超过插槽数 {}",
                cfg.virtio.len(),
                layout::VIRTIO_SLOTS
            )));
        }

        let mem = GuestMemory::new(layout::RAM_BASE, cfg.mem_size as usize)?;
        let vm = Vm::new(&VmConfig {
            vcpu_count: cfg.cpus,
            max_guest_addr: mem.end(),
            gic_dist_base: layout::GIC_DIST_BASE,
            gic_redist_base: layout::GIC_REDIST_BASE,
        })?;
        let gic = vm.gic_info();
        if gic.redist_base + gic.redist_region_size > layout::RAM_BASE {
            return Err(MachineError::Config("GIC redistributor 区域与内存重叠".into()));
        }
        // 内存整块映射进客户机。内存句柄会被 Machine 和各设备持有，活得比虚拟机久。
        unsafe { vm.map_memory(mem.base(), mem.host_ptr(), mem.len(), MemPerm::RWX)? };

        let sink: Arc<dyn IrqSink> = vm.clone();
        let mut bus = Bus::new();

        let uart = Arc::new(Pl011::new(
            IrqLine::new(sink.clone(), spi_intid(layout::UART_SPI)),
            cfg.serial_out,
        ));
        bus.insert(layout::UART_BASE, layout::UART_SIZE, uart.clone())?;
        bus.insert(layout::RTC_BASE, layout::RTC_SIZE, Arc::new(Pl031::new()))?;

        let mut slots = Vec::new();
        for (i, device) in cfg.virtio.into_iter().enumerate() {
            let base = layout::VIRTIO_BASE + i as u64 * layout::VIRTIO_SLOT_SIZE;
            let spi = layout::VIRTIO_FIRST_SPI + i as u32;
            let transport = VirtioMmio::new(device, mem.clone(), IrqLine::new(sink.clone(), spi_intid(spi)));
            bus.insert(base, layout::VIRTIO_SLOT_SIZE, Arc::new(transport))?;
            slots.push(VirtioSlot { base, spi });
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
            rng_seed,
            kaslr_seed: u64::from_le_bytes(kaslr),
        })?;
        loader::write_fdt(&mem, place.fdt_addr, &blob)?;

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
                stats: Stats::default(),
                entry: loaded.entry,
                fdt_addr: place.fdt_addr,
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

    /// 向客户机串口送输入。
    pub fn serial_input(&self, bytes: &[u8]) {
        self.uart.push_input(bytes);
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

    fn join(&self) {
        let handles: Vec<_> = self.threads.lock().unwrap().drain(..).collect();
        for h in handles {
            let _ = h.join();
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
    'power: loop {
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

        loop {
            if shared.stopping.load(Ordering::Relaxed) {
                return;
            }
            let exit = match vcpu.run() {
                Ok(exit) => exit,
                Err(e) => {
                    shared.request_exit(ExitReason::Error(format!("vcpu{index}: {e}")));
                    return;
                }
            };
            match exit {
                VcpuExit::MmioRead { addr, len } => {
                    shared.stats.mmio_reads.fetch_add(1, Ordering::Relaxed);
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
                    shared.stats.mmio_writes.fetch_add(1, Ordering::Relaxed);
                    if !shared.bus.write(addr, len, data) {
                        log::debug!("vcpu{index}: 写未映射的 MMIO {addr:#x} = {data:#x}");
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
        }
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
