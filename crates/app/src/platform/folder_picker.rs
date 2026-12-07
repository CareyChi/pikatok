use std::{io, path::PathBuf};

/// 阻塞选择一个本地文件夹，取消时返回 `Ok(None)`。调用方须在非界面线程执行。
#[cfg(target_os = "windows")]
pub fn pick_folder() -> io::Result<Option<PathBuf>> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::{
        Foundation::ERROR_CANCELLED,
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
            CoTaskMemFree, CoUninitialize,
        },
        UI::Shell::{
            FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog,
            SIGDN_FILESYSPATH,
        },
    };

    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            // SAFETY: 守卫只在当前线程成功初始化 COM 后创建。
            unsafe { CoUninitialize() };
        }
    }

    // SAFETY: 在当前线程初始化 COM，对话框和返回的接口均在守卫释放前销毁。
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED)
            .ok()
            .map_err(io::Error::other)?;
        let _apartment = Apartment;
        let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)
            .map_err(io::Error::other)?;
        let options = dialog.GetOptions().map_err(io::Error::other)?;
        dialog
            .SetOptions(options | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)
            .map_err(io::Error::other)?;
        match dialog.Show(None) {
            Err(error) if error.code() == ERROR_CANCELLED.to_hresult() => return Ok(None),
            result => result.map_err(io::Error::other)?,
        }
        let item = dialog.GetResult().map_err(io::Error::other)?;
        let path = item
            .GetDisplayName(SIGDN_FILESYSPATH)
            .map_err(io::Error::other)?;
        let folder = OsString::from_wide(path.as_wide());
        CoTaskMemFree(Some(path.0.cast()));
        Ok(Some(folder.into()))
    }
}

/// 阻塞选择一个本地文件夹，取消时返回 `Ok(None)`。调用方须在非界面线程执行。
#[cfg(target_os = "linux")]
pub fn pick_folder() -> io::Result<Option<PathBuf>> {
    use ashpd::{
        desktop::{ResponseError, file_chooser::SelectedFiles},
        zbus,
    };

    zbus::block_on(async {
        let request = SelectedFiles::open_file()
            .directory(true)
            .send()
            .await
            .map_err(io::Error::other)?;
        let selection = match request.response() {
            Err(ashpd::Error::Response(ResponseError::Cancelled)) => return Ok(None),
            result => result.map_err(io::Error::other)?,
        };
        let [uri] = selection.uris() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "未返回单个文件夹",
            ));
        };
        let url = url::Url::parse(uri.as_str())
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if url.scheme() != "file" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "未返回本地文件夹",
            ));
        }
        url.to_file_path()
            .map(Some)
            .map_err(|()| io::Error::new(io::ErrorKind::InvalidData, "未返回本地文件夹"))
    })
}
