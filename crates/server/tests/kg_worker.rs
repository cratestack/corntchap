//! The code-graph worker and its triggers (docs/plans/knowledge-graph.md, chunk C5): one graph per repository
//! however many pots add it, pushes and polls, the `KG_LOCAL_REPOS` fixture indexed end to end with the mock
//! embedder, an embedding endpoint that is down, failures as restaurant decisions, lapsed leases and orphans.
//!
//! These tests need pgvector in the test database (migration 0044), like every server test.
mod common;
use std::path::PathBuf;

use common::TestApp;
use corntchap::{
    admin,
    forge::{events, github},
    kg::{enqueue, worker::Worker},
    state::KgEmbed,
};
use kg::embed::mock::MockEmbed;
use serde_json::{Value, json};
use uuid::Uuid;

const FIXTURE_URL: &str = "https://github.com/acme/fixture.git";
const FIXTURE_NORM: &str = "github.com/acme/fixture";

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../kg/tests/fixtures/repo")
}

async fn tool(app: &TestApp, tok: &str, name: &str, args: Value) -> Value {
    let r = app.mcp(tok, name, args.clone()).await;
    assert_ne!(r["isError"], true, "{name}({args}): {r}");
    TestApp::payload(&r)
}

struct World {
    app: TestApp,
    alice: String,
}

/// octo (admin), alice (owner of team acme and its pots PAY and SHOP). The fixture checkout stands in for
/// github.com/acme/fixture.
async fn world_with(tweak: impl FnOnce(&mut corntchap::state::Config)) -> World {
    let app = common::start_with(false, |c| {
        c.kg.local_repos
            .insert(FIXTURE_NORM.to_string(), fixture_dir());
        tweak(c);
    })
    .await;
    let (_, tok) = admin::init_admin(&app.state.db, Some("octo"))
        .await
        .unwrap();
    let root = tok.unwrap();
    app.add_user("alice").await;
    app.set_role("alice", "orchestrator").await;
    let alice = admin::operator_token(&app.state.db, "alice", None)
        .await
        .unwrap();
    tool(&app, &root, "create_team", json!({"name": "acme"})).await;
    tool(
        &app,
        &root,
        "add_team_member",
        json!({"team": "acme", "principal": "alice", "role": "owner"}),
    )
    .await;
    for (key, name) in [("PAY", "Payments"), ("SHOP", "Shop")] {
        tool(
            &app,
            &alice,
            "create_project",
            json!({"team": "acme", "key": key, "name": name}),
        )
        .await;
    }
    World { app, alice }
}

async fn world() -> World {
    world_with(|_| {}).await
}

impl World {
    fn db(&self) -> &sqlx::PgPool {
        &self.app.state.db
    }

    async fn add(&self, pot: &str, url: &str) {
        tool(
            &self.app,
            &self.alice,
            "add_repo",
            json!({"project": pot, "url": url}),
        )
        .await;
    }

    async fn remove(&self, pot: &str, name: &str) {
        tool(
            &self.app,
            &self.alice,
            "remove_repo",
            json!({"project": pot, "name": name}),
        )
        .await;
    }

