use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use pricing::{
    BuiltinLayer, ModelChange, PriceError, PriceMatcher, PriceModel, PriceTable, UPDATE_FILE,
    UPDATE_MAX_BYTES, builtin_price_table, load_builtin_layer, merge_overrides, parse_overrides,
    save_overrides, save_update,
};

const PRICES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/data/prices.json");

fn builtin_table() -> PriceTable {
    builtin_price_table(Path::new(PRICES)).unwrap()
}

fn load_layer(dir: &TempDir) -> BuiltinLayer {
    load_builtin_layer(&builtin_table(), dir.update_path())
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "pikatok-pricing-update-{}-{nanos}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn update_path(&self) -> PathBuf {
        self.0.join(UPDATE_FILE)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// 生成与发版拼接格式一致的下载内容：把 `edit` 作用于内置表副本后序列化为 JSON 字节。
fn download_from_builtin(edit: impl FnOnce(&mut PriceTable)) -> Vec<u8> {
    let mut table = builtin_table();
    edit(&mut table);
    let dir = TempDir::new();
    let path = dir.0.join("prices.json");
    save_overrides(&path, &table).unwrap();
    fs::read(&path).unwrap()
}

fn new_model(checked: &str, input: &str) -> String {
    format!(
        r#"{{"models": [{{
  "id": "example-new",
  "name": "Example New",
  "match": ["example-new", "example/new-*"],
  "provider": "example",
  "currency": "USD",
  "basis": "prompt_total",
  "source_url": "https://example.com/new",
  "checked": "{checked}",
  "prices": [
    {{"from": "2027-01-01", "service_tier": "standard", "input": "{input}", "output": "5.00"}}
  ]
}}]}}"#
    )
}

/// 与内置表第一个模型的某条 `match` 相同的模型，用于制造冲突。
fn conflicting_model(builtin: &PriceTable) -> String {
    let existing = &builtin.models[0].matches[0];
    format!(
        r#"{{"models": [{{
  "id": "example-conflict",
  "name": "Example Conflict",
  "match": [{existing:?}],
  "provider": "example",
  "currency": "USD",
  "basis": "prompt_total",
  "source_url": "https://example.com/conflict",
  "checked": "2027-01-01",
  "prices": [
    {{"from": "2027-01-01", "service_tier": "standard", "input": "1.00", "output": "2.00"}}
  ]
}}]}}"#
    )
}

fn find<'a>(table: &'a PriceTable, id: &str) -> &'a PriceModel {
    table.models.iter().find(|model| model.id == id).unwrap()
}

#[test]
fn oversized_download_is_rejected_and_limit_itself_is_accepted() {
    let dir = TempDir::new();
    let layer = load_layer(&dir);

    let oversized = vec![b' '; UPDATE_MAX_BYTES + 1];
    assert!(matches!(
        layer.check_update(&oversized),
        Err(PriceError::UpdateTooLarge { size, limit })
            if size == UPDATE_MAX_BYTES + 1 && limit == UPDATE_MAX_BYTES
    ));

    // 恰好等于上限的内容仍按 JSON 校验：末尾以空白补足到上限。
    let mut at_limit = download_from_builtin(|_| {});
    at_limit.resize(UPDATE_MAX_BYTES, b' ');
    let pending = layer.check_update(&at_limit).unwrap();
    assert!(pending.changes.is_empty());
}

#[test]
fn invalid_download_is_rejected_and_layer_is_unchanged() {
    let dir = TempDir::new();
    let layer = load_layer(&dir);
    let builtin = builtin_table();

    assert!(matches!(
        layer.check_update(new_model("2027-01-01", "1.0000001").as_bytes()),
        Err(PriceError::InvalidValue { field: "input", .. })
    ));
    assert!(matches!(
        layer.check_update(&[0xff_u8, 0xfe]),
        Err(PriceError::NotUtf8 { .. })
    ));
    assert!(matches!(
        layer.check_update(b"{\"models\": ["),
        Err(PriceError::Json { .. })
    ));
    assert!(matches!(
        layer.check_update(conflicting_model(&builtin).as_bytes()),
        Err(PriceError::MatchConflict { ref id, ref other_id, .. })
            if id == "example-conflict" && other_id == &builtin.models[0].id
    ));
    assert_eq!(layer.table, builtin);
}

#[test]
fn identical_download_has_no_changes() {
    let dir = TempDir::new();
    let layer = load_layer(&dir);
    let pending = layer.check_update(&download_from_builtin(|_| {})).unwrap();
    assert!(pending.changes.is_empty());
}

#[test]
fn older_checked_model_is_not_applied() {
    let dir = TempDir::new();
    let layer = load_layer(&dir);
    let download = download_from_builtin(|table| {
        let model = &mut table.models[0];
        model.checked = "2000-01-01".parse().unwrap();
        model.source_url = "https://example.com/older".into();
    });
    let pending = layer.check_update(&download).unwrap();
    assert!(pending.changes.is_empty());
}

