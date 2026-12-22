//! 插件图标（ui.md §2.4）：按插件标识解码清单里的图标、按标识缓存与缓存失效。

mod common;

use std::{
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
};

use app::bridge::{
    main_window::ui::{MainWindow, PluginIcons},
    plugin_icons::{self, PluginIconCache},
};
use slint::{
    ComponentHandle,
    platform::{
        Platform, PlatformError, WindowAdapter,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    },
};

thread_local! {
    static TEST_WINDOW: Rc<MinimalSoftwareWindow> =
        MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
}

struct TestPlatform;

impl Platform for TestPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(TEST_WINDOW.with(Rc::clone))
    }
}

fn install_platform() {
    let _ = slint::platform::set_platform(Box::new(TestPlatform));
}

/// 16×16 的实心图标，像素为 RGBA 10/20/30/40。
const ICON_16: &str = "iVBORw0KGgoAAAANSUhEUgAAABAAAAAQCAYAAAAf8/9hAAAAAXNSR0IArs4c6QAAAARnQU1BAACxjwv8YQUAAAAJcEhZcwAADsMAAA7DAcdvqGQAAAAdSURBVDhPY+ASkdOgBDOgC5CKRw0YNWDUgMFiAAD95mQBZIF1UAAAAABJRU5ErkJggg==";
/// 32×32 的实心图标，像素为 RGBA 1/2/3/255。
const ICON_32: &str = "iVBORw0KGgoAAAANSUhEUgAAACAAAAAgCAYAAABzenr0AAAAAXNSR0IArs4c6QAAAARnQU1BAACxjwv8YQUAAAAJcEhZcwAADsMAAA7DAcdvqGQAAAAxSURBVFhH7c6hAQAwCMAwYP/fPDwHgImoqUpkvX9ZzLEdAAAAAAAAAAAAAAAAAABAA0cTFD1KK0DtAAAAAElFTkSuQmCC";

