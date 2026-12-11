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

/// 主显示器的大小（逻辑点，也就是系统缩放之后界面看起来的大小）和缩放比例（一个点等于几个实际像素）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScreenInfo {
    pub width: f64,
    pub height: f64,
    pub scale: f64,
}

/// 读不到（或读到的不像话）时返回 `None`，调用方按 1280×720、不缩放处理。
pub fn main_display() -> Option<ScreenInfo> {
    let info = platform::main_display()?;
    let sane = info.width >= 320.0 && info.height >= 240.0 && (0.5..=8.0).contains(&info.scale);
    sane.then_some(info)
}

/// 现在是不是按着 Shift（打开播放器时按着，就算设了「直接快速启动」也显示启动器页面）。
pub fn shift_held() -> bool {
    platform::shift_held()
}

/// 这台电脑的物理内存，MiB。
pub fn host_memory_mb() -> Option<u64> {
    platform::host_memory_mb().filter(|&mb| mb >= 1024)
}

#[cfg(target_os = "macos")]
mod platform {
    use std::ffi::{c_char, c_int, c_long, c_ulong, c_void};

    use super::ScreenInfo;

    #[link(name = "objc")]
    extern "C" {
        fn objc_getClass(name: *const c_char) -> *mut c_void;
        fn sel_registerName(name: *const c_char) -> *mut c_void;
        fn objc_msgSend();
    }
    #[link(name = "AppKit", kind = "framework")]
    extern "C" {}
    extern "C" {
        fn sysctlbyname(
            name: *const c_char,
            old: *mut c_void,
            len: *mut usize,
            new: *mut c_void,
            new_len: usize,
        ) -> c_int;
    }

    #[repr(C)]
    struct CGRect {
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    }

    /// `[NSScreen mainScreen]`，没有屏幕时是空指针。
    unsafe fn main_screen() -> *mut c_void {
        let object: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        let class = objc_getClass(c"NSScreen".as_ptr());
        if class.is_null() {
            return std::ptr::null_mut();
        }
        object(class, sel_registerName(c"mainScreen".as_ptr()))
    }

    /// `frame`（整块屏幕，单位是点）和 `backingScaleFactor`（Retina 屏是 2）。
    pub fn main_display() -> Option<ScreenInfo> {
        // SAFETY：arm64 上 objc_msgSend 按被调方法的真实签名调用：`-frame` 返回 CGRect（四个 double，
        // 放在浮点寄存器里返回，arm64 没有 _stret 变体），`-backingScaleFactor` 返回 CGFloat。
        unsafe {
            let screen = main_screen();
            if screen.is_null() {
                return None;
            }
            let rect: unsafe extern "C" fn(*mut c_void, *mut c_void) -> CGRect =
                std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
            let float: unsafe extern "C" fn(*mut c_void, *mut c_void) -> f64 =
                std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
            let frame = rect(screen, sel_registerName(c"frame".as_ptr()));
            let scale = float(screen, sel_registerName(c"backingScaleFactor".as_ptr()));
            Some(ScreenInfo { width: frame.width, height: frame.height, scale })
        }
    }

    /// `[NSEvent modifierFlags]` 里的 NSEventModifierFlagShift。
    pub fn shift_held() -> bool {
        // SAFETY：类方法，返回 NSUInteger。
        unsafe {
            let integer: unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_ulong =
                std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
            let class = objc_getClass(c"NSEvent".as_ptr());
            !class.is_null() && integer(class, sel_registerName(c"modifierFlags".as_ptr())) & (1 << 17) != 0
        }
    }

    pub fn host_memory_mb() -> Option<u64> {
        let mut bytes = 0u64;
        let mut len = size_of::<u64>();
        // SAFETY：hw.memsize 是 64 位整数，缓冲区大小如实给出。
        let status =
            unsafe { sysctlbyname(c"hw.memsize".as_ptr(), (&raw mut bytes).cast(), &mut len, std::ptr::null_mut(), 0) };
        (status == 0).then_some(bytes >> 20)
    }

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
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::Graphics::Gdi::{
        EnumDisplaySettingsW, MonitorFromPoint, DEVMODEW, ENUM_CURRENT_SETTINGS, MONITOR_DEFAULTTOPRIMARY,
    };
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    use windows_sys::Win32::UI::HiDpi::{
        GetDpiForMonitor, SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, MDT_EFFECTIVE_DPI,
    };
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_SHIFT};

    use super::ScreenInfo;

    /// 当前模式的实际像素，除以主显示器的缩放（DPI / 96）得到逻辑大小。
    pub fn main_display() -> Option<ScreenInfo> {
        // SAFETY：DEVMODEW 全零加 dmSize 是合法输入；DPI 感知只在本线程临时改、问完就还原。
        unsafe {
            let mut mode: DEVMODEW = std::mem::zeroed();
            mode.dmSize = size_of::<DEVMODEW>() as u16;
            if EnumDisplaySettingsW(std::ptr::null(), ENUM_CURRENT_SETTINGS, &mut mode) == 0 {
                return None;
            }
            // 进程还没声明 DPI 感知时（窗口建好之前 winit 才声明），系统对谁都说 96。
            let previous = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let monitor = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            let (mut dpi_x, mut dpi_y) = (0u32, 0u32);
            let hr = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
            if !previous.is_null() {
                SetThreadDpiAwarenessContext(previous);
            }
            let scale = if hr == 0 && dpi_x >= 48 { dpi_x as f64 / 96.0 } else { 1.0 };
            let (width, height) = (mode.dmPelsWidth as f64, mode.dmPelsHeight as f64);
            Some(ScreenInfo { width: width / scale, height: height / scale, scale })
        }
    }

    pub fn shift_held() -> bool {
        // SAFETY：没有参数以外的输入；最高位表示现在按着。
        unsafe { GetAsyncKeyState(VK_SHIFT as i32) as u16 & 0x8000 != 0 }
    }

    pub fn host_memory_mb() -> Option<u64> {
        let mut status =
            MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..unsafe { std::mem::zeroed() } };
        // SAFETY：dwLength 已经填好。
        (unsafe { GlobalMemoryStatusEx(&mut status) } != 0).then_some(status.ullTotalPhys >> 20)
    }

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

    pub fn main_display() -> Option<super::ScreenInfo> {
        None
    }

    pub fn shift_held() -> bool {
        false
    }

    pub fn host_memory_mb() -> Option<u64> {
        None
    }
}