    async fn count(&self, sql: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string()))
            .fetch_one(self.db())
            .await
            .unwrap()
    }

    async fn repo_state(&self, norm: &str) -> (String, Option<String>, Value) {
        sqlx::query_as("select state, indexed_sha, stats from kg_repos where norm_url = $1")
            .bind(norm)
            .fetch_one(self.db())
            .await
            .unwrap()
    }

    fn worker(&self, embed: Option<KgEmbed>) -> Worker {
        Worker::with_embed(self.app.state.clone(), embed)
    }

    /// A push to `branch` of the fixture's forge repository, as GitHub delivers it.
    async fn push(&self, branch: &str, sha: &str) -> (String, String) {
        let v = json!({"ref": format!("refs/heads/{branch}"), "after": sha,
            "repository": {"full_name": "Acme/Fixture", "html_url": "https://github.com/Acme/Fixture",
                           "clone_url": "https://github.com/Acme/Fixture.git"}});
        let evs = github::parse_event("push", &v);
        assert_eq!(evs.len(), 1);
        let a = events::process(self.db(), Uuid::new_v4(), &evs)
            .await
            .unwrap();
        (a.status.to_string(), a.detail)
    }

    /// Restaurant events of one kind in a pot: (decision, reason, text).
    async fn decisions(&self, pot: &str, decision: &str) -> Vec<(String, String, String)> {
        sqlx::query_as(
            "select e.payload->>'decision', e.payload->>'reason', e.payload->>'text'
               from events e join projects p on p.id = e.project_id
              where p.key = $1 and e.kind = 'restaurant.decided' and e.payload->>'decision' = $2 order by e.seq",
        )
        .bind(pot)
        .bind(decision)
        .fetch_all(self.db())
        .await
        .unwrap()
    }
}

fn embed_at(url: &str) -> KgEmbed {
    KgEmbed {
        url: url.to_string(),
        model: "mock-embed".into(),
        dims: Some(kg::embed::mock::DIMS as i32),
        api_key: None,
        batch: 8,
        concurrency: 2,
        max_chars: 4000,
        query_prefix: String::new(),
    }
}

/// An address nothing listens on: an embedding endpoint that is down.
async fn dead_endpoint() -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", l.local_addr().unwrap());
    drop(l);
    url
}

#[tokio::test]
async fn two_pots_adding_one_url_make_one_job() {
    let w = world().await;
    w.add("PAY", FIXTURE_URL).await;
    // another spelling of the same repository, from another pot
    w.add("SHOP", "git@github.com:Acme/Fixture").await;
    assert_eq!(w.count("select count(*) from kg_repos").await, 1);
    assert_eq!(w.count("select count(*) from kg_jobs").await, 1);
    let (kind, reason, state): (String, String, String) =
        sqlx::query_as("select kind, reason, state from kg_jobs")
            .fetch_one(w.db())
            .await
            .unwrap();
    assert_eq!(
        (kind.as_str(), reason.as_str(), state.as_str()),
        ("index", "repo_added", "queued")
    );
    let (norm, provider, full): (String, Option<String>, Option<String>) =
        sqlx::query_as("select norm_url, provider, full_name from kg_repos")
            .fetch_one(w.db())
            .await
            .unwrap();
    assert_eq!(norm, FIXTURE_NORM);
    assert_eq!(provider.as_deref(), Some("github"));
    assert_eq!(full.as_deref(), Some("acme/fixture"));
    common::assert_no_anonymous_events(w.db()).await;
}

#[tokio::test]
async fn a_push_to_the_graphs_branch_enqueues_and_other_branches_are_ignored() {
    let w = world().await;
    // nobody follows this repository yet: a push is ignored
    let (status, _) = w.push("main", "aaa").await;
    assert_eq!(status, "ignored");
    assert_eq!(w.count("select count(*) from kg_jobs").await, 0);

    w.add("PAY", FIXTURE_URL).await;
    w.worker(None).drain().await.unwrap();
    // the forge's default branch, as the worker reads it from the forge
    sqlx::query("update kg_repos set branch = 'main'")
        .execute(w.db())
        .await
        .unwrap();
    assert_eq!(
        w.count("select count(*) from kg_jobs where state = 'queued'")
            .await,
        0
    );

    let (status, detail) = w.push("main", "bbb").await;
    assert_eq!(status, "ok", "{detail}");
    let (n, sha, reason): (i64, Option<String>, String) = sqlx::query_as(
        "select count(*), max(sha), max(reason) from kg_jobs where state = 'queued'",
    )
    .fetch_one(w.db())
    .await
    .unwrap();
    assert_eq!(
        (n, sha.as_deref(), reason.as_str()),
        (1, Some("bbb"), "push")
    );

    // a burst collapses into one job; the newest sha wins
    w.push("main", "ccc").await;
    let (n, sha): (i64, Option<String>) =
        sqlx::query_as("select count(*), max(sha) from kg_jobs where state = 'queued'")
            .fetch_one(w.db())
            .await
            .unwrap();
    assert_eq!((n, sha.as_deref()), (1, Some("ccc")));

    // another branch does nothing
    let (status, _) = w.push("feature", "ddd").await;
    assert_eq!(status, "ignored");
    assert_eq!(
        w.count("select count(*) from kg_jobs where state = 'queued' and sha = 'ddd'")
            .await,
        0
    );
    common::assert_no_anonymous_events(w.db()).await;
}

