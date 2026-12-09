//! The pantry: shared memory per project. Agents save what they learn about a project
//! (conventions, gotchas, decisions, how-tos, facts) under a stable key; the next agent
//! recalls it instead of rediscovering it. Every MCP tool and REST handler calls these.
//!
//! Visibility is the project's: whoever can see the project can read and save memories.
//! Overwrites keep the previous version (`memory_revisions`). Forgetting is for people and
//! admins, and for the agent that created the memory.

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::{
    error::{Error, Result, invalid},
    memory_links::{self, Vectors},
    service::{emit, project_by_key, task_by_ref},
    state::Principal,
};

pub const KINDS: &[&str] = &["note", "convention", "gotcha", "decision", "howto", "fact"];
pub const MAX_BODY: usize = 20_000;
const MAX_TITLE: usize = 200;
/// Bodies longer than this are cut in search results (`truncated: true`); `get_memory` reads all.
pub(crate) const EXCERPT: usize = 600;
/// The digest stops adding bodies past this many characters and lists the rest by title.
const DIGEST_BUDGET: usize = 24_000;

/// SQL expression for one memory's JSON. Needs aliases `m` (memories) and `pr` (projects).
pub(crate) const MEMORY_JSON: &str = r#"jsonb_build_object(
  'key', m.key, 'project', pr.key, 'title', m.title, 'body', m.body, 'kind', m.kind,
  'tags', to_jsonb(m.tags),
  'task', (select tp.key || '-' || t.number from tasks t join projects tp on tp.id = t.project_id where t.id = m.task_id),
  'created_by', (select name from principals where id = m.created_by),
  'updated_by', (select name from principals where id = m.updated_by),
  'revision', m.revision, 'created_at', m.created_at, 'updated_at', m.updated_at,
  'uses', m.uses, 'last_used_at', m.last_used_at,
  'matched', '[]'::jsonb, 'contradicts', '[]'::jsonb, 'links', '[]'::jsonb, 'linked_from', '[]'::jsonb)"#;

/// A memory key: lowercase letters, digits, `.`, `_` and `-`, up to 80 characters, starting with
/// a letter or digit. Anything else is folded into `-`, so a title makes a usable key.
pub fn slug(s: &str) -> String {
    let mut out = String::new();
    for ch in s.trim().chars().flat_map(char::to_lowercase) {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_') {
            out.push(ch);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let out = out.trim_matches(|c: char| !c.is_ascii_alphanumeric());
    let mut out: String = out.chars().take(80).collect();
    while out.ends_with(['-', '.', '_']) {
        out.pop();
    }
    out
}

pub(crate) fn key_of(raw: &str) -> Result<String> {
    let k = slug(raw);
    if k.is_empty() {
        return invalid("memory key is empty: use letters, digits, '.', '_' or '-'");
    }
    Ok(k)
}

fn clean_tags(tags: &[String]) -> Vec<String> {
    let mut out: Vec<String> = tags
        .iter()
        .map(|t| slug(t))
        .filter(|t| !t.is_empty())
        .collect();
    out.sort();
    out.dedup();
    out.truncate(20);
    out
}

fn kind_of(k: Option<&str>) -> Result<Option<String>> {
    match k.map(str::trim).filter(|k| !k.is_empty()) {
        None => Ok(None),
        Some(k) => {
            let k = k.to_lowercase();
            if KINDS.contains(&k.as_str()) {
                Ok(Some(k))
            } else {
                invalid(format!("unknown kind {k:?}: one of {}", KINDS.join(", ")))
            }
        }
    }
}

async fn memory_json(c: &mut PgConnection, id: Uuid) -> Result<Value> {
    let sql = format!(
        "select {MEMORY_JSON} from memories m join projects pr on pr.id = m.project_id where m.id = $1"
    );
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_one(c)
        .await?)
}

pub struct Remember {
    pub project: String,
    pub key: Option<String>,
    pub title: String,
    pub body: String,
    pub kind: Option<String>,
    pub tags: Option<Vec<String>>,
    pub task: Option<String>,
    /// Add `body` to the end of the existing memory instead of replacing it.
    pub append: bool,
    /// Optimistic concurrency: fail with a conflict unless the memory is at this revision.
    pub revision: Option<i64>,
    /// Tell everyone now: a broadcast on the pass wakes every session of every cook in the pot.
    pub notify: bool,
    /// The saver's own station, so the broadcast reaches its other sessions too.
    pub station: Option<String>,
}

/// What a save can add to the memory's links (`remember` with `about` and `supersedes`) and the vector lane
/// that embeds it. `Default` is a plain save: no extra links, no embedding now (the memory is embedded before
/// the next recall of its pot).
#[derive(Default)]
pub struct RememberOpts<'a> {
    /// Targets (`task:PAY-3`, `file:<alias>:<path>`, `symbol:<alias>:<qual>`, `memory:<key>`): linked `about`
    /// (`relates_to` for memories and tasks).
    pub about: Vec<String>,
    /// The key of the memory this one replaces: it drops out of recall and points here.
    pub supersedes: Option<String>,
    pub vectors: Option<&'a Vectors>,
}

/// Note that a chef has just read the pot's pantry: what changes after this is its news.
async fn mark_read(c: &mut PgConnection, principal: Uuid, project: Uuid) -> Result<()> {
    sqlx::query(
        "insert into pantry_reads (principal_id, project_id) values ($1, $2)
         on conflict (principal_id, project_id) do update set last_read_at = now()",
    )
    .bind(principal)
    .bind(project)
    .execute(c)
    .await?;
    Ok(())
}

