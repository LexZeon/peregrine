# HVF arm64 VMM 调研笔记(libkrun + QEMU + 本机 SDK 头文件)

最关键的结论:用了 `hv_gic_create` 后,WFI 和 vtimer 都由内核处理,不再陷出到用户态,所以 VMM 不需要任何 WFI 唤醒机制。这一条是多方证据推断出来的,Apple 没有明文写,细节见第 1 条。

只读了源码和头文件,没有执行或构建任何东西。

## 来源与文件索引

- libkrun:commit `2562bd777c`(2026-12-07)。你给的 `src/vmm/src/macos/` 现在实际在 `src/libkrun/src/vmm/macos/`。
- QEMU:GitHub 镜像 sparse checkout,v11.2.0-rc4(`20c0565dea`)。
- 本机 SDK 头文件:macOS 27.2 的 Hypervisor.framework 头文件,带 Apple 官方注释,比两份参考实现更权威。

下文用标签加行号引用:

| 标签 | 完整路径 |
|---|---|
| K-hvf | `<调研时的本地副本>/ref-libkrun/src/hvf/src/lib.rs` |
| K-vstate | `<调研时的本地副本>/ref-libkrun/src/libkrun/src/vmm/macos/vstate.rs` |
| K-vcpu | `<调研时的本地副本>/ref-libkrun/src/devices/src/legacy/vcpu.rs` |
| K-hvfgic | `<调研时的本地副本>/ref-libkrun/src/devices/src/legacy/hvfgicv3.rs` |
| K-builder | `<调研时的本地副本>/ref-libkrun/src/libkrun/src/vmm/builder.rs` |
| K-vmm | `<调研时的本地副本>/ref-libkrun/src/libkrun/src/vmm/mod.rs` |
| K-fdt | `<调研时的本地副本>/ref-libkrun/src/devices/src/fdt/aarch64.rs` |
| K-layout | `<调研时的本地副本>/ref-libkrun/src/arch/src/aarch64/layout.rs` |
| K-gpu | `<调研时的本地副本>/ref-libkrun/src/devices/src/virtio/gpu/virtio_gpu.rs` |
| K-gpudev | `<调研时的本地副本>/ref-libkrun/src/devices/src/virtio/gpu/device.rs` |
| Q-hvf | `<调研时的本地副本>/ref-qemu/target/arm/hvf/hvf.c` |
| Q-gic | `<调研时的本地副本>/ref-qemu/hw/intc/arm_gicv3_hvf.c` |
| Q-all | `<调研时的本地副本>/ref-qemu/accel/hvf/hvf-all.c` |
| SDK-gic | `/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk/System/Library/Frameworks/Hypervisor.framework/Headers/hv_gic.h` |
| SDK-giccfg | `/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk/System/Library/Frameworks/Hypervisor.framework/Headers/hv_gic_config.h` |
| SDK-gicparam | `/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk/System/Library/Frameworks/Hypervisor.framework/Headers/hv_gic_parameters.h` |
| SDK-vcpu | `/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk/System/Library/Frameworks/Hypervisor.framework/Headers/hv_vcpu.h` |
| SDK-vcputypes | `/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk/System/Library/Frameworks/Hypervisor.framework/Headers/hv_vcpu_types.h` |
| SDK-vm | `/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk/System/Library/Frameworks/Hypervisor.framework/Headers/hv_vm.h` |
| SDK-vmcfg | `/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk/System/Library/Frameworks/Hypervisor.framework/Headers/hv_vm_config.h` |

## 1. WFI 与唤醒机制

**结论:使用 hv_gic 后 WFI 不陷出到用户态。** 空闲 vCPU 阻塞在 `hv_vcpu_run()` 内部,内核 GIC 有中断挂起(SGI、SPI、vtimer PPI)时由内核自己唤醒。VMM 不需要唤醒通道,也不需要在 `hv_gic_set_spi` 后调 `hv_vcpus_exit`。

证据链(推断,非明文文档):

