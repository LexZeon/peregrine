//! `peregrine hv-bench`（隐藏）：不进客户机，单独量 hypervisor 几个热路径调用各要多久。
//!
//! 一次 MMIO 陷出里 VMM 要做的事主要就是这几样（读写寄存器、发中断），在 WHPX 上每一样都是
//! 一次进内核的调用。分开量才知道该省哪一个。

use std::time::Instant;

use anyhow::{Context, Result};
use peregrine_hv::{Reg, Vm, VmConfig};
use peregrine_vmm::arch::aarch64::layout;

const CALLS: u32 = 20_000;

pub fn run() -> Result<i32> {
    let vm = Vm::new(&VmConfig {
        vcpu_count: 1,
        max_guest_addr: layout::RAM_BASE + (1 << 30),
        gic_dist_base: layout::GIC_DIST_BASE,
        gic_redist_base: layout::GIC_REDIST_BASE,
    })
    .context("创建虚拟机失败")?;
    let mut vcpu = vm.create_vcpu(0).context("创建 vCPU 失败")?;
    let intid = 32 + layout::PCI_MSI_FIRST_SPI;

    // 每项先空跑一轮，再计时一轮，返回每次调用的微秒数。
    let time = |name: &str, f: &mut dyn FnMut(u32) -> peregrine_hv::Result<()>| -> Result<()> {
        for i in 0..CALLS / 10 {
            f(i).with_context(|| format!("{name} 失败"))?;
        }
        let started = Instant::now();
        for i in 0..CALLS {
            f(i)?;
        }
        println!("{name:<24} 每次 {:.2} 微秒", started.elapsed().as_secs_f64() * 1e6 / CALLS as f64);
        Ok(())
    };
    time("读一个寄存器", &mut |_| vcpu.reg(Reg::X(1)).map(drop))?;
    time("写一个寄存器", &mut |i| vcpu.set_reg(Reg::X(1), i as u64))?;
    time("拉一次中断线", &mut |i| vm.set_spi(intid, i % 2 == 0))?;
    time("送一个边沿中断", &mut |_| vm.trigger_edge_spi(intid))?;
    drop(vcpu);
    drop(vm);

    // 主机文件系统：在数据目录（实例所在的盘）里量写一块 + 刷盘。
    let dir = peregrine_runtime::paths::home().context("找不到数据目录")?.join("tmp");
    println!("主机文件写 4 KiB（{}）：", dir.display());
    for (name, result) in peregrine_vmm::disk::hostbench::run(&dir).context("主机文件测试失败")? {
        match result {
            Ok(us) => println!("  {name:<26} 每次 {us:>8.1} 微秒"),
            Err(e) => println!("  {name:<26} 失败：{e}"),
        }
    }
    Ok(0)
}
