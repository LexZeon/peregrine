//! 安装包文件：一个 APK，或者拆成好几个 APK 的分包，装进安卓。
//!
//! 分包都是 zip，常见的几种：
//! - `.xapk`（APKPure 等）：几个 APK 加一个 manifest.json；带数据包的游戏还有 `Android/obb/<包名>/*.obb`。
//! - `.apks`（SAI 备份）、`.apkm`（APKMirror）：几个 APK 放在根目录。
//! - `.apks`（Google 的 bundletool 生成，带 `toc.pb`）：`splits/` 下是各种设备配置的拆分包。
//!
//! 里面的 APK 在同一个安装会话里一起装（和 `adb install-multiple` 一样，缺了哪个都装不上），
//! OBB 放到游戏找它的 `/sdcard/Android/obb/<包名>/`。

use std::fs::File;
use std::io::Read;
use std::path::Path;

use crate::services::quote;
use crate::zip::Archive;
use crate::{Adb, Error, Result};

/// 分包的扩展名（小写）。
const BUNDLE_EXTENSIONS: &[&str] = &["xapk", "apks", "apkm"];

fn extension(path: &Path) -> String {
    path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default()
}

/// 是不是能装的安装包（按扩展名：`.apk` 或分包）。
pub fn is_package(path: &Path) -> bool {
    let ext = extension(path);
    ext == "apk" || BUNDLE_EXTENSIONS.contains(&ext.as_str())
}

/// 装了些什么。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Installed {
    pub apks: usize,
    /// 放好的 OBB 数据包个数（包括 `reused`）。
    pub obbs: usize,
    /// 其中本来就在、没再传的（上次装到一半、数据包放好了一部分，这次再装同一个文件）。
    pub reused: usize,
    /// 安装包里要装、要放的一共多少字节。
    pub bytes: u64,
}

/// 装 `path`（`.apk` 或分包）。`options` 是 `pm install` 的选项（如 `-r`）；`progress(已传, 总共)` 随传输调用。
pub fn install_file(adb: &Adb, path: &Path, options: &[&str], progress: &mut dyn FnMut(u64, u64)) -> Result<Installed> {
    // 记成「用户自己装的」（INSTALL_REASON_USER）：安卓桌面只给这种新装的应用自动在主屏上放图标，
    // adb 默认的「原因不明」只进「所有应用」列表，用户在桌面上找不到。
    let mut options = options.to_vec();
    if !options.iter().any(|o| o.starts_with("--install-reason")) {
        options.extend(["--install-reason", "4"]);
    }
    let options = options.as_slice();
    let file = File::open(path).map_err(|e| Error::BadPackage(format!("打不开 {}：{e}", path.display())))?;
    let meta = file.metadata()?;
    if !BUNDLE_EXTENSIONS.contains(&extension(path).as_str()) {
        let size = meta.len();
        let mut done = 0;
        let mut reader = Counting { inner: file, done: &mut done, total: size, progress: &mut *progress, failed: None };
        adb.install(&mut reader, size, options).map_err(|e| reader.blame(e))?;
        return Ok(Installed { apks: 1, obbs: 0, reused: 0, bytes: size });
    }
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs() as u32);
    let mut archive = Archive::open(file).map_err(|e| Error::BadPackage(e.to_string()))?;
    let names: Vec<&str> = archive.entries().iter().map(|e| e.name.as_str()).collect();
    let plan = plan(&names).map_err(Error::BadPackage)?;
    let entries = archive.entries().to_vec();
    if plan.apks.iter().chain(plan.obbs.iter().map(|(i, _)| i)).any(|&i| entries[i].encrypted()) {
        return Err(Error::BadPackage(
            "安装包加了密（APKMirror 早期的 .apkm 是这样），装不了；请换一个没加密的版本".into(),
        ));
    }
    let apk_bytes: u64 = plan.apks.iter().map(|&i| entries[i].size).sum();
    let total = apk_bytes + plan.obbs.iter().map(|&(i, _)| entries[i].size).sum::<u64>();
    let mut done = 0;

    let mut session = adb.install_session(options, apk_bytes)?;
    for (n, &i) in plan.apks.iter().enumerate() {
        let inner = archive.reader(i).map_err(|e| Error::BadPackage(e.to_string()))?;
        let mut reader = Counting { inner, done: &mut done, total, progress: &mut *progress, failed: None };
        session.write(&split_name(n, &entries[i].name), &mut reader, entries[i].size).map_err(|e| reader.blame(e))?;
    }
    session.commit()?;

    // 应用装好了才放数据包：签名不对、版本太老这类装不上的情况几秒就知道，不用先白传几个 GB 的数据包。
    // 数据包中途失败时应用已经装上了，报 ObbIncomplete 说清楚；再装一次同一个文件时，已经放好的不再传。
    let mut reused = 0;
    for (placed, (i, remote)) in plan.obbs.iter().enumerate() {
        let size = entries[*i].size;
        let result = (|| -> Result<bool> {
            if obb_in_place(adb, remote, size, mtime)? {
                done += size;
                progress(done, total);
                return Ok(true);
            }
            let inner = archive.reader(*i).map_err(|e| Error::BadPackage(e.to_string()))?;
            let mut reader = Counting { inner, done: &mut done, total, progress: &mut *progress, failed: None };
            adb.push_replacing(&mut reader, remote, 0o644, mtime).map_err(|e| reader.blame(e))?;
            Ok(false)
        })();
        match result {
            Ok(was_there) => reused += was_there as usize,
            Err(cause) => {
                return Err(Error::ObbIncomplete {
                    placed,
                    total: plan.obbs.len(),
                    file: remote.rsplit('/').next().unwrap_or(remote).to_string(),
                    cause: Box::new(cause),
                })
            }
        }
    }
    Ok(Installed { apks: plan.apks.len(), obbs: plan.obbs.len(), reused, bytes: total })
}

