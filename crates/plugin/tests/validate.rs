use plugin::{HostInfo, ValidationRule as R, parse_manifest, validate};

const BASE: &str =
    "[plugin]\napi_version=1\nid='example'\nname='Example'\nversion='1.0.0'\nkind='agent'\n";

fn host() -> HostInfo {
    HostInfo {
        api_version: 1,
        version: "1.0.0".parse().unwrap(),
        other_ids: Vec::new(),
    }
}

fn check(text: &str, rule: R, location: &str) {
    let manifest = parse_manifest(text).unwrap();
    let violations = validate(&manifest, &host());
    assert!(
        violations
            .iter()
            .any(|v| v.rule == rule && v.location == location),
        "{violations:?}"
    );
}

#[test]
fn user_env_rules() {
    let var = |name: &str, value: &str, prompt: &str| {
        format!("[[user_env]]\nname='{name}'\nvalue='{value}'\nclear_prompt='{prompt}'\n")
    };
    let valid = format!(
        "{BASE}{}{}",
        var("EXAMPLE_FLAG", "1", "是否关闭示例能力？"),
        var("A2_B", "x y", "关闭？")
    );
    assert_eq!(validate(&parse_manifest(&valid).unwrap(), &host()), vec![]);
    for name in ["", "example", "1FLAG", "_FLAG", "EXAMPLE-FLAG", "EXAMPLE=1"] {
        check(
            &format!("{BASE}{}", var(name, "1", "关闭？")),
            R::UserEnv,
            "user_env[0].name",
        );
    }
    check(
        &format!("{BASE}{}", var("EXAMPLE_FLAG", "", "关闭？")),
        R::UserEnv,
        "user_env[0].value",
    );
    for prompt in ["", "   ", r"\t\n"] {
        check(
            &format!(
                "{BASE}[[user_env]]\nname='EXAMPLE_FLAG'\nvalue='1'\nclear_prompt=\"{prompt}\"\n"
            ),
            R::UserEnv,
            "user_env[0].clear_prompt",
        );
    }
    assert!(
        parse_manifest(&format!(
            "{BASE}[[user_env]]\nname='EXAMPLE_FLAG'\nvalue='1'\n"
        ))
        .is_err()
    );
    let twice = var("EXAMPLE_FLAG", "1", "关闭？").repeat(2);
    check(
        &format!("{BASE}{twice}"),
        R::DuplicateId,
        "user_env[1].name",
    );
}

#[test]
fn notice_rules() {
    let valid = format!("{BASE}notice='仅记录开启后的用量'\n");
    assert_eq!(validate(&parse_manifest(&valid).unwrap(), &host()), vec![]);
    for notice in ["", "   ", r"\t\n"] {
        check(
            &format!("{BASE}notice=\"{notice}\"\n"),
            R::Notice,
            "plugin.notice",
        );
    }
}

#[test]
fn specification_examples_are_valid() {
    for text in [
        include_str!("fixtures/example-1.toml"),
        include_str!("fixtures/example-2.toml"),
        include_str!("fixtures/example-3.toml"),
    ] {
        let manifest = parse_manifest(text).unwrap();
        assert_eq!(validate(&manifest, &host()), vec![]);
    }
}

#[test]
fn plugin_and_root_rules() {
    for (suffix, rule, location) in [
        ("min_app='2.0.0'\n", R::MinApp, "plugin.min_app"),
        ("badge='abc'\n", R::Badge, "plugin.badge"),
        ("\n[[root]]\nenv='X'\npath='x'\n", R::Root, "root[0]"),
        ("\n[[root]]\njson_file='x'\n", R::Root, "root[0]"),
        ("\n[[root]]\ntoml_file='x'\n", R::Root, "root[0]"),
        (
            "\n[[root]]\ntoml_file='x'\njson_file='y'\npointer='/dir'\n",
            R::Root,
            "root[0]",
        ),
        (
            "\n[[root]]\npath='x'\nrelative_to='y'\n",
            R::Root,
            "root[0]",
        ),
        ("\n[[root]]\nenv='X'\npointer='/dir'\n", R::Root, "root[0]"),
    ] {
        check(&format!("{BASE}{suffix}"), rule, location);
    }
    check(
        &BASE.replace("api_version=1", "api_version=2"),
        R::ApiVersion,
        "plugin.api_version",
    );
    check(&BASE.replace("id='example'", "id='X'"), R::Id, "plugin.id");
    check(
        &BASE.replace("version='1.0.0'", "version='wrong'"),
        R::Version,
        "plugin.version",
    );
    let mut h = host();
    h.other_ids.push("example".into());
    assert!(
        validate(&parse_manifest(BASE).unwrap(), &h)
            .iter()
            .any(|v| v.rule == R::DuplicateId && v.location == "plugin.id")
    );
}

