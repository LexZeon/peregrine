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
    /// 测试期间在主机上开这么多个最低优先级的空转线程，让闲着的核不进深度休眠（对照试验用）
    #[arg(long, default_value_t = 0, hide = true)]
    host_spin: usize,
}

/// `--host-spin`：测试期间在主机上空转的线程，丢掉时停下。
///
/// 广播刷 TLB、清指令缓存要等所有物理核应答。主机核闲着时会进深度休眠，应答可能因此变慢；
/// 让它们空转（最低优先级，不和 vCPU 抢）对照一下就知道是不是这样。
struct HostSpin {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl HostSpin {
    fn start(count: usize) -> HostSpin {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let threads = (0..count)
            .map(|_| {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    peregrine_hv::lowest_priority_for_current_thread();
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        std::hint::spin_loop();
                    }
                })
            })
            .collect();
        HostSpin { stop, threads }
    }
}

impl Drop for HostSpin {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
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

/// 主机自己跑一段固定的纯计算要多少毫秒（不经过虚拟机）。
///
/// 用来对照：客户机里的 CPU 项慢，是这台电脑此刻本来就慢（省电模式、被排到能效核），
/// 还是虚拟化这一层拖慢的。
fn host_cpu_ms() -> f64 {
    let started = Instant::now();
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    for _ in 0..300_000_000u32 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
    }
    std::hint::black_box(x);
    started.elapsed().as_secs_f64() * 1e3
}

/// 在 512 MiB 里做 2000 万次互相依赖的随机读，每次多少纳秒。和客户机里的 guest-probe 是同一段代码：
/// 每次都缺 TLB 和缓存，量的是地址翻译和内存延迟。
fn host_chase_ns() -> f64 {
    const BYTES: usize = 512 << 20;
    const STEPS: u64 = 20_000_000;
    let n = BYTES / 8;
    let buf: Vec<u64> = (0..n as u64).map(|i| i.wrapping_mul(0x9E37_79B9_7F4A_7C15)).collect();
    let mut v = 1u64;
    let started = Instant::now();
    for _ in 0..STEPS {
        v ^= buf[(v % n as u64) as usize];
        v ^= v << 13;
        v ^= v >> 7;
        v ^= v << 17;
    }
    std::hint::black_box(v);
    started.elapsed().as_secs_f64() * 1e9 / STEPS as f64
}

/// 客户机里跑 tools/guest-probe：和主机相同的两段代码（纯计算、随机访存），再加进出内核一次、
/// 跨核唤醒一来一回的代价。返回它输出的那个 JSON 对象。
fn guest_probe(target: &Target) -> Result<Value> {
    const PROBE: &[u8] = include_bytes!("../../../tools/guest-probe/guest-probe");
    const PATH: &str = "/data/local/tmp/peregrine-guest-probe";
    let adb = target.adb(Duration::from_secs(5))?;
    adb.push(&mut &PROBE[..], PATH, 0o755, 0)?;
    let output = adb.shell(PATH)?;
    let _ = adb.shell(&format!("rm -f {PATH}"));
    let text = output.stdout_text();
    let value: Value = serde_json::from_str(text.trim()).with_context(|| format!("guest-probe 的输出看不懂：{text}"))?;
    if ["compute_ms", "chase_ns", "syscall_ns", "pingpong_ns"].iter().any(|key| value[*key].as_f64().is_none()) {
        bail!("guest-probe 的输出缺项：{text}");
    }
    Ok(value)
}

