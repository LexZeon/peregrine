//! 键位方案放在哪、怎么按游戏找。
//!
//! 用户的方案在 `<主目录>/keymaps/`（macOS 是 `~/.peregrine/keymaps`，Windows 是 `%LOCALAPPDATA%\Peregrine\keymaps`），
//! 一个游戏一个 JSON 文件，按包名命名；键位编辑存的也是这里，所有实例共用。安卓里切到哪个应用，就用 `package`
//! 和它一样的方案；没有的话不映射（键盘原样给安卓，打字不受影响）。另外内置几份模板，新建方案时从模板开始。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use peregrine_keymap::Profile;

const TEMPLATES: [&str; 3] = [
    include_str!("../../../profiles/action-template.json"),
    include_str!("../../../profiles/fps-template.json"),
    include_str!("../../../profiles/moba-template.json"),
];

/// 模板文件里写的是中文；英文界面时换成这里的名字和说明（按 [`TEMPLATES`] 的顺序）。
const TEMPLATES_EN: [(&str, &str); 3] = [
    (
        "Action game template",
        "Move with WASD or the left stick. Press Alt for mouse look (mouse turns the camera, left click attacks, \
         right click dodges); the right stick turns the camera any time. Buttons follow the usual layout of landscape \
         action games (Zenless Zone Zero, Genshin Impact and the like): drag each one onto the matching button in the game.",
    ),
    (
        "Shooter template",
        "Move with WASD, press ` for mouse look, left click fires. Positions follow the usual layout of landscape \
         mobile shooters: adjust them to the game's buttons.",
    ),
    (
        "MOBA template",
        "Move with WASD. Q / E / R are aimed skills: hold, point with the mouse, release to cast. Space is the basic \
         attack. Positions follow the usual layout of landscape MOBAs: adjust them to the game.",
    ),
];

pub fn templates() -> Vec<Profile> {
    TEMPLATES
        .iter()
        .zip(TEMPLATES_EN)
        .filter_map(|(text, (name, description))| {
            let mut profile = Profile::from_json(text).ok()?;
            if crate::i18n::is_en() {
                profile.name = name.into();
                profile.description = description.into();
            }
            Some(profile)
        })
        .collect()
}

/// 不映射任何键的方案：鼠标左键直接点画面，键盘原样传给安卓。
pub fn empty(name: &str, package: Option<String>, aspect: f32) -> Profile {
    Profile { name: name.into(), package, description: String::new(), aspect, mappings: Vec::new() }
}

/// 认得的游戏：中文名、英文名、新建方案时先套哪个模板（[`templates`] 里的下标：动作类、射击类、MOBA）。
fn known_game(package: &str) -> Option<(&'static str, &'static str, usize)> {
    Some(match package {
        "com.miHoYo.Nap" | "com.HoYoverse.Nap" => ("绝区零", "Zenless Zone Zero", 0),
        "com.miHoYo.Yuanshen" | "com.miHoYo.GenshinImpact" => ("原神", "Genshin Impact", 0),
        "com.miHoYo.hkrpg" | "com.HoYoverse.hkrpgoversea" => ("崩坏：星穹铁道", "Honkai: Star Rail", 0),
        "com.kurogame.mingchao" => ("鸣潮", "Wuthering Waves", 0),
        "com.tencent.tmgp.pubgmhd" => ("和平精英", "Peacekeeper Elite", 1),
        "com.tencent.tmgp.sgame" => ("王者荣耀", "Honor of Kings", 2),
        "com.tencent.lolm" => ("英雄联盟手游", "League of Legends: Wild Rift", 2),
        _ => return None,
    })
}

/// 常见游戏的名字（跟界面语言），新建方案时用它当名字（认不出来就用包名）。
pub fn game_name(package: &str) -> Option<&'static str> {
    known_game(package).map(|(zh, en, _)| t!(zh, en))
}

/// 给用户看的应用名：认得的游戏用游戏名，桌面叫「桌面」，其余用包名。
pub fn display_name(package: &str) -> String {
    match package {
        "com.android.launcher3" | "com.google.android.apps.nexuslauncher" => t!("桌面", "Home screen").into(),
        p => game_name(p).map_or_else(|| p.to_string(), str::to_string),
    }
}

/// 常见游戏新建方案时先套哪个模板（[`templates`] 里的下标）。
pub fn suggested_template(package: &str) -> Option<usize> {
    known_game(package).map(|(_, _, template)| template)
}

