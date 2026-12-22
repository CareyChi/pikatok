//! 价格表在线更新：校验下载内容、求与当前生效内置层的差异、保存更新文件，以及带更新文件加载内置层。

use std::path::Path;

use jiff::civil::Date;

use crate::{
    PriceError, PriceTable,
    overrides::{check_matches, load_table_optional, save_overrides},
    parse_price_table,
};

/// 更新文件名，位于应用数据目录根下。
pub const UPDATE_FILE: &str = "pricing-update.json";

/// 下载的价格表内容大小上限（pricing.md §8.1）。
pub const UPDATE_MAX_BYTES: usize = 1024 * 1024;

/// 生效的内置层：内置价格表叠加更新文件后的结果。用户覆盖应在其之上合并。
#[derive(Debug)]
pub struct BuiltinLayer {
    /// 生效的内置层。
    pub table: PriceTable,
    /// 更新文件读取、解析或合并失败时的错误；此时更新文件被忽略，`table` 为内置价格表。
    pub update_error: Option<PriceError>,
    builtin: PriceTable,
    /// 已生效的更新文件内容；无文件或文件无效时为空表。
    update: PriceTable,
}

/// 更新对生效内置层的一项改动，供界面确认。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelChange {
    /// 内置层中原先没有的模型。
    Added {
        id: String,
        name: String,
        checked: Date,
    },
    /// 核对日期更晚，整体替换原模型；`name` 取新条目的展示名称。
    Replaced {
        id: String,
        name: String,
        previous: Date,
        checked: Date,
    },
}

/// 校验通过、待确认的更新。确认后经 [`save_update`] 保存。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingUpdate {
    /// 相对当前生效内置层的改动；为空时应用更新不改变任何价格。
    pub changes: Vec<ModelChange>,
    file: PriceTable,
}

/// 加载内置层：已读取的内置价格表 `builtin` 叠加 `update_path` 指向的更新文件。
///
/// 更新文件不存在时内置层即内置价格表。读取、解析或合并失败时报告错误并忽略该文件，
/// 与用户覆盖文件的处理一致。
pub fn load_builtin_layer(builtin: &PriceTable, update_path: impl AsRef<Path>) -> BuiltinLayer {
    let builtin = builtin.clone();
    let empty = PriceTable { models: Vec::new() };
    let applied = load_table_optional(update_path).and_then(|update| {
        let update = update.unwrap_or_else(|| empty.clone());
        let table = merge_newer(&builtin, &update)?;
        Ok((table, update))
    });
    match applied {
        Ok((table, update)) => BuiltinLayer {
            table,
            update_error: None,
            builtin,
            update,
        },
        Err(error) => BuiltinLayer {
            table: builtin.clone(),
            update_error: Some(error),
            builtin,
            update: empty,
        },
    }
}

/// 保存待确认的更新为更新文件，原子替换，写入前按 §8.3 再次校验。
pub fn save_update(path: impl AsRef<Path>, pending: &PendingUpdate) -> Result<(), PriceError> {
    save_overrides(path, &pending.file)
}

impl BuiltinLayer {
    /// 校验下载到的 `prices.json` 内容，并求出相对当前生效内置层的差异。
    ///
    /// 内容超过 [`UPDATE_MAX_BYTES`]、不是 UTF-8、未通过 §8.3 校验或与内置表的 `match` 冲突时返回错误，整体不生效。
    pub fn check_update(&self, bytes: &[u8]) -> Result<PendingUpdate, PriceError> {
        let incoming = parse_update(bytes)?;
        let file = merge_newer(&self.update, &incoming)?;
        let next = merge_newer(&self.builtin, &file)?;
        Ok(PendingUpdate {
            changes: diff_models(&self.table, &next),
            file,
        })
    }
}

fn parse_update(bytes: &[u8]) -> Result<PriceTable, PriceError> {
    if bytes.len() > UPDATE_MAX_BYTES {
        return Err(PriceError::UpdateTooLarge {
            size: bytes.len(),
            limit: UPDATE_MAX_BYTES,
        });
    }
    let text = std::str::from_utf8(bytes).map_err(|source| PriceError::NotUtf8 { source })?;
    parse_price_table(text)
}

/// 按模型 `id` 合并：`newer` 中核对日期严格晚于 `base` 同 `id` 模型的整体替换，
/// `newer` 中 `base` 没有的 `id` 追加，`base` 中其余模型保留，不删除任何模型。
fn merge_newer(base: &PriceTable, newer: &PriceTable) -> Result<PriceTable, PriceError> {
    let mut models = base.models.clone();
    for model in &newer.models {
        match models.iter().position(|existing| existing.id == model.id) {
            Some(index) if model.checked > models[index].checked => models[index] = model.clone(),
            Some(_) => {}
            None => models.push(model.clone()),
        }
    }
    check_matches(&models)?;
    Ok(PriceTable { models })
}

fn diff_models(current: &PriceTable, next: &PriceTable) -> Vec<ModelChange> {
    next.models
        .iter()
        .filter_map(|model| {
            match current
                .models
                .iter()
                .find(|existing| existing.id == model.id)
            {
                None => Some(ModelChange::Added {
                    id: model.id.clone(),
                    name: model.name.clone(),
                    checked: model.checked,
                }),
                Some(existing) if existing != model => Some(ModelChange::Replaced {
                    id: model.id.clone(),
                    name: model.name.clone(),
                    previous: existing.checked,
                    checked: model.checked,
                }),
                Some(_) => None,
            }
        })
        .collect()
}
