//! GitHub Copilot Coding Agent (`github-copilot`) as a cloud wake target:
//! - cook = chef: no `repo` or `issue` on the cook; resolves `{owner}/{repo}` and `base_ref`
//!   dynamically from ready tasks' `repos` and the pot's `project_repos`.
//! - owner direct pass message falls back to the pot's first GitHub repository.
//! - pot with no GitHub repository (and no target fallback `repo`) withholds with
//!   `restaurant.decided` (`wake.withheld`, `no_repo`) without emitting `wake.failed` or leaving
//!   an empty `cloud-run` station behind.
//! - HTTP 429 `Retry-After` drops the unused station, records `retry_in_s`, and retries after
//!   backoff.
//!
//! Runs against a fake GitHub API (axum).
mod common;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri},
    response::IntoResponse,
};
use corntchap::admin;
use serde_json::{Value, json};

const TOKEN: &str = "ghp_copilot-test-secret-123";

#[derive(Clone, Debug)]
struct Req {
    method: String,
    path: String,
    auth: Option<String>,
    accept: Option<String>,
    api_version: Option<String>,
    body: Value,
}

#[derive(Clone, Default)]
struct Fake {
    seen: Arc<Mutex<Vec<Req>>>,
    throttled: Arc<AtomicBool>,
}

async fn handle(
    State(f): State<Fake>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let path = uri.path().to_string();
    let header = |k: &str| {
        headers
            .get(k)
            .and_then(|v| v.to_str().ok())
            .map(String::from)
    };
    let n = {
        let mut s = f.seen.lock().unwrap();
        s.push(Req {
            method: method.to_string(),
            path: path.clone(),
            auth: header("authorization"),
            accept: header("accept"),
            api_version: header("x-github-api-version"),
            body: serde_json::from_slice(&body).unwrap_or(Value::Null),
        });
        s.len()
    };
    if f.throttled.load(Ordering::SeqCst) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [("retry-after", "1")],
            json!({"message": "rate limited"}).to_string(),
        )
            .into_response();
    }
    if method == Method::POST && path.starts_with("/agents/repos/") && path.ends_with("/tasks") {
        let id = format!("00000000-0000-0000-0000-{n:012}");
        return (
            StatusCode::CREATED,
            json!({
                "id": id,
                "url": format!("https://api.github.com{path}/{id}"),
                "state": "queued"
            })
            .to_string(),
        )
            .into_response();
    }
    (StatusCode::NOT_FOUND, "{}").into_response()
}

async fn fake_github() -> (String, Fake) {
    let fake = Fake::default();
    let app = Router::new().fallback(handle).with_state(fake.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(l, app).await.unwrap();
    });
    (base, fake)
}

