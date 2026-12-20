# Peregrine 的设计和进度

这页是给开发者和 agent 的详细说明：设计取舍、代码目录、哪些已经能用、已知问题、还没做的。
**项目现状以这里的「进度」一节为准**，不要假设没列出的功能存在。给用户看的介绍在 [README](../README.md)。

## 设计

- **自研 VMM，只做同架构虚拟化**：arm64 主机跑 arm64 安卓，x64 主机跑 x86_64 安卓，不做指令翻译。
  - macOS：Hypervisor.framework + 内核态 GICv3（中断、定时器、WFI 都不陷出到用户态）。
  - Windows：Windows Hypervisor Platform（WHPX）。
- **性能优先的设备模型**：virtio 设备直接读写客户机内存（零拷贝）；支持间接描述符和 EVENT_IDX 以减少陷出和中断；virtio-pci 用 MSI-X，每个队列一个中断向量，客户机收中断不用再陷出来读状态寄存器；块设备多队列，一次向量化系统调用完成一个请求，并在连续 IO 时短暂轮询以省掉通知。
- **性能保持**：Windows 的电源管理在整机负载低时降频、让核心深度休眠，虚拟机里一串互相等待的短活每一环都要等它醒来。
  安卓在忙、电脑插着电时，主机上开一个最低优先级的空转线程顶住芯片的性能状态，闲下来就停（Windows ARM64 实测：
  软件渲染帧率翻倍，触摸到新画面快四成，随机读盘、截图快将近一半，全新开机 7.8 秒而不是 13.5 秒）。macOS 上量不出差别，默认不开。
- **屏幕刷新率跟显示器走**：用显卡渲染时，播放器里安卓的刷新率默认和主显示器一样（120 / 144 / 240 Hz），触摸到画面的
  延迟跟着帧间隔降（Mac 上 1080×2400 从 60 Hz 的 18.8 毫秒降到 120 Hz 的 10 毫秒）。软件渲染时提高刷新率不更快，保持 60 Hz。
- **打开就是启动器**：「快速启动」按上次的设置直接开；下面可以改清晰度（自动 / 720p / 1080p / 1440p / 4K）、
  横竖屏、刷新率、内存、CPU、渲染方式，每台安卓各存一份。「自动」清晰度按全屏时的实际像素算（最高 1440p）：
  2560×1440 的屏上就是 2560×1440，全屏一比一、窗口里缩小显示，放大窗口也不糊；分辨率变了，安卓的界面大小不变。
  装好后 macOS「应用程序」和 Windows 开始菜单里都有带图标的 Peregrine。
- **拖进窗口就能用**：APK 和分包（`.xapk` / `.apks` / `.apkm`）拖进播放器窗口直接安装（可以一次拖好几个），
  游戏的 OBB 数据包（单独拖的、分包里带的）自动放到 `Android/obb/<包名>/`，
  别的文件放进安卓的「下载」目录（相册、文件管理里马上能看到，同名不覆盖）。拖着还没松手时画面上就说明松开后会怎样；
  松手后画面下方一张卡片显示进度（百分比、已传多少）和结果，装好或出错都看得见，几秒后自己消失，不挡点击。
- **有声音**：虚拟声卡（virtio-snd）接到电脑的默认输出设备，插耳机、连蓝牙时自动跟过去；采样率不同时在主机这边转换。
  安卓按声音实际放出去的进度写数据，不会越放越快或越积越多。放音本身几乎不占 CPU（量不出来）。不碰电脑的麦克风
  （安卓里的麦克风是静音的模拟设备）。播放器默认出声、启动器里可以关；命令行默认不给声卡，`--audio` 打开。
- **两个可以分别或一起安装的组件**，共用同一个内核：
  - `peregrine`：给开发者和 agent 用的命令行（无头运行、截图 / 点击 / 装包 / 日志、MCP 服务）。
  - `peregrine-player`：给普通用户的图形界面（安卓画面 + 游戏键位映射）。
- **游戏键位映射**（`peregrine-keymap`）：点击、连点、摇杆、视角、技能轮盘、滑动、宏，方案用 JSON 描述。
  播放器里点「键位」直接在游戏画面上摆按钮、按一下键就绑定，也可以套「动作 / 射击 / MOBA」模板再拖到位；
  每个游戏存一份，切到哪个游戏自动换成它的键位。手柄（Xbox、PS4 / PS5、Switch Pro 等）即插即用：
  左摇杆走路、右摇杆转镜头，按钮和键盘键一样能绑到任何位置。
