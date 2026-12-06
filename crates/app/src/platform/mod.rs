#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "windows")]
mod windows;

pub(super) fn initialize() {
    #[cfg(target_os = "linux")]
    linux::initialize();

    #[cfg(target_os = "windows")]
    windows::initialize();
}
