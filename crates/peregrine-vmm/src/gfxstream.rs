//! gfxstream 主机渲染器：客户机的 GLES / Vulkan 命令流在这里用主机 GPU 执行。
//!
//! 渲染器是 AOSP 的 `libgfxstream_backend`（C 接口 `stream_renderer_*`，见上游
//! `host/include/gfxstream/virtio-gpu-gfxstream-renderer.h`）。它不随我们编译：运行时按路径加载，
//! 找不到就只能用软件渲染，模拟器本身照常编译、照常启动。
//!
//! 渲染器是进程级的单例（库里全是全局状态），所以这里也只初始化一次；虚拟机重启时设备把自己的
//! 上下文和资源清掉，渲染器留着。
//!
//! macOS 上主机 Vulkan 走 MoltenVK（或 KosmicKrisp），由库在初始化时按 `ANDROID_EMU_VK_LOADER_PATH`
//! 找到；我们在初始化前替它挑一个（见 [`prepare_vulkan_env`]）。

use std::ffi::{c_char, c_int, c_void, CStr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// 和 C 的 `struct iovec` 布局相同（unix 上就是它；Windows 上头文件自己定义了同样的结构）。
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Iovec {
    pub base: *mut c_void,
    pub len: usize,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ResourceCreateArgs {
    pub handle: u32,
    pub target: u32,
    pub format: u32,
    pub bind: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub array_size: u32,
    pub last_level: u32,
    pub nr_samples: u32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Box3d {
    pub x: u32,
    pub y: u32,
    pub z: u32,
    pub w: u32,
    pub h: u32,
    pub d: u32,
}

/// 栅栏：渲染器做完它之前提交的工作后，带着同样的内容回调 [`Renderer::set_fence_handler`] 给的函数。
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Fence {
    pub flags: u32,
    pub fence_id: u64,
    pub ctx_id: u32,
    pub ring_idx: u8,
}

pub const FLAG_FENCE: u32 = 1 << 0;
pub const FLAG_FENCE_RING_IDX: u32 = 1 << 1;

#[repr(C)]
struct Param {
    key: u64,
    value: u64,
}

const PARAM_USER_DATA: u64 = 1;
const PARAM_RENDERER_FLAGS: u64 = 2;
const PARAM_FENCE_CALLBACK: u64 = 3;
const PARAM_WIN0_WIDTH: u64 = 4;
const PARAM_WIN0_HEIGHT: u64 = 5;
const PARAM_DEBUG_CALLBACK: u64 = 6;
/// gfxstream 的特性开关，形如 `"名字:enabled,名字:disabled"`（unstable 头文件里的 `STREAM_RENDERER_PARAM_RENDERER_FEATURES`）。
const PARAM_RENDERER_FEATURES: u64 = 11;

/// 渲染器标志位（`enum RendererFlags`）。
pub const RENDERER_USE_EGL: u64 = 1 << 0;
pub const RENDERER_USE_SURFACELESS: u64 = 1 << 3;
pub const RENDERER_USE_GLES: u64 = 1 << 4;
pub const RENDERER_USE_VK: u64 = 1 << 5;
/// 渲染器自己建 Vulkan 交换链，能直接画到窗口上（[`Renderer::attach_window`] 要它）。
pub const RENDERER_VULKAN_NATIVE_SWAPCHAIN: u64 = 1 << 8;

#[repr(C)]
struct Command {
    ctx_id: u32,
    cmd_size: u32,
    cmd: *mut u8,
    num_in_fences: u32,
    fences: *mut c_void,
}

#[repr(C)]
struct CreateBlob {
    blob_mem: u32,
    blob_flags: u32,
    blob_id: u64,
    size: u64,
}

#[repr(C)]
struct Debug {
    debug_type: u32,
    message: *const c_char,
}

/// capset 编号（`virtgpu_gfxstream_protocol.h`）。
pub const CAPSET_GFXSTREAM_VULKAN: u32 = 3;
pub const CAPSET_GFXSTREAM_GLES: u32 = 8;
pub const CAPSET_GFXSTREAM_COMPOSER: u32 = 9;

type FenceCallback = unsafe extern "C" fn(*mut c_void, *mut Fence);
type DebugCallback = unsafe extern "C" fn(*mut c_void, *mut Debug);

/// 从库里取出来的函数。名字和 C 接口一一对应。
struct Api {
    init: unsafe extern "C" fn(*mut Param, u64) -> c_int,
    resource_create: unsafe extern "C" fn(*mut ResourceCreateArgs, *mut Iovec, u32) -> c_int,
    resource_unref: unsafe extern "C" fn(u32),
    context_destroy: unsafe extern "C" fn(u32),
    submit_cmd: unsafe extern "C" fn(*mut Command) -> c_int,
    transfer_read_iov: unsafe extern "C" fn(u32, u32, u32, u32, u32, *mut Box3d, u64, *mut Iovec, c_int) -> c_int,
    transfer_write_iov:
        unsafe extern "C" fn(u32, u32, c_int, u32, u32, *mut Box3d, u64, *mut Iovec, std::ffi::c_uint) -> c_int,
    get_cap_set: unsafe extern "C" fn(u32, *mut u32, *mut u32),
    fill_caps: unsafe extern "C" fn(u32, u32, *mut c_void),
    resource_attach_iov: unsafe extern "C" fn(c_int, *mut Iovec, c_int) -> c_int,
    resource_detach_iov: unsafe extern "C" fn(c_int, *mut *mut Iovec, *mut c_int),
    ctx_attach_resource: unsafe extern "C" fn(c_int, c_int),
    ctx_detach_resource: unsafe extern "C" fn(c_int, c_int),
    create_blob: unsafe extern "C" fn(u32, u32, *const CreateBlob, *const Iovec, u32, *const c_void) -> c_int,
    resource_map: unsafe extern "C" fn(u32, *mut *mut c_void, *mut u64) -> c_int,
    resource_unmap: unsafe extern "C" fn(u32) -> c_int,
    context_create: unsafe extern "C" fn(u32, u32, *const c_char, u32) -> c_int,
    create_fence: unsafe extern "C" fn(*const Fence) -> c_int,
    resource_map_info: unsafe extern "C" fn(u32, *mut u32) -> c_int,
    flush: unsafe extern "C" fn(u32),
    setup_window: Option<SetupWindow>,
    /// 我们给 gfxstream 打的补丁加的（scripts/gfxstream-patches）：多一个 dpr 参数。没打补丁的库没有它。
    setup_window_with_dpr: Option<SetupWindowWithDpr>,
}

type SetupWindow = unsafe extern "C" fn(*mut c_void, i32, i32, i32, i32, i32, i32);
type SetupWindowWithDpr = unsafe extern "C" fn(*mut c_void, i32, i32, i32, i32, i32, i32, f32);

/// 渲染器直接画到窗口上时的位置：窗口内容区里的一块，单位是点（point），左上角为原点。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WindowRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    /// 每点几个像素（Retina 屏是 2）。
    pub scale: f32,
}

/// 已经初始化好的渲染器。
pub struct Renderer {
    api: Api,
    /// 库所在的路径（日志用）。
    pub path: PathBuf,
    /// 已经把窗口交给渲染器（[`Renderer::attach_window`]），扫描输出由它直接画上去。
    window: AtomicBool,
    /// 初始化时开了 [`RENDERER_VULKAN_NATIVE_SWAPCHAIN`]。没开时往窗口上画会让 gfxstream 直接中止进程。
    native_swapchain: bool,
}

/// 栅栏回调要找的人。渲染器是单例，回调也只有一个去处；设备每次激活时换成自己的。
type FenceHandler = Arc<dyn Fn(Fence) + Send + Sync>;
static FENCE_HANDLER: Mutex<Option<FenceHandler>> = Mutex::new(None);
static RENDERER: OnceLock<Result<Renderer, String>> = OnceLock::new();

unsafe extern "C" fn on_fence(_user: *mut c_void, fence: *mut Fence) {
    let Some(fence) = fence.as_ref().copied() else { return };
    let handler = FENCE_HANDLER.lock().unwrap().clone();
    if let Some(handler) = handler {
        handler(fence);
    }
}

unsafe extern "C" fn on_debug(_user: *mut c_void, debug: *mut Debug) {
    let Some(debug) = debug.as_ref() else { return };
    if debug.message.is_null() {
        return;
    }
    let message = CStr::from_ptr(debug.message).to_string_lossy();
    let message = message.trim_end();
    match debug.debug_type {
        1 => log::error!("gfxstream: {message}"),
        2 => log::warn!("gfxstream: {message}"),
        3 => log::info!("gfxstream: {message}"),
        _ => log::trace!("gfxstream: {message}"),
    }
}

/// 渲染器的初始化参数。
#[derive(Clone, Debug)]
pub struct Options {
    /// 库文件。`None` 时按 [`default_library`] 找。
    pub library: Option<PathBuf>,
    /// [`RENDERER_USE_VK`] 等标志。
    pub flags: u64,
    pub width: u32,
    pub height: u32,
}

/// 库文件的默认位置：环境变量 `PEREGRINE_GFXSTREAM_LIB`，否则和可执行文件放在一起。
pub fn default_library() -> PathBuf {
    if let Some(path) = std::env::var_os("PEREGRINE_GFXSTREAM_LIB") {
        return PathBuf::from(path);
    }
    let name = if cfg!(target_os = "macos") {
        "libgfxstream_backend.dylib"
    } else if cfg!(windows) {
        "gfxstream_backend.dll"
    } else {
        "libgfxstream_backend.so"
    };
    let dir = std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf)).unwrap_or_default();
    dir.join(name)
}

