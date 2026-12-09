//! `explain_code`: the deterministic understanding of a repository, directory, file or symbol (plan section 6): the
//! digest of `kg_modules` (counts, languages, entry points, dependencies in both directions), its top symbols and the
//! doc sections that mention them, and the model summary when there is one. What agents learned (memories) is the
//! server's to add.
use super::graph::{self, Resolved, doc_refs};
use super::{DocRef, Error, SYMBOL_COLS, SYMBOL_FROM, Symbol, SymbolDetail, escape_like};
use anyhow::Result;
use serde_json::{Value, json};
use sqlx::PgConnection;
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

/// Children listed at most.
pub const CHILDREN: usize = 50;
const TOP: i64 = 15;
const DOCS: i64 = 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExplainKind {
    Repo,
    Module,
    File,
    Symbol,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChildKind {
    Module,
    File,
}

/// A sub-directory or a file directly in the target directory.
#[derive(Clone, Debug, PartialEq)]
pub struct Child {
    pub path: String,
    pub kind: ChildKind,
    pub files: i32,
    pub symbols: i32,
    pub lines: i32,
}

#[derive(Clone, Debug)]
pub struct Explain {
    /// `""` for the repository, else the directory or file path, or the symbol's qual.
    pub target: String,
    pub kind: ExplainKind,
    /// The model summary of a module (`kg_modules.summary`), when one was written.
    pub summary: Option<String>,
    pub summary_model: Option<String>,
    pub files: i32,
    pub symbols: i32,
    pub lines: i32,
    /// `{"rust": 31, "markdown": 4}`
    pub langs: Value,
    /// The most important symbols (PageRank), at most 15.
    pub top: Vec<Symbol>,
    /// Digest values as stored: routes, mains, symbols called from other modules; `[{path, calls}]` both ways.
    pub entry: Value,
    pub deps: Value,
    pub used_by: Value,
    /// Sub-directories, then files, at most [`CHILDREN`].
    pub children: Vec<Child>,
    pub more_children: bool,
    /// The module's own docs, then the sections that mention its top symbols, at most 20.
    pub docs: Vec<DocRef>,
    /// For a symbol target.
    pub symbol: Option<Box<SymbolDetail>>,
}

fn norm_target(t: &str) -> String {
    let t = t.trim().trim_start_matches("./").trim_matches('/');
    if t == "." {
        String::new()
    } else {
        t.to_string()
    }
}

#[allow(clippy::type_complexity)]
type ModuleRow = (
    i32,
    i32,
    i32,
    Value,
    Value,
    Value,
    Value,
    Value,
    Value,
    Option<String>,
    Option<String>,
);

async fn tops(db: &mut PgConnection, repo: Uuid, digest_top: &Value) -> Result<Vec<Symbol>> {
    let quals: Vec<String> = digest_top
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t["qual"].as_str().map(str::to_string))
        .collect();
    if quals.is_empty() {
        return Ok(vec![]);
    }
    let sql = format!(
        "select {SYMBOL_COLS} from {SYMBOL_FROM} where n.repo_id = $1 and n.qual = any($2)"
    );
    let rows: Vec<Symbol> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(repo)
        .bind(&quals)
        .fetch_all(&mut *db)
        .await?;
    let mut by: HashMap<&str, &Symbol> = HashMap::new();
    for r in &rows {
        by.entry(r.qual.as_str()).or_insert(r);
    }
    Ok(quals
        .iter()
        .filter_map(|q| by.get(q.as_str()).map(|s| (*s).clone()))
        .collect())
}

