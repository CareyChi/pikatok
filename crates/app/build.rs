fn main() {
    copy_builtin_data();
    println!("cargo:rerun-if-changed=assets/windows/pikatok.manifest");
    println!("cargo:rerun-if-changed=assets/windows/pikatok.ico");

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

        // exe 图标：链接器直接接收 .res，不经 rc.exe。
        let icon = std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/windows/pikatok.ico"),
        )
        .expect("读取程序图标失败");
        let resource = std::path::Path::new(&std::env::var_os("OUT_DIR").expect("缺少 OUT_DIR"))
            .join("pikatok-icon.res");
        std::fs::write(&resource, icon_resource(&icon)).expect("写入程序图标资源失败");
        println!("cargo:rustc-link-arg-bin=pikatok={}", resource.display());
    }
}

/// 把 `.ico` 转为 `.res`：每个图像一条 RT_ICON，再一条 ID 为 1 的 RT_GROUP_ICON，语言 0。
fn icon_resource(ico: &[u8]) -> Vec<u8> {
    const RT_ICON: u16 = 3;
    const RT_GROUP_ICON: u16 = 14;

    /// 按序号类型与序号名称追加一条资源：32 字节资源头，数据按 4 字节对齐。
    fn push(resources: &mut Vec<u8>, kind: u16, id: u16, data: &[u8]) {
        resources.extend((data.len() as u32).to_le_bytes());
        resources.extend(32_u32.to_le_bytes());
        for value in [0xffff, kind, 0xffff, id] {
            resources.extend(value.to_le_bytes());
        }
        // 数据版本、内存标志、语言、版本与特征均为 0。
        resources.extend([0; 16]);
        resources.extend(data);
        resources.resize(resources.len().next_multiple_of(4), 0);
    }

    let u16_at = |at: usize| u16::from_le_bytes([ico[at], ico[at + 1]]);
    let u32_at = |at: usize| u32::from(u16_at(at)) | u32::from(u16_at(at + 2)) << 16;

    let mut resources = Vec::new();
    // .res 以一条全零的空资源开头。
    push(&mut resources, 0, 0, &[]);
    // 图标组的目录头与 .ico 相同；目录项的前 12 字节也相同，末尾的文件偏移换成资源序号。
    let count = u16_at(4);
    let mut group = ico[..6].to_vec();
    for index in 0..count {
        let entry = 6 + usize::from(index) * 16;
        let length = u32_at(entry + 8) as usize;
        let offset = u32_at(entry + 12) as usize;
        let id = index + 1;
        push(&mut resources, RT_ICON, id, &ico[offset..offset + length]);
        group.extend(&ico[entry..entry + 12]);
        group.extend(id.to_le_bytes());
    }
    push(&mut resources, RT_GROUP_ICON, 1, &group);
    resources
}

/// 把内置插件清单与价格表复制到构建输出目录的 `data/builtin`，与发行包布局一致。
fn copy_builtin_data() {
    use std::{env, fs, io, path::Path};

    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let plugins = manifest_dir.join("../../plugins");
    let prices = manifest_dir.join("../pricing/data/prices.json");
    println!("cargo:rerun-if-changed={}", plugins.display());
    println!("cargo:rerun-if-changed={}", prices.display());
    let holidays = manifest_dir.join("../pricing/data/holidays.json");
    println!("cargo:rerun-if-changed={}", holidays.display());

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
    fs::copy(&holidays, builtin.join("holidays.json")).expect("复制内置节假日表失败");
    let mut inventory = vec![
        ("prices.json".to_owned(), prices),
        ("holidays.json".to_owned(), holidays),
    ];
    for entry in fs::read_dir(&plugins).expect("读取内置插件目录失败") {
        let entry = entry.expect("读取内置插件目录项失败");
        let manifest = entry.path().join("plugin.toml");
        if manifest.is_file() {
            let name = entry
                .file_name()
                .into_string()
                .expect("插件目录名不是 UTF-8");
            let directory = builtin.join("plugins").join(&name);
            fs::create_dir(&directory).expect("创建内置插件目录失败");
            fs::copy(&manifest, directory.join("plugin.toml")).expect("复制内置插件清单失败");
            inventory.push((format!("plugins/{name}/plugin.toml"), manifest));
        }
    }
    // 内置清单应与 CI 发布的文件逐字匹配；表由已编译的这个版本持有，
    // 不依赖可能因崩溃而被截断或因替换而不再可信的磁盘清单。
    assert!(inventory.len() > 2, "缺少内置插件清单");
    inventory.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let mut generated = String::from("const UPDATE_INVENTORY: &[(&str, &[u8])] = &[\n");
    for (relative, source) in inventory {
        use std::fmt::Write as _;
        let source = source.to_str().expect("内置资源路径不是 UTF-8");
        writeln!(generated, "    ({relative:?}, include_bytes!({source:?})),").unwrap();
    }
    generated.push_str("];\n");
    fs::write(Path::new(&out_dir).join("update_inventory.rs"), generated)
        .expect("写入更新资源清单失败");
}
