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
    OverrideSlotKind, Pricing, RepriceTrigger,
    model::{
        EDIT_SERVICE_TIERS, EditDraft, EditGroupDraft, EditPeakWindow, EditScheduleDraft,
        EditTierDraft, LoadState, LoadedPricingData, ModelOrigin, PendingNavigation, PricingState,
        RepriceStatus, STEP_CHART_HEIGHT, STEP_CHART_WIDTH, Selection, build_step_chart,
        format_micro_price, format_micro_price_plain, format_thousands, format_threshold_label,
        parse_micro_price, parse_positive_u64, service_tier_from_index, service_tier_index,
        service_tier_label, validate_draft,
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
                default_match: false,
                user_override: false,
                supplemental_matches: Vec::new(),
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
                default_match: false,
                user_override: false,
                supplemental_matches: Vec::new(),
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
        match_custom: true,
        matches: "bad*mid".into(),
        source_url: "   ".into(),
        checked: "2026/12/07".into(),
        groups: vec![EditGroupDraft {
            schedule: None,
            from: "not-a-date".into(),
            service_tier: ServiceTier::Standard,
            fast_auto: false,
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
    let (model, errs) = validate_draft(&bad, &table, &table);
    assert!(model.is_none());
    assert!(!errs.id.is_empty());
    assert!(!errs.matches.is_empty());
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
        match_custom: true,
        matches: "example-custom".into(),
        source_url: "https://example.com/custom".into(),
        checked: "2026-12-07".into(),
        groups: vec![EditGroupDraft {
            schedule: None,
            from: "2026-12-01".into(),
            service_tier: ServiceTier::Standard,
            fast_auto: false,
            tiers: vec![EditTierDraft {
                prompt_max: "32000".into(),
                output_max: "200".into(),
                input: "1.00".into(),
                output: "2.00".into(),
                ..EditTierDraft::default()
            }],
        }],
    };
    let (model, errs) = validate_draft(&missing_unbounded, &table, &table);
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
        match_custom: true,
        matches: "EXAMPLE-PRO".into(),
        source_url: "https://example.com/other".into(),
        checked: "2026-12-07".into(),
        groups: vec![EditGroupDraft {
            schedule: None,
            from: "2026-12-01".into(),
            service_tier: ServiceTier::Standard,
            fast_auto: false,
            tiers: vec![EditTierDraft {
                input: "1.00".into(),
                output: "2.00".into(),
                ..EditTierDraft::default()
            }],
        }],
    };
    let (model, errs) = validate_draft(&conflict, &table, &table);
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
        match_custom: true,
        matches: "example-new, example-new-*".into(),
        source_url: "https://example.com/new".into(),
        checked: "2026-12-07".into(),
        groups: vec![EditGroupDraft {
            schedule: None,
            from: "2026-12-01".into(),
            service_tier: ServiceTier::Standard,
            fast_auto: false,
            tiers: vec![EditTierDraft {
                prompt_max: "100000".into(),
                input: "1.50".into(),
                output: "6.00".into(),
                ..EditTierDraft::default()
            }],
        }],
    };
    let (model, errs) = validate_draft(&valid, &table, &table);
    assert!(!errs.has_any());
    let model = model.expect("合法草稿应生成模型");
    assert_eq!(model.id, "example-new");
    assert_eq!(model.name, "example-new", "新建条目的展示名称取 id");
    assert_eq!(model.groups[0].tiers[0].input, Some(1_500_000));

    // 来源为空白时校验通过，保存为 ""
    let mut no_source = valid;
    no_source.id = "example-no-source".into();
    no_source.matches = "example-no-source".into();
    no_source.source_url = "   ".into();
    let (model, errs) = validate_draft(&no_source, &table, &table);
    assert!(!errs.has_any());
    let model = model.expect("来源为空白的合法草稿应生成模型");
    assert!(model.source_url.is_empty());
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
            plugin_id: "sample".into(),
            at: jiff::Timestamp::UNIX_EPOCH,
            price_model: None,
            model: "example-unpriced-x".into(),
        },
        date(2026, 12, 7),
    );
    state.apply_loaded(
        LoadedPricingData {
            mapping: Default::default(),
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
    assert!(!editor.match_custom);
    assert!(editor.provider.is_empty());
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
    assert!(reloaded.models[0].default_match);
    assert!(
        pricing::PriceMatcher::new(std::sync::Arc::new(effective.clone()))
            .find(None, "example-unpriced-x")
            .is_some()
    );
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
    assert!(saved.default_match);
    assert!(saved.matches.is_empty());
    let persisted = pricing::OverrideData {
        prices: overrides2.clone(),
        links: vec![],
    }
    .serialize()
    .unwrap();
    let persisted: serde_json::Value = serde_json::from_str(&persisted).unwrap();
    assert!(
        persisted["models"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m.get("match").is_none())
    );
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
    static TEST_CLOCK: Cell<Duration> = const { Cell::new(Duration::ZERO) };
}

struct TestPlatform;

impl Platform for TestPlatform {
    fn duration_since_start(&self) -> Duration {
        TEST_CLOCK.with(Cell::get)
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

    TEST_CLOCK.with(|clock| clock.set(Duration::ZERO));
    install_test_platform();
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
        TEST_CLOCK.with(|clock| clock.set(Duration::from_millis(at)));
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
    TEST_CLOCK.with(|clock| clock.set(Duration::ZERO));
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
            mapping: Default::default(),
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
    let (edited, errors) = validate_draft(&draft, &table, &table);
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
    let (resaved, errors) = validate_draft(&reopened, &table, &table);
    assert!(!errors.has_any());
    assert_eq!(resaved.unwrap().groups, reloaded.models[0].groups);

    let mut duplicate = reopened.groups[1].clone();
    duplicate.from = "2026-11-03T00:01:59.456+08:00".into();
    reopened.groups.push(duplicate);
    let (invalid, errors) = validate_draft(&reopened, &table, &table);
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
    let (modified, errors) = validate_draft(&draft, &table, &table);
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
    assert!(validate_draft(&draft, &table, &table).1.has_any());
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
    let (saved, errors) = validate_draft(&draft, &table, &table);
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
    assert!(validate_draft(&draft, &table, &table).1.has_any());
    draft.groups[1].tiers[1].set_field(11, "-1".into());
    assert!(validate_draft(&draft, &table, &table).1.has_any());
    draft.groups[1].tiers[1].set_field(11, "0.123456".into());

    let (saved, errors) = validate_draft(&draft, &table, &table);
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
        validate_draft(&reopened, &table, &table).0,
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

#[test]
fn refresh_preserves_models_draft_selection_and_nested_prices() {
    use super::{BackgroundEvent, SnapshotReload, snapshot_race_tests::snapshot};
    use slint::Model;

    install_test_platform();
    let window = MainWindow::new().unwrap();
    let data = window.global::<PricingData>();
    let today = date(2026, 12, 22);
    let mut state = PricingState::default();
    state.apply_loaded(snapshot(100, today), today);
    state.set_search_query("exam".into());
    state.start_edit_selected();
    state.editor.as_mut().unwrap().provider = "draft".into();
    state.editor_errors.provider = "invalid".into();
    sync_ui(&window, &state, true);
    let list = data.get_models();
    let groups = data.get_detail().groups;
    let tiers = groups.row_data(0).unwrap().tiers;
    let mut reload = SnapshotReload::default();
    for input in [100, 200, 300] {
        let seq = reload.begin_load(&mut state).unwrap();
        assert_eq!(state.load_state, LoadState::Ready);
        let event = BackgroundEvent::Loaded {
            errors: Vec::new(),
            seq,
            result: Ok(Box::new(snapshot(input, today))),
        };
        let effects = reload.apply_event(&mut state, event, today).unwrap();
        assert!(!effects.rebuild_editor);
        sync_ui(&window, &state, effects.rebuild_editor);
        assert!(data.get_load_state() == super::PricingLoadState::Ready);
        assert!(list == data.get_models());
        assert!(groups == data.get_detail().groups);
        assert!(tiers == groups.row_data(0).unwrap().tiers);
        assert_eq!(
            tiers.row_data(0).unwrap().input_price.as_str(),
            format_micro_price(input, Currency::Usd)
        );
        assert!(list.row_data(0).unwrap().selected);
        assert_eq!(data.get_search_query().as_str(), "exam");
        assert_eq!(data.get_edit_provider().as_str(), "draft");
        assert_eq!(data.get_edit_provider_error().as_str(), "invalid");
    }
}

#[test]
fn keyed_rows_notify_only_changes_and_handle_moves_and_duplicates() {
    use slint::{Model, ModelExt, ModelRc, VecModel};

    let rows = ModelRc::new(VecModel::from(vec![(1, 10), (2, 20), (3, 30)]));
    let seen = Rc::new(std::cell::RefCell::new(Vec::new()));
    let log = seen.clone();
    let observer = rows.clone().filter(move |row| {
        log.borrow_mut().push(*row);
        true
    });
    assert_eq!(observer.row_count(), 3);
    seen.borrow_mut().clear();
    let sync = |next| super::sync_rows(rows.clone(), next, |r| r.0, |_, _| {});
    sync(vec![(1, 10), (2, 20), (3, 30)]);
    assert!(seen.borrow().is_empty());
    sync(vec![(1, 10), (2, 21), (3, 30)]);
    assert_eq!(&*seen.borrow(), &[(2, 21)]);
    let next = vec![(3, 30), (4, 40), (1, 10), (1, 11)];
    sync(next.clone());
    assert_eq!(rows.iter().collect::<Vec<_>>(), next);
    assert_eq!(observer.row_count(), 4);
    seen.borrow_mut().clear();
    sync(next);
    assert!(seen.borrow().is_empty());
}

#[test]
fn burst_queues_one_read_and_late_completion_cannot_replace_new_data() {
    use super::{BackgroundEvent, SnapshotReload, snapshot_race_tests::snapshot};

    let today = date(2026, 12, 22);
    let mut state = PricingState::default();
    let mut reload = SnapshotReload::default();
    let first = reload.begin_load(&mut state).unwrap();
    for _ in 0..3 {
        assert!(reload.begin_load(&mut state).is_none());
        assert!(!reload.can_flush(&state));
    }
    let loaded = |seq, input| BackgroundEvent::Loaded {
        errors: Vec::new(),
        seq,
        result: Ok(Box::new(snapshot(input, today))),
    };
    reload
        .apply_event(&mut state, loaded(first, 100), today)
        .unwrap();
    assert!(reload.can_flush(&state));
    let next = reload.begin_load(&mut state).unwrap();
    reload
        .apply_event(&mut state, loaded(next, 200), today)
        .unwrap();
    assert!(
        reload
            .apply_event(&mut state, loaded(first, 100), today)
            .is_none()
    );
    assert!(!reload.can_flush(&state));
    assert_eq!(
        state.effective.models[0].groups[0].tiers[0].input,
        Some(200)
    );
    state.apply_load_error("read failed");
    assert_eq!(state.load_state, LoadState::Ready);
    assert_eq!(state.local_error.as_deref(), Some("read failed"));
    assert!(state.source_report.error.is_none());
    assert!(state.selected_model().is_some());
    state.apply_source_report(crate::price_sources::FetchReport {
        error: Some("remote failed".into()),
        ..Default::default()
    });
    state.apply_loaded(snapshot(300, today), today);
    assert!(state.local_error.is_none());
    assert_eq!(state.source_report.error.as_deref(), Some("remote failed"));
    state.apply_load_error("local failed");
    state.apply_source_report(Default::default());
    assert_eq!(state.local_error.as_deref(), Some("local failed"));
    assert!(state.source_report.error.is_none());
}

#[test]
fn invalid_plugin_reports_its_id_and_keeps_other_prices_visible() {
    let today = date(2026, 12, 22);
    let mut data = super::snapshot_race_tests::snapshot(100, today);
    let manifest = plugin::parse_manifest("[plugin]\napi_version=1\nid='broken'\nname='Broken'\nversion='1.0.0'\nkind='agent'\nprices_json='{'\n").unwrap();
    let plugin = plugin::LoadedPlugin {
        id: "broken".into(),
        source: plugin::PluginSource::Builtin,
        manifest_path: Default::default(),
        status: plugin::PluginStatus::Enabled,
        manifest: Some(manifest),
        access: None,
        digests: None,
        extra_roots: vec![],
        errors: vec![],
    };
    let (effective, errors) = crate::pricing_sync::merge_plugin_layers(data.effective, &[plugin]);
    data.effective = effective;
    let errors = errors
        .into_iter()
        .map(|(id, error)| format!("{id}：{error}"))
        .collect();
    let mut state = PricingState::default();
    let mut reload = super::SnapshotReload::default();
    let event = super::BackgroundEvent::Loaded {
        seq: reload.begin_load(&mut state).unwrap(),
        result: Ok(Box::new(data)),
        errors,
    };
    reload.apply_event(&mut state, event, today).unwrap();
    assert_eq!(state.load_state, LoadState::Ready);
    assert_eq!(state.filtered_models()[0].id, "example");
    assert!(reload.errors[0].contains("broken"));
}

#[test]
fn mapped_sorting_keyboard_and_exact_price_refresh() {
    let today = date(2026, 12, 7);
    let mut loaded = super::snapshot_race_tests::snapshot(100, today);
    loaded.overrides.models.clear();
    let mut family = loaded.effective.models[0].clone();
    family.id = "family-4-mini".into();
    family.matches = vec![family.id.clone()];
    family.normalized_matches = family.matches.clone();
    loaded.effective.models.push(family.clone());
    for name in ["second", "first", "popular"] {
        loaded.mapping.links.push(pricing::ModelLink {
            model: name.into(),
            target: "example".into(),
        });
    }
    let counts = || {
        vec![
            ("first", 2),
            ("second", 2),
            ("popular", 3),
            ("family-4.1-mini", 9),
            ("unknown-vendor", 1),
        ]
        .into_iter()
        // 已有价格的请求也应计入估算与指定组；只有未定价组按账本状态过滤。
        .map(|(name, count)| {
            let unpriced = if name == "unknown-vendor" { count } else { 0 };
            ("plugin".to_string(), name.to_string(), count, unpriced)
        })
        .collect()
    };
    let matcher = loaded
        .mapping
        .matcher(&loaded.effective, &loaded.overrides)
        .unwrap();
    loaded.unpriced = loaded.mapping.classify(&matcher, counts());
    assert_eq!(
        loaded
            .mapping
            .rows
            .iter()
            .map(|r| r.model.as_str())
            .collect::<Vec<_>>(),
        ["popular", "first", "second", "family-4.1-mini"]
    );
    assert_eq!(loaded.unpriced.len(), 1);
    assert_eq!(
        loaded
            .mapping
            .rows
            .iter()
            .map(|r| (r.requests, r.following))
            .collect::<Vec<_>>(),
        [(3, true), (2, true), (2, true), (9, false)]
    );
    let mut state = PricingState::default();
    state.apply_loaded(loaded.clone(), today);
    state.select_unpriced_index(0);
    state.move_selection(1);
    assert_eq!(
        state.selection,
        Selection::Mapped(state.mapping.rows[0].key())
    );
    assert_eq!(state.selected_name(), Some("popular"));
    state.move_selection(4);
    assert_eq!(state.selection, Selection::Model("example".into()));
    state.move_selection(-1);
    assert_eq!(
        state.selection,
        Selection::Mapped(state.mapping.rows[3].key())
    );
    assert_eq!(state.selected_name(), Some("family-4.1-mini"));
    family.id = "family-4.1-mini".into();
    family.matches = vec![family.id.clone()];
    family.normalized_matches = family.matches.clone();
    loaded.effective.models.push(family);
    let matcher = loaded
        .mapping
        .matcher(&loaded.effective, &loaded.overrides)
        .unwrap();
    loaded.unpriced = loaded.mapping.classify(&matcher, counts());
    assert_eq!(loaded.mapping.rows.len(), 3);
    assert!(loaded.mapping.rows.iter().all(|r| r.following));
}

#[test]
fn picker_survives_refresh_and_save_failure_but_drops_a_missing_target() {
    use super::{BackgroundEvent, SnapshotReload, snapshot_race_tests::snapshot};
    let today = date(2026, 12, 7);
    let mut loaded = snapshot(100, today);
    loaded.unpriced.push(UnpricedModelCount {
        model: "other".into(),
        requests: 1,
    });
    let mut state = PricingState::default();
    state.apply_loaded(loaded.clone(), today);
    state.select_unpriced_index(0);
    state.start_follow();
    state.picker.as_mut().unwrap().query = "EXam".into();
    state.choose_follow(0, false);
    install_test_platform();
    let window = MainWindow::new().unwrap();
    let data = window.global::<PricingData>();
    sync_ui(&window, &state, false);
    let options = data.get_follow_options();
    let mut reload = SnapshotReload::default();
    let seq = reload.begin_load(&mut state).unwrap();
    reload
        .apply_event(
            &mut state,
            BackgroundEvent::Loaded {
                seq,
                result: Ok(Box::new(loaded.clone())),
                errors: vec![],
            },
            today,
        )
        .unwrap();
    sync_ui(&window, &state, false);
    assert!(options == data.get_follow_options());
    assert!(data.get_follow_open() && data.get_follow_can_save());
    assert_eq!(data.get_follow_query().as_str(), "EXam");
    assert!(state.can_follow());
    assert_eq!(state.picker.as_ref().unwrap().query, "EXam");
    assert!(reload.begin_save(&mut state));
    assert!(!reload.begin_save(&mut state));
    assert!(reload.begin_load(&mut state).is_none());
    let edit_seq = state.edit_seq;
    let effects = reload
        .apply_event(
            &mut state,
            BackgroundEvent::Saved {
                edit_seq,
                result: Err("conflict".into()),
            },
            today,
        )
        .unwrap();
    assert!(!effects.reprice);
    sync_ui(&window, &state, false);
    assert_eq!(data.get_follow_error().as_str(), "conflict");
    assert!(data.get_follow_open() && data.get_follow_can_save());
    assert_eq!(state.save_error.as_deref(), Some("conflict"));
    assert!(state.can_follow());
    assert!(state.mapping.links.is_empty());
    assert_eq!(state.effective, loaded.effective);
    loaded.effective.models.clear();
    state.apply_loaded(loaded, today);
    sync_ui(&window, &state, false);
    assert!(data.get_follow_open() && !data.get_follow_can_save());
    assert!(options == data.get_follow_options());
    assert!(!state.can_follow());
    assert!(state.picker.unwrap().target.is_none());
}

#[test]
fn follow_excludes_private_rows_self_and_link_sources() {
    let mut state = PricingState {
        effective: sample_builtin_table(),
        ..Default::default()
    };
    let mut private = state.effective.models[0].clone();
    private.id = "private".into();
    state
        .private_rows
        .insert("private".into(), ("plugin".into(), private));
    state.select_model_index(0);
    state.start_follow();
    let source = state.selected_name().unwrap().to_owned();
    let other = state.effective.models[1].id.clone();
    state.mapping.links.push(pricing::ModelLink {
        model: other.clone(),
        target: source.clone(),
    });
    assert!(
        state
            .options()
            .iter()
            .all(|m| m.id != source && m.id != other && m.id != "private")
    );
    assert!(state.prepare_link(&source, Some("another".into())).is_err());
    assert!(state.prepare_link("another", Some(other)).is_err());
}

#[test]
fn missing_target_falls_back_to_plugin_map_or_unpriced() {
    let mut loaded = super::snapshot_race_tests::snapshot(100, date(2026, 12, 7));
    loaded.mapping.maps.insert(
        "enabled".into(),
        vec![pricing::ModelMap {
            name: Some("other".into()),
            pattern: None,
            model: "example".into(),
            from: None,
        }],
    );
    loaded.mapping.links.push(pricing::ModelLink {
        model: "other".into(),
        target: "absent".into(),
    });
    let matcher = loaded
        .mapping
        .matcher(&loaded.effective, &loaded.overrides)
        .unwrap();
    assert!(matcher.missing_target("other"));
    let conn = store::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE daily_rollup(plugin_id TEXT, model TEXT, status INTEGER, requests INTEGER);
         INSERT INTO daily_rollup VALUES
            ('enabled', 'other', 1, 8),
            ('disabled', 'other', 0, 9),
            ('disabled', 'other', 1, 2),
            ('disabled', 'other', 6, 4),
            ('disabled', 'historical', 0, 301);",
    )
    .unwrap();
    let counts = super::model_counts(&conn).unwrap();
    assert_eq!(counts[1], ("disabled".into(), "other".into(), 15, 2));
    let unpriced = loaded.mapping.classify(&matcher, counts);
    assert_eq!(unpriced.len(), 1);
    assert_eq!(unpriced[0].model, "other");
    assert_eq!(unpriced[0].requests, 2);
    assert!(loaded.mapping.rows.is_empty());
}

#[test]
fn snapshot_classifies_ledger_and_retains_mapping_after_registry_failure() {
    use super::{BackgroundEvent, SnapshotReload, load_pricing_snapshot};
    use pricing::{MatchKind, ModelLink, OverrideData};

    crate::resources::init_from_repository();
    let dir = crate::logging::tests::TempDir::new();
    let db_path = dir.path().join("usage.db");
    let data_dir = dir.path();
    let plugin_dir = data_dir.join("plugins");
    let plugin = plugin_dir.join("paper-observatory");
    fs::create_dir_all(&plugin).unwrap();
    let manifest = concat!(
        include_str!("../../../../../ingest/tests/fixtures/synthetic/plugin.toml"),
        "\n[[pricing.model_map]]\nname = 'paper-opaque-alias'\nmodel = 'example-mini'\n",
    );
    fs::write(plugin.join("plugin.toml"), manifest).unwrap();
    OverrideData {
        prices: sample_builtin_table(),
        links: vec![ModelLink {
            model: "paper-manual-follow".into(),
            target: "example-mini".into(),
        }],
    }
    .save_checked(&crate::pricing_sync::overrides_path(data_dir), None)
    .unwrap();

    let conn = store::Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE daily_rollup(plugin_id TEXT, model TEXT, status INTEGER, requests INTEGER);
         CREATE TABLE plugins(
            id TEXT, enabled INTEGER, approved_digest TEXT, extra_roots TEXT,
            usage_digest TEXT, dedup_digest TEXT, approved_access TEXT, last_detected INTEGER
         );
         INSERT INTO daily_rollup VALUES
            ('paper-observatory', 'paper-opaque-alias', 0, 100),
            ('paper-observatory', 'paper-opaque-alias', 1, 3),
            ('isolated-plugin', 'paper-opaque-alias', 0, 21),
            ('isolated-plugin', 'paper-opaque-alias', 1, 4),
            ('isolated-plugin', 'paper-opaque-alias', 6, 12),
            ('isolated-plugin', 'paper-retired-name', 0, 300),
            ('isolated-plugin', 'paper-unknown-name', 1, 2),
            ('isolated-plugin', 'paper-unknown-name', 1, 5),
            ('paper-observatory', 'paper-manual-follow', 0, 19),
            ('isolated-plugin', 'paper-manual-follow', 1, 1);",
    )
    .unwrap();

    // 未授权的插件仍能解析出授权摘要；按真实授权流程给虚构插件启用映射。
    let (plugins, _) = crate::usage::load_plugin_registry(
        &db_path,
        crate::resources::builtin_plugins(),
        &plugin_dir,
    )
    .unwrap();
    let access = &plugins
        .iter()
        .find(|p| p.id == "paper-observatory")
        .unwrap()
        .digests
        .as_ref()
        .unwrap()
        .access;
    conn.execute(
        "INSERT INTO plugins(id, enabled, approved_digest, extra_roots)
         VALUES ('paper-observatory', 1, ?1, '[]')",
        [access],
    )
    .unwrap();

    let mut errors = Vec::new();
    let loaded = load_pricing_snapshot(data_dir, &db_path, &mut errors).unwrap();
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(
        loaded.unpriced,
        [
            UnpricedModelCount {
                model: "paper-unknown-name".into(),
                requests: 7,
            },
            UnpricedModelCount {
                model: "paper-opaque-alias".into(),
                requests: 4,
            },
        ]
    );
    let matcher = &loaded.mapping.index.as_ref().unwrap().0;
    let now = jiff::Timestamp::now();
    let hit = matcher
        .resolve("paper-observatory", "paper-opaque-alias", now)
        .unwrap();
    assert_eq!(hit.kind, MatchKind::Mapped);
    assert_eq!(hit.model.id, "example-mini");
    assert!(
        matcher
            .resolve("isolated-plugin", "paper-opaque-alias", now)
            .is_none()
    );
    assert_eq!(loaded.mapping.rows.len(), 1);
    let linked = &loaded.mapping.rows[0];
    assert_eq!(linked.model, "paper-manual-follow");
    assert_eq!(linked.target, "example-mini");
    assert_eq!(linked.requests, 20);
    assert!(linked.following);

    let today = date(2026, 12, 26);
    let mut state = PricingState::default();
    state.apply_loaded(loaded.clone(), today);
    state.select_unpriced_index(0);
    let selection = state.selection.clone();
    let mut reload = SnapshotReload::default();

    // 汇总表可读而整个注册表不可读，旧映射不是一个合法的空映射。
    conn.execute("UPDATE plugins SET extra_roots = '{'", [])
        .unwrap();
    let mut errors = Vec::new();
    let result = load_pricing_snapshot(data_dir, &db_path, &mut errors).map(Box::new);
    assert_eq!(
        result.as_ref().unwrap_err(),
        &crate::tr!("读取插件定价失败")
    );
    let seq = reload.begin_load(&mut state).unwrap();
    reload
        .apply_event(
            &mut state,
            BackgroundEvent::Loaded {
                seq,
                result,
                errors,
            },
            today,
        )
        .unwrap();
    assert_eq!(state.load_state, LoadState::Ready);
    assert_eq!(state.selection, selection);
    assert_eq!(state.effective, loaded.effective);
    assert_eq!(state.unpriced, loaded.unpriced);
    assert!(state.mapping.maps.contains_key("paper-observatory"));
    assert_eq!(state.mapping.rows[0].requests, 20);
    assert!(state.local_error.is_some());

    // 合法停用不是读取失败：恢复正常状态表，下一次更新应采用新的有效映射。
    conn.execute("UPDATE plugins SET extra_roots = '[]', enabled = 0", [])
        .unwrap();
    let mut errors = Vec::new();
    let result = load_pricing_snapshot(data_dir, &db_path, &mut errors).map(Box::new);
    assert!(result.is_ok());
    let seq = reload.begin_load(&mut state).unwrap();
    reload
        .apply_event(
            &mut state,
            BackgroundEvent::Loaded {
                seq,
                result,
                errors,
            },
            today,
        )
        .unwrap();
    assert!(state.local_error.is_none());
    assert!(!state.mapping.maps.contains_key("paper-observatory"));
    assert_eq!(state.unpriced[0].model, "paper-opaque-alias");
    assert_eq!(state.unpriced[0].requests, 7);
    assert_eq!(state.mapping.rows[0].requests, 20);
}

#[test]
fn save_distinguishes_invalid_changes_from_disk_conflicts() {
    use super::save_model_change;
    use pricing::{ModelLink, OverrideData, PriceError};

    let dir = crate::logging::tests::TempDir::new();
    let path = dir.path().join(pricing::OVERRIDES_FILE);
    let original = OverrideData {
        prices: sample_builtin_table(),
        links: vec![],
    };
    let raw = original.save_checked(&path, None).unwrap();
    let mut bad_link = original.clone();
    bad_link.links.push(ModelLink {
        model: "loop".into(),
        target: "loop".into(),
    });
    let reason = bad_link.validate().unwrap_err();
    assert_eq!(
        save_model_change(
            &path,
            Some(&raw),
            &bad_link,
            "loop",
            OverrideSlotKind::Follow,
            &PriceTable { models: vec![] }
        )
        .unwrap_err(),
        crate::tr!("保存价格覆盖失败：{}", reason),
    );
    let mut bad_price = original.clone();
    bad_price.prices.models[0].matches = vec!["*".into()];
    let source = &bad_price.prices.models[0].id;
    let cause =
        pricing::merge_overrides(&PriceTable { models: vec![] }, &bad_price.prices).unwrap_err();
    assert_eq!(
        save_model_change(
            &path,
            Some(&raw),
            &bad_price,
            source,
            OverrideSlotKind::Price,
            &PriceTable { models: vec![] }
        )
        .unwrap_err(),
        crate::tr!("保存价格覆盖失败：{}", cause),
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), raw);
    assert!(matches!(
        original.save_checked(&path, None),
        Err(PriceError::OverrideChanged)
    ));
}

