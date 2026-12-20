//! 单写事务内按来源合并会话元数据；不依赖是否已有用量。
use crate::StoreError;
use model::SessionInfo;
use rusqlite::{Transaction, params};
use std::collections::BTreeSet;

pub(crate) fn write_infos(
    tx: &Transaction<'_>,
    file: i64,
    plugin: &str,
    infos: &[SessionInfo],
) -> Result<bool, StoreError> {
    if infos.is_empty() {
        return Ok(false);
    }
    let mut upsert=tx.prepare_cached(
        "INSERT INTO session_info_sources(file_id,plugin_id,session,title,title_ts,prompt,parent)
         VALUES (?1,?2,?3,?4,?5,?6,?7)
         ON CONFLICT(file_id,session) DO UPDATE SET
           title=CASE WHEN excluded.title IS NOT NULL AND (title_ts IS NULL OR excluded.title_ts >= title_ts)
                      THEN excluded.title ELSE title END,
           title_ts=CASE WHEN excluded.title IS NOT NULL AND (title_ts IS NULL OR excluded.title_ts >= title_ts)
                      THEN excluded.title_ts ELSE title_ts END,
           title_seq=CASE WHEN excluded.title IS NOT NULL AND (title_ts IS NULL OR excluded.title_ts >= title_ts)
                      THEN excluded.seq ELSE title_seq END,
           prompt=coalesce(prompt,excluded.prompt),
           prompt_seq=CASE WHEN prompt IS NULL AND excluded.prompt IS NOT NULL THEN excluded.seq ELSE prompt_seq END,
           parent=coalesce(excluded.parent,parent),
           parent_seq=CASE WHEN excluded.parent IS NOT NULL THEN excluded.seq ELSE parent_seq END")?;
    let mut keys = BTreeSet::new();
    for info in infos {
        if info.plugin_id != plugin {
            return Err(StoreError::FileScopeMismatch);
        }
        let title = info
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let prompt = info.prompt.as_deref().and_then(model::prompt_preview);
        let parent = info.parent.as_deref().filter(|s| !s.trim().is_empty());
        if info.session.is_empty() || (title.is_none() && prompt.is_none() && parent.is_none()) {
            continue;
        }
        upsert.execute(params![
            file,
            plugin,
            info.session,
            title,
            title.and(info.time).map(|t| t.as_millisecond()),
            prompt,
            parent
        ])?;
        keys.insert(info.session.as_str());
    }
    let mut changed = false;
    for session in keys {
        changed |= refresh(tx, plugin, session)?;
    }
    Ok(changed)
}

fn refresh(tx: &Transaction<'_>, plugin: &str, session: &str) -> Result<bool, StoreError> {
    let mut stmt=tx.prepare_cached(
        "WITH src AS MATERIALIZED (SELECT * FROM session_info_sources WHERE plugin_id=?1 AND session=?2),
         t AS (SELECT title,title_ts FROM src WHERE title IS NOT NULL
               ORDER BY title_ts DESC,coalesce(title_seq,seq) DESC LIMIT 1)
         INSERT INTO session_info(plugin_id,session,title,title_ts,prompt,parent)
         SELECT ?1,?2,(SELECT title FROM t),(SELECT title_ts FROM t),
            (SELECT prompt FROM src WHERE prompt IS NOT NULL ORDER BY coalesce(prompt_seq,seq) LIMIT 1),
            (SELECT parent FROM src WHERE parent IS NOT NULL ORDER BY coalesce(parent_seq,seq) DESC LIMIT 1)
         WHERE EXISTS (SELECT 1 FROM src)
         ON CONFLICT(plugin_id,session) DO UPDATE SET title=excluded.title,title_ts=excluded.title_ts,
           prompt=excluded.prompt,parent=excluded.parent
         WHERE (title,title_ts,prompt,parent) IS NOT (excluded.title,excluded.title_ts,excluded.prompt,excluded.parent)")?;
    Ok(stmt.execute(params![plugin, session])? != 0)
}

pub(crate) fn reset_file_infos(tx: &Transaction<'_>, file: i64) -> Result<(), StoreError> {
    let keys = tx
        .prepare_cached("SELECT plugin_id,session FROM session_info_sources WHERE file_id=?1")?
        .query_map([file], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if keys.is_empty() {
        return Ok(());
    }
    tx.execute("DELETE FROM session_info_sources WHERE file_id=?1", [file])?;
    for (plugin, session) in keys {
        tx.execute(
            "DELETE FROM session_info WHERE plugin_id=?1 AND session=?2",
            params![plugin, session],
        )?;
        refresh(tx, &plugin, &session)?;
    }
    Ok(())
}

#[derive(Default)]
pub(crate) struct Names {
    plugins: std::collections::HashMap<String, PluginNames>,
}
#[derive(Default)]
struct PluginNames {
    nodes: std::collections::HashMap<String, Node>,
    // 空值表示进入循环，不能把其中任一节点误当根。
    roots: std::collections::HashMap<String, Option<String>>,
}
struct Node {
    title: Option<String>,
    prompt: Option<String>,
    parent: Option<String>,
}
impl Names {
    pub fn add(
        &mut self,
        plugin: &str,
        id: &str,
        title: Option<String>,
        prompt: Option<String>,
        parent: Option<String>,
    ) {
        self.plugins
            .entry(plugin.to_owned())
            .or_default()
            .nodes
            .insert(
                id.to_owned(),
                Node {
                    title,
                    prompt,
                    parent,
                },
            );
    }
    pub fn resolve(&mut self, plugin: &str, id: &str) -> (Option<String>, bool) {
        let Some(p) = self.plugins.get_mut(plugin) else {
            return (None, false);
        };
        let Some(node) = p.nodes.get(id) else {
            return (None, false);
        };
        if node.title.is_some() {
            return (node.title.clone(), false);
        }
        if node.parent.is_none() {
            return (node.prompt.clone(), false);
        }
        let root = p.root(id);
        match root {
            Some(root) if root != id => {
                let label = p
                    .nodes
                    .get(&root)
                    .and_then(|n| n.title.as_ref().or(n.prompt.as_ref()))
                    .cloned()
                    .unwrap_or(root);
                (Some(label), true)
            }
            _ => (p.nodes.get(id).and_then(|n| n.prompt.clone()), false),
        }
    }
}
impl PluginNames {
    fn root(&mut self, id: &str) -> Option<String> {
        let mut cursor = id;
        let mut path = std::collections::HashSet::new();
        let root = loop {
            if let Some(root) = self.roots.get(cursor) {
                break root.clone();
            }
            if !path.insert(cursor) {
                break None;
            }
            let Some(next) = self.nodes.get(cursor).and_then(|n| n.parent.as_deref()) else {
                break Some(cursor.to_owned());
            };
            cursor = next;
        };
        for el in path {
            self.roots.insert(el.to_owned(), root.clone());
        }
        root
    }
}

pub(crate) const PARENT_EDGES: &str =
    "SELECT i.plugin_id,i.parent FROM needed k JOIN session_info i
             ON i.plugin_id=k.plugin_id AND i.session=k.session WHERE i.parent IS NOT NULL";
pub(crate) const BEST_TITLE: &str =
    "CASE WHEN i.title IS NOT NULL AND (u.ts IS NULL OR i.title_ts >= u.ts)
                     THEN i.title ELSE coalesce(u.session_title,i.title) END";
pub(crate) const NAME_JOINS: &str =
    "LEFT JOIN session_info i ON i.plugin_id=k.plugin_id AND i.session=k.session
         LEFT JOIN usage_events u ON u.id=(
             SELECT t.id FROM usage_events t WHERE t.plugin_id=k.plugin_id AND t.session=k.session
               AND t.session_title IS NOT NULL AND trim(t.session_title) <> ''
               ORDER BY t.ts DESC,t.id DESC LIMIT 1)";

impl Names {
    pub(super) fn for_page(
        db: &rusqlite::Connection,
        rows: &[crate::LedgerRow],
    ) -> Result<Self, StoreError> {
        let keys: BTreeSet<_> = rows
            .iter()
            .filter_map(|r| Some((&r.plugin_id, r.session.as_ref()?)))
            .collect();
        let mut names = Self::default();
        if keys.is_empty() {
            return Ok(names);
        }
        let keys = serde_json::json!(keys).to_string();
        let sql=format!("WITH RECURSIVE needed(plugin_id,session) AS (
              SELECT json_extract(value,'$[0]'),json_extract(value,'$[1]') FROM json_each(?1) UNION {PARENT_EDGES})
              SELECT k.plugin_id,k.session,{BEST_TITLE},i.prompt,i.parent FROM needed k {NAME_JOINS}");
        let mut stmt = db.prepare_cached(&sql)?;
        let mut found = stmt.query([keys])?;
        while let Some(r) = found.next()? {
            names.add(
                &r.get::<_, String>(0)?,
                &r.get::<_, String>(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
            );
        }
        Ok(names)
    }
}
