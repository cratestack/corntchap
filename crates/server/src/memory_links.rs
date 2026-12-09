//! The pantry as a graph (docs/plans/knowledge-graph.md, section 4): typed links between memories and to
//! tasks and code, the memory vectors, and what recall does with both.
//!
//! * Links live in `memory_links`. `relates_to` (memory, task), `about` (task, repository, directory, file,
//!   symbol), `supersedes` (the old memory drops out of recall, its successor takes its place),
//!   `contradicts` (shown side by side, never hidden), `derived_from` (memory, task).
//! * Code is linked by the repository's `norm_url` plus a path or a qualified name (`kg_nodes.qual`), never by
//!   a row id, so a link survives re-indexing.
//! * Vectors: a memory is embedded from kind, title, tags and body with the deployment's embedding model
//!   (`KG_EMBED_*`). A memory is dirty when it was never embedded, was saved after it was, or was embedded by
//!   another model. Dirty memories are embedded when they are saved and before a recall of their pot. Per-pot
//!   sets are small: exact cosine, no index.
//!
//! Code links are checked against the code graph (`kg_nodes.qual` of the repository's latest index): a symbol
//! that is not there cannot be linked (a selector such as a bare name is first made a qualified name with
//! `kg::query::resolve`, see [`canonical`]), and a link whose symbol left the index reads `stale`. Mentions of
//! code in a memory's text become `about` links of origin `auto` ([`code_auto_links`]), and recall about a
//! symbol also finds what is linked to its callers and callees.

use std::{
    collections::{HashMap, HashSet},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use kg::{embed::Embedder, models};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::{
    error::{Error, Result, invalid},
    pantry::{self, MEMORY_JSON},
    service::{self, ProjectRow, project_by_key, task_by_ref},
    state::{KgConfig, Principal},
};

pub const RELS: &[&str] = &[
    "relates_to",
    "about",
    "supersedes",
    "contradicts",
    "derived_from",
];
const MAX_NOTE: usize = 500;
/// Reciprocal rank fusion constant.
const RRF_K: f64 = 60.0;
/// Memories closer than this (cosine similarity) are not vector hits.
const MIN_SIMILARITY: f64 = 0.25;
/// Dirty memories embedded before one recall.
const EMBED_BATCH: i64 = 64;
/// Most memories a recall adds by following links.
const MAX_EXPANDED: usize = 5;
/// Hits whose links recall follows.
pub const EXPAND_FROM: usize = 10;
/// Most entries `memory_neighbors` walks.
const MAX_WALK: usize = 500;

// ---------------------------------------------------------------------------------------------------------
// Link targets and the rules for which relation fits which target (pure)
// ---------------------------------------------------------------------------------------------------------

/// What a `to` argument names, before it is looked up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// `memory:<key>`
    Memory(String),
    /// `task:PAY-3`
    Task(String),
    /// `repo:<alias>`
    Repo(String),
    /// `file:<alias>:<path>`; a path ending in `/` is a directory.
    File { repo: String, path: String },
    /// `symbol:<alias>:<qual>`
    Symbol { repo: String, qual: String },
}

impl Target {
    /// `memory`, `task`, `repo`, `directory`, `file` or `symbol`.
    pub fn kind(&self) -> &'static str {
        match self {
            Target::Memory(_) => "memory",
            Target::Task(_) => "task",
            Target::Repo(_) => "repo",
            Target::File { path, .. } if path.ends_with('/') => "directory",
            Target::File { .. } => "file",
            Target::Symbol { .. } => "symbol",
        }
    }
}

const FORMS: &str = "memory:<key>, task:PAY-3, repo:<alias>, file:<alias>:<path> (a trailing / is a directory) or symbol:<alias>:<qualified name>";

/// Parse a `to` argument.
pub fn parse_target(s: &str) -> Result<Target> {
    let s = s.trim();
    let Some((scheme, rest)) = s.split_once(':') else {
        return invalid(format!("bad link target {s:?}: use {FORMS}"));
    };
    let rest = rest.trim();
    let need = |what: &str, v: &str| -> Result<()> {
        if v.is_empty() || v.contains('\0') {
            invalid(format!("bad link target {s:?}: {what} is empty"))
        } else {
            Ok(())
        }
    };
    match scheme.trim().to_lowercase().as_str() {
        "memory" => {
            let key = pantry::key_of(rest)?;
            Ok(Target::Memory(key))
        }
        "task" => {
            let (k, n) = service::parse_task_ref(rest)?;
            Ok(Target::Task(format!("{k}-{n}")))
        }
        "repo" => {
            need("the repository alias", rest)?;
            Ok(Target::Repo(rest.to_string()))
        }
        "file" | "symbol" => {
            let Some((alias, tail)) = rest.split_once(':') else {
                return invalid(format!(
                    "bad link target {s:?}: use {scheme}:<alias>:<{}>",
                    if scheme.trim().eq_ignore_ascii_case("file") {
                        "path"
                    } else {
                        "qualified name"
                    }
                ));
            };
            let (alias, tail) = (alias.trim(), tail.trim());
            need("the repository alias", alias)?;
            if scheme.trim().eq_ignore_ascii_case("file") {
                let path = tail.trim_start_matches('/').trim_start_matches("./");
                need("the path", path)?;
                Ok(Target::File {
                    repo: alias.to_string(),
                    path: path.to_string(),
                })
            } else {
                need("the qualified name", tail)?;
                Ok(Target::Symbol {
                    repo: alias.to_string(),
                    qual: tail.to_string(),
                })
            }
        }
        other => invalid(format!(
            "bad link target {s:?}: unknown kind {other:?}, use {FORMS}"
        )),
    }
}

/// The relation when none is given: `relates_to` for memories and tasks, `about` for code.
pub fn default_rel(t: &Target) -> &'static str {
    match t {
        Target::Memory(_) | Target::Task(_) => "relates_to",
        _ => "about",
    }
}

/// Which relation fits which target: `relates_to` and `derived_from` join memories and tasks, `about` is for
/// tasks and code, `supersedes` and `contradicts` only for other memories.
pub fn check_rel(rel: &str, t: &Target) -> Result<()> {
    let ok = match rel {
        "relates_to" | "derived_from" => matches!(t, Target::Memory(_) | Target::Task(_)),
        "about" => !matches!(t, Target::Memory(_)),
        "supersedes" | "contradicts" => matches!(t, Target::Memory(_)),
        _ => {
            return invalid(format!(
                "unknown relation {rel:?}: one of {}",
                RELS.join(", ")
            ));
        }
    };
    if ok {
        return Ok(());
    }
    let fits = match rel {
        "relates_to" | "derived_from" => "a memory or a task",
        "about" => "a task, a repository, a directory, a file or a symbol",
        _ => "another memory",
    };
    invalid(format!("{rel} links to {fits}, not to a {}", t.kind()))
}

/// The path part of a qualified name: `src/a.rs::Outer::name` and `docs/x.md#heading` both give the file.
pub fn qual_path(qual: &str) -> &str {
    let end = [qual.find("::"), qual.find('#')]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(qual.len());
    &qual[..end]
}

fn is_dir(p: &str) -> bool {
    p.ends_with('/')
}

/// Two paths are about the same place when they are equal or one is a directory holding the other.
fn path_related(a: &str, b: &str) -> bool {
    a == b || (is_dir(a) && b.starts_with(a)) || (is_dir(b) && a.starts_with(b))
}

/// What `recall about=` asks for, in one repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Anchor {
    Repo,
    /// A file, or a directory when it ends in `/`.
    Path(String),
    Symbol(String),
}

/// Does a code link (`path` and `symbol` as stored, both empty for the repository itself) answer an anchor?
/// A path answers links to that path, to a directory above or below it, and to symbols in it. A symbol answers
/// links to it and to its file or a directory above. ([`covers_near`] adds links about its callers and callees.)
pub fn covers(anchor: &Anchor, link_path: Option<&str>, link_symbol: Option<&str>) -> bool {
    match anchor {
        Anchor::Repo => true,
        Anchor::Path(p) => {
            let lp = match (link_symbol, link_path) {
                (Some(s), _) => Some(qual_path(s)),
                (None, lp) => lp,
            };
            lp.is_some_and(|lp| path_related(p, lp))
        }
        Anchor::Symbol(q) => {
            if link_symbol == Some(q.as_str()) {
                return true;
            }
            let file = qual_path(q);
            match (link_symbol, link_path) {
                (None, Some(lp)) => lp == file || (is_dir(lp) && file.starts_with(lp)),
                _ => false,
            }
        }
    }
}

/// Embedding input of a memory.
pub fn embed_text(kind: &str, title: &str, tags: &[String], body: &str) -> String {
    format!("{kind}\n{title}\n{}\n{body}", tags.join(" "))
}

/// Memory keys written in backticks in a text (`` `deploy-notes` ``), in order, without repeats. Only
/// well-formed keys count; whether they exist is for the caller to check.
pub fn backticked_keys(text: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for (i, part) in text.split('`').enumerate() {
        if i % 2 == 0 {
            continue;
        }
        let p = part.trim();
        let valid = !p.is_empty()
            && p.len() <= 80
            && p.chars().all(|c| {
                c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-')
            })
            && p.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit());
        if valid && !out.iter().any(|k| k == p) {
            out.push(p.to_string());
        }
    }
    out
}

