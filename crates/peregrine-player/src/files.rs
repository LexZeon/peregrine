//! 把安卓里的文件取到电脑上（和 [`crate::file_drop`] 反方向）。
//!
//! 安卓里的拖动出不了虚拟机，所以入口是播放器自己的「文件」面板（`files_ui.rs`）：列出安卓里常放文件的
//! 几个目录（下载、相机、图片、视频、音乐、文档、录音），新的在前。macOS 上把一项拖到访达、桌面就存到那里
//! （`drag_out.rs`，松手时才从安卓里取，拖的时候不卡）；每项也可以点「存到下载」，存进电脑的「下载」文件夹。
//! 取文件都经 adb，先收进临时文件、收完才改成真名字（[`peregrine_adb::Adb::pull_to_file`]），中途失败不留半个文件。

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use peregrine_adb::Adb;

use crate::file_drop::{Busy, Done, Status};

/// 列这些目录（含子目录）里的文件。都是安卓的媒体库收、用户自己会找的地方；`Android/` 下是应用的私有数据，不列。
pub const ROOTS: [&str; 7] = [
    "/sdcard/Download",
    "/sdcard/DCIM",
    "/sdcard/Pictures",
    "/sdcard/Movies",
    "/sdcard/Music",
    "/sdcard/Documents",
    "/sdcard/Recordings",
];

/// 最多列多少个（最新的那些）。面板是拿来找刚下载、刚截的图的，太多了反而找不到。
pub const LIMIT: usize = 500;

/// 安卓里的一个文件。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// 安卓里的完整路径。
    pub remote: String,
    pub name: String,
    pub size: u64,
    /// 修改时间（Unix 秒）。
    pub mtime: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Image,
    Video,
    Audio,
    Other,
}

impl Entry {
    pub fn kind(&self) -> Kind {
        let ext = self.name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
        match ext.as_str() {
            "jpg" | "jpeg" | "png" | "gif" | "webp" | "heic" | "heif" | "bmp" | "avif" => Kind::Image,
            "mp4" | "mkv" | "webm" | "mov" | "3gp" | "avi" => Kind::Video,
            "mp3" | "m4a" | "aac" | "ogg" | "opus" | "flac" | "wav" | "amr" => Kind::Audio,
            _ => Kind::Other,
        }
    }

    /// 在哪个目录：「下载」「相机」……（按 [`ROOTS`] 的第一层）。
    pub fn place(&self) -> &'static str {
        let top = self.remote.strip_prefix("/sdcard/").and_then(|rest| rest.split('/').next()).unwrap_or("");
        match top {
            "Download" => t!("下载", "Downloads"),
            "DCIM" => t!("相机", "Camera"),
            "Pictures" => t!("图片", "Pictures"),
            "Movies" => t!("视频", "Movies"),
            "Music" => t!("音乐", "Music"),
            "Documents" => t!("文档", "Documents"),
            "Recordings" => t!("录音", "Recordings"),
            _ => "",
        }
    }
}

/// 在安卓里列文件的命令：每行「修改时间 大小 路径」。隐藏的文件和目录（`.thumbnails`、`.pending-…`）跳过；
/// 某个目录不存在时不算错。
pub fn list_command() -> String {
    format!(
        "find {} -name '.*' -prune -o -type f -exec stat -c '%Y %s %n' {{}} + 2>/dev/null; true",
        ROOTS.join(" ")
    )
}

/// 解析 [`list_command`] 的输出：新的在前，最多 [`LIMIT`] 个。
pub fn parse(text: &str) -> Vec<Entry> {
    let mut entries: Vec<Entry> = text
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(3, ' ');
            let mtime = parts.next()?.parse().ok()?;
            let size = parts.next()?.parse().ok()?;
            let remote = parts.next()?;
            let name = remote.rsplit('/').next().filter(|n| !n.is_empty())?;
            remote.starts_with('/').then(|| Entry { remote: remote.into(), name: name.into(), size, mtime })
        })
        .collect();
    entries.sort_by(|a, b| b.mtime.cmp(&a.mtime).then_with(|| a.name.cmp(&b.name)));
    entries.truncate(LIMIT);
    entries
}

/// 连上安卓列文件（会等几百毫秒，别在窗口线程里调）。
pub fn list(adb: SocketAddr) -> Result<Vec<Entry>, String> {
    let adb = Adb::connect_tcp(adb, Duration::from_secs(3)).map_err(|e| e.to_string())?;
    let out = adb.shell(&list_command()).map_err(|e| e.to_string())?;
    Ok(parse(&out.stdout_text()))
}

/// 电脑的「下载」文件夹。
pub fn downloads_dir() -> Option<PathBuf> {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })?;
    Some(PathBuf::from(home).join("Downloads"))
}

/// `dir` 里还没被占用的名字：`name` 已经有了就是「名字 (1).扩展名」「名字 (2).扩展名」……（和访达的习惯一样）。
pub fn free_name(dir: &Path, name: &str) -> PathBuf {
    let first = dir.join(name);
    if !first.exists() {
        return first;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, format!(".{ext}")),
        _ => (name, String::new()),
    };
    (1..)
        .map(|n| dir.join(format!("{stem} ({n}){ext}")))
        .find(|path| !path.exists())
        .expect("总有一个名字没被占用")
}