- **libkrun 没有唤醒路径。** `HvfGicV3::set_irq` 只调 `hv_gic_set_spi(irq, true)`,不碰 wfe channel(K-hvfgic:130-150)。它的 EC=0x01 分支(K-hvf:820-845)是给用户态 GICv3 用的:会进 `wait_for_event` 阻塞在 channel 上(K-vstate:632-657),而 channel 只有用户态 GIC 的 `set_irq_common` 会发(K-vcpu:28-49)。如果内核 GIC 下 WFI 仍陷出,libkrun 会直接卡死。
- **QEMU 同理。** in-kernel 时 `hvf_wfi()` 只设 `cpu->halted = 1` 并返回 `EXCP_HLT`,不设 wfi_timer(Q-hvf:2285-2319),之后没有任何东西能置 `cpu_has_work`。对应提交 a86024eb2d 的说明写道:"with the Apple in-kernel vGIC, HVF owns the vtimer and delivers wake-ups itself"。
- **SDK 头文件。** `hv_vcpu_get_wait_for_interrupt_time`(macOS 27)统计"vCPU 在 WFI 指令处等待中断的累计时间",且"VM 没有 GIC 设备时返回 HV_UNSUPPORTED"(SDK-vcpu:420-429)。说明只有带 GIC 时内核才代管 WFI。
- **二手佐证。** arcbox-vmm 的 AGENTS.md 称在 macOS 26.4 实测整个启动过程 wfi 和 vtimer 退出计数为 0。这是经摘要工具转述的,未核对原文。

**查询挂起中断的手段:**

- `hv_vcpu_get_pending_interrupt` 和 `hv_vcpu_set_pending_interrupt` 在有 GIC 时返回 `HV_UNSUPPORTED`(SDK-vcpu:318, 334)。
- 没有专门的"是否有 pending"API。只能在 vCPU 所属线程读 `hv_gic_get_redistributor_reg(GICR_ISPENDR0)` 或 `hv_gic_get_distributor_reg(GICD_ISPENDRn)`;两份参考实现都不用它做唤醒,QEMU 只用于迁移保存(Q-gic:484-486, 579)。

**不带内核 GIC 时的做法(对照):**

- WFI 陷出后读 `CNTV_CTL/CVAL`,算出超时,在用户态带超时阻塞。
- 别的线程注入中断时:目标在等待就发 channel,在运行就 `hv_vcpus_exit`(K-vcpu:36-48)。
- 下次进入前调 `hv_vcpu_set_pending_interrupt(IRQ, true)`(K-hvf:693-695)。
- SGI 靠陷出的 `ICC_SGI1R_EL1` 写在用户态分发(K-vcpu:200-231)。

**建议:** 保留 EC=0x01 的防御分支,PC+4 后立即或短暂 yield 后重进,绝不无限阻塞。libkrun 不区分 WFE 和 WFI;QEMU 对 WFE(ESR bit0=1)只前进 PC(Q-hvf:2505-2510)。

**不确定:** 开启 EL2(嵌套)时的 WFI 行为未验证。

## 2. vtimer

**结论:用 hv_gic 时不会出现 `HV_EXIT_REASON_VTIMER_ACTIVATED`,不需要 `hv_vcpu_set_vtimer_mask`,PPI 27 由内核自动注入。**

- QEMU 直接断言(Q-hvf:2592-2593),且只在非 in-kernel 时调 `hvf_sync_vtimer`(Q-hvf:2587-2589):
  ```c
  case HV_EXIT_REASON_VTIMER_ACTIVATED:
      assert(!hvf_irqchip_in_kernel());
  ```
  提交 92ca187a30 的说明:"When using the vGIC, timers are directly handled by the platform. No vmexits ought to happen in that case."
