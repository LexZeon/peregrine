<div align="center">

<p align="right"><a href="#zh"><img src="docs/images/lang-zh.svg" alt="中文" height="30"></a></p>

# 🦅 Peregrine

<b>An Android emulator for Apple silicon Macs, written from scratch in Rust. Android 17 on your Mac's own GPU, at the home screen in about four seconds.</b><br>
<b>给 Apple 芯片 Mac 的安卓模拟器，用 Rust 从零写成。安卓 17 跑在 Mac 自己的显卡上，约 4 秒开到桌面。</b>

<img src="docs/images/hero.png" alt="The Peregrine window showing Android 17's Android version page, with Peregrine's sidebar on the right / Peregrine 窗口里安卓 17 的「Android 版本」页面，右边是 Peregrine 的侧边栏" width="100%">

<a href="#install">🚀 Install</a> · <a href="#features">✨ Features</a> · <a href="#agents">🤖 For agents</a> · <a href="#tested">🧪 Tested</a> · <a href="#privacy">🔒 Privacy</a> · <a href="#thanks">🙏 Thanks</a> · <a href="#zh">📖 中文</a>

</div>

> **Early and rough.** Apple silicon Macs only (macOS 15 or later); tested on one Mac (M2 Max, macOS 27). No Google Play. Windows work is paused ([docs/windows.md](docs/windows.md)).
>
> **早期版本。** 只支持 Apple 芯片的 Mac（macOS 15 或更新），只在一台 Mac（M2 Max、macOS 27）上测过。没有 Google Play。Windows 暂停开发（[docs/windows.md](docs/windows.md)）。

<a id="en"></a>

## 🌍 English

Peregrine runs Android 17 (the AOSP build Google makes for virtual devices) on an Apple silicon Mac. It has its own virtual machine monitor on Apple's Hypervisor.framework: ARM Android on an ARM Mac, with no instruction translation. Graphics run on your Mac's GPU through gfxstream and MoltenVK. It is free and open source (Apache-2.0).

It comes in two parts, installed together or separately:

- **Peregrine**, the window app: play games and use apps, with keymapping, gamepads and drag-to-install.
- **`peregrine`**, the command line and MCP server: developers and AI agents boot Android without a window, take screenshots, tap, type and install.

<table>
<tr>
<td width="58%" valign="top"><img src="docs/images/chinese-input.png" alt="Android's settings search with a Chinese sentence and an emoji typed into it" width="100%"><br><sub><b>⌨️ Type with your Mac's input method</b><br>Click a text field and type with whatever input method your Mac uses: Chinese, Japanese, Korean, emoji. No Android keyboard to install, and game keys stay out of the way while you type.</sub></td>
<td width="42%" valign="top"><img src="docs/images/launcher-en.png" alt="Peregrine's launcher: a Quick start button and settings for clarity, orientation, sound, refresh rate, memory, CPU and rendering" width="100%"><br><sub><b>🚀 Opens to a launcher</b><br>Quick start with your last settings, or change clarity, orientation, sound, refresh rate, memory, CPU and rendering. Each Android keeps its own.</sub></td>
</tr>
</table>

<a id="features"></a>

### ✨ Features