#[test]
fn normalized_price_slots_reject_new_duplicates_and_detect_external_writes() {
    use super::save_model_change;
    use pricing::{ModelLink, OverrideData};

    let dir = crate::logging::tests::TempDir::new();
    let path = dir.path().join(pricing::OVERRIDES_FILE);
    let lower = PriceTable { models: vec![] };
    let empty = OverrideData {
        prices: lower.clone(),
        links: vec![],
    };
    let initial = empty.save_checked(&path, None).unwrap();

    let mut price = sample_builtin_table().models.remove(1);
    price.id = "foo-v1".into();
    price.default_match = true;
    price.matches.clear();
    price.normalized_matches.clear();
    let mut proposed = empty.clone();
    proposed.set_price(price.clone());

    // A different raw spelling names the very same replacement slot.
    price.id = "tenant/foo_v1".into();
    let mut external = empty.clone();
    external.set_price(price);
    let latest = external.save_checked(&path, Some(&initial)).unwrap();
    let merged = pricing::merge_overrides(&lower, &external.prices).unwrap();
    let new_draft = EditDraft::new_for_model("foo-v1", "example", date(2026, 12, 22));
    let mut state = PricingState {
        builtin: lower.clone(),
        overrides: external.prices.clone(),
        effective: merged,
        editor: Some(new_draft),
        ..Default::default()
    };
    assert!(state.prepare_save().is_none());
    assert_eq!(state.editor_errors.id, crate::tr!("模型 ID 已存在"));
    assert_eq!(
        save_model_change(
            &path,
            Some(&initial),
            &proposed,
            "foo-v1",
            OverrideSlotKind::Price,
            &lower
        )
        .unwrap_err(),
        crate::tr!("价格文件已被修改")
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), latest);

    // A follow source is the exact raw name, not the normalized price slot.
    let mut with_link = external.clone();
    with_link
        .set_link(ModelLink {
            model: "foo-v1".into(),
            target: "other".into(),
        })
        .unwrap();
    let linked = save_model_change(
        &path,
        Some(&latest),
        &with_link,
        "foo-v1",
        OverrideSlotKind::Follow,
        &lower,
    )
    .unwrap();
    let saved = OverrideData::load(&path).unwrap().unwrap();
    assert_eq!(saved.prices, external.prices);
    assert_eq!(saved.links, with_link.links);
    let unlinked = save_model_change(
        &path,
        Some(&linked),
        &external,
        "foo-v1",
        OverrideSlotKind::Follow,
        &lower,
    )
    .unwrap();
    assert_eq!(OverrideData::load(&path).unwrap().unwrap(), external);

    // The price-removal path uses the same normalized key as insertion.
    save_model_change(
        &path,
        Some(&unlinked),
        &empty,
        "foo-v1",
        OverrideSlotKind::Price,
        &lower,
    )
    .unwrap();
    assert_eq!(OverrideData::load(&path).unwrap().unwrap(), empty);
}