/// 结束进程。用过 gfxstream 时不跑 C++ 的静态析构：`exit()` 析构全局对象的时候，
/// gfxstream 自己的后台线程（比如清理客户机进程的那条）可能还在用它们，会段错误。
/// 显卡资源由系统随进程一起回收；标准输出、标准错误先刷掉。
pub fn exit(code: i32) -> ! {
    use std::io::Write;
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    if RENDERER.get().is_some_and(|r| r.is_ok()) {
        // SAFETY: 只是结束进程，不碰任何 Rust 状态。
        #[cfg(unix)]
        unsafe {
            libc::_exit(code)
        }
        // ExitProcess 会让各个 DLL 跑卸载通知（C++ 静态析构就在那里），和 exit() 一样有问题。
        #[cfg(windows)]
        unsafe {
            use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
            TerminateProcess(GetCurrentProcess(), code as u32);
        }
    }
    std::process::exit(code)
}

/// 初始化渲染器（整个进程只做一次；之后再调用返回同一个，参数被忽略）。
pub fn renderer(options: &Options) -> Result<&'static Renderer, String> {
    RENDERER.get_or_init(|| init(options)).as_ref().map_err(Clone::clone)
}

fn init(options: &Options) -> Result<Renderer, String> {
    let path = options.library.clone().unwrap_or_else(default_library);
    let lib = dynlib::open(&path).map_err(|e| format!("加载 {} 失败：{e}", path.display()))?;
    macro_rules! sym {
        ($name:literal) => {{
            let p = dynlib::symbol(lib, concat!($name, "\0"));
            if p.is_null() {
                return Err(format!("{} 里没有 {}", path.display(), $name));
            }
            // SAFETY：函数签名照头文件抄的，由下面的字段类型决定。
            #[allow(clippy::missing_transmute_annotations)]
            unsafe {
                std::mem::transmute::<*mut c_void, _>(p)
            }
        }};
    }
    let api = Api {
        init: sym!("stream_renderer_init"),
        resource_create: sym!("stream_renderer_resource_create"),
        resource_unref: sym!("stream_renderer_resource_unref"),
        context_destroy: sym!("stream_renderer_context_destroy"),
        submit_cmd: sym!("stream_renderer_submit_cmd"),
        transfer_read_iov: sym!("stream_renderer_transfer_read_iov"),
        transfer_write_iov: sym!("stream_renderer_transfer_write_iov"),
        get_cap_set: sym!("stream_renderer_get_cap_set"),
        fill_caps: sym!("stream_renderer_fill_caps"),
        resource_attach_iov: sym!("stream_renderer_resource_attach_iov"),
        resource_detach_iov: sym!("stream_renderer_resource_detach_iov"),
        ctx_attach_resource: sym!("stream_renderer_ctx_attach_resource"),
        ctx_detach_resource: sym!("stream_renderer_ctx_detach_resource"),
        create_blob: sym!("stream_renderer_create_blob"),
        resource_map: sym!("stream_renderer_resource_map"),
        resource_unmap: sym!("stream_renderer_resource_unmap"),
        context_create: sym!("stream_renderer_context_create"),
        create_fence: sym!("stream_renderer_create_fence"),
        resource_map_info: sym!("stream_renderer_resource_map_info"),
        flush: sym!("stream_renderer_flush"),
        setup_window: optional(lib, "gfxstream_backend_setup_window\0")
            // SAFETY：签名照头文件抄的。
            .map(|p| unsafe { std::mem::transmute::<*mut c_void, SetupWindow>(p) }),
        setup_window_with_dpr: optional(lib, "gfxstream_backend_setup_window_with_dpr\0")
            .map(|p| unsafe { std::mem::transmute::<*mut c_void, SetupWindowWithDpr>(p) }),
    };
    prepare_vulkan_env();
    let fence: FenceCallback = on_fence;
    let debug: DebugCallback = on_debug;
    let mut params = vec![
        Param { key: PARAM_USER_DATA, value: 0 },
        Param { key: PARAM_RENDERER_FLAGS, value: options.flags },
        Param { key: PARAM_FENCE_CALLBACK, value: fence as usize as u64 },
        Param { key: PARAM_WIN0_WIDTH, value: options.width as u64 },
        Param { key: PARAM_WIN0_HEIGHT, value: options.height as u64 },
        Param { key: PARAM_DEBUG_CALLBACK, value: debug as usize as u64 },
    ];
    // 对照试验用：环境变量 PEREGRINE_GFXSTREAM_FEATURES 原样交给 gfxstream（它在 init 里把字符串拷走）。
    let features = std::env::var("PEREGRINE_GFXSTREAM_FEATURES").ok().and_then(|f| std::ffi::CString::new(f).ok());
    if let Some(features) = &features {
        log::info!("gfxstream 特性：{}", features.to_string_lossy());
        params.push(Param { key: PARAM_RENDERER_FEATURES, value: features.as_ptr() as usize as u64 });
    }
    let r = unsafe { (api.init)(params.as_mut_ptr(), params.len() as u64) };
    if r != 0 {
        return Err(format!("stream_renderer_init 失败（{r}），详见 gfxstream 的日志"));
    }
    let native_swapchain = options.flags & RENDERER_VULKAN_NATIVE_SWAPCHAIN != 0;
    Ok(Renderer { api, path, window: AtomicBool::new(false), native_swapchain })
}

