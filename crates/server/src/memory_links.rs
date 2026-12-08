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
//! STUB (chunk C6): code links are not validated against the code graph. `to_symbol` stores the qualified name
//! as given and `stale` is only true for a link whose repository is no longer in the pot. C6's `kg/access.rs`
//! resolves symbols (and a symbol's neighbours for code-anchored recall); see [`symbol_exists`].

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, OnceLock},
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
/// links to it and to its file or a directory above. (A symbol's neighbours join in with C6.)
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

/// Reciprocal rank fusion of ranked lists of ids: `sum 1 / (60 + rank)`, best first, ties by first appearance.
pub fn rrf(lists: &[Vec<Uuid>]) -> Vec<(Uuid, f64)> {
    let mut score: HashMap<Uuid, f64> = HashMap::new();
    let mut first: Vec<Uuid> = vec![];
    for l in lists {
        for (rank, id) in l.iter().enumerate() {
            if !score.contains_key(id) {
                first.push(*id);
            }
            *score.entry(*id).or_default() += 1.0 / (RRF_K + rank as f64 + 1.0);
        }
    }
    let mut out: Vec<(Uuid, f64)> = first.into_iter().map(|id| (id, score[&id])).collect();
    out.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    out
}

/// STUB (C6): whether `qual` is a symbol of the repository's latest snapshot. Until `kg/access.rs` exists
/// every symbol link is taken as it was given and never reported stale.
pub fn symbol_exists(_repo_norm_url: &str, _qual: &str) -> Option<bool> {
    None
}

// ---------------------------------------------------------------------------------------------------------
// Vectors
// ---------------------------------------------------------------------------------------------------------

/// The embedding endpoint of a deployment and the model rows it registered.
pub struct Vectors {
    embedder: Embedder,
    name: String,
    dims: i32,
}

type Cache = Mutex<HashMap<String, Arc<(Embedder, i32)>>>;

fn cache() -> &'static Cache {
    static C: OnceLock<Cache> = OnceLock::new();
    C.get_or_init(Default::default)
}

/// The vector lane of this server: None without `KG_EMBED_URL`, or while the endpoint cannot be asked for its
/// dimension (everything then works on words and links only).
pub async fn vectors(cfg: &KgConfig) -> Option<Vectors> {
    let e = cfg.embed.as_ref()?;
    let key = format!("{}|{}|{:?}|{}", e.url, e.model, e.dims, e.query_prefix);
    let cached = cache().lock().unwrap().get(&key).cloned();
    let pair = match cached {
        Some(p) => p,
        None => {
            let embedder = Embedder::new(crate::kg::worker::embed_config(e));
            let dims = match e.dims {
                Some(d) => d,
                None => match embedder.embed(&["dimension probe".to_string()]).await {
                    Ok(v) => v.first().map(|x| x.len() as i32).unwrap_or(0),
                    Err(err) => {
                        tracing::warn!("pantry: the embedding endpoint does not answer: {err}");
                        return None;
                    }
                },
            };
            if dims <= 0 {
                return None;
            }
            let p = Arc::new((embedder, dims));
            cache().lock().unwrap().insert(key, p.clone());
            p
        }
    };
    Some(Vectors {
        embedder: pair.0.clone(),
        name: e.model.clone(),
        dims: pair.1,
    })
}