/// The digest's `docs` (`[{qual, heading}]`), then the sections that mention `top`, deduplicated.
async fn docs_for(
    db: &mut PgConnection,
    repo: Uuid,
    digest_docs: &Value,
    top: &[Symbol],
) -> Result<Vec<DocRef>> {
    let quals: Vec<String> = digest_docs
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t["qual"].as_str().map(str::to_string))
        .collect();
    let mut out: Vec<DocRef> = Vec::new();
    if !quals.is_empty() {
        let sql = format!(
            "select {SYMBOL_COLS}, ch.heading from {SYMBOL_FROM}
               left join lateral (select heading from kg_chunks where node_id = n.id order by id limit 1) ch on true
              where n.repo_id = $1 and n.qual = any($2)"
        );
        let rows: Vec<DocRef> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(repo)
            .bind(&quals)
            .fetch_all(&mut *db)
            .await?;
        let order: HashMap<&str, usize> = quals
            .iter()
            .enumerate()
            .map(|(i, q)| (q.as_str(), i))
            .collect();
        out = rows;
        out.sort_by_key(|d| {
            (
                order
                    .get(d.section.qual.as_str())
                    .copied()
                    .unwrap_or(usize::MAX),
                d.section.id,
            )
        });
    }
    let ids: Vec<i64> = top.iter().map(|s| s.id).collect();
    out.extend(doc_refs(db, repo, &ids, DOCS).await?);
    let mut seen = HashSet::new();
    out.retain(|d| seen.insert(d.section.id));
    out.truncate(DOCS as usize);
    Ok(out)
}

async fn children(db: &mut PgConnection, repo: Uuid, dir: &str) -> Result<(Vec<Child>, bool)> {
    let prefix = if dir.is_empty() {
        String::new()
    } else {
        format!("{dir}/")
    };
    let like = format!("{}%", escape_like(&prefix));
    let want = (CHILDREN + 1) as i64;
    // Sub-directories: a module whose path is `dir/<one segment>`.
    let mods: Vec<(String, i32, i32, i32)> = sqlx::query_as(
        "select path, files, symbols, lines from kg_modules
          where repo_id = $1 and path <> '' and path like $2 escape '\\'
            and position('/' in substr(path, $3)) = 0
          order by path collate \"C\" limit $4",
    )
    .bind(repo)
    .bind(&like)
    .bind(prefix.chars().count() as i32 + 1)
    .bind(want)
    .fetch_all(&mut *db)
    .await?;
    let files: Vec<(String, i32, i64)> = sqlx::query_as(
        "select f.path, f.lines,
                (select count(*) from kg_nodes n where n.file_id = f.id and n.kind not in ('file', 'doc', 'section'))
           from kg_files f
          where f.repo_id = $1 and f.path like $2 escape '\\' and position('/' in substr(f.path, $3)) = 0
          order by f.path collate \"C\" limit $4",
    )
    .bind(repo)
    .bind(&like)
    .bind(prefix.chars().count() as i32 + 1)
    .bind(want)
    .fetch_all(&mut *db)
    .await?;
    let mut out: Vec<Child> = mods
        .into_iter()
        .map(|(path, files, symbols, lines)| Child {
            path,
            kind: ChildKind::Module,
            files,
            symbols,
            lines,
        })
        .collect();
    out.extend(files.into_iter().map(|(path, lines, symbols)| Child {
        path,
        kind: ChildKind::File,
        files: 1,
        symbols: symbols as i32,
        lines,
    }));
    let more = out.len() > CHILDREN;
    out.truncate(CHILDREN);
    Ok((out, more))
}

async fn module(db: &mut PgConnection, repo: Uuid, path: &str) -> Result<Option<Explain>> {
    let row: Option<ModuleRow> = sqlx::query_as(
        "select files, symbols, lines, langs, top, entry, deps, used_by, docs, summary, summary_model
           from kg_modules where repo_id = $1 and path = $2",
    )
    .bind(repo)
    .bind(path)
    .fetch_optional(&mut *db)
    .await?;
    let Some((
        files,
        symbols,
        lines,
        langs,
        top,
        entry,
        deps,
        used_by,
        docs,
        summary,
        summary_model,
    )) = row
    else {
        return Ok(None);
    };
    let top = tops(db, repo, &top).await?;
    let docs = docs_for(db, repo, &docs, &top).await?;
    let (children, more_children) = children(db, repo, path).await?;
    Ok(Some(Explain {
        target: path.to_string(),
        kind: if path.is_empty() {
            ExplainKind::Repo
        } else {
            ExplainKind::Module
        },
        summary,
        summary_model,
        files,
        symbols,
        lines,
        langs,
        top,
        entry,
        deps,
        used_by,
        children,
        more_children,
        docs,
        symbol: None,
    }))
}

