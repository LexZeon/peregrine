# 自写 VMM 启动完整 Android：调研笔记（2026-12）

**结论：第一阶段用 Cuttlefish `aosp_cf_arm64_only_phone-userdebug`（HVF、WHPX-arm64）和 `aosp_cf_x86_64_only_phone-userdebug`（WHPX-x64），传输层必须是 virtio-pci，渲染用 guest SwiftShader + virtio-gpu 2D。**

下面的配方来自读 launcher/AOSP 源码，以及对 CI 镜像包做 HTTP Range 头部探测（只取了几 KB）。我没有实际启动过任何镜像，所以整条链路未经启动验证。

来源前缀（下文用缩写）：
- `CF` = https://github.com/google/android-cuttlefish/blob/main/base/cvd/cuttlefish/host
- `DGC` = https://android.googlesource.com/device/google/cuttlefish/+/refs/heads/android17-qpr2-release
- `FSM` = https://android.googlesource.com/platform/system/fs/fs_mgr/+/refs/heads/android17-qpr2-release
- `CORE` = https://android.googlesource.com/platform/system/core/+/refs/heads/android17-qpr2-release

## 1. Guest 镜像对比

| 镜像 | 对自写 VMM | 许可/再分发 | GMS | ARM 应用兼容 | 图形栈 |
|---|---|---|---|---|---|
| (a) Cuttlefish | 纯 virtio，无 goldfish 设备；驱动是 GKI 模块，只有 virtio-pci | AOSP 开源，CI 匿名可下 | 无 | arm64 镜像原生；`_only_` 无 32 位 | guest SwiftShader / gfxstream / Venus / lavapipe 可切 |
| (b) Emulator 系统镜像 | 差：依赖 ranchu 板级布局和 goldfish pipe 服务 | SDK 许可禁止再分发 | 仅此项有（Play 版） | arm64 镜像原生；x86_64 镜像带 Google 专有翻译器 | 默认依赖宿主 gfxstream |
| (c) LineageOS virtio | 好：virtio 内建、PCI、无 AVB | 开源，但无官方预编译 | 无（可自刷） | arm64only 原生 | Mesa virgl/venus，无 3D 时自动 SwiftShader |
| (d) Waydroid | 不适用：LXC 容器镜像，依赖宿主 Linux 内核 binder | 工具 GPL-3.0 | 可选 | 社区脚本装 libndk/libhoudini（许可灰色） | 宿主 Mesa 直通 |

各项依据：
- **Cuttlefish**
  - phone 版 vendor ramdisk 里有 `virtio_pci`、`virtio_blk`、`virtio_console`、`virtio-gpu`、`virtio_input`、`virtio_net`、`virtio-rng`、vsock 等模块，没有 `virtio_mmio`（build 17174557 的 `installed-files-vendor-ramdisk.txt`）。
  - `virtio_mmio.ko` 只在 auto/sdv 产品加入 ramdisk（`DGC/shared/BoardConfig.mk`）。auto 镜像的 ramdisk 我没有探测，是否真含该模块「不确定」。
  - GKI 没有内建 `VIRTIO_MMIO`，`VIRTIO_PCI/BLK/CONSOLE` 都是 `=m`（https://android.googlesource.com/kernel/common/+/refs/heads/android17-6.18/arch/arm64/configs/gki_defconfig ）。
- **Emulator 镜像**
  - 清单在 https://dl.google.com/android/repository/sys-img/google_apis_playstore/sys-img2-5.xml 。arm64 包用 `android-sdk-arm-dbt-license`，条款 3.4 禁止复制分发，4.7 把 Arm 指令翻译限定在 x86 上做应用开发调试。
  - 镜像是 user 构建。API 37.1 起 Play 版只有 16K 页（`google_apis_playstore_ps16k`），最后一个 4K 页 Play 版是 37.0。
  - arm fstab 写死 `a003c00.virtio_mmio` 路径，init 依赖 `qemu-props`（https://android.googlesource.com/device/generic/goldfish/+/refs/heads/android17-qpr2-release/ ）。
  - 宿主需要生成大量 `androidboot.qemu.*` 参数（https://android.googlesource.com/platform/external/qemu/+/refs/heads/emu-main-dev/android/android-emu/android/userspace-boot-properties.cpp ）。
  - 能否纯 guest 软件渲染启动「不确定」。
