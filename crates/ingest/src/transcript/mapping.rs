use super::*;
use plugin::{DeltaState, Expr, FileInfo, Scope, Transcript, Value, eval_condition, eval_expr};
use serde_json::Value as Json;

pub(super) fn value(expr: &Expr, scope: &Scope<'_>) -> Option<String> {
    match eval_expr(expr, scope, &mut DeltaState::default()).ok()?? {
        Value::String(s) => Some(s),
        Value::Boolean(b) => Some(b.to_string()),
        Value::Integer(n) => Some(n.to_string()),
        Value::Time(t) => Some(t.to_string()),
        Value::Decimal(d) => Some(d.to_string()),
        Value::Json(Json::Array(a)) => {
            // 正文复合块只取显式文本项；绝不把图片、密文、签名等原样串行化成正文。
            Some(
                a.into_iter()
                    .filter_map(|v| match v {
                        Json::String(s) => Some(s),
                        Json::Object(mut o) => {
                            o.remove("text").and_then(|x| x.as_str().map(str::to_owned))
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        }
        Value::Json(Json::Object(mut o)) => {
            o.remove("text").and_then(|x| x.as_str().map(str::to_owned))
        }
        _ => None,
    }
}
pub(super) fn clip(s: &mut String, n: usize) -> (bool, usize) {
    if s.len() <= n && s.is_ascii() {
        return (false, s.len());
    }
    let mut chars = s.char_indices();
    let pos = chars.nth(n).map(|(i, _)| i);
    if let Some(i) = pos {
        let count = n + 1 + chars.count();
        s.truncate(i);
        s.shrink_to_fit();
        (true, count)
    } else {
        (false, s.chars().count())
    }
}
pub(super) fn map(
    source: &Source,
    r: &Transcript,
    record: &Json,
    context: Option<&super::metadata::Values>,
    mut f: impl FnMut(usize, Scope<'_>) -> Result<(), Error>,
) -> Result<(), Error> {
    fn matches(cs: Option<&[plugin::Condition]>, s: &Scope<'_>) -> bool {
        cs.unwrap_or_default()
            .iter()
            .all(|c| eval_condition(c, s).unwrap_or(false))
    }
    let make = |item| Scope {
        record,
        context,
        item,
        file: Some(FileInfo {
            path: &source.path,
            relative: &source.relative,
        }),
        ..Default::default()
    };
    if !matches(r.when.as_deref(), &make(None)) {
        return Ok(());
    }
    if let Some(key) = &r.session
        && value(key, &make(None)).is_some_and(|id| !id.is_empty() && id != source.session)
    {
        return Ok(());
    }
    if let Some(each) = &r.each {
        if let Some(items) = record.pointer(&each.path).and_then(Json::as_array) {
            for (i, item) in items.iter().enumerate() {
                let scope = make(Some(item));
                if matches(each.r#where.as_deref(), &scope) {
                    f(i, scope)?;
                }
            }
        }
    } else {
        f(0, make(None))?;
    }
    Ok(())
}
pub(super) fn project(
    r: &Transcript,
    s: &Scope<'_>,
    pointer: Pointer,
    full: bool,
) -> Option<Message> {
    let v = |x: &Option<Expr>| x.as_ref().and_then(|e| value(e, s));
    let small = |x: &Option<Expr>, size| {
        let mut a = v(x).unwrap_or_default();
        clip(&mut a, size);
        a
    };
    let flag = |x: &Option<Expr>| v(x).is_some_and(|b| b == "true" || b == "1");
    let num = |x: &Option<Expr>| v(x).and_then(|a| a.parse::<i64>().ok());
    let mut text = v(&r.text).unwrap_or_default();
    let mut args = r
        .tool_args
        .as_ref()
        .and_then(|e| eval_expr(e, s, &mut DeltaState::default()).ok().flatten())
        .map(|x| match x {
            Value::String(s) => s,
            Value::Json(v) => v.to_string(),
            _ => String::new(),
        })
        .unwrap_or_default();
    let name = small(&r.tool_name, 160);
    if text.is_empty()
        && name.is_empty()
        && !matches!(
            r.kind,
            MessageKind::Thinking | MessageKind::ToolCall | MessageKind::ToolResult
        )
    {
        return None;
    }
    let lines = text.lines().count();
    let (truncated, chars) = if full {
        (false, text.chars().count())
    } else if matches!(r.kind, MessageKind::User | MessageKind::Assistant) {
        let n = text.chars().count();
        if n > 3000 {
            clip(&mut text, 1500);
        }
        (n > 3000, n)
    } else {
        clip(&mut text, PREVIEW_CHARS)
    };
    let (args_cut, _) = if full {
        (false, 0)
    } else {
        clip(&mut args, PREVIEW_CHARS)
    };
    let exit_code = num(&r.exit_code);
    Some(Message {
        kind: r.kind,
        text,
        truncated: truncated || args_cut,
        chars,
        lines,
        tool_args: args,
        tool_name: name,
        tool_id: small(&r.tool_id, 256),
        tool_summary: small(&r.tool_summary, 320),
        failed: flag(&r.failed) || exit_code.is_some_and(|n| n != 0),
        exit_code,
        duration_ms: num(&r.duration_ms),
        added: num(&r.added),
        removed: num(&r.removed),
        time: small(&r.time, 80),
        model: small(&r.model, 160),
        effort: small(&r.effort, 48),
        injected: flag(&r.injected),
        turn: small(&r.turn, 160),
        pointer,
    })
}
