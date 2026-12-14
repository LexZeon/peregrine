//! 把安卓的声音放到电脑上：虚拟声卡（`peregrine_vmm::virtio::snd`）的主机那一头。
//!
//! 出声经 cpal：macOS 上是 CoreAudio 的默认输出，Windows 上是 WASAPI 共享模式。系统里换了输出设备（插耳机、
//! 连蓝牙、在控制中心里切）时关掉重新打开，按新设备的格式开（见 [`Player::broken`]）。
//! 电脑设备的采样率和安卓的不一样时（比如 44100 对 48000）在放音回调里线性插值换过去。
//!
//! 放音回调跑在系统的实时音频线程上，里面不加锁等待、不分配内存：数据从无锁的环里取，
//! 换环时只 `try_lock` 一下。打开、关闭、出错后重开这些慢事都在单独的 `peregrine-audio` 线程里做。
//! 安卓停止放音 15 秒后关掉输出设备，不让它一直开着耗电。

use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use peregrine_vmm::virtio::snd::{AudioOut, PcmRing};

/// 安卓的声音往哪去。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum AudioMode {
    /// 没有声卡：安卓的音频服务把声音直接丢掉（命令行的默认，给 agent 用时不出声）。
    #[default]
    Off,
    /// 电脑的默认输出设备（播放器的默认）。
    Speaker,
    /// 有声卡，但不出声，只按真实时间消耗（安卓里一切照常，适合测试）。
    Silent,
    /// 写成 WAV 文件（16 位立体声，采样率跟安卓），也按真实时间消耗。录应用的声音、自动化检查用。
    Wav(PathBuf),
}

impl AudioMode {
    /// 解析 `off`、`speaker`、`silent`、`wav:<文件>`。
    pub fn parse(text: &str) -> Result<AudioMode, String> {
        match text {
            "off" => Ok(AudioMode::Off),
            "speaker" | "on" => Ok(AudioMode::Speaker),
            "silent" => Ok(AudioMode::Silent),
            _ => match text.strip_prefix("wav:") {
                Some(path) if !path.is_empty() => Ok(AudioMode::Wav(path.into())),
                _ => Err(format!("声音的去向只能是 off、speaker、silent 或 wav:<文件>，不认识「{text}」")),
            },
        }
    }

    /// 环境变量 `PEREGRINE_AUDIO_OUT`（取值同 [`AudioMode::parse`]）优先于程序里给的。
    pub fn with_env_override(self) -> AudioMode {
        match std::env::var("PEREGRINE_AUDIO_OUT") {
            Ok(text) => AudioMode::parse(&text).unwrap_or_else(|e| {
                log::warn!("PEREGRINE_AUDIO_OUT：{e}，照原来的设置");
                self
            }),
            Err(_) => self,
        }
    }

    /// 给 `info` 看的名字。
    pub fn name(&self) -> &'static str {
        match self {
            AudioMode::Off => "off",
            AudioMode::Speaker => "speaker",
            AudioMode::Silent => "silent",
            AudioMode::Wav(_) => "wav",
        }
    }
}

/// 起一个主机放音出口。`mode` 不能是 [`AudioMode::Off`]（那时根本不插声卡）。
pub fn output(mode: AudioMode) -> std::io::Result<Box<dyn AudioOut>> {
    let (tx, rx) = mpsc::channel();
    let feedback = tx.clone();
    let thread = std::thread::Builder::new().name("peregrine-audio".into()).spawn(move || {
        let mut player = Player::new(mode, feedback);
        loop {
            match rx.recv_timeout(player.timeout()) {
                Ok(Cmd::Play(ring)) => player.play(ring),
                Ok(Cmd::Pause) => player.pause(),
                Ok(Cmd::Broken(error)) => player.broken(error),
                Ok(Cmd::Quit) | Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {}
            }
            player.tick();
        }
        player.pause();
    })?;
    Ok(Box::new(HostOut { tx, thread: Some(thread) }))
}