/// Reciprocal rank fusion of ranked lists: `sum 1 / (60 + rank)`, best first, ties by first appearance.
pub fn rrf<T: Clone + Eq + std::hash::Hash>(lists: &[Vec<T>]) -> Vec<(T, f64)> {
    let mut score: HashMap<T, f64> = HashMap::new();
    let mut first: Vec<T> = vec![];
    for l in lists {
        for (rank, id) in l.iter().enumerate() {
            if !score.contains_key(id) {
                first.push(id.clone());
            }
            *score.entry(id.clone()).or_default() += 1.0 / (RRF_K + rank as f64 + 1.0);
        }
    }
    let mut out: Vec<(T, f64)> = first
        .into_iter()
        .map(|id| {
            let s = score[&id];
            (id, s)
        })
        .collect();
    out.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    out
}

/// The graph of a repository (by `norm_url`) that `team` may read: its id and whether an index was ever finished (a
/// symbol can only be checked, or found missing, against a finished one). A graph the team may not read is None:
/// nothing about its symbols is revealed through a link.
async fn graph_of(
    c: &mut PgConnection,
    team: Uuid,
    norm_url: &str,
) -> Result<Option<(Uuid, bool)>> {
    let sql = format!(
        "select k.id, k.indexed_sha is not null from kg_repos k where k.norm_url = $1 and {}",
        crate::kg::access::readable_sql("k", "$2")
    );
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(norm_url)
        .bind(team)
        .fetch_optional(c)
        .await?)
}

/// Is `qual` a symbol of the repository's latest index? None while there is no finished index to ask, or the
/// pot's team may not read it.
async fn symbol_exists(
    c: &mut PgConnection,
    team: Uuid,
    norm_url: &str,
    qual: &str,
) -> Result<Option<bool>> {
    let Some((id, true)) = graph_of(c, team, norm_url).await? else {
        return Ok(None);
    };
    Ok(Some(
        sqlx::query_scalar(
            "select exists (select 1 from kg_nodes where repo_id = $1 and qual = $2)",
        )
        .bind(id)
        .bind(qual)
        .fetch_one(c)
        .await?,
    ))
}

/// Of `(repository norm_url, qual)` pairs, those whose repository has a finished index `team` may read that lacks
/// the symbol.
async fn missing_symbols(
    c: &mut PgConnection,
    team: Uuid,
    pairs: &[(String, String)],
) -> Result<HashSet<(String, String)>> {
    if pairs.is_empty() {
        return Ok(HashSet::new());
    }
    let (urls, quals): (Vec<&str>, Vec<&str>) =
        pairs.iter().map(|(u, q)| (u.as_str(), q.as_str())).unzip();
    let sql = format!(
        "select t.url, t.qual from unnest($1::text[], $2::text[]) as t(url, qual)
           join kg_repos k on k.norm_url = t.url and k.indexed_sha is not null and {}
          where not exists (select 1 from kg_nodes n where n.repo_id = k.id and n.qual = t.qual)",
        crate::kg::access::readable_sql("k", "$3")
    );
    let rows: Vec<(String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(&urls)
        .bind(&quals)
        .bind(team)
        .fetch_all(c)
        .await?;
    Ok(rows.into_iter().collect())
}

/// The symbols the edges link to, as `missing_symbols` takes them.
fn symbol_pairs(edges: &[EdgeRow]) -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = edges
        .iter()
        .filter(|e| e.alias.is_some())
        .filter_map(|e| Some((e.to_repo.clone()?, e.to_symbol.clone()?)))
        .collect();
    v.sort();
    v.dedup();
    v
}

/// A `to` argument with a symbol selector (a bare name, `path:line`, a qualified name) turned into the
/// symbol's qualified name by the code graph, so links hold stable ids. Anything else, and a symbol of a
/// repository that has no finished index yet, passes unchanged. A name that fits several symbols is refused
/// with the candidates, one that fits none is not found.
pub async fn canonical(db: &PgPool, p: &Principal, project: &str, to: &str) -> Result<String> {
    let Target::Symbol { repo, qual } = parse_target(to)? else {
        return Ok(to.to_string());
    };
    let mut c = db.acquire().await?;
    let sc = crate::kg::access::scope(&mut c, p, project, Some(&repo)).await?;
    drop(c);
    let Some(id) = sc.repo else {
        return Ok(to.to_string());
    };
    let mut c = db.acquire().await?;
    let finished: bool =
        sqlx::query_scalar("select indexed_sha is not null from kg_repos where id = $1")
            .bind(id)
            .fetch_one(&mut *c)
            .await?;
    if !finished {
        return Ok(to.to_string());
    }
    match kg::query::resolve(&mut c, id, &qual)
        .await
        .map_err(|e| Error::Internal(format!("{e:#}")))?
    {
        kg::query::Resolved::One(s) => Ok(format!("symbol:{}:{}", sc.alias, s.qual)),
        kg::query::Resolved::Many(c) => Err(Error::Invalid(format!(
            "{qual:?} {}",
            crate::code_tools::ambiguous_text(&c)
        ))),
        kg::query::Resolved::None => Err(Error::NotFound(format!(
            "no symbol {qual:?} in repository {} (find_symbol or code_search finds ids)",
            sc.alias
        ))),
    }
}

/// [`canonical`] for each `to`.
pub async fn canonical_all(
    db: &PgPool,
    p: &Principal,
    project: &str,
    to: &[String],
) -> Result<Vec<String>> {
    let mut out = Vec::with_capacity(to.len());
    for t in to {
        out.push(canonical(db, p, project, t).await?);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------------------
// Vectors
// ---------------------------------------------------------------------------------------------------------

/// The embedding endpoint of a deployment. Its vectors are written and read under the deployment's ACTIVE model
/// (`kg_models.active`), and only while the configured endpoint is that model.
pub struct Vectors {
    embedder: Embedder,
    cfg: crate::state::KgEmbed,
}

type Cache = Mutex<HashMap<String, Embedder>>;

fn cache() -> &'static Cache {
    static C: OnceLock<Cache> = OnceLock::new();
    C.get_or_init(Default::default)
}

/// How long a failed dimension probe is not tried again.
const PROBE_BACKOFF: Duration = Duration::from_secs(60);

enum Probe {
    Dims(i32),
    FailedAt(Instant),
}

fn probes() -> &'static Mutex<HashMap<String, Probe>> {
    static P: OnceLock<Mutex<HashMap<String, Probe>>> = OnceLock::new();
    P.get_or_init(Default::default)
}

/// The vector lane of this server: None without `KG_EMBED_URL`. Nothing is asked of the endpoint here (the client
/// is cached per configuration); the dimension probe, when `KG_EMBED_DIMS` is not set, happens only when a model has
/// to be registered, with a deadline, and a failed probe is not repeated for 60 s.
pub async fn vectors(cfg: &KgConfig) -> Option<Vectors> {
    let e = cfg.embed.as_ref()?;
    let key = format!("{}|{}|{:?}|{}", e.url, e.model, e.dims, e.query_prefix);
    let embedder = cache()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .entry(key)
        .or_insert_with(|| Embedder::new(crate::kg::worker::embed_config(e)))
        .clone();
    Some(Vectors {
        embedder,
        cfg: e.clone(),
    })
}

impl Vectors {
    fn key(&self) -> String {
        format!("{}|{}", self.cfg.url, self.cfg.model)
    }

    /// The configured dimension, or the endpoint's (one attempt within the request deadline; a failure is
    /// remembered for [`PROBE_BACKOFF`], so a dead endpoint costs one probe a minute, not one per request).
    async fn dims(&self) -> Option<i32> {
        if let Some(d) = self.cfg.dims {
            return Some(d);
        }
        let key = self.key();
        match probes().lock().unwrap_or_else(|p| p.into_inner()).get(&key) {
            Some(Probe::Dims(d)) => return Some(*d),
            Some(Probe::FailedAt(at)) if at.elapsed() < PROBE_BACKOFF => return None,
            _ => {}
        }
        let got = tokio::time::timeout(
            crate::kg::REQUEST_EMBED_TIMEOUT,
            self.embedder.embed_once(&["dimension probe".to_string()]),
        )
        .await;
        let out = match got {
            Ok(Ok(v)) => v.first().map(|x| x.len() as i32).filter(|d| *d > 0),
            Ok(Err(err)) => {
                tracing::warn!("pantry: the embedding endpoint does not answer: {err}");
                None
            }
            Err(_) => {
                tracing::warn!(
                    "pantry: the embedding endpoint did not answer the dimension probe in time"
                );
                None
            }
        };
        probes().lock().unwrap_or_else(|p| p.into_inner()).insert(
            key,
            match out {
                Some(d) => Probe::Dims(d),
                None => Probe::FailedAt(Instant::now()),
            },
        );
        out
    }

    /// The id of the active model when the configured endpoint is it. With `register`, a deployment that has no
    /// model yet gets this one (it becomes the active one, and its HNSW index is created): only the paths that
    /// write vectors do that, never a read. None: no vector lane (no model yet, or the configured model is not the
    /// active one: `corntchap kg-reembed` switches).
    async fn model_id(&self, db: &PgPool, register: bool) -> Option<i16> {
        match models::active(db).await {
            Ok(Some(a)) => crate::kg::worker::matches_active(&self.cfg, &a).then_some(a.id),
            Ok(None) if register => {
                let dims = self.dims().await?;
                match models::ensure(db, &self.cfg.model, dims).await {
                    Ok(m) => match models::active(db).await {
                        Ok(Some(a)) if a.id == m.id => Some(a.id),
                        _ => None,
                    },
                    Err(e) => {
                        tracing::warn!("pantry: registering the embedding model: {e}");
                        None
                    }
                }
            }
            Ok(None) => None,
            Err(e) => {
                tracing::warn!("pantry: reading the active embedding model: {e}");
                None
            }
        }
    }
}

/// pgvector text form `[0.1,0.2]`.
fn vec_text(v: &[f32]) -> String {
    let body: Vec<String> = v.iter().map(|x| x.to_string()).collect();
    format!("[{}]", body.join(","))
}

