//! The code graph tools (docs/plans/knowledge-graph.md, section 5): `code_search`, `find_symbol`, `get_symbol`,
//! `code_neighbors`, `code_path`, `file_outline`, `explain_code`, `list_repo_index` and `reindex_repo`.
//!
//! Access goes through [`crate::kg::access`] (a repository is read only through a pot the caller can see that has
//! it); the reading is `kg::query`. This file maps tool arguments to those calls and their rows to the JSON the typed
//! outputs of `schema/types/code.cstack` describe. A repository that is not indexed yet answers with `state: queued`
//! and empty results; the mapping functions are pure and unit tested.

use std::{collections::HashMap, sync::Mutex};

use chrono::{DateTime, Utc};
use kg::{
    embed::Embedder,
    model::Rel,
    query::{
        self, Dir, Explain, ExplainKind, Hit, HitKind, Hop, Lane, Resolved, Scope, SearchArgs,
        Symbol, SymbolDetail,
    },
};
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::{
    admin,
    error::{Error, Result},
    kg::{
        access::{self, CodeScope},
        enqueue,
    },
    memory_links::{self, Anchor},
    paging,
    state::{AppState, KgEmbed},
};

/// Repositories one `code_search` without `repo` looks at.
pub const SEARCH_REPOS: usize = 10;
/// Symbols a neighbour walk discovers at most.
pub const WALK_CAP: usize = 2_000;
/// Nodes a path search explores at most.
pub const PATH_CAP: usize = 20_000;
/// Callers and callees whose memories join a recall about a symbol, at most.
pub const NEIGHBOUR_ANCHORS: usize = 50;
/// Callers and callees shown per hit with `expand`.
const EXPAND: usize = 5;

fn qerr(e: anyhow::Error) -> Error {
    match e.downcast_ref::<query::Error>() {
        Some(query::Error::BadCursor(m)) => Error::Invalid(m.clone()),
        Some(query::Error::NotFound(m)) => Error::NotFound(m.clone()),
        Some(query::Error::Ambiguous(c)) => Error::Invalid(ambiguous_text(c)),
        None => Error::Internal(format!("{e:#}")),
    }
}

// ---- index state (pure) --------------------------------------------------------------------------------------------

/// What `kg_repos` and its active index job say about one repository.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct IndexRow {
    pub id: Uuid,
    pub url: String,
    pub branch: Option<String>,
    pub state: String,
    pub indexed_sha: Option<String>,
    pub indexed_at: Option<DateTime<Utc>>,
    pub error: Option<Value>,
    pub stats: Value,
    /// The sha of the queued or running index job (None: the branch head when it starts).
    pub queued_sha: Option<String>,
    pub job_active: bool,
    pub shared_pots: i64,
}

/// The state, commit and staleness an answer reports.
#[derive(Clone, Debug, PartialEq)]
pub struct IndexInfo {
    pub state: String,
    pub sha: Option<String>,
    pub indexed_at: Option<DateTime<Utc>>,
    pub stale: bool,
}

/// No row (never queued) and an orphaned row read as `queued`; a failed repository with a job waiting is `queued`
/// too (it will be tried again); `stale`: a snapshot exists and a job for another commit is waiting or running.
pub fn index_info(row: Option<&IndexRow>) -> IndexInfo {
    let Some(r) = row else {
        return IndexInfo {
            state: "queued".into(),
            sha: None,
            indexed_at: None,
            stale: false,
        };
    };
    let state = match r.state.as_str() {
        "orphaned" => "queued",
        "failed" if r.job_active => "queued",
        s => s,
    };
    IndexInfo {
        state: state.to_string(),
        sha: r.indexed_sha.clone(),
        indexed_at: r.indexed_at,
        stale: r.indexed_sha.is_some() && r.job_active && r.queued_sha != r.indexed_sha,
    }
}

fn rfc3339(t: Option<DateTime<Utc>>) -> Value {
    t.map(|t| json!(t.to_rfc3339())).unwrap_or(Value::Null)
}

/// `index` of an answer for a repository whose graph belongs to another team.
pub fn denied_index_json(alias: &str) -> Value {
    json!({"repo": alias, "sha": null, "indexed_at": null, "state": "no_access", "stale": false})
}

/// `index` of an answer.
pub fn index_json(alias: &str, row: Option<&IndexRow>) -> Value {
    let i = index_info(row);
    json!({"repo": alias, "sha": i.sha, "indexed_at": rfc3339(i.indexed_at), "state": i.state, "stale": i.stale})
}

/// `{"rust": 31}` as `[{language, files}]`, most files first.
pub fn languages(v: &Value) -> Value {
    let mut l: Vec<(String, i64)> = v
        .as_object()
        .map(|o| {
            o.iter()
                .map(|(k, n)| (k.clone(), n.as_i64().unwrap_or(0)))
                .collect()
        })
        .unwrap_or_default();
    l.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    Value::Array(
        l.into_iter()
            .map(|(language, files)| json!({"language": language, "files": files}))
            .collect(),
    )
}

/// A `RepoIndexView` of a repository whose graph belongs to another team: nothing of the graph is shown.
pub fn denied_repo_index_json(alias: &str, url: &str) -> Value {
    json!({
        "repo": alias, "url": url, "branch": null, "state": "no_access", "sha": null, "indexed_at": null,
        "files": 0, "symbols": 0, "chunks": 0, "embedded": 0, "languages": [],
        "error": access::DENIED, "error_reason": "no_access", "queued_sha": null, "shared_pots": 1,
    })
}