/// What was saved or changed in a pot's pantry, by someone else, since this chef last read it:
/// `{count, items: [{key, title, kind, by, updated_at}]}` (the 10 most recent).
pub async fn news(c: &mut PgConnection, principal: Uuid, project: Uuid) -> Result<Value> {
    // saved or changed memories, and memories removed since (unless saved again under that key)
    let rows: Vec<Value> = sqlx::query_scalar(
        "with since as (select coalesce((select last_read_at from pantry_reads
                                           where principal_id = $1 and project_id = $2), '-infinity') as t)
         select item from (
           select jsonb_build_object('key', m.key, 'title', m.title, 'kind', m.kind,
                    'by', (select name from principals where id = coalesce(m.updated_by, m.created_by)),
                    'updated_at', m.updated_at, 'deleted', false) as item, m.updated_at as at
           from memories m, since
           where m.project_id = $2
             and coalesce(m.updated_by, m.created_by) is distinct from $1
             and m.updated_at > since.t
           union all
           select jsonb_build_object('key', e.payload->>'key', 'title', e.payload->>'title', 'kind', 'removed',
                    'by', (select name from principals where id = e.actor_id),
                    'updated_at', e.at, 'deleted', true), e.at
           from events e, since
           where e.project_id = $2 and e.kind = 'memory.forgotten'
             and e.actor_id is distinct from $1 and e.at > since.t
             and not exists (select 1 from memories m where m.project_id = $2 and m.key = e.payload->>'key')
         ) x order by at desc",
    )
    .bind(principal)
    .bind(project)
    .fetch_all(&mut *c)
    .await?;
    let count = rows.len();
    Ok(json!({"count": count, "items": rows.into_iter().take(10).collect::<Vec<_>>()}))
}

/// Save a memory under `key` (derived from the title when omitted): creates it, or updates it,
/// keeping the previous version.
pub async fn remember(db: &PgPool, p: &Principal, r: Remember) -> Result<Value> {
    remember_with(db, p, r, RememberOpts::default()).await
}

/// [`remember_with`] as every entry point (MCP and REST) calls it: the deployment's embedding endpoint (when
/// `KG_EMBED_URL` is set) embeds the memory on save, `about` and `supersedes` link it.
pub async fn remember_hybrid(
    db: &PgPool,
    kg: &crate::state::KgConfig,
    p: &Principal,
    r: Remember,
    about: Vec<String>,
    supersedes: Option<String>,
) -> Result<Value> {
    let vectors = memory_links::vectors(kg).await;
    remember_with(
        db,
        p,
        r,
        RememberOpts {
            about,
            supersedes,
            vectors: vectors.as_ref(),
        },
    )
    .await
}

/// [`recall_with`] as every entry point (MCP and REST) calls it: the vector lane when an embedding endpoint is
/// configured, `about` anchors, links followed unless `expand` is false.
pub async fn recall_hybrid(
    db: &PgPool,
    kg: &crate::state::KgConfig,
    p: &Principal,
    r: Recall,
    about: Option<String>,
    expand: bool,
) -> Result<Value> {
    let vectors = memory_links::vectors(kg).await;
    recall_with(
        db,
        p,
        r,
        RecallOpts {
            about,
            expand,
            vectors: vectors.as_ref(),
        },
    )
    .await
}

/// [`remember`] with links and a vector lane.
pub async fn remember_with(
    db: &PgPool,
    p: &Principal,
    r: Remember,
    opts: RememberOpts<'_>,
) -> Result<Value> {
    // symbol selectors become qualified names (and unknown symbols are refused) before anything is written
    let opts = RememberOpts {
        about: memory_links::canonical_all(db, p, &r.project, &opts.about).await?,
        supersedes: opts.supersedes.clone(),
        vectors: opts.vectors,
    };
    let mut tx = db.begin().await?;
    let (out, created, pr_key, id) = remember_tx(&mut tx, p, &r, &opts).await?;
    tx.commit().await?;
    // code the text mentions (best effort: needs the code graph, which lives outside this transaction)
    if let Err(e) = memory_links::code_auto_links(db, id).await {
        tracing::warn!("pantry: linking code mentions of {}: {e}", out["key"]);
    }
    if let Some(v) = opts.vectors {
        // one attempt within the request deadline; a failure leaves the memory for the leader's scheduled embedding
        Box::pin(memory_links::embed_saved(db, v, id)).await;
    }
    if r.notify {
        let what = if created { "new" } else { "updated" };
        let first = crate::questions::short(&body_for_notice(&out));
        let key = out["key"].as_str().unwrap_or_default().to_string();
        crate::pass::post(
            db,
            p,
            crate::pass::Post {
                project: pr_key.clone(),
                body: format!(
                    "Pantry, {what} {}: **{}** (`{key}`)\n\n{first}\n\nRead it with `get_memory` (project {pr_key}, key {key}).",
                    out["kind"].as_str().unwrap_or("note"),
                    out["title"].as_str().unwrap_or(""),
                ),
                to: None,
                task: None,
                from_owner: false,
                broadcast: true,
                station: r.station.clone(),
            },
        )
        .await?;
    }
    Ok(out)
}

/// [`remember`] inside the caller's transaction (no broadcast): what `complete`, `release` and
/// `block` use to save what the holder learned together with ending the lease.
pub async fn remember_in(c: &mut PgConnection, p: &Principal, r: &Remember) -> Result<Value> {
    Ok(remember_tx(c, p, r, &RememberOpts::default()).await?.0)
}