#[test]
fn follow_conflicts_with_canonical_target_price_but_not_other_raw_sources() {
    use super::save_model_change;
    use pricing::{ModelLink, OverrideData};
    let dir = crate::logging::tests::TempDir::new();
    let path = dir.path().join(pricing::OVERRIDES_FILE);
    let mut target = sample_builtin_table().models.remove(1);
    target.id = "foo-v1".into();
    target.matches = vec!["foo-v1".into()];
    let lower = PriceTable {
        models: vec![target.clone()],
    };
    let original = OverrideData {
        prices: PriceTable { models: vec![] },
        links: vec![],
    };
    let initial = original.save_checked(&path, None).unwrap();
    let mut proposed = original.clone();
    proposed
        .set_link(ModelLink {
            model: "provider/raw_alias".into(),
            target: "foo-v1".into(),
        })
        .unwrap();
    target.id = "tenant/foo_v1".into();
    target.default_match = true;
    target.matches.clear();
    target.groups[0].tiers[0].input = Some(9_000_000);
    let mut external = original.clone();
    external.set_price(target);
    let latest = external.save_checked(&path, Some(&initial)).unwrap();
    assert_eq!(
        super::check_edit_conflict(
            Some(&initial),
            &external,
            "provider/raw_alias",
            Some("foo-v1"),
            OverrideSlotKind::Follow
        )
        .unwrap_err(),
        crate::tr!("价格文件已被修改")
    );
    assert_eq!(
        save_model_change(
            &path,
            Some(&initial),
            &proposed,
            "provider/raw_alias",
            OverrideSlotKind::Follow,
            &lower
        )
        .unwrap_err(),
        crate::tr!("价格文件已被修改")
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), latest);

    // A distinct raw source can change without invalidating the proposed link.
    let mut unrelated = external.clone();
    unrelated
        .set_link(ModelLink {
            model: "other/raw-alias".into(),
            target: "foo-v1".into(),
        })
        .unwrap();
    unrelated.save_checked(&path, Some(&latest)).unwrap();
    save_model_change(
        &path,
        Some(&latest),
        &proposed,
        "provider/raw_alias",
        OverrideSlotKind::Follow,
        &lower,
    )
    .unwrap();
    let saved = OverrideData::load(path).unwrap().unwrap();
    assert_eq!(saved.prices, external.prices);
    assert_eq!(saved.links.len(), 2);
}