/// A `RepoIndexView`.
pub fn repo_index_json(alias: &str, row: Option<&IndexRow>, fallback_url: &str) -> Value {
    let i = index_info(row);
    let stat = |k: &str| row.and_then(|r| r.stats[k].as_i64()).unwrap_or(0).max(0);
    let err = row.and_then(|r| r.error.as_ref());
    let reason = |k: &str| {
        err.and_then(|e| e[k].as_str())
            .map(|s| json!(s))
            .unwrap_or(Value::Null)
    };
    json!({
        "repo": alias,
        "url": row.map(|r| r.url.as_str()).unwrap_or(fallback_url),
        "branch": row.and_then(|r| r.branch.clone()),
        "state": i.state,
        "sha": i.sha,
        "indexed_at": rfc3339(i.indexed_at),
        "files": stat("files"),
        "symbols": stat("symbols"),
        "chunks": stat("chunks"),
        "embedded": stat("embedded"),
        "languages": languages(&row.map(|r| r.stats["languages"].clone()).unwrap_or(Value::Null)),
        "error": reason("why"),
        "error_reason": reason("reason"),
        "queued_sha": row.filter(|r| r.job_active && r.queued_sha != r.indexed_sha).and_then(|r| r.queued_sha.clone()),
        "shared_pots": row.map(|r| r.shared_pots).unwrap_or(1),
    })
}

/// The `code` line of `what_now` for a repository whose graph belongs to another team.
pub fn denied_code_line(alias: &str) -> String {
    format!(
        "{alias}: the code graph belongs to another team; a super-admin can share it with this pot's team (share_repo_index)."
    )
}

/// The `code` line of `what_now`.
pub fn code_line(alias: &str, row: Option<&IndexRow>) -> String {
    let i = index_info(row);
    match (i.state.as_str(), i.sha.as_deref()) {
        (_, Some(sha)) => {
            let sha = &sha[..sha.len().min(7)];
            let newer = if i.stale {
                " (a newer commit is being indexed)"
            } else {
                ""
            };
            format!(
                "{alias}: code graph of the main branch at {sha}{newer}. Use code_search, get_symbol, code_neighbors and explain_code to find your way before reading files."
            )
        }
        ("failed", None) => {
            format!("{alias}: the code graph could not be built; list_repo_index says why.")
        }
        (state, None) => format!(
            "{alias}: the code graph is {state} and not readable yet; code_search answers once it is indexed."
        ),
    }
}

/// $1 repository ids, $2 the viewer is a super-admin, $3 the viewer's principal id: `shared_pots` counts the pots the
/// viewer can see, not every pot on the instance.
fn index_sql() -> String {
    format!(
        "select k.id, k.url, k.branch, k.state, k.indexed_sha, k.indexed_at, k.error, k.stats,
        j.sha as queued_sha, (j.id is not null) as job_active,
        (select count(distinct r.project_id) from project_repos r join projects pr on pr.id = r.project_id
          where r.norm_url = k.norm_url and {}) as shared_pots
   from kg_repos k
   left join lateral (select id, sha from kg_jobs j
                       where j.repo_id = k.id and j.kind = 'index' and j.state in ('queued', 'running')
                       order by (j.state = 'running') desc, j.id desc limit 1) j on true
  where k.id = any($1)",
        crate::service::access_sql("$2", "$3")
    )
}

async fn index_rows(
    c: &mut PgConnection,
    p: Option<&crate::state::Principal>,
    ids: &[Uuid],
) -> Result<HashMap<Uuid, IndexRow>> {
    let rows: Vec<IndexRow> = sqlx::query_as(sqlx::AssertSqlSafe(index_sql()))
        .bind(ids)
        .bind(p.is_some_and(|p| p.is_super_admin()))
        .bind(p.map(|p| p.id).unwrap_or_else(Uuid::nil))
        .fetch_all(c)
        .await?;
    Ok(rows.into_iter().map(|r| (r.id, r)).collect())
}

/// The `code` line for a station of `project` on repository `alias` (left out: the pot's only repository); None
/// when the pot has no such repository. No access check: the caller has the pot.
pub async fn what_now_line(
    c: &mut PgConnection,
    project: Uuid,
    alias: Option<&str>,
) -> Result<Option<String>> {
    let sql = format!(
        "select r.name, k.id, coalesce({}, false), k.id is not null
           from project_repos r join projects pr on pr.id = r.project_id
           left join kg_repos k on k.norm_url = r.norm_url
          where r.project_id = $1 order by r.seq",
        access::readable_sql("k", "pr.team_id")
    );
    let repos: Vec<(String, Option<Uuid>, bool, bool)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(project)
        .fetch_all(&mut *c)
        .await?;
    let at = match alias {
        Some(a) => repos.iter().position(|(n, ..)| n == a),
        None if repos.len() == 1 => Some(0),
        None => None,
    };
    let Some((name, id, readable, exists)) = at.map(|i| &repos[i]) else {
        return Ok(None);
    };
    if *exists && !*readable {
        return Ok(Some(denied_code_line(name)));
    }
    let rows = match id {
        Some(id) => index_rows(c, None, &[*id]).await?,
        None => HashMap::new(),
    };
    Ok(Some(code_line(name, id.and_then(|i| rows.get(&i)))))
}

// ---- one repository, checked -----------------------------------------------------------------------------------------

struct Target {
    scope: CodeScope,
    row: Option<IndexRow>,
}

impl Target {
    /// There is a snapshot to read.
    fn readable(&self) -> bool {
        self.scope.repo.is_some() && self.row.as_ref().is_some_and(|r| r.indexed_sha.is_some())
    }

