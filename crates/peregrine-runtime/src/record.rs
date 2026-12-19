//! 录屏：把显示面上的画面和安卓放的声音，用 Mac 自带的硬件编码器写成 MP4（H.264 + AAC）。
//!
//! 画面从 [`Display`] 取（和截图同一处，显卡渲染时按需从显存读回），声音从虚拟声卡的旁路 [`Tap`] 取，
//! 编码和写文件交给 AVFoundation 的 AVAssetWriter（视频走 Apple 芯片里的媒体引擎）。安卓里什么都不用装、
//! 不多占客户机的 CPU，录的时候游戏照常跑。
//!
//! 时间按主机的时钟走：画面变了才送一帧（可变帧率，最高 60 帧），声音按样本数接着排，
//! 安卓不出声的时候补静音，让声音和画面一直对得上。安卓转屏时画面是侧着画进帧里的，录屏开始时
//! 给的 `rotation` 记在视频轨的变换里，播放器放的时候自己转正（录到一半再转屏，后面那段是侧着的）。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use peregrine_vmm::display::Display;
use peregrine_vmm::virtio::snd::Tap;

/// 录屏最高帧率：再高文件大很多，看起来差别不大。
pub const MAX_FPS: u32 = 60;
/// 录进去的声音的采样率（安卓的混音器就是这个）。别的采样率的声音不录。
pub const AUDIO_RATE: u32 = 48_000;

/// 录完一段的结果。
#[derive(Clone, Debug)]
pub struct Summary {
    pub path: PathBuf,
    pub seconds: f64,
    /// 送进编码器的画面帧数（画面不动时不送，所以常常比「秒数 × 帧率」少）。
    pub frames: u64,
    pub bytes: u64,
    /// 有没有声音轨（这台虚拟机没有声卡时没有）。
    pub audio: bool,
}

/// 一台虚拟机的录屏开关：命令行（控制通道）和播放器共用一个，同一时间只录一段。
#[derive(Clone)]
pub struct Recorder {
    display: Display,
    tap: Option<Tap>,
    current: Arc<Mutex<Option<Recording>>>,
}

impl Recorder {
    pub fn new(display: Display, tap: Option<Tap>) -> Recorder {
        Recorder { display, tap, current: Arc::new(Mutex::new(None)) }
    }

    /// 开始录到 `path`（`.mp4`，已经存在的会被换掉）。`rotation` 是安卓现在转了几个 90°（同 `Surface.ROTATION_*`）。
    pub fn start(&self, path: &Path, rotation: u8) -> Result<(), String> {
        let mut current = self.current.lock().unwrap();
        if let Some(recording) = &*current {
            return Err(format!("已经在录了（{}）：先停掉那一段", recording.path.display()));
        }
        *current = Some(Recording::start(&self.display, self.tap.as_ref(), path, rotation)?);
        Ok(())
    }

    /// 停下并写完文件。
    pub fn stop(&self) -> Result<Summary, String> {
        let recording = self.current.lock().unwrap().take().ok_or("现在没有在录屏")?;
        recording.finish()
    }

    /// 正在录的话：录到哪个文件、录了多久。
    pub fn status(&self) -> Option<(PathBuf, Duration)> {
        self.current.lock().unwrap().as_ref().map(|r| (r.path.clone(), r.started.elapsed()))
    }
}

/// 正在录的一段：后台一个线程在取画面、编码。
struct Recording {
    path: PathBuf,
    started: Instant,
    stop: std::sync::mpsc::Sender<()>,
    thread: std::thread::JoinHandle<Result<Summary, String>>,
}

impl Recording {
    fn start(display: &Display, tap: Option<&Tap>, path: &Path, rotation: u8) -> Result<Recording, String> {
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (display, tap, path, rotation);
            Err("录屏目前只在 macOS 上有".into())
        }
        #[cfg(target_os = "macos")]
        {
            if display.width() == 0 || display.height() == 0 {
                return Err("这台虚拟机没有屏幕".into());
            }
            if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
                std::fs::create_dir_all(dir).map_err(|e| format!("创建 {} 失败：{e}", dir.display()))?;
            }
            // AVAssetWriter 不肯覆盖已有的文件。
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("换掉 {} 失败：{e}", path.display())),
            }
            let (stop, stopped) = std::sync::mpsc::channel();
            let (ready, started) = std::sync::mpsc::channel();
            let job = avf::Job {
                display: display.clone(),
                audio: tap.map(|t| t.attach(256)),
                path: path.to_path_buf(),
                rotation,
            };
            let thread = std::thread::Builder::new()
                .name("peregrine-record".into())
                .spawn(move || avf::run(job, ready, stopped))
                .map_err(|e| format!("开录屏线程失败：{e}"))?;
            // 编码器建不起来（比如路径不能写）时当场报错，不等停的时候才发现。
            match started.recv() {
                Ok(Ok(since)) => {
                    log::info!("开始录屏：{}", path.display());
                    Ok(Recording { path: path.to_path_buf(), started: since, stop, thread })
                }
                Ok(Err(e)) => {
                    let _ = thread.join();
                    if let Some(tap) = tap {
                        tap.detach();
                    }
                    Err(e)
                }
                Err(_) => Err(thread.join().map_or_else(|_| "录屏线程崩了".into(), |r| r.err().unwrap_or_default())),
            }
        }
    }

    fn finish(self) -> Result<Summary, String> {
        let _ = self.stop.send(());
        let summary = self.thread.join().map_err(|_| "录屏线程崩了".to_string())?;
        if let Ok(s) = &summary {
            log::info!(
                "录屏结束：{}，{:.1} 秒、{} 帧、{:.1} MB",
                s.path.display(),
                s.seconds,
                s.frames,
                s.bytes as f64 / 1e6
            );
        }
        summary
    }
}

