# GPU 加速：virtio-gpu 3D + gfxstream

现状：virtio-gpu 只有 2D（`crates/peregrine-vmm/src/virtio/gpu.rs`）。客户机用 ANGLE 跑在 pastel（纯 CPU 的
Vulkan）上，所有画面都在 vCPU 上软件渲染，游戏基本跑不动。

## 客户机这边已经齐了

在 Mac 上开机实测（`aosp_cf_arm64_only_phone-userdebug`，安卓 17）：

| 东西 | 现在用的 | 镜像里还有的 |
|---|---|---|
| EGL / GLES | `ro.hardware.egl=angle`（`/system/lib64/libEGL_angle.so`） | `/vendor/lib64/egl/libEGL_emulation.so`、`libGLESv2_emulation.so`（gfxstream 的 GLES 编码器） |
| Vulkan | `ro.hardware.vulkan=pastel`（APEX `com.google.cf.vulkan.pastel`） | `/vendor/lib64/hw/vulkan.ranchu.so`（gfxstream 的 Vulkan 编码器） |
| gralloc | `minigbm` | — |
| hwcomposer | `ranchu`（APEX `com.android.hardware.graphics.composer.ranchu`），按 DRM 找显示 | `drm_hwcomposer` APEX |

这些属性都由我们给的 bootconfig 决定（`crates/peregrine-image/src/cuttlefish.rs`），换成 gfxstream 只需改
bootconfig，不用动镜像。缺的全在主机侧。

## 我们这一侧要改的

1. **64 位可预取 PCI 窗口。** 现在只有 32 位内存 BAR，窗口是 `0x1000_0000`–`0x3eff_0000`（约 752 MiB，
   `arch/aarch64/layout.rs`）。gfxstream 的主机可见内存区要几个 GiB：在内存上方加一个 64 位窗口（比如
   `0x8_0000_0000` 起 8 GiB），设备树的 `ranges` 里加一项，`pci/config.rs` 支持 64 位 BAR（占两个 BAR 槽）。
   HVF 的 IPA 位数按 `max_guest_addr` 算（`hvf/mod.rs`），把窗口算进去就行；WHPX 那边要核对物理地址宽度。
2. **virtio 共享内存区能力**（`VIRTIO_PCI_CAP_SHARED_MEMORY_CFG`，cfg_type 8，带 shmid 和 64 位偏移、长度），
   指向上面那个 64 位 BAR。virtio-gpu 的主机可见区 shmid 是 1。
3. **virtio-gpu 3D 命令**：`CTX_CREATE` / `CTX_DESTROY` / `CTX_ATTACH_RESOURCE` / `CTX_DETACH_RESOURCE`、
   `RESOURCE_CREATE_3D`、`TRANSFER_TO_HOST_3D` / `TRANSFER_FROM_HOST_3D`、`SUBMIT_3D`、`GET_CAPSET_INFO` /
   `GET_CAPSET`、`RESOURCE_CREATE_BLOB`、`RESOURCE_MAP_BLOB` / `RESOURCE_UNMAP_BLOB`；按上下文的多条
   fence 时间线（`CONTEXT_INIT` 的 ring_idx）。fence 由渲染器异步回调完成，不能在控制队列线程里同步等。
4. **把渲染器的 blob 内存映射进客户机。** `RESOURCE_MAP_BLOB` 时拿到渲染器给的主机指针，用 hv 层的
   `map_memory`（HVF、WHPX 都有，可以在运行中调用）映射到共享内存区里客户机指定的偏移。
   **Mac 上的坑：** Apple Silicon 主机页是 16 KiB，`hv_vm_map` 要求按主机页对齐，而客户机按 4 KiB 分配这块区域里的
   偏移。要么让渲染器的 blob 按 16 KiB 对齐、大小向上取整，并保证客户机给的偏移也对齐（需要看客户机驱动怎么
   分配偏移）；要么退回到拷贝。原型阶段先量出客户机实际给的偏移再定。
5. **显示。** 渲染结果在主机 GPU 上：要么让渲染器把扫描输出的资源读回给我们现在的 `Display`（简单，多一次
   拷贝），要么直接把它的纹理交给窗口（Mac 上是 Metal 层，零拷贝）。原型先走读回。
6. **开关。** `boot --gpu gfxstream`（播放器同理），默认先不变；稳定之后再改默认。

## 主机渲染器：gfxstream

2026-12 的调研结论（只读了网页，标「未核实」的没找到直接依据）：

- **源码**：上游在 https://github.com/google/gfxstream（AOSP 的 `hardware/google/gfxstream` main 分支 2025 年初以后
  没有新提交，别用）。客户机端已经并进 Mesa（24.3 起），主机端没有。
