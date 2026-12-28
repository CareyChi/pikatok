//! 界面语言切换（plugin-spec.md §13、dev-ui.md U14）。
//!
//! 用虚构的语言插件夹具；离屏平台按线程设置，不创建系统窗口。

mod common;

use std::{collections::BTreeMap, rc::Rc, sync::Mutex};

use app::i18n::{self, LanguagePlugin};
use slint::platform::{
    Platform, PlatformError, WindowAdapter,
    software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
};

slint::slint! {
    #[edition = "1.19"]
    export component Probe inherits Window {
        in-out property <string> label: @tr("账本");
        in-out property <string> imported: @tr("已导入 {} 个请求", 3);
        in-out property <string> missing: @tr("概览");
    }
}

struct Offscreen(Rc<MinimalSoftwareWindow>);

impl Platform for Offscreen {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

/// 当前语言是进程内的一份状态，本文件的测试串行切换。
static LANGUAGE: Mutex<()> = Mutex::new(());

fn example_plugin() -> LanguagePlugin {
    LanguagePlugin {
        id: "lang-example".into(),
        name: "Example".into(),
        messages: BTreeMap::from([
            ("账本".to_owned(), "Ledger".to_owned()),
            (
                "已导入 {} 个请求".to_owned(),
                "{} requests imported".to_owned(),
            ),
        ]),
    }
}

#[test]
fn switching_language_takes_effect_immediately_and_falls_back_to_chinese() {
    let _guard = LANGUAGE.lock().unwrap();
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Offscreen(window))).unwrap();
    let probe = Probe::new().unwrap();

    // 内置简体中文
    assert_eq!(probe.get_label(), "账本");
    assert_eq!(probe.get_imported(), "已导入 3 个请求");

    // 已启用的虚构语言插件：切换后 `.slint` 的 `@tr()` 立即重新求值，占位符由 Slint 替换
    i18n::set_plugins(vec![example_plugin()]);
    i18n::apply_language("lang-example");
    assert_eq!(probe.get_label(), "Ledger");
    assert_eq!(probe.get_imported(), "3 requests imported");
    // 没有词条的文字显示原文
    assert_eq!(probe.get_missing(), "概览");
    // 应用层 Rust 拼装的文字走同一份词条
    assert_eq!(i18n::translate("账本", &[]), "Ledger");
    assert_eq!(
        i18n::translate("已导入 {} 个请求", &[&7]),
        "7 requests imported"
    );
    assert_eq!(i18n::translate("概览", &[]), "概览");

    // 所选插件不可用时界面用内置中文
    i18n::apply_language("lang-missing");
    assert_eq!(probe.get_label(), "账本");
    assert_eq!(probe.get_imported(), "已导入 3 个请求");
    assert_eq!(i18n::translate("账本", &[]), "账本");

    // 插件被停用后同样回落内置中文
    i18n::set_plugins(Vec::new());
    i18n::apply_language("lang-example");
    assert_eq!(probe.get_label(), "账本");
}

/// 价格页的错误短语、表单校验短语与托盘提示都按原文整串查找，且可被枚举（plugin-spec.md §13）。
#[test]
fn pricing_and_settings_texts_go_through_the_catalog() {
    common::init_resources();
    use app::bridge::main_window::pricing::model::{EditDraft, validate_draft};
    use jiff::civil::date;
    use pricing::PriceTable;

    let _guard = LANGUAGE.lock().unwrap();

    let texts = i18n::source_texts();
    for text in [
        "读取价格数据失败：{}",
        "保存价格覆盖失败：{}",
        "保存价格覆盖失败：请先修复损坏的覆盖文件",
        "保存价格覆盖失败：该模型没有用户覆盖",
        "覆盖文件无效，已回退内置价格：{}",
        "重算失败",
        "重算失败：{}",
        "模型 ID 不能为空",
        "匹配规则 \"{}\" 与模型 {} 冲突",
        "输入单价不能为负",
        "无上限",
        "托盘不可用",
    ] {
        assert!(texts.contains(text), "未枚举到原文：{text}");
    }

    let mut draft = EditDraft::new_for_model("", "", date(2026, 12, 7));
    draft.groups[0].tiers[0].input = "-1".into();
    let effective = PriceTable { models: Vec::new() };

    i18n::apply(Some(BTreeMap::from([
        (
            "模型 ID 不能为空".to_owned(),
            "Model ID is required".to_owned(),
        ),
        (
            "输入单价不能为负".to_owned(),
            "Input price must not be negative".to_owned(),
        ),
    ])));
    let (model, errors) = validate_draft(&draft, &effective, &effective);
    assert!(model.is_none());
    assert_eq!(errors.id, "Model ID is required");
    // 内部错误码映射出的界面文字同样按当前语言查找
    assert_eq!(errors.tier_errors[0][0], "Input price must not be negative");

    i18n::apply(None);
    let (_, errors) = validate_draft(&draft, &effective, &effective);
    assert_eq!(errors.id, "模型 ID 不能为空");
    assert_eq!(errors.tier_errors[0][0], "输入单价不能为负");
}
