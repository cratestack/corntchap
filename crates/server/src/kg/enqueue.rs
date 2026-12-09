//! Queuing index jobs and orphaning repositories no pot has any more.
//!
//! `kg_repos` is unique by `norm_url` and `kg_jobs` has at most one queued job per (repository, kind), so ten
//! pots adding one url index it once and a burst of pushes collapses to one job (the newest sha wins).

use sqlx::PgConnection;
use uuid::Uuid;

use super::fetch::split_norm_url;
use crate::error::Result;

/// Registers the repository. Never updates an existing row (a webhook or `add_repo` must not wait for a running
/// apply, or for whoever else holds the row): an existing repository is read ([`SELECT_REPO`]) and an orphan
/// cleared by [`UNORPHAN_REPO`], which skips a row somebody else has locked.
pub const INSERT_REPO: &str =
    "insert into kg_repos (norm_url, url, provider, full_name) values ($1, $2, $3, $4)
     on conflict (norm_url) do nothing
     returning id, state, indexed_sha";

pub const SELECT_REPO: &str = "select id, state, indexed_sha from kg_repos where norm_url = $1";

/// A re-add keeps the graph it had. `skip locked`: the only holders of an orphan's row are the purge (about to
/// delete it) and another re-add; a skipped row is tried again, and once the purge is done it is inserted fresh.
pub const UNORPHAN_REPO: &str = "update kg_repos set
       state = case when indexed_sha is null then 'queued' else 'ready' end, orphaned_at = null
     where id = (select id from kg_repos where norm_url = $1 and state = 'orphaned' for update skip locked)
     returning id, state, indexed_sha";

/// Rounds a re-add waits for a locked orphan before giving up (50 ms apart).
const UNORPHAN_TRIES: usize = 40;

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
    /// The team of the pot that is adding the repository: it may read the graph when this call creates it (or
    /// brings it back from an orphan). None: no pot is adding it (a push, a poll, a reindex).
    pub team: Option<Uuid>,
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
            team: None,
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
    lock_url(c, r.norm_url).await?;
    let (repo, state, indexed, fresh) = upsert_repo(c, r, provider, full_name).await?;
    if fresh && let Some(team) = r.team {
        // The first pot's team: the add that caused the fetch. Later teams get no row (see `kg::access`).
        sqlx::query("delete from kg_repo_teams where repo_id = $1")
            .bind(repo)
            .execute(&mut *c)
            .await?;
        sqlx::query(
            "insert into kg_repo_teams (repo_id, team_id) values ($1, $2) on conflict do nothing",
        )
        .bind(repo)
        .bind(team)
        .execute(&mut *c)
        .await?;
    }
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

/// Serializes adding and orphaning one repository url (held to the end of the transaction): a pot that leaves and a
/// pot that arrives cannot both decide on a stale view of "does any pot have it". Not the lock of an apply.
async fn lock_url(c: &mut PgConnection, norm_url: &str) -> Result<()> {
    sqlx::query("select pg_advisory_xact_lock(hashtextextended('kg:url:' || $1, 0))")
        .bind(norm_url)
        .execute(c)
        .await?;
    Ok(())
}

/// Finds or creates the repository without waiting for a busy row: (id, state, indexed sha, whether this call
/// created it or brought it back from an orphan, so the adding pot's team owns the graph).
async fn upsert_repo(
    c: &mut PgConnection,
    r: &Request<'_>,
    provider: Option<&str>,
    full_name: Option<String>,
) -> Result<(Uuid, String, Option<String>, bool)> {
    let made: Option<(Uuid, String, Option<String>)> = sqlx::query_as(INSERT_REPO)
        .bind(r.norm_url)
        .bind(r.url)
        .bind(provider)
        .bind(&full_name)
        .fetch_optional(&mut *c)
        .await?;
    if let Some((id, state, indexed)) = made {
        return Ok((id, state, indexed, true));
    }
    for _ in 0..UNORPHAN_TRIES {
        let row: Option<(Uuid, String, Option<String>)> = sqlx::query_as(SELECT_REPO)
            .bind(r.norm_url)
            .fetch_optional(&mut *c)
            .await?;
        let Some((id, state, indexed)) = row else {
            // purged between the insert and the read: create it again
            let made: Option<(Uuid, String, Option<String>)> = sqlx::query_as(INSERT_REPO)
                .bind(r.norm_url)
                .bind(r.url)
                .bind(provider)
                .bind(&full_name)
                .fetch_optional(&mut *c)
                .await?;
            match made {
                Some((id, state, indexed)) => return Ok((id, state, indexed, true)),
                None => continue,
            }
        };
        if state != "orphaned" {
            return Ok((id, state, indexed, false));
        }
        let back: Option<(Uuid, String, Option<String>)> = sqlx::query_as(UNORPHAN_REPO)
            .bind(r.norm_url)
            .fetch_optional(&mut *c)
            .await?;
        if let Some((id, state, indexed)) = back {
            return Ok((id, state, indexed, true));
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    Err(crate::error::Error::Conflict(format!(
        "the code graph of {} is being removed; try again in a moment",
        r.norm_url
    )))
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
    lock_url(c, norm_url).await?;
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

/// The purge: orphans older than `$1` days that no pot has, skipping rows somebody holds. The "no pot has it" check
/// is made again here, at delete time, in the statement itself.
pub const PURGE_SQL: &str = "delete from kg_repos where id in (
           select k.id from kg_repos k
            where k.state = 'orphaned' and k.orphaned_at < now() - make_interval(days => $1::int)
              and not exists (select 1 from project_repos r where r.norm_url = k.norm_url)
              for update skip locked)
         and state = 'orphaned'
         and not exists (select 1 from project_repos r where r.norm_url = kg_repos.norm_url)";

/// Deletes graphs orphaned for `days` days (cascading to every `kg_*` row). Returns how many.
pub async fn purge_orphans(db: &sqlx::PgPool, days: i64) -> Result<u64> {
    let n = sqlx::query(PURGE_SQL)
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
    fn a_re_add_never_waits_for_a_busy_row() {
        // existing rows are read, not updated; only an orphan is updated, skipping a row somebody holds
        assert!(INSERT_REPO.contains("on conflict (norm_url) do nothing"));
        assert!(!INSERT_REPO.contains("do update"));
        assert!(UNORPHAN_REPO.contains("for update skip locked"));
        assert!(UNORPHAN_REPO.contains("orphaned_at = null"));
        assert!(UNORPHAN_REPO.contains("indexed_sha is null then 'queued' else 'ready'"));
    }

    #[test]
    fn the_purge_rechecks_that_no_pot_has_the_repository() {
        assert!(PURGE_SQL.contains(
            "not exists (select 1 from project_repos r where r.norm_url = kg_repos.norm_url)"
        ));
        assert!(PURGE_SQL.contains("for update skip locked"));
    }

    #[test]
    fn provider_is_known_for_github_only() {
        assert_eq!(provider_of("github.com/acme/api"), Some("github"));
        assert_eq!(provider_of("gitlab.example/acme/api"), None);
        assert_eq!(provider_of("nonsense"), None);
    }
}
