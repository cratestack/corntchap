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
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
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
/// An `index` job and its retries give up after this many attempts (`kg.index_failed`, reason `gave_up`).
pub const INDEX_MAX_ATTEMPTS: i32 = 8;
/// A job whose lease lapses this many times (the worker died or hung each time) is failed for good instead of
/// being queued again: a repository that kills its worker must not do it forever.
pub const MAX_LAPSES: i32 = 3;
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
            // An embed job's failure is its own: the snapshot stays readable, the repository is not `failed`.
            Err(f) if job.kind == "embed" => {
                tracing::warn!(repo = %repo.norm_url, job = job.id, "kg: embedding failed: {f}");
                self.requeue_embed(&job, &f.to_string()).await?;
            }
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

    /// Ends the job as this worker's: nothing happens when the lease lapsed and the leader took the job back.
    async fn finish(&self, job: &Job, state: &str, stats: Value) -> Result<()> {
        sqlx::query(
            "update kg_jobs set state = $2, stats = $3, finished_at = now(), lease_until = null
              where id = $1 and worker = $4 and state = 'running'",
        )
        .bind(job.id)
        .bind(state)
        .bind(stats)
        .bind(&self.name)
        .execute(self.db())
        .await?;
        Ok(())
    }

    /// A failed index job: the repository and job are `failed`, every pot that has the repository hears
    /// (`kg.index_failed`, quiet for six hours), and a retry is queued unless only a trigger can help. After
    /// `INDEX_MAX_ATTEMPTS` attempts it gives up (`gave_up`).
    async fn fail(&self, job: &Job, repo: &Repo, f: &Failure) -> Result<()> {
        let f = if !f.reason.waits_for_a_trigger() && job.attempts >= INDEX_MAX_ATTEMPTS {
            Failure::new(
                Reason::GaveUp,
                format!(
                    "gave up after {} attempts; the last failure was {}: {}",
                    job.attempts,
                    f.reason.as_str(),
                    f.why
                ),
            )
        } else {
            f.clone()
        };
        let mut tx = self.db().begin().await?;
        let err = f.json(job.attempts);
        let owned = sqlx::query(
            "update kg_jobs set state = 'failed', error = $2, finished_at = now(), lease_until = null
              where id = $1 and worker = $3 and state = 'running'",
        )
        .bind(job.id)
        .bind(&err)
        .bind(&self.name)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if owned == 0 {
            // the lease lapsed and the leader owns the job now (it re-queued it, or failed it itself)
            return Ok(());
        }
        record_failure(&mut tx, job.repo_id, repo, &f, job.attempts).await?;
        if !f.reason.waits_for_a_trigger() {
            let wait = backoff_secs(job.attempts).max(f.retry_in.unwrap_or(0));
            enqueue::insert_job(
                &mut tx,
                job.repo_id,
                "index",
                job.sha.as_deref(),
                job.full_rebuild,
                "retry",
                job.attempts,
                wait as f64,
                None,
            )
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// An `embed` job that could not finish goes back to the queue with backoff, until it has tried enough.
    async fn requeue_embed(&self, job: &Job, why: &str) -> Result<()> {
        let why = super::scrub_urls(why);
        if job.attempts >= EMBED_MAX_ATTEMPTS {
            sqlx::query(
                "update kg_jobs set state = 'failed', error = $2, finished_at = now(), lease_until = null
                  where id = $1 and worker = $3 and state = 'running'",
            )
            .bind(job.id)
            .bind(json!({"reason": "embed", "why": why, "attempts": job.attempts}))
            .bind(&self.name)
            .execute(self.db())
            .await?;
            return Ok(());
        }
        let r = sqlx::query(
            "update kg_jobs set state = 'queued', worker = null, lease_until = null, error = $2,
                    run_after = now() + make_interval(secs => $3::float8)
              where id = $1 and worker = $4 and state = 'running'",
        )
        .bind(job.id)
        .bind(json!({"reason": "embed", "why": why, "attempts": job.attempts}))
        .bind(backoff_secs(job.attempts) as f64)
        .bind(&self.name)
        .execute(self.db())
        .await;
        match r {
            Ok(_) => Ok(()),
            // another embed job is queued for the repository already: it does this one's work
            Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("23505") => {
                self.finish(
                    job,
                    "skipped",
                    json!({"skipped": "another embed job is queued"}),
                )
                .await
            }
            Err(e) => Err(e.into()),
        }
    }

    /// The embedding model this worker may write vectors for: the deployment's ACTIVE model, when the configured
    /// endpoint is that model (`KG_EMBED_MODEL`, and `KG_EMBED_DIMS` when set). The first model of a deployment
    /// is registered here and becomes the active one. None without an endpoint, while it cannot be asked for its
    /// dimension, or when it is not the active model (`corntchap kg-reembed` switches): chunks then get no vector
    /// from this worker.
    async fn model(&self) -> Result<Option<Model>> {
        let Some((cfg, embedder)) = &self.embed else {
            return Ok(None);
        };
        if let Some(active) = models::active(self.db()).await.map_err(model_error)? {
            return Ok(if matches_active(cfg, &active) {
                Some(active)
            } else {
                tracing::warn!(
                    "kg: KG_EMBED_MODEL {} is not the active embedding model {}: run `corntchap kg-reembed` to switch; chunks get no vector meanwhile",
                    cfg.model,
                    active.name
                );
                None
            });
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
            .map_err(model_error)?;
        // another process may have registered a different model first: the active one decides
        Ok(models::active(self.db())
            .await
            .map_err(model_error)?
            .filter(|a| a.id == m.id))
    }

    /// Extraction options. `model_name` is the model chunk vectors are keyed by (`embed_sha`): the active model's,
    /// whether or not this worker can embed for it, so a later embed job finds the chunks it stored.
    fn extract_options(&self, model_name: &str, cancel: Arc<AtomicBool>) -> ExtractOptions {
        let k = &self.state.config.kg;
        ExtractOptions {
            ignore_globs: k.ignore_globs.clone(),
            max_files: k.max_files,
            extract_pdfs: k.extract_pdfs,
            embed_max_chars: self.embed.as_ref().map(|e| e.0.max_chars).unwrap_or(8000),
            model_name: model_name.to_string(),
            max_unpacked_bytes: k.max_unpacked_mb * 1024 * 1024,
            cancel: Some(cancel),
        }
    }

    /// The forge access of a repository: None for a `KG_LOCAL_REPOS` directory.
    async fn remote(&self, repo: &Repo) -> std::result::Result<Option<fetch::Remote>, Failure> {
        if fetch::local_dir(&self.state.config.kg, &repo.norm_url).is_some() {
            return Ok(None);
        }
        Ok(Some(fetch::remote(&self.state, &repo.norm_url).await?))
    }

    /// Resolves, fetches and extracts one commit: (branch, sha, snapshot), or None when `sha` is already
    /// `skip_if` (nothing was downloaded). Chunks are keyed by `model_name`.
    async fn snapshot(
        &self,
        repo: &Repo,
        remote: Option<&fetch::Remote>,
        model_name: &str,
        want_sha: Option<&str>,
        skip_if: Option<&str>,
    ) -> std::result::Result<Option<(String, String, Snapshot)>, Failure> {
        let k = &self.state.config.kg;
        let cancel = Arc::new(AtomicBool::new(false));
        let opts = self.extract_options(model_name, cancel.clone());
        let limit = Duration::from_secs(60 * k.index_timeout_min);
        let Some(remote) = remote else {
            let Some(dir) = fetch::local_dir(k, &repo.norm_url).cloned() else {
                return Err(Failure::new(
                    Reason::Fetch,
                    "no checkout and no forge access",
                ));
            };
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
            let snap =
                run_blocking(limit, cancel, move || extract::snapshot(&s, inputs, &opts)).await?;
            return Ok(Some(("local".to_string(), sha, snap)));
        };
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
        let snap = run_blocking(limit, cancel, move || {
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
        let remote = self.remote(repo).await?;
        // Whether anybody can read the repository: refreshed on every index (a repository can go private or public).
        if let Some(r) = &remote
            && let Some(public) = r.is_public().await
        {
            sqlx::query(
                "update kg_repos set public = $2 where id = $1 and public is distinct from $2",
            )
            .bind(job.repo_id)
            .bind(public)
            .execute(db)
            .await?;
        }
        // A rebuild never skips; otherwise the indexed commit is a no-op (checked before downloading).
        let skip_if = if job.full_rebuild {
            None
        } else {
            repo.indexed_sha.as_deref()
        };
        let model = self.model().await?;
        // The active model, whether or not this worker can embed for it: its vectors are carried over to the
        // rewritten chunks (by `embed_sha`) either way, and the chunks are keyed by its name.
        let active = models::active(db).await.map_err(model_error)?;
        let model_name = active.as_ref().map(|a| a.name.clone()).unwrap_or_else(|| {
            self.embed
                .as_ref()
                .map(|e| e.0.model.clone())
                .unwrap_or_default()
        });
        let Some((branch, sha, snap)) = self
            .snapshot(
                repo,
                remote.as_ref(),
                &model_name,
                job.sha.as_deref(),
                skip_if,
            )
            .await?
        else {
            return Ok(Outcome::Skipped(format!(
                "{} is already indexed",
                repo.indexed_sha.as_deref().unwrap_or("this commit")
            )));
        };
        let provider = remote.as_ref().map(|_| "github");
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
        let mut embed_error: Option<String> = None;
        let mut unembeddable: HashSet<kg::model::Sha> = HashSet::new();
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
                match Box::pin(embedder.embed_lenient(&inputs)).await {
                    Ok(v) => {
                        let mut pairs = Vec::with_capacity(group.len());
                        for ((sha, _), e) in group.iter().zip(v) {
                            match e {
                                Some(e) => pairs.push((*sha, e)),
                                // the endpoint refused this input on its own: it is skipped, not retried forever
                                None => {
                                    unembeddable.insert(*sha);
                                }
                            }
                        }
                        store::save_pending(db, job.id, m.id, &pairs)
                            .await
                            .map_err(db_failure)?;
                    }
                    Err(e) => {
                        embed_error = Some(e.to_string());
                        break;
                    }
                }
            }
        }

        let stats = store::apply(db, job.repo_id, job.id, &snap, &changed, active.as_ref())
            .await
            .map_err(db_failure)?;
        let (chunks, embedded) = (
            stats["chunks"].as_i64().unwrap_or(0),
            stats["embedded"].as_i64().unwrap_or(0),
        );
        let refused = snap
            .chunks
            .iter()
            .filter(|c| unembeddable.contains(&c.embed_sha))
            .count() as i64;
        // A configured endpoint that left chunks without vectors (down, or unreachable for the dimension probe).
        if self.embed.is_some() && embedded + refused < chunks {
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

    /// Phase one of `kg-reembed`: embeds the chunks of one repository's indexed commit under the NEW model into
    /// `kg_pending_vectors` (held by a finished job row), so the rebuild after the switch finds every vector
    /// ready. Nothing readers see changes. Returns how many vectors were stored; a repository that cannot be read
    /// is an error the caller reports and skips (its rebuild embeds inline).
    pub async fn prefill(&self, repo_id: Uuid, new: &Model) -> anyhow::Result<usize> {
        let db = self.db();
        let Some((cfg, embedder)) = &self.embed else {
            anyhow::bail!("no embedding endpoint is configured");
        };
        let repo: Repo = sqlx::query_as(
            "select norm_url, branch, indexed_sha, state, full_name from kg_repos where id = $1",
        )
        .bind(repo_id)
        .fetch_one(db)
        .await?;
        let Some(indexed) = repo.indexed_sha.clone() else {
            return Ok(0);
        };
        let unreadable = |f: Failure| anyhow::Error::new(Unreadable(f.to_string()));
        let remote = self.remote(&repo).await.map_err(unreadable)?;
        let Some((_, _, snap)) = self
            .snapshot(&repo, remote.as_ref(), &new.name, Some(&indexed), None)
            .await
            .map_err(unreadable)?
        else {
            return Ok(0);
        };
        // a finished job row owns the pending vectors (it is never claimed; retention removes it with them)
        let job: i64 = sqlx::query_scalar(
            "insert into kg_jobs (repo_id, kind, sha, reason, state, finished_at, stats)
             values ($1, 'embed', $2, 'model', 'done', now(), '{\"switch\": true}') returning id",
        )
        .bind(repo_id)
        .bind(&indexed)
        .fetch_one(db)
        .await?;
        let mut wanted: Vec<(kg::model::Sha, &str)> = Vec::new();
        let mut seen = HashSet::new();
        for c in &snap.chunks {
            if seen.insert(c.embed_sha) {
                wanted.push((c.embed_sha, c.embed_input.as_str()));
            }
        }
        let shas: Vec<_> = wanted.iter().map(|(s, _)| *s).collect();
        let known = store::known_vectors(db, new.id, &shas).await?;
        let todo: Vec<_> = wanted
            .into_iter()
            .filter(|(s, _)| !known.contains_key(s))
            .collect();
        let mut stored = 0;
        for group in todo.chunks((cfg.batch * cfg.concurrency).max(1)) {
            let inputs: Vec<String> = group.iter().map(|(_, t)| t.to_string()).collect();
            let v = Box::pin(embedder.embed_lenient(&inputs)).await?;
            let pairs: Vec<_> = group
                .iter()
                .zip(v)
                .filter_map(|((s, _), e)| e.map(|e| (*s, e)))
                .collect();
            stored += pairs.len();
            store::save_pending(db, job, new.id, &pairs).await?;
        }
        Ok(stored)
    }

    /// Embeds the chunks of the indexed commit that still have no vector. Every error here is the embed job's own
    /// (the caller queues it again); it never touches the repository's state.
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
                "the embedding endpoint does not answer, or is not the active embedding model (corntchap kg-reembed switches)".into(),
            ));
        };
        let remote = self.remote(repo).await?;
        let Some((_, sha, snap)) = self
            .snapshot(repo, remote.as_ref(), &model.name, Some(indexed), None)
            .await?
        else {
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
        let mut refused = 0usize;
        for group in todo.chunks((cfg.batch * cfg.concurrency).max(1)) {
            let inputs: Vec<String> = group.iter().map(|(_, t)| t.to_string()).collect();
            match Box::pin(embedder.embed_lenient(&inputs)).await {
                Ok(v) => {
                    let mut shas: Vec<Vec<u8>> = Vec::new();
                    let mut vecs: Vec<String> = Vec::new();
                    for ((sha, _), e) in group.iter().zip(v) {
                        match e {
                            Some(e) => {
                                shas.push(sha.to_vec());
                                vecs.push(vec_text(&e));
                            }
                            // refused on its own by the endpoint: left without a vector, not retried for ever
                            None => refused += 1,
                        }
                    }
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
            Some(why) => Ok(Outcome::Later(why)),
            None => Ok(Outcome::Done(
                json!({"embedded": embedded, "chunks": chunks, "refused": refused}),
            )),
        }
    }
}

/// A repository whose commit could not be read for `kg-reembed`: skipped there (its rebuild embeds inline).
#[derive(Debug)]
pub struct Unreadable(pub String);

impl std::fmt::Display for Unreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unreadable {}

fn db_failure(e: anyhow::Error) -> Failure {
    Failure::new(Reason::Db, format!("{e:#}"))
}

fn model_error(e: anyhow::Error) -> crate::error::Error {
    crate::error::Error::Internal(format!("embedding model: {e:#}"))
}

/// Is the configured endpoint the active model? The name must be the same, and so must the dimension when
/// `KG_EMBED_DIMS` says one.
pub fn matches_active(cfg: &KgEmbed, active: &Model) -> bool {
    cfg.model == active.name && cfg.dims.is_none_or(|d| d == active.dims)
}

/// The startup check of `serve`, `kg-worker` and `kg-reembed`: the configured embedding model must be the active
/// one (or there must be no active model yet). Otherwise the operator is told what to run.
pub async fn check_model(state: &AppState) -> anyhow::Result<()> {
    let Some(cfg) = &state.config.kg.embed else {
        return Ok(());
    };
    if let Some(active) = models::active(&state.db).await?
        && !matches_active(cfg, &active)
    {
        anyhow::bail!(
            "KG_EMBED_MODEL {} (dims {}) is not the active embedding model {} (dims {}). Run `corntchap kg-reembed` to \
             switch the code graph and memories to the new model (the server keeps answering meanwhile), or set \
             KG_EMBED_MODEL/KG_EMBED_DIMS back to the active model.",
            cfg.model,
            cfg.dims
                .map(|d| d.to_string())
                .unwrap_or_else(|| "unset".into()),
            active.name,
            active.dims
        );
    }
    Ok(())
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

/// CPU-bound extraction on the blocking pool, bounded by `limit` (`parse_timeout`). When the limit passes the
/// `cancel` flag is raised: the extraction stops at its next file instead of running on, unseen, on the pool.
async fn run_blocking<T: Send + 'static>(
    limit: Duration,
    cancel: Arc<AtomicBool>,
    f: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> std::result::Result<T, Failure> {
    match tokio::time::timeout(limit, tokio::task::spawn_blocking(f)).await {
        Err(_) => {
            cancel.store(true, Ordering::Relaxed);
            Err(Failure::new(
                Reason::ParseTimeout,
                format!(
                    "extraction took longer than {} minutes (KG_INDEX_TIMEOUT_MIN)",
                    limit.as_secs() / 60
                ),
            ))
        }
        Ok(Err(e)) => Err(Failure::new(
            Reason::Fetch,
            format!("extraction crashed: {e}"),
        )),
        Ok(Ok(Err(e))) => {
            let msg = format!("{e:#}");
            let reason = if msg.contains("KG_MAX_FILES") {
                Reason::TooManyFiles
            } else if msg.contains("KG_MAX_UNPACKED_MB") {
                Reason::TooLarge
            } else if msg.contains("was cancelled") {
                Reason::ParseTimeout
            } else {
                Reason::Fetch
            };
            Err(Failure::new(reason, msg))
        }
        Ok(Ok(Ok(v))) => Ok(v),
    }
}

/// The repository is `failed` with the error, and every pot that has it hears (`kg.index_failed`, quiet for six
/// hours per reason).
async fn record_failure(
    tx: &mut sqlx::PgConnection,
    repo_id: Uuid,
    repo: &Repo,
    f: &Failure,
    attempts: i32,
) -> Result<()> {
    sqlx::query(
        "update kg_repos set state = 'failed', error = $2 where id = $1 and state <> 'orphaned'",
    )
    .bind(repo_id)
    .bind(f.json(attempts))
    .execute(&mut *tx)
    .await?;
    let text = format!(
        "Could not index {} ({}): {}",
        repo.label(),
        f.reason.as_str(),
        f.why
    );
    for (project, _) in crate::forge::events::pots_for(&mut *tx, &repo.norm_url).await? {
        restaurant::decide(
            &mut *tx,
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
    Ok(())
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
/// already has a queued job of that kind is dropped in its favour. A job whose lease lapsed `MAX_LAPSES` times
/// (its worker died or hung each time: a repository that kills its worker) is failed for good (`gave_up`) and the
/// repository is `failed`. Returns how many were re-queued.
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
    let lapsed: Vec<(i64, Uuid, String, i32, i32)> = sqlx::query_as(
        "select id, repo_id, kind, lapses, attempts from kg_jobs
          where state = 'running' and lease_until < now() order by id for update skip locked",
    )
    .fetch_all(&mut *tx)
    .await?;
    let mut requeued: Vec<Uuid> = Vec::new();
    for (id, repo_id, kind, lapses, attempts) in lapsed {
        if lapses + 1 >= MAX_LAPSES {
            let f = Failure::new(
                Reason::GaveUp,
                format!(
                    "gave up: the worker stopped answering {MAX_LAPSES} times while working on it (a very large or hostile repository?)"
                ),
            );
            sqlx::query(
                "update kg_jobs set state = 'failed', lapses = lapses + 1, finished_at = now(), lease_until = null, error = $2
                  where id = $1",
            )
            .bind(id)
            .bind(f.json(attempts))
            .execute(&mut *tx)
            .await?;
            let repo: Option<Repo> = sqlx::query_as(
                "select norm_url, branch, indexed_sha, state, full_name from kg_repos where id = $1",
            )
            .bind(repo_id)
            .fetch_optional(&mut *tx)
            .await?;
            if let (Some(repo), "index") = (repo, kind.as_str()) {
                record_failure(&mut tx, repo_id, &repo, &f, attempts).await?;
            }
            continue;
        }
        sqlx::query(
            "update kg_jobs set state = 'queued', worker = null, lease_until = null, run_after = now(),
                    lapses = lapses + 1, error = jsonb_build_object('why', 'worker lease lapsed')
              where id = $1",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
        requeued.push(repo_id);
    }
    let n = requeued.len() as u64;
    if !requeued.is_empty() {
        sqlx::query(
            "update kg_repos set state = case when indexed_sha is null then 'queued' else 'ready' end
              where id = any($1) and state = 'indexing'",
        )
        .bind(&requeued)
        .execute(&mut *tx)
        .await?;
        for r in &requeued {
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
/// forge and an index job when it moved. Covers missed webhooks and repositories the App does not see. Each run
/// takes the repositories polled longest ago (`polled_at`), 500 at most, so a large instance rotates through all
/// of them instead of re-reading the same first ones. A repository the indexer gave up on is looked at once a day.
/// Returns how many jobs were queued.
pub async fn poll_heads(state: &AppState) -> Result<usize> {
    let k = &state.config.kg;
    let due: Vec<(Uuid, String, String, Option<String>, Option<String>)> = sqlx::query_as(
        "select r.id, r.norm_url, r.url, r.branch, r.indexed_sha from kg_repos r
          where r.state in ('ready', 'failed')
            and (r.polled_at is null or r.polled_at < now() - make_interval(mins => $1::int))
            and (r.error->>'reason' is distinct from 'gave_up' or r.polled_at is null
                 or r.polled_at < now() - interval '1 day')
            and not exists (select 1 from kg_jobs j where j.repo_id = r.id and j.kind = 'index'
                              and (j.state in ('queued', 'running')
                                   or j.created_at > now() - make_interval(mins => $1::int)))
          order by r.polled_at nulls first, r.id limit 500",
    )
    .bind(k.poll_minutes as i32)
    .fetch_all(&state.db)
    .await?;
    let mut queued = 0;
    let mut seen: HashSet<String> = HashSet::new();
    for (id, norm, url, branch, indexed) in due {
        // rotate first: a repository that errors or is skipped still goes to the back of the line
        sqlx::query("update kg_repos set polled_at = now() where id = $1")
            .bind(id)
            .execute(&state.db)
            .await?;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(model: &str, dims: Option<i32>) -> KgEmbed {
        KgEmbed {
            url: "http://tei/v1".into(),
            model: model.into(),
            dims,
            api_key: None,
            batch: 8,
            concurrency: 2,
            max_chars: 4000,
            query_prefix: String::new(),
        }
    }

    #[test]
    fn only_the_active_model_may_write_vectors() {
        let active = Model {
            id: 1,
            name: "qwen".into(),
            dims: 1024,
        };
        assert!(matches_active(&cfg("qwen", Some(1024)), &active));
        // dims left to the endpoint: the name decides
        assert!(matches_active(&cfg("qwen", None), &active));
        assert!(!matches_active(&cfg("qwen", Some(768)), &active));
        assert!(!matches_active(&cfg("other", Some(1024)), &active));
    }
}
