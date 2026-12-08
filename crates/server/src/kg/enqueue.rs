//! Queuing index jobs and orphaning repositories no pot has any more.
//!
//! `kg_repos` is unique by `norm_url` and `kg_jobs` has at most one queued job per (repository, kind), so ten
//! pots adding one url index it once and a burst of pushes collapses to one job (the newest sha wins).

use sqlx::PgConnection;
use uuid::Uuid;

use super::fetch::split_norm_url;
use crate::error::Result;

/// Registers the repository (clearing an orphan mark: a re-add keeps the graph it had).
pub const UPSERT_REPO: &str =
    "insert into kg_repos (norm_url, url, provider, full_name) values ($1, $2, $3, $4)
     on conflict (norm_url) do update set
       state = case when kg_repos.state = 'orphaned'
                    then case when kg_repos.indexed_sha is null then 'queued' else 'ready' end
                    else kg_repos.state end,
       orphaned_at = null
     returning id, state, indexed_sha";

/// One queued job per (repository, kind): a second request moves the first (newest sha wins, a rebuild is
/// never lost, the earlier `run_after` wins). A `retry` never overwrites what a trigger asked for.
pub const UPSERT_JOB: &str = "insert into kg_jobs (repo_id, kind, sha, full_rebuild, reason, attempts, run_after, requested_by)
     values ($1, $2, $3, $4, $5, $6, now() + make_interval(secs => $7::float8), $8)
     on conflict (repo_id, kind) where state = 'queued' do update set
       sha = case when excluded.reason = 'retry' then kg_jobs.sha else excluded.sha end,
       reason = case when excluded.reason = 'retry' then kg_jobs.reason else excluded.reason end,
       full_rebuild = kg_jobs.full_rebuild or excluded.full_rebuild,
       run_after = least(kg_jobs.run_after, excluded.run_after),
       requested_by = coalesce(excluded.requested_by, kg_jobs.requested_by)
     returning id";

/// The repository's provider as far as the url says: only github.com is known without asking a connection.
pub fn provider_of(norm_url: &str) -> Option<&'static str> {
    match split_norm_url(norm_url) {
        Some((host, _)) if host == "github.com" => Some("github"),
        _ => None,
    }
}

/// What to queue.
#[derive(Clone, Debug)]
pub struct Request<'a> {
    pub norm_url: &'a str,
    pub url: &'a str,
    pub sha: Option<&'a str>,
    pub reason: &'a str,
    pub by: Option<Uuid>,
    pub full_rebuild: bool,
}

/// Upserts `kg_repos` and queues an `index` job (and `pg_notify('kg', repo_id)`), in the caller's transaction.
/// None when nothing needed queuing: the repository is already `ready` and was just added to a pot, or the
/// commit is the indexed one.
pub async fn enqueue(
    c: &mut PgConnection,
    norm_url: &str,
    url: &str,
    sha: Option<&str>,
    reason: &str,
    by: Option<Uuid>,
) -> Result<Option<i64>> {
    enqueue_request(
        c,
        &Request {
            norm_url,
            url,
            sha,
            reason,
            by,
            full_rebuild: false,
        },
    )
    .await
}

/// [`enqueue`] with every option (`reindex_repo`: a full rebuild).
pub async fn enqueue_request(c: &mut PgConnection, r: &Request<'_>) -> Result<Option<i64>> {
    let (provider, full_name) = (
        provider_of(r.norm_url),
        split_norm_url(r.norm_url).map(|(_, f)| f),
    );
    let (repo, state, indexed): (Uuid, String, Option<String>) = sqlx::query_as(UPSERT_REPO)
        .bind(r.norm_url)
        .bind(r.url)
        .bind(provider)
        .bind(full_name)
        .fetch_one(&mut *c)
        .await?;
    let added = matches!(r.reason, "repo_added" | "migration");
    if !r.full_rebuild
        && indexed.is_some()
        && ((added && state == "ready") || (r.sha.is_some() && r.sha == indexed.as_deref()))
    {
        return Ok(None);
    }
    let id = insert_job(
        c,
        repo,
        "index",
        r.sha,
        r.full_rebuild,
        r.reason,
        0,
        0.0,
        r.by,
    )
    .await?;
    Ok(Some(id))
}

