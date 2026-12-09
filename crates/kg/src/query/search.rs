//! Hybrid search: reciprocal rank fusion over a full-text lane, a vector lane and name lanes.
//!
//! Each lane yields at most [`LANE_ROWS`] ranked candidates across all the repositories asked for; the lanes are fused
//! in Rust (`fuse`, pure and unit tested) as `sum(weight / (60 + rank))`, grouped per symbol (a symbol's best chunk),
//! with the node rank breaking ties. An exact name match always ranks above everything else.
use super::{EXCERPT_CHARS, Symbol, escape_like, truncate_chars};
use crate::model::Model;
use anyhow::Result;
use pgvector::HalfVector;
use sqlx::{Connection, PgConnection};
use std::collections::HashMap;
use uuid::Uuid;

pub const LANE_ROWS: i64 = 50;
const RRF_K: f64 = 60.0;
const W_TEXT: f64 = 1.0;
const W_VECTOR: f64 = 1.0;
const W_NAME_EXACT: f64 = 2.0;
const W_NAME_FUZZY: f64 = 0.5;

/// Which files a search looks at.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Scope {
    /// Everything that is not a doc.
    Code,
    Docs,
    #[default]
    All,
}

impl Scope {
    fn code(self) -> i32 {
        match self {
            Scope::All => 0,
            Scope::Code => 1,
            Scope::Docs => 2,
        }
    }
}

#[derive(Clone, Debug)]
pub struct SearchArgs {
    pub query: String,
    pub scope: Scope,
    /// Symbol kind (`function`, `struct`, ...) or, for a chunk without a symbol, its chunk type.
    pub kind: Option<String>,
    /// File path prefix.
    pub path: Option<String>,
    /// Hits to return: 10 by default, at most 50.
    pub limit: usize,
}

