//! 设备工作线程的小封装：vCPU 线程只负责「拍醒」它，活都在这里干。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use crate::wake::Wake;

pub(crate) struct Worker {
    stop: Arc<AtomicBool>,
    wake: Arc<Wake>,
    handle: JoinHandle<()>,
}

impl Worker {
    /// 启动线程。`body` 拿到的标志变真时应尽快返回；没活干时在拿到的 [`Wake`] 上睡下
    /// （也可以把它交给别的线程，让它们有事时拍醒这个线程）。
    pub fn spawn(name: &str, body: impl FnOnce(&AtomicBool, &Arc<Wake>) + Send + 'static) -> Option<Worker> {
        let wake = match Wake::new() {
            Ok(wake) => Arc::new(wake),
            Err(e) => {
                log::error!("{name}: 创建唤醒信号失败: {e}");
                return None;
            }
        };
        let stop = Arc::new(AtomicBool::new(false));
        let (flag, signal) = (stop.clone(), wake.clone());
        let spawned = thread::Builder::new().name(name.into()).spawn(move || {
            super::prefer_performance_for_io_thread();
            signal.bind_current_thread();
            body(&flag, &signal)
        });
        match spawned {
            Ok(handle) => Some(Worker { stop, wake, handle }),
            Err(e) => {
                log::error!("{name}: 启动工作线程失败: {e}");
                None
            }
        }
    }

    #[inline]
    pub fn wake(&self) {
        self.wake.signal();
    }

    /// 这个线程的唤醒信号（登记门铃用）。
    pub fn signal(&self) -> &Arc<Wake> {
        &self.wake
    }

    /// 让线程退出并等它结束。
    pub fn stop(self) {
        self.stop.store(true, Ordering::SeqCst);
        self.wake.signal();
        let _ = self.handle.join();
    }
}
