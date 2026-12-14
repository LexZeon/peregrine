//! 界面语言：简体中文和英文。
//!
//! 默认跟着系统走：系统的语言列表里有中文就用中文，否则英文。只看第一个不行：不少中文用户的 Mac 首选是英文、
//! 第二个才是中文（开发者的机器就是这样），他们原来看的一直是中文界面。启动器的「语言 / Language」和 macOS 菜单栏里都能换，
//! 换了马上生效，记在 `<PEREGRINE_HOME>/ui.json`（所有实例共用）。环境变量 `PEREGRINE_LANG`（`zh` / `en`）优先于这些。
//!
//! 文字直接写在用到的地方：`t!("快速启动", "Quick start")`，两种语言挨着，改一处不会忘了另一处。
//! 日志（`player.log`）不翻译，给开发者看。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, Ordering};

use serde::{Deserialize, Serialize};

/// 按当前界面语言二选一：`t!("中文", "English")`。两边可以是 `&str`，也可以是 `format!` 出来的 `String`
/// （只算选中的那一边）。
macro_rules! t {
    ($zh:expr, $en:expr $(,)?) => {
        if $crate::i18n::is_en() {
            $en
        } else {
            $zh
        }
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    Zh,
    En,
}

/// 用户选的：跟随系统，或者固定一种。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Choice {
    #[default]
    Auto,
    Zh,
    En,
}

impl Choice {
    pub const ALL: [Choice; 3] = [Choice::Auto, Choice::Zh, Choice::En];

    /// 菜单和下拉框里显示的名字：语言名用它自己的文字写，谁都认得出来。
    pub fn label(self) -> String {
        match self {
            Choice::Auto => {
                let system = match system() {
                    Lang::Zh => "简体中文",
                    Lang::En => "English",
                };
                t!(format!("跟随系统（{system}）"), format!("Follow system ({system})"))
            }
            Choice::Zh => "简体中文".into(),
            Choice::En => "English".into(),
        }
    }

    fn resolve(self) -> Lang {
        match self {
            Choice::Auto => system(),
            Choice::Zh => Lang::Zh,
            Choice::En => Lang::En,
        }
    }
}

/// 0 是中文（测试里默认中文，已有的断言不用改），1 是英文。
static CURRENT: AtomicU8 = AtomicU8::new(0);
/// 用户选的（`Choice::ALL` 里的下标）：`init` 时从 `ui.json` 读一次，之后跟着 `choose` 改，不再每帧读文件。
static CHOICE: AtomicU8 = AtomicU8::new(0);

