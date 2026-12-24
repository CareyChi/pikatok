use std::collections::{BTreeMap, HashSet};
use std::path::{Component, Path, PathBuf};

use crate::{OperatingSystem, Root};

pub type PersistedVariables = fn() -> std::io::Result<BTreeMap<String, String>>;

/// 路径模板解析所需的环境，可在测试中注入。
#[derive(Debug, Clone)]
pub struct Environment {
    pub persisted: Option<PersistedVariables>,
    pub home: PathBuf,
    pub config: Option<PathBuf>,
    pub data: Option<PathBuf>,
    pub local_data: Option<PathBuf>,
    pub cache: Option<PathBuf>,
    pub variables: BTreeMap<String, String>,
    pub platform: OperatingSystem,
}

impl Environment {
    /// 从当前进程环境构造路径变量。
    pub fn current() -> Result<Self, RootError> {
        let variables: BTreeMap<String, String> = std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .collect();
        let get = |name: &str| {
            variables
                .get(name)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        #[cfg(target_os = "windows")]
        let platform = OperatingSystem::Windows;
        #[cfg(target_os = "macos")]
        let platform = OperatingSystem::Macos;
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        let platform = OperatingSystem::Linux;
        let home = get(if matches!(platform, OperatingSystem::Windows) {
            "USERPROFILE"
        } else {
            "HOME"
        })
        .ok_or(RootError::MissingHome)?;
        let (config, data, local_data, cache) = match platform {
            OperatingSystem::Windows => (
                get("APPDATA"),
                get("APPDATA"),
                get("LOCALAPPDATA"),
                get("LOCALAPPDATA"),
            ),
            OperatingSystem::Macos => {
                let data = home.join("Library/Application Support");
                (
                    Some(data.clone()),
                    Some(data.clone()),
                    Some(data),
                    Some(home.join("Library/Caches")),
                )
            }
            OperatingSystem::Linux => {
                let data = get("XDG_DATA_HOME").unwrap_or_else(|| home.join(".local/share"));
                (
                    Some(get("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"))),
                    Some(data.clone()),
                    Some(data),
                    Some(get("XDG_CACHE_HOME").unwrap_or_else(|| home.join(".cache"))),
                )
            }
        };
        Ok(Self {
            persisted: None,
            home,
            config,
            data,
            local_data,
            cache,
            variables,
            platform,
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RootError {
    #[error("无法确定用户主目录")]
    MissingHome,
    #[error("无效的路径模板：{0}")]
    InvalidTemplate(String),
    #[error("根目录候选配置无效")]
    InvalidRoot,
    #[error("配置文件指针不存在：{0}")]
    MissingPointer(PathBuf),
    #[error("解析 TOML 配置失败：{0}")]
    Toml(PathBuf),
    #[error("读取已保存的环境变量失败：{0}")]
    Persisted(std::io::ErrorKind),
    #[error("配置文件指针指向的值不是字符串：{0}")]
    JsonPathNotString(PathBuf),
    #[error("解析 JSON 文件失败：{path}：{source}")]
    Json {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("访问路径失败：{path}：{source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("路径超出根目录：{0}")]
    EscapesRoot(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserRoot {
    pub id: Option<String>,
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRoot {
    pub id: Option<String>,
    pub path: PathBuf,
    pub exists: bool,
    pub watch_anchor: Option<PathBuf>,
    pub file: bool,
}

#[derive(Debug, Default)]
pub struct RootResolution {
    pub roots: Vec<ResolvedRoot>,
    pub missing: Vec<ResolvedRoot>,
    pub errors: Vec<RootError>,
}

fn io_error(path: &Path, source: std::io::Error) -> RootError {
    RootError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// 展开路径模板，未提供的变量使候选不生效。
pub fn expand_template(template: &str, env: &Environment) -> Result<Option<PathBuf>, RootError> {
    expand_with(template, env, None)
}

fn variable<'a>(
    name: &str,
    env: &'a Environment,
    saved: Option<&'a BTreeMap<String, String>>,
) -> Option<&'a str> {
    let get = |map: &'a BTreeMap<String, String>| {
        map.get(name)
            .or_else(|| {
                if matches!(env.platform, OperatingSystem::Windows) {
                    let upper = name.to_uppercase();
                    map.get(&upper).or_else(|| {
                        map.iter()
                            .find(|(k, _)| k.to_uppercase() == upper)
                            .map(|(_, v)| v)
                    })
                } else {
                    None
                }
            })
            .filter(|v| !v.is_empty())
            .map(String::as_str)
    };
    saved.and_then(get).or_else(|| get(&env.variables))
}

fn expand_with(
    template: &str,
    env: &Environment,
    saved: Option<&BTreeMap<String, String>>,
) -> Result<Option<PathBuf>, RootError> {
    let mut output = String::new();
    let mut remaining = template;
    while let Some(start) = remaining.find('{') {
        output.push_str(&remaining[..start]);
        let rest = &remaining[start + 1..];
        let end = rest
            .find('}')
            .ok_or_else(|| RootError::InvalidTemplate(template.into()))?;
        let name = &rest[..end];
        let value = match name {
            "home" => Some(env.home.as_path()),
            "config" => env.config.as_deref(),
            "data" => env.data.as_deref(),
            "local_data" => env.local_data.as_deref(),
            "cache" => env.cache.as_deref(),
            _ if name.starts_with("env:") && name.len() > 4 => {
                variable(&name[4..], env, saved).map(Path::new)
            }
            _ => return Err(RootError::InvalidTemplate(template.into())),
        };
        let Some(value) = value else { return Ok(None) };
        let value = value
            .to_str()
            .ok_or_else(|| RootError::InvalidTemplate(template.into()))?;
        output.push_str(value);
        remaining = &rest[end + 1..];
    }
    output.push_str(remaining);
    if output.contains('}') {
        return Err(RootError::InvalidTemplate(template.into()));
    }
    Ok(Some(absolute(Path::new(&output), &env.home)))
}

fn absolute(path: &Path, home: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        home.join(path)
    }
}

fn inspect(id: Option<String>, path: PathBuf, file: bool) -> Result<ResolvedRoot, RootError> {
    let exists = match std::fs::metadata(&path) {
        Ok(metadata) => {
            if file {
                metadata.is_file()
            } else {
                metadata.is_dir()
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(io_error(&path, error)),
    };
    let mut anchor = path.parent();
    let mut watch_anchor = None;
    if !exists {
        while let Some(parent) = anchor {
            match std::fs::metadata(parent) {
                Ok(metadata) if metadata.is_dir() => {
                    watch_anchor = Some(parent.to_path_buf());
                    break;
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(io_error(parent, error)),
            }
            anchor = parent.parent();
        }
    }
    Ok(ResolvedRoot {
        id,
        path,
        exists,
        watch_anchor,
        file,
    })
}

// 错误只报告声明，不泄露展开后的环境变量或配置值。
fn inspect_labeled(
    id: Option<String>,
    path: PathBuf,
    file: bool,
    label: &Path,
) -> Result<ResolvedRoot, RootError> {
    inspect(id, path, file).map_err(|error| match error {
        RootError::Io { source, .. } => io_error(label, source),
        other => other,
    })
}

impl Root {
    pub(crate) fn valid_source(&self) -> bool {
        let config = self.json_file.is_some() || self.toml_file.is_some();
        [
            self.env.is_some(),
            self.path.is_some(),
            self.windows.is_some() || self.macos.is_some() || self.linux.is_some(),
            self.json_file.is_some(),
            self.toml_file.is_some(),
        ]
        .into_iter()
        .filter(|set| *set)
        .count()
            == 1
            && config == self.pointer.is_some()
            && (self.relative_to.is_none() || config || self.env.is_some())
    }
}

fn candidate(
    root: &Root,
    env: &Environment,
    saved: Option<&BTreeMap<String, String>>,
) -> Result<Option<ResolvedRoot>, RootError> {
    let platform_path = match env.platform {
        OperatingSystem::Windows => &root.windows,
        OperatingSystem::Macos => &root.macos,
        OperatingSystem::Linux => &root.linux,
    };
    if !root.valid_source() {
        return Err(RootError::InvalidRoot);
    }
    let expand = |s: &str| expand_with(s, env, saved);
    let base = match root.relative_to.as_deref() {
        Some(template) => match expand(template)? {
            Some(base) => base,
            None => return Ok(None),
        },
        None => env.home.clone(),
    };
    let from_value = |value: &str| {
        if value == "~" {
            env.home.clone()
        } else if let Some(rest) = value.strip_prefix("~/").or_else(|| {
            matches!(env.platform, OperatingSystem::Windows)
                .then(|| value.strip_prefix("~\\"))
                .flatten()
        }) {
            env.home.join(rest.trim_start_matches(|c| {
                c == '/' || (matches!(env.platform, OperatingSystem::Windows) && c == '\\')
            }))
        } else {
            absolute(Path::new(value), &base)
        }
    };
    let (path, label) = if let Some(name) = &root.env {
        (variable(name, env, saved).map(from_value), name)
    } else if let Some(template) = root.path.as_ref().or(platform_path.as_ref()) {
        (expand(template)?, template)
    } else if let Some(template) = root.json_file.as_ref().or(root.toml_file.as_ref()) {
        let Some(path) = expand(template)? else {
            return Ok(None);
        };
        let label = Path::new(template);
        let content = match std::fs::read_to_string(&path) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Some(inspect_labeled(root.id.clone(), path, true, label)?));
            }
            Err(error) => return Err(io_error(label, error)),
        };
        let json: serde_json::Value = if root.toml_file.is_some() {
            toml::from_str(&content).map_err(|_| RootError::Toml(label.into()))?
        } else {
            serde_json::from_str(&content).map_err(|source| RootError::Json {
                path: label.into(),
                source,
            })?
        };
        let pointer = root.pointer.as_deref().ok_or(RootError::InvalidRoot)?;
        let value = json
            .pointer(pointer)
            .ok_or_else(|| RootError::MissingPointer(label.into()))?
            .as_str()
            .ok_or_else(|| RootError::JsonPathNotString(label.into()))?;
        (Some(from_value(value)), template)
    } else {
        return Ok(None);
    };
    path.map(|p| {
        inspect_labeled(
            root.id.clone(),
            p,
            root.file.unwrap_or(false),
            Path::new(label),
        )
    })
    .transpose()
}

/// 按声明顺序解析根目录和需要监听的缺失路径。单个根目录访问或 JSON 解析失败记入 `errors`，不影响其余根目录。
pub fn resolve_roots(
    roots: &[Root],
    user_roots: &[UserRoot],
    env: &Environment,
) -> Result<RootResolution, RootError> {
    let mut result = RootResolution::default();
    let saved = env.persisted.and_then(|read| match read() {
        Ok(vars) => Some(vars),
        Err(error) => {
            result.errors.push(RootError::Persisted(error.kind()));
            None
        }
    });
    for root in user_roots {
        match inspect(root.id.clone(), absolute(&root.path, &env.home), false) {
            Ok(entry) => {
                if entry.exists {
                    result.roots.push(entry);
                } else {
                    result.missing.push(entry);
                }
            }
            Err(error) => result.errors.push(error),
        }
    }
    let mut candidates = Vec::new();
    let mut exclusive_ids = HashSet::new();
    for root in roots {
        match candidate(root, env, saved.as_ref()) {
            Ok(Some(entry)) => {
                if entry.exists && root.exclusive.unwrap_or(false) {
                    exclusive_ids.insert(entry.id.clone());
                }
                candidates.push((entry, root.exclusive.unwrap_or(false)));
            }
            Ok(None) => {}
            Err(error @ (RootError::InvalidRoot | RootError::InvalidTemplate(_))) => {
                return Err(error);
            }
            Err(error) => result.errors.push(error),
        }
    }
    let mut selected = HashSet::new();
    for (entry, exclusive) in candidates {
        if exclusive_ids.contains(&entry.id)
            && (!exclusive || !entry.exists || !selected.insert(entry.id.clone()))
        {
            continue;
        }
        if entry.exists {
            result.roots.push(entry);
        } else {
            result.missing.push(entry);
        }
    }
    Ok(result)
}

/// 解析现有路径并拒绝符号链接或相对路径逃出根目录。
pub fn safe_join(root: &Path, relative: &Path) -> Result<PathBuf, RootError> {
    if relative.components().any(|part| {
        matches!(
            part,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return Err(RootError::EscapesRoot(relative.to_path_buf()));
    }
    let base = std::fs::canonicalize(root).map_err(|e| io_error(root, e))?;
    let path = if relative == Path::new(".") {
        root.to_path_buf()
    } else {
        root.join(relative)
    };
    let resolved = std::fs::canonicalize(&path).map_err(|e| io_error(&path, e))?;
    if !resolved.starts_with(&base) {
        return Err(RootError::EscapesRoot(path));
    }
    Ok(resolved)
}

/// 按解析顺序查找根目录中的相对路径文件。
pub fn find_root_file(
    roots: &[ResolvedRoot],
    relative: &Path,
) -> Result<Option<PathBuf>, RootError> {
    for root in roots {
        match safe_join(&root.path, relative) {
            Ok(path) if path.is_file() => return Ok(Some(path)),
            Ok(_) => {}
            Err(RootError::Io { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound
                    || source.kind() == std::io::ErrorKind::NotADirectory => {}
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}
