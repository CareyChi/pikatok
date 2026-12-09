//! 托盘图标与右键菜单（ui.md §3.1、dev-ui.md U02、U10、U13）。
//!
//! 菜单动作以回调暴露给装配层，本模块不直接绑定业务线程。
//! 图标在运行时绘制；电量档位、颜色与提示文字由装配层给出。

use std::ops::Range;

use crate::platform::PhysicalRect;

/// 托盘左键点击、悬停与右键菜单产出的动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    /// 左键点击托盘图标：显示或隐藏主窗口，同时收起电量面板。
    ToggleMainWindow,
    /// Windows 指针进入或在托盘图标上移动：弹出电量面板（附带物理像素矩形）。
    HoverEnter(PhysicalRect),
    /// Windows 指针离开托盘图标。
    HoverLeave,
    /// Windows 右键菜单打开时收起电量面板。
    DismissPanel,
    /// Linux 右键菜单：打开电量面板。
    OpenPanel,
    /// 右键菜单：打开主窗口。
    OpenMainWindow,
    /// 右键菜单：立即刷新。
    RefreshNow,
    /// 右键菜单：暂停采集。
    TogglePauseIngest,
    /// 右键菜单“切换配置”子菜单：配置 id。
    SwitchProfile(i64),
    /// 右键菜单：退出。
    Quit,
}

/// “切换配置”子菜单中的一项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayProfile {
    pub id: i64,
    pub label: String,
    /// 当前生效的配置，显示勾选。
    pub current: bool,
}

/// “切换配置”子菜单的标题。
fn profiles_label() -> String {
    crate::tr!("切换配置")
}

/// 托盘初始化结果。
pub enum TrayStartup {
    /// 托盘创建成功，需保持句柄存活至进程结束。
    Available(TrayHandle),
    /// 当前桌面环境不支持托盘（如 Linux 无 StatusNotifierItem），应以主窗口启动（architecture.md §7.1）。
    Unavailable,
}

/// 托盘初始化错误。
#[derive(Debug, thiserror::Error)]
pub enum TrayError {
    #[error("创建托盘图标失败：{0}")]
    Build(String),
    #[error("更新托盘图标失败：{0}")]
    Update(String),
}

/// 托盘图标内容；颜色由装配层按主题变量给出。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayIconArt {
    /// 没有额度窗口数据时的静态标志（几何边框与内条，不含任何平台或服务商标志）。
    Mark { frame: [u8; 3], accent: [u8; 3] },
    /// 带小圆角的矩形，内部按剩余比例从左填充。
    Battery {
        remaining_ppm: u32,
        frame: [u8; 3],
        fill: [u8; 3],
    },
}

/// 读到额度数据之前的静态标志。
const INITIAL_ART: TrayIconArt = TrayIconArt::Mark {
    frame: [0x1c, 0x1b, 0x19],
    accent: [0xe8, 0xb4, 0x00],
};