#[test]
fn unpriced_alias_of_exact_only_lower_model_can_create_default_override() {
    let today = date(2026, 12, 22);
    let mut exact = sample_builtin_table().models.remove(1);
    exact.id = "foo".into();
    exact.matches = vec!["foo".into()];
    exact.normalized_matches.clear();
    let lower = PriceTable {
        models: vec![exact],
    };
    let prior = pricing::PriceMatcher::new(std::sync::Arc::new(lower.clone()));
    assert!(prior.find(None, "foo").is_some());
    assert!(prior.find(None, "tenant/foo").is_none());

    let mut state = PricingState {
        builtin: lower.clone(),
        effective: lower.clone(),
        selection: Selection::Unpriced("tenant/foo".into()),
        unpriced: vec![UnpricedModelCount {
            model: "tenant/foo".into(),
            requests: 1,
        }],
        ..Default::default()
    };
    state.start_add_selected_unpriced(today);
    let editor = state.editor.as_mut().unwrap();
    assert_eq!(editor.id, "tenant/foo");
    assert!(!editor.match_custom);
    editor.groups[0].tiers[0].input = "2".into();
    editor.groups[0].tiers[0].output = "3".into();
    let mut duplicate = editor.clone();
    duplicate.id = "foo".into();
    assert_eq!(
        validate_draft(&duplicate, &lower, &lower).1.id,
        crate::tr!("模型 ID 已存在")
    );

    let (overrides, effective, raw_id) = state.prepare_save().expect("未定价别名须能建立默认覆盖");
    assert_eq!(raw_id, "tenant/foo");
    assert!(overrides.models[0].default_match);
    assert!(overrides.models[0].matches.is_empty());
    assert_eq!(effective.models[0].id, "foo");
    assert!(effective.models[0].normalized_matches.is_empty());
    let matcher = pricing::PriceMatcher::new(std::sync::Arc::new(effective));
    for name in ["foo", "tenant/foo"] {
        assert_eq!(matcher.find(None, name).unwrap().0.id, "foo");
    }
    assert!(matcher.find(None, "other/foo").is_none());
}

#[test]
fn saving_inherited_rules_validates_against_the_actual_lower_layer() {
    use super::save_model_change;
    use pricing::OverrideData;

    let dir = crate::logging::tests::TempDir::new();
    let path = dir.path().join(pricing::OVERRIDES_FILE);
    let mut inherited = sample_builtin_table().models.remove(1);
    inherited.id = "foo".into();
    inherited.matches = vec!["bar".into()];
    inherited.normalized_matches = inherited.matches.clone();
    let lower = PriceTable {
        models: vec![inherited.clone()],
    };
    let mut other = inherited.clone();
    other.id = "other".into();
    other.matches = vec!["foo".into()];
    other.normalized_matches.clear();
    let original = OverrideData {
        prices: PriceTable {
            models: vec![other],
        },
        links: vec![],
    };
    let initial = original.save_checked(&path, None).unwrap();

    inherited.default_match = true;
    inherited.matches.clear();
    inherited.normalized_matches.clear();
    let mut proposal = original.clone();
    proposal.set_price(inherited);
    // 默认新增 ID 与另一用户的显式规则同名时，显式规则始终获胜；
    // 实际下层加载齐全后，默认覆盖还必须继承其真实别名。
    let incomplete =
        pricing::merge_overrides(&PriceTable { models: vec![] }, &proposal.prices).unwrap();
    let matcher = pricing::PriceMatcher::new(std::sync::Arc::new(incomplete));
    assert_eq!(matcher.find(None, "foo").unwrap().0.id, "other");
    assert!(matcher.find(None, "bar").is_none());
    let merged = pricing::merge_overrides(&lower, &proposal.prices).unwrap();
    let matcher = pricing::PriceMatcher::new(std::sync::Arc::new(merged));
    assert_eq!(matcher.find(None, "foo").unwrap().0.id, "other");
    assert_eq!(matcher.find(None, "bar").unwrap().0.id, "foo");
    save_model_change(
        &path,
        Some(&initial),
        &proposal,
        "foo",
        OverrideSlotKind::Price,
        &lower,
    )
    .unwrap();
    let saved = OverrideData::load(&path).unwrap().unwrap();
    assert_eq!(saved, proposal);
}

