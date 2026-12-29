//! 托盘图标与右键菜单（ui.md §3.1、dev-ui.md U02、U10、U13、U37）。
//!
//! 菜单动作以回调暴露给装配层，本模块不直接绑定业务线程。
//! 默认图标是预先生成的应用图标；额度电池样式在运行时绘制。样式、电量档位、颜色与提示文字由装配层给出。
//! Windows 的右键菜单自绘（`menu` 模块），Linux 的菜单由系统绘制。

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
    /// 右键菜单“打开主界面”。
    OpenMainWindow,
    /// 右键菜单“退出”。
    Quit,
}

/// Windows 通知区域事件的图标锚点。系统未给出矩形时使用后备矩形或事件坐标。
#[cfg(windows)]
pub fn icon_event_anchor(
    event: PhysicalRect,
    cached: Option<PhysicalRect>,
    point: crate::platform::PhysicalPoint,
) -> PhysicalRect {
    if event.width > 0 && event.height > 0 {
        event
    } else {
        // 图标可在通知区和隐藏图标区间移动；启动时缓存的位置不能盖过本次指针。
        cached
            .filter(|rect| rect.contains(point))
            .unwrap_or(PhysicalRect {
                x: point.x,
                y: point.y,
                width: 1,
                height: 1,
            })
    }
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
    /// 固定的应用图标。
    App,
    /// 额度电池样式没有额度窗口数据时的静态标志（几何边框与内条，不含任何平台或服务商标志）。
    Mark { frame: [u8; 3], accent: [u8; 3] },
    /// 带小圆角的矩形，内部按剩余比例从左填充。
    Battery {
        remaining_ppm: u32,
        frame: [u8; 3],
        fill: [u8; 3],
    },
}

/// 创建托盘时的图标。
const INITIAL_ART: TrayIconArt = TrayIconArt::App;

/// 托盘图标支持的像素尺寸，从小到大。
const ICON_SIZES: [u32; 5] = [16, 20, 24, 28, 32];

/// 预先生成的应用图标，逐行 RGBA8、非预乘。
fn app_icon_rgba(size: u32) -> &'static [u8] {
    match size {
        16 => include_bytes!("../assets/icon/tray-16.rgba"),
        20 => include_bytes!("../assets/icon/tray-20.rgba"),
        24 => include_bytes!("../assets/icon/tray-24.rgba"),
        28 => include_bytes!("../assets/icon/tray-28.rgba"),
        32 => include_bytes!("../assets/icon/tray-32.rgba"),
        _ => unreachable!("托盘图标只有 16/20/24/28/32 px"),
    }
}

/// 主题渐变期间跟随窗口外边框的定时器是否应停止：进度等于目标端（深色 1、浅色 0）时停止。
pub fn theme_frame_settled(shade: f32, dark: bool) -> bool {
    let target = if dark { 1.0 } else { 0.0 };
    shade == target
}

