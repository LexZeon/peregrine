//! 停机。
//!
//! 「停」默认不是拔电源。安卓把写入先放在内存里，过几十秒才落盘；开机没多久就断电，
//! 磁盘上会留下只有长度、内容全是零的文件，下次开机系统服务读到它们就起不来了
//! （实测撞到过：开机十秒后断电，再开机 zygote 反复崩溃）。所以先让安卓 `sync`，再断电。

use std::net::SocketAddr;
use std::sync::mpsc;
use std::time::Duration;

use peregrine_adb::Adb;
use peregrine_vmm::machine::Machine;

/// 最多等安卓落盘多久。正常是几十毫秒；等不到（安卓卡死、还没启动到 adb 可用）就不等了。
const SYNC_LIMIT: Duration = Duration::from_secs(4);

/// 让安卓把还在内存里的数据写到磁盘上，最多等 `limit`。返回是否确实做完了。
pub fn sync_guest(adb: SocketAddr, limit: Duration) -> bool {
    let (tx, rx) = mpsc::channel();
    // adb 的读没有超时，所以放到单独的线程里；等不到就把它留在那儿，反正马上要断电了。
    let spawned = std::thread::Builder::new().name("guest-sync".into()).spawn(move || {
        let synced = Adb::connect_tcp(adb, Duration::from_secs(1))
            .and_then(|adb| adb.shell("sync"))
            .is_ok_and(|output| output.exit_code.is_none_or(|code| code == 0));
        let _ = tx.send(synced);
    });
    spawned.is_ok() && rx.recv_timeout(limit).unwrap_or(false)
}

/// 停掉虚拟机。它还在运行的话先让安卓落盘；`adb` 是它的 adb 地址，没开 adb 就只能直接断电。
pub fn shutdown(machine: &Machine, adb: Option<SocketAddr>) {
    let running = machine.wait_timeout(Duration::ZERO).is_none();
    if let (true, Some(adb)) = (running, adb) {
        if !sync_guest(adb, SYNC_LIMIT) {
            log::warn!("停机前没能让安卓把数据落盘（它可能还没启动完）");
        }
    }
    machine.stop();
}
