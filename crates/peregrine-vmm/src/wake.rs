//! 设备工作线程的「拍醒」信号，以及把它直接交给 hypervisor 的门铃。
//!
//! 客户机提交请求后写队列的通知寄存器；VMM 收到这次写（一次陷出）就 [`Wake::signal`]，
//! 工作线程在 [`Wake::wait`] 里醒来干活。
//!
//! Windows 上 [`Wake`] 是一个内核事件对象，可以登记成 WHPX 的门铃（见 [`Doorbells`]）：
//! 客户机写通知寄存器时由 hypervisor 直接把事件置位并跳过那条写指令，vCPU 不用退出到 VMM。
//! 那里一次陷出要 13 微秒左右（Mac 上不到 2 微秒），开机时绝大多数陷出都是这种通知。
//! 不过门铃送达本身慢（见 `machine` 里的 `doorbells_for`），目前默认不用。
//! 其它系统上 [`Wake`] 就是线程的 park / unpark。

use std::sync::Arc;

/// 一个工作线程的唤醒信号。只能有一个线程在上面等。
pub struct Wake {
    #[cfg(windows)]
    event: windows_sys::Win32::Foundation::HANDLE,
    #[cfg(not(windows))]
    thread: std::sync::OnceLock<std::thread::Thread>,
}

// SAFETY：事件句柄不绑定线程，置位和等待可以在任何线程做。
#[cfg(windows)]
unsafe impl Send for Wake {}
#[cfg(windows)]
unsafe impl Sync for Wake {}

impl Wake {
    pub fn new() -> std::io::Result<Wake> {
        #[cfg(windows)]
        {
            // 自动复位（等到就清掉）、初始未置位、不起名字。
            let event =
                unsafe { windows_sys::Win32::System::Threading::CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
            if event.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            Ok(Wake { event })
        }
        #[cfg(not(windows))]
        Ok(Wake { thread: std::sync::OnceLock::new() })
    }

    /// 等待的线程在第一次查队列之前调用一次。
    ///
    /// 非 Windows 上这是在记下要 unpark 的线程：在这之前的 [`Wake::signal`] 会丢，但线程随后会先查一遍
    /// 队列，所以不会漏掉请求。
    pub fn bind_current_thread(&self) {
        #[cfg(not(windows))]
        let _ = self.thread.set(std::thread::current());
    }

    #[inline]
    pub fn signal(&self) {
        #[cfg(windows)]
        unsafe {
            windows_sys::Win32::System::Threading::SetEvent(self.event);
        }
        #[cfg(not(windows))]
        if let Some(thread) = self.thread.get() {
            thread.unpark();
        }
    }

    /// 睡到被 [`Wake::signal`]。可能无故醒来，调用方醒来后要重新检查条件。
    #[inline]
    pub fn wait(&self) {
        #[cfg(windows)]
        unsafe {
            windows_sys::Win32::System::Threading::WaitForSingleObject(
                self.event,
                windows_sys::Win32::System::Threading::INFINITE,
            );
        }
        #[cfg(not(windows))]
        std::thread::park();
    }

    /// 和 [`Wake::wait`] 一样，但最多睡 `timeout`。
    #[inline]
    pub fn wait_timeout(&self, timeout: std::time::Duration) {
        #[cfg(windows)]
        unsafe {
            // 不足 1 毫秒的按 1 毫秒睡，免得变成忙等。
            let ms = timeout.as_millis().clamp(1, u32::MAX as u128 - 1) as u32;
            windows_sys::Win32::System::Threading::WaitForSingleObject(self.event, ms);
        }
        #[cfg(not(windows))]
        std::thread::park_timeout(timeout);
    }

    /// 事件句柄，登记门铃用。在 `self` 存活期间有效。
    #[cfg(windows)]
    pub fn raw_event(&self) -> std::os::windows::io::RawHandle {
        self.event
    }
}

#[cfg(windows)]
impl Drop for Wake {
    fn drop(&mut self) {
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.event) };
    }
}

/// 门铃：客户机往某个地址写的时候，由 hypervisor 直接 [`Wake::signal`]，不陷出到 VMM。
/// 目前只有 Windows（WHPX）提供。
pub trait Doorbells: Send + Sync {
    /// 登记 `gpa` 上的门铃。返回的东西丢掉时撤销登记（撤销之后才放开 `wake`）。
    /// 做不到时返回 `None`，那个地址照旧陷出、由 VMM 转交。
    fn register(&self, gpa: u64, wake: &Arc<Wake>) -> Option<Box<dyn Send>>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn signal_wakes_the_waiting_thread_and_is_not_lost_before_the_wait() {
        let wake = Arc::new(Wake::new().unwrap());
        let ready = Arc::new(AtomicBool::new(false));
        let (w, r) = (wake.clone(), ready.clone());
        let waiter = std::thread::spawn(move || {
            w.bind_current_thread();
            r.store(true, Ordering::SeqCst);
            // 主线程可能在这之前就 signal 了：信号要留着，wait 立刻返回。
            w.wait();
        });
        while !ready.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }
        wake.signal();
        waiter.join().unwrap();
    }
}
