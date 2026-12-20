# 给 agent 的说明

Peregrine 是一个用 Rust 从零写的安卓模拟器（自研 VMM），支持 macOS（Apple Silicon）和 Windows 11（x64、ARM64）。
项目现状、哪些能用哪些不能用，见 [docs/STATUS.md](docs/STATUS.md) 的「进度」一节——以那里为准，不要假设没列出的功能存在。
给用户看的介绍是 [README.md](README.md)（英文在前、中文在后，两边内容要一致）。

## 一句话部署

用户说「把 Peregrine 部署到这台机器」时，按所在系统执行**一条**命令，然后用 `peregrine doctor --json` 确认。

**macOS（Apple Silicon，macOS 15+）**

```bash
curl -fsSL https://raw.githubusercontent.com/LexZeon/peregrine/main/scripts/install.sh | sh -s -- --edition all --with-image --with-gpu
```

`--with-image`（Windows 是 `-WithImage`）让脚本装完顺便下载安卓系统镜像（约 1.3 GB），之后 `peregrine boot --quiet`
或 `peregrine-player` 就能直接启动；不加的话之后单独运行 `peregrine image fetch`。
`--with-gpu`（Windows 是 `-WithGpu`）再构建 gfxstream，让安卓用这台电脑的显卡渲染（比软件渲染快十几到几十倍）。
macOS 上它要 `meson`、`ninja` 和 MoltenVK，缺了就跳过这一步、给出 `brew install meson ninja molten-vk`，约多半分钟；
Windows 上要 git 和 Python 3，编译器（llvm-mingw，官方发布包、核对校验和）和 meson 自动下载到安装目录里，
第一次约多下载 190 MB、多一两分钟。这一步失败不影响别的，安卓会用软件渲染。

**Windows 11（x64 或 ARM64），PowerShell**

```powershell
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/LexZeon/peregrine/main/scripts/install.ps1))) -Edition all -WithImage -WithGpu
```

（只要默认选项时可以简写成 `irm https://raw.githubusercontent.com/LexZeon/peregrine/main/scripts/install.ps1 | iex`。）

也可以先克隆仓库，再在仓库里运行同一个脚本（想先看看脚本做什么时）：

```bash
git clone https://github.com/LexZeon/peregrine.git && sh peregrine/scripts/install.sh --edition all --with-image --with-gpu
```

```powershell
git clone https://github.com/LexZeon/peregrine.git; powershell -ExecutionPolicy Bypass -File peregrine\scripts\install.ps1 -Edition all -WithImage -WithGpu
```

### 版本

| `--edition` / `-Edition` | 装什么 | 给谁用 |
|---|---|---|
| `dev` | `peregrine` 命令行 | 开发者、agent：无头运行、调试、自动化 |
| `player` | `peregrine-player` 窗口程序 | 普通用户：安卓界面、游戏键位 |
| `all`（默认） | 两个都装 | |

两者可以分别安装、互不依赖，也可以装在一起。

### 安装脚本做什么、不做什么

- 只往安装目录写东西（macOS `~/.peregrine`，Windows `%LOCALAPPDATA%\Peregrine`），**不需要管理员权限**。
  系统镜像（`images/`）和每台安卓的数据（`instances/`）也放在这个目录下。
- 需要本机已有 Rust 工具链（macOS 还需要 Xcode 命令行工具，Windows 还需要 MSVC 生成工具）；缺了会停下来并给出安装方法，不会擅自安装。
- macOS 上会给二进制做本机签名并带上虚拟化授权（系统要求）。
- 不修改 PATH（Windows 加 `-AddToPath` 才改用户 PATH）。
- 装了播放器（`player` 或 `all`）时：macOS 在「应用程序」里放一个带图标的 `Peregrine.app`（`/Applications`，写不了就是
  `~/Applications`；`--app-dir` 换地方，`--no-app` 不放）；Windows 在当前用户的开始菜单里加「Peregrine」（`-NoShortcut` 不加）。
  点开是启动器页面。

### 需要用户本人处理的事

遇到下面的情况，**停下来告诉用户**，不要想办法绕过：

- Windows 没开启「Windows 虚拟机监控程序平台」：`peregrine doctor` 会给出命令（`Enable-WindowsOptionalFeature -Online -FeatureName HypervisorPlatform -All`），它需要管理员权限并重启电脑。
- 任何需要管理员权限 / sudo、系统弹窗确认、或重启的步骤。

## 验证

```bash
peregrine doctor --json
```

`available` 为 `true` 表示这台机器可以运行虚拟机；为 `false` 时 `fix` 字段是修复方法。
`gpu.usable` 为 `true` 表示安卓会用显卡渲染；为 `false` 时会用软件渲染（能用，但游戏跑不动），`gpu.fix` 是补法。

## 启动和操作安卓

Apple Silicon 的 Mac 上可以正常用。Windows 11 ARM64 上能启动到桌面并联网（再次开机到桌面约 5.1 秒，Mac 约 3.4 秒）；
Windows x64 还不能启动安卓。Windows 方面 2026-12-11 起暂停开发，之后加的功能（拖入界面、声音）没在 Windows 上实测过，
想法和要做的事见 [docs/windows.md](docs/windows.md)。在这个仓库里开发时先只在 Mac 上做和验证。

系统镜像用 AOSP 的 Cuttlefish 版（arm64 主机用 `aosp_cf_arm64_only_phone-userdebug`）。一条命令下载并解压
（1.3 GB，实测 26 秒下完、共 42 秒）：

```bash
peregrine image fetch
```