#[test]
fn inputs_and_credentials() {
    for (suffix, rule, location) in [
        (
            "\n[[input]]\nid='x'\nlabel='X'\ntype='choice'\n",
            R::InputChoices,
            "input[0].choices",
        ),
        (
            "\n[[input]]\nid='x'\nlabel='X'\ntype='choice'\nchoices=['a','a']\n",
            R::InputChoices,
            "input[0].choices",
        ),
        (
            "\n[[input]]\nid='x'\nlabel='X'\ntype='text'\nchoices=['a']\n",
            R::InputChoices,
            "input[0].choices",
        ),
        (
            "\n[[input]]\nid='x'\nlabel='X'\ntype='number'\ndefault='1'\n",
            R::InputDefault,
            "input[0].default",
        ),
        (
            "\n[[input]]\nid='x'\nlabel='X'\ntype='url'\ndefault=1\n",
            R::InputDefault,
            "input[0].default",
        ),
        (
            "\n[[input]]\nid='x'\nlabel='X'\ntype='secret'\ndefault='x'\n",
            R::InputDefault,
            "input[0].default",
        ),
        (
            "\n[[input]]\nid='x'\nlabel='X'\ntype='choice'\nchoices=['a']\ndefault='b'\n",
            R::InputDefault,
            "input[0].default",
        ),
        (
            "\n[[credential]]\nid='c'\nfrom=[{path='a',root_file='b'}]\nformat='json'\nfields={token='/x'}\n",
            R::CredentialSource,
            "credential[0].from[0]",
        ),
        (
            "\n[[credential]]\nid='c'\nfrom=[{path='a',exclude_roots=[]}]\nformat='text'\nfields={}\n",
            R::CredentialSource,
            "credential[0].from[0].exclude_roots",
        ),
        (
            "\n[[credential]]\nid='c'\nfrom=[{root_file='a',exclude_roots=['absent']}]\nformat='text'\nfields={}\n",
            R::Reference,
            "credential[0].from[0].exclude_roots[0]",
        ),
        (
            "\n[[credential]]\nid='c'\nfrom=[]\nformat='json'\nfields={token='/RefreshToken'}\n",
            R::CredentialPointer,
            "credential[0].fields.token",
        ),
        (
            "\n[[credential]]\nid='c'\nfrom=[]\nformat='json'\nfields={token=''}\n",
            R::CredentialPointer,
            "credential[0].fields.token",
        ),
    ] {
        check(&format!("{BASE}{suffix}"), rule, location);
    }
}

