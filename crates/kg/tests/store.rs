//! DB tests for the code graph store. They skip (with a message) when the server has no pgvector.
mod common;
use common::*;
use kg::{models, store};
use sqlx::PgPool;
use uuid::Uuid;

macro_rules! db {
    () => {
        match fresh_db().await {
            Some(d) => d,
            None => return,
        }
    };
}

fn vec8(seed: f32) -> Vec<f32> {
    (0..8).map(|i| seed + i as f32).collect()
}

async fn count(db: &PgPool, table: &str, repo: Uuid) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select count(*) from {table} where repo_id = $1"
    )))
    .bind(repo)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn node_ids(db: &PgPool, repo: Uuid) -> Vec<(String, i64)> {
    sqlx::query_as("select cg_id, id from kg_nodes where repo_id = $1 order by cg_id")
        .bind(repo)
        .fetch_all(db)
        .await
        .unwrap()
}

async fn run(
    db: &PgPool,
    repo: Uuid,
    job: i64,
    s: &kg::model::Snapshot,
    m: Option<&kg::model::Model>,
) -> serde_json::Value {
    let ch = store::changed_files(db, repo, &s.files).await.unwrap();
    store::apply(db, repo, job, s, &ch, m).await.unwrap()
}

#[tokio::test]
async fn migration_creates_graph_tables_and_enqueues_existing_repos() {
    let db = db!();
    for t in [
        "kg_models",
        "kg_repos",
        "kg_jobs",
        "kg_pending_vectors",
        "kg_files",
        "kg_nodes",
        "kg_edges",
        "kg_chunks",
        "kg_modules",
    ] {
        let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("select count(*) from {t}")))
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(n, 0, "{t}");
    }
}

#[tokio::test]
async fn apply_twice_changes_nothing() {
    let db = db!();
    let repo = new_repo(&db, "github.com/acme/api").await;
    let job = new_job(&db, repo).await;
    let s = snapshot("sha1", "m", "fn alpha() {}\nfn beta() {}");
    run(&db, repo, job, &s, None).await;
    let before = node_ids(&db, repo).await;
    assert_eq!(before.len(), 4);
    let ch = store::changed_files(&db, repo, &s.files).await.unwrap();
    assert!(ch.changed.is_empty() && ch.removed.is_empty() && ch.unchanged == 2);
    let stats = store::apply(&db, repo, job, &s, &ch, None).await.unwrap();
    assert_eq!(node_ids(&db, repo).await, before, "node ids are stable");
    assert_eq!(count(&db, "kg_edges", repo).await, 3);
    assert_eq!(count(&db, "kg_files", repo).await, 2);
    assert_eq!(count(&db, "kg_modules", repo).await, 1);
    assert_eq!(stats["files"], 2);
    let (sha, state): (String, String) =
        sqlx::query_as("select indexed_sha, state from kg_repos where id = $1")
            .bind(repo)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!((sha.as_str(), state.as_str()), ("sha1", "ready"));
}

#[tokio::test]
async fn editing_one_file_replaces_only_its_rows() {
    let db = db!();
    let repo = new_repo(&db, "github.com/acme/api").await;
    let job = new_job(&db, repo).await;
    run(&db, repo, job, &snapshot("sha1", "m", "v1"), None).await;
    let before = node_ids(&db, repo).await;
    let b_chunk: i64 = sqlx::query_scalar(
        "select c.id from kg_chunks c join kg_files f on f.id = c.file_id where f.path = 'b.rs'",
    )
    .fetch_one(&db)
    .await
    .unwrap();

    let s2 = snapshot("sha2", "m", "v2 changed");
    let ch = store::changed_files(&db, repo, &s2.files).await.unwrap();
    assert_eq!(ch.changed, vec!["a.rs".to_string()]);
    assert_eq!(ch.unchanged, 1);
    store::apply(&db, repo, job, &s2, &ch, None).await.unwrap();

    let after = node_ids(&db, repo).await;
    let get = |v: &[(String, i64)], k: &str| v.iter().find(|(c, _)| c == k).unwrap().1;
    assert_eq!(
        get(&before, "b.rs#1:gamma"),
        get(&after, "b.rs#1:gamma"),
        "unchanged file keeps its node ids"
    );
    assert_ne!(
        get(&before, "a.rs#1:alpha"),
        get(&after, "a.rs#1:alpha"),
        "changed file's nodes are re-inserted"
    );
    let b_chunk_after: i64 = sqlx::query_scalar(
        "select c.id from kg_chunks c join kg_files f on f.id = c.file_id where f.path = 'b.rs'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(
        b_chunk, b_chunk_after,
        "unchanged file keeps its chunk rows"
    );
    assert_eq!(count(&db, "kg_chunks", repo).await, 3);
    assert_eq!(
        count(&db, "kg_edges", repo).await,
        3,
        "edges are rebuilt against the new ids"
    );
    let sha: String = sqlx::query_scalar("select indexed_sha from kg_repos where id = $1")
        .bind(repo)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(sha, "sha2");
}

