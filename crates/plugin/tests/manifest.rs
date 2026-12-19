use plugin::{InputDefault, PluginKind, parse_manifest};

const BASE: &str = "[plugin]\napi_version = 1\nid = \"example\"\nname = \"Example\"\nversion = \"1.0.0\"\nkind = \"agent\"\n";

#[test]
fn specification_examples_parse() {
    for text in [
        include_str!("fixtures/example-1.toml"),
        include_str!("fixtures/example-2.toml"),
        include_str!("fixtures/example-3.toml"),
    ] {
        parse_manifest(text).expect("示例清单应能解析");
    }
}

#[test]
fn unknown_fields_report_name_and_line() {
    for (suffix, field, line) in [
        ("wrong = true\n", "wrong", 7),
        ("\n[[root]]\nwrong = true\n", "wrong", 9),
        (
            "\n[[input]]\nid = 'i'\nlabel = 'I'\ntype = 'text'\nwrong = true\n",
            "wrong",
            12,
        ),
        (
            "\n[[credential]]\nid = 'c'\nfrom = []\nformat = 'text'\nfields = {}\nwrong = true\n",
            "wrong",
            13,
        ),
        (
            "\n[[stream]]\nid = 's'\nglobs = []\nformat = 'jsonl'\nwrong = true\n[[stream.rule]]\n",
            "wrong",
            12,
        ),
        (
            "\n[[stream]]\nid = 's'\nglobs = []\nformat = 'jsonl'\n[[stream.rule]]\nwrong = true\n",
            "wrong",
            13,
        ),
        (
            "\n[quota]\nhosts = []\naccount = 'auto'\nwrong = true\n",
            "wrong",
            11,
        ),
    ] {
        let text = format!("{BASE}{suffix}");
        let error = parse_manifest(&text)
            .expect_err("未知字段须报错")
            .to_string();
        assert!(error.contains(field), "{error}");
        assert!(error.contains(&format!("line {line}")), "{error}");
    }
    let error = parse_manifest("wrong = true\n[plugin]\napi_version = 1\nid = 'x'\nname = 'X'\nversion = '1'\nkind = 'agent'\n").unwrap_err().to_string();
    assert!(
        error.contains("wrong") && error.contains("line 1"),
        "{error}"
    );
}

#[test]
fn missing_and_wrong_types_report_line() {
    for text in [
        "[plugin]\napi_version = 1\nid = 'x'\nname = 'X'\nversion = '1'\n",
        "[plugin]\napi_version = 'one'\nid = 'x'\nname = 'X'\nversion = '1'\nkind = 'agent'\n",
    ] {
        let error = parse_manifest(text).unwrap_err().to_string();
        assert!(error.contains("line "), "{error}");
    }
}