/// 安卓里的 GLES 吞吐（tools/guest-glbench）：1080p 离屏，每帧 8 层混合的填充率、每像素 64 次迭代的着色器。
/// 软件渲染和显卡渲染差几十倍，用它看渲染到底落在哪。返回（GL_RENDERER，填充帧率，着色器帧率）。
fn guest_gl(target: &Target) -> Result<(String, f64, f64)> {
    const GLBENCH: &[u8] = include_bytes!("../../../tools/guest-glbench/glbench");
    const PATH: &str = "/data/local/tmp/peregrine-glbench";
    let adb = target.adb(Duration::from_secs(5))?;
    adb.push(&mut &GLBENCH[..], PATH, 0o755, 0)?;
    let output = adb.shell(&format!("{PATH} 1920 1080 2"))?;
    let _ = adb.shell(&format!("rm -f {PATH}"));
    let text = output.stdout_text();
    let renderer = text.lines().find_map(|l| l.strip_prefix("GL_RENDERER: ")).unwrap_or("?").trim().to_string();
    let field = |key: &str| {
        text.lines()
            .filter_map(|l| l.strip_prefix("RESULT "))
            .flat_map(str::split_whitespace)
            .find_map(|kv| kv.strip_prefix(key)?.strip_prefix('=')?.parse::<f64>().ok())
    };
    match (field("fill_fps"), field("alu_fps")) {
        (Some(fill), Some(alu)) => Ok((renderer, fill, alu)),
        _ => bail!("guest-glbench 的输出看不懂：{}", text.trim()),
    }
}

/// 主机自己按 4 KiB 随机读一个刚写过（在系统缓存里）的文件，每次多少微秒。
///
/// 虚拟磁盘的每次读最后都落到这样一次读上；用来对照磁盘随机读里「主机读文件」那一段。
fn host_file_read_us() -> Result<f64> {
    const SIZE: usize = 64 << 20;
    const BLOCK: usize = 4096;
    const READS: usize = 4000;
    let path = std::env::temp_dir().join(format!("peregrine-bench-{}.bin", std::process::id()));
    let result = (|| -> Result<f64> {
        let data: Vec<u8> = (0..SIZE).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &data)?;
        let file = std::fs::File::open(&path)?;
        let mut buf = vec![0u8; BLOCK];
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        let started = Instant::now();
        for _ in 0..READS {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let offset = (x as usize % (SIZE / BLOCK) * BLOCK) as u64;
            #[cfg(unix)]
            std::os::unix::fs::FileExt::read_exact_at(&file, &mut buf, offset)?;
            #[cfg(windows)]
            {
                let n = std::os::windows::fs::FileExt::seek_read(&file, &mut buf, offset)?;
                anyhow::ensure!(n == BLOCK, "读短了");
            }
        }
        Ok(started.elapsed().as_secs_f64() * 1e6 / READS as f64)
    })();
    let _ = std::fs::remove_file(&path);
    result
}

/// 在真的系统镜像（默认镜像目录里的 super.img，几 GB）里随机读 128 KiB，每次多少微秒。
/// 同一组偏移先读一遍不计时，保证都在系统的文件缓存里。开机时客户机读系统分区就是这个样子：
/// 大文件、随机、块不小。Windows ARM64 上实测 28 微秒（Mac 9 微秒）；整个文件映射后再拷反而
/// 更慢（39 微秒，先预取 44 微秒），所以磁盘后端还是读文件。
fn host_image_read_us() -> Result<ImageRead> {
    const BLOCK: usize = 128 << 10;
    const READS: usize = 1000;
    const THREADS: usize = 4;
    let path = peregrine_runtime::paths::default_image_dir().context("找不到主目录")?.join("super.img");
    let open = || std::fs::File::open(&path).with_context(|| format!("打不开 {}", path.display()));
    let file = open()?;
    let len = file.metadata()?.len() as usize;
    anyhow::ensure!(len > BLOCK * 16, "{} 太小", path.display());
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    let offsets: Vec<usize> = (0..READS)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as usize % (len / BLOCK - 1) * BLOCK
        })
        .collect();
    // 依次读完 `offsets`，返回平均每次的微秒数。
    let read_all = |file: &std::fs::File, offsets: &[usize]| -> Result<f64> {
        let mut buf = vec![0u8; BLOCK];
        let started = Instant::now();
        for &offset in offsets {
            read_exact_at(file, &mut buf, offset as u64)?;
        }
        Ok(started.elapsed().as_secs_f64() * 1e6 / offsets.len() as f64)
    };
    read_all(&file, &offsets)?; // 先读一遍，确保都在系统缓存里
    let single = read_all(&file, &offsets)?;
    // 几个线程同时读（像磁盘的几个队列那样）：共用一个句柄，或者各自打开。
    let parallel = |separate: bool| -> Result<f64> {
        let per_thread = std::thread::scope(|s| {
            let workers: Vec<_> = offsets
                .chunks(READS / THREADS)
                .map(|chunk| {
                    s.spawn(|| -> Result<f64> {
                        let own;
                        let file = if separate {
                            own = open()?;
                            &own
                        } else {
                            &file
                        };
                        read_all(file, chunk)
                    })
                })
                .collect();
            workers.into_iter().map(|w| w.join().expect("读盘线程崩了")).collect::<Result<Vec<f64>>>()
        })?;
        Ok(per_thread.iter().sum::<f64>() / per_thread.len() as f64)
    };
    Ok(ImageRead { single, shared: parallel(false)?, separate: parallel(true)? })
}