- **像手机一样操作**：窗口右侧一条极简侧边栏（键位、按键提示、返回、主页、多任务、所有应用、截图、全屏、退出），
  Esc 就是安卓的「返回」，一路退到桌面。退出（菜单、Dock、侧边栏、关窗口、注销关机）都先让安卓把数据写回磁盘。
- **直接用电脑上的输入法打中文**：安卓里自带一个「用电脑的输入法」，点一下输入框，电脑上装的输入法（拼音、五笔、
  日文、韩文……）打的字就进去了，候选窗跟着光标走，中文标点、表情也行；不用在安卓里另装输入法。输入框有焦点时键盘只管打字，
  不会触发游戏键位。

## 目录

| crate | 内容 |
|---|---|
| `peregrine-hv` | 虚拟化后端抽象：HVF（macOS）、WHPX（Windows ARM64 / x64） |
| `peregrine-vmm` | 机器模型：客户机内存、总线、PL011 / PL031、PCI 主桥、virtio（mmio 与 pci 两种传输；blk、console、rng、gpu、input、vsock、snd、balloon）、磁盘后端（稀疏镜像、写时复制、GPT 组合盘）、arm64 启动（设备树、内核加载、PSCI） |
| `peregrine-image` | 认识 Cuttlefish 镜像：拼 initrd、bootconfig、内核命令行和系统盘 |
| `peregrine-runtime` | 把上面这些拼成一台安卓虚拟机（设备插在哪、各路控制台、传感器），命令行和播放器共用 |
| `peregrine-adb` | 内置的 adb 客户端（shell、装包、推拉文件） |
| `peregrine-keymap` | 键鼠 → 多点触控的映射引擎 |
| `peregrine` | 命令行 |
| `peregrine-player` | 图形界面 |

## 进度

在 macOS（Apple Silicon）上实际跑通的：

- [x] HVF 后端、arm64 机器模型，启动 Linux 到串口 shell（多核、正常关机）
- [x] PCI 主桥 + virtio-pci：MSI-X（每个队列一个向量，经 GICv2m 帧落到 SPI 上），不支持 MSI 时每个槽位独占一条 INTx 线
- [x] virtio-blk / console / rng / gpu / input（多点触摸、键盘）/ vsock / snd
- [x] 声音：virtio-snd 声卡 + 主机放音（cpal，macOS 上是 CoreAudio）。实测从应用经安卓音频服务到电脑扬声器整条链路、
      数据逐样本原样到达；也能录成 WAV（`--audio wav:<文件>`，给自动化检查用）。游戏常用的 AAudio 低延迟流也有声音
      （镜像自带的音频服务对 MMAP 流是空壳，开机时去掉这个端口），第一次开机媒体音量开到最大（原来 5 / 15 档几乎听不见）
- [x] GPU 加速：virtio-gpu 3D + gfxstream，安卓的 SurfaceFlinger、系统界面、应用的 GLES / Vulkan 都跑在电脑的显卡上。
      macOS 上走 MoltenVK：1080p 下 GLES 填充 3460 帧/秒、复杂着色器 2843 帧/秒，软件渲染分别是 131 和 65
      （`tools/guest-glbench`）。Windows 上走显卡驱动的 Vulkan（ARM64 真机，NVIDIA 显卡）：填充 3221、着色器 4696 帧/秒，
      软件渲染 188 和 119，触摸到画面 7.1 毫秒（软件渲染 13.4）。有 gfxstream 的库就自动用，没有就退回软件渲染
      （`--gpu`，见 [AGENTS.md](../AGENTS.md)）。Mac 上游戏的 ASTC 压缩纹理直接交给显卡（gfxstream 原来先解压成普通纹理）：
      新建纹理快 17–30 倍、显存省九成（[docs/research/gpu.md](research/gpu.md)）。安卓里的 GLES 是 3.1
      （ANGLE 要的 `VK_EXT_provoking_vertex` MoltenVK 没有，由 gfxstream 替它报上，代价见下面已知问题）
- [x] 磁盘后端：安卓稀疏镜像、写时复制、GPT 组合盘（原始镜像只读，改动落在实例目录）
- [x] 启动安卓 17（AOSP Cuttlefish arm64）到桌面：`peregrine boot --image <镜像目录> --instance <实例目录>`
- [x] 传感器（加速度、陀螺仪、地磁、光线、气压等）的主机侧
- [x] 控制通道：截图直接读显存（约 20 毫秒）、触摸和按键直接进虚拟设备，不绕 adb
- [x] 内置 adb 客户端接入命令行：`shell` / `install` / `push` / `pull` / `wait-boot`（用法见 [AGENTS.md](../AGENTS.md)）
- [x] 播放器（`peregrine-player`）用同一套运行时启动安卓：窗口显示、鼠标点击、键位方案
- [x] 播放器里拖入文件：APK 和分包（.xapk / .apks / .apkm）安装，OBB 数据包放到对应的游戏目录，其他文件放进「下载」
- [x] 把安卓里的文件取到电脑上：侧边栏「文件」面板（`files.rs`、`files_ui.rs`），macOS 上拖到访达 / 桌面（文件承诺，
      松手时才取，`drag_out.rs`），各系统都能「存到下载」
