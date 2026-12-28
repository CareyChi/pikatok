use super::*;
use crate::bridge::main_window::ledger::format::{
    build_formula_with_policy, ledger_row_to_usage_record,
};
use model::{Granularity, Priced, PricingStatus, ServiceTier, TokenCounts};
use plugin::{LoadedPlugin, PluginSource, PluginStatus};
use store::LedgerRow;

fn price_json(rate: &str) -> String {
    serde_json::json!({"models":[{
        "id":"fixture-model","name":"Fixture","provider":"fictional","match":["fixture-model"],
        "basis":"input_only","currency":"USD","source_url":"https://example.com/fixture",
        "checked":"2026-01-01","prices":[{"from":"2025-01-01","input":rate,"output":"4"}]
    }]})
    .to_string()
}

fn fixture_plugin(id: &str, metadata: &str, status: PluginStatus) -> LoadedPlugin {
    let manifest = plugin::parse_manifest(&format!(
        "[plugin]\napi_version=1\nid='{id}'\nname='Fixture'\nversion='1.0.0'\nkind='agent'\n{metadata}"
    )).unwrap();
    LoadedPlugin {
        id: id.into(),
        source: PluginSource::Builtin,
        manifest_path: Default::default(),
        status,
        manifest: Some(manifest),
        access: None,
        digests: None,
        extra_roots: vec![],
        errors: vec![],
    }
}

#[test]
fn request_formula_matches_writer_for_periods_flat_and_global_prices() {
    let global = Arc::new(pricing::parse_price_table(&price_json("2")).unwrap());
    let quoted = price_json("7");
    let hours = "[[pricing.schedule]]\nmodels=['fixture-model']\nutc_offset_minutes=0\npeak=[{days=[1],start='09:00',end='12:00'}]\noff_peak_percent=25";
    let quote = format!("prices_priority=true\nprices_json='''{quoted}'''");
    let plugins = [
        fixture_plugin("by-hour", hours, PluginStatus::Enabled),
        fixture_plugin("own-table", &quote, PluginStatus::Disabled),
        fixture_plugin(
            "unapproved",
            &format!("{quote}\n{hours}"),
            PluginStatus::NeedsApproval,
        ),
    ];
    let scoped = Arc::new(pricing::parse_price_table(&quoted).unwrap());
    let at_nine = "2026-08-17T09:00:00Z";
    let at_noon = "2026-08-17T12:00:00Z";
    for enabled in [true, false] {
        let (lower, errors) = merge_plugin_layers((*global).clone(), &plugins);
        assert!(errors.is_empty());
        let (snapshot, _) = EffectivePricing::with_plugins(Arc::new(lower), &plugins, enabled);
        let writer = pricing::make_pricer_with_policy(
            Arc::clone(&global),
            BTreeMap::from([("own-table".into(), Arc::clone(&scoped))]),
            pricing_policy(enabled, plugins[0].manifest.iter()),
        );
        for (id, ts, rate, label, amount, nano) in [
            (
                "by-hour",
                at_nine,
                "$2.00/M",
                "高峰",
                "$2.000000",
                2_000_000_000,
            ),
            if enabled {
                (
                    "by-hour",
                    at_noon,
                    "$0.50/M",
                    "空闲",
                    "$0.500000",
                    500_000_000,
                )
            } else {
                (
                    "by-hour",
                    at_noon,
                    "$2.00/M",
                    "高峰",
                    "$2.000000",
                    2_000_000_000,
                )
            },
            ("flat", at_noon, "$2.00/M", "", "$2.000000", 2_000_000_000),
            (
                "own-table",
                at_noon,
                "$2.00/M",
                "",
                "$2.000000",
                2_000_000_000,
            ),
            (
                "unapproved",
                at_noon,
                "$2.00/M",
                "",
                "$2.000000",
                2_000_000_000,
            ),
        ] {
            let mut row = LedgerRow {
                id: 1,
                plugin_id: id.into(),
                stream_id: "main".into(),
                ts: ts.parse().unwrap(),
                model: "fixture-model".into(),
                effort: None,
                provider: Some("fictional".into()),
                service_tier: ServiceTier::Standard,
                session: None,
                session_title: None,
                session_is_child: false,
                project_id: None,
                project_path: None,
                subagent: false,
                granularity: Granularity::Request,
                tokens: TokenCounts {
                    input: 1_000_000,
                    cache_read: 0,
                    cache_write_5m: 0,
                    cache_write_1h: 0,
                    output: 0,
                    reasoning: 0,
                },
                reported_cost: None,
                priced: Priced {
                    status: PricingStatus::UnpricedModel,
                    price_model: None,
                    price_from: None,
                    tier: None,
                    cost: None,
                },
                duration_ms: None,
                first_token_ms: None,
            };
            row.priced = writer(&ledger_row_to_usage_record(&row));
            assert_eq!(row.priced.cost.unwrap().nano, nano);
            let prices = snapshot.for_row(&row);
            let formula =
                build_formula_with_policy(&row, &prices.table, &prices.matcher, &snapshot.policy);
            assert_eq!(formula.lines.len(), 1);
            assert_eq!(formula.lines[0].tokens, "1,000,000");
            assert_eq!(formula.lines[0].unit_price, rate);
            assert_eq!(formula.lines[0].amount, amount);
            assert_eq!(formula.total_text, amount);
            assert_eq!(formula.tier_line.contains("高峰"), label == "高峰");
            assert_eq!(formula.tier_line.contains("空闲"), label == "空闲");
            if id == "own-table" {
                // 当前报价与数据库中的旧快照不一致时只显示原结算总额。
                row.priced.cost.as_mut().unwrap().nano = 7_000_000_000;
                let old = build_formula_with_policy(
                    &row,
                    &snapshot.global.table,
                    &snapshot.global.matcher,
                    &snapshot.policy,
                );
                assert!(old.lines.is_empty());
                assert_eq!(old.tier_line, "第 1 档");
                assert_eq!(old.total_text, "$7.000000");
            }
        }
    }
}