- **LineageOS virtio**
  - 目标有 `virtio_arm64only`、`virtio_x86_64`、`virtio_arm64only_16k` 等，分支 lineage-21.0 至 24.0，需要自己编译（https://wiki.lineageos.org/libvirt-qemu ，https://github.com/LineageOS/android_device_virt_virtio-common ）。
  - 默认经 UEFI+GRUB 启动，最小内存 2048 MiB；UTM 上必须选 "ANGLE (OpenGL)" 渲染器（https://wiki.lineageos.org/utm-vm-on-apple-silicon-mac ）。
  - 内核片段没看到 `VIRTIO_MMIO`，是否支持 mmio「不确定」。
- **Waydroid / BlissOS / Android-x86**
  - Waydroid 最新 1.6.3（2026-05-28，https://github.com/waydroid/waydroid ），其镜像的 Android 版本「不确定」。
  - BlissOS manifest 仍活跃，默认分支 `xylobium-x86`（https://github.com/BlissOS/platform_manifest ），对应 Android 版本「不确定」。
  - Android-x86 的发布状态「不确定」。
- **Native bridge**
  - AOSP 开源的 Berberis 只做 riscv64→x86_64（https://android.googlesource.com/platform/frameworks/libs/binary_translation/+/refs/heads/android17-qpr2-release/README.md ）。
  - arm64→x86_64 的 libndk_translation（Google）和 libhoudini（Intel）都是专有的，没有可再分发的开源方案。
  - 因此 x86_64 宿主上的 ARM 应用兼容是硬伤，arm64 宿主没有这个问题。

选 Cuttlefish 的理由：可再分发、匿名下载、userdebug（adb root、可 permissive）、launcher 源码就是完整参考实现。Google 自己也在 macOS 上每晚用 QEMU + guest_swiftshader 跑启动探测（https://github.com/google/android-cuttlefish/blob/main/.github/workflows/darwin-boot-probe.yaml ）。要 GMS 只能走 (b)，且只能让用户自己从 dl.google.com 下载。

## 2. 不用 cvd/launch_cvd 启动 Cuttlefish

### (a) virtio 设备

全部用 virtio-pci（modern），挂在 generic ECAM PCI host 上。参考 `CF/libs/vm_manager/qemu_manager.cpp`、`crosvm_manager.cpp`、`vm_manager.h`。

| 设备 | 是否硬性 | 要点 |
|---|---|---|
| virtio-blk | 是 | 至少 1 块 OS 盘；官方上限 3 块 |
| virtio-gpu | 有界面就要 | 放在 PCI `00:02.0`（sepolicy 写死）；2D 命令 + EDID 即可 |
| virtio-console | 建议 3 个以上端口 | hvc0 内核控制台，hvc1 串口 shell，hvc2 logcat；官方共 20 个 |
| virtio-input | 触摸要 | 见下 |
| virtio-vsock | 建议（adb） | guest 内代理监听 vsock 6520 |
| virtio-net | 可选 | 官方 mobile 在 `00:01.1`，ethernet 在 `00:01.2` |
| virtio-rng、balloon、snd | 可选 | 无声卡时加两个 tinyalsa 参数（见 d） |

