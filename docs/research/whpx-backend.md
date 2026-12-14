# WHPX 调研笔记（x64 宿主跑 x86_64 来宾 / ARM64 宿主跑 arm64 来宾）

**三条最重要的结论**
- **ARM64 上 WHP 把 GICv3、虚拟定时器、WFI、PSCI 全放在 hypervisor 内**：VMM 只需处理 MMIO、`Arm64Reset`、`Canceled` 三类退出；最低系统是 Windows 11 24H2 build 26100.3915。
- **`windows` / `windows-sys` 0.101.0 没有任何 arm64 的 WHV 定义**：模块内无 `target_arch` 条件编译，结构体和常量全是 x64 版。arm64 的 ABI 必须手写，建议两种架构都手写并加 size 断言。
- **x64 上 WHP 只内置 LAPIC**：IOAPIC、PIC、PIT 都要用户态实现；MMIO 退出不带解码结果，需要 WinHvEmulation.dll 或自写解码器。

本次只做了只读下载和阅读，没有执行或构建任何参考代码，也没有写项目代码。下文 `[标签]` 对应文末来源表。

---

## 1. 通用流程

**调用顺序**（[D] `hypervisor-platform.md`、`WHvCreatePartition.md`、`WHvSetupPartition.md`；[QC]；[QA]；[CR-vm]）

1. `WHvGetCapability(WHvCapabilityCodeHypervisorPresent=0x0)` 得到 BOOL；再查 `WHvCapabilityCodeFeatures=0x1` 得到 u64 位图。
   - Features 位：`LocalApicEmulation`=bit1（x64），`Arm64Support`=bit11（arm64，必须为 1）。
2. `WHvCreatePartition(&h)`：只建对象，hypervisor 分区尚未创建。
3. `WHvSetPartitionProperty(h, code, ptr, size)`：
   - 两种架构都必设：`ProcessorCount`=**0x1FFF**（u32）。
   - arm64 必设：`Arm64IcParameters`=**0x1012**，必须在 Setup 之前，否则 `WHvSetupPartition` 返回 `WHV_E_INVALID_PARTITION_CONFIG`。
   - x64 没有其它硬性必设项，推荐项见 3(a)。
4. `WHvSetupPartition(h)`。之后还能改的属性只有 `ExtendedVmExits`、`ExceptionExitBitmap`、`X64MsrExitBitmap`、`CpuidExitList`。
5. `WHvMapGpaRange(h, host_va, gpa, size, flags)`：flags 为 Read=0x1、Write=0x2、Execute=0x4、TrackDirtyPages=0x8；地址和长度按宿主页对齐；重复映射会替换旧映射。
6. `WHvCreateVirtualProcessor(h, idx, 0)`（Flags 必须为 0），然后 `WHvSetVirtualProcessorRegisters` 写初始寄存器。x64 上 VP index 即 APIC ID。
7. 循环 `WHvRunVirtualProcessor(h, idx, &exit_ctx, sizeof)`。`WHV_RUN_VP_EXIT_CONTEXT` 大小：x64 **224 字节**，arm64 **272 字节**。
8. 踢出：其它线程调 `WHvCancelRunVirtualProcessor(h, idx, 0)`，Run 返回 `Canceled`（x64 **0x2001**，arm64 **0xFFFFFFFF**）。
9. 销毁：`WHvDeleteVirtualProcessor`，再 `WHvDeletePartition`。

**线程约束**
- 官方文档只描述了模型：一个线程负责一个 VP 的创建、设状态、Run、删除；Run 是阻塞调用；Cancel 由别的线程发。没有写硬性的线程亲和规则。
- QEMU 的做法是每个 vCPU 一个专属线程，Create、读写寄存器、Run 都在该线程上做（[QC]、`accel/whpx/whpx-accel-ops.c`）。照这个做最稳。
- 「不确定」：跨线程 Run 同一 VP 是否被禁止。保守规则是同一 VP 同一时刻只允许一个线程 Run，读写寄存器只在 VP 未运行时做。
- Cancel 是锁存的（推断）：`WHvResetPartition.md` 说 reset 会清除 VP 的 pending cancel 状态，所以 VP 未在 Run 时发 Cancel，下一次 Run 应立刻返回 Canceled。

**常用 HRESULT**（[QC]）：`WHV_E_UNKNOWN_CAPABILITY`=0x80370300，`WHV_E_INSUFFICIENT_BUFFER`=0x80370301，`WHV_E_UNKNOWN_PROPERTY`=0x80370302。

**能力码**（[H]）：ExtendedVmExits=0x2，ProcessorClockFrequency=0x1004，InterruptClockFrequency=0x1005（x64），ProcessorFeaturesBanks=0x1006，PhysicalAddressWidth=0x100A，GicLpiIntIdBits=0x2011（arm64）。

---

## 2. ARM64 宿主

### (a) 内核态 GICv3

**结论**：arm64 分区必须用 hypervisor 内置的 GICv3，Setup 前用属性 0x1012 配置；每个 VP 首次 Run 之前再写自己的 GICR 基址寄存器。来源：[D] `WHvSetupPartition.md`、`WHvPartitionPropertyDataTypes.md`；[S]；[QA]；[QG]。

`WHV_ARM64_IC_PARAMETERS` 共 64 字节（[H]）：