/// 给出 `size`×`size` 的 RGBA 图标，支持 16/20/24/28/32 px。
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
        TrayIconArt::App => return app_icon_rgba(size).to_vec(),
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
    use std::sync::Arc;

    use tray_icon::{
        MouseButton, MouseButtonState, Rect, TrayIcon, TrayIconBuilder, TrayIconEvent,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSMICON};

    use super::{
        ICON_SIZES, TrayAction, TrayError, TrayIconArt, TrayStartup, build_icon_rgba,
        build_placeholder_icon_rgba,
    };
    use crate::platform::PhysicalRect;

    /// 通知区域小图标的像素尺寸，取不小于系统值的支持尺寸。
    fn icon_size() -> u32 {
        // SAFETY: GetSystemMetrics 不接收指针参数。
        let metric = unsafe { GetSystemMetrics(SM_CXSMICON) };
        ICON_SIZES
            .into_iter()
            .find(|&size| size as i32 >= metric)
            .unwrap_or(32)
    }

    pub struct TrayHandle {
        tray: TrayIcon,
    }

    impl TrayHandle {
        /// 查询托盘图标当前物理矩形（可用于定位回退或验证）。
        pub fn icon_rect(&self) -> Option<PhysicalRect> {
            self.tray.rect().map(rect_to_physical)
        }

        /// 界面语言变化：菜单文字由 `.slint` 的 `@tr()` 按当前语言重新求值。
        pub fn set_language(&self) {}

        /// 同步应用主题（浅色、深色、跟随系统），使自绘菜单跟随设置而非仅跟随系统。
        pub fn set_theme(&self, theme: crate::settings::Theme) {
            super::menu::set_theme(theme);
        }

        pub fn set_tab_focus_enabled(&self, enabled: bool) {
            super::menu::set_tab_focus_enabled(enabled);
        }

        pub fn set_enhanced_readability(&self, enabled: bool) {
            super::menu::set_enhanced_readability(enabled);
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
        let size = icon_size();
        let icon = tray_icon::Icon::from_rgba(build_placeholder_icon_rgba(size), size, size)
            .map_err(|e| TrayError::Build(e.to_string()))?;

        // 右键菜单自绘（ui.md §3.1），不挂系统菜单。
        let tray = TrayIconBuilder::new()
            .with_icon(icon)
            .with_menu_on_left_click(false)
            .with_menu_on_right_click(false)
            .build()
            .map_err(|e| TrayError::Build(e.to_string()))?;

        let fallback_rect = tray.rect().map(rect_to_physical);
        let callback: Arc<dyn Fn(TrayAction) + Send + Sync> = Arc::new(on_action);

        let tray_cb = Arc::clone(&callback);
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            let anchor_from = |rect: Rect, position: tray_icon::dpi::PhysicalPosition<f64>| {
                super::icon_event_anchor(
                    rect_to_physical(rect),
                    fallback_rect,
                    crate::platform::PhysicalPoint {
                        x: position.x.round() as i32,
                        y: position.y.round() as i32,
                    },
                )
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
                    button_state,
                    rect,
                    position,
                    ..
                } => {
                    tray_cb(TrayAction::DismissPanel);
                    // 按下与抬起各报一次，菜单只在抬起时开合。
                    if button_state == MouseButtonState::Up {
                        let anchor = anchor_from(rect, position);
                        let on_action = Arc::clone(&tray_cb);
                        // 菜单窗口在界面线程开合。
                        let _ = slint::invoke_from_event_loop(move || {
                            super::menu::toggle(anchor, &on_action);
                        });
                    }
                }
                _ => {}
            }
        }));

        Ok(TrayStartup::Available(TrayHandle { tray }))
    }
}

/// Windows 自绘右键菜单（ui.md §3.1）：两项，贴托盘图标弹出。
///
/// 菜单窗口常驻、隐藏时不销毁；开合、定位与主题都在界面线程完成。
#[cfg(target_os = "windows")]
mod menu {
    use std::{
        cell::{Cell, RefCell},
        sync::Arc,
        time::Duration,
    };

    use slint::winit_030::{EventResult, WinitWindowAccessor, winit};
    use slint::{ComponentHandle, PhysicalPosition, WindowPosition};

    use super::TrayAction;
    use crate::platform::{
        PhysicalRect, PhysicalSize, apply_window_frame, disable_window_transitions, raise_window,
        reduce_motion_enabled, resolve_panel_position, set_popup_cloaked,
    };

    slint::slint! {
        #[edition = "1.19"]
        import { Theme, ThemeMode } from "../ui/theme.slint";
        import { TrayMenuWindow } from "../ui/tray_menu.slint";
        export { Theme, ThemeMode, TrayMenuWindow }
    }

    fn to_theme_mode(theme: crate::settings::Theme) -> ThemeMode {
        match theme {
            crate::settings::Theme::System => ThemeMode::Auto,
            crate::settings::Theme::Light => ThemeMode::Light,
            crate::settings::Theme::Dark => ThemeMode::Dark,
        }
    }

