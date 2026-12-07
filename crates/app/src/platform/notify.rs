use std::io;

/// 发送一条系统通知。
#[cfg(target_os = "windows")]
pub fn send_notification(title: &str, body: &str) -> io::Result<()> {
    use windows_sys::{
        Win32::{
            Foundation::ERROR_SUCCESS,
            System::Registry::{HKEY_CURRENT_USER, REG_SZ, RegSetKeyValueW},
        },
        w,
    };
    use winrt_notification::Toast;

    const APP_ID: &str = "pikatok";
    const APP_ID_KEY: windows_sys::core::PCWSTR = w!(r"Software\Classes\AppUserModelId\pikatok");
    const DISPLAY_NAME: windows_sys::core::PCWSTR = w!("DisplayName");

    let display_name: Vec<u16> = APP_ID.encode_utf16().chain([0]).collect();
    // SAFETY: 键名、值名与值数据均以 NUL 结尾，长度以字节计且包含终止符。
    let status = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            APP_ID_KEY,
            DISPLAY_NAME,
            REG_SZ,
            display_name.as_ptr().cast(),
            size_of_val(display_name.as_slice()) as u32,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status as i32));
    }

    Toast::new(APP_ID)
        .title(title)
        .text1(body)
        .show()
        .map_err(io::Error::other)
}

/// 发送一条系统通知。
#[cfg(target_os = "linux")]
pub fn send_notification(title: &str, body: &str) -> io::Result<()> {
    notify_rust::Notification::new()
        .appname("pikatok")
        .summary(title)
        .body(body)
        .show()
        .map(|_| ())
        .map_err(io::Error::other)
}