#[test]
fn plugin_alias_priority_survives_loading_editing_restoration_and_following() {
    use super::{load_pricing_snapshot, save_model_change};
    use pricing::OverrideData;
    crate::resources::init_from_repository();
    let dir = crate::logging::tests::TempDir::new();
    let db = dir.path().join("usage.db");
    let plugin_dir = dir.path().join("plugins");
    let folder = plugin_dir.join("synthetic-prices");
    fs::create_dir_all(&folder).unwrap();
    let model = |id: &str, aliases: &[&str]| {
        serde_json::json!({
            "id": id,"name":id,"provider":"fictional","match":aliases,"currency":"USD",
            "basis":"input_only","checked":"2026-01-01","source_url":"https://example.com/prices",
            "prices":[{"from":"2026-01-01","input":"1","output":"2"}]
        })
    };
    let embedded = serde_json::json!({"models":[
        model("synthetic-cedar", &["synthetic-cedar-alias"]),
        model("synthetic-fir", &["synthetic-shared", "synthetic-fir-only"])
    ]});
    let manifest = format!(
        "[plugin]\napi_version=1\nid='synthetic-prices'\nname='Synthetic Prices'\nversion='1.0.0'\nkind='agent'\nprices_json='''{embedded}'''\n"
    );
    fs::write(folder.join("plugin.toml"), manifest).unwrap();
    let conn = store::Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE daily_rollup(plugin_id TEXT, model TEXT, status INTEGER, requests INTEGER);
        CREATE TABLE plugins(id TEXT, enabled INTEGER, approved_digest TEXT, extra_roots TEXT,
        usage_digest TEXT, dedup_digest TEXT, approved_access TEXT, last_detected INTEGER);",
    )
    .unwrap();
    let (plugins, _) =
        crate::usage::load_plugin_registry(&db, crate::resources::builtin_plugins(), &plugin_dir)
            .unwrap();
    let access = &plugins
        .iter()
        .find(|p| p.id == "synthetic-prices")
        .unwrap()
        .digests
        .as_ref()
        .unwrap()
        .access;
    conn.execute("INSERT INTO plugins(id, enabled, approved_digest, extra_roots) VALUES ('synthetic-prices', 1, ?1, '[]')", [access]).unwrap();
    let mut cedar = model("synthetic-cedar", &[]);
    cedar.as_object_mut().unwrap().remove("match");
    cedar["prices"][0]["input"] = serde_json::json!("9");
    let data = OverrideData::parse(
        &serde_json::json!({"models":[cedar,
            model("synthetic-custom", &["synthetic-shared", "synthetic-cedar"])],
            "links":[{"model":"synthetic-follow","target":"synthetic-cedar"}]
        })
        .to_string(),
    )
    .unwrap();
    let path = dir.path().join(pricing::OVERRIDES_FILE);
    let raw = data.save_checked(&path, None).unwrap();
    let mut errors = Vec::new();
    let load = |errors: &mut Vec<String>| load_pricing_snapshot(dir.path(), &db, errors).unwrap();
    let loaded = load(&mut errors);
    assert!(errors.is_empty(), "{errors:?}");
    assert!(loaded.override_error.is_none());
    let matcher = &loaded.mapping.index.as_ref().unwrap().0;
    for (name, id, input) in [
        ("synthetic-cedar", "synthetic-custom", 1_000_000),
        ("synthetic-cedar-alias", "synthetic-cedar", 9_000_000),
        ("synthetic-follow", "synthetic-cedar", 9_000_000),
        ("synthetic-shared", "synthetic-custom", 1_000_000),
        ("synthetic-fir-only", "synthetic-fir", 1_000_000),
    ] {
        let hit = matcher.resolve("", name, jiff::Timestamp::MIN).unwrap();
        assert_eq!(hit.model.id, id);
        assert_eq!(hit.model.groups[0].tiers[0].input, Some(input));
    }
    let mut state = PricingState::default();
    state.apply_loaded(loaded, date(2026, 12, 28));
    state.selection = Selection::Model("synthetic-custom".into());
    state.start_edit_selected();
    state.editor.as_mut().unwrap().groups[0].tiers[0].input = "5".into();
    let (prices, expected, id) = state.prepare_save().unwrap();
    let proposal = OverrideData {
        prices,
        links: data.links.clone(),
    };
    let next = save_model_change(
        &path,
        Some(&raw),
        &proposal,
        &id,
        OverrideSlotKind::Price,
        &state.builtin,
    )
    .unwrap();
    let loaded = load(&mut errors);
    assert_eq!(loaded.overrides, proposal.prices);
    assert_eq!(loaded.mapping.links, data.links);
    assert_eq!(loaded.effective, expected);
    state.apply_loaded(loaded, date(2026, 12, 28));
    let (prices, expected) = state.prepare_remove_override("synthetic-custom").unwrap();
    let proposal = OverrideData {
        prices,
        links: data.links.clone(),
    };
    save_model_change(
        &path,
        Some(&next),
        &proposal,
        "synthetic-custom",
        OverrideSlotKind::Price,
        &state.builtin,
    )
    .unwrap();
    let restored = load(&mut errors);
    assert_eq!(restored.effective, expected);
    assert_eq!(
        restored
            .mapping
            .index
            .unwrap()
            .0
            .find(None, "synthetic-shared")
            .unwrap()
            .0
            .id,
        "synthetic-fir"
    );
    assert!(errors.is_empty(), "{errors:?}");
}

#[test]
fn refreshed_draft_conflicts_only_with_its_own_disk_entry() {
    use super::{save_model_change, snapshot_race_tests::snapshot};
    use pricing::{ModelLink, OverrideData};

    let today = date(2026, 12, 22);
    for (same_model, mode_change) in [(true, false), (true, true), (false, false)] {
        let dir = crate::logging::tests::TempDir::new();
        let path = dir.path().join(pricing::OVERRIDES_FILE);
        let mut data = snapshot(2_000_000, today);
        let original = OverrideData {
            prices: data.overrides.clone(),
            links: vec![],
        };
        let initial = original.save_checked(&path, None).unwrap();
        data.mapping.original = Some(initial.clone());
        let mut state = PricingState::default();
        state.apply_loaded(data.clone(), today);
        state.start_edit_selected();
        state.editor.as_mut().unwrap().groups[0].tiers[0].input = "3".into();

        let mut external = original.clone();
        if mode_change {
            external.prices.models[0].default_match = true;
            external.prices.models[0].matches.clear();
        } else if same_model {
            external.prices.models[0].groups[0].tiers[0].output = Some(20_000_000);
        } else {
            external
                .prices
                .models
                .push(sample_builtin_table().models.remove(1));
            external
                .set_link(ModelLink {
                    model: "some-alias".into(),
                    target: "example-mini".into(),
                })
                .unwrap();
        }
        let latest = external.save_checked(&path, Some(&initial)).unwrap();
        if same_model {
            // 后台还未刷新时，写线程仍须从真实文件发现冲突。
            let (prices, _, id) = state.prepare_save().unwrap();
            let proposed = OverrideData {
                prices,
                links: vec![],
            };
            let error = save_model_change(
                &path,
                state.baseline.as_deref(),
                &proposed,
                &id,
                OverrideSlotKind::Price,
                &state.builtin,
            )
            .unwrap_err();
            assert_eq!(error, "价格文件已被修改");
            assert_eq!(fs::read_to_string(&path).unwrap(), latest);
        }
        data.mapping.original = Some(latest.clone());
        data.mapping.links.clone_from(&external.links);
        data.overrides.clone_from(&external.prices);
        data.effective = pricing::merge_overrides(&data.builtin, &data.overrides).unwrap();
        state.apply_loaded(data, today);
        assert_eq!(state.baseline.as_deref(), Some(initial.as_str()));
        if same_model {
            assert!(state.prepare_save().is_none());
            assert_eq!(state.save_error.as_deref(), Some("价格文件已被修改"));
            assert_eq!(state.editor.as_ref().unwrap().groups[0].tiers[0].input, "3");
            assert_eq!(fs::read_to_string(&path).unwrap(), latest);
            continue;
        }
        let (prices, _, id) = state.prepare_save().unwrap();
        let proposed = OverrideData {
            prices,
            links: state.mapping.links.clone(),
        };
        // 刷新后再发生一次无关写入，保存不能用刷新所得整表覆盖磁盘。
        external
            .set_link(ModelLink {
                model: "later-alias".into(),
                target: "example-mini".into(),
            })
            .unwrap();
        external.save_checked(&path, Some(&latest)).unwrap();
        save_model_change(
            &path,
            state.baseline.as_deref(),
            &proposed,
            &id,
            OverrideSlotKind::Price,
            &state.builtin,
        )
        .unwrap();
        let saved = OverrideData::load(path).unwrap().unwrap();
        assert_eq!(saved.links, external.links);
        assert_eq!(
            saved.prices.models.iter().find(|m| m.id == "example-mini"),
            external
                .prices
                .models
                .iter()
                .find(|m| m.id == "example-mini")
        );
        assert_eq!(
            saved
                .prices
                .models
                .iter()
                .find(|m| m.id == id)
                .unwrap()
                .groups[0]
                .tiers[0]
                .input,
            Some(3_000_000)
        );
    }
}

#[test]
fn save_reply_preserves_plugin_layer_and_cannot_close_a_later_editor() {
    use super::{BackgroundEvent, SnapshotReload, snapshot_race_tests::snapshot};
    let today = date(2026, 12, 22);
    let mut loaded = snapshot(100, today);
    let extra = sample_builtin_table().models.remove(1);
    loaded.effective.models.push(extra.clone());
    let mut state = PricingState::default();
    state.apply_loaded(loaded.clone(), today);
    state.select_model_index(1);
    let selected = Selection::Model(extra.id.clone());
    let mut reload = SnapshotReload::default();
    state.start_edit_selected();
    let old_seq = state.edit_seq;
    assert!(reload.begin_save(&mut state));
    let saved = || BackgroundEvent::Saved {
        edit_seq: old_seq,
        result: Ok(Some(extra.id.clone())),
    };
    assert!(
        reload
            .apply_event(&mut state, saved(), today)
            .unwrap()
            .reprice
    );
    assert_eq!(state.effective, loaded.effective);
    assert_eq!(state.selection, selected);

    let seq = reload.begin_load(&mut state).unwrap();
    reload
        .apply_event(
            &mut state,
            BackgroundEvent::Loaded {
                seq,
                result: Err("local".into()),
                errors: vec![],
            },
            today,
        )
        .unwrap();
    assert_eq!(state.selected_model().unwrap(), &extra);
    state.start_new_model(today);
    state.editor.as_mut().unwrap().id = "second-editor".into();
    assert_ne!(old_seq, state.edit_seq);
    assert!(reload.begin_save(&mut state));
    assert!(reload.apply_event(&mut state, saved(), today).is_none());
    assert!(state.saving);
    assert_eq!(state.editor.as_ref().unwrap().id, "second-editor");
}