type Dirty = (Uuid, String, String, Vec<String>, String, DateTime<Utc>);

const DIRTY_SQL: &str = "select id, kind, title, tags, body, updated_at from memories
         where ($1::uuid is null or project_id = $1)
           and ($4::uuid[] is null or id = any($4))
           and (embedded_at is null or embedded_at < updated_at or model_id is distinct from $2)
         order by updated_at limit $3";

/// Stores vectors for memories read as `rows` (a vector None: the endpoint refused that memory; it is marked as
/// embedded without a vector, so it leaves the dirty set until it is edited). A memory saved again meanwhile (its
/// `updated_at` moved) stays dirty. Returns how many rows were settled.
async fn store_vectors(
    db: &PgPool,
    model: i16,
    rows: &[Dirty],
    vecs: Vec<Option<Vec<f32>>>,
) -> usize {
    let ids: Vec<Uuid> = rows.iter().map(|r| r.0).collect();
    let at: Vec<DateTime<Utc>> = rows.iter().map(|r| r.5).collect();
    let texts: Vec<Option<String>> = vecs
        .iter()
        .map(|x| x.as_ref().map(|x| vec_text(x)))
        .collect();
    let done = sqlx::query(
        "update memories m set embedding = t.e::halfvec, model_id = $2, embedded_at = now()
           from unnest($3::uuid[], $4::text[], $5::timestamptz[]) as t(id, e, u)
          where m.id = t.id and m.updated_at = t.u",
    )
    .bind(&ids)
    .bind(model)
    .bind(&ids)
    .bind(&texts)
    .bind(&at)
    .execute(db)
    .await;
    match done {
        Ok(r) => r.rows_affected() as usize,
        Err(e) => {
            tracing::warn!("pantry: storing memory vectors: {e}");
            0
        }
    }
}

/// Embed one memory right after it was saved (the request path): one attempt within the request deadline, no
/// retries. Best effort: an endpoint that is down or slow leaves the memory dirty for the leader's
/// [`embed_pending`]. Returns whether it was embedded.
pub async fn embed_saved(db: &PgPool, v: &Vectors, id: Uuid) -> bool {
    let Some(model) = v.model_id(db, true).await else {
        return false;
    };
    let rows: std::result::Result<Vec<Dirty>, sqlx::Error> = sqlx::query_as(DIRTY_SQL)
        .bind(None::<Uuid>)
        .bind(model)
        .bind(1_i64)
        .bind(Some(vec![id]))
        .fetch_all(db)
        .await;
    let Ok(rows) = rows else { return false };
    if rows.is_empty() {
        return false;
    }
    let inputs: Vec<String> = rows
        .iter()
        .map(|(_, kind, title, tags, body, _)| embed_text(kind, title, tags, body))
        .collect();
    let got = tokio::time::timeout(
        crate::kg::REQUEST_EMBED_TIMEOUT,
        v.embedder.embed_once(&inputs),
    )
    .await;
    let vecs = match got {
        Ok(Ok(x)) if x.len() == rows.len() => x,
        Ok(Ok(_)) => return false,
        Ok(Err(e)) => {
            tracing::debug!("pantry: embedding a saved memory: {e}");
            return false;
        }
        Err(_) => {
            tracing::debug!("pantry: embedding a saved memory took over the request deadline");
            return false;
        }
    };
    store_vectors(db, model, &rows, vecs.into_iter().map(Some).collect()).await > 0
}

/// Embed one batch of dirty memories, oldest first (the leader's path: retries, and an input the endpoint refuses
/// on its own is settled without a vector instead of blocking the ones behind it). Returns how many were settled;
/// a transient failure of the endpoint settles none.
async fn embed_batch(db: &PgPool, v: &Vectors, model: i16) -> usize {
    let rows: std::result::Result<Vec<Dirty>, sqlx::Error> = sqlx::query_as(DIRTY_SQL)
        .bind(None::<Uuid>)
        .bind(model)
        .bind(EMBED_BATCH)
        .bind(None::<Vec<Uuid>>)
        .fetch_all(db)
        .await;
    let Ok(rows) = rows else { return 0 };
    if rows.is_empty() {
        return 0;
    }
    let inputs: Vec<String> = rows
        .iter()
        .map(|(_, kind, title, tags, body, _)| embed_text(kind, title, tags, body))
        .collect();
    let vecs = match v.embedder.embed_lenient(&inputs).await {
        Ok(x) if x.len() == rows.len() => x,
        Ok(_) => return 0,
        Err(e) => {
            tracing::warn!("pantry: embedding memories: {e}");
            return 0;
        }
    };
    store_vectors(db, model, &rows, vecs).await
}

/// Batches one scheduled run embeds at most (a backlog is worked off over several runs).
const MAX_BATCHES_PER_RUN: usize = 20;

/// A batch that was full may have left more dirty memories behind.
fn more_to_embed(done: usize) -> bool {
    done as i64 >= EMBED_BATCH
}

/// Embed the dirty memories of every pot (the scheduled job of the jobs leader, the only place memories are embedded
/// outside a save: memories saved over REST or by `complete` get vectors without waiting for anything, and a model
/// switch re-embeds them all). Oldest first, so a backlog is worked off in order and every batch settles what it
/// reads. Nothing happens without `KG_EMBED_URL`, or while the endpoint is down. Returns how many were embedded.
pub async fn embed_pending(db: &PgPool, cfg: &KgConfig) -> usize {
    let Some(v) = vectors(cfg).await else {
        return 0;
    };
    let Some(model) = v.model_id(db, true).await else {
        return 0;
    };
    let mut total = 0;
    for _ in 0..MAX_BATCHES_PER_RUN {
        let n = embed_batch(db, &v, model).await;
        total += n;
        if !more_to_embed(n) {
            break;
        }
    }
    total
}

/// The vector lane of a recall: the pot's memories closest to the query, best first.
async fn vector_lane(
    c: &mut PgConnection,
    db: &PgPool,
    v: &Vectors,
    project: Uuid,
    query: &str,
    kind: Option<&str>,
    tags: &[String],
    limit: i64,
) -> Vec<(Uuid, Value)> {
    let Some(model) = v.model_id(db, false).await else {
        return vec![];
    };
    // one attempt within the request deadline: an endpoint that is down costs the lane, not the answer
    let Some(q) = crate::kg::embed_query_fast(&v.embedder, query, "pantry").await else {
        return vec![];
    };
    // `case` keeps a row of another model (another dimension) out of the distance
    let sql = format!(
        "select m.id, {MEMORY_JSON}
         from memories m join projects pr on pr.id = m.project_id
         where m.project_id = $1 and ($4::text is null or m.kind = $4) and m.tags @> $5
           and (case when m.model_id = $2 and m.embedding is not null then 1 - (m.embedding <=> $3::halfvec) end) >= $6
         order by (case when m.model_id = $2 and m.embedding is not null then 1 - (m.embedding <=> $3::halfvec) end) desc
         limit $7"
    );
    sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(project)
        .bind(model)
        .bind(vec_text(&q))
        .bind(kind)
        .bind(tags)
        .bind(MIN_SIMILARITY)
        .bind(limit)
        .fetch_all(&mut *c)
        .await
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------------------
// Resolving targets
// ---------------------------------------------------------------------------------------------------------

/// A target looked up in the pot: exactly one of `to_memory`, `to_task`, `to_repo`.
#[derive(Debug, Clone, Default)]
pub struct Resolved {
    pub to_memory: Option<Uuid>,
    pub to_task: Option<Uuid>,
    pub to_repo: Option<String>,
    pub to_path: Option<String>,
    pub to_symbol: Option<String>,
}

async fn repo_aliases(c: &mut PgConnection, pot: Uuid) -> Result<Vec<(String, String)>> {
    Ok(sqlx::query_as(
        "select name, norm_url from project_repos where project_id = $1 order by seq",
    )
    .bind(pot)
    .fetch_all(c)
    .await?)
}

/// A repository's `norm_url` by its alias in the pot (any case).
async fn repo_norm(c: &mut PgConnection, pot: &ProjectRow, alias: &str) -> Result<String> {
    let all = repo_aliases(c, pot.id).await?;
    all.iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(alias))
        .map(|(_, u)| u.clone())
        .ok_or_else(|| {
            let names: Vec<&str> = all.iter().map(|(n, _)| n.as_str()).collect();
            Error::NotFound(if names.is_empty() {
                format!(
                    "pot {} has no repositories (add one with add_repo)",
                    pot.key
                )
            } else {
                format!(
                    "pot {} has no repository {alias:?}; it has: {}",
                    pot.key,
                    names.join(", ")
                )
            })
        })
}

async fn memory_id(c: &mut PgConnection, pot: &ProjectRow, key: &str) -> Result<Uuid> {
    sqlx::query_scalar("select id from memories where project_id = $1 and key = $2")
        .bind(pot.id)
        .bind(key)
        .fetch_optional(c)
        .await?
        .ok_or_else(|| Error::NotFound(format!("no memory {key} in {}", pot.key)))
}

/// Look a target up for a new link: [`resolve_with`], with a symbol checked against the code graph.
pub async fn resolve(
    c: &mut PgConnection,
    p: &Principal,
    pot: &ProjectRow,
    t: &Target,
) -> Result<Resolved> {
    resolve_with(c, p, pot, t, true).await
}

