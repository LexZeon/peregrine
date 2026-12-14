# Windows：暂停开发，想法留在这里

2026-12-11 起 Windows 方面暂停，先专心把 Mac 做好。代码里已有的 Windows 支持（WHPX 后端、安装脚本、gfxstream 的
Windows 构建）保留，跨平台的库照常用，但新功能只在 Mac 上做和验证，不再在 Windows 真机上跑 CI。
恢复时从这份文档开始。

2026-12-14 两台 Windows 测试机上的 Peregrine 都删掉了（源码、安装、系统镜像、安卓实例、自检日志），
恢复时要重新克隆、按 `scripts\install.ps1` 装一遍，Rust 和 VS 生成工具还在。那边留下的自检日志和当时编的
Windows 版 gfxstream 存在私有仓库 `LexZeon/peregrine-windows-archive`。

## 现在的状态

| | 状态 |
|---|---|
| Windows 11 ARM64（骁龙 X 等） | 能开机到桌面、联网、用显卡渲染；全部测试通过。再次开机到桌面约 5.3 秒（Mac 3.4 秒） |
| Windows 11 x64（Intel / AMD） | 只有虚拟化层（WHPX），x86 的机器模型没写，安卓起不来 |

2026-12-11 之后加的功能**都没在 Windows 上实测过**：拖入文件的画面提示和进度卡片（`drop_ui.rs`）、声音（`audio.rs`）、
gfxstream 补丁 0004（ASTC 纹理只要优化排布支持就用原生的；Windows 构建也会打上，骁龙显卡要是支持 ASTC 就会从模拟换成原生，
NVIDIA 显卡不支持 ASTC，照旧模拟）、补丁 0005（主机驱动没有 `VK_EXT_provoking_vertex` 时替它报上，让安卓里的 GLES 从 2.0
变成 3.1；NVIDIA 的驱动本来就有这个扩展，应该不受影响，骁龙的不清楚）。另外 macOS 上开机参数关掉了 ANGLE 的
「多重采样渲染到纹理」模拟（MoltenVK 不给带输入附件的图像延迟分配显存，见 `docs/research/gpu.md`）；Windows 上没加。
骁龙显卡也是分块渲染的，ANGLE 同样会模拟，如果那边也出现设置页只剩色块，就把这个参数也加到 Windows 上。
它们都能编译（拖入界面是纯 egui；声音走 cpal 的 WASAPI），恢复时先在真机上过一遍。

## 想法和要做的事

### Windows x64：最大的空缺

1. **x86_64 机器模型**：LAPIC / IOAPIC（或 WHPX 的 x2APIC 模拟）、ACPI 表（MADT、MCFG、FADT）、PCI 主桥（ECAM）、
   Linux 的 x86 启动协议（bzImage、boot_params、e820）、时钟（TSC、HPET 或 PIT）、8250 串口。
   virtio 设备、磁盘、网络、显卡、声卡这些和架构无关，直接复用。
2. **系统镜像**：AOSP 有 x86_64 的 Cuttlefish（`aosp_cf_x86_64_phone`），`peregrine image fetch` 按主机架构选。
3. **ARM 应用怎么跑**：这是 x64 上真正难的一块。绝大多数游戏只带 arm64 代码，在 x86 安卓上要靠指令翻译。
   - 现成的都是闭源：Intel 的 libhoudini、谷歌的 libndk_translation（在官方安卓模拟器的镜像和 ChromeOS 里）。
     能不能合法拿来用要看许可，不能随便打包分发。
   - 开源里没有成熟的 arm64 → x86_64 用户态翻译（box64、FEX 是反方向的；AOSP 的 berberis 是 riscv64 → x86_64）。
   - 退路：只支持带 x86_64 版本的应用（部分 Unity 游戏有），装不了的给明确提示。

### Windows ARM64：性能差距

- 主要在硬件：这台 Cortex-X925 上一次广播刷 TLB 约 4.5 微秒（Mac 0.3），清一页指令缓存 5.4 微秒（Mac 0.7），
  还有勘误 4118414 让内核每次刷 TLB 做两轮广播同步。安卓开机时 fork 后的写时复制、mprotect、munmap 都要刷。
- 每次陷出 12.8 微秒（Mac 1.9），其中 VMM 这边约 5 微秒，大半是 hypervisor 的寄存器读写调用。可以再减少陷出次数、
  合并寄存器读写。
- WHPX 门铃（`PEREGRINE_DOORBELL=1`）省掉通知的陷出，但送达慢约 150 微秒，默认没开。可以只给吞吐型的队列开。
- 性能保持（`--host-boost`）在 Windows 上效果明显（软件渲染帧率翻倍），已经默认开。

### 声音

- cpal 在 Windows 上走 WASAPI 共享模式，一般是 48000 Hz 浮点。系统换了默认输出设备时 cpal 报 `StreamInvalidated`，
  `audio.rs` 会重新打开（代码已写，未实测）。蓝牙耳机切到通话模式时采样率可能变成 16000，靠插值转换。
- 低延迟：WASAPI 独占模式或 `IAudioClient3` 的小周期能把主机这段降到几毫秒，但安卓那边的 85 毫秒才是大头（见 [STATUS.md](STATUS.md)）。

### 其他

- 客户机里 `ping` 不通：Windows 没有不需要管理员权限的 ICMP 套接字。可以用 `IcmpSendEcho`（不需要管理员）代发。
- 安装：`install.ps1` 要先有 Rust 和 MSVC 生成工具，第一次现场编译好几分钟。要做真正的一句话安装，得用 CI 编好
  三个平台的安装包放到 GitHub Releases；没签名的 exe 从浏览器下载会被 SmartScreen 拦（`irm | iex` 不会）。
- 界面语言：`i18n.rs` 在 Windows 上现在只看 `LANG` 这类环境变量（一般没设），所以默认是英文。应该用
  `GetUserPreferredUILanguages` 取系统的语言列表，有中文就用中文，和 macOS 一样。启动器里照样能手动切换。
- 「Windows 虚拟机监控程序平台」没开时要管理员权限加重启，只能让用户自己做，`peregrine doctor` 给出命令。
- 真机 CI：`scripts\win-ci.cmd`，日志存在本机；设了 `PEREGRINE_CI_LOG_REMOTE`（私有仓库）才推到那里的
  `ci-logs/<电脑名>` 分支。日志里有电脑名和用户目录，本仓库公开了，不能再推到这里。原来的 ci-logs 分支
  在公开时删掉了，现在和当时编的 Windows 版 gfxstream 一起存在私有仓库 `LexZeon/peregrine-windows-archive`，
  恢复时可以直接把它设成 `PEREGRINE_CI_LOG_REMOTE`。
- Codex 2026-12-11 的代码评审（不限于 Windows）收在 [research/codex-review-2026-12-11.md](research/codex-review-2026-12-11.md)，
  6 条里 5 条还没做。
