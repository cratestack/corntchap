#![allow(dead_code)]
//! Shared by the DB tests: a fresh, fully migrated database per test (the server's migrations, the same
//! files `app::migrate` runs), skipped when the server has no pgvector.
use kg::model::*;
use kg::store::{embed_sha, sha256};
use sqlx::PgPool;

pub fn admin_url() -> String {
    std::env::var("TEST_DATABASE_ADMIN_URL")
        .unwrap_or_else(|_| "postgres://corn:corn@127.0.0.1/postgres".into())
}

/// A fresh migrated database, or `None` (with a message on stderr) when `vector` is not installed on the server.
pub async fn fresh_db() -> Option<PgPool> {
    let admin = PgPool::connect(&admin_url())
        .await
        .expect("admin connection (set TEST_DATABASE_ADMIN_URL)");
    let have: Option<(String,)> =
        sqlx::query_as("select name from pg_available_extensions where name = 'vector'")
            .fetch_optional(&admin)
            .await
            .unwrap();
    if have.is_none() {
        eprintln!(
            "SKIPPED: the `vector` extension (pgvector) is not available on this Postgres server; use pgvector/pgvector:0.8.7-pg18-trixie"
        );
        return None;
    }
    let name = format!("ct_kg_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("create database {name}")))
        .execute(&admin)
        .await
        .unwrap();
    let url = admin_url().rsplit_once('/').unwrap().0.to_string() + "/" + &name;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(8)
        .connect(&url)
        .await
        .unwrap();
    sqlx::migrate!("../server/migrations")
        .run(&pool)
        .await
        .unwrap();
    Some(pool)
}

pub async fn new_repo(db: &PgPool, norm: &str) -> uuid::Uuid {
    sqlx::query_scalar("insert into kg_repos (norm_url, url) values ($1, $1) returning id")
        .bind(norm)
        .fetch_one(db)
        .await
        .unwrap()
}

pub async fn new_job(db: &PgPool, repo: uuid::Uuid) -> i64 {
    sqlx::query_scalar("insert into kg_jobs (repo_id, reason, state) values ($1, 'manual', 'running') returning id")
        .bind(repo)
        .fetch_one(db)
        .await
        .unwrap()
}

pub fn file(path: &str, body: &str) -> FileRow {
    FileRow {
        path: path.into(),
        language: "rust".into(),
        kind: "code",
        content_sha: sha256(body.as_bytes()),
        bytes: body.len() as i32,
        lines: body.lines().count() as i32,
    }
}

pub fn node(path: &str, name: &str, line: i32) -> NodeRow {
    NodeRow {
        cg_id: format!("{path}#{line}:{name}"),
        path: Some(path.into()),
        qual: format!("{path}::{name}"),
        kind: "function".into(),
        name: name.into(),
        start_line: Some(line),
        end_line: Some(line + 2),
        signature: Some(format!("fn {name}()")),
        fan_in: 0,
        fan_out: 0,
        rank: 0.1,
    }
}

pub fn chunk(path: &str, name: &str, line: i32, model: &str) -> ChunkRow {
    let content = format!("fn {name}() {{}}");
    ChunkRow {
        path: path.into(),
        node: Some(format!("{path}#{line}:{name}")),
        chunk_type: "function".into(),
        symbol: Some(name.into()),
        heading: None,
        start_line: line,
        end_line: line + 2,
        embed_sha: embed_sha(model, &content),
        embed_input: content.clone(),
        terms: format!("{path} {name}"),
        content,
    }
}

/// Two files, `a.rs` (alpha, beta; alpha calls beta) and `b.rs` (gamma; calls alpha), plus a synthetic route.
pub fn snapshot(sha: &str, model: &str, a_body: &str) -> Snapshot {
    let mut nodes = vec![
        node("a.rs", "alpha", 1),
        node("a.rs", "beta", 5),
        node("b.rs", "gamma", 1),
    ];
    nodes.push(NodeRow {
        cg_id: "route:GET:/x".into(),
        path: None,
        qual: "route:GET:/x".into(),
        kind: "route".into(),
        name: "GET /x".into(),
        start_line: None,
        end_line: None,
        signature: None,
        fan_in: 0,
        fan_out: 1,
        rank: 0.0,
    });
    nodes[0].fan_out = 1;
    nodes[1].fan_in = 1;
    Snapshot {
        sha: sha.into(),
        files: vec![file("a.rs", a_body), file("b.rs", "fn gamma() {}")],
        nodes,
        edges: vec![
            EdgeRow {
                src: "a.rs#1:alpha".into(),
                dst: "a.rs#5:beta".into(),
                rel: Rel::Calls,
            },
            EdgeRow {
                src: "b.rs#1:gamma".into(),
                dst: "a.rs#1:alpha".into(),
                rel: Rel::Calls,
            },
            EdgeRow {
                src: "route:GET:/x".into(),
                dst: "b.rs#1:gamma".into(),
                rel: Rel::Calls,
            },
        ],
        chunks: vec![
            chunk("a.rs", "alpha", 1, model),
            chunk("a.rs", "beta", 5, model),
            chunk("b.rs", "gamma", 1, model),
        ],
        modules: vec![ModuleRow {
            path: String::new(),
            files: 2,
            symbols: 3,
            lines: 3,
            langs: serde_json::json!({"rust": 2}),
            top: serde_json::json!([]),
            entry: serde_json::json!([]),
            deps: serde_json::json!([]),
            used_by: serde_json::json!([]),
            docs: serde_json::json!([]),
            digest_sha: sha256(b"root"),
        }],
        stats: serde_json::json!({"langs": {"rust": 2}}),
    }
}