    /// 菜单动作交给装配层。
    type OnAction = Arc<dyn Fn(TrayAction) + Send + Sync>;

    const THEME_FRAME_INTERVAL: Duration = Duration::from_millis(16);

    struct MenuState {
        window: Option<TrayMenuWindow>,
        open: Cell<bool>,
        pending_reveal: Cell<bool>,
        reveal_generation: Cell<u64>,
        theme: Cell<crate::settings::Theme>,
        tab_focus_enabled: Cell<bool>,
        enhanced_readability: Cell<bool>,
        frame_timer: Option<slint::Timer>,
    }

    thread_local! {
        static MENU: RefCell<MenuState> = const {
            RefCell::new(MenuState {
                window: None,
                open: Cell::new(false),
                pending_reveal: Cell::new(false),
                reveal_generation: Cell::new(0),
                theme: Cell::new(crate::settings::Theme::System),
                tab_focus_enabled: Cell::new(false),
                enhanced_readability: Cell::new(true),
                frame_timer: None,
            })
        };
    }

    pub(super) fn is_open() -> bool {
        MENU.with_borrow(|state| state.open.get())
    }

    /// 预建菜单窗口，使原生窗口在首次右键前就绪并保持隐藏。须在事件循环启动前调用：
    /// 创建组件即登记原生窗口，事件循环一启动就建出，早于任何托盘事件。
    pub(super) fn prime(on_action: &OnAction) {
        window(on_action);
    }

    /// DWM 遮蔽不受 winit 显示窗口时重写扩展样式的影响。
    fn set_cloaked(menu: &TrayMenuWindow, cloaked: bool) {
        if !menu.window().has_winit_window() {
            return;
        }
        if let Err(error) = set_popup_cloaked(menu.window(), cloaked) {
            eprintln!("设置托盘菜单遮蔽失败：{error}");
        }
    }

    /// 同步应用主题设置；窗口已创建时立即更新配色与边框色。
    pub(super) fn set_theme(theme: crate::settings::Theme) {
        MENU.with_borrow(|state| state.theme.set(theme));
        if let Some(menu) = current() {
            menu.global::<Theme>().set_mode(to_theme_mode(theme));
            apply_frame(&menu);
        }
    }

    /// 当前菜单窗口的强引用；菜单尚未创建时为 `None`。
    fn current() -> Option<TrayMenuWindow> {
        MENU.with_borrow(|menu| menu.window.as_ref().map(TrayMenuWindow::clone_strong))
    }

    pub(super) fn set_tab_focus_enabled(enabled: bool) {
        MENU.with_borrow(|state| state.tab_focus_enabled.set(enabled));
        if let Some(menu) = current() {
            menu.set_tab_focus_enabled(enabled);
        }
    }

    pub(super) fn set_enhanced_readability(enabled: bool) {
        MENU.with_borrow(|state| state.enhanced_readability.set(enabled));
        if let Some(menu) = current() {
            menu.set_enhanced_readability(enabled);
        }
    }

    /// 右键点击托盘图标：菜单已打开则关闭（点击菜单外），否则贴图标弹出。
    pub(super) fn toggle(anchor: PhysicalRect, on_action: &OnAction) {
        if MENU.with_borrow(|menu| menu.open.get()) {
            close();
            return;
        }
        let Some(menu) = window(on_action) else {
            return;
        };
        show(&menu, anchor);
    }

    /// 关闭菜单；未打开时无操作，同时清除待显示标记。
    fn close() {
        let menu = MENU.with_borrow(|menu| {
            menu.pending_reveal.set(false);
            menu.reveal_generation
                .set(menu.reveal_generation.get().wrapping_add(1));
            if !menu.open.get() {
                return None;
            }
            menu.open.set(false);
            menu.window.as_ref().map(TrayMenuWindow::clone_strong)
        });
        if let Some(menu) = menu
            && let Err(error) = menu.hide()
        {
            eprintln!("隐藏托盘菜单失败：{error}");
        }
    }