enum Cmd {
    Play(Arc<PcmRing>),
    Pause,
    /// 放音回调报的错。
    Broken(cpal::Error),
    Quit,
}

struct HostOut {
    tx: Sender<Cmd>,
    thread: Option<JoinHandle<()>>,
}

impl AudioOut for HostOut {
    fn play(&mut self, ring: Arc<PcmRing>) {
        let _ = self.tx.send(Cmd::Play(ring));
    }

    fn pause(&mut self) {
        let _ = self.tx.send(Cmd::Pause);
    }
}

impl Drop for HostOut {
    fn drop(&mut self) {
        let _ = self.tx.send(Cmd::Quit);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// 不出声时多久按时间消耗一次。
const CLOCK_TICK: Duration = Duration::from_millis(10);
/// 安卓停止放音多久以后关掉输出设备。
const IDLE_CLOSE: Duration = Duration::from_secs(15);
/// 打不开输出设备时多久再试一次。
const RETRY: Duration = Duration::from_secs(2);
/// 换了输出设备后等多久再打开：蓝牙耳机刚变成默认设备时还没准备好，马上开可能开不了或者没声音。
const SWITCH_SETTLE: Duration = Duration::from_millis(500);

/// `peregrine-audio` 线程的状态。
struct Player {
    mode: AudioMode,
    feedback: Sender<Cmd>,
    /// 放音回调从这里拿当前的环；`None` 时放静音。
    shared: Arc<Mutex<Option<Arc<PcmRing>>>>,
    /// 放音中途断了（环里没数据）又接上的次数，也就是听得见的断续。
    underruns: Arc<AtomicU64>,
    playing: Option<Arc<PcmRing>>,
    stream: Option<cpal::Stream>,
    /// 打不开设备、出声设备坏了、或者本来就不出声时，按真实时间消耗：上次消耗的时刻和不足一帧的零头。
    clock: Option<(Instant, f64)>,
    retry_at: Instant,
    /// 已经报过一次打不开的原因（之后重试失败不再刷日志）。
    complained: bool,
    idle_since: Option<Instant>,
    started: Option<(Instant, u64)>,
    wav: Option<Wav>,
    scratch: Vec<[f32; 2]>,
}

impl Player {
    fn new(mode: AudioMode, feedback: Sender<Cmd>) -> Player {
        Player {
            mode,
            feedback,
            shared: Arc::new(Mutex::new(None)),
            underruns: Arc::new(AtomicU64::new(0)),
            playing: None,
            stream: None,
            clock: None,
            retry_at: Instant::now(),
            complained: false,
            idle_since: None,
            started: None,
            wav: None,
            scratch: Vec::new(),
        }
    }

    fn timeout(&self) -> Duration {
        if self.playing.is_some() && self.stream.is_none() {
            CLOCK_TICK
        } else {
            Duration::from_millis(500)
        }
    }

    fn play(&mut self, ring: Arc<PcmRing>) {
        self.idle_since = None;
        self.started = Some((Instant::now(), self.underruns.load(Ordering::Relaxed)));
        if let AudioMode::Wav(path) = &self.mode {
            if self.wav.as_ref().is_some_and(|w| w.rate != ring.rate()) {
                log::warn!("安卓换了采样率（{} Hz），WAV 文件里这之后的声音快慢会不对", ring.rate());
            }
            if self.wav.is_none() {
                match Wav::create(path, ring.rate()) {
                    Ok(wav) => self.wav = Some(wav),
                    Err(e) => log::error!("创建 {} 失败：{e}", path.display()),
                }
            }
        }
        if self.mode == AudioMode::Speaker && self.stream.is_none() {
            self.open();
        }
        *self.shared.lock().unwrap() = Some(ring.clone());
        self.playing = Some(ring);
        self.clock = None;
    }

    fn pause(&mut self) {
        *self.shared.lock().unwrap() = None;
        if let (Some(ring), Some((since, underruns))) = (self.playing.take(), self.started.take()) {
            let underruns = self.underruns.load(Ordering::Relaxed) - underruns;
            // 欠载就是听得见的断续、爆音，用户说「声音卡」时要从日志里看到这个。
            let level = if underruns > 0 { log::Level::Info } else { log::Level::Debug };
            log::log!(
                level,
                "声音：放了 {:.1} 秒（{} Hz），欠载 {underruns} 次",
                since.elapsed().as_secs_f64(),
                ring.rate()
            );
        }
        self.clock = None;
        self.idle_since = Some(Instant::now());
        if let Some(wav) = &mut self.wav {
            if let Err(e) = wav.finish() {
                log::error!("写 WAV 文件失败：{e}");
            }
        }
    }

    fn broken(&mut self, error: cpal::Error) {
        match error.kind() {
            // macOS 上换了默认输出设备。cpal 让 CoreAudio 的默认输出单元自己跟过去，但实测不可靠：AirPods →
            // Mac 扬声器 → AirPods 切一圈之后就没声音了，日志里也看不出来（2026-12-13）。像设备失效一样关掉重开。
            cpal::ErrorKind::DeviceChanged => {
                log::info!("声音输出换了设备，重新打开");
                self.stream = None;
                self.retry_at = Instant::now() + SWITCH_SETTLE;
                self.complained = false;
            }
            cpal::ErrorKind::StreamInvalidated | cpal::ErrorKind::DeviceNotAvailable => {
                log::info!("声音输出设备变了（{error}），重新打开");
                self.stream = None;
                self.retry_at = Instant::now();
            }
            _ => log::warn!("声音输出出错：{error}"),
        }
    }

    fn tick(&mut self) {
        let now = Instant::now();
        if self.playing.is_none() {
            // 停了一会儿就关掉设备（CoreAudio 开着输出流时声卡和放音线程一直在转）。
            if self.stream.is_some() && self.idle_since.is_some_and(|t| now - t >= IDLE_CLOSE) {
                self.stream = None;
                log::debug!("声音：安卓停止放音 {} 秒，关掉输出设备", IDLE_CLOSE.as_secs());
            }
            return;
        }
        if self.mode == AudioMode::Speaker && self.stream.is_none() && now >= self.retry_at {
            self.open();
        }
        if self.stream.is_none() {
            self.consume_by_clock(now);
        }
    }

    fn open(&mut self) {
        match open_speaker(self.shared.clone(), self.underruns.clone(), self.feedback.clone()) {
            Ok((stream, description)) => {
                log::info!("声音输出：{description}");
                self.stream = Some(stream);
                self.complained = false;
                self.clock = None;
            }
            Err(e) => {
                if !std::mem::replace(&mut self.complained, true) {
                    log::warn!("{e}；先不出声（安卓里照常），每 {} 秒重试一次", RETRY.as_secs());
                }
                self.retry_at = Instant::now() + RETRY;
            }
        }
    }

    /// 没有设备在取的时候替它按真实时间取，安卓里的声音时钟才不会停住。
    fn consume_by_clock(&mut self, now: Instant) {
        let Some(ring) = &self.playing else { return };
        let Some((last, carry)) = self.clock else {
            self.clock = Some((now, 0.0));
            return;
        };
        let due = (now - last).as_secs_f64() * ring.rate() as f64 + carry;
        let frames = due as usize;
        self.clock = Some((now, due - frames as f64));
        match &mut self.wav {
            Some(wav) => {
                self.scratch.resize(frames, [0.0; 2]);
                let n = ring.pop(&mut self.scratch);
                // 欠载的部分补静音，WAV 里的时间和真实时间对得上。
                self.scratch[n..].fill([0.0; 2]);
                if let Err(e) = wav.write(&self.scratch) {
                    log::error!("写 WAV 文件失败：{e}");
                    self.wav = None;
                }
            }
            None => {
                ring.skip(frames);
            }
        }
    }
}

/// 打开电脑的默认输出设备。返回流和一句说明（设备名、格式）。
fn open_speaker(
    shared: Arc<Mutex<Option<Arc<PcmRing>>>>,
    underruns: Arc<AtomicU64>,
    feedback: Sender<Cmd>,
) -> Result<(cpal::Stream, String), String> {
    let host = cpal::default_host();
    let device = host.default_output_device().ok_or("这台电脑没有声音输出设备")?;
    let name = device.description().map(|d| d.name().to_string()).unwrap_or_else(|_| "默认输出设备".into());
    let supported = device.default_output_config().map_err(|e| format!("读不到「{name}」的格式：{e}"))?;
    let config = supported.config();
    let feed =
        Feed { shared, underruns, ring: None, resampler: Resampler::new(48000, config.sample_rate), starved: false };
    let stream = match supported.sample_format() {
        cpal::SampleFormat::F32 => build::<f32>(&device, &config, feed, feedback),
        cpal::SampleFormat::I16 => build::<i16>(&device, &config, feed, feedback),
        cpal::SampleFormat::I32 => build::<i32>(&device, &config, feed, feedback),
        cpal::SampleFormat::U16 => build::<u16>(&device, &config, feed, feedback),
        other => return Err(format!("「{name}」用的采样格式（{other}）还不支持")),
    }
    .map_err(|e| format!("打开「{name}」失败：{e}"))?;
    stream.play().map_err(|e| format!("「{name}」开始放音失败：{e}"))?;
    Ok((
        stream,
        format!("{name}（{} Hz、{} 声道、{}）", config.sample_rate, config.channels, supported.sample_format()),
    ))
}

fn build<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    mut feed: Feed,
    feedback: Sender<Cmd>,
) -> Result<cpal::Stream, cpal::Error>
where
    T: cpal::SizedSample + cpal::FromSample<f32>,
{
    let channels = config.channels as usize;
    let host_rate = config.sample_rate;
    device.build_output_stream::<T, _, _>(
        *config,
        move |data: &mut [T], _| {
            feed.sync(host_rate);
            let mut chunk = [[0.0f32; 2]; 256];
            for out in data.chunks_mut(channels * chunk.len()) {
                let frames = &mut chunk[..out.len() / channels];
                feed.fill(frames);
                for (frame, sample) in out.chunks_exact_mut(channels).zip(frames.iter()) {
                    write_frame(frame, *sample);
                }
            }
        },
        move |error| {
            let _ = feedback.send(Cmd::Broken(error));
        },
        None,
    )
}

/// 把一帧立体声写进设备的一帧（设备是单声道就混成一路，多于两路的其余声道放静音）。
fn write_frame<T: cpal::Sample + cpal::FromSample<f32>>(frame: &mut [T], [left, right]: [f32; 2]) {
    match frame {
        [mono] => *mono = T::from_sample((left + right) * 0.5),
        [l, r, rest @ ..] => {
            *l = T::from_sample(left);
            *r = T::from_sample(right);
            for x in rest {
                *x = T::from_sample(0.0);
            }
        }
        [] => {}
    }
}

/// 放音回调里的状态：当前在放哪个环，以及改采样率的插值器。
struct Feed {
    shared: Arc<Mutex<Option<Arc<PcmRing>>>>,
    underruns: Arc<AtomicU64>,
    ring: Option<Arc<PcmRing>>,
    resampler: Resampler,
    /// 上一次回调时环里的数据不够。
    starved: bool,
}

impl Feed {
    /// 看看要不要换环。拿不到锁（`peregrine-audio` 线程正在换）就先照旧，下一次回调再看。
    fn sync(&mut self, host_rate: u32) {
        let Ok(slot) = self.shared.try_lock() else { return };
        let same = match (&*slot, &self.ring) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        if !same {
            self.ring = slot.clone();
            self.starved = false;
            if let Some(ring) = &self.ring {
                self.resampler = Resampler::new(ring.rate(), host_rate);
            }
        }
    }

