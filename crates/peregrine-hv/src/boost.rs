//! 性能保持：虚拟机忙的时候，不让主机的电源管理把芯片降到省电状态。
//!
//! Windows 的电源管理（默认的「平衡」）看到整机负载低就降频，核心也会进入深度休眠。虚拟机里的活是一串
//! 互相等待的短活：vCPU 等设备线程，设备线程等 vCPU，客户机里的线程互相唤醒。每一环都要等物理核醒过来、
//! 频率升上去。
//!
//! 在 Windows ARM64（LEXZEON，2026-12）上实测，主机上只要有一个最低优先级的线程一直在跑：
//! - 触摸到新画面从 23.5 毫秒降到 16 毫秒左右；
//! - 软件渲染的 GLES 帧率翻倍；
//! - 随机读盘从 214 微秒降到 126 微秒；
//! - 客户机里睡 100 微秒，实际从 447 微秒降到 167 微秒。
//!
//! 开 2 个和开 16 个效果一样，说明问题出在整颗芯片的性能状态，而不是某个核在休眠。开 16 个时首次开机反而
//! 慢了几倍：空转线程比空闲的核多，Windows 会给「饿着」的线程临时提权，反过来抢了 vCPU。macOS 上同样的做法
//! 量不出差别。
//!
//! 所以：虚拟机忙、而且插着电的时候，开一个最低优先级的空转线程；闲下来一会儿就停掉。判断忙不忙时，
//! 不把空转线程自己用掉的 CPU 算进去。用户一有输入（[`HostBoost::poke`]）就立刻开，不等负载统计：
//! 静置之后的第一下点击，正是最需要快的时候。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// 什么时候保持性能。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BoostMode {
    /// Windows 上：虚拟机忙、而且插着电时开。其他系统上不开（量不出好处）。
    #[default]
    Auto,
    /// 虚拟机忙时就开，不管用不用电池、什么系统。
    On,
    /// 不开。
    Off,
}

impl BoostMode {
    pub fn as_str(self) -> &'static str {
        match self {
            BoostMode::Auto => "auto",
            BoostMode::On => "on",
            BoostMode::Off => "off",
        }
    }
}

impl std::str::FromStr for BoostMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s.trim() {
            "auto" => Ok(BoostMode::Auto),
            "on" => Ok(BoostMode::On),
            "off" => Ok(BoostMode::Off),
            other => Err(format!("性能保持只能是 auto、on 或 off，不认识 {other:?}")),
        }
    }
}

/// 每隔多久看一次负载。Windows 上进程和线程的 CPU 时间按时钟中断（约 15.6 毫秒）记账，
/// 窗口太短的话误差会比门槛还大。
const SAMPLE: Duration = Duration::from_millis(250);
/// 本进程（不算空转线程）用的 CPU 超过这么多个核，就算虚拟机在忙。空闲的安卓远低于它；
/// 打开一个应用、滑一下屏幕都会远远超过它。
const BUSY_CORES: f64 = 0.25;
/// 闲下来这么久之后停掉空转线程：动画之间、点两下之间的短暂空闲不要来回开关。
const HOLD: Duration = Duration::from_secs(3);
/// 多久查一次是不是插着电。
const POWER_CHECK: Duration = Duration::from_secs(2);
/// `info` 里给多少个最近的负载样本（10 秒）。
const HISTORY: usize = 40;

/// 当前状态，给 `info` 看。
#[derive(Clone, Copy, Debug)]
pub struct BoostStatus {
    pub mode: BoostMode,
    /// 这台电脑上这个模式会不会开（比如 auto 在 macOS 上、或者在用电池时就不开）。
    pub allowed: bool,
    /// 空转线程现在是不是在跑。
    pub active: bool,
    /// 最近一次量到的负载：本进程用了几个核（不算空转线程）。
    pub load: f64,
    /// 一共开了多久。
    pub active_time: Duration,
    /// 开、停一共切换了多少次。
    pub switches: u64,
}

