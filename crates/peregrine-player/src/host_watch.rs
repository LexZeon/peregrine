//! 盯着电脑自己：内存紧张、开始换页时记进 `player.log`，显卡驱动层（MoltenVK）打到标准错误的警告也收进去。
//!
//! 用户说游戏卡、画面闪黑时先看日志里有没有对得上时间的记录。安卓用过又释放的内存不会还给电脑，显卡用的也是
//! 同一块内存：安卓内存给大了，玩一会儿电脑就开始压缩、换页（实测 32 GB 的 Mac 给安卓 24 GB，绝区零进游戏世界
//! 一分钟内交换区涨到 4 GB）。MoltenVK 的报错直接写标准错误，双击打开的播放器没有终端，不收就丢了。

/// 开始盯：安卓内存超过电脑内存的一半时先记一条警告，之后每 2 秒看一次电脑的内存。
#[cfg(target_os = "macos")]
pub fn start(guest_mb: u64) {
    let host_mb = crate::screen::host_memory_mb();
    let limit = crate::settings::memory_limit_mb(host_mb);
    if guest_mb > limit {
        log::warn!(
            "安卓内存 {} GB 超过这台电脑内存（{} GB）的一半：玩一会儿电脑就会不够用，游戏会卡、画面会闪黑。\
             建议在启动器里改成 8 GB（最多 {} GB）",
            guest_mb / 1024,
            host_mb.unwrap_or(0) / 1024,
            limit / 1024
        );
    }
    let spawned = std::thread::Builder::new().name("host-memory".into()).spawn(mac::watch);
    if let Err(e) = spawned {
        log::warn!("盯电脑内存的线程起不来：{e}");
    }
}

#[cfg(not(target_os = "macos"))]
pub fn start(_guest_mb: u64) {}

#[cfg(target_os = "macos")]
mod mac {
    use std::ffi::{c_char, c_int, c_void};
    use std::time::Duration;

    extern "C" {
        fn sysctlbyname(
            name: *const c_char,
            oldp: *mut c_void,
            oldlenp: *mut usize,
            newp: *mut c_void,
            newlen: usize,
        ) -> c_int;
        fn proc_pid_rusage(pid: c_int, flavor: c_int, buffer: *mut c_void) -> c_int;
        fn getpid() -> c_int;
    }

    /// `kern.memorystatus_level`：系统估计的可用内存占总内存的百分比。平时四五十到七八十，
    /// 实测降到 40 以下时压缩器已经很满，30 出头开始换页。
    fn free_percent() -> Option<u32> {
        let mut value: c_int = 0;
        let mut len = size_of::<c_int>();
        // SAFETY：这个 sysctl 是 32 位整数，缓冲区大小如实给出。
        let status = unsafe {
            sysctlbyname(c"kern.memorystatus_level".as_ptr(), (&raw mut value).cast(), &mut len, std::ptr::null_mut(), 0)
        };
        (status == 0).then_some(value as u32)
    }

    /// 交换区已用多少 MiB（`vm.swapusage`）。
    fn swap_used_mb() -> Option<u64> {
        // struct xsw_usage { u64 total, avail, used; u32 pagesize; bool encrypted; }
        #[repr(C)]
        struct XswUsage {
            total: u64,
            avail: u64,
            used: u64,
            pagesize: u32,
            encrypted: u8,
        }
        let mut usage = XswUsage { total: 0, avail: 0, used: 0, pagesize: 0, encrypted: 0 };
        let mut len = size_of::<XswUsage>();
        // SAFETY：缓冲区按 xsw_usage 的布局给出，大小如实。
        let status = unsafe {
            sysctlbyname(c"vm.swapusage".as_ptr(), (&raw mut usage).cast(), &mut len, std::ptr::null_mut(), 0)
        };
        (status == 0).then_some(usage.used >> 20)
    }

    /// 本进程（虚拟机：安卓的内存、显卡的缓冲区都在里面）实际占的内存，含被压缩、换出去的部分（MiB）。
    fn footprint_mb() -> Option<u64> {
        const RUSAGE_INFO_V2: c_int = 2;
        // rusage_info_v2 是 26 个 u64（前面 16 字节的 uuid 算两个），phys_footprint 是第 10 个（下标 9）。
        let mut info = [0u64; 26];
        // SAFETY：缓冲区比 rusage_info_v2 大或一样大，内核按 flavor 填。
        let status = unsafe { proc_pid_rusage(getpid(), RUSAGE_INFO_V2, info.as_mut_ptr().cast()) };
        (status == 0).then_some(info[9] >> 20)
    }

    pub fn watch() {
        let Some(first) = free_percent() else { return };
        let mut tight = false;
        let mut swap_mark = swap_used_mb().unwrap_or(0);
        log::info!("电脑内存：可用约 {first}%，交换区已用 {swap_mark} MB");
        loop {
            std::thread::sleep(Duration::from_secs(2));
            let Some(free) = free_percent() else { return };
            let swap = swap_used_mb().unwrap_or(0);
            // 进出各用一个门槛，在边上来回晃时不刷屏。
            let now_tight = if tight { free < 45 } else { free < 35 };
            if now_tight != tight {
                tight = now_tight;
                let footprint = footprint_mb().unwrap_or(0);
                if tight {
                    log::warn!(
                        "电脑内存紧张：可用约 {free}%，交换区已用 {swap} MB，虚拟机占 {footprint} MB。\
                         这时游戏可能卡、画面可能闪黑"
                    );
                } else {
                    log::info!("电脑内存缓过来了：可用约 {free}%，交换区已用 {swap} MB，虚拟机占 {footprint} MB");
                }
            }
            if swap >= swap_mark + 512 {
                log::warn!(
                    "电脑在往硬盘换页：交换区已用 {swap} MB（可用内存约 {free}%），虚拟机占 {} MB",
                    footprint_mb().unwrap_or(0)
                );
                swap_mark = swap;
            } else if swap + 1024 < swap_mark {
                swap_mark = swap;
            }
        }
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn reads_memory_state() {
            let free = super::free_percent().expect("kern.memorystatus_level");
            assert!(free <= 100);
            assert!(super::swap_used_mb().is_some());
            // 测试进程自己少说也有一两 MB。
            assert!(super::footprint_mb().is_some_and(|mb| mb >= 1), "{:?}", super::footprint_mb());
        }
    }
}