pub struct Store {
    dir: Option<PathBuf>,
    profiles: Vec<(PathBuf, Profile)>,
}

impl Store {
    pub fn load() -> Store {
        let dir = peregrine_runtime::paths::home().map(|home| home.join("keymaps"));
        let mut profiles = Vec::new();
        if let Some(entries) = dir.as_deref().and_then(|d| std::fs::read_dir(d).ok()) {
            for path in entries.flatten().map(|e| e.path()) {
                if path.extension().is_none_or(|e| e != "json") {
                    continue;
                }
                match std::fs::read_to_string(&path)
                    .map_err(anyhow::Error::from)
                    .and_then(|t| Ok(Profile::from_json(&t)?))
                {
                    Ok(profile) => profiles.push((path, profile)),
                    Err(e) => log::warn!("键位方案 {} 读不了：{e:#}", path.display()),
                }
            }
        }
        profiles.sort_by(|a, b| a.0.cmp(&b.0));
        Store { dir, profiles }
    }

    pub fn for_package(&self, package: &str) -> Option<&Profile> {
        self.profiles.iter().map(|(_, p)| p).find(|p| p.package.as_deref() == Some(package))
    }

    /// 存一份方案（同一个游戏的覆盖掉），返回文件路径。
    pub fn save(&mut self, profile: &Profile) -> Result<PathBuf> {
        let dir = self.dir.clone().context("找不到主目录，键位方案没地方存")?;
        std::fs::create_dir_all(&dir).with_context(|| format!("创建 {}", dir.display()))?;
        let stem = profile.package.clone().unwrap_or_else(|| profile.name.clone());
        let path = dir.join(format!("{}.json", file_stem(&stem)));
        write_atomically(&path, profile.to_json().as_bytes())?;
        self.profiles.retain(|(p, old)| *p != path && (profile.package.is_none() || old.package != profile.package));
        self.profiles.push((path.clone(), profile.clone()));
        Ok(path)
    }

    /// 删掉某个游戏的方案（回到不映射）。
    pub fn remove(&mut self, package: &str) -> Result<()> {
        for (path, _) in self.profiles.iter().filter(|(_, p)| p.package.as_deref() == Some(package)) {
            std::fs::remove_file(path).with_context(|| format!("删除 {}", path.display()))?;
        }
        self.profiles.retain(|(_, p)| p.package.as_deref() != Some(package));
        Ok(())
    }
}

/// 包名、方案名 → 文件名：只留字母数字和 `.-_`，其余换成 `_`（中文名的方案也能存）。
fn file_stem(name: &str) -> String {
    let stem: String =
        name.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' }).collect();
    if stem.trim_matches(['_', '.']).is_empty() {
        "keymap".into()
    } else {
        stem
    }
}

/// 先写临时文件再改名：写到一半断电也不会留下半个文件。
fn write_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, bytes).with_context(|| format!("写入 {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("改名为 {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates_parse() {
        let names: Vec<String> = templates().into_iter().map(|p| p.name).collect();
        assert_eq!(names.len(), TEMPLATES.len(), "{names:?}");
    }

    #[test]
    fn file_names_are_safe() {
        assert_eq!(file_stem("com.miHoYo.Nap"), "com.miHoYo.Nap");
        assert_eq!(file_stem("../x"), ".._x");
        assert_eq!(file_stem("绝区零"), "keymap");
    }

    #[test]
    fn saves_and_finds_by_package() {
        let dir = std::env::temp_dir().join(format!("peregrine-keymaps-{}", std::process::id()));
        let mut store = Store { dir: Some(dir.clone()), profiles: Vec::new() };
        let mut profile = empty("绝区零", Some("com.miHoYo.Nap".into()), 16.0 / 9.0);
        store.save(&profile).unwrap();
        profile.description = "第二版".into();
        let path = store.save(&profile).unwrap();
        assert_eq!(store.profiles.len(), 1, "同一个游戏只留一份");
        assert_eq!(store.for_package("com.miHoYo.Nap").unwrap().description, "第二版");
        assert!(path.ends_with("com.miHoYo.Nap.json"));
        let reloaded = Profile::from_json(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(reloaded, profile);
        store.remove("com.miHoYo.Nap").unwrap();
        assert!(store.for_package("com.miHoYo.Nap").is_none() && !path.exists());
        let _ = std::fs::remove_dir_all(dir);
    }
}