- **console**：QEMU 方式是一个 multiport virtio-serial（`max_ports=31`）挂多个 virtconsole；crosvm 是每个 hvc 一个设备。hvc3 以后是 keymint、gatekeeper、蓝牙、GNSS 等宿主后端通道，没有宿主后端时做成 sink 即可（这一点是我的推断）。guest 的 `seriallogging` 服务把 logcat 写到 `/dev/hvc2`（`DGC/shared/config/seriallogging.rc`）。
- **gpu 缺失时**：`init.vendor.rc` 会 `wait /dev/dri/card0`，之后才加载 vkms（`DGC/shared/config/init.vendor.rc`）。
- **触摸屏配置**（`CF/commands/vhost_user_input/device_specs/multi_touchscreen_template.json`）：
  - 名称 `Cuttlefish Vhost User Multitouch Touchscreen 0`，serial `virtio-touchscreen-0`，属性 `INPUT_PROP_DIRECT`。
  - `EV_KEY`：`BTN_TOUCH`(330)。
  - `EV_ABS`：`ABS_X`(0)、`ABS_Y`(1)、`ABS_MT_SLOT`(47，0..10)、`ABS_MT_POSITION_X`(53)、`ABS_MT_POSITION_Y`(54)、`ABS_MT_TRACKING_ID`(57，0..10)；X/Y 最大值为屏幕宽/高。
- **触摸与显示的绑定**：名称必须照抄，guest 按名称匹配 IDC（`DGC/shared/config/input/Cuttlefish_Vhost_User_Multitouch_Touchscreen_0.idc`）。IDC 里的 `touch.displayId = local:4619827353912518656` 我解码为厂商 `GGL`、port 0，对应 crosvm 生成的 EDID（厂商 GGL、product 1、serial 1、显示名 `CrosvmDisplay`，https://github.com/google/crosvm/blob/main/devices/src/virtio/gpu/edid.rs ）。所以 virtio-gpu 的 EDID 要照 crosvm 生成，否则触摸可能绑不到显示器；这是推断，「不确定」。
- **键盘**：规格在同目录 `keyboard.json`，我没细读。

### (b) 磁盘布局

`aosp_cf_arm64_only_phone-img-17174557.zip` 内容：

| 文件 | 大小 | 说明 |
|---|---|---|
| `super.img` | 1.95 GB | Android sparse（magic `0xED26FF3A`），展开为 8 GiB raw |
| `userdata.img` | 2.2 MB | sparse，展开为 8 GiB 的 f2fs |
| `boot.img`、`vendor_boot.img` | 各 64 MiB | raw |
| `init_boot.img` | 8 MiB | raw |
| `vbmeta.img`、`vbmeta_system.img`、`vbmeta_system_dlkm.img`、`vbmeta_vendor_dlkm.img` | 几 KB | raw |
| `pvmfw.img` | 1 MiB | raw |

包里没有 bootloader、misc、metadata。

组一块 GPT 盘（分区类型 Linux filesystem），分区名照 `CF/commands/assemble_cvd/disk/android_composite_disk_config.cc`：
- A/B 分区：`boot_a/_b`、`init_boot_a/_b`、`vendor_boot_a/_b`、`vbmeta_a/_b`、`vbmeta_system_a/_b`、`vbmeta_system_dlkm_a/_b`、`vbmeta_vendor_dlkm_a/_b`、`pvmfw_a/_b`。官方的 `_a` 和 `_b` 指向同一个文件。
- 无后缀分区：`super`、`userdata`、`metadata`、`misc`。
- 需要可写：`userdata`、`metadata`（64 MB 全零）、`misc`（1 MB 全零）、`super`。`super` 的写入需求来自 virtual A/B 和 remount，这一条是推断。
- 官方第二块"持久盘"（`uboot_env`、`vbmeta`、`frp`、`bootconfig`）是给 u-boot 用的；直启内核时 bootconfig 由 VMM 自己拼，`frp` 是否必须「不确定」。
- 只保留 `_a` 是否足够「不确定」，建议先照官方全列。

sparse 转 raw 用 `simg2img`，或者在 VMM 的块后端直接解析 sparse 格式。

### (c) 内核与 ramdisk