#[tokio::test]
async fn the_indexed_sha_is_skipped() {
    let w = world().await;
    w.add("PAY", FIXTURE_URL).await;
    w.worker(None).drain().await.unwrap();
    let (state, indexed, _) = w.repo_state(FIXTURE_NORM).await;
    assert_eq!(state, "ready");
    let indexed = indexed.expect("indexed");
    sqlx::query("update kg_repos set branch = 'main'")
        .execute(w.db())
        .await
        .unwrap();

    // a push of the commit that is indexed queues nothing
    let (status, _) = w.push("main", &indexed).await;
    assert_eq!(status, "ignored");
    assert_eq!(
        w.count("select count(*) from kg_jobs where state = 'queued'")
            .await,
        0
    );

    // a job that names the indexed sha anyway (queued before the index finished) is skipped by the worker
    sqlx::query("insert into kg_jobs (repo_id, sha, reason) select id, $1, 'poll' from kg_repos")
        .bind(&indexed)
        .execute(w.db())
        .await
        .unwrap();
    assert_eq!(w.worker(None).drain().await.unwrap(), 1);
    let (state, stats): (String, Option<Value>) =
        sqlx::query_as("select state, stats from kg_jobs order by id desc limit 1")
            .fetch_one(w.db())
            .await
            .unwrap();
    assert_eq!(state, "skipped");
    assert!(
        stats.unwrap()["skipped"]
            .as_str()
            .unwrap()
            .contains("already indexed")
    );
    // and a repository that is `ready` gets no job when another pot adds it
    w.add("SHOP", FIXTURE_URL).await;
    assert_eq!(
        w.count("select count(*) from kg_jobs where state = 'queued'")
            .await,
        0
    );
    assert_eq!(w.repo_state(FIXTURE_NORM).await.0, "ready");
}