/// Look a target up. Memories, tasks and repositories must belong to the pot (a memory in pot A is never
/// linked to pot B's things). With `check_code` a symbol must be in the repository's latest index (while the
/// repository has none, it is taken as given); reading and removing links do not check, they must still find
/// a link whose symbol has gone.
pub async fn resolve_with(
    c: &mut PgConnection,
    p: &Principal,
    pot: &ProjectRow,
    t: &Target,
    check_code: bool,
) -> Result<Resolved> {
    let mut r = Resolved::default();
    match t {
        Target::Memory(k) => r.to_memory = Some(memory_id(c, pot, k).await?),
        Target::Task(tr) => {
            let task = task_by_ref(c, p, tr).await?;
            if task.project_id != pot.id {
                return invalid(format!(
                    "task {tr} is not in pot {}: links stay inside a pot",
                    pot.key
                ));
            }
            r.to_task = Some(task.id);
        }
        Target::Repo(a) => r.to_repo = Some(repo_norm(c, pot, a).await?),
        Target::File { repo, path } => {
            r.to_repo = Some(repo_norm(c, pot, repo).await?);
            r.to_path = Some(path.clone());
        }
        Target::Symbol { repo, qual } => {
            let norm = repo_norm(c, pot, repo).await?;
            if check_code && symbol_exists(c, pot.team_id, &norm, qual).await? == Some(false) {
                return invalid(format!(
                    "no symbol {qual:?} in repository {repo}: link a symbol of its code graph (find_symbol or code_search finds ids)"
                ));
            }
            r.to_repo = Some(norm);
            r.to_symbol = Some(qual.clone());
        }
    }
    Ok(r)
}

/// Insert a link; false when it already existed.
async fn insert_link(
    c: &mut PgConnection,
    memory: Uuid,
    rel: &str,
    r: &Resolved,
    note: Option<&str>,
    origin: &str,
    by: Option<Uuid>,
) -> Result<bool> {
    let n = sqlx::query(
        "insert into memory_links (memory_id, rel, to_memory, to_task, to_repo, to_path, to_symbol, note, origin, created_by)
         values ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10) on conflict do nothing",
    )
    .bind(memory)
    .bind(rel)
    .bind(r.to_memory)
    .bind(r.to_task)
    .bind(&r.to_repo)
    .bind(&r.to_path)
    .bind(&r.to_symbol)
    .bind(note)
    .bind(origin)
    .bind(by)
    .execute(c)
    .await?
    .rows_affected();
    Ok(n > 0)
}

/// Would `from supersedes to` close a loop (does `to` already supersede `from`, directly or not)?
async fn supersede_cycle(c: &mut PgConnection, from: Uuid, to: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "with recursive s(id) as (
           select to_memory from memory_links where memory_id = $2 and rel = 'supersedes'
           union
           select l.to_memory from memory_links l join s on l.memory_id = s.id and l.rel = 'supersedes')
         select exists (select 1 from s where id = $1)",
    )
    .bind(from)
    .bind(to)
    .fetch_one(c)
    .await?)
}

fn origin_of(p: &Principal) -> &'static str {
    if p.is_user() { "person" } else { "agent" }
}

/// One link with its rules checked, inside the caller's transaction. False when it was already there.
pub async fn add_link(
    c: &mut PgConnection,
    p: &Principal,
    pot: &ProjectRow,
    from: Uuid,
    rel: &str,
    t: &Target,
    note: Option<&str>,
) -> Result<bool> {
    check_rel(rel, t)?;
    let r = resolve(c, p, pot, t).await?;
    if r.to_memory == Some(from) {
        return invalid("a memory cannot link to itself");
    }
    if let Some(to) = r.to_memory {
        if rel == "supersedes" {
            // one supersede link at a time per pot: two concurrent ones (A over B, B over A) cannot both pass the check
            sqlx::query("select pg_advisory_xact_lock(hashtextextended('memory:supersede:' || $1::text, 0))")
                .bind(pot.id)
                .execute(&mut *c)
                .await?;
        }
        if rel == "supersedes" && supersede_cycle(c, from, to).await? {
            return invalid(
                "that would make two memories supersede each other: the other one already supersedes this one",
            );
        }
        if rel == "contradicts" {
            // contradicts is mutual: one row says it
            let there: bool = sqlx::query_scalar(
                "select exists (select 1 from memory_links where memory_id = $1 and to_memory = $2 and rel = 'contradicts')",
            )
            .bind(to)
            .bind(from)
            .fetch_one(&mut *c)
            .await?;
            if there {
                return Ok(false);
            }
        }
    }
    insert_link(c, from, rel, &r, note, origin_of(p), Some(p.id)).await
}

// ---------------------------------------------------------------------------------------------------------
// Reading links
// ---------------------------------------------------------------------------------------------------------

#[derive(sqlx::FromRow)]
struct EdgeRow {
    id: Uuid,
    memory_id: Uuid,
    rel: String,
    to_memory: Option<Uuid>,
    from_key: String,
    from_title: String,
    to_key: Option<String>,
    to_title: Option<String>,
    task: Option<String>,
    to_repo: Option<String>,
    to_path: Option<String>,
    to_symbol: Option<String>,
    alias: Option<String>,
    note: Option<String>,
    origin: String,
    created_by: Option<String>,
    created_at: DateTime<Utc>,
}

const EDGE_SELECT: &str = "select l.id, l.memory_id, l.rel, l.to_memory, fm.key as from_key, fm.title as from_title,
        tm.key as to_key, tm.title as to_title,
        (select tp.key || '-' || t.number from tasks t join projects tp on tp.id = t.project_id where t.id = l.to_task) as task,
        l.to_repo, l.to_path, l.to_symbol,
        (select r.name from project_repos r where r.project_id = fm.project_id and r.norm_url = l.to_repo) as alias,
        l.note, l.origin, (select name from principals where id = l.created_by) as created_by, l.created_at
   from memory_links l join memories fm on fm.id = l.memory_id left join memories tm on tm.id = l.to_memory";

/// Links of the given memories, both directions.
async fn edges_of(c: &mut PgConnection, ids: &[Uuid]) -> Result<Vec<EdgeRow>> {
    let sql = format!(
        "{EDGE_SELECT} where l.memory_id = any($1) or l.to_memory = any($1) order by l.created_at, l.id"
    );
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(ids)
        .fetch_all(c)
        .await?)
}

/// The JSON of one link as seen from `me` (`direction` out: me links to it; in: it links to me). `missing`:
/// the `(norm_url, qual)` symbols that left their repository's index.
fn link_json(e: &EdgeRow, me: Uuid, missing: &HashSet<(String, String)>) -> Value {
    let outgoing = e.memory_id == me;
    let mut v = json!({
        "id": e.id.to_string(),
        "rel": e.rel,
        "direction": if outgoing { "out" } else { "in" },
        "origin": e.origin,
        "created_at": e.created_at,
        "stale": false,
    });
    let o = v.as_object_mut().unwrap();
    if let Some(n) = &e.note {
        o.insert("note".into(), json!(n));
    }
    if let Some(n) = &e.created_by {
        o.insert("created_by".into(), json!(n));
    }
    if !outgoing {
        o.insert("target_kind".into(), json!("memory"));
        o.insert("memory".into(), json!(e.from_key));
        o.insert("title".into(), json!(e.from_title));
        o.insert("to".into(), json!(format!("memory:{}", e.from_key)));
        return v;
    }
    if let Some(k) = &e.to_key {
        o.insert("target_kind".into(), json!("memory"));
        o.insert("memory".into(), json!(k));
        o.insert("title".into(), json!(e.to_title));
        o.insert("to".into(), json!(format!("memory:{k}")));
    } else if let Some(t) = &e.task {
        o.insert("target_kind".into(), json!("task"));
        o.insert("task".into(), json!(t));
        o.insert("to".into(), json!(format!("task:{t}")));
    } else if let Some(norm) = &e.to_repo {
        let name = e.alias.clone().unwrap_or_else(|| norm.clone());
        let t = match (&e.to_symbol, &e.to_path) {
            (Some(q), _) => Target::Symbol {
                repo: name.clone(),
                qual: q.clone(),
            },
            (None, Some(path)) => Target::File {
                repo: name.clone(),
                path: path.clone(),
            },
            (None, None) => Target::Repo(name.clone()),
        };
        o.insert("target_kind".into(), json!(t.kind()));
        o.insert("repo".into(), json!(name));
        if let Some(p) = &e.to_path {
            o.insert("path".into(), json!(p));
        }
        if let Some(q) = &e.to_symbol {
            o.insert("symbol".into(), json!(q));
        }
        let to = match &t {
            Target::Repo(a) => format!("repo:{a}"),
            Target::File { repo, path } => format!("file:{repo}:{path}"),
            Target::Symbol { repo, qual } => format!("symbol:{repo}:{qual}"),
            _ => unreachable!(),
        };
        o.insert("to".into(), json!(to));
        // the repository left the pot, or the symbol left its latest index
        let stale = e.alias.is_none()
            || e.to_symbol
                .as_deref()
                .is_some_and(|q| missing.contains(&(norm.clone(), q.to_string())));
        o.insert("stale".into(), json!(stale));
    }
    v
}

/// The team of the pot a memory is in: whose access its code links are checked against.
async fn memory_team(c: &mut PgConnection, memory: Uuid) -> Result<Uuid> {
    sqlx::query_scalar(
        "select pr.team_id from memories m join projects pr on pr.id = m.project_id where m.id = $1",
    )
    .bind(memory)
    .fetch_optional(c)
    .await?
    .ok_or_else(|| Error::NotFound("memory not found".into()))
}

/// `{key, links, linked_from}` of a memory: what it links to, and the memories that link to it.
pub async fn links_view(c: &mut PgConnection, key: &str, id: Uuid) -> Result<Value> {
    let edges = edges_of(c, &[id]).await?;
    let team = memory_team(c, id).await?;
    let missing = missing_symbols(c, team, &symbol_pairs(&edges)).await?;
    let links: Vec<Value> = edges
        .iter()
        .filter(|e| e.memory_id == id)
        .map(|e| link_json(e, id, &missing))
        .collect();
    let from: Vec<Value> = edges
        .iter()
        .filter(|e| e.memory_id != id)
        .map(|e| link_json(e, id, &missing))
        .collect();
    Ok(json!({"key": key, "links": links, "linked_from": from}))
}