/// The saved memory, whether it was new, its project's key and its id.
async fn remember_tx(
    tx: &mut PgConnection,
    p: &Principal,
    r: &Remember,
    opts: &RememberOpts<'_>,
) -> Result<(Value, bool, String, Uuid)> {
    let title = r.title.trim().to_string();
    let body = r.body.trim().to_string();
    if title.is_empty() && r.key.is_none() {
        return invalid("title is required");
    }
    if title.chars().count() > MAX_TITLE {
        return invalid(format!("title is longer than {MAX_TITLE} characters"));
    }
    if body.is_empty() {
        return invalid("body is empty: say what you learned");
    }
    let key = key_of(r.key.as_deref().unwrap_or(&title))?;
    let kind = kind_of(r.kind.as_deref())?;
    let tags = r.tags.as_deref().map(clean_tags);

    let pr = project_by_key(tx, p, &r.project.to_uppercase()).await?;
    let task_id = match r.task.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
        Some(t) => Some(task_by_ref(tx, p, t).await?.id),
        None => None,
    };
    let existing: Option<(
        Uuid,
        i64,
        String,
        String,
        String,
        Vec<String>,
        Option<Uuid>,
        chrono::DateTime<chrono::Utc>,
    )> = sqlx::query_as(
        "select id, revision, title, body, kind, tags, updated_by, updated_at from memories
             where project_id = $1 and key = $2 for update",
    )
    .bind(pr.id)
    .bind(&key)
    .fetch_optional(&mut *tx)
    .await?;

    let (id, created) = match existing {
        None => {
            if let Some(rev) = r.revision
                && rev != 0
            {
                return Err(Error::Conflict(format!(
                    "memory {key} does not exist (expected revision {rev})"
                )));
            }
            if title.is_empty() {
                return invalid("title is required for a new memory");
            }
            if body.chars().count() > MAX_BODY {
                return invalid(format!("body is longer than {MAX_BODY} characters"));
            }
            let id = Uuid::new_v4();
            sqlx::query(
                "insert into memories (id, project_id, key, title, body, kind, tags, task_id, created_by, updated_by)
                 values ($1,$2,$3,$4,$5,$6,$7,$8,$9,$9)",
            )
            .bind(id)
            .bind(pr.id)
            .bind(&key)
            .bind(&title)
            .bind(&body)
            .bind(kind.as_deref().unwrap_or("note"))
            .bind(tags.unwrap_or_default())
            .bind(task_id)
            .bind(p.id)
            .execute(&mut *tx)
            .await?;
            (id, true)
        }
        Some((id, rev, old_title, old_body, old_kind, old_tags, old_by, old_at)) => {
            if let Some(want) = r.revision
                && want != rev
            {
                return Err(Error::Conflict(format!(
                    "memory {key} is at revision {rev}, not {want}: someone saved it meanwhile; \
                     read it again (get_memory) and merge"
                )));
            }
            let new_body = if r.append {
                format!("{old_body}\n\n{body}")
            } else {
                body.clone()
            };
            if new_body.chars().count() > MAX_BODY {
                return invalid(format!(
                    "body would be longer than {MAX_BODY} characters: condense it, or split it into another memory"
                ));
            }
            let new_title = if title.is_empty() {
                old_title.clone()
            } else {
                title.clone()
            };
            let new_kind = kind.unwrap_or_else(|| old_kind.clone());
            let new_tags = tags.unwrap_or_else(|| old_tags.clone());
            if new_title == old_title
                && new_body == old_body
                && new_kind == old_kind
                && new_tags == old_tags
            {
                let out = memory_json(tx, id).await?;
                // nothing changed, but links asked for now are still made
                memory_links::apply_requested(
                    tx,
                    p,
                    &pr,
                    id,
                    &opts.about,
                    opts.supersedes.as_deref(),
                )
                .await?;
                return Ok((out, false, pr.key, id));
            }
            sqlx::query(
                "insert into memory_revisions (memory_id, revision, title, body, kind, tags, updated_by, updated_at)
                 values ($1,$2,$3,$4,$5,$6,$7,$8)",
            )
            .bind(id)
            .bind(rev)
            .bind(&old_title)
            .bind(&old_body)
            .bind(&old_kind)
            .bind(&old_tags)
            .bind(old_by)
            .bind(old_at)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "update memories set title = $2, body = $3, kind = $4, tags = $5,
                   task_id = coalesce($6, task_id), updated_by = $7, revision = revision + 1
                 where id = $1",
            )
            .bind(id)
            .bind(&new_title)
            .bind(&new_body)
            .bind(&new_kind)
            .bind(&new_tags)
            .bind(task_id)
            .bind(p.id)
            .execute(&mut *tx)
            .await?;
            (id, false)
        }
    };
    let out = memory_json(tx, id).await?;
    memory_links::apply_requested(tx, p, &pr, id, &opts.about, opts.supersedes.as_deref()).await?;
    let own_task: Option<Uuid> = sqlx::query_scalar("select task_id from memories where id = $1")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    memory_links::auto_links(
        tx,
        &pr,
        id,
        &key,
        own_task,
        &memory_links::link_text(
            out["title"].as_str().unwrap_or(""),
            out["body"].as_str().unwrap_or(""),
        ),
    )
    .await?;
    emit(
        tx,
        Some(pr.id),
        task_id,
        "memory.saved",
        Some(p.id),
        json!({"key": key, "title": out["title"], "created": created}),
    )
    .await?;
    Ok((out, created, pr.key, id))
}

fn body_for_notice(m: &Value) -> String {
    m["body"].as_str().unwrap_or("").to_string()
}

/// Memories offered with a claim.
const RELEVANT: i64 = 5;
/// Characters of a body in a relevant-memory excerpt.
const RELEVANT_EXCERPT: usize = 240;

/// Words of a title that can stand as search terms: lowercase letters and digits only (so the
/// text goes safely into a tsquery), no short or filler words.
fn title_words(title: &str) -> Vec<String> {
    const FILLER: &[&str] = &[
        "the", "and", "for", "with", "from", "into", "that", "this", "when", "then", "than", "are",
        "was", "not", "all", "can", "has", "have", "its", "our", "out", "per", "via", "add",
        "make",
    ];
    let mut out: Vec<String> = vec![];
    for w in title
        .split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
    {
        if w.chars().count() >= 3 && !FILLER.contains(&w.as_str()) && !out.contains(&w) {
            out.push(w);
        }
        if out.len() >= 12 {
            break;
        }
    }
    out
}