    fn fill(&mut self, out: &mut [[f32; 2]]) {
        match &self.ring {
            Some(ring) => {
                let full = self.resampler.fill(ring, out);
                // 断了又接上才算一次：一段声音放完以后环一直是空的，那是正常结束。
                if full && self.starved {
                    self.underruns.fetch_add(1, Ordering::Relaxed);
                }
                self.starved = !full;
            }
            None => out.fill([0.0; 2]),
        }
    }
}

/// 线性插值改采样率。采样率相同时直接拷贝。
struct Resampler {
    /// 每输出一帧，在源里前进多少帧。
    step: f64,
    /// 当前输出位置在 `a`、`b` 两个源帧之间的什么地方（0 到 1）。
    pos: f64,
    a: [f32; 2],
    b: [f32; 2],
    /// 从环里成批取出、还没用掉的源帧。
    buf: [[f32; 2]; 64],
    len: usize,
    at: usize,
}

impl Resampler {
    fn new(from: u32, to: u32) -> Resampler {
        Resampler {
            step: from as f64 / to.max(1) as f64,
            pos: 1.0,
            a: [0.0; 2],
            b: [0.0; 2],
            buf: [[0.0; 2]; 64],
            len: 0,
            at: 0,
        }
    }

    /// 填满 `out`。环里数据不够时剩下的补静音，返回假。
    fn fill(&mut self, ring: &PcmRing, out: &mut [[f32; 2]]) -> bool {
        if self.step == 1.0 {
            let n = ring.pop(out);
            out[n..].fill([0.0; 2]);
            return n == out.len();
        }
        for i in 0..out.len() {
            while self.pos >= 1.0 {
                let Some(next) = self.next(ring) else {
                    out[i..].fill([0.0; 2]);
                    return false;
                };
                self.a = self.b;
                self.b = next;
                self.pos -= 1.0;
            }
            let t = self.pos as f32;
            out[i] = [self.a[0] + (self.b[0] - self.a[0]) * t, self.a[1] + (self.b[1] - self.a[1]) * t];
            self.pos += self.step;
        }
        true
    }