#[tokio::test]
async fn the_fixture_is_indexed_end_to_end_with_the_mock_embedder() {
    let w = world().await;
    let mock = MockEmbed::start().await;
    w.add("PAY", FIXTURE_URL).await;
    w.add("SHOP", FIXTURE_URL).await;
    let worker = w.worker(Some(embed_at(&mock.base_url)));
    assert_eq!(worker.drain().await.unwrap(), 1, "one job for two pots");

    let (state, indexed, stats) = w.repo_state(FIXTURE_NORM).await;
    assert_eq!(state, "ready");
    assert!(indexed.as_deref().unwrap().starts_with("local-"));
    let (files, chunks, embedded) = (
        stats["files"].as_i64().unwrap(),
        stats["chunks"].as_i64().unwrap(),
        stats["embedded"].as_i64().unwrap(),
    );
    assert!(files >= 8, "{stats}");
    assert!(chunks > 0 && embedded == chunks, "{stats}");
    assert!(stats["symbols"].as_i64().unwrap() > 0);
    assert!(w.count("select count(*) from kg_edges").await > 0);
    assert_eq!(
        w.count(
            "select count(*) from kg_chunks where embedding is not null and model_id is not null"
        )
        .await,
        chunks
    );
    assert_eq!(
        w.count("select count(*) from kg_models where active").await,
        1
    );
    // identical chunk texts are embedded once
    let sent: usize = mock.requests().iter().map(|r| r.inputs.len()).sum();
    assert!(
        sent > 0 && sent as i64 <= chunks,
        "{sent} inputs for {chunks} chunks"
    );
    // no embed job when every chunk has a vector, nothing left queued, the branch is recorded
    assert_eq!(
        w.count("select count(*) from kg_jobs where state in ('queued', 'running')")
            .await,
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, Option<String>>("select branch from kg_repos")
            .fetch_one(w.db())
            .await
            .unwrap()
            .as_deref(),
        Some("local")
    );

    // `kg.indexed` once per pot, from the restaurant
    let told: Vec<(String, String, Value)> = sqlx::query_as(
        "select p.key, a.name, e.payload from events e
           join projects p on p.id = e.project_id join principals a on a.id = e.actor_id
          where e.kind = 'kg.indexed' order by p.key",
    )
    .fetch_all(w.db())
    .await
    .unwrap();
    assert_eq!(told.len(), 2, "{told:?}");
    assert_eq!(told[0].0, "PAY");
    assert_eq!(told[1].0, "SHOP");
    assert!(told.iter().all(|t| t.1 == "restaurant"));
    assert_eq!(told[0].2["repo"], FIXTURE_NORM);
    assert_eq!(told[0].2["files"], files);

    // the same commit again: skipped, and a routine update tells nobody
    let mut c = w.db().acquire().await.unwrap();
    enqueue::enqueue(&mut c, FIXTURE_NORM, FIXTURE_URL, None, "manual", None)
        .await
        .unwrap();
    drop(c);
    assert_eq!(worker.drain().await.unwrap(), 1);
    assert_eq!(
        w.count("select count(*) from kg_jobs where state = 'skipped'")
            .await,
        1
    );
    assert_eq!(
        w.count("select count(*) from events where kind = 'kg.indexed'")
            .await,
        2
    );

    // a full rebuild rewrites everything but reuses every vector (the mock sees no new input)
    let before: usize = mock.requests().iter().map(|r| r.inputs.len()).sum();
    let mut c = w.db().acquire().await.unwrap();
    enqueue::enqueue_request(
        &mut c,
        &enqueue::Request {
            norm_url: FIXTURE_NORM,
            url: FIXTURE_URL,
            sha: None,
            reason: "manual",
            by: None,
            full_rebuild: true,
        },
    )
    .await
    .unwrap();
    drop(c);
    assert_eq!(worker.drain().await.unwrap(), 1);
    let (_, _, stats) = w.repo_state(FIXTURE_NORM).await;
    assert_eq!(stats["embedded"], stats["chunks"]);
    let after: usize = mock.requests().iter().map(|r| r.inputs.len()).sum();
    assert_eq!(before, after, "vectors are reused by embed_sha");
    common::assert_no_anonymous_events(w.db()).await;
}

