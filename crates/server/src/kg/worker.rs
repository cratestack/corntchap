//! The indexing loop (docs/plans/knowledge-graph.md section 2): claims `kg_jobs` with `for update skip
//! locked`, fetches the commit, extracts a snapshot, embeds what is new and applies it in one transaction.
//!
//! * `index` jobs: resolve the default branch and sha, skip an indexed sha, fetch (forge archive or a
//!   `KG_LOCAL_REPOS` directory), extract, diff against `kg_files`, embed, apply. An embedding endpoint that is
//!   down never fails the snapshot: it is applied without those vectors and an `embed` job retries later.
//! * `embed` jobs: re-extract the indexed commit and embed the chunks that still have no vector.
//! * Failures become `kg.index_failed` decisions of the restaurant in every pot that has the repository, a
//!   `failed` repository and a retry with backoff.
//! * [`reap_leases`] and [`poll_heads`] are run by the leader (`jobs.rs`).

use std::{
    collections::HashSet,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use kg::{
    embed::{EmbedConfig, Embedder},
    extract::{self, ExtractOptions},
    model::{Model, Snapshot},
    models, store,
};
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgListener};
use uuid::Uuid;

use super::{Failure, Reason, backoff_secs, enqueue, fetch};
use crate::{
    error::Result,
    restaurant::{self, Decision},
    service,
    state::{AppState, KgEmbed, RESTAURANT},
};

/// A claimed job stays this long without a heartbeat before the leader re-queues it.
pub const LEASE_SECS: i64 = 300;
const HEARTBEAT: Duration = Duration::from_secs(60);
/// The idle poll when no `LISTEN kg` notification arrives.
const IDLE_POLL: Duration = Duration::from_secs(30);
/// How long a repeated `kg.index_failed` stays quiet.
pub const QUIET_SECS: i64 = 6 * 3600;
/// An `embed` job gives up after this many attempts.
const EMBED_MAX_ATTEMPTS: i32 = 8;
const PROBE_TEXT: &str = "dimension probe";

#[derive(sqlx::FromRow, Clone, Debug)]
struct Job {
    id: i64,
    repo_id: Uuid,
    kind: String,
    sha: Option<String>,
    full_rebuild: bool,
    attempts: i32,
}

#[derive(sqlx::FromRow, Clone, Debug)]
struct Repo {
    norm_url: String,
    branch: Option<String>,
    indexed_sha: Option<String>,
    state: String,
    full_name: Option<String>,
}

impl Repo {
    fn label(&self) -> &str {
        self.full_name.as_deref().unwrap_or(&self.norm_url)
    }
}

/// How a job ended.
enum Outcome {
    Done(Value),
    Skipped(String),
    /// An embed job that could not finish: back to the queue later.
    Later(String),
}

/// One worker: claims and runs jobs. `run` loops over [`Worker::run_once`]; tests call it directly.
pub struct Worker {
    state: AppState,
    name: String,
    embed: Option<(KgEmbed, Embedder)>,
    model: tokio::sync::Mutex<Option<Model>>,
}

pub fn embed_config(e: &KgEmbed) -> EmbedConfig {
    EmbedConfig {
        base_url: e.url.clone(),
        model: e.model.clone(),
        dims: e.dims,
        api_key: e.api_key.clone(),
        batch: e.batch,
        concurrency: e.concurrency,
        max_chars: e.max_chars,
        query_prefix: e.query_prefix.clone(),
        timeout: Duration::from_secs(60),
    }
}

impl Worker {
    /// A worker with the embedding endpoint of `KG_EMBED_*`.
    pub fn new(state: AppState) -> Self {
        let embed = state.config.kg.embed.clone();
        Self::with_embed(state, embed)
    }

