use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, LazyLock},
};

use regex::Regex;

use super::{
    MAX_ROWS, SourceError, SourceSpec,
    extract::{Row, compile},
};

static TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)</?[a-z][a-z0-9:_-]*(?:\s[^<>]*?)?\s*/?>").unwrap());
static LINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(!?)\[([^\]\n]+)\]\([^)\n]+\)").unwrap());
static ENTITY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"&(?:#[xX][0-9a-fA-F]{1,6}|#[0-9]{1,7}|[a-zA-Z]{2,12});").unwrap()
});
static TABLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<table\b[^>]*>(.*?)</table\s*>").unwrap());
static TR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<tr\b[^>]*>(.*?)</tr\s*>").unwrap());
static CELL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<(th|td)\b([^>]*)>(.*?)</t[hd]\s*>").unwrap());
static SPAN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)\b(rowspan|colspan)\s*=\s*["']?([0-9]{1,2})\b"#).unwrap());
static HEADING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)^[ \t]{0,3}(#{1,6})[ \t]+([^\r\n]+)|(?is:<h([1-6])\b[^>]*>(.*?)</h[1-6]\s*>)")
        .unwrap()
});

// 输入字节上限不能限制 rowspan/colspan、填充和重复表头造成的放大。
// 两种格式共享解析预算；规范化行使用独立但相同的固定预算。
const MAX_TABLE_COLUMNS: usize = 256;
const MAX_EXPANDED_CELLS: usize = 131_072;
const MAX_EXPANDED_TEXT: usize = 16 * 1024 * 1024;

#[derive(Default)]
struct TableBudget {
    cells: usize,
    bytes: usize,
}

impl TableBudget {
    fn take(&mut self, cells: usize, bytes: usize) -> Result<(), SourceError> {
        if cells > MAX_EXPANDED_CELLS - self.cells || bytes > MAX_EXPANDED_TEXT - self.bytes {
            return Err(SourceError::Structure("表格展开量超过上限"));
        }
        self.cells += cells;
        self.bytes += bytes;
        Ok(())
    }
}

struct Table {
    begin: usize,
    headers: Vec<String>,
    lines: Vec<Vec<String>>,
}

fn decode_entities(s: &str) -> String {
    ENTITY
        .replace_all(s, |cap: &regex::Captures<'_>| {
            let raw = cap.get(0).unwrap().as_str();
            let name = &raw[1..raw.len() - 1];
            let decoded = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some(' '),
                "dollar" => Some('$'),
                "ndash" => Some('–'),
                "mdash" => Some('—'),
                _ => {
                    let code = name.strip_prefix('#').and_then(|v| {
                        if let Some(hex) = v.strip_prefix(['x', 'X']) {
                            u32::from_str_radix(hex, 16).ok()
                        } else {
                            v.parse().ok()
                        }
                    });
                    code.and_then(char::from_u32)
                }
            };
            decoded.map_or_else(|| raw.to_owned(), |c| c.to_string())
        })
        .into_owned()
}

pub(super) fn clean(s: &str) -> String {
    let s = TAG.replace_all(s, " ");
    let s = LINK.replace_all(&s, "$2");
    let s = decode_entities(&s);
    let unescaped = s.replace("\\$", "$");
    let mut cleaned = String::new();
    for word in unescaped.split_whitespace() {
        if !cleaned.is_empty() {
            cleaned.push(' ');
        }
        cleaned.push_str(word);
    }
    cleaned.trim_matches([' ', '\u{0060}', '*']).to_owned()
}

pub(super) fn normalize(s: &str) -> String {
    // 表头宽松归一化；字段值保留小数、边界与实际标点。
    clean(s).to_lowercase()
}

fn markdown_line(line: &str) -> Result<Option<Vec<String>>, SourceError> {
    if !line.contains('|') {
        return Ok(None);
    }
    let line = line.trim();
    let line = line.strip_prefix('|').unwrap_or(line);
    let line = line.strip_suffix('|').unwrap_or(line);
    let mut cols = Vec::new();
    let mut cell = String::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'|') => {
                chars.next();
                cell.push('|');
            }
            '|' => {
                if cols.len() + 1 >= MAX_TABLE_COLUMNS {
                    return Err(SourceError::Structure("表格列超过上限"));
                }
                cols.push(std::mem::take(&mut cell));
            }
            c => cell.push(c),
        }
    }
    cols.push(cell);
    Ok((cols.len() > 1).then_some(cols))
}

fn separator(row: &[String]) -> bool {
    row.iter().all(|cell| {
        let cell = cell.trim().trim_matches(':');
        !cell.is_empty() && cell.bytes().all(|b| b == b'-')
    })
}

