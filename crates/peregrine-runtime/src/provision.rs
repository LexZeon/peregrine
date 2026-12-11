//! 开机后的整备：安卓启动完成后，通过 adb 做几件每次都要做的事。
//!
//! - 关掉锁屏。模拟器里没有要防的人，每次开机先滑一下只是添麻烦。
//! - 保持亮屏。不然一分钟没操作屏幕就黑了。
//! - 打开 Wi-Fi 并连上虚拟热点。安卓不会自己去连一个没存过的热点，第一次得替用户连；
//!   之后它记住了，开机会自动连。
//! - （可选）停掉把 logcat 写到串口的服务。它每 16 字节就让虚拟机陷出一次，
//!   是空闲时陷出的最大来源；日志仍然可以随时用 `logcat` 命令通过 adb 取。

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use peregrine_adb::Adb;
use peregrine_vmm::machine::Machine;

/// 开机后要做哪些事。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Provision {
    /// 关掉锁屏并把当前的锁屏界面收起来。
    pub skip_lock_screen: bool,
    /// 保持亮屏。
    pub stay_awake: bool,
    /// 打开 Wi-Fi 并连上虚拟热点 VirtWifi（没有网卡时不做）。
    pub connect_wifi: bool,
    /// 保留「logcat 写到串口」的服务（日志存进实例目录的 `logs/hvc2-logcat.log`）。
    /// 调试启动问题时有用；关掉以后空闲时的陷出少一个数量级。
    pub serial_logcat: bool,
}

impl Default for Provision {
    fn default() -> Self {
        Provision { skip_lock_screen: true, stay_awake: true, connect_wifi: true, serial_logcat: true }
    }
}

impl Provision {
    /// 要在安卓里执行的命令；没有要做的事时是 `None`。
    fn script(&self) -> Option<String> {
        let mut steps = Vec::new();
        if self.skip_lock_screen {
            steps.push("locksettings set-disabled true");
            steps.push("wm dismiss-keyguard");
        }
        if self.stay_awake {
            steps.push("svc power stayon true");
        }
        if self.connect_wifi {
            steps.push("cmd wifi set-wifi-enabled enabled");
            // 已经存过就不再连一次，免得把开机时自动连上的连接又断开重连。
            steps.push("cmd wifi list-networks | grep -q VirtWifi || cmd wifi connect-network VirtWifi open");
        }
        if !self.serial_logcat {
            // 停服务要 root；userdebug 镜像里有 su。
            steps.push("su 0 stop seriallogging");
        }
        (!steps.is_empty()).then(|| steps.join("; "))
    }
}

/// 最多等安卓启动多久。
const BOOT_TIMEOUT: Duration = Duration::from_secs(600);
const RETRY: Duration = Duration::from_millis(250);
/// 整备做完以后最多再等网络多久。
const NETWORK_WAIT: Duration = Duration::from_secs(20);

/// 在后台等安卓启动完成，然后执行整备命令，做完把 `ready` 置真。虚拟机没了就不等了。
///
/// `ready` 是给外面看的「可以用了」：安卓开机完成，而且该做的整备都做完了。
pub(crate) fn spawn(
    provision: Provision,
    machine: Weak<Machine>,
    adb: SocketAddr,
    ready: Arc<AtomicBool>,
) -> std::io::Result<()> {
    let script = provision.script();
    std::thread::Builder::new().name("provision".into()).spawn(move || {
        let started = Instant::now();
        while machine.strong_count() > 0 && started.elapsed() < BOOT_TIMEOUT {
            if let Some(adb) = try_once(adb, script.as_deref()) {
                // 「可以用了」包括能上网：不然紧跟着的第一条联网命令会失败。
                if provision.connect_wifi && !wait_for_network(&adb) {
                    log::warn!("等了 {} 秒安卓还没连上网", NETWORK_WAIT.as_secs());
                }
                log::info!("安卓已就绪（开机后 {:.1} 秒）", started.elapsed().as_secs_f64());
                ready.store(true, Ordering::Release);
                return;
            }
            std::thread::sleep(RETRY);
        }
        log::warn!("安卓一直没启动完，开机整备没有执行");
    })?;
    Ok(())
}

/// 等安卓有了默认网络（Wi-Fi 连上、拿到地址）。
fn wait_for_network(adb: &Adb) -> bool {
    let started = Instant::now();
    while started.elapsed() < NETWORK_WAIT {
        match adb.shell("dumpsys connectivity | grep -q 'Active default network: [0-9]'") {
            Ok(output) if output.exit_code == Some(0) => return true,
            Ok(_) => std::thread::sleep(RETRY),
            Err(_) => return false,
        }
    }
    false
}

/// 安卓已经启动完成的话执行脚本（如果有），返回这条 adb 连接。
fn try_once(addr: SocketAddr, script: Option<&str>) -> Option<Adb> {
    let adb = Adb::connect_tcp(addr, Duration::from_secs(2)).ok()?;
    match adb.shell("getprop sys.boot_completed") {
        Ok(output) if output.stdout_text().trim() == "1" => {}
        _ => return None,
    }
    let Some(script) = script else { return Some(adb) };
    match adb.shell(script) {
        Ok(output) => {
            if output.exit_code.is_some_and(|code| code != 0) {
                log::warn!(
                    "开机整备的命令没有全部成功：{}{}",
                    output.stdout_text().trim(),
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
        }
        Err(e) => {
            log::debug!("开机整备：{e}");
            return None;
        }
    }
    Some(adb)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_reflects_the_chosen_steps() {
        let all = Provision { skip_lock_screen: true, stay_awake: true, connect_wifi: true, serial_logcat: false };
        assert_eq!(
            all.script().unwrap(),
            "locksettings set-disabled true; wm dismiss-keyguard; svc power stayon true; \
             cmd wifi set-wifi-enabled enabled; \
             cmd wifi list-networks | grep -q VirtWifi || cmd wifi connect-network VirtWifi open; \
             su 0 stop seriallogging"
        );
        assert_eq!(Provision::default().script().unwrap().matches("seriallogging").count(), 0);
        let none = Provision { skip_lock_screen: false, stay_awake: false, connect_wifi: false, serial_logcat: true };
        assert_eq!(none.script(), None);
    }
}
