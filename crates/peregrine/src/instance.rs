//! `peregrine instance …`：管理多台安卓（`~/.peregrine/instances` 下的实例）。

use anyhow::{bail, Context, Result};
use clap::Subcommand;
use peregrine_runtime::instances;

#[derive(Subcommand)]
pub enum InstanceCommand {
    /// 列出所有安卓（最近用过的在前）：名字、是否在运行、占的硬盘
    List {
        /// 以 JSON 输出
        #[arg(long)]
        json: bool,
    },
    /// 新建一台（第一次启动时才建盘）：peregrine -i <名字> boot 或在播放器的启动器里选它
    Create { name: String },
    /// 复制一台，装的应用和数据都带过去（APFS 上一瞬间完成、不多占硬盘，之后各改各的）
    Copy { from: String, name: String },
    /// 改名
    Rename { name: String, new_name: String },
    /// 永久删除一台安卓和它的全部数据（不进废纸篓）
    Delete {
        name: String,
        /// 确认删除（不加不删）
        #[arg(long)]
        yes: bool,
    },
}

pub fn run(command: InstanceCommand) -> Result<i32> {
    let dir_of = |name: &str| -> Result<std::path::PathBuf> {
        let dir = instances::resolve(std::path::Path::new(name));
        if !dir.is_dir() {
            bail!("没有叫「{name}」的安卓（peregrine instance list 看有哪些）");
        }
        Ok(dir)
    };
    match command {
        InstanceCommand::List { json } => {
            let all = instances::list();
            if json {
                let items: Vec<_> = all
                    .iter()
                    .map(|i| {
                        serde_json::json!({
                            "name": i.name,
                            "dir": i.dir,
                            "running": i.running.is_some(),
                            "pid": i.running.filter(|&p| p != 0),
                            "disk_mb": i.disk_bytes >> 20,
                            "used": i.used.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()),
                        })
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&items)?);
            } else if all.is_empty() {
                println!("还没有安卓（第一次 peregrine boot 时建 default）");
            } else {
                for i in &all {
                    let state = match i.running {
                        Some(0) => "运行中".to_string(),
                        Some(pid) => format!("运行中（进程 {pid}）"),
                        None => String::new(),
                    };
                    println!("{:<20} {:>8}  {state}", i.name, size(i.disk_bytes));
                }
            }
        }
        InstanceCommand::Create { name } => {
            let dir = instances::create(&name)?;
            println!("建好了：{}（peregrine -i {name} boot 启动）", dir.display());
        }
        InstanceCommand::Copy { from, name } => {
            let started = std::time::Instant::now();
            let dir = instances::copy(&dir_of(&from)?, &name)?;
            println!("复制好了：{}（用时 {:.1} 秒）", dir.display(), started.elapsed().as_secs_f64());
        }
        InstanceCommand::Rename { name, new_name } => {
            let dir = instances::rename(&dir_of(&name)?, &new_name)?;
            println!("改好了：{}", dir.display());
        }
        InstanceCommand::Delete { name, yes } => {
            let dir = dir_of(&name)?;
            if !yes {
                bail!("会永久删除「{name}」（{}）里的应用和数据，确定的话加 --yes", dir.display());
            }
            instances::delete(&dir).with_context(|| format!("删除「{name}」"))?;
            println!("删掉了「{name}」");
        }
    }
    Ok(0)
}

fn size(bytes: u64) -> String {
    match bytes {
        b if b >= 1 << 30 => format!("{:.1} GB", b as f64 / (1u64 << 30) as f64),
        b => format!("{} MB", b >> 20),
    }
}