fn markdown_tables(
    body: &str,
    out: &mut Vec<Table>,
    budget: &mut TableBudget,
) -> Result<(), SourceError> {
    let mut lines = body.split_inclusive('\n').peekable();
    let mut offset = 0;
    let mut total = 0;
    while let Some(line) = lines.next() {
        let start = offset;
        offset += line.len();
        let Some(headers) = markdown_line(line)? else {
            continue;
        };
        let Some(next_line) = lines.peek() else {
            break;
        };
        let Some(next) = markdown_line(next_line)? else {
            continue;
        };
        if headers.len() != next.len() || !separator(&next) {
            continue;
        }
        budget.take(headers.len(), headers.iter().map(String::len).sum())?;
        offset += next_line.len();
        lines.next();
        let mut rows = Vec::new();
        while let Some(line) = lines.peek() {
            let Some(cells) = markdown_line(line)? else {
                break;
            };
            if cells.len() != headers.len() {
                break;
            }
            total += 1;
            if total > MAX_ROWS {
                return Err(SourceError::Structure("表格行超过上限"));
            }
            budget.take(cells.len(), cells.iter().map(String::len).sum())?;
            rows.push(cells.into_iter().map(|s| clean(&s)).collect());
            offset += line.len();
            lines.next();
        }
        if !rows.is_empty() {
            out.push(Table {
                begin: start,
                headers: headers.into_iter().map(|s| normalize(&s)).collect(),
                lines: rows,
            });
        }
    }
    Ok(())
}

fn html_tables(
    body: &str,
    out: &mut Vec<Table>,
    budget: &mut TableBudget,
) -> Result<(), SourceError> {
    let mut total = 0;
    for table in TABLE.captures_iter(body) {
        let mut headers = Vec::new();
        let mut lines = Vec::new();
        let mut pending: BTreeMap<usize, (usize, Arc<str>)> = BTreeMap::new();
        for row in TR.captures_iter(&table[1]) {
            let mut cols = Vec::new();
            let mut header = false;
            // 跨行占位仅共享文本；计费后才复制到实列，耗尽预算就停止。
            let prior = pending.clone();
            pending.retain(|_, (left, _)| {
                *left -= 1;
                *left > 0
            });
            let mut push = |cols: &mut Vec<String>, val: &str| -> Result<(), SourceError> {
                if cols.len() >= MAX_TABLE_COLUMNS {
                    return Err(SourceError::Structure("表格列超过上限"));
                }
                budget.take(1, val.len())?;
                cols.push(val.to_owned());
                Ok(())
            };
            for cell in CELL.captures_iter(&row[1]) {
                while let Some((_, val)) = prior.get(&cols.len()) {
                    push(&mut cols, val)?;
                }
                header |= cell[1].eq_ignore_ascii_case("th");
                let value: Arc<str> = Arc::from(clean(&cell[3]));
                let (mut rowspan, mut colspan) = (1, 1);
                for m in SPAN.captures_iter(&cell[2]) {
                    let n = m[2].parse::<usize>().unwrap_or(1).clamp(1, 64);
                    if m[1].eq_ignore_ascii_case("rowspan") {
                        rowspan = n;
                    } else {
                        colspan = n;
                    }
                }
                for _ in 0..colspan {
                    let col = cols.len();
                    push(&mut cols, &value)?;
                    if rowspan > 1 {
                        pending.insert(col, (rowspan - 1, Arc::clone(&value)));
                    }
                }
            }
            while let Some((_, val)) = prior.get(&cols.len()) {
                push(&mut cols, val)?;
            }
            if cols.is_empty() {
                continue;
            }
            total += 1;
            if total > MAX_ROWS {
                return Err(SourceError::Structure("表格行超过上限"));
            }
            if (header || headers.is_empty()) && lines.is_empty() {
                headers = cols.into_iter().map(|s| normalize(&s)).collect();
            } else if !headers.is_empty() && cols.len() == headers.len() {
                lines.push(cols);
            }
        }
        if !headers.is_empty() && !lines.is_empty() {
            out.push(Table {
                begin: table.get(0).unwrap().start(),
                headers,
                lines,
            });
        }
    }
    Ok(())
}

