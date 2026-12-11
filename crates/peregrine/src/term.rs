//! 终端原始模式：按键不经行缓冲、不回显，原样送给客户机串口。

use std::sync::atomic::{AtomicBool, Ordering};

static RAW: AtomicBool = AtomicBool::new(false);

pub fn is_raw() -> bool {
    RAW.load(Ordering::Relaxed)
}

#[cfg(unix)]
mod imp {
    use super::RAW;
    use std::sync::atomic::Ordering;
    use std::sync::Mutex;

    static SAVED: Mutex<Option<libc::termios>> = Mutex::new(None);

    /// 标准输入是终端时切到原始模式，返回是否切换成功。
    pub fn enter_raw() -> bool {
        unsafe {
            if libc::isatty(libc::STDIN_FILENO) != 1 {
                return false;
            }
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut t) != 0 {
                return false;
            }
            *SAVED.lock().unwrap() = Some(t);
            libc::cfmakeraw(&mut t);
            if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &t) != 0 {
                return false;
            }
        }
        RAW.store(true, Ordering::Relaxed);
        true
    }

    pub fn restore() {
        if let Some(t) = SAVED.lock().unwrap().take() {
            unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &t) };
        }
        RAW.store(false, Ordering::Relaxed);
    }
}

#[cfg(not(unix))]
mod imp {
    pub fn enter_raw() -> bool {
        false
    }

    pub fn restore() {}
}

#[allow(unused_imports)]
pub use imp::{enter_raw, restore};