#[test]
fn stream_rules() {
    let prefix =
        format!("{BASE}\n[[stream]]\nid='s'\nglobs=['[']\nformat='jsonl'\n[[stream.rule]]\n");
    check(&prefix, R::Glob, "stream[0].globs[0]");
    for (extra, rule, location) in [
        (
            "when=[{path='/x',eq=1,ne=2}]\n",
            R::Condition,
            "stream[0].rule[0].when[0]",
        ),
        (
            "when=[{path='/x',gt='bad'}]\n",
            R::Condition,
            "stream[0].rule[0].when[0]",
        ),
        (
            "when=[{any=[{path='/x',eq=1}],not={path='/x',eq=2}}]\n",
            R::Condition,
            "stream[0].rule[0].when[0]",
        ),
        (
            "when=[{not={path='/x',eq=1,ne=2}}]\n",
            R::Condition,
            "stream[0].rule[0].when[0].not[0]",
        ),
        (
            "when=[{path='/x',matches='['}]\n",
            R::Regex,
            "stream[0].rule[0].when[0].matches",
        ),
        (
            "set={x={path='/x',ctx='x'}}\n",
            R::Expression,
            "stream[0].rule[0].set.x",
        ),
        (
            "each={path='/x',response='r'}\n",
            R::Each,
            "stream[0].rule[0].each.response",
        ),
        (
            "each={path='/x'}\nemit.model={delta={path='/n'}}\n",
            R::DeltaEach,
            "stream[0].rule[0].emit.model.delta",
        ),
        (
            "emit.model={const='x'}\n",
            R::Emit,
            "stream[0].rule[0].emit.timestamp",
        ),
        ("quota=[]\n", R::QuotaTime, "stream[0].rule[0].quota_time"),
    ] {
        check(&format!("{prefix}{extra}"), rule, location);
    }
    for sql in [
        "SELECT * FROM t",
        "DELETE FROM t WHERE id=:cursor",
        "SELECT * FROM t WHERE id=:cursor; DELETE FROM t",
        "SELECT ':cursor'",
        "SELECT * FROM t WHERE id=:cursor /*",
    ] {
        let text = format!(
            "{BASE}\n[[stream]]\nid='s'\nglobs=['x']\nformat='sqlite'\nquery=\"{sql}\"\ncursor='id'\nrule=[]\n"
        );
        check(&text, R::Sql, "stream[0].query");
    }
    let text = format!(
        "{BASE}\n[[stream]]\nid='s'\nglobs=['x']\nformat='sqlite'\nquery=\"SELECT 'delete; insert' FROM t WHERE id >= :cursor -- drop\"\ncursor='id'\nrule=[]\n"
    );
    assert!(validate(&parse_manifest(&text).unwrap(), &host()).is_empty());
    check(
        &format!("{BASE}\n[[stream]]\nid='s'\nglobs=[]\nformat='json'\nrule=[]\n"),
        R::StreamFormat,
        "stream[0].records",
    );
}

#[test]
fn quota_rules() {
    let prefix = format!(
        "{BASE}\n[[input]]\nid='site'\nlabel='Site'\ntype='url'\nrequired=false\n[quota]\nhosts=['127.0.0.1']\naccount='manual'\n[[quota.request]]\nid='r'\nmethod='GET'\nurl='http://example.com/{{{{input.site}}}}'\nbody={{ x='{{{{input.site}}}}' }}\n[quota.report]\n"
    );
    for (rule, location) in [
        (R::Host, "quota.hosts[0]"),
        (R::Url, "quota.request[0].url"),
        (R::OptionalInput, "quota.request[0].url"),
        (R::OptionalInput, "quota.request[0].body.x"),
        (R::Report, "quota.report"),
    ] {
        check(&prefix, rule, location);
    }
    let bad_ref = prefix.replace("{{input.site}}", "{{input.missing}}");
    check(&bad_ref, R::Reference, "quota.request[0].url");
}

fn check_expression_pair(bad: &str, good: &str, rule: R, suffix: &str) {
    let prefix =
        format!("{BASE}\n[[stream]]\nid='s'\nglobs=['x']\nformat='jsonl'\n[[stream.rule]]\n");
    check(
        &format!("{prefix}{bad}\n"),
        rule,
        &format!("stream[0].rule[0].{suffix}"),
    );
    let manifest = parse_manifest(&format!("{prefix}{good}\n")).unwrap();
    assert_eq!(validate(&manifest, &host()), vec![]);
}

#[test]
fn passive_quota_rejects_group() {
    check_expression_pair(
        "quota_time={path='/at',time='unix_s'}\nquota=[{id='w',group='Group A',used_percent={path='/pct'}}]",
        "quota_time={path='/at',time='unix_s'}\nquota=[{id='w',used_percent={path='/pct'}}]",
        R::Report,
        "quota[0].group",
    );
}