#[test]
fn mapping_separates_plugin_targets_and_navigation_uses_request_time() {
    use super::model::MatcherIndex;
    let today = date(2026, 12, 22);
    let mut data = super::snapshot_race_tests::snapshot(100, today);
    data.overrides.models.clear();
    let template = data.effective.models[0].clone();
    for id in ["family-4-mini", "other-4-mini"] {
        let mut model = template.clone();
        model.id = id.into();
        model.matches = vec![model.id.clone()];
        model.normalized_matches = model.matches.clone();
        data.effective.models.push(model);
    }
    let map = |id: &str, from: Option<&str>| pricing::ModelMap {
        name: Some("raw-key".into()),
        pattern: None,
        model: id.into(),
        from: from.map(str::to_owned),
    };
    data.mapping.maps.insert(
        "p".into(),
        vec![
            map("example", None),
            map("family-4.1-mini", Some("2025-01-01")),
        ],
    );
    data.mapping
        .maps
        .insert("q".into(), vec![map("other-4.1-mini", None)]);
    let matcher = data
        .mapping
        .matcher(&data.effective, &data.overrides)
        .unwrap();
    data.unpriced = data.mapping.classify(
        &matcher,
        vec![
            ("p".into(), "raw-key".into(), 3, 0),
            ("q".into(), "raw-key".into(), 7, 2),
        ],
    );
    assert!(data.unpriced.is_empty());
    assert_eq!(
        data.mapping
            .rows
            .iter()
            .map(|r| (r.model.as_str(), r.target.as_str(), r.requests))
            .collect::<Vec<_>>(),
        [
            ("raw-key", "other-4-mini", 7),
            ("raw-key", "family-4-mini", 3)
        ]
    );
    let first = data.mapping.rows[0].key();
    let second = data.mapping.rows[1].key();
    assert_ne!(first, second);
    data.mapping.index = Some(MatcherIndex(std::sync::Arc::new(matcher)));
    let mut state = PricingState::default();
    state.apply_loaded(data, today);
    for (at, stored, expected) in [
        (
            "2024-12-31T23:59:59Z",
            None,
            Selection::Model("example".into()),
        ),
        ("2025-01-01T00:00:00Z", None, Selection::Mapped(second)),
        (
            "2025-01-01T00:00:00Z",
            Some("other-4-mini"),
            Selection::Model("other-4-mini".into()),
        ),
    ] {
        state.handle_navigation(
            PendingNavigation {
                plugin_id: "p".into(),
                at: at.parse().unwrap(),
                price_model: stored.map(str::to_owned),
                model: "raw-key".into(),
            },
            today,
        );
        assert_eq!(state.selection, expected);
        assert!(state.editor.is_none());
        if matches!(expected, Selection::Mapped(_)) {
            state.move_selection(-1);
            assert_eq!(state.selection, Selection::Mapped(first.clone()));
        }
    }
}

/// 构造同一原始名从指定价格切换到其他目标或回退至估算的真实分类输入。
fn follow_refresh_fixture(today: jiff::civil::Date) -> (LoadedPricingData, pricing::OverrideData) {
    use pricing::{ModelLink, OverrideData};

    let mut data = super::snapshot_race_tests::snapshot(100, today);
    data.overrides.models.clear();
    let template = data.effective.models[0].clone();
    for id in ["family-4-mini", "other-4-mini"] {
        let mut model = template.clone();
        model.id = id.into();
        model.matches = vec![model.id.clone()];
        model.normalized_matches = model.matches.clone();
        data.effective.models.push(model);
    }
    data.builtin = data.effective.clone();
    let overrides = OverrideData {
        prices: data.overrides.clone(),
        links: vec![
            ModelLink {
                model: "raw-key".into(),
                target: "family-4-mini".into(),
            },
            ModelLink {
                model: "unrelated-key".into(),
                target: "example".into(),
            },
        ],
    };
    data.mapping.maps.insert(
        "p".into(),
        vec![pricing::ModelMap {
            name: Some("raw-key".into()),
            pattern: None,
            model: "family-4.1-mini".into(),
            from: None,
        }],
    );
    (data, overrides)
}

fn classify_follow_refresh(
    data: &mut LoadedPricingData,
    overrides: &pricing::OverrideData,
    raw: String,
) {
    data.mapping.original = Some(raw);
    data.mapping.links.clone_from(&overrides.links);
    data.overrides.clone_from(&overrides.prices);
    let matcher = data
        .mapping
        .matcher(&data.effective, &data.overrides)
        .unwrap();
    data.unpriced = data.mapping.classify(
        &matcher,
        vec![
            ("p".into(), "raw-key".into(), 3, 0),
            ("p".into(), "unrelated-key".into(), 20, 20),
        ],
    );
    data.mapping.index = Some(super::model::MatcherIndex(std::sync::Arc::new(matcher)));
}

#[test]
fn saved_follow_target_change_reselects_same_source_when_new_snapshot_arrives() {
    use super::{BackgroundEvent, SnapshotReload, save_model_change};
    let today = date(2026, 12, 22);
    let (mut loaded, overrides) = follow_refresh_fixture(today);
    let dir = crate::logging::tests::TempDir::new();
    let path = dir.path().join(pricing::OVERRIDES_FILE);
    let initial = overrides.save_checked(&path, None).unwrap();
    classify_follow_refresh(&mut loaded, &overrides, initial);
    let mut state = PricingState::default();
    state.apply_loaded(loaded.clone(), today);
    let old_key = state
        .mapping
        .rows
        .iter()
        .find(|row| row.model == "raw-key")
        .unwrap()
        .key();
    state.selection = Selection::Mapped(old_key);
    state.start_follow();
    let index = state
        .options()
        .iter()
        .position(|m| m.id == "other-4-mini")
        .unwrap();
    state.choose_follow(index as i32, false);
    assert!(state.can_follow());
    let proposal = state
        .prepare_link("raw-key", Some("other-4-mini".into()))
        .unwrap();
    let mut reload = SnapshotReload::default();
    assert!(reload.begin_save(&mut state));
    let raw = save_model_change(
        &path,
        state.baseline.as_deref(),
        &proposal,
        "raw-key",
        OverrideSlotKind::Follow,
        &state.builtin,
    )
    .unwrap();
    let edit_seq = state.edit_seq;
    reload
        .apply_event(
            &mut state,
            BackgroundEvent::Saved {
                edit_seq,
                result: Ok(None),
            },
            today,
        )
        .unwrap();
    assert_eq!(state.selected_name(), Some("raw-key"));

    let saved = pricing::OverrideData::load(path).unwrap().unwrap();
    classify_follow_refresh(&mut loaded, &saved, raw);
    let new_key = loaded
        .mapping
        .rows
        .iter()
        .find(|row| row.model == "raw-key" && row.target == "other-4-mini" && row.following)
        .unwrap()
        .key();
    let seq = reload.begin_load(&mut state).unwrap();
    reload
        .apply_event(
            &mut state,
            BackgroundEvent::Loaded {
                seq,
                result: Ok(Box::new(loaded)),
                errors: vec![],
            },
            today,
        )
        .unwrap();
    assert_eq!(state.selection, Selection::Mapped(new_key));
    assert_eq!(state.selected_name(), Some("raw-key"));
    assert!(state.picker.is_none());
}

#[test]
fn external_follow_change_preserves_picker_and_conflicts_with_frozen_source() {
    let today = date(2026, 12, 22);
    for changed_type in [false, true] {
        let (mut loaded, mut overrides) = follow_refresh_fixture(today);
        let dir = crate::logging::tests::TempDir::new();
        let path = dir.path().join(pricing::OVERRIDES_FILE);
        let initial = overrides.save_checked(&path, None).unwrap();
        classify_follow_refresh(&mut loaded, &overrides, initial.clone());
        let mut state = PricingState::default();
        state.apply_loaded(loaded.clone(), today);
        state.selection = Selection::Mapped(
            state
                .mapping
                .rows
                .iter()
                .find(|row| row.model == "raw-key")
                .unwrap()
                .key(),
        );
        state.start_follow();
        let index = state
            .options()
            .iter()
            .position(|m| m.id == "example")
            .unwrap();
        state.choose_follow(index as i32, false);
        state.picker.as_mut().unwrap().query = "exam".into();
        assert!(state.can_follow());

        if changed_type {
            overrides.unlink("raw-key");
        } else {
            overrides
                .set_link(pricing::ModelLink {
                    model: "raw-key".into(),
                    target: "other-4-mini".into(),
                })
                .unwrap();
        }
        let latest = overrides.save_checked(&path, Some(&initial)).unwrap();
        classify_follow_refresh(&mut loaded, &overrides, latest.clone());
        let expected_key = loaded
            .mapping
            .rows
            .iter()
            .find(|row| row.model == "raw-key" && row.following != changed_type)
            .unwrap()
            .key();
        state.apply_loaded(loaded.clone(), today);
        assert_eq!(state.selection, Selection::Mapped(expected_key));
        assert_eq!(state.baseline.as_deref(), Some(initial.as_str()));
        assert_eq!(state.picker.as_ref().unwrap().query, "exam");
        assert_eq!(
            state.picker.as_ref().unwrap().target.as_deref(),
            Some("example")
        );
        assert!(state.can_follow());
        let error = state
            .prepare_link("raw-key", Some("example".into()))
            .unwrap_err();
        assert_eq!(error, "价格文件已被修改");
        state.fail_save(error);
        assert!(state.picker.is_some());
        assert_eq!(state.baseline.as_deref(), Some(initial.as_str()));
        assert_eq!(fs::read_to_string(&path).unwrap(), latest);
        if changed_type {
            // 再一次后台快照中，来源已不在当前列表，也不能销毁正在编辑的选择器。
            loaded.mapping.rows.retain(|row| row.model != "raw-key");
            state.apply_loaded(loaded, today);
            assert_eq!(state.selected_name(), Some("raw-key"));
            assert_eq!(
                state.picker.as_ref().unwrap().target.as_deref(),
                Some("example")
            );
            assert_eq!(state.baseline.as_deref(), Some(initial.as_str()));
            assert!(state.can_follow());
            assert_eq!(
                state
                    .prepare_link("raw-key", Some("example".into()))
                    .unwrap_err(),
                "价格文件已被修改"
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), latest);
        }
    }
}