fn optional(lib: dynlib::Lib, name: &str) -> Option<*mut c_void> {
    let p = dynlib::symbol(lib, name);
    (!p.is_null()).then_some(p)
}

/// 主机的 Vulkan 驱动，用户用 `ANDROID_EMU_VK_LOADER_PATH` 指定了的以它为准。
/// macOS 上是 MoltenVK：依次找 peregrine 旁边、Homebrew 的两个位置，找到的交给 gfxstream。
/// Windows 上是显卡驱动装到系统目录的 `vulkan-1.dll`，gfxstream 自己加载，这里只用来报告有没有。
pub fn vulkan_driver() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("ANDROID_EMU_VK_LOADER_PATH") {
        return Some(PathBuf::from(path));
    }
    if cfg!(windows) {
        let root = std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
        let loader = root.join("System32").join("vulkan-1.dll");
        return loader.is_file().then_some(loader);
    }
    if !cfg!(target_os = "macos") {
        return None;
    }
    let exe_dir = std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf));
    exe_dir
        .iter()
        .map(|d| d.join("libMoltenVK.dylib"))
        .chain(["/opt/homebrew/lib/libMoltenVK.dylib", "/usr/local/lib/libMoltenVK.dylib"].map(PathBuf::from))
        .find(|p| p.exists())
}