/// 在 super.img 里随机读 128 KiB，每次的微秒数。
struct ImageRead {
    single: f64,
    /// 4 个线程同时读，共用一个句柄。
    shared: f64,
    /// 4 个线程同时读，各自打开文件。
    separate: f64,
}

fn read_exact_at(file: &std::fs::File, buf: &mut [u8], offset: u64) -> Result<()> {
    #[cfg(unix)]
    std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)?;
    #[cfg(windows)]
    {
        let mut done = 0;
        while done < buf.len() {
            let n = std::os::windows::fs::FileExt::seek_read(file, &mut buf[done..], offset + done as u64)?;
            anyhow::ensure!(n > 0, "读短了");
            done += n;
        }
    }
    Ok(())
}

/// 客户机里所有虚拟磁盘累计的（读完成次数，读花的毫秒），来自 /proc/diskstats。
fn guest_disk_reads(target: &Target) -> Option<(u64, u64)> {
    let adb = target.adb(Duration::from_secs(5)).ok()?;
    let text = adb.shell("cat /proc/diskstats").ok()?.stdout_text();
    let mut total = (0, 0);
    for line in text.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        // 只算整块盘（vda、vdb……），不算分区（vda1……），免得重复。
        if fields.len() > 6 && fields[2].starts_with("vd") && !fields[2].ends_with(|c: char| c.is_ascii_digit()) {
            total.0 += fields[3].parse::<u64>().ok()?;
            total.1 += fields[6].parse::<u64>().ok()?;
        }
    }
    Some(total)
}

/// 把一段时间里的读盘拆开：客户机看到每次多久，其中主机读文件、叫醒工作线程、发中断各多久（微秒）。
fn disk_breakdown(before: &Value, after: &Value, guest: Option<((u64, u64), (u64, u64))>) -> Value {
    let delta = |key: &str| after[key].as_u64().unwrap_or(0).saturating_sub(before[key].as_u64().unwrap_or(0)) as f64;
    let per = |nanos: f64, count: f64| if count > 0.0 { Some((nanos / count / 100.0).round() / 10.0) } else { None };
    let guest_us = guest.and_then(|((reads0, ms0), (reads1, ms1))| {
        let reads = reads1.saturating_sub(reads0);
        (reads > 0).then(|| ((ms1.saturating_sub(ms0)) as f64 * 1000.0 / reads as f64).round())
    });
    json!({
        "requests": delta("requests"),
        "guest_us": guest_us,
        "host_io_us": per(delta("io_ns"), delta("requests")),
        "wake_us": per(delta("wake_ns"), delta("wakeups")),
        "wakeups": delta("wakeups"),
        "irq_us": per(delta("irq_ns"), delta("irqs")),
    })
}

