//! 跟着安卓的前台应用：切到哪个游戏，窗口就换成它的键位方案。
//!
//! 不轮询：开一条 adb shell 跑 `logcat -b events`，只要「某个界面到了前台」（`wm_set_resumed_activity`）这一种事件，
//! 有切换才有一行输出、才唤醒这条线程。开始时先用 `dumpsys` 问一次现在的前台。安卓还没开好、重启或 adb 断开时，
//! 隔几秒重连。

use std::net::SocketAddr;
use std::time::Duration;

use peregrine_adb::{Adb, ShellChunk};

/// 在后台线程里跟着前台应用，换了才调用 `on_change(包名)`。
pub fn watch(addr: SocketAddr, mut on_change: impl FnMut(String) + Send + 'static) {
    let spawned = std::thread::Builder::new().name("foreground".into()).spawn(move || {
        let mut last: Option<String> = None;
        let mut report = |package: String| {
            if last.as_deref() != Some(package.as_str()) {
                last = Some(package.clone());
                on_change(package);
            }
        };
        loop {
            if let Ok(adb) = Adb::connect_tcp(addr, Duration::from_secs(2)) {
                if let Ok(out) = adb.shell("dumpsys activity activities | grep -m1 topResumedActivity") {
                    if let Some(package) = package_from_record(&out.stdout_text()) {
                        report(package);
                    }
                }
                let mut pending = Vec::new();
                let command = "logcat -b events -v raw -T 1 wm_set_resumed_activity:I '*:S'";
                let _ = adb.shell_streaming(command, &mut |chunk| {
                    let ShellChunk::Stdout(bytes) = chunk else { return };
                    pending.extend_from_slice(bytes);
                    while let Some(end) = pending.iter().position(|&b| b == b'\n') {
                        let line: Vec<u8> = pending.drain(..=end).collect();
                        if let Some(package) = package_from_event(&String::from_utf8_lossy(&line)) {
                            report(package);
                        }
                    }
                });
            }
            std::thread::sleep(Duration::from_secs(3));
        }
    });
    if let Err(e) = spawned {
        log::warn!("跟踪前台应用的线程起不来（{e}），键位方案不会自动切换");
    }
}

/// `dumpsys` 的 `topResumedActivity=ActivityRecord{119893518 u0 com.android.messaging/.ui.X t15}`。
fn package_from_record(text: &str) -> Option<String> {
    let record = text.split("ActivityRecord{").nth(1)?;
    let component = record.split_whitespace().find(|token| token.contains('/'))?;
    package_of(component)
}

/// 事件日志的 `[0,com.android.messaging/.ui.X,realStartActivityLocked]`。
fn package_from_event(line: &str) -> Option<String> {
    let inner = line.trim().strip_prefix('[')?.strip_suffix(']')?;
    package_of(inner.split(',').nth(1)?)
}

fn package_of(component: &str) -> Option<String> {
    let package = component.split('/').next()?.trim();
    let valid = !package.is_empty() && package.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_');
    valid.then(|| package.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dumpsys_and_event_log() {
        let dumpsys = "    topResumedActivity=ActivityRecord{119893518 u0 com.miHoYo.Nap/com.mihoyo.combosdk.ComboSDKActivity t15}\n";
        assert_eq!(package_from_record(dumpsys).as_deref(), Some("com.miHoYo.Nap"));
        let event = "[0,com.android.messaging/.ui.conversationlist.ArchivedConversationListActivity,realStartActivityLocked - onActivityStateChanged]\n";
        assert_eq!(package_from_event(event).as_deref(), Some("com.android.messaging"));
        assert_eq!(package_from_event("--------- beginning of events"), None);
        assert_eq!(package_from_record("Failed to write while dumping service activity: Broken pipe"), None);
    }
}