    fn schedule_reveal() {
        let seq = MENU.with_borrow(|state| {
            if state.open.get() && state.pending_reveal.replace(false) {
                Some(state.reveal_generation.get())
            } else {
                None
            }
        });
        if let Some(seq) = seq {
            slint::Timer::single_shot(Duration::ZERO, move || {
                let visible = MENU
                    .with_borrow(|state| state.open.get() && state.reveal_generation.get() == seq);
                if visible && let Some(menu) = current() {
                    set_cloaked(&menu, false);
                }
            });
        }
    }

    fn handle_window_event(event: &winit::event::WindowEvent) {
        match event {
            // 点击菜单外：菜单失去焦点即关闭。
            winit::event::WindowEvent::Focused(false) => close(),
            winit::event::WindowEvent::ThemeChanged(theme) => {
                if let Some(menu) = current() {
                    menu.global::<Theme>()
                        .set_system_dark(matches!(*theme, winit::window::Theme::Dark));
                    apply_frame(&menu);
                }
            }
            // 本事件返回后 Slint 才绘制，解除遮蔽排到下一轮，避免露出白底或上次画面。
            winit::event::WindowEvent::RedrawRequested => schedule_reveal(),
            _ => {}
        }
    }

    /// 取得菜单窗口；首次右键时创建并绑定回调。
    fn window(on_action: &OnAction) -> Option<TrayMenuWindow> {
        if let Some(menu) = current() {
            return Some(menu);
        }
        let menu = match TrayMenuWindow::new() {
            Ok(menu) => menu,
            Err(error) => {
                eprintln!("创建托盘菜单窗口失败：{error}");
                return None;
            }
        };
        menu.set_tab_focus_enabled(MENU.with_borrow(|state| state.tab_focus_enabled.get()));
        menu.set_enhanced_readability(MENU.with_borrow(|state| state.enhanced_readability.get()));
        let activated = Arc::clone(on_action);
        menu.on_activated(move |index| {
            // 选中一项后关闭，再把动作交给装配层。
            close();
            match index {
                0 => activated(TrayAction::OpenMainWindow),
                1 => activated(TrayAction::Quit),
                _ => {}
            }
        });
        menu.on_close_requested(close);
        menu.window().on_winit_window_event(|_window, event| {
            handle_window_event(event);
            EventResult::Propagate
        });
        MENU.with_borrow_mut(|state| state.window = Some(menu.clone_strong()));
        Some(menu)
    }

    /// 按指定缩放比贴托盘图标定位菜单；靠近屏幕边缘时收进图标所在显示器的工作区。
    fn position_menu(menu: &TrayMenuWindow, anchor: PhysicalRect, scale: f32) {
        let size = PhysicalSize {
            width: (menu.get_menu_width() * scale).round() as i32,
            height: (menu.get_menu_height() * scale).round() as i32,
        };
        if let Some(position) = resolve_panel_position(menu.window(), Some(anchor), size, scale) {
            menu.window()
                .set_position(WindowPosition::Physical(PhysicalPosition::new(
                    position.x, position.y,
                )));
        }
    }

