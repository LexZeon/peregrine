//! `peregrine-player`：带窗口的播放器。
// Windows 上是窗口程序：双击打开时不弹黑色的控制台窗口（报错和日志的去处见 notice.rs）。
#![cfg_attr(windows, windows_subsystem = "windows")]

// 放在最前面：`t!` 宏要先定义，后面的模块才用得到。
#[cfg(target_arch = "aarch64")]
#[macro_use]
mod i18n;
#[cfg(target_arch = "aarch64")]
mod app;
#[cfg(target_arch = "aarch64")]
mod clipboard;
#[cfg(target_arch = "aarch64")]
mod drag_out;
#[cfg(target_arch = "aarch64")]
mod drop_ui;
#[cfg(target_arch = "aarch64")]
mod file_drop;
#[cfg(target_arch = "aarch64")]
mod files;
#[cfg(target_arch = "aarch64")]
mod files_ui;
#[cfg(target_arch = "aarch64")]
mod foreground;
#[cfg(target_arch = "aarch64")]
mod gamepad;
#[cfg(target_arch = "aarch64")]
mod host_watch;
#[cfg(target_arch = "aarch64")]
mod icon;
#[cfg(target_arch = "aarch64")]
mod keymap_ui;
#[cfg(target_arch = "aarch64")]
mod keys;
#[cfg(target_arch = "aarch64")]
mod launcher;
#[cfg(target_arch = "aarch64")]
mod location_ui;
#[cfg(target_arch = "aarch64")]
mod logging;
#[cfg(target_arch = "aarch64")]
mod menu;
mod notice;
#[cfg(target_arch = "aarch64")]
mod profiles;
#[cfg(target_arch = "aarch64")]
mod scale;
#[cfg(target_arch = "aarch64")]
mod screen;
#[cfg(target_arch = "aarch64")]
mod settings;
#[cfg(target_arch = "aarch64")]
mod sidebar;
#[cfg(target_arch = "aarch64")]
mod typing;
#[cfg(target_arch = "aarch64")]
mod ui;
#[cfg(target_arch = "aarch64")]
mod window;

#[cfg(target_arch = "aarch64")]
fn main() {
    notice::attach_terminal();
    app::main()
}

/// x86_64 主机的虚拟机模型还没写完；在那之前给出明确的说明，而不是编译不过或悄悄什么都不做。
#[cfg(not(target_arch = "aarch64"))]
fn main() {
    notice::attach_terminal();
    notice::fatal(
        "peregrine-player：x86_64 主机的虚拟机模型还在开发中，目前只支持 arm64 主机（Apple Silicon、Windows on ARM）。",
    );
    std::process::exit(2);
}