pub fn is_en() -> bool {
    CURRENT.load(Ordering::Relaxed) == 1
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn lang() -> Lang {
    if is_en() {
        Lang::En
    } else {
        Lang::Zh
    }
}

fn apply(lang: Lang) {
    CURRENT.store(matches!(lang, Lang::En) as u8, Ordering::Relaxed);
}

/// 在 `main` 一开始调用：环境变量 > `ui.json` > 系统语言。
pub fn init() {
    let choice = load().language;
    remember(choice);
    apply(from_env().unwrap_or_else(|| choice.resolve()));
}

fn remember(choice: Choice) {
    let index = Choice::ALL.iter().position(|&c| c == choice).unwrap_or(0);
    CHOICE.store(index as u8, Ordering::Relaxed);
}

fn from_env() -> Option<Lang> {
    parse_tag(&std::env::var("PEREGRINE_LANG").ok()?)
}

/// 用户现在选的（启动器、菜单用来打勾）。
pub fn choice() -> Choice {
    Choice::ALL.get(CHOICE.load(Ordering::Relaxed) as usize).copied().unwrap_or_default()
}

/// 换语言：马上生效，并记下来（下次打开、别的实例也用它）。设了 `PEREGRINE_LANG` 时只在这次生效。
pub fn choose(choice: Choice) {
    remember(choice);
    apply(choice.resolve());
    let Some(path) = file() else { return };
    let ui = Ui { language: choice };
    let result = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(&path, serde_json::to_vec_pretty(&ui).unwrap_or_default()));
    if let Err(e) = result {
        log::warn!("界面语言存不下来（{}）：{e}", path.display());
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Ui {
    language: Choice,
}

fn file() -> Option<PathBuf> {
    Some(peregrine_runtime::paths::home()?.join("ui.json"))
}

fn load() -> Ui {
    file().and_then(|path| std::fs::read(path).ok()).and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
}

/// `zh`、`zh-Hans-CN`、`zh_CN.UTF-8` 都是中文；别的语言标签都按英文。
fn parse_tag(tag: &str) -> Option<Lang> {
    let tag = tag.trim().to_ascii_lowercase();
    if tag.is_empty() {
        return None;
    }
    Some(if tag.starts_with("zh") { Lang::Zh } else { Lang::En })
}

/// 系统的语言：列表里有中文就是中文。
fn system() -> Lang {
    if system_tags().iter().any(|tag| parse_tag(tag) == Some(Lang::Zh)) {
        Lang::Zh
    } else {
        Lang::En
    }
}

/// 系统的语言列表，按用户排的先后。
#[cfg(target_os = "macos")]
fn system_tags() -> Vec<String> {
    use std::ffi::{c_char, c_void};

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFLocaleCopyPreferredLanguages() -> *const c_void;
        fn CFArrayGetCount(array: *const c_void) -> isize;
        fn CFArrayGetValueAtIndex(array: *const c_void, index: isize) -> *const c_void;
        fn CFStringGetCString(string: *const c_void, buffer: *mut c_char, size: isize, encoding: u32) -> u8;
        fn CFRelease(object: *const c_void);
    }
    const UTF8: u32 = 0x0800_0100;
    let mut tags = Vec::new();
    // SAFETY：按 CoreFoundation 的约定用：Copy 来的数组最后 CFRelease，取出的字符串不归我们管。
    unsafe {
        let languages = CFLocaleCopyPreferredLanguages();
        if languages.is_null() {
            return tags;
        }
        for i in 0..CFArrayGetCount(languages) {
            let s = CFArrayGetValueAtIndex(languages, i);
            let mut buffer = [0 as c_char; 64];
            if !s.is_null() && CFStringGetCString(s, buffer.as_mut_ptr(), buffer.len() as isize, UTF8) != 0 {
                tags.push(std::ffi::CStr::from_ptr(buffer.as_ptr()).to_string_lossy().into_owned());
            }
        }
        CFRelease(languages);
    }
    tags
}

/// 别的系统先看 `LANG` 这类环境变量（Windows 上取系统界面语言的做法见 docs/windows.md）。
#[cfg(not(target_os = "macos"))]
fn system_tags() -> Vec<String> {
    ["LC_ALL", "LC_MESSAGES", "LANG", "LANGUAGE"]
        .iter()
        .filter_map(|v| std::env::var(v).ok())
        .flat_map(|v| v.split(':').map(str::to_string).collect::<Vec<_>>())
        .filter(|s| !s.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags() {
        assert_eq!(parse_tag("zh-Hans-CN"), Some(Lang::Zh));
        assert_eq!(parse_tag("zh_CN.UTF-8"), Some(Lang::Zh));
        assert_eq!(parse_tag("en-US"), Some(Lang::En));
        assert_eq!(parse_tag("ja-JP"), Some(Lang::En));
        assert_eq!(parse_tag(" "), None);
    }

    #[test]
    fn macro_picks_current_language() {
        // 测试默认中文（CURRENT 初始是 0）；别的测试也依赖这一点，这里不改全局状态。
        assert_eq!(lang(), Lang::Zh);
        assert_eq!(t!("中", "en"), "中");
    }

    #[test]
    fn choice_round_trips() {
        let json = serde_json::to_string(&Ui { language: Choice::En }).unwrap();
        assert_eq!(json, r#"{"language":"en"}"#);
        let ui: Ui = serde_json::from_str(r#"{"language":"zh"}"#).unwrap();
        assert_eq!(ui.language, Choice::Zh);
        let ui: Ui = serde_json::from_str("{}").unwrap();
        assert_eq!(ui.language, Choice::Auto);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn reads_system_language() {
        let tags = system_tags();
        assert!(!tags.is_empty() && tags.iter().all(|t| !t.is_empty()), "{tags:?}");
    }
}