    /// 贴托盘图标定位并弹出菜单。
    fn show(menu: &TrayMenuWindow, anchor: PhysicalRect) {
        let Some(scale) = crate::platform::windows::tray_monitor_scale(anchor) else {
            MENU.with_borrow(|state| {
                state.open.set(false);
                state.pending_reveal.set(false);
                state
                    .reveal_generation
                    .set(state.reveal_generation.get().wrapping_add(1));
            });
            eprintln!("获取托盘所在显示器缩放比失败");
            return;
        };
        position_menu(menu, anchor, scale);
        let theme = menu.global::<Theme>();
        theme.set_mode(to_theme_mode(MENU.with_borrow(|state| state.theme.get())));
        theme.set_reduce_motion(reduce_motion_enabled());
        // 系统主题须在显示前写入；窗口隐藏期间 winit 仍跟随系统主题变化。
        if let Some(system) = menu
            .window()
            .with_winit_window(|window| window.theme())
            .flatten()
        {
            theme.set_system_dark(matches!(system, winit::window::Theme::Dark));
        }
        // 弹出时直接取目标主题；打开期间切换主题仍按渐变过渡。
        theme.invoke_enable_theme_motion();
        // 在 show 之前置 open 与待显示标记，避免随后的失焦事件漏掉关闭。
        MENU.with_borrow(|state| {
            state.open.set(true);
            state.pending_reveal.set(true);
            state
                .reveal_generation
                .set(state.reveal_generation.get().wrapping_add(1));
        });
        set_cloaked(menu, true);
        // 不播放系统的显示与隐藏动画。
        if menu.window().has_winit_window()
            && let Err(error) = disable_window_transitions(menu.window(), true)
        {
            eprintln!("关闭托盘菜单窗口动画失败：{error}");
        }
        if let Err(error) = menu.show() {
            MENU.with_borrow(|state| {
                state.open.set(false);
                state.pending_reveal.set(false);
                state
                    .reveal_generation
                    .set(state.reveal_generation.get().wrapping_add(1));
            });
            eprintln!("显示托盘菜单失败：{error}");
            return;
        }
        menu.window().with_winit_window(|window| {
            use winit::platform::windows::WindowExtWindows;
            window.set_skip_taskbar(true);
            // 菜单靠焦点接收 Esc 与失焦事件。
            window.focus_window();
            // 已画过的窗口再次显示时不保证有重绘事件，解除遮蔽靠它触发。
            window.request_redraw();
        });
        if let Err(error) = raise_window(menu.window()) {
            eprintln!("置顶托盘菜单失败：{error}");
        }
        apply_frame(menu);
    }

    fn stop_frame_timer() {
        MENU.with_borrow(|state| {
            if let Some(timer) = state.frame_timer.as_ref() {
                timer.stop();
            }
        });
    }

    fn menu_frame_settled(menu: &TrayMenuWindow) -> bool {
        if !menu.window().is_visible() {
            return true;
        }
        let theme = menu.global::<Theme>();
        super::theme_frame_settled(theme.get_shade(), theme.get_dark())
    }

    /// 把圆角与边框交给系统合成器；系统不支持时由界面自画边框（ui.md §4）。
    /// 主题渐变期间按 16 ms 逐帧跟随 `Theme.window_border`，到位后停止定时器。
    fn apply_frame(menu: &TrayMenuWindow) {
        if menu.window().has_winit_window() {
            menu.set_compositor_frame(apply_frame_now(menu));
            if menu_frame_settled(menu) {
                stop_frame_timer();
                return;
            }
            MENU.with_borrow_mut(|state| {
                let timer = state.frame_timer.get_or_insert_with(slint::Timer::default);
                if timer.running() {
                    return;
                }
                timer.start(slint::TimerMode::Repeated, THEME_FRAME_INTERVAL, || {
                    let Some(menu) = current() else {
                        stop_frame_timer();
                        return;
                    };
                    menu.set_compositor_frame(apply_frame_now(&menu));
                    if menu_frame_settled(&menu) {
                        stop_frame_timer();
                    }
                });
            });
            return;
        }
        let menu = menu.clone_strong();
        let spawned = slint::spawn_local(async move {
            match menu.window().winit_window().await {
                Ok(_) => menu.set_compositor_frame(apply_frame_now(&menu)),
                Err(error) => eprintln!("设置托盘菜单圆角与边框失败：{error}"),
            }
        });
        if let Err(error) = spawned {
            eprintln!("设置托盘菜单圆角与边框失败：{error}");
        }
    }

    fn apply_frame_now(menu: &TrayMenuWindow) -> bool {
        let border = menu.global::<Theme>().get_window_border();
        apply_window_frame(menu.window(), border).unwrap_or_else(|error| {
            eprintln!("设置托盘菜单圆角与边框失败：{error}");
            false
        })
    }

