# Peregrine（游隼）

用 Rust 从零写的安卓模拟器，目标是 macOS（Apple Silicon）和 Windows（x64 / ARM64）。

> **状态：早期开发中，还不能启动安卓。** 下面的「进度」一节如实列出了哪些已经能用、哪些还没做。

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
| `peregrine-hv` | 虚拟化后端抽象（HVF 已实现，WHPX 进行中） |
| `peregrine-vmm` | 机器模型：客户机内存、总线、PL011 / PL031、virtio（mmio 传输、blk、console、rng）、arm64 启动（设备树、内核加载、PSCI） |
| `peregrine-keymap` | 键鼠 → 多点触控的映射引擎 |
| `peregrine` | 命令行 |

## 进度

- [x] HVF 后端、arm64 机器模型、virtio-blk / console / rng（有单元测试）
- [x] 键位映射引擎（有单元测试）
- [ ] 在 macOS 上启动 Linux 到串口 shell
- [ ] WHPX 后端（ARM64、x64）
- [ ] virtio-pci、virtio-gpu、virtio-input、vsock（安卓 Cuttlefish 镜像需要）
- [ ] 启动安卓、图形界面、GPU 加速
- [ ] 一句话安装脚本

## 构建

需要 Rust 1.91+。

```bash
cargo test --workspace
```

macOS 上运行虚拟机的二进制必须带 `com.apple.security.hypervisor` 授权（entitlement），签名脚本随命令行一起提供。

## 许可

Apache-2.0