fn collect_plain(
    table: Table,
    section: &str,
    spec: &SourceSpec,
    rows: &mut Vec<Row<'static>>,
    budget: &mut TableBudget,
) -> Result<(), SourceError> {
    let mut prior = HashMap::<String, String>::new();
    let fill: Vec<_> = spec.fill.iter().map(|name| normalize(name)).collect();
    // 只投影清单实际引用的下一行字段；不跨表，也不将填充列向前或向后传播。
    let next_headers: BTreeSet<_> = super::extract::field_selectors(spec)
        .chain(super::extract::filter_selectors(spec))
        .filter_map(|s| s.strip_prefix("@next:"))
        .map(normalize)
        .collect();
    let next_cols: Vec<_> = table
        .headers
        .iter()
        .enumerate()
        .filter(|(_, h)| next_headers.contains(*h))
        .map(|(i, h)| (i, format!("@next:{h}")))
        .collect();
    let mut lines = table.lines.into_iter().peekable();
    while let Some(cells) = lines.next() {
        if rows.len() == MAX_ROWS {
            return Err(SourceError::Structure("表格行超过上限"));
        }
        let mut data = HashMap::new();
        budget.take(
            2,
            section.len() + cells.iter().map(String::len).sum::<usize>() + 3 * cells.len(),
        )?;
        data.insert("@section".to_owned(), section.to_owned());
        data.insert("@row".to_owned(), cells.join(" | "));
        if let Some(next) = lines.peek() {
            for (i, key) in &next_cols {
                if let Some(value) = next.get(*i) {
                    budget.take(1, key.len() + value.len())?;
                    data.entry(key.clone()).or_insert_with(|| value.clone());
                }
            }
        }
        for (i, (header, mut cell)) in table.headers.iter().zip(cells).enumerate() {
            if fill.contains(header) {
                if cell.is_empty() {
                    if let Some(value) = prior.get(header) {
                        budget.take(0, value.len())?;
                        cell = value.clone();
                    }
                } else {
                    prior.insert(header.clone(), cell.clone());
                }
            }
            budget.take(2, header.len() + 2 * cell.len() + 4)?;
            data.insert(format!("@{}", i + 1), cell.clone());
            // 网页不能用伪造的保留列名伪装为下一行。
            if !header.starts_with("@next:") {
                data.entry(header.clone()).or_insert(cell);
            }
        }
        rows.push(Row::Map(data));
    }
    Ok(())
}

fn collect_transposed(
    table: Table,
    section: &str,
    rows: &mut Vec<Row<'static>>,
    budget: &mut TableBudget,
) -> Result<(), SourceError> {
    for (i, name) in table.headers.into_iter().enumerate().skip(1) {
        if rows.len() == MAX_ROWS {
            return Err(SourceError::Structure("表格行超过上限"));
        }
        let mut data = HashMap::new();
        budget.take(3, section.len() + 2 * name.len())?;
        data.insert("@column".to_owned(), name);
        data.insert("@section".to_owned(), section.to_owned());
        for row in &table.lines {
            if let (Some(header), Some(cell)) = (row.first(), row.get(i)) {
                let header = normalize(header);
                budget.take(1, header.len() + cell.len())?;
                if data.insert(header, cell.clone()).is_some() {
                    return Err(SourceError::Structure("转置表有重复表头"));
                }
            }
        }
        data.insert(
            "@row".to_owned(),
            data.get("@column").cloned().unwrap_or_default(),
        );
        rows.push(Row::Map(data));
    }
    Ok(())
}

pub(super) fn rows(body: &str, spec: &SourceSpec) -> Result<Vec<Row<'static>>, SourceError> {
    let re = (!spec.rows.is_empty())
        .then(|| compile(&spec.rows))
        .transpose()?;
    let mut tables = Vec::new();
    let mut budget = TableBudget::default();
    markdown_tables(body, &mut tables, &mut budget)?;
    html_tables(body, &mut tables, &mut budget)?;
    tables.sort_by_key(|t| t.begin);
    let mut headings = HEADING.captures_iter(body).peekable();
    let mut hierarchy = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    let mut projected = TableBudget::default();
    let required: Vec<_> = spec.required_headers.iter().map(|s| normalize(s)).collect();
    for table in tables {
        while headings
            .peek()
            .is_some_and(|h| h.get(0).unwrap().start() < table.begin)
        {
            let h = headings.next().expect("已检查存在");
            let (level, value) = if let Some(m) = h.get(1) {
                (m.as_str().len(), &h[2])
            } else {
                (h[3].parse::<usize>().expect("已匹配标题层级"), &h[4])
            };
            hierarchy.retain(|k, _| *k < level);
            hierarchy.insert(level, clean(value));
        }
        let section = hierarchy.values().cloned().collect::<Vec<_>>().join(" > ");
        if re.as_ref().is_some_and(|re| !re.is_match(&section)) {
            continue;
        }
        let headers = if spec.transpose {
            table
                .lines
                .iter()
                .filter_map(|row| row.first())
                .map(|s| normalize(s))
                .collect()
        } else {
            table.headers.clone()
        };
        if !required.iter().all(|name| headers.contains(name)) {
            continue;
        }
        seen.extend(headers);
        if spec.transpose {
            collect_transposed(table, &section, &mut out, &mut projected)?;
        } else {
            collect_plain(table, &section, spec, &mut out, &mut projected)?;
        }
    }
    if !required.iter().all(|s| seen.contains(s)) {
        return Err(SourceError::MissingRequired);
    }
    Ok(out)
}