| 偏移 | 字段 | 类型 | 说明 |
|---|---|---|---|
| +0 | EmulationMode | u32 | None=0，**GicV3=1** |
| +4 | Reserved | u32 | 0 |
| +8 | GicdBaseAddress | u64 | GICD 的 GPA |
| +16 | GitsTranslaterBaseAddress | u64 | 不用 ITS 时 openvmm 填 0 |
| +24 | Reserved | u32 | 0 |
| +28 | GicLpiIntIdBits | u32 | 0 表示无 LPI |
| +32 | GicPpiOverflowInterruptFromCntv | u32 | 虚拟定时器的 INTID |
| +36 | GicPpiPerformanceMonitorsInterrupt | u32 | PMU 的 INTID |
| +40 | Reserved1[6] | u32×6 | 0 |

各参考实现的取值：

| 实现 | GICD | ITS translater | LpiBits | CNTV | PMU | GICR 基址 |
|---|---|---|---|---|---|---|
| QEMU [QA][QG] | 0x08000000 | 0x08080000 | 0 | 27 (0x1B) | 23 (0x17) | 0x080A0000 + idx×0x20000 |
| 微软示例 [S] | 0xFFFF0000 | 0xEFF68000 | 1 | 0x1B | 0x17 | 0xEFFEE000 |
| openvmm [OV-lib] | — | 0 | 0 或 1 | 默认 20 | 0x17 | 每 VP 单独设 |

- PPI 字段填的是绝对 INTID，不是 PPI 序号：27 即 PPI 11，23 即 PPI 7。必须和来宾设备树里 timer 节点的 virt 中断一致。
- GICR：每个 VP 写寄存器 `WHvArm64RegisterGicrBaseGpa`=**0x00063000**，值为 `GICR_BASE + idx × 0x20000`。
- API 不接收窗口大小。设备树里 GICD 写 0x10000，GICR 写 0x20000×n；这些区间不要映射 RAM，也不要挂用户态 MMIO。
- ITS 不可用（QEMU `hw/arm/virt.c` 原话 "ITS not supported on WHPX"）。MSI 要么走用户态 GICv2m 转 SPI，要么直接用 virtio-mmio 加 SPI。

### (b) SPI 注入

**结论**：`WHvRequestInterrupt(h, &ctl, 32)`，arm64 版 `WHV_INTERRUPT_CONTROL` 共 32 字节，和 x64 版完全不同（[H]；[QG]；[OV-abi]；[OV-whp] 671 行）。

| 偏移 | 字段 | 值 |
|---|---|---|
| +0 | TargetPartition (u64) | 0 |
| +8 | InterruptControl (u64) | 低 32 位为 InterruptType（Fixed=0）；**bit34=Asserted**；bit35=Retarget |
| +16 | DestinationAddress (u64) | 0 |
| +24 | RequestedVector (u32) | INTID，即 **32 + SPI 号** |
| +28 | TargetVtl (u8) + 保留 | 0 |

- 电平语义：拉高发 Asserted=1，拉低发 Asserted=0。QEMU 直接传 `level`，openvmm 的常量是 `INTERRUPT_CONTROL_ASSERTED = 1<<34`。
- 「不确定」：边沿触发 SPI 是否需要先 1 后 0 的脉冲，未见文档说明。

### (c) 退出原因与上下文

退出原因取值（[H]）：

| 原因 | 值 | VMM 动作 |
|---|---|---|
| UnmappedGpa | 0x80000000 | MMIO 模拟（访问未映射 GPA） |
| GpaIntercept | 0x80000001 | 同上（已映射但权限不符） |
| InvalidVpRegisterValue | 0x80000020 | 致命 |
| UnrecoverableException | 0x80000021 | 致命或复位 |
| UnsupportedFeature | 0x80000022 | 致命 |
| Hypercall | 0x80000050 | 仅在开启 `ExtendedVmExits.HypercallExit`(bit5) 时出现 |
| RegisterIntercept | 0x80010006 | 来宾写 crash 寄存器 |
| Arm64Reset | **0x8001000C** | 关机或重启 |
| Canceled | **0xFFFFFFFF** | 回主循环 |

**MMIO**（[H]；[D] `MemoryAccess.md`；[QA]；[OV-vp]）
- 上下文布局：公共头 24 字节从 exit_ctx+16 开始，其中 `Header.Pc` 在 +24，`InterceptAccessType` 在 +21（0 读、1 写、2 执行）；`Gva` 在 +56，`Gpa` 在 +64，`Syndrome` 在 +72。
- `Syndrome` 是 ESR 格式，按下表解码：

| 位 | 含义 | 处理 |
|---|---|---|
| [31:26] EC | 异常类 | 必须是 0x24（数据中止） |
| 25 IL | 指令长度 | 1 为 4 字节，0 为 2 字节 |
| 24 ISV | 综合征有效 | 必须为 1 |
| [23:22] SAS | 访问宽度 | 长度 = 1<<SAS |
| 21 SSE | 符号扩展 | 读时生效 |
| [20:16] SRT | 寄存器号 | 31 表示 XZR |
| 15 SF | 64 位目标 | 0 时结果截到 32 位 |
| 8 CM | cache 维护 | QEMU 直接报错 |
| 6 WnR | 写 | 1 为写 |

- **PC 需手动前进**：QEMU 的写法是 `pc = Header.Pc + 4` 后写 `WHvArm64RegisterPc`=0x00020022；openvmm 按 IL 取 4 或 2。
- ISV=0 的指令（如 LDP/STP 访问 MMIO）QEMU 和 openvmm 都不支持。Linux 的 readl/writel 不会产生这类指令。

