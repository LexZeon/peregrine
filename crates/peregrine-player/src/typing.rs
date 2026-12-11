//! 安卓里的输入框有焦点时，电脑键盘用来打字（不再当游戏键位）：电脑上的输入法打出来的字经
//! 「用电脑的输入法」（见 `peregrine_runtime::ime`）交给输入框，退格、回车、方向键这些照常当按键送进去。
//!
//! winit 报字有三条路：
//! - 输入法拼写中、选字上屏：`Ime::Preedit`、`Ime::Commit`；
//! - 普通按键直接出字：按键事件里的 `text`；
//! - macOS 上输入法不经过拼写直接上屏的字（中文标点「，。」、表情与符号面板里点的字）：winit 把它们丢了，
//!   按键事件里只有键盘上原本的字符（「,」）。这里在 winit 的视图上接一下 `insertText:`，自己收下这些字。

use winit::event::KeyEvent;
use winit::keyboard::{Key, ModifiersState, NamedKey};

/// 这次按键打出来的字（要交给输入框的），没有就是 `None`（当按键送进去，或者什么都不做）。
pub fn text_of(event: &KeyEvent, modifiers: ModifiersState) -> Option<&str> {
    // Ctrl、Cmd 组合键是快捷键（Ctrl+A 全选……），不是字。
    if modifiers.control_key() || modifiers.super_key() {
        return None;
    }
    let text = event.text.as_deref()?;
    (!text.is_empty() && !text.chars().any(char::is_control)).then_some(text)
}

/// 输入法正在处理的按键（Windows 上拼写时的 VK_PROCESSKEY）：不是给程序的，什么都不做。
pub fn is_ime_key(event: &KeyEvent) -> bool {
    event.logical_key == Key::Named(NamedKey::Process)
}

#[cfg(target_os = "macos")]
pub use mac::{install, installed, take_inserted};

#[cfg(not(target_os = "macos"))]
pub fn install() {}

/// 按键出的字是不是另外从 [`take_inserted`] 来（macOS 上接好了 `insertText:` 时是）。
#[cfg(not(target_os = "macos"))]
pub fn installed() -> bool {
    false
}

#[cfg(not(target_os = "macos"))]
pub fn take_inserted() -> Vec<String> {
    Vec::new()
}

#[cfg(target_os = "macos")]
mod mac {
    use std::cell::RefCell;
    use std::sync::OnceLock;

    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject, Sel};
    use objc2::{msg_send, msg_send_id, sel};
    use objc2_foundation::NSString;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Range {
        location: usize,
        length: usize,
    }

    type InsertText = unsafe extern "C" fn(*mut AnyObject, Sel, *mut AnyObject, Range);

    /// winit 原来的 `insertText:replacementRange:`。
    static ORIGINAL: OnceLock<Option<InsertText>> = OnceLock::new();

    thread_local! {
        /// 没经过拼写、直接上屏的字，等窗口事件处理时取走。只在主线程上用。
        static INSERTED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }

    /// 在 winit 的视图类上接管 `insertText:replacementRange:`。要在第一个窗口建好之后调用（视图类那时才注册），
    /// 只接一次。
    pub fn install() {
        ORIGINAL.get_or_init(|| {
            let Some(class) = AnyClass::get("WinitView") else {
                log::warn!("找不到 winit 的视图类，中文标点会打成英文标点");
                return None;
            };
            let replacement: InsertText = insert_text;
            // SAFETY：替换的实现和原来的签名一致（self、_cmd、文字、范围，无返回值）；只在主线程上换一次。
            unsafe {
                let method = objc2::ffi::class_getInstanceMethod(
                    class as *const AnyClass as *const objc2::ffi::objc_class,
                    sel!(insertText:replacementRange:).as_ptr(),
                );
                if method.is_null() {
                    log::warn!("winit 的视图没有 insertText:replacementRange:");
                    return None;
                }
                let previous = objc2::ffi::method_setImplementation(
                    method,
                    Some(std::mem::transmute::<InsertText, unsafe extern "C" fn()>(replacement)),
                );
                previous.map(|imp| std::mem::transmute::<unsafe extern "C" fn(), InsertText>(imp))
            }
        });
    }

    pub fn installed() -> bool {
        ORIGINAL.get().is_some_and(Option::is_some)
    }

    /// 取走攒下的字。
    pub fn take_inserted() -> Vec<String> {
        INSERTED.with(|inserted| std::mem::take(&mut *inserted.borrow_mut()))
    }

    extern "C" fn insert_text(this: *mut AnyObject, cmd: Sel, string: *mut AnyObject, range: Range) {
        // SAFETY：this 是 winit 的视图，string 是 NSString 或 NSAttributedString（NSTextInputClient 的约定）。
        unsafe {
            // 有拼写中的字时是「选字上屏」，winit 自己报 Ime::Commit。
            let marked: bool = msg_send![this, hasMarkedText];
            if !marked && !string.is_null() {
                if let Some(text) = plain_text(string).filter(|t| !t.is_empty() && !t.chars().any(char::is_control)) {
                    INSERTED.with(|inserted| inserted.borrow_mut().push(text));
                }
            }
            if let Some(Some(original)) = ORIGINAL.get() {
                original(this, cmd, string, range);
            }
        }
    }

    unsafe fn plain_text(string: *mut AnyObject) -> Option<String> {
        let object = &*string;
        let attributed = AnyClass::get("NSAttributedString")?;
        let is_attributed: bool = msg_send![object, isKindOfClass: attributed];
        if is_attributed {
            let plain: Option<Retained<NSString>> = msg_send_id![object, string];
            plain.map(|plain| plain.to_string())
        } else {
            Some((*(string as *const NSString)).to_string())
        }
    }
}