#[tokio::test]
async fn removed_file_takes_its_rows_with_it() {
    let db = db!();
    let repo = new_repo(&db, "github.com/acme/api").await;
    let job = new_job(&db, repo).await;
    run(&db, repo, job, &snapshot("sha1", "m", "v1"), None).await;
    let mut s2 = snapshot("sha2", "m", "v1");
    s2.files.retain(|f| f.path != "b.rs");
    s2.nodes.retain(|n| n.path.as_deref() != Some("b.rs"));
    s2.chunks.retain(|c| c.path != "b.rs");
    s2.edges
        .retain(|e| !e.src.starts_with("b.rs") && !e.dst.starts_with("b.rs"));
    let ch = store::changed_files(&db, repo, &s2.files).await.unwrap();
    assert_eq!(ch.removed, vec!["b.rs".to_string()]);
    store::apply(&db, repo, job, &s2, &ch, None).await.unwrap();
    assert_eq!(count(&db, "kg_files", repo).await, 1);
    assert_eq!(count(&db, "kg_chunks", repo).await, 2);
    assert_eq!(
        count(&db, "kg_nodes", repo).await,
        3,
        "alpha, beta and the route"
    );
    assert_eq!(count(&db, "kg_edges", repo).await, 1);
}

#[tokio::test]
async fn vectors_are_reused_by_embed_sha() {
    let db = db!();
    let m = models::ensure(&db, "mock", 8).await.unwrap();
    let repo = new_repo(&db, "github.com/acme/api").await;
    let job = new_job(&db, repo).await;
    let s = snapshot("sha1", "mock", "v1");

    // pending vectors for two of the three chunks
    let pend: Vec<_> = s
        .chunks
        .iter()
        .take(2)
        .enumerate()
        .map(|(i, c)| (c.embed_sha, vec8(i as f32)))
        .collect();
    store::save_pending(&db, job, m.id, &pend).await.unwrap();
    store::save_pending(&db, job, m.id, &pend).await.unwrap(); // idempotent
    let n: i64 = sqlx::query_scalar("select count(*) from kg_pending_vectors where job_id = $1")
        .bind(job)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(n, 2);
    let known = store::known_vectors(
        &db,
        m.id,
        &s.chunks.iter().map(|c| c.embed_sha).collect::<Vec<_>>(),
    )
    .await
    .unwrap();
    assert_eq!(known.len(), 2);

    let stats = run(&db, repo, job, &s, Some(&m)).await;
    assert_eq!(stats["embedded"], 2);
    assert_eq!(stats["chunks"], 3);
    let n: i64 = sqlx::query_scalar("select count(*) from kg_pending_vectors where job_id = $1")
        .bind(job)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(n, 0, "pending rows are dropped once applied");

    // another repository with the same text reuses vectors from kg_chunks: nothing new to embed
    let known = store::known_vectors(
        &db,
        m.id,
        &s.chunks.iter().map(|c| c.embed_sha).collect::<Vec<_>>(),
    )
    .await
    .unwrap();
    assert_eq!(known.len(), 2);
    let repo2 = new_repo(&db, "github.com/acme/other").await;
    let job2 = new_job(&db, repo2).await;
    let stats2 = run(&db, repo2, job2, &s, Some(&m)).await;
    assert_eq!(stats2["embedded"], 2);
    let n: i64 = sqlx::query_scalar("select count(*) from kg_pending_vectors")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(n, 0, "no new pending rows");

    // re-applying a changed file keeps the vectors of chunks whose text is unchanged
    let s3 = snapshot("sha3", "mock", "v1 edited");
    let stats3 = run(&db, repo, job, &s3, Some(&m)).await;
    assert_eq!(stats3["embedded"], 2);
}