- libkrun 的 VTIMER 路径(K-hvf:704-707、K-vstate:542-546)未加条件。但若真触发,会走到 `hv_vcpu_set_pending_interrupt`,得到 `HV_UNSUPPORTED` 后 panic,所以在 HvfGicV3 下是死代码。
- 固定 INTID(SDK 的 `hv_gic_types.h`:44-50,bindings 同值):EL1 vtimer=27,EL1 ptimer=30,PMU=23;maintenance=25 和 EL2 ptimer=26 仅 EL2 开启时存在。
- `HV_SYS_REG_CNTP_*` 仅在带 GIC 的 VM 可用(SDK-vcputypes:391-395),即物理定时器也由内核处理。
- 仍然有用的是 `hv_vcpu_set_vtimer_offset`,`CNTVCT_EL0 = mach_absolute_time() - offset`。libkrun 在 pause/resume 时把暂停的 tick 数加进 offset(K-hvf:607-621)。

## 3. hv_gic_create 时机、基址、FDT

**时机(Apple 明文,SDK-gic:35-38):** 必须在 `hv_vm_create` 之后、任何 vCPU 创建之前,否则返回错误;每个 VM 只能有一个。

- libkrun 的顺序:`setup_vm`(`hv_vm_create` + `hv_vm_map`,K-builder:2403-2416)→ `HvfGicV3::new`(K-builder:1360-1370)→ 之后各 vCPU 线程内才 `hv_vcpu_create`(K-vstate:565-567)。
- QEMU 紧跟 `hv_vm_create` 之后创建(Q-hvf:1362-1378),注释为"must be done prior to the creation of any vCPU but past hv_vm_create()"。

**基址与大小:**

- libkrun 运行时查询大小,贴着 `MMIO_MEM_START = 0x0a00_0000` 往下放(K-hvfgic:75-111;K-layout:93):
  ```rust
  let redists_size = redist_size as u64 * vcpu_count;
  let dist_addr = arch::MMIO_MEM_START - dist_size - redists_size;
  let redists_addr = arch::MMIO_MEM_START - redists_size;
  ```
- QEMU 硬编码:dist `0x0800_0000`,redist `0x080A_0000`(Q-hvf:1370-1373)。
- 每个 redistributor 是 2 个 64K 帧,连续排列(SDK-gicparam:41-43)。distributor 的大小需运行时查询,我没有实测。
- 相关 API:`hv_gic_get_{distributor,redistributor}_base_alignment`、`hv_gic_get_redistributor_region_size`、`hv_gic_get_spi_interrupt_range`。libkrun 没查对齐,也没查 SPI 范围,直接用 INTID 32..159(K-layout:75-78)。

**不确定:** 头文件说 redistributor 区域"包含 VM 支持的所有 vCPU 的 redistributor"(SDK-giccfg:49-51)。libkrun 只预留了 `vcpu_count` 个,上方紧接 virtio-mmio。内核是否会占用整个 region size 未验证;稳妥做法是按 `hv_gic_get_redistributor_region_size` 预留。

**FDT intc 节点(K-fdt:221-248;K-hvfgic:17, 172-178):**

```
intc {
  compatible = "arm,gic-v3"; interrupt-controller; #interrupt-cells = <3>;
  reg = <dist_base dist_size redist_base redist_size>;   /* 各 2 cell */
  phandle = <1>; #address-cells = <2>; #size-cells = <2>; ranges;
  interrupts = <1 9 4>;   /* PPI 9 = INTID 25 maintenance, level-high */
};
```

- 没有 ITS 或 MSI 节点,没有 `#redistributor-regions`。
- timer 节点(K-fdt:266-288):`arm,armv8-timer`,`always-on`,PPI 依次为 13、14、11、12,全部 level-high。其中 virt=PPI 11(INTID 27)、phys=PPI 14(INTID 30)与 HVF 一致;第 4 项 hyp 写的是 PPI 12,与 HVF 的 INTID 26(PPI 10)不符,非嵌套时无影响。
- 设备 SPI:macOS 上 FDT 里写 `<0 (intid-32) 1>`,即 edge-rising(K-fdt:313-318)。注入只调 `hv_gic_set_spi(intid, true)`,从不拉低。
- Apple 的语义(SDK-gic:52-65):边沿中断传 true 即触发,传 false 被忽略;电平中断需要自己传 false 撤销。QEMU 按电平传 `!!level`(Q-gic:600-607)。
- GIC 的 MMIO 完全在内核处理,不挂用户态总线(K-hvfgic:153-161)。

