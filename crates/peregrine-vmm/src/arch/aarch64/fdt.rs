//! 生成 arm64 客户机的设备树。

use peregrine_hv::GicInfo;
use vm_fdt::{Error as FdtError, FdtWriter};

use super::layout::{self, mpidr};
use crate::pci;

const GIC_PHANDLE: u32 = 1;
const CLOCK_PHANDLE: u32 = 2;
const V2M_PHANDLE: u32 = 3;

const GIC_SPI: u32 = 0;
const GIC_PPI: u32 = 1;
const IRQ_TYPE_LEVEL_HIGH: u32 = 4;

/// GICv2m MSI 帧。
#[derive(Clone, Copy, Debug)]
pub struct MsiFrame {
    pub base: u64,
    pub size: u64,
    /// 它管的 SPI：第一个 INTID 和条数。
    pub first_intid: u32,
    pub count: u32,
}

/// 一个已经占用插槽的 virtio-mmio 设备。
#[derive(Clone, Copy, Debug)]
pub struct VirtioSlot {
    pub base: u64,
    pub spi: u32,
}

pub struct FdtConfig<'a> {
    pub cpus: u32,
    pub ram_base: u64,
    pub ram_size: u64,
    pub cmdline: &'a str,
    /// initrd 在客户机内存里的 [起, 止) 地址。
    pub initrd: Option<(u64, u64)>,
    pub gic: GicInfo,
    pub virtio: &'a [VirtioSlot],
    /// 是否有 PCI 主桥（地址和中断见 [`layout`]）。
    pub pci: bool,
    /// PCI 主桥是否带 64 位可预取窗口（[`layout::PCI_MMIO64_BASE`]）。
    pub pci_mmio64: bool,
    /// PCI 设备的 MSI 交给这个帧。`None` 表示不支持 MSI，PCI 设备只能用 INTx。
    pub msi: Option<MsiFrame>,
    /// 给内核熵池的种子。
    pub rng_seed: [u8; 32],
    pub kaslr_seed: u64,
}

