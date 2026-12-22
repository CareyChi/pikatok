use std::{
    cell::Cell,
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use jiff::civil::date;
use model::{Currency, ServiceTier};
use pricing::{
    Basis, PriceGroup, PriceModel, PriceTable, PriceTier, load_overrides, save_overrides,
};
use slint::{
    ComponentHandle, LogicalSize,
    platform::{
        Platform, PlatformError, WindowAdapter,
        software_renderer::{
            MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType, TargetPixel,
        },
    },
};
use store::UnpricedModelCount;

use super::{
    Pricing, RepriceTrigger,
    model::{
        EditDraft, EditGroupDraft, EditTierDraft, LoadState, LoadedPricingData, ModelOrigin,
        PendingNavigation, PricingState, RepriceStatus, STEP_CHART_HEIGHT, STEP_CHART_WIDTH,
        Selection, build_step_chart, format_micro_price, format_micro_price_plain,
        format_thousands, format_threshold_label, parse_micro_price, parse_positive_u64,
        validate_draft,
    },
    sync_options, sync_ui,
};
use crate::bridge::main_window::ui::{
    MainView, MainWindow, PricingData, PricingRepriceState, Theme, ThemeMode,
};

fn sample_builtin_table() -> PriceTable {
    PriceTable {
        models: vec![
            PriceModel {
                id: "example-pro-long-context-202612".into(),
                name: "Example Pro 长上下文".into(),
                provider: "example".into(),
                currency: Currency::Usd,
                basis: Basis::PromptTotal,
                matches: vec!["example-pro".into(), "example-pro-2026*".into()],
                normalized_matches: Vec::new(),
                source_url: "https://example.com/pricing".into(),
                checked: date(2026, 12, 7),
                groups: vec![
                    PriceGroup {
                        schedule: None,
                        from: date(2026, 10, 1).try_into().unwrap(),
                        service_tier: ServiceTier::Standard,
                        tiers: vec![
                            PriceTier {
                                off_peak: None,
                                prompt_max: Some(32_000),
                                output_max: Some(200),
                                input: Some(1_000_000),
                                output: Some(4_000_000),
                                cache_read: Some(100_000),
                                cache_write_5m: Some(1_250_000),
                                cache_write_1h: Some(2_000_000),
                            },
                            PriceTier {
                                off_peak: None,
                                prompt_max: Some(32_000),
                                output_max: None,
                                input: Some(1_500_000),
                                output: Some(6_000_000),
                                cache_read: Some(150_000),
                                cache_write_5m: Some(1_875_000),
                                cache_write_1h: Some(3_000_000),
                            },
                            PriceTier {
                                off_peak: None,
                                prompt_max: Some(200_000),
                                output_max: None,
                                input: Some(3_000_000),
                                output: Some(15_000_000),
                                cache_read: Some(300_000),
                                cache_write_5m: Some(3_750_000),
                                cache_write_1h: Some(6_000_000),
                            },
                            PriceTier {
                                off_peak: None,
                                prompt_max: None,
                                output_max: None,
                                input: Some(6_000_000),
                                output: Some(22_500_000),
                                cache_read: Some(600_000),
                                cache_write_5m: Some(7_500_000),
                                cache_write_1h: Some(12_000_000),
                            },
                        ],
                    },
                    PriceGroup {
                        schedule: None,
                        from: date(2026, 10, 1).try_into().unwrap(),
                        service_tier: ServiceTier::Fast,
                        tiers: vec![PriceTier {
                            off_peak: None,
                            prompt_max: None,
                            output_max: None,
                            input: Some(12_000_000),
                            output: Some(45_000_000),
                            cache_read: Some(1_200_000),
                            cache_write_5m: None,
                            cache_write_1h: None,
                        }],
                    },
                ],
            },
            PriceModel {
                id: "example-mini".into(),
                name: "Example Mini".into(),
                provider: "example-cn".into(),
                currency: Currency::Cny,
                basis: Basis::InputOnly,
                matches: vec!["example-mini".into()],
                normalized_matches: Vec::new(),
                source_url: "https://example.com/cn-pricing".into(),
                checked: date(2026, 12, 7),
                groups: vec![PriceGroup {
                    schedule: None,
                    from: date(2026, 11, 1).try_into().unwrap(),
                    service_tier: ServiceTier::Standard,
                    tiers: vec![PriceTier {
                        off_peak: None,
                        prompt_max: None,
                        output_max: None,
                        input: Some(500_000),
                        output: Some(2_000_000),
                        cache_read: Some(50_000),
                        cache_write_5m: None,
                        cache_write_1h: None,
                    }],
                }],
            },
        ],
    }
}

fn temp_dir(label: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("pikatok-u07-{label}-{}-{seq}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("创建临时目录");
    dir
}

// ---------------------------------------------------------------------------
// 1. 纯整数单价解析与格式化
// ---------------------------------------------------------------------------

#[test]
fn micro_price_parse_and_format_use_exact_integers() {
    assert_eq!(parse_micro_price(""), Ok(None));
    assert_eq!(parse_micro_price("  "), Ok(None));
    assert_eq!(parse_micro_price("0"), Ok(Some(0)));
    assert_eq!(parse_micro_price("3"), Ok(Some(3_000_000)));
    assert_eq!(parse_micro_price("0.125"), Ok(Some(125_000)));
    assert_eq!(
        parse_micro_price("123456.654321"),
        Ok(Some(123_456_654_321))
    );

    assert!(parse_micro_price("-1").is_err());
    assert!(parse_micro_price("1.1234567").is_err());
    assert!(parse_micro_price("1.").is_err());
    assert!(parse_micro_price(".5").is_err());
    assert!(parse_micro_price("abc").is_err());
    assert!(parse_micro_price("999999999999999999").is_err());

    assert_eq!(format_micro_price(3_000_000, Currency::Usd), "$3.00");
    assert_eq!(format_micro_price(125_000, Currency::Usd), "$0.125");
    assert_eq!(format_micro_price(500_000, Currency::Cny), "¥0.50");
    assert_eq!(format_micro_price(1, Currency::Usd), "$0.000001");
    assert_eq!(
        format_micro_price(99_999_000_000, Currency::Usd),
        "$99999.00"
    );

    assert_eq!(format_micro_price_plain(3_000_000), "3");
    assert_eq!(format_micro_price_plain(3_750_000), "3.75");
    assert_eq!(format_micro_price_plain(125_000), "0.125");

    assert_eq!(parse_positive_u64(""), Ok(None));
    assert_eq!(parse_positive_u64("200000"), Ok(Some(200_000)));
    assert!(parse_positive_u64("0").is_err());
    assert!(parse_positive_u64("-10").is_err());
    assert!(parse_positive_u64("200K").is_err());

    assert_eq!(format_thousands(0), "0");
    assert_eq!(format_thousands(999), "999");
    assert_eq!(format_thousands(200_000), "200,000");
    assert_eq!(format_thousands(1_234_567_890), "1,234,567,890");

    assert_eq!(format_threshold_label(200_000), "200K");
    assert_eq!(format_threshold_label(1_000_000), "1M");
    assert_eq!(format_threshold_label(32_768), "32,768");
}

// ---------------------------------------------------------------------------
// 2. 台阶图几何：单档、多档、同 prompt_max 过滤 output_max
// ---------------------------------------------------------------------------

#[test]
fn step_chart_single_tier_and_multi_tier_with_output_max_filter() {
    let table = sample_builtin_table();

    // 多档含 output_max：只画 3 个不写 output_max 的档位（32K, 200K, 无上限）
    let multi = &table.models[0].groups[0].tiers;
    let chart = build_step_chart(multi, Currency::Usd, STEP_CHART_WIDTH, STEP_CHART_HEIGHT);
    assert!(chart.has_data);
    assert_eq!(chart.thresholds.len(), 2, "32K 与 200K 两处跳档竖线");
    assert_eq!(chart.x_labels.len(), 2);
    assert_eq!(chart.x_labels[0].1, "32K");
    assert_eq!(chart.x_labels[1].1, "200K");
    assert_eq!(chart.y_max, "$6.00");
    assert_eq!(chart.y_min, "$0.00");
    assert!(chart.path.starts_with("M 0.0 "));

    // 单档无上限
    let single = &table.models[1].groups[0].tiers;
    let single_chart = build_step_chart(single, Currency::Cny, STEP_CHART_WIDTH, STEP_CHART_HEIGHT);
    assert!(single_chart.has_data);
    assert!(single_chart.thresholds.is_empty());
    assert_eq!(single_chart.y_max, "¥0.50");
    assert_eq!(single_chart.x_labels.len(), 2);
    assert_eq!(single_chart.x_labels[1].1, "无上限");

    // 无输入单价时不画图
    let empty_input = vec![PriceTier {
        off_peak: None,
        prompt_max: None,
        output_max: None,
        input: None,
        output: Some(1_000_000),
        cache_read: None,
        cache_write_5m: None,
        cache_write_1h: None,
    }];
    let no_chart = build_step_chart(
        &empty_input,
        Currency::Usd,
        STEP_CHART_WIDTH,
        STEP_CHART_HEIGHT,
    );
    assert!(!no_chart.has_data);
}

// ---------------------------------------------------------------------------
// 3. 逐字段表单校验
// ---------------------------------------------------------------------------

#[test]
fn draft_validation_reports_per_field_errors() {
    let table = sample_builtin_table();

    // 全部非法字段
    let bad = EditDraft {
        is_new: true,
        id: "".into(),
        name: String::new(),
        provider: "example".into(),
        currency: Currency::Usd,
        basis: Basis::PromptTotal,
        matches: "bad*mid".into(),
        source_url: "   ".into(),
        checked: "2026/12/07".into(),
        groups: vec![EditGroupDraft {
            schedule: None,
            from: "not-a-date".into(),
            service_tier: ServiceTier::Standard,
            tiers: vec![EditTierDraft {
                prompt_max: "0".into(),
                output_max: "-5".into(),
                input: "-1".into(),
                output: "1.1234567".into(),
                cache_read: "abc".into(),
                cache_write_5m: "".into(),
                cache_write_1h: "".into(),
                off_peak: None,
            }],
        }],
    };
    let (model, errs) = validate_draft(&bad, &table);
    assert!(model.is_none());
    assert!(!errs.id.is_empty());
    assert!(!errs.matches.is_empty());
    assert!(!errs.source_url.is_empty());
    assert!(!errs.checked.is_empty());
    assert!(!errs.group_errors[0].is_empty());
    assert!(errs.tier_errors[0][0].contains("计档量上限"));
    assert!(errs.tier_errors[0][0].contains("输出上限"));
    assert!(errs.tier_errors[0][0].contains("输入单价不能为负"));
    assert!(errs.tier_errors[0][0].contains("最多 6 位小数"));
    assert!(errs.tier_errors[0][0].contains("缓存读单价格式无效"));

    // 缺少无 output_max 的档位
    let missing_unbounded = EditDraft {
        is_new: true,
        id: "example-custom".into(),
        name: String::new(),
        provider: "example".into(),
        currency: Currency::Usd,
        basis: Basis::PromptTotal,
        matches: "example-custom".into(),
        source_url: "https://example.com/custom".into(),
        checked: "2026-12-07".into(),
        groups: vec![EditGroupDraft {
            schedule: None,
            from: "2026-12-01".into(),
            service_tier: ServiceTier::Standard,
            tiers: vec![EditTierDraft {
                prompt_max: "32000".into(),
                output_max: "200".into(),
                input: "1.00".into(),
                output: "2.00".into(),
                ..EditTierDraft::default()
            }],
        }],
    };
    let (model, errs) = validate_draft(&missing_unbounded, &table);
    assert!(model.is_none());
    assert!(errs.group_errors[0].contains("不设输出上限"));

    // match 与其他模型冲突
    let conflict = EditDraft {
        is_new: true,
        id: "example-other".into(),
        name: String::new(),
        provider: "example".into(),
        currency: Currency::Usd,
        basis: Basis::PromptTotal,
        matches: "EXAMPLE-PRO".into(),
        source_url: "https://example.com/other".into(),
        checked: "2026-12-07".into(),
        groups: vec![EditGroupDraft {
            schedule: None,
            from: "2026-12-01".into(),
            service_tier: ServiceTier::Standard,
            tiers: vec![EditTierDraft {
                input: "1.00".into(),
                output: "2.00".into(),
                ..EditTierDraft::default()
            }],
        }],
    };
    let (model, errs) = validate_draft(&conflict, &table);
    assert!(model.is_none());
    assert!(errs.matches.contains("冲突"));

    // 合法编辑
    let valid = EditDraft {
        is_new: true,
        id: "example-new".into(),
        name: String::new(),
        provider: "example".into(),
        currency: Currency::Usd,
        basis: Basis::PromptTotal,
        matches: "example-new, example-new-*".into(),
        source_url: "https://example.com/new".into(),
        checked: "2026-12-07".into(),
        groups: vec![EditGroupDraft {
            schedule: None,
            from: "2026-12-01".into(),
            service_tier: ServiceTier::Standard,
            tiers: vec![EditTierDraft {
                prompt_max: "100000".into(),
                input: "1.50".into(),
                output: "6.00".into(),
                ..EditTierDraft::default()
            }],
        }],
    };
    let (model, errs) = validate_draft(&valid, &table);
    assert!(!errs.has_any());
    let model = model.expect("合法草稿应生成模型");
    assert_eq!(model.id, "example-new");
    assert_eq!(model.name, "example-new", "新建条目的展示名称取 id");
    assert_eq!(model.groups[0].tiers[0].input, Some(1_500_000));
}

// ---------------------------------------------------------------------------
// 4. 状态机：搜索、键盘移动、跨视图跳转、覆盖与恢复、保存失败与重算进度
// ---------------------------------------------------------------------------

#[test]
fn state_machine_covers_navigation_override_restore_and_reprice() {
    let builtin = sample_builtin_table();
    let mut state = PricingState::default();
    assert_eq!(state.load_state, LoadState::Loading);

    // 跨视图跳转在加载完成前先排队
    state.handle_navigation(
        PendingNavigation {
            provider: Some("example-lab".into()),
            model: "example-unpriced-x".into(),
        },
        date(2026, 12, 7),
    );
    state.apply_loaded(
        LoadedPricingData {
            cached_sources: Default::default(),
            private_rows: Default::default(),
            builtin: builtin.clone(),
            overrides: PriceTable { models: Vec::new() },
            effective: builtin.clone(),
            override_error: None,
            update_error: None,
            unpriced: vec![UnpricedModelCount {
                model: "example-unpriced-x".into(),
                requests: 42,
            }],
        },
        date(2026, 12, 7),
    );
    assert_eq!(state.load_state, LoadState::Ready);
    let editor = state.editor.as_mut().expect("未定价跳转应自动打开新建表单");
    assert_eq!(editor.id, "example-unpriced-x");
    assert_eq!(editor.provider, "example-lab");
    editor.source_url = "https://example.com/unpriced-x".into();
    editor.groups[0].tiers[0].input = "2.50".into();
    editor.groups[0].tiers[0].output = "10.00".into();

    let (overrides, effective, saved_id) = state.prepare_save().expect("保存准备应成功");
    let dir = temp_dir("override-roundtrip");
    let path = dir.join("pricing-overrides.json");
    save_overrides(&path, &overrides).expect("写入覆盖文件");
    let reloaded = load_overrides(&path)
        .expect("读取覆盖文件")
        .expect("文件存在");
    assert_eq!(reloaded.models.len(), 1);
    assert_eq!(reloaded.models[0].id, "example-unpriced-x");
    assert_eq!(reloaded.models[0].name, "example-unpriced-x");
    let _ = fs::remove_dir_all(&dir);

    state.commit_saved(overrides, effective, Some(saved_id));
    assert!(state.editor.is_none());
    assert_eq!(
        state.model_origin("example-unpriced-x"),
        ModelOrigin::Custom
    );

    // 搜索对展示名称与 id 都生效
    for query in ["长上下文", "long-context"] {
        state.set_search_query(query.into());
        let ids: Vec<_> = state
            .filtered_models()
            .iter()
            .map(|m| m.id.as_str())
            .collect();
        assert_eq!(ids, ["example-pro-long-context-202612"], "{query}");
    }
    state.set_search_query(String::new());

    // 键盘移动选中项
    state.selection = Selection::Unpriced("example-unpriced-x".into());
    state.move_selection(1);
    assert_eq!(
        state.selection,
        Selection::Model("example-pro-long-context-202612".into())
    );
    state.move_selection(-1);
    assert_eq!(
        state.selection,
        Selection::Unpriced("example-unpriced-x".into())
    );

    // 覆盖内置模型后可恢复内置
    state.selection = Selection::Model("example-mini".into());
    state.start_edit_selected();
    state.editor.as_mut().unwrap().groups[0].tiers[0].input = "0.80".into();
    let (overrides2, effective2, id2) = state.prepare_save().expect("覆盖内置模型");
    let saved = overrides2
        .models
        .iter()
        .find(|model| model.id == "example-mini")
        .unwrap();
    assert_eq!(saved.name, "Example Mini", "编辑保存保留原展示名称");
    state.commit_saved(overrides2, effective2, Some(id2));
    assert_eq!(state.model_origin("example-mini"), ModelOrigin::Overridden);

    let (restored_overrides, restored_effective) = state
        .prepare_remove_override("example-mini")
        .expect("恢复内置");
    state.commit_saved(
        restored_overrides,
        restored_effective,
        Some("example-mini".into()),
    );
    assert_eq!(state.model_origin("example-mini"), ModelOrigin::Builtin);

    // 保存失败不丢草稿
    state.start_edit_selected();
    state.fail_save("保存失败：磁盘只读");
    assert!(state.editor.is_some());
    assert_eq!(state.save_error.as_deref(), Some("保存失败：磁盘只读"));

    // 重算进度与失败
    state.set_reprice_progress(3, 10);
    assert_eq!(state.reprice, RepriceStatus::Running { done: 3, total: 10 });
    state.set_reprice_finished(Err("连接关闭".into()));
    assert!(matches!(state.reprice, RepriceStatus::Failed(_)));
    state.set_reprice_finished(Ok(()));
    assert_eq!(state.reprice, RepriceStatus::Idle);
}

#[test]
fn scoped_rows_never_open_the_override_editor_and_unquoted_siblings_are_offline() {
    let table = sample_builtin_table();
    let row = table.models[0].clone();
    let mut state = PricingState {
        effective: table.clone(),
        builtin: table,
        ..Default::default()
    };
    state.cached_sources.insert(
        row.source_url.clone(),
        super::model::VerifiedSource {
            id: "fixture".into(),
            label: "fixture live".into(),
            checked_at: "2026-12-22T00:10:00Z".into(),
            ids: std::collections::BTreeSet::from([row.id.clone()]),
        },
    );
    assert_eq!(
        super::source_label(&row, &state, ModelOrigin::Builtin),
        "fixture live"
    );
    let mut absent = row.clone();
    absent.id = "never-quoted".into();
    absent.matches = vec!["never-quoted".into()];
    assert_ne!(
        super::source_label(&absent, &state, ModelOrigin::Builtin),
        "fixture live"
    );
    let mut private = row.clone();
    private.id = "scope-fixture".into();
    state
        .private_rows
        .insert(private.id.clone(), ("fixture".into(), private.clone()));
    state.selection = Selection::Model(private.id.clone());
    assert!(state.selected_model().is_some());
    state.start_edit_selected();
    assert!(state.editor.is_none());
}

// ---------------------------------------------------------------------------
// 5. 离屏渲染与截图验收（浅色与深色写入 .claude/agent-runs/u07-pricing-view/）
// ---------------------------------------------------------------------------

thread_local! {
    static TEST_WINDOW: Rc<MinimalSoftwareWindow> =
        MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    static TEST_CLOCK: Cell<Option<Duration>> = const { Cell::new(None) };
}

struct TestPlatform;

impl Platform for TestPlatform {
    fn duration_since_start(&self) -> Duration {
        static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        TEST_CLOCK
            .with(Cell::get)
            .unwrap_or_else(|| START.get_or_init(std::time::Instant::now).elapsed())
    }

    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(TEST_WINDOW.with(Rc::clone))
    }
}

fn install_test_platform() {
    let _ = slint::platform::set_platform(Box::new(TestPlatform));
}

#[derive(Clone, Copy, Default)]
struct RgbPixel {
    r: u8,
    g: u8,
    b: u8,
}

impl TargetPixel for RgbPixel {
    fn blend(&mut self, color: PremultipliedRgbaColor) {
        let inv_alpha = 255u32 - color.alpha as u32;
        self.r = (color.red as u32 + self.r as u32 * inv_alpha / 255).min(255) as u8;
        self.g = (color.green as u32 + self.g as u32 * inv_alpha / 255).min(255) as u8;
        self.b = (color.blue as u32 + self.b as u32 * inv_alpha / 255).min(255) as u8;
    }

    fn from_rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }
}