它放到 `~/.peregrine/images/default`（`--dest` 可以换地方，`PEREGRINE_HOME` 可以换根目录）。
镜像目录只读，所有改动落在实例目录里；不给 `--image` / `--instance` 时，下面所有命令都用
`~/.peregrine/images/default` 和 `~/.peregrine/instances/default`，所以最短的用法就是
`peregrine image fetch` → `peregrine boot --quiet` → `peregrine wait-boot` → `peregrine shell …`。

```bash
peregrine boot --image <镜像目录> --instance <实例目录> --quiet
```

声音：`boot` 默认不给安卓声卡（安卓的音频服务把声音丢掉，agent 跑测试时不出声）。`--audio speaker` 从电脑的默认
输出设备放出来；`--audio silent` 有声卡、安卓里一切照常但不出声；`--audio wav:<文件>` 把安卓放的声音录成 16 位立体声 WAV
（按真实时间录，安卓停止放音时补好文件头，中途被杀掉也能打开），用来检查应用有没有出声、出的什么声。
环境变量 `PEREGRINE_AUDIO_OUT`（取值同上，另有 `off`）优先于命令行。实际用的是哪种看 `info` 的 `audio` 字段。
声音的延迟约 0.18 秒（安卓的音频驱动层写死了 85 毫秒的混音周期），不适合拿来测音画同步。
有声卡时开机整备多做两件事（`provision.rs` 的 `AUDIO_PORTS`、`MEDIA_VOLUME`）：开机早期把音频服务配置里的 MMAP 和压缩直通
输出端口去掉（镜像自带的音频服务对这两种流是空壳，交给它就没声音；游戏的 AAudio 低延迟流原来会走 MMAP），日志里是
「开机后 … 秒：…换好音频端口」；第一次开机把媒体音量开到最大（默认 5 / 15 档是 -33 dB，几乎听不见），在安卓的全局设置里记
`peregrine_media_volume=1`，之后用户自己调的音量保留。shell 用户调音量会被安卓的「音频加固」挡掉，要 `su 0`。
`tools/guest-glbench/tone [shared|mmap] [秒数] [振幅]` 用 AAudio 放 1 kHz 正弦波（`mmap` 是游戏常用的低延迟 + 独占模式），
配合 `--audio wav:<文件>` 量电平：振幅 0.5、媒体音量最大时 WAV 里应该是 -6 dBFS，两种模式都该有声。
注意别在 `taskpolicy -b` 下测：客户机跑不过来，混音线程会补静音，WAV 里全是 0。

新实例的用户数据盘（`/data`）默认 64 GiB，`--data-size <GiB>` 可以改，只在第一次创建实例时生效；盘是稀疏文件，
用多少占多少。大型游戏（比如绝区零）装好后还要在游戏里下载几十 GB 资源，内存也建议给 `--mem 8192`。

内存回收（只在 macOS 上，`virtio/balloon.rs`）：虚拟机有一块只用「空闲页上报」的内存气球（PCI 31 号槽），开机早期整备
`insmod` 镜像里的 `virtio_balloon.ko`（`provision.rs` 的 `BALLOON_DRIVER`，它不在自动加载的列表上）。安卓内核每攒够空闲的
4 MiB 整块就报上来（约 2 秒一批，每批最多 32 块），这边把这段先从虚拟机里拿掉（`hv_vm_unmap`）、用 `mmap(MAP_FIXED)` 换成
空白页（原来的页当场还给系统）、再映射回去，一块约 24 微秒。不能只 `madvise`：被客户机碰过的、映射给 Hypervisor.framework
的页，`MADV_FREE_REUSABLE` 和 `MADV_FREE` 都不起作用（实测占用一点不变）。实测安卓 6 GB、占满 4 GB 再释放，约 20 秒内
进程占用从 7.7 GB 回到 4.4 GB；开机后几秒就还掉 1 GB 多开机时的临时内存。安卓里碎成小块的空闲内存不报（Linux 只报
4 MiB 整块，和 Cuttlefish 官方的 crosvm 一样）。`info` 的 `memory`：`footprint_mb` 是进程现在占的（活动监视器里那个数），
`balloon.returned_mb` 是累计还了多少（同一块用完再空出来会再还）。Windows 上没加（没实测过）。

磁盘空间回收（只在 macOS 上真还，`virtio/blk.rs` 的 DISCARD、`disk/file.rs` 的 `punch_hole`）：块设备向安卓声明
DISCARD（每段最多 2 GiB、一次 32 段、按 4 KiB 对齐），安卓的 `/data` 是带 `discard` 选项的 f2fs，删了文件攒一批（约 25 秒）
就发下来；组合盘转给可写的分区，文件盘用 `fcntl(F_PUNCHHOLE)` 在 APFS 上打洞，稀疏的 `userdata.img` 当场缩回去。
头尾不满 4 KiB 的不打（DISCARD 只是提示）；只读分区、COW 层、Windows 上什么都不做。实测写 1 GB 再删，约 25 秒后
`userdata.img` 从 1228 MB 回到 186 MB，打洞共 62 毫秒。**只管以后删的**：升级前（v0.1.0 及以前，没有 DISCARD 时）删掉的
数据 f2fs 认为早就空着、不会再发，`sm fstrim` 对 `/data` 也报 0 字节；要收回只能在安卓里写一个大文件占满空闲空间再删掉。
`info` 的 `blk.discards` / `discard_ns` 是收到的回收请求数和打洞耗时。