pub fn build(cfg: &FdtConfig) -> Result<Vec<u8>, FdtError> {
    let mut fdt = FdtWriter::new()?;
    let root = fdt.begin_node("")?;
    fdt.property_string("compatible", "linux,dummy-virt")?;
    fdt.property_string("model", "Peregrine")?;
    fdt.property_u32("#address-cells", 2)?;
    fdt.property_u32("#size-cells", 2)?;
    fdt.property_u32("interrupt-parent", GIC_PHANDLE)?;

    let chosen = fdt.begin_node("chosen")?;
    fdt.property_string("bootargs", cfg.cmdline)?;
    fdt.property_string("stdout-path", &format!("/pl011@{:x}", layout::UART_BASE))?;
    if let Some((start, end)) = cfg.initrd {
        fdt.property_u64("linux,initrd-start", start)?;
        fdt.property_u64("linux,initrd-end", end)?;
    }
    fdt.property_u64("kaslr-seed", cfg.kaslr_seed)?;
    fdt.property("rng-seed", &cfg.rng_seed)?;
    fdt.end_node(chosen)?;

    let memory = fdt.begin_node(&format!("memory@{:x}", cfg.ram_base))?;
    fdt.property_string("device_type", "memory")?;
    fdt.property_array_u64("reg", &[cfg.ram_base, cfg.ram_size])?;
    fdt.end_node(memory)?;

    let cpus = fdt.begin_node("cpus")?;
    fdt.property_u32("#address-cells", 1)?;
    fdt.property_u32("#size-cells", 0)?;
    for i in 0..cfg.cpus {
        let id = mpidr(i) as u32;
        let cpu = fdt.begin_node(&format!("cpu@{id:x}"))?;
        fdt.property_string("device_type", "cpu")?;
        fdt.property_string("compatible", "arm,armv8")?;
        fdt.property_string("enable-method", "psci")?;
        fdt.property_u32("reg", id)?;
        fdt.end_node(cpu)?;
    }
    fdt.end_node(cpus)?;

    let psci = fdt.begin_node("psci")?;
    fdt.property_string_list("compatible", vec!["arm,psci-1.0".into(), "arm,psci-0.2".into()])?;
    fdt.property_string("method", "hvc")?;
    fdt.end_node(psci)?;

    let intc = fdt.begin_node(&format!("intc@{:x}", cfg.gic.dist_base))?;
    fdt.property_string("compatible", "arm,gic-v3")?;
    fdt.property_null("interrupt-controller")?;
    fdt.property_u32("#interrupt-cells", 3)?;
    fdt.property_u32("#address-cells", 2)?;
    fdt.property_u32("#size-cells", 2)?;
    fdt.property_null("ranges")?;
    fdt.property_array_u64(
        "reg",
        &[
            cfg.gic.dist_base,
            cfg.gic.dist_size,
            cfg.gic.redist_base,
            cfg.gic.redist_size_per_cpu * cfg.cpus as u64,
        ],
    )?;
    fdt.property_phandle(GIC_PHANDLE)?;
    if let Some(frame) = cfg.msi {
        // GICv3 驱动在没有 LPI 时会找 GIC 节点下的 GICv2m 帧。SPI 范围直接写在设备树里，
        // 驱动就不用依赖帧里的 MSI_TYPER（我们也照样实现了）。
        let v2m = fdt.begin_node(&format!("v2m@{:x}", frame.base))?;
        fdt.property_string("compatible", "arm,gic-v2m-frame")?;
        fdt.property_null("msi-controller")?;
        fdt.property_array_u64("reg", &[frame.base, frame.size])?;
        fdt.property_u32("arm,msi-base-spi", frame.first_intid)?;
        fdt.property_u32("arm,msi-num-spis", frame.count)?;
        fdt.property_phandle(V2M_PHANDLE)?;
        fdt.end_node(v2m)?;
    }
    fdt.end_node(intc)?;

    // 通用定时器：安全物理、非安全物理、虚拟、hyp 四个 PPI。
    // 虚拟定时器 PPI 11（INTID 27）必须和后端内核态 GIC 的约定一致。
    let timer = fdt.begin_node("timer")?;
    fdt.property_string("compatible", "arm,armv8-timer")?;
    fdt.property_null("always-on")?;
    fdt.property_array_u32(
        "interrupts",
        &[
            GIC_PPI, 13, IRQ_TYPE_LEVEL_HIGH,
            GIC_PPI, 14, IRQ_TYPE_LEVEL_HIGH,
            GIC_PPI, 11, IRQ_TYPE_LEVEL_HIGH,
            GIC_PPI, 10, IRQ_TYPE_LEVEL_HIGH,
        ],
    )?;
    fdt.end_node(timer)?;

    let clk = fdt.begin_node("apb-pclk")?;
    fdt.property_string("compatible", "fixed-clock")?;
    fdt.property_u32("#clock-cells", 0)?;
    fdt.property_u32("clock-frequency", 24_000_000)?;
    fdt.property_string("clock-output-names", "clk24mhz")?;
    fdt.property_phandle(CLOCK_PHANDLE)?;
    fdt.end_node(clk)?;

    let uart = fdt.begin_node(&format!("pl011@{:x}", layout::UART_BASE))?;
    fdt.property_string_list("compatible", vec!["arm,pl011".into(), "arm,primecell".into()])?;
    fdt.property_array_u64("reg", &[layout::UART_BASE, layout::UART_SIZE])?;
    fdt.property_array_u32("interrupts", &[GIC_SPI, layout::UART_SPI, IRQ_TYPE_LEVEL_HIGH])?;
    fdt.property_array_u32("clocks", &[CLOCK_PHANDLE, CLOCK_PHANDLE])?;
    fdt.property_string_list("clock-names", vec!["uartclk".into(), "apb_pclk".into()])?;
    fdt.end_node(uart)?;

    let rtc = fdt.begin_node(&format!("pl031@{:x}", layout::RTC_BASE))?;
    fdt.property_string_list("compatible", vec!["arm,pl031".into(), "arm,primecell".into()])?;
    fdt.property_array_u64("reg", &[layout::RTC_BASE, layout::RTC_SIZE])?;
    fdt.property_u32("clocks", CLOCK_PHANDLE)?;
    fdt.property_string("clock-names", "apb_pclk")?;
    fdt.end_node(rtc)?;

    for slot in cfg.virtio {
        let node = fdt.begin_node(&format!("virtio_mmio@{:x}", slot.base))?;
        fdt.property_string("compatible", "virtio,mmio")?;
        fdt.property_array_u64("reg", &[slot.base, layout::VIRTIO_SLOT_SIZE])?;
        fdt.property_array_u32("interrupts", &[GIC_SPI, slot.spi, IRQ_TYPE_LEVEL_HIGH])?;
        fdt.property_null("dma-coherent")?;
        fdt.end_node(node)?;
    }

    if cfg.pci {
        pci_host(&mut fdt, cfg.msi.is_some(), cfg.pci_mmio64)?;
    }

    fdt.end_node(root)?;
    fdt.finish()
}