fn render_offscreen(width: f32, height: f32, scale: f32) -> (u32, u32, Vec<u8>) {
    TEST_WINDOW.with(|win| {
        win.dispatch_event(slint::platform::WindowEvent::ScaleFactorChanged {
            scale_factor: scale,
        });
        win.set_size(LogicalSize::new(width, height));
        let size = win.size();
        let (w, h) = (size.width as usize, size.height as usize);
        let mut buffer = vec![RgbPixel::default(); w * h];
        win.request_redraw();
        win.draw_if_needed(|renderer| {
            renderer.render(buffer.as_mut_slice(), w);
        });
        let mut out = Vec::with_capacity(buffer.len() * 3);
        for pixel in buffer {
            out.push(pixel.r);
            out.push(pixel.g);
            out.push(pixel.b);
        }
        (size.width, size.height, out)
    })
}

#[test]
fn peak_pricing_label_and_switch_animate_through_the_same_activation() {
    use slint::{
        LogicalPosition,
        platform::{PointerEventButton, WindowEvent},
    };

    install_test_platform();
    TEST_CLOCK.with(|clock| clock.set(Some(Duration::ZERO)));
    slint::platform::update_timers_and_animations();
    let window = MainWindow::new().unwrap();
    window.set_compositor_frame(true);
    window.set_peak_pricing(false);
    let events = Rc::new(std::cell::RefCell::new(Vec::new()));
    let recorded = Rc::clone(&events);
    window.on_peak_pricing_toggled(move |checked| recorded.borrow_mut().push(checked));

    let width = 1280.0;
    let theme = window.global::<Theme>();
    theme.set_mode(ThemeMode::Light);
    let row_y = theme.get_titlebar_height() + theme.get_client_bar_height();
    let y = row_y + theme.get_range_row_height() / 2.0;
    let switch_right = width - theme.get_space_16();
    let switch_center = switch_right - 18.0;
    let label_x = switch_right - 36.0 - theme.get_space_8() / 2.0;
    let frame = |at| {
        TEST_CLOCK.with(|clock| clock.set(Some(Duration::from_millis(at))));
        slint::platform::update_timers_and_animations();
        let (w, _, rgb) = render_offscreen(width, 732.0, 1.0);
        let x = (switch_right - 36.0) as usize;
        ((y as usize - 10)..(y as usize + 10))
            .flat_map(|row| {
                let start = (row * w as usize + x) * 3;
                rgb[start..start + 36 * 3].iter().copied()
            })
            .collect::<Vec<_>>()
    };
    let click = |x| {
        let position = LogicalPosition::new(x, y);
        let button = PointerEventButton::Left;
        window
            .window()
            .dispatch_event(WindowEvent::PointerPressed { position, button });
        window
            .window()
            .dispatch_event(WindowEvent::PointerReleased { position, button });
        window.window().dispatch_event(WindowEvent::PointerExited);
    };

    let off = frame(1_000);
    click(label_x);
    assert!(window.get_peak_pricing());
    frame(1_000);
    let label_mid = frame(1_080);
    let on = frame(1_400);
    assert!(
        label_mid != off && label_mid != on,
        "首次点文字应滑过中间态"
    );
    click(switch_center);
    assert!(!window.get_peak_pricing());
    frame(1_400);
    let switch_mid = frame(1_480);
    assert!(
        switch_mid != off && switch_mid != on,
        "点开关本体也应滑过中间态"
    );
    assert!(frame(1_800) == off);
    assert_eq!(events.borrow().as_slice(), &[true, false]);
    TEST_CLOCK.with(|clock| clock.set(None));
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for &byte in data {
        a = (a + byte as u32) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

fn png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc_input = Vec::with_capacity(4 + data.len());
    crc_input.extend_from_slice(kind);
    crc_input.extend_from_slice(data);
    out.extend_from_slice(&crc32(&crc_input).to_be_bytes());
}

fn write_png(path: &Path, width: u32, height: u32, rgb: &[u8]) {
    let mut raw = Vec::with_capacity((width as usize * 3 + 1) * height as usize);
    for y in 0..height as usize {
        raw.push(0);
        let start = y * width as usize * 3;
        raw.extend_from_slice(&rgb[start..start + width as usize * 3]);
    }
    let mut zlib = vec![0x78u8, 0x01];
    let mut offset = 0usize;
    loop {
        let len = (raw.len() - offset).min(65535);
        let last = offset + len == raw.len();
        zlib.push(if last { 1 } else { 0 });
        zlib.extend_from_slice(&(len as u16).to_le_bytes());
        zlib.extend_from_slice(&(!(len as u16)).to_le_bytes());
        zlib.extend_from_slice(&raw[offset..offset + len]);
        offset += len;
        if last {
            break;
        }
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut png = vec![0x89u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.push(8);
    ihdr.push(2);
    ihdr.push(0);
    ihdr.push(0);
    ihdr.push(0);
    png_chunk(&mut png, b"IHDR", &ihdr);
    png_chunk(&mut png, b"IDAT", &zlib);
    png_chunk(&mut png, b"IEND", &[]);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("创建截图目录");
    }
    fs::write(path, png).expect("写入 PNG 截图");
}

fn screenshot_dir() -> PathBuf {
    // CARGO_MANIFEST_DIR 指向 crates/app，上溯两级到仓库根
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("仓库根目录")
        .join(".claude")
        .join("agent-runs")
        .join("u07-pricing-view")
}

#[test]
fn offscreen_render_pricing_views_and_escape_handling() {
    install_test_platform();
    let window = MainWindow::new().expect("创建主窗口");
    window.set_active_view(MainView::Pricing);
    window.set_settings_open(false);
    sync_options(&window);

    let builtin = sample_builtin_table();
    let mut overrides = PriceTable { models: Vec::new() };
    let mut overridden = builtin.models[0].clone();
    overridden.source_url = "https://example.com/custom-override".into();
    overrides.models.push(overridden);
    let effective = pricing::merge_overrides(&builtin, &overrides).expect("合并覆盖");

    let mut state = PricingState::default();
    state.apply_loaded(
        LoadedPricingData {
            cached_sources: Default::default(),
            private_rows: Default::default(),
            builtin,
            overrides,
            effective,
            override_error: None,
            update_error: None,
            unpriced: vec![
                UnpricedModelCount {
                    model: "example-ultra-very-long-model-identifier-20261207".into(),
                    requests: 12_345,
                },
                UnpricedModelCount {
                    model: "example-beta".into(),
                    requests: 7,
                },
            ],
        },
        date(2026, 12, 7),
    );
    state.set_reprice_progress(4, 12);

    let out_dir = screenshot_dir();

    // 1. 多档台阶图 + 未定价分组 + 标题栏重算进度（浅色与深色）
    sync_ui(&window, &state, true);
    let data = window.global::<PricingData>();
    assert_eq!(data.get_reprice_state(), PricingRepriceState::Running);
    assert!(!data.invoke_handle_escape(), "非编辑态 Esc 返回 false");

    for (suffix, mode) in [("light", ThemeMode::Light), ("dark", ThemeMode::Dark)] {
        window.global::<Theme>().set_mode(mode);
        let (w, h, rgb) = render_offscreen(960.0, 640.0, 1.0);
        assert!(rgb.iter().any(|&b| b != 0), "渲染画布非全黑");
        write_png(
            &out_dir.join(format!("pricing-multi-tier-{suffix}.png")),
            w,
            h,
            &rgb,
        );
    }

    // 2. 选中未定价模型预览（浅色与深色）
    state.select_unpriced_index(0);
    sync_ui(&window, &state, false);
    for (suffix, mode) in [("light", ThemeMode::Light), ("dark", ThemeMode::Dark)] {
        window.global::<Theme>().set_mode(mode);
        let (w, h, rgb) = render_offscreen(960.0, 640.0, 1.0);
        write_png(
            &out_dir.join(format!("pricing-unpriced-{suffix}.png")),
            w,
            h,
            &rgb,
        );
    }

    // 3. 编辑表单 + 逐字段错误校验 + 保存失败（浅色与深色）
    state.select_model_index(0);
    state.start_edit_selected();
    if let Some(editor) = state.editor.as_mut() {
        editor.source_url = "".into();
        editor.groups[0].tiers[0].input = "-3".into();
    }
    assert!(state.prepare_save().is_none());
    state.fail_save("保存价格覆盖失败：权限不足");
    sync_ui(&window, &state, true);

    // 验证 Esc 触发 cancel_edit 并返回 true
    let escaped = Rc::new(Cell::new(false));
    let escaped_clone = Rc::clone(&escaped);
    window.global::<PricingData>().on_cancel_edit(move || {
        escaped_clone.set(true);
    });
    assert!(window.global::<PricingData>().invoke_handle_escape());
    assert!(escaped.get());

    for (suffix, mode) in [("light", ThemeMode::Light), ("dark", ThemeMode::Dark)] {
        window.global::<Theme>().set_mode(mode);
        let (w, h, rgb) = render_offscreen(960.0, 640.0, 1.0);
        write_png(
            &out_dir.join(format!("pricing-edit-{suffix}.png")),
            w,
            h,
            &rgb,
        );
    }
}

#[test]
fn reprice_trigger_trait_accepts_closure() {
    let called = Rc::new(Cell::new(false));
    let called_clone = Rc::clone(&called);
    let trigger: Box<dyn RepriceTrigger> = Box::new(move || {
        called_clone.set(true);
    });
    trigger.trigger_reprice();
    assert!(called.get());
    let _ = std::any::type_name::<Pricing>();
}

#[test]
fn pricing_group_displays_local_minute_but_editor_preserves_the_absolute_instant() {
    use slint::Model;

    let model = sample_builtin_table().models.remove(1);
    let mut draft = EditDraft::from_price_model(&model);
    let mut timed = draft.groups[0].clone();
    timed.from = "2026-11-03T00:01:59.456+08:00".into();
    draft.groups.push(timed);
    let table = PriceTable {
        models: vec![model],
    };
    let (edited, errors) = validate_draft(&draft, &table);
    assert!(!errors.has_any(), "{errors:?}");
    let edited = edited.unwrap();
    let zone = jiff::tz::TimeZone::get("Asia/Shanghai").unwrap();
    let detail = super::build_detail(&edited, ModelOrigin::Overridden, &zone);
    assert_eq!(
        detail.groups.row_data(0).unwrap().from_date.as_str(),
        "2026-11-01"
    );
    assert_eq!(
        detail.groups.row_data(1).unwrap().from_date.as_str(),
        "2026-11-03 00:01"
    );

    let dir = crate::logging::tests::TempDir::new();
    let path = dir.path().join("overrides.json");
    save_overrides(
        &path,
        &PriceTable {
            models: vec![edited],
        },
    )
    .unwrap();
    let reloaded = load_overrides(&path).unwrap().unwrap();
    let mut reopened = EditDraft::from_price_model(&reloaded.models[0]);
    assert_eq!(reopened.groups[0].from, "2026-11-01");
    assert_eq!(reopened.groups[1].from, "2026-11-02T16:01:59.456Z");
    let (resaved, errors) = validate_draft(&reopened, &table);
    assert!(!errors.has_any());
    assert_eq!(resaved.unwrap().groups, reloaded.models[0].groups);

    let mut duplicate = reopened.groups[1].clone();
    duplicate.from = "2026-11-03T00:01:59.456+08:00".into();
    reopened.groups.push(duplicate);
    let (invalid, errors) = validate_draft(&reopened, &table);
    assert!(invalid.is_none());
    assert!(!errors.group_errors[2].is_empty());
}

#[test]
fn pricing_editor_preserves_schedule_and_off_peak_prices_on_round_trip() {
    let table = pricing::parse_price_table(
        r#"{
        "schedules":[{"id":"office","utc_offset_minutes":480,"peak":[
          {"days":[1,3,5],"start":"09:00","end":"12:00"}
        ],"holidays":"cn","source_url":"https://example.com/hours","checked":"2026-12-20"}],
        "models":[{"id":"example","name":"Example","match":["example"],"provider":"example",
          "currency":"USD","basis":"prompt_total","source_url":"https://example.com/prices",
          "checked":"2026-12-20","prices":[{"from":"2026-12-20","input":"2","output":"3",
          "off_peak":{"input":"1","output":"1.5"},"schedule":"office"}]}]
    }"#,
    )
    .unwrap();
    let original = &table.models[0];
    let mut draft = EditDraft::from_price_model(original);
    draft.groups[0].tiers[0].input = "4".into();
    let (modified, errors) = validate_draft(&draft, &table);
    assert!(!errors.has_any());
    let modified = modified.unwrap();
    let group = &modified.groups[0];
    assert_eq!(group.schedule, original.groups[0].schedule);
    assert_eq!(
        group.tiers[0].off_peak,
        original.groups[0].tiers[0].off_peak
    );
    assert_eq!(group.tiers[0].input, Some(4_000_000));
    let dir = crate::logging::tests::TempDir::new();
    let path = dir.path().join("custom.json");
    let expected = PriceTable {
        models: vec![modified],
    };
    save_overrides(&path, &expected).unwrap();
    assert_eq!(load_overrides(&path).unwrap(), Some(expected));
    draft.groups[0].tiers[0].cache_read = "1".into();
    assert!(validate_draft(&draft, &table).1.has_any());
}

#[test]
fn pricing_editor_reads_and_saves_new_scheduled_tier_prices() {
    use slint::Model;

    let table = pricing::parse_price_table(
        r#"{
        "schedules":[{"id":"office","utc_offset_minutes":0,"peak":[
          {"days":[1,3,5],"start":"09:00","end":"12:00"}
        ],"source_url":"https://example.com/hours","checked":"2026-12-20"}],
        "models":[{"id":"example","name":"Example","match":["example"],"provider":"example",
          "currency":"USD","basis":"prompt_total","source_url":"https://example.com/prices",
          "checked":"2026-12-20","prices":[
          {"from":"2026-12-19","input":"5","output":"6"},
          {"from":"2026-12-20","input":"2","output":"3",
           "off_peak":{"input":"1","output":"1.5"},"schedule":"office"}]}]
    }"#,
    )
    .unwrap();
    let mut draft = EditDraft::from_price_model(&table.models[0]);
    let mut added = EditTierDraft {
        off_peak: Some(Default::default()),
        ..Default::default()
    };
    for (index, text) in [
        (0, "32000"),
        (2, "4.25"),
        (3, "6"),
        (4, "0.5"),
        (5, "1"),
        (6, "2"),
    ] {
        added.set_field(index, text.into());
    }
    draft.groups[1].tiers.push(added);
    let (saved, errors) = validate_draft(&draft, &table);
    assert!(saved.is_none() && !errors.tier_errors[1][1].is_empty());

    // 空闲分项留空、负数和超过六位小数均不应被当作 0 或被悄悄忽略。
    for (index, text) in [
        (7, "3.125"),
        (8, "4"),
        (9, "0.125"),
        (10, "0"),
        (11, "0.1234567"),
    ] {
        draft.groups[1].tiers[1].set_field(index, text.into());
    }
    assert!(validate_draft(&draft, &table).1.has_any());
    draft.groups[1].tiers[1].set_field(11, "-1".into());
    assert!(validate_draft(&draft, &table).1.has_any());
    draft.groups[1].tiers[1].set_field(11, "0.123456".into());

    let (saved, errors) = validate_draft(&draft, &table);
    assert!(!errors.has_any(), "{errors:?}");
    let saved = saved.unwrap();
    assert_eq!(saved.groups[0], table.models[0].groups[0]);
    assert_eq!(saved.groups[1].schedule, table.models[0].groups[1].schedule);
    let new_tier = saved.groups[1]
        .tiers
        .iter()
        .find(|t| t.prompt_max == Some(32_000))
        .unwrap();
    assert_eq!(new_tier.input, Some(4_250_000));
    assert_eq!(
        new_tier.off_peak,
        Some(pricing::UnitPrices {
            input: Some(3_125_000),
            output: Some(4_000_000),
            cache_read: Some(125_000),
            cache_write_5m: Some(0),
            cache_write_1h: Some(123_456),
        })
    );

    let dir = crate::logging::tests::TempDir::new();
    let path = dir.path().join("custom.json");
    let expected = PriceTable {
        models: vec![saved],
    };
    save_overrides(&path, &expected).unwrap();
    let reloaded = load_overrides(&path).unwrap().unwrap();
    assert_eq!(reloaded, expected);
    let reopened = EditDraft::from_price_model(&reloaded.models[0]);
    assert_eq!(
        validate_draft(&reopened, &table).0,
        Some(expected.models[0].clone())
    );

    install_test_platform();
    let window = MainWindow::new().unwrap();
    let state = PricingState {
        editor: Some(reopened),
        ..Default::default()
    };
    sync_ui(&window, &state, true);
    let groups = window.global::<PricingData>().get_edit_groups();
    let history = groups.row_data(0).unwrap();
    let scheduled = groups.row_data(1).unwrap();
    assert!(!history.has_schedule);
    assert_eq!(
        history
            .tiers
            .row_data(0)
            .unwrap()
            .off_peak_prices
            .row_count(),
        0
    );
    assert!(scheduled.has_schedule);
    let visible = scheduled.tiers.row_data(0).unwrap().off_peak_prices;
    assert_eq!(
        visible
            .iter()
            .map(|price| price.to_string())
            .collect::<Vec<_>>(),
        ["3.125", "4", "0.125", "0", "0.123456"]
    );
}