多开（`instances.rs`）：每台安卓就是 `~/.peregrine/instances/<名字>` 一个目录，`-i` / `--instance` 给一个合法的名字
（1 到 40 个字，不含 `/ \ : * ? " < > |`，中文可以）就是这个目录，给路径就是那个路径。`peregrine instance list [--json]`
（最近用过的在前，带磁盘实际占用和运行中的进程号）、`create <名字>`、`copy <从> <名字>`（用 APFS 的克隆，
几十 GB 也是瞬间完成、不多占盘；日志、`run.json` 不带过去）、`rename`、`delete --yes`。虚拟机开着时实例目录里的
`lock` 文件被锁住（`File::try_lock`，进程退出系统自动放开，崩了也不会残留），同一台再开一次会直接报
「已经在运行了（进程 N）」；复制、改名、删除也先拿这把锁，运行中的不动。几台同时开时各用各的 adb 端口和控制通道，互不影响
（实测两台同时开机到桌面 3.4 / 3.6 秒）。

它会一直运行到虚拟机关机。另开一个终端（或把上面那条放到后台）操作它，
`--instance` 也可以用环境变量 `PEREGRINE_INSTANCE` 给：

`wait-boot` 可以紧跟在后台启动的 `boot` 后面：它等到安卓开机完成、开机整备（关锁屏等）做完、网络也通了才返回。
联网比桌面可用晚大约 4 秒（安卓内核的虚拟 Wi-Fi 驱动把扫描和连接各模拟成 2 秒，省不掉）；不需要网络时用
`wait-boot --no-network`，桌面可用就返回。

| 命令 | 作用 |
|---|---|
| `peregrine -i <实例> wait-boot [--no-network]` | 等安卓启动完成（M 系列上从启动命令算起桌面约 4 秒、联网约 8 秒） |
| `peregrine -i <实例> screenshot out.png` | 截图。直接读显存，约 20 毫秒，不经过安卓 |
| `peregrine -i <实例> location [纬度,经度]` | 定位模拟：安卓里的 GPS 报这个位置；`--route 点 点 …` / `--gpx 文件` 沿路线走（`--speed` 千米每小时，`--loop`），`--stop` 停下；不给参数时显示现在的（见下面「定位模拟」） |
| `peregrine -i <实例> record out.mp4 [--secs N]` | 录屏（画面和声音，MP4），Ctrl-C 或到时间停；`--detach` 开始后马上返回，之后 `record --stop`（见下面「录屏」） |
| `peregrine -i <实例> tap X Y` / `swipe X1 Y1 X2 Y2 [--ms N]` | 触摸。直接进虚拟触摸屏，坐标是屏幕像素 |
| `peregrine -i <实例> key home` | 按键：`home` `back` `menu` `power` `volume_up` `volume_down` `app_switch` |
| `peregrine -i <实例> type 文字` | 往当前有焦点的输入框里打字，中文、emoji 等任何文字都行（先 `tap` 一下输入框；没有输入框有焦点时报错） |
| `peregrine -i <实例> clipboard [文字]` | 不给文字时打印安卓剪贴板里的文字，给了就把安卓的剪贴板设成它（约 10 毫秒；要「用电脑的输入法」是当前输入法） |
| `peregrine -i <实例> shell <命令…>` | 在安卓里执行命令，退出码原样带回 |
| `peregrine -i <实例> install [-r] [-g] app.apk` | 装包；也可以是分包 `.xapk` / `.apks` / `.apkm`（几个 APK 一起装，里面的 OBB 放好；数据包没放全时报出来，再装一次只补没放好的） |
| `peregrine -i <实例> push 本地 设备路径` / `pull 设备路径 本地` | 传文件。`pull` 先收进临时文件，成功了才替换本地同名文件；本地路径是文件夹时放进去 |
| `peregrine -i <实例> info` | 屏幕大小、adb 地址等（JSON） |
| `peregrine instance list` / `create` / `copy` / `rename` / `delete` | 管理多台安卓（见上面「多开」） |
| `peregrine -i <实例> stop [--force]` | 停机：先让安卓把数据写到磁盘再断电，等进程退出才返回（不到一秒）。`--force` 是直接拔电源，刚写的数据可能丢 |
| `peregrine -i <实例> bench [--json]` | 量模拟器自己的开销：陷出往返、空闲陷出、截图、触摸到画面、CPU、内存、磁盘、adb 吞吐（约 1 分钟） |

图形渲染：`boot` 和 `peregrine-player` 默认 `--gpu auto`，找得到 gfxstream 的库（`libgfxstream_backend`，放在
`peregrine` 旁边或用 `PEREGRINE_GFXSTREAM_LIB` 指定）就用电脑的显卡，否则用软件渲染；`--gpu gfxstream` 要求必须用显卡，
`--gpu software` 强制软件渲染。实际用的是哪种看 `info` 的 `gpu` 字段。macOS 和 Windows 都能用显卡（Windows 上的库叫
`gfxstream_backend.dll`），库由安装脚本的 `--with-gpu` / `-WithGpu` 构建，细节见 [docs/research/gpu.md](docs/research/gpu.md)。用显卡时播放器的画面由显卡直接画到窗口上；
显示不对时给 `peregrine-player` 加 `--copy-frames` 换回由 CPU 拷贝画面。截图（`screenshot`、`--screenshot`）两种情况都能用。

性能保持：`boot` 和 `peregrine-player` 默认 `--host-boost auto`。Windows 上安卓在忙、电脑插着电时，主机上开一个
最低优先级的空转线程（8 核以上开 2 个），不让电源管理把芯片降到省电状态；闲下来 3 秒后停掉。macOS 上实测没有区别，auto 不开。
`on` 是忙了就开（不管电源和系统），`off` 是不开。现在的状态看 `info` 的 `host_boost`：
`active` 是不是开着，`load` 是安卓最近用了几个核（不算空转线程），`history` 是最近 10 秒的负载（每 250 毫秒一个），
`active_secs` 是一共开了多久，`switches` 是开停切换了几次；`host_cpu_ms` 和 `vcpu_runtime_ms` 是进程累计用掉的 CPU
和 hypervisor 记的 vCPU 累计运行时间（后者只有 Windows 有）。点击、按键（播放器里或控制通道的 `tap` / `swipe` /
`touch` / `key`）会让它立刻打开。