- **macOS 构建**：上游 CI 在 macOS 26 arm64 上用 Meson、CMake、Bazel 都构建。Meson：
  `meson setup -Ddefault_library=static -Dgfxstream-build=host build && meson compile -C build`（Homebrew 装
  meson、ninja、molten-vk、vulkan-loader）；Bazel 目标 `//host:gfxstream_backend_shared`。Vulkan 是运行时
  dlopen 的：`ANDROID_EMU_VK_ICD=moltenvk|kosmickrisp`，`ANDROID_EMU_VK_LOADER_PATH` 可直接指向 ICD 的 dylib。
- **主机 Vulkan**：MoltenVK 已被 Khronos 弃用（2026-11）；macOS 26 以上推荐 KosmicKrisp（Mesa 里的 Vulkan-on-Metal，
  通过了 Vulkan 1.4 一致性测试，Android Emulator 37.3.10 起支持）。
- **主机 GLES**：gfxstream 主机端没有 GLES→Vulkan 翻译。macOS 上要么用内置翻译器走 OpenGL.framework（最高 GLES
  3.0），要么 dlopen ANGLE。所以**第一步只做 Vulkan**：客户机 GLES 继续用 ANGLE，但 ANGLE 底下换成 gfxstream 的
  Vulkan（Cuttlefish 叫 `gfxstream_guest_angle` 模式），主机只需要 Vulkan。
- **C 接口**：`host/include/gfxstream/virtio-gpu-gfxstream-renderer.h`（`stream_renderer_init`、`_context_create`、
  `_resource_create`、`_create_blob`、`_resource_attach_iov`、`_transfer_{read,write}_iov`、`_submit_cmd`、
  `_create_fence`（带 ring_idx）、`_resource_map`、`_get_cap_set` / `_fill_caps` 等），fence 完成走初始化时给的回调。
- **Rust 封装**：crates.io 上的 `rutabaga_gfx`（BSD-3-Clause，0.1.90，仓库已迁到 github.com/magma-gpu/rutabaga_gfx，
  crosvm 也从 crates.io 取）。`gfxstream` feature 用 `GFXSTREAM_PATH` 或 pkg-config 找 `gfxstream_backend`。
  API 常有破坏性改动，要锁死精确版本，外面包一层自己的接口。
- **客户机需要的设备特性**：VIRGL、EDID、RESOURCE_UUID、RESOURCE_BLOB、CONTEXT_INIT（Linux 驱动要求有 VIRGL 才开
  context_init 和 HOST3D blob）；capset gfxstream-vulkan=3、gfxstream-gles=8、gfxstream-composer=9；主机可见区
  shmid 1，crosvm 放在 BAR2（64 位可预取，默认 8 GiB）。没有主机可见区时客户机映射直接失败。
- **bootconfig**（Cuttlefish `crosvm_manager.cpp` 的 `ConfigureGraphics`）：`hardware.egl=emulation`（guest-ANGLE 模式为
  `angle`）、`hardware.vulkan=ranchu`、`hardware.gltransport=virtio-gpu-asg`、`hardware.gralloc=minigbm`、
  `opengles.version=196609`、`cpuvulkan.version=0`，以及 `vendor.apex.com.google.cf.vulkan=com.google.cf.vulkan.gfxstream`。
  我们的镜像 `/vendor/apex` 里只看到 pastel 的 Vulkan APEX，但 `/vendor/lib64/hw/vulkan.ranchu.so` 在，原型时核对加载路径。
- **没有先例**：Cuttlefish 在 macOS 上只允许 guest_swiftshader 等软件模式；Android Emulator 在 macOS 上用的是它自己的
  goldfish 设备，不是 virtio-gpu。我们会是第一个在 macOS 上走 virtio-gpu + gfxstream 的。
- **Windows**：官方写的是 CMake + ClangCL（x64）；Windows ARM64 没有 CI 也没有文档，未核实。Android Emulator 在 Windows
  上只支持 x64。
- **许可**：gfxstream、aemu、MoltenVK 都是 Apache-2.0，rutabaga_gfx 是 BSD-3-Clause，KosmicKrisp 属于 Mesa（以 MIT
  为主，逐文件看 SPDX）。gfxstream 的 `third_party/` 要逐个核对。

## 原型的步骤（macOS）

1. 按上游 CI 构建 gfxstream 主机库，跑它自带的 `host/vulkan` 测试，先 MoltenVK、再 KosmicKrisp。
2. `rutabaga_gfx = "=0.1.90"`（feature `gfxstream`）接进 `peregrine-vmm`，放在 cargo feature 后面，默认不编进去。
3. 上面「我们这一侧要改的」1–5，先只提供 capset 3（Vulkan）和 9（composer）。
4. bootconfig 走 guest-ANGLE 模式：`egl=angle`、`vulkan=ranchu`、`gltransport=virtio-gpu-asg`。
5. 验收：开机到桌面，`dumpsys SurfaceFlinger` 里 ANGLE 的后端是 gfxstream 的 Vulkan 而不是 pastel；一个 Vulkan
   或 GLES 的帧率测试和软件渲染对比。