#[test]
fn schedule_summary_and_off_peak_detail_mapping() {
    use slint::Model;

    let table = pricing::parse_price_table(
        r#"{
        "schedules":[
          {
            "id":"cn-workday",
            "utc_offset_minutes":480,
            "peak":[
              {"days":[1,2,3,4,5],"start":"09:00","end":"12:00"},
              {"days":[1,2,3,4,5],"start":"14:00","end":"18:00"}
            ],
            "holidays":"cn",
            "source_url":"https://example.com/hours",
            "checked":"2026-12-20"
          },
          {
            "id":"no-holiday",
            "utc_offset_minutes":-300,
            "peak":[
              {"days":[1,3,5],"start":"08:30","end":"17:30"}
            ],
            "source_url":"https://example.com/hours-2",
            "checked":"2026-12-20"
          }
        ],
        "models":[
          {
            "id":"scheduled-model",
            "name":"Scheduled Model",
            "match":["scheduled-model"],
            "provider":"example",
            "currency":"USD",
            "basis":"prompt_total",
            "source_url":"https://example.com/prices",
            "checked":"2026-12-20",
            "prices":[
              {
                "from":"2026-12-01",
                "service_tier":"standard",
                "input":"4",
                "output":"8",
                "schedule":"cn-workday",
                "off_peak":{"input":"2","output":"4"}
              },
              {
                "from":"2026-12-10",
                "service_tier":"standard",
                "input":"5",
                "output":"10",
                "schedule":"no-holiday",
                "off_peak":{"input":"2.5","output":"5"}
              },
              {
                "from":"2026-12-20",
                "service_tier":"fast",
                "input":"6",
                "output":"12"
              }
            ]
          }
        ]
    }"#,
    )
    .unwrap();

    let model = &table.models[0];
    let detail = super::build_detail(model, ModelOrigin::Builtin, &jiff::tz::TimeZone::UTC);
    assert_eq!(detail.groups.row_count(), 3);

    // 1. 带节假日规则的时段组
    let g_holiday = detail.groups.row_data(0).unwrap();
    assert_eq!(
        g_holiday.schedule_summary.as_str(),
        "高峰：周一至周五 09:00–12:00、14:00–18:00（UTC+8），法定节假日除外；其余为空闲"
    );
    let t0 = g_holiday.tiers.row_data(0).unwrap();
    assert!(t0.has_off_peak);
    assert_eq!(t0.input_price.as_str(), "$4.00");
    assert_eq!(t0.output_price.as_str(), "$8.00");
    assert_eq!(t0.cache_read_price.as_str(), "—");
    assert_eq!(
        t0.off_peak_prices
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>(),
        vec!["$2.00", "$4.00", "—", "—", "—"]
    );
    // 台阶图仍使用高峰价（$4.00，而非空闲价 $2.00）
    assert_eq!(g_holiday.chart_y_max.as_str(), "$4.00");

    // 2. 不带节假日规则的时段组（不出现“法定节假日除外”）
    let g_no_holiday = detail.groups.row_data(1).unwrap();
    assert_eq!(
        g_no_holiday.schedule_summary.as_str(),
        "高峰：周一、周三、周五 08:30–17:30（UTC-5）；其余为空闲"
    );
    assert!(!g_no_holiday.schedule_summary.contains("法定节假日除外"));
    let t1 = g_no_holiday.tiers.row_data(0).unwrap();
    assert!(t1.has_off_peak);
    assert_eq!(
        t1.off_peak_prices
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>(),
        vec!["$2.50", "$5.00", "—", "—", "—"]
    );

    // 3. 无时段组保持原状
    let g_flat = detail.groups.row_data(2).unwrap();
    assert_eq!(g_flat.schedule_summary.as_str(), "");
    let t2 = g_flat.tiers.row_data(0).unwrap();
    assert!(!t2.has_off_peak);
    assert_eq!(t2.off_peak_prices.row_count(), 0);
}

