use std::io;

/// 发送一条系统通知。
#[cfg(target_os = "windows")]
pub fn send_notification(title: &str, body: &str) -> io::Result<()> {
    use windows::{
        Data::Xml::Dom::XmlDocument,
        UI::Notifications::{ToastNotification, ToastNotificationManager},
        Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize},
        core::HSTRING,
    };
    use windows_sys::{
        Win32::{
            Foundation::ERROR_SUCCESS,
            System::Registry::{HKEY_CURRENT_USER, REG_SZ, RegSetKeyValueW},
        },
        w,
    };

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

    // 调用线程是配额服务的工作线程，未初始化 WinRT，故在此初始化（多线程单元，无消息循环需求）。
    // RoInitialize 成功（含已初始化的 S_FALSE）后守卫才存在，析构时配对 RoUninitialize；
    // 失败时直接返回错误，且不反初始化，因为本函数没有完成初始化。
    struct WinRtApartment;
    impl Drop for WinRtApartment {
        fn drop(&mut self) {
            // SAFETY: 守卫只在当前线程的 RoInitialize 成功后创建。
            unsafe { RoUninitialize() };
        }
    }
    // SAFETY: RoInitialize 没有指针参数；成功后守卫声明在 WinRT 对象之前，故对象先于 RoUninitialize 释放。
    unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.map_err(io::Error::other)?;
    let _apartment = WinRtApartment;

    let document = XmlDocument::new().map_err(io::Error::other)?;
    document
        .LoadXml(&HSTRING::from(toast_xml(title, body)))
        .map_err(io::Error::other)?;
    let toast = ToastNotification::CreateToastNotification(&document).map_err(io::Error::other)?;
    let notifier = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(APP_ID))
        .map_err(io::Error::other)?;
    notifier.Show(&toast).map_err(io::Error::other)
}

/// 组装 toast 内容：标题与正文依次写入两个 `text` 元素，文本按 XML 转义。
#[cfg(target_os = "windows")]
fn toast_xml(title: &str, body: &str) -> String {
    let mut xml = String::from(r#"<toast><visual><binding template="ToastGeneric"><text>"#);
    push_escaped(&mut xml, title);
    xml.push_str("</text><text>");
    push_escaped(&mut xml, body);
    xml.push_str("</text></binding></visual></toast>");
    xml
}

#[cfg(target_os = "windows")]
fn push_escaped(out: &mut String, text: &str) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::toast_xml;

    #[test]
    fn toast_text_is_xml_escaped_and_plain_text_kept() {
        assert_eq!(
            toast_xml("A & <B>", "\"q\" 'x'"),
            concat!(
                r#"<toast><visual><binding template="ToastGeneric">"#,
                "<text>A &amp; &lt;B&gt;</text>",
                "<text>&quot;q&quot; &apos;x&apos;</text>",
                "</binding></visual></toast>",
            )
        );
        assert_eq!(
            toast_xml("标题", "正文"),
            concat!(
                r#"<toast><visual><binding template="ToastGeneric">"#,
                "<text>标题</text><text>正文</text>",
                "</binding></visual></toast>",
            )
        );
    }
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