/// 建好数据包所在的目录，并看 `remote` 是不是已经放好了：大小一样、修改时间也是这个安装包的
/// （传的时候把修改时间设成了安装包文件的），就是上次从同一个安装包放进去的。
fn obb_in_place(adb: &Adb, remote: &str, size: u64, mtime: u32) -> Result<bool> {
    let dir = remote.rsplit_once('/').map_or("/sdcard", |(dir, _)| dir);
    let probe = format!("mkdir -p {} && {{ stat -c '%s %Y' {} 2>/dev/null || true; }}", quote(dir), quote(remote));
    let out = adb.shell(&probe)?;
    if out.exit_code.is_some_and(|code| code != 0) {
        let why = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(Error::Sync(format!("在安卓里建不了 {dir}：{why}")));
    }
    let text = out.stdout_text();
    let mut words = text.split_whitespace().map(str::parse::<u64>);
    Ok(mtime != 0
        && matches!((words.next(), words.next()), (Some(Ok(s)), Some(Ok(m))) if s == size && m == mtime as u64))
}

/// 分包里哪些要装、哪些要放到哪。
#[derive(Debug, PartialEq, Eq)]
struct Plan {
    /// 要在一个会话里一起装的 APK（包里的序号）。
    apks: Vec<usize>,
    /// OBB 数据包：包里的序号、在安卓里的完整路径。
    obbs: Vec<(usize, String)>,
}