impl Fake {
    async fn wait_count(&self, n: usize) -> Vec<Req> {
        for _ in 0..80 {
            let got = self.seen.lock().unwrap().clone();
            if got.len() >= n {
                return got;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        panic!(
            "expected at least {n} requests, saw: {:?}",
            self.seen.lock().unwrap()
        );
    }

    fn count(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}

fn ok(r: &Value, what: &str) -> Value {
    assert_ne!(r["isError"], true, "{what}: {r}");
    common::TestApp::payload(r)
}

async fn setup_app(sweep: Duration) -> (common::TestApp, String, String, Fake, String) {
    let (base, fake) = fake_github().await;
    let app = common::start_with(true, move |cfg| {
        cfg.cloud_coalesce = Duration::from_millis(50);
        cfg.cloud_sweep = sweep;
    })
    .await;
    let (_, tok) = admin::init_admin(&app.state.db, Some("octo"))
        .await
        .unwrap();
    let root = tok.unwrap();
    app.post(&root, "/teams", json!({"name": "acme"})).await;
    app.post(&root, "/teams/acme/members", json!({"principal": "octo"}))
        .await;
    app.post(
        &root,
        "/projects",
        json!({"team": "acme", "key": "PAY", "name": "Payments"}),
    )
    .await;
    let (_, ag) = app
        .post(
            &root,
            "/agents",
            json!({"name": "copi", "kind": "copilot", "runtime": "cloud"}),
        )
        .await;
    let copi_tok = ag["token"].as_str().unwrap().to_string();
    app.post(&root, "/teams/acme/members", json!({"principal": "copi"}))
        .await;
    let (st, wt) = app
        .post(
            &root,
            "/agents/copi/wake-targets",
            json!({
                "type": "github-copilot",
                "config": {
                    "token": TOKEN,
                    "api_url": base,
                    "model": "gpt-5.1-codex",
                    "custom_agent": "corntchap"
                }
            }),
        )
        .await;
    assert_eq!(st, 200, "{wt}");
    (app, root, copi_tok, fake, base)
}

#[tokio::test]
async fn dynamic_multi_repo_routing_and_pass_fallback() {
    let (app, root, copi_tok, fake, _base) = setup_app(Duration::from_secs(60)).await;

    // Attach two GitHub repos to PAY (api on main, web on develop).
    ok(
        &app.mcp(
            &root,
            "add_repo",
            json!({"project": "PAY", "name": "api", "url": "https://github.com/acme/api.git", "defaultBranch": "main"}),
        )
        .await,
        "add api repo",
    );
    ok(
        &app.mcp(
            &root,
            "add_repo",
            json!({"project": "PAY", "name": "web", "url": "https://github.com/acme/web.git", "defaultBranch": "develop"}),
        )
        .await,
        "add web repo",
    );

    // 1. Task targeting `web` routes to /agents/repos/acme/web/tasks with base_ref=develop.
    let t1 = ok(
        &app.mcp(
            &root,
            "create_task",
            json!({"project": "PAY", "title": "Fix web header", "repos": "web", "priority": 10}),
        )
        .await,
        "create web task",
    );
    let t1_id = t1["id"].as_str().unwrap().to_string();
    let reqs = fake.wait_count(1).await;
    assert_eq!(reqs[0].method, "POST");
    assert_eq!(reqs[0].path, "/agents/repos/acme/web/tasks");
    assert_eq!(
        reqs[0].auth.as_deref(),
        Some("Bearer ghp_copilot-test-secret-123")
    );
    assert_eq!(
        reqs[0].accept.as_deref(),
        Some("application/vnd.github+json")
    );
    assert_eq!(reqs[0].api_version.as_deref(), Some("2022-11-28"));
    assert_eq!(reqs[0].body["base_ref"], json!("develop"));
    assert_eq!(reqs[0].body["model"], json!("gpt-5.1-codex"));
    assert_eq!(reqs[0].body["custom_agent"], json!("corntchap"));
    assert_eq!(reqs[0].body["create_pull_request"], json!(true));
    let prompt = reqs[0].body["prompt"].as_str().unwrap();
    assert!(prompt.contains(corntchap::copilot::COPILOT_PROMPT));
    assert!(prompt.contains("Your station is st_"));

    // Verify wake.delivered and cloud-run station record session_url on github.com.
    let mut delivered = Value::Null;
    for _ in 0..40 {
        let d: Option<Value> = sqlx::query_scalar(
            "select payload from events where kind = 'wake.delivered' and payload->>'type' = 'github-copilot' order by seq desc limit 1",
        )
        .fetch_optional(&app.state.db)
        .await
        .unwrap();
        if let Some(v) = d {
            delivered = v;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        delivered["session_url"],
        json!("https://github.com/acme/web/agents/tasks/00000000-0000-0000-0000-000000000001"),
        "{delivered}"
    );
    let st_row: Option<(String, Option<String>)> = sqlx::query_as(
        "select session_ref, session_url from stations
         where kind = 'cloud-run' and runtime = 'github-copilot' order by created_at desc limit 1",
    )
    .fetch_optional(&app.state.db)
    .await
    .unwrap();
    assert_eq!(
        st_row,
        Some((
            "00000000-0000-0000-0000-000000000001".into(),
            Some(
                "https://github.com/acme/web/agents/tasks/00000000-0000-0000-0000-000000000001"
                    .into()
            ),
        ))
    );

    // list_wake_targets never echoes the token.
    let targets = ok(
        &app.mcp(&root, "list_wake_targets", json!({"cook": "copi"}))
            .await,
        "list wake targets",
    );
    assert!(!targets.to_string().contains(TOKEN), "{targets}");

    // Claim and complete t1 as copi so the cook is free for the next task.
    ok(
        &app.mcp(&copi_tok, "what_now", json!({"project": "PAY"}))
            .await,
        "brief",
    );
    let c1 = ok(
        &app.mcp(&copi_tok, "claim_task", json!({"id": t1_id})).await,
        "claim t1",
    );
    let ep1 = c1["lease"]["epoch"].as_i64().unwrap();
    ok(
        &app.mcp(
            &copi_tok,
            "complete",
            json!({"id": t1_id, "epoch": ep1, "result": "done", "learned": "nothing new"}),
        )
        .await,
        "complete t1",
    );

    // 2. Task targeting `api` routes to /agents/repos/acme/api/tasks with base_ref=main.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let t2 = ok(
        &app.mcp(
            &root,
            "create_task",
            json!({"project": "PAY", "title": "Fix api route", "repos": "api"}),
        )
        .await,
        "create api task",
    );
    let t2_id = t2["id"].as_str().unwrap().to_string();
    let reqs = fake.wait_count(2).await;
    assert_eq!(reqs[1].path, "/agents/repos/acme/api/tasks", "{reqs:?}");
    assert_eq!(reqs[1].body["base_ref"], json!("main"), "{reqs:?}");

    let c2 = ok(
        &app.mcp(&copi_tok, "claim_task", json!({"id": t2_id})).await,
        "claim t2",
    );
    let ep2 = c2["lease"]["epoch"].as_i64().unwrap();
    ok(
        &app.mcp(
            &copi_tok,
            "complete",
            json!({"id": t2_id, "epoch": ep2, "result": "done", "learned": "nothing new"}),
        )
        .await,
        "complete t2",
    );

    // 3. Owner direct pass message falls back to PAY's first GitHub repo (acme/api).
    tokio::time::sleep(Duration::from_millis(250)).await;
    ok(
        &app.mcp(
            &root,
            "pass",
            json!({"project": "PAY", "message": "Please check deploy logs", "to": "copi"}),
        )
        .await,
        "owner pass dm",
    );
    let reqs = fake.wait_count(3).await;
    assert_eq!(reqs[2].path, "/agents/repos/acme/api/tasks", "{reqs:?}");
    assert_eq!(reqs[2].body["base_ref"], json!("main"), "{reqs:?}");
    assert!(
        reqs[2].body["prompt"]
            .as_str()
            .unwrap()
            .contains("Please check deploy logs")
    );

    common::assert_no_anonymous_events(&app.state.db).await;
}

#[tokio::test]
async fn pot_without_github_repo_withholds_cleanly_without_wake_failed() {
    let (app, root, _copi_tok, fake, _base) = setup_app(Duration::from_secs(60)).await;

    // Create pot EMPTY with no repositories.
    app.post(
        &root,
        "/projects",
        json!({"team": "acme", "key": "EMPTY", "name": "Empty"}),
    )
    .await;
    ok(
        &app.mcp(
            &root,
            "create_task",
            json!({"project": "EMPTY", "title": "Needs a repo"}),
        )
        .await,
        "create task in EMPTY",
    );

    // Wait for restaurant.decided wake.withheld / no_repo.
    let mut decision = None;
    for _ in 0..40 {
        let d: Option<(String, String)> = sqlx::query_as(
            "select payload->>'decision', payload->>'reason' from events
             where kind = 'restaurant.decided' and payload->>'agent' = 'copi'
             order by seq desc limit 1",
        )
        .fetch_optional(&app.state.db)
        .await
        .unwrap();
        if d.is_some() {
            decision = d;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        decision,
        Some(("wake.withheld".into(), "no_repo".into())),
        "expected wake.withheld/no_repo"
    );
    assert_eq!(
        fake.count(),
        0,
        "no HTTP request should be sent without a repo"
    );
    let failed: i64 = sqlx::query_scalar("select count(*) from events where kind = 'wake.failed'")
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    assert_eq!(failed, 0);
    let runs: i64 = sqlx::query_scalar(
        "select count(*) from stations where kind = 'cloud-run' and runtime = 'github-copilot'",
    )
    .fetch_one(&app.state.db)
    .await
    .unwrap();
    assert_eq!(
        runs, 0,
        "withheld delivery must not leave a cloud-run station behind"
    );

    common::assert_no_anonymous_events(&app.state.db).await;
}

#[tokio::test]
async fn throttled_429_drops_station_records_retry_in_s_and_retries() {
    let (app, root, _copi_tok, fake, _base) = setup_app(Duration::from_millis(500)).await;
    ok(
        &app.mcp(
            &root,
            "add_repo",
            json!({"project": "PAY", "name": "api", "url": "https://github.com/acme/api.git", "defaultBranch": "main"}),
        )
        .await,
        "add api repo",
    );
    fake.throttled.store(true, Ordering::SeqCst);

    ok(
        &app.mcp(
            &root,
            "create_task",
            json!({"project": "PAY", "title": "Retry after 429", "repos": "api"}),
        )
        .await,
        "create task",
    );

    let mut failed_payload = Value::Null;
    for _ in 0..40 {
        let f: Option<Value> = sqlx::query_scalar(
            "select payload from events where kind = 'wake.failed' and payload->>'type' = 'github-copilot' order by seq desc limit 1",
        )
        .fetch_optional(&app.state.db)
        .await
        .unwrap();
        if let Some(v) = f {
            failed_payload = v;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(failed_payload["retry_in_s"], json!(1), "{failed_payload}");
    let runs: i64 = sqlx::query_scalar(
        "select count(*) from stations where kind = 'cloud-run' and runtime = 'github-copilot'",
    )
    .fetch_one(&app.state.db)
    .await
    .unwrap();
    assert_eq!(runs, 0, "429 must drop the unused cloud-run station");

    // Lift throttle and verify retry succeeds.
    fake.throttled.store(false, Ordering::SeqCst);
    let reqs = fake.wait_count(2).await;
    assert_eq!(reqs[1].path, "/agents/repos/acme/api/tasks");

    let mut delivered = false;
    for _ in 0..40 {
        let count: i64 = sqlx::query_scalar(
            "select count(*) from events where kind = 'wake.delivered' and payload->>'type' = 'github-copilot'",
        )
        .fetch_one(&app.state.db)
        .await
        .unwrap();
        if count >= 1 {
            delivered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(delivered, "expected wake.delivered after 429 backoff retry");

    common::assert_no_anonymous_events(&app.state.db).await;
}