/// 不初始化渲染器，只看用显卡渲染要的文件在不在（给 `doctor` 用）。
pub struct Probe {
    pub library: PathBuf,
    pub library_found: bool,
    /// 找到的 Vulkan：macOS 上是 MoltenVK，Windows 上是系统的 `vulkan-1.dll`（见 [`vulkan_driver`]）。
    pub vulkan: Option<PathBuf>,
    /// 缺东西时怎么补；齐了是 None。
    pub fix: Option<&'static str>,
}

pub fn probe() -> Probe {
    let library = default_library();
    let library_found = library.is_file();
    let vulkan = vulkan_driver();
    let fix = if cfg!(not(any(target_os = "macos", windows))) {
        Some("这个平台上还没接显卡渲染，目前用软件渲染")
    } else if !library_found {
        Some(if cfg!(windows) {
            "没有 gfxstream 的库：重新运行安装脚本并加 -WithGpu（需要 git 和 Python 3）"
        } else {
            "没有 gfxstream 的库：重新运行安装脚本并加 --with-gpu（需要 brew install meson ninja molten-vk）"
        })
    } else if vulkan.is_none() {
        Some(if cfg!(windows) {
            "没有找到 Vulkan（系统目录里的 vulkan-1.dll）：安装或更新显卡驱动"
        } else {
            "没有找到 MoltenVK：brew install molten-vk"
        })
    } else {
        None
    };
    Probe { library, library_found, vulkan, fix }
}