fn plan(names: &[&str]) -> std::result::Result<Plan, String> {
    let file_name = |name: &str| name.rsplit('/').next().unwrap_or(name).to_string();
    // macOS 压缩时会带上 __MACOSX/ 和 ._ 开头的附属文件，名字也以 .apk 结尾，但不是安装包。
    let usable =
        |name: &str| !name.ends_with('/') && !name.starts_with("__MACOSX/") && !file_name(name).starts_with("._");
    let ends_with = |name: &str, ext: &str| name.to_ascii_lowercase().ends_with(ext);
    let candidates = names.iter().enumerate().filter(|(_, n)| usable(n) && ends_with(n, ".apk"));

    let apks: Vec<usize> = if names.contains(&"toc.pb") {
        // bundletool：splits/ 下是按设备配置拆开的包，全装上也没关系（安卓按设备挑用哪个），但不同「变体」
        // （文件名后缀 _2、_3……，各自针对一段安卓版本）不能混装：取编号最大的，也就是针对最新安卓的那组。
        // asset-slices/ 是游戏的资源包，跟着一起装。
        let splits: Vec<(usize, u32)> = candidates
            .filter(|(_, n)| n.starts_with("splits/") || n.starts_with("asset-slices/"))
            .map(|(i, n)| (i, variant(&file_name(n))))
            .collect();
        match splits.iter().map(|&(_, v)| v).max() {
            Some(best) => splits.iter().filter(|&&(_, v)| v == best).map(|&(i, _)| i).collect(),
            None => match names.iter().position(|n| *n == "universal.apk") {
                Some(i) => vec![i],
                None => return Err("这个 .apks 里没有能装的拆分包（只有给老版本安卓的独立安装包）".into()),
            },
        }
    } else {
        candidates.map(|(i, _)| i).collect()
    };
    if apks.is_empty() {
        return Err("里面没有 APK".into());
    }

    let mut obbs = Vec::new();
    for (i, name) in names.iter().enumerate().filter(|(_, n)| usable(n) && ends_with(n, ".obb")) {
        let remote = obb_destination(name).ok_or_else(|| {
            format!("认不出 {name} 该放在哪（应该叫 main.<版本号>.<包名>.obb，或者放在 Android/obb/<包名>/ 下）")
        })?;
        obbs.push((i, remote));
    }
    Ok(Plan { apks, obbs })
}

/// bundletool 的变体编号：`base-master_2.apk` 是 2，没有后缀是 1。
fn variant(file_name: &str) -> u32 {
    let stem = file_name.strip_suffix(".apk").unwrap_or(file_name);
    stem.rsplit_once('_')
        .filter(|(head, n)| !head.is_empty() && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|(_, n)| n.parse().ok())
        .unwrap_or(1)
}

/// OBB 在安卓里该放的完整路径：包里的路径是 `…/Android/obb/<包名>/<文件>` 就照着放，
/// 否则按文件名 `main.<版本号>.<包名>.obb` 里的包名放。
fn obb_destination(name: &str) -> Option<String> {
    let parts: Vec<&str> = name.split('/').collect();
    let file = *parts.last()?;
    if file.is_empty() || !file.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) {
        return None;
    }
    let n = parts.len();
    let in_tree = n >= 4 && parts[n - 4].eq_ignore_ascii_case("android") && parts[n - 3].eq_ignore_ascii_case("obb");
    let package = in_tree.then(|| parts[n - 2]).filter(|p| valid_package(p)).or_else(|| obb_package(file))?;
    Some(format!("/sdcard/Android/obb/{package}/{file}"))
}

/// 游戏数据包的文件名是 `main.<版本号>.<包名>.obb` 或 `patch.<版本号>.<包名>.obb`，游戏只在
/// `Android/obb/<包名>/` 下找它。认得出就返回包名。
pub fn obb_package(name: &str) -> Option<&str> {
    let rest = name.strip_suffix(".obb")?;
    let rest = rest.strip_prefix("main.").or_else(|| rest.strip_prefix("patch."))?;
    let (version, package) = rest.split_once('.')?;
    (!version.is_empty() && version.bytes().all(|b| b.is_ascii_digit()) && valid_package(package)).then_some(package)
}

fn valid_package(package: &str) -> bool {
    package.contains('.')
        && package.split('.').all(|part| !part.is_empty())
        && package.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
}

/// 会话里给每个 APK 起的名字：序号加原来的文件名（只留安全的字符），保证不重名。
fn split_name(index: usize, name: &str) -> String {
    let file = name.rsplit('/').next().unwrap_or(name);
    let safe: String =
        file.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' }).collect();
    format!("{index}_{safe}")
}

/// 边读边报进度；读包出的错记下来，好和传输出的错区分开。
struct Counting<'a, R> {
    inner: R,
    done: &'a mut u64,
    total: u64,
    progress: &'a mut dyn FnMut(u64, u64),
    failed: Option<String>,
}

impl<R> Counting<'_, R> {
    /// 传输失败时，如果其实是读安装包出的错（比如包损坏），报那个。
    fn blame(&self, error: Error) -> Error {
        match &self.failed {
            Some(why) => Error::BadPackage(why.clone()),
            None => error,
        }
    }
}

