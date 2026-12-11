# GPU 加速：virtio-gpu 3D + gfxstream

**现状（2026-12-11）：macOS 上能用了。** 安卓的 GLES 走 ANGLE，ANGLE 底下是 gfxstream 的 Vulkan 编码器，命令经
virtio-gpu 送到主机，由 gfxstream 在 MoltenVK（Metal）上执行，用的是 Mac 的显卡。没有 gfxstream 的库时自动退回
原来的软件渲染（SwiftShader，全在 vCPU 上算）。Windows 还没接。

## 实测（M2 Max，同一台机器、同一个镜像）

| 项目 | 软件渲染（SwiftShader） | 主机 GPU（gfxstream + MoltenVK） | 倍数 |
|---|---|---|---|
| GLES 填充：1920×1080，每帧 8 层全屏混合 | 131 帧/秒（22 亿像素/秒） | 3460 帧/秒（574 亿像素/秒） | **26×** |
| GLES 着色器：1920×1080，每像素曼德博 64 次迭代 | 65 帧/秒 | 2843 帧/秒 | **43×** |
| 再次开机到桌面 | 2.8–2.9 秒 | 3.0 秒 | 持平 |
| 触摸到新画面（`bench`） | 25.8 毫秒 | 22.0 毫秒 | |
| 截图取帧（`bench`） | 1.26 毫秒 | 1.17 毫秒 | |

前两行是 `tools/guest-glbench`：在安卓里离屏（pbuffer）画，每 4 帧 `glFinish` 一次，量的是真正画完的帧，不经过
SurfaceFlinger 和显示。`GL_RENDERER` 分别是 `ANGLE (Google, Vulkan 1.3.0 (SwiftShader Device …))` 和
`ANGLE (Apple, Vulkan 1.4.357 (Virtio-GPU GFXStream (Apple M2 Max) …), gfxstream (MoltenVK)-26.2.99)`。
SurfaceFlinger、开机动画、系统界面也都跑在主机 GPU 上（`dumpsys SurfaceFlinger` 的 GLES 一行同上）。

画面怎么上屏（1080×2400，开机后连续 10 秒开关应用列表，两轮）：

| 显示路径 | 播放器进程 CPU（含 vCPU） | 每帧的额外工作 |
|---|---|---|
| CPU 拷贝（`--copy-frames`，以前的做法） | 58%、64% 个核 | 显存读回 10 MiB → CPU 缩放进窗口缓冲 → 系统合成 |
| GPU 直接画（现在的默认） | 43%、47% 个核 | 无：gfxstream 用 Vulkan 交换链直接贴到窗口的 Metal 层 |

720×1280 时读回一帧平均 1.0–1.1 毫秒（GPU 线程上），1080×2400 约 3 毫秒，120 Hz 下就是帧时间的三分之一多。
命令行（`peregrine boot`，没有窗口）也不再每帧读回：截图时才读，`bench` 量到的触摸到新画面 21.4 毫秒、截图 1.23 毫秒，
和以前一样。

刷新率（安卓从 EDID 读，开机时定下）。触摸到新画面基本就是一到两个帧间隔：

| 分辨率 | 60 Hz | 120 Hz | 240 Hz |
|---|---|---|---|
| 1080×2400 | 18.8 毫秒 | 10.0–10.8 毫秒 | 放不下，降到 120 |
| 720×1280 | | | 8.0 毫秒 |

播放器默认跟主显示器一样（这台 Mac 接的是 240 Hz 的显示器）。EDID 的像素时钟只有 16 位（上限 655 MHz），
1080×2400 就算把消隐压到最窄也只到 235 Hz；这时降到要的刷新率的整数分之一（240 → 120），而不是放得下的最高值
（216 Hz 在 240 Hz 的显示器上每秒要重复二十多帧）。同样滑动 40 次，120 Hz 出了 1370 帧（60 Hz 683 帧），
播放器进程的 CPU 时间多三成（11.2 对 8.5 秒）。安卓空闲时没有区别（60 / 240 Hz 空闲 20 秒，CPU 时间 1.8 / 2.0 秒，
陷出 587 / 588 次）：不画东西时垂直同步是停着的。

软件渲染时不一样（Windows ARM64，720×1280）：120 Hz 的触摸到新画面 15.6 毫秒，反而比 60 Hz 的 13.3 毫秒慢；同样滑动
40 次出帧 1065 对 565，vCPU 时间多两成（78 对 65 秒）。延迟花在 CPU 画图上，帧间隔缩短没有用，所以播放器只在用显卡
渲染时跟显示器走，软件渲染时 60 Hz。

## 怎么用

安装脚本加 `--with-gpu` 就全做好了（`brew install meson ninja molten-vk` 之后，约多半分钟），`peregrine doctor`
里「显卡渲染」一行说明能不能用。手工做的话：

