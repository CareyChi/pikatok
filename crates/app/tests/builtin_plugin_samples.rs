//! 内置插件样本测试（[dev-core.md](../../../docs/dev-core.md) I07，[plugin-spec.md](../../../docs/plugin-spec.md) §9）。
//!
//! 遍历仓库根下 `plugins/` 的每个插件目录（只计目录，文件跳过）：
//! - 清单必须通过 `plugin check`；
//! - 含 `fixtures/usage/` 的插件，`plugin test` 全部用例通过（含增量用例与被动额度比对）；
//! - 声明了 `[[stream]]` 却没有 `fixtures/usage/` 判失败；
//! - 没有 `[[stream]]` 的纯额度插件只做清单校验，并打印“未运行用量样本（无 fixtures/usage）”。
//!
//! 样本运行与比对由开发工具 `pikatok-report` 完成。本测试通过 `CARGO_BIN_EXE_pikatok-report`
//! 调用它，不另写比对逻辑。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

/// Cargo 为集成测试构建的 `pikatok-report` 二进制。
const REPORT: &str = env!("CARGO_BIN_EXE_pikatok-report");
/// 仓库根下的 `plugins/`。
const PLUGINS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../plugins");
/// 同结构的虚构插件，用于自检。
const SYNTHETIC: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../ingest/tests/fixtures/synthetic"
);
/// [plugin-spec.md](../../../docs/plugin-spec.md) §10.2 的虚构额度插件：只有 `[quota]`，没有 `[[stream]]`。
const QUOTA_ONLY: &str = r#"[plugin]
api_version = 1
id = "example-cloud"
name = "Example Cloud"
version = "1.0.0"
kind = "service"

[[input]]
id = "api_key"
label = "API 密钥"
type = "secret"

[quota]
hosts = ["api.example.com"]
account = "manual"

[[quota.request]]
id = "balance"
method = "GET"
url = "https://api.example.com/v1/balance"
headers = { Authorization = "Bearer {{input.api_key}}" }

[[quota.error]]
request = "balance"
when = [{ path = "/ok", eq = false }]
kind = "rejected"
message = { path = "/error" }

[[quota.report.balance]]
id = "main"
amount = { response = "balance", path = "/data/remaining" }
total = { response = "balance", path = "/data/granted" }
currency = { response = "balance", path = "/data/currency" }
"#;

/// 运行 `pikatok-report plugin <action> <dir>`，返回是否成功与合并后的输出。
fn run_report(action: &str, dir: &Path) -> (bool, String) {
    let output = Command::new(REPORT)
        .args(["plugin", action])
        .arg(dir)
        .output()
        .expect("无法启动 pikatok-report");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    (output.status.success(), text)
}

/// 插件目录的样本处理结果。
#[derive(Debug, PartialEq, Eq)]
enum Samples {
    /// 已运行 `fixtures/usage/` 且全部用例通过。
    Passed,
    /// 清单没有 `[[stream]]`（纯额度插件），未运行用量样本。
    NotRun,
}

/// 校验一个插件目录：清单必须通过 `plugin check`；有用量数据流则必须有样本并通过 `plugin test`。
/// 通过时返回样本处理结果，失败时返回问题描述。
fn verify_plugin(dir: &Path) -> Result<Samples, String> {
    let (checked, output) = run_report("check", dir);
    if !checked {
        return Err(format!("清单未通过 plugin check\n{output}"));
    }
    let text = fs::read_to_string(dir.join("plugin.toml")).expect("清单已通过校验，可以读取");
    let manifest = plugin::parse_manifest(&text).expect("清单已通过校验，可以解析");
    let has_usage = dir.join("fixtures").join("usage").exists();
    let has_stream = !manifest.stream.is_empty();
    match (has_usage, has_stream) {
        (true, _) => {
            let (passed, output) = run_report("test", dir);
            if passed {
                Ok(Samples::Passed)
            } else {
                Err(format!("用量样本未通过\n{output}"))
            }
        }
        (false, true) => {
            Err("声明了 [[stream]] 却缺少 fixtures/usage/，内置插件必须提供用量样本".to_owned())
        }
        (false, false) => {
            println!("{}：未运行用量样本（无 fixtures/usage）", dir.display());
            Ok(Samples::NotRun)
        }
    }
}