- **内核**：arm64 的 `boot.img` 里是未压缩的 `Image`（43,203,072 字节，`ARM\x64` magic 在偏移 56，text_offset 0，4K 页）。x86_64 是 bzImage（boot protocol 0x20f，26,739,712 字节）。内核 prebuilt 另有 `-gz`、`-lz4` 变体，换 build 时要按 magic 判断。版本 `6.18.32-android17-5`。
- **boot / init_boot header v4**（页固定 4096，https://android.googlesource.com/platform/system/tools/mkbootimg/+/refs/heads/main/include/bootimg/bootimg.h ）：

  | 偏移 | 字段 |
  |---|---|
  | 0x00 | magic `ANDROID!` |
  | 0x08 | kernel_size |
  | 0x0C | ramdisk_size |
  | 0x10 | os_version |
  | 0x14 | header_size（1584） |
  | 0x28 | header_version |
  | 0x2C | cmdline[1536] |
  | 0x62C | signature_size |

  布局是 header 一页、kernel、ramdisk，各按 4096 对齐。`boot.img` 的 ramdisk_size 为 0；通用 ramdisk 在 `init_boot.img`（3,299,373 字节，LZ4 legacy）。

- **vendor_boot header v4**（本 build 的 page_size 是 2048）：

  | 偏移 | 字段 |
  |---|---|
  | 0x00 | magic `VNDRBOOT` |
  | 0x08 | header_version |
  | 0x0C | page_size |
  | 0x18 | vendor_ramdisk_size |
  | 0x1C | cmdline[2048] |
  | 0x830 | header_size（2128） |
  | 0x834 | dtb_size |
  | 0x840 | ramdisk table size |
  | 0x844 | table entry 数 |
  | 0x848 | table entry 大小（108） |
  | 0x84C | bootconfig_size |

  各段按 page_size 对齐，顺序是 header、vendor ramdisk、dtb、ramdisk table、bootconfig。本 build 实测：ramdisk 在 4096（19,875,363 字节，LZ4 legacy），dtb 在 19,879,936（72 字节，占位），table 在 19,881,984，bootconfig 在 19,884,032（117 字节）。

- **initrd 拼接顺序**：`vendor ramdisk ‖ init_boot ramdisk ‖ bootconfig 文本 ‖ trailer`。两个 ramdisk 之间不能有填充（https://source.android.com/docs/core/architecture/partitions/vendor-boot-partitions ）。u-boot 参考实现也是这个顺序（https://android.googlesource.com/platform/external/u-boot/+/refs/heads/main/boot/android_bootloader.c ）。
- **bootconfig trailer**：`[文本][可选 \0 填充到 4 字节对齐][size u32 LE][checksum u32 LE]["#BOOTCONFIG\n" 12 字节]`。
  - size 等于文本加填充的长度，checksum 是这些字节的逐字节求和。
  - 上限 32 KB、1024 个节点；cmdline 里要有 `bootconfig`（https://docs.kernel.org/admin-guide/bootconfig.html ）。
  - AOSP 的 libxbc 不做填充（https://android.googlesource.com/platform/bootable/libbootloader/+/refs/heads/main/libxbc/libxbc.c ）。
  - 文本以 vendor_boot 自带的 117 字节开头，后面追加你的参数，每行一个 `key=value`。

### (d) cmdline 与 bootconfig

**内核 cmdline** = vendor_boot 自带的一串，再加控制台参数：
```
printk.devkmsg=on audit=1 panic=-1 8250.nr_uarts=1 binder.impl=rust cma=0 firmware_class.path=/first_stage_ramdisk/system/etc/firmware/ loop.max_part=7 init=/init bootconfig
```
- arm64 追加 `console=hvc0 earlycon=pl011,mmio32,<uart 基址>`。
- x86 追加 `console=hvc0 earlycon=uart8250,io,0x3f8 pnpacpi=off`（`CF/libs/config/kernel_args.cpp`）。
- `virtio_console` 是模块，早期日志只能走 PL011 / 8250（GKI 内建）。调试期建议用 `console=ttyAMA0`（arm64）或 `console=ttyS0`（x86）。

