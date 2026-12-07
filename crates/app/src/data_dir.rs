use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    fs, io,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug)]
pub enum Platform {
    Windows,
    Linux,
    MacOs,
}

#[derive(Debug, thiserror::Error)]
pub enum DataDirError {
    #[error("缺少数据目录所需的环境变量 {0}")]
    MissingEnv(&'static str),
    #[error("无法检查便携标记 {path:?}")]
    PortableFlag {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

pub fn resolve_data_dir(
    env: &HashMap<OsString, OsString>,
    exe_dir: &Path,
    platform: Platform,
) -> Result<PathBuf, DataDirError> {
    let flag = exe_dir.join("portable.flag");
    match fs::metadata(&flag) {
        Ok(metadata) if metadata.is_file() => return Ok(exe_dir.join("data")),
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(source) => return Err(DataDirError::PortableFlag { path: flag, source }),
    }

    let get = |name| {
        env.get(OsStr::new(name))
            .filter(|value| !value.is_empty())
            .map(Path::new)
    };
    let base = match platform {
        Platform::Windows => get("APPDATA")
            .ok_or(DataDirError::MissingEnv("APPDATA"))?
            .to_path_buf(),
        Platform::Linux => match get("XDG_DATA_HOME") {
            Some(path) => path.to_path_buf(),
            None => get("HOME")
                .ok_or(DataDirError::MissingEnv("XDG_DATA_HOME 或 HOME"))?
                .join(".local/share"),
        },
        Platform::MacOs => get("HOME")
            .ok_or(DataDirError::MissingEnv("HOME"))?
            .join("Library/Application Support"),
    };
    Ok(base.join("pikatok"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logging::tests::TempDir;

    #[test]
    fn portable_flag_takes_priority_over_environment() {
        let dir = TempDir::new();
        fs::write(dir.path().join("portable.flag"), "").unwrap();
        assert_eq!(
            resolve_data_dir(&HashMap::new(), dir.path(), Platform::Windows).unwrap(),
            dir.path().join("data")
        );
    }

    #[test]
    fn resolves_windows_and_linux_environment_paths() {
        let exe_dir = TempDir::new();
        let base = Path::new("example");
        let mut env = HashMap::from([
            ("APPDATA".into(), base.join("AppData").into_os_string()),
            ("XDG_DATA_HOME".into(), base.join("xdg").into_os_string()),
            ("HOME".into(), base.join("home").into_os_string()),
        ]);
        assert_eq!(
            resolve_data_dir(&env, exe_dir.path(), Platform::Windows).unwrap(),
            base.join("AppData/pikatok")
        );
        assert_eq!(
            resolve_data_dir(&env, exe_dir.path(), Platform::Linux).unwrap(),
            base.join("xdg/pikatok")
        );
        env.remove(OsStr::new("XDG_DATA_HOME"));
        assert_eq!(
            resolve_data_dir(&env, exe_dir.path(), Platform::Linux).unwrap(),
            base.join("home/.local/share/pikatok")
        );
    }

    #[test]
    fn missing_environment_returns_error() {
        let dir = TempDir::new();
        let env = HashMap::new();
        assert!(matches!(
            resolve_data_dir(&env, dir.path(), Platform::Windows),
            Err(DataDirError::MissingEnv("APPDATA"))
        ));
        assert!(matches!(
            resolve_data_dir(&env, dir.path(), Platform::Linux),
            Err(DataDirError::MissingEnv("XDG_DATA_HOME 或 HOME"))
        ));
    }
}
