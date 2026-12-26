use super::*;
use serde_json::json;
use std::str::FromStr;

#[derive(Debug, thiserror::Error)]
enum TestError {
    #[error(transparent)]
    Decimal(#[from] DecimalError),
    #[error(transparent)]
    Dedup(#[from] DedupError),
    #[error(transparent)]
    Model(#[from] ModelError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

#[test]
fn request_timing_requires_persistable_elapsed_and_ordered_first_token() {
    let valid = |duration_ms, first_token_ms| {
        RequestTiming {
            plugin_id: "example".into(),
            dedup: [0; 32],
            duration_ms,
            first_token_ms,
        }
        .is_valid()
    };
    assert!(valid(1, None));
    assert!(valid(10, Some(0)));
    assert!(valid(i64::MAX as u64, Some(i64::MAX as u64)));
    assert!(!valid(0, None));
    assert!(!valid(10, Some(11)));
    assert!(!valid(i64::MAX as u64 + 1, None));
}

#[test]
fn stored_values_round_trip() {
    let states = [
        PricingStatus::Priced,
        PricingStatus::UnpricedModel,
        PricingStatus::UnpricedVariant,
        PricingStatus::UnpricedComponent,
        PricingStatus::TierUnmatched,
        PricingStatus::TierUnknown,
        PricingStatus::NoEffectivePrice,
    ];
    for (number, state) in (0_i64..).zip(states) {
        assert_eq!(i64::from(state), number);
        assert_eq!(PricingStatus::try_from(number).ok(), Some(state));
    }
    assert!(matches!(
        PricingStatus::try_from(-1),
        Err(ModelError::InvalidPricingStatus { value: -1 })
    ));
    assert!(matches!(
        PricingStatus::try_from(7),
        Err(ModelError::InvalidPricingStatus { value: 7 })
    ));
    for (text, tier) in [
        ("standard", ServiceTier::Standard),
        ("priority", ServiceTier::Priority),
        ("flex", ServiceTier::Flex),
        ("batch", ServiceTier::Batch),
        ("fast", ServiceTier::Fast),
    ] {
        assert_eq!(tier.as_str(), text);
        assert_eq!(text.parse::<ServiceTier>().ok(), Some(tier));
    }
    assert!(
        matches!("Standard".parse::<ServiceTier>(), Err(ModelError::InvalidServiceTier { value }) if value == "Standard")
    );
}
#[test]
fn tier_basis_counts_cache() {
    let mut record = UsageRecord {
        plugin_id: "p".into(),
        stream_id: "s".into(),
        dedup: [0; 32],
        dedup_parts: vec![],
        ts: jiff::Timestamp::UNIX_EPOCH,
        model: "m".into(),
        provider: None,
        service_tier: ServiceTier::Standard,
        session: None,
        session_title: None,
        effort: None,
        cwd: None,
        subagent: false,
        granularity: Granularity::Request,
        tokens: TokenCounts {
            input: 10,
            cache_read: 20,
            cache_write_5m: 30,
            cache_write_1h: 40,
            output: 99,
            reasoning: 1,
        },
        reported_cost: None,
        duration_ms: None,
        first_token_ms: None,
    };
    assert_eq!(record.tier_basis("input_only").ok(), Some(10));
    assert_eq!(record.tier_basis("prompt_total").ok(), Some(100));
    assert!(
        matches!(record.tier_basis("unknown"), Err(ModelError::InvalidBasis { value }) if value == "unknown")
    );
    record.tokens.input = u64::MAX;
    assert!(matches!(
        record.tier_basis("prompt_total"),
        Err(ModelError::Overflow)
    ));
}
#[test]
fn decimal_parsing_and_exact_arithmetic() -> Result<(), TestError> {
    let d = Decimal::from_str;
    assert_eq!(d("12")?, Decimal::from_integer(12)?);
    assert_eq!(d("-1.250000000")?.to_string(), "-1.25");
    assert_eq!(d("0.000000001")?.to_string(), "0.000000001");
    for value in ["", "-", ".1", "1.", "1.0000000000", "1x", "1.2.3", "+1"] {
        assert!(
            matches!(d(value), Err(DecimalError::Invalid { input }) if input == value),
            "{value}"
        );
    }
    assert_eq!(d("0.1")?.checked_add(d("0.2")?)?.to_string(), "0.3");
    assert_eq!(d("0.1")?.checked_sub(d("0.2")?)?.to_string(), "-0.1");
    assert_eq!(d("1.25")?.checked_mul(d("0.4")?)?.to_string(), "0.5");
    assert_eq!(d("0.000000001")?.checked_mul(d("0.5")?)?.to_string(), "0");
    assert_eq!(
        d("0.000000003")?.checked_mul(d("0.5")?)?.to_string(),
        "0.000000002"
    );
    assert_eq!(d("1")?.checked_div(d("8")?)?.to_string(), "0.125");
    assert_eq!(d("-1")?.checked_div(d("6")?)?.to_string(), "-0.166666667");
    assert!(matches!(
        d("1")?.checked_div(d("0")?),
        Err(DecimalError::DivisionByZero)
    ));
    assert_eq!(d("-20")?.to_integer()?, -20);
    assert!(matches!(
        d("1.1")?.to_integer(),
        Err(DecimalError::Fractional)
    ));
    assert!(matches!(
        Decimal::from_integer(i128::MAX),
        Err(DecimalError::Overflow)
    ));
    assert!(
        matches!(d("999999999999999999999999999999"), Err(DecimalError::ParseOverflow { input }) if input == "999999999999999999999999999999")
    );
    assert_eq!(serde_json::from_str::<Decimal>("1.25")?, d("1.25")?);
    assert_eq!(
        serde_json::from_str::<Decimal>("12345678901234567890.123456789")?,
        d("12345678901234567890.123456789")?
    );
    assert_eq!(serde_json::from_str::<Decimal>("1e-9")?, d("0.000000001")?);
    assert_eq!(serde_json::from_str::<Decimal>("\"-1.25\"")?, d("-1.25")?);
    assert!(serde_json::from_str::<Decimal>("1.0000000000").is_err());
    assert!(serde_json::from_str::<Decimal>("true").is_err());
    assert_eq!(serde_json::to_string(&d("1.25")?)?, "\"1.25\"");
    Ok(())
}
#[test]
fn dedup_canonical_and_missing() -> Result<(), TestError> {
    let a = dedup_key("plug", &[Some(json!("ab")), Some(json!("c"))])?;
    let expected = [
        0x51, 0x76, 0x0a, 0x39, 0x3c, 0xc5, 0x95, 0x32, 0xb8, 0x9c, 0xa0, 0x11, 0x57, 0xcb, 0xd8,
        0xec, 0xfa, 0x14, 0xa7, 0x0f, 0x0c, 0xa0, 0xf4, 0xc4, 0x28, 0xd0, 0x60, 0x59, 0x47, 0xfb,
        0x96, 0x8f,
    ];
    assert_eq!(a, expected);
    assert_eq!(
        a,
        dedup_key("plug", &[Some(json!("ab")), Some(json!("c"))])?
    );
    assert_ne!(
        a,
        dedup_key("plug", &[Some(json!("a")), Some(json!("bc"))])?
    );
    assert_ne!(
        dedup_key("plug", &[Some(json!(1))])?,
        dedup_key("plug", &[Some(json!("1"))])?
    );
    let decimal: serde_json::Value = serde_json::from_str("1.00e0")?;
    assert_eq!(
        dedup_key("plug", &[Some(decimal)])?,
        dedup_key("plug", &[Some(json!(1))])?
    );
    assert!(matches!(
        dedup_key("plug", &[None]),
        Err(DedupError::Missing { index: 0 })
    ));
    assert!(matches!(
        dedup_key("plug", &[Some(json!(1)), Some(json!(null))]),
        Err(DedupError::Missing { index: 1 })
    ));
    let huge: serde_json::Value = serde_json::from_str("1e9223372036854775808")?;
    let huge_text = huge.to_string();
    assert!(
        matches!(dedup_key("plug", &[Some(huge)]), Err(DedupError::Number { input }) if input == huge_text)
    );
    Ok(())
}
#[test]
fn money_rejects_currency_mismatch_and_overflow() -> Result<(), TestError> {
    let a = Money {
        nano: 50,
        currency: Currency::Usd,
    };
    let b = Money {
        nano: 20,
        currency: Currency::Usd,
    };
    assert_eq!(a.checked_add(b)?.nano, 70);
    assert_eq!(a.checked_sub(b)?.nano, 30);
    assert!(matches!(
        a.checked_add(Money {
            nano: 1,
            currency: Currency::Cny
        }),
        Err(ModelError::CurrencyMismatch)
    ));
    assert!(matches!(
        Money {
            nano: i64::MAX,
            currency: Currency::Usd
        }
        .checked_add(b),
        Err(ModelError::Overflow)
    ));
    assert!(matches!(
        Money {
            nano: i64::MIN,
            currency: Currency::Usd
        }
        .checked_sub(b),
        Err(ModelError::Overflow)
    ));
    Ok(())
}

#[test]
fn tokens_per_second_handles_zero_missing_and_normal_values() {
    assert_eq!(tokens_per_second(100, None), None);
    assert_eq!(tokens_per_second(100, Some(0)), None);
    assert_eq!(tokens_per_second(0, Some(1000)), None);
    assert_eq!(tokens_per_second(0, None), None);
    assert_eq!(tokens_per_second(0, Some(0)), None);
    assert_eq!(tokens_per_second(250, Some(1000)), Some(250.0));
    assert_eq!(tokens_per_second(150, Some(500)), Some(300.0));
    let rate = tokens_per_second(100, Some(4000)).unwrap();
    assert!((rate - 25.0).abs() < 1e-12);
}

#[test]
fn prompt_preview_counts_unicode_scalars_and_collapses_whitespace() {
    for (raw, expected) in [
        ("", None),
        (" \n\t　", None),
        ("  你好\r\n\t世界　🙂  ", Some("你好 世界 🙂")),
        ("abcdefghijkl  \n ", Some("abcdefghijkl")),
        ("one  two\nthree", Some("one two three")),
        (
            "甲乙丙丁戊己庚辛壬癸子丑寅",
            Some("甲乙丙丁戊己庚辛壬癸子丑寅"),
        ),
        (
            "🙂🙃🙂🙃🙂🙃🙂🙃🙂🙃🙂🙃💚",
            Some("🙂🙃🙂🙃🙂🙃🙂🙃🙂🙃🙂🙃💚"),
        ),
    ] {
        assert_eq!(prompt_preview(raw).as_deref(), expected);
    }
    for n in [59, 60, 61] {
        let input = "🙂".repeat(n);
        let expected = if n > 60 {
            format!("{}…", "🙂".repeat(60))
        } else {
            input.clone()
        };
        assert_eq!(prompt_preview(&input), Some(expected));
    }
}
