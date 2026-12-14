# Codex 的代码评审（2026-12-11）

2026-12-11，Codex 在 Windows x64 那台电脑（TRUE_DRAGON）上批量审阅用户的仓库时，对 Peregrine 的 `23fc075` 写了这篇评审：
没有启动客户机，单独编译跑了后台写日志的顺序测试。2026-12-14 删掉那台上的副本时把它收到这里，原文在下面「原文」一节。

## 每条现在的情况（对照 `f7c0c3f`）

| | 建议 | 现在 |
|---|---|---|
| 1 | 取回文件要等成功了才替换本地文件 | 还成立：`ctl.rs` 的 `Pull` 和 `mcp.rs` 的取回仍然先 `File::create` 目标路径再连 adb，失败会留下空文件或截断原文件 |
| 2 | 大包安装区分「APK 已装好」和「数据包已到位」 | 还成立：`package.rs` 先装 APK 再逐个推 OBB，中途失败整体算失败 |
| 3 | 启动器的镜像检查和真正的启动计划一致 | 还成立：启动器和 `app.rs` 都只看 `boot.img` 在不在 |
| 4 | 区分日志写盘失败和队列拥堵 | 还成立：`background_writer.rs` 里 `write_all` 和 `flush` 的错误仍然丢掉 |
| 5 | 拖入文件失败要在界面上看得见 | 还成立：后台线程没建起来只记一行日志，排队失败只把计数减回去 |
| 6 | 加一层自动跑的轻量 CI | 已不成立：仓库公开后 `ci.yml` 每次推送和 PR 自动跑三个平台 |

## 原文

### 从启动播放器到保存文件

```mermaid
flowchart TD
  P["peregrine-player 启动器与实例 player.json"] --> R["peregrine-runtime/android.rs 装配实例"]
  C["peregrine 命令行 boot"] --> R
  I["peregrine-image/cuttlefish.rs 检查与组装镜像"] --> R
  R --> V["peregrine-vmm 设备和实例写时复制磁盘"]
  V --> G["Android 客户机"]
  F["窗口拖入文件 file_drop.rs"] --> A["peregrine-adb 包安装与文件服务"]
  T["ctl.rs 或 mcp.rs 请求文件传输"] --> A
  A --> G
  R --> L["BackgroundWriter 批量写控制台日志"]
```

依据 `main@23fc075` 审阅启动器、镜像预检、拖入安装、CLI / MCP 文件传输和后台日志。单独编译运行了后台写入的顺序测试，1 项通过。下列异常场景是建议新增的验收，本次未启动客户机，也未复测硬件加速性能。

