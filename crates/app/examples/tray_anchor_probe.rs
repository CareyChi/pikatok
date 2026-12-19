//! Windows 托盘面板冷启动与可见尺寸变更复验。仅创建虚构账户，不启动主程序或打开数据库。
#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use app::bridge::main_window::ui::{PanelWindow, QuotaGroup, QuotaWindowRow};
    use app::bridge::panel_quota::{measure_panel, place};
    use app::platform::{
        PhysicalRect,
        windows::{query_monitor_work_area, tray_monitor_scale},
    };
    use slint::{ComponentHandle, ModelRc, VecModel};
    use std::{cell::Cell, rc::Rc, time::Duration};
    let sample = |n| {
        ModelRc::new(VecModel::from(
            (0..n)
                .map(|_| QuotaGroup {
                    name: "Example".into(),
                    windows: ModelRc::new(VecModel::from(vec![QuotaWindowRow::default(); 2])),
                    ..Default::default()
                })
                .collect::<Vec<_>>(),
        ))
    };
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .select()?;
    let panel = PanelWindow::new()?;
    panel.set_quota_ready(true);
    panel.set_quota_groups(sample(8));
    let work = query_monitor_work_area(PhysicalRect {
        x: 10,
        y: 10,
        width: 20,
        height: 20,
    })
    .unwrap();
    let anchor = PhysicalRect {
        x: work.x + work.width / 2,
        y: work.bottom(),
        width: 20,
        height: 20,
    };
    let scale = tray_monitor_scale(anchor).unwrap();
    let expected_bottom = work.bottom() - (8.0 * scale).round() as i32;
    let wanted = measure_panel(&panel);
    place(&panel, Some(anchor), wanted)?;
    let p = panel.as_weak();
    panel.on_height_changed(move || {
        let p = p.unwrap();
        if p.get_panel_visible() {
            place(&p, Some(anchor), p.get_panel_height()).unwrap();
        }
    });
    panel.show()?;
    panel.set_panel_visible(true);
    let stage = Rc::new(Cell::new(0));
    let checked = Rc::clone(&stage);
    let weak = panel.as_weak();
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(120),
        move || {
            let p = weak.unwrap();
            let pos = p.window().position();
            let size = p.window().size();
            let bottom = pos.y + size.height as i32;
            println!(
                "stage={} logical={} top={} height={} bottom={} expected={}",
                checked.get(),
                p.get_panel_height(),
                pos.y,
                size.height,
                bottom,
                expected_bottom
            );
            assert_eq!(bottom, expected_bottom);
            match checked.get() {
                0 => {
                    assert_eq!(p.get_panel_height(), wanted);
                    p.set_quota_groups(sample(1));
                }
                1 => {
                    assert!(p.get_panel_height() < wanted);
                    p.set_quota_groups(sample(8));
                }
                _ => {
                    assert_eq!(p.get_panel_height(), wanted);
                    slint::quit_event_loop().unwrap();
                }
            }
            checked.set(checked.get() + 1);
        },
    );
    slint::run_event_loop()?;
    assert_eq!(stage.get(), 3);
    Ok(())
}

#[cfg(not(windows))]
fn main() {
    eprintln!("此示例检查 Windows 原生托盘窗口。");
}
