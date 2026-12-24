use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    io,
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
    #[error("无法检查数据库 {path:?}")]
    Database {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

fn has_database(dir: &Path) -> Result<bool, DataDirError> {
    let path = dir.join("pikatok.db");
    path.try_exists()
        .map_err(|source| DataDirError::Database { path, source })
}

pub fn resolve_data_dir(
    env: &HashMap<OsString, OsString>,
    exe_dir: &Path,
    platform: Platform,
) -> Result<PathBuf, DataDirError> {
    let local = exe_dir.join("data");
    if has_database(&local)? {
        return Ok(local);
    }

    let get = |name| {
        env.get(OsStr::new(name))
            .filter(|value| !value.is_empty())
            .map(Path::new)
    };
    let base = match platform {
        Platform::Windows => get("APPDATA").map(Path::to_path_buf),
        Platform::Linux => get("XDG_DATA_HOME")
            .map(Path::to_path_buf)
            .or_else(|| get("HOME").map(|home| home.join(".local/share"))),
        Platform::MacOs => get("HOME").map(|home| home.join("Library/Application Support")),
    };
    if let Some(base) = base {
        let system = base.join("pikatok");
        if has_database(&system)? {
            return Ok(system);
        }
    }
    Ok(local)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logging::tests::TempDir;
    use std::fs;

    fn create_database(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("pikatok.db"), b"").unwrap();
    }

    #[test]
    fn selects_directory_by_database_presence() {
        for (local_db, system_db, use_system) in [
            (false, false, false),
            (false, true, true),
            (true, false, false),
            (true, true, false),
        ] {
            let dir = TempDir::new();
            let local = dir.path().join("data");
            let base = dir.path().join("AppData");
            let system = base.join("pikatok");
            let env = HashMap::from([("APPDATA".into(), base.into_os_string())]);
            if local_db {
                create_database(&local);
            }
            if system_db {
                create_database(&system);
            }
            let expected = if use_system { system } else { local };
            assert_eq!(
                resolve_data_dir(&env, dir.path(), Platform::Windows).unwrap(),
                expected
            );
            fs::write(dir.path().join("portable.flag"), b"").unwrap();
            assert_eq!(
                resolve_data_dir(&env, dir.path(), Platform::Windows).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn resolves_linux_environment_paths() {
        let exe_dir = TempDir::new();
        let base = exe_dir.path();
        create_database(&base.join("xdg/pikatok"));
        create_database(&base.join("home/.local/share/pikatok"));
        let mut env = HashMap::from([
            ("XDG_DATA_HOME".into(), base.join("xdg").into_os_string()),
            ("HOME".into(), base.join("home").into_os_string()),
        ]);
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
    fn missing_environment_uses_local_directory() {
        let dir = TempDir::new();
        let local = dir.path().join("data");
        for platform in [Platform::Windows, Platform::Linux] {
            assert_eq!(
                resolve_data_dir(&HashMap::new(), dir.path(), platform).unwrap(),
                local
            );
        }
    }

    #[test]
    fn reports_database_lookup_errors_unless_local_database_exists() {
        let dir = TempDir::new();
        let base = dir.path().join("invalid\0path");
        let env = HashMap::from([("APPDATA".into(), base.clone().into_os_string())]);
        let err = resolve_data_dir(&env, dir.path(), Platform::Windows).unwrap_err();
        let DataDirError::Database { path, source } = err;
        assert_eq!(path, base.join("pikatok/pikatok.db"));
        assert_ne!(source.kind(), io::ErrorKind::NotFound);

        let local = dir.path().join("data");
        create_database(&local);
        assert_eq!(
            resolve_data_dir(&env, dir.path(), Platform::Windows).unwrap(),
            local
        );
    }
}
