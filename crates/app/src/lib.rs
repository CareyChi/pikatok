pub mod accounts;
pub mod bridge;
pub mod data_dir;
pub mod i18n;
pub mod logging;
pub mod platform;
pub mod price_update;
pub mod pricing_service;
pub mod pricing_sync;
pub mod profiles;
pub mod quota_service;
pub mod secrets;
pub mod settings;
pub mod single_instance;
pub mod tray;
pub mod update_check;
pub mod usage;

// 编译进程序的内置插件目录名与清单。
include!(concat!(env!("OUT_DIR"), "/builtin_plugins.rs"));