**bootconfig**（guest SwiftShader 模式）：键名和取值来自 `CF/commands/assemble_cvd/bootconfig_args.cpp` 与 `crosvm_manager.cpp` 的 `ConfigureGraphics`。前四行是 u-boot 或 AVB 流程原本会加的。
```
androidboot.slot_suffix=_a
androidboot.force_normal_boot=1
androidboot.verifiedbootstate=orange
androidboot.boot_devices=3f000000.pcie
androidboot.fstab_suffix=cf.f2fs.hctr2
androidboot.serialno=CUTTLEFISHCVD01
androidboot.ddr_size=4915MB
androidboot.lcd_density=320
androidboot.setupwizard_mode=DISABLED
androidboot.enable_bootanimation=1
androidboot.serialconsole=0
androidboot.hw_timeout_multiplier=3
androidboot.selinux=permissive
androidboot.enable_confirmationui=0
androidboot.audio.tinyalsa.ignore_output=true
androidboot.audio.tinyalsa.simulate_input=true
androidboot.wifi_impl=virt_wifi
androidboot.wifi_mac_prefix=5554
androidboot.cuttlefish_service_bluetooth_checker=false
androidboot.vendor.apex.com.android.hardware.keymint=com.android.hardware.keymint.rust_nonsecure
androidboot.vendor.apex.com.android.hardware.gatekeeper=com.android.hardware.gatekeeper.nonsecure
androidboot.vendor.apex.com.android.hardware.secure_element=com.android.hardware.secure_element
androidboot.vendor.apex.com.android.hardware.strongbox=none
androidboot.vendor.apex.com.android.hardware.weaver=none
androidboot.vendor.apex.com.android.hardware.graphics.composer=com.android.hardware.graphics.composer.ranchu
androidboot.vendor.apex.com.google.cf.vulkan=com.google.cf.vulkan.swiftshader
androidboot.cpuvulkan.version=4206592
androidboot.hardware.gralloc=minigbm
androidboot.hardware.hwcomposer=ranchu
androidboot.hardware.hwcomposer.display_finder_mode=drm
androidboot.hardware.hwcomposer.display_framebuffer_format=rgba
androidboot.hardware.egl=angle
androidboot.hardware.vulkan=pastel
androidboot.opengles.version=196609
```
其中 `serialno` 和 `wifi_mac_prefix` 的值是我填的示例；`weaver=none`、camera apex 以及 x86 的 `androidboot.hypervisor.*` 取值在无宿主后端时怎么配最稳「不确定」。

关键参数说明：
- **`verifiedbootstate=orange`**：`IsDeviceUnlocked()` 只判断这个值是否为 `orange`，为真时 AVB 允许校验错误，包括缺 `androidboot.vbmeta.digest` 的情况（`FSM/libfs_avb/util.cpp`、`FSM/libfs_avb/fs_avb.cpp`）。不加它就要传正确的 vbmeta digest、hash_alg、size。
- **`force_normal_boot=1`**：first-stage init 据此切到 `/first_stage_ramdisk`，fstab 就在那里面（`CORE/init/first_stage_init.cpp`）。
- **`fstab_suffix`**：可选 `cf.{f2fs,ext4}.{hctr2,cts}`，四个 fstab 都在 vendor ramdisk 里。
- **keymint / gatekeeper 的 nonsecure apex**：`/data` 用了 metadata 加密（`DGC/shared/config/fstab.in`），没有宿主 secure_env 时必须选 guest 内软件实现，否则 `/data` 挂不上（后半句是推断）。
- **`boot_devices` 的映射规则**：init 取块设备 sysfs 路径上最近的 platform/amba 祖先，去掉 `/devices/platform/` 前缀；没有 platform 祖先时取 `pci0000:00/0000:00:<dev>.<fn>`（`CORE/init/devices.cpp`、`FSM/libfstab/fstab.cpp`）。
  - arm64 上的值等于 `<DT 节点第一个 reg 地址的十六进制>.<节点名>`。官方取值：crosvm 是 `10000.pci`，QEMU 是 `4010000000.pcie`，Apple 上是 `3f000000.pcie`。
  - virtio-mmio 下的形式是 `a003c00.virtio_mmio`。
  - x86 是每块盘一项，逗号分隔，如 `pci0000:00/0000:00:07.0`。
  - 写错会导致 `/dev/block/by-name/*` 不生成，first-stage 找不到 `super`。