/// 视频码率（比特每秒）：按像素和帧率算，大约 0.1 比特每像素，限在 4 到 40 Mbps。
pub fn video_bitrate(width: u32, height: u32, fps: u32) -> u32 {
    let bits = width as f64 * height as f64 * fps as f64 * 0.1;
    bits.clamp(4e6, 40e6) as u32
}

/// 视频轨的变换（QuickTime 的坐标，y 朝下）：把侧着画进帧里的画面转正。`R90` 时逻辑上的上边在帧的右边，
/// 所以要逆时针转 90°。返回 `(a, b, c, d, tx, ty)`，点 `(x, y)` 变成 `(a·x + c·y + tx, b·x + d·y + ty)`。
pub fn upright_transform(rotation: u8, width: u32, height: u32) -> [f64; 6] {
    let (w, h) = (width as f64, height as f64);
    match rotation & 3 {
        0 => [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
        1 => [0.0, -1.0, 1.0, 0.0, 0.0, w],
        2 => [-1.0, 0.0, 0.0, -1.0, w, h],
        _ => [0.0, 1.0, -1.0, 0.0, h, 0.0],
    }
}

/// 声音轨怎么排：已经写了多少样本，新来的一段该从哪里开始。
///
/// 画面按主机时钟打时间戳，声音按样本数一个接一个排；安卓停了一阵再出声时，中间补静音，
/// 让这段声音落在它真正出现的时刻上。安卓一开始会一口气写满缓冲区（比真实时间超前一点），这时不往回挪、接着排。
#[derive(Debug, Default)]
pub struct AudioClock {
    /// 已经写了多少样本。
    pub written: u64,
}

impl AudioClock {
    /// 差不到这么多（50 毫秒）不补，免得把连续的声音切出小缝。
    const SLACK: u64 = AUDIO_RATE as u64 / 20;

    /// 一段在录屏开始后 `at` 来的声音：先要补多少个静音样本。
    pub fn silence_before(&self, at: Duration) -> u64 {
        let due = (at.as_secs_f64() * AUDIO_RATE as f64) as u64;
        if due > self.written + Self::SLACK { due - self.written } else { 0 }
    }

    /// 没有声音的时候，把声音轨补到 `now` 之前 `lag` 的地方：两条轨不能差太远，不然编码器会等声音、不收画面。
    pub fn silence_until(&self, now: Duration, lag: Duration) -> u64 {
        let due = (now.saturating_sub(lag).as_secs_f64() * AUDIO_RATE as f64) as u64;
        due.saturating_sub(self.written)
    }
}

#[cfg(target_os = "macos")]
mod avf {
    use std::ffi::c_void;
    use std::path::PathBuf;
    use std::ptr::NonNull;
    use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
    use std::time::{Duration, Instant};

    use block2::RcBlock;
    use objc2::rc::{autoreleasepool, Retained};
    use objc2::runtime::AnyObject;
    use objc2::Message;
    use objc2_av_foundation::{
        AVAssetWriter, AVAssetWriterInput, AVAssetWriterInputPixelBufferAdaptor, AVAssetWriterStatus,
        AVFileTypeMPEG4, AVMediaTypeAudio, AVMediaTypeVideo, AVVideoAverageBitRateKey, AVVideoCodecKey,
        AVVideoAllowFrameReorderingKey, AVVideoCodecTypeH264, AVVideoCompressionPropertiesKey, AVVideoExpectedSourceFrameRateKey,
        AVVideoHeightKey, AVVideoMaxKeyFrameIntervalKey, AVVideoWidthKey,
    };
    use objc2_core_audio_types::AudioStreamBasicDescription;
    use objc2_core_foundation::{CFRetained, CGAffineTransform};
    use objc2_core_media::{
        CMAudioFormatDescription, CMAudioFormatDescriptionCreate, CMAudioSampleBufferCreateReadyWithPacketDescriptions,
        CMBlockBuffer, CMSampleBuffer, CMTime,
    };
    use objc2_core_video::{
        kCVPixelBufferHeightKey, kCVPixelBufferPixelFormatTypeKey, kCVPixelBufferWidthKey,
        kCVPixelFormatType_32BGRA, kCVReturnSuccess, CVPixelBuffer, CVPixelBufferGetBaseAddress,
        CVPixelBufferGetBytesPerRow, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferPool,
        CVPixelBufferUnlockBaseAddress,
    };
    use objc2_foundation::{NSDictionary, NSNumber, NSString, NSURL};
    use peregrine_vmm::display::Display;
    use peregrine_vmm::virtio::snd::TapChunk;

    use super::{AudioClock, Summary, AUDIO_RATE, MAX_FPS};

    pub(super) struct Job {
        pub display: Display,
        pub audio: Option<Receiver<TapChunk>>,
        pub path: PathBuf,
        pub rotation: u8,
    }

    /// 等第一帧画面最多等多久（安卓刚开机、还没画出东西的时候）。
    const FIRST_FRAME: Duration = Duration::from_secs(5);
    /// 声音轨最多落后画面多少（安卓不出声时补静音补到这里）。编码器要两条轨交错着写，声音落后了它就不收画面，
    /// 所以每一拍都补到当前；新来的声音最多因此晚一拍（不到 17 毫秒）。
    const AUDIO_LAG: Duration = Duration::ZERO;
    /// 一次补静音最多补多少样本（一秒），分几次补，免得一次分配太大。
    const SILENCE_CHUNK: u64 = AUDIO_RATE as u64;

    /// 多久取一次画面：跟着屏幕的刷新率，至少 30、最多 60 帧。
    fn frame_rate(display: &Display) -> u32 {
        display.refresh_hz().clamp(30, MAX_FPS)
    }

    fn time(value: i64, timescale: i32) -> CMTime {
        // SAFETY：只是填一个结构体。
        unsafe { CMTime::new(value, timescale) }
    }

    fn micros(d: Duration) -> CMTime {
        time(d.as_micros() as i64, 1_000_000)
    }

    fn any<T: Message>(object: Retained<T>) -> Retained<AnyObject> {
        // SAFETY：任何 Objective-C 对象都可以当成 AnyObject。
        unsafe { Retained::cast_unchecked(object) }
    }

    fn dict(pairs: &[(&NSString, Retained<AnyObject>)]) -> Retained<NSDictionary<NSString, AnyObject>> {
        let keys: Vec<&NSString> = pairs.iter().map(|(k, _)| *k).collect();
        let values: Vec<Retained<AnyObject>> = pairs.iter().map(|(_, v)| v.clone()).collect();
        NSDictionary::from_retained_objects(&keys, &values)
    }

    fn key(name: Option<&'static NSString>) -> Result<&'static NSString, String> {
        name.ok_or_else(|| "这台 Mac 的 AVFoundation 缺少录屏要用的常量".to_string())
    }

    fn cf_key(name: &'static objc2_core_foundation::CFString) -> &'static NSString {
        // SAFETY：CFString 和 NSString 是同一种对象（toll-free bridged）。
        unsafe { &*(name as *const objc2_core_foundation::CFString as *const NSString) }
    }

    /// 录屏线程：建好编码器后在 `ready` 上报开始的时刻（或者失败原因），之后取画面、声音，直到 `stop` 来了。
    pub(super) fn run(job: Job, ready: Sender<Result<Instant, String>>, stop: Receiver<()>) -> Result<Summary, String> {
        let mut writer = match autoreleasepool(|_| Writer::new(&job)) {
            Ok(w) => w,
            Err(e) => {
                let _ = ready.send(Err(e.clone()));
                return Err(e);
            }
        };
        let started = Instant::now();
        let _ = ready.send(Ok(started));
        let fps = frame_rate(&job.display);
        let tick = Duration::from_secs_f64(1.0 / fps as f64);
        let mut seen = None;
        let mut clock = AudioClock::default();
        // 按固定的节拍取画面（取一帧花的时间不往后推下一拍）；落后了就从现在重新数，不补拍。
        let mut next = started + tick;
        loop {
            let now = Instant::now();
            if next < now {
                next = now;
            }
            let stopping = match stop.recv_timeout(next - now) {
                Ok(()) | Err(RecvTimeoutError::Disconnected) => true,
                Err(RecvTimeoutError::Timeout) => false,
            };
            let now = started.elapsed();
            let result: Result<(), String> = autoreleasepool(|_| {
                let generation = job.display.generation();
                let due = seen != Some(generation) || (writer.frames == 0 && now < FIRST_FRAME);
                if due && writer.video_frame(&job.display, now)? {
                    seen = Some(generation);
                }
                if let (Some(rx), Some(_)) = (&job.audio, &writer.audio) {
                    while let Ok(chunk) = rx.try_recv() {
                        if chunk.rate != AUDIO_RATE {
                            continue;
                        }
                        let at = chunk.at.saturating_duration_since(started);
                        let gap = clock.silence_before(at);
                        writer.silence(&mut clock, gap)?;
                        writer.samples(&mut clock, &chunk.frames)?;
                    }
                    let behind = clock.silence_until(now, AUDIO_LAG);
                    writer.silence(&mut clock, behind)?;
                }
                Ok(())
            });
            if let Err(e) = result {
                writer.abandon();
                return Err(e);
            }
            if stopping {
                break;
            }
            next += tick;
        }
        let end = started.elapsed();
        autoreleasepool(|_| writer.finish(&job, &mut clock, end))
    }

    struct Writer {
        writer: Retained<AVAssetWriter>,
        video: Retained<AVAssetWriterInput>,
        adaptor: Retained<AVAssetWriterInputPixelBufferAdaptor>,
        audio: Option<(Retained<AVAssetWriterInput>, CFRetained<CMAudioFormatDescription>)>,
        size: (u32, u32),
        frames: u64,
        /// 上一帧的时间戳：时间戳必须一直往前走。
        last: Option<Duration>,
        /// 上一帧的画面：停的时候在结尾再送一次，让最后那段不动的画面也算进时长。
        last_buffer: Option<CFRetained<CVPixelBuffer>>,
        scratch: Vec<[f32; 2]>,
        path: PathBuf,
        /// 取画面等了多久（显卡渲染时要等显卡线程从显存读回）：总共、最长、没跟上的拍数。
        fetch: (Duration, Duration, u64),
    }

    impl Writer {
        fn new(job: &Job) -> Result<Writer, String> {
            let (width, height) = (job.display.width(), job.display.height());
            let fps = frame_rate(&job.display);
            let url = NSURL::fileURLWithPath(&NSString::from_str(&job.path.to_string_lossy()));
            // SAFETY：下面都是按文档用 AVFoundation，参数都是有效对象；字典的键和值类型和文档一致。
            unsafe {
                let writer = AVAssetWriter::assetWriterWithURL_fileType_error(&url, key(AVFileTypeMPEG4)?)
                    .map_err(|e| format!("建不了 {}：{}", job.path.display(), e.localizedDescription()))?;

                let compression = dict(&[
                    (
                        key(AVVideoAverageBitRateKey)?,
                        any(NSNumber::new_u32(super::video_bitrate(width, height, fps))),
                    ),
                    (key(AVVideoExpectedSourceFrameRateKey)?, any(NSNumber::new_u32(fps))),
                    // 两秒一个关键帧：拖进度条时不用从很远的地方解起。
                    (key(AVVideoMaxKeyFrameIntervalKey)?, any(NSNumber::new_u32(fps * 2))),
                    // 不要 B 帧：帧按到来的顺序编码，时间戳一直往前，剪辑软件和网页播放器都好处理，编码也少等一帧。
                    (key(AVVideoAllowFrameReorderingKey)?, any(NSNumber::new_bool(false))),
                ]);
                let settings = dict(&[
                    (key(AVVideoCodecKey)?, any(key(AVVideoCodecTypeH264)?.retain())),
                    (key(AVVideoWidthKey)?, any(NSNumber::new_u32(width))),
                    (key(AVVideoHeightKey)?, any(NSNumber::new_u32(height))),
                    (key(AVVideoCompressionPropertiesKey)?, any(compression)),
                ]);
                let video =
                    AVAssetWriterInput::assetWriterInputWithMediaType_outputSettings(key(AVMediaTypeVideo)?, Some(&settings));
                video.setExpectsMediaDataInRealTime(true);
                // 时间戳按微秒给；轨道的时间刻度用 9 万（视频的常用值），相邻两帧不会落到同一个刻度上。
                video.setMediaTimeScale(90_000);
                let [a, b, c, d, tx, ty] = super::upright_transform(job.rotation, width, height);
                video.setTransform(CGAffineTransform { a, b, c, d, tx, ty });
                let attributes = dict(&[
                    (cf_key(kCVPixelBufferPixelFormatTypeKey), any(NSNumber::new_u32(kCVPixelFormatType_32BGRA))),
                    (cf_key(kCVPixelBufferWidthKey), any(NSNumber::new_u32(width))),
                    (cf_key(kCVPixelBufferHeightKey), any(NSNumber::new_u32(height))),
                ]);
                let adaptor =
                    AVAssetWriterInputPixelBufferAdaptor::assetWriterInputPixelBufferAdaptorWithAssetWriterInput_sourcePixelBufferAttributes(
                        &video,
                        Some(&attributes),
                    );
                if !writer.canAddInput(&video) {
                    return Err("编码器不收这种画面（分辨率太大？）".into());
                }
                writer.addInput(&video);

                let audio = match &job.audio {
                    Some(_) => {
                        let (input, format) = audio_input()?;
                        if writer.canAddInput(&input) {
                            writer.addInput(&input);
                            Some((input, format))
                        } else {
                            log::warn!("录屏：编码器不收声音轨，只录画面");
                            None
                        }
                    }
                    None => None,
                };

                if !writer.startWriting() {
                    return Err(format!("开始写 {} 失败：{}", job.path.display(), error_of(&writer)));
                }
                writer.startSessionAtSourceTime(time(0, 1));
                Ok(Writer {
                    writer,
                    video,
                    adaptor,
                    audio,
                    size: (width, height),
                    frames: 0,
                    last: None,
                    last_buffer: None,
                    scratch: Vec::new(),
                    path: job.path.clone(),
                    fetch: (Duration::ZERO, Duration::ZERO, 0),
                })
            }
        }

        fn failed(&self) -> bool {
            // SAFETY：读一个属性。
            unsafe { self.writer.status() == AVAssetWriterStatus::Failed }
        }

        /// 取当前画面送一帧。画面还没有（宽高是 0）或者编码器正忙时不送，返回假。
        fn video_frame(&mut self, display: &Display, at: Duration) -> Result<bool, String> {
            if self.last.is_some_and(|last| at <= last) {
                return Ok(false);
            }
            // SAFETY：pool 是 adaptor 给的；像素缓冲区锁住以后才写，写的范围不超过它自己报的行宽 × 行数。
            unsafe {
                if !self.video.isReadyForMoreMediaData() {
                    self.fetch.2 += 1;
                    return Ok(false);
                }
                let pool: Retained<CVPixelBufferPool> = match self.adaptor.pixelBufferPool() {
                    Some(pool) => pool,
                    None => return Err(format!("编码器没给画面缓冲区：{}", error_of(&self.writer))),
                };
                let mut raw: *mut CVPixelBuffer = std::ptr::null_mut();
                let status = CVPixelBufferPool::create_pixel_buffer(None, &pool, NonNull::from(&mut raw));
                let Some(raw) = NonNull::new(raw).filter(|_| status == kCVReturnSuccess) else {
                    // 缓冲区都在编码器手里（它跟不上），这一帧不送。
                    return Ok(false);
                };
                let buffer = CFRetained::from_raw(raw);
                {
                    let asked = Instant::now();
                    let frame = display.fresh_frame(Duration::from_millis(200));
                    let waited = asked.elapsed();
                    self.fetch.0 += waited;
                    self.fetch.1 = self.fetch.1.max(waited);
                    if (frame.width, frame.height) != self.size {
                        return Ok(false);
                    }
                    CVPixelBufferLockBaseAddress(&buffer, CVPixelBufferLockFlags(0));
                    let base = CVPixelBufferGetBaseAddress(&buffer) as *mut u8;
                    let stride = CVPixelBufferGetBytesPerRow(&buffer);
                    let row = frame.width as usize * 4;
                    let pixels = frame.pixels.as_ptr() as *const u8;
                    for y in 0..frame.height as usize {
                        std::ptr::copy_nonoverlapping(pixels.add(y * row), base.add(y * stride), row);
                    }
                    CVPixelBufferUnlockBaseAddress(&buffer, CVPixelBufferLockFlags(0));
                }
                if !self.adaptor.appendPixelBuffer_withPresentationTime(&buffer, micros(at)) {
                    return Err(format!("编码画面失败：{}", error_of(&self.writer)));
                }
                self.frames += 1;
                self.last = Some(at);
                self.last_buffer = Some(buffer);
                Ok(true)
            }
        }

        fn silence(&mut self, clock: &mut AudioClock, mut count: u64) -> Result<(), String> {
            while count > 0 {
                let n = count.min(SILENCE_CHUNK) as usize;
                let mut zeros = std::mem::take(&mut self.scratch);
                zeros.clear();
                zeros.resize(n, [0.0; 2]);
                let result = self.samples(clock, &zeros);
                self.scratch = zeros;
                result?;
                count -= n as u64;
            }
            Ok(())
        }

        /// 把一段声音接在声音轨后面。编码器忙不过来时丢掉（但照样往前排，不打乱后面的时间）。
        fn samples(&mut self, clock: &mut AudioClock, frames: &[[f32; 2]]) -> Result<(), String> {
            let Some((input, format)) = &self.audio else { return Ok(()) };
            if frames.is_empty() {
                return Ok(());
            }
            let at = time(clock.written as i64, AUDIO_RATE as i32);
            clock.written += frames.len() as u64;
            let bytes = std::mem::size_of_val(frames);
            // SAFETY：块缓冲区由 CoreMedia 自己分配 `bytes` 字节，再把数据拷进去；指针和长度都对得上。
            unsafe {
                if !input.isReadyForMoreMediaData() {
                    return Ok(());
                }
                let mut block: *mut CMBlockBuffer = std::ptr::null_mut();
                let status = CMBlockBuffer::create_with_memory_block(
                    None,
                    std::ptr::null_mut(),
                    bytes,
                    None,
                    std::ptr::null(),
                    0,
                    bytes,
                    0,
                    NonNull::from(&mut block),
                );
                let Some(block) = NonNull::new(block).filter(|_| status == 0) else {
                    return Err(format!("分配声音缓冲区失败（{status}）"));
                };
                let block = CFRetained::from_raw(block);
                let status = CMBlockBuffer::replace_data_bytes(
                    NonNull::new_unchecked(frames.as_ptr() as *mut c_void),
                    &block,
                    0,
                    bytes,
                );
                if status != 0 {
                    return Err(format!("拷贝声音数据失败（{status}）"));
                }
                let mut sample: *mut CMSampleBuffer = std::ptr::null_mut();
                let status = CMAudioSampleBufferCreateReadyWithPacketDescriptions(
                    None,
                    &block,
                    format,
                    frames.len() as isize,
                    at,
                    std::ptr::null(),
                    NonNull::from(&mut sample),
                );
                let Some(sample) = NonNull::new(sample).filter(|_| status == 0) else {
                    return Err(format!("包装声音数据失败（{status}）"));
                };
                let sample = CFRetained::from_raw(sample);
                if !input.appendSampleBuffer(&sample) {
                    return Err(format!("编码声音失败：{}", error_of(&self.writer)));
                }
            }
            Ok(())
        }

        /// 出错了：别留下半个文件。
        fn abandon(&mut self) {
            // SAFETY：取消写入，删掉不完整的文件。
            unsafe { self.writer.cancelWriting() };
            let _ = std::fs::remove_file(&self.path);
        }

        fn finish(mut self, job: &Job, clock: &mut AudioClock, end: Duration) -> Result<Summary, String> {
            if self.failed() {
                let e = format!("录屏写文件出错：{}", error_of(&self.writer));
                self.abandon();
                return Err(e);
            }
            if self.frames == 0 {
                self.abandon();
                return Err("安卓还没有画面，什么也没录到".into());
            }
            // 结尾再送一次最后的画面：画面最后不动的那段也算进时长。
            // 离上一帧不到一拍就不必了（两帧挨得太近，有的播放器会报时间戳重复）。
            let tick = Duration::from_secs_f64(1.0 / frame_rate(&job.display) as f64);
            if let (Some(buffer), Some(last)) = (self.last_buffer.take(), self.last) {
                if end >= last + tick {
                    // SAFETY：同一个像素缓冲区再送一次，编码器只读它。
                    unsafe {
                        if self.video.isReadyForMoreMediaData() {
                            self.adaptor.appendPixelBuffer_withPresentationTime(&buffer, micros(end));
                        }
                    }
                }
            }
            if self.audio.is_some() {
                if let Some(rx) = &job.audio {
                    while let Ok(chunk) = rx.try_recv() {
                        if chunk.rate == AUDIO_RATE {
                            self.samples(clock, &chunk.frames)?;
                        }
                    }
                }
                let behind = clock.silence_until(end, Duration::ZERO);
                self.silence(clock, behind)?;
            }
            log::info!(
                "录屏取画面：{} 帧，平均等 {:.1} 毫秒，最长 {:.1} 毫秒，编码器忙不收 {} 次",
                self.frames,
                self.fetch.0.as_secs_f64() * 1e3 / self.frames.max(1) as f64,
                self.fetch.1.as_secs_f64() * 1e3,
                self.fetch.2
            );
            let (done, finished) = std::sync::mpsc::channel();
            // SAFETY：按文档结束写入；回调只往通道里放一个值。
            unsafe {
                self.video.markAsFinished();
                if let Some((input, _)) = &self.audio {
                    input.markAsFinished();
                }
                self.writer.endSessionAtSourceTime(micros(end));
                let handler = RcBlock::new(move || {
                    let _ = done.send(());
                });
                self.writer.finishWritingWithCompletionHandler(&handler);
            }
            if finished.recv_timeout(Duration::from_secs(30)).is_err() {
                return Err("等编码器写完文件超时".into());
            }
            if self.failed() {
                return Err(format!("写完文件时出错：{}", error_of(&self.writer)));
            }
            Ok(Summary {
                path: self.path.clone(),
                seconds: end.as_secs_f64(),
                frames: self.frames,
                bytes: std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0),
                audio: self.audio.is_some(),
            })
        }
    }

    /// 声音轨：AAC 立体声 48 kHz，160 kbps。送进去的是 32 位浮点立体声交错样本。
    unsafe fn audio_input() -> Result<(Retained<AVAssetWriterInput>, CFRetained<CMAudioFormatDescription>), String> {
        // 这几个键在 AVFAudio 框架里，值就是它们的名字（文档里写着的字符串常量）。
        let settings = dict(&[
            // kAudioFormatMPEG4AAC
            (&NSString::from_str("AVFormatIDKey"), any(NSNumber::new_u32(u32::from_be_bytes(*b"aac ")))),
            (&NSString::from_str("AVSampleRateKey"), any(NSNumber::new_f64(AUDIO_RATE as f64))),
            (&NSString::from_str("AVNumberOfChannelsKey"), any(NSNumber::new_u32(2))),
            (&NSString::from_str("AVEncoderBitRateKey"), any(NSNumber::new_u32(160_000))),
        ]);
        let input = AVAssetWriterInput::assetWriterInputWithMediaType_outputSettings(key(AVMediaTypeAudio)?, Some(&settings));
        input.setExpectsMediaDataInRealTime(true);
        let asbd = AudioStreamBasicDescription {
            mSampleRate: AUDIO_RATE as f64,
            mFormatID: u32::from_be_bytes(*b"lpcm"),
            // kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked
            mFormatFlags: 1 | 8,
            mBytesPerPacket: 8,
            mFramesPerPacket: 1,
            mBytesPerFrame: 8,
            mChannelsPerFrame: 2,
            mBitsPerChannel: 32,
            mReserved: 0,
        };
        let mut format: *const CMAudioFormatDescription = std::ptr::null();
        let status = CMAudioFormatDescriptionCreate(
            None,
            NonNull::from(&asbd),
            0,
            std::ptr::null(),
            0,
            std::ptr::null(),
            None,
            NonNull::from(&mut format),
        );
        let Some(format) = NonNull::new(format as *mut CMAudioFormatDescription).filter(|_| status == 0) else {
            return Err(format!("建声音格式失败（{status}）"));
        };
        Ok((input, CFRetained::from_raw(format)))
    }

    fn error_of(writer: &AVAssetWriter) -> String {
        // SAFETY：读一个属性。
        match unsafe { writer.error() } {
            Some(e) => e.localizedDescription().to_string(),
            None => "原因不明".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitrate_follows_pixels_and_stays_in_range() {
        assert_eq!(video_bitrate(1920, 1080, 60), 12_441_600);
        assert_eq!(video_bitrate(320, 240, 30), 4_000_000, "太小的画面也给够码率");
        assert_eq!(video_bitrate(3840, 2160, 60), 40_000_000, "太大的封顶");
    }

    /// 帧里的四个角经过变换以后应该落在转正以后的画面的四个角上（逻辑上的左上角到左上角）。
    #[test]
    fn transform_turns_sideways_frames_upright() {
        let apply = |t: [f64; 6], (x, y): (f64, f64)| (t[0] * x + t[2] * y + t[4], t[1] * x + t[3] * y + t[5]);
        let (w, h) = (1920.0, 1080.0);
        // R90：逻辑上的上边在帧的右边，所以帧的右上角是转正以后的左上角。
        let t = upright_transform(1, 1920, 1080);
        assert_eq!(apply(t, (w, 0.0)), (0.0, 0.0));
        assert_eq!(apply(t, (w, h)), (h, 0.0));
        assert_eq!(apply(t, (0.0, 0.0)), (0.0, w));
        let t = upright_transform(3, 1920, 1080);
        assert_eq!(apply(t, (0.0, h)), (0.0, 0.0), "R270：帧的左下角是转正以后的左上角");
        assert_eq!(apply(t, (w, h)), (0.0, w));
        let t = upright_transform(2, 1920, 1080);
        assert_eq!(apply(t, (w, h)), (0.0, 0.0));
        assert_eq!(upright_transform(0, 1920, 1080), [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
    }

    #[test]
    fn audio_clock_pads_gaps_but_not_jitter() {
        let mut clock = AudioClock::default();
        let rate = AUDIO_RATE as u64;
        assert_eq!(clock.silence_before(Duration::from_millis(20)), 0, "差一点不补");
        assert_eq!(clock.silence_before(Duration::from_secs(2)), 2 * rate, "停了两秒才出声：补两秒");
        clock.written = 2 * rate + rate / 10;
        assert_eq!(clock.silence_before(Duration::from_secs(2)), 0, "数据比时钟超前时不往回挪");
        assert_eq!(clock.silence_until(Duration::from_secs(3), Duration::from_millis(300)), rate * 6 / 10);
        assert_eq!(clock.silence_until(Duration::from_secs(1), Duration::from_millis(300)), 0);
    }

    /// 在 MP4 文件里找一个盒子（顶层或者 `moov` 里面），返回它的内容。
    #[cfg(target_os = "macos")]
    fn find_box<'a>(data: &'a [u8], path: &[&[u8; 4]]) -> Vec<&'a [u8]> {
        let mut found = Vec::new();
        let mut at = 0;
        while at + 8 <= data.len() {
            // 大小是 1 时真正的大小在后面 8 个字节里（mdat 常这样），0 表示一直到文件末尾。
            let (size, header) = match u32::from_be_bytes(data[at..at + 4].try_into().unwrap()) {
                0 => (data.len() - at, 8),
                1 if at + 16 <= data.len() => {
                    (u64::from_be_bytes(data[at + 8..at + 16].try_into().unwrap()) as usize, 16)
                }
                size => (size as usize, 8),
            };
            if size < header || at + size > data.len() {
                break;
            }
            let body = &data[at + header..at + size];
            if &data[at + 4..at + 8] == path[0] {
                if path.len() == 1 {
                    found.push(body);
                } else {
                    found.extend(find_box(body, &path[1..]));
                }
            }
            at += size;
        }
        found
    }

    /// 真的用 AVFoundation 录 1.5 秒：画面在变、中途来一段声音。检查文件里有一条视频轨、一条声音轨，时长对。
    #[cfg(target_os = "macos")]
    #[test]
    fn records_an_mp4_with_video_and_audio() {
        let display = Display::new(1280, 720, 60);
        display.update(|f| f.resize(1280, 720));
        let tap = Tap::default();
        let recorder = Recorder::new(display.clone(), Some(tap.clone()));
        let path = std::env::temp_dir().join(format!("peregrine-record-test-{}.mp4", std::process::id()));
        recorder.start(&path, 1).unwrap();
        assert!(recorder.start(&path, 0).is_err(), "同时只录一段");
        let started = Instant::now();
        let mut n = 0u32;
        while started.elapsed() < Duration::from_millis(1500) {
            n += 1;
            display.update(|f| f.pixels.fill(0xff00_0000 | (n * 4 % 256) << 16));
            if n == 30 {
                // 半秒处来 0.2 秒 440 Hz 的声音。
                let frames: Vec<[f32; 2]> = (0..AUDIO_RATE / 5)
                    .map(|i| {
                        let v = (i as f32 * 440.0 * std::f32::consts::TAU / AUDIO_RATE as f32).sin() * 0.5;
                        [v, v]
                    })
                    .collect();
                tap.send(AUDIO_RATE, &frames);
            }
            std::thread::sleep(Duration::from_millis(16));
        }
        let (file, elapsed) = recorder.status().unwrap();
        assert_eq!(file, path);
        assert!(elapsed >= Duration::from_millis(1500));
        let summary = recorder.stop().unwrap();
        assert!(recorder.stop().is_err(), "停过了");
        assert!(summary.audio);
        // 只证明画面在连续出帧：GitHub 的 Mac 虚拟机没有硬件编码器，1.5 秒只编出十几帧（本机约 90）。
        assert!(summary.frames >= 5, "画面一直在变，帧数 {}", summary.frames);
        assert!((1.5..2.5).contains(&summary.seconds), "时长 {}", summary.seconds);

        let data = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(summary.bytes, data.len() as u64);
        assert_eq!(find_box(&data, &[b"moov", b"trak"]).len(), 2, "一条视频轨、一条声音轨");
        let mvhd = find_box(&data, &[b"moov", b"mvhd"])[0];
        assert_eq!(mvhd[0], 0, "32 位的 mvhd");
        let timescale = u32::from_be_bytes(mvhd[12..16].try_into().unwrap()) as f64;
        let duration = u32::from_be_bytes(mvhd[16..20].try_into().unwrap()) as f64 / timescale;
        assert!((summary.seconds - duration).abs() < 0.2, "文件里的时长 {duration}，录了 {}", summary.seconds);
        // 视频轨的 tkhd 里记着转正的变换（R90：a = 0、b = -1，16.16 定点数）。
        let tkhd = find_box(&data, &[b"moov", b"trak", b"tkhd"])[0];
        let matrix_at = if tkhd[0] == 1 { 52 } else { 40 };
        let b = i32::from_be_bytes(tkhd[matrix_at + 4..matrix_at + 8].try_into().unwrap());
        assert_eq!(b, -65536, "视频轨的变换");
    }
}
