use slint::{ComponentHandle, PhysicalSize};

slint::slint! {
    #[edition = "1.19"]
    export component GlyphProbe inherits Window {
        width: 48px; height: 48px;
        background: white;
        in property <string> sample;
        Text {
            x: 4px; y: 4px; width: 40px; height: 40px;
            text: root.sample; font-size: 24px;
            horizontal-alignment: left; vertical-alignment: top;
            color: black;
        }
    }
}

/// 在已安装的离屏平台上作画；须在创建业务窗口前探测，以免替换其适配器。
pub fn has_simplified_glyphs() -> bool {
    let probe = GlyphProbe::new().expect("创建字形探针");
    probe.window().set_size(PhysicalSize::new(48, 48));
    probe.show().expect("显示离屏字形探针");
    let render = |text: &str| {
        probe.set_sample(text.into());
        probe.window().take_snapshot().expect("渲染字形探针")
    };

    let blank = render("");
    let ascii = render("H");
    assert!(ascii.as_bytes() != blank.as_bytes(), "ASCII 探针未绘出墨迹");
    // 未分配码位给出当前字体的缺字图案；两枚简体字还须各有可见且彼此不同的字形。
    let missing = render("\u{0378}");
    let left = render("对");
    let right = render("账");
    let marker = render("国");
    let available = [marker.as_bytes(), left.as_bytes(), right.as_bytes()]
        .iter()
        .all(|&ink| ink != blank.as_bytes() && ink != missing.as_bytes())
        && left.as_bytes() != right.as_bytes();
    probe.hide().expect("关闭离屏字形探针");

    let profile = std::env::var("PIKATOK_TEST_FONT_PROFILE");
    if cfg!(target_os = "linux") || profile.as_deref() == Ok("linux-ci") {
        assert!(
            available,
            "Linux 字体环境须能绘出基准字“国”及简体字“对”“账”"
        );
    }
    available
}
