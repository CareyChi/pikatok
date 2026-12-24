use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Words {
    aliases: HashMap<String, String>,
    tiers: Vec<String>,
    pub labels: Vec<String>,
    pub effort: Vec<String>,
}

pub(crate) static WORDS: LazyLock<Words> = LazyLock::new(|| {
    let words: Words =
        serde_json::from_str(include_str!("../data/model-names.json")).expect("model-names.json");
    for list in [&words.tiers, &words.labels, &words.effort] {
        assert!(
            !list.is_empty()
                && list.iter().all(|s| !s.is_empty())
                && list.iter().collect::<HashSet<_>>().len() == list.len()
        );
    }
    words
});

#[derive(Default)]
struct Parts {
    family: String,
    tiers: Vec<String>,
    version: Vec<u32>,
    unknown: bool,
}

#[derive(Default)]
pub(crate) struct Index {
    forms: HashMap<String, Option<usize>>,
    families: HashSet<String>,
    terms: HashSet<String>,
    rows: Vec<(Parts, usize, (bool, super::matching::RuleDate))>,
    exact_only_tiers: HashMap<String, HashSet<String>>,
}

fn tokens(s: &str) -> impl Iterator<Item = &str> {
    static TOKEN: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"\b(?:a?[0-9]+|[0-9]+x[0-9]+)b\b|[a-z]+|[0-9]+").unwrap()
    });
    TOKEN.find_iter(s).map(|m| m.as_str())
}

fn family_word(s: &str) -> Option<&str> {
    tokens(s)
        .find(|w| {
            w.as_bytes()[0].is_ascii_alphabetic()
                && *w != "v"
                && !WORDS.tiers.iter().any(|t| t.as_str() == *w)
                && !WORDS.effort.iter().any(|t| t.as_str() == *w)
        })
        .map(|w| WORDS.aliases.get(w).map_or(w, String::as_str))
}

fn forms(name: &str) -> [String; 2] {
    let tail = name.rsplit('/').next().unwrap();
    let mut chunks: Vec<String> = Vec::new();
    for part in tail.split(['-', '_', ' ']) {
        if part.bytes().all(|b| b.is_ascii_digit())
            && let Some(prev) = chunks.last_mut()
            && prev.ends_with(|c: char| c.is_ascii_digit())
        {
            prev.push('.');
            prev.push_str(part);
        } else {
            chunks.push(part.to_owned());
        }
    }
    chunks.sort_unstable();
    [tail.replace(['-', '_', ' ', '.'], ""), chunks.join("-")]
}

impl Index {
    pub fn variant(&self, name: &str) -> Option<Option<usize>> {
        let [compact, ordered] = forms(name);
        if let Some(entry) = self.forms.get(&ordered) {
            return Some(*entry);
        }
        // 写明了数字分界，就不能借连写索引把 11.1 解释成 1.11。
        let mut last_digit = false;
        for piece in name
            .rsplit('/')
            .next()?
            .split(['-', '_', ' ', '.'])
            .filter(|s| !s.is_empty())
        {
            if last_digit && piece.as_bytes()[0].is_ascii_digit() {
                return None;
            }
            last_digit = piece.as_bytes().last()?.is_ascii_digit();
        }
        self.forms.get(&compact).copied()
    }

    pub fn build(table: &crate::PriceTable) -> Self {
        let mut idx = Self::default();
        idx.terms.extend(WORDS.tiers.clone());
        let mut names = Vec::new();
        for (i, m) in table.models.iter().enumerate() {
            if m.normalized_matches.is_empty() {
                // 仅精确匹配的正式 ID 也能证明同系列存在某档；不把它或其别名加入候选。
                let (id, _) = super::matching::normalized(&m.id.to_lowercase());
                if let Some(family) = family_word(&id) {
                    for tier in
                        tokens(&id).filter(|w| WORDS.effort.iter().any(|t| t.as_str() == *w))
                    {
                        idx.exact_only_tiers
                            .entry(family.to_owned())
                            .or_default()
                            .insert(tier.to_owned());
                    }
                }
                continue;
            }
            for name in std::iter::once(&m.id).chain(&m.normalized_matches) {
                let lower = name.to_lowercase();
                for form in forms(&lower) {
                    idx.forms
                        .entry(form)
                        .and_modify(|slot| {
                            if *slot != Some(i) {
                                *slot = None;
                            }
                        })
                        .or_insert(Some(i));
                }
                let (s, date) = super::matching::normalized(&lower);
                let mut t =
                    tokens(&s).filter(|w| w.as_bytes()[0].is_ascii_alphabetic() && *w != "v");
                if let Some(first) = t.next() {
                    if !WORDS.tiers.iter().any(|w| w == first) {
                        idx.families.insert(
                            WORDS
                                .aliases
                                .get(first)
                                .map_or(first, String::as_str)
                                .to_owned(),
                        );
                    }
                    idx.terms.extend(t.map(str::to_owned));
                    let rank = super::matching::fallback_rank(&lower, &s, date);
                    names.push((s.clone(), i, rank));
                }
            }
        }
        for (s, i, rank) in names {
            if let Some(parts) = idx.parse(&s, true) {
                idx.rows.push((parts, i, rank));
            }
        }
        idx
    }

