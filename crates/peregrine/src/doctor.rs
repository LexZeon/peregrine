//! `peregrine doctor`：检查主机环境。

use std::path::PathBuf;

use anyhow::Result;

/// 显卡渲染要的东西在不在（见 `peregrine_vmm::gfxstream::probe`）。
struct Gpu {
    library: Option<PathBuf>,
    library_found: bool,
    vulkan: Option<PathBuf>,
    fix: Option<&'static str>,
}

#[cfg(target_arch = "aarch64")]
fn gpu() -> Gpu {
    let p = peregrine_vmm::gfxstream::probe();
    Gpu { library: Some(p.library), library_found: p.library_found, vulkan: p.vulkan, fix: p.fix }
}

/// x64 上还没有虚拟机模型（安卓起不来），显卡渲染也就无从谈起。
#[cfg(not(target_arch = "aarch64"))]
fn gpu() -> Gpu {
    Gpu {
        library: None, library_found: false, vulkan: None, fix: Some("x64 电脑上还不能运行安卓，显卡渲染也还不能用")
    }
}

pub fn run(json: bool) -> Result<i32> {
    let check = peregrine_hv::check_host();
    let cpus = std::thread::available_parallelism().map_or(0, |n| n.get());
    let gpu = gpu();
    if json {
        let value = serde_json::json!({
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "cpus": cpus,
            "backend": check.backend,
            "available": check.available,
            "detail": check.detail,
            "fix": check.fix,
            "gpu": {
                "usable": gpu.fix.is_none(),
                "library": gpu.library,
                "library_found": gpu.library_found,
                "vulkan": gpu.vulkan,
                "fix": gpu.fix,
            },
            "version": env!("CARGO_PKG_VERSION"),
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        println!("Peregrine {}", env!("CARGO_PKG_VERSION"));
        println!("系统      {} / {}（{cpus} 个逻辑核）", std::env::consts::OS, std::env::consts::ARCH);
        println!("虚拟化    {}：{}", check.backend, if check.available { "可用" } else { "不可用" });
        println!("          {}", check.detail);
        if let Some(fix) = &check.fix {
            println!("修复方法  {fix}");
        }
        match gpu.fix {
            None => println!(
                "显卡渲染  可用（gfxstream：{}；Vulkan：{}）",
                gpu.library.as_deref().map_or(String::new(), |p| p.display().to_string()),
                gpu.vulkan.as_deref().map_or("系统自带".into(), |p| p.display().to_string())
            ),
            Some(fix) => println!("显卡渲染  不可用，会用软件渲染。{fix}"),
        }
    }
    Ok(if check.available { 0 } else { 1 })
}