impl Vectors {
    /// The model's row in `kg_models`, registered when the worker has not yet.
    async fn model_id(&self, db: &PgPool) -> Option<i16> {
        let found: Option<i16> =
            sqlx::query_scalar("select id from kg_models where name = $1 and dims = $2")
                .bind(&self.name)
                .bind(self.dims)
                .fetch_optional(db)
                .await
                .ok()
                .flatten();
        if found.is_some() {
            return found;
        }
        match models::ensure(db, &self.name, self.dims).await {
            Ok(m) => Some(m.id),
            Err(e) => {
                tracing::warn!("pantry: registering the embedding model: {e}");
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

/// Embed the dirty memories of a pot (all when `project` is None; `only` narrows to those ids). Best effort:
/// an endpoint that is down leaves them dirty. Returns how many were embedded.
pub async fn embed_dirty(
    db: &PgPool,
    v: &Vectors,
    project: Option<Uuid>,
    only: Option<&[Uuid]>,
) -> usize {
    let Some(model) = v.model_id(db).await else {
        return 0;
    };
    let rows: std::result::Result<
        Vec<(Uuid, String, String, Vec<String>, String, DateTime<Utc>)>,
        sqlx::Error,
    > = sqlx::query_as(
        "select id, kind, title, tags, body, updated_at from memories
         where ($1::uuid is null or project_id = $1)
           and ($4::uuid[] is null or id = any($4))
           and (embedded_at is null or embedded_at < updated_at or model_id is distinct from $2)
         order by updated_at desc limit $3",
    )
    .bind(project)
    .bind(model)
    .bind(EMBED_BATCH)
    .bind(only)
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
    let vecs = match v.embedder.embed(&inputs).await {
        Ok(x) if x.len() == rows.len() => x,
        Ok(_) => return 0,
        Err(e) => {
            tracing::warn!("pantry: embedding memories: {e}");
            return 0;
        }
    };
    let ids: Vec<Uuid> = rows.iter().map(|r| r.0).collect();
    let at: Vec<DateTime<Utc>> = rows.iter().map(|r| r.5).collect();
    let texts: Vec<String> = vecs.iter().map(|x| vec_text(x)).collect();
    // a memory saved again meanwhile (its updated_at moved) stays dirty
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
    let Some(model) = v.model_id(db).await else {
        return vec![];
    };
    let q = match v.embedder.query(query).await {
        Ok(q) => q,
        Err(e) => {
            tracing::warn!("pantry: embedding the query: {e}");
            return vec![];
        }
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

/// Look a target up. Memories, tasks and repositories must belong to the pot (a memory in pot A is never
/// linked to pot B's things); symbols are taken as given (STUB, C6).
pub async fn resolve(
    c: &mut PgConnection,
    p: &Principal,
    pot: &ProjectRow,
    t: &Target,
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
            r.to_repo = Some(repo_norm(c, pot, repo).await?);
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

/// The JSON of one link as seen from `me` (`direction` out: me links to it; in: it links to me).
fn link_json(e: &EdgeRow, me: Uuid) -> Value {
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
        // the repository left the pot; a symbol that left the index is for C6 to find (symbol_exists)
        let stale = e.alias.is_none()
            || e.to_symbol
                .as_deref()
                .is_some_and(|q| symbol_exists(norm, q) == Some(false));
        o.insert("stale".into(), json!(stale));
    }
    v
}

/// `{key, links, linked_from}` of a memory: what it links to, and the memories that link to it.
pub async fn links_view(c: &mut PgConnection, key: &str, id: Uuid) -> Result<Value> {
    let edges = edges_of(c, &[id]).await?;
    let links: Vec<Value> = edges
        .iter()
        .filter(|e| e.memory_id == id)
        .map(|e| link_json(e, id))
        .collect();
    let from: Vec<Value> = edges
        .iter()
        .filter(|e| e.memory_id != id)
        .map(|e| link_json(e, id))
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

/// The memories `recall about=` asks for: a task, a memory's neighbours, or code (a repository, a path, a
/// symbol) as [`covers`] decides. Also the memories learned on the task.
pub async fn about_ids(
    c: &mut PgConnection,
    p: &Principal,
    pot: &ProjectRow,
    spec: &str,
) -> Result<HashSet<Uuid>> {
    let t = parse_target(spec)?;
    let r = resolve(c, p, pot, &t).await?;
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
        let rows: Vec<(Uuid, Option<String>, Option<String>)> = sqlx::query_as(
            "select l.memory_id, l.to_path, l.to_symbol from memory_links l join memories m on m.id = l.memory_id
              where m.project_id = $1 and l.to_repo = $2",
        )
        .bind(pot.id)
        .bind(norm)
        .fetch_all(&mut *c)
        .await?;
        for (id, path, sym) in rows {
            if covers(&anchor, path.as_deref(), sym.as_deref()) {
                out.insert(id);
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
    let target = parse_target(to)?;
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
    let r = match resolve(&mut tx, p, &pot, &target).await {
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
            let mut v = link_json(&e, here);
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
/// was learned on) and memory keys in backticks. Code mentions join with C6 (they need the code graph).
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
        assert!(rrf(&[]).is_empty());
    }

    #[test]
    fn embedding_text_has_kind_title_tags_body() {
        assert_eq!(
            embed_text("gotcha", "T", &["a".into(), "b".into()], "body"),
            "gotcha\nT\na b\nbody"
        );
    }
}
