//! The code graph tools (docs/plans/knowledge-graph.md, chunk C6): access through a pot that has the
//! repository, the repository defaulting, repositories not indexed yet answering `queued`, the tools over the
//! indexed fixture, and every tool's schema.
//!
//! These tests need pgvector in the test database (migration 0044), like every server test. The mapping
//! and error-text logic that needs no database is unit tested in `src/code_tools.rs` and `src/kg/access.rs`.
mod common;
use std::path::PathBuf;

use common::TestApp;
use corntchap::{admin, kg::worker::Worker, state::KgEmbed};
use kg::embed::mock::MockEmbed;
use serde_json::{Value, json};

const FIXTURE_URL: &str = "https://github.com/acme/fixture.git";
const FIXTURE_NORM: &str = "github.com/acme/fixture";
const OTHER_URL: &str = "https://github.com/acme/other.git";

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../kg/tests/fixtures/repo")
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

struct World {
    app: TestApp,
    /// The instance's super-admin (octo).
    root: String,
    /// Owner of team acme and its pots PAY (the fixture) and SHOP (no repository).
    alice: String,
    /// A chef of acme: sees the pots, manages nothing.
    carol: String,
    /// Owner of another team and its pot OTH.
    bob: String,
}

async fn tool(app: &TestApp, tok: &str, name: &str, args: Value) -> Value {
    let r = app.mcp(tok, name, args.clone()).await;
    assert_ne!(r["isError"], true, "{name}({args}): {r}");
    TestApp::payload(&r)
}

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
    for u in ["alice", "bob", "carol"] {
        app.add_user(u).await;
    }
    app.set_role("alice", "orchestrator").await;
    app.set_role("bob", "orchestrator").await;
    let db = &app.state.db;
    let alice = admin::operator_token(db, "alice", None).await.unwrap();
    let bob = admin::operator_token(db, "bob", None).await.unwrap();
    let carol = admin::operator_token(db, "carol", None).await.unwrap();
    for (team, owner) in [("acme", "alice"), ("beta", "bob")] {
        tool(&app, &root, "create_team", json!({"name": team})).await;
        tool(
            &app,
            &root,
            "add_team_member",
            json!({"team": team, "principal": owner, "role": "owner"}),
        )
        .await;
    }
    tool(
        &app,
        &root,
        "add_team_member",
        json!({"team": "acme", "principal": "carol", "role": "chef"}),
    )
    .await;
    for (tok, team, key) in [
        (&alice, "acme", "PAY"),
        (&alice, "acme", "SHOP"),
        (&bob, "beta", "OTH"),
    ] {
        tool(
            &app,
            tok,
            "create_project",
            json!({"team": team, "key": key, "name": key}),
        )
        .await;
    }
    tool(
        &app,
        &alice,
        "add_repo",
        json!({"project": "PAY", "url": FIXTURE_URL}),
    )
    .await;
    World {
        app,
        root,
        alice,
        carol,
        bob,
    }
}

impl World {
    /// A tools/call on the pot URL `/mcp/<pot>` (handshake-era transport); the whole result.
    async fn on_pot(&self, pot: &str, token: &str, tool: &str, args: Value) -> Value {
        let r: Value = self
            .app
            .http
            .post(format!("{}/mcp/{pot}", self.app.base))
            .bearer_auth(token)
            .header("accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", "2025-06-18")
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": tool, "arguments": args}}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        r["result"].clone()
    }

    /// The procedure over REST: its status and body.
    async fn proc(&self, token: &str, name: &str, args: Value) -> (u16, Value) {
        let r = self
            .app
            .http
            .post(format!("{}/api/v2/$procs/{name}", self.app.base))
            .bearer_auth(token)
            .json(&args)
            .send()
            .await
            .unwrap();
        let st = r.status().as_u16();
        (st, r.json().await.unwrap_or(Value::Null))
    }

    async fn err(&self, token: &str, name: &str, args: Value) -> String {
        let r = self.app.mcp(token, name, args.clone()).await;
        assert_eq!(r["isError"], true, "{name}({args}) should fail: {r}");
        r["content"][0]["text"].as_str().unwrap_or("").to_string()
    }

