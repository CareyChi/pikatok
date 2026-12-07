use std::time::Duration;

use jiff::{Timestamp, tz::TimeZone};
use model::{Priced, PricingStatus, Profile, SwitchLogEntry, WriteRequest};
use serde_json::json;

use crate::{
    ChangeSignal, WriterHandle, open, open_read_only, query_latest_switch,
    query_profile_attribution, query_profiles, spawn_writer,
};

use super::TestDir;

const TARGETS: [(&str, &str); 2] = [("target-a", "plugin-a"), ("target-b", "plugin-b")];

fn writer(dir: &TestDir) -> WriterHandle {
    let pricer = std::sync::Arc::new(|_: &model::UsageRecord| Priced {
        status: PricingStatus::UnpricedModel,
        price_model: None,
        price_from: None,
        tier: None,
        cost: None,
    });
    let writer = spawn_writer(open(dir.db()).unwrap(), pricer, TimeZone::UTC).unwrap();
    assert_eq!(wait(&writer), ChangeSignal::RollupRebuilt);
    writer
}

fn wait(writer: &WriterHandle) -> ChangeSignal {
    writer.signals.recv_timeout(Duration::from_secs(5)).unwrap()
}

fn send(writer: &WriterHandle, request: WriteRequest) -> ChangeSignal {
    writer.sender.send(request).unwrap();
    wait(writer)
}

fn profile(target: &str, name: &str, sort: i32) -> Profile {
    Profile {
        id: 0,
        target: target.into(),
        name: name.into(),
        base_url: Some("https://example.com/v1".into()),
        secret_ref: Some("example-secret-entry".into()),
        models: json!({"default": "example-model"}),
        extra: json!({"EXAMPLE_FLAG": "1"}),
        multiplier_ppm: 600_000,
        sort,
    }
}

fn save(writer: &WriterHandle, profile: Profile) -> i64 {
    match send(writer, WriteRequest::ProfileSave(profile)) {
        ChangeSignal::ProfileChanged { id } => id,
        other => panic!("意外的信号 {other:?}"),
    }
}

fn at(millisecond: i64) -> Timestamp {
    Timestamp::from_millisecond(millisecond).unwrap()
}

fn entry(target: &str, profile_id: Option<i64>, ts: i64) -> SwitchLogEntry {
    SwitchLogEntry {
        target: target.into(),
        profile_id,
        ts: at(ts),
        hash_before: format!("before-{ts}"),
        hash_after: format!("after-{ts}"),
        written_keys: vec!["env.EXAMPLE_FLAG".into(), format!("key-{ts}")],
    }
}

fn log(writer: &WriterHandle, entry: SwitchLogEntry) {
    let target = entry.target.clone();
    assert_eq!(
        send(writer, WriteRequest::SwitchLog(entry)),
        ChangeSignal::SwitchLogged { target }
    );
}

#[test]
fn profiles_are_created_updated_sorted_and_deleted_without_reusing_ids() {
    let dir = TestDir::new();
    let writer = writer(&dir);
    let first = save(&writer, profile("target-a", "示例一", 0));
    let official = Profile {
        base_url: None,
        secret_ref: None,
        models: json!({}),
        extra: json!({}),
        multiplier_ppm: 1_000_000,
        ..profile("target-a", "官方登录", 1)
    };
    let second = save(&writer, official.clone());
    let reader = open_read_only(dir.db()).unwrap();
    assert_eq!(
        query_profiles(&reader).unwrap(),
        [
            Profile {
                id: first,
                ..profile("target-a", "示例一", 0)
            },
            Profile {
                id: second,
                ..official
            }
        ]
    );

    let renamed = Profile {
        id: first,
        ..profile("target-a", "改名", 2)
    };
    assert_eq!(save(&writer, renamed.clone()), first);
    let listed = query_profiles(&reader).unwrap();
    assert_eq!(listed[0].id, second);
    assert_eq!(listed[1], renamed);

    assert_eq!(
        send(&writer, WriteRequest::ProfileDelete { id: second }),
        ChangeSignal::ProfileChanged { id: second }
    );
    assert!(save(&writer, profile("target-a", "示例三", 3)) > second);
    writer.join().unwrap();
}

