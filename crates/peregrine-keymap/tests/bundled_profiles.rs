//! 仓库里附带的示例键位方案必须始终能解析、没有校验问题。

use peregrine_keymap::Profile;

#[test]
fn bundled_profiles_are_valid() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../profiles");
    let mut count = 0;
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "json") {
            let text = std::fs::read_to_string(&path).unwrap();
            let profile = Profile::from_json(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            assert_eq!(profile.validate(), Vec::<String>::new(), "{}", path.display());
            // 再序列化一遍应得到等价的方案（字段名没有写错被悄悄忽略）。
            assert_eq!(Profile::from_json(&profile.to_json()).unwrap(), profile);
            count += 1;
        }
    }
    assert!(count >= 2, "应至少有两份示例方案");
}