fn copying() -> &'static str {
    t!("正在取到电脑上", "Copying to this computer")
}

/// 把 `entry` 取到本机的 `local`（完整的文件路径），边取边报进度；做完了报结果。返回有没有成功。
/// `report` 收到的就是拖入文件那张卡片用的 [`Status`]。
pub fn fetch(adb: SocketAddr, entry: &Entry, local: &Path, report: &dyn Fn(Status)) -> bool {
    let busy = |fraction: Option<f32>| {
        Status::Busy(Busy {
            doing: copying(),
            package: false,
            name: entry.name.clone(),
            size: entry.size,
            fraction,
            queued: 0,
        })
    };
    report(busy(Some(0.0)));
    let started = Instant::now();
    let mut last = Instant::now();
    let result = Adb::connect_tcp(adb, Duration::from_secs(3)).and_then(|adb| {
        adb.pull_to_file_with_progress(&entry.remote, local, &mut |done| {
            // 进度卡片每秒更新十来次就够了。
            if last.elapsed() >= Duration::from_millis(80) && entry.size > 0 {
                last = Instant::now();
                report(busy(Some(done as f32 / entry.size as f32)));
            }
        })
    });
    let saved_name = local.file_name().map_or_else(|| entry.name.clone(), |n| n.to_string_lossy().into_owned());
    let folder = local.parent().and_then(Path::file_name).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let done = match &result {
        Ok(_) => {
            log::info!("从安卓取出 {} → {}", entry.remote, local.display());
            let secs = started.elapsed().as_secs_f64();
            Done {
                ok: true,
                headline: t!("已存到电脑上", "Saved to this computer").into(),
                name: saved_name,
                // 只说文件夹名，不带完整的目录：卡片可能被截图分享出去。
                note: t!(format!("在「{folder}」里，用时 {secs:.1} 秒"), format!("in {folder}, took {secs:.1} s")),
            }
        }
        Err(e) => {
            log::warn!("从安卓取出 {} → {} 失败：{e}", entry.remote, local.display());
            Done { ok: false, headline: t!("没取出来", "Not copied").into(), name: entry.name.clone(), note: e.to_string() }
        }
    };
    report(Status::Done(done));
    result.is_ok()
}

/// 「存到下载」：在后台线程里把 `entry` 存进电脑的「下载」文件夹（同名时另起名字）。
pub fn save_to_downloads(adb: SocketAddr, entry: Entry, report: impl Fn(Status) + Send + 'static) {
    let spawned = std::thread::Builder::new().name("save-file".into()).spawn(move || {
        let Some(dir) = downloads_dir() else {
            report(Status::Done(Done {
                ok: false,
                headline: t!("没取出来", "Not copied").into(),
                name: entry.name.clone(),
                note: t!("找不到「下载」文件夹", "can't find the Downloads folder").into(),
            }));
            return;
        };
        let local = free_name(&dir, &entry.name);
        fetch(adb, &entry, &local, &report);
    });
    if let Err(e) = spawned {
        log::error!("存文件的后台线程没建起来：{e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listing_is_newest_first_and_survives_odd_names() {
        let text = "1797622040 3000000 /sdcard/Download/big.bin\n\
                    1797623750 3 /sdcard/Pictures/My Shots/a b.png\n\
                    garbage line\n\
                    1797623751 2 /sdcard/Documents/中文.txt\n\
                    1797623700 10 relative/path\n";
        let entries = parse(text);
        let names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["中文.txt", "a b.png", "big.bin"]);
        assert_eq!(entries[1].remote, "/sdcard/Pictures/My Shots/a b.png");
        assert_eq!((entries[1].size, entries[1].kind()), (3, Kind::Image));
        assert_eq!(entries[2].kind(), Kind::Other);
        assert_eq!(entries[1].place(), "图片");

        let many: String = (0..LIMIT + 10).map(|i| format!("{i} 1 /sdcard/Download/f{i}\n")).collect();
        let entries = parse(&many);
        assert_eq!(entries.len(), LIMIT);
        assert_eq!(entries[0].name, format!("f{}", LIMIT + 9));
    }

    #[test]
    fn the_listing_command_skips_hidden_files_and_quotes_the_format() {
        let command = list_command();
        assert!(command.contains("-name '.*' -prune"), "{command}");
        assert!(command.contains("stat -c '%Y %s %n' {} +"), "{command}");
        assert!(command.ends_with("; true"), "{command}");
    }

    #[test]
    fn saved_files_never_overwrite() {
        let dir = std::env::temp_dir().join(format!("peregrine-free-name-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(free_name(&dir, "a.png"), dir.join("a.png"));
        std::fs::write(dir.join("a.png"), b"").unwrap();
        std::fs::write(dir.join("a (1).png"), b"").unwrap();
        assert_eq!(free_name(&dir, "a.png"), dir.join("a (2).png"));
        std::fs::write(dir.join("README"), b"").unwrap();
        assert_eq!(free_name(&dir, "README"), dir.join("README (1)"));
        std::fs::write(dir.join(".bashrc"), b"").unwrap();
        assert_eq!(free_name(&dir, ".bashrc"), dir.join(".bashrc (1)"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
