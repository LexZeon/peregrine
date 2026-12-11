//! 定时采样各个 vCPU 正在执行的地址：看客户机的时间花在哪，不需要客户机配合。
//!
//! 采样线程每隔一段时间给每个 vCPU 置一个「要采样」标志并把它踢出客户机；vCPU 线程在
//! 被踢出（`Canceled`）时读 PC 和 PSTATE 记一笔，再回到客户机。客户机空闲（WFI）时也一样，
//! 采到的就是空闲循环里的地址。采样结束后写成一个二进制文件，`peregrine pc-report`
//! 用同一次开机的 `/proc/kallsyms` 把地址对到函数名。
//!
//! 文件格式：8 字节文件头 `PGPCS\0\0\1`，之后每个样本 16 字节（小端）：
//! 距开机的微秒数 u32、vCPU 编号 u8、异常级别 u8（0 用户态，1 内核）、2 字节空、PC u64。
//!
//! 到下一拍时上一拍的请求还没被取走，说明这个 vCPU 没回应：这时记一个特殊样本，异常级别字段是
//! [`STUCK_IN_GUEST`]（还在 hypervisor 的运行调用里没出来，PC 字段放已经进去了多少微秒）或
//! [`STUCK_IN_VMM`]（在 VMM 里处理一次陷出，PC 字段放那次陷出的 MMIO 地址，不是 MMIO 时为 0）。
//! 客户机里所有核都在等一把锁、持锁的核却没有样本时，靠它看出持锁的核卡在哪一边。

// 采样只接在 aarch64 的机器模型上；文件格式（parse）各平台都用得到。
#![cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]

use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const MAGIC: [u8; 8] = *b"PGPCS\0\0\x01";
pub const SAMPLE_SIZE: usize = 16;
/// 样本的异常级别字段：vCPU 还在 hypervisor 里没回来（见模块说明）。
pub const STUCK_IN_GUEST: u8 = 4;
/// 样本的异常级别字段：vCPU 在 VMM 里处理陷出（见模块说明）。
pub const STUCK_IN_VMM: u8 = 5;

/// 采样设置。
#[derive(Clone, Debug)]
pub struct PcSampleConfig {
    /// 每个 vCPU 多久采一次。
    pub interval: Duration,
    /// 从开机算起采多久；到点后写文件、不再采样。
    pub duration: Duration,
    /// 结果写到哪里。
    pub out: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    pub t_us: u32,
    pub vcpu: u8,
    pub el: u8,
    pub pc: u64,
}

impl Sample {
    pub fn encode(&self) -> [u8; SAMPLE_SIZE] {
        let mut b = [0u8; SAMPLE_SIZE];
        b[0..4].copy_from_slice(&self.t_us.to_le_bytes());
        b[4] = self.vcpu;
        b[5] = self.el;
        b[8..16].copy_from_slice(&self.pc.to_le_bytes());
        b
    }

    pub fn decode(b: &[u8]) -> Sample {
        Sample {
            t_us: u32::from_le_bytes(b[0..4].try_into().unwrap()),
            vcpu: b[4],
            el: b[5],
            pc: u64::from_le_bytes(b[8..16].try_into().unwrap()),
        }
    }
}

/// 解析采样文件。
pub fn parse(data: &[u8]) -> Option<Vec<Sample>> {
    let body = data.strip_prefix(&MAGIC[..])?;
    if body.len() % SAMPLE_SIZE != 0 {
        return None;
    }
    Some(body.chunks_exact(SAMPLE_SIZE).map(Sample::decode).collect())
}

pub(crate) struct PcSampler {
    pub(crate) config: PcSampleConfig,
    started: Instant,
    pending: Vec<AtomicBool>,
    /// 每个 vCPU 现在在哪：最高位 1 表示在 VMM 里（低位是那次陷出的 MMIO 地址），
    /// 0 表示在 hypervisor 的运行调用里（低位是进去的时刻，微秒）。
    whereabouts: Vec<AtomicU64>,
    samples: Mutex<Vec<Sample>>,
}

const IN_VMM: u64 = 1 << 63;
/// 还没进过客户机（从核在等 CPU_ON）：没回应时记成「还没启动」（PC 为 0），不算卡住。
const NOT_STARTED: u64 = u64::MAX;

impl PcSampler {
    pub(crate) fn new(config: PcSampleConfig, vcpus: usize) -> PcSampler {
        PcSampler {
            config,
            started: Instant::now(),
            pending: (0..vcpus).map(|_| AtomicBool::new(false)).collect(),
            whereabouts: (0..vcpus).map(|_| AtomicU64::new(NOT_STARTED)).collect(),
            samples: Mutex::new(Vec::new()),
        }
    }