开机完成后会自动关掉锁屏并保持亮屏（`boot --keep-lock-screen` / `--allow-sleep` 可以关掉这两件事）。
还会装好并启用「用电脑的输入法」（`io.github.lexzeon.peregrine.ime`，源码和构建脚本在 `tools/peregrine-ime`，
构建好的安装包在 `crates/peregrine-runtime/assets/`，编进 `peregrine` 里）：一个没有界面的安卓输入法，经 adb 的抽象套接字
`peregrine_ime` 收主机送来的字、报告输入框焦点和光标位置，读写剪贴板（安卓 10 起只有默认输入法能在后台读剪贴板），
只接受 adb（shell / root）连进来。只在第一次装上时把它设成
默认输入法，之后用户在安卓设置里换成别的就不再换回来；按安装包内容判断要不要更新（记在 `/data/local/tmp/peregrine-ime.stamp`）。
`boot --no-input-method` 不装它。用户换成别的输入法后，`type` 和 `type_text` 对英文、数字和常见符号退回 `input text`。
跑性能测试时给 `boot` 加 `--no-serial-logcat`：它停掉把 logcat 写到串口的服务，空闲时虚拟机陷出从每秒两千多次降到
三百次左右；日志改用 `peregrine -i <实例> shell logcat -d` 取。

排查性能问题：`boot --stats` 结束时打印各类陷出的次数；再设环境变量 `PEREGRINE_MMIO_PROFILE=1`
会按寄存器地址列出陷出最多的 30 个。`bench` 里「客户机」开头的几项是在安卓里跑同一段代码
（`tools/guest-probe`），和主机上的结果直接对比，包括缓存维护指令、第一次执行一页代码的代价。
`tools/guest-glbench` 在安卓里量 GLES 的填充率和着色器算力，用来对比软件渲染和显卡渲染（构建方法见它的 `build.sh`）。
同一目录的 `glbench astc` 和 `vkastc`（Vulkan）测 ASTC 压缩纹理：读回像素和 astcenc 的结果逐像素对照，再量上传、
局部更新的速度和显存占用（数据和对照程序：`astc/make-astc.sh`）。改 gfxstream 的纹理相关代码后用它们验证。
gfxstream 的日志里每个应用建 VkDevice 时有一行 `ASTC emulation:off/on`：Mac 上打了补丁 0004 应该是 off。
`glbench gles3` 建 GLES 3 上下文，检查版本、flat 变量取哪个顶点、实例化、变换反馈、计算着色器；Mac 上打了补丁 0005
应该是 `RESULT version=3.1 flat_vertex=1 instanced=1 xfb=1 compute=1`（没打只有 GLES 2.0，建不出上下文）。
隐藏命令 `peregrine hv-bench`（只在 ARM64 主机上有）单独量 hypervisor 本身读写一次寄存器、发一次中断要多久。

看客户机开机时 CPU 花在哪：开机时设 `PEREGRINE_PC_SAMPLE_US=1000`（每个 vCPU 每毫秒采一次 PC，
`PEREGRINE_PC_SAMPLE_SECS` 秒后停，默认 20；采样期间占满一个主机核），开机后、停机前运行
`peregrine -i <实例> pc-report`：用同一次开机的 `/proc/kallsyms` 把地址对到内核函数名，按开机阶段
列出最热的函数和用户态 / 内核 / 空闲的比例。

对照试验用的环境变量（默认值就是实测最好的，平时不用设）：

| 变量 | 默认 | 作用 |
| --- | --- | --- |
| `PEREGRINE_MSIX` | 1 | 0 让 PCI 设备退回 INTx 中断 |
| `PEREGRINE_DOORBELL` | 0 | 1 让磁盘和 GPU 的 virtio 通知走 WHPX 门铃、不陷出（只有 Windows 有；实测送达慢约 150 微秒，所以默认不用） |
| `PEREGRINE_BLK_QUEUES` | 4 | 磁盘请求队列数（每个队列一个工作线程），1..16 |
| `PEREGRINE_BLK_FLUSH` | 1 | 0 让客户机的 FLUSH 不落盘、直接完成。**不安全**（主机崩溃或断电时安卓的文件系统可能损坏），只用来量刷盘占了多少时间 |
| `PEREGRINE_WRITE_THROUGH` | 0 | 仅 Windows：1 让可写的盘每次写都等落盘（直写），FLUSH 时就没多少要刷 |
| `PEREGRINE_BLK_POLL_US` | 200 | 磁盘工作线程处理完一批请求后原地等多少微秒再睡 |
| `PEREGRINE_IO_HANDLES` | 8 | 仅 Windows：每个镜像文件多开几个句柄，让几个线程同时读写时不在同一个文件对象上排队，1..32 |
| `PEREGRINE_IO_PERF` | — | 0 不提升设备线程的调度等级，2 像以前那样把设备线程也限定在性能核上（会和 vCPU 抢核） |
| `PEREGRINE_HOST_BOOST` | auto | 同 `--host-boost`，优先于命令行参数 |
| `PEREGRINE_AUDIO_OUT` | — | 同 `--audio`（`off` / `speaker` / `silent` / `wav:<文件>`），优先于命令行参数和播放器的设置 |
| `PEREGRINE_GFXSTREAM_FEATURES` | — | 原样交给 gfxstream 的特性开关，形如 `VulkanAllocateHostMemory:enabled,名字:disabled` |
| `MVK_CONFIG_FAST_MATH_ENABLED` | 0 | MoltenVK 自己的开关，Peregrine 默认设成 0（关掉快速数学）。开着时绝区零角色的脸满是噪点，关掉只慢 2% 到 3%（见 [docs/research/gpu.md](docs/research/gpu.md)「绝区零建模闪黑」） |