- ⚡ **Quick to start, safe to stop.** From the start command to the Android home screen in about 4 seconds, online about 4 seconds later. Quitting (menu, Dock, sidebar, closing the window, logging out) lets Android write its data to disk first.
- 🎮 **Your Mac's GPU.** Android's GLES and Vulkan run on the Mac's GPU (gfxstream + MoltenVK). At 1080p a fill-rate test runs at 3,460 fps, against 131 with software rendering. Games' ASTC textures go straight to the GPU: creating them is 17–30× faster and takes about 90% less video memory. Apps get GLES 3.1.
- 🖥️ **Sharp and smooth.** "Auto" clarity renders at the pixels your screen shows in full screen (up to 1440p), so the picture is never stretched. The refresh rate follows your display: touch to picture drops from 18.8 ms at 60 Hz to 10 ms at 120 Hz.
- 🕹️ **Keymapping and gamepads.** Place buttons right on the game: tap, rapid tap, joystick, camera look, skill wheel, swipe, macros. Start from an action, shooter or MOBA template. Each game keeps its own layout, and Peregrine switches to it when the game comes to the front. Xbox, PlayStation and Switch Pro controllers work when plugged in.
- 📦 **Drag in to install.** Drop APKs and split packages (`.xapk`, `.apks`, `.apkm`) onto the window, several at once. OBB data goes to the game's folder; any other file lands in Android's Downloads. A card shows the progress and the result.
- 📤 **Drag files out.** **文件** (Files) on the sidebar lists Android's downloads, photos, screenshots, videos, music and documents, newest first. Drag one to Finder or the desktop to save it there (macOS), or click Save to put it in your Downloads folder.
- 🔄 **Rotate.** Press **旋转** (Rotate) or ⌘R to turn Android between landscape and portrait; the window follows, also when an app turns the screen by itself.
- 📋 **Shared clipboard.** Text you copy in Android is on your Mac's clipboard right away; text you copy on the Mac is ready to paste as soon as you tap a text field in Android.
- 🗂️ **Several Androids at once.** Keep separate Androids side by side, each with its own apps, accounts and settings (say, one per game account). Pick, add, copy, rename or delete them on the start page; **安卓 → 再开一台安卓…** (Open Another Android, ⌘N) opens one more window. A copy takes no extra disk space until the two start to differ.
- 🧠 **Gives memory and disk space back.** When Android frees memory (say, after you close a big game), Peregrine hands it back to your Mac within seconds instead of holding on to it. Files you delete in Android free the same space on your Mac about half a minute later.
- 🔊 **Sound.** Android plays through your Mac's default output and follows you to headphones and Bluetooth. Games' low-latency audio works too. Change the volume in Android's Settings → Sound.
- 📱 **Feels like a phone.** A slim sidebar with keymap, key hints, back, home, recents, all apps, screenshot, full screen and quit. Esc is Android's Back.
- 📍 **Location.** Set where Android thinks it is: paste coordinates from a map, pick a city, or step 10 m in any direction, and apps that use GPS get that place. From the command line it can also walk a route (a list of points or a GPX file) at the speed you choose.
- 🎬 **Screen recording.** One click (or ⌥⌘R) records the screen and sound to an MP4 in Movies → Peregrine. The Mac's hardware encoder does the work, so games don't slow down. macOS only for now.
- 🌏 **English and Chinese.** The app follows your Mac's languages (Chinese if it is in your list, English otherwise). Switch any time from the launcher's first row or Peregrine → 语言 / Language in the menu bar; the change takes effect at once.
- 🌐 **Networking without admin rights.** Android sees a Wi-Fi network; on the Mac it is a user-space NAT (TCP, UDP, DNS, ping).

<a id="install"></a>

### 🚀 Install