    #[cfg(test)]
    mod tests {
        use std::rc::Rc;

        use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
        use slint::platform::{Platform, PlatformError, WindowAdapter};

        use super::*;

        /// 底部任务栏上的托盘图标矩形。
        const ICON: PhysicalRect = PhysicalRect {
            x: 1700,
            y: 1040,
            width: 24,
            height: 32,
        };

        struct Offscreen(Rc<MinimalSoftwareWindow>);

        impl Platform for Offscreen {
            fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
                Ok(self.0.clone())
            }
        }

        /// 离屏平台按线程设置，不创建系统窗口；模拟一次右键点击。
        fn right_click() -> (TrayMenuWindow, crossbeam_channel::Receiver<TrayAction>) {
            let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
            slint::platform::set_platform(Box::new(Offscreen(window))).unwrap();
            let (send, receive) = crossbeam_channel::unbounded();
            let on_action: OnAction = Arc::new(move |action| {
                let _ = send.send(action);
            });
            toggle(ICON, &on_action);
            (current().expect("右键后菜单窗口已创建"), receive)
        }

        fn is_open() -> bool {
            MENU.with_borrow(|menu| menu.open.get())
        }

        fn is_pending_reveal() -> bool {
            MENU.with_borrow(|menu| menu.pending_reveal.get())
        }

        #[test]
        fn prime_keeps_menu_closed_and_first_toggle_opens() {
            let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
            slint::platform::set_platform(Box::new(Offscreen(window))).unwrap();
            let (send, receive) = crossbeam_channel::unbounded();
            let on_action: OnAction = Arc::new(move |action| {
                let _ = send.send(action);
            });

            prime(&on_action);
            assert!(current().is_some());
            assert!(!is_open());
            assert!(!is_pending_reveal());

            handle_window_event(&winit::event::WindowEvent::Focused(false));
            handle_window_event(&winit::event::WindowEvent::RedrawRequested);
            assert!(!is_open());
            assert!(!is_pending_reveal());
            assert!(receive.try_iter().next().is_none());

            toggle(ICON, &on_action);
            assert!(is_open());
            assert!(is_pending_reveal());
            slint::platform::update_timers_and_animations();
            assert!(is_pending_reveal(), "空闲本身不代表首帧已画好");
            handle_window_event(&winit::event::WindowEvent::RedrawRequested);
            assert!(!is_pending_reveal());
            assert!(is_open());
        }

        #[test]
        fn readability_preference_applies_before_creation_and_live() {
            set_enhanced_readability(false);
            let (menu, _receive) = right_click();
            assert!(!menu.get_enhanced_readability());
            set_enhanced_readability(true);
            assert!(menu.get_enhanced_readability());
        }

        #[test]
        fn tab_preference_applies_before_creation_and_live() {
            set_tab_focus_enabled(true);
            let (menu, _receive) = right_click();
            assert!(menu.get_tab_focus_enabled());
            set_tab_focus_enabled(false);
            assert!(!menu.get_tab_focus_enabled());
        }

        #[test]
        fn focus_lost_closes_open_menu_and_clears_pending_reveal() {
            let (_menu, _receive) = right_click();
            assert!(is_open());
            assert!(is_pending_reveal());

            handle_window_event(&winit::event::WindowEvent::Focused(false));
            assert!(!is_open());
            assert!(!is_pending_reveal());
        }

        #[test]
        fn closing_clears_pending_reveal_flag() {
            let (menu, _receive) = right_click();
            assert!(is_pending_reveal());

            close();
            assert!(!is_open());
            assert!(!is_pending_reveal());

            let on_action: OnAction = Arc::new(|_| {});
            toggle(ICON, &on_action);
            assert!(is_pending_reveal());
            menu.invoke_activated(0);
            assert!(!is_open());
            assert!(!is_pending_reveal());
        }