    /// A worker with an explicit embedding endpoint (None: no vector lane).
    pub fn with_embed(state: AppState, embed: Option<KgEmbed>) -> Self {
        Worker {
            state,
            name: format!(
                "{}-{}",
                std::env::var("HOSTNAME").unwrap_or_else(|_| "kg".into()),
                &Uuid::new_v4().simple().to_string()[..8]
            ),
            embed: embed.map(|e| {
                let em = Embedder::new(embed_config(&e));
                (e, em)
            }),
            model: Default::default(),
        }
    }

    fn db(&self) -> &PgPool {
        &self.state.db
    }

    /// Runs jobs until none is due. Returns how many ran.
    pub async fn drain(&self) -> Result<usize> {
        let mut n = 0;
        while self.run_once().await? {
            n += 1;
        }
        Ok(n)
    }

    /// Claims one due job and runs it. False when none is due.
    pub async fn run_once(&self) -> Result<bool> {
        let Some(job) = self.claim().await? else {
            return Ok(false);
        };
        let repo: Option<Repo> = sqlx::query_as(
            "select norm_url, branch, indexed_sha, state, full_name from kg_repos where id = $1",
        )
        .bind(job.repo_id)
        .fetch_optional(self.db())
        .await?;
        let Some(repo) = repo else {
            self.finish(
                &job,
                "skipped",
                json!({"skipped": "the repository is gone"}),
            )
            .await?;
            return Ok(true);
        };
        if repo.state == "orphaned" {
            self.finish(
                &job,
                "skipped",
                json!({"skipped": "no pot has the repository"}),
            )
            .await?;
            return Ok(true);
        }
        let beat = self.heartbeat(job.id);
        let started = Instant::now();
        let res = match job.kind.as_str() {
            "index" => self.index(&job, &repo, started).await,
            "embed" => self.embed_job(&job, &repo).await,
            _ => Ok(Outcome::Skipped(format!("no worker for {} jobs", job.kind))),
        };
        beat.abort();
        match res {
            Ok(Outcome::Done(stats)) => self.finish(&job, "done", stats).await?,
            Ok(Outcome::Skipped(why)) => {
                sqlx::query(
                    "update kg_repos set state = case when indexed_sha is null then 'queued' else 'ready' end
                      where id = $1 and state = 'indexing'",
                )
                .bind(job.repo_id)
                .execute(self.db())
                .await?;
                self.finish(&job, "skipped", json!({"skipped": why}))
                    .await?
            }
            Ok(Outcome::Later(why)) => self.requeue_embed(&job, &why).await?,
            Err(f) => {
                tracing::warn!(repo = %repo.norm_url, job = job.id, "kg: indexing failed: {f}");
                self.fail(&job, &repo, &f).await?;
            }
        }
        Ok(true)
    }

