mod common;

use std::path::Path;

use app::resources::builtin_plugins;
use plugin::{BuiltinPlugin, HostInfo, PluginStatus, load_plugins};

#[test]
fn builtin_plugins_match_repository_and_load() {
    common::init_resources();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins");
    let count = std::fs::read_dir(&root)
        .unwrap()
        .map(Result::unwrap)
        .filter(|entry| entry.path().is_dir() && entry.path().join("plugin.toml").is_file())
        .count();
    assert_eq!(builtin_plugins().len(), count);

    let builtins = builtin_plugins()
        .iter()
        .map(|(directory, manifest)| BuiltinPlugin {
            directory,
            manifest,
        })
        .collect::<Vec<_>>();
    let host = HostInfo {
        api_version: 1,
        version: env!("CARGO_PKG_VERSION").parse().unwrap(),
        other_ids: Vec::new(),
    };
    let absent = std::env::temp_dir().join(format!("pikatok-builtins-{}", std::process::id()));
    let loaded = load_plugins(&builtins, &absent, &host, &[]).unwrap();
    assert_eq!(loaded.len(), count);
    // 固定值和基线用量流放在对应插件的 fixtures，不把平台名或字段写入宿主。
    let mut frozen = 0;
    for plugin in loaded {
        let old = root.join(&plugin.id).join("fixtures/dedup-07309f6.toml");
        if old.try_exists().unwrap() {
            let snapshot = std::fs::read_to_string(old).unwrap();
            let expected = snapshot
                .lines()
                .next()
                .unwrap()
                .strip_prefix("# dedup@07309f6: ")
                .unwrap();
            let previous = [BuiltinPlugin {
                directory: &plugin.id,
                manifest: &snapshot,
            }];
            let previous = load_plugins(&previous, &absent, &host, &[]).unwrap();
            for entry in [&previous[0], &plugin] {
                let actual = entry.digests.as_ref().unwrap_or_else(|| {
                    panic!("{}: {:?}", entry.id, entry.errors);
                });
                assert_eq!(actual.dedup, expected, "{}", entry.id);
            }
            frozen += 1;
        }
        let manifest = plugin
            .manifest
            .as_ref()
            .unwrap_or_else(|| panic!("{}: {:?}", plugin.id, plugin.errors));
        // 全新库还没有一次已确认的安装观测：检测型 agent 暂不采集，其余内置插件仍默认开启。
        let expected = if manifest.detect.is_some() {
            PluginStatus::Disabled
        } else {
            PluginStatus::Enabled
        };
        assert_eq!(
            plugin.status, expected,
            "{}: {:?}",
            plugin.id, plugin.errors
        );
    }
    assert_eq!(frozen, 3);
}

