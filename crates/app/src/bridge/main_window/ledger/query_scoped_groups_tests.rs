//! 从同一库内快照检查模型汇总、强度与逐页下钻，价格表与用量均为虚构数据。

use super::super::format::{
    GroupExpandTarget, LedgerDimension, merge_and_sort_groups, summarize_model_efforts,
};
use super::*;

fn quote(id: &str, name: &str, aliases: &[&str]) -> pricing::PriceTable {
    pricing::parse_price_table(
        &serde_json::json!({"models":[{
            "id":id,"name":name,"provider":"fictional","match":aliases,
            "basis":"input_only","currency":"USD","source_url":"https://example.com/prices",
            "checked":"2026-01-01","prices":[{"from":"2025-01-01","input":"1","output":"2"}]
        }]})
        .to_string(),
    )
    .unwrap()
}

#[test]
fn model_groups_ignore_price_aliases_and_preserve_drilldown_identity() {
    let db = store::open(":memory:").unwrap();
    db.execute_batch(
        "INSERT INTO files(id,plugin_id,stream_id,path,file_key,size,mtime,offset,bad_records,inapplicable,read_at) VALUES
           (1,'first','usage','a','a',0,0,0,0,0,0),(2,'second','usage','b','b',0,0,0,0,0,0);
         INSERT INTO usage_events(id,plugin_id,file_id,dedup,ts,model,provider,effort,subagent,granularity,input,cache_read,cache_write_5m,cache_write_1h,output,reasoning,status,currency,cost) VALUES
           (1,'first',1,X'01',1704067200000,'raw-one','lab','high',0,0,10,0,0,0,0,0,0,'USD',11),
           (2,'first',1,X'02',1704067200000,'raw-two','lab','medium',0,0,20,0,0,0,0,0,0,'CNY',12),
           (3,'second',2,X'01',1704067200000,'raw-one','lab','max',0,0,70,0,0,0,0,0,1,NULL,NULL),
           (4,'first',1,X'03',1704067200000,'RAW-ONE','other','low',0,0,80,0,0,0,0,0,1,NULL,NULL),
           (5,'first',1,X'04',1704153600000,'raw-one','lab','max',0,0,90,0,0,0,0,0,1,NULL,NULL),
           (6,'first',1,X'05',1704067200000,'raw-one',NULL,NULL,0,0,1,0,0,0,0,0,1,NULL,NULL),
           (7,'first',1,X'06',1704067200000,'raw-one','',NULL,0,0,1,0,0,0,0,0,1,NULL,NULL);"
    ).unwrap();
    let prices = EffectivePricing {
        global: IndexedPrices::new(Arc::new(quote(
            "outside",
            "Other vendor",
            &["other/raw-one"],
        ))),
        scoped: BTreeMap::from([
            (
                "first".into(),
                IndexedPrices::new(Arc::new(quote(
                    "first-set",
                    "First",
                    &["raw-one", "raw-two"],
                ))),
            ),
            (
                "second".into(),
                IndexedPrices::new(Arc::new(quote("second-set", "Second", &["lab/raw-one"]))),
            ),
        ]),
        policy: PricingPolicy::default(),
    };
    let day = "2024-01-01".parse().unwrap();
    let range = store::DateRange {
        start: day,
        end: day,
    }
    .into();
    let status = LedgerStatusFilter::All;
    let rows = query_usage_groups(
        &db,
        UsageDimension::Model,
        range,
        &TimeZone::UTC,
        None,
        status,
    )
    .unwrap();
    let groups = merge_and_sort_groups(
        LedgerDimension::Model,
        rows,
        &prices,
        crate::settings::Currency::Usd,
        None,
    );
    assert_eq!(groups.len(), 2);
    let get = |name| groups.iter().find(|g| g.display_name == name).unwrap();
    let first = get("raw-one");
    assert_eq!(
        (
            first.totals.requests,
            first.totals.tokens.input,
            first.totals.cost.usd_nano,
            first.totals.cost.cny_nano
        ),
        (5, 162, 11, 0)
    );
    assert_eq!(get("raw-two").totals.cost.cny_nano, 12);
    let filter = build_detail_filter(range, &TimeZone::UTC, None, &first.target, status).unwrap();
    let page = query_ledger_page(&db, &filter, None, 2).unwrap();
    let next = query_ledger_page(&db, &filter, Some(page.next_cursor.unwrap()), 3).unwrap();
    assert_eq!(next.next_cursor, None);
    let rows: Vec<_> = page.rows.into_iter().chain(next.rows).collect();
    assert_eq!(
        rows.iter().map(|r| r.id).collect::<Vec<_>>(),
        [7, 6, 4, 3, 1]
    );
    assert_eq!(
        rows.iter().map(|r| r.tokens.input).sum::<u64>(),
        first.totals.tokens.input
    );
    assert_eq!(
        rows.iter()
            .filter_map(|r| r.priced.cost.as_ref().map(|m| m.nano))
            .sum::<i64>(),
        first.totals.cost.usd_nano
    );
    let all = build_request_filter(range, &TimeZone::UTC, None, status).unwrap();
    let efforts = store::query_model_efforts(&db, &all).unwrap();
    let GroupExpandTarget::Models(ids) = &first.target else {
        panic!("模型明细")
    };
    let (label, tip, _) = summarize_model_efforts(
        ids,
        &super::super::format::index_model_efforts(efforts),
        |_| false,
    );
    assert_eq!(label, "low +2");
    assert!(tip.contains("high") && tip.contains("max") && !tip.contains("medium"));
    let target = GroupExpandTarget::Models(vec![
        store::ModelIdentity {
            plugin_id: "first".into(),
            provider: None,
            model: "raw-one".into(),
        },
        store::ModelIdentity {
            plugin_id: "second".into(),
            provider: Some("lab".into()),
            model: "raw-one".into(),
        },
    ]);
    let exact = build_detail_filter(
        range,
        &TimeZone::UTC,
        None,
        &target,
        LedgerStatusFilter::Unpriced,
    )
    .unwrap();
    let page = query_ledger_page(&db, &exact, None, 10).unwrap();
    assert_eq!(
        page.rows.into_iter().map(|r| r.id).collect::<Vec<_>>(),
        [6, 3]
    );
}