    /// Indexes the fixture with the mock embedder (the query side uses it too).
    async fn index_fixture(&self, mock: &MockEmbed) {
        let w = Worker::with_embed(self.app.state.clone(), Some(embed_at(&mock.base_url)));
        assert_eq!(w.drain().await.unwrap(), 1);
    }
}

fn names(items: &Value) -> Vec<String> {
    items
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn a_pot_reads_only_the_repositories_it_has() {
    let w = world_with(|_| {}).await;
    // SHOP has no repository: nothing to read, with or without a name
    for args in [
        json!({"project": "SHOP", "query": "area"}),
        json!({"project": "SHOP", "repo": "fixture", "query": "area"}),
    ] {
        let (st, _) = w.proc(&w.alice, "codeSearch", args).await;
        assert_eq!(st, 404);
    }
    // another team's pot does not exist for bob, whichever tool asks
    for (name, args) in [
        ("codeSearch", json!({"project": "PAY", "query": "area"})),
        ("symbolFind", json!({"project": "PAY", "name": "area"})),
        ("symbolGet", json!({"project": "PAY", "symbol": "area"})),
        ("codeExplain", json!({"project": "PAY"})),
        (
            "fileOutline",
            json!({"project": "PAY", "path": "src/lib.rs"}),
        ),
        ("repoIndexPage", json!({"project": "PAY"})),
        ("repoReindex", json!({"project": "PAY", "repo": "fixture"})),
    ] {
        let (st, body) = w.proc(&w.bob, name, args).await;
        assert_eq!(st, 404, "{name}: {body}");
    }
    // the same url in bob's pot is a different pot's repository: bob reads it through OTH only
    tool(
        &w.app,
        &w.bob,
        "add_repo",
        json!({"project": "OTH", "url": OTHER_URL}),
    )
    .await;
    let (st, _) = w
        .proc(
            &w.bob,
            "codeSearch",
            json!({"project": "OTH", "repo": "fixture", "query": "area"}),
        )
        .await;
    assert_eq!(st, 404, "OTH has no repository named fixture");

    // a token on a pot's URL cannot name another pot
    let r = w
        .on_pot(
            "SHOP",
            &w.alice,
            "code_search",
            json!({"project": "PAY", "query": "area"}),
        )
        .await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(
        r["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("this MCP URL is for pot SHOP"),
        "{r}"
    );
    // and on its own URL the project defaults to the pot
    let r = w
        .on_pot("PAY", &w.alice, "code_search", json!({"query": "area"}))
        .await;
    assert_ne!(r["isError"], true, "{r}");
    let r = w
        .on_pot("SHOP", &w.alice, "code_search", json!({"query": "area"}))
        .await;
    assert_eq!(r["isError"], true, "SHOP has no repository: {r}");
}

/// A repository is indexed once for the instance, but a private one's graph is read only by the team of the first
/// pot that added it: another team that adds the same url is told it belongs to another team, whichever tool asks,
/// until the repository is public or a super-admin shares it.
#[tokio::test]
async fn a_private_graph_is_readable_by_its_team_only() {
    let mock = MockEmbed::start().await;
    let url = mock.base_url.clone();
    let w = world_with(move |c| c.kg.embed = Some(embed_at(&url))).await;
    w.index_fixture(&mock).await;
    // beta's pot adds the same repository: the graph exists and is ready, but it is acme's
    tool(
        &w.app,
        &w.bob,
        "add_repo",
        json!({"project": "OTH", "url": FIXTURE_URL}),
    )
    .await;
    let read = |q: &'static str| json!({"project": "OTH", "repo": "fixture", "query": q});
    for (name, args) in [
        ("code_search", read("area")),
        ("find_symbol", json!({"project": "OTH", "name": "area"})),
        ("get_symbol", json!({"project": "OTH", "symbol": "area"})),
        (
            "code_neighbors",
            json!({"project": "OTH", "symbol": "area"}),
        ),
        (
            "file_outline",
            json!({"project": "OTH", "path": "src/lib.rs"}),
        ),
        ("explain_code", json!({"project": "OTH"})),
        ("reindex_repo", json!({"project": "OTH", "repo": "fixture"})),
    ] {
        let e = w.err(&w.bob, name, args).await;
        assert!(e.contains("belongs to another team"), "{name}: {e}");
    }
    // searching the whole pot is not an error: the index says why nothing is found
    let r = tool(
        &w.app,
        &w.bob,
        "code_search",
        json!({"project": "OTH", "query": "area"}),
    )
    .await;
    assert_eq!(r["items"], json!([]), "{r}");
    assert_eq!(r["index"][0]["state"], "no_access", "{r}");
    let l = tool(&w.app, &w.bob, "list_repo_index", json!({"project": "OTH"})).await;
    let i = &l["items"][0];
    assert_eq!(
        (i["state"].as_str(), i["error_reason"].as_str()),
        (Some("no_access"), Some("no_access")),
        "{l}"
    );
    assert_eq!(i["symbols"], 0);
    assert!(i["sha"].is_null());
    // the pot listing shows the same
    let pots = tool(&w.app, &w.bob, "list_projects", json!({})).await;
    let oth = pots["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["key"] == "OTH")
        .unwrap();
    assert_eq!(oth["repos"][0]["index"]["state"], "no_access", "{pots}");
    // acme reads it, and sees one pot sharing it (beta's is not visible to it)
    let r = tool(
        &w.app,
        &w.alice,
        "code_search",
        json!({"project": "PAY", "query": "area"}),
    )
    .await;
    assert!(!r["items"].as_array().unwrap().is_empty(), "{r}");
    let l = tool(
        &w.app,
        &w.alice,
        "list_repo_index",
        json!({"project": "PAY"}),
    )
    .await;
    assert_eq!(l["items"][0]["shared_pots"], 1, "{l}");
    // a link into the denied graph is not an oracle for its symbols
    let nope = json!({"project": "OTH", "key": "k", "title": "K", "body": "x", "about": "symbol:fixture:no_such_symbol"});
    tool(&w.app, &w.bob, "remember", nope).await;
    let nope = json!({"project": "PAY", "key": "k", "title": "K", "body": "x", "about": "symbol:fixture:no_such_symbol"});
    let e = w.err(&w.alice, "remember", nope).await;
    assert!(e.contains("no symbol"), "{e}");
}

#[tokio::test]
async fn a_public_graph_is_readable_by_every_pot_that_has_it() {
    let mock = MockEmbed::start().await;
    let url = mock.base_url.clone();
    let w = world_with(move |c| c.kg.embed = Some(embed_at(&url))).await;
    w.index_fixture(&mock).await;
    tool(
        &w.app,
        &w.bob,
        "add_repo",
        json!({"project": "OTH", "url": FIXTURE_URL}),
    )
    .await;
    let q = json!({"project": "OTH", "query": "area"});
    assert!(
        w.err(
            &w.bob,
            "code_search",
            json!({"project": "OTH", "repo": "fixture", "query": "area"})
        )
        .await
        .contains("another team")
    );
    // the index job's anonymous lookup said private:false
    sqlx::query("update kg_repos set public = true")
        .execute(&w.app.state.db)
        .await
        .unwrap();
    let r = tool(&w.app, &w.bob, "code_search", q).await;
    assert!(!r["items"].as_array().unwrap().is_empty(), "{r}");
    let l = tool(&w.app, &w.bob, "list_repo_index", json!({"project": "OTH"})).await;
    assert_eq!(l["items"][0]["state"], "ready", "{l}");
    // and private again: denied again
    sqlx::query("update kg_repos set public = false")
        .execute(&w.app.state.db)
        .await
        .unwrap();
    assert!(
        w.err(
            &w.bob,
            "get_symbol",
            json!({"project": "OTH", "symbol": "area"})
        )
        .await
        .contains("another team")
    );
}

#[tokio::test]
async fn a_super_admin_shares_a_graph_with_another_team() {
    let mock = MockEmbed::start().await;
    let url = mock.base_url.clone();
    let w = world_with(move |c| c.kg.embed = Some(embed_at(&url))).await;
    w.index_fixture(&mock).await;
    tool(
        &w.app,
        &w.bob,
        "add_repo",
        json!({"project": "OTH", "url": FIXTURE_URL}),
    )
    .await;
    let share = json!({"repo_url": FIXTURE_URL, "team": "beta"});
    // only a super-admin shares
    for tok in [&w.bob, &w.alice] {
        let e = w.err(tok, "share_repo_index", share.clone()).await;
        assert!(e.contains("super-admin"), "{e}");
    }
    let e = w
        .err(
            &w.root,
            "share_repo_index",
            json!({"repo_url": "https://github.com/acme/nothing", "team": "beta"}),
        )
        .await;
    assert!(e.contains("no code graph"), "{e}");
    let e = w
        .err(
            &w.root,
            "share_repo_index",
            json!({"repo_url": FIXTURE_URL, "team": "nobody"}),
        )
        .await;
    assert!(e.contains("not found"), "{e}");
    let r = tool(&w.app, &w.root, "share_repo_index", share.clone()).await;
    assert_eq!(r["added"], true, "{r}");
    assert_eq!(r["teams"], json!(["acme", "beta"]), "{r}");
    // idempotent
    let again = tool(&w.app, &w.root, "share_repo_index", share).await;
    assert_eq!(again["added"], false);
    let r = tool(
        &w.app,
        &w.bob,
        "code_search",
        json!({"project": "OTH", "query": "area"}),
    )
    .await;
    assert!(!r["items"].as_array().unwrap().is_empty(), "{r}");
    let sym = tool(
        &w.app,
        &w.bob,
        "get_symbol",
        json!({"project": "OTH", "symbol": "total"}),
    )
    .await;
    assert_eq!(sym["symbol"]["name"], "total", "{sym}");
    let l = tool(
        &w.app,
        &w.alice,
        "list_repo_index",
        json!({"project": "PAY"}),
    )
    .await;
    assert_eq!(
        l["items"][0]["shared_pots"], 1,
        "alice cannot see beta's pot: {l}"
    );
}

#[tokio::test]
async fn the_repository_defaults_to_the_pots_only_one() {
    let w = world_with(|_| {}).await;
    let a = tool(
        &w.app,
        &w.alice,
        "code_search",
        json!({"project": "PAY", "query": "area"}),
    )
    .await;
    assert_eq!(a["index"][0]["repo"], "fixture");
    let named = tool(
        &w.app,
        &w.alice,
        "code_search",
        json!({"project": "PAY", "repo": "fixture", "query": "area"}),
    )
    .await;
    assert_eq!(a, named);

    // a second repository: the error lists the names, a wrong name is not found
    tool(
        &w.app,
        &w.alice,
        "add_repo",
        json!({"project": "PAY", "url": OTHER_URL, "name": "other"}),
    )
    .await;
    let (st, body) = w
        .proc(
            &w.alice,
            "symbolFind",
            json!({"project": "PAY", "name": "area"}),
        )
        .await;
    assert_eq!(st, 400, "{body}");
    let text = body.to_string();
    assert!(text.contains("fixture, other"), "{text}");
    let (st, body) = w
        .proc(
            &w.alice,
            "symbolFind",
            json!({"project": "PAY", "repo": "nope", "name": "area"}),
        )
        .await;
    assert_eq!(st, 404);
    assert!(body.to_string().contains("fixture, other"), "{body}");
    // a search without repo covers both
    let both = tool(
        &w.app,
        &w.alice,
        "code_search",
        json!({"project": "PAY", "query": "area"}),
    )
    .await;
    assert_eq!(both["index"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn a_repository_not_indexed_yet_answers_queued() {
    let w = world_with(|_| {}).await;
    let s = tool(
        &w.app,
        &w.alice,
        "code_search",
        json!({"project": "PAY", "query": "perimeter"}),
    )
    .await;
    assert_eq!(s["items"], json!([]));
    assert_eq!(s["index"][0]["state"], "queued");
    assert_eq!(s["index"][0]["stale"], false);
    assert!(s["index"][0]["sha"].is_null());

    let f = tool(
        &w.app,
        &w.alice,
        "find_symbol",
        json!({"project": "PAY", "name": "perimeter"}),
    )
    .await;
    assert_eq!(f["items"], json!([]));
    let g = tool(
        &w.app,
        &w.alice,
        "get_symbol",
        json!({"project": "PAY", "symbol": "perimeter"}),
    )
    .await;
    assert!(g["symbol"].is_null());
    assert_eq!(g["index"]["state"], "queued");
    let n = tool(
        &w.app,
        &w.alice,
        "code_neighbors",
        json!({"project": "PAY", "symbol": "perimeter"}),
    )
    .await;
    assert_eq!(n["items"], json!([]));
    let p = tool(
        &w.app,
        &w.alice,
        "code_path",
        json!({"project": "PAY", "from": "a", "to": "b"}),
    )
    .await;
    assert_eq!(
        (p["found"].clone(), p["index"]["state"].clone()),
        (json!(false), json!("queued"))
    );
    let o = tool(
        &w.app,
        &w.alice,
        "file_outline",
        json!({"project": "PAY", "path": "src/lib.rs"}),
    )
    .await;
    assert_eq!(o["items"], json!([]));
    let x = tool(&w.app, &w.alice, "explain_code", json!({"project": "PAY"})).await;
    assert_eq!(x["kind"], "repo");
    assert_eq!(x["index"]["state"], "queued");

    let l = tool(
        &w.app,
        &w.alice,
        "list_repo_index",
        json!({"project": "PAY"}),
    )
    .await;
    assert_eq!(l["items"][0]["repo"], "fixture");
    assert_eq!(l["items"][0]["state"], "queued");
    assert_eq!(l["items"][0]["shared_pots"], 1);
    assert_eq!(l["items"][0]["files"], 0);

    // what_now says so too
    let now = tool(&w.app, &w.alice, "what_now", json!({"project": "PAY"})).await;
    assert!(
        now["code"].as_str().unwrap().contains("queued"),
        "{}",
        now["code"]
    );
}

#[tokio::test]
async fn reindexing_is_for_the_managers_of_the_pot() {
    let w = world_with(|_| {}).await;
    let (st, body) = w
        .proc(
            &w.carol,
            "repoReindex",
            json!({"project": "PAY", "repo": "fixture"}),
        )
        .await;
    assert_eq!(st, 403, "{body}");

    let v = tool(
        &w.app,
        &w.alice,
        "reindex_repo",
        json!({"project": "PAY", "repo": "fixture", "full": true}),
    )
    .await;
    assert_eq!(v["repo"], "fixture");
    assert_eq!(v["state"], "queued");
    let (jobs, full): (i64, bool) = sqlx::query_as(
        "select count(*), coalesce(bool_or(full_rebuild), false) from kg_jobs
          where kind = 'index' and state = 'queued'",
    )
    .fetch_one(&w.app.state.db)
    .await
    .unwrap();
    assert_eq!((jobs, full), (1, true), "one job, a rebuild");
    let (st, _) = w
        .proc(
            &w.alice,
            "repoReindex",
            json!({"project": "PAY", "repo": "missing"}),
        )
        .await;
    assert_eq!(st, 404);
}

#[tokio::test]
async fn the_indexed_fixture_is_searched_and_walked() {
    let mock = MockEmbed::start().await;
    let url = mock.base_url.clone();
    let w = world_with(|c| c.kg.embed = Some(embed_at(&url))).await;
    // SHOP shares the graph
    tool(
        &w.app,
        &w.alice,
        "add_repo",
        json!({"project": "SHOP", "url": FIXTURE_URL}),
    )
    .await;
    w.index_fixture(&mock).await;
    let t = &w.app;

    let s = tool(
        t,
        &w.alice,
        "code_search",
        json!({"project": "PAY", "query": "perimeter", "expand": true}),
    )
    .await;
    assert_eq!(s["index"][0]["state"], "ready");
    assert!(s["index"][0]["sha"].as_str().unwrap().starts_with("local-"));
    let hits = s["items"].as_array().unwrap();
    assert!(!hits.is_empty(), "{s}");
    assert_eq!(hits[0]["symbol"]["name"], "perimeter", "{s}");
    assert_eq!(hits[0]["repo"], "fixture");
    let docs = tool(
        t,
        &w.alice,
        "code_search",
        json!({"project": "PAY", "query": "guide", "scope": "docs", "limit": 3}),
    )
    .await;
    assert!(docs["items"].as_array().unwrap().len() <= 3);
    assert!(
        docs["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|h| h["path"].as_str().is_none_or(|p| p.ends_with(".md"))),
        "{docs}"
    );

    let f = tool(
        t,
        &w.alice,
        "find_symbol",
        json!({"project": "PAY", "name": "fmt_num"}),
    )
    .await;
    assert_eq!(names(&f["items"]), ["fmt_num"]);
    let p1 = tool(
        t,
        &w.alice,
        "find_symbol",
        json!({"project": "PAY", "name": "helper", "page": {"limit": 1}}),
    )
    .await;
    assert_eq!(p1["items"].as_array().unwrap().len(), 1);
    let cursor = p1["nextCursor"]
        .as_str()
        .expect("a second page")
        .to_string();
    let p2 = tool(
        t,
        &w.alice,
        "find_symbol",
        json!({"project": "PAY", "name": "helper", "page": {"limit": 1, "cursor": cursor}}),
    )
    .await;
    assert_ne!(names(&p1["items"]), names(&p2["items"]));
    // a cursor of another listing is a client error
    let (st, _) = w
        .proc(
            &w.alice,
            "symbolFind",
            json!({"project": "PAY", "name": "helper", "page": {"cursor": "%%%"}}),
        )
        .await;
    assert_eq!(st, 400);

    let g = tool(
        t,
        &w.alice,
        "get_symbol",
        json!({"project": "PAY", "symbol": "perimeter"}),
    )
    .await;
    assert_eq!(g["symbol"]["name"], "perimeter");
    assert!(g["body"].as_str().unwrap().contains("side"), "{g}");
    assert_eq!(g["truncated"], false);
    let id = g["symbol"]["id"].as_str().unwrap().to_string();
    let by_id = tool(
        t,
        &w.alice,
        "get_symbol",
        json!({"project": "PAY", "symbol": id}),
    )
    .await;
    assert_eq!(by_id["symbol"]["id"], g["symbol"]["id"]);
    let e = w
        .err(
            &w.alice,
            "get_symbol",
            json!({"project": "PAY", "symbol": "no_such_symbol_anywhere"}),
        )
        .await;
    assert!(e.contains("no symbol"), "{e}");

    let total = tool(
        t,
        &w.alice,
        "find_symbol",
        json!({"project": "PAY", "name": "total"}),
    )
    .await["items"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let callers = tool(
        t,
        &w.alice,
        "code_neighbors",
        json!({"project": "PAY", "symbol": total, "direction": "in"}),
    )
    .await;
    for n in callers["items"].as_array().unwrap() {
        assert_eq!(n["direction"], "in");
        assert_eq!(n["rel"], "calls");
        assert_eq!(n["via"], total);
    }
    let report = tool(
        t,
        &w.alice,
        "find_symbol",
        json!({"project": "PAY", "name": "report"}),
    )
    .await["items"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let path = tool(
        t,
        &w.alice,
        "code_path",
        json!({"project": "PAY", "from": report, "to": total}),
    )
    .await;
    if path["found"] == true {
        assert_eq!(
            path["hops"].as_array().unwrap().last().unwrap()["symbol"]["id"],
            total
        );
    }

    let o = tool(
        t,
        &w.alice,
        "file_outline",
        json!({"project": "PAY", "path": "src/shape.rs"}),
    )
    .await;
    let outline = names(&o["items"]);
    assert!(outline.contains(&"perimeter".to_string()), "{outline:?}");
    let x = tool(t, &w.alice, "explain_code", json!({"project": "PAY"})).await;
    assert_eq!(x["kind"], "repo");
    assert!(x["files"].as_i64().unwrap() >= 8, "{x}");
    assert!(!x["langs"].as_array().unwrap().is_empty());
    let m = tool(
        t,
        &w.alice,
        "explain_code",
        json!({"project": "PAY", "target": "src"}),
    )
    .await;
    assert_eq!(m["kind"], "module");
    let sym = tool(
        t,
        &w.alice,
        "explain_code",
        json!({"project": "PAY", "target": "perimeter"}),
    )
    .await;
    assert_eq!(sym["kind"], "symbol");
    assert_eq!(sym["symbol"]["symbol"]["name"], "perimeter");

    // the graph is shared: SHOP reads the same snapshot, and the index says so
    let l = tool(t, &w.alice, "list_repo_index", json!({"project": "SHOP"})).await;
    assert_eq!(l["items"][0]["state"], "ready");
    assert_eq!(l["items"][0]["shared_pots"], 2);
    assert!(l["items"][0]["symbols"].as_i64().unwrap() > 0);
    assert_eq!(l["items"][0]["sha"], s["index"][0]["sha"]);
    let now = tool(t, &w.alice, "what_now", json!({"project": "PAY"})).await;
    assert!(now["code"].as_str().unwrap().contains("code_search"));

    // every call was counted as a tool result of its pot
    let mut calls = 0;
    for _ in 0..40 {
        calls = sqlx::query_scalar::<_, i64>(
            "select coalesce(sum(calls), 0)::bigint from usage_daily where name = 'code_search'",
        )
        .fetch_one(&w.app.state.db)
        .await
        .unwrap();
        if calls >= 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(calls >= 2, "usage_daily has {calls} code_search calls");
    common::assert_no_anonymous_events(&w.app.state.db).await;
}

async fn symbol_id(w: &World, name: &str) -> String {
    tool(
        &w.app,
        &w.alice,
        "find_symbol",
        json!({"project": "PAY", "name": name}),
    )
    .await["items"][0]["id"]
        .as_str()
        .unwrap()
        .to_string()
}

/// Memories and the code graph meet: symbols are checked against the index (selectors become qualified names),
/// a link to a symbol that left the index is stale, mentions in a memory's text link it, recall about a symbol
/// finds what is linked to its callers and callees, and `get_symbol` and `explain_code` list the memories.
#[tokio::test]
async fn memories_meet_the_code_graph() {
    let mock = MockEmbed::start().await;
    let url = mock.base_url.clone();
    let w = world_with(|c| c.kg.embed = Some(embed_at(&url))).await;
    w.index_fixture(&mock).await;
    let t = &w.app;
    let (total, report) = (symbol_id(&w, "total").await, symbol_id(&w, "report").await);

    // a bare name becomes the symbol's qualified name; a symbol that is not there is refused
    tool(
        t,
        &w.alice,
        "remember",
        json!({"project": "PAY", "key": "on-total", "title": "About total", "body": "Totals are unit squares.",
               "about": "symbol:fixture:total"}),
    )
    .await;
    let l = tool(
        t,
        &w.alice,
        "link_memory",
        json!({"project": "PAY", "key": "on-total", "to": "symbol:fixture:total"}),
    )
    .await;
    assert_eq!(l["links"].as_array().unwrap().len(), 1, "{l}");
    assert_eq!(l["links"][0]["symbol"], total, "{l}");
    assert_eq!(l["links"][0]["stale"], false);
    let e = w
        .err(
            &w.alice,
            "link_memory",
            json!({"project": "PAY", "key": "on-total", "to": "symbol:fixture:src/lib.rs::nope"}),
        )
        .await;
    assert!(e.contains("symbol"), "{e}");
    let e = w
        .err(
            &w.alice,
            "remember",
            json!({"project": "PAY", "key": "bad", "title": "Bad", "body": "x", "about": "symbol:fixture:no_such_symbol_anywhere"}),
        )
        .await;
    assert!(e.contains("symbol"), "{e}");

    // get_symbol and explain_code list the memories about their code
    let g = tool(
        t,
        &w.alice,
        "get_symbol",
        json!({"project": "PAY", "symbol": "total"}),
    )
    .await;
    assert_eq!(g["memories"][0]["key"], "on-total", "{g}");
    let x = tool(
        t,
        &w.alice,
        "explain_code",
        json!({"project": "PAY", "target": "total"}),
    )
    .await;
    assert_eq!(x["memories"][0]["key"], "on-total", "{x}");
    assert_eq!(x["symbol"]["memories"][0]["key"], "on-total", "{x}");
    let none = tool(
        t,
        &w.alice,
        "get_symbol",
        json!({"project": "PAY", "symbol": "report"}),
    )
    .await;
    assert_eq!(none["memories"], json!([]), "{none}");

    // recall about a symbol also finds what is linked to its callers and callees
    let r = tool(
        t,
        &w.alice,
        "recall",
        json!({"project": "PAY", "about": format!("symbol:fixture:{report}"), "expand": false}),
    )
    .await;
    assert_eq!(r[0]["key"], "on-total", "report calls total: {r}");

    // the text of a memory names code: one symbol, one file
    tool(
        t,
        &w.alice,
        "remember",
        json!({"project": "PAY", "key": "mentions", "title": "Mentions",
               "body": "See `perimeter` in `src/shape.rs`."}),
    )
    .await;
    let n: i64 = sqlx::query_scalar(
        "select count(*) from memory_links l join memories m on m.id = l.memory_id
          where m.key = 'mentions' and l.origin = 'auto' and l.rel = 'about' and l.to_repo = $1",
    )
    .bind(FIXTURE_NORM)
    .fetch_one(&w.app.state.db)
    .await
    .unwrap();
    assert_eq!(n, 2);

    // a symbol that leaves the index leaves its links stale
    sqlx::query("delete from kg_nodes where qual = $1")
        .bind(&total)
        .execute(&w.app.state.db)
        .await
        .unwrap();
    let m = tool(
        t,
        &w.alice,
        "get_memory",
        json!({"project": "PAY", "key": "on-total"}),
    )
    .await;
    assert_eq!(m["links"][0]["stale"], true, "{m}");
    // and can still be unlinked
    tool(
        t,
        &w.alice,
        "unlink_memory",
        json!({"project": "PAY", "key": "on-total", "to": format!("symbol:fixture:{total}")}),
    )
    .await;
}

#[tokio::test]
async fn every_code_tool_has_a_valid_schema() {
    let w = world_with(|_| {}).await;
    let meta = json!({"io.modelcontextprotocol/protocolVersion": "2026-07-28", "io.modelcontextprotocol/clientCapabilities": {}});
    let r: Value = w
        .app
        .http
        .post(format!("{}/mcp", w.app.base))
        .bearer_auth(&w.alice)
        .header("MCP-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", "tools/list")
        .header("accept", "application/json, text/event-stream")
        .json(
            &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {"_meta": meta}}),
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let list = &r["result"];
    common::assert_tool_schemas_valid("code tools", list);
    let tools = list["tools"].as_array().unwrap();
    for name in [
        "code_search",
        "find_symbol",
        "get_symbol",
        "code_neighbors",
        "code_path",
        "file_outline",
        "explain_code",
        "list_repo_index",
        "reindex_repo",
    ] {
        let t = tools
            .iter()
            .find(|t| t["name"] == name)
            .unwrap_or_else(|| panic!("{name} is not listed"));
        assert!(
            t["inputSchema"]["properties"].get("project").is_some(),
            "{name}"
        );
        assert!(t["outputSchema"].is_object(), "{name} has no output schema");
        assert!(t["description"].as_str().unwrap().len() > 40, "{name}");
    }
    // the sharing tool is for super-admins and names a repository and a team, not a pot
    let share = tools
        .iter()
        .find(|t| t["name"] == "share_repo_index")
        .expect("share_repo_index is listed");
    for arg in ["repo_url", "team"] {
        assert!(
            share["inputSchema"]["properties"].get(arg).is_some(),
            "{arg}"
        );
    }
    assert!(share["outputSchema"].is_object());
    // the paged ones take `page`, the others do not
    for (name, paged) in [
        ("find_symbol", true),
        ("code_neighbors", true),
        ("file_outline", true),
        ("list_repo_index", true),
        ("code_search", false),
        ("get_symbol", false),
    ] {
        let t = tools.iter().find(|t| t["name"] == name).unwrap();
        assert_eq!(
            t["inputSchema"]["properties"].get("page").is_some(),
            paged,
            "{name}"
        );
    }
}