#[test]
fn newer_model_replaces_whole_builtin_model_and_keeps_others() {
    let builtin = builtin_table();
    let id = builtin.models[0].id.clone();
    let previous = builtin.models[0].checked;
    let mut replacement = builtin.models[0].clone();
    replacement.name = "Example Renamed".into();
    replacement.checked = "2027-01-01".parse().unwrap();
    replacement.source_url = "https://example.com/newer".into();
    replacement.groups.truncate(1);

    let download = download_from_builtin(|table| table.models[0] = replacement.clone());
    let dir = TempDir::new();
    let layer = load_layer(&dir);
    let pending = layer.check_update(&download).unwrap();
    assert_eq!(
        pending.changes,
        vec![ModelChange::Replaced {
            id: id.clone(),
            name: "Example Renamed".into(),
            previous,
            checked: "2027-01-01".parse().unwrap(),
        }]
    );
    save_update(dir.update_path(), &pending).unwrap();

    let reloaded = load_layer(&dir);
    assert!(reloaded.update_error.is_none());
    assert_eq!(reloaded.table.models.len(), builtin.models.len());
    assert_eq!(find(&reloaded.table, &id), &replacement);
    let others = |table: &PriceTable| {
        table
            .models
            .iter()
            .filter(|model| model.id != id)
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(others(&reloaded.table), others(&builtin));
}

#[test]
fn new_model_is_added_and_matched_after_save() {
    let builtin = builtin_table();
    let dir = TempDir::new();
    let layer = load_layer(&dir);
    // 下载内容只含新模型：内置模型不因缺席而删除。
    let pending = layer
        .check_update(new_model("2027-01-01", "1.25").as_bytes())
        .unwrap();
    assert_eq!(
        pending.changes,
        vec![ModelChange::Added {
            id: "example-new".into(),
            name: "Example New".into(),
            checked: "2027-01-01".parse().unwrap(),
        }]
    );
    save_update(dir.update_path(), &pending).unwrap();

    let reloaded = load_layer(&dir);
    assert_eq!(reloaded.table.models.len(), builtin.models.len() + 1);
    let matcher = PriceMatcher::new(Arc::new(reloaded.table.clone()));
    for name in ["example-new", "example/new-1"] {
        assert_eq!(
            matcher.find(None, name).map(|(model, _)| model.id.as_str()),
            Some("example-new")
        );
    }
    assert!(matcher.find(Some("example"), "new-1").is_none());
}

#[test]
fn saved_update_is_kept_when_later_download_omits_it_and_reapplying_is_a_no_op() {
    let dir = TempDir::new();
    let text = new_model("2027-01-01", "1.25");
    let layer = load_layer(&dir);
    let pending = layer.check_update(text.as_bytes()).unwrap();
    save_update(dir.update_path(), &pending).unwrap();

    let layer = load_layer(&dir);
    let later = layer.check_update(&download_from_builtin(|_| {})).unwrap();
    assert!(later.changes.is_empty());
    save_update(dir.update_path(), &later).unwrap();

    let layer = load_layer(&dir);
    assert!(
        layer
            .table
            .models
            .iter()
            .any(|model| model.id == "example-new")
    );
    let again = layer.check_update(text.as_bytes()).unwrap();
    assert!(again.changes.is_empty());
}

#[test]
fn older_update_does_not_replace_newer_saved_model() {
    let dir = TempDir::new();
    let layer = load_layer(&dir);
    let pending = layer
        .check_update(new_model("2027-03-01", "1.25").as_bytes())
        .unwrap();
    save_update(dir.update_path(), &pending).unwrap();

    let layer = load_layer(&dir);
    let older = layer
        .check_update(new_model("2027-02-01", "9.00").as_bytes())
        .unwrap();
    assert!(older.changes.is_empty());
    save_update(dir.update_path(), &older).unwrap();

    let reloaded = load_layer(&dir);
    let model = find(&reloaded.table, "example-new");
    assert_eq!(model.checked, "2027-03-01".parse().unwrap());
    assert_eq!(model.groups[0].tiers[0].input, Some(1_250_000));
}

#[test]
fn corrupt_update_file_is_reported_and_ignored() {
    let builtin = builtin_table();
    let dir = TempDir::new();

    let missing = load_layer(&dir);
    assert!(missing.update_error.is_none());
    assert_eq!(missing.table, builtin);

    fs::write(dir.update_path(), "{\"models\": [").unwrap();
    let broken = load_layer(&dir);
    assert!(matches!(broken.update_error, Some(PriceError::Json { .. })));
    assert_eq!(broken.table, builtin);

    fs::write(dir.update_path(), conflicting_model(&builtin)).unwrap();
    let conflicted = load_layer(&dir);
    assert!(matches!(
        conflicted.update_error,
        Some(PriceError::MatchConflict { .. })
    ));
    assert_eq!(conflicted.table, builtin);
}

#[test]
fn user_overrides_take_precedence_over_update() {
    let dir = TempDir::new();
    let layer = load_layer(&dir);
    let pending = layer
        .check_update(new_model("2027-01-01", "1.25").as_bytes())
        .unwrap();
    save_update(dir.update_path(), &pending).unwrap();
    let layer = load_layer(&dir);

    let overrides = parse_overrides(&new_model("2026-06-01", "7.50")).unwrap();
    let effective = merge_overrides(&layer.table, &overrides).unwrap();
    let model = find(&effective, "example-new");
    assert_eq!(model.groups[0].tiers[0].input, Some(7_500_000));
    assert_eq!(effective.models.len(), layer.table.models.len());
}