/// 一次陷出（客户机访问虚拟设备的寄存器）从发生到回到客户机要多久。
///
/// 做法：在安卓里反复读一个 PCI 设备的配置空间，每读一次就是一次陷出；同样的循环读一个普通
/// 文件作对照，两者的时间差除以这段时间里的陷出次数就是往返一次的时间。返回（往返微秒，
/// 其中 VMM 处理占的微秒）；后者是我们自己的代码花的，剩下的是 hypervisor 的。
fn exit_round_trip(target: &Target, control: &mut Client) -> Result<(f64, f64)> {
    const READS: u32 = 10_000;
    let loop_of = |file: &str| format!("i=0; while [ $i -lt {READS} ]; do read -n 4 x < {file}; i=$((i+1)); done");
    let counters = |control: &mut Client| -> Result<(u64, u64)> {
        let info = info(control)?;
        Ok((info["exits"].as_u64().context("没有陷出次数")?, info["handler_ns"].as_u64().unwrap_or(0)))
    };
    let baseline = timed_shell(target, &loop_of("/proc/version"))?;
    let (exits_before, handler_before) = counters(control)?;
    let trapping = timed_shell(target, &loop_of("/sys/bus/pci/devices/0000:00:01.0/config"))?;
    let (exits_after, handler_after) = counters(control)?;
    let exits = exits_after - exits_before;
    if exits < READS as u64 / 2 {
        bail!("读配置空间只引起了 {exits} 次陷出，量不出来");
    }
    let round_trip = (trapping - baseline).max(0.0) * 1e6 / exits as f64;
    let handling = (handler_after - handler_before) as f64 / 1e3 / exits as f64;
    Ok((round_trip, handling))
}

