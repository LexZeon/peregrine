//! 窗口外面的命令：macOS 的菜单栏，以及「退出」。
//!
//! winit 自带的 macOS 菜单只有几项英文，「Quit」还是直接结束进程——安卓来不及把数据写回磁盘。这里换成
//! 自己的菜单，所有命令（包括 ⌘Q、Dock 上的「退出」、注销关机时系统要求退出）都变成 [`UserEvent::Command`]
//! 发给窗口，走和关窗口一样的流程：先让安卓落盘再退出。
//! Windows 上不放菜单栏（和极简的界面不搭），同样的命令在侧边栏上；Alt+F4、关窗口一样是先落盘再退。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use winit::event_loop::EventLoopProxy;

use crate::window::UserEvent;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Quit,
    /// 打开 / 关上键位编辑。
    Editor,
    /// 在画面上显示 / 隐藏按键提示。
    Hints,
    Fullscreen,
    Back,
    Home,
    Recents,
    /// 打开安卓的应用列表（桌面上不一定有图标，比如用命令行装的游戏）。
    Apps,
    Screenshot,
    /// 打开 / 关上「文件」面板（把安卓里的文件取到电脑上）。
    Files,
    /// 电脑和安卓共用剪贴板（开 / 关）。
    Clipboard,
    /// 安卓转屏：横的转成竖的，竖的转回来。
    Rotate,
    /// 再开一个播放器（从启动器选另一台安卓）。
    NewWindow,
    /// 开始 / 停止录屏。
    Record,
    /// 打开 / 关上「定位」面板。
    Location,
    /// 换界面语言（菜单栏「语言」里的三项）。
    Language(crate::i18n::Choice),
}

impl Command {
    const ALL: [Command; 18] = [
        Command::Quit,
        Command::Editor,
        Command::Hints,
        Command::Fullscreen,
        Command::Back,
        Command::Home,
        Command::Recents,
        Command::Apps,
        Command::Screenshot,
        Command::Files,
        Command::Clipboard,
        Command::Rotate,
        Command::NewWindow,
        Command::Record,
        Command::Location,
        Command::Language(crate::i18n::Choice::Auto),
        Command::Language(crate::i18n::Choice::Zh),
        Command::Language(crate::i18n::Choice::En),
    ];

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn tag(self) -> isize {
        Command::ALL.iter().position(|&c| c == self).unwrap() as isize + 1
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn from_tag(tag: isize) -> Option<Command> {
        Command::ALL.get(usize::try_from(tag - 1).ok()?).copied()
    }
}

static PROXY: Mutex<Option<EventLoopProxy<UserEvent>>> = Mutex::new(None);

/// 发给正在跑的窗口；事件循环还没有（或已经结束）时返回 `false`。
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn send(command: Command) -> bool {
    PROXY.lock().unwrap().as_ref().is_some_and(|proxy| proxy.send_event(UserEvent::Command(command)).is_ok())
}

/// 建好事件循环后调用一次。
pub fn install(proxy: EventLoopProxy<UserEvent>) {
    *PROXY.lock().unwrap() = Some(proxy);
    #[cfg(target_os = "macos")]
    mac::install();
}

/// 换了界面语言后重建菜单栏（菜单项的字是建的时候定下的）。按键提示、共用剪贴板的勾照旧。
pub fn rebuild(hints: bool, clipboard: bool) {
    #[cfg(target_os = "macos")]
    {
        mac::build();
        mac::set_checked(Command::Hints, hints);
        mac::set_checked(Command::Clipboard, clipboard);
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (hints, clipboard);
}

/// 系统要这个程序退出（Dock 上的「退出」、注销、关机），正等着我们落盘后自己结束。
static SYSTEM_QUIT: AtomicBool = AtomicBool::new(false);

/// 这次退出是不是系统要的：是的话安卓落盘后要直接结束进程。
/// AppKit 这时在一个嵌套的运行循环里等回复，事件循环的 `exit()` 停不下它；结束进程系统就当退出完成了。
pub fn system_quit_pending() -> bool {
    SYSTEM_QUIT.load(Ordering::Acquire)
}

/// 菜单项前面的勾（「显示按键提示」）。
pub fn set_checked(command: Command, on: bool) {
    #[cfg(target_os = "macos")]
    mac::set_checked(command, on);
    #[cfg(not(target_os = "macos"))]
    let _ = (command, on);
}

#[cfg(target_os = "macos")]
mod mac {
    use std::cell::RefCell;

    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject, NSObject, Sel};
    use objc2::{declare_class, msg_send_id, mutability, sel, ClassType, DeclaredClass};
    use objc2_app_kit::{NSApplication, NSEventModifierFlags, NSMenu, NSMenuItem};
    use objc2_foundation::{MainThreadMarker, NSString};

    use super::Command;

    declare_class!(
        struct Target;

        unsafe impl ClassType for Target {
            type Super = NSObject;
            type Mutability = mutability::MainThreadOnly;
            const NAME: &'static str = "PeregrineMenuTarget";
        }

        impl DeclaredClass for Target {}

        unsafe impl Target {
            #[method(run:)]
            fn run(&self, sender: &NSMenuItem) {
                if let Some(command) = Command::from_tag(unsafe { sender.tag() }) {
                    super::send(command);
                }
            }
        }
    );

    /// 带勾的菜单项（「显示按键提示」、现在的语言），留着以后改状态。
    type Checkable = Vec<(Command, Retained<NSMenuItem>)>;

    thread_local! {
        /// 菜单项的目标对象要一直活着（菜单只弱引用它）。
        static KEEP: RefCell<Option<(Retained<Target>, Checkable)>> = const { RefCell::new(None) };
    }

    const CMD: NSEventModifierFlags = NSEventModifierFlags::NSEventModifierFlagCommand;
    const SHIFT: NSEventModifierFlags = NSEventModifierFlags::NSEventModifierFlagShift;
    const OPTION: NSEventModifierFlags = NSEventModifierFlags::NSEventModifierFlagOption;
    const CONTROL: NSEventModifierFlags = NSEventModifierFlags::NSEventModifierFlagControl;

    struct Builder<'a> {
        mtm: MainThreadMarker,
        target: &'a Target,
        checkable: Checkable,
    }