录屏（只在 macOS 上，`record.rs`）：画面直接从显存取（用显卡渲染时，有人要画面就在安卓交上一帧的那一刻从显卡读回），
声音从虚拟声卡分一份，交给 AVFoundation 用硬件编码写成 MP4（H.264 + AAC 48 kHz 立体声），不经过安卓、安卓里看不出在录。
帧率跟着 `refresh_hz`（30 到 60），画面不动时不出新帧；码率按分辨率和帧率算（4 到 40 Mbps）。竖屏（安卓转了屏）时画面照帧原样存，
文件里记着旋转角度，播放器里看是正的：命令行自己问安卓现在转了几个 90°，播放器用它自己知道的方向。
命令行 `boot` 默认没有声卡，要录声音给 `boot` 加 `--audio silent`（或 `speaker`）；没有声卡时只录画面，结束时会说。
控制通道：`{"cmd":"record","file":"<绝对路径>","rotation":0..3}`，`{"cmd":"record_stop"}` 回 `file`、`seconds`、`frames`、
`size`（字节数；不叫 `bytes`，那是协议里「后面跟着多少字节」的字段）、`audio`；`info` 的 `recording` 是正在录的文件和秒数。
虚拟机关掉时正在录的会先写完再退出。实测（M 系列，1280×720，显卡渲染）：录着时桌面滑动的卡顿帧比例和不录一样（1.4% 对 1.5%），
每帧取画面平均等 2.6 毫秒，60 帧 / 秒录满。

定位模拟（`location.rs`）：镜像里的定位服务（AOSP 的 `android.hardware.gnss-service.example`）有应用要 GPS 时每秒往
`/dev/gnss1`（hvc7）写一句 `CMD_GET_LOCATION`，主机答一行 GnssLogger 格式的 `Fix,GPS,纬度,经度,海拔,速度,精度,朝向,时间,…`
加四个换行。**每一列都得是合法的数**：定位服务用 `stod` 解析，解析不了就抛异常、整个服务崩掉重启（一开始照 NMEA 答就是这样崩的）。
没设过位置时不答，安卓里是镜像自带的假位置（美国山景城，时间停在 2018 年）。位置存在实例目录的 `location.json`，下次开机接着用；
沿路线走（`location_route`）时按真实时间匀速插值，朝向跟着路段变，走完停在终点并存下。`info` 的 `location` 是现在的位置，
其中 `asked_secs_ago` 是定位服务上次来问是几秒前（一两秒内说明安卓里有应用在用 GPS）。控制通道：
`{"cmd":"location","lat":…,"lon":…,"alt":…}`、`{"cmd":"location_route","points":[[纬度,经度],…],"speed_kmh":5,"loop":false}`、
`{"cmd":"location_stop"}`。实测改了位置到安卓里的应用收到约 0.6 秒（定位服务一秒问一次）。验证用 `tools/guest-location`：
构建方法见它的 `build.sh`，装上（`install -g`）后 `am start -n io.github.lexzeon.peregrine.locprobe/.Probe`，
`logcat -s PeregrineLoc` 里每秒一行收到的位置。

需要原生 adb 的话，`info` 里的 `adb` 地址可以直接 `adb connect`。
想在自己的程序里操作虚拟机，控制通道的协议（一行一个 JSON）见
`crates/peregrine-runtime/src/control.rs` 开头，地址和口令在 `<实例目录>/run.json`。

### 作为 MCP 服务接给 agent

```bash
peregrine mcp
```

走标准输入输出的 MCP 服务，操作默认那台安卓（别的加 `--instance <目录>`）。在 Claude Code 里接入：

```bash
claude mcp add peregrine -- peregrine mcp
```

工具：`status`、`start`（没在运行就启动并等到可用）、`stop`、`screenshot`（PNG，约 5 毫秒）、`tap`、`swipe`、`key`、
`type_text`、`clipboard`（读安卓的剪贴板，给了 `text` 就设成它）、`shell`、`launch_app`、`install_apk`、`push_file`、`pull_file`、
`record_start`（给 `path`，存到这台电脑上的 .mp4）、`record_stop`、`set_location`（`lat` / `lon`，或者 `route` 沿路线走）。
坐标都是屏幕像素，和截图一一对应。

### 图形界面

```bash
peregrine-player --image <镜像目录> --instance <实例目录> [--size 1920x1080] [--density 360] [--profile 键位方案.json] [--gpu auto]
```

