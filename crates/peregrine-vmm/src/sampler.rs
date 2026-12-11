//! 定时采样各个 vCPU 正在执行的地址：看客户机的时间花在哪，不需要客户机配合。
//!
//! 采样线程每隔一段时间给每个 vCPU 置一个「要采样」标志并把它踢出客户机；vCPU 线程在
//! 被踢出（`Canceled`）时读 PC 和 PSTATE 记一笔，再回到客户机。客户机空闲（WFI）时也一样，
//! 采到的就是空闲循环里的地址。采样结束后写成一个二进制文件，`peregrine pc-report`
//! 用同一次开机的 `/proc/kallsyms` 把地址对到函数名。
//!
//! 文件格式：8 字节文件头 `PGPCS\0\0\1`，之后每个样本 16 字节（小端）：
//! 距开机的微秒数 u32、vCPU 编号 u8、异常级别 u8（0 用户态，1 内核）、2 字节空、PC u64。

// 采样只接在 aarch64 的机器模型上；文件格式（parse）各平台都用得到。
#![cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]

use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const MAGIC: [u8; 8] = *b"PGPCS\0\0\x01";
pub const SAMPLE_SIZE: usize = 16;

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
    samples: Mutex<Vec<Sample>>,
}

impl PcSampler {
    pub(crate) fn new(config: PcSampleConfig, vcpus: usize) -> PcSampler {
        PcSampler {
            config,
            started: Instant::now(),
            pending: (0..vcpus).map(|_| AtomicBool::new(false)).collect(),
            samples: Mutex::new(Vec::new()),
        }
    }

    /// 采样线程：给 `index` 号 vCPU 置标志（随后由调用方把它踢出客户机）。
    pub(crate) fn request(&self, index: usize) {
        self.pending[index].store(true, Ordering::Relaxed);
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
            t_us: self.started.elapsed().as_micros().min(u32::MAX as u128) as u32,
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
}
