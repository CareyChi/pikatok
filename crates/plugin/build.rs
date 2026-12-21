use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    // 仅从构建源码树读取受审的能力，运行时插件无权自行添加白名单。
    let plugins = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../plugins");
    println!("cargo:rerun-if-changed={}", plugins.display());
    let mut trusted = BTreeSet::new();
    for entry in fs::read_dir(plugins).expect("读取内置插件目录") {
        let dir = entry.expect("读取内置插件").path();
        if !dir.is_dir() {
            continue;
        }
        println!("cargo:rerun-if-changed={}", dir.display());
        let path = dir.join("quota-command.allow.json");
        if !path.is_file() {
            continue;
        }
        println!("cargo:rerun-if-changed={}", path.display());
        let data = fs::read(path).expect("读取额度命令能力");
        let rules: Vec<serde_json::Value> =
            serde_json::from_slice(&data).expect("解析额度命令能力");
        for rule in rules {
            let fields = rule.as_object().expect("额度命令能力须为对象");
            assert_eq!(fields.len(), 2, "额度命令能力只接受程序和固定参数");
            let program = fields["program"].as_str().expect("额度程序名须为字符串");
            let args: Vec<String> =
                serde_json::from_value(fields["args"].clone()).expect("额度程序参数须为字符串数组");
            trusted.insert((program.to_owned(), args));
        }
    }
    let values = trusted
        .into_iter()
        .map(|(p, args)| format!("({p:?}, &{args:?}),"))
        .collect::<String>();
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("编译目录")).join("quota_commands.rs");
    fs::write(out, format!("&[{values}]")).expect("写入编译期额度命令表");
}