/// The memories of a pot most relevant to a task, at most five, each `{key, title, kind,
/// excerpt}`: those learned on the task, its parent or its dependencies; those tagged with one
/// of its labels or repositories; the pot's conventions and gotchas; and those whose key or
/// title shares a word with the task's title. Deterministic (no model): ranked by lineage, then
/// tag, then text match, then kind, then recency. Without a task: conventions and gotchas, the
/// newest first.
pub async fn relevant(
    c: &mut PgConnection,
    project: Uuid,
    task: Option<Uuid>,
) -> Result<Vec<Value>> {
    let (title, labels): (String, Vec<String>) = match task {
        Some(t) => {
            let row: Option<(String, Vec<String>, Vec<String>)> =
                sqlx::query_as("select title, labels, repos from tasks where id = $1")
                    .bind(t)
                    .fetch_optional(&mut *c)
                    .await?;
            row.map(|(t, mut l, r)| {
                l.extend(r);
                (t, l)
            })
            .unwrap_or_default()
        }
        None => (String::new(), vec![]),
    };
    let tags = clean_tags(&labels);
    let tsq = title_words(&title).join(" | ");
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "with lineage as (
           select $2::uuid as id
           union select parent_id from tasks where id = $2 and parent_id is not null
           union select depends_on from task_deps where task_id = $2),
         q as (select case when $4 = '' then ''::tsquery else to_tsquery('simple', $4) end as tq)
         select m.key, m.title, m.kind, left(m.body, $5 + 1)
         from memories m, q
         where m.project_id = $1
           and (m.task_id in (select id from lineage)
                or (cardinality($3::text[]) > 0 and m.tags && $3::text[])
                or m.kind in ('convention', 'gotcha')
                or m.search @@ q.tq)
         order by 4 * coalesce(m.task_id in (select id from lineage), false)::int
                + 2 * (cardinality($3::text[]) > 0 and m.tags && $3::text[])::int
                + ts_rank(m.search, q.tq)
                + (case m.kind when 'convention' then 1 when 'gotcha' then 1 else 0 end) desc,
                  m.updated_at desc
         limit $6",
    )
    .bind(project)
    .bind(task)
    .bind(&tags)
    .bind(&tsq)
    .bind(RELEVANT_EXCERPT as i32)
    .bind(RELEVANT)
    .fetch_all(&mut *c)
    .await?;
    let keys: Vec<String> = rows.iter().map(|r| r.0.clone()).collect();
    bump_uses(c, project, &keys).await?;
    Ok(rows
        .into_iter()
        .map(|(key, title, kind, body)| {
            let excerpt = if body.chars().count() > RELEVANT_EXCERPT {
                let cut: String = body.chars().take(RELEVANT_EXCERPT).collect();
                format!("{}…", cut.trim_end())
            } else {
                body
            };
            json!({"key": key, "title": title, "kind": kind, "excerpt": excerpt})
        })
        .collect())
}

/// What a claim looks for by meaning: the task's title and the start of its body.
pub fn task_query(title: &str, body: &str) -> String {
    let body: String = body.trim().chars().take(400).collect();
    format!("{}\n{body}", title.trim()).trim().to_string()
}

/// A memory as a claim lists it (`{key, title, kind, excerpt}`) from its recall JSON.
fn relevant_shape(m: &Value) -> Value {
    let body = m["body"].as_str().unwrap_or("");
    let excerpt = if body.chars().count() > RELEVANT_EXCERPT {
        let cut: String = body.chars().take(RELEVANT_EXCERPT).collect();
        format!("{}…", cut.trim_end())
    } else {
        body.to_string()
    };
    json!({"key": m["key"], "title": m["title"], "kind": m["kind"], "excerpt": excerpt})
}

/// The claim's memories: the deterministic list and the vector lane fused by rank (reciprocal rank fusion over
/// keys), at most `n`.
pub fn fuse_relevant(base: Vec<Value>, vector: Vec<Value>, n: usize) -> Vec<Value> {
    let key = |m: &Value| m["key"].as_str().unwrap_or_default().to_string();
    let lists = [
        base.iter().map(key).collect::<Vec<_>>(),
        vector.iter().map(key).collect::<Vec<_>>(),
    ];
    let mut by: HashMap<String, Value> = HashMap::new();
    for m in base.into_iter().chain(vector) {
        by.entry(key(&m)).or_insert(m);
    }
    memory_links::rrf(&lists)
        .into_iter()
        .filter_map(|(k, _)| by.remove(&k))
        .take(n)
        .collect()
}

/// Adds the vector lane to a claim's memories (`base`, from [`relevant`]) when an embedding endpoint is
/// configured: the pot's memories closest in meaning to `query` (the task), fused with `base`. Best effort and
/// outside the claim's transaction: any failure leaves `base` as it was.
pub async fn add_vector_lane(
    db: &PgPool,
    kg: &crate::state::KgConfig,
    project: Uuid,
    query: &str,
    base: Vec<Value>,
) -> Vec<Value> {
    if query.trim().is_empty() {
        return base;
    }
    let Some(v) = memory_links::vectors(kg).await else {
        return base;
    };
    let Ok(mut c) = db.acquire().await else {
        return base;
    };
    let hits =
        memory_links::vector_hits(&mut c, db, &v, project, query, None, &[], RELEVANT * 3).await;
    if hits.is_empty() {
        return base;
    }
    let ids: Vec<Uuid> = hits.iter().map(|h| h.0).collect();
    // a superseded memory gives way, as in recall
    let replaced = memory_links::successors(&mut c, &ids)
        .await
        .unwrap_or_default();
    let vector: Vec<Value> = hits
        .iter()
        .filter(|(id, _)| !replaced.contains_key(id))
        .map(|(_, m)| relevant_shape(m))
        .collect();
    let fused = fuse_relevant(base.clone(), vector, RELEVANT as usize);
    let known: HashSet<&str> = base.iter().filter_map(|m| m["key"].as_str()).collect();
    let added: Vec<String> = fused
        .iter()
        .filter_map(|m| m["key"].as_str())
        .filter(|k| !known.contains(k))
        .map(String::from)
        .collect();
    let _ = bump_uses(&mut c, project, &added).await;
    fused
}