#[test]
fn expression_shape_rules() {
    for op in ["first", "max", "sum", "concat"] {
        check_expression_pair(
            &format!("set.x={{{op}=[]}}"),
            &format!("set.x={{{op}=[{{const=1}}]}}"),
            R::Expression,
            &format!("set.x.{op}"),
        );
    }
    check_expression_pair(
        "set.x={const=1,as='int',time='unix_s'}",
        "set.x={const=1,time='unix_s'}",
        R::Expression,
        "set.x",
    );
    check_expression_pair(
        "set.x={regex={path='/x'},pattern='(a)(?:b)',group=2}",
        "set.x={regex={path='/x'},pattern='(a)(?:b)',group=1}",
        R::Regex,
        "set.x.group",
    );
    check_expression_pair(
        "set.x={regex={path='/x'},pattern='a',group=1}",
        "set.x={regex={path='/x'},pattern='a',group=0}",
        R::Regex,
        "set.x.group",
    );
}

#[test]
fn float_literals_are_rejected_recursively() {
    for (bad, good, suffix) in [
        (
            "set.x={const={values=[1.5]}}",
            "set.x={const={values=[1]}}",
            "set.x.const.values[0]",
        ),
        (
            "set.x={path='/x',default=1.5}",
            "set.x={path='/x',default='1.5'}",
            "set.x.default",
        ),
        (
            "set.x={map={path='/x'},table={a=1.5}}",
            "set.x={map={path='/x'},table={a='1.5'}}",
            "set.x.table.a",
        ),
        (
            "set.x={sum=[{const=1},{const=1.5}]}",
            "set.x={sum=[{const=1},{const='1.5'}]}",
            "set.x.sum[1].const",
        ),
    ] {
        check_expression_pair(bad, good, R::Expression, suffix);
    }
    for op in ["eq", "ne", "gt", "ge", "lt", "le"] {
        check_expression_pair(
            &format!("when=[{{path='/x',{op}=1.5}}]"),
            &format!("when=[{{path='/x',{op}=1}}]"),
            R::Condition,
            &format!("when[0].{op}"),
        );
    }
    check_expression_pair(
        "set.x={find={path='/rows'},where=[{path='/x',in=[1,{a=[1.5]}]}],value='/x'}",
        "set.x={find={path='/rows'},where=[{path='/x',in=[1,{a=[2]}]}],value='/x'}",
        R::Condition,
        "set.x.where[0].in[1].a[0]",
    );
}

#[test]
fn constant_expression_errors_are_reported() {
    for (bad, good) in [
        ("{const=true,as='string'}", "{const=1,as='string'}"),
        (
            "{div=[{const=1},{const='0.0'}]}",
            "{div=[{const=1},{const='0.1'}]}",
        ),
        ("{const='bad',time='rfc3339'}", "{const=0,time='unix_s'}"),
    ] {
        check_expression_pair(
            &format!("set.x={bad}"),
            &format!("set.x={good}"),
            R::Expression,
            "set.x",
        );
    }
}

const LANGUAGE: &str = "[plugin]\napi_version=1\nid='lang-en'\nname='English'\nversion='1.0.0'\nkind='language'\n[language]\ncode='en'\n[language.messages]\n";

fn language(suffix: &str) -> String {
    format!("{LANGUAGE}{suffix}")
}

#[test]
fn language_manifests_are_valid() {
    let manifest = parse_manifest(include_str!("fixtures/language.toml")).unwrap();
    assert_eq!(validate(&manifest, &host()), vec![]);
    let manifest = parse_manifest(&language(
        "\"{}年{}月{}日\" = \"{0}-{1}-{2}\"\n\"已导入 {} 个请求\" = \"{{x}} {} requests\"\n",
    ))
    .unwrap();
    assert_eq!(validate(&manifest, &host()), vec![]);
}