fn prepare_vulkan_env() {
    #[cfg(target_os = "macos")]
    {
        let set_default = |key: &str, value: &std::ffi::OsStr| {
            if std::env::var_os(key).is_none() {
                // 只在初始化渲染器时调用一次；gfxstream 在同一个调用里随后才读这些变量。
                std::env::set_var(key, value);
            }
        };
        if let Some(found) = vulkan_driver() {
            set_default("ANDROID_EMU_VK_LOADER_PATH", found.as_os_str());
        }
        // MoltenVK 默认用 Metal 参数缓冲区，gfxstream 的合成着色器在它上面转换失败（上游 CI 也这么关）。
        set_default("MVK_CONFIG_USE_METAL_ARGUMENT_BUFFERS", std::ffi::OsStr::new("0"));
        // MoltenVK 默认用「快速数学」编译着色器（允许近似计算、假设没有 NaN / 无穷大）。绝区零角色的脸因此每帧
        // 满是黑色和亮黄的噪点；关掉后同一个场景干干净净（2026-12-13，见 docs/research/gpu.md「绝区零建模闪黑」）。
        // 手机的显卡都按 IEEE 规则算，游戏也是照那个调的。
        set_default("MVK_CONFIG_FAST_MATH_ENABLED", std::ffi::OsStr::new("0"));
    }
}

/// 渲染器接口里的错误码（负的 errno 或其它非零值）。
pub type Status = c_int;

fn ok(r: c_int) -> Result<(), Status> {
    if r == 0 {
        Ok(())
    } else {
        Err(r)
    }
}

impl Renderer {
    /// 栅栏完成时调用 `handler`（在渲染器的线程上，要快）。`None` 表示不再关心。
    pub fn set_fence_handler(&self, handler: Option<FenceHandler>) {
        *FENCE_HANDLER.lock().unwrap() = handler;
    }

    /// capset 的 (最高版本, 字节数)。不支持的 capset 字节数是 0。
    pub fn capset_info(&self, id: u32) -> (u32, u32) {
        let (mut version, mut size) = (0, 0);
        unsafe { (self.api.get_cap_set)(id, &mut version, &mut size) };
        (version, size)
    }

    pub fn fill_caps(&self, id: u32, version: u32, out: &mut [u8]) {
        let (_, size) = self.capset_info(id);
        if (size as usize) <= out.len() && size > 0 {
            unsafe { (self.api.fill_caps)(id, version, out.as_mut_ptr().cast()) };
        }
    }

    pub fn context_create(&self, ctx: u32, name: &[u8], context_init: u32) -> Result<(), Status> {
        ok(unsafe { (self.api.context_create)(ctx, name.len() as u32, name.as_ptr().cast(), context_init) })
    }

    pub fn context_destroy(&self, ctx: u32) {
        unsafe { (self.api.context_destroy)(ctx) }
    }

    pub fn ctx_attach_resource(&self, ctx: u32, res: u32) {
        unsafe { (self.api.ctx_attach_resource)(ctx as c_int, res as c_int) }
    }

    pub fn ctx_detach_resource(&self, ctx: u32, res: u32) {
        unsafe { (self.api.ctx_detach_resource)(ctx as c_int, res as c_int) }
    }

    pub fn resource_create(&self, args: &mut ResourceCreateArgs) -> Result<(), Status> {
        ok(unsafe { (self.api.resource_create)(args, std::ptr::null_mut(), 0) })
    }