/// `root` 下的插件目录（文件不计入），按路径排序。
fn plugin_dirs(root: &Path) -> Vec<PathBuf> {
    let entries =
        fs::read_dir(root).unwrap_or_else(|error| panic!("无法读取 {}：{error}", root.display()));
    let mut dirs: Vec<PathBuf> = entries
        .map(|entry| entry.expect("读取目录项").path())
        .filter(|path| path.is_dir())
        .collect();
    dirs.sort();
    dirs
}

/// 校验 `root` 下的全部插件目录，返回全部问题；为空表示通过。
/// 没有插件目录时打印“无内置插件”并通过。
fn check_plugins(root: &Path) -> Vec<String> {
    let dirs = plugin_dirs(root);
    if dirs.is_empty() {
        println!("无内置插件");
        return Vec::new();
    }
    let mut problems = Vec::new();
    for dir in &dirs {
        if let Err(problem) = verify_plugin(dir) {
            problems.push(format!("{}：{problem}", dir.display()));
        }
    }
    problems
}

/// 把 `from` 目录递归复制到 `to`。
fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).expect("创建目录");
    for entry in fs::read_dir(from).expect("读取目录") {
        let entry = entry.expect("读取目录项");
        let target = to.join(entry.file_name());
        if entry.file_type().expect("读取文件类型").is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).expect("复制文件");
        }
    }
}

/// 测试用临时目录，离开作用域时删除。
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("系统时间早于 1970 年")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "pikatok-samples-{name}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("创建临时目录");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.0) {
            eprintln!("无法删除临时目录 {}：{error}", self.0.display());
        }
    }
}

#[test]
fn builtin_plugins_pass_check_and_samples() {
    let problems = check_plugins(Path::new(PLUGINS));
    assert!(
        problems.is_empty(),
        "内置插件未通过校验：\n{}",
        problems.join("\n")
    );
}

#[test]
fn synthetic_plugin_runs_its_samples() {
    let samples = verify_plugin(Path::new(SYNTHETIC))
        .unwrap_or_else(|problem| panic!("自检插件未通过：\n{problem}"));
    assert_eq!(samples, Samples::Passed);
}

#[test]
fn stream_plugin_without_usage_samples_fails() {
    let scratch = Scratch::new("missing-samples");
    let dir = scratch.path().join("synthetic");
    copy_dir(Path::new(SYNTHETIC), &dir);
    fs::remove_dir_all(dir.join("fixtures").join("usage")).expect("删除用量样本");
    let problem = verify_plugin(&dir).expect_err("声明了数据流却缺少样本，应判失败");
    assert!(problem.contains("缺少 fixtures/usage"), "{problem}");
}

#[test]
fn quota_only_plugin_checks_manifest_without_samples() {
    let scratch = Scratch::new("quota-only");
    let dir = scratch.path().join("example-cloud");
    fs::create_dir_all(&dir).expect("创建插件目录");
    fs::write(dir.join("plugin.toml"), QUOTA_ONLY).expect("写入清单");
    let samples = verify_plugin(&dir).unwrap_or_else(|problem| panic!("{problem}"));
    assert_eq!(samples, Samples::NotRun);
}

#[test]
fn plugin_directory_without_manifest_fails() {
    let scratch = Scratch::new("no-manifest");
    fs::create_dir_all(scratch.path().join("unnamed")).expect("创建插件目录");
    let problems = check_plugins(scratch.path());
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("unnamed"), "{problems:?}");
}

#[test]
fn root_without_plugin_directories_passes() {
    let empty = Scratch::new("empty-root");
    assert!(check_plugins(empty.path()).is_empty());

    let files = Scratch::new("files-only-root");
    fs::write(files.path().join("plugin.schema.json"), "{}").expect("写入文件");
    fs::write(files.path().join(".gitkeep"), "").expect("写入文件");
    assert!(check_plugins(files.path()).is_empty());
}
