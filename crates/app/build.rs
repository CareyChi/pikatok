fn main() {
    copy_builtin_data();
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

/// 把内置插件清单与价格表复制到构建输出目录的 `data/builtin`，与发行包布局一致。
fn copy_builtin_data() {
    use std::{env, fs, io, path::Path};

    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let plugins = manifest_dir.join("../../plugins");
    let prices = manifest_dir.join("../pricing/data/prices.json");
    println!("cargo:rerun-if-changed={}", plugins.display());
    println!("cargo:rerun-if-changed={}", prices.display());

    // OUT_DIR 位于 <输出目录>/build/ 之下，层数随 cargo 版本不同。
    let out_dir = env::var_os("OUT_DIR").expect("缺少 OUT_DIR");
    let target = Path::new(&out_dir)
        .ancestors()
        .find(|path| path.ends_with("build"))
        .and_then(Path::parent)
        .expect("OUT_DIR 不在 build 目录下");
    // 只删除 data/builtin：便携模式下 data/ 是用户数据目录。
    let builtin = target.join("data/builtin");
    match fs::remove_dir_all(&builtin) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            panic!("删除 {} 失败：{error}", builtin.display())
        }
        _ => {}
    }
    fs::create_dir_all(builtin.join("plugins")).expect("创建内置数据目录失败");
    fs::copy(&prices, builtin.join("prices.json")).expect("复制内置价格表失败");
    for entry in fs::read_dir(&plugins).expect("读取内置插件目录失败") {
        let entry = entry.expect("读取内置插件目录项失败");
        let manifest = entry.path().join("plugin.toml");
        if manifest.is_file() {
            let directory = builtin.join("plugins").join(entry.file_name());
            fs::create_dir(&directory).expect("创建内置插件目录失败");
            fs::copy(manifest, directory.join("plugin.toml")).expect("复制内置插件清单失败");
        }
    }
}
