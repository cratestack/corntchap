//! Read side of the code graph (docs/plans/knowledge-graph.md, sections 3, 5 and 6).
//!
//! Every function takes the repository id (or ids) the server's access check returned; nothing here knows about pots.
//! Raw SQL over the `kg_*` tables: hybrid search ([`search`]), symbol lookups and graph walks ([`graph`]) and the
//! `explain_code` view ([`explain`]).
//!
//! Errors are `anyhow`; the ones a caller maps to a client error are [`Error`] and can be downcast.
use anyhow::Result;
use cratestack_core::{decode_cursor, encode_cursor};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use std::collections::HashMap;
use uuid::Uuid;

pub mod explain;
pub mod graph;
pub mod search;

pub use explain::{Child, ChildKind, Explain, ExplainKind, explain};
pub use graph::{Dir, Hop, Resolved, find, neighbors, outline, path, resolve, symbol};
pub use search::{Hit, HitKind, Lane, Scope, SearchArgs, search};

/// Failures a caller turns into a 4xx.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A cursor that is malformed, or was minted for another listing.
    #[error("{0}")]
    BadCursor(String),
    #[error("{0}")]
    NotFound(String),
    /// A selector that names several symbols; the candidates are the first ones by rank.
    #[error("ambiguous: {} candidates", .0.len())]
    Ambiguous(Vec<Symbol>),
}

pub const DEFAULT_LIMIT: i64 = 25;
pub const MAX_LIMIT: i64 = 200;
/// Longest excerpt of a hit, in characters.
pub const EXCERPT_CHARS: usize = 400;
/// Longest symbol body, in characters.
pub const BODY_CHARS: usize = 8000;

/// A node of the graph with its file path.
#[derive(Clone, Debug, PartialEq, sqlx::FromRow)]
pub struct Symbol {
    /// `kg_nodes.id`; the argument of [`symbol`], [`neighbors`] and [`path`].
    pub id: i64,
    pub repo: Uuid,
    /// Stable across commits; what the tools call the symbol's id.
    pub qual: String,
    pub kind: String,
    pub name: String,
    /// `None` for `route:` and `service:` nodes.
    pub path: Option<String>,
    pub start_line: Option<i32>,
    pub end_line: Option<i32>,
    pub signature: Option<String>,
    pub fan_in: i32,
    pub fan_out: i32,
    pub rank: f32,
}

/// A doc section that mentions or links to a symbol.
#[derive(Clone, Debug, PartialEq, sqlx::FromRow)]
pub struct DocRef {
    #[sqlx(flatten)]
    pub section: Symbol,
    /// `Install > Shell completions`
    pub heading: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SymbolDetail {
    pub symbol: Symbol,
    /// The node that contains it (file, class, impl, section).
    pub container: Option<Symbol>,
    /// Its chunks in source order, at most [`BODY_CHARS`]; `None` when it has no chunk (files, routes).
    pub body: Option<String>,
    pub truncated: bool,
    /// At most 10, by rank.
    pub callers: Vec<Symbol>,
    pub callees: Vec<Symbol>,
    /// At most 30, in source order.
    pub members: Vec<Symbol>,
    /// Doc sections that mention or link to it, at most 10.
    pub docs: Vec<DocRef>,
}

/// A page request. The cursor is cratestack's (`encode_cursor`), minted for the listing's own sort order.
#[derive(Clone, Debug, Default)]
pub struct Paging {
    pub limit: i64,
    pub cursor: Option<String>,
}

pub(crate) type Keys = Vec<Option<String>>;

impl Paging {
    /// `limit` defaults to [`DEFAULT_LIMIT`] and is clamped into `1..=MAX_LIMIT`.
    pub fn new(limit: Option<i64>, cursor: Option<String>) -> Paging {
        Paging {
            limit: limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT),
            cursor: cursor.filter(|c| !c.is_empty()),
        }
    }

    fn limit(&self) -> i64 {
        if self.limit <= 0 {
            DEFAULT_LIMIT
        } else {
            self.limit.min(MAX_LIMIT)
        }
    }

    /// Rows to fetch: one more than the page, which says whether there is a next one.
    pub(crate) fn fetch(&self) -> i64 {
        self.limit() + 1
    }

    pub(crate) fn after(&self, order: &str, nkeys: usize) -> Result<Option<Keys>> {
        match &self.cursor {
            None => Ok(None),
            Some(c) => decode_cursor(c, order, nkeys)
                .map(Some)
                .map_err(|e| Error::BadCursor(e.to_string()).into()),
        }
    }