#[test]
fn language_kind_and_section_must_match() {
    check(
        "[plugin]\napi_version=1\nid='lang-en'\nname='English'\nversion='1.0.0'\nkind='language'\n",
        R::LanguageKind,
        "plugin.kind",
    );
    check(
        &format!("{BASE}[language]\ncode='en'\n[language.messages]\n"),
        R::LanguageKind,
        "language",
    );
    for (suffix, location) in [
        ("[[root]]\nenv='X'\npath='x'\n", "root"),
        ("[[input]]\nid='x'\nlabel='X'\ntype='text'\n", "input"),
        (
            "[[credential]]\nid='c'\nfrom=[]\nformat='text'\nfields={}\n",
            "credential",
        ),
        (
            "[[stream]]\nid='s'\nglobs=[]\nformat='jsonl'\nrule=[]\n",
            "stream",
        ),
        (
            "[quota]\nhosts=[]\naccount='auto'\nrequest=[]\n[quota.report]\n",
            "quota",
        ),
    ] {
        check(&language(&format!("\n{suffix}")), R::LanguageKind, location);
    }
}

#[test]
fn language_code_must_be_bcp47_and_not_builtin() {
    for code in ["english", "EN", "en_US", "zh-CN", "zh-cn"] {
        check(
            &LANGUAGE.replace("code='en'", &format!("code='{code}'")),
            R::LanguageCode,
            "language.code",
        );
    }
}

#[test]
fn language_message_must_not_be_empty() {
    check(
        &language("\"账本\" = \"\"\n"),
        R::LanguageMessage,
        "language.messages.账本",
    );
}

#[test]
fn language_placeholder_rules() {
    for (key, value) in [
        ("已导入 {ab} 个请求", "x"),
        ("已导入 {} 个请求", "{abc} requests"),
        ("已导入 {} 个请求", "{} {"),
        ("已导入 {} 个请求", "{0} {}"),
        ("已导入 {} 个请求", "{1} requests"),
        ("已导入 {} 个请求", "{} and {}"),
    ] {
        check(
            &language(&format!("\"{key}\" = \"{value}\"\n")),
            R::Placeholder,
            &format!("language.messages.{key}"),
        );
    }
}

#[test]
fn elapsed_and_timing_emit_fields_are_validated() {
    let valid_elapsed = "{elapsed=[{ctx='t0',time='rfc3339'},{path='/t1',time='rfc3339'}]}";
    for (bad, suffix) in [
        ("set.x={elapsed=[]}", "set.x.elapsed"),
        (
            "set.x={elapsed=[{path='/t0',time='rfc3339'}]}",
            "set.x.elapsed",
        ),
        (
            "set.x={elapsed=[{path='/t0',time='rfc3339'},{path='/t1',time='rfc3339'},{path='/t2',time='rfc3339'}]}",
            "set.x.elapsed",
        ),
        (
            "set.x={elapsed=[{ctx='t0'},{path='/t1',time='rfc3339'}]}",
            "set.x.elapsed[0].time",
        ),
        (
            "set.x={elapsed=[{ctx='t0',time='unix_s'},{path='/t1'}]}",
            "set.x.elapsed[1].time",
        ),
    ] {
        check_expression_pair(
            bad,
            &format!("set.x={valid_elapsed}"),
            R::Expression,
            suffix,
        );
    }

    let valid_emit = format!(
        "{BASE}\n[[stream]]\nid='s'\nglobs=['x']\nformat='jsonl'\n[[stream.rule]]\n\
         emit.timestamp={{path='/t1',time='rfc3339'}}\nemit.model={{const='m'}}\n\
         emit.dedup=[{{path='/id'}}]\nemit.input={{const=1}}\nemit.output={{const=1}}\n\
         emit.duration_ms={valid_elapsed}\nemit.first_token_ms={{path='/ttft'}}\n"
    );
    assert_eq!(
        validate(&parse_manifest(&valid_emit).unwrap(), &host()),
        vec![]
    );

    let bad_emit = valid_emit.replace(
        "emit.first_token_ms={path='/ttft'}",
        "emit.first_token_ms={elapsed=[{path='/t0'},{path='/t1',time='unix_ms'}]}",
    );
    check(
        &bad_emit,
        R::Expression,
        "stream[0].rule[0].emit.first_token_ms.elapsed[0].time",
    );

    let keyed_elapsed =
        "{elapsed=[{ctx='t0',time='rfc3339'},{path='/t1',time='rfc3339'}],key={path='/req_id'}}";
    let valid_keyed = valid_emit.replace(valid_elapsed, keyed_elapsed);
    assert_eq!(
        validate(&parse_manifest(&valid_keyed).unwrap(), &host()),
        vec![]
    );

    for (bad, suffix) in [
        ("set.x={key={path='/req_id'}}", "set.x"),
        (
            "set.x={elapsed=[{ctx='t0',time='rfc3339'},{path='/t1',time='rfc3339'}],key=true}",
            "set.x",
        ),
        (
            "set.x={elapsed=[{ctx='t0',time='rfc3339'},{path='/t1',time='rfc3339'}],key={first=[]}}",
            "set.x.key.first",
        ),
    ] {
        check_expression_pair(
            bad,
            &format!("set.x={keyed_elapsed}"),
            R::Expression,
            suffix,
        );
    }

    let keyed_in_each = format!(
        "{BASE}\n[[stream]]\nid='s'\nglobs=['x']\nformat='jsonl'\n[[stream.rule]]\n\
         each={{path='/items'}}\n\
         emit.timestamp={{path='/t1',time='rfc3339'}}\nemit.model={{const='m'}}\n\
         emit.dedup=[{{path='/id'}}]\nemit.input={{const=1}}\nemit.output={{const=1}}\n\
         emit.duration_ms={keyed_elapsed}\n"
    );
    check(
        &keyed_in_each,
        R::DeltaEach,
        "stream[0].rule[0].emit.duration_ms.elapsed",
    );

    let unkeyed_in_each = keyed_in_each.replace(keyed_elapsed, valid_elapsed);
    assert_eq!(
        validate(&parse_manifest(&unkeyed_in_each).unwrap(), &host()),
        vec![]
    );
}