    async fn claim(&self) -> Result<Option<Job>> {
        let r = sqlx::query_as::<_, Job>(
            "with next as (
               select j.id from kg_jobs j
                where j.state = 'queued' and j.run_after <= now()
                  and not exists (select 1 from kg_jobs x where x.repo_id = j.repo_id and x.state = 'running')
                order by (j.kind = 'embed'), j.run_after, j.id
                limit 1
                for update of j skip locked)
             update kg_jobs j
                set state = 'running', worker = $1, lease_until = now() + make_interval(secs => $2::float8),
                    started_at = now(), attempts = j.attempts + 1
               from next where j.id = next.id
             returning j.id, j.repo_id, j.kind, j.sha, j.full_rebuild, j.attempts",
        )
        .bind(&self.name)
        .bind(LEASE_SECS as f64)
        .fetch_optional(self.db())
        .await;
        match r {
            Ok(j) => Ok(j),
            // another worker took a job of the same repository between the check and the update
            Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("23505") => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn heartbeat(&self, job: i64) -> tokio::task::JoinHandle<()> {
        let db = self.state.db.clone();
        let me = self.name.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(HEARTBEAT).await;
                let _ = sqlx::query(
                    "update kg_jobs set lease_until = now() + make_interval(secs => $3::float8)
                      where id = $1 and worker = $2 and state = 'running'",
                )
                .bind(job)
                .bind(&me)
                .bind(LEASE_SECS as f64)
                .execute(&db)
                .await;
            }
        })
    }

    async fn finish(&self, job: &Job, state: &str, stats: Value) -> Result<()> {
        sqlx::query(
            "update kg_jobs set state = $2, stats = $3, finished_at = now(), lease_until = null where id = $1",
        )
        .bind(job.id)
        .bind(state)
        .bind(stats)
        .execute(self.db())
        .await?;
        Ok(())
    }

    /// A failed index job: the repository and job are `failed`, every pot that has the repository hears
    /// (`kg.index_failed`, quiet for six hours), and a retry is queued unless only a trigger can help.
    async fn fail(&self, job: &Job, repo: &Repo, f: &Failure) -> Result<()> {
        let mut tx = self.db().begin().await?;
        let err = f.json(job.attempts);
        sqlx::query(
            "update kg_jobs set state = 'failed', error = $2, finished_at = now(), lease_until = null where id = $1",
        )
        .bind(job.id)
        .bind(&err)
        .execute(&mut *tx)
        .await?;
        sqlx::query("update kg_repos set state = 'failed', error = $2 where id = $1 and state <> 'orphaned'")
            .bind(job.repo_id)
            .bind(&err)
            .execute(&mut *tx)
            .await?;
        let text = format!(
            "Could not index {} ({}): {}",
            repo.label(),
            f.reason.as_str(),
            f.why
        );
        for (project, _) in crate::forge::events::pots_for(&mut tx, &repo.norm_url).await? {
            restaurant::decide(
                &mut tx,
                Decision::new(
                    Some(project),
                    "kg.index_failed",
                    f.reason.as_str(),
                    text.clone(),
                )
                .keyed(repo.norm_url.clone())
                .quiet_for(QUIET_SECS),
            )
            .await?;
        }
        if !f.reason.waits_for_a_trigger() {
            enqueue::insert_job(
                &mut tx,
                job.repo_id,
                "index",
                job.sha.as_deref(),
                job.full_rebuild,
                "retry",
                job.attempts,
                backoff_secs(job.attempts) as f64,
                None,
            )
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// An `embed` job that could not finish goes back to the queue with backoff, until it has tried enough.
    async fn requeue_embed(&self, job: &Job, why: &str) -> Result<()> {
        if job.attempts >= EMBED_MAX_ATTEMPTS {
            return self
                .finish(
                    job,
                    "failed",
                    json!({"error": why, "attempts": job.attempts}),
                )
                .await;
        }
        sqlx::query(
            "update kg_jobs set state = 'queued', worker = null, lease_until = null, error = $2,
                    run_after = now() + make_interval(secs => $3::float8)
              where id = $1",
        )
        .bind(job.id)
        .bind(json!({"reason": "embed", "why": why, "attempts": job.attempts}))
        .bind(backoff_secs(job.attempts) as f64)
        .execute(self.db())
        .await?;
        Ok(())
    }

    /// The model rows of the configured endpoint, registered on first use. None without an endpoint, or while
    /// it cannot be asked for its dimension.
    async fn model(&self) -> Result<Option<Model>> {
        let Some((cfg, embedder)) = &self.embed else {
            return Ok(None);
        };
        let mut cached = self.model.lock().await;
        if let Some(m) = cached.as_ref() {
            return Ok(Some(m.clone()));
        }
        let dims = match cfg.dims {
            Some(d) => d,
            None => match embedder.embed(&[PROBE_TEXT.to_string()]).await {
                Ok(v) => v.first().map(|e| e.len() as i32).unwrap_or(0),
                Err(e) => {
                    tracing::warn!("kg: the embedding endpoint does not answer: {e}");
                    return Ok(None);
                }
            },
        };
        let m = models::ensure(self.db(), &cfg.model, dims)
            .await
            .map_err(|e| {
                crate::error::Error::Internal(format!("registering the embedding model: {e}"))
            })?;
        *cached = Some(m.clone());
        Ok(Some(m))
    }

    fn extract_options(&self) -> ExtractOptions {
        let k = &self.state.config.kg;
        ExtractOptions {
            ignore_globs: k.ignore_globs.clone(),
            max_files: k.max_files,
            extract_pdfs: k.extract_pdfs,
            embed_max_chars: self.embed.as_ref().map(|e| e.0.max_chars).unwrap_or(8000),
            model_name: self
                .embed
                .as_ref()
                .map(|e| e.0.model.clone())
                .unwrap_or_default(),
        }
    }

    /// Resolves, fetches and extracts one commit: (branch, sha, snapshot), or None when `sha` is already
    /// `skip_if` (nothing was downloaded).
    async fn snapshot(
        &self,
        repo: &Repo,
        want_sha: Option<&str>,
        skip_if: Option<&str>,
    ) -> std::result::Result<Option<(String, String, Snapshot)>, Failure> {
        let k = &self.state.config.kg;
        let opts = self.extract_options();
        let limit = Duration::from_secs(60 * k.index_timeout_min);
        if let Some(dir) = fetch::local_dir(k, &repo.norm_url).cloned() {
            let max_files = k.max_files;
            let inputs = tokio::task::spawn_blocking(move || fetch::read_local(&dir, max_files))
                .await
                .map_err(|e| {
                    Failure::new(Reason::Fetch, format!("reading the checkout crashed: {e}"))
                })??;
            let sha = want_sha
                .map(String::from)
                .unwrap_or_else(|| fetch::local_sha(&inputs));
            if skip_if == Some(sha.as_str()) {
                return Ok(None);
            }
            let s = sha.clone();
            let snap = run_blocking(limit, move || extract::snapshot(&s, inputs, &opts)).await?;
            return Ok(Some(("local".to_string(), sha, snap)));
        }
        let remote = fetch::remote(&self.state, &repo.norm_url).await?;
        let branch = match &repo.branch {
            Some(b) if want_sha.is_some() => b.clone(),
            _ => remote.default_branch().await?,
        };
        let sha = match want_sha {
            Some(s) => s.to_string(),
            None => remote.head_sha(&branch).await?,
        };
        if skip_if == Some(sha.as_str()) {
            return Ok(None);
        }
        let dir = k.work_dir.clone().unwrap_or_else(std::env::temp_dir);
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| Failure::new(Reason::Fetch, format!("work dir {}: {e}", dir.display())))?;
        let tmp = TempFile(dir.join(format!("kg-{}.tar.gz", Uuid::new_v4().simple())));
        remote
            .download(&sha, &tmp.0, k.max_archive_mb * 1024 * 1024)
            .await?;
        let (path, s) = (tmp.0.clone(), sha.clone());
        let snap = run_blocking(limit, move || {
            let inputs = extract::read_archive(&path, &opts)?;
            extract::snapshot(&s, inputs, &opts)
        })
        .await?;
        drop(tmp);
        Ok(Some((branch, sha, snap)))
    }

    async fn index(
        &self,
        job: &Job,
        repo: &Repo,
        started: Instant,
    ) -> std::result::Result<Outcome, Failure> {
        let db = self.db();
        sqlx::query("update kg_repos set state = 'indexing' where id = $1 and state <> 'orphaned'")
            .bind(job.repo_id)
            .execute(db)
            .await?;
        // A rebuild never skips; otherwise the indexed commit is a no-op (checked before downloading).
        let skip_if = if job.full_rebuild {
            None
        } else {
            repo.indexed_sha.as_deref()
        };
        let Some((branch, sha, snap)) = self.snapshot(repo, job.sha.as_deref(), skip_if).await?
        else {
            return Ok(Outcome::Skipped(format!(
                "{} is already indexed",
                repo.indexed_sha.as_deref().unwrap_or("this commit")
            )));
        };
        let provider = if fetch::local_dir(&self.state.config.kg, &repo.norm_url).is_some() {
            None
        } else {
            Some("github")
        };
        sqlx::query(
            "update kg_repos set branch = $2, provider = coalesce($3, provider) where id = $1",
        )
        .bind(job.repo_id)
        .bind(&branch)
        .bind(provider)
        .execute(db)
        .await?;

        let mut changed = store::changed_files(db, job.repo_id, &snap.files)
            .await
            .map_err(db_failure)?;
        if job.full_rebuild {
            changed.unchanged = 0;
            changed.changed = snap.files.iter().map(|f| f.path.clone()).collect();
        }

        // Embed what is new, outside the transaction; a failure leaves the vectors out and an embed job behind.
        let model = self.model().await?;
        let mut embed_error: Option<String> = None;
        if let (Some(m), Some((cfg, embedder))) = (&model, &self.embed) {
            let changed_set: HashSet<&str> = changed.changed.iter().map(String::as_str).collect();
            let mut wanted: Vec<(kg::model::Sha, &str)> = Vec::new();
            let mut seen = HashSet::new();
            for c in &snap.chunks {
                if changed_set.contains(c.path.as_str()) && seen.insert(c.embed_sha) {
                    wanted.push((c.embed_sha, c.embed_input.as_str()));
                }
            }
            let shas: Vec<_> = wanted.iter().map(|(s, _)| *s).collect();
            let known = store::known_vectors(db, m.id, &shas)
                .await
                .map_err(db_failure)?;
            let todo: Vec<_> = wanted
                .into_iter()
                .filter(|(s, _)| !known.contains_key(s))
                .collect();
            for group in todo.chunks((cfg.batch * cfg.concurrency).max(1)) {
                let inputs: Vec<String> = group.iter().map(|(_, t)| t.to_string()).collect();
                match embedder.embed(&inputs).await {
                    Ok(v) if v.len() == group.len() => {
                        let pairs: Vec<_> = group.iter().map(|(s, _)| *s).zip(v).collect();
                        store::save_pending(db, job.id, m.id, &pairs)
                            .await
                            .map_err(db_failure)?;
                    }
                    Ok(v) => {
                        embed_error = Some(format!(
                            "asked for {} vectors, got {}",
                            group.len(),
                            v.len()
                        ));
                        break;
                    }
                    Err(e) => {
                        embed_error = Some(e.to_string());
                        break;
                    }
                }
            }
        }

        let stats = store::apply(db, job.repo_id, job.id, &snap, &changed, model.as_ref())
            .await
            .map_err(db_failure)?;
        let (chunks, embedded) = (
            stats["chunks"].as_i64().unwrap_or(0),
            stats["embedded"].as_i64().unwrap_or(0),
        );
        // A configured endpoint that left chunks without vectors (down, or unreachable for the dimension probe).
        if self.embed.is_some() && embedded < chunks {
            if let Some(e) = &embed_error {
                tracing::warn!(repo = %repo.norm_url, "kg: indexed without all vectors: {e}");
            }
            let mut c = db.acquire().await?;
            enqueue::insert_job(
                &mut c,
                job.repo_id,
                "embed",
                None,
                false,
                "retry",
                1,
                backoff_secs(1) as f64,
                None,
            )
            .await?;
        }

        // `kg.indexed` once per first success and per recovery; routine updates are silent.
        if repo.indexed_sha.is_none() || repo.state == "failed" {
            let took = started.elapsed().as_secs();
            let payload = json!({
                "repo": repo.norm_url, "sha": sha, "files": stats["files"], "symbols": stats["symbols"],
                "chunks": stats["chunks"], "changed_files": stats["changed_files"], "took_s": took,
            });
            let mut tx = db.begin().await?;
            for (project, _) in crate::forge::events::pots_for(&mut tx, &repo.norm_url).await? {
                service::emit(
                    &mut tx,
                    Some(project),
                    None,
                    "kg.indexed",
                    Some(RESTAURANT),
                    payload.clone(),
                )
                .await?;
            }
            tx.commit().await?;
        }
        Ok(Outcome::Done(stats))
    }

    /// Embeds the chunks of the indexed commit that still have no vector.
    async fn embed_job(&self, job: &Job, repo: &Repo) -> std::result::Result<Outcome, Failure> {
        let db = self.db();
        let Some(indexed) = repo.indexed_sha.as_deref() else {
            return Ok(Outcome::Skipped(
                "the repository has no snapshot yet".into(),
            ));
        };
        let Some((cfg, embedder)) = &self.embed else {
            return Ok(Outcome::Skipped(
                "no embedding endpoint is configured".into(),
            ));
        };
        let missing: Vec<Vec<u8>> = sqlx::query_scalar(
            "select distinct embed_sha from kg_chunks where repo_id = $1 and embedding is null",
        )
        .bind(job.repo_id)
        .fetch_all(db)
        .await?;
        if missing.is_empty() {
            return Ok(Outcome::Done(json!({"embedded": 0, "missing": 0})));
        }
        let Some(model) = self.model().await? else {
            return Ok(Outcome::Later(
                "the embedding endpoint does not answer".into(),
            ));
        };
        let Some((_, sha, snap)) = self.snapshot(repo, Some(indexed), None).await? else {
            return Ok(Outcome::Skipped("nothing to read".into()));
        };
        if sha != indexed {
            return Ok(Outcome::Skipped(
                "the checkout moved; an index job follows".into(),
            ));
        }
        let missing: HashSet<Vec<u8>> = missing.into_iter().collect();
        let mut wanted: Vec<(kg::model::Sha, &str)> = Vec::new();
        let mut seen = HashSet::new();
        for c in &snap.chunks {
            if missing.contains(c.embed_sha.as_slice()) && seen.insert(c.embed_sha) {
                wanted.push((c.embed_sha, c.embed_input.as_str()));
            }
        }
        // Vectors the graph already has for the same text (any repository).
        let shas: Vec<Vec<u8>> = wanted.iter().map(|(s, _)| s.to_vec()).collect();
        sqlx::query(
            "update kg_chunks c set embedding = o.embedding, model_id = o.model_id
               from (select distinct on (embed_sha) embed_sha, embedding, model_id from kg_chunks
                      where model_id = $2 and embedding is not null and embed_sha = any($3)) o
              where c.repo_id = $1 and c.embedding is null and c.embed_sha = o.embed_sha",
        )
        .bind(job.repo_id)
        .bind(model.id)
        .bind(&shas)
        .execute(db)
        .await?;
        let still: HashSet<Vec<u8>> = sqlx::query_scalar(
            "select distinct embed_sha from kg_chunks where repo_id = $1 and embedding is null",
        )
        .bind(job.repo_id)
        .fetch_all(db)
        .await?
        .into_iter()
        .collect();
        let todo: Vec<_> = wanted
            .into_iter()
            .filter(|(s, _)| still.contains(s.as_slice()))
            .collect();
        let mut failed: Option<String> = None;
        for group in todo.chunks((cfg.batch * cfg.concurrency).max(1)) {
            let inputs: Vec<String> = group.iter().map(|(_, t)| t.to_string()).collect();
            match embedder.embed(&inputs).await {
                Ok(v) if v.len() == group.len() => {
                    let shas: Vec<Vec<u8>> = group.iter().map(|(s, _)| s.to_vec()).collect();
                    let vecs: Vec<String> = v.iter().map(|e| vec_text(e)).collect();
                    sqlx::query(
                        "update kg_chunks c set embedding = t.e::halfvec, model_id = $2
                           from unnest($3::bytea[], $4::text[]) as t(s, e)
                          where c.repo_id = $1 and c.embedding is null and c.embed_sha = t.s",
                    )
                    .bind(job.repo_id)
                    .bind(model.id)
                    .bind(&shas)
                    .bind(&vecs)
                    .execute(db)
                    .await?;
                }
                Ok(v) => {
                    failed = Some(format!(
                        "asked for {} vectors, got {}",
                        group.len(),
                        v.len()
                    ));
                    break;
                }
                Err(e) => {
                    failed = Some(e.to_string());
                    break;
                }
            }
        }
        let (chunks, embedded): (i64, i64) =
            sqlx::query_as("select count(*), count(embedding) from kg_chunks where repo_id = $1")
                .bind(job.repo_id)
                .fetch_one(db)
                .await?;
        sqlx::query("update kg_repos set stats = stats || jsonb_build_object('embedded', $2::bigint) where id = $1")
            .bind(job.repo_id)
            .bind(embedded)
            .execute(db)
            .await?;
        match failed {
            Some(why) if embedded < chunks => Ok(Outcome::Later(why)),
            _ => Ok(Outcome::Done(
                json!({"embedded": embedded, "chunks": chunks}),
            )),
        }
    }
}