**PSCI**
- 结论：PSCI 由 hypervisor 自己处理（HVC 通道），VMM 收不到 CPU_ON 等调用。
- 证据：QEMU arm64 后端完全没有 hypercall 处理；VirtualBox 注释 "Hyper-V doesn't cause VM exits for PSCI calls"（[VB] 约 2938 行）；openvmm 注释 "reset from the hypervisor-handled PSCI call"，其 `start_vp` 是 `todo!`（[OV-vp]）。
- 设备树 psci 节点的 method 用 `"hvc"`。
- 「不确定」：SMC 通道是否可用；hypervisor 报告的 PSCI 版本；开启 HypercallExit 后非 PSCI 的 HVC 是否一定退出到 VMM。

**Arm64Reset**（[D] `Arm64Reset.md`；[QA] 459–478 行）
- 含义：来宾经 PSCI 请求 SYSTEM_OFF 或 SYSTEM_RESET，由 VMM 负责执行。
- `ResetType`（u32，在 exit_ctx+40）：PowerOff=0，Reboot=1。
- Reboot 的做法：调 `WHvResetPartition(h)`，它把 VP 寄存器恢复到 Setup 后的初值，GPA 映射和内存内容保留。然后重新装载内核和设备树、重写初始寄存器、复位自己的设备。
- 「不确定」：openvmm 还列了 Hibernate / SystemReset 变体，需要 synthetic feature `InterceptSystemReset`，数值未核对。

### (d) 寄存器与 vCPU 启动

`WHV_REGISTER_NAME` 取值（[H]，与 [MG] 一致）：

| 寄存器 | 值 |
|---|---|
| X0 … X28 | 0x00020000 … 0x0002001C |
| Fp / Lr / Sp | 0x0002001D / 0x0002001E / 0x0002001F |
| SpEl0 / SpEl1 | 0x00020020 / 0x00020021 |
| Pc / Pstate | **0x00020022** / **0x00020023** |
| Q0 … Q31 | 0x00030000 … 0x0003001F |
| Fpcr / Fpsr | 0x00040012 / 0x00040013 |
| MpidrEl1 | **0x00040001** |
| SctlrEl1 | 0x00040002 |
| Ttbr0El1 / Ttbr1El1 / TcrEl1 | 0x00040005 / 0x00040006 / 0x00040007 |
| VbarEl1 | 0x0004000C |
| SpsrEl1 / ElrEl1 | 0x00040014 / 0x00040015 |
| MidrEl1 | 0x00040051 |
| CntvCtlEl0 / CntvCvalEl0 / CntvctEl0 | 0x0005800E / 0x0005800F / 0x00058011 |
| GicrBaseGpa | **0x00063000** |
| InternalActivityState（arm64 值） | **0x00000004** |

- `WHV_REGISTER_VALUE` 是 16 字节、16 字节对齐的联合体。
- ID 寄存器（如 IdAa64Mmfr0El1=0x00022038）是分区级的，只能用 `WHV_ANY_VP`=0xFFFFFFFF 读写（[H] 注释；[QA] 311 行）。

**启动核初值**
- 写 `Pc` = 内核入口，`X0` = 设备树 GPA，`X1..X3` = 0，`Pstate` = 0x3C5（EL1h，DAIF 全屏蔽）。这是 Linux arm64 启动约定，属通用知识，本次未抓取原文。
- 微软示例只设了 GicrBaseGpa 和 Pc。
- 「不确定」：其余寄存器的默认值是否满足 MMU 关闭等要求，建议显式写 SctlrEl1。

**MPIDR**
- 每个 VP 写 `WHvArm64RegisterMpidrEl1`（[QA] 846 行；[OV-lib] 775 行），值要和设备树 cpu 节点的 `reg` 一致，因为 PSCI CPU_ON 的目标就是 MPIDR。
- QEMU 还从注册表 `HKLM\Hardware\Description\System\CentralProcessor\0` 的 "CP 4000" 读宿主 MIDR 写进 MidrEl1，可选。

**从核启动**
- 所有 vCPU 线程一开始就进 Run 循环。未启动的从核靠 `InternalActivityState` 的 `StartupSuspend`(bit0) 停住，来宾发 PSCI CPU_ON 后由 hypervisor 设好入口并放行。
- QEMU 在 reset 时显式写这个寄存器：清 `HaltSuspend`(bit1)、`IdleSuspend`(bit2)，并令 `StartupSuspend = powered_off`（[QA] 618–645 行注释）。
- 建议：idx>0 的 VP 创建后和每次 reset 后都显式写 StartupSuspend=1，启动核写 0。
- 「不确定」：创建后的默认值；从核线程在 StartupSuspend 期间是否阻塞在 Run 内（由 QEMU 注释推断）。

### (e) 定时器与 WFI

- **虚拟定时器完全在 hypervisor 内**：IC 参数告诉它用哪个 PPI，QEMU 运行循环里没有任何定时器退出。`CntvCtlEl0` / `CntvCvalEl0` 只用于状态保存恢复。
- CNTFRQ 与宿主相同，QEMU 直接在宿主上执行 `mrs cntfrq_el0` 读取（[QA] 803 行）。
- **WFI 在 hypervisor 内处理**：没有对应的退出原因，等待状态记在 `InternalActivityState`。reset 时要清掉 Idle/HaltSuspend，否则 VP 可能永远挂起（[QA] 注释）。
- 「不确定」：物理定时器 CNTP 的行为，未见说明。Linux 在 EL1 启动时用虚拟定时器，不受影响。