#[test]
fn fetch_time_uses_local_minutes_and_preserves_dates() {
    let zone = jiff::tz::TimeZone::fixed(jiff::tz::offset(8));
    assert_eq!(
        super::fetch_time("2026-12-07T18:03:59.123Z", &zone),
        "2026-12-08 02:03"
    );
    assert_eq!(super::fetch_time("2026-12-07", &zone), "2026-12-07");
    assert_eq!(super::fetch_time("", &zone), "");
    assert_eq!(super::fetch_time("invalid", &zone), "invalid");
}

#[test]
fn fetch_log_keeps_url_separate_for_report_and_cache() {
    let url = "https://example.com/prices";
    let row = super::source_row("sample", url, "失败，保留上次结果");
    assert_eq!(row.title.as_str(), "sample · 失败，保留上次结果");
    assert_eq!(row.url.as_str(), url);

    let source = super::model::VerifiedSource {
        id: "sample".into(),
        label: "官方实时价 · sample".into(),
        checked_at: "2026-12-07T18:03:59Z".into(),
        ids: Default::default(),
    };
    let zone = jiff::tz::TimeZone::fixed(jiff::tz::offset(8));
    let cached = super::cached_source_row(url, &source, &zone);
    assert_eq!(cached.title.as_str(), "sample · 2026-12-08 02:03");
    assert_eq!(cached.url, row.url);
}