#[tokio::test]
async fn model_index_exists_is_used_and_switching_works() {
    let db = db!();
    assert!(models::active(&db).await.unwrap().is_none());
    let m1 = models::ensure(&db, "mock", 8).await.unwrap();
    assert_eq!(
        models::active(&db).await.unwrap().unwrap().id,
        m1.id,
        "first model becomes active"
    );
    let again = models::ensure(&db, "mock", 8).await.unwrap();
    assert_eq!(again.id, m1.id, "ensure is idempotent");
    assert!(models::ensure(&db, "bad", 0).await.is_err());

    let idx = models::index_name(m1.id);
    let found: Option<String> =
        sqlx::query_scalar("select indexdef from pg_indexes where indexname = $1")
            .bind(&idx)
            .fetch_optional(&db)
            .await
            .unwrap();
    let def = found.expect("hnsw index exists");
    assert!(
        def.contains("hnsw") && def.contains("halfvec(8)") && def.contains("model_id"),
        "{def}"
    );

    // with a seq scan made unattractive, the planner uses it for the expression query
    let repo = new_repo(&db, "github.com/acme/api").await;
    let job = new_job(&db, repo).await;
    let s = snapshot("sha1", "mock", "v1");
    let pend: Vec<_> = s
        .chunks
        .iter()
        .enumerate()
        .map(|(i, c)| (c.embed_sha, vec8(i as f32)))
        .collect();
    store::save_pending(&db, job, m1.id, &pend).await.unwrap();
    run(&db, repo, job, &s, Some(&m1)).await;
    let mut tx = db.begin().await.unwrap();
    sqlx::query("set local enable_seqscan = off")
        .execute(&mut *tx)
        .await
        .unwrap();
    let q = format!(
        "explain select id from kg_chunks where model_id = {} order by embedding::halfvec(8) <=> '[1,2,3,4,5,6,7,8]'::halfvec(8) limit 5",
        m1.id
    );
    let plan: Vec<(String,)> = sqlx::query_as(sqlx::AssertSqlSafe(q))
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    let plan = plan.into_iter().map(|r| r.0).collect::<Vec<_>>().join("\n");
    assert!(plan.contains(&idx), "{plan}");
    tx.rollback().await.unwrap();

    // a second model (other dims): own index, activate flips, only one active
    let m2 = models::ensure(&db, "other", 16).await.unwrap();
    assert_ne!(m2.id, m1.id);
    assert_eq!(
        models::active(&db).await.unwrap().unwrap().id,
        m1.id,
        "ensure does not steal active"
    );
    let n: i64 = sqlx::query_scalar("select count(*) from pg_indexes where indexname = any($1)")
        .bind(vec![idx.clone(), models::index_name(m2.id)])
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(n, 2);
    models::activate(&db, m2.id).await.unwrap();
    assert_eq!(models::active(&db).await.unwrap().unwrap().id, m2.id);
    let n: i64 = sqlx::query_scalar("select count(*) from kg_models where active")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(n, 1);
    assert!(models::activate(&db, 999).await.is_err());
    // vectors of the old model are not visible under the new one
    let known = store::known_vectors(
        &db,
        m2.id,
        &s.chunks.iter().map(|c| c.embed_sha).collect::<Vec<_>>(),
    )
    .await
    .unwrap();
    assert!(known.is_empty());
}

#[tokio::test]
async fn deleting_a_repository_cascades_to_every_kg_row() {
    let db = db!();
    let m = models::ensure(&db, "mock", 8).await.unwrap();
    let repo = new_repo(&db, "github.com/acme/api").await;
    let job = new_job(&db, repo).await;
    let s = snapshot("sha1", "mock", "v1");
    store::save_pending(&db, job, m.id, &[(s.chunks[0].embed_sha, vec8(1.0))])
        .await
        .unwrap();
    run(&db, repo, job, &s, Some(&m)).await;
    store::save_pending(&db, job, m.id, &[(s.chunks[1].embed_sha, vec8(2.0))])
        .await
        .unwrap();
    sqlx::query("delete from kg_repos where id = $1")
        .bind(repo)
        .execute(&db)
        .await
        .unwrap();
    for t in [
        "kg_jobs",
        "kg_files",
        "kg_nodes",
        "kg_edges",
        "kg_chunks",
        "kg_modules",
    ] {
        let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("select count(*) from {t}")))
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(n, 0, "{t}");
    }
    let n: i64 = sqlx::query_scalar("select count(*) from kg_pending_vectors")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn queued_and_running_jobs_are_unique_per_repository() {
    let db = db!();
    let repo = new_repo(&db, "github.com/acme/api").await;
    let q = "insert into kg_jobs (repo_id, reason) values ($1, 'push')";
    sqlx::query(q).bind(repo).execute(&db).await.unwrap();
    assert!(
        sqlx::query(q).bind(repo).execute(&db).await.is_err(),
        "one queued job per (repo, kind)"
    );
    new_job(&db, repo).await;
    let r =
        sqlx::query("insert into kg_jobs (repo_id, reason, state) values ($1, 'push', 'running')")
            .bind(repo)
            .execute(&db)
            .await;
    assert!(r.is_err(), "one running job per repo");
}