    fn next(&mut self, ring: &PcmRing) -> Option<[f32; 2]> {
        if self.at == self.len {
            self.len = ring.pop(&mut self.buf);
            self.at = 0;
            if self.len == 0 {
                return None;
            }
        }
        self.at += 1;
        Some(self.buf[self.at - 1])
    }
}

/// 16 位立体声 WAV。每次安卓停止放音时把文件头里的长度补对，中途被杀掉也是一个能打开的文件。
struct Wav {
    file: BufWriter<File>,
    rate: u32,
    frames: u64,
}

impl Wav {
    fn create(path: &std::path::Path, rate: u32) -> std::io::Result<Wav> {
        let mut wav = Wav { file: BufWriter::new(File::create(path)?), rate, frames: 0 };
        wav.header()?;
        Ok(wav)
    }

    fn header(&mut self) -> std::io::Result<()> {
        let data = (self.frames * 4).min(u32::MAX as u64 - 36) as u32;
        let f = &mut self.file;
        f.write_all(b"RIFF")?;
        f.write_all(&(36 + data).to_le_bytes())?;
        f.write_all(b"WAVEfmt ")?;
        f.write_all(&16u32.to_le_bytes())?;
        f.write_all(&1u16.to_le_bytes())?; // PCM
        f.write_all(&2u16.to_le_bytes())?;
        f.write_all(&self.rate.to_le_bytes())?;
        f.write_all(&(self.rate * 4).to_le_bytes())?;
        f.write_all(&4u16.to_le_bytes())?;
        f.write_all(&16u16.to_le_bytes())?;
        f.write_all(b"data")?;
        f.write_all(&data.to_le_bytes())
    }