- **想让 SELinux enforcing**：sepolicy 只给上面三种 arm64 前缀和 x86 的 `/devices/pci0000:00` 打了标签，且 GPU 固定在 `00:02.0`（`DGC/shared/sepolicy/vendor/genfs_contexts`）。建议 DT 直接仿 QEMU 的 `pcie`（ECAM 在 0x3f000000），第一阶段先 permissive。

### (e) userdata

fstab 里 `/data` 和 `/metadata` 都带 `formattable`，官方 launcher 默认造一个 8192 MB 的全零镜像让 guest 自己格式化（`CF/commands/assemble_cvd/flags_defaults.h`）。两种做法都行：把包里的 `userdata.img` 展开成 8 GiB，或者直接给全零文件。最小可用尺寸「不确定」（LineageOS 文档写 ≥ 2 GiB）。

### (f) adb

- guest 的 adbd 监听 TCP 5555（`persist.adb.tcp.port=5555`，`DGC/shared/device.mk`）。
- guest 内 `socket_vsock_proxy` 监听 vsock 6520，转发到 TCP 5555，在 `on boot` 启动（`DGC/shared/config/init.vendor.rc`）。
- **最省事的做法**：VMM 实现 virtio-vsock，宿主开一个本地 TCP 端口桥接到 guest 的 vsock 6520，然后 `adb connect 127.0.0.1:<端口>`。不需要 guest 有 IP，也不需要额外的 bootconfig。
- 另一条路是 virtio-net 加用户态 NAT 转发到 5555。
- userdebug 默认是否免 adb 授权我没有核实，「不确定」。

## 3. 获取最新公开构建

- **分支**：用 `aosp-android-latest-release`（当前指向 `android17-qpr2-release`）。`aosp-main` 上 `aosp_cf_arm64_only_phone-userdebug` 返回 404，另一个目标只给出很旧的 build，应视为已停更。
- **该分支上可用的 target**：`aosp_cf_arm64_only_phone-userdebug`、`aosp_cf_x86_64_only_phone-userdebug`、`aosp_cf_arm64_auto-userdebug`、`aosp_cf_x86_64_auto-userdebug`。`aosp_cf_arm64_phone`、`*_pgagnostic`、`*-trunk_staging-*`、`aosp_arm64`、`sdk_phone64_*` 都是 404。
- **匿名下载**（已验证可用，支持 Range）：
  1. 取最新 build id：`https://ci.android.com/builds/latest/branches/aosp-android-latest-release/targets/aosp_cf_arm64_only_phone-userdebug/view/BUILD_INFO`，307 跳转的 URL 里带 id。
  2. 下文件：`https://ci.android.com/builds/submitted/<id>/<target>/latest/raw/<文件名>`，307 跳到带签名的 storage.googleapis.com URL。
- **cvd 用的 API**：`https://androidbuild-pa.googleapis.com/v4`，不带 key 返回 403；旧的 v3 端点 404。cvd 源码里内嵌了一个公开 key（`CF/libs/web/android_build_api_key.cc`），我没有使用。
- **大小**（build 17174557，2026-12-09，Android 17 QPR2）：

  | 文件 | 大小 |
  |---|---|
  | arm64 `-img-` zip | 1,314,229,765 字节（约 1.22 GiB） |
  | x86_64 `-img-` zip | 1,382,687,685 字节（约 1.29 GiB） |
  | `cvd-host_package.tar.gz` | 约 750–890 MiB（自写 VMM 不需要） |
  | `boot.zip` | 56 MiB |
  | target_files | 2.5 GiB |

- **Emulator 镜像**（备选）：清单见第 1 节的 XML，文件 URL 是 `https://dl.google.com/android/repository/sys-img/google_apis_playstore/<文件名>`。例如 `arm64-v8a-playstore-ps16k-37.2_r07.zip` 约 2.38 GB，`arm64-v8a-37.0_r08.zip` 约 2.17 GB。

## 4. GPU 加速现状