#[test]
fn session_group_names_and_detail_keys_are_plugin_scoped_and_localized() {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use app::bridge::main_window::ledger::{
        format::{GroupExpandTarget, LedgerDimension, merge_and_sort_groups},
        query::build_detail_filter,
    };
    use app::{i18n, settings::Currency};
    use jiff::tz::TimeZone;
    use pricing::{PriceMatcher, PriceTable};
    use store::{
        DateRange, LedgerStatusFilter, UsageDimension, query_ledger_page, query_usage_groups,
    };

    // 本测试二进制只有此例修改全局语言；每个语言的断言顺序执行，退出时还原。
    struct ResetLanguage;
    impl Drop for ResetLanguage {
        fn drop(&mut self) {
            i18n::apply(None);
        }
    }
    let _reset = ResetLanguage;
    let db = store::open(":memory:").unwrap();
    db.execute_batch(
        "INSERT INTO files(id,plugin_id,stream_id,path,file_key,size,mtime,offset,bad_records,inapplicable,read_at) VALUES
            (1,'fixture-a','usage','a.jsonl','a',0,0,0,0,0,0),
            (2,'fixture-b','usage','b.jsonl','b',0,0,0,0,0,0);
         INSERT INTO usage_events(id,plugin_id,file_id,dedup,ts,model,session,subagent,granularity,input,cache_read,cache_write_5m,cache_write_1h,output,reasoning,status) VALUES
            (1,'fixture-a',1,X'01',1704067200000,'m','root',0,0,1,0,0,0,2,0,1),
            (2,'fixture-a',1,X'02',1704067200001,'m','same',1,0,1,0,0,0,3,0,1),
            (3,'fixture-b',2,X'01',1704067200002,'m','same',0,0,1,0,0,0,4,0,1),
            (4,'fixture-b',2,X'02',1704067200003,'m',NULL,0,0,1,0,0,0,5,0,1),
            (5,'fixture-b',2,X'03',1704067200004,'m','bare',0,0,1,0,0,0,6,0,1);
         INSERT INTO session_info(plugin_id,session,title,title_ts,parent) VALUES
            ('fixture-a','root','Root name',1704067200000,NULL),
            ('fixture-a','same',NULL,NULL,'root'),
            ('fixture-b','same','Separate name',1704067200002,NULL);"
    ).unwrap();
    let english = plugin::parse_manifest(include_str!("../../../plugins/lang-en/plugin.toml"))
        .unwrap()
        .language
        .unwrap()
        .messages;
    let day = "2024-01-01".parse().unwrap();
    let range = DateRange {
        start: day,
        end: day,
    };
    let matcher = PriceMatcher::new(Arc::new(PriceTable { models: Vec::new() }));
    let status = LedgerStatusFilter::All;

    for (messages, child, unknown) in [
        (None, "Root name · 子代理", "未知会话"),
        (Some(english), "Root name · Subagent", "Unknown session"),
    ] {
        i18n::apply(messages);
        let source = query_usage_groups(
            &db,
            UsageDimension::Session,
            range,
            &TimeZone::UTC,
            None,
            status,
        )
        .unwrap();
        let rendered = merge_and_sort_groups(
            LedgerDimension::Session,
            source,
            &matcher,
            Currency::Usd,
            None,
        );
        let mut observed = BTreeMap::new();
        for group in &rendered {
            assert_eq!(group.totals.requests, 1);
            let GroupExpandTarget::Session(plugin, session) = &group.target else {
                panic!("只应返回会话组");
            };
            assert!(
                observed
                    .insert(
                        (plugin.as_deref(), session.as_deref()),
                        group.display_name.as_str()
                    )
                    .is_none()
            );
            let filter =
                build_detail_filter(range.into(), &TimeZone::UTC, None, &group.target, status)
                    .unwrap();
            let page = query_ledger_page(&db, &filter, None, 10).unwrap();
            assert_eq!(page.rows.len(), 1);
            let detail = &page.rows[0];
            assert_eq!(&detail.session, session);
            if let Some(expected) = plugin {
                assert_eq!(&detail.plugin_id, expected);
            }
            match (plugin.as_deref(), session.as_deref()) {
                (Some("fixture-a"), Some("same")) => {
                    assert!(detail.session_is_child);
                    assert_eq!(detail.session_title.as_deref(), Some("Root name"));
                }
                (Some("fixture-b"), Some("same")) => {
                    assert!(!detail.session_is_child);
                    assert_eq!(detail.session_title.as_deref(), Some("Separate name"));
                }
                _ => {}
            }
        }
        assert_eq!(observed.len(), 5);
        assert_eq!(observed[&(Some("fixture-a"), Some("root"))], "Root name");
        assert_eq!(observed[&(Some("fixture-a"), Some("same"))], child);
        assert_eq!(
            observed[&(Some("fixture-b"), Some("same"))],
            "Separate name"
        );
        assert_eq!(observed[&(Some("fixture-b"), Some("bare"))], "bare");
        assert_eq!(observed[&(None, None)], unknown);
    }
}