#[test]
fn session_info_fields_are_expressions_and_usage_is_optional() {
    let source = format!(
        "{BASE}[[stream]]\nid='events'\nglobs=['*.jsonl']\nformat='jsonl'\n\
         [[stream.rule]]\n[stream.rule.session_info]\nsession={{path='/sid'}}\n\
         title={{path='/name'}}\nprompt={{path='/input'}}\nparent={{ctx='up'}}\n\
         time={{path='/ts',time='unix_ms'}}\n"
    );
    let manifest = parse_manifest(&source).unwrap();
    assert!(manifest.stream[0].rule[0].emit.is_none());
    assert!(validate(&manifest, &host()).is_empty());
    assert!(parse_manifest(&source.replace("session={path='/sid'}\n", "")).is_err());
    check(
        &source.replace(",time='unix_ms'", ""),
        R::Emit,
        "stream[0].rule[0].session_info.time",
    );
    check(
        &source.replace(
            "prompt={path='/input'}",
            "prompt={path='/input',const='ambiguous'}",
        ),
        R::Expression,
        "stream[0].rule[0].session_info.prompt",
    );
}

#[test]
fn prompt_aliases_cannot_change_persisted_usage_or_copy_into_unrelated_context() {
    let source = format!(
        "{BASE}[[stream]]\nid='events'\nglobs=['*.jsonl']\nformat='jsonl'\n\
         [[stream.rule]]\nset={{ raw={{path='/input'}}, sid={{path='/sid'}} }}\n\
         [[stream.rule]]\nset={{ preview={{first=[{{ctx='raw'}}]}} }}\n\
         [[stream.rule]]\nemit.timestamp={{const=0,time='unix_ms'}}\nemit.dedup=[{{const='dedup'}}]\n\
         emit.model={{const='m'}}\nemit.input={{const=1}}\nemit.output={{const=1}}\n\
         emit.session={{ctx='sid'}}\nemit.session_title={{ctx='raw'}}\n\
         [stream.rule.session_info]\nsession={{ctx='sid'}}\nprompt={{ctx='preview'}}\n"
    );
    check(
        &source,
        R::PromptPrivacy,
        "stream[0].rule[2].emit.session_title",
    );
    let valid = source.replace(
        "emit.session_title={ctx='raw'}",
        "emit.session_title={path='/name'}",
    );
    assert!(validate(&parse_manifest(&valid).unwrap(), &host()).is_empty());
    check(
        &valid.replace(
            "raw={path='/input'}",
            "raw={path='/input'}, copy={path='/input'}",
        ),
        R::PromptPrivacy,
        "stream[0].rule[0].set.copy",
    );
    let stateful_alias = valid.replace(
        "raw={path='/input'}",
        "raw={first=[{path='/input'},{elapsed=[{const=0,time='unix_ms'},{const=1,time='unix_ms'}],key={path='/input'}}]}",
    );
    check(
        &stateful_alias,
        R::PromptPrivacy,
        "stream[0].rule[0].set.raw",
    );
    let usage_only = source.split("[stream.rule.session_info]").next().unwrap();
    assert!(validate(&parse_manifest(usage_only).unwrap(), &host()).is_empty());
}

