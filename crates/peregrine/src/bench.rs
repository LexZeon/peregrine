//! `peregrine bench`：在一台正在运行的安卓上量几个和「快不快」直接相关的数。
//!
//! 量的都是模拟器自己这一层的开销，不是安卓应用的跑分：空闲时虚拟机陷出多少、截图要多久、
//! 手指按下多久画面有反应、CPU 和内存有没有被虚拟化拖慢、虚拟磁盘和 adb 通道的吞吐。
//! 每一项都写明是怎么量的，换一台电脑、换一个版本可以原样重做；两台电脑的结果放在一起，
//! 哪一层慢一眼就能看出来。

use std::io::{Read, Write};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use peregrine_runtime::control::{Client, Request};
use serde_json::{json, Value};

use crate::ctl::{self, Target};

#[derive(clap::Args)]
pub struct BenchArgs {
    /// 以 JSON 输出
    #[arg(long)]
    json: bool,
    /// 磁盘和传输测试用多大的数据，MiB
    #[arg(long, default_value_t = 256)]
    size_mb: u64,
}

fn info(control: &mut Client) -> Result<Value> {
    Ok(control.call(&Request::Info)?.json)
}

fn median(samples: &mut [f64]) -> f64 {
    samples.sort_by(|a, b| a.total_cmp(b));
    samples[samples.len() / 2]
}

/// 空闲时每秒陷出多少次：隔 `window` 取两次累计值。
fn idle_exits(control: &mut Client, window: Duration) -> Result<f64> {
    let before = info(control)?["exits"].as_u64().context("控制通道没有给出陷出次数")?;
    std::thread::sleep(window);
    let after = info(control)?["exits"].as_u64().context("控制通道没有给出陷出次数")?;
    Ok((after - before) as f64 / window.as_secs_f64())
}

/// 取一帧画面（不含编码成 PNG）要多少毫秒，取中位数。
fn screenshot_ms(control: &mut Client) -> Result<f64> {
    let mut samples = Vec::new();
    for _ in 0..30 {
        let started = Instant::now();
        control.call(&Request::Screenshot)?;
        samples.push(started.elapsed().as_secs_f64() * 1e3);
    }
    Ok(median(&mut samples))
}

/// 从手指按下到安卓交出下一帧新画面要多少毫秒，取中位数。
///
/// 量之前打开安卓的「显示触摸操作」：手指一按下系统就在那里画一个圆点，所以下一帧一定有变化，
/// 量到的就是「输入送进去 → 安卓处理 → 合成 → 画面到我们手里」这一整条路。点的是状态栏，
/// 不会触发任何操作。
fn touch_to_frame_ms(target: &Target, control: &mut Client) -> Result<Option<f64>> {
    let adb = target.adb(Duration::from_secs(5))?;
    adb.shell("settings put system show_touches 1")?;
    let width = info(control)?["width"].as_u64().unwrap_or(720) as u32;
    let mut samples = Vec::new();
    for _ in 0..12 {
        // 等上一轮的圆点淡出、画面静下来。
        let mut quiet = info(control)?["frames"].as_u64().unwrap_or(0);
        let settle = Instant::now();
        let mut last_change = Instant::now();
        while last_change.elapsed() < Duration::from_millis(300) && settle.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
            let now = info(control)?["frames"].as_u64().unwrap_or(0);
            if now != quiet {
                quiet = now;
                last_change = Instant::now();
            }
        }
        let started = Instant::now();
        control.call(&Request::Tap { x: width / 2, y: 6, ms: 0 })?;
        while started.elapsed() < Duration::from_secs(1) {
            if info(control)?["frames"].as_u64().unwrap_or(0) != quiet {
                samples.push(started.elapsed().as_secs_f64() * 1e3);
                break;
            }
        }
    }
    adb.shell("settings put system show_touches 0")?;
    Ok(if samples.len() >= 6 { Some(median(&mut samples)) } else { None })
}

/// 在安卓里跑一条命令，返回它用了多少秒（按主机的钟，含 adb 往返，几毫秒）。
fn timed_shell(target: &Target, command: &str) -> Result<f64> {
    let adb = target.adb(Duration::from_secs(5))?;
    let started = Instant::now();
    let output = adb.shell(command)?;
    if output.exit_code.is_some_and(|code| code != 0) {
        bail!("安卓里的命令失败了：{command}\n{}{}", output.stdout_text(), String::from_utf8_lossy(&output.stderr));
    }
    Ok(started.elapsed().as_secs_f64())
}

