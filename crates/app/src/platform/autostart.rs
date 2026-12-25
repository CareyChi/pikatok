use std::io;

/// 开机启动项附加的命令行参数；带它启动且托盘可用时不显示主窗口。
pub const AUTOSTART_ARG: &str = "--autostart";

/// 启动项已开启且 `upgrade` 给出新内容时改写；未开启或返回 `None` 时不写。
fn rewrite_entry<C>(
    read: impl FnOnce() -> io::Result<Option<C>>,
    upgrade: impl FnOnce(&C) -> Option<C>,
    write: impl FnOnce(&C) -> io::Result<()>,
) -> io::Result<()> {
    match read()?.as_ref().and_then(upgrade) {
        Some(content) => write(&content),
        None => Ok(()),
    }
}

/// `[Desktop Entry]` 的 Exec 值是 `old` 之一时只把该行换成 `new`，其余内容原样保留。
#[cfg(any(target_os = "linux", test))]
fn replace_exec(saved: &str, old: &[&str], new: &str) -> Option<String> {
    let mut in_entry = false;
    let mut replaced = false;
    let content = saved
        .split_inclusive('\n')
        .map(|line| {
            let text = line.trim_end_matches(['\r', '\n']);
            if text.starts_with('[') {
                in_entry = text == "[Desktop Entry]";
            }
            match text.strip_prefix("Exec=") {
                Some(value) if in_entry && old.contains(&value) => {
                    replaced = true;
                    format!("Exec={new}{}", &line[text.len()..])
                }
                _ => line.to_owned(),
            }
        })
        .collect();
    replaced.then_some(content)
}

#[cfg(target_os = "linux")]
pub(super) use native::{exe_str, quoted_exec};

#[cfg(target_os = "windows")]
mod native {
    use super::{AUTOSTART_ARG, rewrite_entry};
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