不带参数打开时先显示启动器页面：「快速启动」按这台安卓上次的设置直接启动；下面是设置（界面语言、清晰度、横竖屏、刷新率、内存、
CPU、渲染、性能保持，新实例还有数据盘大小），「保存并启动」存进实例目录的 `player.json`。勾上「下次直接快速启动」后
打开就不再显示这一页（按住 Shift 打开时照样显示）。选了反而更慢的选项在下拉框里标「反而更卡」（清晰度和内存选中时下面再有一行黄字说明）：
清晰度比全屏时屏幕上的像素还大、刷新率超过显示器（软件渲染时超过 60）、内存超过电脑的一半；内存 8 GB 以上标「不会更快」，
渲染选软件标「游戏会很卡」，Mac 上性能保持选「开」标「测过没用」。CPU 核数还没有实测依据，没标。`--quick` 跳过这一页，`--launcher` 一定显示；命令行上给了
`--size`、`--mem` 这类参数、或者 `--screenshot` / `--exit-after` / `--drop` 这类自动化参数时也不显示，命令行参数优先于
`player.json`。自动化测试想走一遍「启动器 → 播放器窗口」时设环境变量 `PEREGRINE_LAUNCHER_AUTOSTART=1`
（画完两帧自己点「快速启动」）；隐藏参数 `--launcher-png <文件>` 不开窗口、把启动器页面画成 PNG。
还没有系统镜像（或不全）时，「快速启动」的位置换成「下载安卓系统镜像」按钮：和 `peregrine image fetch` 是同一段代码
（`peregrine_runtime::image_fetch`，curl 断点续传 + unzip），下到启动器用的镜像目录，进度条按 `Content-Range` 问到的总长算
（ci.android.com 不认 HEAD，只要第一个字节）；失败了再点一次接着下，下完自动换回「快速启动」。下载直接用编好的 app 的用户
靠这个，不用碰终端。

清晰度：默认「自动」，按主显示器全屏时放得下的最大 16:9 画面的实际像素算（全屏时侧边栏收起；72 的倍数，720 到 1440 之间）：
2560×1440 的屏（不管按 1 倍还是 2 倍显示）和 Retina 的 MacBook 上是 2560×1440，不缩放的 1080p 屏上是 1920×1080，1366×768 的屏上是
1280×720。全屏一比一，窗口里缩小显示（gfxstream 上屏用线性过滤，缩小看着清楚，拉大才糊）。以前按窗口默认大小（屏幕的 85%）算，
窗口一放大、一全屏就是拉大，2560×1440 的屏上全屏放大 1.18 倍，玩游戏发糊（2026-12-12 改）。
也可以选 720p / 1080p / 1440p / 2160p。屏幕密度按分辨率跟着变（720p 是 240 dpi，1080p 是 360），安卓界面的大小不变、只是更细；
`--size` 不给 `--density` 时也这样算。分辨率越高越吃显卡，游戏卡时降一档。

声音：播放器默认从电脑的默认输出设备出声（插耳机、连蓝牙时跟过去），启动器设置里的「声音」可以关（存在 `player.json`
的 `sound`），`--audio` 和 `boot` 的同名参数一样、优先于设置。打开时 `player.log` 里有一行「声音输出：<设备>（采样率、声道）」
和「声卡：48000 Hz、2 声道，缓冲 … 毫秒」；放音中途断续（欠载）时记一行「欠载 N 次」，用户说声音卡时先看这个。
安卓停止放音 15 秒后关掉输出设备，再有声音时重新打开。

安卓的屏幕刷新率：用显卡渲染时默认和主显示器一样（120 Hz 时触摸到画面比 60 Hz 快将近一半），软件渲染时 60
（软件渲染提高刷新率不更快，只更费 CPU）；`--refresh <Hz>` 可以指定。`boot` 默认 60，也有 `--refresh`。
分辨率太高、EDID 放不下时降到一半（比如 1080×2400 要 240 时给 120）。实际用的刷新率看 `info` 的 `refresh_hz`。

把文件拖进播放器窗口：`.apk` 直接安装（`pm install -r -t --bypass-low-target-sdk-block`，覆盖安装保留数据）；
新装的应用记成「用户自己装的」（`--install-reason 4`，`install` 命令和 MCP 的 `install_apk` 也是），安卓桌面会自动给它放图标；
分包 `.xapk` / `.apks` / `.apkm`（zip，APKPure、SAI、APKMirror、bundletool 生成的都行）里的 APK 在一个安装会话里一起装，
包里的 OBB 放到 `/sdcard/Android/obb/<包名>/`；`main|patch.<版本>.<包名>.obb` 放到 `/sdcard/Android/obb/<包名>/`
（同名覆盖），其他文件放进 `/sdcard/Download/`（同名时另起「名字 (1)」）。安卓还没启动完时先等它。拖着文件时画面上盖一层提示（松开后会怎样，处理不了的标红）；松手后画面下方一张卡片显示
进度和结果（成功 8 秒、失败 15 秒后消失，只画不接收点击），标题栏上同时有一行字。画这些东西时画面要经过 CPU，所以用显卡
直接画的窗口只在拖着、传着的这段时间临时换成 CPU 拷贝（和打开键位编辑一样），卡片消失后换回来（`drop_ui.rs`）。自动化测试可以用隐藏参数 `--drop <文件>`（可重复），
效果和拖进窗口一样。

把安卓里的文件取到电脑上：侧边栏的「文件」（macOS 菜单栏「安卓 → 安卓里的文件…」⇧⌘O）打开一个面板，列出
`/sdcard` 下 Download、DCIM、Pictures、Movies、Music、Documents、Recordings 里的文件（含子目录，跳过隐藏的，最新的 500 个，
新的在前，可以按图片 / 视频 / 音频 / 其他筛选）。macOS 上按住一行拖到访达、桌面就存到那里：用 AppKit 的文件承诺
（`NSFilePromiseProvider`），拖的时候只带文件名和类型，松手后才经 adb 取，在自己的后台队列上做，不卡窗口（`drag_out.rs`）；
每行的「存到下载」存进电脑的「下载」文件夹，同名时另起「名字 (1)」。取的时候和拖入文件共用画面下方那张进度卡片，
都是先收进临时文件、收完才改名，失败不留半个文件。面板开着时画面经过 CPU 拷贝，键盘不给安卓，Esc 关上。
隐藏参数 `--files-png <文件>` 连上已经在运行的那台安卓，把面板画成 PNG（不开窗口），改面板的样子后用它看。