- **第一阶段不需要 3D**：guest SwiftShader 只要 virtio-gpu 2D。Google 上游 cvd 在 macOS 上也只允许 `guest_swiftshader` 或 `none`（`CF/commands/assemble_cvd/graphics_flags.cc`）。
- **gfxstream**（https://github.com/google/gfxstream ，Apache-2.0，本周仍在提交）：
  - README 只写了 Linux（Bazel/CMake/Meson）和 Windows（CMake + VS2019 ClangCL）的构建方法。
  - Meson 脚本里有 darwin 分支（Metal/MoltenVK 宏、AppKit/IOSurface），但没有 macOS 构建文档，CI 是否覆盖 macOS「不确定」。
- **rutabaga_gfx**：已迁到 https://github.com/magma-gpu/rutabaga_gfx （BSD-3-Clause），crates.io 最新 0.1.90（2026-11-24），feature 有 `gfxstream`、`virgl_renderer`、`gbm`、`vulkano`，并提供 C FFI。Rust VMM 可以直接依赖这个 crate。
- **Apple Silicon 上最直接的先例**：Meta 的 "Cuttlefish on Mac"（2026-11，https://engineering.fb.com/2026/11/13/android/cuttlefish-on-mac/ ，补丁在 https://github.com/facebookincubator/cuttlefish-wearables ）。做法是 QEMU + HVF + rutabaga/gfxstream，宿主 Vulkan 用 MoltenVK，guest 用 ANGLE（`gfxstream_guest_angle` 模式）。基线是 Android 16。
- **Venus + MoltenVK**：
  - libkrun/krunkit 在 macOS 上已提供（面向 Linux guest），libkrun 最新 v1.19.8（2026-11-06），构建开关 `GPU=1`、`VIRGLRENDERER=1`、`GFXSTREAM=1`，README 写 WHP 支持尚未发布（https://github.com/libkrun/libkrun ）。
  - QEMU 的 macOS Venus 系列补丁（https://patchew.org/QEMU/20260309214930.92616-1-lucaaamaral@gmail.com/ ）是否已合入「不确定」。
- **16K 对齐问题**（Venus 和 blob 资源的核心障碍）：
  - HVF 的 stage-2 映射粒度是 16K，4K 页的 guest 做 blob 映射会对不齐。
  - 解法一：macOS 26 起可用 `hv_vm_config_set_ipa_granule` 设 4K 粒度（QEMU 补丁 https://patchew.org/QEMU/20260424000544.9617-1-lucaaamaral@gmail.com/ ；我在 QEMU master 的两个 hvf 源文件里没 grep 到 ipa-granule，合入状态「不确定」）。
  - 解法二：guest 内核支持 `VIRTIO_GPU_F_BLOB_ALIGNMENT`（feature bit 5）。上游 Linux master 已有（https://github.com/torvalds/linux/blob/master/include/uapi/linux/virtio_gpu.h ），但 `android17-6.18` 的头文件里没有。
  - 解法三：用 16K 页的 guest。
- **KosmicKrisp 替代 MoltenVK**：这次没有核实，「不确定」。
- **guest 侧切换**只改 bootconfig：
  - gfxstream：`egl=emulation`（或 `angle`）、`vulkan=ranchu`、`gltransport=virtio-gpu-asg`、`cpuvulkan.version=0`、vulkan apex 换成 `com.google.cf.vulkan.gfxstream`。
  - Venus：`egl=angle`、`vulkan=virtio`、composer 换 `drm_hwcomposer`、apex 换 `com.google.cf.vulkan.venus`、`guest_renderengine_backend=skiavkthreaded`。
- **建议路线**：2D，然后 rutabaga + gfxstream（macOS 用 MoltenVK；Windows 上 gfxstream 有官方构建文档），Venus 放最后。

## 5. 其他坑