/// `links`, `linked_from`, `superseded_by` and `contradicts` of one memory, put into its JSON (`get_memory`).
pub async fn decorate_full(c: &mut PgConnection, id: Uuid, m: &mut Value) -> Result<()> {
    let key = m["key"].as_str().unwrap_or_default().to_string();
    let view = links_view(c, &key, id).await?;
    m["links"] = view["links"].clone();
    m["linked_from"] = view["linked_from"].clone();
    let by = successors_direct(c, &[id]).await?;
    if let Some(new) = by.get(&id) {
        m["superseded_by"] = json!(new.1);
    }
    let mut conflicts: Vec<String> = vec![];
    for e in edges_of(c, &[id]).await? {
        if e.rel == "contradicts" {
            let other = if e.memory_id == id {
                e.to_key.clone()
            } else {
                Some(e.from_key.clone())
            };
            if let Some(k) = other
                && !conflicts.contains(&k)
            {
                conflicts.push(k);
            }
        }
    }
    if !conflicts.is_empty() {
        m["contradicts"] = json!(conflicts);
    }
    Ok(())
}

/// `contradicts` of recall results: the keys each hit is in conflict with.
pub async fn conflicts_of(
    c: &mut PgConnection,
    ids: &[Uuid],
) -> Result<HashMap<Uuid, Vec<String>>> {
    let rows: Vec<(Uuid, String)> = sqlx::query_as(
        "select l.memory_id, o.key from memory_links l join memories o on o.id = l.to_memory
          where l.rel = 'contradicts' and l.memory_id = any($1)
         union
         select l.to_memory, o.key from memory_links l join memories o on o.id = l.memory_id
          where l.rel = 'contradicts' and l.to_memory = any($1)",
    )
    .bind(ids)
    .fetch_all(c)
    .await?;
    let mut out: HashMap<Uuid, Vec<String>> = HashMap::new();
    for (id, key) in rows {
        let l = out.entry(id).or_default();
        if !l.contains(&key) {
            l.push(key);
        }
    }
    for l in out.values_mut() {
        l.sort();
    }
    Ok(out)
}

/// For each given memory that something supersedes: that memory's id and key (the newest superseder).
async fn successors_direct(
    c: &mut PgConnection,
    ids: &[Uuid],
) -> Result<HashMap<Uuid, (Uuid, String)>> {
    let rows: Vec<(Uuid, Uuid, String)> = sqlx::query_as(
        "select distinct on (l.to_memory) l.to_memory, l.memory_id, n.key
           from memory_links l join memories n on n.id = l.memory_id
          where l.rel = 'supersedes' and l.to_memory = any($1)
          order by l.to_memory, l.created_at desc, l.id",
    )
    .bind(ids)
    .fetch_all(c)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(old, id, key)| (old, (id, key)))
        .collect())
}