/// 绘制 `size`×`size` 的 RGBA 图标，支持 16/20/24/32 px。
pub fn build_icon_rgba(art: TrayIconArt, size: u32) -> Vec<u8> {
    let mut rgba = vec![0_u8; (size * size * 4) as usize];
    let mut paint = |x: Range<u32>, y: Range<u32>, [r, g, b]: [u8; 3]| {
        for y in y {
            for x in x.clone() {
                let index = ((y * size + x) * 4) as usize;
                rgba[index..index + 4].copy_from_slice(&[r, g, b, 0xff]);
            }
        }
    };
    match art {
        TrayIconArt::Mark { frame, accent } => {
            let border = size / 8;
            paint(0..size, 0..border, frame);
            paint(0..size, size - border..size, frame);
            paint(0..border, 0..size, frame);
            paint(size - border..size, 0..size, frame);
            let left = border + size / 16;
            let top = border + size / 8;
            paint(left..size - left, top..size - top, accent);
        }
        TrayIconArt::Battery {
            remaining_ppm,
            frame,
            fill,
        } => {
            let line = (size / 12).max(1);
            let top = size * 3 / 16;
            let bottom = size - top;

            let pad = line * 2;
            let inner = size - pad * 2;
            let remaining = u64::from(remaining_ppm.min(1_000_000));
            // 非零剩余至少点亮一列，与耗尽区分。
            let filled = if remaining == 0 {
                0
            } else {
                ((remaining * u64::from(inner) + 500_000) / 1_000_000).max(1) as u32
            };
            paint(pad..pad + filled, top + pad..bottom - pad, fill);

            // 外框：8×8 超采样得到圆角处各像素的覆盖率。
            const SAMPLES: u32 = 8;
            let radius = (size as f32 * 0.15).clamp(2.0, 5.0);
            let inside = |px: f32, py: f32, inset: f32| {
                let radius = (radius - inset).max(0.0);
                let dx = px - px.clamp(inset + radius, size as f32 - inset - radius);
                let dy = py - py.clamp(top as f32 + inset + radius, bottom as f32 - inset - radius);
                dx * dx + dy * dy <= radius * radius
            };
            for y in top..bottom {
                for x in 0..size {
                    let hits = (0..SAMPLES * SAMPLES)
                        .filter(|sample| {
                            let px = x as f32 + ((sample % SAMPLES) as f32 + 0.5) / SAMPLES as f32;
                            let py = y as f32 + ((sample / SAMPLES) as f32 + 0.5) / SAMPLES as f32;
                            inside(px, py, 0.0) && !inside(px, py, line as f32)
                        })
                        .count() as u32;
                    if hits > 0 {
                        let alpha = (hits * 255 / (SAMPLES * SAMPLES)) as u8;
                        let index = ((y * size + x) * 4) as usize;
                        rgba[index..index + 4]
                            .copy_from_slice(&[frame[0], frame[1], frame[2], alpha]);
                    }
                }
            }
        }
    }
    rgba
}

#[cfg(any(target_os = "windows", test))]
pub(crate) fn build_placeholder_icon_rgba(size: u32) -> Vec<u8> {
    build_icon_rgba(INITIAL_ART, size)
}

#[cfg(target_os = "windows")]
mod imp {
    use std::{cell::Cell, sync::Arc};

    use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
    use tray_icon::{
        MouseButton, MouseButtonState, Rect, TrayIcon, TrayIconBuilder, TrayIconEvent,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSMICON};

    use super::{
        TrayAction, TrayError, TrayIconArt, TrayProfile, TrayStartup, build_icon_rgba,
        build_placeholder_icon_rgba, profiles_label,
    };
    use crate::platform::PhysicalRect;

    /// 子菜单配置项的菜单标识前缀，其后是配置 id。
    const PROFILE_ITEM: &str = "profile:";

    /// 通知区域小图标的像素尺寸，取不小于系统值的支持尺寸。
    fn icon_size() -> u32 {
        // SAFETY: GetSystemMetrics 不接收指针参数。
        let metric = unsafe { GetSystemMetrics(SM_CXSMICON) };
        [16, 20, 24, 32]
            .into_iter()
            .find(|&size| size as i32 >= metric)
            .unwrap_or(32)
    }

    pub struct TrayHandle {
        tray: TrayIcon,
        open_item: MenuItem,
        refresh_item: MenuItem,
        pause_item: MenuItem,
        quit_item: MenuItem,
        profiles_menu: Submenu,
        paused: Cell<bool>,
    }

    impl TrayHandle {
        /// 重建“切换配置”子菜单；各组之间以分隔线隔开，没有配置时子菜单不可用。
        pub fn set_profiles(&self, groups: &[Vec<TrayProfile>]) -> Result<(), TrayError> {
            while self.profiles_menu.remove_at(0).is_some() {}
            for (index, group) in groups.iter().enumerate() {
                if index > 0 {
                    self.profiles_menu
                        .append(&PredefinedMenuItem::separator())
                        .map_err(|e| TrayError::Update(e.to_string()))?;
                }
                for profile in group {
                    let item = CheckMenuItem::with_id(
                        format!("{PROFILE_ITEM}{}", profile.id),
                        // 单个 & 会被当作助记键标记。
                        profile.label.replace('&', "&&"),
                        true,
                        profile.current,
                        None,
                    );
                    self.profiles_menu
                        .append(&item)
                        .map_err(|e| TrayError::Update(e.to_string()))?;
                }
            }
            self.profiles_menu.set_enabled(!groups.is_empty());
            Ok(())
        }

        /// 查询托盘图标当前物理矩形（可用于定位回退或验证）。
        pub fn icon_rect(&self) -> Option<PhysicalRect> {
            self.tray.rect().map(rect_to_physical)
        }