### (e2) 主机电源管理（实测，2026-12，Windows ARM64 测试机：NVIDIA N1X，20 核，「平衡」电源计划，插着电）

WFI 由 hypervisor 处理，vCPU 线程停在 `WHvRunVirtualProcessor` 里，没有办法像 KVM 的 halt-polling 那样
在用户态先转一会儿再睡。客户机改成空闲时空转（`nohlt`）开机快 0.5 秒（5.1 → 4.4 秒），中断送达从约 16 微秒降到 5 微秒，
说明从 WFI 醒来慢。主机上开最低优先级的空转线程（`bench --host-spin N`）：

| 空转线程 | 0 | 2 | 4 | 8 | 16 |
|---|---|---|---|---|---|
| 触摸到新画面（毫秒） | 23.5 | 16.3 | 18.8 | 14.3 | 20.2 |
| 软件渲染 GLES 填充 / 着色器（帧/秒） | 98 / 62 | 193 / 119 | 191 / 119 | 191 / 120 | 187 / 118 |
| 随机读盘（微秒） | 214 | 126 | 122 | 126 | 126 |
| 客户机里睡 100 微秒实际（微秒） | 447 | 167 | 169 | 168 | 184 |
| 主机单线程（声明要速度后，毫秒） | 321 | 251 | 234 | 236 | 231 |

2 个就拿到了全部收益：是整颗芯片的性能状态（频率、休眠深度），不是某个核在睡。16 个时首次开机反而慢到 26 秒：
空转线程多过空闲的核，Windows 给「饿着」的线程临时提权，反过来抢 vCPU。macOS（M2 Max）上同样的试验各项都在误差内。
据此做了 `peregrine_hv::HostBoost`：安卓忙（本进程不算空转线程用掉超过 0.25 个核）、而且插着电时开一个空转线程，
闲 3 秒后停；用户一有输入（播放器里点击按键、控制通道注入）就立刻开，不等负载统计。负载按 250 毫秒的窗口量
（Windows 的线程时间按约 15.6 毫秒的时钟记账，窗口短了误差比门槛大）。

第一版（只看负载）在这台测试机上对比关掉：软件渲染 GLES 169/111 对 101/64 帧/秒，随机读盘 143 对 255 微秒，adb 推送
298 对 110 MiB/s，再次开机 4.9 对 5.1–5.5 秒。触摸到新画面没变快（23.3 对 20.7 毫秒）：这一项紧跟在静置 10 秒之后，
第一下点击时它已经停了，所以加了「有输入就开」。

第二版（加了有输入就开）：触摸到新画面 18.8 对 25.4 毫秒，随机读盘 117 对 234 微秒。同一台机器上 1 个、2 个空转线程
常开：GLES 181/105 对 193/116 帧/秒，触摸 19.7 对 17.0 毫秒，所以 8 核以上的机器开 2 个。空闲时的负载曲线以
0.0625 个核为一格跳动（250 毫秒的窗口里 15.6 毫秒一格），单个样本偶尔到 0.31–0.37，让它空闲时约三分之一的时间
开着；改成看相邻两个样本的平均。GLES 的着色器测试（离屏渲染，几乎全在 vCPU 里算）auto 只有 77 帧/秒，怀疑客户机
时间没有完整记在进程头上，所以负载再和 `WHvGetVirtualProcessorCounters` 报的 vCPU 运行时间（精确到 100 纳秒）
取大的。

第三版（2 个空转线程、两个样本平均、加上 vCPU 运行时间），和关掉比：

| | auto | 关掉 |
|---|---|---|
| 触摸到新画面 | 14.7 毫秒 | 25.2 毫秒 |
| GLES 填充 / 着色器 | 192 / 117 帧/秒 | 123 / 64 帧/秒 |
| 磁盘随机读 | 99 微秒 | 186 微秒 |
| 截图取帧 | 1.79 毫秒 | 3.34 毫秒 |
| adb 推送 | 296 MiB/s | 142 MiB/s |
| 全新开机到桌面 | 7.8 秒 | 13.5 秒 |

着色器从上一版的 77 回到常开时的水平。空闲 20 秒、40 秒时都是停着的（单个样本到过 0.41，被平均滤掉）。
客户机 4 个核满跑 5 秒（20 秒的 vCPU 时间）时，`vcpu_runtime_ms` 正好多了 20.04 秒，进程 CPU 时间扣掉空转线程后
负载也是 4.0：在这台机器上两种记账都对得上，取大的只是保险。

### (f) 最低版本与已知限制

- **最低版本**：Windows 11 24H2 **build 26100.3915**，即 2025 年 4 月可选更新或 5 月安全更新（[D] 各函数页 Requirements；[QD]）。
- 更早的 24H2 arm64 带的是预发布版 API，`Features.Arm64Support` 为 0。QEMU 遇到这种情况直接报错退出。
- 已知限制（[QG]；[QD]；[QA]）：
  - 只有 GICv3，没有 ITS，没有安全扩展和 NMI。
  - 只支持单个 redistributor 区域。
  - 不支持嵌套虚拟化。
  - 不支持 SVE/SME。
  - QEMU 未实现 GIC 状态保存恢复，因此禁用迁移。
  - IPA 宽度要用能力码 0x100A 查询后收紧。