/// generic ECAM 主桥。节点名和各段地址照 QEMU virt 机型，见 [`layout`] 里的说明。
fn pci_host(fdt: &mut FdtWriter, msi: bool, mmio64: bool) -> Result<(), FdtError> {
    // PCI 地址第一个 cell 的高位：地址空间类型。
    const SPACE_IO: u32 = 0x0100_0000;
    const SPACE_MEM32: u32 = 0x0200_0000;
    /// 64 位内存、可预取。
    const SPACE_MEM64_PREFETCH: u32 = 0x4300_0000;
    let cells = |v: u64| [(v >> 32) as u32, v as u32];

    let node = fdt.begin_node(&format!("pcie@{:x}", layout::PCI_ECAM_BASE))?;
    fdt.property_string("compatible", "pci-host-ecam-generic")?;
    fdt.property_string("device_type", "pci")?;
    fdt.property_u32("#address-cells", 3)?;
    fdt.property_u32("#size-cells", 2)?;
    fdt.property_u32("#interrupt-cells", 1)?;
    fdt.property_u32("linux,pci-domain", 0)?;
    fdt.property_array_u32("bus-range", &[0, 0])?;
    fdt.property_array_u64("reg", &[layout::PCI_ECAM_BASE, layout::PCI_ECAM_SIZE])?;
    fdt.property_null("dma-coherent")?;

    // 每项：PCI 地址（3 cell）、CPU 地址（2）、大小（2）。内存窗口里 PCI 地址和 CPU 地址相同。
    let mut ranges = Vec::new();
    let mut windows = vec![
        (SPACE_IO, 0, layout::PCI_PIO_BASE, layout::PCI_PIO_SIZE),
        (SPACE_MEM32, layout::PCI_MMIO_BASE, layout::PCI_MMIO_BASE, layout::PCI_MMIO_SIZE),
    ];
    if mmio64 {
        windows.push((SPACE_MEM64_PREFETCH, layout::PCI_MMIO64_BASE, layout::PCI_MMIO64_BASE, layout::PCI_MMIO64_SIZE));
    }
    for (space, pci_addr, cpu_addr, size) in windows {
        ranges.push(space);
        ranges.extend(cells(pci_addr));
        ranges.extend(cells(cpu_addr));
        ranges.extend(cells(size));
    }
    fdt.property_array_u32("ranges", &ranges)?;

    // 中断路由看槽位号和引脚号，每个槽位的 INTA 有自己的一条线，和主桥里的接线规则同源。
    let period = pci::INTX_LINES as u8;
    fdt.property_array_u32("interrupt-map-mask", &[(period as u32 - 1) << 11, 0, 0, 7])?;
    let mut map = Vec::new();
    for slot in 0..period {
        for pin in 0..4u8 {
            let spi = layout::PCI_FIRST_SPI + pci::intx_line(slot, pin) as u32;
            // 子地址（设备号在 bit 11 起）、引脚（1 = INTA）、父控制器、父地址（GIC 是 2 cell）、父中断描述。
            map.extend([(slot as u32) << 11, 0, 0, pin as u32 + 1]);
            map.extend([GIC_PHANDLE, 0, 0, GIC_SPI, spi, IRQ_TYPE_LEVEL_HIGH]);
        }
    }
    fdt.property_array_u32("interrupt-map", &map)?;
    if msi {
        fdt.property_u32("msi-parent", V2M_PHANDLE)?;
    }
    fdt.end_node(node)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(pci: bool) -> Vec<u8> {
        let gic = GicInfo {
            dist_base: layout::GIC_DIST_BASE,
            dist_size: 0x10000,
            redist_base: layout::GIC_REDIST_BASE,
            redist_size_per_cpu: 0x20000,
            redist_region_size: 0x200_0000,
            spi_base: 32,
            spi_count: 988,
        };
        build(&FdtConfig {
            cpus: 4,
            ram_base: layout::RAM_BASE,
            ram_size: 1 << 30,
            cmdline: "console=ttyAMA0",
            initrd: Some((0x4800_0000, 0x4900_0000)),
            gic,
            virtio: &[VirtioSlot { base: layout::VIRTIO_BASE, spi: 16 }],
            pci,
            pci_mmio64: pci,
            msi: pci.then_some(MsiFrame { base: layout::GIC_V2M_BASE, size: 0x1000, first_intid: 160, count: 128 }),
            rng_seed: [7; 32],
            kaslr_seed: 42,
        })
        .unwrap()
    }

    /// 大端 u32 序列在设备树里的字节形式，用来在生成结果里找属性值。
    fn be(cells: &[u32]) -> Vec<u8> {
        cells.iter().flat_map(|c| c.to_be_bytes()).collect()
    }

    fn contains(blob: &[u8], needle: &[u8]) -> bool {
        blob.windows(needle.len()).any(|w| w == needle)
    }

    #[test]
    fn builds_a_valid_blob() {
        let blob = sample(false);
        // FDT 魔数 0xd00dfeed，大端。
        assert_eq!(&blob[..4], &[0xd0, 0x0d, 0xfe, 0xed]);
        let text = String::from_utf8_lossy(&blob);
        for needle in ["arm,gic-v3", "arm,pl011", "virtio,mmio", "console=ttyAMA0", "cpu@3", "arm,psci-1.0"] {
            assert!(text.contains(needle), "设备树里缺少 {needle}");
        }
        assert!(!text.contains("pci-host-ecam-generic"), "没有 PCI 设备时不应出现主桥");
        assert!(!text.contains("gic-v2m-frame"));
        assert!(blob.len() < 2 << 20, "arm64 要求设备树不超过 2MB");
    }

    #[test]
    fn describes_the_pci_host_like_qemu_virt() {
        let blob = sample(true);
        let text = String::from_utf8_lossy(&blob);
        // 安卓的 boot_devices 和 sepolicy 认的就是这个节点名。
        for needle in ["pcie@3f000000", "pci-host-ecam-generic", "interrupt-map-mask", "bus-range"] {
            assert!(text.contains(needle), "设备树里缺少 {needle}");
        }
        // 32 位内存窗口：PCI 地址和 CPU 地址都是 0x1000_0000。
        assert!(contains(&blob, &be(&[0x0200_0000, 0, 0x1000_0000, 0, 0x1000_0000, 0, 0x2eff_0000])));
        assert!(contains(&blob, &be(&[0x4300_0000, 0x8, 0, 0x8, 0, 0x8, 0])), "64 位可预取窗口：32 GiB 起、32 GiB 长");
        // 端口窗口紧跟在内存窗口后面。
        assert!(contains(&blob, &be(&[0x0100_0000, 0, 0, 0, 0x3eff_0000, 0, 0x1_0000])));
        // 每个槽位的 INTA 独占一条线：1 号槽是 SPI 97，2 号槽是 SPI 98；掩码保留完整的槽位号。
        assert!(contains(&blob, &be(&[1 << 11, 0, 0, 1, GIC_PHANDLE, 0, 0, GIC_SPI, 97, IRQ_TYPE_LEVEL_HIGH])));
        assert!(contains(&blob, &be(&[2 << 11, 0, 0, 1, GIC_PHANDLE, 0, 0, GIC_SPI, 98, IRQ_TYPE_LEVEL_HIGH])));
        assert!(contains(&blob, &be(&[31 << 11, 0, 0, 7])));
        // MSI：GIC 节点下挂一个 GICv2m 帧，主桥的 MSI 交给它。
        for needle in ["v2m@8020000", "arm,gic-v2m-frame", "msi-controller", "arm,msi-base-spi", "msi-parent"] {
            assert!(text.contains(needle), "设备树里缺少 {needle}");
        }
        assert!(contains(&blob, &be(&[0, 0x0802_0000, 0, 0x1000])));
    }
}