    fn write(&mut self, frames: &[[f32; 2]]) -> std::io::Result<()> {
        for frame in frames {
            for sample in frame {
                self.file.write_all(&((sample.clamp(-1.0, 1.0) * 32767.0).round() as i16).to_le_bytes())?;
            }
        }
        self.frames += frames.len() as u64;
        Ok(())
    }

    fn finish(&mut self) -> std::io::Result<()> {
        self.file.seek(SeekFrom::Start(0))?;
        self.header()?;
        self.file.seek(SeekFrom::End(0))?;
        self.file.flush()
    }
}

impl Drop for Wav {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use peregrine_vmm::wake::Wake;

    fn ring(rate: u32, frames: &[[f32; 2]]) -> PcmRing {
        let ring = PcmRing::new(1 << 16, rate, Arc::new(Wake::new().unwrap()));
        assert_eq!(ring.push(frames), frames.len());
        ring
    }

    #[test]
    fn same_rate_copies_and_pads_with_silence() {
        let frames: Vec<[f32; 2]> = (0..10).map(|i| [i as f32, 0.0]).collect();
        let ring = ring(48000, &frames);
        let mut r = Resampler::new(48000, 48000);
        let mut out = [[9.0; 2]; 16];
        assert!(!r.fill(&ring, &mut out), "只有 10 帧，欠载");
        assert_eq!(&out[..10], &frames[..]);
        assert_eq!(out[10..], [[0.0; 2]; 6]);
    }

