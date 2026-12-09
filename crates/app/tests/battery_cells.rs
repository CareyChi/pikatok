//! 电量格（ui.md §3.2）：多格时每一格都要画出来，末格也不例外。

use std::{rc::Rc, sync::OnceLock, time::Duration};

use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, PlatformError, WindowAdapter};
use slint::{ComponentHandle, PhysicalSize, Rgb8Pixel};

slint::slint! {
    #[edition = "1.19"]
    import { Theme } from "../ui/theme.slint";
    import { BatteryCells } from "../ui/widgets/battery_cell.slint";
    export { Theme }

    export component BatteryHarness inherits Window {
        width: 120px;
        height: 40px;
        background: Theme.bg;

        cells := BatteryCells {
            x: 10px;
            y: 14px;
            width: 80px;
            cell_width: 20px;
            cell_gap: 4px;
            fills: [1.0, 1.0, 1.0];
            color: Theme.charge;
        }
    }
}

struct Offscreen(Rc<MinimalSoftwareWindow>);

impl Platform for Offscreen {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }

    fn duration_since_start(&self) -> Duration {
        Duration::from_millis(0)
    }
}

const WIDTH: usize = 120;
const HEIGHT: usize = 40;

/// 离屏渲染一帧并取像素。
fn render() -> Vec<Rgb8Pixel> {
    let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    static INSTALLED: OnceLock<()> = OnceLock::new();
    INSTALLED.get_or_init(|| {
        slint::platform::set_platform(Box::new(Offscreen(Rc::clone(&adapter))))
            .expect("安装离屏软件渲染平台");
    });
    let window = BatteryHarness::new().unwrap();
    adapter.set_size(PhysicalSize::new(WIDTH as u32, HEIGHT as u32));
    window.show().unwrap();
    slint::platform::update_timers_and_animations();
    let mut buffer = vec![Rgb8Pixel::default(); WIDTH * HEIGHT];
    adapter.request_redraw();
    adapter.draw_if_needed(|renderer| {
        renderer.render(&mut buffer, WIDTH);
    });
    buffer
}

/// 第 `index` 格的中心像素坐标：三格各宽 20 px，格间距 4 px，左端 10 px、上端 14 px。
fn cell_center(index: usize) -> (usize, usize) {
    (10 + index * 24 + 10, 20)
}

#[test]
fn every_cell_including_the_last_one_is_drawn() {
    let pixels = render();
    let at = |(x, y): (usize, usize)| pixels[y * WIDTH + x];
    let charge = Rgb8Pixel::new(0xE8, 0xB4, 0x00);
    let background = Rgb8Pixel::new(0xF7, 0xF6, 0xF3);

    // 首格、中间格与末格都要画出来；末格曾经整格落在裁剪区外而不显示。
    for index in 0..3 {
        assert_eq!(at(cell_center(index)), charge, "第 {index} 格");
    }
    // 格与格之间是底色。
    assert_eq!(at((32, 20)), background);
    // 整条两端是 4 px 圆角：首格左上角不是点亮色，中间格是直角。
    assert_ne!(at((10, 14)), charge, "首格左上角应为圆角");
    assert_eq!(at((44, 14)), charge, "中间格左上角应为直角");
}