/// Memories that were handed to a reader (a claim, recall, the digest, get_memory) were used: they
/// earn their place, and are not forget candidates.
async fn bump_uses(c: &mut PgConnection, project: Uuid, keys: &[String]) -> Result<()> {
    if keys.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "update memories set uses = uses + 1, last_used_at = now() where project_id = $1 and key = any($2)",
    )
    .bind(project)
    .bind(keys)
    .execute(c)
    .await?;
    Ok(())
}

/// One memory, in full, with what it links to (`links`), what links to it (`linked_from`), the memory that
/// superseded it (`superseded_by`) and the memories it is in conflict with (`contradicts`).
pub async fn get(db: &PgPool, p: &Principal, project: &str, key: &str) -> Result<Value> {
    let mut c = db.acquire().await?;
    let pr = project_by_key(&mut c, p, &project.to_uppercase()).await?;
    let key = key_of(key)?;
    mark_read(&mut c, p.id, pr.id).await?;
    // read for use: which memories earn their place, and which nobody opens (forget candidates)
    sqlx::query(
        "update memories set uses = uses + 1, last_used_at = now() where project_id = $1 and key = $2",
    )
    .bind(pr.id)
    .bind(&key)
    .execute(&mut *c)
    .await?;
    let sql = format!(
        "select m.id, {MEMORY_JSON} from memories m join projects pr on pr.id = m.project_id
         where m.project_id = $1 and m.key = $2"
    );
    let (id, mut m): (Uuid, Value) = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(pr.id)
        .bind(&key)
        .fetch_optional(&mut *c)
        .await?
        .ok_or_else(|| Error::NotFound(format!("no memory {key} in {}", pr.key)))?;
    memory_links::decorate_full(&mut c, id, &mut m).await?;
    Ok(m)
}

pub struct Recall {
    pub project: String,
    pub query: Option<String>,
    pub kind: Option<String>,
    pub tags: Vec<String>,
    pub limit: Option<i64>,
}

/// What recall adds to words: code or task anchors, following links, and the vector lane.
pub struct RecallOpts<'a> {
    /// Only memories about this (`task:PAY-3`, `repo:<alias>`, `file:<alias>:<path>` (a trailing `/` is a
    /// directory), `symbol:<alias>:<qual>`, or `memory:<key>` for a memory's neighbours).
    pub about: Option<String>,
    /// Add the memories linked to the best hits (marked `via`). On by default.
    pub expand: bool,
    pub vectors: Option<&'a Vectors>,
}

impl Default for RecallOpts<'_> {
    fn default() -> Self {
        RecallOpts {
            about: None,
            expand: true,
            vectors: None,
        }
    }
}

/// Search the pantry: full-text over key, title and body (ranked; words OR'ed when no memory has all of
/// them) fused with the vector lane (reciprocal rank fusion), filtered by kind and tags (all must match).
/// A superseded memory is replaced by the memory that superseded it; the memories linked to the best hits
/// follow, marked `via`; memories in conflict carry `contradicts`. Without a query: most recent first.
/// Bodies are cut to an excerpt; `get_memory` reads one in full.
pub async fn recall(db: &PgPool, p: &Principal, r: Recall) -> Result<Value> {
    recall_with(db, p, r, RecallOpts::default()).await
}