    #[test]
    fn resampling_keeps_duration_and_shape() {
        // 一秒 48 kHz 的斜坡换到 44.1 kHz：出来应该正好一秒，形状不变（线性插值在斜坡上没有误差）。
        let frames: Vec<[f32; 2]> = (0..48000).map(|i| [i as f32 / 48000.0, -(i as f32) / 48000.0]).collect();
        let ring = ring(48000, &frames);
        let mut r = Resampler::new(48000, 44100);
        let mut out = vec![[0.0; 2]; 44100];
        assert!(r.fill(&ring, &mut out));
        assert!(ring.queued() <= 70, "源几乎被用完（剩 {} 帧）", ring.queued());
        for (i, f) in out.iter().enumerate().skip(1) {
            let want = (i - 1) as f32 / 44100.0;
            assert!((f[0] - want).abs() < 1e-3, "第 {i} 帧 {} 应接近 {want}", f[0]);
            assert!((f[1] + want).abs() < 1e-3);
        }
    }

    #[test]
    fn modes_parse() {
        assert_eq!(AudioMode::parse("speaker"), Ok(AudioMode::Speaker));
        assert_eq!(AudioMode::parse("wav:/tmp/a.wav"), Ok(AudioMode::Wav("/tmp/a.wav".into())));
        assert!(AudioMode::parse("wav:").is_err());
        assert!(AudioMode::parse("loud").is_err());
    }

    #[test]
    fn wav_output_follows_real_time_and_is_a_valid_file() {
        let dir = std::env::temp_dir().join(format!("peregrine-audio-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("out.wav");
        let wake = Arc::new(Wake::new().unwrap());
        let ring = Arc::new(PcmRing::new(1 << 16, 48000, wake));
        let tone: Vec<[f32; 2]> = (0..48000).map(|i| [(i as f32 * 0.05).sin() * 0.5; 2]).collect();
        ring.push(&tone);
        let mut out = output(AudioMode::Wav(path.clone())).unwrap();
        let start = Instant::now();
        out.play(ring.clone());
        std::thread::sleep(Duration::from_millis(300));
        out.pause();
        drop(out);
        // 线程调度（尤其是后台优先级下）会让实际睡的时间比 300 毫秒长，按实际经过的时间比。
        let elapsed = start.elapsed().as_secs_f64();
        let taken = ring.consumed();
        let want = elapsed * 48000.0;
        assert!(
            taken as f64 > want * 0.6 && taken as f64 <= want + 1.0,
            "{elapsed:.3} 秒应取走约 {want:.0} 帧，实际 {taken}"
        );
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(&bytes[..4], b"RIFF");
        let data = u32::from_le_bytes(bytes[40..44].try_into().unwrap()) as usize;
        assert_eq!(data, bytes.len() - 44, "文件头里的长度补对了");
        assert_eq!(data as u64, taken * 4);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
