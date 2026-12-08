use pricing::{PriceTable, parse_price_table};

/// 内置价格文件中一个厂商的全部模型。
pub fn vendor_table(provider: &str) -> PriceTable {
    let mut table = parse_price_table(include_str!("../../data/prices.json"))
        .unwrap_or_else(|error| panic!("内置价格表应加载成功：{error}"));
    table.models.retain(|model| model.provider == provider);
    assert!(!table.models.is_empty(), "内置价格表缺少 {provider} 模型");
    table
}
