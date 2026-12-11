//! `peregrine run`：直接启动一个 Linux 内核。

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use peregrine_vmm::disk::FileDisk;
use peregrine_vmm::machine::{ExitReason, Machine, MachineConfig, VirtioConfig};
use peregrine_vmm::net::{Nat, NatConfig};
use peregrine_vmm::virtio::blk::Blk;
use peregrine_vmm::virtio::net::Net;
use peregrine_vmm::virtio::rng::Rng;
use peregrine_vmm::virtio::VirtioDevice;

/// virtio 设备的传输层。
#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Transport {
    /// virtio-mmio
    Mmio,
    /// virtio-pci（安卓 Cuttlefish 镜像只带这个驱动）
    Pci,
}

#[derive(clap::Args)]
pub struct RunArgs {
    /// 内核镜像（Image、Image.gz 或 EFI zboot）
    #[arg(long)]
    kernel: PathBuf,

    /// 初始内存盘
    #[arg(long)]
    initrd: Option<PathBuf>,

    /// 内核命令行
    #[arg(long, default_value = "console=ttyAMA0")]
    cmdline: String,

    /// vCPU 个数（默认：主机逻辑核数，最多 8）
    #[arg(long)]
    cpus: Option<u32>,

    /// 内存大小，单位 MiB
    #[arg(long, default_value_t = 2048)]
    mem: u64,

    /// 磁盘镜像（raw），可重复；在路径后加 ",ro" 表示只读
    #[arg(long)]
    disk: Vec<String>,

    /// virtio 设备挂在哪种传输层上
    #[arg(long, value_enum, default_value_t = Transport::Mmio)]
    transport: Transport,

    /// 启用网卡（用户态 NAT：客户机 10.0.2.15，网关 10.0.2.2，DNS 10.0.2.3）
    #[arg(long)]
    net: bool,

    /// 让客户机能通过 10.0.2.2 访问主机 127.0.0.1 上的服务（只在开发调试时用）
    #[arg(long, requires = "net")]
    net_host_loopback: bool,

    /// 运行这么多秒后强制停机（自动化测试用）
    #[arg(long)]
    timeout: Option<u64>,

    /// 结束时打印陷出统计
    #[arg(long)]
    stats: bool,
}

pub fn run(args: RunArgs) -> Result<i32> {
    let check = peregrine_hv::check_host();
    if !check.available {
        bail!("{}不可用：{}{}", check.backend, check.detail, check.fix.map(|f| format!("\n修复方法：{f}")).unwrap_or_default());
    }

    let kernel = std::fs::read(&args.kernel).with_context(|| format!("读取内核 {}", args.kernel.display()))?;
    let initrd = match &args.initrd {
        Some(path) => Some(std::fs::read(path).with_context(|| format!("读取 initrd {}", path.display()))?),
        None => None,
    };

    let mut devices: Vec<Box<dyn VirtioDevice>> = vec![Box::new(Rng::new())];
    for (i, spec) in args.disk.iter().enumerate() {
        let (path, read_only) = match spec.strip_suffix(",ro") {
            Some(path) => (path, true),
            None => (spec.as_str(), false),
        };
        let disk = FileDisk::open(path, read_only).with_context(|| format!("打开磁盘 {path}"))?;
        devices.push(Box::new(Blk::new(Arc::new(disk), &format!("peregrine-disk{i}"))));
    }
    if args.net {
        let nat = Nat::new(NatConfig { host_loopback: args.net_host_loopback, ..NatConfig::default() }).context("初始化用户态网络")?;
        let mac = nat.config().guest_mac;
        devices.push(Box::new(Net::new(Box::new(nat), mac)));
    }
    let virtio = devices
        .into_iter()
        .map(|device| match args.transport {
            Transport::Mmio => VirtioConfig::mmio(device),
            Transport::Pci => VirtioConfig::pci(device),
        })
        .collect();

    let cpus = args
        .cpus
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get() as u32).min(8));
    let started = Instant::now();
    let machine = Arc::new(Machine::new(MachineConfig {
        cpus,
        mem_size: args.mem << 20,
        kernel,
        initrd,
        cmdline: args.cmdline,
        serial_out: Box::new(std::io::stdout()),
        virtio,
    })?);
    machine.start()?;

    if crate::term::enter_raw() {
        eprint!("（按 Ctrl-A 再按 X 退出）\r\n");
    }
    spawn_stdin_forwarder(machine.clone());

    let reason = match args.timeout {
        None => machine.wait(),
        Some(secs) => match machine.wait_timeout(Duration::from_secs(secs)) {
            Some(reason) => reason,
            None => {
                machine.stop();
                ExitReason::Stopped
            }
        },
    };
    crate::term::restore();
    let _ = std::io::stdout().flush();

    if args.stats {
        let s = machine.stats();
        let secs = started.elapsed().as_secs_f64();
        let total = s.total_exits();
        eprintln!(
            "\n运行 {secs:.2} 秒，{cpus} 个 vCPU，共陷出 {total} 次（每秒 {:.0} 次）：MMIO 读 {}，MMIO 写 {}，hypercall {}，WFI {}，其它 {}",
            total as f64 / secs.max(0.001),
            s.mmio_reads.load(Ordering::Relaxed),
            s.mmio_writes.load(Ordering::Relaxed),
            s.hypercalls.load(Ordering::Relaxed),
            s.wfi.load(Ordering::Relaxed),
            s.other.load(Ordering::Relaxed),
        );
    }
    match reason {
        ExitReason::Shutdown => Ok(0),
        ExitReason::Reset => {
            eprintln!("客户机请求重启（当前实现直接退出）");
            Ok(0)
        }
        ExitReason::Stopped => Ok(0),
        ExitReason::Error(e) => bail!("虚拟机出错停机：{e}"),
    }
}

/// 把终端输入转给客户机串口。Ctrl-A X 停机，Ctrl-A Ctrl-A 发送一个真正的 Ctrl-A。
fn spawn_stdin_forwarder(machine: Arc<Machine>) {
    let _ = std::thread::Builder::new().name("stdin".into()).spawn(move || {
        const ESCAPE: u8 = 0x01;
        let mut stdin = std::io::stdin().lock();
        let mut buf = [0u8; 256];
        let mut escaped = false;
        loop {
            let n = match stdin.read(&mut buf) {
                Ok(0) | Err(_) => return,
                Ok(n) => n,
            };
            let mut out = Vec::with_capacity(n);
            for &byte in &buf[..n] {
                if escaped {
                    escaped = false;
                    match byte {
                        b'x' | b'X' => {
                            machine.stop();
                            return;
                        }
                        ESCAPE => out.push(ESCAPE),
                        _ => {}
                    }
                } else if byte == ESCAPE {
                    escaped = true;
                } else {
                    out.push(byte);
                }
            }
            machine.serial_input(&out);
        }
    });
}