- [x] 电脑和安卓共用剪贴板（文字）：经「用电脑的输入法」读写安卓的剪贴板，播放器对接 macOS 的剪贴板（`clipboard.rs`）；
      命令行 `peregrine clipboard`、MCP 的 `clipboard`
- [x] 内存气球（空闲页上报，只在 macOS 上）：安卓空出来的 4 MiB 整块换成空白页还给电脑；安卓 6 GB、占满 4 GB
      再释放，约 20 秒内进程占用从 7.7 GB 回到 4.4 GB。`info` 的 `memory` 里看占用和累计还了多少
- [x] 磁盘空间回收（virtio-blk DISCARD，macOS 上打洞）：安卓里删了文件，约 25 秒后 `userdata.img` 缩回去
      （写 1 GB 再删：1228 MB → 186 MB）。升级前删掉的不会自动收回
- [x] 播放器跟着安卓转屏：输入法报告屏幕方向，画面转正、窗口变成竖的 / 横的，触摸坐标换回帧里；侧边栏「旋转」（⌘R）
- [x] 播放器的启动器页面（快速启动 + 设置），按屏幕缩放自动定清晰度；安装脚本在 macOS「应用程序」里放 Peregrine.app、
      在 Windows 开始菜单里加快捷方式（图标由 `tools/make-icon` 生成）
- [x] 网络：virtio-net + 用户态 NAT（DHCP、DNS、TCP、UDP、ping；不需要管理员权限）。安卓里显示为连着
      名叫 VirtWifi 的 Wi-Fi，开机后自动连上
- [x] `peregrine image fetch` 一条命令下载系统镜像
- [x] 编好的 Mac 版（v0.1.0 起附在 GitHub release 上，`scripts/package-macos.sh`）：解压就能用，显卡渲染带在里面；
      启动器上没有系统镜像时有「下载安卓系统镜像」按钮（带进度条），不用碰终端
- [x] MCP 服务（`peregrine mcp`）：AI agent 直接启动安卓、截图、点击、打字、执行命令、装应用
- [x] 停机先让安卓把数据落盘再断电（`stop`、关窗口、Ctrl-C 都是；`stop --force` 才是拔电源）
- [x] `peregrine bench`：量模拟器自己这一层的开销（陷出往返、空闲陷出、截图、触摸到画面、CPU、内存、磁盘、adb）
- [x] WHPX 后端在 Windows 11 ARM64 真机上通过全部测试并把安卓启动到桌面（性能还不行，见下）
- [x] vCPU 采样（`PEREGRINE_PC_SAMPLE_US` + `peregrine pc-report`）：不需要客户机配合，按开机阶段列出客户机内核时间花在哪些函数上
- [x] 键位映射引擎（有单元测试）
- [x] 播放器里的键位编辑界面、按前台应用自动切换键位方案、手柄（摇杆、按钮）、按键提示叠加层
- [x] 播放器侧边栏和 macOS 菜单栏（返回、主页、多任务、所有应用、截图、全屏、退出）；Esc 是安卓的「返回」
- [x] 播放器界面中英双语（`crates/peregrine-player/src/i18n.rs`）：跟着系统的语言列表走，启动器和菜单栏里随时切换，记在 `ui.json`
- [x] 中文等任意文字输入：安卓里自带的「用电脑的输入法」（`tools/peregrine-ime`），播放器、命令行 `type`、MCP `type_text` 都走它
- [x] 多开（`crates/peregrine-runtime/src/instances.rs`）：`peregrine instance list|create|copy|rename|delete`，`-i` 可以直接给名字；
      实例目录里的 `lock` 文件保证同一台不会被开两次；启动器里选、新建、复制、改名、删除（进废纸篓），菜单「再开一台安卓…」
- [x] 录屏（`crates/peregrine-runtime/src/record.rs`，只在 macOS 上）：画面从显存取、声音从虚拟声卡分一份，主机用硬件编码写 MP4
      （H.264 + AAC），不经过安卓；`peregrine record`、控制通道 `record` / `record_stop`、MCP `record_start` / `record_stop`、
      播放器侧边栏「录屏」和 ⌥⌘R（存到「影片/Peregrine」）。竖屏时文件里记着旋转，播放器里是正的