**Download the app** (Apple silicon, macOS 15 or later): get `Peregrine-macos-arm64.zip` from the [latest release](https://github.com/LexZeon/peregrine/releases/latest), unzip it and drag **Peregrine** into Applications. GPU rendering is included. The app is not notarized by Apple, so the first time macOS will not open it: go to System Settings → Privacy & Security and click **Open Anyway** next to Peregrine. Installing from Terminal skips that step:

```bash
curl -fL https://github.com/LexZeon/peregrine/releases/latest/download/Peregrine-macos-arm64.zip -o /tmp/Peregrine.zip && ditto -x -k /tmp/Peregrine.zip /Applications && open /Applications/Peregrine.app
```

On first launch, press **下载安卓系统镜像** (Download the Android system image, about 1.3 GB, from Google's ci.android.com), then **快速启动** (Quick start). The command line is inside the app: `/Applications/Peregrine.app/Contents/MacOS/peregrine`.

**Or build from source.** Tell your AI agent (Claude Code, Codex, Cursor…):

> Install Peregrine on this Mac by following AGENTS.md in https://github.com/LexZeon/peregrine: the player and the command line, with the Android system image and GPU rendering.

Or run it yourself in Terminal:

```bash
curl -fsSL https://raw.githubusercontent.com/LexZeon/peregrine/main/scripts/install.sh | sh -s -- --edition all --with-image --with-gpu
```

- It builds from source, so it needs [Rust](https://rustup.rs) and the Xcode Command Line Tools (`xcode-select --install`). GPU rendering also needs `brew install meson ninja molten-vk`; without them Android uses software rendering. When something is missing the script stops and says what to install. It never installs anything by itself.
- Everything goes in `~/.peregrine`, with no administrator rights, plus `Peregrine.app` in Applications. Your PATH is left alone.
- `--with-image` downloads the Android system image (about 1.3 GB) from Google's Android build server, ci.android.com. Peregrine does not redistribute it.

Then open **Peregrine** from Applications and press **快速启动** (Quick start). To install a game, drag its APK onto the window; to set up keys, press **键位** (Keymap) on the sidebar.

<a id="agents"></a>

### 🤖 For developers and AI agents

The command line is `~/.peregrine/bin/peregrine`. Everything an agent needs is in [AGENTS.md](AGENTS.md).

```bash
peregrine boot --quiet                 # Android with no window
peregrine wait-boot                    # until the home screen is up and online
peregrine screenshot shot.png          # reads the framebuffer directly, about 20 ms
peregrine tap 640 360
peregrine type "hello 你好"             # any language, through the built-in input method
peregrine install game.apkm            # APKs and split packages, OBB data included
peregrine shell getprop ro.build.version.release
peregrine stop                         # Android writes its data to disk, then power off
```

`peregrine mcp` runs it as an MCP server, so an agent can boot Android, look at the screen, tap, type, run commands and install apps by itself. `boot --audio wav:<file>` records what Android plays, to check an app's sound in tests.

<details>
<summary><b>⚙️ How it works</b></summary>

- **Its own VMM, same architecture only.** ARM Android on an ARM Mac. Hypervisor.framework with the in-kernel GICv3: interrupts, timers and WFI do not exit to user space.
- **Devices built for speed.** virtio devices read and write guest memory directly (zero copy), with indirect descriptors and EVENT_IDX to cut exits and interrupts. virtio-pci uses MSI-X with one vector per queue. The block device has several queues and finishes a request with one vectored system call.
- **Devices:** block, network, console, entropy, GPU (3D, gfxstream), input (multi-touch, keyboard), vsock, sound, and the Mac side of the sensors (accelerometer, gyroscope, magnetometer, light, pressure).
- **Disks:** Android sparse images, copy-on-write and GPT composite disks. The downloaded image stays read-only; changes go in the instance folder. The data disk is a 64 GiB sparse file that only takes the space it uses.

| crate | what it does |
|---|---|
| `peregrine-hv` | hypervisor backends: HVF (macOS), WHPX (Windows) |
| `peregrine-vmm` | the machine: memory, buses, PCI, virtio devices, disks, arm64 boot |
| `peregrine-image` | reads Cuttlefish images: initrd, bootconfig, kernel command line, system disk |
| `peregrine-runtime` | puts them together into an Android VM; shared by the command line and the player |
| `peregrine-adb` | built-in adb client |
| `peregrine-keymap` | keyboard, mouse and gamepad → multi-touch |
| `peregrine` | command line and MCP server |
| `peregrine-player` | the window app |

What works, what doesn't, and the measurements behind the numbers above: [docs/STATUS.md](docs/STATUS.md) (Chinese). Design notes: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md), [docs/research/](docs/research/).

</details>

<a id="tested"></a>

### 🧪 Tested

On one Mac: M2 Max, 32 GB, macOS 27. Zenless Zone Zero installs and runs on the GPU; its title screen runs at about 60 fps at 2560×1440 (inside the game world is not measured yet).

Known issues:

- Only apps with a 64-bit ARM (arm64-v8a) build. The system image is 64-bit only, and Apple silicon cannot run 32-bit ARM code.
- No Google Play or Google services (the image is plain AOSP). Apps that require them may not work.
- Give Android 8 GB (at most half of your Mac's memory). More is no faster and can make games stutter. Memory Android frees goes back to the Mac, but only in whole 4 MiB blocks, so small scattered free pieces stay with Android. The launcher marks the settings that make things slower.
- Sound lags about 0.18 s behind the picture: Android's audio HAL in the image mixes in fixed 85 ms periods.
- On the Mac, GLES flat varyings take the first vertex of a primitive (GLES says the last). When every vertex has the same value, the usual case, nothing changes.
- Not there yet: camera, microphone, Bluetooth and phone. Android's microphone is a silent virtual device.

<a id="privacy"></a>

### 🔒 Privacy

- No account, no telemetry. Peregrine downloads only what you ask for: its source and gfxstream from GitHub when installing, and the Android image from ci.android.com.
- It never opens your Mac's microphone or camera.
- Android cannot reach services on your Mac's localhost unless you turn that on.

<a id="thanks"></a>

### 🙏 Thanks

- [Android Open Source Project](https://source.android.com/) and [Cuttlefish](https://source.android.com/docs/devices/cuttlefish) (Google): the Android system and its virtual-device build.
- [gfxstream](https://github.com/google/gfxstream) (Google, Apache-2.0): GPU streaming. Peregrine applies five small patches ([scripts/gfxstream-patches](scripts/gfxstream-patches)).
- [MoltenVK](https://github.com/KhronosGroup/MoltenVK) (Khronos Group, Apache-2.0): Vulkan on Metal.
- Rust crates including [egui](https://github.com/emilk/egui), [winit](https://github.com/rust-windowing/winit), [cpal](https://github.com/RustAudio/cpal), [gilrs](https://gitlab.com/gilrs-project/gilrs), [smoltcp](https://github.com/smoltcp-rs/smoltcp) and [vm-fdt](https://github.com/rust-vmm/vm-fdt). The full list is in `Cargo.lock`.
- Written with [Claude Code](https://claude.com/claude-code).

### 📄 License

[Apache-2.0](LICENSE). Android is a trademark of Google LLC. Peregrine is an independent project and is not affiliated with or endorsed by Google, Apple or any game publisher.

---

<a id="zh"></a>
<p align="right"><a href="#top"><img src="docs/images/lang-en.svg" alt="English" height="30"></a></p>

## 🀄 中文

<p align="center"><a href="#zh-install">🚀 安装</a> · <a href="#zh-features">✨ 功能</a> · <a href="#zh-agents">🤖 给 agent</a> · <a href="#zh-tested">🧪 测试情况</a> · <a href="#zh-privacy">🔒 隐私</a> · <a href="#zh-thanks">🙏 致谢</a></p>

Peregrine 在 Apple 芯片的 Mac 上跑安卓 17（谷歌给虚拟设备出的 AOSP 版本）。它有自己的虚拟机监视器，建在苹果的 Hypervisor.framework 上：ARM 的 Mac 跑 ARM 的安卓，不做指令翻译。画面用 gfxstream 和 MoltenVK 交给 Mac 自己的显卡渲染。免费、开源（Apache-2.0）。

分两个部分，可以一起装，也可以只装一个：

- **Peregrine** 窗口程序：玩游戏、用应用，带键位映射、手柄、拖进来安装。
- **`peregrine`** 命令行和 MCP 服务：开发者和 AI agent 不开窗口就能启动安卓、截图、点击、打字、装应用。

<table>
<tr>
<td width="58%" valign="top"><img src="docs/images/chinese-input.png" alt="安卓设置的搜索框里打进了一句中文和一个表情" width="100%"><br><sub><b>⌨️ 用 Mac 上的输入法打字</b><br>点一下输入框，用 Mac 上装的输入法直接打：中文、日文、韩文、表情都行。不用在安卓里另装输入法；打字的时候游戏键位不会误触发。</sub></td>
<td width="42%" valign="top"><img src="docs/images/launcher.png" alt="Peregrine 的启动器：快速启动按钮，以及清晰度、方向、声音、刷新率、内存、CPU、渲染的设置" width="100%"><br><sub><b>🚀 打开就是启动器</b><br>「快速启动」按上次的设置直接开，也可以改清晰度、方向、声音、刷新率、内存、CPU、渲染方式。每台安卓各存一份。</sub></td>
</tr>
</table>

<a id="zh-features"></a>

### ✨ 功能

- ⚡ **开得快，关得稳。** 从启动命令到安卓桌面约 4 秒，再过约 4 秒联网。退出（菜单、Dock、侧边栏、关窗口、注销关机）都先让安卓把数据写回磁盘。
- 🎮 **用 Mac 自己的显卡。** 安卓里的 GLES 和 Vulkan 都跑在 Mac 的显卡上（gfxstream + MoltenVK）。1080p 下填充测试 3460 帧/秒，软件渲染只有 131。游戏的 ASTC 压缩纹理直接交给显卡：新建纹理快 17–30 倍，显存省九成左右。应用拿到的是 GLES 3.1。
- 🖥️ **清楚、跟手。** 「自动」清晰度按全屏时屏幕的实际像素渲染（最高 1440p），画面不会被拉伸放大。刷新率跟着显示器走：触摸到画面的延迟从 60 Hz 时的 18.8 毫秒降到 120 Hz 时的 10 毫秒。
- 🕹️ **键位映射和手柄。** 直接在游戏画面上摆按钮：点击、连点、摇杆、视角、技能轮盘、滑动、宏；可以从「动作 / 射击 / MOBA」模板开始改。每个游戏存一份，切到哪个游戏就换成它的键位。Xbox、PlayStation、Switch Pro 手柄插上就能用。
- 📦 **拖进来就装。** APK 和分包（`.xapk`、`.apks`、`.apkm`）拖进窗口直接安装，一次可以拖好几个。OBB 数据包自动放进游戏的目录，别的文件放进安卓的「下载」。画面下方一张卡片显示进度和结果。
- 📤 **把文件拖出来。** 侧边栏的「文件」列出安卓里的下载、相册、截图、视频、音乐和文档，新的在前。拖到访达或桌面就存到那里（macOS），也可以点「存到下载」存进电脑的「下载」文件夹。
- 🔄 **横竖屏一键切换。** 点侧边栏的「旋转」或按 ⌘R，安卓在横屏、竖屏之间切换，窗口跟着变；应用自己转屏时也一样。
- 📋 **剪贴板互通。** 安卓里复制的文字马上就在电脑的剪贴板里；电脑上复制的文字，在安卓里点一下输入框就能粘贴。
- 🗂️ **多开。** 好几台安卓各管各的：应用、账号、设置互不相干（比如一个游戏账号一台）。在启动页上选、新建、复制、改名、删除；菜单栏「安卓 → 再开一台安卓…」（⌘N）再开一个窗口。复制出来的那台在两边出现差别之前不多占磁盘。
- 🧠 **用完的内存和磁盘空间还给电脑。** 安卓释放的内存（比如关掉一个大型游戏后）几秒内就还给 Mac，不会一直占着；在安卓里删掉的文件，大约半分钟后 Mac 上也腾出同样的空间。
- 🔊 **有声音。** 安卓的声音从 Mac 的默认输出设备放出来，插耳机、连蓝牙时自动跟过去。游戏的低延迟音频也有声。音量在安卓的「设置 → 声音」里调。
- 📱 **像手机一样操作。** 窗口右侧一条细侧边栏：键位、按键提示、返回、主页、多任务、所有应用、截图、全屏、退出。Esc 就是安卓的「返回」。
- 📍 **定位模拟。** 设安卓以为自己在哪：粘贴地图上复制的坐标、点一个城市，或者朝东南西北挪 10 米，用 GPS 的应用拿到的就是这里。命令行还能按设定的速度沿路线走（几个点或者 GPX 文件）。
- 🎬 **录屏。** 点一下（或 ⌥⌘R）把画面和声音录成 MP4，存在「影片」里的 Peregrine 文件夹。用 Mac 的硬件编码，游戏不会因此变卡。目前只在 macOS 上有。
- 🌏 **中文和英文。** 界面跟着 Mac 的语言走（语言列表里有中文就用中文，否则英文）。启动器第一行、菜单栏的 Peregrine → 语言 / Language 都能随时切换，马上生效。
- 🌐 **联网不用管理员权限。** 安卓里看到的是一个 Wi-Fi；Mac 这边是用户态的 NAT（TCP、UDP、DNS、ping）。

<a id="zh-install"></a>

### 🚀 安装

**直接下载**（Apple 芯片，macOS 15 及以上）：在[最新版本](https://github.com/LexZeon/peregrine/releases/latest)里下载 `Peregrine-macos-arm64.zip`，解压后把 **Peregrine** 拖进「应用程序」。显卡渲染已经带在里面。这个程序没经过苹果公证，第一次打开时 macOS 会拦下：到「系统设置 → 隐私与安全性」里，在 Peregrine 那一行点「仍要打开」。用「终端」安装可以跳过这一步：

```bash
curl -fL https://github.com/LexZeon/peregrine/releases/latest/download/Peregrine-macos-arm64.zip -o /tmp/Peregrine.zip && ditto -x -k /tmp/Peregrine.zip /Applications && open /Applications/Peregrine.app
```

第一次打开时点「下载安卓系统镜像」（约 1.3 GB，从谷歌的 ci.android.com 下载），下完点「快速启动」。命令行在 app 里面：`/Applications/Peregrine.app/Contents/MacOS/peregrine`。

**或者从源码构建。** 交给你的 AI agent（Claude Code、Codex、Cursor……），发这句话：

> 按 https://github.com/LexZeon/peregrine 里的 AGENTS.md，把 Peregrine 装到这台 Mac 上：播放器和命令行都装，带上安卓系统镜像和显卡渲染。

或者自己在「终端」里运行：

```bash
curl -fsSL https://raw.githubusercontent.com/LexZeon/peregrine/main/scripts/install.sh | sh -s -- --edition all --with-image --with-gpu
```

- 从源码构建，所以需要 [Rust](https://rustup.rs) 和 Xcode 命令行工具（`xcode-select --install`）。显卡渲染还要 `brew install meson ninja molten-vk`，没有的话安卓用软件渲染。缺了什么脚本会停下来告诉你装什么，不会自己去装。
- 所有东西都放在 `~/.peregrine`，不需要管理员权限；另外在「应用程序」里放一个 `Peregrine.app`。不改 PATH。
- `--with-image` 从谷歌的安卓构建服务器 ci.android.com 下载安卓系统镜像（约 1.3 GB）。Peregrine 不转发、不打包这个镜像。

装好后在「应用程序」里打开 **Peregrine**，点「快速启动」。装游戏：把 APK 拖进窗口；设键位：点侧边栏的「键位」。

<a id="zh-agents"></a>

### 🤖 给开发者和 AI agent

命令行在 `~/.peregrine/bin/peregrine`。agent 需要知道的都在 [AGENTS.md](AGENTS.md)。

```bash
peregrine boot --quiet                 # 不开窗口启动安卓
peregrine wait-boot                    # 等到桌面可用、网络通了
peregrine screenshot shot.png          # 直接读显存，约 20 毫秒
peregrine tap 640 360
peregrine type "hello 你好"             # 任何语言，走安卓里自带的输入法
peregrine install game.apkm            # APK 和分包，OBB 数据包一起放好
peregrine shell getprop ro.build.version.release
peregrine stop                         # 先让安卓把数据写回磁盘，再断电
```

`peregrine mcp` 以 MCP 服务的形式运行，agent 可以自己启动安卓、看画面、点击、打字、执行命令、装应用。`boot --audio wav:<文件>` 把安卓放出的声音录下来，测试里用来检查应用有没有出声。

<details>
<summary><b>⚙️ 怎么做的</b></summary>

- **自研 VMM，只做同架构虚拟化。** ARM 的 Mac 跑 ARM 的安卓。Hypervisor.framework 加内核态 GICv3：中断、定时器、WFI 都不陷出到用户态。
- **为速度设计的设备模型。** virtio 设备直接读写客户机内存（零拷贝），支持间接描述符和 EVENT_IDX，减少陷出和中断。virtio-pci 用 MSI-X，每个队列一个中断向量。块设备多队列，一次向量化系统调用完成一个请求。
- **设备：** 磁盘、网络、控制台、随机数、显卡（3D，gfxstream）、输入（多点触摸、键盘）、vsock、声卡，以及传感器的主机侧（加速度、陀螺仪、地磁、光线、气压）。
- **磁盘：** 安卓稀疏镜像、写时复制、GPT 组合盘。下载的镜像只读，改动都落在实例目录里。用户数据盘是 64 GiB 的稀疏文件，用多少占多少。

| crate | 内容 |
|---|---|
| `peregrine-hv` | 虚拟化后端：HVF（macOS）、WHPX（Windows） |
| `peregrine-vmm` | 机器模型：内存、总线、PCI、virtio 设备、磁盘、arm64 启动 |
| `peregrine-image` | 认识 Cuttlefish 镜像：initrd、bootconfig、内核命令行、系统盘 |
| `peregrine-runtime` | 拼成一台安卓虚拟机，命令行和播放器共用 |
| `peregrine-adb` | 内置的 adb 客户端 |
| `peregrine-keymap` | 键盘、鼠标、手柄 → 多点触控 |
| `peregrine` | 命令行和 MCP 服务 |
| `peregrine-player` | 窗口程序 |

哪些能用、哪些不能用，以及上面那些数字是怎么量的：[docs/STATUS.md](docs/STATUS.md)。设计笔记：[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)、[docs/research/](docs/research/)。

</details>

<a id="zh-tested"></a>

### 🧪 测试情况

只在一台 Mac 上测过：M2 Max、32 GB、macOS 27。绝区零能装、能用显卡跑；标题画面在 2560×1440 下约 60 帧（进游戏世界后还没量）。

已知问题：

- 只能装有 64 位 ARM（arm64-v8a）版本的应用。系统镜像是纯 64 位的，Apple 芯片本身也不能执行 32 位 ARM 代码。
- 没有 Google Play 和谷歌服务（镜像是纯 AOSP）。离不开它们的应用可能用不了。
- 安卓给 8 GB 就好（最多给到 Mac 内存的一半），给多了不会更快，还可能让游戏卡顿。安卓空出来的内存会还给 Mac，但只还成块（4 MiB）的，零碎的小块留在安卓里。启动器里会标出反而更慢的设置。
- 声音比画面晚约 0.18 秒：镜像里安卓的音频驱动层固定按 85 毫秒一段混音。
- Mac 上 GLES 的 flat 变量取图元的第一个顶点（GLES 规定取最后一个）。各顶点的值相同时（最常见的用法）没有区别。
- 还没有：摄像头、麦克风、蓝牙、电话。安卓里的麦克风是一个静音的虚拟设备。

<a id="zh-privacy"></a>

### 🔒 隐私

- 不用注册账号，不收集任何数据。只下载你要的东西：安装时从 GitHub 拉源码和 gfxstream，从 ci.android.com 下载安卓镜像。
- 从不打开 Mac 的麦克风和摄像头。
- 安卓默认连不到 Mac 本机（localhost）上的服务，除非你自己打开。

<a id="zh-thanks"></a>

### 🙏 致谢

- [Android 开源项目（AOSP）](https://source.android.com/)和 [Cuttlefish](https://source.android.com/docs/devices/cuttlefish)（谷歌）：安卓系统和它的虚拟设备版本。
- [gfxstream](https://github.com/google/gfxstream)（谷歌，Apache-2.0）：把显卡调用转到主机。Peregrine 打了五个小补丁（[scripts/gfxstream-patches](scripts/gfxstream-patches)）。
- [MoltenVK](https://github.com/KhronosGroup/MoltenVK)（Khronos Group，Apache-2.0）：在 Metal 上跑 Vulkan。
- Rust 库，包括 [egui](https://github.com/emilk/egui)、[winit](https://github.com/rust-windowing/winit)、[cpal](https://github.com/RustAudio/cpal)、[gilrs](https://gitlab.com/gilrs-project/gilrs)、[smoltcp](https://github.com/smoltcp-rs/smoltcp)、[vm-fdt](https://github.com/rust-vmm/vm-fdt)，完整列表见 `Cargo.lock`。
- 用 [Claude Code](https://claude.com/claude-code) 写成。

### 📄 许可

[Apache-2.0](LICENSE)。Android 是 Google LLC 的商标。Peregrine 是独立项目，和谷歌、苹果以及任何游戏厂商都没有关联，也没有得到它们的认可。