impl<R: Read> Read for Counting<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self.inner.read(buf) {
            Ok(n) => {
                *self.done += n as u64;
                (self.progress)(*self.done, self.total);
                Ok(n)
            }
            Err(e) => {
                self.failed = Some(e.to_string());
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan_of(names: &[&str]) -> std::result::Result<Plan, String> {
        plan(names)
    }

    #[test]
    fn xapk_installs_every_apk_and_places_its_obb() {
        let names = [
            "manifest.json",
            "icon.png",
            "com.example.game.apk",
            "config.arm64_v8a.apk",
            "config.xxhdpi.apk",
            "Android/obb/com.example.game/main.42.com.example.game.obb",
        ];
        assert_eq!(
            plan_of(&names).unwrap(),
            Plan {
                apks: vec![2, 3, 4],
                obbs: vec![(5, "/sdcard/Android/obb/com.example.game/main.42.com.example.game.obb".into())]
            }
        );
    }

    #[test]
    fn mac_resource_forks_are_skipped() {
        let names = ["base.apk", "__MACOSX/._base.apk", "split_config.en.apk", "._split_config.en.apk"];
        assert_eq!(plan_of(&names).unwrap().apks, [0, 2]);
    }

    #[test]
    fn bundletool_archives_pick_one_variant() {
        let names = [
            "toc.pb",
            "splits/base-master.apk",
            "splits/base-arm64_v8a.apk",
            "splits/base-master_2.apk",
            "splits/base-arm64_v8a_2.apk",
            "splits/base-xxhdpi_2.apk",
            "standalones/standalone-arm64_v8a_hdpi.apk",
        ];
        assert_eq!(plan_of(&names).unwrap().apks, [3, 4, 5]);
        assert_eq!(plan_of(&["toc.pb", "universal.apk"]).unwrap().apks, [1]);
        assert!(plan_of(&["toc.pb", "standalones/standalone-hdpi.apk"]).is_err());
    }

    #[test]
    fn archives_without_apks_or_with_unplaceable_obbs_are_refused() {
        assert!(plan_of(&["readme.txt", "data/"]).unwrap_err().contains("没有 APK"));
        assert!(plan_of(&["base.apk", "data.obb"]).unwrap_err().contains("data.obb"));
        // 目录名不像包名（可能想借路径做手脚）时不照目录放：按文件名认得出就按文件名放，认不出就不装。
        assert!(plan_of(&["base.apk", "Android/obb/bad;rm/data.obb"]).is_err());
        assert_eq!(
            plan_of(&["base.apk", "Android/obb/../x/main.1.a.b.obb"]).unwrap().obbs,
            [(1, "/sdcard/Android/obb/a.b/main.1.a.b.obb".to_string())]
        );
    }

    #[test]
    fn obbs_outside_the_android_tree_go_by_their_name() {
        assert_eq!(obb_destination("main.7.com.a.b.obb").unwrap(), "/sdcard/Android/obb/com.a.b/main.7.com.a.b.obb");
        assert_eq!(
            obb_destination("x/patch.7.com.a.b.obb").unwrap(),
            "/sdcard/Android/obb/com.a.b/patch.7.com.a.b.obb"
        );
        assert_eq!(obb_destination("ANDROID/OBB/com.a.b/data.obb").unwrap(), "/sdcard/Android/obb/com.a.b/data.obb");
    }

    #[test]
    fn obb_package_names_must_look_like_packages() {
        assert_eq!(obb_package("main.1.com.a.b.obb"), Some("com.a.b"));
        assert_eq!(obb_package("main.1.com..b.obb"), None);
        assert_eq!(obb_package("main.1.single.obb"), None);
        assert_eq!(obb_package("main.v1.com.example.obb"), None);
        assert_eq!(obb_package("main.1.com.a;rm -rf.obb"), None);
    }

    #[test]
    fn split_names_are_unique_and_safe() {
        assert_eq!(split_name(0, "splits/base-master.apk"), "0_base-master.apk");
        assert_eq!(split_name(3, "配置 1.apk"), "3____1.apk");
        assert_eq!(variant("base-arm64_v8a.apk"), 1);
        assert_eq!(variant("base-arm64_v8a_12.apk"), 12);
        assert_eq!(variant("_2.apk"), 1);
    }
}
