# 给 agent 的说明

Peregrine 是一个用 Rust 从零写的安卓模拟器（自研 VMM），支持 macOS（Apple Silicon）和 Windows 11（x64、ARM64）。
项目现状、哪些能用哪些不能用，见 [README.md](README.md) 的「进度」一节——以那里为准，不要假设没列出的功能存在。

## 一句话部署

用户说「把 Peregrine 部署到这台机器」时，按所在系统执行**一条**命令，然后用 `peregrine doctor --json` 确认。

**macOS（Apple Silicon，macOS 15+）**

```bash
curl -fsSL https://raw.githubusercontent.com/LexZeon/peregrine/main/scripts/install.sh | sh -s -- --edition all
```

**Windows 11（x64 或 ARM64），PowerShell**

```powershell
irm https://raw.githubusercontent.com/LexZeon/peregrine/main/scripts/install.ps1 | iex
```

仓库还是私有的时候上面两个地址需要登录才能访问，这时改用已登录的 git 克隆后在仓库里运行同一个脚本：

```bash
git clone https://github.com/LexZeon/peregrine.git && sh peregrine/scripts/install.sh --edition all
```

```powershell
git clone https://github.com/LexZeon/peregrine.git; powershell -ExecutionPolicy Bypass -File peregrine\scripts\install.ps1 -Edition all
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
- 需要本机已有 Rust 工具链（macOS 还需要 Xcode 命令行工具，Windows 还需要 MSVC 生成工具）；缺了会停下来并给出安装方法，不会擅自安装。
- macOS 上会给二进制做本机签名并带上虚拟化授权（系统要求）。
- 不修改 PATH（Windows 加 `-AddToPath` 才改用户 PATH）。

### 需要用户本人处理的事

遇到下面的情况，**停下来告诉用户**，不要想办法绕过：

- Windows 没开启「Windows 虚拟机监控程序平台」：`peregrine doctor` 会给出命令（`Enable-WindowsOptionalFeature -Online -FeatureName HypervisorPlatform -All`），它需要管理员权限并重启电脑。
- 任何需要管理员权限 / sudo、系统弹窗确认、或重启的步骤。

## 验证

```bash
peregrine doctor --json
```

`available` 为 `true` 表示这台机器可以运行虚拟机；为 `false` 时 `fix` 字段是修复方法。

## 在仓库里开发

```bash
cargo test --workspace          # 全部单元测试
cargo run -p peregrine -- doctor
```

- macOS 上 `cargo run` / `cargo test` 会经由 `scripts/macos-runner.sh` 自动给刚编译的二进制签名，不需要手动处理。
- 目录结构见 README；前期调研在 `docs/research/`。
- 代码注释和面向用户的文字用中文，标识符用英文；注释写「为什么」，不要复述代码。
- 性能是这个项目的核心目标：改动数据路径（virtio 队列、块设备、显卡、输入）时避免多余的拷贝、陷出和每请求的堆分配，并用 `peregrine run --stats` 的陷出统计或实际读写速度说明效果。