#[test]
fn new_draft_with_two_peak_windows_roundtrips_with_empty_source_url() {
    let table = sample_builtin_table();
    let mut draft = EditDraft::new_for_model("custom-peak", "example", date(2026, 12, 28));
    draft.source_url = "  ".into();
    draft.groups[0].schedule = Some(EditScheduleDraft {
        original: None,
        offset: " +08:00 ".into(),
        windows: vec![
            EditPeakWindow {
                days: [true, true, true, true, true, false, false],
                start: " 09:00 ".into(),
                end: " 12:00 ".into(),
            },
            EditPeakWindow {
                days: [true, false, true, false, true, false, false],
                start: "14:00".into(),
                end: "24:00".into(),
            },
        ],
        holidays: true,
    });
    draft.groups[0].tiers[0].input = "4".into();
    draft.groups[0].tiers[0].output = "8".into();
    draft.groups[0].tiers[0].off_peak = Some([
        "2".into(),
        "4".into(),
        String::new(),
        String::new(),
        String::new(),
    ]);

    let (model, errors) = validate_draft(&draft, &table, &table);
    assert!(!errors.has_any(), "{errors:?}");
    let model = model.expect("合法峰谷草稿应生成模型");
    let sched = model.groups[0].schedule.as_ref().expect("应生成 Schedule");
    assert_eq!(sched.id, "user");
    assert_eq!(sched.utc_offset_minutes, 480);
    assert_eq!(sched.holidays.as_deref(), Some("cn"));
    assert!(sched.source_url.is_empty());
    assert_eq!(sched.checked, "2026-12-28");
    assert_eq!(
        sched.peak,
        vec![
            pricing::PeakWindow {
                days: vec![1, 2, 3, 4, 5],
                start: "09:00".into(),
                end: "12:00".into(),
            },
            pricing::PeakWindow {
                days: vec![1, 3, 5],
                start: "14:00".into(),
                end: "24:00".into(),
            },
        ]
    );

    let dir = crate::logging::tests::TempDir::new();
    let path = dir.path().join(pricing::OVERRIDES_FILE);
    let expected = PriceTable {
        models: vec![model],
    };
    save_overrides(&path, &expected).unwrap();
    let raw = fs::read_to_string(&path).unwrap();
    assert!(!raw.contains("\"source_url\""));
    assert_eq!(load_overrides(&path).unwrap(), Some(expected));
}