/// The job upsert of [`UPSERT_JOB`] plus the notification.
#[allow(clippy::too_many_arguments)]
pub async fn insert_job(
    c: &mut PgConnection,
    repo: Uuid,
    kind: &str,
    sha: Option<&str>,
    full_rebuild: bool,
    reason: &str,
    attempts: i32,
    delay_secs: f64,
    by: Option<Uuid>,
) -> Result<i64> {
    let id: i64 = sqlx::query_scalar(UPSERT_JOB)
        .bind(repo)
        .bind(kind)
        .bind(sha)
        .bind(full_rebuild)
        .bind(reason)
        .bind(attempts)
        .bind(delay_secs)
        .bind(by)
        .fetch_one(&mut *c)
        .await?;
    sqlx::query("select pg_notify('kg', $1)")
        .bind(repo.to_string())
        .execute(&mut *c)
        .await?;
    Ok(id)
}

/// After a pot lost a repository: when no pot has its `norm_url` any more the graph is marked orphaned (the
/// leader deletes it after `KG_ORPHAN_DAYS`; a re-add clears the mark).
pub async fn orphan_if_unused(c: &mut PgConnection, norm_url: &str) -> Result<()> {
    sqlx::query(
        "update kg_repos set state = 'orphaned', orphaned_at = now()
          where norm_url = $1 and state <> 'orphaned'
            and not exists (select 1 from project_repos r where r.norm_url = $1)",
    )
    .bind(norm_url)
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// Deletes graphs orphaned for `days` days (cascading to every `kg_*` row). Returns how many.
pub async fn purge_orphans(db: &sqlx::PgPool, days: i64) -> Result<u64> {
    let n = sqlx::query(
        "delete from kg_repos where state = 'orphaned' and orphaned_at < now() - make_interval(days => $1::int)",
    )
    .bind(days as i32)
    .execute(db)
    .await?
    .rows_affected();
    Ok(n)
}

/// Finished jobs are kept 30 days (their history lives here).
pub async fn retain_jobs(db: &sqlx::PgPool) -> Result<u64> {
    let n = sqlx::query(
        "delete from kg_jobs where state in ('done', 'failed', 'skipped') and finished_at < now() - interval '30 days'",
    )
    .execute(db)
    .await?
    .rows_affected();
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_queued_job_per_repo_and_kind() {
        // the conflict target is the partial unique index of migration 0044
        assert!(UPSERT_JOB.contains("on conflict (repo_id, kind) where state = 'queued'"));
        // newest sha wins, except for a retry
        assert!(
            UPSERT_JOB
                .contains("when excluded.reason = 'retry' then kg_jobs.sha else excluded.sha")
        );
        // a rebuild asked for is not lost to a later push
        assert!(UPSERT_JOB.contains("kg_jobs.full_rebuild or excluded.full_rebuild"));
        assert!(UPSERT_JOB.contains("least(kg_jobs.run_after, excluded.run_after)"));
    }

    #[test]
    fn a_re_add_clears_the_orphan_mark() {
        assert!(UPSERT_REPO.contains("on conflict (norm_url)"));
        assert!(UPSERT_REPO.contains("orphaned_at = null"));
        assert!(UPSERT_REPO.contains("indexed_sha is null then 'queued' else 'ready'"));
    }

    #[test]
    fn provider_is_known_for_github_only() {
        assert_eq!(provider_of("github.com/acme/api"), Some("github"));
        assert_eq!(provider_of("gitlab.example/acme/api"), None);
        assert_eq!(provider_of("nonsense"), None);
    }
}