## 4. vCPU 初始化与 PSCI

**libkrun 设置的寄存器(K-hvf:390-572):**

- `hv_vcpu_create(&id, &exit, NULL)` 之后立刻写 `MPIDR_EL1 = cpu index`(K-hvf:405-421;K-vstate:411)。FDT 的 cpu `reg = mpidr & 0x7FFFFF`(K-fdt:166)。
- `ID_AA64MMFR0_EL1.PARange` 改成与 IPA 位数匹配:36→1,40→2,42→3,以此类推(K-hvf:444-475)。
- `CPSR = 0x3c5`,即 EL1h 加 DAIF 全屏蔽(K-hvf:45-51, 526-531)。
- 清掉 `ID_AA64PFR1_EL1.SME`(K-hvf:534-559),原因见第 9 条。
- `PC = entry`,`X0 = fdt_addr`(K-hvf:561-569)。
- 其余不动:SCTLR_EL1、SP、X1–X3 保持 HVF 默认。

**关于 MPIDR 的不确定点:** K-hvf:416-417 的注释说"写到 Aff1",但代码实际把 index 原样写入,落在 Aff0。QEMU 用 Aff0 = idx%16、Aff1 = idx/16。16 个 vCPU 以内两者等价;超过 16 个时 HVF 如何把亲和值映射到 redistributor 帧,我没有验证,可用 `hv_gic_get_redistributor_base(vcpu)` 核对。

**QEMU 额外设置:** `MIDR_EL1`、`ID_AA64PFR0_EL1`(in-kernel 时 GIC 字段=1)、`ID_AA64ISAR0_EL1`(Q-hvf:1486-1506, 1240-1243);SCTLR 复位值 `0x30100180 | SPAN`(Q-hvf:1247-1258)。

**PSCI(libkrun,K-hvf:640-665):**

- FDT:`compatible = "arm,psci-0.2"`,macOS 上 `method = "smc"`(K-fdt:290-304)。
- 只处理 5 个功能号:
  - `PSCI_VERSION`(0x84000000)→ 返回 2,即 0.2;
  - `MIGRATE_INFO_TYPE`(0x84000006)→ 返回 2;
  - `SYSTEM_OFF`(0x84000008)→ 关机;
  - `SYSTEM_RESET`(0x84000009)→ 复位;
  - `CPU_ON`(0xc4000003)→ X0=0,把 entry 通过 channel 发给目标 vCPU 线程。
- 其它功能号直接 `panic!`,不要照抄。
- 次级 vCPU:线程开机即 `hv_vcpu_create`,然后阻塞等 CPU_ON 的 entry(K-vstate:579-587;K-builder:2655-2699)。只有 vCPU0 持有发送端。次级的 X0 仍被设成 fdt_addr,`context_id` 被丢弃。
- QEMU 的实现更完整,包括 AFFINITY_INFO、CPU_OFF、CPU_SUSPEND、PSCI_FEATURES;未知调用返回 -1(Q-hvf:1592-1692, 2511-2540)。

**HVC 与 SMC 的 PC:**

- HVC(EC=0x16)陷出时 PC 已指向下一条,不要前进。
- SMC(EC=0x17)陷出时 PC 仍指向 SMC 指令,必须手动 +4。
- 两边一致:K-hvf:846-850;Q-hvf:2514("Do NOT advance $pc for HVC")和 2528。

## 5. MMIO data abort(EC=0x24)

**libkrun(K-hvf:729-766):**

```rust
let isv = (syndrome & (1 << 24)) != 0;      let iswrite = ((syndrome >> 6) & 1) != 0;
let sas = ((syndrome >> 22) & 3) as u32;    let len = 1 << sas;
let srt = ((syndrome >> 16) & 0x1f) as u32; let pa = self.vcpu_exit.exception.physical_address;
```