async fn file(db: &mut PgConnection, repo: Uuid, path: &str) -> Result<Option<Explain>> {
    let row: Option<(i64, String, i32)> =
        sqlx::query_as("select id, language, lines from kg_files where repo_id = $1 and path = $2")
            .bind(repo)
            .bind(path)
            .fetch_optional(&mut *db)
            .await?;
    let Some((id, language, lines)) = row else {
        return Ok(None);
    };
    let sql = format!(
        "select {SYMBOL_COLS} from {SYMBOL_FROM}
          where n.file_id = $1 and n.kind not in ('file', 'doc')
          order by n.rank desc, n.fan_in desc, n.start_line nulls last, n.id limit {TOP}"
    );
    let top: Vec<Symbol> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_all(&mut *db)
        .await?;
    let symbols: i64 = sqlx::query_scalar(
        "select count(*) from kg_nodes where file_id = $1 and kind not in ('file', 'doc', 'section')",
    )
    .bind(id)
    .fetch_one(&mut *db)
    .await?;
    let mut mention_targets: Vec<i64> = top.iter().map(|s| s.id).collect();
    // the file itself can be linked to from docs
    if let Some(fid) = sqlx::query_scalar::<_, i64>(
        "select id from kg_nodes where repo_id = $1 and file_id = $2 and kind in ('file', 'doc')",
    )
    .bind(repo)
    .bind(id)
    .fetch_optional(&mut *db)
    .await?
    {
        mention_targets.push(fid);
    }
    let docs = doc_refs(db, repo, &mention_targets, DOCS).await?;
    Ok(Some(Explain {
        target: path.to_string(),
        kind: ExplainKind::File,
        summary: None,
        summary_model: None,
        files: 1,
        symbols: symbols as i32,
        lines,
        langs: json!({ language: 1 }),
        top,
        entry: json!([]),
        deps: json!([]),
        used_by: json!([]),
        children: vec![],
        more_children: false,
        docs,
        symbol: None,
    }))
}

/// Explains `target`: a directory (as in `kg_modules`), a file path or a symbol selector (see [`graph::resolve`]);
/// `None` or `""` is the repository root. An unknown target is [`Error::NotFound`], a selector with several matches
/// [`Error::Ambiguous`] (with the candidates).
pub async fn explain(db: &mut PgConnection, repo: Uuid, target: Option<&str>) -> Result<Explain> {
    let t = norm_target(target.unwrap_or(""));
    if let Some(e) = module(db, repo, &t).await? {
        return Ok(e);
    }
    if t.is_empty() {
        // never indexed: an empty answer, not an error
        return Ok(Explain {
            target: t,
            kind: ExplainKind::Repo,
            summary: None,
            summary_model: None,
            files: 0,
            symbols: 0,
            lines: 0,
            langs: json!({}),
            top: vec![],
            entry: json!([]),
            deps: json!([]),
            used_by: json!([]),
            children: vec![],
            more_children: false,
            docs: vec![],
            symbol: None,
        });
    }
    if let Some(e) = file(db, repo, &t).await? {
        return Ok(e);
    }
    match graph::resolve(db, repo, target.unwrap_or("").trim()).await? {
        Resolved::None => {
            Err(Error::NotFound(format!("nothing named {t:?} in this repository")).into())
        }
        Resolved::Many(c) => Err(Error::Ambiguous(c).into()),
        Resolved::One(s) => {
            let d = graph::symbol(db, repo, s.id).await?;
            Ok(Explain {
                target: s.qual.clone(),
                kind: ExplainKind::Symbol,
                summary: None,
                summary_model: None,
                files: 0,
                symbols: 1,
                lines: match (s.start_line, s.end_line) {
                    (Some(a), Some(b)) => b - a + 1,
                    _ => 0,
                },
                langs: json!({}),
                top: d.members.clone(),
                entry: json!([]),
                deps: json!([]),
                used_by: json!([]),
                children: vec![],
                more_children: false,
                docs: d.docs.clone(),
                symbol: Some(Box::new(d)),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::norm_target;

    #[test]
    fn targets_are_normalized() {
        assert_eq!(norm_target(" ./src/ "), "src");
        assert_eq!(norm_target("."), "");
        assert_eq!(norm_target("/"), "");
        assert_eq!(norm_target("a/b.rs"), "a/b.rs");
    }
}
