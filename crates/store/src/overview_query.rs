//! 概览读数与客户端按钮行读取的结果类型（dev-ui.md U22；ui.md §4.1、§4.2）。

use std::collections::BTreeMap;

use crate::{OverviewSummary, UsageTotals};

/// 范围内的未计价请求数，按总计与客户端插件拆分。金额只含已计价请求，
/// 界面据此区分“金额为 0”与“全部未计价”。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OverviewUnpriced {
    pub total: u64,
    pub by_plugin: BTreeMap<String, u64>,
}

/// 概览一次读取的结果：所选范围与用于比较的上一个范围。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OverviewReport {
    pub summary: OverviewSummary,
    pub unpriced: OverviewUnpriced,
    pub previous: UsageTotals,
    pub previous_unpriced: u64,
}
