use std::{collections::BTreeMap, path::Path};

use plugin::{
    Condition, DeltaState, EvalError, Expr, FieldType, FileInfo, Position, Scope, Value,
    eval_condition, eval_expr, eval_field,
};
use serde_json::{Value as Json, json};

fn expr(text: &str) -> Expr {
    toml::from_str(text).unwrap()
}

fn eval(text: &str, scope: &Scope<'_>) -> Result<Option<Value>, EvalError> {
    eval_expr(&expr(text), scope, &mut DeltaState::default())
}

fn string(text: &str) -> Option<Value> {
    Some(Value::String(text.to_owned()))
}

fn integer(value: i128) -> Option<Value> {
    Some(Value::Integer(value))
}

fn decimal(text: &str) -> Option<Value> {
    Some(Value::Decimal(text.parse().unwrap()))
}

#[test]
fn find_conditionally_omits_only_on_exact_raw_numeric_equality() {
    let selector = r#"
find = { path = "/rows" }
where = [{ path = "/kind", eq = "short" }]
value = "/reset"
unless = { item = "/remaining", eq = 1 }
"#;
    for (remaining, omitted) in [
        ("1", true),
        ("1.000000000000", true),
        ("1e0", true),
        ("0.999999999999", false),
        (r#""1""#, false),
        ("null", false),
    ] {
        let record = serde_json::from_str(&format!(
            r#"{{"rows":[{{"kind":"other","remaining":1,"reset":"wrong"}},{{"kind":"short","remaining":{remaining},"reset":"known"}}]}}"#
        )).unwrap();
        let scope = Scope {
            record: &record,
            ..Scope::default()
        };
        assert_eq!(
            eval(selector, &scope).unwrap(),
            if omitted { None } else { string("known") },
            "{remaining}"
        );
    }
}

#[test]
fn sources_follow_their_own_scopes() {
    let record = json!({"x": 7, "a/b": {"~": true}});
    let item = json!({"x": 8});
    let context = BTreeMap::from([("kind".into(), json!("saved"))]);
    let inputs = BTreeMap::from([("account".into(), json!("demo"))]);
    let responses = BTreeMap::from([("usage".into(), json!({"x": 9}))]);
    let path = Path::new("root").join("logs").join("session.json");
    let relative = Path::new("logs").join("session.json");
    let scope = Scope {
        record: &record,
        item: Some(&item),
        key: Some("entry"),
        file: Some(FileInfo {
            path: &path,
            relative: &relative,
        }),
        context: Some(&context),
        inputs: Some(&inputs),
        responses: Some(&responses),
        ..Scope::default()
    };
    for (text, expected) in [
        (r#"path = "/x""#, integer(7)),
        (r#"path = "/a~1b/~0""#, Some(Value::Boolean(true))),
        (
            r#"response = "usage"
path = "/x""#,
            integer(9),
        ),
        (r#"item = "/x""#, integer(8)),
        (r#"item = """#, Some(Value::Json(item.clone()))),
        ("key = true", string("entry")),
        (r#"ctx = "kind""#, string("saved")),
        (r#"input = "account""#, string("demo")),
        (r#"file = "stem""#, string("session")),
        (r#"file = "name""#, string("session.json")),
        (r#"file = "path""#, string(path.to_str().unwrap())),
        (
            r#"file = "parent""#,
            string(path.parent().unwrap().to_str().unwrap()),
        ),
        (r#"file = "rel""#, string("logs/session.json")),
        (r#"const = "text""#, string("text")),
        (
            r#"response = "missing"
path = "/x""#,
            None,
        ),
        (r#"ctx = "unknown""#, None),
        (r#"input = "unknown""#, None),
        (r#"item = "/unknown""#, None),
    ] {
        assert_eq!(eval(text, &scope).unwrap(), expected, "{text}");
    }
    let array = Scope {
        key: None,
        item: Some(&record["x"]),
        ..scope
    };
    assert_eq!(eval("key = true", &array).unwrap(), None);
    assert_eq!(eval(r#"item = """#, &array).unwrap(), integer(7));
}

#[test]
fn selection_and_arithmetic_distinguish_missing_from_errors() {
    let record = json!({"null": null, "name": "sample-123", "rows": [
        {"kind": "b", "amount": 2}, {"kind": "a", "amount": 4}, {"kind": "a", "amount": 9}
    ]});
    let scope = Scope {
        record: &record,
        ..Scope::default()
    };
    for (text, expected) in [
        (
            r#"path = "/absent"
default = 6"#,
            integer(6),
        ),
        (
            r#"path = "/null"
default = 6"#,
            integer(6),
        ),
        (r#"path = "/null""#, None),
        (
            r#"first = [{path="/absent"}, {path="/null"}, {const=2}, {const=5}]"#,
            integer(2),
        ),
        (
            r#"max = [{path="/null"}, {const=2}, {const=5}]"#,
            integer(5),
        ),
        (r#"max = [{path="/null"}, {path="/absent"}]"#, None),
        (
            r#"sum = [{const=2}, {path="/null", default=5}]"#,
            integer(7),
        ),
        (r#"sum = [{const=2}, {path="/absent"}]"#, None),
        (r#"sub = [{const=9}, {const=2}]"#, integer(7)),
        (r#"sub = [{const=2}, {path="/null"}]"#, None),
        (
            r#"mul = [{const=2}, {const="0.000000001", as="decimal"}]"#,
            decimal("0.000000002"),
        ),
        (
            r#"mul = [{const="0.000000001", as="decimal"}, {const="0.5", as="decimal"}]"#,
            decimal("0"),
        ),
        (r#"div = [{const=3}, {const=2}]"#, decimal("1.5")),
        (r#"div = [{const=3}, {path="/absent"}]"#, None),
        (
            r#"find = {path="/rows"}
where = [{path="/kind", in=["a"]}, {path="/amount", ge=4}]
value = "/amount""#,
            integer(4),
        ),
        (
            r#"find = {path="/rows"}
where = [{path="/kind", eq="c"}]
value = "/amount""#,
            None,
        ),
        (
            r#"map = {const="a"}
table = {a="mapped"}"#,
            string("mapped"),
        ),
        (
            r#"map = {const="b"}
table = {a="mapped"}
default = "other""#,
            string("other"),
        ),
        (r#"concat = [{const="v"}, {const=3}]"#, string("v3")),
        (
            r#"regex = {path="/name"}
pattern = "sample-([0-9]+)"
group = 1"#,
            string("123"),
        ),
        (
            r#"regex = {path="/name"}
pattern = "other-([0-9]+)"
group = 1"#,
            None,
        ),
    ] {
        assert_eq!(eval(text, &scope).unwrap(), expected, "{text}");
    }
    assert!(matches!(
        eval("div = [{const=1}, {const=0}]\ndefault=5", &scope),
        Err(EvalError::DivisionByZero)
    ));
    for text in [
        r#"max = [{path="/name"}, {const=3}]"#,
        r#"sum = [{path="/name"}, {const=3}]"#,
        r#"sub = [{path="/name"}, {const=3}]"#,
        r#"mul = [{path="/name"}, {const=3}]"#,
        r#"div = [{path="/name"}, {const=3}]"#,
    ] {
        assert!(
            matches!(eval(text, &scope), Err(EvalError::Decimal(_))),
            "{text}"
        );
    }
    for text in [
        r#"concat = [{const=true}]"#,
        "find = {path='/name'}\nwhere=[]\nvalue=''",
        "regex = {const=1}\npattern='.'\ngroup=0",
    ] {
        assert!(
            matches!(eval(text, &scope), Err(EvalError::Type(_))),
            "{text}"
        );
    }
}

#[test]
fn fields_enforce_types_without_losing_json_precision() {
    let record: Json = serde_json::from_str(
        r#"{"integer":9007199254740993,"decimal":9007199254740993.000000001,"scientific":1e-9,"integral":2.0,"extra_zeroes":9007199254740993.0000000000,"text":"3","fraction":"3.1","null":null}"#,
    ).unwrap();
    let scope = Scope {
        record: &record,
        ..Scope::default()
    };
    assert_eq!(
        eval("path='/integer'", &scope).unwrap(),
        integer(9_007_199_254_740_993)
    );
    assert_eq!(
        eval("path='/decimal'", &scope).unwrap(),
        decimal("9007199254740993.000000001")
    );
    assert_eq!(
        eval("path='/scientific'", &scope).unwrap(),
        decimal("0.000000001")
    );
    assert_eq!(
        eval("path='/integral'\nas='int'", &scope).unwrap(),
        integer(2)
    );
    assert_eq!(
        eval("path='/extra_zeroes'\nas='int'", &scope).unwrap(),
        integer(9_007_199_254_740_993)
    );
    assert_eq!(eval("path='/text'\nas='int'", &scope).unwrap(), integer(3));
    assert_eq!(
        eval("path='/text'\nas='string'", &scope).unwrap(),
        string("3")
    );
    assert!(matches!(
        eval("path='/fraction'\nas='int'\ndefault=6", &scope),
        Err(EvalError::IntegerConversion)
    ));
    assert!(matches!(
        eval("const='0.0000000001'\nas='decimal'", &scope),
        Err(EvalError::Decimal(_))
    ));
    let field = |text, kind, required| {
        eval_field(
            &expr(text),
            &scope,
            &mut DeltaState::default(),
            kind,
            required,
        )
    };
    assert_eq!(
        field("path='/text'", FieldType::Decimal, true).unwrap(),
        decimal("3")
    );
    assert_eq!(
        field("path='/null'", FieldType::Integer, false).unwrap(),
        None
    );
    assert!(matches!(
        field("path='/null'", FieldType::Integer, true),
        Err(EvalError::Missing)
    ));
    for text in ["path='/text'", "path='/integral'"] {
        assert!(matches!(
            field(text, FieldType::Integer, false),
            Err(EvalError::Type(_))
        ));
    }
    assert!(matches!(
        field("path='/integer'", FieldType::String, true),
        Err(EvalError::Type(_))
    ));
    assert!(matches!(
        field(
            "sub=[{const=1},{const=2}]",
            FieldType::NonNegativeInteger,
            true
        ),
        Err(EvalError::Negative)
    ));
}

#[test]
fn time_parses_each_format_and_rejects_invalid_values() {
    let scope = Scope::default();
    for text in [
        "const='1970-01-01T01:00:01Z'\ntime='rfc3339'",
        "const=3601\ntime='unix_s'",
        "const=3601000\ntime='unix_ms'",
    ] {
        assert_eq!(
            eval(text, &scope).unwrap(),
            Some(Value::Time("1970-01-01T01:00:01Z".parse().unwrap()))
        );
    }
    for text in [
        "const='yesterday'\ntime='rfc3339'",
        "const=9223372036854775807\ntime='unix_s'",
        "const=9223372036854775807\ntime='unix_ms'",
    ] {
        assert!(matches!(eval(text, &scope), Err(EvalError::Time(_))));
    }
}

#[test]
fn conditions_compare_types_and_use_each_element_for_paths() {
    let record: Json = serde_json::from_str(
        r#"{"x":9007199254740993.000000001,"text":"9007199254740993","null":null,"name":"item-1"}"#,
    )
    .unwrap();
    let context = BTreeMap::from([("kind".into(), json!("saved"))]);
    let scope = Scope {
        record: &record,
        context: Some(&context),
        ..Scope::default()
    };
    for (text, expected) in [
        ("path='/name'\neq='item-1'", true),
        ("path='/text'\neq=9007199254740993", false),
        ("path='/x'\neq=9007199254740993", false),
        ("path='/missing'\nne='demo'", true),
        ("path='/name'\nin=['demo','item-1']", true),
        ("path='/null'\nexists=false", true),
        ("path='/null'\nexists=true", false),
        ("path='/x'\nexists=true", true),
        ("path='/name'\nmatches='^item-[0-9]+$'", true),
        ("path='/x'\nmatches='.*'", false),
        ("path='/x'\ngt=9007199254740993", true),
        ("path='/x'\nge=9007199254740993", true),
        ("path='/x'\nlt=9007199254740994", true),
        ("path='/x'\nle=9007199254740993", false),
        ("ctx='kind'\neq='saved'", true),
        (
            "any=[{path='/missing',exists=true},{not={ctx='kind',eq='other'}}]",
            true,
        ),
        ("not={path='/name',eq='item-1'}", false),
    ] {
        let cond: Condition = toml::from_str(text).unwrap();
        assert_eq!(eval_condition(&cond, &scope).unwrap(), expected, "{text}");
    }
    for operator in ["gt", "ge", "lt", "le"] {
        for path in ["/missing", "/text", "/null"] {
            let cond = toml::from_str(&format!("path='{path}'\n{operator}=1")).unwrap();
            assert!(!eval_condition(&cond, &scope).unwrap(), "{path} {operator}");
        }
    }
    let item = json!({"name":"inner"});
    let scope = Scope {
        item: Some(&item),
        ..scope
    };
    let cond = toml::from_str("path='/name'\neq='inner'").unwrap();
    assert!(eval_condition(&cond, &scope).unwrap());
}

#[test]
fn delta_uses_independent_slots_and_persists_only_baselines() {
    let net = expr("sub=[{delta={path='/total'}},{delta={path='/cached'}}]");
    let cached = expr("delta={path='/cached'}");
    let first = expr("first=[{path='/direct'},{delta={path='/total'}}]");
    let mut state = DeltaState::default();
    let records = [
        (
            json!({"total":10,"cached":4,"direct":8}),
            [integer(6), integer(4), integer(8)],
        ),
        (
            json!({"total":20,"cached":7}),
            [integer(7), integer(3), integer(10)],
        ),
        (
            json!({"total":5,"cached":1}),
            [integer(4), integer(1), integer(5)],
        ),
        (json!({"total":null}), [None, None, None]),
        (
            json!({"total":8,"cached":2}),
            [integer(2), integer(1), integer(3)],
        ),
    ];
    for (index, (record, expected)) in records.iter().enumerate() {
        state.begin_record();
        for ((field, expr), expected) in [("net", &net), ("cached", &cached), ("first", &first)]
            .into_iter()
            .zip(expected)
        {
            let position = Position {
                stream: "events",
                rule: 0,
                field,
            };
            let scope = Scope {
                record,
                position: Some(position),
                ..Scope::default()
            };
            assert_eq!(&eval_expr(expr, &scope, &mut state).unwrap(), expected);
            assert_eq!(&eval_expr(expr, &scope, &mut state).unwrap(), expected);
        }
        if index == 0 {
            state = serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        }
    }
    let item = json!({"cached":20});
    let scope = Scope {
        record: &item,
        item: Some(&item),
        ..Scope::default()
    };
    assert!(matches!(
        eval_expr(&cached, &scope, &mut state),
        Err(EvalError::DeltaInEach)
    ));
}

#[test]
fn concat_and_string_conversion_preserve_exact_number_text() {
    let record: Json = serde_json::from_str(
        r#"{"big":9007199254740993,"fraction":9007199254740993.0000000001200,"exponent":-1.2300e-3,"zero":-0.00,"text":"001.0","null":null,"bool":false,"array":[],"object":{}}"#,
    )
    .unwrap();
    let scope = Scope {
        record: &record,
        ..Scope::default()
    };
    for (path, expected) in [
        ("big", "9007199254740993"),
        ("fraction", "9007199254740993.00000000012"),
        ("exponent", "-0.00123"),
        ("zero", "0"),
        ("text", "001.0"),
    ] {
        assert_eq!(
            eval(&format!("path='/{path}'\nas='string'"), &scope).unwrap(),
            string(expected)
        );
    }
    for path in ["bool", "array", "object", "null"] {
        assert!(matches!(
            eval(&format!("path='/{path}'\nas='string'"), &scope),
            Err(EvalError::Type(_))
        ));
    }
    assert_eq!(eval("path='/missing'\nas='string'", &scope).unwrap(), None);
    assert_eq!(
        eval("path='/null'\nas='string'\ndefault=7", &scope).unwrap(),
        string("7")
    );
    assert_eq!(
        eval("concat=[{const='v'},{path='/exponent'}]", &scope).unwrap(),
        string("v-0.00123")
    );
    for path in ["missing", "null"] {
        let concat = format!("concat=[{{const='v'}},{{path='/{path}'}}]");
        assert_eq!(eval(&concat, &scope).unwrap(), None);
        assert_eq!(
            eval(&format!("{concat}\ndefault='fallback'"), &scope).unwrap(),
            string("fallback")
        );
    }
}

#[test]
fn regex_distinguishes_unmatched_and_invalid_groups() {
    let scope = Scope::default();
    assert_eq!(
        eval("regex={const='abc-123'}\npattern='abc-([0-9]+)'", &scope).unwrap(),
        string("abc-123")
    );
    assert_eq!(
        eval("regex={const='b'}\npattern='(a)?b'\ngroup=1", &scope).unwrap(),
        None
    );
    for input in ["const='b'", "const='c'", "path='/missing'"] {
        let text = format!("regex={{{input}}}\npattern='(a)?b'\ngroup=2");
        assert!(matches!(
            eval(&text, &scope),
            Err(EvalError::RegexGroupOutOfRange(2))
        ));
    }
}

#[test]
fn empty_operands_and_conflicting_conversions_are_errors() {
    let scope = Scope::default();
    for (op, expected) in [
        ("first", integer(1)),
        ("max", integer(1)),
        ("sum", integer(1)),
        ("concat", string("1")),
    ] {
        assert_eq!(
            eval(&format!("{op}=[{{const=1}}]"), &scope).unwrap(),
            expected
        );
        assert!(matches!(
            eval(&format!("{op}=[]"), &scope),
            Err(EvalError::EmptyOperands(name)) if name == op
        ));
    }
    assert_eq!(eval("const=1\nas='string'", &scope).unwrap(), string("1"));
    for base in ["const=1", "path='/missing'"] {
        assert!(matches!(
            eval(&format!("{base}\nas='int'\ntime='unix_s'"), &scope),
            Err(EvalError::ConflictingConversions)
        ));
    }
}

#[test]
fn decimal_operands_use_strings_and_reject_float_constants() {
    let scope = Scope::default();
    for (op, expected) in [
        ("max", "0.3"),
        ("sum", "0.5"),
        ("sub", "0.1"),
        ("mul", "0.06"),
        ("div", "1.5"),
    ] {
        assert_eq!(
            eval(&format!("{op}=[{{const='0.3'}},{{const='0.2'}}]"), &scope).unwrap(),
            decimal(expected)
        );
        assert!(matches!(
            eval(
                &format!("{op}=[{{const='0.0000000001'}},{{const=1}}]"),
                &scope
            ),
            Err(EvalError::Decimal(_))
        ));
    }
    for (text, expected) in [
        ("const='0.125'", string("0.125")),
        ("path='/missing'\ndefault='0.125'", string("0.125")),
        ("map={const='a'}\ntable={a='0.125'}", string("0.125")),
    ] {
        assert_eq!(eval(text, &scope).unwrap(), expected);
        assert!(matches!(
            eval(&text.replace("'0.125'", "0.125"), &scope),
            Err(EvalError::FloatConstant)
        ));
    }
}

#[test]
fn delta_missing_and_invalid_inputs_leave_the_baseline_unchanged() {
    let expression = expr("first=[{path='/direct'},{delta={path='/counter'}}]");
    let position = Position {
        stream: "events",
        rule: 0,
        field: "total",
    };
    let mut state = DeltaState::default();
    let mut evaluate = |record: Json| {
        state.begin_record();
        let scope = Scope {
            record: &record,
            position: Some(position),
            ..Scope::default()
        };
        eval_expr(&expression, &scope, &mut state)
    };
    assert_eq!(evaluate(json!({"counter": 10})).unwrap(), integer(10));
    assert_eq!(evaluate(json!({})).unwrap(), None);
    assert!(matches!(
        evaluate(json!({"direct": 99, "counter": "20"})),
        Err(EvalError::Delta(error)) if matches!(*error, EvalError::Type(_))
    ));
    assert_eq!(evaluate(json!({"counter": 13})).unwrap(), integer(3));
}

#[test]
fn negative_delta_preserves_the_previous_baseline() {
    let expression = expr("delta={path='/counter'}");
    let mut state = DeltaState::default();
    let mut evaluate = |counter| {
        state.begin_record();
        let record = json!({"counter": counter});
        let scope = Scope {
            record: &record,
            position: Some(Position {
                stream: "events",
                rule: 0,
                field: "total",
            }),
            ..Scope::default()
        };
        eval_expr(&expression, &scope, &mut state)
    };
    assert_eq!(evaluate(10).unwrap(), integer(10));
    assert!(matches!(
        evaluate(-1),
        Err(EvalError::Delta(error)) if matches!(*error, EvalError::Negative)
    ));
    assert_eq!(evaluate(13).unwrap(), integer(3));
}

#[test]
fn scientific_expansion_checks_the_exact_output_length() {
    let as_string = "path='/x'\nas='string'";
    let concat = "concat=[{path='/x'}]";
    for number in [
        "1e1000000000",
        "1e100000000",
        "1e4097",
        "-1e4095",
        "1e-4095",
    ] {
        let record: Json = serde_json::from_str(&format!(r#"{{"x":{number}}}"#)).unwrap();
        let scope = Scope {
            record: &record,
            ..Scope::default()
        };
        for text in [as_string, concat] {
            assert!(
                matches!(eval(text, &scope), Err(EvalError::Range)),
                "{number}"
            );
        }
    }
    for (number, expected) in [
        ("1e10", "10000000000".to_owned()),
        ("1.5e3", "1500".to_owned()),
        ("1e4095", format!("1{}", "0".repeat(4095))),
        ("1e-4094", format!("0.{}1", "0".repeat(4093))),
    ] {
        let record: Json = serde_json::from_str(&format!(r#"{{"x":{number}}}"#)).unwrap();
        let scope = Scope {
            record: &record,
            ..Scope::default()
        };
        for text in [as_string, concat] {
            assert_eq!(eval(text, &scope).unwrap(), string(&expected), "{number}");
        }
    }
    let record: Json = serde_json::from_str(r#"{"x":1e1000000000}"#).unwrap();
    let scope = Scope {
        record: &record,
        ..Scope::default()
    };
    for text in ["path='/x'\nas='int'", "path='/x'\nas='decimal'"] {
        assert!(matches!(eval(text, &scope), Err(EvalError::Range)));
    }
}

#[test]
fn json_decimal_precision_ignores_trailing_fractional_zeroes() {
    let record: Json = serde_json::from_str(
        r#"{"plain":1.5000000000,"scientific":1.5000000000e0,"zero":-0.0000000000,"plain_extra":1.0000000001,"scientific_extra":1.0000000001e0}"#,
    )
    .unwrap();
    let scope = Scope {
        record: &record,
        ..Scope::default()
    };
    for text in ["path='/plain'", "path='/scientific'"] {
        assert_eq!(eval(text, &scope).unwrap(), decimal("1.5"));
    }
    assert_eq!(eval("path='/zero'", &scope).unwrap(), decimal("0"));
    assert!(matches!(
        eval("path='/plain_extra'", &scope),
        Err(EvalError::Decimal(_))
    ));
    assert!(matches!(
        eval("path='/scientific_extra'", &scope),
        Err(EvalError::Range)
    ));
}

#[test]
fn multiplication_and_division_round_ties_to_even() {
    let scope = Scope::default();
    for (text, expected) in [
        ("mul=[{const='0.000000003'},{const='0.5'}]", "0.000000002"),
        ("div=[{const='0.000000001'},{const=2}]", "0"),
        ("div=[{const='0.000000003'},{const=2}]", "0.000000002"),
        ("mul=[{const='-0.000000003'},{const='0.5'}]", "-0.000000002"),
    ] {
        assert_eq!(eval(text, &scope).unwrap(), decimal(expected), "{text}");
    }
}

#[test]
fn arithmetic_rejects_boolean_array_and_object_operands() {
    let record = json!({"bool": true, "array": [], "object": {}});
    let scope = Scope {
        record: &record,
        ..Scope::default()
    };
    for op in ["max", "sum", "sub", "mul", "div"] {
        for field in ["bool", "array", "object"] {
            let text = format!("{op}=[{{const=1}},{{path='/{field}'}}]");
            assert!(
                matches!(eval(&text, &scope), Err(EvalError::Type(_))),
                "{text}"
            );
        }
    }
}

#[test]
fn integer_arithmetic_and_fields_preserve_i128_bounds() {
    let record: Json = serde_json::from_str(&format!(
        r#"{{"max":{},"unsigned":{},"signed":{}}}"#,
        i128::MAX,
        u64::MAX,
        i64::MIN,
    ))
    .unwrap();
    let scope = Scope {
        record: &record,
        ..Scope::default()
    };
    assert!(matches!(
        eval("sum=[{path='/max'},{const=1}]", &scope),
        Err(EvalError::Range)
    ));
    let field =
        |text, kind| eval_field(&expr(text), &scope, &mut DeltaState::default(), kind, true);
    assert_eq!(
        field("path='/unsigned'", FieldType::NonNegativeInteger).unwrap(),
        integer(i128::from(u64::MAX))
    );
    assert_eq!(
        field("path='/signed'", FieldType::Integer).unwrap(),
        integer(i128::from(i64::MIN))
    );
    assert!(matches!(
        field("path='/signed'", FieldType::NonNegativeInteger),
        Err(EvalError::Negative)
    ));
}

#[test]
fn delta_keys_distinguish_stream_rule_field_and_child_path() {
    let expression = expr("sub=[{delta={path='/total'}},{delta={path='/cached'}}]");
    let mut state = DeltaState::default();
    let positions = [
        ("events", 0, "net"),
        ("events", 0, "other"),
        ("events", 1, "net"),
        ("archive", 0, "net"),
    ];
    for (totals, cached, expected) in [
        ([10, 30, 50, 70], [2, 5, 9, 14], [8, 25, 41, 56]),
        ([14, 36, 58, 80], [3, 7, 12, 18], [3, 4, 5, 6]),
    ] {
        state.begin_record();
        for (index, (stream, rule, field)) in positions.into_iter().enumerate() {
            let record = json!({"total": totals[index], "cached": cached[index]});
            let scope = Scope {
                record: &record,
                position: Some(Position {
                    stream,
                    rule,
                    field,
                }),
                ..Scope::default()
            };
            assert_eq!(
                eval_expr(&expression, &scope, &mut state).unwrap(),
                integer(expected[index])
            );
        }
    }
}

#[test]
fn raw_hash_uses_canonical_json_or_exact_jsonl_bytes() {
    let record = json!({"b":2,"a":1});
    let canonical = Scope {
        record: &record,
        ..Scope::default()
    };
    assert_eq!(
        eval("raw_hash=true", &canonical).unwrap(),
        string("43258cff783fe7036d8a43033f830adfc60ec037382473548ac742b888292777")
    );
    let raw = Scope {
        raw_line: Some(br#"{"b":2,"a":1}"#),
        ..canonical
    };
    assert_eq!(
        eval("raw_hash=true", &raw).unwrap(),
        string("3fb75453225c732a76b7899ea2096dda1455189c89817239732182f73fe5a09f")
    );
}

#[test]
fn elapsed_handles_time_formats_ctx_path_missing_order_and_errors() {
    let record = json!({
        "end_rfc": "2026-01-01T00:00:02.750Z",
        "end_s": 1700000010,
        "end_ms": 1700000005250_i64,
        "early_rfc": "2025-12-31T23:59:59.000Z",
        "bad_rfc": "not-a-timestamp",
        "bad_num": "not-a-number",
        "null_ts": null
    });
    let context = BTreeMap::from([
        ("start_rfc".into(), json!("2026-01-01T00:00:01.250Z")),
        ("start_s".into(), json!(1700000005)),
        ("start_ms".into(), json!(1700000005000_i64)),
        ("bad_ctx".into(), json!("bad-time")),
    ]);
    let scope = Scope {
        record: &record,
        context: Some(&context),
        ..Scope::default()
    };

    // ctx 中字符串与数字均可按 time 解析
    assert_eq!(
        eval("ctx='start_rfc'\ntime='rfc3339'", &scope).unwrap(),
        Some(Value::Time("2026-01-01T00:00:01.250Z".parse().unwrap()))
    );
    assert_eq!(
        eval("ctx='start_s'\ntime='unix_s'", &scope).unwrap(),
        Some(Value::Time(
            jiff::Timestamp::from_second(1700000005).unwrap()
        ))
    );
    assert_eq!(
        eval("ctx='start_ms'\ntime='unix_ms'", &scope).unwrap(),
        Some(Value::Time(
            jiff::Timestamp::from_millisecond(1700000005000).unwrap()
        ))
    );

    // 三种时间格式与 ctx/path 混用、相等、缺项、倒序、作为 first 的一项
    for (text, expected) in [
        (
            "elapsed=[{ctx='start_rfc',time='rfc3339'},{path='/end_rfc',time='rfc3339'}]",
            integer(1500),
        ),
        (
            "elapsed=[{ctx='start_s',time='unix_s'},{path='/end_s',time='unix_s'}]",
            integer(5000),
        ),
        (
            "elapsed=[{ctx='start_ms',time='unix_ms'},{path='/end_ms',time='unix_ms'}]",
            integer(250),
        ),
        (
            "elapsed=[{ctx='start_s',time='unix_s'},{path='/end_ms',time='unix_ms'}]",
            integer(250),
        ),
        (
            "elapsed=[{ctx='start_rfc',time='rfc3339'},{ctx='start_rfc',time='rfc3339'}]",
            integer(0),
        ),
        (
            "elapsed=[{ctx='missing',time='rfc3339'},{path='/end_rfc',time='rfc3339'}]",
            None,
        ),
        (
            "elapsed=[{ctx='start_rfc',time='rfc3339'},{path='/null_ts',time='rfc3339'}]",
            None,
        ),
        (
            "elapsed=[{ctx='start_rfc',time='rfc3339'},{path='/early_rfc',time='rfc3339'}]",
            None,
        ),
        (
            "first=[{elapsed=[{ctx='start_rfc',time='rfc3339'},{path='/early_rfc',time='rfc3339'}]},{elapsed=[{ctx='start_s',time='unix_s'},{path='/end_s',time='unix_s'}]}]",
            integer(5000),
        ),
    ] {
        assert_eq!(eval(text, &scope).unwrap(), expected, "{text}");
    }

    // 非法时间值与类型错误
    for text in [
        "elapsed=[{ctx='start_rfc',time='rfc3339'},{path='/bad_rfc',time='rfc3339'}]",
        "elapsed=[{ctx='bad_ctx',time='rfc3339'},{path='/end_rfc',time='rfc3339'}]",
    ] {
        assert!(
            matches!(eval(text, &scope), Err(EvalError::Time(_))),
            "{text}"
        );
    }
    assert!(matches!(
        eval(
            "elapsed=[{ctx='start_s',time='unix_s'},{path='/bad_num',time='unix_s'}]",
            &scope
        ),
        Err(EvalError::Type(_))
    ));
    assert!(matches!(
        eval(
            "elapsed=[{ctx='start_rfc'},{path='/end_rfc',time='rfc3339'}]",
            &scope
        ),
        Err(EvalError::Form(_))
    ));
}

#[test]
fn keyed_elapsed_tracks_request_start_and_preserves_state_rules() {
    let expression = expr(
        "elapsed=[{ctx='start',time='rfc3339'},{path='/end',time='rfc3339'}]\nkey={path='/req_id'}",
    );
    let position = Position {
        stream: "events",
        rule: 0,
        field: "emit.duration_ms",
    };
    let mut state = DeltaState::default();

    let run_step = |state: &mut DeltaState, start: Option<&str>, record: &Json| {
        state.begin_record();
        let mut context = BTreeMap::new();
        if let Some(s) = start {
            context.insert("start".into(), json!(s));
        }
        let scope = Scope {
            record,
            context: Some(&context),
            position: Some(position),
            ..Scope::default()
        };
        let first = eval_expr(&expression, &scope, state);
        let second = eval_expr(&expression, &scope, state);
        assert_eq!(
            first.as_ref().ok(),
            second.as_ref().ok(),
            "同一记录同一位置只求值一次"
        );
        first
    };

    // 1. start=10:00:00 时标识 A 第一行 (10:00:01) -> 1000
    assert_eq!(
        run_step(
            &mut state,
            Some("2026-01-01T10:00:00Z"),
            &json!({"req_id": "A", "end": "2026-01-01T10:00:01Z"})
        )
        .unwrap(),
        integer(1000)
    );

    // 2. 行间开始时间更新为 10:00:02，标识 A 第二行 (10:00:03) 仍沿用 10:00:00 -> 3000
    assert_eq!(
        run_step(
            &mut state,
            Some("2026-01-01T10:00:02Z"),
            &json!({"req_id": "A", "end": "2026-01-01T10:00:03Z"})
        )
        .unwrap(),
        integer(3000)
    );

    // 3. key 缺失：结果不存在且状态不变
    assert_eq!(
        run_step(
            &mut state,
            Some("2026-01-01T10:00:02Z"),
            &json!({"end": "2026-01-01T10:00:04Z"})
        )
        .unwrap(),
        None
    );

    // 4. 标识 B (10:00:05) -> 从 10:00:02 起得 3000
    assert_eq!(
        run_step(
            &mut state,
            Some("2026-01-01T10:00:02Z"),
            &json!({"req_id": "B", "end": "2026-01-01T10:00:05Z"})
        )
        .unwrap(),
        integer(3000)
    );

    // 序列化与反序列化状态后继续
    state = serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();

    // 5. 标识 C 而开始时间未更新 (仍 10:00:02) -> None
    assert_eq!(
        run_step(
            &mut state,
            Some("2026-01-01T10:00:02Z"),
            &json!({"req_id": "C", "end": "2026-01-01T10:00:08Z"})
        )
        .unwrap(),
        None
    );

    // 6. 标识 D 而开始时间仍未更新 (仍 10:00:02) -> None（上一次取用的开始时间仍保留）
    assert_eq!(
        run_step(
            &mut state,
            Some("2026-01-01T10:00:02Z"),
            &json!({"req_id": "D", "end": "2026-01-01T10:00:10Z"})
        )
        .unwrap(),
        None
    );

    // 7. 数字标识与字符串标识区分，且新开始时间生效
    assert_eq!(
        run_step(
            &mut state,
            Some("2026-01-01T10:00:11Z"),
            &json!({"req_id": 1, "end": "2026-01-01T10:00:12Z"})
        )
        .unwrap(),
        integer(1000)
    );
    assert_eq!(
        run_step(
            &mut state,
            Some("2026-01-01T10:00:11Z"),
            &json!({"req_id": "1", "end": "2026-01-01T10:00:13Z"})
        )
        .unwrap(),
        None
    );

    // 8. key 类型错误时报错且状态不变
    assert!(matches!(
        run_step(
            &mut state,
            Some("2026-01-01T10:00:20Z"),
            &json!({"req_id": true, "end": "2026-01-01T10:00:21Z"})
        ),
        Err(EvalError::Delta(error)) if matches!(*error, EvalError::Type(_))
    ));
    // 仍能用新开始时间 10:00:20
    assert_eq!(
        run_step(
            &mut state,
            Some("2026-01-01T10:00:20Z"),
            &json!({"req_id": "E", "end": "2026-01-01T10:00:22Z"})
        )
        .unwrap(),
        integer(2000)
    );

    // 9. each 内禁用
    let item = json!({"req_id": "F", "end": "2026-01-01T10:00:25Z"});
    let each_scope = Scope {
        record: &item,
        item: Some(&item),
        position: Some(position),
        ..Scope::default()
    };
    state.begin_record();
    assert!(matches!(
        eval_expr(&expression, &each_scope, &mut state),
        Err(EvalError::DeltaInEach)
    ));
}

#[test]
fn keyed_elapsed_updates_under_first_short_circuit_and_restores_legacy_state() {
    // 仅含旧 baselines 字段的上下文能正常反序列化，delta 键格式不变
    let mut state: DeltaState =
        serde_json::from_str(r#"{"baselines":{"6:events:0:5:total":{"Integer":10}}}"#).unwrap();
    let delta_expr = expr("delta={path='/counter'}");
    let first_expr = expr(
        "first=[{path='/direct'},{elapsed=[{ctx='start',time='rfc3339'},{path='/end',time='rfc3339'}],key={path='/req_id'}}]",
    );
    let context = BTreeMap::from([("start".into(), json!("2026-01-01T10:00:00Z"))]);

    // 第一行 direct 存在触发 first 短路，但 keyed elapsed 仍更新状态
    state.begin_record();
    let r1 = json!({"counter": 15, "direct": 77, "req_id": "A", "end": "2026-01-01T10:00:01Z"});
    assert_eq!(
        eval_expr(
            &delta_expr,
            &Scope {
                record: &r1,
                position: Some(Position {
                    stream: "events",
                    rule: 0,
                    field: "total",
                }),
                ..Scope::default()
            },
            &mut state
        )
        .unwrap(),
        integer(5)
    );
    assert_eq!(
        eval_expr(
            &first_expr,
            &Scope {
                record: &r1,
                context: Some(&context),
                position: Some(Position {
                    stream: "events",
                    rule: 0,
                    field: "duration",
                }),
                ..Scope::default()
            },
            &mut state
        )
        .unwrap(),
        integer(77)
    );

    // 第二行 direct 缺失、start 仍未变，标识变为 B，因 A 已取用 10:00:00，B 结果不存在
    state.begin_record();
    let r2 = json!({"req_id": "B", "end": "2026-01-01T10:00:05Z"});
    assert_eq!(
        eval_expr(
            &first_expr,
            &Scope {
                record: &r2,
                context: Some(&context),
                position: Some(Position {
                    stream: "events",
                    rule: 0,
                    field: "duration",
                }),
                ..Scope::default()
            },
            &mut state
        )
        .unwrap(),
        None
    );
}