#[test]
fn unchanged_schedule_preserves_original_and_modified_schedule_creates_user_schedule() {
    let table = pricing::parse_price_table(
        r#"{
        "schedules":[{"id":"office","utc_offset_minutes":-330,"peak":[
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
    let sched_draft = draft.groups[0].schedule.as_ref().unwrap();
    assert_eq!(sched_draft.offset, "-05:30");
    assert!(sched_draft.holidays);

    // 未改动时段时沿用原 Schedule（含 id 与 source_url）
    let (unchanged, errors) = validate_draft(&draft, &table, &table);
    assert!(!errors.has_any(), "{errors:?}");
    let unchanged_sched = unchanged.unwrap().groups[0].schedule.clone().unwrap();
    assert_eq!(
        unchanged_sched,
        original.groups[0].schedule.clone().unwrap()
    );
    assert_eq!(unchanged_sched.id, "office");
    assert_eq!(unchanged_sched.source_url, "https://example.com/hours");

    // 改动节假日后生成新 Schedule
    draft.groups[0].schedule.as_mut().unwrap().holidays = false;
    let (changed, errors) = validate_draft(&draft, &table, &table);
    assert!(!errors.has_any(), "{errors:?}");
    let changed_sched = changed.unwrap().groups[0].schedule.clone().unwrap();
    assert_eq!(changed_sched.id, "user");
    assert_eq!(changed_sched.utc_offset_minutes, -330);
    assert!(changed_sched.holidays.is_none());
    assert_eq!(changed_sched.source_url, "https://example.com/prices");
    assert_eq!(changed_sched.checked, "2026-12-20");
}

#[test]
fn invalid_schedule_inputs_report_schedule_errors() {
    let table = sample_builtin_table();
    let make_draft = |offset: &str, days: [bool; 7], start: &str, end: &str| {
        let mut draft = EditDraft::new_for_model("bad-sched", "example", date(2026, 12, 28));
        draft.groups[0].schedule = Some(EditScheduleDraft {
            original: None,
            offset: offset.into(),
            windows: vec![EditPeakWindow {
                days,
                start: start.into(),
                end: end.into(),
            }],
            holidays: false,
        });
        draft.groups[0].tiers[0].input = "2".into();
        draft.groups[0].tiers[0].off_peak = Some([
            "1".into(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
        ]);
        draft
    };

    // 未选星期
    let (model, errs) = validate_draft(
        &make_draft("+08:00", [false; 7], "09:00", "18:00"),
        &table,
        &table,
    );
    assert!(model.is_none());
    assert!(errs.has_any());
    assert!(!errs.schedule_errors[0].is_empty());

    // 开始不早于结束
    let (model, errs) = validate_draft(
        &make_draft(
            "+08:00",
            [true, false, false, false, false, false, false],
            "18:00",
            "18:00",
        ),
        &table,
        &table,
    );
    assert!(model.is_none());
    assert!(errs.has_any());
    assert!(!errs.schedule_errors[0].is_empty());

    // 偏移 "8" 非法
    let (model, errs) = validate_draft(
        &make_draft(
            "8",
            [true, false, false, false, false, false, false],
            "09:00",
            "18:00",
        ),
        &table,
        &table,
    );
    assert!(model.is_none());
    assert!(errs.has_any());
    assert!(!errs.schedule_errors[0].is_empty());
}

#[test]
fn fast_service_tier_resolves_by_builtin_provider_and_merges_identical_pair() {
    use model::{Granularity, PricingStatus, TokenCounts, UsageRecord};
    use slint::Model;

    assert_eq!(
        EDIT_SERVICE_TIERS,
        [ServiceTier::Standard, ServiceTier::Fast]
    );
    assert_eq!(
        service_tier_label(ServiceTier::Priority),
        service_tier_label(ServiceTier::Fast)
    );
    assert_eq!(service_tier_index(ServiceTier::Standard), 0);
    assert_eq!(service_tier_index(ServiceTier::Priority), 1);
    assert_eq!(service_tier_index(ServiceTier::Fast), 1);
    assert_eq!(service_tier_index(ServiceTier::Flex), -1);
    assert_eq!(service_tier_index(ServiceTier::Batch), -1);
    assert_eq!(service_tier_from_index(1), ServiceTier::Fast);
    assert_eq!(service_tier_from_index(0), ServiceTier::Standard);
    assert_eq!(service_tier_from_index(-1), ServiceTier::Standard);

    let mut builtin = sample_builtin_table();
    let priority_model = PriceModel {
        id: "prio-model".into(),
        name: "Prio Model".into(),
        provider: "VendorPrio".into(),
        currency: Currency::Usd,
        basis: Basis::PromptTotal,
        matches: vec!["prio-model".into()],
        default_match: false,
        user_override: false,
        supplemental_matches: Vec::new(),
        normalized_matches: Vec::new(),
        source_url: "https://example.com/prio".into(),
        checked: date(2026, 12, 28),
        groups: vec![PriceGroup {
            schedule: None,
            from: date(2026, 12, 1).try_into().unwrap(),
            service_tier: ServiceTier::Priority,
            tiers: vec![PriceTier {
                off_peak: None,
                prompt_max: None,
                output_max: None,
                input: Some(2_000_000),
                output: Some(4_000_000),
                cache_read: None,
                cache_write_5m: None,
                cache_write_1h: None,
            }],
        }],
    };
    builtin.models.push(priority_model);

    let make_fast_draft = |id: &str, provider: &str| {
        let mut draft = EditDraft::new_for_model(id, provider, date(2026, 12, 28));
        assert!(!draft.groups[0].fast_auto);
        draft.groups[0].service_tier = ServiceTier::Fast;
        draft.groups[0].fast_auto = true;
        draft.groups[0].tiers[0].input = "2".into();
        draft.groups[0].tiers[0].output = "4".into();
        draft
    };

    // 1. 未知服务商新建“快速”价：保存得到 Priority 与 Fast 两组且价格相同，两种层级都能计价且金额一致
    let (saved, errs) = validate_draft(
        &make_fast_draft("relay-fast", "unknown-relay"),
        &builtin,
        &builtin,
    );
    assert!(!errs.has_any(), "{errs:?}");
    let saved = saved.unwrap();
    assert_eq!(saved.groups.len(), 2);
    assert_eq!(saved.groups[0].service_tier, ServiceTier::Fast);
    assert_eq!(saved.groups[1].service_tier, ServiceTier::Priority);
    assert_eq!(saved.groups[0].from, saved.groups[1].from);
    assert_eq!(saved.groups[0].schedule, saved.groups[1].schedule);
    assert_eq!(saved.groups[0].tiers, saved.groups[1].tiers);

    let detail = super::build_detail(&saved, ModelOrigin::Custom, &jiff::tz::TimeZone::UTC);
    assert_eq!(detail.groups.row_count(), 1);

    let matcher = pricing::PriceMatcher::new(std::sync::Arc::new(PriceTable {
        models: vec![saved.clone()],
    }));
    let make_record = |service_tier: ServiceTier| UsageRecord {
        plugin_id: "sample".into(),
        stream_id: "main".into(),
        dedup: [0; 32],
        dedup_parts: Vec::new(),
        ts: "2026-12-28T01:00:00Z".parse().unwrap(),
        model: "relay-fast".into(),
        effort: None,
        provider: Some("unknown-relay".into()),
        service_tier,
        session: None,
        session_title: None,
        cwd: None,
        subagent: false,
        granularity: Granularity::Request,
        tokens: TokenCounts {
            input: 1_000,
            cache_read: 0,
            cache_write_5m: 0,
            cache_write_1h: 0,
            output: 500,
            reasoning: 0,
        },
        reported_cost: None,
        duration_ms: None,
        first_token_ms: None,
    };
    let priced_fast = pricing::price(&make_record(ServiceTier::Fast), &matcher);
    let priced_prio = pricing::price(&make_record(ServiceTier::Priority), &matcher);
    assert_eq!(priced_fast.status, PricingStatus::Priced);
    assert_eq!(priced_prio.status, PricingStatus::Priced);
    assert!(priced_fast.cost.is_some());
    assert_eq!(priced_fast.cost, priced_prio.cost);

    // 2. 重新打开：表单合并为一组（fast_auto = true）；修改单价保存后两组同时更新；改“标准”保存后只剩 Standard
    let mut effective_with_saved = builtin.clone();
    effective_with_saved.models.push(saved.clone());

    let mut reopened = EditDraft::from_price_model(&saved);
    assert_eq!(reopened.groups.len(), 1);
    assert_eq!(reopened.groups[0].service_tier, ServiceTier::Fast);
    assert!(reopened.groups[0].fast_auto);

    reopened.groups[0].tiers[0].input = "3.5".into();
    let (updated, errs) = validate_draft(&reopened, &effective_with_saved, &builtin);
    assert!(!errs.has_any(), "{errs:?}");
    let updated = updated.unwrap();
    assert_eq!(updated.groups.len(), 2);
    assert_eq!(updated.groups[0].service_tier, ServiceTier::Fast);
    assert_eq!(updated.groups[1].service_tier, ServiceTier::Priority);
    assert_eq!(updated.groups[0].tiers[0].input, Some(3_500_000));
    assert_eq!(updated.groups[1].tiers[0].input, Some(3_500_000));

    reopened.groups[0].service_tier = ServiceTier::Standard;
    reopened.groups[0].fast_auto = false;
    let (std_only, errs) = validate_draft(&reopened, &effective_with_saved, &builtin);
    assert!(!errs.has_any(), "{errs:?}");
    let std_only = std_only.unwrap();
    assert_eq!(std_only.groups.len(), 1);
    assert_eq!(std_only.groups[0].service_tier, ServiceTier::Standard);

    // 3. 同服务商在 builtin 中只有 Priority / 只有 Fast 时各写一组；用户覆盖不影响判断
    let (saved_prio, errs) = validate_draft(
        &make_fast_draft("new-prio", "vendorprio"),
        &builtin,
        &builtin,
    );
    assert!(!errs.has_any(), "{errs:?}");
    let saved_prio = saved_prio.unwrap();
    assert_eq!(saved_prio.groups.len(), 1);
    assert_eq!(saved_prio.groups[0].service_tier, ServiceTier::Priority);

    let (saved_fast, errs) =
        validate_draft(&make_fast_draft("new-fast", "example"), &builtin, &builtin);
    assert!(!errs.has_any(), "{errs:?}");
    let saved_fast = saved_fast.unwrap();
    assert_eq!(saved_fast.groups.len(), 1);
    assert_eq!(saved_fast.groups[0].service_tier, ServiceTier::Fast);

    // 在 effective（而非 builtin）中加入用户覆盖的 Priority 条目，不影响新模型判断
    let mut effective_with_override = builtin.clone();
    effective_with_override.models.push(PriceModel {
        id: "override-only-vendor-model".into(),
        name: "Override Only".into(),
        provider: "override-vendor".into(),
        currency: Currency::Usd,
        basis: Basis::PromptTotal,
        matches: vec!["override-only-vendor-model".into()],
        default_match: false,
        user_override: false,
        supplemental_matches: Vec::new(),
        normalized_matches: Vec::new(),
        source_url: String::new(),
        checked: date(2026, 12, 28),
        groups: vec![PriceGroup {
            schedule: None,
            from: date(2026, 12, 1).try_into().unwrap(),
            service_tier: ServiceTier::Priority,
            tiers: vec![PriceTier {
                off_peak: None,
                prompt_max: None,
                output_max: None,
                input: Some(1_000_000),
                output: Some(2_000_000),
                cache_read: None,
                cache_write_5m: None,
                cache_write_1h: None,
            }],
        }],
    });
    let (saved_from_override_vendor, errs) = validate_draft(
        &make_fast_draft("another-override-model", "override-vendor"),
        &effective_with_override,
        &builtin,
    );
    assert!(!errs.has_any(), "{errs:?}");
    let saved_from_override_vendor = saved_from_override_vendor.unwrap();
    assert_eq!(saved_from_override_vendor.groups.len(), 2);
    assert_eq!(
        saved_from_override_vendor.groups[0].service_tier,
        ServiceTier::Fast
    );
    assert_eq!(
        saved_from_override_vendor.groups[1].service_tier,
        ServiceTier::Priority
    );

    // 重复判断：实际写入的每个层级都检查，重复时只报一次错误
    let mut dup = make_fast_draft("dup-both", "unknown-relay");
    let mut existing_prio = dup.groups[0].clone();
    existing_prio.service_tier = ServiceTier::Priority;
    existing_prio.fast_auto = false;
    dup.groups.push(existing_prio);
    let (invalid_dup, errs) = validate_draft(&dup, &builtin, &builtin);
    assert!(invalid_dup.is_none());
    assert_eq!(
        errs.group_errors[1],
        crate::tr!("生效时刻与服务层级组合重复")
    );

    // 4. 同一生效时刻的 Priority 与 Fast 价格不同时不合并，详情显示两张卡，原样保存
    let mut distinct = saved;
    distinct.id = "distinct-fast-prio".into();
    distinct.matches = vec!["distinct-fast-prio".into()];
    distinct.groups[1].tiers[0].input = Some(9_000_000);
    let detail_distinct =
        super::build_detail(&distinct, ModelOrigin::Custom, &jiff::tz::TimeZone::UTC);
    assert_eq!(detail_distinct.groups.row_count(), 2);

    let draft_distinct = EditDraft::from_price_model(&distinct);
    assert_eq!(draft_distinct.groups.len(), 2);
    assert!(!draft_distinct.groups[0].fast_auto);
    assert!(!draft_distinct.groups[1].fast_auto);
    assert_eq!(draft_distinct.groups[0].service_tier, ServiceTier::Fast);
    assert_eq!(draft_distinct.groups[1].service_tier, ServiceTier::Priority);
    let (resaved_distinct, errs) = validate_draft(&draft_distinct, &builtin, &builtin);
    assert!(!errs.has_any(), "{errs:?}");
    assert_eq!(resaved_distinct.unwrap().groups, distinct.groups);
}

#[test]
fn has_unsaved_edit_tracks_new_and_existing_drafts() {
    use super::{BackgroundEvent, SnapshotReload};

    let today = date(2026, 12, 28);
    let builtin = sample_builtin_table();
    let mut state = PricingState {
        builtin: builtin.clone(),
        effective: builtin.clone(),
        selection: Selection::Model(builtin.models[0].id.clone()),
        ..Default::default()
    };
    let mut reload = SnapshotReload::default();
    assert!(!state.has_unsaved_edit());

    // 新建：打开未改动不阻止；改动后阻止；改回原值不阻止；保存中阻止；取消后不阻止。
    state.start_new_model(today);
    assert!(!state.has_unsaved_edit());
    state.editor.as_mut().unwrap().id = "new-model".into();
    assert!(state.has_unsaved_edit());
    state.editor.as_mut().unwrap().id.clear();
    assert!(!state.has_unsaved_edit());
    state.saving = true;
    assert!(state.has_unsaved_edit());
    state.saving = false;
    state.cancel_edit();
    assert!(!state.has_unsaved_edit());

    // 新建：保存完成后不阻止。
    state.start_new_model(today);
    state.editor.as_mut().unwrap().id = "saved-model".into();
    assert!(state.has_unsaved_edit());
    assert!(reload.begin_save(&mut state));
    assert!(state.has_unsaved_edit());
    let edit_seq = state.edit_seq;
    reload
        .apply_event(
            &mut state,
            BackgroundEvent::Saved {
                edit_seq,
                result: Ok(Some("saved-model".into())),
            },
            today,
        )
        .unwrap();
    assert!(!state.has_unsaved_edit());

    // 编辑：打开未改动不阻止；改动价格组/档位后阻止；改回原值不阻止；取消或保存后不阻止。
    state.selection = Selection::Model(builtin.models[0].id.clone());
    state.start_edit_selected();
    assert!(!state.has_unsaved_edit());
    let original_input = state.editor.as_ref().unwrap().groups[0].tiers[0]
        .input
        .clone();
    state.editor.as_mut().unwrap().groups[0].tiers[0].input = "99".into();
    assert!(state.has_unsaved_edit());
    state.editor.as_mut().unwrap().groups[0].tiers[0].input = original_input;
    assert!(!state.has_unsaved_edit());
    state.editor.as_mut().unwrap().provider = "other-provider".into();
    assert!(state.has_unsaved_edit());
    state.cancel_edit();
    assert!(!state.has_unsaved_edit());

    state.start_edit_selected();
    state.editor.as_mut().unwrap().source_url = "https://example.com/pricing-updated".into();
    assert!(state.has_unsaved_edit());
    assert!(reload.begin_save(&mut state));
    let edit_seq = state.edit_seq;
    reload
        .apply_event(
            &mut state,
            BackgroundEvent::Saved {
                edit_seq,
                result: Ok(Some(builtin.models[0].id.clone())),
            },
            today,
        )
        .unwrap();
    assert!(!state.has_unsaved_edit());
}