1. 装 MoltenVK（Apache-2.0）：`brew install molten-vk`。
2. 构建 gfxstream 的主机库（上游 https://github.com/google/gfxstream，19 秒；安装脚本固定用测过的
   `603c844ab8330772e43a0fdb8b19d56888aeb16c`）：

   ```bash
   git clone --depth 1 https://github.com/google/gfxstream && cd gfxstream
   meson setup -Ddefault_library=shared -Dgfxstream-build=host -Dbuildtype=release build-host
   meson compile -C build-host     # 产物 build-host/host/libgfxstream_backend.dylib
   ```

3. 把 `libgfxstream_backend.dylib` 放到 `peregrine` 旁边，或者用环境变量 `PEREGRINE_GFXSTREAM_LIB` 指过去。
4. `peregrine boot` / `peregrine-player` 默认 `--gpu auto`：找得到库就用主机 GPU，库加载或初始化失败就打一条警告、
   退回软件渲染。`--gpu gfxstream` 是必须用主机 GPU（失败就不开机），`--gpu software` 是强制软件渲染。
   实际用的是哪种，开机时打印「图形渲染：…」，`peregrine info` 的 `gpu` 字段也有。

环境变量都会自动设好，一般不用管：`ANDROID_EMU_VK_LOADER_PATH` 指向找到的 `libMoltenVK.dylib`（依次找 peregrine
旁边、`/opt/homebrew/lib`、`/usr/local/lib`）；`MVK_CONFIG_USE_METAL_ARGUMENT_BUFFERS=0`，不设的话 gfxstream 合成器的
SPIR-V 转 Metal 着色器时失败（"Argument buffer resource base type could not be determined"）。用户自己设了的不覆盖。

播放器默认让 gfxstream 直接把画面画到窗口上。显示有问题时加 `--copy-frames` 换回 CPU 拷贝（慢一些，但只依赖读回）。
安装脚本构建的 gfxstream 打了 `scripts/gfxstream-patches/` 里的两个小补丁（按屏幕缩放比例出像素、不抢窗口焦点）；
手工构建没打补丁的库也能直接画，只是 Retina 屏上按每点一个像素画，会糊一点。

## 实现

客户机这边什么都不用改：镜像里的 pastel APEX（`/apex/com.google.cf.vulkan/lib64/hw/`）同时带着 `vulkan.pastel.so` 和
gfxstream 的 `vulkan.ranchu.so`，bootconfig 改成 `hardware.vulkan=ranchu`、`cpuvulkan.version=0`、
`hardware.gltransport=virtio-gpu-asg` 就换过去了（`egl=angle` 不变）。

我们这边（`crates/peregrine-vmm`）：

- **64 位可预取 PCI 窗口**：`0x8_0000_0000` 起 8 GiB（`layout.rs`），设备树 `ranges` 加一项；只有设备要共享内存区时才
  开（`machine.rs`），客户机物理地址空间因此变大，HVF 的 IPA 位数按它算。`pci/config.rs` 支持 64 位 BAR（占两个槽）。
- **virtio 共享内存区**（cfg_type 8，`virtio_pci_cap64`）：virtio-gpu 的主机可见区 shmid 1，放在 BAR2，8 GiB。
  激活时把区域地址和一个 `GuestMapper`（运行中映射、撤销主机内存，`hv_vm_map`）交给设备。
- **virtio-gpu 3D 命令**（`virtio/gpu.rs`）：capset、上下文、3D 资源、blob、`MAP_BLOB` / `UNMAP_BLOB`、传输、
  `SUBMIT_3D`、`SET_SCANOUT_BLOB`；特性加 VIRGL、RESOURCE_UUID、RESOURCE_BLOB、CONTEXT_INIT。提供 capset 3（Vulkan）
  和 9（composer）。
- **栅栏**：有渲染器时所有带栅栏的命令都交给 gfxstream（同一条时间线上要按顺序完成），命令挂起，gfxstream 在自己的线程
  回调完成后再把回应放回 used ring。按上下文和 ring_idx 分时间线。
- **blob 映射**：gfxstream 按主机页（16 KiB）对齐 blob，并在 capset 里告诉客户机；客户机按 blob 大小依次分配共享内存区里
  的偏移，所以都对得上。一次开机实测 34 次映射（大多 1 MiB 左右），全部 16 KiB 对齐，没有一次要退回。没对齐的话我们
  拒绝这次映射并打警告（不做拷贝兜底）。
- **显示**：显卡渲染时 `Display` 改成「像素按需取」：客户机 flush 扫描输出时只把帧标成过期、代数加一（等新画面的人照样
  被叫醒），不读回。要像素的人（截图、`--copy-frames` 的窗口）调用 `snapshot` / `fresh_frame`：叫醒 GPU 线程整屏
  `transfer_read` 一次，等它读完（最多 1 秒，等不到就给手上最新的）。
