//! 更新卡片（ui.md §4.9）：进度条配色与“已下载 / 总大小”进度文字。
//!
//! 设置环境变量 `PIKATOK_SCREENSHOT_DIR` 时把离屏渲染的画面写到该目录。数据全部为虚构。

mod common;

use std::{
    collections::VecDeque,
    fs,
    path::PathBuf,
    rc::Rc,
    sync::{Arc, Mutex},
};

use app::bridge::main_window::update_ui::titlebar_update;
use app::update_check::download::Progress;
use app::update_service::UpdateState;
use slint::{
    ComponentHandle, LogicalSize, PhysicalSize,
    platform::{
        EventLoopProxy, Platform, PlatformError, WindowAdapter,
        software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType},
    },
};

slint::slint! {
    #[edition = "1.19"]
    import { MainWindow, Theme, ThemeMode } from "../ui/main.slint";
    export { MainWindow, Theme, ThemeMode }
}

type Events = Arc<Mutex<VecDeque<Box<dyn FnOnce() + Send>>>>;

struct Proxy(Events);

impl EventLoopProxy for Proxy {
    fn quit_event_loop(&self) -> Result<(), slint::EventLoopError> {
        Ok(())
    }

    fn invoke_from_event_loop(
        &self,
        event: Box<dyn FnOnce() + Send>,
    ) -> Result<(), slint::EventLoopError> {
        self.0.lock().unwrap().push_back(event);
        Ok(())
    }
}

struct Offscreen {
    window: Rc<MinimalSoftwareWindow>,
    events: Events,
}

impl Platform for Offscreen {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.window.clone())
    }

    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        Some(Box::new(Proxy(Arc::clone(&self.events))))
    }
}

/// 离屏渲染一帧，返回 RGB 字节。
fn render(adapter: &MinimalSoftwareWindow, size: PhysicalSize) -> Vec<u8> {
    slint::platform::update_timers_and_animations();
    let mut buffer = vec![PremultipliedRgbaColor::default(); (size.width * size.height) as usize];
    adapter.request_redraw();
    adapter.draw_if_needed(|renderer| {
        renderer.render(&mut buffer, size.width as usize);
    });
    buffer
        .iter()
        .flat_map(|pixel| [pixel.red, pixel.green, pixel.blue])
        .collect()
}

/// 像素与目标色的差异是否在容差内。
fn near(pixel: &[u8], target: (u8, u8, u8), tolerance: i32) -> bool {
    (i32::from(pixel[0]) - i32::from(target.0)).abs() <= tolerance
        && (i32::from(pixel[1]) - i32::from(target.1)).abs() <= tolerance
        && (i32::from(pixel[2]) - i32::from(target.2)).abs() <= tolerance
}

/// 与目标色相符的像素最靠左的横坐标；没有则返回 `None`。
fn position_of(rgb: &[u8], target: (u8, u8, u8), tolerance: i32) -> Option<usize> {
    rgb.chunks(3)
        .enumerate()
        .find(|(_, pixel)| near(pixel, target, tolerance))
        .map(|(index, _)| index)
}

/// 不压缩的最小 PNG。
fn png(width: u32, height: u32, rgb: &[u8]) -> Vec<u8> {
    fn crc(data: &[u8]) -> u32 {
        !data.iter().fold(u32::MAX, |mut crc, &byte| {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
            }
            crc
        })
    }
    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend((data.len() as u32).to_be_bytes());
        let body = [kind.as_slice(), data].concat();
        out.extend(&body);
        out.extend(crc(&body).to_be_bytes());
    }
    let raw: Vec<u8> = rgb
        .chunks(width as usize * 3)
        .flat_map(|row| std::iter::once(0).chain(row.iter().copied()))
        .collect();
    let mut zlib = vec![0x78, 0x01];
    let blocks = raw.chunks(0xFFFF).count();
    for (index, block) in raw.chunks(0xFFFF).enumerate() {
        zlib.push(u8::from(index + 1 == blocks));
        zlib.extend((block.len() as u16).to_le_bytes());
        zlib.extend((!(block.len() as u16)).to_le_bytes());
        zlib.extend(block);
    }
    let (a, b) = raw.iter().fold((1_u32, 0_u32), |(a, b), &byte| {
        let a = (a + u32::from(byte)) % 65_521;
        (a, (b + a) % 65_521)
    });
    zlib.extend(((b << 16) | a).to_be_bytes());

    let mut header = Vec::new();
    header.extend(width.to_be_bytes());
    header.extend(height.to_be_bytes());
    header.extend([8, 2, 0, 0, 0]);
    let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    chunk(&mut out, b"IHDR", &header);
    chunk(&mut out, b"IDAT", &zlib);
    chunk(&mut out, b"IEND", &[]);
    out
}

/// 进度行文字：已下载与总大小都已知时写“已下载 / 总大小”，总大小未知时只写已下载。
#[test]
fn update_progress_text_shows_downloaded_over_total_size() {
    let downloading = |downloaded: u64, total: u64| UpdateState::Downloading {
        version: "0.2.0".into(),
        progress: Progress { downloaded, total },
    };

    let data = titlebar_update(&downloading(512 * 1024, 2 * 1024 * 1024), None);
    assert_eq!(data.bytes_text, "512.00 KB / 2.00 MB");

    let data = titlebar_update(
        &downloading(3 * 1024 * 1024 * 1024, 4 * 1024 * 1024 * 1024),
        None,
    );
    assert_eq!(data.bytes_text, "3.00 GB / 4.00 GB");

    // 总大小未知时只显示已下载
    let data = titlebar_update(&downloading(2048, 0), None);
    assert_eq!(data.bytes_text, "2.00 KB");
}