    impl Builder<'_> {
        fn item(
            &self,
            title: &str,
            action: Option<Sel>,
            key: &str,
            mask: NSEventModifierFlags,
        ) -> Retained<NSMenuItem> {
            let item = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    self.mtm.alloc(),
                    &NSString::from_str(title),
                    action,
                    &NSString::from_str(key),
                )
            };
            if !key.is_empty() {
                item.setKeyEquivalentModifierMask(mask);
            }
            item
        }

        /// 系统自带的动作（隐藏、最小化……），发给响应链。
        fn system(&self, menu: &NSMenu, title: &str, action: Sel, key: &str, mask: NSEventModifierFlags) {
            menu.addItem(&self.item(title, Some(action), key, mask));
        }

        fn command(&mut self, menu: &NSMenu, title: &str, command: Command, key: &str, mask: NSEventModifierFlags) {
            let item = self.item(title, Some(sel!(run:)), key, mask);
            unsafe {
                item.setTarget(Some(self.target as &AnyObject));
                item.setTag(command.tag());
            }
            if let Command::Language(choice) = command {
                unsafe { item.setState((choice == crate::i18n::choice()) as isize) };
            }
            if matches!(command, Command::Hints | Command::Clipboard) {
                self.checkable.push((command, item.clone()));
            }
            menu.addItem(&item);
        }

        fn submenu(&self, main: &NSMenu, title: &str) -> Retained<NSMenu> {
            let menu = unsafe { NSMenu::initWithTitle(self.mtm.alloc(), &NSString::from_str(title)) };
            let item = NSMenuItem::new(self.mtm);
            item.setSubmenu(Some(&menu));
            main.addItem(&item);
            menu
        }

        /// 菜单里的子菜单（应用菜单里的「语言」）。
        fn nested(&self, parent: &NSMenu, title: &str) -> Retained<NSMenu> {
            let menu = unsafe { NSMenu::initWithTitle(self.mtm.alloc(), &NSString::from_str(title)) };
            let item = self.item(title, None, "", CMD);
            item.setSubmenu(Some(&menu));
            parent.addItem(&item);
            menu
        }

        fn separator(&self, menu: &NSMenu) {
            menu.addItem(&NSMenuItem::separatorItem(self.mtm));
        }
    }

    pub fn install() {
        build();
        hook_terminate();
    }

    /// 按现在的界面语言建整条菜单栏（换语言时再建一次）。
    pub fn build() {
        let Some(mtm) = MainThreadMarker::new() else { return };
        let app = NSApplication::sharedApplication(mtm);
        let target: Retained<Target> = unsafe { msg_send_id![mtm.alloc::<Target>(), init] };
        let mut b = Builder { mtm, target: &target, checkable: Vec::new() };
        let main = NSMenu::new(mtm);

        // 第一个菜单的标题由系统换成应用名。
        let menu = b.submenu(&main, "Peregrine");
        b.system(&menu, t!("关于 Peregrine", "About Peregrine"), sel!(orderFrontStandardAboutPanel:), "", CMD);
        b.separator(&menu);
        // 「语言」放在应用菜单里：不管现在是哪种文字，都在同一个位置找得到。
        let language = b.nested(&menu, "语言 / Language");
        for choice in crate::i18n::Choice::ALL {
            b.command(&language, &choice.label(), Command::Language(choice), "", CMD);
        }
        b.separator(&menu);
        b.system(&menu, t!("隐藏 Peregrine", "Hide Peregrine"), sel!(hide:), "h", CMD);
        b.system(&menu, t!("隐藏其他", "Hide Others"), sel!(hideOtherApplications:), "h", CMD | OPTION);
        b.system(&menu, t!("全部显示", "Show All"), sel!(unhideAllApplications:), "", CMD);
        b.separator(&menu);
        b.command(&menu, t!("退出 Peregrine", "Quit Peregrine"), Command::Quit, "q", CMD);

        let menu = b.submenu(&main, t!("安卓", "Android"));
        b.command(&menu, t!("再开一台安卓…", "Open Another Android…"), Command::NewWindow, "n", CMD);
        b.separator(&menu);
        b.command(&menu, t!("返回", "Back"), Command::Back, "[", CMD);
        b.command(&menu, t!("主屏幕", "Home"), Command::Home, "h", CMD | SHIFT);
        b.command(&menu, t!("旋转屏幕", "Rotate Screen"), Command::Rotate, "r", CMD);
        b.command(&menu, t!("最近任务", "Recents"), Command::Recents, "r", CMD | SHIFT);
        b.command(&menu, t!("所有应用", "All Apps"), Command::Apps, "a", CMD | SHIFT);
        b.separator(&menu);
        b.command(&menu, t!("截图", "Screenshot"), Command::Screenshot, "s", CMD | SHIFT);
        b.command(&menu, t!("开始 / 停止录屏", "Start / Stop Recording"), Command::Record, "r", CMD | OPTION);
        b.command(&menu, t!("安卓里的文件…", "Files on Android…"), Command::Files, "o", CMD | SHIFT);
        b.command(&menu, t!("定位…", "Location…"), Command::Location, "l", CMD | SHIFT);
        b.command(&menu, t!("和电脑共用剪贴板", "Share Clipboard with This Computer"), Command::Clipboard, "", CMD);

        let menu = b.submenu(&main, t!("键位", "Keys"));
        b.command(&menu, t!("编辑键位…", "Edit Key Mapping…"), Command::Editor, "k", CMD);
        b.command(&menu, t!("显示按键提示", "Show Key Hints"), Command::Hints, "/", CMD);

        let menu = b.submenu(&main, t!("窗口", "Window"));
        b.system(&menu, t!("最小化", "Minimize"), sel!(performMiniaturize:), "m", CMD);
        b.system(&menu, t!("缩放", "Zoom"), sel!(performZoom:), "", CMD);
        b.command(&menu, t!("全屏", "Full Screen"), Command::Fullscreen, "f", CMD | CONTROL);
        unsafe { app.setWindowsMenu(Some(&menu)) };

        app.setMainMenu(Some(&main));
        let checkable = std::mem::take(&mut b.checkable);
        KEEP.with(|keep| *keep.borrow_mut() = Some((target, checkable)));
    }

    pub fn set_checked(command: Command, on: bool) {
        KEEP.with(|keep| {
            if let Some((_, items)) = keep.borrow().as_ref() {
                for (c, item) in items {
                    if *c == command {
                        unsafe { item.setState(on as isize) };
                    }
                }
            }
        });
    }

    /// Dock 上的「退出」、注销关机时，系统直接给 NSApp 发 `terminate:`，winit 的应用代理没有拦，进程会被直接结束。
    /// 给它补上 `applicationShouldTerminate:`：答「等一下」，走自己的退出流程，安卓落盘后结束进程。
    /// 不能答「不退」：那样注销、关机会被这个程序取消掉。
    fn hook_terminate() {
        extern "C" fn should_terminate(_this: *mut AnyObject, _cmd: Sel, _sender: *mut AnyObject) -> usize {
            // NSTerminateNow = 1，NSTerminateLater = 2。窗口还没开（或已经关了）时就让系统直接退。
            if super::send(Command::Quit) {
                super::SYSTEM_QUIT.store(true, super::Ordering::Release);
                2
            } else {
                1
            }
        }
        let Some(class) = AnyClass::get("WinitApplicationDelegate") else {
            log::warn!("找不到 winit 的应用代理，Dock 上的「退出」不会先让安卓落盘");
            return;
        };
        let imp: unsafe extern "C" fn(*mut AnyObject, Sel, *mut AnyObject) -> usize = should_terminate;
        // SAFETY：签名和类型编码 `Q@:@`（返回 NSUInteger，参数 self、_cmd、sender）一致；只在主线程、启动时加一次。
        let added = unsafe {
            objc2::ffi::class_addMethod(
                class as *const AnyClass as *mut objc2::ffi::objc_class,
                sel!(applicationShouldTerminate:).as_ptr(),
                Some(std::mem::transmute::<
                    unsafe extern "C" fn(*mut AnyObject, Sel, *mut AnyObject) -> usize,
                    unsafe extern "C" fn(),
                >(imp)),
                c"Q@:@".as_ptr(),
            )
        };
        if added == objc2::ffi::NO {
            log::debug!("winit 的应用代理已经有 applicationShouldTerminate:，不再替换");
        }
    }
}
