use std::path::Path;

use super::{PriceError, PriceTable, load_override};

/// 读取并校验内置价格文件。
pub fn builtin_price_table(path: &Path) -> Result<PriceTable, PriceError> {
    load_override(path).map_err(|source| PriceError::BuiltinFile {
        file: path.display().to_string(),
        source: Box::new(source),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_given_file() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/example.json");
        let table = builtin_price_table(&path).unwrap();
        assert_eq!(table.models[0].id, "example-model");
    }

    #[test]
    fn missing_file_reports_its_path() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/absent.json");
        let error = builtin_price_table(&path).unwrap_err();
        assert!(error.to_string().contains("absent.json"));
        assert!(matches!(
            error,
            PriceError::BuiltinFile { source, .. } if matches!(*source, PriceError::Io { .. })
        ));
    }

    #[test]
    fn invalid_file_reports_its_path() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let error = builtin_price_table(&path).unwrap_err();
        assert!(error.to_string().contains("Cargo.toml"));
        assert!(matches!(
            error,
            PriceError::BuiltinFile { source, .. } if matches!(*source, PriceError::Json { .. })
        ));
    }
}
