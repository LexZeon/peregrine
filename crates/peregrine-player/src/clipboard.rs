//! 电脑和安卓之间的剪贴板互通（只传文字）。
//!
//! 安卓那边经「用电脑的输入法」（`peregrine_runtime::ime`）：安卓里复制了文字，它报上来，这里放进电脑的剪贴板；
//! 电脑的剪贴板变了，这里交给它放进安卓的剪贴板。电脑的剪贴板没有「变了」的通知，只能看它的计数：
//! 安卓里的输入框得到焦点、窗口拿到焦点时看一次，之后输入框一直有焦点、窗口也在前台时每秒再看一次
//! （什么时候看由 `window.rs` 定）。计数只是一个整数，看一次不读内容，几乎不花时间。
//!
//! 两边都会把自己刚放进去的东西认出来、不再传回去：安卓那边在输入法里，这边记着最后一次互传的文字。

use std::time::{Duration, Instant};

/// 有焦点时多久看一次电脑的剪贴板。
const POLL: Duration = Duration::from_secs(1);

/// 同步的状态。
#[derive(Default)]
pub struct Sync {
    /// 上次看到的电脑剪贴板计数；`None` 是还没看过（第一次看时把电脑上已经复制的文字交给安卓）。
    seen: Option<isize>,
    /// 最后一次在两边之间传过的文字：再看到同样的就不传。
    last: Option<String>,
    next_poll: Option<Instant>,
}

impl Sync {
    /// 窗口拿到焦点、或者到了该看的时候：电脑的剪贴板变了就把文字交给 `send`。
    /// `send` 返回 `false`（安卓里的输入法还没连上）时下次再试。
    pub fn poll(&mut self, now: Instant, force: bool, send: impl FnOnce(&str) -> bool) {
        if !force && self.next_poll.is_some_and(|at| now < at) {
            return;
        }
        self.next_poll = Some(now + POLL);
        let count = host::change_count();
        if self.seen == Some(count) {
            return;
        }
        let Some(text) = host::read() else {
            // 复制的是图片、文件之类：不传，也别每秒再读一遍。
            self.seen = Some(count);
            return;
        };
        if self.last.as_deref() == Some(text.as_str()) || send(&text) {
            self.seen = Some(count);
            self.last = Some(text);
        }
    }

    /// 安卓里复制了文字：放进电脑的剪贴板。
    pub fn guest_copied(&mut self, text: String) {
        if text.is_empty() || self.last.as_deref() == Some(text.as_str()) {
            return;
        }
        if let Some(count) = host::write(&text) {
            self.seen = Some(count);
            log::info!("安卓里复制的文字（{} 字）放进了电脑的剪贴板", text.chars().count());
            self.last = Some(text);
        }
    }

    /// 下次什么时候要醒来看剪贴板（窗口没焦点时不用看）。
    pub fn next_poll(&self) -> Option<Instant> {
        self.next_poll
    }

    /// 窗口失去焦点：不再定时看，等拿回焦点时再看。
    pub fn pause(&mut self) {
        self.next_poll = None;
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod host {
    use objc2_app_kit::{NSPasteboard, NSPasteboardTypeString};
    use objc2_foundation::NSString;

    pub fn change_count() -> isize {
        unsafe { NSPasteboard::generalPasteboard().changeCount() }
    }

    pub fn read() -> Option<String> {
        let board = unsafe { NSPasteboard::generalPasteboard() };
        let text = unsafe { board.stringForType(NSPasteboardTypeString) }?;
        Some(text.to_string())
    }

    /// 写进去，返回写完以后的计数（下次看到它就知道是自己写的）。
    pub fn write(text: &str) -> Option<isize> {
        let board = unsafe { NSPasteboard::generalPasteboard() };
        unsafe { board.clearContents() };
        let ok = unsafe { board.setString_forType(&NSString::from_str(text), NSPasteboardTypeString) };
        ok.then(|| unsafe { board.changeCount() })
    }
}

/// 别的系统上还没接：电脑这边什么都不做，安卓里复制的东西留在安卓里。
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
mod host {
    pub fn change_count() -> isize {
        0
    }

    pub fn read() -> Option<String> {
        None
    }

    pub fn write(_text: &str) -> Option<isize> {
        None
    }
}

#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
mod tests {
    use super::*;

    /// 动的是这台电脑真的剪贴板：测完放回原来的文字。默认不跑，免得测试时把用户刚复制的东西弄丢。
    #[test]
    #[ignore = "会动电脑的剪贴板"]
    fn text_goes_both_ways_without_bouncing_back() {
        let before = host::read();
        let mut sync = Sync::default();
        let now = Instant::now();
        // 安卓里复制了：进了电脑的剪贴板，随后看剪贴板时认出是自己放的，不传回安卓。
        sync.guest_copied("安卓里复制的".into());
        assert_eq!(host::read().as_deref(), Some("安卓里复制的"));
        sync.poll(now, true, |_| panic!("传回去了"));
        // 电脑上复制了：交给安卓一次；没连上时下次再试。
        host::write("电脑上复制的");
        let mut sent = Vec::new();
        sync.poll(now, true, |_| false);
        sync.poll(now, true, |t| {
            sent.push(t.to_string());
            true
        });
        sync.poll(now, true, |_| panic!("传了两次"));
        assert_eq!(sent, ["电脑上复制的"]);
        // 安卓报回同样的文字（输入法那边认不出时）也不再写一遍。
        let count = host::change_count();
        sync.guest_copied("电脑上复制的".into());
        assert_eq!(host::change_count(), count);
        if let Some(text) = before {
            host::write(&text);
        }
    }

    #[test]
    fn polling_waits_a_second_unless_forced() {
        let mut sync = Sync::default();
        let now = Instant::now();
        sync.seen = Some(host::change_count());
        sync.poll(now, true, |_| true);
        let next = sync.next_poll().unwrap();
        assert!(next > now && next <= now + POLL);
        sync.pause();
        assert_eq!(sync.next_poll(), None);
    }
}
