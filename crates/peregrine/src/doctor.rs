//! `peregrine doctor`：检查主机环境。

use anyhow::Result;

pub fn run(json: bool) -> Result<i32> {
    let check = peregrine_hv::check_host();
    let cpus = std::thread::available_parallelism().map_or(0, |n| n.get());
    let gpu = peregrine_vmm::gfxstream::probe();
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
                gpu.library.display(),
                gpu.vulkan.as_deref().map_or("系统自带".into(), |p| p.display().to_string())
            ),
            Some(fix) => println!("显卡渲染  不可用，会用软件渲染。{fix}"),
        }
    }
    Ok(if check.available { 0 } else { 1 })
}