    fn id(&self) -> Result<Uuid> {
        match (self.readable(), self.scope.repo) {
            (true, Some(id)) => Ok(id),
            _ => Err(Error::Internal("repository is not indexed".into())),
        }
    }

    fn index(&self) -> Value {
        if self.scope.denied {
            denied_index_json(&self.scope.alias)
        } else {
            index_json(&self.scope.alias, self.row.as_ref())
        }
    }
}

/// One repository of the pot, checked: the pot is the caller's, and its team may read the graph (else `NotFound`).
async fn target(
    c: &mut PgConnection,
    p: &crate::state::Principal,
    project: &str,
    repo: Option<&str>,
) -> Result<Target> {
    let scope = access::scope(c, p, project, repo).await?;
    scope.require_readable()?;
    let row = match scope.repo {
        Some(id) => index_rows(c, Some(p), &[id]).await?.remove(&id),
        None => None,
    };
    Ok(Target { scope, row })
}

// ---- mapping (pure) ------------------------------------------------------------------------------------------------

fn symbol_json(s: &Symbol) -> Value {
    json!({
        "id": s.qual, "kind": s.kind, "name": s.name, "path": s.path,
        "start_line": s.start_line, "end_line": s.end_line, "signature": s.signature,
        "fan_in": s.fan_in, "fan_out": s.fan_out,
    })
}

fn symbols_json(v: &[Symbol]) -> Value {
    Value::Array(v.iter().map(symbol_json).collect())
}

fn doc_json(d: &query::DocRef) -> Value {
    json!({
        "path": d.section.path, "start_line": d.section.start_line, "end_line": d.section.end_line,
        "heading": d.heading, "symbol": d.section.qual,
    })
}

fn lane_name(l: Lane) -> &'static str {
    match l {
        Lane::Text => "text",
        Lane::Vector => "vector",
        Lane::Name => "name",
    }
}

fn hit_json(h: &Hit, alias: &str) -> Value {
    json!({
        "repo": alias,
        "kind": match h.kind { HitKind::Symbol => "symbol", HitKind::Chunk => "chunk", HitKind::Section => "section" },
        "path": h.path, "start_line": h.start_line, "end_line": h.end_line,
        "symbol": h.symbol.as_ref().map(symbol_json),
        "heading": h.heading, "excerpt": h.excerpt, "score": h.score,
        "matched": h.matched.iter().map(|l| lane_name(*l)).collect::<Vec<_>>(),
        "callers": [], "callees": [],
    })
}

fn dir_name(d: Dir) -> &'static str {
    match d {
        Dir::In => "in",
        Dir::Out => "out",
        Dir::Both => "both",
    }
}

/// The hops of a walk from `start` as `NeighborView`s; `via` is the id of the symbol the walk came from.
pub fn hops_json(start: &Symbol, hops: &[Hop]) -> Vec<Value> {
    let mut quals: HashMap<i64, &str> = HashMap::new();
    quals.insert(start.id, &start.qual);
    for h in hops {
        quals.insert(h.symbol.id, &h.symbol.qual);
    }
    hops.iter()
        .map(|h| {
            json!({
                "symbol": symbol_json(&h.symbol), "rel": h.rel.as_str(), "direction": dir_name(h.direction),
                "depth": h.depth, "via": quals.get(&h.via).copied().unwrap_or(&start.qual),
            })
        })
        .collect()
}

fn detail_json(d: &SymbolDetail, memories: Vec<Value>, index: Value) -> Value {
    json!({
        "symbol": symbol_json(&d.symbol),
        "container": d.container.as_ref().map(symbol_json),
        "body": d.body, "truncated": d.truncated,
        "callers": symbols_json(&d.callers), "callees": symbols_json(&d.callees), "members": symbols_json(&d.members),
        "docs": d.docs.iter().map(doc_json).collect::<Vec<_>>(),
        // this pot's memories linked about the symbol, its file or a directory above (link_memory)
        "memories": memories,
        "index": index,
    })
}

fn empty_detail(index: Value) -> Value {
    json!({
        "symbol": null, "container": null, "body": null, "truncated": false,
        "callers": [], "callees": [], "members": [], "docs": [], "memories": [], "index": index,
    })
}

