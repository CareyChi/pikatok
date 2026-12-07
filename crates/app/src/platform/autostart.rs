#[cfg(target_os = "windows")]
mod native {
    use std::{env, io, os::windows::ffi::OsStrExt, path::Path, ptr};
    use windows_sys::{
        Win32::{
            Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS},
            System::Registry::{
                HKEY_CURRENT_USER, REG_SZ, RRF_RT_ANY, RegDeleteKeyValueW, RegGetValueW,
                RegSetKeyValueW,
            },
        },
        w,
    };

    const RUN_KEY: windows_sys::core::PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
    const VALUE: windows_sys::core::PCWSTR = w!("pikatok");

    pub fn autostart_enabled() -> io::Result<bool> {
        let mut size = 0;
        // SAFETY: 键名和值名以 NUL 结尾，仅查询值的大小，size 可写。
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                RUN_KEY,
                VALUE,
                RRF_RT_ANY,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut size,
            )
        };
        match status {
            ERROR_SUCCESS => Ok(true),
            ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Ok(false),
            error => Err(io::Error::from_raw_os_error(error as i32)),
        }
    }

    fn command(exe: &Path) -> Vec<u16> {
        std::iter::once(b'"' as u16)
            .chain(exe.as_os_str().encode_wide())
            .chain([b'"' as u16, 0])
            .collect()
    }

    pub fn enable_autostart() -> io::Result<()> {
        let command = command(&env::current_exe()?);
        // SAFETY: 所有字符串均以 NUL 结尾，数据长度包含终止符。
        let status = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                RUN_KEY,
                VALUE,
                REG_SZ,
                command.as_ptr().cast(),
                size_of_val(command.as_slice()) as u32,
            )
        };
        match status {
            ERROR_SUCCESS => Ok(()),
            error => Err(io::Error::from_raw_os_error(error as i32)),
        }
    }

    pub fn disable_autostart() -> io::Result<()> {
        // SAFETY: 键名和值名均指向有效且以 NUL 结尾的字符串。
        let status = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, VALUE) };
        match status {
            ERROR_SUCCESS | ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Ok(()),
            error => Err(io::Error::from_raw_os_error(error as i32)),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn autostart_quotes_windows_executable() {
            let exe = Path::new(r"C:\Program Files\示例\pikatok.exe");
            assert_eq!(
                command(exe),
                "\"C:\\Program Files\\示例\\pikatok.exe\"\0"
                    .encode_utf16()
                    .collect::<Vec<_>>()
            );
        }
    }
}

#[cfg(target_os = "linux")]
mod native {
    use std::{
        env, fs, io,
        path::{Path, PathBuf},
    };

    fn resolve_path(config: Option<&Path>, home: Option<&Path>) -> io::Result<PathBuf> {
        let config = match config.filter(|path| path.is_absolute()) {
            Some(config) => config.to_path_buf(),
            None => home
                .filter(|path| path.is_absolute())
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "缺少绝对路径 HOME"))?
                .join(".config"),
        };
        Ok(config.join("autostart/pikatok.desktop"))
    }

    fn entry_path() -> io::Result<PathBuf> {
        resolve_path(
            env::var_os("XDG_CONFIG_HOME").as_deref().map(Path::new),
            env::var_os("HOME").as_deref().map(Path::new),
        )
    }

    fn desktop_entry(exe: &Path) -> io::Result<String> {
        let exe = exe
            .to_str()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "启动路径必须为 UTF-8"))?;
        let mut entry = String::from("[Desktop Entry]\nType=Application\nName=pikatok\nExec=\"");
        // 先按 Exec 的引号规则转义，再按 Desktop Entry 的字符串规则转义。
        for ch in exe.chars() {
            match ch {
                '\\' => entry.push_str(r"\\\\"),
                '"' | '$' | '\x60' => {
                    entry.push_str(r"\\");
                    entry.push(ch);
                }
                '%' => entry.push_str("%%"),
                '\n' => entry.push_str(r"\n"),
                '\r' => entry.push_str(r"\r"),
                '\t' => entry.push_str(r"\t"),
                _ => entry.push(ch),
            }
        }
        entry.push_str("\"\n");
        Ok(entry)
    }

    pub fn autostart_enabled() -> io::Result<bool> {
        entry_path()?.try_exists()
    }

    pub fn enable_autostart() -> io::Result<()> {
        let path = entry_path()?;
        let entry = desktop_entry(&env::current_exe()?)?;
        fs::create_dir_all(path.parent().expect("启动项路径含父目录"))?;
        fs::write(path, entry)
    }

    pub fn disable_autostart() -> io::Result<()> {
        match fs::remove_file(entry_path()?) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::logging::tests::TempDir;
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

        #[test]
        fn autostart_resolves_xdg_and_home_paths() {
            let dir = TempDir::new();
            let home = dir.path();
            let config = home.join("config with spaces");
            assert_eq!(
                resolve_path(Some(&config), None).unwrap(),
                config.join("autostart/pikatok.desktop")
            );
            for value in [None, Some(Path::new("")), Some(Path::new("relative"))] {
                assert_eq!(
                    resolve_path(value, Some(home)).unwrap(),
                    home.join(".config/autostart/pikatok.desktop")
                );
            }
            assert_eq!(
                resolve_path(None, Some(Path::new("relative")))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::NotFound
            );
        }

        #[test]
        fn autostart_desktop_entry_escapes_exec() {
            let exe = Path::new("/opt/示例 100%/$test\\\"/pikatok");
            assert_eq!(
                desktop_entry(exe).unwrap(),
                concat!(
                    "[Desktop Entry]\nType=Application\nName=pikatok\n",
                    "Exec=",
                    r#""/opt/示例 100%%/\\$test\\\\\\"/pikatok""#,
                    "\n"
                )
            );
            let invalid = Path::new(OsStr::from_bytes(b"/opt/\xff/pikatok"));
            assert_eq!(
                desktop_entry(invalid).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
    }
}

pub use native::{autostart_enabled, disable_autostart, enable_autostart};