/// [`recall`] with the graph options.
pub async fn recall_with(
    db: &PgPool,
    p: &Principal,
    r: Recall,
    o: RecallOpts<'_>,
) -> Result<Value> {
    let kind = kind_of(r.kind.as_deref())?;
    let tags = clean_tags(&r.tags);
    let limit = r.limit.unwrap_or(20).clamp(1, 100);
    let query = r.query.as_deref().map(str::trim).filter(|q| !q.is_empty());
    let mut c = db.acquire().await?;
    let pr = project_by_key(&mut c, p, &r.project.to_uppercase()).await?;
    mark_read(&mut c, p.id, pr.id).await?;
    let about = match o.about.as_deref().map(str::trim).filter(|a| !a.is_empty()) {
        Some(a) => Some(memory_links::about_ids(&mut c, db, p, &pr, a).await?),
        None => None,
    };
    // Dirty memories are not embedded here: a recall never waits for the endpoint (the leader's scheduled
    // `embed_pending` does it, and `remember` embeds on save).
    // the lanes read more than `limit`: superseded and filtered-out memories drop out afterwards
    let lane = (limit * 3).clamp(limit, 300);

    let run = |tsq: &'static str| {
        format!(
            "with q as (select {tsq} as tq)
             select m.id, {MEMORY_JSON}
             from memories m join projects pr on pr.id = m.project_id, q
             where m.project_id = $1
               and ($2::text is null or m.kind = $2)
               and m.tags @> $3
               and ($4::text is null or m.search @@ q.tq or m.key ilike '%' || $4 || '%' or m.title ilike '%' || $4 || '%')
             order by case when $4::text is null then 0 else ts_rank_cd(m.search, q.tq) end desc,
                      m.updated_at desc
             limit $5"
        )
    };
    // 1. every word (websearch syntax: "quoted phrases", -exclusions, or); 2. any word.
    let strict = run(
        "(websearch_to_tsquery('english', coalesce($4, '')) || websearch_to_tsquery('simple', coalesce($4, '')))",
    );
    let mut text_rows: Vec<(Uuid, Value)> = sqlx::query_as(sqlx::AssertSqlSafe(strict))
        .bind(pr.id)
        .bind(kind.as_deref())
        .bind(&tags)
        .bind(query)
        .bind(lane)
        .fetch_all(&mut *c)
        .await?;
    if text_rows.is_empty()
        && let Some(q) = query
        && q.split_whitespace().count() > 1
    {
        let loose = run(
            "(select coalesce(to_tsquery('english', string_agg(quote_literal(w) || ':*', ' | ')), ''::tsquery)
              from unnest(tsvector_to_array(to_tsvector('simple', coalesce($4, '')))) w)",
        );
        text_rows = sqlx::query_as(sqlx::AssertSqlSafe(loose))
            .bind(pr.id)
            .bind(kind.as_deref())
            .bind(&tags)
            .bind(Some(q))
            .bind(lane)
            .fetch_all(&mut *c)
            .await?;
    }
    let vector_rows: Vec<(Uuid, Value)> = match (o.vectors, query) {
        (Some(v), Some(q)) => {
            memory_links::vector_hits(&mut c, db, v, pr.id, q, kind.as_deref(), &tags, lane).await
        }
        _ => vec![],
    };

    // fuse the lanes: with a query, by reciprocal rank; without, the recency order of the text lane
    let mut json_of: HashMap<Uuid, Value> = HashMap::new();
    let mut matched: HashMap<Uuid, Vec<&'static str>> = HashMap::new();
    for (id, v) in &text_rows {
        json_of.entry(*id).or_insert_with(|| v.clone());
        matched.entry(*id).or_default().push("text");
    }
    for (id, v) in &vector_rows {
        json_of.entry(*id).or_insert_with(|| v.clone());
        matched.entry(*id).or_default().push("vector");
    }
    let text_ids: Vec<Uuid> = text_rows.iter().map(|r| r.0).collect();
    let vector_ids: Vec<Uuid> = vector_rows.iter().map(|r| r.0).collect();
    let mut order: Vec<(Uuid, f64)> = if query.is_some() {
        memory_links::rrf(&[text_ids, vector_ids])
    } else {
        text_ids.into_iter().map(|i| (i, 0.0)).collect()
    };

    // `about`: only the memories anchored there (with no query, those by recency)
    if let Some(set) = &about {
        if query.is_some() {
            order.retain(|(id, _)| set.contains(id));
        } else {
            let ids: Vec<Uuid> = set.iter().copied().collect();
            let rows =
                memory_links::fetch_by_ids(&mut c, pr.id, &ids, kind.as_deref(), &tags).await?;
            let mut rows: Vec<(Uuid, Value)> = rows;
            rows.sort_by(|a, b| {
                b.1["updated_at"]
                    .as_str()
                    .cmp(&a.1["updated_at"].as_str())
                    .then_with(|| a.1["key"].as_str().cmp(&b.1["key"].as_str()))
            });
            order = rows.iter().map(|(i, _)| (*i, 0.0)).collect();
            json_of.extend(rows);
        }
    }

    // a superseded memory gives way to the one that replaced it
    let ids: Vec<Uuid> = order.iter().map(|(i, _)| *i).collect();
    let successor = memory_links::successors(&mut c, &ids).await?;
    let mut via: HashMap<Uuid, String> = HashMap::new();
    let mut hits: Vec<(Uuid, f64)> = vec![];
    let mut taken: HashSet<Uuid> = HashSet::new();
    let mut missing: Vec<Uuid> = vec![];
    for (id, score) in order {
        let (id, note) = match successor.get(&id) {
            Some((new, _)) => {
                let old_key = json_of
                    .get(&id)
                    .and_then(|m| m["key"].as_str())
                    .unwrap_or_default()
                    .to_string();
                (*new, Some(format!("supersedes:{old_key}")))
            }
            None => (id, None),
        };
        if !taken.insert(id) {
            continue;
        }
        // a successor that was a hit in its own right needs no explanation
        if let Some(n) = note
            && !json_of.contains_key(&id)
        {
            via.insert(id, n);
            missing.push(id);
        }
        hits.push((id, score));
    }
    if !missing.is_empty() {
        // the successor is shown whatever the filters say: it is what the superseded memory became
        let rows = memory_links::fetch_by_ids(&mut c, pr.id, &missing, None, &[]).await?;
        json_of.extend(rows);
    }
    hits.retain(|(id, _)| json_of.contains_key(id));
    hits.truncate(limit as usize);

    // the memories linked to the best hits
    let mut extra: Vec<(Uuid, Value, String)> = vec![];
    if o.expand && (query.is_some() || about.is_some()) {
        let top: Vec<Uuid> = hits
            .iter()
            .take(memory_links::EXPAND_FROM)
            .map(|h| h.0)
            .collect();
        let skip: HashSet<Uuid> = hits.iter().map(|h| h.0).collect();
        extra = memory_links::expansion(&mut c, pr.id, &top, kind.as_deref(), &tags, &skip).await?;
    }

    let mut rows: Vec<(Uuid, Value)> = vec![];
    for (id, score) in &hits {
        let mut m = json_of.remove(id).unwrap_or(Value::Null);
        if query.is_some() {
            m["rank"] = json!((score * 10_000.0).round() / 10_000.0);
            m["matched"] = json!(matched.get(id).cloned().unwrap_or_default());
        }
        if let Some(v) = via.remove(id) {
            m["via"] = json!(v);
        }
        rows.push((*id, m));
    }
    for (id, mut m, v) in extra {
        m["via"] = json!(v);
        rows.push((id, m));
    }
    let all: Vec<Uuid> = rows.iter().map(|r| r.0).collect();
    let conflicts = memory_links::conflicts_of(&mut c, &all).await?;
    let keys: Vec<String> = rows
        .iter()
        .filter_map(|(_, m)| m["key"].as_str().map(String::from))
        .collect();
    bump_uses(&mut c, pr.id, &keys).await?;
    let mut out: Vec<Value> = Vec::with_capacity(rows.len());
    for (id, mut m) in rows {
        if let Some(k) = conflicts.get(&id) {
            m["contradicts"] = json!(k);
        }
        let body = m["body"].as_str().unwrap_or("");
        if body.chars().count() > EXCERPT {
            let cut: String = body.chars().take(EXCERPT).collect();
            m["body"] = json!(format!("{}…", cut.trim_end()));
            m["truncated"] = json!(true);
        }
        out.push(m);
    }
    Ok(Value::Array(out))
}