pub fn run(target: Target, args: BenchArgs) -> Result<i32> {
    if !matches!(ctl::state(&target), ctl::State::Booted | ctl::State::Ready) {
        bail!("安卓还没启动完。先 peregrine boot --quiet --no-serial-logcat，再 peregrine wait-boot。");
    }
    let mut control = target.control()?;
    let mb = args.size_mb.max(16);
    let quiet = args.json;
    let _spin = (args.host_spin > 0).then(|| {
        if !quiet {
            eprintln!("测试期间主机上开着 {} 个最低优先级的空转线程", args.host_spin);
        }
        HostSpin::start(args.host_spin)
    });
    // 每一项单独量：一项失败（比如安卓那头的某条命令不认）只是这一项没有结果，不影响别的。
    fn step<T>(quiet: bool, name: &str, measure: impl FnOnce() -> Result<T>) -> Option<T> {
        if !quiet {
            eprint!("{name}…");
            let _ = std::io::stderr().flush();
        }
        match measure() {
            Ok(value) => {
                if !quiet {
                    eprintln!(" 好了");
                }
                Some(value)
            }
            Err(e) => {
                eprintln!(" 没量出来：{e:#}");
                None
            }
        }
    }

    // 主机：同一段计算跑两遍，第二遍之前先声明「要速度不要省电」（只有 Windows 上有区别）。
    let host = step(quiet, "主机单线程", || {
        let before = host_cpu_ms();
        peregrine_hv::prefer_performance();
        Ok((before, host_cpu_ms()))
    });
    let host_read = step(quiet, "主机读文件", host_file_read_us);
    let image_read = step(quiet, "主机读系统镜像", host_image_read_us);
    let host_chase = step(quiet, "主机随机访存", || Ok(host_chase_ns()));
    let probe = step(quiet, "客户机同一段代码", || guest_probe(&target));

    // CPU：纯计算，不碰设备。同一台电脑上它应该和原生差不多；慢了说明指令在被拦截。
    const LOOPS: u32 = 200_000;
    let cpu = step(quiet, "CPU", || timed_shell(&target, &format!("i=0; while [ $i -lt {LOOPS} ]; do i=$((i+1)); done")));
    let trap = step(quiet, "陷出往返", || exit_round_trip(&target, &mut control));
    let memory = step(quiet, "内存", || memory_touch(&target, 256).context("没能挂上内存文件系统"));
    let exits = step(quiet, "空闲陷出（静置 10 秒）", || idle_exits(&mut control, Duration::from_secs(10)));
    let shot = step(quiet, "截图", || screenshot_ms(&mut control));
    let input = step(quiet, "触摸到画面", || touch_to_frame_ms(&target, &mut control)).flatten();
    let gpu_mode = info(&mut control).ok().and_then(|v| v["gpu"].as_str().map(str::to_string));
    let gl = step(quiet, "GLES 渲染", || guest_gl(&target));

    // 磁盘：写完要落盘（fsync）才算；读之前清掉安卓的页缓存，读的才是虚拟磁盘。
    let file = "/data/local/tmp/peregrine-bench.bin";
    let drop_caches = "su 0 sh -c 'sync; echo 3 > /proc/sys/vm/drop_caches'";
    let write = step(quiet, "磁盘顺序写", || {
        timed_shell(&target, &format!("dd if=/dev/zero of={file} bs=1048576 count={mb} conv=fsync 2>/dev/null"))
    });
    let read = step(quiet, "磁盘顺序读", || {
        timed_shell(&target, drop_caches)?;
        timed_shell(&target, &format!("dd if={file} of=/dev/null bs=1048576 2>/dev/null"))
    });
    // 零散的小读：清掉客户机的页缓存后，每次都是一趟完整的「客户机 → 虚拟磁盘 → 中断回来」。
    // 客户机内核自己记着每次读盘花了多久（/proc/diskstats），这是主要的数；同时用主机这边的
    // 计时把它拆开。拿不到客户机的数时，退回到「清缓存跑一遍减去不清缓存跑一遍」的估算。
    const SMALL_READS: u32 = 100;
    let small = step(quiet, "磁盘随机读", || {
        let scattered = format!(
            "i=0; while [ $i -lt {SMALL_READS} ]; do dd if={file} of=/dev/null bs=4096 count=1 skip=$((i*{})) 2>/dev/null; i=$((i+1)); done",
            (mb << 20) / 4096 / SMALL_READS as u64
        );
        timed_shell(&target, drop_caches)?;
        let guest_before = guest_disk_reads(&target);
        let host_before = info(&mut control)?["blk"].clone();
        let cold = timed_shell(&target, &scattered)?;
        let host_after = info(&mut control)?["blk"].clone();
        let guest_after = guest_disk_reads(&target);
        let warm = timed_shell(&target, &scattered)?;
        let breakdown = disk_breakdown(&host_before, &host_after, guest_before.zip(guest_after));
        let estimate = ((cold - warm) / SMALL_READS as f64).max(0.0);
        let per_read = breakdown["guest_us"].as_f64().map_or(estimate, |us| us / 1e6);
        Ok((per_read, breakdown))
    });
    // fsync：安卓的数据库每次提交都要做。同样的循环带和不带 fsync 各跑一遍，差值就是 fsync 本身。
    const SYNCS: u32 = 40;
    let fsync = step(quiet, "fsync", || {
        let loop_of = |conv: &str| {
            format!("i=0; while [ $i -lt {SYNCS} ]; do dd if=/dev/zero of={file}.s bs=4096 count=1 {conv} 2>/dev/null; i=$((i+1)); done")
        };
        let host_before = info(&mut control)?["blk"].clone();
        let with = timed_shell(&target, &loop_of("conv=fsync"))?;
        let host_after = info(&mut control)?["blk"].clone();
        let without = timed_shell(&target, &loop_of(""))?;
        let _ = timed_shell(&target, &format!("rm -f {file}.s"));
        // 这段时间里主机上每个 FLUSH、每个写请求各花多久：客户机的一次 fsync 通常是几个写加一两个 FLUSH。
        let delta = |key: &str| {
            host_after[key].as_u64().unwrap_or(0).saturating_sub(host_before[key].as_u64().unwrap_or(0)) as f64
        };
        let per = |nanos: &str, count: &str| {
            let n = delta(count);
            (n > 0.0).then(|| (delta(nanos) / n / 100.0).round() / 10.0)
        };
        let breakdown = json!({
            "flushes": delta("flushes"),
            "host_flush_us": per("flush_ns", "flushes"),
            "writes": delta("writes"),
            "host_write_us": per("write_ns", "writes"),
        });
        Ok((((with - without) / SYNCS as f64 * 1e3).max(0.0), breakdown))
    });

    // adb 通道（vsock）：主机上不落盘，量的是通道本身。
    let pull = step(quiet, "adb 取回", || {
        let adb = target.adb(Duration::from_secs(5))?;
        let started = Instant::now();
        let bytes = adb.pull(file, &mut std::io::sink())?;
        Ok(bytes as f64 / 1048576.0 / started.elapsed().as_secs_f64())
    });
    let push = step(quiet, "adb 推送", || {
        let adb = target.adb(Duration::from_secs(5))?;
        let started = Instant::now();
        let bytes = adb.push(&mut std::io::repeat(0x5a).take(mb << 20), file, 0o644, 0)?;
        Ok(bytes as f64 / 1048576.0 / started.elapsed().as_secs_f64())
    });
    let _ = timed_shell(&target, &format!("rm -f {file}"));

    let round = |value: f64, digits: i32| (value * 10f64.powi(digits)).round() / 10f64.powi(digits);
    let per_sec = |secs: f64| round(mb as f64 / secs, 0);
    let result = json!({
        "host_cpu_ms": host.map(|(before, _)| round(before, 0)),
        "host_cpu_ms_high_qos": host.map(|(_, after)| round(after, 0)),
        "host_file_read_us": host_read.map(|us| round(us, 1)),
        "host_image_read_us": image_read.as_ref().map(|r| round(r.single, 1)),
        "host_image_read_4t_shared_us": image_read.as_ref().map(|r| round(r.shared, 1)),
        "host_image_read_4t_separate_us": image_read.as_ref().map(|r| round(r.separate, 1)),
        "host_chase_ns": host_chase.map(|ns| round(ns, 0)),
        "guest_compute_ms": probe.as_ref().map(|p| p["compute_ms"].clone()),
        "guest_chase_ns": probe.as_ref().map(|p| p["chase_ns"].clone()),
        "guest_syscall_ns": probe.as_ref().map(|p| p["syscall_ns"].clone()),
        "guest_fault_ns": probe.as_ref().map(|p| p["fault_ns"].clone()),
        "guest_refault_ns": probe.as_ref().map(|p| p["refault_ns"].clone()),
        "guest_pingpong_us": probe.as_ref().and_then(|p| p["pingpong_ns"].as_f64()).map(|ns| round(ns / 1e3, 1)),
        "guest_cntvct_ns": probe.as_ref().map(|p| p["cntvct_ns"].clone()),
        "guest_wfe_ns": probe.as_ref().map(|p| p["wfe_ns"].clone()),
        "guest_dc_cvau_ns": probe.as_ref().map(|p| p["dc_ns"].clone()),
        "guest_ic_ivau_ns": probe.as_ref().map(|p| p["ic_ns"].clone()),
        "guest_dc_civac_ns": probe.as_ref().map(|p| p["civac_ns"].clone()),
        "guest_ic_page_ns": probe.as_ref().map(|p| p["icpage_ns"].clone()),
        "guest_read_map_fault_ns": probe.as_ref().map(|p| p["rfault_ns"].clone()),
        "guest_exec_map_fault_ns": probe.as_ref().map(|p| p["xfault_ns"].clone()),
        "guest_exec_map_refault_ns": probe.as_ref().map(|p| p["xrefault_ns"].clone()),
        "guest_sleep_1ms_us": probe.as_ref().map(|p| p["sleep1ms_us"].clone()),
        "guest_sleep_100us_us": probe.as_ref().map(|p| p["sleep100us_us"].clone()),
        "guest_wfe_wake_ns": probe.as_ref().map(|p| p["wfewake_ns"].clone()),
        "guest_mprotect_ns": probe.as_ref().map(|p| p["mprot_ns"].clone()),
        "guest_mprotect_unmapped_ns": probe.as_ref().map(|p| p["mprot_empty_ns"].clone()),
        "cpu_loop_ms": cpu.map(|secs| round(secs * 1e3, 0)),
        "exit_round_trip_us": trap.map(|(total, _)| round(total, 1)),
        "exit_vmm_us": trap.map(|(_, vmm)| round(vmm, 1)),
        "mem_first_touch_mib_s": memory.map(|(first, _)| round(first, 0)),
        "mem_rewrite_mib_s": memory.map(|(_, second)| round(second, 0)),
        "idle_exits_per_sec": exits.map(|v| round(v, 0)),
        "screenshot_ms": shot.map(|v| round(v, 2)),
        "touch_to_frame_ms": input.map(|v| round(v, 1)),
        "gpu": gpu_mode,
        "gl_renderer": gl.as_ref().map(|(r, _, _)| r.clone()),
        "gl_fill_fps": gl.as_ref().map(|(_, fill, _)| round(*fill, 0)),
        "gl_shader_fps": gl.as_ref().map(|(_, _, alu)| round(*alu, 0)),
        "disk_write_mib_s": write.map(per_sec),
        "disk_read_mib_s": read.map(per_sec),
        "disk_random_read_us": small.as_ref().map(|(secs, _)| round(secs * 1e6, 0)),
        "disk_random_read_breakdown": small.as_ref().map(|(_, breakdown)| breakdown.clone()),
        "fsync_ms": fsync.as_ref().map(|(ms, _)| round(*ms, 2)),
        "fsync_breakdown": fsync.as_ref().map(|(_, breakdown)| breakdown.clone()),
        "adb_pull_mib_s": pull.map(|v| round(v, 0)),
        "adb_push_mib_s": push.map(|v| round(v, 0)),
        "size_mib": mb,
    });
    if args.json {
        println!("{}", serde_json::to_string_pretty(&result)?);
        return Ok(0);
    }
    let show = |key: &str| match &result[key] {
        Value::Null => "没量出来".to_string(),
        value => value.to_string(),
    };
    println!(
        "主机单线程      {} 毫秒；声明要速度之后 {} 毫秒（同一段纯计算，不经过虚拟机）",
        show("host_cpu_ms"),
        show("host_cpu_ms_high_qos")
    );
    println!(
        "同一段计算      客户机里 {} 毫秒（主机上是上面那个「声明要速度之后」）",
        show("guest_compute_ms")
    );
    println!(
        "随机访存        主机 {} 纳秒，客户机里 {} 纳秒（512 MiB 里依次随机读，量地址翻译和内存延迟）",
        show("host_chase_ns"),
        show("guest_chase_ns")
    );
    println!("系统调用        客户机里每次 {} 纳秒（进出客户机内核一次）", show("guest_syscall_ns"));
    println!(
        "客户机缺页      每页 {} 纳秒；同样的页再来一遍 {} 纳秒（差值是 hypervisor 那层补映射）",
        show("guest_fault_ns"),
        show("guest_refault_ns")
    );
    println!("跨核唤醒        客户机里一来一回 {} 微秒（两个核之间用管道传一个字节）", show("guest_pingpong_us"));
    println!(
        "特殊指令        客户机里读计数器每次 {} 纳秒，sevl+wfe 每次 {} 纳秒（被 hypervisor 拦截的话是微秒级）",
        show("guest_cntvct_ns"),
        show("guest_wfe_ns")
    );
    println!(
        "清缓存          客户机里 dc cvau 每次 {} 纳秒，ic ivau {} 纳秒，dc civac {} 纳秒（内核改写自己的代码时每处都要；被拦截的话是微秒级）",
        show("guest_dc_cvau_ns"),
        show("guest_ic_ivau_ns"),
        show("guest_dc_civac_ns")
    );
    println!(
        "执行页          像内核那样清一页指令缓存 {} 纳秒；新文件页第一次按可执行映射每页 {} 纳秒（再映射一次 {}，只读映射 {}）",
        show("guest_ic_page_ns"),
        show("guest_exec_map_fault_ns"),
        show("guest_exec_map_refault_ns"),
        show("guest_read_map_fault_ns")
    );
    println!(
        "定时与唤醒      客户机里睡 1 毫秒实际 {} 微秒、睡 100 微秒实际 {} 微秒；用 wfe 等另一个核改内存，每次 {} 纳秒醒",
        show("guest_sleep_1ms_us"),
        show("guest_sleep_100us_us"),
        show("guest_wfe_wake_ns")
    );
    println!(
        "刷 TLB          客户机里对有映射的一页 mprotect 每次 {} 纳秒，没映射的一页 {} 纳秒（差值是一次广播刷 TLB）",
        show("guest_mprotect_ns"),
        show("guest_mprotect_unmapped_ns")
    );
    println!("主机读文件      每次 {} 微秒（4 KiB 随机读，文件在系统缓存里）", show("host_file_read_us"));
    println!("主机读系统镜像  每次 {} 微秒（super.img 里随机读 128 KiB，在系统缓存里）", show("host_image_read_us"));
    println!(
        "主机并发读镜像  4 个线程同时读：共用一个句柄每次 {} 微秒，各开各的句柄 {} 微秒",
        show("host_image_read_4t_shared_us"),
        show("host_image_read_4t_separate_us")
    );
    println!("CPU             {} 毫秒（shell 空循环 {LOOPS} 次）", show("cpu_loop_ms"));
    println!("陷出往返        {} 微秒（其中 VMM 处理 {} 微秒）", show("exit_round_trip_us"), show("exit_vmm_us"));
    println!("内存写入        首次 {} MiB/s，再次 {} MiB/s（256 MiB）", show("mem_first_touch_mib_s"), show("mem_rewrite_mib_s"));
    println!("空闲陷出        每秒 {} 次", show("idle_exits_per_sec"));
    println!("截图（取帧）    {} 毫秒", show("screenshot_ms"));
    println!("触摸到新画面    {} 毫秒", show("touch_to_frame_ms"));
    println!(
        "GLES 渲染       1080p 填充（每帧 8 层混合）{} 帧/秒，着色器（每像素 64 次迭代）{} 帧/秒；渲染方式 {}，{}",
        show("gl_fill_fps"),
        show("gl_shader_fps"),
        result["gpu"].as_str().unwrap_or("?"),
        result["gl_renderer"].as_str().unwrap_or("")
    );
    println!("磁盘顺序写      {} MiB/s（{mb} MiB，含 fsync）", show("disk_write_mib_s"));
    println!("磁盘顺序读      {} MiB/s（清过页缓存）", show("disk_read_mib_s"));
    println!("磁盘随机读      每次 {} 微秒（客户机里看到的一次读盘）", show("disk_random_read_us"));
    if let Some(b) = result["disk_random_read_breakdown"].as_object() {
        let field = |key: &str| match &b[key] {
            Value::Null => "?".to_string(),
            value => value.to_string(),
        };
        println!(
            "                其中主机读文件 {} 微秒、叫醒工作线程 {}（{} 次）、发中断 {}（{} 个请求）",
            field("host_io_us"),
            field("wake_us"),
            field("wakeups"),
            field("irq_us"),
            field("requests")
        );
    }
    println!("fsync           每次 {} 毫秒", show("fsync_ms"));
    if let Some(b) = result["fsync_breakdown"].as_object() {
        let field = |key: &str| match &b[key] {
            Value::Null => "?".to_string(),
            value => value.to_string(),
        };
        println!(
            "                其中主机 FLUSH 每个 {} 微秒（{} 个）、写请求每个 {} 微秒（{} 个）",
            field("host_flush_us"),
            field("flushes"),
            field("host_write_us"),
            field("writes")
        );
    }
    println!("adb 取回        {} MiB/s", show("adb_pull_mib_s"));
    println!("adb 推送        {} MiB/s", show("adb_push_mib_s"));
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