        #[test]
        fn right_click_opens_and_the_next_right_click_closes() {
            let (_menu, _receive) = right_click();
            assert!(is_open());
            let on_action: OnAction = Arc::new(|_| {});
            toggle(ICON, &on_action);
            assert!(!is_open());
        }

        #[test]
        fn selecting_an_item_closes_the_menu_and_sends_the_action() {
            let (menu, receive) = right_click();

            menu.invoke_activated(0);
            assert_eq!(
                receive.try_iter().collect::<Vec<_>>(),
                [TrayAction::OpenMainWindow]
            );
            assert!(!is_open());

            let on_action: OnAction = Arc::new(|_| {});
            toggle(ICON, &on_action);
            assert!(is_open());
            menu.invoke_activated(1);
            assert_eq!(receive.try_iter().collect::<Vec<_>>(), [TrayAction::Quit]);
            assert!(!is_open());
        }

        #[test]
        fn every_popup_has_the_target_shade_before_it_is_visible() {
            let (menu, _receive) = right_click();
            let on_action: OnAction = Arc::new(|_| {});
            let shade = || menu.global::<Theme>().get_shade();
            assert_eq!(shade(), 0.0);

            // 关闭期间切换主题并让渐变起步，再次弹出仍须直接到位。
            for (theme, target) in [
                (crate::settings::Theme::Dark, 1.0),
                (crate::settings::Theme::Light, 0.0),
                (crate::settings::Theme::Dark, 1.0),
            ] {
                close();
                set_theme(theme);
                slint::platform::update_timers_and_animations();
                toggle(ICON, &on_action);
                assert_eq!(shade(), target);
                slint::platform::update_timers_and_animations();
                assert_eq!(shade(), target);
            }

            // 跟随系统时，系统主题在关闭期间改变。
            close();
            set_theme(crate::settings::Theme::System);
            slint::platform::update_timers_and_animations();
            toggle(ICON, &on_action);
            assert_eq!(shade(), 0.0);
            close();
            handle_window_event(&winit::event::WindowEvent::ThemeChanged(
                winit::window::Theme::Dark,
            ));
            slint::platform::update_timers_and_animations();
            toggle(ICON, &on_action);
            assert_eq!(shade(), 1.0);
        }

