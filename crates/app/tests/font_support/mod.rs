use std::{cell::OnceCell, env, fs, path::PathBuf};

use i_slint_core::textlayout::sharedparley::fontique::{
    Collection, CollectionOptions, FamilyId, GenericFamily, Script,
};
use serde::Deserialize;

#[derive(Deserialize)]
struct Profile {
    files: Vec<PathBuf>,
    system_ui: Vec<String>,
    sans_serif: Vec<String>,
    monospace: Vec<String>,
    han_fallback: Vec<String>,
}

fn family_ids(collection: &mut Collection, names: &[String]) -> Vec<FamilyId> {
    names
        .iter()
        .map(|name| {
            collection
                .family_id(name)
                .unwrap_or_else(|| panic!("隔离字体集合缺少字体家族：{name}"))
        })
        .collect()
}

/// 在当前测试线程安装平台之前调用；不指定配置时保留原生字体发现。
pub fn install() {
    thread_local! { static INSTALLED: OnceCell<()> = const { OnceCell::new() }; }
    INSTALLED.with(|installed| {
        installed.get_or_init(|| {
            let Some(profile_name) = env::var_os("PIKATOK_TEST_FONT_PROFILE") else {
                return;
            };
            let root = env::var_os("PIKATOK_TEST_FONT_ROOT").expect("隔离字体集合需要字体根目录");
            let dir = PathBuf::from(root).join(&profile_name);
            let profile: Profile = serde_json::from_slice(
                &fs::read(dir.join("profile.json")).expect("读取隔离字体配置"),
            )
            .expect("解析隔离字体配置");
            let mut collection = Collection::new(CollectionOptions {
                system_fonts: false,
                ..Default::default()
            });
            for file in &profile.files {
                let bytes = fs::read(dir.join(file))
                    .unwrap_or_else(|e| panic!("读取隔离字体 {}：{e}", file.display()));
                assert!(
                    !collection.register_fonts(bytes.into(), None).is_empty(),
                    "文件没有可注册的字体：{}",
                    file.display()
                );
            }
            for (generic, names) in [
                (GenericFamily::SystemUi, &profile.system_ui),
                (GenericFamily::SansSerif, &profile.sans_serif),
                (GenericFamily::Monospace, &profile.monospace),
            ] {
                let ids = family_ids(&mut collection, names);
                collection.set_generic_families(generic, ids.into_iter());
            }
            let han = family_ids(&mut collection, &profile.han_fallback);
            assert!(collection.set_fallbacks(Script::from_bytes(*b"Hani"), han.into_iter()));
            i_slint_core::font_collection::supply(collection)
                .expect("须在平台初始化前注入隔离字体");
        });
    });
}