fn entries_json(v: &Value) -> Value {
    Value::Array(
        v.as_array()
            .map(|a| {
                a.iter()
                    .map(|e| {
                        json!({
                            "id": e["qual"], "kind": e["kind"], "why": e["why"],
                            "callers": e.get("callers").filter(|c| c.is_i64()),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default(),
    )
}

fn module_links_json(v: &Value) -> Value {
    Value::Array(
        v.as_array()
            .map(|a| {
                a.iter()
                    .map(|e| json!({"path": e["path"], "calls": e["calls"].as_i64().unwrap_or(0)}))
                    .collect()
            })
            .unwrap_or_default(),
    )
}

fn explain_json(
    x: &Explain,
    memories: Vec<Value>,
    symbol_memories: Vec<Value>,
    index: Value,
) -> Value {
    json!({
        "target": x.target,
        "kind": match x.kind { ExplainKind::Repo => "repo", ExplainKind::Module => "module", ExplainKind::File => "file", ExplainKind::Symbol => "symbol" },
        "summary": x.summary,
        "summary_source": x.summary.as_ref().map(|_| "model"),
        "files": x.files, "symbols": x.symbols, "lines": x.lines,
        "langs": languages(&x.langs),
        "top": symbols_json(&x.top),
        "entry": entries_json(&x.entry),
        "deps": module_links_json(&x.deps),
        "used_by": module_links_json(&x.used_by),
        "children": x.children.iter().map(|c| json!({
            "path": c.path,
            "kind": match c.kind { query::ChildKind::Module => "module", query::ChildKind::File => "file" },
            "files": c.files, "symbols": c.symbols, "lines": c.lines,
        })).collect::<Vec<_>>(),
        "more_children": x.more_children,
        "docs": x.docs.iter().map(doc_json).collect::<Vec<_>>(),
        "symbol": x.symbol.as_ref().map(|d| detail_json(d, symbol_memories, index.clone())),
        "memories": memories,
        "index": index,
    })
}

/// What a selector that names several symbols says.
pub fn ambiguous_text(c: &[Symbol]) -> String {
    let list: Vec<String> = c
        .iter()
        .map(|s| {
            let at = match (&s.path, s.start_line) {
                (Some(p), Some(l)) => format!(" at {p}:{l}"),
                (Some(p), None) => format!(" in {p}"),
                _ => String::new(),
            };
            format!("{} ({}{at})", s.qual, s.kind)
        })
        .collect();
    format!(
        "that names {} symbols: {}; use one of these ids, or path:line",
        c.len(),
        list.join("; ")
    )
}

/// `calls,imports` as relations; left out: `calls`.
pub fn parse_rels(s: Option<&str>) -> Result<Vec<Rel>> {
    let items: Vec<&str> = s
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .collect();
    if items.is_empty() {
        return Ok(vec![Rel::Calls]);
    }
    let mut out = Vec::new();
    for i in items {
        let r = Rel::parse(&i.to_lowercase()).ok_or_else(|| {
            let all: Vec<&str> = Rel::ALL.iter().map(|r| r.as_str()).collect();
            Error::Invalid(format!("unknown relation {i:?}: use {}", all.join(", ")))
        })?;
        if !out.contains(&r) {
            out.push(r);
        }
    }
    Ok(out)
}

pub fn parse_dir(s: Option<&str>) -> Result<Dir> {
    match s.map(|d| d.trim().to_lowercase()).as_deref() {
        None | Some("") | Some("out") => Ok(Dir::Out),
        Some("in") => Ok(Dir::In),
        Some("both") => Ok(Dir::Both),
        Some(o) => Err(Error::Invalid(format!(
            "direction is in, out or both, not {o:?}"
        ))),
    }
}

pub fn parse_scope(s: Option<&str>) -> Result<Scope> {
    match s.map(|d| d.trim().to_lowercase()).as_deref() {
        None | Some("") | Some("all") => Ok(Scope::All),
        Some("code") => Ok(Scope::Code),
        Some("docs") => Ok(Scope::Docs),
        Some(o) => Err(Error::Invalid(format!(
            "scope is code, docs or all, not {o:?}"
        ))),
    }
}

/// Position cursors over a walk that is computed whole: the cursor is the index of the next hop.
fn offset_page(
    items: Vec<Value>,
    page: &cratestack::CursorPageInput,
) -> Result<(Vec<Value>, Option<String>)> {
    let p = paging::paging(page, "pos", 1, paging::DEFAULT_LIMIT, paging::MAX_LIMIT)?;
    let at: usize = match p.key(0) {
        None => 0,
        Some(k) => k
            .parse()
            .map_err(|_| Error::Invalid("bad cursor".to_string()))?,
    };
    let end = at.saturating_add(p.limit as usize);
    let next = (end < items.len()).then(|| paging::cursor("pos", &vec![Some(end.to_string())]));
    Ok((
        items.into_iter().skip(at).take(p.limit as usize).collect(),
        next,
    ))
}

fn kg_paging(page: &cratestack::CursorPageInput) -> query::Paging {
    query::Paging::new(page.limit, page.cursor.clone())
}

fn empty_page() -> Value {
    paging::page_json(vec![], None)
}

async fn resolve_one(db: &mut PgConnection, repo: Uuid, sel: &str) -> Result<Symbol> {
    match query::resolve(db, repo, sel).await.map_err(qerr)? {
        Resolved::One(s) => Ok(s),
        Resolved::Many(c) => Err(Error::Invalid(format!("{sel:?} {}", ambiguous_text(&c)))),
        Resolved::None => Err(Error::NotFound(format!(
            "no symbol {sel:?} in this repository (find_symbol or code_search finds ids)"
        ))),
    }
}

// ---- the embedder for queries --------------------------------------------------------------------------------------

static EMBEDDERS: Mutex<Vec<(KgEmbed, Embedder)>> = Mutex::new(Vec::new());

/// One embedding client per distinct `KG_EMBED_*` configuration (it caches query vectors).
fn embedder(cfg: &KgEmbed) -> Embedder {
    let mut all = EMBEDDERS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, e)) = all.iter().find(|(c, _)| c == cfg) {
        return e.clone();
    }
    let e = Embedder::new(crate::kg::worker::embed_config(cfg));
    all.push((cfg.clone(), e.clone()));
    e
}

/// The query's vector for the active model, within [`crate::kg::REQUEST_EMBED_TIMEOUT`] and without retries: an
/// endpoint that is down or slow costs a search its vector lane, never its answer. None without an endpoint, without
/// an active model, or when the configured model is not the active one.
async fn query_vector(
    state: &AppState,
    model: Option<&kg::model::Model>,
    q: &str,
) -> Option<Vec<f32>> {
    let (cfg, m) = (state.config.kg.embed.as_ref()?, model?);
    if !crate::kg::worker::matches_active(cfg, m) {
        return None;
    }
    crate::kg::embed_query_fast(&embedder(cfg), q, "code_search").await
}

// ---- the tools -----------------------------------------------------------------------------------------------------

/// The repositories a `code_search` looks at: the named one (refused when its graph belongs to another team), or up
/// to ten of the pot's (a denied one is listed in `index` as `no_access` and not searched).
async fn search_targets(
    c: &mut PgConnection,
    p: &crate::state::Principal,
    project: &str,
    repo: Option<&str>,
) -> Result<Vec<Target>> {
    let mut scopes = match repo.map(str::trim).filter(|r| !r.is_empty()) {
        Some(_) => {
            let sc = access::scope(c, p, project, repo).await?;
            sc.require_readable()?;
            vec![sc]
        }
        None => access::scopes(c, p, project).await?,
    };
    if scopes.is_empty() {
        return Err(Error::NotFound(format!(
            "pot {} has no repositories: add one with add_repo",
            project.trim().to_uppercase()
        )));
    }
    scopes.truncate(SEARCH_REPOS);
    let ids: Vec<Uuid> = scopes.iter().filter_map(|s| s.repo).collect();
    let mut rows = index_rows(c, Some(p), &ids).await?;
    Ok(scopes
        .into_iter()
        .map(|scope| {
            let row = scope.repo.and_then(|id| rows.remove(&id));
            Target { scope, row }
        })
        .collect())
}

/// `code_search`: hybrid search over one repository, or up to ten of the pot's.
pub async fn search(
    state: &AppState,
    p: &crate::state::Principal,
    project: &str,
    repo: Option<&str>,
    q: &str,
    scope: Option<&str>,
    kind: Option<&str>,
    path: Option<&str>,
    limit: Option<i64>,
    expand: bool,
) -> Result<Value> {
    let scope = parse_scope(scope)?;
    if q.trim().is_empty() {
        return Err(Error::Invalid("query is empty".into()));
    }
    let db = &state.db;
    // Is there anything to search? Only then is the query embedded, before the snapshot of the reads is taken (the
    // embedding has a deadline of its own, and no read transaction should wait for it).
    let first: Vec<Target> = {
        let mut c = db.acquire().await?;
        search_targets(&mut c, p, project, repo).await?
    };
    if !first.iter().any(Target::readable) {
        let index: Vec<Value> = first.iter().map(Target::index).collect();
        return Ok(json!({"index": index, "items": []}));
    }
    let model = kg::models::active(db).await.map_err(qerr)?;
    let qvec = query_vector(state, model.as_ref(), q).await;
    // every read below sees one commit of every repository
    let mut tx = query::read_tx(db).await.map_err(qerr)?;
    let targets = search_targets(&mut tx, p, project, repo).await?;
    let index: Vec<Value> = targets.iter().map(Target::index).collect();
    let readable: Vec<(Uuid, &str)> = targets
        .iter()
        .filter(|t| t.readable())
        .filter_map(|t| t.scope.repo.map(|id| (id, t.scope.alias.as_str())))
        .collect();
    if readable.is_empty() {
        return Ok(json!({"index": index, "items": []}));
    }
    let mut args = SearchArgs::new(q);
    args.scope = scope;
    args.kind = kind
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(Into::into);
    args.path = path
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(Into::into);
    args.limit = limit.unwrap_or(10).clamp(1, 50) as usize;
    let ids: Vec<Uuid> = readable.iter().map(|(id, _)| *id).collect();
    let hits = Box::pin(query::search(
        &mut tx,
        &ids,
        &args,
        qvec.as_deref(),
        model.as_ref(),
        state.config.kg.exact_max,
    ))
    .await
    .map_err(qerr)?;
    let alias: HashMap<Uuid, &str> = readable.into_iter().collect();
    let mut items = Vec::with_capacity(hits.len());
    for h in &hits {
        let mut j = hit_json(h, alias.get(&h.repo).copied().unwrap_or(""));
        if expand && let Some(s) = &h.symbol {
            let rels = [Rel::Calls];
            for (key, dir) in [("callers", Dir::In), ("callees", Dir::Out)] {
                let (hops, _) = query::neighbors(&mut tx, h.repo, s.id, dir, &rels, 1, 50)
                    .await
                    .map_err(qerr)?;
                let syms: Vec<Symbol> = hops.into_iter().take(EXPAND).map(|h| h.symbol).collect();
                j[key] = symbols_json(&syms);
            }
        }
        items.push(j);
    }
    Ok(json!({"index": index, "items": items}))
}

/// `find_symbol`.
pub async fn find(
    state: &AppState,
    p: &crate::state::Principal,
    project: &str,
    repo: Option<&str>,
    name: &str,
    kind: Option<&str>,
    path: Option<&str>,
    page: &cratestack::CursorPageInput,
) -> Result<Value> {
    let mut tx = query::read_tx(&state.db).await.map_err(qerr)?;
    let t = target(&mut tx, p, project, repo).await?;
    if !t.readable() {
        return Ok(empty_page());
    }
    let (rows, next) = query::find(
        &mut tx,
        t.id()?,
        name,
        kind.map(str::trim).filter(|k| !k.is_empty()),
        path.map(str::trim).filter(|k| !k.is_empty()),
        &kg_paging(page),
    )
    .await
    .map_err(qerr)?;
    Ok(paging::page_json(
        rows.iter().map(symbol_json).collect(),
        next,
    ))
}

/// `get_symbol`.
pub async fn get(
    state: &AppState,
    p: &crate::state::Principal,
    project: &str,
    repo: Option<&str>,
    symbol: &str,
) -> Result<Value> {
    let mut tx = query::read_tx(&state.db).await.map_err(qerr)?;
    let t = target(&mut tx, p, project, repo).await?;
    if !t.readable() {
        return Ok(empty_detail(t.index()));
    }
    let id = t.id()?;
    let s = resolve_one(&mut tx, id, symbol).await?;
    let d = query::symbol(&mut tx, id, s.id).await.map_err(qerr)?;
    // the graph is read: free the connection before the memories (another pool connection) are
    drop(tx);
    let memories = memory_links::code_memories(
        &state.db,
        t.scope.project,
        &t.scope.norm_url,
        &Anchor::Symbol(s.qual.clone()),
    )
    .await?;
    Ok(detail_json(&d, memories, t.index()))
}

/// `code_neighbors`.
pub async fn neighbors(
    state: &AppState,
    p: &crate::state::Principal,
    project: &str,
    repo: Option<&str>,
    symbol: &str,
    direction: Option<&str>,
    rel: Option<&str>,
    depth: Option<i64>,
    page: &cratestack::CursorPageInput,
) -> Result<Value> {
    let (dir, rels) = (parse_dir(direction)?, parse_rels(rel)?);
    let mut tx = query::read_tx(&state.db).await.map_err(qerr)?;
    let t = target(&mut tx, p, project, repo).await?;
    if !t.readable() {
        return Ok(empty_page());
    }
    let id = t.id()?;
    let start = resolve_one(&mut tx, id, symbol).await?;
    let depth = depth.unwrap_or(1).clamp(1, 3) as u8;
    let (hops, _capped) = query::neighbors(&mut tx, id, start.id, dir, &rels, depth, WALK_CAP)
        .await
        .map_err(qerr)?;
    let (items, next) = offset_page(hops_json(&start, &hops), page)?;
    Ok(paging::page_json(items, next))
}

/// `code_path`.
pub async fn path(
    state: &AppState,
    p: &crate::state::Principal,
    project: &str,
    repo: Option<&str>,
    from: &str,
    to: &str,
    rel: Option<&str>,
    undirected: bool,
    max_depth: Option<i64>,
) -> Result<Value> {
    let rels = parse_rels(rel)?;
    let mut tx = query::read_tx(&state.db).await.map_err(qerr)?;
    let t = target(&mut tx, p, project, repo).await?;
    if !t.readable() {
        return Ok(
            json!({"found": false, "from": null, "hops": [], "explored": 0, "index": t.index()}),
        );
    }
    let id = t.id()?;
    let a = resolve_one(&mut tx, id, from).await?;
    let b = resolve_one(&mut tx, id, to).await?;
    let depth = max_depth.unwrap_or(6).clamp(1, 12) as u8;
    let (found, explored) =
        query::path(&mut tx, id, a.id, b.id, &rels, undirected, depth, PATH_CAP)
            .await
            .map_err(qerr)?;
    Ok(json!({
        "found": found.is_some(),
        "from": symbol_json(&a),
        "hops": found.as_deref().map(|h| hops_json(&a, h)).unwrap_or_default(),
        "explored": explored,
        "index": t.index(),
    }))
}

/// `file_outline`.
pub async fn outline(
    state: &AppState,
    p: &crate::state::Principal,
    project: &str,
    repo: Option<&str>,
    path: &str,
    page: &cratestack::CursorPageInput,
) -> Result<Value> {
    let mut tx = query::read_tx(&state.db).await.map_err(qerr)?;
    let t = target(&mut tx, p, project, repo).await?;
    if !t.readable() {
        return Ok(empty_page());
    }
    let path = path.trim().trim_start_matches("./").trim_start_matches('/');
    let (rows, next) = query::outline(&mut tx, t.id()?, path, &kg_paging(page))
        .await
        .map_err(qerr)?;
    Ok(paging::page_json(
        rows.iter().map(symbol_json).collect(),
        next,
    ))
}

/// `explain_code`.
pub async fn explain(
    state: &AppState,
    p: &crate::state::Principal,
    project: &str,
    repo: Option<&str>,
    target_: Option<&str>,
) -> Result<Value> {
    let mut tx = query::read_tx(&state.db).await.map_err(qerr)?;
    let t = target(&mut tx, p, project, repo).await?;
    if !t.readable() {
        return Ok(json!({
            "target": target_.map(str::trim).unwrap_or(""), "kind": "repo", "summary": null, "summary_source": null,
            "files": 0, "symbols": 0, "lines": 0, "langs": [], "top": [], "entry": [], "deps": [], "used_by": [],
            "children": [], "more_children": false, "docs": [], "symbol": null, "memories": [], "index": t.index(),
        }));
    }
    let x = query::explain(&mut tx, t.id()?, target_)
        .await
        .map_err(qerr)?;
    drop(tx);
    let kind = match x.kind {
        ExplainKind::Repo => "repo",
        ExplainKind::Module => "module",
        ExplainKind::File => "file",
        ExplainKind::Symbol => "symbol",
    };
    let memories = memory_links::code_memories(
        &state.db,
        t.scope.project,
        &t.scope.norm_url,
        &memory_links::explain_anchor(kind, &x.target),
    )
    .await?;
    let symbol_memories = if x.symbol.is_some() {
        memories.clone()
    } else {
        vec![]
    };
    Ok(explain_json(&x, memories, symbol_memories, t.index()))
}

/// `list_repo_index`: the pot's repositories by alias. A repository whose graph belongs to another team shows
/// state `no_access` and nothing else.
pub async fn index_page(
    state: &AppState,
    p: &crate::state::Principal,
    project: &str,
    page: &cratestack::CursorPageInput,
) -> Result<Value> {
    let pg = paging::paging(page, "name", 1, paging::DEFAULT_LIMIT, paging::MAX_LIMIT)?;
    let mut c = state.db.acquire().await?;
    let mut scopes = access::scopes(&mut c, p, project).await?;
    scopes.sort_by(|a, b| a.alias.cmp(&b.alias));
    let after = pg.key(0);
    scopes.retain(|s| after.as_deref().is_none_or(|a| s.alias.as_str() > a));
    scopes.truncate(pg.fetch() as usize);
    let ids: Vec<Uuid> = scopes.iter().filter_map(|s| s.repo).collect();
    let rows = index_rows(&mut c, Some(p), &ids).await?;
    let urls: HashMap<String, String> =
        sqlx::query_as("select name, url from project_repos where project_id = $1")
            .bind(scopes.first().map(|s| s.project))
            .fetch_all(&mut *c)
            .await?
            .into_iter()
            .collect();
    let rows = scopes
        .iter()
        .map(|s| {
            let row = s.repo.and_then(|id| rows.get(&id));
            let url = urls.get(&s.alias).map(String::as_str).unwrap_or("");
            let v = if s.denied {
                denied_repo_index_json(&s.alias, url)
            } else {
                repo_index_json(&s.alias, row, url)
            };
            (v, vec![Some(s.alias.clone())])
        })
        .collect();
    let (items, next) = paging::finish(rows, &pg);
    Ok(paging::page_json(items, next))
}

/// `reindex_repo`: same managers as `add_repo`.
pub async fn reindex(
    state: &AppState,
    p: &crate::state::Principal,
    project: &str,
    repo: &str,
    full: bool,
) -> Result<Value> {
    let p = &admin::acting(&state.db, p).await?;
    let mut tx = state.db.begin().await?;
    admin::owned_project(&mut tx, p, project).await?;
    let sc = access::scope(&mut tx, p, project, Some(repo)).await?;
    sc.require_readable()?;
    let url: String =
        sqlx::query_scalar("select url from project_repos where project_id = $1 and name = $2")
            .bind(sc.project)
            .bind(&sc.alias)
            .fetch_one(&mut *tx)
            .await?;
    Box::pin(enqueue::enqueue_request(
        &mut tx,
        &enqueue::Request {
            norm_url: &sc.norm_url,
            url: &url,
            sha: None,
            reason: "manual",
            by: Some(p.id),
            full_rebuild: full,
            team: None,
        },
    ))
    .await?;
    let id: Uuid = sqlx::query_scalar("select id from kg_repos where norm_url = $1")
        .bind(&sc.norm_url)
        .fetch_one(&mut *tx)
        .await?;
    let row = index_rows(&mut tx, Some(p), &[id]).await?.remove(&id);
    tx.commit().await?;
    Ok(repo_index_json(&sc.alias, row.as_ref(), &url))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sym(id: i64, qual: &str) -> Symbol {
        Symbol {
            id,
            repo: Uuid::nil(),
            qual: qual.into(),
            kind: "function".into(),
            name: qual.rsplit("::").next().unwrap().into(),
            path: Some("src/lib.rs".into()),
            start_line: Some(10),
            end_line: Some(20),
            signature: Some("fn x()".into()),
            fan_in: 2,
            fan_out: 3,
            rank: 0.5,
        }
    }

    fn row(state: &str, sha: Option<&str>) -> IndexRow {
        IndexRow {
            id: Uuid::nil(),
            url: "https://github.com/acme/api".into(),
            branch: Some("main".into()),
            state: state.into(),
            indexed_sha: sha.map(Into::into),
            indexed_at: None,
            error: None,
            stats: json!({"files": 3, "symbols": 9, "chunks": 12, "embedded": 4, "languages": {"rust": 2, "markdown": 1}}),
            queued_sha: None,
            job_active: false,
            shared_pots: 2,
        }
    }

    #[test]
    fn a_repository_without_a_graph_is_queued() {
        let i = index_info(None);
        assert_eq!((i.state.as_str(), i.sha, i.stale), ("queued", None, false));
        let j = index_json("api", None);
        assert_eq!(j["state"], "queued");
        assert_eq!(j["repo"], "api");
        assert!(j["sha"].is_null());
    }

    #[test]
    fn state_follows_the_job_and_stale_means_another_commit_waits() {
        let mut r = row("ready", Some("aaa"));
        assert!(!index_info(Some(&r)).stale);
        r.job_active = true;
        r.queued_sha = Some("bbb".into());
        assert!(index_info(Some(&r)).stale);
        r.queued_sha = Some("aaa".into());
        assert!(!index_info(Some(&r)).stale);
        // never indexed: nothing to be stale against
        let mut f = row("failed", None);
        assert_eq!(index_info(Some(&f)).state, "failed");
        f.job_active = true;
        assert_eq!(index_info(Some(&f)).state, "queued");
        assert!(!index_info(Some(&f)).stale);
        assert_eq!(index_info(Some(&row("orphaned", None))).state, "queued");
    }

    #[test]
    fn the_repo_index_view_reads_stats_and_errors() {
        let mut r = row("failed", Some("abc1234"));
        r.error = Some(json!({"reason": "no_access", "why": "the app cannot see it"}));
        let v = repo_index_json("api", Some(&r), "x");
        assert_eq!(v["state"], "failed");
        assert_eq!(v["files"], 3);
        assert_eq!(v["embedded"], 4);
        assert_eq!(v["error_reason"], "no_access");
        assert_eq!(v["error"], "the app cannot see it");
        assert_eq!(v["languages"][0]["language"], "rust");
        assert_eq!(v["shared_pots"], 2);
        let none = repo_index_json("api", None, "https://x/y");
        assert_eq!(none["url"], "https://x/y");
        assert_eq!(none["files"], 0);
        assert_eq!(none["shared_pots"], 1);
    }

    #[test]
    fn the_what_now_line_says_what_is_readable() {
        let ready = code_line("api", Some(&row("ready", Some("0123456789"))));
        assert!(
            ready.contains("api") && ready.contains("0123456"),
            "{ready}"
        );
        assert!(!ready.contains("0123456789"));
        assert!(ready.contains("code_search"));
        assert!(code_line("api", None).contains("queued"));
        assert!(code_line("api", Some(&row("failed", None))).contains("list_repo_index"));
        let mut r = row("ready", Some("aaaaaaaa"));
        r.job_active = true;
        r.queued_sha = Some("b".into());
        assert!(code_line("api", Some(&r)).contains("newer commit"));
    }

    #[test]
    fn relations_directions_and_scopes_parse() {
        assert_eq!(parse_rels(None).unwrap(), vec![Rel::Calls]);
        assert_eq!(
            parse_rels(Some("Calls, imports,calls")).unwrap(),
            vec![Rel::Calls, Rel::Imports]
        );
        let e = parse_rels(Some("calls,bogus")).unwrap_err();
        assert!(matches!(e, Error::Invalid(_)) && e.to_string().contains("links_to"));
        assert_eq!(parse_dir(None).unwrap(), Dir::Out);
        assert_eq!(parse_dir(Some("IN")).unwrap(), Dir::In);
        assert!(parse_dir(Some("up")).is_err());
        assert_eq!(parse_scope(Some("docs")).unwrap(), Scope::Docs);
        assert_eq!(parse_scope(None).unwrap(), Scope::All);
        assert!(parse_scope(Some("x")).is_err());
    }

    #[test]
    fn query_errors_map_to_client_errors() {
        let e = qerr(query::Error::BadCursor("bad".into()).into());
        assert!(matches!(e, Error::Invalid(_)));
        let e = qerr(query::Error::NotFound("nope".into()).into());
        assert!(matches!(e, Error::NotFound(_)));
        let e = qerr(query::Error::Ambiguous(vec![sym(1, "a::run"), sym(2, "b::run")]).into());
        match e {
            Error::Invalid(m) => assert!(
                m.contains("a::run") && m.contains("b::run") && m.contains("src/lib.rs:10"),
                "{m}"
            ),
            other => panic!("{other:?}"),
        }
        assert!(matches!(qerr(anyhow::anyhow!("boom")), Error::Internal(_)));
    }

    #[test]
    fn hops_name_the_symbol_they_came_from() {
        let (a, b, c) = (sym(1, "a"), sym(2, "b"), sym(3, "c"));
        let hop = |s: &Symbol, via: i64, depth: u8| Hop {
            symbol: s.clone(),
            rel: Rel::Calls,
            direction: Dir::In,
            depth,
            via,
        };
        let v = hops_json(&a, &[hop(&b, 1, 1), hop(&c, 2, 2)]);
        assert_eq!(v[0]["via"], "a");
        assert_eq!(v[1]["via"], "b");
        assert_eq!(v[1]["direction"], "in");
        assert_eq!(v[1]["rel"], "calls");
        assert_eq!(v[1]["symbol"]["id"], "c");
        assert_eq!(v[1]["depth"], 2);
    }

    #[test]
    fn walk_pages_continue_where_the_last_stopped() {
        let items: Vec<Value> = (0..5).map(|i| json!(i)).collect();
        let first = cratestack::CursorPageInput {
            limit: Some(2),
            cursor: None,
        };
        let (a, next) = offset_page(items.clone(), &first).unwrap();
        assert_eq!(a, vec![json!(0), json!(1)]);
        let next = next.unwrap();
        let second = cratestack::CursorPageInput {
            limit: Some(2),
            cursor: Some(next.clone()),
        };
        let (b, next2) = offset_page(items.clone(), &second).unwrap();
        assert_eq!(b, vec![json!(2), json!(3)]);
        let third = cratestack::CursorPageInput {
            limit: Some(2),
            cursor: next2,
        };
        let (c, last) = offset_page(items.clone(), &third).unwrap();
        assert_eq!((c, last), (vec![json!(4)], None));
        // another listing's cursor is refused
        let alien = cratestack::CursorPageInput {
            limit: Some(2),
            cursor: Some(paging::cursor("name", &vec![Some("x".into())])),
        };
        assert!(offset_page(items, &alien).is_err());
    }

    #[test]
    fn explain_digests_become_typed_lists() {
        assert_eq!(
            languages(&json!({"rust": 3, "go": 3, "md": 9})),
            json!([{"language": "md", "files": 9}, {"language": "go", "files": 3}, {"language": "rust", "files": 3}])
        );
        let e = entries_json(&json!([
            {"qual": "m::main", "kind": "function", "why": "main"},
            {"qual": "m::f", "kind": "function", "why": "called_from_outside", "callers": 4},
        ]));
        assert!(e[0]["callers"].is_null());
        assert_eq!(e[1]["callers"], 4);
        assert_eq!(e[1]["id"], "m::f");
        assert_eq!(
            module_links_json(&json!([{"path": "src/a", "calls": 7}])),
            json!([{"path": "src/a", "calls": 7}])
        );
        assert_eq!(module_links_json(&Value::Null), json!([]));
    }

    #[test]
    fn symbols_carry_their_id_and_lines() {
        let j = symbol_json(&sym(1, "crate::x::run"));
        assert_eq!(j["id"], "crate::x::run");
        assert_eq!(j["start_line"], 10);
        assert_eq!(j["fan_in"], 2);
        let d = empty_detail(json!({"state": "queued"}));
        assert!(d["symbol"].is_null());
        assert_eq!(d["index"]["state"], "queued");
    }
}
