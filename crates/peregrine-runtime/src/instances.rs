//! 多台安卓：实例目录的名字、列表和锁。
//!
//! 一台安卓就是一个实例目录（用户数据盘、系统盘的写时复制层、设置、日志）。放在 `<PEREGRINE_HOME>/instances/<名字>`
//! 下的可以只用名字称呼（命令行的 `-i 名字`、播放器的启动器），别处的目录照样用路径。
//!
//! 同一个实例同时只能有一台虚拟机：两台一起写同一块用户数据盘，文件系统就坏了。虚拟机运行期间独占
//! 实例目录里的 `lock` 文件（操作系统的文件锁，进程不管怎么退出都会自动放开，不会留下「假的占用」），
//! 里面写着进程号。复制、改名、删除也先拿这把锁，免得对着正在运行的那台动手。

use std::fs::{File, OpenOptions};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use anyhow::{bail, Context, Result};

/// 锁文件名。
const LOCK: &str = "lock";
// 拿着锁的进程号另放一个文件：Windows 的文件锁是强制锁，锁住的文件别的句柄读不了。
const PID: &str = "lock.pid";
/// 复制实例时不带过去的：运行时的东西和日志。
const NOT_COPIED: &[&str] = &[LOCK, PID, "run.json", "logs", "player.log", "player.old.log"];

/// 放实例的目录：`<PEREGRINE_HOME>/instances`。
pub fn root() -> Option<PathBuf> {
    Some(crate::paths::home()?.join("instances"))
}

/// 实例名能不能用：1 到 40 个字，不以点开头，不含路径分隔符和控制字符（中文可以）。
pub fn check_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() {
        return Err("名字不能是空的");
    }
    if name.chars().count() > 40 {
        return Err("名字最多 40 个字");
    }
    if name.starts_with('.') {
        return Err("名字不能以点开头");
    }
    if name.trim() != name {
        return Err("名字前后不能有空格");
    }
    if name.chars().any(|c| matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control()) {
        return Err("名字里不能有 / \\ : * ? \" < > | 这些字符");
    }
    Ok(())
}

/// 命令行、设置里给的实例：只是一个名字（没有路径分隔符）时指 `instances/<名字>`，否则按路径算。
pub fn resolve(given: &Path) -> PathBuf {
    let mut parts = given.components();
    if let (Some(Component::Normal(name)), None) = (parts.next(), parts.next()) {
        if let (Some(name), Some(root)) = (name.to_str(), root()) {
            if check_name(name).is_ok() {
                return root.join(name);
            }
        }
    }
    given.to_path_buf()
}

/// 一台安卓。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Instance {
    pub name: String,
    pub dir: PathBuf,
    /// 正在运行时是它的进程号（读不到进程号时是 0）。
    pub running: Option<u32>,
    /// 在硬盘上实际占了多少字节（盘是稀疏文件，比看上去小得多）。
    pub disk_bytes: u64,
    /// 上次用的时间：设置、用户数据盘里最晚改过的那个。
    pub used: Option<SystemTime>,
}

/// `instances` 下的所有实例，最近用过的在前。
pub fn list() -> Vec<Instance> {
    let Some(root) = root() else { return Vec::new() };
    list_in(&root)
}

fn list_in(root: &Path) -> Vec<Instance> {
    let Ok(entries) = std::fs::read_dir(root) else { return Vec::new() };
    let mut all: Vec<Instance> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            check_name(&name).ok()?;
            Some(describe(&name, &e.path()))
        })
        .collect();
    all.sort_by(|a, b| b.used.cmp(&a.used).then_with(|| a.name.cmp(&b.name)));
    all
}

/// 看一眼一个实例目录。
pub fn describe(name: &str, dir: &Path) -> Instance {
    let used = ["player.json", "userdata.img", "run.json"]
        .iter()
        .filter_map(|f| std::fs::metadata(dir.join(f)).and_then(|m| m.modified()).ok())
        .max();
    Instance { name: name.to_string(), dir: dir.to_path_buf(), running: running(dir), disk_bytes: disk_bytes(dir), used }
}

/// 这台安卓是不是正在运行：有人拿着它的锁。返回那个进程的进程号（读不到时是 0）。
pub fn running(dir: &Path) -> Option<u32> {
    let file = OpenOptions::new().read(true).open(dir.join(LOCK)).ok()?;
    match file.try_lock() {
        Ok(()) => None,
        Err(std::fs::TryLockError::WouldBlock) => Some(holder(dir).unwrap_or(0)),
        Err(std::fs::TryLockError::Error(_)) => None,
    }
}

fn disk_bytes(dir: &Path) -> u64 {
    fn walk(dir: &Path) -> u64 {
        let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
        entries
            .flatten()
            .map(|e| match e.metadata() {
                Ok(m) if m.is_dir() => walk(&e.path()),
                Ok(m) => allocated(&m),
                Err(_) => 0,
            })
            .sum()
    }
    walk(dir)
}

