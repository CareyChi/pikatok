use rusqlite::{Connection, params_from_iter};

use crate::LedgerStatusFilter;
use crate::query::model_usage_rows;

fn schema(db: &Connection, end: usize) {
    for migration in &crate::MIGRATIONS[..end] {
        db.execute_batch(migration).unwrap();
    }
}

/// 独立从逐条记录重算所有主键和整数值，双向差集也会发现遗漏或残留的空桶。
fn assert_all_buckets(db: &Connection) {
    let diff: i64 = db
        .query_row(
            "WITH expected AS (
           SELECT (ts - ((ts % 3600000 + 3600000) % 3600000)),plugin_id,provider IS NOT NULL,
                  coalesce(provider,''),model,coalesce(effort,''),status<>0,coalesce(currency,''),
                  count(*),sum(input),sum(cache_read),sum(cache_write_5m),sum(cache_write_1h),
                  sum(output),sum(reasoning),sum(coalesce(cost,0)),max(ts),
                  sum(CASE WHEN duration_ms>0 THEN output ELSE 0 END),
                  sum(CASE WHEN duration_ms>0 THEN duration_ms ELSE 0 END)
           FROM usage_events GROUP BY 1,2,3,4,5,6,7,8
         ), lost AS (SELECT * FROM expected EXCEPT SELECT * FROM model_hours),
            extra AS (SELECT * FROM model_hours EXCEPT SELECT * FROM expected)
         SELECT (SELECT count(*) FROM lost) + (SELECT count(*) FROM extra)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(diff, 0);
}

#[test]
fn v16_backfill_and_writes_match_details_in_same_transaction() {
    let mut db = Connection::open_in_memory().unwrap();
    schema(&db, 15);
    db.execute_batch(
        "INSERT INTO files(id,plugin_id,stream_id,path,file_key,size,mtime,offset,bad_records,inapplicable,read_at)
         VALUES(1,'fixture','s','sample','k',0,0,0,0,0,0);
         INSERT INTO usage_events(plugin_id,file_id,dedup,ts,model,provider,effort,subagent,granularity,
           input,cache_read,cache_write_5m,cache_write_1h,output,reasoning,status,currency,cost,duration_ms)
         VALUES ('fixture',1,x'01',-1,'m',NULL,'high',0,0,7,8,4,3,8,2,0,'USD',9007199254741100,1),
                ('fixture',1,x'02',12,'m',NULL,'high',0,0,2,2,3,4,5,1,0,'USD',130,2),
                ('fixture',1,x'03',55,'m',NULL,'high',0,0,3,1,3,4,7,2,0,'USD',130,0),
                ('fixture',1,x'04',55,'m','','high',0,0,5,2,4,7,2,1,0,'CNY',140,5),
                ('fixture',1,x'05',3600000,'m','',NULL,0,0,1,1,0,2,3,1,1,NULL,NULL,NULL);"
    ).unwrap();
    db.execute_batch(crate::MIGRATIONS[15]).unwrap();
    assert_all_buckets(&db);
    let insert = "INSERT INTO usage_events(plugin_id,file_id,dedup,ts,model,provider,effort,subagent,
        granularity,input,cache_read,cache_write_5m,cache_write_1h,output,reasoning,status,currency,cost,duration_ms)
        VALUES('fixture',1,x'06',66,'m',NULL,'high',0,0,8,1,2,3,4,1,0,'USD',150,19);";
    db.execute_batch(insert).unwrap();
    assert_all_buckets(&db);
    for sql in [
        // 删最新时取同身份次新；随后移动最新行的分组、跨小时换价、改变计时字段。
        "DELETE FROM usage_events WHERE dedup=x'06'",
        "UPDATE usage_events SET effort='low',provider='',cost=19 WHERE dedup=x'03'",
        "UPDATE usage_events SET ts=3599999,status=0,currency='CNY',cost=301,duration_ms=42,
         cache_read=9,input=11,cache_write_5m=8,cache_write_1h=0,output=23,reasoning=4 WHERE dedup=x'05'",
        "UPDATE usage_events SET plugin_id='other',model='another',effort=NULL WHERE dedup=x'01'",
        "UPDATE usage_events SET currency='USD',cost=0,status=2 WHERE dedup=x'05'",
    ] {
        db.execute_batch(sql).unwrap();
        assert_all_buckets(&db);
    }
    {
        let tx = db.transaction().unwrap();
        tx.execute("DELETE FROM usage_events WHERE file_id=1", [])
            .unwrap();
        assert_all_buckets(&tx);
        tx.rollback().unwrap();
    }
    assert_all_buckets(&db);
    db.execute("DELETE FROM usage_events WHERE file_id=1", [])
        .unwrap();
    assert_all_buckets(&db);
    db.execute_batch(insert).unwrap();
    assert_all_buckets(&db);
}

#[test]
fn full_hours_never_read_detail_and_partial_edges_use_time_indexes() {
    let db = Connection::open_in_memory().unwrap();
    schema(&db, crate::MIGRATIONS.len());
    let plan = |start, end| {
        let (with, params) =
            model_usage_rows(start, end, Some("fixture"), LedgerStatusFilter::Unpriced);
        db.prepare(&format!(
            "EXPLAIN QUERY PLAN {with} SELECT provider,model,SUM(requests) FROM model_rows GROUP BY provider,model"
        )).unwrap()
        .query_map(params_from_iter(params), |row| row.get::<_, String>(3)).unwrap()
        .collect::<Result<Vec<_>, _>>().unwrap().join("\\n")
    };
    let aligned = plan(-3_600_000, 7_200_000);
    assert!(aligned.contains("SEARCH model_hours"), "{aligned}");
    assert!(!aligned.contains("usage_events"), "{aligned}");
    let mixed = plan(-1_800_000, 5_400_000);
    assert!(mixed.contains("SEARCH model_hours"), "{mixed}");
    assert_eq!(mixed.matches("SEARCH usage_events").count(), 2, "{mixed}");
    assert!(!mixed.contains("SCAN usage_events"), "{mixed}");
    let edge_only = plan(-150, 150);
    assert!(!edge_only.contains("model_hours"), "{edge_only}");
    assert_eq!(
        edge_only.matches("SEARCH usage_events").count(),
        1,
        "{edge_only}"
    );
    assert!(!plan(150, 150).contains("usage_events"));
}
