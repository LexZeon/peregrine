//! `peregrine pc-report`（隐藏）：把开机时的 PC 采样对到客户机内核的函数名，按阶段列出最热的函数。
//!
//! 开机时设环境变量 `PEREGRINE_PC_SAMPLE_US=1000`（每个 vCPU 每毫秒采一次），VMM 在
//! `PEREGRINE_PC_SAMPLE_SECS` 秒后把样本写到 `<实例>/logs/pc-samples.bin`（见
//! `peregrine_vmm::sampler`）。这里从同一次开机的客户机里读 `/proc/kallsyms`（地址带着这次
//! 开机的 KASLR 偏移），所以要在虚拟机还开着的时候运行。

use std::collections::HashMap;
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use clap::Args;
use peregrine_vmm::sampler::{self, Sample, STUCK_IN_GUEST, STUCK_IN_VMM};

use crate::ctl::Target;

#[derive(Args)]
pub struct PcReportArgs {
    /// 每个阶段列多少个函数
    #[arg(long, default_value_t = 20)]
    top: usize,
    /// 阶段的分界（从开机算起的秒数），逗号分隔
    #[arg(long, default_value = "0.3,1,2,4,8")]
    bounds: String,
    /// 采样文件还没写出来时最多等多少秒
    #[arg(long, default_value_t = 60)]
    wait: u64,
}

pub fn run(target: &Target, args: PcReportArgs) -> Result<i32> {
    let path = target.dir()?.join("logs").join("pc-samples.bin");
    let deadline = Instant::now() + Duration::from_secs(args.wait);
    let data = loop {
        match std::fs::read(&path) {
            Ok(data) => break data,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(500));
            }
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("读 {}（开机时要设环境变量 PEREGRINE_PC_SAMPLE_US）", path.display()))
            }
        }
    };
    let samples = sampler::parse(&data).with_context(|| format!("{} 不是 PC 采样文件", path.display()))?;
    let bounds = args
        .bounds
        .split(',')
        .map(|s| s.trim().parse::<f64>().with_context(|| format!("--bounds 里的「{s}」不是数")))
        .collect::<Result<Vec<_>>>()?;

    let adb = target.adb(Duration::from_secs(10))?;
    let output = adb
        .shell("su 0 sh -c 'echo 0 > /proc/sys/kernel/kptr_restrict; cat /proc/kallsyms'")
        .context("读客户机的 /proc/kallsyms")?;
    let symbols = Symbols::parse(&output.stdout_text());
    if symbols.is_empty() {
        bail!("没拿到内核符号表（/proc/kallsyms 的地址全是 0：需要 root）");
    }
    print!("{}", report(&samples, &symbols, &bounds, args.top));
    Ok(0)
}

/// 内核的代码符号，按地址排好。
struct Symbols {
    addrs: Vec<u64>,
    names: Vec<String>,
}

impl Symbols {
    /// 解析 `/proc/kallsyms`：`地址 类型 名字 [模块]`，只要代码符号（t / T / w / W）。
    fn parse(text: &str) -> Symbols {
        let mut entries: Vec<(u64, String)> = text
            .lines()
            .filter_map(|line| {
                let mut fields = line.split_whitespace();
                let addr = u64::from_str_radix(fields.next()?, 16).ok().filter(|&a| a != 0)?;
                let kind = fields.next()?;
                if !matches!(kind, "t" | "T" | "w" | "W") {
                    return None;
                }
                let name = fields.next()?;
                Some((addr, match fields.next() {
                    Some(module) => format!("{name} {module}"),
                    None => name.to_string(),
                }))
            })
            .collect();
        entries.sort_by_key(|e| e.0);
        let (addrs, names) = entries.into_iter().unzip();
        Symbols { addrs, names }
    }

    fn is_empty(&self) -> bool {
        self.addrs.is_empty()
    }

    /// 包含 `pc` 的函数：地址不大于它的最后一个符号（离得太远就算不认识）。
    fn lookup(&self, pc: u64) -> Option<&str> {
        let i = self.addrs.partition_point(|&a| a <= pc).checked_sub(1)?;
        (pc - self.addrs[i] < 1 << 20).then(|| self.names[i].as_str())
    }
}