1. **P1 · 把“取回文件”变成成功后才替换本地文件的操作。** CLI 和 MCP 在连接 ADB 前都已用 `File::create` 打开最终路径。因此，客户机没启动、远端文件不存在或连接中断，磁盘上都可能留下空文件或半份文件；同名旧文件可能已经被截断。将两条入口收敛到共用保存函数，在同目录独占临时文件中接收，确认远端完成及本地写入成功后再发布。验收用假 ADB 在连接前、半途和成功时各试一次，前两种原文件哈希不变，最后一次内容、字节数一致。[ctl.rs 248-252](https://github.com/LexZeon/peregrine/blob/23fc0757bc4e40f17f3f51f3202f2fd29a2940a3/crates/peregrine/src/ctl.rs#L248-L252)、[mcp.rs 250-255](https://github.com/LexZeon/peregrine/blob/23fc0757bc4e40f17f3f51f3202f2fd29a2940a3/crates/peregrine/src/mcp.rs#L250-L255)、[services.rs 288-305](https://github.com/LexZeon/peregrine/blob/23fc0757bc4e40f17f3f51f3202f2fd29a2940a3/crates/peregrine-adb/src/services.rs#L288-L305)

2. **P1 · 安装大包时区分 APK 已安装和配套资源已到位。** 分包安装先提交 APK，再逐个写 OBB。第二个资源失败时，播放器把整个文件计为失败，用户难以判断是否应重装。建议按阶段返回结果，资源先写入本次独占的暂存位置，完成校验再发布；提供“只补未完成资源”的重试。用两个合成 OBB 模拟第二个失败，验证状态明确告知已安装的应用，未完成资源不会替换旧文件，重试无需重新提交 APK。[package.rs 67-90](https://github.com/LexZeon/peregrine/blob/23fc0757bc4e40f17f3f51f3202f2fd29a2940a3/crates/peregrine-adb/src/package.rs#L67-L90)、[file_drop.rs 117-139](https://github.com/LexZeon/peregrine/blob/23fc0757bc4e40f17f3f51f3202f2fd29a2940a3/crates/peregrine-player/src/file_drop.rs#L117-L139)

3. **P1 · 启动按钮的镜像检查与真正的启动计划一致。** 启动器以 `boot.img` 存在作为关键就绪信号，实际镜像计划还依赖其他组件。建议共享只读的轻量预检，按“哪个文件缺失、应该选择哪个目录”给出可操作提示，重的镜像解析继续留到启动时。验收分别给只有 boot、缺单个组件和完整的目录；失败不应改动实例数据，补齐后可直接重试。[mod.rs 113-126](https://github.com/LexZeon/peregrine/blob/23fc0757bc4e40f17f3f51f3202f2fd29a2940a3/crates/peregrine-player/src/launcher/mod.rs#L113-L126)、[cuttlefish.rs 231-245](https://github.com/LexZeon/peregrine/blob/23fc0757bc4e40f17f3f51f3202f2fd29a2940a3/crates/peregrine-image/src/cuttlefish.rs#L231-L245)

4. **P2 · 把日志落盘失败与日志队列拥堵区分开。** 后台线程有 16 MiB 积压上限和丢弃计数，这是合理的限额；底层写入和 flush 的错误当前被忽略。磁盘满时，看似干净的短日志会误导排查。建议记录首次写入错误及受影响日志，用独立、限频的状态通道告知用户，保留当前写入方快速返回的行为。用模拟 Writer 在中途返回错误，断言可查到失败原因，关机能结束，正常路径仍通过现有顺序测试。[background_writer.rs 31-58](https://github.com/LexZeon/peregrine/blob/23fc0757bc4e40f17f3f51f3202f2fd29a2940a3/crates/peregrine-runtime/src/background_writer.rs#L31-L58)、[background_writer.rs 63-87](https://github.com/LexZeon/peregrine/blob/23fc0757bc4e40f17f3f51f3202f2fd29a2940a3/crates/peregrine-runtime/src/background_writer.rs#L63-L87)

5. **P2 · 给文件拖入提供可见的失败状态。** 拖放线程启动失败只写日志，排队发送失败时只回退计数。用户看到窗口接收拖放，却可能得不到任何结果。让创建失败和关闭中的队列都通过与正常导入相同的反馈区报告；对外分享排障信息时默认显示文件基名，详细主机路径只在本机明确选择后出现。验收使用断开的队列和虚构路径，确保每次拖入都有终态，待处理数归零，反馈中没有不必要的目录信息。[file_drop.rs 78-97](https://github.com/LexZeon/peregrine/blob/23fc0757bc4e40f17f3f51f3202f2fd29a2940a3/crates/peregrine-player/src/file_drop.rs#L78-L97)、[file_drop.rs 118-139](https://github.com/LexZeon/peregrine/blob/23fc0757bc4e40f17f3f51f3202f2fd29a2940a3/crates/peregrine-player/src/file_drop.rs#L118-L139)

6. **P2 · 在现有 CI 成本设计中加一层轻量回归。** 当前私库的三平台测试与发布构建仅在手动触发时运行。可以保留完整矩阵手动执行，在涉及 ADB、镜像读取或设置格式的 PR 自动跑纯本地协议和临时文件测试，无需系统镜像。验收以一个故意破坏传输终态的测试改动检查对应作业会失败；仅改文档时不启动三平台构建。[ci.yml 1-35](https://github.com/LexZeon/peregrine/blob/23fc0757bc4e40f17f3f51f3202f2fd29a2940a3/.github/workflows/ci.yml#L1-L35)、[tests.rs 1-32](https://github.com/LexZeon/peregrine/blob/23fc0757bc4e40f17f3f51f3202f2fd29a2940a3/crates/peregrine-adb/src/tests.rs#L1-L32)
