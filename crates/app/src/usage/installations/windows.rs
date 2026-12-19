//! 每轮读取机器与用户当前 PATH、卸载项 DisplayName 和当前用户注册的 MSIX 包名。
//! 只有确实不存在的键/值和正常枚举终点算作未命中，单个来源失败不掩盖其他命中。
use super::Inventory;
use std::{
    io,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_ITEMS, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS},
    System::Registry::*,
};

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
struct Key(HKEY);
impl Drop for Key {
    fn drop(&mut self) {
        unsafe {
            RegCloseKey(self.0);
        }
    }
}

fn exists(code: u32) -> io::Result<bool> {
    match code {
        ERROR_SUCCESS => Ok(true),
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Ok(false),
        other => Err(io::Error::from_raw_os_error(other as i32)),
    }
}
fn open(root: HKEY, name: &str, view: u32) -> io::Result<Option<Key>> {
    let mut key = null_mut();
    let code = unsafe { RegOpenKeyExW(root, wide(name).as_ptr(), 0, KEY_READ | view, &mut key) };
    Ok(if exists(code)? { Some(Key(key)) } else { None })
}
fn string(key: HKEY, name: &str) -> io::Result<Option<String>> {
    let name = wide(name);
    let mut bytes = 0;
    let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ;
    let code = unsafe {
        RegGetValueW(
            key,
            null(),
            name.as_ptr(),
            flags,
            null_mut(),
            null_mut(),
            &mut bytes,
        )
    };
    if !exists(code)? {
        return Ok(None);
    }
    let mut value = vec![0u16; (bytes as usize).div_ceil(2)];
    let code = unsafe {
        RegGetValueW(
            key,
            null(),
            name.as_ptr(),
            flags,
            null_mut(),
            value.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if code != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(code as i32));
    }
    let end = value.iter().position(|v| *v == 0).unwrap_or(value.len());
    String::from_utf16(&value[..end])
        .map(Some)
        .map_err(io::Error::other)
}

fn subkeys(key: HKEY, mut visit: impl FnMut(&str) -> io::Result<()>) -> bool {
    let mut name = [0u16; 256];
    let mut complete = true;
    for i in 0.. {
        let mut len = name.len() as u32;
        let result = unsafe {
            RegEnumKeyExW(
                key,
                i,
                name.as_mut_ptr(),
                &mut len,
                null(),
                null_mut(),
                null_mut(),
                null_mut(),
            )
        };
        if result == ERROR_NO_MORE_ITEMS {
            return complete;
        }
        if result != ERROR_SUCCESS {
            return false;
        }
        if String::from_utf16(&name[..len as usize])
            .map_err(io::Error::other)
            .and_then(|s| visit(&s))
            .is_err()
        {
            complete = false;
        }
    }
    false
}
pub(super) fn refresh(inventory: &mut Inventory) {
    for (root, k) in [
        (HKEY_CURRENT_USER, "Environment"),
        (
            HKEY_LOCAL_MACHINE,
            r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
        ),
    ] {
        match open(root, k, 0).and_then(|key| {
            key.map(|k| string(k.0, "Path"))
                .transpose()
                .map(Option::flatten)
        }) {
            Ok(Some(path)) => {
                for dir in std::env::split_paths(&path) {
                    if dir.is_absolute() && !inventory.search.contains(&dir) {
                        inventory.search.push(dir);
                    }
                }
            }
            Ok(None) => {}
            Err(_) => inventory.path_incomplete = true,
        }
    }
    for (root, view) in [
        (HKEY_LOCAL_MACHINE, KEY_WOW64_64KEY),
        (HKEY_LOCAL_MACHINE, KEY_WOW64_32KEY),
        (HKEY_CURRENT_USER, 0),
    ] {
        match open(
            root,
            r"Software\Microsoft\Windows\CurrentVersion\Uninstall",
            view,
        ) {
            Ok(Some(parent)) => {
                inventory.apps_incomplete |= !subkeys(parent.0, |name| {
                    // 刚刚枚举的子键消失，后一项可能因索引移动而漏读。
                    let item = open(parent.0, name, view)?.ok_or(io::ErrorKind::NotFound)?;
                    if let Some(display) = string(item.0, "DisplayName")? {
                        inventory.windows_apps.push(display);
                    }
                    Ok(())
                });
            }
            Ok(None) => {}
            Err(_) => inventory.apps_incomplete = true,
        }
    }
    match open(
        HKEY_CURRENT_USER,
        r"Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppModel\Repository\Packages",
        0,
    ) {
        Ok(Some(key)) => {
            inventory.apps_incomplete |= !subkeys(key.0, |name| {
                inventory.windows_apps.push(name.into());
                Ok(())
            });
        }
        Ok(None) => {}
        Err(_) => inventory.apps_incomplete = true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn access_denied_and_interrupted_enumeration_are_not_missing_keys() {
        use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_MORE_DATA};
        assert!(!exists(ERROR_FILE_NOT_FOUND).unwrap());
        for code in [ERROR_ACCESS_DENIED, ERROR_MORE_DATA] {
            assert!(exists(code).is_err());
        }
    }
}
