# Peregrine（游隼）

用 Rust 从零写的安卓模拟器，目标是 macOS（Apple Silicon）和 Windows（x64 / ARM64）。

> **状态：早期开发中。** 在 Apple Silicon 的 Mac 上已经能把 AOSP 的安卓 17（Cuttlefish arm64 镜像）启动到桌面
> （从启动命令到开机完成约 4 秒，空闲时每秒只陷出几十次），能上网，触摸、按键、截图、adb 都能用；
> GPU 加速和 Windows 真机验证还没做完。下面的「进度」一节如实列出了哪些已经能用、哪些还没做。

## 设计

- **自研 VMM，只做同架构虚拟化**：arm64 主机跑 arm64 安卓，x64 主机跑 x86_64 安卓，不做指令翻译。
  - macOS：Hypervisor.framework + 内核态 GICv3（中断、定时器、WFI 都不陷出到用户态）。
  - Windows：Windows Hypervisor Platform（WHPX）。
- **性能优先的设备模型**：virtio 设备直接读写客户机内存（零拷贝）；支持间接描述符和 EVENT_IDX 以减少陷出和中断；块设备一次向量化系统调用完成一个请求，并在连续 IO 时短暂轮询以省掉通知。
- **两个可以分别或一起安装的组件**，共用同一个内核：
  - `peregrine`：给开发者和 agent 用的命令行（无头运行、截图 / 点击 / 装包 / 日志、MCP 服务）。
  - `peregrine-player`：给普通用户的图形界面（安卓画面 + 游戏键位映射）。
- **游戏键位映射**（`peregrine-keymap`）：点击、连点、摇杆、视角、技能轮盘、滑动、宏，方案用 JSON 描述。

## 目录

| crate | 内容 |
|---|---|
| `peregrine-hv` | 虚拟化后端抽象：HVF（macOS）、WHPX（Windows ARM64 / x64） |
| `peregrine-vmm` | 机器模型：客户机内存、总线、PL011 / PL031、PCI 主桥、virtio（mmio 与 pci 两种传输；blk、console、rng、gpu、input、vsock）、磁盘后端（稀疏镜像、写时复制、GPT 组合盘）、arm64 启动（设备树、内核加载、PSCI） |
| `peregrine-image` | 认识 Cuttlefish 镜像：拼 initrd、bootconfig、内核命令行和系统盘 |
| `peregrine-runtime` | 把上面这些拼成一台安卓虚拟机（设备插在哪、各路控制台、传感器），命令行和播放器共用 |
| `peregrine-adb` | 内置的 adb 客户端（shell、装包、推拉文件） |
| `peregrine-keymap` | 键鼠 → 多点触控的映射引擎 |
| `peregrine` | 命令行 |
| `peregrine-player` | 图形界面 |

## 进度

在 macOS（Apple Silicon）上实际跑通的：

- [x] HVF 后端、arm64 机器模型，启动 Linux 到串口 shell（多核、正常关机）
- [x] PCI 主桥 + virtio-pci，每个槽位独占一条中断线
- [x] virtio-blk / console / rng / gpu（2D）/ input（多点触摸、键盘）/ vsock
- [x] 磁盘后端：安卓稀疏镜像、写时复制、GPT 组合盘（原始镜像只读，改动落在实例目录）
- [x] 启动安卓 17（AOSP Cuttlefish arm64）到桌面：`peregrine boot --image <镜像目录> --instance <实例目录>`
- [x] 传感器（加速度、陀螺仪、地磁、光线、气压等）的主机侧
- [x] 控制通道：截图直接读显存（约 20 毫秒）、触摸和按键直接进虚拟设备，不绕 adb
- [x] 内置 adb 客户端接入命令行：`shell` / `install` / `push` / `pull` / `wait-boot`（用法见 [AGENTS.md](AGENTS.md)）
- [x] 播放器（`peregrine-player`）用同一套运行时启动安卓：窗口显示、鼠标点击、键位方案
- [x] 网络：virtio-net + 用户态 NAT（DHCP、DNS、TCP、UDP、ping；不需要管理员权限）。安卓里显示为连着
      名叫 VirtWifi 的 Wi-Fi，开机后自动连上
- [x] `peregrine image fetch` 一条命令下载系统镜像
- [x] MCP 服务（`peregrine mcp`）：AI agent 直接启动安卓、截图、点击、打字、执行命令、装应用
- [x] 键位映射引擎（有单元测试）
- [x] 一句话安装脚本（macOS 实测过；Windows 的还没在真机上跑过）

写了但还没在真机上验证的：

- [ ] WHPX 后端（ARM64 完整；x64 只有虚拟化层，机器模型没写）

还没做的：

- [ ] GPU 加速、蓝牙、电话、定位、摄像头的主机侧
- [ ] 与现有模拟器的性能对比

## 构建

需要 Rust 1.91+。

```bash
cargo test --workspace
```

macOS 上运行虚拟机的二进制必须带 `com.apple.security.hypervisor` 授权（entitlement），签名脚本随命令行一起提供。

## 许可

Apache-2.0