    /// 启动项里保存的命令行（含终止符）；未开启时为 `None`。
    fn read_command() -> io::Result<Option<Vec<u16>>> {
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
            ERROR_SUCCESS => {}
            ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => return Ok(None),
            error => return Err(io::Error::from_raw_os_error(error as i32)),
        }
        let mut command = vec![0_u16; (size as usize).div_ceil(2)];
        // SAFETY: 缓冲区长度不小于 size 字节，系统写回实际复制的字节数。
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                RUN_KEY,
                VALUE,
                RRF_RT_ANY,
                ptr::null_mut(),
                command.as_mut_ptr().cast(),
                &mut size,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        command.truncate((size as usize).div_ceil(2));
        Ok(Some(command))
    }

    pub fn autostart_enabled() -> io::Result<bool> {
        Ok(read_command()?.is_some())
    }

    fn command(exe: &Path) -> Vec<u16> {
        std::iter::once(b'"' as u16)
            .chain(exe.as_os_str().encode_wide())
            .chain("\" ".encode_utf16())
            .chain(AUTOSTART_ARG.encode_utf16())
            .chain([0])
            .collect()
    }

    /// 现有命令只有本程序路径（引号可有可无，不区分大小写）时返回补上参数的命令；
    /// 指向其他程序或已带参数时返回 `None`。
    fn upgraded_command(saved: &[u16], exe: &Path) -> Option<Vec<u16>> {
        let saved = String::from_utf16_lossy(saved);
        let saved = saved.trim_end_matches('\0');
        let path = saved
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix('"'))
            .unwrap_or(saved);
        (path.to_lowercase() == exe.to_string_lossy().to_lowercase()).then(|| command(exe))
    }

    fn write_command(command: &[u16]) -> io::Result<()> {
        // SAFETY: 所有字符串均以 NUL 结尾，数据长度包含终止符。
        let status = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                RUN_KEY,
                VALUE,
                REG_SZ,
                command.as_ptr().cast(),
                size_of_val(command) as u32,
            )
        };
        match status {
            ERROR_SUCCESS => Ok(()),
            error => Err(io::Error::from_raw_os_error(error as i32)),
        }
    }

    pub fn enable_autostart() -> io::Result<()> {
        write_command(&command(&env::current_exe()?))
    }

    pub fn refresh_autostart() -> io::Result<()> {
        let exe = env::current_exe()?;
        rewrite_entry(
            read_command,
            |saved| upgraded_command(saved, &exe),
            |command| write_command(command),
        )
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
        fn autostart_quotes_windows_executable_and_appends_argument() {
            let exe = Path::new(r"C:\Program Files\示例\pikatok.exe");
            assert_eq!(
                command(exe),
                "\"C:\\Program Files\\示例\\pikatok.exe\" --autostart\0"
                    .encode_utf16()
                    .collect::<Vec<_>>()
            );
        }

        #[test]
        fn startup_command_gains_argument_only_for_this_executable() {
            let exe = Path::new(r"C:\Program Files\示例\pikatok.exe");
            let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<_>>();
            for saved in [
                r#""C:\Program Files\示例\pikatok.exe""#,
                r#""c:\program files\示例\PIKATOK.EXE""#,
                r"C:\Program Files\示例\pikatok.exe",
            ] {
                assert_eq!(
                    upgraded_command(&wide(saved), exe),
                    Some(command(exe)),
                    "{saved}"
                );
            }
            for saved in [
                r#""D:\Portable\pikatok.exe""#,
                r#""D:\Portable\pikatok.exe" --autostart"#,
                r#""C:\Program Files\示例\pikatok.exe" --autostart"#,
                r#""C:\Program Files\示例\pikatok.exe" --other"#,
            ] {
                assert_eq!(upgraded_command(&wide(saved), exe), None, "{saved}");
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod native {
    use super::{AUTOSTART_ARG, replace_exec, rewrite_entry};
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

    pub(in crate::platform) fn exe_str(exe: &Path) -> io::Result<&str> {
        exe.to_str()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "启动路径必须为 UTF-8"))
    }

    /// Exec 中带引号的程序路径。
    pub(in crate::platform) fn quoted_exec(exe: &str) -> String {
        let mut quoted = String::from("\"");
        // 先按 Exec 的引号规则转义，再按 Desktop Entry 的字符串规则转义。
        for ch in exe.chars() {
            match ch {
                '\\' => quoted.push_str(r"\\\\"),
                '"' | '$' | '\x60' => {
                    quoted.push_str(r"\\");
                    quoted.push(ch);
                }
                '%' => quoted.push_str("%%"),
                '\n' => quoted.push_str(r"\n"),
                '\r' => quoted.push_str(r"\r"),
                '\t' => quoted.push_str(r"\t"),
                _ => quoted.push(ch),
            }
        }
        quoted.push('"');
        quoted
    }

    fn desktop_entry(exe: &Path) -> io::Result<String> {
        let quoted = quoted_exec(exe_str(exe)?);
        Ok(format!(
            "[Desktop Entry]\nType=Application\nName=pikatok\nExec={quoted} {AUTOSTART_ARG}\n"
        ))
    }

    /// Exec 指向本程序且没有参数时返回只换了 Exec 行的内容。
    fn upgraded_entry(saved: &str, exe: &str) -> Option<String> {
        let quoted = quoted_exec(exe);
        replace_exec(saved, &[&quoted, exe], &format!("{quoted} {AUTOSTART_ARG}"))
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

    pub fn refresh_autostart() -> io::Result<()> {
        let path = entry_path()?;
        let exe = env::current_exe()?;
        let exe = exe_str(&exe)?;
        rewrite_entry(
            || match fs::read_to_string(&path) {
                Ok(saved) => Ok(Some(saved)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error),
            },
            |saved| upgraded_entry(saved, exe),
            |entry| fs::write(&path, entry),
        )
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
        fn startup_entry_gains_argument_only_for_this_executable() {
            let exe = "/opt/示例 目录/pikatok";
            let saved = "[Desktop Entry]\nExec=\"/opt/示例 目录/pikatok\"\nHidden=true\n";
            assert_eq!(
                upgraded_entry(saved, exe).unwrap(),
                "[Desktop Entry]\nExec=\"/opt/示例 目录/pikatok\" --autostart\nHidden=true\n"
            );
            for saved in [
                "[Desktop Entry]\nExec=\"/opt/other/pikatok\"\n",
                "[Desktop Entry]\nExec=\"/opt/示例 目录/pikatok\" --autostart\n",
            ] {
                assert_eq!(upgraded_entry(saved, exe), None, "{saved}");
            }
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
                    " --autostart\n"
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

pub use native::{autostart_enabled, disable_autostart, enable_autostart, refresh_autostart};

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    /// 用内存中的启动项代替注册表与 desktop 文件，返回写入过的内容。
    fn refresh(saved: Option<&str>, upgraded: Option<&str>) -> Vec<String> {
        let writes = RefCell::new(Vec::new());
        rewrite_entry(
            || Ok(saved.map(str::to_owned)),
            |_| upgraded.map(str::to_owned),
            |content| {
                writes.borrow_mut().push(content.clone());
                Ok(())
            },
        )
        .unwrap();
        writes.into_inner()
    }

    #[test]
    fn startup_entry_is_written_only_when_enabled_and_upgradable() {
        assert_eq!(refresh(None, Some("new")), Vec::<String>::new());
        assert_eq!(refresh(Some("old"), None), Vec::<String>::new());
        assert_eq!(refresh(Some("old"), Some("new")), ["new"]);
    }

    #[test]
    fn desktop_entry_upgrade_replaces_only_the_exec_line() {
        let upgrade = |saved: &str| replace_exec(saved, &["\"/opt/pikatok\""], "new");
        assert_eq!(
            upgrade(concat!(
                "[Desktop Entry]\nName=pikatok\nExec=\"/opt/pikatok\"\nHidden=true\n",
                "[Desktop Action open]\nExec=\"/opt/pikatok\"\n"
            ))
            .unwrap(),
            concat!(
                "[Desktop Entry]\nName=pikatok\nExec=new\nHidden=true\n",
                "[Desktop Action open]\nExec=\"/opt/pikatok\"\n"
            )
        );
        for saved in [
            "[Desktop Entry]\nExec=\"/opt/other/pikatok\"\n",
            "[Desktop Entry]\nExec=\"/opt/pikatok\" --autostart\n",
        ] {
            assert_eq!(upgrade(saved), None, "{saved}");
        }
    }

    #[test]
    fn startup_entry_read_failure_is_reported_without_writing() {
        let result = rewrite_entry::<()>(
            || Err(io::Error::from(io::ErrorKind::PermissionDenied)),
            |_| panic!("读取失败时不能改写"),
            |_| panic!("读取失败时不能写入"),
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    }
}
