//! 设备工作线程的小封装：vCPU 线程只负责「拍醒」它，活都在这里干。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

pub(crate) struct Worker {
    stop: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

impl Worker {
    /// 启动线程。`body` 拿到的标志变真时应尽快返回；没活干时用 [`thread::park`] 睡下。
    pub fn spawn(name: &str, body: impl FnOnce(&AtomicBool) + Send + 'static) -> Option<Worker> {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let spawned = thread::Builder::new().name(name.into()).spawn(move || {
            super::prefer_performance_for_io_thread();
            body(&flag)
        });
        match spawned {
            Ok(handle) => Some(Worker { stop, handle }),
            Err(e) => {
                log::error!("{name}: 启动工作线程失败: {e}");
                None
            }
        }
    }

    #[inline]
    pub fn wake(&self) {
        self.handle.thread().unpark();
    }

    /// 让线程退出并等它结束。
    pub fn stop(self) {
        self.stop.store(true, Ordering::SeqCst);
        self.handle.thread().unpark();
        let _ = self.handle.join();
    }
}