#[test]
fn prompt_from_sqlite_cursor_is_rejected_but_distinct_column_is_allowed() {
    let source = format!(
        "{BASE}[[stream]]\nid='events'\nglobs=['*.db']\nformat='sqlite'\n\
         query='SELECT event_id, content FROM sessions WHERE content >= :cursor ORDER BY content'\n\
         cursor='content'\n[[stream.rule]]\n[stream.rule.session_info]\n\
         session={{path='/event_id',as='string'}}\nprompt={{path='/content'}}\n"
    );
    check(&source, R::PromptPrivacy, "stream[0].cursor");
    let valid = source
        .replace(
            "content >= :cursor ORDER BY content",
            "event_id >= :cursor ORDER BY event_id",
        )
        .replace("cursor='content'", "cursor='event_id'");
    assert!(validate(&parse_manifest(&valid).unwrap(), &host()).is_empty());
}

#[test]
fn prompt_and_title_cannot_share_a_source_on_the_same_record_type() {
    let source = format!(
        "{BASE}[[stream]]\nid='events'\nglobs=['*.jsonl']\nformat='jsonl'\n\
         [[stream.rule]]\nwhen=[{{path='/kind',eq='user'}}]\n\
         [stream.rule.session_info]\nsession={{path='/sid'}}\nprompt={{path='/text'}}\n\
         [[stream.rule]]\nwhen=[{{path='/kind',eq='title'}}]\n\
         [stream.rule.session_info]\nsession={{path='/sid'}}\ntitle={{path='/text'}}\n"
    );
    assert!(validate(&parse_manifest(&source).unwrap(), &host()).is_empty());
    check(
        &source.replace("eq='title'", "eq='user'"),
        R::PromptPrivacy,
        "stream[0].rule[1].session_info.title",
    );
}

#[test]
fn prompt_find_projection_conflicts_with_the_same_array_content_but_not_its_sibling() {
    let stream = format!(
        "{BASE}[[stream]]\nid='events'\nglobs=['*.jsonl']\nformat='jsonl'\n\
         [[stream.rule]]\n[stream.rule.session_info]\nsession={{path='/sid'}}\n\
         title={{path='/messages/0/name'}}\n\
         prompt={{find={{path='/messages'}},where=[{{path='/role',eq='user'}}],value='/text'}}\n"
    );
    assert!(validate(&parse_manifest(&stream).unwrap(), &host()).is_empty());
    for path in ["/messages/0/text", "/messages/0", "/messages"] {
        check(
            &stream.replace("/messages/0/name", path),
            R::PromptPrivacy,
            "stream[0].rule[0].session_info.title",
        );
    }
}

#[test]
fn prompt_json_record_paths_are_related_to_their_document_context_paths() {
    for (root, same_source) in [("", "/body"), ("/rows", "/rows/0/body")] {
        let source = format!(
            "{BASE}[[stream]]\nid='events'\nglobs=['*.json']\nformat='json'\nrecords='{root}'\n\
             document_context={{ stored={{path='{same_source}'}} }}\n\
             [[stream.rule]]\n[stream.rule.session_info]\nsession={{path='/sid'}}\n\
             prompt={{path='/body'}}\n"
        );
        check(
            &source,
            R::PromptPrivacy,
            "stream[0].document_context.stored",
        );
        let valid = source.replace(
            &format!("stored={{path='{same_source}'}}"),
            "stored={path='/title'}",
        );
        assert!(validate(&parse_manifest(&valid).unwrap(), &host()).is_empty());
    }
}

