//! 在后台线程里写的输出。
//!
//! 控制台的输出是在 vCPU 线程处理陷出时写的：客户机每往串口写一小段（logcat 每次 16 字节），
//! 虚拟机就停在那里等我们写完文件再继续。写文件是一次系统调用，Windows 上要几微秒，
//! 开机时这样的写有十几万次。这里只把数据拷进内存就返回，由后台线程攒成大块再写。

use std::io::Write;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

/// 积压超过这么多还没写出去（磁盘卡住了）就丢掉新来的，不让内存无限涨。
const BACKLOG_LIMIT: usize = 16 << 20;

#[derive(Default)]
struct State {
    pending: Vec<u8>,
    dropped: usize,
    closing: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

pub(crate) struct BackgroundWriter {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl BackgroundWriter {
    pub(crate) fn new(name: &str, mut inner: Box<dyn Write + Send>) -> std::io::Result<BackgroundWriter> {
        let shared = Arc::new(Shared::default());
        let for_thread = shared.clone();
        let thread = std::thread::Builder::new().name(format!("log-{name}")).spawn(move || {
            let mut batch = Vec::new();
            loop {
                let (dropped, closing) = {
                    let mut state = for_thread.state.lock().unwrap();
                    while state.pending.is_empty() && !state.closing {
                        state = for_thread.wake.wait(state).unwrap();
                    }
                    std::mem::swap(&mut batch, &mut state.pending);
                    (std::mem::take(&mut state.dropped), state.closing)
                };
                let _ = inner.write_all(&batch);
                if dropped > 0 {
                    let _ = write!(inner, "\n[peregrine：输出太快，丢了 {dropped} 字节]\n");
                }
                let _ = inner.flush();
                batch.clear();
                if closing && for_thread.state.lock().unwrap().pending.is_empty() {
                    return;
                }
            }
        })?;
        Ok(BackgroundWriter { shared, thread: Some(thread) })
    }
}

impl Write for BackgroundWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let mut state = self.shared.state.lock().unwrap();
        if state.pending.len() + bytes.len() > BACKLOG_LIMIT {
            state.dropped += bytes.len();
        } else {
            let was_empty = state.pending.is_empty();
            state.pending.extend_from_slice(bytes);
            if was_empty {
                self.shared.wake.notify_one();
            }
        }
        Ok(bytes.len())
    }

    /// 不等：数据已经交给后台线程，它写完每一批都会 flush。
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for BackgroundWriter {
    /// 把还没写出去的写完再走：停机时最后那几行日志往往最有用。
    fn drop(&mut self) {
        self.shared.state.lock().unwrap().closing = true;
        self.shared.wake.notify_one();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);
    impl Write for Capture {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn everything_written_arrives_in_order_by_the_time_it_is_dropped() {
        let capture = Capture::default();
        let mut writer = BackgroundWriter::new("test", Box::new(capture.clone())).unwrap();
        let mut expected = Vec::new();
        for i in 0..10_000u32 {
            let line = format!("line {i}\n");
            writer.write_all(line.as_bytes()).unwrap();
            expected.extend_from_slice(line.as_bytes());
        }
        drop(writer);
        assert_eq!(*capture.0.lock().unwrap(), expected);
    }
}