#[cfg(unix)]
fn allocated(meta: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.blocks() * 512
}

#[cfg(not(unix))]
fn allocated(meta: &std::fs::Metadata) -> u64 {
    meta.len()
}

/// 独占一个实例目录：虚拟机运行期间、复制改名删除期间拿着，放掉（drop）时自动解开。
pub struct Lock {
    _file: File,
}

impl Lock {
    /// 拿锁；别人拿着时报错，说清楚是哪个进程。目录不存在时建出来。
    pub fn acquire(dir: &Path) -> Result<Lock> {
        std::fs::create_dir_all(dir).with_context(|| format!("创建实例目录 {}", dir.display()))?;
        let path = dir.join(LOCK);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("打开 {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                let who = match holder(dir) {
                    Some(pid) => format!("进程 {pid}"),
                    None => "另一个进程".to_string(),
                };
                bail!("这台安卓（{}）已经在运行了（{who}）：同一台不能同时开两次", dir.display());
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(e).with_context(|| format!("锁 {}", path.display())),
        }
        // 拿到锁以后才写进程号：没拿到的那一方不会改掉它。
        let pid = dir.join(PID);
        std::fs::write(&pid, std::process::id().to_string()).with_context(|| format!("写 {}", pid.display()))?;
        Ok(Lock { _file: file })
    }
}

/// 锁的主人记下的进程号。
fn holder(dir: &Path) -> Option<u32> {
    std::fs::read_to_string(dir.join(PID)).ok()?.trim().parse().ok()
}

/// 新建一台空的安卓（只建目录，第一次启动时才建盘）。返回它的目录。
pub fn create(name: &str) -> Result<PathBuf> {
    check_name(name).map_err(anyhow::Error::msg)?;
    let root = root().context("找不到主目录")?;
    create_in(&root, name)
}

fn create_in(root: &Path, name: &str) -> Result<PathBuf> {
    let dir = root.join(name);
    if dir.exists() {
        bail!("已经有一台叫「{name}」的安卓了");
    }
    std::fs::create_dir_all(&dir).with_context(|| format!("创建 {}", dir.display()))?;
    Ok(dir)
}

/// 复制一台安卓（装的应用、数据、设置都带过去）。APFS 上是写时复制：几十 GB 的盘也是一瞬间、
/// 不多占硬盘，之后两边各改各的。正在运行的不能复制（盘在变）。
pub fn copy(from: &Path, name: &str) -> Result<PathBuf> {
    check_name(name).map_err(anyhow::Error::msg)?;
    let root = root().context("找不到主目录")?;
    copy_in(&root, from, name)
}

fn copy_in(root: &Path, from: &Path, name: &str) -> Result<PathBuf> {
    let _lock = Lock::acquire(from)?;
    let to = root.join(name);
    if to.exists() {
        bail!("已经有一台叫「{name}」的安卓了");
    }
    // 先复制到旁边的临时目录，全部成功才改名：中途失败不留下半台。
    let partial = root.join(format!(".{name}.copying"));
    let _ = std::fs::remove_dir_all(&partial);
    let result = copy_dir(from, &partial, true).and_then(|()| {
        std::fs::rename(&partial, &to).with_context(|| format!("把 {} 改名成 {}", partial.display(), to.display()))
    });
    if let Err(e) = result {
        let _ = std::fs::remove_dir_all(&partial);
        return Err(e);
    }
    Ok(to)
}

fn copy_dir(from: &Path, to: &Path, top: bool) -> Result<()> {
    std::fs::create_dir_all(to).with_context(|| format!("创建 {}", to.display()))?;
    for entry in std::fs::read_dir(from).with_context(|| format!("读 {}", from.display()))? {
        let entry = entry?;
        let name = entry.file_name();
        if top && NOT_COPIED.iter().any(|skip| name == *skip) {
            continue;
        }
        let (src, dst) = (entry.path(), to.join(&name));
        if entry.file_type()?.is_dir() {
            copy_dir(&src, &dst, false)?;
        } else {
            // macOS 上 std::fs::copy 先试 clonefile：同一个 APFS 卷里是写时复制，稀疏的盘也不会被填满。
            std::fs::copy(&src, &dst).with_context(|| format!("复制 {}", src.display()))?;
        }
    }
    Ok(())
}

/// 给一台安卓改名。正在运行的不能改。返回新目录。
pub fn rename(dir: &Path, name: &str) -> Result<PathBuf> {
    check_name(name).map_err(anyhow::Error::msg)?;
    let parent = dir.parent().context("实例目录没有上一级")?;
    let to = parent.join(name);
    if to.exists() {
        bail!("已经有一台叫「{name}」的安卓了");
    }
    let lock = Lock::acquire(dir)?;
    // 锁文件跟着目录一起走；先放开再改名，Windows 上开着的文件所在目录改不了名。
    drop(lock);
    std::fs::rename(dir, &to).with_context(|| format!("把 {} 改名成 {}", dir.display(), to.display()))?;
    Ok(to)
}