impl SearchArgs {
    pub fn new(query: impl Into<String>) -> Self {
        SearchArgs {
            query: query.into(),
            scope: Scope::All,
            kind: None,
            path: None,
            limit: 10,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Lane {
    Text,
    Vector,
    Name,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HitKind {
    /// A definition (function, struct, ...).
    Symbol,
    /// A piece of a file with no definition of its own.
    Chunk,
    /// A doc section.
    Section,
}

#[derive(Clone, Debug)]
pub struct Hit {
    pub repo: Uuid,
    pub kind: HitKind,
    pub path: Option<String>,
    pub start_line: Option<i32>,
    pub end_line: Option<i32>,
    pub symbol: Option<Symbol>,
    pub heading: Option<String>,
    /// At most 400 characters of the best chunk (the signature when there is none).
    pub excerpt: String,
    pub score: f64,
    pub matched: Vec<Lane>,
    /// The chunk the excerpt is from.
    pub chunk: Option<i64>,
}

// ---- fusion (pure) -------------------------------------------------------------------------------------------------

/// What a hit is grouped by: a symbol, or a chunk that belongs to none.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum Key {
    Node(i64),
    Chunk(i64),
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Cand {
    pub key: Key,
    pub chunk: Option<i64>,
    /// The node's PageRank (0 without a node).
    pub prior: f32,
}

pub(crate) struct LaneRows {
    pub lane: Lane,
    pub weight: f64,
    /// An exact name match: ranks above any score.
    pub exact: bool,
    pub rows: Vec<Cand>,
}

#[derive(Debug, PartialEq)]
pub(crate) struct Fused {
    pub key: Key,
    pub chunk: Option<i64>,
    pub score: f64,
    pub lanes: Vec<Lane>,
    pub exact: bool,
}

/// Reciprocal rank fusion of ranked lanes: highest first, the exact name matches before everything else.
pub(crate) fn fuse(lanes: &[LaneRows], limit: usize) -> Vec<Fused> {
    let mut by_key: HashMap<Key, Fused> = HashMap::new();
    let mut prior: HashMap<Key, f32> = HashMap::new();
    for l in lanes {
        let mut rank = 0usize;
        let mut seen: Vec<Key> = Vec::new();
        for c in &l.rows {
            if seen.contains(&c.key) {
                continue; // a symbol counts once per lane: its best chunk
            }
            seen.push(c.key);
            rank += 1;
            let f = by_key.entry(c.key).or_insert(Fused {
                key: c.key,
                chunk: None,
                score: 0.0,
                lanes: vec![],
                exact: false,
            });
            f.score += l.weight / (RRF_K + rank as f64);
            if f.chunk.is_none() {
                f.chunk = c.chunk;
            }
            if !f.lanes.contains(&l.lane) {
                f.lanes.push(l.lane);
            }
            f.exact |= l.exact;
            prior.insert(c.key, c.prior);
        }
    }
    // The node rank only breaks ties: added to the score it outweighed a lane's first place (1/61).
    let rank = |f: &Fused| prior.get(&f.key).copied().unwrap_or(0.0);
    let mut out: Vec<Fused> = by_key.into_values().collect();
    out.sort_by(|a, b| {
        b.exact
            .cmp(&a.exact)
            .then(b.score.total_cmp(&a.score))
            .then(rank(b).total_cmp(&rank(a)))
            .then(a.key.cmp(&b.key))
    });
    out.truncate(limit);
    out
}

// ---- lanes ---------------------------------------------------------------------------------------------------------

/// Filters shared by the lanes: `$2` scope, `$3` kind, `$4` path prefix (like-escaped); aliases `f` (file, may be
/// null for route nodes), `n` (node, may be null for a chunk with none) and, in chunk lanes, `c`.
const SCOPE_SQL: &str = "($2::int = 0 or ($2::int = 1 and coalesce(f.kind, 'code') <> 'doc') or ($2::int = 2 and f.kind = 'doc'))";
const PATH_SQL: &str = "($4::text is null or f.path like $4::text || '%' escape '\\')";
const CHUNK_KIND_SQL: &str = "($3::text is null or coalesce(n.kind, c.chunk_type) = $3::text)";
const NODE_KIND_SQL: &str = "($3::text is null or n.kind = $3::text)";

struct Filters {
    scope: i32,
    kind: Option<String>,
    path: Option<String>,
}

fn cand(row: (i64, Option<i64>, f32)) -> Cand {
    let (chunk, node, prior) = row;
    Cand {
        key: node.map_or(Key::Chunk(chunk), Key::Node),
        chunk: Some(chunk),
        prior,
    }
}

async fn text_lane(
    db: &mut PgConnection,
    repos: &[Uuid],
    q: &str,
    f: &Filters,
) -> Result<Vec<Cand>> {
    // The `terms` part of the index is `simple`, the content part `english`: ask both ways.
    let sql = format!(
        "select c.id, c.node_id, coalesce(n.rank, 0)::real
           from kg_chunks c
           join kg_files f on f.id = c.file_id
           left join kg_nodes n on n.id = c.node_id,
           lateral (select websearch_to_tsquery('simple', $5) || websearch_to_tsquery('english', $5) as q) tq
          where c.repo_id = any($1) and c.search @@ tq.q
            and {SCOPE_SQL} and {CHUNK_KIND_SQL} and {PATH_SQL}
          order by ts_rank_cd(c.search, tq.q) desc, c.id
          limit {LANE_ROWS}"
    );
    let rows: Vec<(i64, Option<i64>, f32)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(repos)
        .bind(f.scope)
        .bind(&f.kind)
        .bind(&f.path)
        .bind(q)
        .fetch_all(&mut *db)
        .await?;
    Ok(rows.into_iter().map(cand).collect())
}

/// Nodes by name; `exact`: `lower(name) = lower(q)` or the qual itself, else trigram similarity.
async fn name_lane(
    db: &mut PgConnection,
    repos: &[Uuid],
    q: &str,
    f: &Filters,
    exact: bool,
) -> Result<Vec<Cand>> {
    let (cond, order) = if exact {
        (
            "(lower(n.name) = lower($5) or n.qual = $5)",
            "n.rank desc, n.id",
        )
    } else {
        (
            "(n.name % $5 and lower(n.name) <> lower($5))",
            "similarity(n.name, $5) desc, n.rank desc, n.id",
        )
    };
    let sql = format!(
        "select ch.id, n.id, n.rank
           from kg_nodes n
           left join kg_files f on f.id = n.file_id
           left join lateral (select id from kg_chunks where node_id = n.id order by start_line, id limit 1) ch on true
          where n.repo_id = any($1) and {cond}
            and {SCOPE_SQL} and {NODE_KIND_SQL} and {PATH_SQL}
          order by {order}
          limit {LANE_ROWS}"
    );
    let rows: Vec<(Option<i64>, i64, f32)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(repos)
        .bind(f.scope)
        .bind(&f.kind)
        .bind(&f.path)
        .bind(q)
        .fetch_all(&mut *db)
        .await?;
    Ok(rows
        .into_iter()
        .map(|(chunk, node, prior)| Cand {
            key: Key::Node(node),
            chunk,
            prior,
        })
        .collect())
}

/// Embedded chunks per repository, from the stats the indexer writes.
async fn embedded_counts(db: &mut PgConnection, repos: &[Uuid]) -> Result<Vec<(Uuid, i64)>> {
    Ok(sqlx::query_as(
        "select id, coalesce((stats->>'embedded')::bigint, 0) from kg_repos where id = any($1) order by id",
    )
    .bind(repos)
    .fetch_all(&mut *db)
    .await?)
}

/// The vector lane of one repository: `(distance, candidate)`. Up to `exact_max` embedded chunks the scan is exact
/// (a materialized CTE filtered by repository first: no recall loss); above, the model's HNSW index with iterative
/// scan (pgvector 0.8) and a re-sort.
async fn vector_repo(
    db: &mut PgConnection,
    repo: Uuid,
    embedded: i64,
    exact_max: i64,
    m: &Model,
    q: &HalfVector,
    f: &Filters,
) -> Result<Vec<(f64, Cand)>> {
    let d = m.dims;
    // The model id and the dimension are literals so the planner can prove the partial HNSW index
    // (`where model_id = N`, `embedding::halfvec(d)`) applies: a bind parameter would not.
    let mid = m.id;
    let scope = SCOPE_SQL;
    let kind = CHUNK_KIND_SQL;
    let path = PATH_SQL;
    // exact: $1 repo, $2 scope, $3 kind, $4 path, $5 model, $6 query vector; index: the same without the model, the vector is $5
    let rows: Vec<(i64, Option<i64>, f32, f64)> = if embedded <= exact_max {
        let sql = format!(
            "with c as materialized (
               select c.id, c.node_id, c.embedding, coalesce(n.rank, 0)::real as prior
                 from kg_chunks c
                 join kg_files f on f.id = c.file_id
                 left join kg_nodes n on n.id = c.node_id
                where c.repo_id = $1 and c.model_id = $5 and c.embedding is not null
                  and {scope} and {kind} and {path})
             select id, node_id, prior, (embedding::halfvec({d}) <=> $6::halfvec({d}))::float8 as d
               from c order by d, id limit {LANE_ROWS}"
        );
        sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(repo)
            .bind(f.scope)
            .bind(&f.kind)
            .bind(&f.path)
            .bind(m.id)
            .bind(q)
            .fetch_all(&mut *db)
            .await?
    } else {
        let sql = format!(
            "select id, node_id, prior, d from (
               select c.id, c.node_id, coalesce(n.rank, 0)::real as prior,
                      (c.embedding::halfvec({d}) <=> $5::halfvec({d}))::float8 as d
                 from kg_chunks c
                 join kg_files f on f.id = c.file_id
                 left join kg_nodes n on n.id = c.node_id
                where c.repo_id = $1 and c.model_id = {mid} and c.embedding is not null
                  and {scope} and {kind} and {path}
                order by c.embedding::halfvec({d}) <=> $5::halfvec({d})
                limit {LANE_ROWS}) t
              order by d, id"
        );
        let mut tx = db.begin().await?;
        sqlx::query("set local hnsw.iterative_scan = relaxed_order")
            .execute(&mut *tx)
            .await?;
        sqlx::query("set local hnsw.ef_search = 100")
            .execute(&mut *tx)
            .await?;
        let rows = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(repo)
            .bind(f.scope)
            .bind(&f.kind)
            .bind(&f.path)
            .bind(q)
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        rows
    };
    Ok(rows
        .into_iter()
        .map(|(chunk, node, prior, d)| (d, cand((chunk, node, prior))))
        .collect())
}

async fn vector_lane(
    db: &mut PgConnection,
    repos: &[Uuid],
    qvec: &[f32],
    m: &Model,
    exact_max: i64,
    f: &Filters,
) -> Result<Vec<Cand>> {
    let q = HalfVector::from_f32_slice(qvec);
    let mut all: Vec<(f64, Cand)> = Vec::new();
    for (repo, embedded) in embedded_counts(db, repos).await? {
        if embedded == 0 {
            continue;
        }
        all.extend(vector_repo(db, repo, embedded, exact_max, m, &q, f).await?);
    }
    // nearest first across repositories
    all.sort_by(|a, b| a.0.total_cmp(&b.0));
    all.truncate(LANE_ROWS as usize);
    Ok(all.into_iter().map(|(_, c)| c).collect())
}

// ---- search --------------------------------------------------------------------------------------------------------

/// Hybrid search over `repos` (already access-checked). Without `model` or `qvec` (or when the vector's length is not
/// the model's dimension) the vector lane is skipped and the search is text and names only.
pub async fn search(
    db: &mut PgConnection,
    repos: &[Uuid],
    a: &SearchArgs,
    qvec: Option<&[f32]>,
    model: Option<&Model>,
    exact_max: i64,
) -> Result<Vec<Hit>> {
    let q = a.query.trim();
    let limit = a.limit.clamp(1, 50);
    if q.is_empty() || repos.is_empty() {
        return Ok(vec![]);
    }
    let f = Filters {
        scope: a.scope.code(),
        kind: a.kind.clone().filter(|k| !k.is_empty()),
        path: a.path.as_deref().filter(|p| !p.is_empty()).map(escape_like),
    };
    let mut lanes = vec![
        LaneRows {
            lane: Lane::Text,
            weight: W_TEXT,
            exact: false,
            rows: text_lane(db, repos, q, &f).await?,
        },
        LaneRows {
            lane: Lane::Name,
            weight: W_NAME_EXACT,
            exact: true,
            rows: name_lane(db, repos, q, &f, true).await?,
        },
        LaneRows {
            lane: Lane::Name,
            weight: W_NAME_FUZZY,
            exact: false,
            rows: name_lane(db, repos, q, &f, false).await?,
        },
    ];
    if let (Some(v), Some(m)) = (qvec, model) {
        if v.len() == m.dims as usize {
            lanes.insert(
                1,
                LaneRows {
                    lane: Lane::Vector,
                    weight: W_VECTOR,
                    exact: false,
                    rows: vector_lane(db, repos, v, m, exact_max, &f).await?,
                },
            );
        } else {
            tracing::warn!(
                got = v.len(),
                want = m.dims,
                "query vector has the wrong size; text only"
            );
        }
    }
    let fused = fuse(&lanes, limit);
    hydrate(db, fused).await
}

#[derive(sqlx::FromRow)]
struct ChunkRow {
    id: i64,
    repo_id: Uuid,
    path: String,
    start_line: i32,
    end_line: i32,
    heading: Option<String>,
    chunk_type: String,
    content: String,
}

async fn hydrate(db: &mut PgConnection, fused: Vec<Fused>) -> Result<Vec<Hit>> {
    let chunk_ids: Vec<i64> = fused.iter().filter_map(|f| f.chunk).collect();
    let node_ids: Vec<i64> = fused
        .iter()
        .filter_map(|f| match f.key {
            Key::Node(n) => Some(n),
            Key::Chunk(_) => None,
        })
        .collect();
    let chunks: HashMap<i64, ChunkRow> = sqlx::query_as::<_, ChunkRow>(
        "select c.id, c.repo_id, f.path, c.start_line, c.end_line, c.heading, c.chunk_type, c.content
           from kg_chunks c join kg_files f on f.id = c.file_id where c.id = any($1)",
    )
    .bind(&chunk_ids)
    .fetch_all(&mut *db)
    .await?
    .into_iter()
    .map(|c| (c.id, c))
    .collect();
    let nodes = super::symbols_by_ids(db, &node_ids).await?;
    let mut out = Vec::with_capacity(fused.len());
    for f in fused {
        let chunk = f.chunk.and_then(|c| chunks.get(&c));
        let symbol = match f.key {
            Key::Node(n) => nodes.get(&n).cloned(),
            Key::Chunk(_) => None,
        };
        let Some(repo) = chunk.map(|c| c.repo_id).or(symbol.as_ref().map(|s| s.repo)) else {
            continue; // deleted between the lane and now
        };
        let section = chunk.is_some_and(|c| c.chunk_type == "section")
            || symbol
                .as_ref()
                .is_some_and(|s| matches!(s.kind.as_str(), "section" | "doc"));
        let kind = match (&symbol, section) {
            (_, true) => HitKind::Section,
            (Some(_), false) => HitKind::Symbol,
            (None, false) => HitKind::Chunk,
        };
        let excerpt = match (chunk, &symbol) {
            (Some(c), _) => truncate_chars(&c.content, EXCERPT_CHARS).0,
            (None, Some(s)) => s.signature.clone().unwrap_or_default(),
            (None, None) => String::new(),
        };
        out.push(Hit {
            repo,
            kind,
            path: chunk
                .map(|c| c.path.clone())
                .or_else(|| symbol.as_ref().and_then(|s| s.path.clone())),
            start_line: chunk
                .map(|c| c.start_line)
                .or_else(|| symbol.as_ref().and_then(|s| s.start_line)),
            end_line: chunk
                .map(|c| c.end_line)
                .or_else(|| symbol.as_ref().and_then(|s| s.end_line)),
            heading: chunk.and_then(|c| c.heading.clone()),
            symbol,
            excerpt,
            score: f.score,
            matched: f.lanes,
            chunk: f.chunk,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(key: Key, prior: f32) -> Cand {
        Cand {
            key,
            chunk: match key {
                Key::Chunk(i) => Some(i),
                Key::Node(i) => Some(100 + i),
            },
            prior,
        }
    }
    fn lane(lane: Lane, weight: f64, exact: bool, keys: &[Key]) -> LaneRows {
        LaneRows {
            lane,
            weight,
            exact,
            rows: keys.iter().map(|k| c(*k, 0.0)).collect(),
        }
    }

    #[test]
    fn agreement_across_lanes_wins() {
        let (a, b, d) = (Key::Node(1), Key::Node(2), Key::Node(3));
        let lanes = [
            lane(Lane::Text, 1.0, false, &[a, b]),
            lane(Lane::Vector, 1.0, false, &[d, b]),
        ];
        let r = fuse(&lanes, 10);
        assert_eq!(r[0].key, b, "second in both beats first in one");
        assert_eq!(r[0].lanes, vec![Lane::Text, Lane::Vector]);
        let want = 1.0 / 62.0 + 1.0 / 62.0;
        assert!((r[0].score - want).abs() < 1e-12);
        assert_eq!(r.len(), 3);
    }

    #[test]
    fn exact_name_ranks_first_even_against_a_two_lane_tie() {
        let (a, b) = (Key::Node(1), Key::Node(2));
        // a: first in text and vector (2/61); b: first of the exact name lane (2/61): equal scores
        let lanes = [
            lane(Lane::Text, 1.0, false, &[a]),
            lane(Lane::Vector, 1.0, false, &[a]),
            lane(Lane::Name, 2.0, true, &[b]),
        ];
        let r = fuse(&lanes, 10);
        assert_eq!(r[0].key, b);
        assert!(r[0].exact && !r[1].exact);
        // even when the other one is far stronger
        let lanes = [
            lane(Lane::Text, 1.0, false, &[a]),
            lane(Lane::Vector, 1.0, false, &[a]),
            lane(Lane::Name, 2.0, true, &[Key::Node(9), Key::Node(8), b]),
            lane(Lane::Name, 0.5, false, &[a]),
        ];
        let r = fuse(&lanes, 10);
        assert_eq!(r[0].key, Key::Node(9));
        assert!(r.iter().position(|f| f.key == a) > r.iter().position(|f| f.key == b));
    }

    #[test]
    fn a_symbol_counts_once_per_lane() {
        let a = Key::Node(1);
        let mut l = lane(Lane::Text, 1.0, false, &[a, a, Key::Node(2)]);
        l.rows[1].chunk = Some(7);
        let r = fuse(&[l], 10);
        assert_eq!(r[0].key, a);
        assert_eq!(r[0].chunk, Some(101), "its best chunk");
        assert!(
            (r[1].score - 1.0 / 62.0).abs() < 1e-12,
            "the second symbol is rank 2"
        );
    }

    #[test]
    fn prior_breaks_ties_and_limit_cuts() {
        let (a, b) = (Key::Node(1), Key::Node(2));
        let mut lanes = [
            lane(Lane::Text, 1.0, false, &[a]),
            lane(Lane::Vector, 1.0, false, &[b]),
        ];
        lanes[1].rows[0].prior = 0.5;
        let r = fuse(&lanes, 1);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].key, b);
        assert!(fuse(&[], 5).is_empty());
    }

    #[test]
    fn single_text_lane_keeps_its_order() {
        let keys: Vec<Key> = (1..=5).map(Key::Chunk).collect();
        let r = fuse(&[lane(Lane::Text, 1.0, false, &keys)], 3);
        assert_eq!(r.iter().map(|f| f.key).collect::<Vec<_>>(), keys[..3]);
    }
}
