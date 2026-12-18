//! 在后台线程里写的输出。
//!
//! 控制台的输出是在 vCPU 线程处理陷出时写的：客户机每往串口写一小段（logcat 每次 16 字节），
//! 虚拟机就停在那里等我们写完文件再继续。写文件是一次系统调用，Windows 上要几微秒，
//! 开机时这样的写有十几万次。这里只把数据拷进内存就返回，由后台线程攒成大块再写。
//!
//! 两种「没写进去」分开说：积压太多（磁盘跟不上）是丢掉新来的，在日志里留一行丢了多少；
//! 写文件本身出错（磁盘满了、文件所在的盘拔掉了）时第一次就记进程序自己的日志（`player.log`、终端），
//! 写恢复后在这份日志里补一行中间丢了多少、为什么，免得看着一份干净但缺了一段的日志排查。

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
    /// 第一次写出错的原因（之后恢复了也留着，给 [`BackgroundWriter::failure`]）。
    failure: Option<String>,
}

/// 这一轮写出错以来的情况，写恢复后补记一行。
struct Failing {
    first: String,
    errors: u64,
    lost: u64,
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
        let name = name.to_string();
        let thread = std::thread::Builder::new().name(format!("log-{name}")).spawn(move || {
            let mut batch = Vec::new();
            let mut failing: Option<Failing> = None;
            loop {
                let (dropped, closing) = {
                    let mut state = for_thread.state.lock().unwrap();
                    while state.pending.is_empty() && !state.closing {
                        state = for_thread.wake.wait(state).unwrap();
                    }
                    std::mem::swap(&mut batch, &mut state.pending);
                    (std::mem::take(&mut state.dropped), state.closing)
                };
                let written = (|| {
                    if let Some(f) = &failing {
                        let note = format!(
                            "\n[peregrine：这之前有 {} 次写不进去，丢了 {} 字节，第一次的原因：{}]\n",
                            f.errors, f.lost, f.first
                        );
                        inner.write_all(note.as_bytes())?;
                    }
                    inner.write_all(&batch)?;
                    if dropped > 0 {
                        write!(inner, "\n[peregrine：输出太快，丢了 {dropped} 字节]\n")?;
                    }
                    inner.flush()
                })();
                // 补记的那行也算这一批：写进去了才算恢复。
                if written.is_ok() {
                    if let Some(f) = failing.take() {
                        log::warn!("日志 {name} 又能写了（中间 {} 次写不进去，丢了 {} 字节）", f.errors, f.lost);
                    }
                }
                if let Err(e) = &written {
                    let lost = (batch.len() + dropped) as u64;
                    match &mut failing {
                        Some(f) => {
                            f.errors += 1;
                            f.lost += lost;
                        }
                        None => {
                            log::error!("日志 {name} 写不进去：{e}（恢复前不再逐次记）");
                            let first = e.to_string();
                            for_thread.state.lock().unwrap().failure.get_or_insert_with(|| first.clone());
                            failing = Some(Failing { first, errors: 1, lost });
                        }
                    }
                }
                batch.clear();
                if closing && for_thread.state.lock().unwrap().pending.is_empty() {
                    if let Some(f) = failing {
                        log::error!("日志 {name} 到关闭时仍写不进去：{} 次，丢了 {} 字节", f.errors, f.lost);
                    }
                    return;
                }
            }
        })?;
        Ok(BackgroundWriter { shared, thread: Some(thread) })
    }
}

impl BackgroundWriter {
    /// 第一次写出错的原因；一直写得进去是 `None`。（运行时靠程序日志里的那行，这里给测试看。）
    #[cfg(test)]
    pub(crate) fn failure(&self) -> Option<String> {
        self.shared.state.lock().unwrap().failure.clone()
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

    /// 写到第 `fail_from` 次起出错，第 `recover_at` 次起恢复。
    struct Flaky {
        out: Capture,
        writes: usize,
        fail_from: usize,
        recover_at: usize,
    }
    impl Write for Flaky {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.writes += 1;
            if (self.fail_from..self.recover_at).contains(&self.writes) {
                return Err(std::io::Error::other("磁盘满了"));
            }
            self.out.write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn write_errors_are_recorded_and_noted_once_writing_works_again() {
        let capture = Capture::default();
        let flaky = Flaky { out: capture.clone(), writes: 0, fail_from: 2, recover_at: 4 };
        let mut writer = BackgroundWriter::new("test", Box::new(flaky)).unwrap();
        // 一行一批：等后台线程写完再写下一行，好让每次 write 对上一批。
        for line in ["一\n", "二\n", "三\n", "四\n"] {
            writer.write_all(line.as_bytes()).unwrap();
            while !writer.shared.state.lock().unwrap().pending.is_empty() {
                std::thread::yield_now();
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(writer.failure().as_deref(), Some("磁盘满了"));
        drop(writer);
        let text = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        assert!(text.starts_with("一\n"), "{text}");
        assert!(text.contains("这之前有 2 次写不进去，丢了 8 字节，第一次的原因：磁盘满了"), "{text}");
        assert!(text.ends_with("四\n"), "{text}");
        assert!(!text.contains('二') && !text.contains('三'), "{text}");
    }

    #[test]
    fn a_writer_that_never_recovers_still_shuts_down() {
        let capture = Capture::default();
        let flaky = Flaky { out: capture.clone(), writes: 0, fail_from: 1, recover_at: usize::MAX };
        let mut writer = BackgroundWriter::new("test", Box::new(flaky)).unwrap();
        for _ in 0..100 {
            writer.write_all(b"x\n").unwrap();
        }
        drop(writer);
        assert!(capture.0.lock().unwrap().is_empty());
    }
}