    /// 采样线程：给 `index` 号 vCPU 置标志（随后由调用方把它踢出客户机）。上一拍的请求还没被取走的话，
    /// 先记一个「没回应」样本。
    pub(crate) fn request(&self, index: usize) {
        if self.pending[index].swap(true, Ordering::Relaxed) {
            let now = self.now_us();
            let at = self.whereabouts[index].load(Ordering::Relaxed);
            let (el, pc) = if at == NOT_STARTED {
                (1, 0)
            } else if at & IN_VMM != 0 {
                (STUCK_IN_VMM, at & !IN_VMM)
            } else {
                (STUCK_IN_GUEST, (now as u64).saturating_sub(at))
            };
            self.samples.lock().unwrap().push(Sample { t_us: now, vcpu: index as u8, el, pc });
        }
    }

    /// vCPU 线程：马上要进 hypervisor 运行客户机。
    #[inline]
    pub(crate) fn entering_guest(&self, index: u32) {
        self.whereabouts[index as usize].store(self.now_us() as u64, Ordering::Relaxed);
    }

    /// vCPU 线程：从 hypervisor 出来了，要处理一次退出（`mmio` 是 MMIO 地址，别的退出给 0）。
    #[inline]
    pub(crate) fn left_guest(&self, index: u32, mmio: u64) {
        self.whereabouts[index as usize].store(IN_VMM | mmio, Ordering::Relaxed);
    }

    fn now_us(&self) -> u32 {
        self.started.elapsed().as_micros().min(u32::MAX as u128) as u32
    }

    /// 开机后多久了。
    pub(crate) fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    /// vCPU 线程被踢出时调用：有采样请求就读 PC 和 PSTATE 记一笔。
    pub(crate) fn take(&self, index: u32, read: impl FnOnce() -> Option<(u64, u64)>) {
        if !self.pending[index as usize].swap(false, Ordering::Relaxed) {
            return;
        }
        let Some((pc, pstate)) = read() else { return };
        let sample = Sample {
            t_us: self.now_us(),
            vcpu: index as u8,
            el: ((pstate >> 2) & 3) as u8,
            pc,
        };
        self.samples.lock().unwrap().push(sample);
    }

    /// 把采到的样本写进文件，返回样本数。
    pub(crate) fn write(&self) -> std::io::Result<usize> {
        let samples = std::mem::take(&mut *self.samples.lock().unwrap());
        let mut out = Vec::with_capacity(MAGIC.len() + samples.len() * SAMPLE_SIZE);
        out.extend_from_slice(&MAGIC);
        for s in &samples {
            out.extend_from_slice(&s.encode());
        }
        // 先写临时文件再改名：读的一方（pc-report）只会看到完整的文件。
        let tmp = self.config.out.with_extension("tmp");
        std::fs::File::create(&tmp)?.write_all(&out)?;
        std::fs::rename(&tmp, &self.config.out)?;
        Ok(samples.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_round_trip_through_the_file_format() {
        let samples = [
            Sample { t_us: 1, vcpu: 0, el: 1, pc: 0xffff_ffc0_0801_0000 },
            Sample { t_us: 4_000_000, vcpu: 7, el: 0, pc: 0x7f12_3456 },
        ];
        let mut data = MAGIC.to_vec();
        for s in &samples {
            data.extend_from_slice(&s.encode());
        }
        assert_eq!(parse(&data).unwrap(), samples);
        assert!(parse(&data[1..]).is_none());
        assert!(parse(&data[..data.len() - 1]).is_none());
    }

    #[test]
    fn only_requested_vcpus_are_sampled() {
        let sampler = PcSampler::new(
            PcSampleConfig { interval: Duration::from_millis(1), duration: Duration::from_secs(1), out: PathBuf::new() },
            2,
        );
        sampler.take(0, || Some((0x1000, 0b0101)));
        sampler.request(1);
        sampler.take(0, || Some((0x2000, 0b0101)));
        sampler.take(1, || Some((0x3000, 0b0000)));
        sampler.take(1, || Some((0x4000, 0b0000)));
        let samples = sampler.samples.lock().unwrap();
        assert_eq!(samples.len(), 1);
        assert_eq!((samples[0].vcpu, samples[0].el, samples[0].pc), (1, 0, 0x3000));
    }

    #[test]
    fn a_request_still_pending_at_the_next_tick_is_recorded_as_stuck() {
        let sampler = PcSampler::new(
            PcSampleConfig { interval: Duration::from_millis(1), duration: Duration::from_secs(1), out: PathBuf::new() },
            2,
        );
        // vCPU 0 在 VMM 里处理一次 MMIO，vCPU 1 在客户机里；两个都没回应第一拍。
        sampler.left_guest(0, 0x1000_3000);
        sampler.entering_guest(1);
        sampler.request(0);
        sampler.request(1);
        sampler.request(0);
        sampler.request(1);
        let samples = sampler.samples.lock().unwrap();
        assert_eq!(samples.len(), 2);
        assert_eq!((samples[0].vcpu, samples[0].el, samples[0].pc), (0, STUCK_IN_VMM, 0x1000_3000));
        assert_eq!((samples[1].vcpu, samples[1].el), (1, STUCK_IN_GUEST));
    }
}