- **页大小**：本 build 内核是 4K（版本串带 `-4k`）。HVF 下宿主页是 16K，guest 内存映射的地址和长度要按 16K 对齐。CF 的 16K 变体在该 CI 分支没有构建。
- **仅 64 位**：能下到的 phone 目标都是 `_only_`，跑不了 32 位 ARM 应用。
- **virtio-mmio 行不通**：除非重打包 vendor ramdisk 加入 `virtio_mmio.ko`（来自 https://android.googlesource.com/kernel/prebuilts/common-modules/virtual-device/6.18/arm64/ ）并改 `modules.load`。直接做 virtio-pci 更省事。
- **PCI ECAM 地址**：QEMU 的高位 ECAM（0x4010000000）需要 40 位以上 IPA。Meta 的补丁 0052 用 `hv_vm_config_get_max_ipa_size` 判断后二选一；自写 VMM 直接用 0x3f000000 最稳。
- **arm64 设备树**：GKI 内建 `PCI_HOST_GENERIC`、PL011、PL031 RTC（gki_defconfig）。官方 QEMU 配置用 GICv3。sepolicy 里 RTC 标签对应 `9010000.pl031`（QEMU）或 `2000.rtc`（crosvm）。
- **内存与 CPU**：phone 配置是 4096 MB（`DGC/shared/phone/config_phone.json`），Google 的 macOS 探测也用 4096 MB、4 核，启动超时给到 1800 秒。纯软件渲染首启很慢，别把看门狗设太短。
- **SELinux**：`androidboot.selinux=permissive` 只是官方 launcher 在关闭 enforce 时才加的；拓扑不匹配就必须加。
- **WHPX arm64**：QEMU master 已有 `target/arm/whpx`（https://github.com/qemu/qemu/tree/master/target/arm/whpx ），可作参考实现。
- **x86_64 直启**：`pnpacpi=off` 是官方 QEMU 配置的一部分。ACPI/MP 表、PCI 配置访问方式这部分我没有调研。

探测脚本和取回的头部文件都在 `<调研时的本地副本>/`（脚本在其下 `scripts/zipprobe.py` 和 `scripts/parsehead.py`）。


## 实测更正（build 17174557，在 Peregrine 上启动到锁屏）

上面是启动之前的调研，下面这些是真正跑起来以后才确定的，以这里为准：

- **Vulkan 的 apex 选 `com.google.cf.vulkan.pastel`**，不是 `…swiftshader`：镜像里 SwiftShader 的包名叫 pastel，写错的话那个 apex 被跳过。
- **摄像头 HAL 必须选一个**：`androidboot.vendor.apex.com.google.emulated.camera.provider.hal=com.google.emulated.camera.provider.hal`。镜像里有三个变体，不选的话 `apexd-bootstrap` 一启动就中止、整机重启。
- **`frp` 分区是必须的**（上文标了「不确定」）：没有 `/dev/block/by-name/frp`，system_server 的「持久数据块」服务初始化超时，每十秒崩溃重启一次。1 MiB 的空白分区就够。
- **20 路控制台都要有**，编号以 `android17-qpr2-release` 分支的 `host/libs/vm_manager/crosvm_manager.cpp` 为准：
  0 内核、1 shell、2 logcat、3 keymaster、4 gatekeeper、5 蓝牙、6 gnss、7 location、8 confirmationui、9 uwb、10 oemlock、11 keymint、12 NFC、13 weaver、14/15 MCU、16 Ti50、17 JCardSim、18 传感器控制、19 传感器数据。
  confirmationui、uwb、oemlock、传感器这几个服务打不开自己那一路就中止，被 init 每 5 秒拉起一次。
- **传感器要有主机侧应答**：传感器服务启动时在 hvc18 上发 `list-sensors` 并一直等回答，system_server 又一直等传感器服务（卡在开机动画）。协议见 `crates/peregrine-runtime/src/sensors.rs` 开头的说明。
- **灯光服务**：要给 `androidboot.vsock_lights_port`（官方默认 6900）和 `androidboot.vsock_lights_cid`，否则它绑定端口失败后中止。
- **Thread 网络服务**：要给 `androidboot.openthread_node_id`（大于 0）。
- KeyMint 和 Gatekeeper 用的是镜像自带的「nonsecure」变体，在客户机里自己算，不需要主机侧的 secure_env。
- 还没解决的：蓝牙进程每 25 秒中止一次（等主机侧的蓝牙模拟器）、`com.android.phone` 无响应（没有调制解调器模拟器）。它们不影响开机。