struct Shared {
    mode: BoostMode,
    stop: AtomicBool,
    allowed: AtomicBool,
    active: AtomicBool,
    /// 空转线程自己报的 CPU 时间（纳秒）。
    spinner_cpu: AtomicU64,
    /// 千分之一个核。
    load: AtomicU32,
    active_ns: AtomicU64,
    switches: AtomicU64,
    /// 最近的负载样本（千分之一个核），最新的在后面。
    history: Mutex<VecDeque<u32>>,
    /// 上次有输入的时刻：`epoch` 之后多少纳秒，0 表示还没有过。
    epoch: Instant,
    poked: AtomicU64,
    /// 空转线程停着时在这里等。
    gate: Mutex<()>,
    wake: Condvar,
}

/// 见模块说明。丢掉时停下所有线程。
pub struct HostBoost {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

impl HostBoost {
    pub fn start(mode: BoostMode) -> HostBoost {
        let shared = Arc::new(Shared {
            mode,
            stop: AtomicBool::new(false),
            allowed: AtomicBool::new(false),
            active: AtomicBool::new(false),
            spinner_cpu: AtomicU64::new(0),
            load: AtomicU32::new(0),
            active_ns: AtomicU64::new(0),
            switches: AtomicU64::new(0),
            history: Mutex::new(VecDeque::with_capacity(HISTORY)),
            epoch: Instant::now(),
            poked: AtomicU64::new(0),
            gate: Mutex::new(()),
            wake: Condvar::new(),
        });
        let mut boost = HostBoost { shared, threads: Vec::new() };
        let possible = match mode {
            BoostMode::Off => false,
            BoostMode::On => true,
            BoostMode::Auto => cfg!(windows),
        };
        if !possible {
            return boost;
        }
        let spinner = boost.shared.clone();
        let monitor = boost.shared.clone();
        let spawned =
            std::thread::Builder::new().name("host-boost-spin".into()).spawn(move || spin(&spinner)).and_then(|spin| {
                let watch =
                    std::thread::Builder::new().name("host-boost-watch".into()).spawn(move || watch(&monitor))?;
                Ok([spin, watch])
            });
        match spawned {
            Ok(threads) => boost.threads.extend(threads),
            Err(e) => log::warn!("性能保持没开起来：建线程失败：{e}"),
        }
        boost
    }

    pub fn status(&self) -> BoostStatus {
        let s = &self.shared;
        BoostStatus {
            mode: s.mode,
            allowed: s.allowed.load(Ordering::Relaxed),
            active: s.active.load(Ordering::Relaxed),
            load: s.load.load(Ordering::Relaxed) as f64 / 1000.0,
            active_time: Duration::from_nanos(s.active_ns.load(Ordering::Relaxed)),
            switches: s.switches.load(Ordering::Relaxed),
        }
    }

    /// 最近 10 秒的负载（几个核，不算空转线程），每 250 毫秒一个，最新的在后面。
    pub fn history(&self) -> Vec<f64> {
        self.shared.history.lock().unwrap().iter().map(|&m| m as f64 / 1000.0).collect()
    }