/// Superseded memories among `ids` with the id and key of the memory that finally took their place
/// (following chains of supersedes, at most five hops).
pub async fn successors(
    c: &mut PgConnection,
    ids: &[Uuid],
) -> Result<HashMap<Uuid, (Uuid, String)>> {
    let mut out: HashMap<Uuid, (Uuid, String)> = HashMap::new();
    let mut frontier: Vec<Uuid> = ids.to_vec();
    let mut origin: HashMap<Uuid, Uuid> = ids.iter().map(|i| (*i, *i)).collect();
    for _ in 0..5 {
        if frontier.is_empty() {
            break;
        }
        let step = successors_direct(c, &frontier).await?;
        let mut next = vec![];
        for (old, (new, key)) in step {
            let root = origin.get(&old).copied().unwrap_or(old);
            out.insert(root, (new, key));
            origin.insert(new, root);
            next.push(new);
        }
        frontier = next;
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------------------
// Recall: about, supersedes, expansion
// ---------------------------------------------------------------------------------------------------------

/// Does a code link answer an anchor, counting the symbols `near` it (a symbol's callers and callees)? A link
/// about one of those symbols answers a symbol anchor too.
pub fn covers_near(
    anchor: &Anchor,
    near: &HashSet<String>,
    link_path: Option<&str>,
    link_symbol: Option<&str>,
) -> bool {
    covers(anchor, link_path, link_symbol)
        || (matches!(anchor, Anchor::Symbol(_)) && link_symbol.is_some_and(|s| near.contains(s)))
}

/// Qualified names of the direct callers and callees of a symbol in a repository's latest index that `team` may
/// read; empty when the repository has no index, the symbol is not in it or the graph is another team's.
async fn symbol_neighbours(db: &PgPool, team: Uuid, norm_url: &str, qual: &str) -> Vec<String> {
    let Ok(mut c) = db.acquire().await else {
        return vec![];
    };
    let Ok(Some((repo, true))) = graph_of(&mut c, team, norm_url).await else {
        return vec![];
    };
    let Ok(kg::query::Resolved::One(s)) = kg::query::resolve(&mut c, repo, qual).await else {
        return vec![];
    };
    match kg::query::neighbors(
        &mut c,
        repo,
        s.id,
        kg::query::Dir::Both,
        &[kg::model::Rel::Calls],
        1,
        crate::code_tools::NEIGHBOUR_ANCHORS,
    )
    .await
    {
        Ok((hops, _)) => hops.into_iter().map(|h| h.symbol.qual).collect(),
        Err(_) => vec![],
    }
}

/// The memories `recall about=` asks for: a task, a memory's neighbours, or code (a repository, a path, a
/// symbol) as [`covers_near`] decides. Also the memories learned on the task.
pub async fn about_ids(
    c: &mut PgConnection,
    db: &PgPool,
    p: &Principal,
    pot: &ProjectRow,
    spec: &str,
) -> Result<HashSet<Uuid>> {
    let t = parse_target(spec)?;
    // a symbol that left the index still finds what was linked to it
    let r = resolve_with(c, p, pot, &t, false).await?;
    let mut out: HashSet<Uuid> = HashSet::new();
    if let Some(task) = r.to_task {
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "select m.id from memories m where m.project_id = $1
               and (m.task_id = $2 or exists (select 1 from memory_links l where l.memory_id = m.id and l.to_task = $2))",
        )
        .bind(pot.id)
        .bind(task)
        .fetch_all(&mut *c)
        .await?;
        out.extend(ids);
    } else if let Some(mem) = r.to_memory {
        for e in edges_of(c, &[mem]).await? {
            out.insert(if e.memory_id == mem {
                e.to_memory.unwrap_or(mem)
            } else {
                e.memory_id
            });
        }
        out.remove(&mem);
    } else if let Some(norm) = &r.to_repo {
        let anchor = match (&r.to_path, &r.to_symbol) {
            (_, Some(q)) => Anchor::Symbol(q.clone()),
            (Some(p), None) => Anchor::Path(p.clone()),
            (None, None) => Anchor::Repo,
        };
        let near: HashSet<String> = match &anchor {
            Anchor::Symbol(q) => symbol_neighbours(db, pot.team_id, norm, q)
                .await
                .into_iter()
                .collect(),
            _ => HashSet::new(),
        };
        let rows: Vec<(Uuid, Option<String>, Option<String>)> = sqlx::query_as(
            "select l.memory_id, l.to_path, l.to_symbol from memory_links l join memories m on m.id = l.memory_id
              where m.project_id = $1 and l.to_repo = $2",
        )
        .bind(pot.id)
        .bind(norm)
        .fetch_all(&mut *c)
        .await?;
        for (id, path, sym) in rows {
            if covers_near(&anchor, &near, path.as_deref(), sym.as_deref()) {
                out.insert(id);
            }
        }
    }
    Ok(out)
}

/// Most memories listed on a symbol, file, directory or repository of the code tools.
const CODE_MEMORIES: usize = 20;

/// The anchor an `explain_code` answer is about: what `kind` (repo, module, file or symbol) and `target`
/// (`""`, a directory without its slash, a path, a qualified name) say.
pub fn explain_anchor(kind: &str, target: &str) -> Anchor {
    match kind {
        "module" => Anchor::Path(format!("{}/", target.trim_end_matches('/'))),
        "file" => Anchor::Path(target.to_string()),
        "symbol" => Anchor::Symbol(target.to_string()),
        _ => Anchor::Repo,
    }
}

/// `CodeMemory` rows (`key`, `title`, `kind`) of the pot's memories linked to the code an anchor names in one of
/// its repositories, newest first; superseded memories are left out.
pub async fn code_memories(
    db: &PgPool,
    project: Uuid,
    norm_url: &str,
    anchor: &Anchor,
) -> Result<Vec<Value>> {
    let rows: Vec<(String, String, String, Option<String>, Option<String>)> = sqlx::query_as(
        "select m.key, m.title, m.kind, l.to_path, l.to_symbol
           from memory_links l join memories m on m.id = l.memory_id
          where m.project_id = $1 and l.to_repo = $2 and l.rel in ('about', 'relates_to')
            and not exists (select 1 from memory_links s where s.to_memory = m.id and s.rel = 'supersedes')
          order by m.updated_at desc, m.key",
    )
    .bind(project)
    .bind(norm_url)
    .fetch_all(db)
    .await?;
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = vec![];
    for (key, title, kind, path, sym) in rows {
        if covers(anchor, path.as_deref(), sym.as_deref()) && seen.insert(key.clone()) {
            out.push(json!({"key": key, "title": title, "kind": kind}));
            if out.len() >= CODE_MEMORIES {
                break;
            }
        }
    }
    Ok(out)
}

/// Memories added to a recall by following links from its best hits: memories linked directly
/// (`relates_to`, `derived_from`, `contradicts`, both directions) and those sharing a task or code target.
/// Superseded memories are left out. Each comes with its `via` (`<rel>:<hit key>`), direct links first.
pub async fn expansion(
    c: &mut PgConnection,
    project: Uuid,
    hits: &[Uuid],
    kind: Option<&str>,
    tags: &[String],
    skip: &HashSet<Uuid>,
) -> Result<Vec<(Uuid, Value, String)>> {
    if hits.is_empty() {
        return Ok(vec![]);
    }
    let sql = format!(
        "select m.id, x.rel, hk.key, {MEMORY_JSON}
           from (
             select case when l.memory_id = h.id then l.to_memory else l.memory_id end as other,
                    l.rel as rel, h.id as hit, 0 as prio
               from unnest($2::uuid[]) as h(id)
               join memory_links l on (l.memory_id = h.id and l.to_memory is not null) or l.to_memory = h.id
              where l.rel in ('relates_to', 'derived_from', 'contradicts')
             union all
             select b.memory_id, 'about', h.id, 1
               from unnest($2::uuid[]) as h(id)
               join memory_links a on a.memory_id = h.id and a.rel in ('about', 'relates_to') and a.to_memory is null
                    and (a.to_task is not null or a.to_path is not null or a.to_symbol is not null)
               join memory_links b on b.memory_id <> h.id and b.rel in ('about', 'relates_to') and b.to_memory is null
                    and b.to_task is not distinct from a.to_task and b.to_repo is not distinct from a.to_repo
                    and b.to_path is not distinct from a.to_path and b.to_symbol is not distinct from a.to_symbol
           ) x
           join memories m on m.id = x.other and m.project_id = $1
           join memories hk on hk.id = x.hit
           join projects pr on pr.id = m.project_id
          where not exists (select 1 from memory_links s where s.to_memory = m.id and s.rel = 'supersedes')
            and ($3::text is null or m.kind = $3) and m.tags @> $4
          order by x.prio, m.updated_at desc"
    );
    let rows: Vec<(Uuid, String, String, Value)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(project)
        .bind(hits)
        .bind(kind)
        .bind(tags)
        .fetch_all(c)
        .await?;
    let mut seen: HashSet<Uuid> = skip.clone();
    let mut out = vec![];
    for (id, rel, hit_key, json) in rows {
        if seen.insert(id) {
            out.push((id, json, format!("{rel}:{hit_key}")));
            if out.len() >= MAX_EXPANDED {
                break;
            }
        }
    }
    Ok(out)
}

/// Memories by id with their JSON, in the order of `ids`, honouring the kind and tag filters.
pub async fn fetch_by_ids(
    c: &mut PgConnection,
    project: Uuid,
    ids: &[Uuid],
    kind: Option<&str>,
    tags: &[String],
) -> Result<Vec<(Uuid, Value)>> {
    let sql = format!(
        "select m.id, {MEMORY_JSON} from memories m join projects pr on pr.id = m.project_id
          where m.project_id = $1 and m.id = any($2) and ($3::text is null or m.kind = $3) and m.tags @> $4"
    );
    let rows: Vec<(Uuid, Value)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(project)
        .bind(ids)
        .bind(kind)
        .bind(tags)
        .fetch_all(c)
        .await?;
    let mut by: HashMap<Uuid, Value> = rows.into_iter().collect();
    Ok(ids
        .iter()
        .filter_map(|i| by.remove(i).map(|v| (*i, v)))
        .collect())
}

/// The memory lanes of a recall with a query, fused: full-text (already ranked) and vectors.
pub async fn vector_hits(
    c: &mut PgConnection,
    db: &PgPool,
    v: &Vectors,
    project: Uuid,
    query: &str,
    kind: Option<&str>,
    tags: &[String],
    limit: i64,
) -> Vec<(Uuid, Value)> {
    vector_lane(c, db, v, project, query, kind, tags, limit).await
}

// ---------------------------------------------------------------------------------------------------------
// Tools: link_memory, unlink_memory, memory_neighbors
// ---------------------------------------------------------------------------------------------------------

fn clean_note(note: Option<&str>) -> Result<Option<String>> {
    match note.map(str::trim).filter(|n| !n.is_empty()) {
        None => Ok(None),
        Some(n) if n.chars().count() > MAX_NOTE => {
            invalid(format!("note is longer than {MAX_NOTE} characters"))
        }
        Some(n) => Ok(Some(n.to_string())),
    }
}

/// Link a memory to another memory, a task or code. Idempotent: the same link twice is one link.
pub async fn link_memory(
    db: &PgPool,
    p: &Principal,
    project: &str,
    key: &str,
    to: &str,
    rel: Option<&str>,
    note: Option<&str>,
) -> Result<Value> {
    let key = pantry::key_of(key)?;
    let to = canonical(db, p, project, to).await?;
    let target = parse_target(&to)?;
    let rel = rel
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .map(str::to_lowercase)
        .unwrap_or_else(|| default_rel(&target).to_string());
    let note = clean_note(note)?;
    let mut tx = db.begin().await?;
    let pot = project_by_key(&mut tx, p, &project.trim().to_uppercase()).await?;
    let id = memory_id(&mut tx, &pot, &key).await?;
    add_link(&mut tx, p, &pot, id, &rel, &target, note.as_deref()).await?;
    let out = links_view(&mut tx, &key, id).await?;
    tx.commit().await?;
    Ok(out)
}

/// Remove links from a memory to one target (all relations, or just `rel`). People and admins remove any;
/// an agent only the links it made (auto and migrated links are not its to remove).
pub async fn unlink_memory(
    db: &PgPool,
    p: &Principal,
    project: &str,
    key: &str,
    to: &str,
    rel: Option<&str>,
) -> Result<Value> {
    let key = pantry::key_of(key)?;
    let target = parse_target(to)?;
    let rel = rel
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .map(str::to_lowercase);
    if let Some(r) = &rel
        && !RELS.contains(&r.as_str())
    {
        return invalid(format!(
            "unknown relation {r:?}: one of {}",
            RELS.join(", ")
        ));
    }
    let mut tx = db.begin().await?;
    let pot = project_by_key(&mut tx, p, &project.trim().to_uppercase()).await?;
    let id = memory_id(&mut tx, &pot, &key).await?;
    // a repository that left the pot can still be named by its url, to clear what pointed at it
    let r = match resolve_with(&mut tx, p, &pot, &target, false).await {
        Ok(r) => r,
        Err(Error::NotFound(m))
            if matches!(
                target,
                Target::Repo(_) | Target::File { .. } | Target::Symbol { .. }
            ) =>
        {
            let (repo, path, sym) = match &target {
                Target::Repo(a) => (a.clone(), None, None),
                Target::File { repo, path } => (repo.clone(), Some(path.clone()), None),
                Target::Symbol { repo, qual } => (repo.clone(), None, Some(qual.clone())),
                _ => unreachable!(),
            };
            let exists: bool = sqlx::query_scalar(
                "select exists (select 1 from memory_links where memory_id = $1 and to_repo = $2)",
            )
            .bind(id)
            .bind(&repo)
            .fetch_one(&mut *tx)
            .await?;
            if !exists {
                return Err(Error::NotFound(m));
            }
            Resolved {
                to_repo: Some(repo),
                to_path: path,
                to_symbol: sym,
                ..Default::default()
            }
        }
        Err(e) => return Err(e),
    };
    let rows: Vec<(Uuid, Option<Uuid>)> = sqlx::query_as(
        "select id, created_by from memory_links
          where memory_id = $1 and ($2::text is null or rel = $2)
            and to_memory is not distinct from $3 and to_task is not distinct from $4
            and to_repo is not distinct from $5 and to_path is not distinct from $6
            and to_symbol is not distinct from $7
          for update",
    )
    .bind(id)
    .bind(rel.as_deref())
    .bind(r.to_memory)
    .bind(r.to_task)
    .bind(&r.to_repo)
    .bind(&r.to_path)
    .bind(&r.to_symbol)
    .fetch_all(&mut *tx)
    .await?;
    if rows.is_empty() {
        return Err(Error::NotFound(format!(
            "memory {key} has no such link to {to}"
        )));
    }
    if !p.can_plan() && !p.is_super_admin() && rows.iter().any(|(_, by)| *by != Some(p.id)) {
        return Err(Error::Forbidden(format!(
            "a link of {key} to {to} was made by someone else (or automatically): agents only unlink their own links; ask a human"
        )));
    }
    let ids: Vec<Uuid> = rows.into_iter().map(|r| r.0).collect();
    sqlx::query("delete from memory_links where id = any($1)")
        .bind(&ids)
        .execute(&mut *tx)
        .await?;
    let out = links_view(&mut tx, &key, id).await?;
    tx.commit().await?;
    Ok(out)
}

/// Walk the graph from a memory: its links and the memories that link to it, then theirs, to `depth` (1 to 3)
/// hops over memory-to-memory links. Memories carry an excerpt; tasks and code hang on the memory they belong
/// to (`via`). Page cursors are positions in the walk.
pub async fn neighbors(
    db: &PgPool,
    p: &Principal,
    project: &str,
    key: &str,
    rels: &[String],
    depth: Option<i64>,
    page: &cratestack::CursorPageInput,
) -> Result<(Vec<Value>, Option<String>)> {
    let key = pantry::key_of(key)?;
    for r in rels {
        if !RELS.contains(&r.as_str()) {
            return invalid(format!(
                "unknown relation {r:?}: one of {}",
                RELS.join(", ")
            ));
        }
    }
    let depth = depth.unwrap_or(1).clamp(1, 3);
    let paging = crate::paging::paging(
        page,
        "rn",
        1,
        crate::paging::DEFAULT_LIMIT,
        crate::paging::MAX_LIMIT,
    )?;
    let mut c = db.acquire().await?;
    let pot = project_by_key(&mut c, p, &project.trim().to_uppercase()).await?;
    let root = memory_id(&mut c, &pot, &key).await?;

    let mut visited: HashSet<Uuid> = HashSet::from([root]);
    let mut frontier = vec![root];
    let mut walk: Vec<Value> = vec![];
    let mut seen_edges: HashSet<Uuid> = HashSet::new();
    let mut memory_ids: Vec<Uuid> = vec![];
    'levels: for d in 1..=depth {
        if frontier.is_empty() {
            break;
        }
        let edges = edges_of(&mut c, &frontier).await?;
        let missing = missing_symbols(&mut c, pot.team_id, &symbol_pairs(&edges)).await?;
        let mut next = vec![];
        for e in edges {
            if (!rels.is_empty() && !rels.contains(&e.rel)) || !seen_edges.insert(e.id) {
                continue;
            }
            // read the edge from its end in the frontier
            let outgoing = frontier.contains(&e.memory_id);
            let (here, here_key, far) = if outgoing {
                (e.memory_id, e.from_key.clone(), e.to_memory)
            } else {
                (
                    e.to_memory.unwrap_or(e.memory_id),
                    e.to_key.clone().unwrap_or_default(),
                    Some(e.memory_id),
                )
            };
            let mut v = link_json(&e, here, &missing);
            let o = v.as_object_mut().unwrap();
            o.insert("depth".into(), json!(d));
            if here != root {
                o.insert("via".into(), json!(here_key));
            }
            if let Some(m) = far {
                if visited.insert(m) {
                    next.push(m);
                }
                memory_ids.push(m);
                o.insert("memory_id".into(), json!(m.to_string()));
            }
            walk.push(v);
            if walk.len() >= MAX_WALK {
                break 'levels;
            }
        }
        frontier = next;
    }
    // memories come with an excerpt
    let found = fetch_by_ids(&mut c, pot.id, &memory_ids, None, &[]).await?;
    let mut by: HashMap<String, Value> =
        found.into_iter().map(|(i, v)| (i.to_string(), v)).collect();
    for v in walk.iter_mut() {
        let o = v.as_object_mut().unwrap();
        if let Some(id) = o
            .remove("memory_id")
            .and_then(|i| i.as_str().map(String::from))
            && let Some(mut m) = by.remove(&id)
        {
            cut_body(&mut m);
            o.insert("memory_view".into(), m);
        }
    }
    let start: usize = paging
        .key(0)
        .and_then(|k| k.parse().ok())
        .map_or(0, |n: usize| n + 1);
    let take = paging.fetch() as usize;
    let rows: Vec<(Value, crate::paging::Keys)> = walk
        .into_iter()
        .enumerate()
        .skip(start)
        .take(take)
        .map(|(i, v)| (shape_edge(v), vec![Some(i.to_string())]))
        .collect();
    Ok(crate::paging::finish(rows, &paging))
}

