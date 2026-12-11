//! 设备到中断控制器的连线。

use std::sync::Arc;

/// 能接收中断线电平变化的东西（真实环境下是虚拟化后端里的中断控制器）。
pub trait IrqSink: Send + Sync {
    fn set_level(&self, intid: u32, level: bool);

    /// 给一条配成边沿触发的中断线送一个沿（MSI 落到 SPI 上就是这样）。
    fn trigger_edge(&self, intid: u32) {
        self.set_level(intid, true);
        self.set_level(intid, false);
    }
}

// x86 的中断走 IOAPIC / MSI，不是「拉一条 SPI 线」，那边的机器模型有自己的实现。
#[cfg(target_arch = "aarch64")]
impl IrqSink for peregrine_hv::Vm {
    #[inline]
    fn set_level(&self, intid: u32, level: bool) {
        if let Err(e) = self.set_spi(intid, level) {
            log::error!("设置中断 {intid} 电平失败: {e}");
        }
    }

    #[inline]
    fn trigger_edge(&self, intid: u32) {
        if let Err(e) = self.trigger_edge_spi(intid) {
            log::error!("触发中断 {intid} 失败: {e}");
        }
    }
}

/// 一条电平触发的中断线。
#[derive(Clone)]
pub struct IrqLine {
    sink: Arc<dyn IrqSink>,
    intid: u32,
}

impl IrqLine {
    pub fn new(sink: Arc<dyn IrqSink>, intid: u32) -> IrqLine {
        IrqLine { sink, intid }
    }

    pub fn intid(&self) -> u32 {
        self.intid
    }

    #[inline]
    pub fn set(&self, level: bool) {
        self.sink.set_level(self.intid, level);
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::sync::Mutex;

    /// 测试用：记录每次电平变化。
    #[derive(Default)]
    pub struct RecordingSink(pub Mutex<Vec<(u32, bool)>>);

    impl IrqSink for RecordingSink {
        fn set_level(&self, intid: u32, level: bool) {
            self.0.lock().unwrap().push((intid, level));
        }
    }

    impl RecordingSink {
        pub fn line(self: &Arc<Self>, intid: u32) -> IrqLine {
            IrqLine::new(self.clone(), intid)
        }

        pub fn level(&self, intid: u32) -> bool {
            self.0.lock().unwrap().iter().rev().find(|(i, _)| *i == intid).map(|(_, l)| *l).unwrap_or(false)
        }
    }
}