/// A page of the pantry for the console (`memoryPage`), most recently changed first (updated_at
/// desc, key), filtered by kind and tags. Bodies are cut to an excerpt like in [`recall`]; searching
/// stays [`recall`]. Reading the first page counts as reading the pantry.
pub async fn page(
    db: &PgPool,
    p: &Principal,
    project: &str,
    kind: Option<&str>,
    tags: &[String],
    page: &cratestack::CursorPageInput,
) -> Result<(Vec<Value>, Option<String>)> {
    let kind = kind_of(kind)?;
    let tags = clean_tags(tags);
    let paging = crate::paging::paging(
        page,
        "-updated_at,key",
        2,
        crate::paging::DEFAULT_LIMIT,
        crate::paging::MAX_LIMIT,
    )?;
    let mut c = db.acquire().await?;
    let pr = project_by_key(&mut c, p, &project.to_uppercase()).await?;
    if paging.after.is_none() {
        mark_read(&mut c, p.id, pr.id).await?;
    }
    let sql = format!(
        "select {MEMORY_JSON}, array[m.updated_at::text, m.key]
         from memories m join projects pr on pr.id = m.project_id
         where m.project_id = $1 and ($2::text is null or m.kind = $2) and m.tags @> $3
           and ($4::text is null or m.updated_at < $4::text::timestamptz
                or (m.updated_at = $4::text::timestamptz and m.key > $5))
         order by m.updated_at desc, m.key limit $6"
    );
    let rows: Vec<(Value, Vec<String>)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(pr.id)
        .bind(kind.as_deref())
        .bind(&tags)
        .bind(paging.key(0))
        .bind(paging.key(1))
        .bind(paging.fetch())
        .fetch_all(&mut *c)
        .await?;
    let rows = rows
        .into_iter()
        .map(|(mut m, k)| {
            let body = m["body"].as_str().unwrap_or("");
            if body.chars().count() > EXCERPT {
                let cut: String = body.chars().take(EXCERPT).collect();
                m["body"] = json!(format!("{}…", cut.trim_end()));
                m["truncated"] = json!(true);
            }
            (m, k.into_iter().map(Some).collect())
        })
        .collect();
    Ok(crate::paging::finish(rows, &paging))
}

/// A page of the tags used in a pot's pantry with how many memories carry each (`tagPage`), by tag.
/// `q` matches the tag (any case); `kind` counts only memories of that kind.
pub async fn tag_page(
    db: &PgPool,
    p: &Principal,
    project: &str,
    q: Option<&str>,
    kind: Option<&str>,
    page: &cratestack::CursorPageInput,
) -> Result<(Vec<Value>, Option<String>)> {
    let kind = kind_of(kind)?;
    let paging = crate::paging::paging(
        page,
        "tag",
        1,
        crate::paging::DEFAULT_LIMIT,
        crate::paging::MAX_LIMIT,
    )?;
    let mut c = db.acquire().await?;
    let pr = project_by_key(&mut c, p, &project.trim().to_uppercase()).await?;
    let q = q.map(str::trim).filter(|q| !q.is_empty());
    let rows: Vec<(Value, Vec<String>)> = sqlx::query_as(
        "select jsonb_build_object('tag', g.tag, 'count', g.n), array[g.tag]
         from (select u.tag, count(distinct m.id) as n
               from memories m cross join lateral unnest(m.tags) as u(tag)
               where m.project_id = $1 and ($2::text is null or m.kind = $2)
                 and ($3::text is null or position(lower($3) in lower(u.tag)) > 0)
               group by u.tag) g
         where $4::text is null or g.tag > $4
         order by g.tag limit $5",
    )
    .bind(pr.id)
    .bind(kind.as_deref())
    .bind(q)
    .bind(paging.key(0))
    .bind(paging.fetch())
    .fetch_all(&mut *c)
    .await?;
    let rows = rows
        .into_iter()
        .map(|(v, k)| (v, k.into_iter().map(Some).collect()))
        .collect();
    Ok(crate::paging::finish(rows, &paging))
}

/// Forget a memory. People and admins can forget any memory of a project they can see; an agent
/// only the ones it created (ask a human for the rest, or overwrite with `remember`).
pub async fn forget(
    db: &PgPool,
    p: &Principal,
    project: &str,
    key: &str,
    notify: bool,
    station: Option<String>,
) -> Result<Value> {
    let key = key_of(key)?;
    let mut tx = db.begin().await?;
    let pr = project_by_key(&mut tx, p, &project.to_uppercase()).await?;
    let row: Option<(Uuid, String, Option<Uuid>)> = sqlx::query_as(
        "select id, title, created_by from memories where project_id = $1 and key = $2 for update",
    )
    .bind(pr.id)
    .bind(&key)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((id, title, created_by)) = row else {
        return Err(Error::NotFound(format!("no memory {key} in {}", pr.key)));
    };
    if !p.can_plan() && !p.is_super_admin() && created_by != Some(p.id) {
        return Err(Error::Forbidden(format!(
            "memory {key} was saved by someone else: agents only forget their own memories (overwrite it with remember, or ask a human)"
        )));
    }
    sqlx::query("delete from memories where id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    emit(
        &mut tx,
        Some(pr.id),
        None,
        "memory.forgotten",
        Some(p.id),
        json!({"key": key, "title": title}),
    )
    .await?;
    tx.commit().await?;
    if notify {
        crate::pass::post(
            db,
            p,
            crate::pass::Post {
                project: pr.key.clone(),
                body: format!(
                    "Pantry, removed: **{title}** (`{key}`). It no longer applies: do not rely on it."
                ),
                to: None,
                task: None,
                from_owner: false,
                broadcast: true,
                station,
            },
        )
        .await?;
    }
    Ok(json!({"ok": true}))
}

