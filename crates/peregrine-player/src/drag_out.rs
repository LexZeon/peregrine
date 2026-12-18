//! macOS：把「文件」面板里的一项拖出窗口，放到访达、桌面（或别的收文件的应用）就存到那里。
//!
//! 用 AppKit 的「文件承诺」（`NSFilePromiseProvider`）：拖的时候只带着文件名和类型，松手后对方告诉我们
//! 存到哪，这时才从安卓里取（`files::fetch`，在我们自己的后台队列上，不卡窗口）。访达在取的时候显示进度，
//! 画面下方的卡片也显示。拖到别处（窗口自己、Dock 上不收文件的地方）松手就是什么都不做。

#[cfg(target_os = "macos")]
pub use mac::start;

/// 别的系统上不能往外拖（面板里只有「存到下载」）。
#[cfg(not(target_os = "macos"))]
pub fn start(
    _window: &winit::window::Window,
    _adb: std::net::SocketAddr,
    _entry: crate::files::Entry,
    _report: impl Fn(crate::file_drop::Status) + Send + 'static,
) -> bool {
    false
}

/// 按扩展名给拖出去的文件报一个类型（UTI）：照片、视频拖进「照片」这类只收某些类型的应用时要对得上。
/// 认不出来的报最笼统的 `public.data`，访达都收。
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn type_identifier(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "jpg" | "jpeg" => "public.jpeg",
        "png" => "public.png",
        "gif" => "com.compuserve.gif",
        "heic" => "public.heic",
        "webp" => "org.webmproject.webp",
        "mp4" => "public.mpeg-4",
        "mov" => "com.apple.quicktime-movie",
        "mp3" => "public.mp3",
        "m4a" => "com.apple.m4a-audio",
        "wav" => "com.microsoft.waveform-audio",
        "pdf" => "com.adobe.pdf",
        "txt" => "public.plain-text",
        "zip" => "public.zip-archive",
        "apk" => "com.android.package-archive",
        _ => "public.data",
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use std::net::SocketAddr;
    use std::sync::Mutex;

    use block2::Block;
    use objc2::rc::Retained;
    use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
    use objc2::{declare_class, msg_send_id, mutability, ClassType, DeclaredClass};
    use objc2_app_kit::{
        NSApplication, NSDragOperation, NSDraggingContext, NSDraggingItem, NSDraggingSession, NSDraggingSource,
        NSEventType, NSFilePromiseProvider, NSFilePromiseProviderDelegate, NSView, NSWorkspace,
    };
    use objc2_foundation::{
        MainThreadMarker, NSArray, NSError, NSOperationQueue, NSPoint, NSRect, NSSize, NSString, NSURL,
    };
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use winit::window::Window;

    use crate::file_drop::Status;
    use crate::files::{self, Entry};

    /// 一次拖动要记住的东西。松手后 AppKit 在我们的后台队列上回调取文件，所以都得能跨线程用。
    pub struct Promise {
        adb: SocketAddr,
        entry: Entry,
        report: Mutex<Box<dyn Fn(Status) + Send>>,
        queue: Retained<NSOperationQueue>,
    }

    declare_class!(
        /// 既是拖动的来源（`NSDraggingSource`），也是文件承诺的代理。
        struct DragOut;

        unsafe impl ClassType for DragOut {
            type Super = NSObject;
            type Mutability = mutability::MainThreadOnly;
            const NAME: &'static str = "PeregrineDragOut";
        }

        impl DeclaredClass for DragOut {
            type Ivars = Promise;
        }

        unsafe impl NSObjectProtocol for DragOut {}

        unsafe impl NSDraggingSource for DragOut {
            #[method(draggingSession:sourceOperationMaskForDraggingContext:)]
            fn operation_mask(&self, _session: &NSDraggingSession, context: NSDraggingContext) -> NSDragOperation {
                // 拖回自己的窗口里没意义。
                if context == NSDraggingContext::WithinApplication {
                    NSDragOperation::None
                } else {
                    NSDragOperation::Copy
                }
            }

            #[method(draggingSession:endedAtPoint:operation:)]
            fn ended(&self, _session: &NSDraggingSession, _at: NSPoint, operation: NSDragOperation) {
                // 没放下（拖回来了、按了 Esc）：不会再有取文件的回调，这里就放掉。
                if operation == NSDragOperation::None {
                    release(self);
                }
            }
        }

        unsafe impl NSFilePromiseProviderDelegate for DragOut {
            #[method_id(filePromiseProvider:fileNameForType:)]
            fn file_name(&self, _provider: &NSFilePromiseProvider, _type: &NSString) -> Retained<NSString> {
                NSString::from_str(&self.ivars().entry.name)
            }

            /// 在 `queue` 上调（见 `operationQueueForFilePromiseProvider:`），可以放心等。
            #[method(filePromiseProvider:writePromiseToURL:completionHandler:)]
            fn write(&self, _provider: &NSFilePromiseProvider, url: &NSURL, done: &Block<dyn Fn(*mut NSError)>) {
                let promise = self.ivars();
                let ok = match unsafe { url.path() } {
                    Some(path) => {
                        let report = |status| (promise.report.lock().unwrap_or_else(|e| e.into_inner()))(status);
                        files::fetch(promise.adb, &promise.entry, std::path::Path::new(&path.to_string()), &report)
                    }
                    None => false,
                };
                if ok {
                    done.call((std::ptr::null_mut(),));
                } else {
                    // 访达据此提示「没能完成」，并删掉它为这个文件占的位置。
                    let error = unsafe {
                        NSError::errorWithDomain_code_userInfo(&NSString::from_str("PeregrineDragOut"), 1, None)
                    };
                    done.call((Retained::as_ptr(&error) as *mut NSError,));
                }
                release(self);
            }

            #[method_id(operationQueueForFilePromiseProvider:)]
            fn queue(&self, _provider: &NSFilePromiseProvider) -> Retained<NSOperationQueue> {
                self.ivars().queue.clone()
            }
        }
    );

    /// 正在拖、正在取的那些（指针，各多持有一次引用）。文件承诺只弱引用代理，得有人留着它，
    /// 直到取完了（或者没放下）。
    static ACTIVE: Mutex<Vec<usize>> = Mutex::new(Vec::new());

    fn keep(object: &Retained<DragOut>) {
        let raw = Retained::into_raw(object.clone()) as usize;
        ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).push(raw);
    }

    fn release(object: &DragOut) {
        let raw = object as *const DragOut as usize;
        let mut active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = active.iter().position(|&p| p == raw) {
            active.swap_remove(i);
            drop(active);
            // SAFETY：这个指针是 `keep` 里 `into_raw` 出来的那一次引用，只放一次（已经从表里拿掉了）。
            drop(unsafe { Retained::from_raw(raw as *mut DragOut) });
        }
    }

    /// 在鼠标按着、刚挪动的时候调用（窗口事件处理里，那时 AppKit 的「当前事件」就是这次拖动）。
    /// 开始了返回 `true`；之后鼠标松开的事件窗口收不到了，调用方自己当作松开。
    pub fn start(window: &Window, adb: SocketAddr, entry: Entry, report: impl Fn(Status) + Send + 'static) -> bool {
        let Some(mtm) = MainThreadMarker::new() else { return false };
        let view = match window.window_handle().map(|h| h.as_raw()) {
            Ok(RawWindowHandle::AppKit(h)) => h.ns_view.as_ptr() as *const NSView,
            _ => return false,
        };
        // SAFETY：winit 的窗口还在，它的内容视图也就在。
        let view = unsafe { &*view };
        let app = NSApplication::sharedApplication(mtm);
        let Some(event) = app.currentEvent() else { return false };
        let kind = unsafe { event.r#type() };
        if kind != NSEventType::LeftMouseDragged && kind != NSEventType::LeftMouseDown {
            log::debug!("往外拖：当前事件不是鼠标拖动（{kind:?}），这次不拖");
            return false;
        }

        let type_id = NSString::from_str(super::type_identifier(&entry.name));
        let ext = entry.name.rsplit_once('.').map_or("", |(_, e)| e).to_string();
        let promise = Promise { adb, entry, report: Mutex::new(Box::new(report)), queue: unsafe { NSOperationQueue::new() } };
        let source = mtm.alloc::<DragOut>().set_ivars(promise);
        let source: Retained<DragOut> = unsafe { msg_send_id![super(source), init] };
        let provider = unsafe {
            NSFilePromiseProvider::initWithFileType_delegate(
                NSFilePromiseProvider::alloc(),
                &type_id,
                ProtocolObject::from_ref(&*source),
            )
        };
        let item = unsafe { NSDraggingItem::initWithPasteboardWriter(mtm.alloc(), ProtocolObject::from_ref(&*provider)) };
        // 跟着光标的是这类文件在访达里的图标。
        #[allow(deprecated)]
        let icon = unsafe { NSWorkspace::sharedWorkspace().iconForFileType(&NSString::from_str(&ext)) };
        let at = view.convertPoint_fromView(unsafe { event.locationInWindow() }, None);
        let size = 48.0;
        let frame = NSRect::new(NSPoint::new(at.x - size / 2.0, at.y - size / 2.0), NSSize::new(size, size));
        unsafe { item.setDraggingFrame_contents(frame, Some(&icon)) };
        keep(&source);
        let items = NSArray::from_vec(vec![item]);
        unsafe { view.beginDraggingSessionWithItems_event_source(&items, &event, ProtocolObject::from_ref(&*source)) };
        true
    }

    #[cfg(test)]
    mod tests {
        use objc2::runtime::AnyProtocol;
        use objc2::{sel, ClassType};

        #[test]
        fn the_drag_source_class_registers_and_speaks_both_protocols() {
            // 注册时（调试构建）objc2 会核对每个方法的签名和协议里的一致，对不上就 panic：别等到真拖的时候。
            let class = super::DragOut::class();
            assert!(class.conforms_to(AnyProtocol::get("NSDraggingSource").unwrap()));
            // 文件承诺的代理协议在运行时里不一定有协议对象（没人用 @protocol 引用过它）；AppKit 按方法名调，核对方法在不在。
            for selector in [
                sel!(filePromiseProvider:fileNameForType:),
                sel!(filePromiseProvider:writePromiseToURL:completionHandler:),
                sel!(operationQueueForFilePromiseProvider:),
                sel!(draggingSession:endedAtPoint:operation:),
            ] {
                assert!(class.instance_method(selector).is_some(), "{selector:?}");
            }
            assert_eq!(super::super::type_identifier("IMG_1.JPG"), "public.jpeg");
            assert_eq!(super::super::type_identifier("noext"), "public.data");
        }

        /// 扮演访达：走松手后 AppKit 会调的那条路（问文件名、在我们的队列上写到指定位置、等完成回调），
        /// 对着一台真在运行的安卓。真拖要动鼠标，自动化测试里做不了。
        #[test]
        #[ignore = "要一台在运行的安卓：PEREGRINE_TEST_ADB=127.0.0.1:端口 PEREGRINE_TEST_REMOTE=安卓里的文件"]
        fn a_promised_file_is_fetched_where_the_receiver_asks() {
            use std::sync::mpsc;

            use block2::RcBlock;
            use objc2::rc::Retained;
            use objc2::runtime::ProtocolObject;
            use objc2::{msg_send, msg_send_id};
            use objc2_app_kit::NSFilePromiseProvider;
            use objc2_foundation::{MainThreadMarker, NSError, NSOperationQueue, NSString, NSURL};

            let adb = std::env::var("PEREGRINE_TEST_ADB").unwrap().parse().unwrap();
            let remote = std::env::var("PEREGRINE_TEST_REMOTE").unwrap();
            let name = remote.rsplit('/').next().unwrap().to_string();
            let entry = crate::files::Entry { remote: remote.clone(), name: name.clone(), size: 0, mtime: 0 };
            let (status_tx, status_rx) = mpsc::channel();
            let status_tx = std::sync::Mutex::new(status_tx);
            let report = move |s| status_tx.lock().unwrap().send(s).unwrap();
            let promise = super::Promise {
                adb,
                entry,
                report: std::sync::Mutex::new(Box::new(report)),
                queue: unsafe { NSOperationQueue::new() },
            };
            // SAFETY：只是建对象、调回调，不碰界面。
            let mtm = unsafe { MainThreadMarker::new_unchecked() };
            let source = mtm.alloc::<super::DragOut>().set_ivars(promise);
            let source: Retained<super::DragOut> = unsafe { msg_send_id![super(source), init] };
            let provider = unsafe {
                NSFilePromiseProvider::initWithFileType_delegate(
                    NSFilePromiseProvider::alloc(),
                    &NSString::from_str("public.data"),
                    ProtocolObject::from_ref(&*source),
                )
            };
            let offered: Retained<NSString> = unsafe {
                msg_send_id![&*source, filePromiseProvider: &*provider, fileNameForType: &*NSString::from_str("public.data")]
            };
            assert_eq!(offered.to_string(), name);

            let dir = std::env::temp_dir().join(format!("peregrine-promise-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let target = dir.join(&name);
            let url = unsafe { NSURL::fileURLWithPath(&NSString::from_str(&target.to_string_lossy())) };
            let (done_tx, done_rx) = mpsc::channel();
            let done = RcBlock::new(move |error: *mut NSError| done_tx.send(error.is_null()).unwrap());
            let started = std::time::Instant::now();
            let _: () = unsafe {
                msg_send![&*source, filePromiseProvider: &*provider, writePromiseToURL: &*url, completionHandler: &*done]
            };
            assert!(done_rx.recv().unwrap(), "完成回调报了错");
            let bytes = std::fs::metadata(&target).unwrap().len();
            eprintln!("取出 {bytes} 字节，用时 {:?}", started.elapsed());
            let last = status_rx.try_iter().last().unwrap();
            assert!(matches!(last, crate::file_drop::Status::Done(ref d) if d.ok), "{last:?}");

            // 安卓里没有的文件：完成回调带错误，目标位置不留东西。
            let missing = dir.join("missing.bin");
            let source2 = mtm.alloc::<super::DragOut>().set_ivars(super::Promise {
                adb,
                entry: crate::files::Entry { remote: "/sdcard/没有这个文件".into(), name: "missing.bin".into(), size: 0, mtime: 0 },
                report: std::sync::Mutex::new(Box::new(|_| {})),
                queue: unsafe { NSOperationQueue::new() },
            });
            let source2: Retained<super::DragOut> = unsafe { msg_send_id![super(source2), init] };
            let url = unsafe { NSURL::fileURLWithPath(&NSString::from_str(&missing.to_string_lossy())) };
            let (tx, rx) = mpsc::channel();
            let done = RcBlock::new(move |error: *mut NSError| tx.send(error.is_null()).unwrap());
            let _: () = unsafe {
                msg_send![&*source2, filePromiseProvider: &*provider, writePromiseToURL: &*url, completionHandler: &*done]
            };
            assert!(!rx.recv().unwrap());
            assert!(!missing.exists());
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }
}