    pub fn resource_unref(&self, res: u32) {
        unsafe { (self.api.resource_unref)(res) }
    }

    /// # Safety
    /// `iovs` 指向的内存在 [`Renderer::resource_detach_iov`] 或资源释放之前一直有效。
    pub unsafe fn resource_attach_iov(&self, res: u32, iovs: &mut [Iovec]) -> Result<(), Status> {
        ok((self.api.resource_attach_iov)(res as c_int, iovs.as_mut_ptr(), iovs.len() as c_int))
    }

    pub fn resource_detach_iov(&self, res: u32) {
        unsafe { (self.api.resource_detach_iov)(res as c_int, std::ptr::null_mut(), std::ptr::null_mut()) }
    }

    #[allow(clippy::too_many_arguments)] // 和 C 接口一一对应
    pub fn transfer_write(
        &self,
        res: u32,
        ctx: u32,
        level: u32,
        stride: u32,
        layer_stride: u32,
        mut b: Box3d,
        offset: u64,
    ) -> Result<(), Status> {
        ok(unsafe {
            (self.api.transfer_write_iov)(
                res,
                ctx,
                level as c_int,
                stride,
                layer_stride,
                &mut b,
                offset,
                std::ptr::null_mut(),
                0,
            )
        })
    }

    /// 把资源里的一块读回它挂的后备内存；`into` 给了就读进这些主机内存（显示用）。
    #[allow(clippy::too_many_arguments)]
    pub fn transfer_read(
        &self,
        res: u32,
        ctx: u32,
        level: u32,
        stride: u32,
        layer_stride: u32,
        mut b: Box3d,
        offset: u64,
        into: Option<&mut [Iovec]>,
    ) -> Result<(), Status> {
        let (iov, n) = match into {
            Some(iovs) => (iovs.as_mut_ptr(), iovs.len() as c_int),
            None => (std::ptr::null_mut(), 0),
        };
        ok(unsafe { (self.api.transfer_read_iov)(res, ctx, level, stride, layer_stride, &mut b, offset, iov, n) })
    }

    /// 执行客户机提交的一段命令流。
    pub fn submit(&self, ctx: u32, cmd: &mut [u8]) -> Result<(), Status> {
        let mut c = Command {
            ctx_id: ctx,
            cmd_size: cmd.len() as u32,
            cmd: cmd.as_mut_ptr(),
            num_in_fences: 0,
            fences: std::ptr::null_mut(),
        };
        ok(unsafe { (self.api.submit_cmd)(&mut c) })
    }

    /// # Safety
    /// `iovs`（客户机内存）在资源释放之前一直有效。
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn create_blob(
        &self,
        ctx: u32,
        res: u32,
        blob_mem: u32,
        blob_flags: u32,
        blob_id: u64,
        size: u64,
        iovs: &[Iovec],
    ) -> Result<(), Status> {
        let blob = CreateBlob { blob_mem, blob_flags, blob_id, size };
        let iov = if iovs.is_empty() { std::ptr::null() } else { iovs.as_ptr() };
        ok((self.api.create_blob)(ctx, res, &blob, iov, iovs.len() as u32, std::ptr::null()))
    }

    /// 主机可见的 blob 在主机上的地址和大小。
    pub fn resource_map(&self, res: u32) -> Result<(*mut u8, u64), Status> {
        let (mut hva, mut size) = (std::ptr::null_mut(), 0u64);
        ok(unsafe { (self.api.resource_map)(res, &mut hva, &mut size) })?;
        Ok((hva.cast(), size))
    }

    pub fn resource_unmap(&self, res: u32) -> Result<(), Status> {
        ok(unsafe { (self.api.resource_unmap)(res) })
    }

    /// 客户机映射这块内存时该用的缓存属性（`STREAM_RENDERER_MAP_CACHE_*`）。
    pub fn resource_map_info(&self, res: u32) -> Result<u32, Status> {
        let mut info = 0;
        ok(unsafe { (self.api.resource_map_info)(res, &mut info) })?;
        Ok(info)
    }

    pub fn create_fence(&self, fence: &Fence) -> Result<(), Status> {
        ok(unsafe { (self.api.create_fence)(fence) })
    }

    /// 把这个资源（扫描输出）直接画到 [`Renderer::attach_window`] 给的窗口上，全在 GPU 里做。
    pub fn flush(&self, res: u32) {
        unsafe { (self.api.flush)(res) }
    }