---

## 3. x64 宿主

### (a) 分区属性

除 `ProcessorCount` 外没有硬性必设项，推荐如下（[H]；[QX]；[CR-vm]）：

| 属性 | 码 | 建议值 | 作用 |
|---|---|---|---|
| LocalApicEmulationMode | 0x1005 | XApic=1 或 X2Apic=2（None=0） | 内核态 LAPIC 和 LAPIC 定时器；需 Features bit1；Setup 前设 |
| ExtendedVmExits | 0x0001 | bit0 X64CpuidExit、bit1 X64MsrExit | 不开 MsrExit 时未知 MSR 直接 #GP |
| CpuidExitList | 0x1003 | u32 数组，crosvm 用 `[0x1,0x4,0xB,0x1F,0x15]` | 指定哪些叶子退出 |
| CpuidResultList | 0x1004 | 固定结果表 | crosvm 用它预置 0x40000000 等叶子 |
| X64MsrExitBitmap | 0x0005 | bit0 UnhandledMsrs、bit3 ApicBaseMsrWrite | QEMU 的设置；1903 起可用 |
| ProcessorFeaturesBanks | 0x100A | 默认即宿主能力 | 仅在要屏蔽特性时设 |
| SyntheticProcessorFeaturesBanks | 0x100C | 可选 | Hyper-V 启蒙 |

- crosvm 用 XApic，QEMU 用 X2Apic。QEMU 只在 `WHvSetVirtualProcessorInterruptControllerState2` 存在时才启用内核 APIC。
- TSC 频率和 APIC 总线频率用能力码 0x1004、0x1005 读取。

### (b) 退出处理清单

exit_ctx 布局：`ExitReason` 在 +0，`VpContext`（40 字节）在 +8，联合体在 +48。`VpContext` 含 ExecutionState(u16)、`InstructionLength:4 | Cr8:4`(u8)、Cs、Rip、Rflags。

| 退出 | 值 | 上下文关键字段 | 动作 |
|---|---|---|---|
| MemoryAccess | 0x1 | InstructionBytes[16]、AccessInfo（AccessType:2、GpaUnmapped、GvaValid）、Gpa、Gva；40 字节 | **无解码结果**，交给指令模拟器 |
| X64IoPortAccess | 0x2 | AccessInfo（IsWrite bit0、AccessSize bits1–3、StringOp bit4、RepPrefix bit5）、PortNumber、Rax、Rcx/Rsi/Rdi/Ds/Es；96 字节 | 非串操作直接处理：IN 的结果写回 Rax，然后 `Rip += InstructionLength`；串操作交模拟器 |
| X64MsrAccess | 0x1000 | IsWrite、MsrNumber、Rax、Rdx | 处理后 Rip 前进；未知 MSR 读 0 忽略写，或注入 #GP |
| X64Cpuid | 0x1001 | Rax/Rcx/Rdx/Rbx 和 DefaultResult* | 以默认值为基础改写后写回，Rip 前进 |
| X64InterruptWindow | 0x7 | — | 注入待处理中断 |
| X64ApicEoi | 0x9 | InterruptVector | 通知用户态 IOAPIC 做电平中断 EOI |
| X64Halt | 0x8 | — | 只在用户态 APIC 模式出现；内核 APIC 下 HLT 由 hypervisor 自己阻塞 |
| UnrecoverableException | 0x4 | — | 三重故障，复位 |
| InvalidVpRegisterValue / UnsupportedFeature | 0x5 / 0x6 | — | 致命 |
| Canceled | 0x2001 | — | 回主循环 |

**MMIO 的两条路**
- **WinHvEmulation.dll**（crosvm 的做法，[CR-vcpu]）：每个 vCPU 调 `WHvEmulatorCreateEmulator` 注册 5 个回调（IoPort、Memory、GetRegisters、SetRegisters、TranslateGvaPage，后者内部调 `WHvTranslateGva`）。退出时调 `WHvEmulatorTryMmioEmulation` 或 `WHvEmulatorTryIoEmulation`，检查 `status.EmulationSuccessful`(bit0)。模拟器自己推进 RIP。只有 x64 有（[MG] `winhvemulation.h` 整体包在 `__x86_64__` 内）。
- **自写解码器**（QEMU 现已不用该 DLL，改用自己的 `target/i386/emulate`；openvmm 也是自写）：输入是 `InstructionBytes`。QEMU 的解码器不支持 MMX/SSE/AVX 形式的 MMIO 指令（[QD]）。
- 建议先用 WinHvEmulation.dll 跑通，之后再换成小型 MOV 解码器。

### (c) 中断注入与最小设备集

**内核 APIC 模式**：`WHvRequestInterrupt(h, &ctl, 16)`，x64 版 `WHV_INTERRUPT_CONTROL` 共 16 字节（[H]；[QX] `whpx-apic.c`）：
- u64 位域：Type 占 bits0–7（Fixed=0、LowestPriority=1、Nmi=4、Init=5、Sipi=6、LocalInt1=9）；DestinationMode 占 bits8–11（Physical=0、Logical=1）；TriggerMode 占 bits12–15（Edge=0、Level=1）。
- 随后是 `Destination`(u32，APIC ID) 和 `Vector`(u32)。
- MSI 和 IOAPIC 重定向表项都翻译成这个调用（[D] `WHvRequestInterrupt.md`，最低 Win10 1809）。