- [x] 定位模拟（`crates/peregrine-runtime/src/location.rs`）：镜像里的定位服务每秒经 hvc7 问一次位置，主机答 GnssLogger 格式的
      `Fix` 行；停在一点或沿路线（几个点、GPX）匀速走；`peregrine location`、控制通道 `location` / `location_route` /
      `location_stop`、MCP `set_location`、播放器侧边栏「定位」面板（⇧⌘L）。位置存在实例目录的 `location.json`，下次开机接着用。
      验证工具 `tools/guest-location`（在安卓里要 GPS、把收到的位置记进 logcat）
- [x] 一句话安装脚本（macOS 和 Windows 11 ARM64 真机实测过，Windows 上 `-WithGpu` 在本机编译 gfxstream）

已知的问题：

- [ ] Windows ARM64 上开机仍比 Mac 慢：同一个实例再次开机到桌面约 5.3 秒（Mac 3.4 秒），全新实例第一次开机
      约 9 秒（Mac 约 5.3 秒）。最初是 46 秒，找到并改掉的原因依次是：没有窗口的进程被 Windows 当成后台任务降速；
      客户机第一次碰到每页内存都要 hypervisor 补映射（现在启动时后台多线程提前备好并钉住，内核所在的低端最先备）；
      磁盘请求排队（现在 4 个队列，每个镜像多开几个句柄并发读）；每次中断都要陷出来读状态寄存器（现在用 MSI-X）；
      MMIO 写陷出先读写入值（WHPX 上读一次寄存器 4.5 微秒，现在等设备要用时才读）；内核分配并清零用不上的
      64 MiB swiotlb、早期串口按默认级别补打日志（都已去掉）。
      用 vCPU 采样（`PEREGRINE_PC_SAMPLE_US` + `peregrine pc-report`）看，剩下的差距主要在硬件：这台机器
      （Cortex-X925）上一次广播刷 TLB 约 4.5 微秒（Mac 0.3），清一页指令缓存 5.4 微秒（Mac 0.7），而且 X925 有勘误
      4118414，内核每次刷 TLB 要做两轮广播同步。安卓开机时 fork 后的写时复制、mprotect、munmap 都要刷，开机前 4 秒
      合计约 2.7 个 vCPU 秒，还拉长了持锁时间（自旋锁等待约 2 个 vCPU 秒）。让主机闲着的核保持忙碌只快 10%。
      另外每次陷出 12.8 微秒（Mac 1.9），其中 VMM 这边约 5 微秒，大半是 hypervisor 的寄存器读写调用。
      客户机里计算、访存、系统调用、缺页、读计数器、定时器精度都和主机原生一样快（同一段计算客户机里 238 毫秒，
      这台 Mac 上 539 毫秒）。
- [ ] Windows 上客户机里 `ping` 不通：Windows 没有不需要管理员权限的 ICMP 套接字。TCP、UDP、DNS 正常
      （安卓自己的联网验证通过）
- [ ] Windows x64：只有虚拟化层，机器模型没写，也没在真机上跑过（Windows 暂停开发，见 [docs/windows.md](windows.md)）
- [ ] 声音的延迟约 0.18 秒：安卓的音频驱动层（镜像里自带的 AIDL 默认实现）把混音周期写死成 85 毫秒（4096 帧），
      声卡缓冲又是 85 毫秒。要降得换掉安卓里的音频驱动层（或者做 AAudio 的 MMAP 低延迟通路：现在 MMAP 端口是去掉的，
      低延迟流退回普通混音）
- [ ] Mac 上 GLES 的 flat 变量取图元的第一个顶点（GLES 规定取最后一个）。Metal 只支持第一个；为了让 ANGLE 开放
      GLES 3.x，gfxstream 替 MoltenVK 报了 `VK_EXT_provoking_vertex`（补丁 0005）。一个图元里各顶点的 flat 值相同时
      （最常见的用法，比如实例号、材质号）没区别，不同时会取到另一个顶点的值。要彻底解决得在 gfxstream 里重排索引
- [ ] 只能装有 64 位 ARM（arm64-v8a）版本的应用。系统镜像是纯 64 位的，Apple Silicon 和新的 ARM 大核本身也不能执行
      32 位 ARM 代码；只有 32 位版本的老应用（谷歌商店 2019 年起要求 64 位）安装时会提示装不了，要支持得做 32→64 位的指令翻译

还没做的：

- [ ] Windows x64 上的 GPU 加速实测（库照样能构建，但 x64 上安卓还起不来）
- [ ] 蓝牙、电话、摄像头、麦克风的主机侧
- [ ] 与现有模拟器的性能对比