剪贴板互通（只传文字，`clipboard.rs`）：安卓里复制的文字马上放进电脑的剪贴板；电脑上复制的文字在安卓里有输入框得到焦点时
交过去（之后输入框一直有焦点、窗口在前台时每秒看一次电脑剪贴板的计数）。不在没有输入框时交，是因为安卓 13 起剪贴板一变
左下角就弹几秒「已复制」预览，玩游戏时会盖住摇杆；安卓 17 只对 adb shell 设的剪贴板才不弹，输入法设的压不住。
两边都认得自己刚放进去的文字、不再传回去。开关在 macOS 菜单栏「安卓 → 和电脑共用剪贴板」和启动器的「剪贴板」，
存在 `player.json` 的 `clipboard`（默认开）；安卓里换成别的输入法时不起作用。Windows 上还没接电脑那边的剪贴板。
改了 `tools/peregrine-ime` 之后要重新构建安装包：工具链（JDK、r8、aapt2、apksig，都从官方下载）放在仓库外，见 `build.sh` 开头。

播放器的多开：启动器右上角选哪台（标「运行中」的那台不能再启动），下面一行「新建一台 / 复制 / 改名 / 删除」，
删除在 macOS 上是放进废纸篓（还能找回）。窗口标题是「Peregrine · 名字」（default 那台只写 Peregrine）。菜单栏「安卓 → 再开一台安卓…」
（⌘N，Windows 上 Ctrl+Shift+N）另起一个播放器进程、先显示启动器：一台安卓一个进程，一个出问题不连累别的。
不给 `--instance` 打开播放器时用 default；default 已经在运行时换最近用过、没在运行的那台。日志写进所选那台的 `player.log`。

不给 `--image` / `--instance` 时用 `~/.peregrine/images/default` 和 `~/.peregrine/instances/default`
（`PEREGRINE_HOME` 可以改这个根目录）。播放器里的安卓同样开着控制通道，上面那些命令对它也能用。

播放器窗口右侧是侧边栏：键位（打开键位编辑）、提示（在画面上标出每个按钮绑的键，存在 `player.json` 的
`key_hints`）、返回、主页、任务、应用（安卓的「所有应用」列表：装过的应用都在这里，桌面上不一定有图标）、
旋转、文件、定位（设安卓里 GPS 报的位置：粘贴地图上复制的「纬度, 经度」、点常用地点，或者朝东南西北挪 10 米）、
截图（存到「图片」里的 `Peregrine` 文件夹）、录屏（再点一下停，存到「影片」里的 `Peregrine` 文件夹，录着时按钮是红的、
标题栏写着「正在录屏」）、全屏、退出。macOS 上同样的操作在菜单栏里（编辑键位 ⌘K、所有应用 ⇧⌘A、旋转屏幕 ⌘R、定位 ⇧⌘L、开始 / 停止录屏 ⌥⌘R）；
F11 全屏，Windows 上 Ctrl+Shift+K 打开键位编辑、Ctrl+Shift+R 旋转。

横竖屏：安卓转屏时不换屏，而是把画面侧着画进同一块屏（虚拟显卡的帧），触摸屏也按帧算坐标。「用电脑的输入法」听安卓的显示变化，
把屏幕转了几个 90° 报给播放器（消息 `O`）；播放器把画面转正、窗口换成新的宽高比（全屏和最大化时加黑边；每个方向记着上次的
窗口大小，转回来时恢复），键位、按键提示、鼠标都按转正后的画面算，只在交给触摸屏的最后一步（`apply_outputs`）换回帧里的坐标
（`scale.rs` 的 `Rotation`）。转着屏时画面经 CPU 转正（16 行一组做，1080p 一帧约 1.1 毫秒，窗口大小时约 0.4 毫秒），
显卡直接画的子视图不转。以前只支持竖屏的应用在横屏模式下会侧着显示，就是缺这一步。侧边栏的「旋转」是
`wm user-rotation lock 1 / 0`：桌面和多数游戏固定了方向，安卓不转，这时标题栏提示一句并把设置撤回，免得之后打开能转的应用时
突然转过去。启动器里的「横屏 / 竖屏」是开机时屏幕本身的方向，竖屏游戏想用显卡直接画就选它。截图存的是转正以后的样子。没绑到键位上的 Esc 是安卓的「返回」；鼠标视角模式下第一次按 Esc
先放开鼠标。所有退出方式（菜单、Dock、注销关机、侧边栏、关窗口、Ctrl-C）都先让安卓落盘。

安卓里的输入框有焦点时（「用电脑的输入法」报来的），键盘不经过键位方案：窗口上打开电脑的输入法，拼写中的字先显示在
安卓的输入框里，上屏的字经输入法交进去；退格、回车、方向键、Tab、Ctrl 组合键照常当按键送进安卓，Esc 是「返回」；
正按着的游戏键先松开、鼠标视角先退出。候选窗放在输入框的光标旁边（应用不报光标时放在画面下方正中）。
macOS 上 winit 会把不经过拼写直接上屏的字（中文标点、表情与符号面板）丢掉，`typing.rs` 接管了它视图的 `insertText:` 自己收下。