/// 测试用的数据目录；放在构建目录下，不占用系统盘。
struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        common::init_resources();
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp/plugin-icons")
            .join(format!(
                "{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    /// 写入一个用户插件清单；`icon` 为空时清单里没有图标。
    fn user_plugin(&self, directory: &str, icon: Option<&str>) {
        self.user_plugin_with_monochrome(directory, icon, false);
    }

    /// 写入一个用户插件清单，可指定是否单色。
    fn user_plugin_with_monochrome(&self, directory: &str, icon: Option<&str>, monochrome: bool) {
        let dir = self.0.join("plugins").join(directory);
        fs::create_dir_all(&dir).unwrap();
        let icon_line = icon.map_or(String::new(), |icon| format!("icon = \"{icon}\"\n"));
        let mono_line = if monochrome {
            "icon_monochrome = true\n"
        } else {
            ""
        };
        let text = format!(
            "[plugin]\napi_version = 1\nid = \"{directory}\"\nname = \"Icon Agent\"\nversion = \"1.0.0\"\nkind = \"agent\"\n{icon_line}{mono_line}"
        );
        fs::write(dir.join("plugin.toml"), text).unwrap();
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn plugin_with_icon_returns_image_of_manifest_size() {
    let dir = TestDir::new();
    dir.user_plugin("icon-agent", Some(ICON_16));
    let cache = PluginIconCache::new(dir.0.clone());

    let image = cache.image("icon-agent");
    assert_eq!(image.size().width, 16);
    assert_eq!(image.size().height, 16);
    let pixels = image.to_rgba8().expect("图标是内存图像");
    assert_eq!(
        pixels.as_slice()[0],
        slint::Rgba8Pixel {
            r: 10,
            g: 20,
            b: 30,
            a: 40
        }
    );
}

#[test]
fn plugin_without_icon_returns_empty_image() {
    let dir = TestDir::new();
    dir.user_plugin("plain-agent", None);
    let cache = PluginIconCache::new(dir.0.clone());

    let image = cache.image("plain-agent");
    assert_eq!(image.size().width, 0);
    assert_eq!(image.size().height, 0);
}

#[test]
fn unknown_plugin_returns_empty_image() {
    let dir = TestDir::new();
    let cache = PluginIconCache::new(dir.0.clone());

    let image = cache.image("absent-agent");
    assert_eq!(image.size().width, 0);
    assert_eq!(image.size().height, 0);
}

#[test]
fn monochrome_flag_tracks_icon_and_cache_revision() {
    let dir = TestDir::new();
    let id = "example-icon";
    dir.user_plugin(id, Some(ICON_16));
    let cache = PluginIconCache::new(dir.0.clone());
    assert!(!cache.is_monochrome(id));
    assert!(!cache.is_monochrome("example-absent"));

    let path = dir.0.join("plugins").join(id).join("plugin.toml");
    let mut text = fs::read_to_string(&path).unwrap();
    text.push_str("icon_monochrome = true\n");
    fs::write(&path, text).unwrap();
    assert!(!cache.is_monochrome(id));
    cache.invalidate();
    assert!(cache.is_monochrome(id));
    assert_eq!(cache.image(id).size().width, 16);

    dir.user_plugin(id, None);
    cache.invalidate();
    assert!(!cache.is_monochrome(id));
}

#[test]
fn invalidating_the_cache_picks_up_the_new_manifest() {
    let dir = TestDir::new();
    dir.user_plugin("icon-agent", Some(ICON_16));
    let cache = PluginIconCache::new(dir.0.clone());

    assert_eq!(cache.image("icon-agent").size().width, 16);
    // 清单换了图标：缓存未失效时仍是旧图。
    dir.user_plugin("icon-agent", Some(ICON_32));
    assert_eq!(cache.image("icon-agent").size().width, 16);
    // 缓存失效后按新清单取图。
    cache.invalidate();
    let image = cache.image("icon-agent");
    assert_eq!(image.size().width, 32);
    assert_eq!(image.size().height, 32);
    let pixels = image.to_rgba8().expect("图标是内存图像");
    assert_eq!(
        pixels.as_slice()[0],
        slint::Rgba8Pixel {
            r: 1,
            g: 2,
            b: 3,
            a: 255
        }
    );
}

#[test]
fn builtin_plugin_icons_are_128_transparent_and_match_monochrome_flags() {
    let dir = TestDir::new();
    let cache = PluginIconCache::new(dir.0.clone());

    let monochrome = [
        "box-agent",
        "codex",
        "deepseek-harness",
        "grok-build",
        "kimi-code",
        "novita",
        "ollama-cloud",
        "opencode",
        "openrouter",
        "pi",
        "qoder-cn",
        "raccoon-work",
        "stepfun",
        "xiaomi-mimo",
        "xiaomi-mimo-token-plan",
        "zcode",
        "zenmux",
        "zhipu-coding",
    ];
    let color = [
        "antigravity",
        "claude-code",
        "codebuddy",
        "codebuddy-ide",
        "deepseek",
        "gemini-cli",
        "mcode",
        "minimax-coding",
        "newapi",
        "oh-my-pi",
        "sub2api",
        "workbuddy",
    ];

    for (id, expected_mono) in monochrome
        .into_iter()
        .map(|id| (id, true))
        .chain(color.into_iter().map(|id| (id, false)))
    {
        let image = cache.image(id);
        assert_eq!(image.size().width, 128, "{id} 图标宽度");
        assert_eq!(image.size().height, 128, "{id} 图标高度");
        let pixels = image.to_rgba8().expect("图标是内存图像");
        let slice = pixels.as_slice();
        let w = pixels.width() as usize;
        let h = pixels.height() as usize;
        for (corner, idx) in [
            ("左上", 0),
            ("右上", w - 1),
            ("左下", (h - 1) * w),
            ("右下", h * w - 1),
        ] {
            assert_eq!(slice[idx].a, 0, "{id} 图标{corner}像素应透明");
        }
        assert_eq!(cache.is_monochrome(id), expected_mono, "{id} 单色标志");
    }
}

#[test]
fn monochrome_at_returns_flag_for_icons_and_false_without_icon() {
    let dir = TestDir::new();
    let mono_id = "example-mono";
    let color_id = "example-color";
    let plain_id = "example-plain";
    dir.user_plugin_with_monochrome(mono_id, Some(ICON_16), true);
    dir.user_plugin_with_monochrome(color_id, Some(ICON_16), false);
    dir.user_plugin_with_monochrome(plain_id, None, false);

    let cache = Rc::new(PluginIconCache::new(dir.0.clone()));
    install_platform();
    let window = MainWindow::new().expect("创建主窗口");
    let icons = window.global::<PluginIcons>();
    plugin_icons::attach(&icons, Rc::clone(&cache));

    let rev = icons.get_revision();
    assert!(icons.invoke_monochrome_at(rev, mono_id.into()));
    assert!(!icons.invoke_monochrome_at(rev, color_id.into()));
    assert!(!icons.invoke_monochrome_at(rev, plain_id.into()));
    assert!(!icons.invoke_monochrome_at(rev, "example-absent".into()));

    dir.user_plugin_with_monochrome(mono_id, Some(ICON_16), false);
    plugin_icons::invalidate(&icons, &cache);
    assert!(!icons.invoke_monochrome_at(icons.get_revision(), mono_id.into()));
}