/// A walk entry as `MemoryEdgeView`: the link's fields, the far memory as `memory`.
fn shape_edge(mut v: Value) -> Value {
    let o = v.as_object_mut().unwrap();
    // the far memory comes with its excerpt; the link's own `memory` (its key) gives way to it
    o.remove("memory");
    if let Some(view) = o.remove("memory_view") {
        o.insert("memory".into(), view);
    }
    o.remove("id");
    o.remove("title");
    o.remove("to");
    o.remove("note");
    o.remove("origin");
    o.remove("created_at");
    o.remove("created_by");
    v
}

fn cut_body(m: &mut Value) {
    let body = m["body"].as_str().unwrap_or("");
    if body.chars().count() > pantry::EXCERPT {
        let cut: String = body.chars().take(pantry::EXCERPT).collect();
        m["body"] = json!(format!("{}…", cut.trim_end()));
        m["truncated"] = json!(true);
    }
}

// ---------------------------------------------------------------------------------------------------------
// Links made on save
// ---------------------------------------------------------------------------------------------------------

/// Links a `remember` asks for (`about`: a comma list of `to` forms; `supersedes`: a key), inside its
/// transaction. `about` forms that name memories link `relates_to`.
pub async fn apply_requested(
    c: &mut PgConnection,
    p: &Principal,
    pot: &ProjectRow,
    memory: Uuid,
    about: &[String],
    supersedes: Option<&str>,
) -> Result<()> {
    for to in about {
        let t = parse_target(to)?;
        let rel = default_rel(&t);
        add_link(c, p, pot, memory, rel, &t, None).await?;
    }
    if let Some(k) = supersedes.map(str::trim).filter(|k| !k.is_empty()) {
        let t = Target::Memory(pantry::key_of(k)?);
        add_link(c, p, pot, memory, "supersedes", &t, None).await?;
    }
    Ok(())
}

/// Links found in the text of a memory (`origin = 'auto'`): task references (`PAY-12`, other than the task it
/// was learned on) and memory keys in backticks. Code mentions are [`code_auto_links`] (they need the code graph).
pub async fn auto_links(
    c: &mut PgConnection,
    pot: &ProjectRow,
    memory: Uuid,
    own_key: &str,
    own_task: Option<Uuid>,
    text: &str,
) -> Result<()> {
    let numbers = crate::forge::events::refs_in(text, &pot.key);
    if !numbers.is_empty() {
        let tasks: Vec<Uuid> = sqlx::query_scalar(
            "select id from tasks where project_id = $1 and number = any($2::bigint[]) and id is distinct from $3",
        )
        .bind(pot.id)
        .bind(&numbers)
        .bind(own_task)
        .fetch_all(&mut *c)
        .await?;
        for t in tasks {
            let r = Resolved {
                to_task: Some(t),
                ..Default::default()
            };
            insert_link(c, memory, "relates_to", &r, None, "auto", None).await?;
        }
    }
    let keys: Vec<String> = backticked_keys(text)
        .into_iter()
        .filter(|k| k != own_key)
        .collect();
    if !keys.is_empty() {
        let others: Vec<Uuid> = sqlx::query_scalar(
            "select id from memories where project_id = $1 and key = any($2) and id <> $3",
        )
        .bind(pot.id)
        .bind(&keys)
        .bind(memory)
        .fetch_all(&mut *c)
        .await?;
        for m in others {
            let r = Resolved {
                to_memory: Some(m),
                ..Default::default()
            };
            insert_link(c, memory, "relates_to", &r, None, "auto", None).await?;
        }
    }
    Ok(())
}

/// Most code links one memory gets from its text.
const MAX_CODE_MENTIONS: usize = 10;

/// Mentions that are not memory keys: a backticked word that is the key of a memory of the pot is a link to
/// that memory (made by [`auto_links`]), not a mention of a symbol of the same name.
pub fn without_memory_keys(
    mentions: Vec<kg::mentions::Mention>,
    keys: &HashSet<String>,
) -> Vec<kg::mentions::Mention> {
    mentions
        .into_iter()
        .filter(|m| !(m.kind == kg::mentions::MentionKind::Identifier && keys.contains(&m.text)))
        .collect()
}

/// `about` links of origin `auto` from the code a memory's text mentions: backticked identifiers and paths that
/// name exactly one symbol or file of the pot's indexed repositories (an ambiguous name makes no link). Needs
/// the code graph, so it runs after the save has committed; links already there stay.
pub async fn code_auto_links(db: &PgPool, memory: Uuid) -> Result<usize> {
    let Some((project, title, body)): Option<(Uuid, String, String)> =
        sqlx::query_as("select project_id, title, body from memories where id = $1")
            .bind(memory)
            .fetch_optional(db)
            .await?
    else {
        return Ok(0);
    };
    let text = link_text(&title, &body);
    let mentions = kg::mentions::candidates(&text);
    if mentions.is_empty() {
        return Ok(0);
    }
    // only repositories whose graph the pot's team may read are searched for what the text mentions
    let sql = format!(
        "select r.name, k.id, r.norm_url from project_repos r join projects pr on pr.id = r.project_id
           join kg_repos k on k.norm_url = r.norm_url
          where r.project_id = $1 and k.indexed_sha is not null and {} order by r.seq",
        crate::kg::access::readable_sql("k", "pr.team_id")
    );
    let repos: Vec<(String, Uuid, String)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(project)
        .fetch_all(db)
        .await?;
    if repos.is_empty() {
        return Ok(0);
    }
    let keys: HashSet<String> =
        sqlx::query_scalar("select key from memories where project_id = $1 and key = any($2)")
            .bind(project)
            .bind(backticked_keys(&text))
            .fetch_all(db)
            .await?
            .into_iter()
            .collect();
    let mentions = without_memory_keys(mentions, &keys);
    let aliases: Vec<(String, Uuid)> = repos.iter().map(|r| (r.0.clone(), r.1)).collect();
    let refs = kg::mentions::resolve_mentions(db, &aliases, &mentions)
        .await
        .map_err(|e| Error::Internal(format!("{e:#}")))?;
    let mut c = db.acquire().await?;
    let mut made = 0;
    for r in refs.into_iter().take(MAX_CODE_MENTIONS) {
        let Some(norm) = repos.iter().find(|x| x.1 == r.repo).map(|x| x.2.clone()) else {
            continue;
        };
        let res = Resolved {
            to_repo: Some(norm),
            to_path: if r.qual.is_none() { Some(r.path) } else { None },
            to_symbol: r.qual,
            ..Default::default()
        };
        if insert_link(&mut c, memory, "about", &res, None, "auto", None).await? {
            made += 1;
        }
    }
    Ok(made)
}