        #[test]
        fn set_theme_updates_menu_theme_mode() {
            let (menu, _receive) = right_click();
            set_theme(crate::settings::Theme::Dark);
            assert!(menu.global::<Theme>().get_dark());
            set_theme(crate::settings::Theme::Light);
            assert!(!menu.global::<Theme>().get_dark());
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use ksni::blocking::{Handle, TrayMethods};
    use ksni::menu::{MenuItem, StandardItem};
    use ksni::{Icon, Tray};

    use super::{
        ICON_SIZES, INITIAL_ART, TrayAction, TrayError, TrayIconArt, TrayStartup, build_icon_rgba,
    };
    use crate::platform::PhysicalRect;

    pub struct TrayHandle {
        tray: Handle<LinuxTray>,
    }

    impl TrayHandle {
        pub fn icon_rect(&self) -> Option<PhysicalRect> {
            None
        }

        /// 界面语言变化：菜单在下一次更新时按当前语言重建。
        pub fn set_language(&self) {
            self.tray.update(|_| {});
        }

        /// Linux 托盘菜单由系统绘制，主题由系统决定。
        pub fn set_theme(&self, _theme: crate::settings::Theme) {}

        /// 系统托盘菜单的键盘导航由桌面环境管理。
        pub fn set_tab_focus_enabled(&self, _enabled: bool) {}

        pub fn set_enhanced_readability(&self, _enabled: bool) {}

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
        art: TrayIconArt,
        tooltip: String,
    }

    impl Tray for LinuxTray {
        fn id(&self) -> String {
            "pikatok".into()
        }

        fn title(&self) -> String {
            "pikatok".into()
        }

        fn icon_pixmap(&self) -> Vec<Icon> {
            ICON_SIZES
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

            // 系统菜单只有文字项：这两项之外增加“电量面板”（ui.md §3.1）。
            vec![
                item(&crate::tr!("电量面板"), TrayAction::OpenPanel),
                item(&crate::tr!("打开主界面"), TrayAction::OpenMainWindow),
                item(&crate::tr!("退出"), TrayAction::Quit),
            ]
        }
    }

    pub fn create_tray(
        on_action: impl Fn(TrayAction) + Send + Sync + 'static,
    ) -> Result<TrayStartup, TrayError> {
        let tray = LinuxTray {
            on_action: Box::new(on_action),
            art: INITIAL_ART,
            tooltip: "pikatok".into(),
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
                art: INITIAL_ART,
                tooltip: "pikatok".into(),
            };
            tray.activate(-120, 42);

            // 菜单只有文字项：电量面板、打开主界面、退出（ui.md §3.1）。
            let entries = tray.menu();
            let labels: Vec<String> = entries
                .iter()
                .map(|entry| match entry {
                    MenuItem::Standard(item) => item.label.clone(),
                    _ => panic!("菜单只含文字项"),
                })
                .collect();
            assert_eq!(
                labels,
                [
                    crate::tr!("电量面板"),
                    crate::tr!("打开主界面"),
                    crate::tr!("退出"),
                ]
            );

            for entry in entries {
                if let MenuItem::Standard(item) = entry {
                    (item.activate)(&mut tray);
                }
            }
            assert_eq!(
                receive.try_iter().collect::<Vec<_>>(),
                [
                    TrayAction::ToggleMainWindow,
                    TrayAction::OpenPanel,
                    TrayAction::OpenMainWindow,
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

#[cfg(windows)]
pub fn menu_is_open() -> bool {
    menu::is_open()
}

#[cfg(target_os = "windows")]
pub fn prime_menu(on_action: impl Fn(TrayAction) + Send + Sync + 'static) {
    let on_action: std::sync::Arc<dyn Fn(TrayAction) + Send + Sync> =
        std::sync::Arc::new(on_action);
    menu::prime(&on_action);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_frame_timer_continues_until_shade_reaches_target() {
        assert!(!theme_frame_settled(0.0, true));
        assert!(!theme_frame_settled(0.5, true));
        assert!(!theme_frame_settled(0.999, true));
        assert!(theme_frame_settled(1.0, true));

        assert!(!theme_frame_settled(1.0, false));
        assert!(!theme_frame_settled(0.5, false));
        assert!(!theme_frame_settled(0.001, false));
        assert!(theme_frame_settled(0.0, false));
    }

    #[cfg(windows)]
    #[test]
    fn tray_hover_uses_the_overflow_pointer_instead_of_a_stale_or_empty_fallback() {
        let missing = PhysicalRect {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        };
        let stale = PhysicalRect {
            x: 30,
            y: 900,
            width: 24,
            height: 24,
        };
        let point = crate::platform::PhysicalPoint { x: 850, y: 760 };
        let expected = PhysicalRect {
            x: 850,
            y: 760,
            width: 1,
            height: 1,
        };
        for cached in [Some(stale), Some(missing), None] {
            assert_eq!(icon_event_anchor(missing, cached, point), expected);
        }
    }

    #[test]
    fn placeholder_icon_is_the_app_icon_at_every_size() {
        for size in ICON_SIZES {
            let rgba = build_placeholder_icon_rgba(size);
            assert_eq!(rgba.len(), (size * size * 4) as usize, "{size}px");
            let alpha = |x: u32, y: u32| rgba[((y * size + x) * 4 + 3) as usize];
            for (x, y) in [(0, 0), (size - 1, 0), (0, size - 1), (size - 1, size - 1)] {
                assert_eq!(alpha(x, y), 0, "{size}px 角 ({x}, {y})");
            }
            // 取中心偏左的像素：右上方是图标里饼图缺口的镂空。原图内部的 alpha 约 253。
            assert!(alpha(size / 2 - 1, size / 2) >= 250, "{size}px 中心");
        }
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