- **直接画到窗口**（`peregrine-player`）：初始化渲染器时带 `VULKAN_NATIVE_SWAPCHAIN` 标志（gfxstream 才会建
  `DisplayVk`；不带的话往窗口上画会直接中止进程）。窗口建好、大小或缩放比例变了时，在界面线程上调用
  `gfxstream_backend_setup_window_with_dpr`（macOS 传 `NSWindow*`，用 Objective-C 运行时的 `[view window]` 取，
  不引入绑定库；Windows 传 `HWND`），按保持宽高比居中的位置放子视图。之后每次 flush 调 `stream_renderer_flush`，
  合成和上屏全在 GPU 上。挂不上（库太旧、没带标志）就退回 CPU 拷贝。四周留的边由 softbuffer 涂一次黑，之后窗口线程
  每帧什么都不做。
- **渲染器接口**（`gfxstream.rs`）：自己 dlopen `stream_renderer_*`，没有用 crates.io 上的 `rutabaga_gfx`。少一层、不受它
  的破坏性改动影响，编译时也不需要 gfxstream，库缺了只是退回软件渲染。
- **退出**：用过 gfxstream 的进程用 `_exit` 结束（`gfxstream::exit`）。正常 `exit()` 析构 C++ 全局对象时，gfxstream
  清理客户机进程的后台线程可能还在用它们，会段错误（播放器上遇到过）。

## 还没做的

- **KosmicKrisp**：MoltenVK 已被 Khronos 弃用（2026-11），macOS 26 以上推荐 KosmicKrisp（Mesa 的 Vulkan-on-Metal，
  通过 Vulkan 1.4 一致性测试）。gfxstream 用 `ANDROID_EMU_VK_ICD=kosmickrisp` 切换，要再测一遍。
- **GLES 直通**：现在客户机 GLES 是 ANGLE 翻成 Vulkan。capset 8（gfxstream-gles）+ 主机 ANGLE 是另一条路，等有游戏
  在 ANGLE 上出问题再做。
- **打包**：安装脚本的 `--with-gpu` 现在是在用户机器上构建（要 meson、ninja、MoltenVK）。以后发版时放预编译的
  dylib（连 MoltenVK 一起放在 peregrine 旁边），就不用装这些了；那之前要逐个核对 gfxstream `third_party/` 的许可。
- **Windows**：加载（`LoadLibraryExW`，依赖只从库目录和系统目录找）、退出（`TerminateProcess`，理由同 `_exit`）、
  窗口（`HWND`）都写好了，还缺：按上游的 CMake + ClangCL 构建 `gfxstream_backend.dll`（官方只写了 x64，ARM64 未核实）、
  核对 WHPX 的物理地址宽度够不够放 `0x8_0000_0000` 起 8 GiB 的窗口、在 Windows 的 Vulkan 驱动上实测。
- **游戏实测**：Vulkan 帧率测试、真实游戏；设备复位、渲染器出错时的恢复。

## 调研时记下的（2026-12）

- **源码**：上游在 https://github.com/google/gfxstream（AOSP 的 `hardware/google/gfxstream` main 分支 2025 年初以后
  没有新提交，别用）。客户机端已经并进 Mesa（24.3 起），主机端没有。
- **主机 GLES**：gfxstream 主机端没有 GLES→Vulkan 翻译。macOS 上要么用内置翻译器走 OpenGL.framework（最高 GLES
  3.0），要么 dlopen ANGLE。所以先只做 Vulkan（Cuttlefish 叫 `gfxstream_guest_angle` 模式）。
- **C 接口**：`host/include/gfxstream/virtio-gpu-gfxstream-renderer.h`。初始化参数里 USER_DATA、RENDERER_FLAGS、
  FENCE_CALLBACK 是必需的；只给 `USE_VK` 标志就是只有 Vulkan。`stream_renderer_resource_map` 可重复调用，返回同一个地址；
  `transfer_read_iov` 按资源的线性布局（行宽 = 宽 × 每像素字节数）写，blob 资源不能用它读。
- **客户机需要的设备特性**：VIRGL、EDID、RESOURCE_UUID、RESOURCE_BLOB、CONTEXT_INIT（Linux 驱动要求有 VIRGL 才开
  context_init 和 HOST3D blob）。没有主机可见区时客户机映射直接失败。
- **Cuttlefish 的 bootconfig**（`crosvm_manager.cpp` 的 `ConfigureGraphics`）：`hardware.egl=emulation`（guest-ANGLE 模式为
  `angle`）、`hardware.vulkan=ranchu`、`hardware.gltransport=virtio-gpu-asg`、`opengles.version=196609`、`cpuvulkan.version=0`。
- **先例**：Cuttlefish 在 macOS 上只允许软件渲染；Android Emulator 在 macOS 上用它自己的 goldfish 设备，不是 virtio-gpu。
- **许可**：gfxstream、aemu、MoltenVK 都是 Apache-2.0，KosmicKrisp 属于 Mesa（以 MIT 为主，逐文件看 SPDX）。