    /// 用户有输入了（点击、按键、控制通道注入）：马上要快，现在就开，不等下一次量负载。
    pub fn poke(&self) {
        let s = &self.shared;
        s.poked.store((s.epoch.elapsed().as_nanos() as u64).max(1), Ordering::Release);
        if s.allowed.load(Ordering::Relaxed) && !s.active.load(Ordering::Acquire) {
            set_active(s, true);
        }
    }
}

fn set_active(s: &Shared, on: bool) {
    let _gate = s.gate.lock().unwrap();
    if s.active.swap(on, Ordering::AcqRel) != on {
        s.switches.fetch_add(1, Ordering::Relaxed);
    }
    s.wake.notify_all();
}

impl Drop for HostBoost {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        {
            let _gate = self.shared.gate.lock().unwrap();
            self.shared.wake.notify_all();
        }
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

/// 空转线程：最低优先级，有别的线程要 CPU 时让出来。
fn spin(s: &Shared) {
    crate::lowest_priority_for_current_thread();
    let mut rounds = 0u32;
    loop {
        if s.stop.load(Ordering::Acquire) {
            return;
        }
        if !s.active.load(Ordering::Acquire) {
            s.spinner_cpu.store(thread_cpu_ns(), Ordering::Release);
            let gate = s.gate.lock().unwrap();
            // 醒来的条件在锁里再看一遍，免得错过 watch 刚发的通知。
            if !s.active.load(Ordering::Acquire) && !s.stop.load(Ordering::Acquire) {
                drop(s.wake.wait(gate).unwrap());
            }
            continue;
        }
        for _ in 0..4096 {
            std::hint::spin_loop();
        }
        rounds = rounds.wrapping_add(1);
        if rounds.is_multiple_of(64) {
            s.spinner_cpu.store(thread_cpu_ns(), Ordering::Release);
        }
    }
}

/// 看负载、决定开不开。
fn watch(s: &Shared) {
    let mut last_at = Instant::now();
    let mut last_cpu = process_cpu_ns();
    let mut last_spin = s.spinner_cpu.load(Ordering::Acquire);
    let mut last_busy: Option<Instant> = None;
    let mut power_at: Option<Instant> = None;
    let mut allowed = false;
    loop {
        {
            let gate = s.gate.lock().unwrap();
            if s.stop.load(Ordering::Acquire) {
                return;
            }
            drop(s.wake.wait_timeout(gate, SAMPLE).unwrap());
        }
        if s.stop.load(Ordering::Acquire) {
            return;
        }
        let now = Instant::now();
        let cpu = process_cpu_ns();
        let spin = s.spinner_cpu.load(Ordering::Acquire);
        let wall = now.duration_since(last_at).as_nanos().max(1) as f64;
        let busy = cpu.saturating_sub(last_cpu).saturating_sub(spin.saturating_sub(last_spin)) as f64;
        let load = busy / wall;
        if s.active.load(Ordering::Relaxed) {
            s.active_ns.fetch_add(wall as u64, Ordering::Relaxed);
        }
        (last_at, last_cpu, last_spin) = (now, cpu, spin);
        let milli = (load * 1000.0).round() as u32;
        s.load.store(milli, Ordering::Relaxed);
        {
            let mut history = s.history.lock().unwrap();
            if history.len() == HISTORY {
                history.pop_front();
            }
            history.push_back(milli);
        }

        if power_at.is_none_or(|at| now.duration_since(at) >= POWER_CHECK) {
            power_at = Some(now);
            allowed = match s.mode {
                BoostMode::Off => false,
                BoostMode::On => true,
                BoostMode::Auto => on_ac_power(),
            };
            s.allowed.store(allowed, Ordering::Relaxed);
        }
        if load >= BUSY_CORES {
            last_busy = Some(now);
        }
        let poked = s.poked.load(Ordering::Acquire);
        if poked != 0 {
            let at = s.epoch + Duration::from_nanos(poked);
            if last_busy.is_none_or(|busy| at > busy) {
                last_busy = Some(at);
            }
        }
        let want = allowed && last_busy.is_some_and(|at| now.saturating_duration_since(at) < HOLD);
        if want != s.active.load(Ordering::Relaxed) {
            log::debug!("性能保持：{}（负载 {load:.2} 个核）", if want { "开" } else { "停" });
            set_active(s, want);
        }
    }
}

/// 本进程用掉的 CPU 时间（所有线程，用户态加内核态），纳秒。
#[cfg(windows)]
fn process_cpu_ns() -> u64 {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY：四个输出参数都指向本地变量。
    unsafe { GetProcessTimes(GetCurrentProcess(), &mut created, &mut exited, &mut kernel, &mut user) };
    (filetime(kernel) + filetime(user)) * 100
}

/// 当前线程用掉的 CPU 时间，纳秒。
#[cfg(windows)]
fn thread_cpu_ns() -> u64 {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadTimes};
    let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY：同上。
    unsafe { GetThreadTimes(GetCurrentThread(), &mut created, &mut exited, &mut kernel, &mut user) };
    (filetime(kernel) + filetime(user)) * 100
}

#[cfg(windows)]
fn filetime(t: windows_sys::Win32::Foundation::FILETIME) -> u64 {
    ((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64
}

#[cfg(unix)]
fn clock_ns(clock: libc::clockid_t) -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY：ts 是本地变量。
    unsafe { libc::clock_gettime(clock, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

#[cfg(unix)]
fn process_cpu_ns() -> u64 {
    clock_ns(libc::CLOCK_PROCESS_CPUTIME_ID)
}

#[cfg(unix)]
fn thread_cpu_ns() -> u64 {
    clock_ns(libc::CLOCK_THREAD_CPUTIME_ID)
}

#[cfg(not(any(windows, unix)))]
fn process_cpu_ns() -> u64 {
    0
}

#[cfg(not(any(windows, unix)))]
fn thread_cpu_ns() -> u64 {
    0
}

/// 是不是插着电。不知道的时候（台式机常见）当作插着。
#[cfg(windows)]
fn on_ac_power() -> bool {
    use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    // SAFETY：全零是合法的 SYSTEM_POWER_STATUS。
    let mut status: SYSTEM_POWER_STATUS = unsafe { std::mem::zeroed() };
    if unsafe { GetSystemPowerStatus(&mut status) } == 0 {
        return true;
    }
    // 0 用电池，1 插着电，255 不知道。
    status.ACLineStatus != 0
}

#[cfg(not(windows))]
fn on_ac_power() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 负载是按整个进程量的：两个测试同时跑会把对方的线程（包括对方的空转线程）算成自己的负载。
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

    #[test]
    fn modes_parse_and_print() {
        for mode in [BoostMode::Auto, BoostMode::On, BoostMode::Off] {
            assert_eq!(mode.as_str().parse::<BoostMode>().unwrap(), mode);
        }
        assert!("fast".parse::<BoostMode>().is_err());
    }

    #[test]
    fn off_starts_nothing() {
        let boost = HostBoost::start(BoostMode::Off);
        assert!(boost.threads.is_empty());
        let status = boost.status();
        assert!(!status.allowed && !status.active);
    }

    #[test]
    fn turns_on_under_load_and_off_when_idle() {
        let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let boost = HostBoost::start(BoostMode::On);
        // 让本进程忙起来：两个核算满。
        let stop = Arc::new(AtomicBool::new(false));
        let workers: Vec<_> = (0..2)
            .map(|_| {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        std::hint::spin_loop();
                    }
                })
            })
            .collect();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !boost.status().active && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        let busy = boost.status();
        stop.store(true, Ordering::Relaxed);
        for w in workers {
            w.join().unwrap();
        }
        assert!(busy.active, "忙的时候要开：{busy:?}");
        assert!(busy.load >= BUSY_CORES, "负载不该把空转线程算进去，也不该漏掉忙的线程：{busy:?}");
        // 闲下来：HOLD 之后停掉，空转线程自己的 CPU 不能让它一直开着。
        let deadline = Instant::now() + HOLD + Duration::from_secs(3);
        while boost.status().active && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        let idle = boost.status();
        assert!(!idle.active, "闲下来要停：{idle:?}");
        assert!(idle.load < BUSY_CORES, "空转线程不该算进负载：{idle:?}");
        assert!(idle.active_time > Duration::ZERO);
        assert!(idle.switches >= 2);
        assert!(!boost.history().is_empty());
    }

    #[test]
    fn input_turns_it_on_at_once() {
        let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let boost = HostBoost::start(BoostMode::On);
        // 等 watch 第一次看过电源（之前不知道允不允许）。
        let deadline = Instant::now() + Duration::from_secs(2);
        while !boost.status().allowed && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        boost.poke();
        assert!(boost.status().active, "有输入要马上开");
        // 之后没有输入、也不忙：HOLD 之后停。
        let deadline = Instant::now() + HOLD + Duration::from_secs(3);
        while boost.status().active && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(!boost.status().active);
    }
}
