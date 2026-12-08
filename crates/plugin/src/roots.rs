use std::collections::{BTreeMap, HashSet};
use std::path::{Component, Path, PathBuf};

use crate::{OperatingSystem, Root};

/// 路径模板解析所需的环境，可在测试中注入。
#[derive(Debug, Clone)]
pub struct Environment {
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
    #[error("JSON 指针指向的值不是字符串：{0}")]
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
            _ if name.starts_with("env:") && name.len() > 4 => env
                .variables
                .get(&name[4..])
                .filter(|v| !v.is_empty())
                .map(Path::new),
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

fn candidate(root: &Root, env: &Environment) -> Result<Option<ResolvedRoot>, RootError> {
    let platform_path = match env.platform {
        OperatingSystem::Windows => &root.windows,
        OperatingSystem::Macos => &root.macos,
        OperatingSystem::Linux => &root.linux,
    };
    let sources = usize::from(root.env.is_some())
        + usize::from(root.path.is_some())
        + usize::from(root.windows.is_some() || root.macos.is_some() || root.linux.is_some())
        + usize::from(root.json_file.is_some());
    if sources != 1 {
        return Err(RootError::InvalidRoot);
    }
    let path = if let Some(name) = &root.env {
        env.variables
            .get(name)
            .filter(|v| !v.is_empty())
            .map(|v| absolute(Path::new(v), &env.home))
    } else if let Some(template) = root.path.as_ref().or(platform_path.as_ref()) {
        expand_template(template, env)?
    } else if let Some(template) = &root.json_file {
        let Some(json_path) = expand_template(template, env)? else {
            return Ok(None);
        };
        let content = match std::fs::read(&json_path) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Some(inspect(root.id.clone(), json_path, true)?));
            }
            Err(error) => return Err(io_error(&json_path, error)),
        };
        let json: serde_json::Value =
            serde_json::from_slice(&content).map_err(|source| RootError::Json {
                path: json_path.clone(),
                source,
            })?;
        let pointer = root.pointer.as_ref().ok_or(RootError::InvalidRoot)?;
        let Some(value) = json.pointer(pointer) else {
            return Ok(None);
        };
        let value = value
            .as_str()
            .ok_or(RootError::JsonPathNotString(json_path))?;
        Some(absolute(Path::new(value), &env.home))
    } else {
        None
    };
    path.map(|path| inspect(root.id.clone(), path, root.file.unwrap_or(false)))
        .transpose()
}

/// 按声明顺序解析根目录和需要监听的缺失路径。单个根目录访问或 JSON 解析失败记入 `errors`，不影响其余根目录。
pub fn resolve_roots(
    roots: &[Root],
    user_roots: &[UserRoot],
    env: &Environment,
) -> Result<RootResolution, RootError> {
    let mut result = RootResolution::default();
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
        match candidate(root, env) {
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