fn db_failure(e: anyhow::Error) -> Failure {
    Failure::new(Reason::Db, format!("{e:#}"))
}

/// pgvector's text form `[0.1,0.2]`.
fn vec_text(v: &[f32]) -> String {
    let mut s = String::with_capacity(v.len() * 8 + 2);
    s.push('[');
    for (i, x) in v.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&x.to_string());
    }
    s.push(']');
    s
}

/// CPU-bound extraction on the blocking pool, bounded by `limit` (`parse_timeout`).
async fn run_blocking<T: Send + 'static>(
    limit: Duration,
    f: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> std::result::Result<T, Failure> {
    match tokio::time::timeout(limit, tokio::task::spawn_blocking(f)).await {
        Err(_) => Err(Failure::new(
            Reason::ParseTimeout,
            format!(
                "extraction took longer than {} minutes (KG_INDEX_TIMEOUT_MIN)",
                limit.as_secs() / 60
            ),
        )),
        Ok(Err(e)) => Err(Failure::new(
            Reason::Fetch,
            format!("extraction crashed: {e}"),
        )),
        Ok(Ok(Err(e))) => {
            let msg = format!("{e:#}");
            let reason = if msg.contains("KG_MAX_FILES") {
                Reason::TooManyFiles
            } else {
                Reason::Fetch
            };
            Err(Failure::new(reason, msg))
        }
        Ok(Ok(Ok(v))) => Ok(v),
    }
}