fn label<'a>(sample: &Sample, symbols: &'a Symbols) -> &'a str {
    if sample.el == STUCK_IN_GUEST {
        "（没回应：在 hypervisor 里）"
    } else if sample.el == STUCK_IN_VMM {
        "（没回应：在 VMM 里处理陷出）"
    } else if sample.pc == 0 {
        "（vCPU 还没启动）"
    } else if sample.el == 0 {
        "（用户态）"
    } else {
        symbols.lookup(sample.pc).unwrap_or("（不认识的内核地址）")
    }
}

fn is_idle(label: &str) -> bool {
    label.contains("idle") || label.starts_with("（vCPU 还没启动")
}

fn report(samples: &[Sample], symbols: &Symbols, bounds: &[f64], top: usize) -> String {
    let mut out = String::new();
    let vcpus = samples.iter().map(|s| s.vcpu).max().map_or(0, |m| m as usize + 1);
    let end = samples.iter().map(|s| s.t_us).max().unwrap_or(0) as f64 / 1e6;
    let _ = writeln!(out, "共 {} 个样本，{vcpus} 个 vCPU，采了 {end:.1} 秒", samples.len());

    let mut edges = vec![0.0];
    edges.extend(bounds.iter().copied().filter(|&b| b > 0.0 && b < end));
    edges.push(f64::INFINITY);
    for w in edges.windows(2) {
        let (lo, hi) = (w[0], w[1]);
        let in_window: Vec<&Sample> = samples
            .iter()
            .filter(|s| {
                let t = s.t_us as f64 / 1e6;
                t >= lo && t < hi
            })
            .collect();
        if in_window.is_empty() {
            continue;
        }
        let n = in_window.len() as f64;
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for s in &in_window {
            *counts.entry(label(s, symbols)).or_default() += 1;
        }
        let user = counts.get("（用户态）").copied().unwrap_or(0) as f64;
        let idle = counts.iter().filter(|(l, _)| is_idle(l)).map(|(_, &c)| c).sum::<usize>() as f64;
        let stuck = in_window.iter().filter(|s| s.el >= STUCK_IN_GUEST).count() as f64;
        let busy_kernel = n - user - idle - stuck;
        let hi_text = if hi.is_finite() { format!("{hi:.2}") } else { format!("{end:.2}") };
        let _ = writeln!(
            out,
            "\n== {lo:.2}–{hi_text} 秒：{} 个样本；用户态 {:.1}%，内核忙 {:.1}%，空闲 {:.1}%，没回应 {:.1}%",
            in_window.len(),
            user * 100.0 / n,
            busy_kernel * 100.0 / n,
            idle * 100.0 / n,
            stuck * 100.0 / n
        );
        let mut rows: Vec<(&str, usize)> = counts.into_iter().collect();
        rows.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        for (name, count) in rows.into_iter().take(top) {
            let _ = writeln!(out, "  {:5.1}%  {count:6}  {name}", count as f64 * 100.0 / n);
        }
    }

    // 没回应采样的 vCPU：每个核没回应了多少拍、最长一次在 hypervisor 里待了多久、在 VMM 里卡在哪些地址。
    let stuck: Vec<&Sample> = samples.iter().filter(|s| s.el >= STUCK_IN_GUEST).collect();
    if !stuck.is_empty() {
        let _ = writeln!(out, "\n== 没回应采样的 vCPU（共 {} 拍）", stuck.len());
        for vcpu in 0..vcpus as u8 {
            let mine: Vec<&&Sample> = stuck.iter().filter(|s| s.vcpu == vcpu).collect();
            if mine.is_empty() {
                continue;
            }
            let in_guest: Vec<&&&Sample> = mine.iter().filter(|s| s.el == STUCK_IN_GUEST).collect();
            let longest = in_guest.iter().map(|s| s.pc).max().unwrap_or(0);
            let (first, last) = (mine[0].t_us as f64 / 1e6, mine[mine.len() - 1].t_us as f64 / 1e6);
            let _ = writeln!(
                out,
                "  vCPU{vcpu}：{} 拍（{first:.2}–{last:.2} 秒），在 hypervisor 里 {} 拍、最长一次 {:.1} 毫秒，在 VMM 里 {} 拍",
                mine.len(),
                in_guest.len(),
                longest as f64 / 1e3,
                mine.len() - in_guest.len()
            );
        }
        let mut addrs: HashMap<u64, usize> = HashMap::new();
        for s in stuck.iter().filter(|s| s.el == STUCK_IN_VMM) {
            *addrs.entry(s.pc).or_default() += 1;
        }
        let mut rows: Vec<(u64, usize)> = addrs.into_iter().collect();
        rows.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        for (addr, count) in rows.into_iter().take(10) {
            let _ = writeln!(out, "  在 VMM 里卡住时处理的 MMIO 地址 {addr:#x}：{count} 拍");
        }
    }

    // 开机最初的一段只有 0 号核在干活：按 10 毫秒一格列出它在干什么，找内核阶段的空档。
    let _ = writeln!(out, "\n== vCPU0 前 0.3 秒，每 10 毫秒里最多的函数");
    for slot in 0..30u32 {
        let (lo, hi) = (slot * 10_000, (slot + 1) * 10_000);
        let mut counts: HashMap<&str, usize> = HashMap::new();
        let mut n = 0;
        for s in samples.iter().filter(|s| s.vcpu == 0 && s.t_us >= lo && s.t_us < hi) {
            *counts.entry(label(s, symbols)).or_default() += 1;
            n += 1;
        }
        if n == 0 {
            continue;
        }
        let mut rows: Vec<(&str, usize)> = counts.into_iter().collect();
        rows.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        let line: Vec<String> = rows.iter().take(3).map(|(name, c)| format!("{name} ×{c}")).collect();
        let _ = writeln!(out, "  {:4}–{:<4} 毫秒（{n:2} 个）  {}", lo / 1000, hi / 1000, line.join("，"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const KALLSYMS: &str = "\
ffffffc080010000 T _text
ffffffc080010000 t __efistub__text
ffffffc080011000 T cpu_do_idle
ffffffc080011080 T arch_cpu_idle
ffffffc080012000 D some_data
ffffffc080013000 T __apply_alternatives
0000000000000000 T hidden
ffffffc0c1000000 t virtblk_probe\t[virtio_blk]
";

    #[test]
    fn looks_up_the_function_containing_an_address() {
        let symbols = Symbols::parse(KALLSYMS);
        assert_eq!(symbols.lookup(0xffffffc080011040), Some("cpu_do_idle"));
        assert_eq!(symbols.lookup(0xffffffc080013004), Some("__apply_alternatives"));
        // 数据符号不算，落在前一个函数里。
        assert_eq!(symbols.lookup(0xffffffc080012004), Some("arch_cpu_idle"));
        assert_eq!(symbols.lookup(0xffffffc0c1000010), Some("virtblk_probe [virtio_blk]"));
        assert_eq!(symbols.lookup(0x1000), None);
        assert_eq!(symbols.lookup(0xffffffc090000000), None);
    }

    #[test]
    fn report_splits_samples_by_phase() {
        let symbols = Symbols::parse(KALLSYMS);
        let s = |t_us, vcpu, el, pc| Sample { t_us, vcpu, el, pc };
        let samples = [
            s(1_000, 0, 1, 0xffffffc080013010),
            s(2_000, 0, 1, 0xffffffc080013010),
            s(2_000, 1, 1, 0xffffffc080011004),
            s(500_000, 0, 0, 0x7000_0000),
            s(500_000, 1, 0, 0),
        ];
        let text = report(&samples, &symbols, &[0.3], 5);
        assert!(text.contains("共 5 个样本，2 个 vCPU"), "{text}");
        assert!(text.contains("0.00–0.30 秒：3 个样本；用户态 0.0%，内核忙 66.7%，空闲 33.3%"), "{text}");
        assert!(text.contains("66.7%       2  __apply_alternatives"), "{text}");
        assert!(text.contains("0.30–0.50 秒：2 个样本；用户态 50.0%"), "{text}");
        assert!(text.contains("（vCPU 还没启动）"), "{text}");
        assert!(text.contains("0–10   毫秒（ 2 个）  __apply_alternatives ×2"), "{text}");
    }
}
