//! 提供领域类型与共享数据结构。

mod decimal;
mod dedup;
mod types;

pub use decimal::{Decimal, DecimalError};
pub use dedup::{DedupError, dedup_key};
pub use types::*;
#[cfg(test)]
mod tests;