    /// Rows fetched with [`Paging::fetch`], each with its keys, cut to the page and the next cursor.
    pub(crate) fn finish<T>(
        &self,
        mut rows: Vec<(T, Keys)>,
        order: &str,
    ) -> (Vec<T>, Option<String>) {
        let limit = self.limit() as usize;
        let next = if rows.len() > limit {
            rows.truncate(limit);
            rows.last().map(|(_, k)| encode_cursor(order, k))
        } else {
            None
        };
        (rows.into_iter().map(|(t, _)| t).collect(), next)
    }
}

/// A key of a cursor, parsed; a forged one is a bad cursor, not a database error.
pub(crate) fn key_int<T: std::str::FromStr>(k: &Keys, n: usize) -> Result<T> {
    k.get(n)
        .cloned()
        .flatten()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| Error::BadCursor("invalid cursor: bad key".into()).into())
}

pub(crate) fn key_text(k: &Keys, n: usize) -> Result<String> {
    k.get(n)
        .cloned()
        .flatten()
        .filter(|s| !s.contains('\0'))
        .ok_or_else(|| Error::BadCursor("invalid cursor: bad key".into()).into())
}

/// The columns of a [`Symbol`] from `kg_nodes n left join kg_files f on f.id = n.file_id`.
pub(crate) const SYMBOL_COLS: &str = "n.id, n.repo_id as repo, n.qual, n.kind, n.name, f.path, n.start_line, n.end_line, n.signature, n.fan_in, n.fan_out, n.rank";
pub(crate) const SYMBOL_FROM: &str = "kg_nodes n left join kg_files f on f.id = n.file_id";

pub(crate) async fn symbols_by_ids(
    db: &mut PgConnection,
    ids: &[i64],
) -> Result<HashMap<i64, Symbol>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let sql = format!("select {SYMBOL_COLS} from {SYMBOL_FROM} where n.id = any($1)");
    let rows: Vec<Symbol> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(ids)
        .fetch_all(&mut *db)
        .await?;
    Ok(rows.into_iter().map(|s| (s.id, s)).collect())
}

/// `%` and `_` of a user string escaped for `like ... escape '\'`.
pub(crate) fn escape_like(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '%' | '_' | '\\') {
            o.push('\\');
        }
        o.push(c);
    }
    o
}

pub(crate) fn truncate_chars(s: &str, max: usize) -> (String, bool) {
    match s.char_indices().nth(max) {
        Some((i, _)) => (s[..i].to_string(), true),
        None => (s.to_string(), false),
    }
}

/// A `REPEATABLE READ READ ONLY` transaction: every read of one tool call sees one snapshot, so an apply that commits
/// in between cannot mix two commits into one answer. Pass `&mut *tx` to the query functions; dropping it ends it.
pub async fn read_tx(db: &PgPool) -> Result<Transaction<'static, Postgres>> {
    let mut tx = db.begin().await?;
    sqlx::query("set transaction isolation level repeatable read read only")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paging_clamps_and_finishes() {
        let p = Paging::new(Some(0), None);
        assert_eq!(p.limit, 1);
        assert_eq!(Paging::new(None, None).limit, DEFAULT_LIMIT);
        assert_eq!(Paging::new(Some(10_000), None).limit, MAX_LIMIT);
        let p = Paging::new(Some(2), None);
        let rows: Vec<(u32, Keys)> = (1..=3).map(|i| (i, vec![Some(i.to_string())])).collect();
        let (items, next) = p.finish(rows, "n");
        assert_eq!(items, vec![1, 2]);
        let after = Paging::new(Some(2), next).after("n", 1).unwrap().unwrap();
        assert_eq!(after, vec![Some("2".to_string())]);
        let (items, next) = p.finish(vec![(1u32, vec![Some("1".into())])], "n");
        assert_eq!((items, next), (vec![1], None));
    }

    #[test]
    fn foreign_and_forged_cursors_are_bad_cursors() {
        let c = encode_cursor("a,b", &[Some("1".into()), Some("2".into())]);
        let e = Paging::new(None, Some(c.clone()))
            .after("other", 2)
            .unwrap_err();
        assert!(matches!(
            e.downcast_ref::<Error>(),
            Some(Error::BadCursor(_))
        ));
        assert!(
            Paging::new(None, Some("%%%".into()))
                .after("a,b", 2)
                .is_err()
        );
        let keys = Paging::new(None, Some(c)).after("a,b", 2).unwrap().unwrap();
        assert_eq!(key_int::<i32>(&keys, 0).unwrap(), 1);
        assert!(key_int::<i32>(&vec![Some("x".into())], 0).is_err());
        assert!(key_text(&vec![None], 0).is_err());
    }

    #[test]
    fn like_escape_and_truncation() {
        assert_eq!(escape_like("a_b%c\\"), "a\\_b\\%c\\\\");
        assert_eq!(truncate_chars("héllo", 2), ("hé".to_string(), true));
        assert_eq!(truncate_chars("hi", 2), ("hi".to_string(), false));
    }
}