#[test]
fn updating_a_profile_cannot_move_it_to_another_target() {
    let dir = TestDir::new();
    let writer = writer(&dir);
    let id = save(&writer, profile("target-a", "示例", 0));
    writer
        .sender
        .send(WriteRequest::ProfileSave(Profile {
            id,
            ..profile("target-b", "示例", 0)
        }))
        .unwrap();
    assert!(writer.join().is_err());
    let reader = open_read_only(dir.db()).unwrap();
    assert_eq!(query_profiles(&reader).unwrap()[0].target, "target-a");
}

#[test]
fn latest_switch_is_the_last_appended_entry_of_the_target() {
    let dir = TestDir::new();
    let writer = writer(&dir);
    log(&writer, entry("target-a", Some(1), 2_000));
    // 时钟回拨后追加的记录仍是最近一次。
    log(&writer, entry("target-a", None, 1_000));
    log(&writer, entry("target-b", Some(2), 3_000));
    let reader = open_read_only(dir.db()).unwrap();
    assert_eq!(
        query_latest_switch(&reader, "target-a").unwrap(),
        Some(entry("target-a", None, 1_000))
    );
    assert_eq!(
        query_latest_switch(&reader, "target-b").unwrap(),
        Some(entry("target-b", Some(2), 3_000))
    );
    assert_eq!(query_latest_switch(&reader, "target-c").unwrap(), None);
    writer.join().unwrap();
}

#[test]
fn requests_are_attributed_by_time_and_target() {
    let dir = TestDir::new();
    let writer = writer(&dir);
    let first = save(&writer, profile("target-a", "示例一", 0));
    let second = save(&writer, profile("target-a", "示例二", 1));
    let other = save(&writer, profile("target-b", "另一目标", 0));
    log(&writer, entry("target-a", Some(first), 1_000));
    log(&writer, entry("target-b", Some(other), 1_500));
    log(&writer, entry("target-a", Some(second), 2_000));
    log(&writer, entry("target-a", None, 3_000));
    // 同一毫秒内先记外部修改、再记切换时，以后写入的为准。
    log(&writer, entry("target-a", None, 4_000));
    log(&writer, entry("target-a", Some(first), 4_000));

    let reader = open_read_only(dir.db()).unwrap();
    let attribution = query_profile_attribution(&reader, &TARGETS).unwrap();
    let id = |plugin: &str, ts: i64| attribution.profile_at(plugin, at(ts)).map(|p| p.id);
    assert_eq!(id("plugin-a", 999), None);
    assert_eq!(id("plugin-a", 1_000), Some(first));
    assert_eq!(id("plugin-a", 1_999), Some(first));
    assert_eq!(id("plugin-a", 2_000), Some(second));
    assert_eq!(id("plugin-a", 2_999), Some(second));
    assert_eq!(id("plugin-a", 3_000), None);
    assert_eq!(id("plugin-a", 3_999), None);
    assert_eq!(id("plugin-a", 4_000), Some(first));
    assert_eq!(id("plugin-b", 1_499), None);
    assert_eq!(id("plugin-b", 9_000), Some(other));
    assert_eq!(id("plugin-c", 9_000), None);

    send(&writer, WriteRequest::ProfileDelete { id: second });
    let attribution = query_profile_attribution(&reader, &TARGETS).unwrap();
    assert_eq!(attribution.profile_at("plugin-a", at(2_000)), None);
    assert_eq!(
        attribution
            .profile_at("plugin-a", at(1_000))
            .map(|p| p.multiplier_ppm),
        Some(600_000)
    );
    writer.join().unwrap();
}