**PIC 的 ExtINT**（内核 APIC 下）：写 `WHvRegisterPendingEvent`=0x80000002，EventType=5（ExtInt），并清 `InternalActivityState`(0x80000005) 的 HaltSuspend。Windows 10 上 PIC 中断不能把来宾从 HLT 唤醒（[QD] 已知问题），建议不用 PIC。

**用户态 APIC 模式**：
- 条件满足（无 InterruptionPending、无 InterruptShadow、IF=1）时写 `WHvRegisterPendingInterruption`=0x80000000。
- 否则写 `WHvX64RegisterDeliverabilityNotifications`=0x80000004 的 InterruptNotification，等 `X64InterruptWindow` 退出（[QX]；[CR-vcpu]）。

**IOAPIC / PIC / PIT 必须用户态实现**：WHP 只模拟 LAPIC。QEMU 三者都在用户态；crosvm 的 `WhpxSplitIrqChip` 也是 LAPIC 归 WHP、PIT/PIC/IOAPIC 归用户态，PIT 挂在端口 0x40–0x47 和 0x61（[CR-irq]）。

**直启 Linux 的最小设备集**（设计建议，综合 crosvm 做法与通用知识）：
1. LAPIC：WHP 的 XApic 模式。
2. 用户态 IOAPIC：MMIO 0xFEC00000，输出到 `WHvRequestInterrupt`，配合 `X64ApicEoi` 退出。
3. 16550 串口：COM1 端口 0x3F8，IRQ4。
4. PIT 通道 0 和 2，加端口 0x61：供内核校准 TSC 和 LAPIC 定时器。
5. ACPI 表（MADT 含 LAPIC 和 IOAPIC）或 MP 表（crosvm 写 mptable）。
6. virtio：virtio-mmio 加 IOAPIC 引脚，或 virtio-pci 加 MSI-X。
7. 可选：CMOS RTC（0x70/0x71）、复位端口（0x64 或 0xCF9）。未实现的端口读返回全 1，写忽略。

「不确定」：能否靠 CPUID 0x15/0x16 或 Hyper-V 频率 MSR 完全省掉 PIT；完全不提供 PIC 时内核是否无碍。这两点未做源码级核实。

### (d) 64 位入口的初始状态

**Linux 64-bit boot protocol**（[LX] `boot.rst` 1387–1399 行；数值取自 [CR-regs]、[CR-lib]）：

| 项 | 值 |
|---|---|
| 入口 RIP | bzImage 保护模式内核装载地址 + **0x200**；ELF vmlinux 用 `e_entry` |
| RSI | boot_params（zero page）的 GPA，crosvm 用 0x7000 |
| RSP | crosvm 用 0x8000 |
| RFLAGS | 0x2（IF=0） |
| CR0 | PE \| PG = 0x80000001（建议再加 ET，即 0x80000011） |
| CR4 | PAE = 0x20 |
| EFER | LME \| LMA = 0x500（寄存器名 `WHvX64RegisterEfer`=0x2001） |
| CR3 | PML4 的 GPA，crosvm 用 0x9000 |
| GDT | [空, 空, CODE(flags 0xA09B), DATA(0xC093), TSS(0x808B), 0]；crosvm 放在 0x1500，limit=0x2F |
| CS | selector **0x10**，base 0，limit 0xFFFFFFFF，Attributes=**0xA09B**（L=1） |
| DS/ES/SS（FS/GS 同） | selector **0x18**，Attributes=**0xC093** |
| TR | selector 0x20，Attributes=0x808B |
| IDT | crosvm 放在 0x1528，内容为 0 |

- 页表做 0–4GB 恒等映射、2MB 大页：`PML4[0] = 0xA000|3`；`PDPT[i] = (0xB000 + i×0x1000)|3`，i 取 0..3；`PD[i][j] = (i<<30)|(j<<21)|0x83`。协议只要求内核、zero page、命令行被恒等映射。
- WHV 段寄存器结构为 `{Base u64, Limit u32, Selector u16, Attributes u16}`；Attributes 位序：Type:4、S:1、DPL:2、P:1、保留:4、AVL:1、L:1、D:1、G:1，正好等于上面的 flags 值。
- 表寄存器结构为 `{Pad[3] u16, Limit u16, Base u64}`。
- 寄存器名：Rax=0x0 … Rip=0x10、Rflags=0x11、Es=0x12、Cs=0x13、Ss=0x14、Ds=0x15、Fs=0x16、Gs=0x17、Ldtr=0x18、Tr=0x19、Idtr=0x1A、Gdtr=0x1B、Cr0=0x1C、Cr3=0x1E、Cr4=0x1F。
- zero page 字段（[LX] `zero-page.rst`）：setup header 从镜像偏移 0x1F1 拷入；`e820_entries` 在 0x1E8，`e820_table` 在 0x2D0，`acpi_rsdp_addr` 在 0x070，`type_of_loader` 在 0x210（crosvm 一类实现填 0xFF）。