/// The whole pantry as one markdown document, grouped by kind (conventions and gotchas first):
/// what an agent reads when it starts on a project. Past a size budget the rest is listed by
/// title only, to be read with `get_memory`.
pub async fn digest(db: &PgPool, p: &Principal, project: &str) -> Result<String> {
    let mut c = db.acquire().await?;
    let pr = project_by_key(&mut c, p, &project.to_uppercase()).await?;
    mark_read(&mut c, p.id, pr.id).await?;
    let rows: Vec<(String, String, String, String, Vec<String>)> = sqlx::query_as(
        "select key, title, body, kind, tags from memories where project_id = $1
         order by array_position(array['convention','gotcha','decision','howto','fact','note'], kind),
                  updated_at desc",
    )
    .bind(pr.id)
    .fetch_all(&mut *c)
    .await?;
    let mut md = format!("# {} pantry\n\n", pr.name);
    if rows.is_empty() {
        md.push_str(
            "Nothing saved yet. When you learn something the next agent should know, save it with `remember`.\n",
        );
        return Ok(md);
    }
    let mut used = 0usize;
    let mut skipped: Vec<(String, String)> = Vec::new();
    let mut shown: Vec<String> = Vec::new();
    let mut current = "";
    for (key, title, body, kind, tags) in &rows {
        if used > DIGEST_BUDGET {
            skipped.push((key.clone(), title.clone()));
            continue;
        }
        shown.push(key.clone());
        if kind != current {
            current = kind;
            md.push_str(&format!("## {}\n\n", heading(kind)));
        }
        let tags = if tags.is_empty() {
            String::new()
        } else {
            format!(" · {}", tags.join(", "))
        };
        let entry = format!("### {title}\n`{key}`{tags}\n\n{}\n\n", body.trim());
        used += entry.len();
        md.push_str(&entry);
    }
    if !skipped.is_empty() {
        md.push_str("## More (read with get_memory)\n\n");
        for (key, title) in skipped {
            md.push_str(&format!("- `{key}`: {title}\n"));
        }
    }
    let unused: Vec<(String, String)> = sqlx::query_as(
        "select key, title from memories
         where project_id = $1 and coalesce(last_used_at, created_at) < now() - interval '90 days'
         order by coalesce(last_used_at, created_at) limit 20",
    )
    .bind(pr.id)
    .fetch_all(&mut *c)
    .await?;
    // staleness is judged before this read: what the digest showed counts as used from now on
    bump_uses(&mut c, pr.id, &shown).await?;
    if !unused.is_empty() {
        md.push_str(
            "\n## Possibly stale (not read for 90 days)\n\nConsider `forget` only if one is obsolete or wrong: not being read does not make a memory wrong. Reading it (`get_memory`) keeps it.\n\n",
        );
        for (key, title) in unused {
            md.push_str(&format!("- `{key}`: {title}\n"));
        }
    }
    Ok(md)
}

fn heading(kind: &str) -> &'static str {
    match kind {
        "convention" => "Conventions",
        "gotcha" => "Gotchas",
        "decision" => "Decisions",
        "howto" => "How-tos",
        "fact" => "Facts",
        _ => "Notes",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(key: &str) -> Value {
        json!({"key": key, "title": key, "kind": "note", "body": "b"})
    }

    #[test]
    fn a_claim_looks_for_the_task_by_title_and_start_of_body() {
        assert_eq!(task_query(" Fix retries ", " body "), "Fix retries\nbody");
        assert_eq!(task_query("Only title", ""), "Only title");
        let long = "x".repeat(1000);
        assert_eq!(task_query("T", &long).chars().count(), 2 + 400);
    }

    #[test]
    fn the_vector_lane_joins_the_claims_memories_by_rank() {
        let base = vec![m("a"), m("b"), m("c")];
        // d only by meaning, b by both: b rises, d is added, the list stays at n
        let fused = fuse_relevant(base.clone(), vec![m("d"), m("b")], 4);
        let keys: Vec<&str> = fused.iter().map(|v| v["key"].as_str().unwrap()).collect();
        assert_eq!(keys[0], "b");
        assert_eq!(keys.len(), 4);
        assert!(keys.contains(&"d") && keys.contains(&"a"));
        // an empty lane changes nothing
        let same = fuse_relevant(base.clone(), vec![], 5);
        assert_eq!(same, base);
        // memories of the lane look like the rest of the list
        let shaped = relevant_shape(
            &json!({"key": "k", "title": "T", "kind": "gotcha", "body": "x".repeat(500)}),
        );
        assert_eq!(shaped["kind"], "gotcha");
        assert!(shaped["excerpt"].as_str().unwrap().ends_with('…'));
        assert!(shaped.get("body").is_none());
    }

    #[test]
    fn slugs() {
        assert_eq!(
            slug("How we run the e2e tests!"),
            "how-we-run-the-e2e-tests"
        );
        assert_eq!(
            slug("  --DB/Migrations: append-only  "),
            "db-migrations-append-only"
        );
        assert_eq!(slug("api.v2_routes"), "api.v2_routes");
        assert_eq!(slug("!!!"), "");
        assert_eq!(slug(&"a".repeat(100)).len(), 80);
        assert_eq!(slug("Élan vital"), "lan-vital");
    }
}