    fn parse(&self, s: &str, known: bool) -> Option<Parts> {
        if !s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            return None;
        }
        let mut p = Parts::default();
        for mut word in tokens(s) {
            if word.ends_with('b') && word.bytes().any(|b| b.is_ascii_digit()) {
                p.tiers.push(word.to_owned());
                continue;
            }
            if word.as_bytes()[0].is_ascii_digit() {
                if !known && word.len() >= 4 && !p.version.is_empty() {
                    return None;
                }
                p.version.push(word.parse().ok()?);
                continue;
            }
            if word == "v" {
                continue;
            }
            while !word.is_empty() {
                let Some(term) = self
                    .families
                    .iter()
                    .chain(WORDS.aliases.keys())
                    .chain(&self.terms)
                    .filter(|w| word.starts_with(w.as_str()))
                    // 别的系列里学到的短词不能仅凭前缀拆分生词；完整档位仍会阻止跨档。
                    .filter(|w| {
                        known
                            || p.family.is_empty()
                            || word == w.as_str()
                            || WORDS.tiers.contains(w)
                            || self
                                .rows
                                .iter()
                                .any(|(r, _, _)| r.family == p.family && r.tiers.contains(w))
                    })
                    .max_by_key(|w| w.len())
                else {
                    if known || p.family.is_empty() {
                        return None;
                    }
                    p.unknown = true;
                    break;
                };
                let canonical = WORDS.aliases.get(term).unwrap_or(term);
                if self.families.contains(canonical) && p.family.is_empty() {
                    p.family = canonical.clone();
                } else if self.terms.contains(term) {
                    p.tiers.push(term.clone());
                } else {
                    return None;
                }
                word = &word[term.len()..];
            }
        }
        p.tiers.sort();
        (!p.family.is_empty() || !p.tiers.is_empty()).then_some(p)
    }

    pub fn tier(&self, s: &str, term: &str) -> bool {
        let (base, _) = super::matching::normalized(s);
        family_word(&base)
            .and_then(|family| self.exact_only_tiers.get(family))
            .is_some_and(|tiers| tiers.contains(term))
            || self.parse(&base, false).is_some_and(|p| {
                self.rows
                    .iter()
                    .any(|(r, _, _)| r.family == p.family && r.tiers.iter().any(|w| w == term))
            })
    }

    pub fn lookup(&self, s: &str, table: &crate::PriceTable) -> Option<(usize, bool)> {
        let p = self.parse(s, false)?;
        let rows: Vec<_> = self
            .rows
            .iter()
            .filter(|(r, _, _)| {
                !r.family.is_empty()
                    && (p.family.is_empty() || r.family == p.family)
                    && p.tiers == r.tiers
            })
            .collect();
        let first = &rows.first()?.0.family;
        if rows.iter().any(|(r, _, _)| r.family != *first) {
            return None;
        }
        let version = if rows.iter().any(|(r, _, _)| r.version == p.version) {
            &p.version
        } else {
            let mut splits = rows
                .iter()
                .filter(|(r, _, _)| {
                    p.version.len() == 1
                        && r.version.iter().map(u32::to_string).collect::<String>()
                            == p.version[0].to_string()
                })
                .map(|(r, _, _)| &r.version);
            if let Some(v) = splits.next() {
                if splits.any(|other| other != v) {
                    return None;
                }
                v
            } else {
                if p.unknown || p.family.is_empty() {
                    return None;
                }
                let vs = rows
                    .iter()
                    .map(|(r, _, _)| &r.version)
                    .filter(|v| !v.is_empty());
                vs.clone()
                    .filter(|v| p.version.is_empty() || **v < p.version)
                    .max()
                    .or_else(|| vs.min())?
            }
        };
        let estimated = p.unknown
            || (&p.version != version
                && !(p.version.len() == 1
                    && version.iter().map(u32::to_string).collect::<String>()
                        == p.version[0].to_string()));

        let (_, i, _) = rows
            .iter()
            .copied()
            .filter(|(r, _, _)| &r.version == version)
            .min_by_key(|(parts, i, rank)| {
                let model = &table.models[*i];
                (
                    !model.provider.eq_ignore_ascii_case(&parts.family),
                    std::cmp::Reverse(*rank),
                    &model.id,
                )
            })?;
        Some((*i, estimated))
    }
}
