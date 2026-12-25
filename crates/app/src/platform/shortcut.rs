//! 桌面快捷方式（ui.md §4.6，architecture.md §7.1）：指向当前程序、不带参数，同名覆盖。

use std::{env, io};

/// 在当前用户的桌面创建指向本程序的快捷方式。
pub fn create_desktop_shortcut() -> io::Result<()> {
    native::write_shortcut(&native::desktop_dir()?, &env::current_exe()?)
}

#[cfg(target_os = "windows")]
mod native {
    use std::{
        ffi::OsString,
        io,
        os::windows::ffi::OsStringExt,
        path::{Path, PathBuf},
    };
    use windows::{
        Win32::{
            System::Com::{
                CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
                CoTaskMemFree, CoUninitialize, IPersistFile,
            },
            UI::Shell::{
                FOLDERID_Desktop, IShellLinkW, KF_FLAG_DEFAULT, SHGetKnownFolderPath, ShellLink,
            },
        },
        core::{HSTRING, Interface},
    };

    /// 当前线程的 COM 单元，离开作用域时释放。
    struct Apartment;

    impl Apartment {
        fn enter() -> io::Result<Self> {
            // SAFETY: 在当前线程初始化 COM，成功后由守卫配对释放。
            unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }
                .ok()
                .map_err(io::Error::other)?;
            Ok(Self)
        }
    }

    impl Drop for Apartment {
        fn drop(&mut self) {
            // SAFETY: 守卫只在当前线程成功初始化 COM 后创建。
            unsafe { CoUninitialize() };
        }
    }

    /// 当前用户的桌面目录，含 OneDrive 重定向后的位置。
    pub fn desktop_dir() -> io::Result<PathBuf> {
        // SAFETY: 返回的字符串以 NUL 结尾，复制后按约定用 CoTaskMemFree 释放。
        unsafe {
            let path = SHGetKnownFolderPath(&FOLDERID_Desktop, KF_FLAG_DEFAULT, None)
                .map_err(io::Error::other)?;
            let desktop = OsString::from_wide(path.as_wide());
            CoTaskMemFree(Some(path.0.cast()));
            Ok(desktop.into())
        }
    }

    pub fn write_shortcut(directory: &Path, program: &Path) -> io::Result<()> {
        let _apartment = Apartment::enter()?;
        let working_dir = program.parent().expect("可执行文件路径含父目录");
        let target = HSTRING::from(program);
        // SAFETY: COM 已在当前线程初始化，接口在守卫释放前销毁，字符串参数以 NUL 结尾。
        unsafe {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
                .map_err(io::Error::other)?;
            link.SetPath(&target).map_err(io::Error::other)?;
            link.SetWorkingDirectory(&HSTRING::from(working_dir))
                .map_err(io::Error::other)?;
            link.SetIconLocation(&target, 0).map_err(io::Error::other)?;
            let file: IPersistFile = link.cast().map_err(io::Error::other)?;
            file.Save(
                &HSTRING::from(directory.join("pikatok.lnk").as_path()),
                true,
            )
            .map_err(io::Error::other)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::logging::tests::TempDir;
        use std::fs;
        use windows::Win32::{System::Com::STGM_READ, UI::Shell::SLGP_RAWPATH};

        /// 读回快捷方式的目标路径。
        fn target(shortcut: &Path) -> PathBuf {
            let _apartment = Apartment::enter().unwrap();
            let mut path = [0_u16; 1024];
            // SAFETY: COM 已初始化；缓冲区可写，不需要查找数据时允许传空指针。
            unsafe {
                let link: IShellLinkW =
                    CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).unwrap();
                link.cast::<IPersistFile>()
                    .unwrap()
                    .Load(&HSTRING::from(shortcut), STGM_READ)
                    .unwrap();
                link.GetPath(&mut path, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32)
                    .unwrap();
            }
            let length = path.iter().position(|&unit| unit == 0).unwrap();
            OsString::from_wide(&path[..length]).into()
        }

        #[test]
        fn shortcut_targets_the_program_and_can_be_recreated() {
            let dir = TempDir::new();
            let program = dir.path().join("pikatok.exe");
            fs::write(&program, b"").unwrap();
            for _ in 0..2 {
                write_shortcut(dir.path(), &program).unwrap();
                let saved = target(&dir.path().join("pikatok.lnk"));
                // 系统可能把临时目录的短文件名展开为长文件名，按指向的文件比较。
                assert_eq!(
                    fs::canonicalize(saved).unwrap(),
                    fs::canonicalize(&program).unwrap()
                );
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod native {
    use crate::platform::autostart::{exe_str, quoted_exec};
    use std::{
        ffi::OsStr,
        fs, io,
        os::unix::{ffi::OsStrExt, fs::PermissionsExt},
        path::{Path, PathBuf},
        process::Command,
    };

    /// 当前用户的桌面目录。
    pub fn desktop_dir() -> io::Result<PathBuf> {
        let output = Command::new("xdg-user-dir").arg("DESKTOP").output()?;
        if !output.status.success() {
            return Err(io::Error::other(format!(
                "xdg-user-dir 执行失败：{}",
                output.status
            )));
        }
        let line = output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout);
        let path = PathBuf::from(OsStr::from_bytes(line));
        if !path.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "xdg-user-dir 未返回绝对路径",
            ));
        }
        Ok(path)
    }

    pub fn write_shortcut(directory: &Path, program: &Path) -> io::Result<()> {
        let exec = quoted_exec(exe_str(program)?);
        let icon = program
            .parent()
            .expect("可执行文件路径含父目录")
            .join("pikatok.png");
        let icon = exe_str(&icon)?.replace('\\', r"\\");
        let path = directory.join("pikatok.desktop");
        fs::write(
            &path,
            format!(
                "[Desktop Entry]\nType=Application\nName=Pikatok\nExec={exec}\nIcon={icon}\nTerminal=false\n"
            ),
        )?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::logging::tests::TempDir;

        #[test]
        fn shortcut_is_executable_and_can_be_recreated() {
            let dir = TempDir::new();
            let program = dir.path().join("pikatok");
            let shortcut = dir.path().join("pikatok.desktop");
            for _ in 0..2 {
                write_shortcut(dir.path(), &program).unwrap();
                let entry = fs::read_to_string(&shortcut).unwrap();
                assert!(entry.contains(&format!("\nExec=\"{}\"\n", program.display())));
                let mode = fs::metadata(&shortcut).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o755);
            }
        }
    }
}