        pub fn set_ingest_paused(&self, paused: bool) {
            self.paused.set(paused);
            self.pause_item.set_text(super::pause_label(paused));
        }

        /// 界面语言变化：按当前语言重写菜单文字。
        pub fn set_language(&self) {
            self.open_item.set_text(crate::tr!("打开主窗口"));
            self.refresh_item.set_text(crate::tr!("立即刷新"));
            self.pause_item
                .set_text(super::pause_label(self.paused.get()));
            self.quit_item.set_text(crate::tr!("退出"));
            self.profiles_menu.set_text(profiles_label());
        }

        /// 更换图标。Windows 上指针悬停弹出电量面板，不显示系统悬停提示（ui.md §3.1）。
        pub fn set_status(&self, art: TrayIconArt, _tooltip: &str) -> Result<(), TrayError> {
            let size = icon_size();
            let icon = tray_icon::Icon::from_rgba(build_icon_rgba(art, size), size, size)
                .map_err(|e| TrayError::Update(e.to_string()))?;
            self.tray
                .set_icon(Some(icon))
                .map_err(|e| TrayError::Update(e.to_string()))
        }
    }

    fn rect_to_physical(rect: Rect) -> PhysicalRect {
        PhysicalRect {
            x: rect.position.x.round() as i32,
            y: rect.position.y.round() as i32,
            width: rect.size.width as i32,
            height: rect.size.height as i32,
        }
    }