**PVH 入口**（[XEN] `pvh.pandoc`、`start_info.h`、`elfnote.h`）：
- 入口地址取自 ELF note `XEN_ELFNOTE_PHYS32_ENTRY`=**18**。
- 状态是 32 位保护模式、不分页：EBX = `hvm_start_info` 的 GPA（magic **0x336EC578**）；CR0 仅 PE；CR4=0；CS 为 32 位平坦代码段（flags 0xC09B）；DS/ES/SS 为平坦数据段（0xC093）；TR 为 32 位 TSS，limit 0x67；EFLAGS 的 IF、VM、TF 清零。
- PVH 不需要 VMM 建页表，实现量最小。bzImage 走 64-bit 协议，vmlinux ELF 两者皆可。

---

## 4. `windows` / `windows-sys` crate

- **版本**：crates.io 最新是 `windows` 0.101.0、`windows-sys` 0.101.0、`windows-link` 0.101.0（2026-11-30）。
- **feature 名**：两个 crate 都是 **`Win32_System_Hypervisor`**（依赖 `Win32_System`），通常再加 `Win32_Foundation`（[WR] `sys_Cargo.toml`、`windows_Cargo.toml`）。
- **函数齐全**：WHvGetCapability、WHvCreatePartition、WHvSetupPartition、WHvSetPartitionProperty、WHvMapGpaRange、WHvCreateVirtualProcessor、WHvRunVirtualProcessor（`exitcontext: *mut c_void`）、WHvCancelRunVirtualProcessor、WHvRequestInterrupt、WHvResetPartition、WHvGet/SetVirtualProcessorRegisters、WHvTranslateGva，以及 WHvEmulator*（winhvemulation.dll）。
- **arm64 类型缺失**：
  - 实测 0.101 的 Hypervisor 模块里 `target_arch`、`WHvArm64`、`WHV_ARM64` 出现次数都是 0。
  - 在 aarch64-pc-windows-msvc 上能编译，但拿到的全是 x64 定义，例如 `WHvRunVpExitReasonCanceled = 8193`（0x2001）、16 字节的 x64 版 `WHV_INTERRUPT_CONTROL`，且没有 `Arm64IcParameters`、`PhysicalAddressWidth`。这些在 arm64 上是错的。
  - 原因：0.101 是用旧元数据（对应 windows 0.62.2 / windows-sys 0.61.2）重新生成的过渡版（windows-rs PR #5505）。
- **对齐问题**：windows-sys 的 `WHV_UINT128` 没有 `repr(align(16))`，而 C 头文件要求 16 字节对齐。openvmm 和 crosvm 的绑定都手写了 `#[repr(C, align(16))]`。
- **建议**：不依赖 crate 的 WHV 类型，手写 `abi::x64` 和 `abi::arm64` 两套并用 `cfg(target_arch)` 切换，openvmm 就是这样做的（[OV-abi]）。加上 size 断言：arm64 的 IC 参数 64、中断控制 32、exit_ctx 272；x64 的 exit_ctx 224、IO 上下文 96、内存上下文 40、中断控制 16。
- **后续可能改善**：windows-rs master 的元数据 `metadata/win32/winhvplatformdefs.rdl` 已含 64 个 `#[arch(Arm64)]` 条目。过渡版之前的 master（提交 056c965c）曾生成带 `#[cfg(target_arch = "aarch64")]` 的绑定，其中 GicrBaseGpa=405504（0x63000）、Arm64IcParameters=4114（0x1012）、Canceled=-1，但没有发布到 crates.io。「不确定」：未来哪个版本会带上；自己跑 `windows-bindgen` 的具体用法未验证。
- **DLL 加载**：
  - crate 的函数是 `windows_link::link!` 展开的 `raw-dylib` 静态导入；一旦引用，DLL 或符号缺失时进程无法启动。
  - QEMU 用 `LoadLibrary("WinHvPlatform.dll")` 加 `GetProcAddress` 建函数表，并区分必需和可选函数。可选的有 WHvRequestInterrupt、WHvResetPartition、WHvSet/GetVirtualProcessorInterruptControllerState2 等（[QC]；`include/system/whpx-internal.h`）。
  - openvmm 对基础函数用 raw-dylib，对后加的 API 用自制 delayload（[OV-api]）。
  - 建议运行时加载：`LoadLibraryExW` 带 `LOAD_LIBRARY_SEARCH_SYSTEM32`(0x800)，再逐个 `GetProcAddress`。这样没开功能或系统太旧时能给出可读报错。
  - 「不确定」：功能未启用时 System32 下是否一定有 WinHvPlatform.dll；Rust 下 MSVC `/DELAYLOAD` 与 raw-dylib 导入能否配合。

---

## 5. 前置条件

- **FeatureName 是 `HypervisorPlatform`**（显示名 "Windows Hypervisor Platform"）。
- **启用**（管理员）：
  - `DISM /online /Enable-Feature /FeatureName:HypervisorPlatform /All`（[QD]）
  - `Enable-WindowsOptionalFeature -Online -FeatureName HypervisorPlatform -All`
- **需要重启**：hyperlight 文档明确写 "requires a reboot"（[PR-hl]）；`-NoRestart` 只是推迟。
- **命令行检测**：
  - `Get-WindowsOptionalFeature -Online -FeatureName HypervisorPlatform`，看 `State` 是否为 `Enabled`（需管理员；[PR-mxc]）。
  - `dism /online /Get-FeatureInfo /FeatureName:HypervisorPlatform`（需管理员）。
  - `(Get-CimInstance Win32_ComputerSystem).HypervisorPresent`（普通权限；[PR-mxc]）。
  - `Test-Path $env:SystemRoot\System32\WinHvPlatform.dll`（[PR-mxc]）。
