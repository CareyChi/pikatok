use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use jiff::civil::Date;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Words {
    aliases: HashMap<String, String>,
    tiers: Vec<String>,
    pub labels: Vec<String>,
    pub effort: Vec<String>,
}

impl Words {
    fn is_tier(&self, w: &str) -> bool {
        self.tiers.iter().any(|t| t == w)
    }

    fn is_label(&self, w: &str) -> bool {
        self.labels.iter().any(|l| l == w)
    }

    fn is_effort(&self, w: &str) -> bool {
        self.effort.iter().any(|e| e == w)
    }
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

struct Row {
    tiers: Vec<String>,
    version: Vec<u32>,
    model_idx: usize,
    rank: (bool, super::matching::RuleDate),
    raw_compact: String,
}

// Proof used only to resolve an otherwise ambiguous variant in favour of a
// default user model. In particular, concatenated digits alone are not proof.
#[derive(Clone, PartialEq, Eq)]
struct VariantPreference {
    signature: (String, Vec<String>, Vec<u32>),
    rank: (bool, super::matching::RuleDate),
    user: Option<usize>,
}

#[derive(Default)]
pub(crate) struct Index {
    forms: HashMap<String, Option<usize>>,
    by: HashMap<String, Vec<Row>>,
    family_terms: HashMap<String, HashSet<String>>,
    family_aliases: HashMap<String, Vec<String>>,
    exact_only_tiers: HashMap<String, HashSet<String>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AtomKind {
    Digits,
    Spec,
    Alpha,
}

struct Atom<'a> {
    word: &'a str,
    start: usize,
    end: usize,
    kind: AtomKind,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ItemKind {
    Num,
    Key,
    Family,
    Mark,
    Label,
    Noise,
}

struct Item<'a> {
    kind: ItemKind,
    word: &'a str,
    start: usize,
    end: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TierMatch {
    Strict,
    Loose,
}

struct Hypothesis<'s, 'x> {
    family: &'s str,
    quality: u8,
    hits: Vec<&'s Row>,
    estimated: bool,
    date: Option<&'x str>,
    noise_count: usize,
}

fn is_size_spec(block: &str) -> bool {
    let Some(body) = block.strip_suffix('b') else {
        return false;
    };
    if let Some((left, right)) = body.split_once('x') {
        return !left.is_empty()
            && !right.is_empty()
            && left.bytes().all(|b| b.is_ascii_digit())
            && right.bytes().all(|b| b.is_ascii_digit());
    }
    let digits = body.strip_prefix('a').unwrap_or(body);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

fn tokenize(s: &str) -> Vec<Atom<'_>> {
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii_alphanumeric() {
            i += 1;
            continue;
        }
        let block_start = i;
        while i < bytes.len() && bytes[i].is_ascii_alphanumeric() {
            i += 1;
        }
        let block = &s[block_start..i];
        if is_size_spec(block) {
            out.push(Atom {
                word: block,
                start: block_start,
                end: i,
                kind: AtomKind::Spec,
            });
            continue;
        }
        let mut j = block_start;
        while j < i {
            let start = j;
            let is_digit = bytes[j].is_ascii_digit();
            while j < i && bytes[j].is_ascii_digit() == is_digit {
                j += 1;
            }
            out.push(Atom {
                word: &s[start..j],
                start,
                end: j,
                kind: if is_digit {
                    AtomKind::Digits
                } else {
                    AtomKind::Alpha
                },
            });
        }
    }
    out
}

fn has_trailing_v(s: &str) -> bool {
    let bytes = s.as_bytes();
    for i in 1..bytes.len() {
        if bytes[i] == b'v'
            && bytes[i - 1].is_ascii_digit()
            && !bytes.get(i + 1).is_some_and(u8::is_ascii_alphanumeric)
        {
            return true;
        }
    }
    false
}

fn is_valid_date(w: &str) -> bool {
    match w.len() {
        8 if w.starts_with("20") => {
            let (Ok(year), Ok(month), Ok(day)) = (
                w[..4].parse::<i16>(),
                w[4..6].parse::<i8>(),
                w[6..8].parse::<i8>(),
            ) else {
                return false;
            };
            Date::new(year, month, day).is_ok()
        }
        4 => {
            let (Ok(month), Ok(day)) = (w[..2].parse::<i8>(), w[2..4].parse::<i8>()) else {
                return false;
            };
            Date::new(2000, month, day).is_ok()
        }
        _ => false,
    }
}

fn collapse_hyphen_dates(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if i + 10 <= bytes.len()
            && bytes[i] == b'2'
            && bytes[i + 1] == b'0'
            && bytes[i + 2].is_ascii_digit()
            && bytes[i + 3].is_ascii_digit()
            && bytes[i + 4] == b'-'
            && bytes[i + 5].is_ascii_digit()
            && bytes[i + 6].is_ascii_digit()
            && bytes[i + 7] == b'-'
            && bytes[i + 8].is_ascii_digit()
            && bytes[i + 9].is_ascii_digit()
            && (i == 0 || !bytes[i - 1].is_ascii_digit())
            && !bytes.get(i + 10).is_some_and(u8::is_ascii_digit)
        {
            let compact = format!("{}{}{}", &s[i..i + 4], &s[i + 5..i + 7], &s[i + 8..i + 10]);
            if is_valid_date(&compact) {
                out.push_str(&compact);
                i += 10;
                continue;
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

fn family_word(s: &str) -> Option<&str> {
    tokenize(s)
        .into_iter()
        .find(|a| {
            a.kind == AtomKind::Alpha
                && a.word != "v"
                && !WORDS.is_tier(a.word)
                && !WORDS.is_effort(a.word)
        })
        .map(|a| WORDS.aliases.get(a.word).map_or(a.word, String::as_str))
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

fn parse_known(
    s: &str,
    families: &HashSet<String>,
    terms: &HashSet<String>,
) -> Option<(String, Vec<String>, Vec<u32>)> {
    if !s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return None;
    }
    let mut family = String::new();
    let mut tiers = Vec::new();
    let mut version = Vec::new();
    for atom in tokenize(s) {
        match atom.kind {
            AtomKind::Spec => tiers.push(atom.word.to_owned()),
            AtomKind::Digits => version.push(atom.word.parse().ok()?),
            AtomKind::Alpha => {
                if atom.word == "v" {
                    continue;
                }
                let mut word = atom.word;
                while !word.is_empty() {
                    let term = families
                        .iter()
                        .chain(WORDS.aliases.keys())
                        .chain(terms)
                        .filter(|w| word.starts_with(w.as_str()))
                        .max_by_key(|w| w.len())?;
                    let canonical = WORDS.aliases.get(term).unwrap_or(term);
                    if families.contains(canonical) && family.is_empty() {
                        family = canonical.clone();
                    } else if terms.contains(term) {
                        tiers.push(term.clone());
                    } else {
                        return None;
                    }
                    word = &word[term.len()..];
                }
            }
        }
    }
    if family.is_empty() {
        return None;
    }
    if has_trailing_v(s) {
        tiers.push("v".to_owned());
    }
    tiers.sort();
    Some((family, tiers, version))
}

fn segment<'a>(w: &'a str, vocab: &HashSet<&str>) -> Option<Vec<&'a str>> {
    let n = w.len();
    let mut best: Vec<Option<Vec<&'a str>>> = vec![None; n + 1];
    best[0] = Some(Vec::new());
    for i in 0..n {
        let Some(prefix) = best[i].clone() else {
            continue;
        };
        for j in (i + 1)..=n {
            let t = &w[i..j];
            if (t.len() > 1 || t == w || t == "v")
                && vocab.contains(t)
                && best[j]
                    .as_ref()
                    .is_none_or(|cur| cur.len() > prefix.len() + 1)
            {
                let mut next = prefix.clone();
                next.push(t);
                best[j] = Some(next);
            }
        }
    }
    best.pop().flatten()
}

fn is_single_alpha_marker(t: &str) -> bool {
    t.len() == 1 && t.as_bytes()[0].is_ascii_alphabetic() && t != "v"
}

fn match_tiers(
    row_tiers: &[String],
    query_tiers: &[String],
    mark: &HashSet<&str>,
) -> Option<TierMatch> {
    let row_main = row_tiers.iter().filter(|t| !is_single_alpha_marker(t));
    let query_main = query_tiers.iter().filter(|t| !is_single_alpha_marker(t));
    if !row_main.eq(query_main) {
        return None;
    }
    let row_marks: HashSet<&str> = row_tiers
        .iter()
        .map(String::as_str)
        .filter(|t| is_single_alpha_marker(t))
        .collect();
    let mut query_marks: HashSet<&str> = mark.clone();
    query_marks.extend(
        query_tiers
            .iter()
            .map(String::as_str)
            .filter(|t| is_single_alpha_marker(t)),
    );
    if !query_marks.is_subset(&row_marks) {
        return None;
    }
    if row_marks.is_subset(&query_marks) {
        Some(TierMatch::Strict)
    } else {
        Some(TierMatch::Loose)
    }
}

fn concat_version(v: &[u32]) -> String {
    v.iter().map(u32::to_string).collect()
}

fn single_version(hits: &[&Row]) -> bool {
    let Some(first) = hits.first() else {
        return false;
    };
    hits.iter().all(|r| r.version == first.version)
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

    pub fn build(table: &crate::PriceTable, user_names: &HashMap<String, u8>) -> Self {
        let mut idx = Self::default();
        let mut families: HashSet<String> = HashSet::new();
        let mut terms: HashSet<String> = WORDS.tiers.iter().cloned().collect();
        let mut pending = Vec::new();
        let mut variant_names = Vec::new();
        for (i, m) in table.models.iter().enumerate() {
            if m.normalized_matches.is_empty() {
                // 仅精确匹配的正式 ID 也能证明同系列存在某档；不把它或其别名加入候选。
                let (id, _) = super::matching::normalized(&m.id.to_lowercase());
                if let Some(family) = family_word(&id) {
                    for atom in tokenize(&id) {
                        if atom.kind == AtomKind::Alpha && WORDS.is_effort(atom.word) {
                            idx.exact_only_tiers
                                .entry(family.to_owned())
                                .or_default()
                                .insert(atom.word.to_owned());
                        }
                    }
                }
                continue;
            }
            for name in std::iter::once(&m.id).chain(&m.normalized_matches) {
                let lower = name.to_lowercase();
                if user_names
                    .get(&super::matching::global_key(&lower))
                    .is_some_and(|rank| super::matching::normalized_priority(m) < *rank)
                {
                    continue;
                }
                if !user_names.is_empty() {
                    variant_names.push((lower.clone(), i));
                }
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
                let mut alpha = tokenize(&s)
                    .into_iter()
                    .filter(|a| a.kind == AtomKind::Alpha && a.word != "v")
                    .map(|a| a.word);
                if let Some(first) = alpha.next() {
                    if !WORDS.is_tier(first) {
                        families.insert(
                            WORDS
                                .aliases
                                .get(first)
                                .map_or(first, String::as_str)
                                .to_owned(),
                        );
                    }
                    terms.extend(alpha.map(str::to_owned));
                    let rank = super::matching::fallback_rank(&lower, &s, date);
                    let raw_compact = lower.replace('-', "");
                    pending.push((s, i, rank, raw_compact));
                }
            }
        }
        // A reversed or concatenated variant may collide even when the two
        // spelling keys differ. Prefer a single default user model only if
        // every candidate has the same parsed family, tiers, ordered version
        // and date rank. Leave genuine ambiguity (including multiple user
        // models) intact.
        let mut preferences = HashMap::<String, Option<VariantPreference>>::new();
        for (lower, i) in variant_names {
            let variants = forms(&lower);
            if !variants
                .iter()
                .any(|form| idx.forms.get(form) == Some(&None))
            {
                continue;
            }
            let (s, date) = super::matching::normalized(&lower);
            let proof = parse_known(&s, &families, &terms).map(|signature| VariantPreference {
                signature,
                rank: super::matching::fallback_rank(&lower, &s, date),
                user: table.models[i].user_override.then_some(i),
            });
            for form in variants {
                if idx.forms.get(&form) != Some(&None) {
                    continue;
                }
                preferences
                    .entry(form)
                    .and_modify(|previous| {
                        if let (Some(old), Some(new)) = (&mut *previous, &proof)
                            && old.signature == new.signature
                            && old.rank == new.rank
                            && (old.user.is_none() || new.user.is_none() || old.user == new.user)
                        {
                            old.user = old.user.or(new.user);
                        } else {
                            *previous = None;
                        }
                    })
                    .or_insert_with(|| proof.clone());
            }
        }
        for (form, proof) in preferences {
            if let Some(user) = proof.and_then(|p| p.user) {
                idx.forms.insert(form, Some(user));
            }
        }
        let mut seen: HashMap<(String, usize), usize> = HashMap::new();
        for (s, i, rank, raw_compact) in pending {
            let Some((family, tiers, version)) = parse_known(&s, &families, &terms) else {
                continue;
            };
            let rows = idx.by.entry(family.clone()).or_default();
            if let Some(&pos) = seen.get(&(s.clone(), i)) {
                if rank > rows[pos].rank {
                    rows[pos].rank = rank;
                    rows[pos].raw_compact = raw_compact;
                }
                continue;
            }
            seen.insert((s, i), rows.len());
            rows.push(Row {
                tiers,
                version,
                model_idx: i,
                rank,
                raw_compact,
            });
        }
        for (family, rows) in &idx.by {
            let ft = idx.family_terms.entry(family.clone()).or_default();
            for row in rows {
                ft.extend(row.tiers.iter().cloned());
            }
            let mut aliases = vec![family.clone()];
            for (alias, target) in &WORDS.aliases {
                if target == family && alias != family {
                    aliases.push(alias.clone());
                }
            }
            aliases.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
            idx.family_aliases.insert(family.clone(), aliases);
        }
        idx
    }

    fn family_has_tier(&self, family: &str, term: &str) -> bool {
        self.family_terms
            .get(family)
            .is_some_and(|ft| ft.contains(term))
            || self
                .exact_only_tiers
                .get(family)
                .is_some_and(|ft| ft.contains(term))
    }

    fn hyp<'s, 'x>(
        &'s self,
        atoms: &[Atom<'x>],
        x: &'x str,
        family: &'s str,
        synthetic_family: bool,
    ) -> Option<Hypothesis<'s, 'x>> {
        let rows = self.by.get(family)?;
        let names = self.family_aliases.get(family)?;
        let ft = self.family_terms.get(family);
        let mut vocab: HashSet<&str> = HashSet::new();
        vocab.extend(names.iter().map(String::as_str));
        vocab.extend(WORDS.tiers.iter().map(String::as_str));
        if let Some(ft) = ft {
            vocab.extend(ft.iter().map(String::as_str));
        }
        if let Some(exact_ft) = self.exact_only_tiers.get(family) {
            vocab.extend(exact_ft.iter().map(String::as_str));
        }
        vocab.insert("v");

        let mut fi: Option<usize> = synthetic_family.then_some(0);
        let mut noise = false;
        let mut keys: Vec<String> = Vec::new();
        let mut mark: HashSet<&str> = HashSet::new();
        let mut items: Vec<Item<'x>> =
            Vec::with_capacity(atoms.len() + usize::from(synthetic_family));
        if synthetic_family {
            items.push(Item {
                kind: ItemKind::Family,
                word: "",
                start: 0,
                end: 0,
            });
        }

        for (idx_in_atoms, atom) in atoms.iter().enumerate() {
            let n = idx_in_atoms + usize::from(synthetic_family);
            match atom.kind {
                AtomKind::Digits => {
                    items.push(Item {
                        kind: ItemKind::Num,
                        word: atom.word,
                        start: atom.start,
                        end: atom.end,
                    });
                    continue;
                }
                AtomKind::Spec => {
                    keys.push(atom.word.to_owned());
                    items.push(Item {
                        kind: ItemKind::Key,
                        word: atom.word,
                        start: atom.start,
                        end: atom.end,
                    });
                    continue;
                }
                AtomKind::Alpha => {}
            }
            let w = atom.word;
            let nxt = idx_in_atoms + 1 < atoms.len()
                && atoms[idx_in_atoms + 1].start == atom.end
                && atoms[idx_in_atoms + 1].kind == AtomKind::Digits;
            let prv = idx_in_atoms > 0
                && atoms[idx_in_atoms - 1].end == atom.start
                && atoms[idx_in_atoms - 1].kind == AtomKind::Digits;
            if WORDS.is_label(w) {
                items.push(Item {
                    kind: ItemKind::Label,
                    word: w,
                    start: atom.start,
                    end: atom.end,
                });
                continue;
            }
            let parts = if vocab.contains(w) {
                Some(vec![w])
            } else {
                segment(w, &vocab)
            };
            let Some(parts) = parts else {
                if fi.is_none()
                    && let Some(embedded) = names
                        .iter()
                        .filter(|t| t.len() >= 4 && w.contains(t.as_str()))
                        .max_by(|a, b| a.len().cmp(&b.len()).then_with(|| b.cmp(a)))
                {
                    fi = Some(n);
                    noise = true;
                    let rest = w.replacen(embedded.as_str(), "", 1);
                    let rest = if rest == "v" { "" } else { rest.as_str() };
                    if !rest.is_empty() {
                        if vocab.contains(rest) {
                            keys.push(rest.to_owned());
                        } else if let Some(tier) = WORDS
                            .tiers
                            .iter()
                            .filter(|t| {
                                t.len() >= 4
                                    && (rest.starts_with(t.as_str()) || rest.ends_with(t.as_str()))
                            })
                            .max_by(|a, b| a.len().cmp(&b.len()).then_with(|| b.cmp(a)))
                        {
                            keys.push(tier.clone());
                        }
                    }
                    items.push(Item {
                        kind: ItemKind::Family,
                        word: w,
                        start: atom.start,
                        end: atom.end,
                    });
                    continue;
                }
                let min_tier_len = if fi.is_some() { 3 } else { 4 };
                if WORDS.tiers.iter().any(|t| {
                    t.len() >= min_tier_len
                        && (w.starts_with(t.as_str()) || w.ends_with(t.as_str()))
                }) {
                    return None;
                }
                if WORDS.is_effort(w) {
                    items.push(Item {
                        kind: ItemKind::Label,
                        word: w,
                        start: atom.start,
                        end: atom.end,
                    });
                    continue;
                }
                noise = true;
                items.push(Item {
                    kind: ItemKind::Noise,
                    word: w,
                    start: atom.start,
                    end: atom.end,
                });
                continue;
            };

            let mut kind = ItemKind::Key;
            for t in parts {
                if names.iter().any(|name| name == t) {
                    if fi.is_none() {
                        fi = Some(n);
                        kind = ItemKind::Family;
                    }
                } else if t == "v" {
                    if prv {
                        keys.push("v".to_owned());
                    }
                    kind = ItemKind::Mark;
                } else if t.len() == 1 && nxt && ft.is_some_and(|set| set.contains(t)) {
                    mark.insert(t);
                    kind = ItemKind::Mark;
                } else if WORDS.is_effort(t) && !self.family_has_tier(family, t) {
                    kind = ItemKind::Label;
                } else if t.len() == 1 && !prv && !nxt && ft.is_some_and(|set| set.contains(t)) {
                    noise = true;
                } else {
                    keys.push(t.to_owned());
                }
            }
            items.push(Item {
                kind,
                word: w,
                start: atom.start,
                end: atom.end,
            });
        }

        let fi = fi?;

        // 数字分组与日期提取
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum GroupState {
            None,
            Drop,
            Active(usize),
        }
        let mut groups: Vec<(usize, Vec<u32>)> = Vec::new();
        let mut state = GroupState::None;
        let mut date: Option<&'x str> = None;
        let mut long_number = false;
        for (n, item) in items.iter().enumerate() {
            if item.kind != ItemKind::Num {
                state = GroupState::None;
                continue;
            }
            if is_valid_date(item.word) {
                date = Some(item.word);
                state = GroupState::None;
                continue;
            }
            let glued = n > 0
                && !(synthetic_family && n == 1)
                && items[n - 1].end == item.start
                && items[n - 1].kind == ItemKind::Noise
                && (items[n - 1].word.len() > 1 || n < fi);
            let dot = n > 0
                && !(synthetic_family && n == 1)
                && items[n - 1].kind == ItemKind::Num
                && &x[items[n - 1].end..item.start] == ".";
            if glued {
                noise = true;
                state = GroupState::Drop;
                continue;
            }
            if state == GroupState::Drop {
                if dot {
                    continue;
                }
                state = GroupState::None;
            }
            // 非合法日期且不紧贴杂音的 4 位及以上裸数字视为杂音；位于系列之后时仅允许版本吻合。
            if item.word.len() >= 4 {
                noise = true;
                state = GroupState::None;
                if n > fi {
                    long_number = true;
                }
                continue;
            }
            let val: u32 = item.word.parse().ok()?;
            match state {
                GroupState::Active(idx) => groups[idx].1.push(val),
                GroupState::None | GroupState::Drop => {
                    let idx = groups.len();
                    groups.push((n, vec![val]));
                    state = GroupState::Active(idx);
                }
            }
        }

        let noise_count = items.iter().filter(|it| it.kind == ItemKind::Noise).count();
        let aft: Vec<&[u32]> = groups
            .iter()
            .filter(|(n, _)| *n > fi)
            .map(|(_, g)| g.as_slice())
            .collect();
        let bef: Vec<&[u32]> = groups
            .iter()
            .filter(|(n, _)| *n < fi)
            .map(|(_, g)| g.as_slice())
            .collect();
        if !aft.is_empty() && !bef.is_empty() {
            noise = true;
        }
        let active = if !aft.is_empty() { aft } else { bef };

        // 单字母系列必须同时带有版本或档位。
        if family.len() == 1 && active.is_empty() && keys.is_empty() {
            return None;
        }

        keys.sort();
        let candidates: Vec<(&Row, TierMatch)> = rows
            .iter()
            .filter_map(|row| Some((row, match_tiers(&row.tiers, &keys, &mark)?)))
            .collect();
        if candidates.is_empty() {
            return None;
        }
        let strict: Vec<&Row> = candidates
            .iter()
            .filter(|(_, m)| *m == TierMatch::Strict)
            .map(|(r, _)| *r)
            .collect();
        let (st, loose) = if !strict.is_empty() {
            (strict, false)
        } else {
            (candidates.iter().map(|(r, _)| *r).collect(), true)
        };

        for g in &active {
            let mut hits: Vec<&Row> = st.iter().copied().filter(|r| r.version == *g).collect();
            if hits.is_empty() && g.len() == 1 {
                let joined = g[0].to_string();
                hits = st
                    .iter()
                    .copied()
                    .filter(|r| r.version.len() > 1 && concat_version(&r.version) == joined)
                    .collect();
            }
            if !hits.is_empty() {
                if !single_version(&hits) {
                    return None;
                }
                return Some(Hypothesis {
                    family,
                    quality: 2,
                    hits,
                    estimated: noise || loose || active.len() > 1,
                    date,
                    noise_count,
                });
            }
        }
        if !loose {
            let loose_rows: Vec<&Row> = candidates
                .iter()
                .filter(|(_, m)| *m == TierMatch::Loose)
                .map(|(r, _)| *r)
                .collect();
            for g in &active {
                let hits: Vec<&Row> = loose_rows
                    .iter()
                    .copied()
                    .filter(|r| r.version == *g)
                    .collect();
                if !hits.is_empty() && single_version(&hits) {
                    return Some(Hypothesis {
                        family,
                        quality: 2,
                        hits,
                        estimated: true,
                        date,
                        noise_count,
                    });
                }
            }
        }
        if loose || long_number {
            return None;
        }
        if active.is_empty() {
            let hits: Vec<&Row> = st
                .iter()
                .copied()
                .filter(|r| r.version.is_empty())
                .collect();
            if !hits.is_empty() {
                return Some(Hypothesis {
                    family,
                    quality: 2,
                    hits,
                    estimated: noise,
                    date,
                    noise_count,
                });
            }
        }

        let vs: Vec<&[u32]> = st
            .iter()
            .map(|r| r.version.as_slice())
            .filter(|v| !v.is_empty())
            .collect();
        if vs.is_empty() {
            return None;
        }
        let target = active.iter().copied().find(|g| g[0] < 100);
        let best_version = vs
            .iter()
            .copied()
            .filter(|v| target.is_none_or(|g| *v < g))
            .max()
            .or_else(|| vs.iter().copied().min())?;
        let hits: Vec<&Row> = st
            .iter()
            .copied()
            .filter(|r| r.version.as_slice() == best_version)
            .collect();
        Some(Hypothesis {
            family,
            quality: 1,
            hits,
            estimated: true,
            date,
            noise_count,
        })
    }

    fn resolve_hypothesis<'a>(
        &'a self,
        tail: &str,
    ) -> Option<(String, Vec<&'a Row>, bool, Option<String>)> {
        let mut x = tail.replace(['_', ' '], "-");
        if !x
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
        {
            return None;
        }
        x = collapse_hyphen_dates(&x);
        let atoms = tokenize(&x);
        if atoms.is_empty() {
            return None;
        }
        let joined: String = atoms.iter().map(|a| a.word).collect();
        let word_set: HashSet<&str> = atoms.iter().map(|a| a.word).collect();

        let has_multi_family = self.family_aliases.iter().any(|(fam, aliases)| {
            fam.len() > 1
                && !WORDS.is_label(fam)
                && aliases.iter().any(|a| {
                    word_set.contains(a.as_str()) || (a.len() >= 4 && joined.contains(a.as_str()))
                })
        });

        let mut results: Vec<Hypothesis<'_, '_>> = Vec::new();
        for (fam, aliases) in &self.family_aliases {
            if fam.is_empty() || WORDS.is_label(fam) {
                continue;
            }
            if fam.len() == 1 && has_multi_family {
                continue;
            }
            if !aliases.iter().any(|a| joined.contains(a.as_str())) {
                continue;
            }
            if let Some(h) = self.hyp(&atoms, &x, fam, false) {
                results.push(h);
            }
        }

        if !results.is_empty() {
            let best_key = results
                .iter()
                .map(|r| (r.quality, Reverse(r.noise_count)))
                .max()?;
            let winners: Vec<_> = results
                .into_iter()
                .filter(|r| (r.quality, Reverse(r.noise_count)) == best_key)
                .collect();
            if winners.len() != 1 {
                return None;
            }
            let winner = winners.into_iter().next()?;
            return Some((
                winner.family.to_owned(),
                winner.hits,
                winner.estimated,
                winner.date.map(str::to_owned),
            ));
        }

        // 省略系列：仅当名称不含任何已知多字母系列，且档位词只属于一个系列、版本吻合时才匹配。
        if has_multi_family || self.has_segmented_multi_family(&atoms) {
            return None;
        }
        let tier_words: HashSet<&str> = atoms
            .iter()
            .filter(|a| a.kind == AtomKind::Alpha && WORDS.is_tier(a.word))
            .map(|a| a.word)
            .collect();
        if tier_words.is_empty() {
            return None;
        }
        let mut matched_family: Option<&str> = None;
        for (fam, rows) in &self.by {
            if !self
                .family_terms
                .get(fam)
                .is_some_and(|ft| tier_words.iter().all(|t| ft.contains(*t)))
            {
                continue;
            }
            if rows
                .iter()
                .any(|r| tier_words.iter().all(|t| r.tiers.iter().any(|rt| rt == t)))
            {
                if matched_family.is_some() {
                    return None;
                }
                matched_family = Some(fam.as_str());
            }
        }
        let fam = matched_family?;
        let winner = self.hyp(&atoms, &x, fam, true)?;
        if winner.quality != 2 {
            return None;
        }
        Some((
            winner.family.to_owned(),
            winner.hits,
            winner.estimated,
            winner.date.map(str::to_owned),
        ))
    }

    fn has_segmented_multi_family(&self, atoms: &[Atom<'_>]) -> bool {
        self.family_aliases.iter().any(|(fam, aliases)| {
            if fam.len() <= 1 || WORDS.is_label(fam) {
                return false;
            }
            if !atoms.iter().any(|atom| {
                atom.kind == AtomKind::Alpha
                    && aliases.iter().any(|a| atom.word.contains(a.as_str()))
            }) {
                return false;
            }
            let mut vocab: HashSet<&str> = HashSet::new();
            vocab.extend(aliases.iter().map(String::as_str));
            vocab.extend(WORDS.tiers.iter().map(String::as_str));
            if let Some(ft) = self.family_terms.get(fam) {
                vocab.extend(ft.iter().map(String::as_str));
            }
            atoms.iter().any(|atom| {
                atom.kind == AtomKind::Alpha
                    && aliases.iter().any(|a| atom.word.contains(a.as_str()))
                    && segment(atom.word, &vocab).is_some()
            })
        })
    }

    pub fn tier(&self, s: &str, term: &str) -> bool {
        let (base, _) = super::matching::normalized(s);
        if family_word(&base).is_some_and(|family| self.family_has_tier(family, term)) {
            return true;
        }
        let tail = s.rsplit('/').next().unwrap_or(s);
        self.resolve_hypothesis(tail)
            .is_some_and(|(family, _, _, _)| self.family_has_tier(&family, term))
    }

    pub fn lookup(&self, tail: &str, table: &crate::PriceTable) -> Option<(usize, bool)> {
        let (family, hits, mut estimated, date) = self.resolve_hypothesis(tail)?;
        let pool: Vec<&Row> = if let Some(ref d) = date {
            let dated: Vec<&Row> = hits
                .iter()
                .copied()
                .filter(|r| {
                    r.raw_compact.contains(d.as_str())
                        || table.models[r.model_idx]
                            .id
                            .to_lowercase()
                            .replace('-', "")
                            .contains(d.as_str())
                })
                .collect();
            if dated.is_empty() {
                estimated = true;
                hits
            } else {
                dated
            }
        } else {
            hits
        };
        let preferred: std::collections::BTreeSet<_> = pool
            .iter()
            .filter(|row| table.models[row.model_idx].user_override)
            .map(|row| (row.tiers.as_slice(), row.version.as_slice(), row.rank))
            .collect();
        let best = pool
            .iter()
            .copied()
            .filter(|row| {
                table.models[row.model_idx].user_override
                    || !preferred.contains(&(
                        row.tiers.as_slice(),
                        row.version.as_slice(),
                        row.rank,
                    ))
            })
            .min_by_key(|row| {
                let model = &table.models[row.model_idx];
                (
                    !model.provider.eq_ignore_ascii_case(&family),
                    Reverse(row.rank),
                    !model.default_match,
                    &model.id,
                )
            })?;
        Some((best.model_idx, estimated))
    }
}