#[test]
fn condition_and_expression_forms_parse() {
    let text = format!(
        r#"{BASE}
[[stream]]
id = 's'
globs = []
format = 'jsonl'
[[stream.rule]]
when = [{{ any = [{{ path = '/x', gt = 0 }}, {{ ctx = 'x', ge = 1 }}] }}, {{ not = {{ path = '/x', lt = 2 }} }}, {{ path = '/x', le = 3 }}, {{ path = '/x', eq = 'a' }}, {{ path = '/x', ne = 'b' }}, {{ path = '/x', in = ['a', 'b'] }}, {{ path = '/x', exists = true }}, {{ path = '/x', matches = '^a' }}]
set = {{ a = {{ path = '/a' }}, b = {{ ctx = 'a' }}, c = {{ file = 'stem' }}, d = {{ response = 'r', path = '/a' }}, e = {{ item = '/a' }}, f = {{ key = true }}, g = {{ input = 'i' }}, h = {{ const = 1 }}, i = {{ first = [{{ const = 1 }}] }}, j = {{ max = [{{ const = 1 }}] }}, k = {{ sum = [{{ const = 1 }}] }}, l = {{ sub = [{{ const = 1 }}, {{ const = 2 }}] }}, m = {{ mul = [{{ const = 1 }}, {{ const = 2 }}] }}, n = {{ div = [{{ const = 1 }}, {{ const = 2 }}] }}, o = {{ delta = {{ path = '/a' }} }}, p = {{ find = {{ path = '/a' }}, where = [{{ path = '/b', eq = 1 }}], value = '/b' }}, q = {{ map = {{ path = '/a' }}, table = {{ x = 'y' }} }}, r = {{ concat = [{{ const = 'a' }}] }}, s = {{ regex = {{ path = '/a' }}, pattern = '(.)', group = 1 }}, t = {{ raw_hash = true }}, u = {{ path = '/a', default = 0, time = 'unix_s', as = 'int' }}, v = {{ elapsed = [{{ ctx = 'start', time = 'rfc3339' }}, {{ path = '/end', time = 'rfc3339' }}] }}, w = {{ elapsed = [{{ ctx = 'start', time = 'rfc3339' }}, {{ path = '/end', time = 'rfc3339' }}], key = {{ path = '/req_id' }} }} }}
emit.duration_ms = {{ elapsed = [{{ ctx = 'start', time = 'rfc3339' }}, {{ path = '/end', time = 'rfc3339' }}], key = {{ path = '/req_id' }} }}
emit.first_token_ms = {{ path = '/ttft' }}
"#
    );
    parse_manifest(&text).expect("条件和值表达式应能解析");
}

#[test]
fn input_defaults_parse_without_validation() {
    let text = format!(
        "{BASE}\n[[input]]\nid='a'\nlabel='A'\ntype='text'\ndefault='hello'\n[[input]]\nid='b'\nlabel='B'\ntype='url'\ndefault='https://example.com'\n[[input]]\nid='c'\nlabel='C'\ntype='choice'\nchoices=['a','b']\ndefault='a'\n[[input]]\nid='d'\nlabel='D'\ntype='number'\ndefault=42\n[[input]]\nid='e'\nlabel='E'\ntype='secret'\n"
    );
    let manifest = parse_manifest(&text).unwrap();
    assert!(matches!(
        manifest.input[0].default,
        Some(InputDefault::String(_))
    ));
    assert!(matches!(
        manifest.input[3].default,
        Some(InputDefault::Integer(42))
    ));
    assert!(manifest.input[4].default.is_none());
}

#[test]
fn nested_unknown_fields_keep_their_names_and_lines() {
    let quota = "\n[quota]\nhosts=[]\naccount='auto'\n[[quota.request]]\nid='r'\nmethod='GET'\nurl='https://example.com'\n[quota.report]\n[[quota.report.balance]]\nid='main'\namount={const=1}\n";
    for section in [
        "[plugin]\napi_version=1\nid='x'\nname='X'\nversion='1'\nkind='agent'\nwrong=true\n"
            .to_owned(),
        format!(
            "{BASE}\n[[credential]]\nid='c'\nfrom=[{{root_file='x', wrong=true}}]\nformat='text'\nfields={{}}\n"
        ),
        format!(
            "{BASE}\n[[stream]]\nid='s'\nglobs=[]\nformat='jsonl'\n[[stream.rule]]\nwhen=[{{path='/x', wrong=true}}]\n"
        ),
        format!(
            "{BASE}\n[[stream]]\nid='s'\nglobs=[]\nformat='jsonl'\n[[stream.rule]]\nemit.model={{path='/x', wrong=true}}\n"
        ),
        format!("{BASE}{quota}wrong=true\n"),
        format!("{BASE}{quota}label={{path='/x', wrong=true}}\n"),
        format!(
            "{BASE}\n[quota]\nhosts=[]\naccount='auto'\n[[quota.request]]\nid='r'\nmethod='GET'\nurl='https://example.com'\nheaders={{ X={{value='v', if_input='i', wrong=true}} }}\n[quota.report]\n"
        ),
    ] {
        let line = section
            .lines()
            .position(|line| line.contains("wrong"))
            .unwrap()
            + 1;
        let error = parse_manifest(&section).unwrap_err().to_string();
        assert!(
            error.contains("wrong") && error.contains(&format!("line {line}")),
            "{error}"
        );
    }
}