/// 同上，但命令失败（比如这个版本的 dd 不认某个选项）不算错，返回 `None`。
fn try_timed_shell(target: &Target, command: &str) -> Option<f64> {
    timed_shell(target, command).ok()
}

/// 往内存文件系统里写 `mb` MiB 两遍，返回两遍各自的 MiB/s。
///
/// 第一遍写到的大多是开机以来没人碰过的内存页：虚拟机要为每一页建立映射，这一步慢
/// 说明 hypervisor 给客户机补页慢。第二遍用的是刚释放的同一批页，是内存本身的速度。
fn memory_touch(target: &Target, mb: u64) -> Option<(f64, f64)> {
    let dir = "/mnt/peregrine-bench";
    let setup = format!("su 0 sh -c 'mkdir -p {dir} && mount -t tmpfs -o size={}m tmpfs {dir}'", mb + 64);
    timed_shell(target, &setup).ok()?;
    let write = format!("su 0 dd if=/dev/zero of={dir}/a bs=1048576 count={mb} 2>/dev/null");
    let first = try_timed_shell(target, &write);
    let _ = timed_shell(target, &format!("su 0 rm -f {dir}/a"));
    let second = try_timed_shell(target, &write);
    let _ = timed_shell(target, &format!("su 0 sh -c 'umount {dir}; rmdir {dir}'"));
    Some((mb as f64 / first?, mb as f64 / second?))
}

