fn main() {
    embed_plugins();
    println!("cargo:rerun-if-changed=assets/windows/pikatok.manifest");

    let is_windows_msvc = std::env::var("CARGO_CFG_TARGET_OS").ok().as_deref() == Some("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").ok().as_deref() == Some("msvc");

    if is_windows_msvc {
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("assets/windows/pikatok.manifest");

        println!("cargo:rustc-link-arg-bin=pikatok=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bin=pikatok=/MANIFESTINPUT:{}",
            manifest.display()
        );
    }
}

fn embed_plugins() {
    use std::{env, fmt::Write, fs, path::Path};

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins");
    println!("cargo:rerun-if-changed={}", root.display());
    let mut entries = fs::read_dir(&root)
        .expect("读取内置插件目录失败")
        .map(|entry| entry.expect("读取内置插件目录项失败"))
        .filter(|entry| entry.path().is_dir() && entry.path().join("plugin.toml").is_file())
        .collect::<Vec<_>>();
    entries.sort_by_key(std::fs::DirEntry::file_name);

    let mut source = String::from("pub const BUILTIN_PLUGINS: &[(&str, &str)] = &[\n");
    for entry in entries {
        let name = entry
            .file_name()
            .into_string()
            .expect("插件目录名不是 UTF-8");
        let manifest = entry.path().join("plugin.toml");
        println!("cargo:rerun-if-changed={}", manifest.display());
        writeln!(
            source,
            "({name:?}, include_str!({:?})),",
            manifest.to_str().expect("插件路径不是 UTF-8")
        )
        .expect("生成内置插件清单失败");
    }
    source.push_str("];\n");
    fs::write(
        Path::new(&env::var_os("OUT_DIR").expect("缺少 OUT_DIR")).join("builtin_plugins.rs"),
        source,
    )
    .expect("写入内置插件清单失败");
}