/// A downloaded archive, removed when dropped.
struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Runs the worker loop forever: `concurrency` workers, woken by `LISTEN kg` and a 30 s poll.
pub async fn run(state: AppState, concurrency: usize) {
    let wake = Arc::new(tokio::sync::Notify::new());
    {
        let (st, wake) = (state.clone(), wake.clone());
        tokio::spawn(async move {
            loop {
                match PgListener::connect_with(&st.db).await {
                    Ok(mut l) => {
                        if l.listen("kg").await.is_err() {
                            tokio::time::sleep(Duration::from_secs(2)).await;
                            continue;
                        }
                        while l.recv().await.is_ok() {
                            wake.notify_waiters();
                        }
                    }
                    Err(e) => tracing::warn!("kg listener connect failed: {e}"),
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        });
    }
    let mut tasks = Vec::new();
    for _ in 0..concurrency.max(1) {
        let (st, wake) = (state.clone(), wake.clone());
        tasks.push(tokio::spawn(async move {
            let w = Worker::new(st);
            loop {
                match w.run_once().await {
                    Ok(true) => {}
                    Ok(false) => {
                        let _ = tokio::time::timeout(IDLE_POLL, wake.notified()).await;
                    }
                    Err(e) => {
                        tracing::warn!("kg worker: {e}");
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                }
            }
        }));
    }
    tracing::info!("kg worker running ({concurrency} at a time)");
    for t in tasks {
        let _ = t.await;
    }
}

/// Jobs whose worker stopped heartbeating go back to the queue (attempts kept); a lapsed job whose repository
/// already has a queued job of that kind is dropped in its favour. Returns how many were re-queued.
pub async fn reap_leases(db: &PgPool) -> Result<u64> {
    let mut tx = db.begin().await?;
    sqlx::query(
        "update kg_jobs j set state = 'skipped', finished_at = now(), lease_until = null,
                error = jsonb_build_object('why', 'worker lease lapsed; a newer job is queued')
          where j.state = 'running' and j.lease_until < now()
            and exists (select 1 from kg_jobs q where q.repo_id = j.repo_id and q.kind = j.kind and q.state = 'queued')",
    )
    .execute(&mut *tx)
    .await?;
    let repos: Vec<Uuid> = sqlx::query_scalar(
        "update kg_jobs set state = 'queued', worker = null, lease_until = null, run_after = now(),
                error = jsonb_build_object('why', 'worker lease lapsed')
          where state = 'running' and lease_until < now()
          returning repo_id",
    )
    .fetch_all(&mut *tx)
    .await?;
    let n = repos.len() as u64;
    if !repos.is_empty() {
        sqlx::query(
            "update kg_repos set state = case when indexed_sha is null then 'queued' else 'ready' end
              where id = any($1) and state = 'indexing'",
        )
        .bind(&repos)
        .execute(&mut *tx)
        .await?;
        for r in &repos {
            sqlx::query("select pg_notify('kg', $1)")
                .bind(r.to_string())
                .execute(&mut *tx)
                .await?;
        }
    }
    tx.commit().await?;
    Ok(n)
}

/// The leader's poll: repositories nobody pushed to for `KG_POLL_MINUTES` get their head read from the
/// forge and an index job when it moved. Covers missed webhooks and repositories the App does not see.
/// Returns how many jobs were queued.
pub async fn poll_heads(state: &AppState) -> Result<usize> {
    let k = &state.config.kg;
    let due: Vec<(Uuid, String, String, Option<String>, Option<String>)> = sqlx::query_as(
        "select r.id, r.norm_url, r.url, r.branch, r.indexed_sha from kg_repos r
          where r.state in ('ready', 'failed')
            and not exists (select 1 from kg_jobs j where j.repo_id = r.id and j.kind = 'index'
                              and (j.state in ('queued', 'running')
                                   or j.created_at > now() - make_interval(mins => $1::int)))
          order by r.updated_at limit 500",
    )
    .bind(k.poll_minutes as i32)
    .fetch_all(&state.db)
    .await?;
    let mut queued = 0;
    let mut seen: HashSet<String> = HashSet::new();
    for (_, norm, url, branch, indexed) in due {
        if fetch::local_dir(k, &norm).is_some() || !seen.insert(norm.clone()) {
            continue;
        }
        let head = async {
            let remote = fetch::remote(state, &norm).await?;
            let branch = match branch {
                Some(b) => b,
                None => remote.default_branch().await?,
            };
            remote.head_sha(&branch).await
        }
        .await;
        let head = match head {
            Ok(h) => h,
            Err(e) => {
                tracing::debug!(repo = %norm, "kg poll: {e}");
                continue;
            }
        };
        if indexed.as_deref() != Some(head.as_str()) {
            let mut c = state.db.acquire().await?;
            if enqueue::enqueue(&mut c, &norm, &url, Some(&head), "poll", None)
                .await?
                .is_some()
            {
                queued += 1;
            }
        }
    }
    Ok(queued)
}