- `isv`、`s1ptw`、`cm` 解出来只打日志。不检查 ISV=0,不处理 SSE(bit 21)符号扩展。
- 写:`srt == 31` 时取 0(XZR)。
- 读:结果延迟到下次 `run()` 开头写回 `X[srt]`,`srt == 31` 则丢弃(K-hvf:670-685)。
- PC 前进也是延迟的:置 `pending_advance_pc`,下次 `hv_vcpu_run` 前 PC+4(K-hvf:687-691)。

**QEMU(Q-hvf:2403-2477, 2561-2569):**

- 字段位置相同,额外处理:SSE 用 `sextract64` 做符号扩展;`cm`(bit 8,cache maintenance)直接跳过;RAM 写保护用于脏页跟踪。
- `assert(!s1ptw)`,`assert(isv)`。
- 处理完立即 PC+4。

**ISV=0:** 两者都没处理。QEMU 断言崩溃,libkrun 静默错解。真要支持需要自己取指解码。

## 6. sysreg 陷出(EC=0x18)

解码两边一致:`isread = bit0`,`rt = bits[9:5]`,`reg = syndrome & SYSREG_MASK`。

**libkrun(K-hvf:768-819;K-vcpu:145-255):**

- 读:
  - ID 寄存器空间(op0=3, op1=0, crn=0, crm 1..7)返回 0;
  - `ICC_IAR1_EL1`、`ICC_PMR_EL1`、`ICC_CTLR_EL1` 仅用户态 GIC 时会陷出;
  - `CNTHCTL_EL2`、`MDCCINT_EL1` 透传给 HVF。
- 写:
  - `ICC_SGI1R_EL1` 在用户态分发 SGI;
  - `CNTHCTL_EL2`、`MDCCINT_EL1` 透传;
  - 写忽略:`ICC_EOIR1/IGRPEN1/PMR/BPR1/CTLR/AP1R0`、`LORC_EL1`、`OSLAR_EL1`、`OSDLR_EL1`。
- 未知寄存器直接 `panic!`,既不注入 undef 也不 RAZ/WI。没有任何 PMU 处理。

**QEMU(Q-hvf:1703-1902 读,1980-2200 写):**

- 处理:`OSLSR/OSLAR/OSDLR`、`MDSCR_EL1`、`DBGB/WVR/CR<n>`、`MDCCSR_EL0`(RAZ)、`LORC_EL1`(WI)、`CNTHCTL_EL2`、`MDCCINT_EL1`,ID 寄存器读作 0。
- PMU 一组(`PMCR/PMCCNTR/...`)和 `CNTP_*` 只在非 in-kernel 时在用户态模拟。
- 所有 `ICC_*` 分支带 `assert(!hvf_irqchip_in_kernel())`(Q-hvf:1807, 2108),即内核 GIC 下 ICC 寄存器不会陷出。
- 未知寄存器注入 UNDEF,且不前进 PC(Q-hvf:1900, 2198, 2502)。

**PMU 备注:** EL2 未开启时,PMU 寄存器访问会作为 EC=0x18 陷到 VMM(SDK-vmcfg:94-96)。QEMU 在 in-kernel GIC 下把 `ID_AA64DFR0.PMUVer` 设为 1,由框架提供最小 PMU(Q-hvf:1209-1226)。

## 7. hv_vm_config、IPA、EL2

**libkrun(K-hvf:257-311):**

```rust
let mut ipa_size = ipa_size_default;
if arch_mem_info.guest_last_addr > 64 * 1024 * 1024 * 1024 {
    if ipa_size_max < 40 { return Err(Error::IpaTooLow); }
    ipa_size = ipa_size_max;
}
hv_vm_config_set_ipa_size(config, ipa_size); hv_vm_create(config);
```

- 默认用 `hv_vm_config_get_default_ipa_size`(注释里按 36 位、64GB 处理);客户机最高地址超过 64GB 才切到 max。
- 选定的位数回填到每个 vCPU 的 PARange(见第 4 条)。

**EL2:** 可选,默认关闭。

