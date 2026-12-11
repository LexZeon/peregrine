//! 让双击打开播放器的用户也看得到出了什么错。
//!
//! Windows 上播放器是窗口程序（双击时不弹黑色的控制台窗口），这时标准错误没有去处：致命错误另外弹对话框。
//! 从终端里启动时接上那个终端，日志和报错照样打在终端里；输出被重定向（写进文件、管道）时什么都不改，
//! 也不弹对话框，免得没人点的自动化运行卡在对话框上。

#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};

/// 既没有重定向的标准错误、也没有可接的终端（双击启动）。
#[cfg(windows)]
static NO_TERMINAL: AtomicBool = AtomicBool::new(false);

/// 在 `main` 一开始调用。
pub fn attach_terminal() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::System::Console::{
            AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_ERROR_HANDLE,
        };
        // SAFETY：两个调用都只读写本进程的标准句柄表。标准库每次写之前都重新取句柄，接上之后的输出就去终端。
        unsafe {
            let stderr = GetStdHandle(STD_ERROR_HANDLE);
            if (stderr.is_null() || stderr == INVALID_HANDLE_VALUE) && AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
                NO_TERMINAL.store(true, Ordering::Relaxed);
            }
        }
    }
}

/// 致命错误：打到标准错误；没有终端时（Windows 上双击启动）再弹对话框。
pub fn fatal(message: &str) {
    eprintln!("错误: {message}");
    #[cfg(windows)]
    if NO_TERMINAL.load(Ordering::Relaxed) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
        let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
        let (text, caption) = (wide(message), wide("Peregrine"));
        // SAFETY：两个字符串都以 0 结尾、活到调用返回；没有所有者窗口。
        unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), caption.as_ptr(), MB_OK | MB_ICONERROR) };
    }
}