- **程序内检测（最终依据）**：`WHvGetCapability(HypervisorPresent)` 为真；arm64 还要 `Features.Arm64Support` 为 1；再看 `WHvCreatePartition` 是否成功。微软的 CI 脚本把「功能已启用」和「hypervisor 在运行」分开检查，两者可能不一致。
- **系统版本**：x64 最低 Win10 1803，QEMU 自 Win10 2004 起测试；`WHvRequestInterrupt` 需 1809；`WHvResetPartition` 需 Win11 21H2。arm64 需 Win11 24H2 build 26100.3915 以上。
- 「不确定」：是否还要单独开 `VirtualMachinePlatform` 或 Hyper-V（依据通用认知不需要，`/All` 会带上父功能，未找到官方原文）；arm64 家庭版是否可用。固件里要开虚拟化属于通用前提。

---

## 来源表

本地只读副本根目录：`<调研时的本地副本>/ref-whpx/`

| 标签 | 本地绝对路径 | 上游 |
|---|---|---|
| [H] | `<调研时的本地副本>/ref-whpx/msdocs/headers/WinHvPlatformDefs.h` | MicrosoftDocs/Virtualization-Documentation，`virtualization/api/hypervisor-platform/headers/` |
| [MG] | `<调研时的本地副本>/ref-whpx/mingw/winhvplatformdefs.h`（同目录 `winhvemulation.h`） | mingw-w64 头文件 |
| [D] | `<调研时的本地副本>/ref-whpx/msdocs/funcs/`（及上级 `hypervisor-platform.md`） | https://learn.microsoft.com/virtualization/api/hypervisor-platform/funcs/<页名> |
| [S] | `<调研时的本地副本>/ref-whpx/msdocs/samples/WinHvSampleArm64.cpp` | 同上仓库 `samples/` |
| [QA] | `<调研时的本地副本>/ref-whpx/qemu/target/arm/whpx/whpx-all.c` | QEMU master 20c0565d |
| [QG] | `<调研时的本地副本>/ref-whpx/qemu/hw/intc/arm_gicv3_whpx.c` | 同上 |
| [QC] | `<调研时的本地副本>/ref-whpx/qemu/accel/whpx/whpx-common.c` | 同上 |
| [QX] | `<调研时的本地副本>/ref-whpx/qemu/target/i386/whpx/whpx-all.c`（同目录 `whpx-apic.c`） | 同上 |
| [QD] | `<调研时的本地副本>/ref-whpx/qemu/docs/system/whpx.rst` | 同上 |
| [OV-abi] | `<调研时的本地副本>/ref-whpx/openvmm/vm/whp/src/abi/arm64.rs` | microsoft/openvmm |
| [OV-api] | `<调研时的本地副本>/ref-whpx/openvmm/vm/whp/src/api.rs` | 同上 |
| [OV-whp] | `<调研时的本地副本>/ref-whpx/openvmm/vm/whp/src/lib.rs` | 同上 |
| [OV-lib] | `<调研时的本地副本>/ref-whpx/openvmm/vmm_core/virt_whp/src/lib.rs` | 同上 |
| [OV-vp] | `<调研时的本地副本>/ref-whpx/openvmm/vmm_core/virt_whp/src/vp.rs` | 同上 |
| [VB] | `<调研时的本地副本>/ref-whpx/vbox/NEMR3Native-win-armv8.cpp` | VirtualBox `src/VBox/VMM/VMMR3/` |
| [CR-vm] | `<调研时的本地副本>/ref-whpx/crosvm/hypervisor/src/whpx/vm.rs` | google/crosvm main c435cb65 |
| [CR-vcpu] | `<调研时的本地副本>/ref-whpx/crosvm/hypervisor/src/whpx/vcpu.rs` | 同上 |
| [CR-irq] | `<调研时的本地副本>/ref-whpx/crosvm/irqchip_whpx.rs` | 同上 `devices/src/irqchip/whpx.rs` |
| [CR-regs] | `<调研时的本地副本>/ref-whpx/crosvm/x86_64_regs.rs` | 同上 `x86_64/src/regs.rs` |
| [CR-lib] | `<调研时的本地副本>/ref-whpx/crosvm/x86_64_lib.rs` | 同上 `x86_64/src/lib.rs` |
| [WR] | `<调研时的本地副本>/ref-whpx/windows-rs/`（`sys_hv_101.rs`、`winhvplatformdefs.rdl`、`sys_winhvplatformdefs_pre.rs`、`link_lib.rs`、`sys_Cargo.toml`、`windows_Cargo.toml`） | microsoft/windows-rs master b60c4544、tag 101 |
| [LX] | `<调研时的本地副本>/ref-whpx/linux/boot.rst`（同目录 `zero-page.rst`） | Linux `Documentation/arch/x86/` |
| [XEN] | `<调研时的本地副本>/ref-whpx/xen/pvh.pandoc`（同目录 `start_info.h`、`elfnote.h`） | xen-project/xen |
| [PR-hl] | `<调研时的本地副本>/ref-whpx/prereq/hyperlight-getting-started.md` | hyperlight-dev/hyperlight `docs/getting-started.md` |
| [PR-mxc] | `<调研时的本地副本>/ref-whpx/prereq/mxc-check-whp.ps1.txt`（同目录 `mxc-diagnose-whp.ps1.txt`） | microsoft/mxc `scripts/ci/` |