- 用 `hv_vm_config_get_el2_supported` 探测,用 `hv_vm_config_set_el2_enabled(config, true)` 开启。两个符号都是 dlsym 动态查找(K-hvf:226-272)。源码注释称需要 M3 及以上加 macOS 15 及以上。
- 开启后 vCPU 初始化不同(K-hvf:477-524):CPSR 为 EL2h,设置 `HCR_EL2`、`CNTHCTL_EL2`,`ID_AA64PFR0 |= EL2 | GIC`。
- QEMU 类似(Q-hvf:1337-1360);IPA 取机器内存图需要的位数,并钳到合法的 PARange 值(Q-hvf:1278-1291)。

跑 Android 或普通 Linux 客户机不需要 EL2。

## 8. virtio-gpu(架构结论)

- **设备模型:** Rust 实现的 virtio-gpu,后端是 crosvm 的 `rutabaga_gfx` crate(devices 的 Cargo.toml:`rutabaga_gfx = "0.1.90"`)。
- **渲染器(cargo feature 二选一或并存):**
  - `gpu-virglrenderer`:链接 C 库 libvirglrenderer;
  - `gpu-gfxstream`:链接 C++ 库 gfxstream backend;
  - 都不选时只有 CPU 2D。
- **macOS 的实际路径:** README 称 krunkit 用 Venus。即客户机 Vulkan → virtio-gpu context → virglrenderer 的 Venus → 主机 Vulkan ICD。启用 Venus 时强制使用 render server(K-gpu:401-411)。
- **主机侧 ICD:** libkrun 仓库里没有出现 MoltenVK。按我对 krunkit 打包的了解是 MoltenVK(Vulkan→Metal),外加打过补丁的 virglrenderer 和 libepoxy;这一点未在源码中核实,具体版本不确定。
- **blob 映射(K-gpu:1056-1112):** `rutabaga.map()` 拿到主机指针,发 `GpuAddMapping` 消息给 VMM 线程,VMM 把它 `hv_vm_unmap` + `hv_vm_map` 进 SHM 区。
- **16K 对齐:** 设备通告 `VIRTIO_GPU_F_BLOB_ALIGNMENT`,值为主机页大小(K-gpudev:25-31, 70-73),让 4K 页客户机把 blob 按 16K 对齐。
- **显示:** 走 `src/display` 的回调式 display backend,默认 no-op,呈现由嵌入方负责。
- **客户机驱动:** 内核需要 virtio-gpu DRM 驱动,支持 blob、context-init、blob-alignment;用户态需要 Mesa 的 Venus Vulkan 驱动,GL 可走 Zink。
- **Android 客户机:** 原生路径通常是 gfxstream(对应 capset `GFXSTREAM_VULKAN/GLES`)。它在 macOS 主机上是否可用,libkrun 源码没有答案,不确定。

## 9. 读源码时注意到的 HVF 坑

**线程与生命周期**

- `hv_vcpu_create` 把 vCPU 绑定到调用线程,每线程只能绑一个(SDK-vcpu:25)。`hv_vcpu_run`、所有寄存器读写、`hv_gic_{get,set}_{redistributor,icc,ich,icv}_reg` 都"必须由所属线程调用"。
- 头文件对 `hv_vcpus_exit` 和 `hv_gic_set_spi` 没有这个限制,libkrun 从设备线程调用它们。
- `hv_vcpus_exit` 是粘性的:目标未在运行时,下一次 `hv_vcpu_run` 立即返回 `HV_EXIT_REASON_CANCELED`(SDK-vcpu:396-406),不会丢唤醒。libkrun 用它做 pause(K-vmm:306-310)。
- 用 hv_gic 时,空闲 vCPU 阻塞在 `hv_vcpu_run` 里,暂停或停机都必须靠 `hv_vcpus_exit` 把它踢出来。
- `hv_vcpu_t` 按创建顺序分配。vCPU 线程并发创建时,它不等于 cpu index 或 MPIDR(K-vstate:570-571 的注释)。自己维护映射或串行创建。
- 一个进程只能有一个 VM(K-vstate:824 注释;SDK-vm:"for the current process")。libkrun 从不调用 `hv_vm_destroy`。

