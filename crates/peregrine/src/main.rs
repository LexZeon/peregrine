//! `peregrine`：给开发者和 agent 用的命令行。
// bench 的 JSON 结果字段很多，serde_json::json! 展开时会超过默认的递归上限 128。
#![recursion_limit = "256"]

#[cfg(target_arch = "aarch64")]
mod boot;
mod bench;
mod ctl;
mod doctor;
#[cfg(target_arch = "aarch64")]
mod hvbench;
// 采样文件的格式在 peregrine-vmm 里，而这个 crate 只在 aarch64 上依赖它（采样器也只接在 aarch64 的机器模型上）。
#[cfg(target_arch = "aarch64")]
mod pcreport;
mod image;
mod instance;
mod logger;
mod mcp;
#[cfg(target_arch = "aarch64")]
mod run;
// 终端的原始模式只有 `run`（把串口接到终端）用到。
#[cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]
mod term;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "peregrine", version, about = "Peregrine 安卓模拟器（开发者 / agent 命令行）")]
struct Cli {
    /// 输出更多日志（可重复：-v 信息，-vv 调试，-vvv 逐包跟踪）
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    verbose: u8,

    #[command(flatten)]
    target: ctl::Target,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// 检查这台电脑能不能运行虚拟机
    Doctor {
        /// 以 JSON 输出，方便脚本和 agent 读取
        #[arg(long)]
        json: bool,
    },
    /// 启动安卓（不开窗口；要窗口和游戏键位请用 peregrine-player）
    #[cfg(target_arch = "aarch64")]
    Boot(boot::BootArgs),
    /// 直接启动一个 Linux 内核，串口接到当前终端（调试用）
    #[cfg(target_arch = "aarch64")]
    Run(run::RunArgs),
    /// 系统镜像：下载、查看默认位置
    Image {
        #[command(subcommand)]
        command: image::ImageCommand,
    },
    /// 多台安卓：列出、新建、复制、改名、删除
    Instance {
        #[command(subcommand)]
        command: instance::InstanceCommand,
    },
    /// 在正在运行的安卓上量模拟器自己的开销（陷出、截图、输入延迟、磁盘和 adb 吞吐）
    Bench(bench::BenchArgs),
    /// 以 MCP 服务的形式运行（标准输入输出），让 AI agent 直接操作安卓
    Mcp,
    /// 不进客户机，量 hypervisor 的寄存器读写和发中断各要多久（开发用）
    #[cfg(target_arch = "aarch64")]
    #[command(hide = true)]
    HvBench,
    /// 把开机时的 PC 采样（环境变量 PEREGRINE_PC_SAMPLE_US）对到内核函数名，按阶段列出最热的（开发用）
    #[cfg(target_arch = "aarch64")]
    #[command(hide = true)]
    PcReport(pcreport::PcReportArgs),
    #[command(flatten)]
    Ctl(ctl::Ctl),
}

fn main() {
    let cli = Cli::parse();
    logger::init(cli.verbose);
    let result = match cli.command {
        Command::Doctor { json } => doctor::run(json),
        #[cfg(target_arch = "aarch64")]
        Command::Boot(args) => boot::run(args, &cli.target),
        #[cfg(target_arch = "aarch64")]
        Command::Run(args) => run::run(args),
        Command::Image { command } => image::run(command),
        Command::Instance { command } => instance::run(command),
        Command::Bench(args) => bench::run(cli.target, args),
        Command::Mcp => mcp::run(cli.target),
        #[cfg(target_arch = "aarch64")]
        Command::HvBench => hvbench::run(),
        #[cfg(target_arch = "aarch64")]
        Command::PcReport(args) => pcreport::run(&cli.target, args),
        Command::Ctl(command) => ctl::run(cli.target, command),
    };
    let code = match result {
        Ok(code) => code,
        Err(e) => {
            term::restore();
            eprintln!("错误: {e:#}");
            1
        }
    };
    term::restore();
    #[cfg(target_arch = "aarch64")]
    peregrine_vmm::gfxstream::exit(code);
    #[cfg(not(target_arch = "aarch64"))]
    std::process::exit(code);
}