/// 永久删除一台安卓（装的应用、数据都没了）。正在运行的不能删。
pub fn delete(dir: &Path) -> Result<()> {
    let lock = Lock::acquire(dir)?;
    drop(lock);
    std::fs::remove_dir_all(dir).with_context(|| format!("删除 {}", dir.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Seek, Write};

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("peregrine-instances-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn names_are_checked() {
        for good in ["default", "游戏", "work-2", "a b"] {
            assert_eq!(check_name(good), Ok(()), "{good}");
        }
        for bad in ["", ".hidden", "a/b", "a\\b", " x", "x ", "a:b", "tab\t"] {
            assert!(check_name(bad).is_err(), "{bad:?}");
        }
        assert!(check_name(&"长".repeat(41)).is_err());
    }

    #[test]
    fn a_bare_name_means_an_instance_and_a_path_stays_a_path() {
        let root = root().unwrap();
        assert_eq!(resolve(Path::new("game")), root.join("game"));
        assert_eq!(resolve(Path::new("./game")), PathBuf::from("./game"));
        assert_eq!(resolve(Path::new("/tmp/x")), PathBuf::from("/tmp/x"));
        assert_eq!(resolve(Path::new("a/b")), PathBuf::from("a/b"));
        assert_eq!(resolve(Path::new(".")), PathBuf::from("."));
    }

    #[test]
    fn one_instance_runs_once() {
        let dir = scratch("lock");
        assert_eq!(running(&dir), None);
        let lock = Lock::acquire(&dir).unwrap();
        assert_eq!(running(&dir), Some(std::process::id()));
        let err = Lock::acquire(&dir).err().unwrap().to_string();
        assert!(err.contains("已经在运行") && err.contains(&std::process::id().to_string()), "{err}");
        assert!(delete(&dir).is_err(), "运行中不能删");
        drop(lock);
        assert_eq!(running(&dir), None, "放开以后就不算在运行");
        let _again = Lock::acquire(&dir).unwrap();
        drop(_again);
        delete(&dir).unwrap();
        assert!(!dir.exists());
    }

    #[test]
    fn copies_carry_the_data_but_not_the_runtime_files_and_listing_sees_them() {
        let root = scratch("copy");
        let a = create_in(&root, "a").unwrap();
        assert!(create_in(&root, "a").is_err(), "重名");
        std::fs::write(a.join("player.json"), "{}").unwrap();
        std::fs::create_dir_all(a.join("logs")).unwrap();
        std::fs::write(a.join("logs/hvc0-kernel.log"), "x").unwrap();
        std::fs::write(a.join("player.log"), "x").unwrap();
        // 稀疏的大盘：只在 1 GiB 处写了一点。
        let disk = File::create(a.join("userdata.img")).unwrap();
        disk.set_len(4 << 30).unwrap();
        drop(disk);
        let mut disk = OpenOptions::new().write(true).open(a.join("userdata.img")).unwrap();
        disk.seek(std::io::SeekFrom::Start(1 << 30)).unwrap();
        disk.write_all(b"peregrine").unwrap();
        drop(disk);

        let b = copy_in(&root, &a, "b").unwrap();
        assert_eq!(std::fs::metadata(b.join("userdata.img")).unwrap().len(), 4 << 30);
        let mut back = File::open(b.join("userdata.img")).unwrap();
        back.seek(std::io::SeekFrom::Start(1 << 30)).unwrap();
        let mut word = [0u8; 9];
        back.read_exact(&mut word).unwrap();
        assert_eq!(&word, b"peregrine");
        // Windows 上里面有文件开着的目录改不了名，后面要改 b 的名字。
        drop(back);
        assert!(b.join("player.json").exists());
        assert!(!b.join("logs").exists() && !b.join("player.log").exists() && !b.join(LOCK).exists() && !b.join(PID).exists());
        // APFS 的克隆不多占盘；Windows 上 disk_bytes 还只是文件长度，不量这一条。
        #[cfg(target_os = "macos")]
        assert!(disk_bytes(&b) < 64 << 20, "稀疏盘复制后还是稀疏的：{}", disk_bytes(&b));
        assert!(copy_in(&root, &a, "b").is_err(), "重名");

        let running_a = Lock::acquire(&a).unwrap();
        assert!(copy_in(&root, &a, "c").is_err(), "运行中不能复制");
        let names: Vec<_> = list_in(&root).into_iter().map(|i| (i.name, i.running.is_some())).collect();
        assert_eq!(names.len(), 2);
        assert!(names.contains(&("a".into(), true)) && names.contains(&("b".into(), false)), "{names:?}");
        drop(running_a);
        assert!(!root.join(".c.copying").exists(), "失败的复制不留半台");

        let c = rename(&b, "c").unwrap();
        assert!(c.join("userdata.img").exists() && !b.exists());
        assert!(rename(&c, "a").is_err(), "重名");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