键位方案按应用存在 `~/.peregrine/keymaps/<包名>.json`（`PEREGRINE_HOME` 下的 `keymaps`），前台应用一换就自动换方案
（`logcat -b events` 的 `wm_set_resumed_activity`）；`--profile <文件>` 指定的方案固定不换。编辑界面里点「＋ 添加」放
按钮，点按钮再按一个键（键盘、鼠标右键 / 中键 / 侧键、手柄按钮都行）就绑定，一个位置可以绑好几个键；拖动挪位置，
Esc 一层层退出（先停止绑定、再取消选中、再关闭，有没保存的改动时提示），Backspace 删除选中的按钮。
认得的游戏（绝区零、原神、崩坏：星穹铁道、鸣潮、和平精英……）第一次打开编辑时先套对应的模板。保存一个空方案就是删除它。
手柄用 gilrs（macOS 走 IOKit，Windows 走 Windows.Gaming.Input），左摇杆对应方案里的摇杆、右摇杆对应视角，
按钮在方案里叫 `PadA`、`PadB`、`PadLB`、`PadRT` 这类名字。

Windows 上播放器是窗口程序：双击打开时不带控制台窗口，出错时弹对话框；从 cmd / PowerShell 里启动时终端不等它退出
（日志和报错照样打在那个终端里），要等它就用 `start /wait`；输出重定向到文件时照常写进文件、不弹对话框。
自动化测试更适合用 `peregrine boot`。
播放器每次启动都把日志（信息级别以上，带时间，含致命错误和 panic）接着写进实例目录的 `player.log`
（默认 `%LOCALAPPDATA%\Peregrine\instances\default\player.log`，macOS 上在 `~/.peregrine/instances/default/`），
超过 2 MiB 时旧的改名成 `player.old.log`；用户报问题时要这个文件。出错对话框里写着它的路径。
别的库直接写到标准错误的（MoltenVK 的 `[mvk-warn]` / `[mvk-error]`）也收进这个文件，标 `STDERR`，同一行只在第 1、10、100……次记。
macOS 上播放器每 2 秒看一次电脑的内存，紧张（可用低于 35%）和每多换出 512 MB 时记一行，带虚拟机进程占多少；
安卓内存超过电脑内存一半时开机就记一条警告（启动器里也只给到一半）。用户说游戏卡、画面闪黑时先找同一时间的这几种记录，
原因见 [docs/research/gpu.md](docs/research/gpu.md) 的「绝区零建模闪黑」。

界面语言：简体中文和英文。默认跟着系统的语言列表走（列表里有中文就用中文，否则英文；只看第一个的话，首选英文、第二个是中文的
用户会突然看到英文），启动器第一行「语言 / Language」和 macOS 菜单栏的「Peregrine → 语言 / Language」都能切换，马上生效，记在
`<PEREGRINE_HOME>/ui.json`（所有实例共用）。环境变量 `PEREGRINE_LANG=zh|en` 优先，截英文界面的图时用。界面文字写成
`t!("中文", "English")`，两种挨着写，加新文字时两种都要写；`player.log` 不翻译。安卓系统自己的语言在安卓的设置里改，和这个无关。

### 在 Windows 真机上自检

```bat
scripts\win-ci.cmd
scripts\win-ci.cmd android
```

第一条：release 编译、`peregrine doctor`、全部测试。第二条再多做几步：像用户那样运行 `install.ps1 -WithGpu`（装到
`%LOCALAPPDATA%\Peregrine`，顺带构建 gfxstream，之后的安卓都用显卡渲染）、下载系统镜像、用一台全新的实例
（`instances\ci`）启动安卓、截一张图、记下开机时间线、跑 `peregrine bench`，最后开一次装好的播放器（窗口会在这台
电脑的屏幕上出现约两分钟），截下窗口画面（`player-*.png`）、在播放器里跑一遍 `bench`。
每做完一段，日志存在那台电脑的 `%TEMP%\peregrine-ci-logs`（`ci.log`，以及安卓的截图 `screen.png`）。
设了环境变量 `PEREGRINE_CI_LOG_REMOTE`（一个**私有**仓库的地址）时还会推到那里的 `ci-logs/<电脑名>` 分支，别的电脑
`git fetch <那个仓库> 'refs/heads/ci-logs/*:refs/remotes/ci/*'` 就能看到。日志里有电脑名和用户目录，本仓库是公开的，
不要推到本仓库（2026-12-13 公开时删掉了原来的 ci-logs 分支，存档在私有仓库 `LexZeon/peregrine-windows-archive`）。

## 在仓库里开发

```bash
cargo test --workspace          # 全部单元测试
cargo run -p peregrine -- doctor
```

- macOS 上 `cargo run` / `cargo test` 会经由 `scripts/macos-runner.sh` 自动给刚编译的二进制签名，不需要手动处理。
- 目录结构见 [docs/STATUS.md](docs/STATUS.md)；前期调研在 `docs/research/`。
- 发布：打 `v<版本>` 标签，`sh scripts/package-macos.sh` 打出 `dist/Peregrine-macos-arm64.zip`（`Peregrine.app` 里有播放器、
  命令行 `peregrine`、gfxstream 和 MoltenVK 两个库和它们的许可证；编译时去掉本机路径，ad-hoc 签名、没公证），附到 GitHub release 上。
  附件名不带版本号，README 里的 `releases/latest/download/…` 链接一直有效。只出 Mac 版，Windows 不出编译好的程序。
- 代码注释用中文，标识符用英文；注释写「为什么」，不要复述代码。播放器界面上的文字中英两种都写（`t!` 宏，见上面「界面语言」），
  命令行和日志用中文。
- 性能是这个项目的核心目标：改动数据路径（virtio 队列、块设备、显卡、输入）时避免多余的拷贝、陷出和每请求的堆分配，并用 `peregrine run --stats` 的陷出统计或实际读写速度说明效果。