/// Text that auto links are read from.
pub fn link_text(title: &str, body: &str) -> String {
    format!("{title}\n{body}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> Target {
        parse_target(s).unwrap()
    }

    #[test]
    fn targets_parse() {
        assert_eq!(
            t("memory:Deploy-Notes"),
            Target::Memory("deploy-notes".into())
        );
        assert_eq!(t("task:pay-3"), Target::Task("PAY-3".into()));
        assert_eq!(t("repo:backend"), Target::Repo("backend".into()));
        assert_eq!(
            t("file:backend:/src/lib.rs"),
            Target::File {
                repo: "backend".into(),
                path: "src/lib.rs".into()
            }
        );
        assert_eq!(t("file:backend:src/").kind(), "directory");
        assert_eq!(t("file:backend:src/a.rs").kind(), "file");
        // a qualified name keeps its own colons
        assert_eq!(
            t("symbol:backend:src/a.rs::Outer::run"),
            Target::Symbol {
                repo: "backend".into(),
                qual: "src/a.rs::Outer::run".into()
            }
        );
        for bad in [
            "",
            "deploy",
            "url:x",
            "task:PAY",
            "file:backend",
            "file:backend:",
            "symbol::x",
            "repo:",
            "memory:!!!",
        ] {
            assert!(parse_target(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn relations_fit_their_targets() {
        let mem = t("memory:a");
        let task = t("task:PAY-1");
        let repo = t("repo:backend");
        let file = t("file:backend:x.rs");
        let sym = t("symbol:backend:x.rs::f");
        for (rel, ok, no) in [
            ("relates_to", vec![&mem, &task], vec![&repo, &file, &sym]),
            ("derived_from", vec![&mem, &task], vec![&repo, &file, &sym]),
            ("about", vec![&task, &repo, &file, &sym], vec![&mem]),
            ("supersedes", vec![&mem], vec![&task, &repo, &file, &sym]),
            ("contradicts", vec![&mem], vec![&task, &repo, &file, &sym]),
        ] {
            for x in ok {
                assert!(check_rel(rel, x).is_ok(), "{rel} {x:?}");
            }
            for x in no {
                assert!(check_rel(rel, x).is_err(), "{rel} {x:?}");
            }
        }
        assert!(check_rel("likes", &mem).is_err());
        assert_eq!(default_rel(&mem), "relates_to");
        assert_eq!(default_rel(&task), "relates_to");
        assert_eq!(default_rel(&repo), "about");
        assert_eq!(default_rel(&sym), "about");
        let msg = check_rel("supersedes", &task).unwrap_err().to_string();
        assert!(msg.contains("another memory"), "{msg}");
    }

    #[test]
    fn qualified_names_give_their_file() {
        assert_eq!(qual_path("src/a.rs::Outer::run"), "src/a.rs");
        assert_eq!(qual_path("docs/x.md#install"), "docs/x.md");
        assert_eq!(qual_path("src/a.rs"), "src/a.rs");
    }

    #[test]
    fn code_anchors_cover_what_is_about_them() {
        let file = Anchor::Path("src/pay/mod.rs".into());
        // the file itself, a directory above it, a symbol inside it
        assert!(covers(&file, Some("src/pay/mod.rs"), None));
        assert!(covers(&file, Some("src/"), None));
        assert!(covers(&file, None, Some("src/pay/mod.rs::charge")));
        // another file, a sibling directory, the bare repository
        assert!(!covers(&file, Some("src/pay/other.rs"), None));
        assert!(!covers(&file, Some("src/shop/"), None));
        assert!(!covers(&file, None, None));
        // a directory takes what is in it
        let dir = Anchor::Path("src/pay/".into());
        assert!(covers(&dir, Some("src/pay/mod.rs"), None));
        assert!(covers(&dir, None, Some("src/pay/mod.rs::charge")));
        assert!(!covers(&dir, Some("src/shop/x.rs"), None));
        // a symbol takes its own links, and those about its file or a directory above it
        let sym = Anchor::Symbol("src/pay/mod.rs::charge".into());
        assert!(covers(&sym, None, Some("src/pay/mod.rs::charge")));
        assert!(covers(&sym, Some("src/pay/mod.rs"), None));
        assert!(covers(&sym, Some("src/"), None));
        assert!(!covers(&sym, None, Some("src/pay/mod.rs::refund")));
        assert!(!covers(&sym, Some("src/shop/x.rs"), None));
        assert!(covers(&Anchor::Repo, None, None));
    }

    #[test]
    fn auto_link_sources() {
        assert_eq!(
            backticked_keys(
                "see `deploy-notes` and `API.v2`, not `two words` or `x` `deploy-notes`"
            ),
            vec!["deploy-notes", "x"]
        );
        assert!(backticked_keys("no ticks").is_empty());
        assert!(backticked_keys("`Upper` `-lead`").is_empty());
        // task references are the ones the migration backfills too: `KEY-n`, never inside a longer word
        let refs = crate::forge::events::refs_in(
            "fixes PAY-12, see pay-3; xpay-9 and PAY-7a are not",
            "PAY",
        );
        assert_eq!(refs, vec![12, 3]);
    }

    #[test]
    fn rank_fusion_prefers_what_both_lanes_found() {
        let (a, b, c) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let fused = rrf(&[vec![a, b], vec![c, b]]);
        assert_eq!(fused[0].0, b);
        assert_eq!(fused.len(), 3);
        assert!(fused[0].1 > fused[1].1);
        assert!(rrf::<Uuid>(&[]).is_empty());
        let by_name = rrf(&[vec!["x", "y"], vec!["y"]]);
        assert_eq!(by_name[0].0, "y");
    }

    fn edge(alias: Option<&str>, symbol: Option<&str>) -> EdgeRow {
        EdgeRow {
            id: Uuid::new_v4(),
            memory_id: Uuid::new_v4(),
            rel: "about".into(),
            to_memory: None,
            from_key: "from".into(),
            from_title: "From".into(),
            to_key: None,
            to_title: None,
            task: None,
            to_repo: Some("github.com/acme/backend".into()),
            to_path: None,
            to_symbol: symbol.map(String::from),
            alias: alias.map(String::from),
            note: None,
            origin: "person".into(),
            created_by: None,
            created_at: Utc::now(),
        }
    }

    #[test]
    fn a_symbol_missing_from_the_index_makes_its_link_stale() {
        let e = edge(Some("backend"), Some("src/a.rs::gone"));
        let none = HashSet::new();
        assert_eq!(link_json(&e, e.memory_id, &none)["stale"], false);
        let gone = HashSet::from([(
            "github.com/acme/backend".to_string(),
            "src/a.rs::gone".to_string(),
        )]);
        assert_eq!(link_json(&e, e.memory_id, &gone)["stale"], true);
        // another symbol of the repository, or the same name in another repository, is not
        let other = edge(Some("backend"), Some("src/a.rs::here"));
        assert_eq!(link_json(&other, other.memory_id, &gone)["stale"], false);
        // a repository that left the pot is stale whatever the index says
        let left = edge(None, Some("src/a.rs::here"));
        assert_eq!(link_json(&left, left.memory_id, &none)["stale"], true);
        // the symbols to ask the index about: those of repositories still in the pot, once each
        let edges = [
            edge(Some("backend"), Some("a")),
            edge(Some("backend"), Some("a")),
            edge(None, Some("b")),
            edge(Some("backend"), None),
        ];
        assert_eq!(
            symbol_pairs(&edges),
            vec![("github.com/acme/backend".to_string(), "a".to_string())]
        );
    }

    #[test]
    fn neighbours_widen_a_symbol_anchor_only() {
        let sym = Anchor::Symbol("src/a.rs::run".into());
        let near = HashSet::from(["src/b.rs::helper".to_string()]);
        assert!(covers_near(&sym, &near, None, Some("src/b.rs::helper")));
        assert!(covers_near(&sym, &near, None, Some("src/a.rs::run")));
        assert!(!covers_near(&sym, &near, None, Some("src/c.rs::other")));
        // a neighbour's file or a path anchor is not widened
        assert!(!covers_near(&sym, &near, Some("src/b.rs"), None));
        let file = Anchor::Path("src/a.rs".into());
        assert!(!covers_near(&file, &near, None, Some("src/b.rs::helper")));
    }

    #[test]
    fn explain_targets_become_anchors() {
        assert_eq!(explain_anchor("repo", ""), Anchor::Repo);
        assert_eq!(
            explain_anchor("module", "src/pay"),
            Anchor::Path("src/pay/".into())
        );
        assert_eq!(
            explain_anchor("file", "src/a.rs"),
            Anchor::Path("src/a.rs".into())
        );
        assert_eq!(
            explain_anchor("symbol", "src/a.rs::run"),
            Anchor::Symbol("src/a.rs::run".into())
        );
    }

    #[test]
    fn a_backticked_memory_key_is_not_a_symbol_mention() {
        let ms = kg::mentions::candidates("see `deploy-notes`, `charge` and `src/pay.rs`");
        let keys = HashSet::from(["deploy-notes".to_string()]);
        let kept: Vec<String> = without_memory_keys(ms, &keys)
            .into_iter()
            .map(|m| m.text)
            .collect();
        assert_eq!(kept, vec!["charge", "src/pay.rs"]);
    }

    #[test]
    fn a_full_batch_means_more_may_wait() {
        assert!(!more_to_embed(0));
        assert!(!more_to_embed(EMBED_BATCH as usize - 1));
        assert!(more_to_embed(EMBED_BATCH as usize));
    }

    #[test]
    fn embedding_text_has_kind_title_tags_body() {
        assert_eq!(
            embed_text("gotcha", "T", &["a".into(), "b".into()], "body"),
            "gotcha\nT\na b\nbody"
        );
    }
}