/// 更新卡片的进度条：轨道为 progress_track，填充为 #2077CE→#5AACF6 渐变并带 #3A92EA 柔光，
/// 不再用强调黄。
#[test]
fn update_card_progress_bar_uses_track_and_gradient_tokens() {
    common::init_resources();
    let events: Events = Arc::default();
    let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Offscreen {
        window: Rc::clone(&adapter),
        events: Arc::clone(&events),
    }))
    .unwrap();

    let window = MainWindow::new().unwrap();
    window.set_update_card_mode(true);
    window.set_update_stage(1);
    window.set_update_new_version("0.2.0".into());
    window.set_update_progress(0.5);
    window.set_update_bytes_text("512.00 KB / 2.00 MB".into());
    // 关掉宽度补间，像素断言才确定。
    window.global::<Theme>().set_reduce_motion(true);
    // 与减少动态效果时进入更新卡片模式的状态一致，跳过淡出淡入动画。
    window.set_update_content_fading(true);
    window.set_update_card_visible(true);

    let size = PhysicalSize::new(380, 160);
    window.window().set_size(LogicalSize::new(380.0, 160.0));
    adapter.set_size(size);
    window.set_update_shape_active(true);
    window.set_update_shape_x(0.0);
    window.set_update_shape_y(0.0);
    window.set_update_shape_width(380.0);
    window.set_update_shape_height(160.0);
    window.set_update_shape_radius(24.0);

    let directory = std::env::var_os("PIKATOK_SCREENSHOT_DIR").map(PathBuf::from);
    if let Some(directory) = &directory {
        fs::create_dir_all(directory).unwrap();
    }

    // 柔光衬底是 #3A92EA 叠 30% 在卡片底色上的结果。
    for (mode, suffix, glow) in [
        (ThemeMode::Light, "light", (196u8, 222u8, 249u8)),
        (ThemeMode::Dark, "dark", (38u8, 64u8, 89u8)),
    ] {
        window.global::<Theme>().set_mode(mode);
        let rgb = render(&adapter, size);

        // 轨道 #2C313C
        assert!(
            rgb.chunks(3)
                .any(|pixel| near(pixel, (0x2C, 0x31, 0x3C), 2)),
            "{suffix} 主题下未找到轨道色 #2C313C"
        );
        // 填充是 #2077CE→#5AACF6 的渐变，两端都要出现在画面里
        let from = position_of(&rgb, (0x20, 0x77, 0xCE), 2);
        let to = position_of(&rgb, (0x5A, 0xAC, 0xF6), 2);
        assert!(
            from.is_some() && to.is_some(),
            "{suffix} 主题下未找到蓝色渐变填充：{from:?} / {to:?}"
        );
        // 渐变自左向右：#2077CE 在 #5AACF6 左侧
        assert!(
            from.expect("渐变起点") < to.expect("渐变终点"),
            "{suffix} 主题下渐变方向不是自左向右：{from:?} / {to:?}"
        );
        // 填充带 #3A92EA 柔光
        assert!(
            rgb.chunks(3).any(|pixel| near(pixel, glow, 3)),
            "{suffix} 主题下未找到 #3A92EA 柔光"
        );
        // 不再使用强调黄作为填充色
        assert!(
            !rgb.chunks(3)
                .any(|pixel| pixel[0] >= 200 && pixel[1] >= 150 && pixel[2] <= 120),
            "{suffix} 主题下仍出现强调黄"
        );

        if let Some(directory) = &directory {
            fs::write(
                directory.join(format!("update-card-downloading-{suffix}.png")),
                png(size.width, size.height, &rgb),
            )
            .unwrap();
        }
    }

    // 旧进程从下载转为安装，新进程直接以安装阶段创建卡片，两者画面必须相同。
    let english = plugin::parse_manifest(include_str!("../../../plugins/lang-en/plugin.toml"))
        .unwrap()
        .language
        .unwrap();
    app::i18n::apply(Some(english.messages));
    window.set_update_stage(2);
    let installing = render(&adapter, size);
    let bar_end = position_of(&installing, (0x5A, 0xAC, 0xF6), 2).expect("安装时应有满格进度条");
    let width = size.width as usize;
    assert!(bar_end % width > width * 4 / 5, "安装时进度条应填满");

    window.set_update_card_mode(false);
    drop(render(&adapter, size));
    window.set_update_card_mode(true);
    let first_frame = render(&adapter, size);
    assert!(first_frame == installing, "接管首帧应仍是相同的安装卡片");

    // 就绪后标题和副行均切换为重启文字，进度条本身保持满格。
    window.set_update_stage(3);
    let restarting = render(&adapter, size);
    let row = bar_end / width * width * 3;
    let next_row = row + width * 3;
    assert!(installing[..row] != restarting[..row], "应切换重启标题");
    assert!(
        installing[next_row..] != restarting[next_row..],
        "应切换重启副行"
    );
    assert_eq!(&installing[row..next_row], &restarting[row..next_row]);
    app::i18n::apply(None);
}