    pub fn create_tray(
        on_action: impl Fn(TrayAction) + Send + Sync + 'static,
    ) -> Result<TrayStartup, TrayError> {
        let open_item = MenuItem::new(crate::tr!("打开主窗口"), true, None);
        let refresh_item = MenuItem::new(crate::tr!("立即刷新"), true, None);
        let pause_item = MenuItem::new(super::pause_label(false), true, None);
        let quit_item = MenuItem::new(crate::tr!("退出"), true, None);
        let profiles_menu = Submenu::new(profiles_label(), false);

        let open_id = open_item.id().clone();
        let refresh_id = refresh_item.id().clone();
        let pause_id = pause_item.id().clone();
        let quit_id = quit_item.id().clone();

        let menu = Menu::new();
        menu.append(&open_item)
            .map_err(|e| TrayError::Build(e.to_string()))?;
        menu.append(&refresh_item)
            .map_err(|e| TrayError::Build(e.to_string()))?;
        menu.append(&pause_item)
            .map_err(|e| TrayError::Build(e.to_string()))?;
        menu.append(&profiles_menu)
            .map_err(|e| TrayError::Build(e.to_string()))?;
        menu.append(&PredefinedMenuItem::separator())
            .map_err(|e| TrayError::Build(e.to_string()))?;
        menu.append(&quit_item)
            .map_err(|e| TrayError::Build(e.to_string()))?;

        let size = icon_size();
        let icon = tray_icon::Icon::from_rgba(build_placeholder_icon_rgba(size), size, size)
            .map_err(|e| TrayError::Build(e.to_string()))?;

        let tray = TrayIconBuilder::new()
            .with_icon(icon)
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_menu_on_right_click(true)
            .build()
            .map_err(|e| TrayError::Build(e.to_string()))?;

        let fallback_rect = tray.rect().map(rect_to_physical);
        let callback = Arc::new(on_action);

        let tray_cb = Arc::clone(&callback);
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            let anchor_from = |rect: Rect, position: tray_icon::dpi::PhysicalPosition<f64>| {
                if rect.size.width > 0 && rect.size.height > 0 {
                    rect_to_physical(rect)
                } else {
                    fallback_rect.unwrap_or(PhysicalRect {
                        x: position.x.round() as i32,
                        y: position.y.round() as i32,
                        width: 1,
                        height: 1,
                    })
                }
            };
            match event {
                TrayIconEvent::Enter { position, rect, .. }
                | TrayIconEvent::Move { position, rect, .. } => {
                    tray_cb(TrayAction::HoverEnter(anchor_from(rect, position)));
                }
                TrayIconEvent::Leave { .. } => {
                    tray_cb(TrayAction::HoverLeave);
                }
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } => {
                    tray_cb(TrayAction::ToggleMainWindow);
                }
                TrayIconEvent::Click {
                    button: MouseButton::Right,
                    button_state: MouseButtonState::Down | MouseButtonState::Up,
                    ..
                } => {
                    tray_cb(TrayAction::DismissPanel);
                }
                _ => {}
            }
        }));

        let menu_cb = callback;
        MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
            if event.id == open_id {
                menu_cb(TrayAction::OpenMainWindow);
            } else if event.id == refresh_id {
                menu_cb(TrayAction::RefreshNow);
            } else if event.id == pause_id {
                menu_cb(TrayAction::TogglePauseIngest);
            } else if event.id == quit_id {
                menu_cb(TrayAction::Quit);
            } else if let Some(id) = event.id.0.strip_prefix(PROFILE_ITEM) {
                menu_cb(TrayAction::SwitchProfile(
                    id.parse().expect("菜单标识由本模块按配置 id 生成"),
                ));
            }
        })));

        Ok(TrayStartup::Available(TrayHandle {
            tray,
            open_item,
            refresh_item,
            pause_item,
            quit_item,
            profiles_menu,
            paused: Cell::new(false),
        }))
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use ksni::blocking::{Handle, TrayMethods};
    use ksni::menu::{CheckmarkItem, MenuItem, StandardItem, SubMenu};
    use ksni::{Icon, Tray};

    use super::{
        INITIAL_ART, TrayAction, TrayError, TrayIconArt, TrayProfile, TrayStartup, build_icon_rgba,
        profiles_label,
    };
    use crate::platform::PhysicalRect;

    pub struct TrayHandle {
        tray: Handle<LinuxTray>,
    }

    impl TrayHandle {
        pub fn icon_rect(&self) -> Option<PhysicalRect> {
            None
        }

        pub fn set_ingest_paused(&self, paused: bool) {
            self.tray.update(|tray| tray.paused = paused);
        }

        /// 界面语言变化：菜单在下一次更新时按当前语言重建。
        pub fn set_language(&self) {
            self.tray.update(|_| {});
        }

        /// 更换“切换配置”子菜单内容。
        pub fn set_profiles(&self, groups: &[Vec<TrayProfile>]) -> Result<(), TrayError> {
            let groups = groups.to_vec();
            self.tray
                .update(move |tray| tray.profiles = groups)
                .ok_or_else(|| TrayError::Update("托盘服务已停止".into()))
        }

        /// 更换图标与悬停提示。
        pub fn set_status(&self, art: TrayIconArt, tooltip: &str) -> Result<(), TrayError> {
            let tooltip = tooltip.to_string();
            self.tray
                .update(move |tray| {
                    tray.art = art;
                    tray.tooltip = tooltip;
                })
                .ok_or_else(|| TrayError::Update("托盘服务已停止".into()))
        }
    }

    impl Drop for TrayHandle {
        fn drop(&mut self) {
            self.tray.shutdown().wait();
        }
    }

    struct LinuxTray {
        on_action: Box<dyn Fn(TrayAction) + Send + Sync>,
        paused: bool,
        art: TrayIconArt,
        tooltip: String,
        profiles: Vec<Vec<TrayProfile>>,
    }

    impl LinuxTray {
        /// “切换配置”子菜单；各组之间以分隔线隔开，没有配置时不可用。
        fn profiles_menu(&self) -> MenuItem<Self> {
            let mut entries: Vec<MenuItem<Self>> = Vec::new();
            for (index, group) in self.profiles.iter().enumerate() {
                if index > 0 {
                    entries.push(MenuItem::Separator);
                }
                for profile in group {
                    let id = profile.id;
                    entries.push(
                        CheckmarkItem {
                            // 单个下划线会被当作访问键标记。
                            label: profile.label.replace('_', "__"),
                            checked: profile.current,
                            activate: Box::new(move |tray: &mut Self| {
                                (tray.on_action)(TrayAction::SwitchProfile(id));
                            }),
                            ..Default::default()
                        }
                        .into(),
                    );
                }
            }
            SubMenu {
                label: profiles_label(),
                enabled: !self.profiles.is_empty(),
                submenu: entries,
                ..Default::default()
            }
            .into()
        }
    }

    impl Tray for LinuxTray {
        fn id(&self) -> String {
            "pikatok".into()
        }

        fn title(&self) -> String {
            "pikatok".into()
        }

        fn icon_pixmap(&self) -> Vec<Icon> {
            [16, 20, 24, 32]
                .into_iter()
                .map(|size| {
                    let mut data = build_icon_rgba(self.art, size);
                    // StatusNotifierItem 的像素格式为 ARGB，Alpha 字节在前。
                    let (pixels, _) = data.as_chunks_mut::<4>();
                    for pixel in pixels {
                        pixel.rotate_right(1);
                    }
                    Icon {
                        width: size as i32,
                        height: size as i32,
                        data,
                    }
                })
                .collect()
        }

        fn tool_tip(&self) -> ksni::ToolTip {
            ksni::ToolTip {
                title: self.tooltip.clone(),
                ..Default::default()
            }
        }

        fn activate(&mut self, _x: i32, _y: i32) {
            (self.on_action)(TrayAction::ToggleMainWindow);
        }

        fn menu(&self) -> Vec<MenuItem<Self>> {
            fn item(label: &str, action: TrayAction) -> MenuItem<LinuxTray> {
                StandardItem {
                    label: label.into(),
                    activate: Box::new(move |tray: &mut LinuxTray| (tray.on_action)(action)),
                    ..Default::default()
                }
                .into()
            }

            vec![
                item(&crate::tr!("电量面板"), TrayAction::OpenPanel),
                item(&crate::tr!("打开主窗口"), TrayAction::OpenMainWindow),
                item(&crate::tr!("立即刷新"), TrayAction::RefreshNow),
                item(
                    &super::pause_label(self.paused),
                    TrayAction::TogglePauseIngest,
                ),
                self.profiles_menu(),
                MenuItem::Separator,
                item(&crate::tr!("退出"), TrayAction::Quit),
            ]
        }
    }

    pub fn create_tray(
        on_action: impl Fn(TrayAction) + Send + Sync + 'static,
    ) -> Result<TrayStartup, TrayError> {
        let tray = LinuxTray {
            on_action: Box::new(on_action),
            paused: false,
            art: INITIAL_ART,
            tooltip: "pikatok".into(),
            profiles: Vec::new(),
        };
        match tray.assume_sni_available(false).spawn() {
            Ok(tray) => Ok(TrayStartup::Available(TrayHandle { tray })),
            Err(error) => startup_error(error),
        }
    }

    fn startup_error(error: ksni::Error) -> Result<TrayStartup, TrayError> {
        match error {
            ksni::Error::Watcher(_) | ksni::Error::WontShow => Ok(TrayStartup::Unavailable),
            error => Err(TrayError::Build(error.to_string())),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn activation_and_menu_send_actions() {
            let (send, receive) = crossbeam_channel::unbounded();
            let mut tray = LinuxTray {
                on_action: Box::new(move |action| send.send(action).unwrap()),
                paused: false,
                art: INITIAL_ART,
                tooltip: "pikatok".into(),
                profiles: vec![vec![TrayProfile {
                    id: 7,
                    label: "示例_配置".into(),
                    current: true,
                }]],
            };
            tray.activate(-120, 42);
            for entry in tray.menu() {
                match entry {
                    MenuItem::Standard(item) => (item.activate)(&mut tray),
                    MenuItem::SubMenu(menu) => {
                        for child in menu.submenu {
                            if let MenuItem::Checkmark(item) = child {
                                assert!(item.checked);
                                assert_eq!(item.label, "示例__配置");
                                (item.activate)(&mut tray);
                            }
                        }
                    }
                    _ => {}
                }
            }
            assert_eq!(
                receive.try_iter().collect::<Vec<_>>(),
                [
                    TrayAction::ToggleMainWindow,
                    TrayAction::OpenPanel,
                    TrayAction::OpenMainWindow,
                    TrayAction::RefreshNow,
                    TrayAction::TogglePauseIngest,
                    TrayAction::SwitchProfile(7),
                    TrayAction::Quit,
                ]
            );
        }

        #[test]
        fn missing_host_makes_tray_unavailable() {
            assert!(matches!(
                startup_error(ksni::Error::WontShow),
                Ok(TrayStartup::Unavailable)
            ));
        }

        #[test]
        fn dbus_connection_failure_is_a_build_error() {
            let error = std::io::Error::other("测试连接失败");
            assert!(matches!(
                startup_error(ksni::Error::Dbus(error.into())),
                Err(TrayError::Build(message)) if message.contains("测试连接失败")
            ));
        }
    }
}