    /// 能不能直接画到窗口上（库里有没有那个接口）。
    pub fn can_attach_window(&self) -> bool {
        self.native_swapchain && (self.api.setup_window_with_dpr.is_some() || self.api.setup_window.is_some())
    }

    /// 让渲染器在 `native_window`（macOS 上是 `NSWindow*`）里放一个子视图，扫描输出直接画上去；
    /// 已经放过的话按新的位置挪过去。`fb_width` × `fb_height` 是客户机屏幕的大小。
    /// 挂不上（见 [`Renderer::can_attach_window`]）返回 `None`；否则返回 dpr 是否生效
    /// （没打补丁的库只能按每点一个像素画，Retina 屏上会糊一点）。
    ///
    /// # Safety
    /// `native_window` 必须是活着的窗口；只能在界面线程（macOS 的主线程）上调用。
    pub unsafe fn attach_window(
        &self,
        native_window: *mut c_void,
        at: WindowRect,
        fb_width: u32,
        fb_height: u32,
    ) -> Option<bool> {
        if !self.can_attach_window() {
            return None;
        }
        let (fw, fh) = (fb_width as i32, fb_height as i32);
        let exact = if let Some(f) = self.api.setup_window_with_dpr {
            f(native_window, at.x, at.y, at.width, at.height, fw, fh, at.scale);
            true
        } else {
            let f = self.api.setup_window?;
            f(native_window, at.x, at.y, at.width, at.height, fw, fh);
            at.scale == 1.0
        };
        self.window.store(true, Ordering::Release);
        Some(exact)
    }

    pub fn window_attached(&self) -> bool {
        self.window.load(Ordering::Acquire)
    }
}

/// 已经初始化好的渲染器（没初始化过返回 None）。
pub fn current() -> Option<&'static Renderer> {
    RENDERER.get().and_then(|r| r.as_ref().ok())
}

/// 动态库加载。库一旦加载就不卸载（渲染器活到进程结束）。
mod dynlib {
    use std::ffi::c_void;
    use std::path::Path;

    #[derive(Clone, Copy)]
    pub struct Lib(*mut c_void);

    #[cfg(unix)]
    pub fn open(path: &Path) -> Result<Lib, String> {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
        let handle = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if handle.is_null() {
            let err = unsafe { libc::dlerror() };
            let msg = if err.is_null() {
                "未知错误".to_string()
            } else {
                unsafe { std::ffi::CStr::from_ptr(err) }.to_string_lossy().into_owned()
            };
            return Err(msg);
        }
        Ok(Lib(handle))
    }

    #[cfg(unix)]
    pub fn symbol(lib: Lib, name: &str) -> *mut c_void {
        unsafe { libc::dlsym(lib.0, name.as_ptr().cast()) }
    }

    #[cfg(windows)]
    pub fn open(path: &Path) -> Result<Lib, String> {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::System::LibraryLoader::{
            LoadLibraryExW, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
        };
        let path = std::path::absolute(path).map_err(|e| e.to_string())?;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        // 它依赖的 DLL 只从它自己所在的目录和系统目录找，不从当前目录找（防 DLL 劫持）。
        let flags = LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS;
        let handle = unsafe { LoadLibraryExW(wide.as_ptr(), std::ptr::null_mut(), flags) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error().to_string());
        }
        Ok(Lib(handle))
    }

    #[cfg(windows)]
    pub fn symbol(lib: Lib, name: &str) -> *mut c_void {
        use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
        unsafe { GetProcAddress(lib.0, name.as_ptr()) }.map_or(std::ptr::null_mut(), |f| f as *mut c_void)
    }

    #[cfg(not(any(unix, windows)))]
    pub fn open(_path: &Path) -> Result<Lib, String> {
        Err("这个平台上还没接 gfxstream".into())
    }

    #[cfg(not(any(unix, windows)))]
    pub fn symbol(_lib: Lib, _name: &str) -> *mut c_void {
        std::ptr::null_mut()
    }
}

// SAFETY：函数指针本身可以在线程间共享；渲染器的接口可以从任何线程调用（gfxstream 内部加锁）。
unsafe impl Send for Renderer {}
unsafe impl Sync for Renderer {}
