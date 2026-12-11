//! 主机显示器的信息。
//!
//! 安卓的刷新率在开机时由 EDID 定下，而虚拟机在窗口出现之前就启动了（winit 要等事件循环跑起来才给
//! 显示器列表），所以这里直接问系统主显示器的刷新率。安卓的帧和显示器同步时，触摸到画面的延迟
//! 跟着帧间隔走：Mac 上 120 Hz 比 60 Hz 从 18.8 毫秒降到 10.8 毫秒。

/// 主显示器的刷新率（Hz）；读不到时返回 `None`。
pub fn main_display_refresh_hz() -> Option<u32> {
    let hz = platform::main_display_refresh_hz()?;
    (hz >= 24).then_some(hz)
}

#[cfg(target_os = "macos")]
mod platform {
    use std::ffi::{c_char, c_long, c_void};

    #[link(name = "objc")]
    extern "C" {
        fn objc_getClass(name: *const c_char) -> *mut c_void;
        fn sel_registerName(name: *const c_char) -> *mut c_void;
        fn objc_msgSend();
    }
    #[link(name = "AppKit", kind = "framework")]
    extern "C" {}

    /// `[[NSScreen mainScreen] maximumFramesPerSecond]`：ProMotion 屏给 120，外接屏给它当前的刷新率。
    pub fn main_display_refresh_hz() -> Option<u32> {
        // SAFETY：arm64 上 objc_msgSend 要按被调方法的真实签名调用：`+mainScreen` 返回对象，
        // `-maximumFramesPerSecond` 返回 NSInteger。没有屏幕时 mainScreen 是 nil，不再往下发消息。
        unsafe {
            let object: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
                std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
            let integer: unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_long =
                std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
            let class = objc_getClass(c"NSScreen".as_ptr());
            if class.is_null() {
                return None;
            }
            let screen = object(class, sel_registerName(c"mainScreen".as_ptr()));
            if screen.is_null() {
                return None;
            }
            u32::try_from(integer(screen, sel_registerName(c"maximumFramesPerSecond".as_ptr()))).ok()
        }
    }
}

#[cfg(windows)]
mod platform {
    use windows_sys::Win32::Graphics::Gdi::{EnumDisplaySettingsW, DEVMODEW, ENUM_CURRENT_SETTINGS};

    /// 主显示器当前模式的刷新率。0 和 1 表示「硬件默认」，等于没说。
    pub fn main_display_refresh_hz() -> Option<u32> {
        // SAFETY：DEVMODEW 是纯数据结构，全零加上 dmSize 就是合法的输入；设备名给空表示主显示器。
        unsafe {
            let mut mode: DEVMODEW = std::mem::zeroed();
            mode.dmSize = size_of::<DEVMODEW>() as u16;
            if EnumDisplaySettingsW(std::ptr::null(), ENUM_CURRENT_SETTINGS, &mut mode) == 0 {
                return None;
            }
            Some(mode.dmDisplayFrequency).filter(|&hz| hz > 1)
        }
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
mod platform {
    pub fn main_display_refresh_hz() -> Option<u32> {
        None
    }
}
