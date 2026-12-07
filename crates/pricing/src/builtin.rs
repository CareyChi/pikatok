use super::{ModelValidation, PriceError, PriceTable, parse_price_file};

/// 加载并校验编译进程序的所有价格文件。
pub fn builtin_price_table() -> Result<PriceTable, PriceError> {
    // 新增内置价格文件时，在此数组追加一行。
    merge_price_files(&[
        ("anthropic.toml", include_str!("../data/anthropic.toml")),
        ("openai.toml", include_str!("../data/openai.toml")),
        ("google.toml", include_str!("../data/google.toml")),
        ("zhipu.toml", include_str!("../data/zhipu.toml")),
        ("moonshot.toml", include_str!("../data/moonshot.toml")),
        ("minimax.toml", include_str!("../data/minimax.toml")),
        ("qwen.toml", include_str!("../data/qwen.toml")),
        ("mimo.toml", include_str!("../data/mimo.toml")),
        ("xai.toml", include_str!("../data/xai.toml")),
    ])
}

fn merge_price_files(files: &[(&str, &str)]) -> Result<PriceTable, PriceError> {
    let mut models = Vec::new();
    let mut validation = ModelValidation::default();
    for &(file, text) in files {
        let table =
            parse_price_file(text, &mut validation).map_err(|source| PriceError::BuiltinFile {
                file: file.into(),
                source: Box::new(source),
            })?;
        models.extend(table.models);
    }
    Ok(PriceTable { models })
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = include_str!("../tests/fixtures/example.toml");

    #[test]
    fn merges_distinct_models() {
        let other = EXAMPLE.replace("example-model", "other-model");
        let table = merge_price_files(&[("first.toml", EXAMPLE), ("second.toml", &other)]).unwrap();
        assert_eq!(table.models.len(), 2);
        assert_eq!(table.models[0].id, "example-model");
        assert_eq!(table.models[1].id, "other-model");
    }

    #[test]
    fn rejects_duplicate_id_across_files() {
        let error =
            merge_price_files(&[("first.toml", EXAMPLE), ("second.toml", EXAMPLE)]).unwrap_err();
        assert!(error.to_string().contains("second.toml"));
        assert!(matches!(
            error,
            PriceError::BuiltinFile { source, .. }
                if matches!(*source, PriceError::DuplicateId { .. })
        ));
    }

    #[test]
    fn rejects_conflicting_match_across_files() {
        let other = EXAMPLE
            .replace("example-model", "other-model")
            .replace("match = [\"other-model\"]", "match = [\"EXAMPLE-MODEL\"]");
        let error =
            merge_price_files(&[("first.toml", EXAMPLE), ("second.toml", &other)]).unwrap_err();
        assert!(error.to_string().contains("second.toml"));
        assert!(matches!(
            error,
            PriceError::BuiltinFile { source, .. }
                if matches!(*source, PriceError::MatchConflict { .. })
        ));
    }
}