#[tokio::test]
async fn an_embedding_endpoint_that_is_down_leaves_the_index_ready_without_vectors() {
    let w = world().await;
    w.add("PAY", FIXTURE_URL).await;
    let down = w.worker(Some(embed_at(&dead_endpoint().await)));
    assert_eq!(down.drain().await.unwrap(), 1);

    let (state, indexed, stats) = w.repo_state(FIXTURE_NORM).await;
    assert_eq!(state, "ready", "the snapshot is not failed by the endpoint");
    assert!(indexed.is_some());
    let (chunks, embedded) = (
        stats["chunks"].as_i64().unwrap(),
        stats["embedded"].as_i64().unwrap(),
    );
    assert!(chunks > 0 && embedded < chunks, "{stats}");
    // an embed job waits, with a backoff
    let (state, wait): (String, f64) = sqlx::query_as(
        "select state, extract(epoch from run_after - now())::float8 from kg_jobs where kind = 'embed'",
    )
    .fetch_one(w.db())
    .await
    .unwrap();
    assert_eq!(state, "queued");
    assert!(wait > 30.0, "retried later, not at once ({wait}s)");
    assert_eq!(down.drain().await.unwrap(), 0, "not due yet");
    // no failure decision: search keeps its text and name lanes
    assert!(w.decisions("PAY", "kg.index_failed").await.is_empty());

    // the endpoint comes back and the job is due: the vectors are filled in
    let mock = MockEmbed::start().await;
    sqlx::query("update kg_jobs set run_after = now() where kind = 'embed'")
        .execute(w.db())
        .await
        .unwrap();
    let up = w.worker(Some(embed_at(&mock.base_url)));
    assert_eq!(up.drain().await.unwrap(), 1);
    let (_, _, stats) = w.repo_state(FIXTURE_NORM).await;
    assert_eq!(stats["embedded"], stats["chunks"], "{stats}");
    assert_eq!(
        w.count("select count(*) from kg_chunks where embedding is null")
            .await,
        0
    );
    assert_eq!(
        w.count("select count(*) from kg_jobs where kind = 'embed' and state = 'done'")
            .await,
        1
    );
    common::assert_no_anonymous_events(w.db()).await;
}

#[tokio::test]
async fn a_failure_is_a_decision_in_every_pot_and_stays_quiet() {
    let w = world().await;
    // a host corntchap cannot read
    let url = "https://git.example.test/acme/api.git";
    w.add("PAY", url).await;
    w.add("SHOP", url).await;
    assert_eq!(w.worker(None).drain().await.unwrap(), 1);

    let norm = "git.example.test/acme/api";
    let (state, _, _) = w.repo_state(norm).await;
    assert_eq!(state, "failed");
    let err: Value = sqlx::query_scalar("select error from kg_repos where norm_url = $1")
        .bind(norm)
        .fetch_one(w.db())
        .await
        .unwrap();
    assert_eq!(err["reason"], "unsupported_host");
    assert_eq!(err["attempts"], 1);
    assert!(err["why"].as_str().unwrap().contains("git.example.test"));

    for pot in ["PAY", "SHOP"] {
        let d = w.decisions(pot, "kg.index_failed").await;
        assert_eq!(d.len(), 1, "{pot}: {d:?}");
        assert_eq!(d[0].1, "unsupported_host");
        assert!(d[0].2.contains("acme/api"), "{}", d[0].2);
    }
    // by the restaurant
    let actors: Vec<String> = sqlx::query_scalar(
        "select a.name from events e join principals a on a.id = e.actor_id where e.kind = 'restaurant.decided'",
    )
    .fetch_all(w.db())
    .await
    .unwrap();
    assert_eq!(actors, vec!["restaurant"; 2]);
    // nothing else can help: no retry is queued, a trigger (push, poll, reindex) has to
    assert_eq!(
        w.count("select count(*) from kg_jobs where state = 'queued'")
            .await,
        0
    );

    // the next trigger fails the same way: within the quiet window only the counter moves
    let mut c = w.db().acquire().await.unwrap();
    enqueue::enqueue(&mut c, norm, url, Some("abc"), "manual", None)
        .await
        .unwrap();
    drop(c);
    assert_eq!(w.worker(None).drain().await.unwrap(), 1);
    for pot in ["PAY", "SHOP"] {
        assert_eq!(
            w.decisions(pot, "kg.index_failed").await.len(),
            1,
            "{pot} is quiet"
        );
    }
    let suppressed: i64 = w
        .count("select coalesce(sum(suppressed), 0)::bigint from restaurant_quiet where key like 'kg.index_failed:%'")
        .await;
    assert_eq!(suppressed, 2, "one per pot");
    common::assert_no_anonymous_events(w.db()).await;
}

