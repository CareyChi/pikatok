fn main() {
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