#[test]
fn command_sources_share_response_ids_and_only_accept_trusted_fixed_argv() {
    let (program, args) = plugin::SUPPORTED_QUOTA_COMMANDS
        .first()
        .expect("须提供内置额度查询能力");
    let args = serde_json::to_string(args).unwrap();
    let commands = format!("[[quota.command]]\nid='read'\nprogram='{program}'\nargs={args}\n");
    let prefix = format!("{BASE}[quota]\nhosts=[]\naccount='auto'\n");
    let mapping = r#"
[[quota.error]]
request="read"
kind="program_failed"
[[quota.report.window]]
each={response="read",path="/groups"}
id={item="/id"}
group={item="/group"}
used_percent={item="/pct"}
"#;
    let valid = format!("{prefix}{commands}{mapping}");
    assert!(validate(&parse_manifest(&valid).unwrap(), &host()).is_empty());
    for program_name in ["", "../query", "C:\\x", "./tool", "query;", "a b"] {
        check(
            &valid.replace(
                &format!("program='{program}'"),
                &format!("program='{program_name}'"),
            ),
            R::Command,
            "quota.command[0].program",
        );
    }
    check(
        &valid.replace(&format!("args={args}"), "args=['{{input.arg}}']"),
        R::Command,
        "quota.command[0].args",
    );
    check(
        &valid.replace(
            &format!("program='{program}'"),
            "program='unreviewed-quota-program'",
        ),
        R::Command,
        "quota.command[0]",
    );
    check(
        &valid.replace(&format!("args={args}"), "args=['--unreviewed']"),
        R::Command,
        "quota.command[0]",
    );
    check(
        &valid.replace("response=\"read\"", "response=\"missing\""),
        R::Reference,
        "quota.report.window[0].each.response",
    );
    check(
        &valid.replace("request=\"read\"", "request=\"missing\""),
        R::Reference,
        "quota.error[0].request",
    );
    check(
        &valid.replace("id='read'", "id=''"),
        R::Id,
        "quota.command[0].id",
    );
    check(
        &format!("{prefix}{commands}{commands}{mapping}"),
        R::DuplicateId,
        "quota.command[1].id",
    );
    let http = "[[quota.request]]\nid='read'\nmethod='GET'\nurl='https://example.com/quotas'\n";
    check(
        &format!("{prefix}{commands}{http}{mapping}"),
        R::DuplicateId,
        "quota.command[0].id",
    );
    check(
        &format!("{prefix}{commands}{http}{mapping}"),
        R::Host,
        "quota.hosts",
    );
}

#[test]
fn fraction_ppm_is_only_allowed_in_active_window_percent() {
    let quota = format!(
        r#"{BASE}[quota]
hosts=['example.com']
account='manual'
[[quota.request]]
id='q'
method='GET'
url='https://example.com'
[[quota.report.window]]
id='w'
used_percent={{sub=[{{const=100}},{{response='q',path='/ratio',as='fraction_ppm'}}]}}
"#
    );
    assert_eq!(validate(&parse_manifest(&quota).unwrap(), &host()), vec![]);
    check(
        &format!("{quota}window_minutes={{response='q',path='/ratio',as='fraction_ppm'}}\n"),
        R::Expression,
        "quota.report.window[0].window_minutes.as",
    );
}

#[test]
fn invalid_model_maps_are_rejected() {
    for fields in [
        "name='a'\npattern='a'\nmodel='b'",
        "model='b'",
        "name='a'\nmodel=' '",
        "pattern='('\nmodel='b'",
        "pattern='(a)'\nmodel='$2'",
        "name='a'\nmodel='b'\nfrom='2026-02-30'",
        "name='A'\nmodel='b'\n[[pricing.model_map]]\nname='a'\nmodel='c'",
    ] {
        check(
            &format!("{BASE}[[pricing.model_map]]\n{fields}"),
            R::PricingSource,
            "pricing.model_map",
        );
    }
}
