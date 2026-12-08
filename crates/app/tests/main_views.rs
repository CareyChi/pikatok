//! 主窗口视图装配：页面切换与范围尺选择能到达视图层。

mod common;

use std::{fs, rc::Rc};

use app::bridge::Bridge;
use app::bridge::main_window::ui::{MainView, MainWindow};
use app::bridge::main_window::views::{MainViews, Page, SharedSettings, ViewEnv};
use app::bridge::main_window::{QuickRange, RangeRulerState};
use app::settings::Settings;
use app::usage::{UsageConfig, spawn_usage};
use crossbeam_channel::unbounded;
use jiff::civil::date;
use slint::platform::{
    Platform, PlatformError, WindowAdapter,
    software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
};

struct Offscreen(Rc<MinimalSoftwareWindow>);

impl Platform for Offscreen {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

#[test]
fn attached_views_follow_window_pages_and_ruler_selection() {
    common::init_resources();
    let dir = std::env::temp_dir().join(format!("pikatok-main-views-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("pikatok.db");
    drop(store::open(&db_path).unwrap());

    // 离屏平台：只创建软件渲染窗口，不依赖显示环境。
    let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Offscreen(adapter))).unwrap();
    let window = MainWindow::new().unwrap();

    let (signals_tx, signals) = unbounded();
    let bridge = Bridge::new((), dir.join("settings.toml"), None, signals).unwrap();
    let (writer, writes) = unbounded();
    let usage = spawn_usage(UsageConfig {
        db_path: db_path.clone(),
        builtin: Vec::new(),
        user_plugin_dir: dir.join("plugins"),
        env: plugin::Environment::current().unwrap(),
        sender: writer.clone(),
        passive: None,
    })
    .unwrap();

    let settings = SharedSettings::new(Settings::default(), bridge.settings_saver());
    let mut ruler = RangeRulerState::new(date(2026, 12, 7), &settings.get().money);
    let views = MainViews::attach(
        &window,
        &bridge,
        ViewEnv {
            data_dir: dir.clone(),
            db_path,
            writer,
            usage: usage.control.clone(),
        },
        Rc::clone(&settings),
        &mut ruler,
    );

    assert_eq!(views.page(), None);
    views.window_shown();
    assert_eq!(views.page(), Some(Page::Overview));

    window.invoke_switch_view(MainView::Ledger);
    assert_eq!(views.page(), Some(Page::Ledger));

    // 设置打开时直接切视图，设置随之关闭
    window.set_settings_open(true);
    window.invoke_settings_toggled(true);
    assert_eq!(views.page(), Some(Page::Settings));
    window.invoke_switch_view(MainView::Pricing);
    assert!(!window.get_settings_open());
    assert_eq!(views.page(), Some(Page::Pricing));

    ruler.select_preset(QuickRange::Today);
    assert_eq!(views.range(), ruler.selected_range());
    assert_eq!(views.range().start, date(2026, 12, 7));

    views.window_hidden();
    assert_eq!(views.page(), None);

    // 设置线程与用量线程持有的通道须先关闭
    drop(views);
    drop(settings);
    usage.stop().unwrap();
    drop((signals_tx, writes));
    bridge.join().unwrap();
    fs::remove_dir_all(&dir).unwrap();
}