**权限与版本**

- entitlement:`com.apple.security.hypervisor`(libkrun 根目录的 `hvf-entitlements.plist`;QEMU 的 `accel/hvf/entitlements.plist`)。开发时 ad-hoc 签名:`codesign --entitlements hvf-entitlements.plist --force -s - <bin>`(libkrun 的 `tests/run.sh`:50)。
- `hv_gic_*` 和 EL2 相关符号是 macOS 15+。libkrun 用 `libloading` 运行时查符号,失败就回退到用户态 GICv3(K-hvfgic:44-73;K-builder:1365-1368)。

**内存**

- `hv_vm_map` 和 `hv_vm_unmap` 的主机地址、IPA、size 都必须页对齐,主机页是 16K(SDK-vm:46-53)。QEMU 遇到未对齐的区域直接不映射,让访问全部陷出(Q-all:115-119)。
- macOS 26+ 新增 `hv_vm_config_set_ipa_granule(4KB/16KB)`(SDK-vmcfg:110-143)。两份参考实现都没用,行为我没有验证。
- K-vstate:838 的注释称"hv_vm_map rejects GPA 0",但 EFI 模式下固件就映射在 GPA 0,两者矛盾,不确定。

**CPU 特性**

- M4 起有 SME 但没有 SVE。libkrun 清掉 `ID_AA64PFR1_EL1.SME`,源码注释称 Chromium 的 SME 路径会触发 SIGILL(K-hvf:534-559)。Android 的 WebView 基于 Chromium,这条对你直接相关。
- `ID_AA64MMFR0_EL1.PARange` 必须钳到所选 IPA 位数(K-hvf:444-475;Q-hvf:1503-1506)。

**GIC**

- 带 GIC 后不要再调 `hv_vcpu_set_pending_interrupt`,它返回 `HV_UNSUPPORTED`。
- MPIDR 必须由 VMM 显式写入,且 vCPU 跑起来后拓扑视为最终(SDK-gic:40-43)。
- 电平触发的设备(如 PL011)要记得 `hv_gic_set_spi(intid, false)` 撤销。libkrun 靠把所有设备在 FDT 里声明成边沿触发绕过了这一点。
- `hv_gic_reset()` 用于 VM 复位;GIC 状态保存和恢复用 `hv_gic_state_*` 与 `hv_gic_set_state`,后者必须在 vCPU 创建之后、运行之前调用(SDK-gic:248-272)。

**健壮性**

- libkrun 对未知 sysreg、未知 PSCI 功能号、未知异常类别一律 `panic!`(K-hvf:663, 796-816, 851)。自己实现时建议按 QEMU 的做法:注入 UNDEF 或返回 -1。
- libkrun 的 WFI 超时换算 `(cval - now) * (1_000_000_000 / cntfrq)` 用了整数除法(K-hvf:843),24MHz 下有约 1.6% 的误差。用内核 GIC 后这段不会执行。

Sources:
- [Apple: hv_vcpu_get_wait_for_interrupt_time](https://developer.apple.com/documentation/hypervisor/hv_vcpu_get_wait_for_interrupt_time(_:_:).md)
- [Apple: hv_gic_create](https://developer.apple.com/documentation/hypervisor/hv_gic_create(_:).md)
- [arcbox-vmm AGENTS.md(docs.rs,二手佐证)](https://docs.rs/crate/arcbox-vmm/latest/source/AGENTS.md)
- [QEMU patch: Fix WFI halting to stop idle vCPU spinning](https://patchew.org/QEMU/20260427195516.46256-1-scottjgo@gmail.com/)
- [QEMU series: HVF platform vGIC and nested virtualisation (v20)](https://patchew.org/QEMU/20260316130642.13246-1-mohamed@unpredictable.fr)
- [QEMU GitHub 镜像](https://github.com/qemu/qemu) / [libkrun](https://github.com/containers/libkrun)