pub fn run(target: Target, args: BenchArgs) -> Result<i32> {
    if ctl::state(&target) != ctl::State::Ready {
        bail!("安卓还没就绪。先 peregrine boot --quiet --no-serial-logcat，再 peregrine wait-boot。");
    }
    let mut control = target.control()?;
    let mb = args.size_mb.max(16);
    let note = |text: &str| {
        if !args.json {
            eprint!("{text}…");
            let _ = std::io::stderr().flush();
        }
    };
    let done = || {
        if !args.json {
            eprintln!(" 好了");
        }
    };

    note("空闲陷出（静置 10 秒）");
    let exits = idle_exits(&mut control, Duration::from_secs(10))?;
    done();

    note("截图");
    let shot = screenshot_ms(&mut control)?;
    done();

    note("触摸到画面");
    let input = touch_to_frame_ms(&target, &mut control)?;
    done();

    // CPU：纯计算，不碰设备。同一台电脑上它应该和原生差不多；慢了说明指令在被拦截。
    note("CPU");
    const LOOPS: u32 = 200_000;
    let cpu = timed_shell(&target, &format!("i=0; while [ $i -lt {LOOPS} ]; do i=$((i+1)); done"))?;
    done();

    note("内存");
    let memory = memory_touch(&target, 256);
    done();

    // 磁盘：写完要落盘（fsync）才算；读之前清掉安卓的页缓存，读的才是虚拟磁盘。
    let file = "/data/local/tmp/peregrine-bench.bin";
    note("磁盘顺序写");
    let write = timed_shell(&target, &format!("dd if=/dev/zero of={file} bs=1048576 count={mb} conv=fsync 2>/dev/null"))?;
    done();
    note("磁盘顺序读");
    timed_shell(&target, "su 0 sh -c 'sync; echo 3 > /proc/sys/vm/drop_caches'")?;
    let read = timed_shell(&target, &format!("dd if={file} of=/dev/null bs=1048576 2>/dev/null"))?;
    done();

    // 零散的小读：每次都是一趟完整的「客户机 → 虚拟磁盘 → 中断回来」。同样的循环先在清过
    // 页缓存时跑一遍（每次真的读盘），再跑一遍（全在缓存里），差值就是读盘往返本身。
    note("磁盘随机读");
    const SMALL_READS: u32 = 100;
    let scattered = format!(
        "i=0; while [ $i -lt {SMALL_READS} ]; do dd if={file} of=/dev/null bs=4096 count=1 skip=$((i*{})) 2>/dev/null; i=$((i+1)); done",
        (mb << 20) / 4096 / SMALL_READS as u64
    );
    let _ = timed_shell(&target, "su 0 sh -c 'sync; echo 3 > /proc/sys/vm/drop_caches'");
    let small = match (try_timed_shell(&target, &scattered), try_timed_shell(&target, &scattered)) {
        (Some(cold), Some(warm)) => Some(((cold - warm) / SMALL_READS as f64).max(0.0)),
        _ => None,
    };
    done();
    // fsync：安卓的数据库每次提交都要做。同样的循环带和不带 fsync 各跑一遍，差值就是 fsync 本身。
    note("fsync");
    const SYNCS: u32 = 40;
    let loop_of = |conv: &str| format!("i=0; while [ $i -lt {SYNCS} ]; do dd if=/dev/zero of={file}.s bs=4096 count=1 {conv} 2>/dev/null; i=$((i+1)); done");
    let fsync = match (try_timed_shell(&target, &loop_of("conv=fsync")), try_timed_shell(&target, &loop_of(""))) {
        (Some(with), Some(without)) => Some(((with - without) / SYNCS as f64 * 1e3).max(0.0)),
        _ => None,
    };
    let _ = timed_shell(&target, &format!("rm -f {file}.s"));
    done();

    // adb 通道（vsock）：主机上不落盘，量的是通道本身。
    note("adb 取回");
    let adb = target.adb(Duration::from_secs(5))?;
    let started = Instant::now();
    let pulled = adb.pull(file, &mut std::io::sink())?;
    let pull = started.elapsed().as_secs_f64();
    done();
    note("adb 推送");
    let started = Instant::now();
    let pushed = adb.push(&mut std::io::repeat(0x5a).take(mb << 20), file, 0o644, 0)?;
    let push = started.elapsed().as_secs_f64();
    done();
    let _ = adb.shell(&format!("rm -f {file}"));

    let mibs = |bytes: u64, secs: f64| (bytes as f64 / 1048576.0) / secs;
    let result = json!({
        "idle_exits_per_sec": exits.round(),
        "screenshot_ms": (shot * 100.0).round() / 100.0,
        "touch_to_frame_ms": input.map(|v| (v * 10.0).round() / 10.0),
        "cpu_loop_ms": (cpu * 1e3).round(),
        "mem_first_touch_mib_s": memory.map(|(first, _)| first.round()),
        "mem_rewrite_mib_s": memory.map(|(_, second)| second.round()),
        "disk_random_read_us": small.map(|secs| (secs * 1e6).round()),
        "fsync_ms": fsync.map(|ms| (ms * 100.0).round() / 100.0),
        "disk_write_mib_s": mibs(mb << 20, write).round(),
        "disk_read_mib_s": mibs(mb << 20, read).round(),
        "adb_pull_mib_s": mibs(pulled, pull).round(),
        "adb_push_mib_s": mibs(pushed, push).round(),
        "size_mib": mb,
    });
    if args.json {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        println!("空闲陷出        每秒 {} 次", result["idle_exits_per_sec"]);
        println!("截图（取帧）    {} 毫秒", result["screenshot_ms"]);
        match input {
            Some(_) => println!("触摸到新画面    {} 毫秒", result["touch_to_frame_ms"]),
            None => println!("触摸到新画面    没量出来（触摸之后画面没有变化）"),
        }
        println!("CPU             {} 毫秒（shell 空循环 {LOOPS} 次）", result["cpu_loop_ms"]);
        match memory {
            Some(_) => println!(
                "内存写入        首次 {} MiB/s，再次 {} MiB/s（256 MiB）",
                result["mem_first_touch_mib_s"], result["mem_rewrite_mib_s"]
            ),
            None => println!("内存写入        没量出来"),
        }
        println!("磁盘顺序写      {} MiB/s（{mb} MiB，含 fsync）", result["disk_write_mib_s"]);
        println!("磁盘顺序读      {} MiB/s（清过页缓存）", result["disk_read_mib_s"]);
        match small {
            Some(_) => println!("磁盘随机读      每次 {} 微秒（读盘往返）", result["disk_random_read_us"]),
            None => println!("磁盘随机读      没量出来"),
        }
        match fsync {
            Some(_) => println!("fsync           每次 {} 毫秒", result["fsync_ms"]),
            None => println!("fsync           没量出来"),
        }
        println!("adb 取回        {} MiB/s", result["adb_pull_mib_s"]);
        println!("adb 推送        {} MiB/s", result["adb_push_mib_s"]);
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    #[test]
    fn median_of_an_odd_and_even_sample() {
        assert_eq!(super::median(&mut [3.0, 1.0, 2.0]), 2.0);
        assert_eq!(super::median(&mut [4.0, 1.0, 3.0, 2.0]), 3.0);
    }
}