#[tokio::test]
async fn a_failure_that_can_heal_retries_with_backoff() {
    // the fixture has more files than this allows
    let w = world_with(|c| c.kg.max_files = 2).await;
    w.add("PAY", FIXTURE_URL).await;
    assert_eq!(w.worker(None).drain().await.unwrap(), 1);
    let err: Value = sqlx::query_scalar("select error from kg_repos")
        .fetch_one(w.db())
        .await
        .unwrap();
    assert_eq!(err["reason"], "too_many_files");
    let d = w.decisions("PAY", "kg.index_failed").await;
    assert_eq!(d.len(), 1);
    assert_eq!(d[0].1, "too_many_files");
    // a retry is queued, one minute out, keeping the attempts
    let (attempts, reason, wait): (i32, String, f64) = sqlx::query_as(
        "select attempts, reason, extract(epoch from run_after - now())::float8 from kg_jobs where state = 'queued'",
    )
    .fetch_one(w.db())
    .await
    .unwrap();
    assert_eq!((attempts, reason.as_str()), (1, "retry"));
    assert!((30.0..=61.0).contains(&wait), "{wait}");
    assert_eq!(w.worker(None).drain().await.unwrap(), 0, "not due yet");
}

#[tokio::test]
async fn a_lapsed_worker_lease_is_requeued() {
    let w = world().await;
    w.add("PAY", FIXTURE_URL).await;
    // a worker claimed the job and died
    sqlx::query(
        "update kg_jobs set state = 'running', worker = 'dead-1', attempts = 2, lease_until = now() - interval '1 minute'",
    )
    .execute(w.db())
    .await
    .unwrap();
    sqlx::query("update kg_repos set state = 'indexing'")
        .execute(w.db())
        .await
        .unwrap();
    assert_eq!(
        w.worker(None).drain().await.unwrap(),
        0,
        "a running job is not claimed"
    );

    // a live lease is left alone
    sqlx::query("update kg_jobs set lease_until = now() + interval '1 minute'")
        .execute(w.db())
        .await
        .unwrap();
    assert_eq!(corntchap::kg::worker::reap_leases(w.db()).await.unwrap(), 0);
    sqlx::query("update kg_jobs set lease_until = now() - interval '1 minute'")
        .execute(w.db())
        .await
        .unwrap();
    assert_eq!(corntchap::kg::worker::reap_leases(w.db()).await.unwrap(), 1);
    let (state, worker, attempts, lease): (
        String,
        Option<String>,
        i32,
        Option<chrono::DateTime<chrono::Utc>>,
    ) = sqlx::query_as("select state, worker, attempts, lease_until from kg_jobs")
        .fetch_one(w.db())
        .await
        .unwrap();
    assert_eq!(
        (state.as_str(), worker, attempts, lease),
        ("queued", None, 2, None)
    );
    assert_eq!(w.repo_state(FIXTURE_NORM).await.0, "queued");

    // another worker finishes it
    assert_eq!(w.worker(None).drain().await.unwrap(), 1);
    assert_eq!(w.repo_state(FIXTURE_NORM).await.0, "ready");
    let attempts: i32 = sqlx::query_scalar("select attempts from kg_jobs where state = 'done'")
        .fetch_one(w.db())
        .await
        .unwrap();
    assert_eq!(attempts, 3, "the lapsed attempt counts");

    // a lapsed job whose repository already has a newer queued job of that kind gives way to it
    sqlx::query(
        "insert into kg_jobs (repo_id, kind, state, worker, lease_until, reason)
         select id, 'index', 'running', 'dead-2', now() - interval '1 minute', 'push' from kg_repos",
    )
    .execute(w.db())
    .await
    .unwrap();
    sqlx::query(
        "insert into kg_jobs (repo_id, reason, sha) select id, 'push', 'zzz' from kg_repos",
    )
    .execute(w.db())
    .await
    .unwrap();
    assert_eq!(corntchap::kg::worker::reap_leases(w.db()).await.unwrap(), 0);
    assert_eq!(
        w.count("select count(*) from kg_jobs where state = 'queued'")
            .await,
        1
    );
    assert_eq!(
        w.count("select count(*) from kg_jobs where state = 'running'")
            .await,
        0
    );
}