pub use imp::{TrayHandle, create_tray};

fn pause_label(paused: bool) -> String {
    if paused {
        crate::tr!("恢复采集")
    } else {
        crate::tr!("暂停采集")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholder_icon_has_expected_rgba_layout() {
        let rgba = build_placeholder_icon_rgba(16);
        assert_eq!(rgba.len(), 16 * 16 * 4);
        // 左上角边框像素
        assert_eq!(&rgba[0..4], &[0x1c, 0x1b, 0x19, 0xff]);
        // 中心填充像素（x=8, y=8）
        let center = (8 * 16 + 8) * 4;
        assert_eq!(&rgba[center..center + 4], &[0xe8, 0xb4, 0x00, 0xff]);
    }

    #[test]
    fn battery_fill_follows_remaining_at_every_size() {
        const FRAME: [u8; 3] = [1, 2, 3];
        const FILL: [u8; 3] = [4, 5, 6];
        // 中线上填充色的列数；去掉凸起后内腔宽度为 size - line * 4。
        for (size, inner) in [(16_u32, 12_u32), (20, 16), (24, 16), (32, 24)] {
            let filled = |remaining_ppm| {
                let rgba = build_icon_rgba(
                    TrayIconArt::Battery {
                        remaining_ppm,
                        frame: FRAME,
                        fill: FILL,
                    },
                    size,
                );
                (0..size)
                    .filter(|&x| {
                        let index = ((size / 2 * size + x) * 4) as usize;
                        rgba[index..index + 3] == FILL && rgba[index + 3] == 0xff
                    })
                    .count() as u32
            };
            assert_eq!(filled(0), 0, "{size}px 耗尽");
            assert_eq!(filled(1), 1, "{size}px 极低");
            assert_eq!(filled(500_000), inner.div_ceil(2), "{size}px 半量");
            assert_eq!(filled(1_000_000), inner, "{size}px 全满");
        }
    }

    #[test]
    fn rounded_rect_icon_has_antialiased_corners_and_no_nub() {
        const FRAME: [u8; 3] = [10, 20, 30];
        const FILL: [u8; 3] = [40, 50, 60];
        for size in [16_u32, 20, 24, 32] {
            let rgba = build_icon_rgba(
                TrayIconArt::Battery {
                    remaining_ppm: 500_000,
                    frame: FRAME,
                    fill: FILL,
                },
                size,
            );
            let pixel = |x: u32, y: u32| {
                let i = ((y * size + x) * 4) as usize;
                [rgba[i], rgba[i + 1], rgba[i + 2], rgba[i + 3]]
            };
            let top = size * 3 / 16;
            let bottom = size - top;

            // 矩形上下外侧全透明
            for x in 0..size {
                assert_eq!(pixel(x, 0)[3], 0, "{size}px 顶外侧 x={x}");
                assert_eq!(pixel(x, size - 1)[3], 0, "{size}px 底外侧 x={x}");
            }

            // 四个外角像素受圆角裁切，不是实心；且对称一致
            let corners = [
                pixel(0, top)[3],
                pixel(size - 1, top)[3],
                pixel(0, bottom - 1)[3],
                pixel(size - 1, bottom - 1)[3],
            ];
            for alpha in corners {
                assert!(alpha < 0xff, "{size}px 外角不应是实心：{corners:?}");
            }
            assert!(
                corners.windows(2).all(|w| w[0] == w[1]),
                "{size}px 四角应对称：{corners:?}"
            );

            // 外框存在抗锯齿半透明像素（0 < alpha < 255）
            let antialiased = (top..bottom)
                .flat_map(|y| (0..size).map(move |x| (x, y)))
                .any(|(x, y)| {
                    let p = pixel(x, y);
                    p[0..3] == FRAME && p[3] > 0 && p[3] < 0xff
                });
            assert!(antialiased, "{size}px 圆角缺少抗锯齿像素");

            // 左右边框在垂直中线对称（无电池凸起）
            let mid_y = size / 2;
            assert_eq!(
                pixel(0, mid_y),
                pixel(size - 1, mid_y),
                "{size}px 左右边框应对称无凸起"
            );
            assert_eq!(pixel(size - 1, mid_y), [FRAME[0], FRAME[1], FRAME[2], 0xff]);
        }
    }
}
