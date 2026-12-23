//! 随程序分发的内置插件清单与内置价格表：启动时从磁盘读取一次，进程内只读。

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::OnceLock,
};

use pricing::{PriceError, PriceTable, builtin_price_table};

/// 程序目录下随包数据的子目录。便携模式的用户数据同在 `data/` 下，二者互不包含。
pub const BUILTIN_DIR: &str = "data/builtin";

#[derive(Debug, thiserror::Error)]
pub enum ResourceError {
    #[error("读取内置插件 {} 失败：{source}", path.display())]
    Plugin { path: PathBuf, source: io::Error },
    #[error(transparent)]
    Prices(#[from] PriceError),
}

struct Resources {
    plugins: Vec<(&'static str, &'static str)>,
    prices: PriceTable,
}

static RESOURCES: OnceLock<Resources> = OnceLock::new();

/// 读取 `plugin_dir/<id>/plugin.toml` 与价格文件。已读取成功后再次调用直接返回。
pub fn init(plugin_dir: &Path, price_file: &Path) -> Result<(), ResourceError> {
    if RESOURCES.get().is_some() {
        return Ok(());
    }
    let plugins = read_plugins(plugin_dir)?;
    let prices = builtin_price_table(price_file)?;
    RESOURCES.get_or_init(|| Resources {
        // 进程级只读数据，只在首次写入时转为静态引用。
        plugins: plugins
            .into_iter()
            .map(|(directory, manifest)| (&*directory.leak(), &*manifest.leak()))
            .collect(),
        prices,
    });
    Ok(())
}

/// 内置插件（目录名，清单文本），按目录名排序。
pub fn builtin_plugins() -> &'static [(&'static str, &'static str)] {
    &resources().plugins
}

/// 内置价格表。
pub fn builtin_prices() -> &'static PriceTable {
    &resources().prices
}

fn resources() -> &'static Resources {
    RESOURCES.get().expect("内置资源未初始化")
}

fn read_plugins(dir: &Path) -> Result<Vec<(String, String)>, ResourceError> {
    let failed = |path: &Path, source| ResourceError::Plugin {
        path: path.to_path_buf(),
        source,
    };
    let mut plugins = Vec::new();
    for entry in fs::read_dir(dir).map_err(|source| failed(dir, source))? {
        let path = entry.map_err(|source| failed(dir, source))?.path();
        // 仓库的插件目录下还有清单的 JSON Schema 文件。
        if !path.is_dir() {
            continue;
        }
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| {
                failed(
                    &path,
                    io::Error::new(io::ErrorKind::InvalidData, "目录名不是 UTF-8"),
                )
            })?
            .to_owned();
        let manifest = path.join("plugin.toml");
        let text = fs::read_to_string(&manifest).map_err(|source| failed(&manifest, source))?;
        plugins.push((name, text));
    }
    plugins.sort();
    Ok(plugins)
}

/// 以仓库中的内置插件与价格数据初始化，供单元测试使用。
#[cfg(test)]
pub(crate) fn init_from_repository() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    init(
        &root.join("../../plugins"),
        &root.join("../pricing/data/prices.json"),
    )
    .expect("读取仓库内置资源");
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "pikatok-resources-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn manifest(&self, directory: &str, text: &str) {
            let dir = self.0.join(directory);
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("plugin.toml"), text).unwrap();
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let cleanup = fs::remove_dir_all(&self.0);
            if !std::thread::panicking() {
                cleanup.unwrap();
            }
        }
    }

    #[test]
    fn reads_plugin_directories_sorted_and_skips_files() {
        let dir = TempDir::new();
        dir.manifest("example-b", "b");
        dir.manifest("example-a", "a");
        fs::write(dir.0.join("plugin.schema.json"), "{}").unwrap();

        assert_eq!(
            read_plugins(&dir.0).unwrap(),
            [
                ("example-a".to_owned(), "a".to_owned()),
                ("example-b".to_owned(), "b".to_owned()),
            ]
        );
    }

    #[test]
    fn missing_directory_or_manifest_is_an_error() {
        let dir = TempDir::new();
        let absent = dir.0.join("absent");
        assert!(matches!(
            read_plugins(&absent),
            Err(ResourceError::Plugin { path, .. }) if path == absent
        ));

        fs::create_dir(dir.0.join("example-empty")).unwrap();
        assert!(matches!(
            read_plugins(&dir.0),
            Err(ResourceError::Plugin { path, .. })
                if path == dir.0.join("example-empty").join("plugin.toml")
        ));
    }
}