#[test]
fn empty_manifest_reports_missing_field_and_line() {
    let error = parse_manifest("").unwrap_err().to_string();
    assert!(
        error.contains("plugin") && error.contains("line 1"),
        "{error}"
    );
}

#[test]
fn remaining_manifest_tables_reject_unknown_fields() {
    let cases = [
        "\n[[stream]]\nid='s'\nglobs=[]\nformat='jsonl'\n[[stream.rule]]\neach={path='/x', wrong=true}\n",
        "\n[[stream]]\nid='s'\nglobs=[]\nformat='jsonl'\n[[stream.rule]]\nemit.wrong={const=1}\n",
        "\n[quota]\nhosts=[]\naccount='auto'\n[[quota.request]]\nid='r'\nmethod='GET'\nurl='https://example.com'\nwrong=true\n[quota.report]\n",
        "\n[quota]\nhosts=[]\naccount='auto'\n[[quota.request]]\nid='r'\nmethod='GET'\nurl='https://example.com'\n[[quota.error]]\nkind='rejected'\nwrong=true\n[quota.report]\n",
        "\n[quota]\nhosts=[]\naccount='auto'\n[[quota.request]]\nid='r'\nmethod='GET'\nurl='https://example.com'\n[quota.report]\nwrong=true\n",
        "\n[quota]\nhosts=[]\naccount='auto'\n[[quota.request]]\nid='r'\nmethod='GET'\nurl='https://example.com'\n[[quota.report.window]]\nid='main'\nwrong=true\n",
    ];
    for suffix in cases {
        let text = format!("{BASE}{suffix}");
        let line = text
            .lines()
            .position(|line| line.contains("wrong"))
            .unwrap()
            + 1;
        let error = parse_manifest(&text).unwrap_err().to_string();
        assert!(
            error.contains("wrong") && error.contains(&format!("line {line}")),
            "{error}"
        );
    }
}

#[test]
fn invalid_input_default_reports_field_and_type() {
    let text = format!("{BASE}\n[[input]]\nid='x'\nlabel='X'\ntype='text'\ndefault=true\n");
    let error = parse_manifest(&text).unwrap_err().to_string();
    assert!(
        error.contains("default") && error.contains("line 12") && error.contains("字符串或整数"),
        "{error}"
    );
}

#[test]
fn language_section_parses() {
    let manifest = parse_manifest(include_str!("fixtures/language.toml")).unwrap();
    assert!(matches!(manifest.plugin.kind, PluginKind::Language));
    let language = manifest.language.expect("语言插件应有 [language] 段");
    assert_eq!(language.code, "en");
    assert_eq!(language.messages.len(), 3);
    assert_eq!(language.messages["账本"], "Ledger");
}

#[test]
fn language_section_rejects_unknown_and_missing_fields() {
    let kind = "[plugin]\napi_version = 1\nid = 'lang-en'\nname = 'English'\nversion = '1.0.0'\nkind = 'language'\n";
    let text = format!("{kind}[language]\ncode = 'en'\nmessages = {{}}\nwrong = true\n");
    let line = text
        .lines()
        .position(|line| line.contains("wrong"))
        .unwrap()
        + 1;
    let error = parse_manifest(&text).unwrap_err().to_string();
    assert!(
        error.contains("wrong") && error.contains(&format!("line {line}")),
        "{error}"
    );
    let error = parse_manifest(&format!("{kind}[language]\ncode = 'en'\n"))
        .unwrap_err()
        .to_string();
    assert!(error.contains("messages"), "{error}");
}