#[tokio::test]
async fn a_repository_no_pot_has_is_orphaned_and_a_re_add_clears_it() {
    let w = world().await;
    w.add("PAY", FIXTURE_URL).await;
    w.add("SHOP", FIXTURE_URL).await;
    w.worker(None).drain().await.unwrap();
    assert_eq!(w.repo_state(FIXTURE_NORM).await.0, "ready");

    // one pot still has it
    w.remove("PAY", "fixture").await;
    assert_eq!(w.repo_state(FIXTURE_NORM).await.0, "ready");
    // the last one lets go
    w.remove("SHOP", "fixture").await;
    let (state, orphaned): (String, Option<chrono::DateTime<chrono::Utc>>) =
        sqlx::query_as("select state, orphaned_at from kg_repos")
            .fetch_one(w.db())
            .await
            .unwrap();
    assert_eq!(state, "orphaned");
    assert!(orphaned.is_some());

    // a young orphan is kept, and a job queued for it is not run
    assert_eq!(enqueue::purge_orphans(w.db(), 7).await.unwrap(), 0);
    assert_eq!(w.count("select count(*) from kg_repos").await, 1);

    // adding it again clears the mark; the graph it had is still there, so no job
    w.add("PAY", FIXTURE_URL).await;
    let (state, orphaned, indexed): (
        String,
        Option<chrono::DateTime<chrono::Utc>>,
        Option<String>,
    ) = sqlx::query_as("select state, orphaned_at, indexed_sha from kg_repos")
        .fetch_one(w.db())
        .await
        .unwrap();
    assert_eq!(
        (state.as_str(), orphaned.is_none(), indexed.is_some()),
        ("ready", true, true)
    );
    assert_eq!(
        w.count("select count(*) from kg_jobs where state = 'queued'")
            .await,
        0
    );

    // orphaned for good: the purge deletes the graph and every row under it
    w.remove("PAY", "fixture").await;
    assert!(w.count("select count(*) from kg_files").await > 0);
    sqlx::query("update kg_repos set orphaned_at = now() - interval '8 days'")
        .execute(w.db())
        .await
        .unwrap();
    assert_eq!(enqueue::purge_orphans(w.db(), 7).await.unwrap(), 1);
    for t in [
        "kg_repos",
        "kg_files",
        "kg_nodes",
        "kg_chunks",
        "kg_edges",
        "kg_modules",
    ] {
        assert_eq!(
            w.count(&format!("select count(*) from {t}")).await,
            0,
            "{t}"
        );
    }
    common::assert_no_anonymous_events(w.db()).await;
}

#[tokio::test]
async fn orphaned_repositories_do_not_run_and_finished_jobs_expire() {
    let w = world().await;
    w.add("PAY", FIXTURE_URL).await;
    w.remove("PAY", "fixture").await;
    // the queued job of an orphan is skipped, not run
    assert_eq!(w.worker(None).drain().await.unwrap(), 1);
    assert_eq!(
        w.count("select count(*) from kg_jobs where state = 'skipped'")
            .await,
        1
    );
    assert_eq!(w.count("select count(*) from kg_files").await, 0);

    // finished jobs go after 30 days, newer ones stay
    sqlx::query("update kg_jobs set finished_at = now() - interval '31 days'")
        .execute(w.db())
        .await
        .unwrap();
    sqlx::query(
        "insert into kg_jobs (repo_id, reason, state, finished_at) select id, 'poll', 'done', now() - interval '1 day' from kg_repos",
    )
    .execute(w.db())
    .await
    .unwrap();
    assert_eq!(enqueue::retain_jobs(w.db()).await.unwrap(), 1);
    assert_eq!(w.count("select count(*) from kg_jobs").await, 1);
}
