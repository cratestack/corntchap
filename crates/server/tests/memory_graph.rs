//! The pantry as a graph (docs/plans/knowledge-graph.md, chunk C7): migration 0045 on old data, link rules and
//! pot isolation, supersedes and contradicts in recall, hybrid recall with the mock embedder, recall anchored
//! to code, stale links, automatic links and the walk of `memory_neighbors`.
//!
//! These tests need pgvector in the test database (migration 0044), like every server test. Here the repository
//! `backend` is never indexed, so its symbol links are stored as given; against an index (symbols checked,
//! stale when they leave it, mentions, neighbours) see `code_tools.rs`.
#![allow(clippy::type_complexity)]
mod common;
use corntchap::{admin, memory_links::embed_text, state::KgEmbed};
use kg::embed::mock::MockEmbed;
use serde_json::{Value, json};

const BACKEND: &str = "https://github.com/acme/backend.git";
const BACKEND_NORM: &str = "github.com/acme/backend";

struct World {
    app: common::TestApp,
    root: String,
    a1: String,
    a2: String,
    _mock: Option<MockEmbed>,
}

async fn world() -> World {
    world_with(None).await
}

/// PAY and SHOP in team acme (PAY has the repository `backend`), agents a1 and a2 in the team, and
/// optionally an embedding endpoint (the mock).
async fn world_with(mock: Option<MockEmbed>) -> World {
    let url = mock.as_ref().map(|m| m.base_url.clone());
    let app = common::start_with(false, |c| {
        if let Some(url) = url {
            c.kg.embed = Some(KgEmbed {
                url,
                model: "mock-embed".into(),
                dims: Some(kg::embed::mock::DIMS as i32),
                api_key: None,
                batch: 8,
                concurrency: 2,
                max_chars: 4000,
                query_prefix: String::new(),
            });
        }
    })
    .await;
    let (_, tok) = admin::init_admin(&app.state.db, Some("octo"))
        .await
        .unwrap();
    let root = tok.unwrap();
    app.post(&root, "/teams", json!({"name": "acme"})).await;
    for (key, name) in [("PAY", "Payments"), ("SHOP", "Shop")] {
        app.post(
            &root,
            "/projects",
            json!({"team": "acme", "key": key, "name": name}),
        )
        .await;
        app.post(
            &root,
            &format!("/projects/{key}/tasks"),
            json!({"title": format!("First {key} task")}),
        )
        .await;
    }
    app.post(
        &root,
        "/projects/PAY/tasks",
        json!({"title": "Second PAY task"}),
    )
    .await;
    let mut toks = vec![];
    for name in ["a1", "a2"] {
        let (_, ag) = app
            .post(
                &root,
                "/agents",
                json!({"name": name, "kind": "other", "runtime": "local"}),
            )
            .await;
        toks.push(ag["token"].as_str().unwrap().to_string());
        app.post(&root, "/teams/acme/members", json!({"principal": name}))
            .await;
    }
    let w = World {
        a2: toks[1].clone(),
        a1: toks[0].clone(),
        root,
        app,
        _mock: mock,
    };
    w.tool(
        &w.root,
        "add_repo",
        json!({"project": "PAY", "url": BACKEND}),
    )
    .await;
    w
}

impl World {
    async fn call(&self, tok: &str, name: &str, args: Value) -> Value {
        self.app.mcp(tok, name, args).await
    }

    async fn tool(&self, tok: &str, name: &str, args: Value) -> Value {
        let r = self.call(tok, name, args.clone()).await;
        assert_ne!(r["isError"], true, "{name}({args}): {r}");
        common::TestApp::payload(&r)
    }

    /// The error text of a tool call that must fail.
    async fn refused(&self, tok: &str, name: &str, args: Value) -> String {
        let r = self.call(tok, name, args.clone()).await;
        assert_eq!(r["isError"], true, "{name}({args}) should fail: {r}");
        r["content"][0]["text"].as_str().unwrap_or("").to_string()
    }

    async fn remember(&self, pot: &str, key: &str, title: &str, body: &str, extra: Value) -> Value {
        let mut a = json!({"project": pot, "key": key, "title": title, "body": body});
        for (k, v) in extra.as_object().cloned().unwrap_or_default() {
            a[k] = v;
        }
        self.tool(&self.a1, "remember", a).await
    }

    async fn recall(&self, args: Value) -> Value {
        self.tool(&self.a2, "recall", args).await
    }

    async fn link(&self, pot: &str, key: &str, to: &str, rel: Option<&str>) -> Value {
        let mut a = json!({"project": pot, "key": key, "to": to});
        if let Some(r) = rel {
            a["rel"] = json!(r);
        }
        self.tool(&self.a1, "link_memory", a).await
    }

    async fn count(&self, sql: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string()))
            .fetch_one(&self.app.state.db)
            .await
            .unwrap()
    }
}

fn keys(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|m| m["key"].as_str().unwrap().to_string())
        .collect()
}

fn by_key<'a>(v: &'a Value, key: &str) -> &'a Value {
    v.as_array()
        .unwrap()
        .iter()
        .find(|m| m["key"] == key)
        .unwrap_or_else(|| panic!("{key} not in {v}"))
}

// ------------------------------------------------------------------------------------------------ migration

async fn exec(pool: &sqlx::PgPool, sql: &str) {
    sqlx::query(sqlx::AssertSqlSafe(sql.to_string()))
        .execute(pool)
        .await
        .unwrap();
}

/// Migration 0045 on a pantry as it was: tags naming a repository become `about` links, task references in
/// bodies become `relates_to` (never the task it was learned on, another pot's tasks, longer words or numbers).
#[tokio::test]
async fn migration_links_tags_and_task_references() {
    let admin = sqlx::PgPool::connect(&common::admin_url()).await.unwrap();
    let name = format!("ct_test_{}", uuid::Uuid::new_v4().simple());
    exec(&admin, &format!("create database {name}")).await;
    let url = common::admin_url().rsplit_once('/').unwrap().0.to_string() + "/" + &name;
    let pool = sqlx::PgPool::connect(&url).await.unwrap();
    let mut old = sqlx::migrate!("./migrations");
    old.migrations = std::borrow::Cow::Owned(
        old.migrations
            .iter()
            .filter(|m| m.version < 45)
            .cloned()
            .collect(),
    );
    old.run(&pool).await.unwrap();

    exec(&pool, "insert into teams (name) values ('acme')").await;
    exec(
        &pool,
        "insert into projects (team_id, key, name) select id, 'PAY', 'Pay' from teams",
    )
    .await;
    exec(
        &pool,
        "insert into projects (team_id, key, name) select id, 'SHOP', 'Shop' from teams",
    )
    .await;
    for n in 1..=3 {
        exec(
            &pool,
            &format!(
                "insert into tasks (project_id, number, title, status)
                 select id, {n}, 't{n}', 'open' from projects where key = 'PAY'"
            ),
        )
        .await;
    }
    exec(
        &pool,
        "insert into tasks (project_id, number, title, status)
         select id, 1, 'shop one', 'open' from projects where key = 'SHOP'",
    )
    .await;
    exec(
        &pool,
        "insert into project_repos (project_id, url, norm_url, name)
         select id, 'https://github.com/acme/backend.git', 'github.com/acme/backend', 'backend'
           from projects where key = 'PAY'",
    )
    .await;
    // m1: tagged with the repository, learned on PAY-1, names PAY-1 (own), pay-2 and PAY-3 (twice)
    exec(
        &pool,
        "insert into memories (project_id, key, title, body, tags, task_id)
         select p.id, 'm1', 'M one', 'Learned on PAY-1; see pay-2 and PAY-3, again PAY-3.',
                array['backend', 'misc'], t.id
           from projects p join tasks t on t.project_id = p.id and t.number = 1 where p.key = 'PAY'",
    )
    .await;
    // m2: no match at all: a longer word, a longer number, a suffix, another pot's key, an unknown task
    exec(
        &pool,
        "insert into memories (project_id, key, title, body, tags)
         select id, 'm2', 'M two', 'xpay-2, PAY-2a, PAY-12345678901, SHOP-1 and PAY-77', array['frontend']
           from projects where key = 'PAY'",
    )
    .await;
    // m3 lives in SHOP and names PAY-2, which is not its pot's task, and SHOP-1, which is
    exec(
        &pool,
        "insert into memories (project_id, key, title, body)
         select id, 'm3', 'M three', 'PAY-2 is elsewhere; SHOP-1 is here' from projects where key = 'SHOP'",
    )
    .await;

    sqlx::migrate!("./migrations").run(&pool).await.unwrap();

    let rows: Vec<(String, String, Option<String>, Option<String>, String)> = sqlx::query_as(
        "select m.key, l.rel, l.to_repo,
                (select tp.key || '-' || t.number from tasks t join projects tp on tp.id = t.project_id where t.id = l.to_task),
                l.origin
           from memory_links l join memories m on m.id = l.memory_id
          order by 1, 2, 3, 4",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let s = |k: &str, rel: &str, repo: Option<&str>, task: Option<&str>| {
        (
            k.to_string(),
            rel.to_string(),
            repo.map(String::from),
            task.map(String::from),
            "migration".to_string(),
        )
    };
    assert_eq!(
        rows,
        vec![
            s("m1", "about", Some("github.com/acme/backend"), None),
            s("m1", "relates_to", None, Some("PAY-2")),
            s("m1", "relates_to", None, Some("PAY-3")),
            s("m3", "relates_to", None, Some("SHOP-1")),
        ]
    );
    // every memory waits for its vector
    let (dirty,): (i64,) = sqlx::query_as(
        "select count(*) from memories where embedded_at is null and embedding is null",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(dirty, 3);
}

// ------------------------------------------------------------------------------------------------ link rules

#[tokio::test]
async fn links_follow_the_rules_and_stay_in_the_pot() {
    let w = world().await;
    w.remember("PAY", "alpha", "Alpha", "first", json!({}))
        .await;
    w.remember("PAY", "beta", "Beta", "second", json!({})).await;
    w.remember("SHOP", "gamma", "Gamma", "elsewhere", json!({}))
        .await;

    // defaults: relates_to for memories and tasks, about for code
    let v = w.link("PAY", "alpha", "memory:beta", None).await;
    assert_eq!(v["links"][0]["rel"], "relates_to", "{v}");
    assert_eq!(v["links"][0]["to"], "memory:beta");
    assert_eq!(v["links"][0]["origin"], "agent");
    let v = w.link("PAY", "alpha", "task:PAY-1", None).await;
    assert_eq!(v["links"][1]["target_kind"], "task");
    let v = w
        .link("PAY", "alpha", "file:backend:src/lib.rs", None)
        .await;
    assert_eq!(v["links"][2]["rel"], "about");
    assert_eq!(v["links"][2]["target_kind"], "file");
    assert_eq!(v["links"][2]["to"], "file:backend:src/lib.rs");
    let v = w.link("PAY", "alpha", "file:backend:src/", None).await;
    assert_eq!(v["links"][3]["target_kind"], "directory");
    let v = w
        .link("PAY", "alpha", "symbol:backend:src/lib.rs::run", None)
        .await;
    assert_eq!(v["links"][4]["target_kind"], "symbol");
    assert_eq!(v["links"][4]["symbol"], "src/lib.rs::run");
    let v = w.link("PAY", "alpha", "repo:backend", None).await;
    assert_eq!(v["links"][5]["target_kind"], "repo");
    // the same link twice is one link
    let v = w
        .link("PAY", "alpha", "memory:beta", Some("relates_to"))
        .await;
    assert_eq!(v["links"].as_array().unwrap().len(), 6, "{v}");
    // the other end sees it
    let b = w
        .tool(
            &w.a1,
            "get_memory",
            json!({"project": "PAY", "key": "beta"}),
        )
        .await;
    assert_eq!(b["linked_from"][0]["memory"], "alpha");
    assert_eq!(b["linked_from"][0]["direction"], "in");
    assert_eq!(b["links"], json!([]));

    // a relation only fits some targets
    for (to, rel) in [
        ("task:PAY-1", "supersedes"),
        ("file:backend:a.rs", "contradicts"),
        ("memory:beta", "about"),
        ("repo:backend", "relates_to"),
        ("memory:alpha", "relates_to"),
        ("memory:beta", "likes"),
    ] {
        let e = w
            .refused(
                &w.a1,
                "link_memory",
                json!({"project": "PAY", "key": "alpha", "to": to, "rel": rel}),
            )
            .await;
        assert!(!e.is_empty(), "{rel} {to}");
    }
    for bad in ["beta", "memory:", "file:backend", "task:PAY", "bogus:x"] {
        w.refused(
            &w.a1,
            "link_memory",
            json!({"project": "PAY", "key": "alpha", "to": bad}),
        )
        .await;
    }

    // a link never leaves its pot: not to another pot's memory, task or repository
    let e = w
        .refused(
            &w.a1,
            "link_memory",
            json!({"project": "PAY", "key": "alpha", "to": "memory:gamma"}),
        )
        .await;
    assert!(e.contains("no memory gamma"), "{e}");
    let e = w
        .refused(
            &w.a1,
            "link_memory",
            json!({"project": "PAY", "key": "alpha", "to": "task:SHOP-1"}),
        )
        .await;
    assert!(e.contains("not in pot PAY"), "{e}");
    let e = w
        .refused(
            &w.a1,
            "link_memory",
            json!({"project": "SHOP", "key": "gamma", "to": "repo:backend"}),
        )
        .await;
    assert!(e.contains("no repositories"), "{e}");
    let e = w
        .refused(
            &w.a1,
            "link_memory",
            json!({"project": "PAY", "key": "alpha", "to": "repo:nope"}),
        )
        .await;
    assert!(
        e.contains("backend"),
        "the error names the pot's repositories: {e}"
    );
    assert_eq!(w.count("select count(*) from memory_links").await, 6);

    // supersedes cannot loop; contradicts is mutual, one row says it
    w.link("PAY", "beta", "memory:alpha", Some("supersedes"))
        .await;
    let e = w
        .refused(
            &w.a1,
            "link_memory",
            json!({"project": "PAY", "key": "alpha", "to": "memory:beta", "rel": "supersedes"}),
        )
        .await;
    assert!(e.contains("supersede each other"), "{e}");
    w.remember("PAY", "delta", "Delta", "third", json!({}))
        .await;
    w.link("PAY", "delta", "memory:alpha", Some("contradicts"))
        .await;
    let before = w.count("select count(*) from memory_links").await;
    w.link("PAY", "alpha", "memory:delta", Some("contradicts"))
        .await;
    assert_eq!(w.count("select count(*) from memory_links").await, before);

    // a note is at most 500 characters
    let e = w
        .refused(
            &w.a1,
            "link_memory",
            json!({"project": "PAY", "key": "alpha", "to": "task:PAY-2", "note": "x".repeat(501)}),
        )
        .await;
    assert!(e.contains("500"), "{e}");
}

#[tokio::test]
async fn unlink_is_for_your_own_links_unless_you_are_a_person() {
    let w = world().await;
    w.remember("PAY", "alpha", "Alpha", "first", json!({}))
        .await;
    w.remember("PAY", "beta", "Beta", "second", json!({})).await;
    w.link("PAY", "alpha", "memory:beta", None).await;
    w.link("PAY", "alpha", "task:PAY-1", None).await;

    // a2 did not make it
    let e = w
        .refused(
            &w.a2,
            "unlink_memory",
            json!({"project": "PAY", "key": "alpha", "to": "memory:beta"}),
        )
        .await;
    assert!(e.contains("only unlink their own"), "{e}");
    // nothing there to remove
    w.refused(
        &w.a1,
        "unlink_memory",
        json!({"project": "PAY", "key": "alpha", "to": "task:PAY-2"}),
    )
    .await;
    // a1 made it; with rel only that relation goes
    let v = w
        .tool(
            &w.a1,
            "unlink_memory",
            json!({"project": "PAY", "key": "alpha", "to": "memory:beta", "rel": "relates_to"}),
        )
        .await;
    assert_eq!(v["links"].as_array().unwrap().len(), 1, "{v}");
    // a person removes anyone's
    let v = w
        .tool(
            &w.root,
            "unlink_memory",
            json!({"project": "PAY", "key": "alpha", "to": "task:PAY-1"}),
        )
        .await;
    assert_eq!(v["links"], json!([]));

    // an automatic link is not an agent's to remove
    w.remember(
        "PAY",
        "auto",
        "Auto",
        "mentions PAY-2 and `beta`",
        json!({}),
    )
    .await;
    let e = w
        .refused(
            &w.a1,
            "unlink_memory",
            json!({"project": "PAY", "key": "auto", "to": "task:PAY-2"}),
        )
        .await;
    assert!(e.contains("automatically"), "{e}");
    w.tool(
        &w.root,
        "unlink_memory",
        json!({"project": "PAY", "key": "auto", "to": "task:PAY-2"}),
    )
    .await;

    // forgetting a memory takes its links with it
    w.link("PAY", "alpha", "memory:beta", None).await;
    w.tool(&w.a1, "forget", json!({"project": "PAY", "key": "beta"}))
        .await;
    let v = w
        .tool(
            &w.a1,
            "get_memory",
            json!({"project": "PAY", "key": "alpha"}),
        )
        .await;
    assert_eq!(v["links"], json!([]));
}

// ------------------------------------------------------------------------------------------------ recall

#[tokio::test]
async fn a_superseded_memory_gives_way_to_its_successor() {
    let w = world().await;
    w.remember(
        "PAY",
        "retry-old",
        "Retry policy",
        "Retry payments three times with the zebra backoff.",
        json!({}),
    )
    .await;
    // remember takes supersedes directly
    w.remember(
        "PAY",
        "retry-new",
        "Retry policy v2",
        "Retry payments five times with the zebra backoff.",
        json!({"supersedes": "retry-old"}),
    )
    .await;
    let old = w
        .tool(
            &w.a2,
            "get_memory",
            json!({"project": "PAY", "key": "retry-old"}),
        )
        .await;
    assert_eq!(old["superseded_by"], "retry-new", "{old}");

    // both match: only the new one is offered
    let r = w
        .recall(json!({"project": "PAY", "query": "zebra backoff"}))
        .await;
    assert_eq!(keys(&r), ["retry-new"], "{r}");
    // no query: still hidden
    let r = w.recall(json!({"project": "PAY"})).await;
    assert_eq!(keys(&r), ["retry-new"], "{r}");

    // only the old one matches: its successor stands in, and says why
    w.remember(
        "PAY",
        "retry-old",
        "Retry policy",
        "Retry payments three times with the quokka backoff.",
        json!({}),
    )
    .await;
    let r = w.recall(json!({"project": "PAY", "query": "quokka"})).await;
    assert_eq!(keys(&r), ["retry-new"], "{r}");
    assert_eq!(r[0]["via"], "supersedes:retry-old");

    // chains: the last one wins
    w.remember(
        "PAY",
        "retry-v3",
        "Retry policy v3",
        "Retries are handled by the queue now.",
        json!({"supersedes": "retry-new"}),
    )
    .await;
    let r = w.recall(json!({"project": "PAY", "query": "quokka"})).await;
    assert_eq!(keys(&r), ["retry-v3"], "{r}");
    // forgetting the successor brings the older memory back
    w.tool(
        &w.a1,
        "forget",
        json!({"project": "PAY", "key": "retry-v3"}),
    )
    .await;
    let r = w.recall(json!({"project": "PAY", "query": "quokka"})).await;
    assert_eq!(keys(&r), ["retry-new"], "{r}");
    // an unknown key is refused and saves nothing
    let e = w
        .refused(
            &w.a1,
            "remember",
            json!({"project": "PAY", "title": "x", "body": "y", "supersedes": "nope"}),
        )
        .await;
    assert!(e.contains("no memory nope"), "{e}");
    assert_eq!(
        w.count("select count(*) from memories where key = 'x'")
            .await,
        0
    );
}

#[tokio::test]
async fn contradicting_memories_are_shown_side_by_side() {
    let w = world().await;
    w.remember(
        "PAY",
        "ledger-int",
        "Ledger amounts",
        "Amounts are integer cents in the ledger.",
        json!({}),
    )
    .await;
    w.remember(
        "PAY",
        "ledger-dec",
        "Ledger decimals",
        "Prices live in decimals.",
        json!({}),
    )
    .await;
    w.link(
        "PAY",
        "ledger-dec",
        "memory:ledger-int",
        Some("contradicts"),
    )
    .await;

    // the hit says who it disagrees with, and the other side comes along (expand)
    let r = w
        .recall(json!({"project": "PAY", "query": "integer cents"}))
        .await;
    assert_eq!(keys(&r), ["ledger-int", "ledger-dec"], "{r}");
    assert_eq!(r[0]["contradicts"], json!(["ledger-dec"]));
    assert_eq!(r[1]["contradicts"], json!(["ledger-int"]));
    assert_eq!(r[1]["via"], "contradicts:ledger-int");
    // nothing is hidden: with expansion off, only the hit, still marked
    let r = w
        .recall(json!({"project": "PAY", "query": "integer cents", "expand": false}))
        .await;
    assert_eq!(keys(&r), ["ledger-int"], "{r}");
    assert_eq!(r[0]["contradicts"], json!(["ledger-dec"]));
    // a memory in conflict stays in recall for its own words
    let r = w
        .recall(json!({"project": "PAY", "query": "decimals"}))
        .await;
    assert_eq!(keys(&r)[0], "ledger-dec");
}

#[tokio::test]
async fn recall_follows_links_from_the_best_hits() {
    let w = world().await;
    w.remember(
        "PAY",
        "webhook",
        "Webhook signing",
        "Sign webhooks with the shared secret and an okapi nonce.",
        json!({}),
    )
    .await;
    w.remember(
        "PAY",
        "rotation",
        "Key rotation",
        "Rotate quarterly.",
        json!({}),
    )
    .await;
    w.remember(
        "PAY",
        "unrelated",
        "Unrelated",
        "Nothing to do with it.",
        json!({}),
    )
    .await;
    w.remember(
        "PAY",
        "ticket-a",
        "Ticket A",
        "Written while on the ticket.",
        json!({"about": "task:PAY-2"}),
    )
    .await;
    w.remember(
        "PAY",
        "ticket-b",
        "Ticket B",
        "Also written on the ticket.",
        json!({"about": "task:PAY-2"}),
    )
    .await;
    w.link("PAY", "webhook", "memory:rotation", None).await;
    w.link("PAY", "webhook", "task:PAY-2", None).await;

    let r = w.recall(json!({"project": "PAY", "query": "okapi"})).await;
    assert_eq!(keys(&r)[0], "webhook", "{r}");
    // linked memories: directly, then those sharing the task; marked with why
    assert_eq!(by_key(&r, "rotation")["via"], "relates_to:webhook");
    assert_eq!(by_key(&r, "ticket-a")["via"], "about:webhook");
    assert_eq!(by_key(&r, "ticket-b")["via"], "about:webhook");
    assert!(
        r.as_array()
            .unwrap()
            .iter()
            .all(|m| m["key"] != "unrelated")
    );
    assert!(r[0].get("via").is_none() || r[0]["via"].is_null());
    // switched off, only the hit
    let r = w
        .recall(json!({"project": "PAY", "query": "okapi", "expand": false}))
        .await;
    assert_eq!(keys(&r), ["webhook"]);
    // the filters apply to what is added
    w.remember(
        "PAY",
        "rule",
        "A rule",
        "A convention.",
        json!({"kind": "convention"}),
    )
    .await;
    w.link("PAY", "webhook", "memory:rule", None).await;
    let r = w
        .recall(json!({"project": "PAY", "query": "okapi", "kind": "convention", "expand": true}))
        .await;
    assert!(keys(&r).iter().all(|k| k != "rotation"), "{r}");
}

#[tokio::test]
async fn recall_anchored_to_code() {
    let w = world().await;
    w.remember(
        "PAY",
        "on-file",
        "About the file",
        "File note.",
        json!({"about": "file:backend:src/pay/mod.rs"}),
    )
    .await;
    w.remember(
        "PAY",
        "on-dir",
        "About the directory",
        "Directory note.",
        json!({"about": "file:backend:src/pay/"}),
    )
    .await;
    w.remember(
        "PAY",
        "on-root",
        "About src",
        "Source note.",
        json!({"about": "file:backend:src/"}),
    )
    .await;
    w.remember(
        "PAY",
        "on-symbol",
        "About charge",
        "Charge note.",
        json!({"about": "symbol:backend:src/pay/mod.rs::charge"}),
    )
    .await;
    w.remember(
        "PAY",
        "on-other-symbol",
        "About refund",
        "Refund note.",
        json!({"about": "symbol:backend:src/pay/mod.rs::refund"}),
    )
    .await;
    w.remember(
        "PAY",
        "on-sibling",
        "About shop",
        "Shop note.",
        json!({"about": "file:backend:src/shop/mod.rs"}),
    )
    .await;
    w.remember(
        "PAY",
        "on-repo",
        "About the repo",
        "Repo note.",
        json!({"about": "repo:backend"}),
    )
    .await;
    w.remember("PAY", "elsewhere", "Not anchored", "Plain note.", json!({}))
        .await;

    let r = w
        .recall(json!({"project": "PAY", "about": "file:backend:src/pay/mod.rs", "expand": false}))
        .await;
    let mut got = keys(&r);
    got.sort();
    assert_eq!(
        got,
        [
            "on-dir",
            "on-file",
            "on-other-symbol",
            "on-root",
            "on-symbol"
        ],
        "{r}"
    );

    // a symbol: its own links and those of its file and directories, not its siblings'
    let r = w
        .recall(json!({"project": "PAY", "about": "symbol:backend:src/pay/mod.rs::charge", "expand": false}))
        .await;
    let mut got = keys(&r);
    got.sort();
    assert_eq!(got, ["on-dir", "on-file", "on-root", "on-symbol"], "{r}");

    // a directory takes what is inside it
    let r = w
        .recall(json!({"project": "PAY", "about": "file:backend:src/shop/", "expand": false}))
        .await;
    let mut got = keys(&r);
    got.sort();
    assert_eq!(got, ["on-root", "on-sibling"], "{r}");

    // the whole repository
    let r = w
        .recall(json!({"project": "PAY", "about": "repo:backend", "expand": false}))
        .await;
    assert_eq!(keys(&r).len(), 7, "{r}");
    // with a query, the query ranks inside the anchor
    let r = w
        .recall(json!({"project": "PAY", "about": "file:backend:src/pay/mod.rs", "query": "charge", "expand": false}))
        .await;
    assert_eq!(keys(&r), ["on-symbol"], "{r}");
    // about a task: what was learned on it and what links to it
    w.remember(
        "PAY",
        "learned-here",
        "Learned on the task",
        "Task note.",
        json!({"task": "PAY-2"}),
    )
    .await;
    w.link("PAY", "elsewhere", "task:PAY-2", None).await;
    let r = w
        .recall(json!({"project": "PAY", "about": "task:PAY-2", "expand": false}))
        .await;
    let mut got = keys(&r);
    got.sort();
    assert_eq!(got, ["elsewhere", "learned-here"], "{r}");
}

#[tokio::test]
async fn memories_never_cross_pots() {
    let w = world().await;
    w.remember(
        "PAY",
        "pay-note",
        "Pay note",
        "A narwhal in payments.",
        json!({}),
    )
    .await;
    w.remember(
        "SHOP",
        "shop-note",
        "Shop note",
        "A narwhal in the shop.",
        json!({"about": "task:SHOP-1"}),
    )
    .await;
    let r = w
        .recall(json!({"project": "PAY", "query": "narwhal"}))
        .await;
    assert_eq!(keys(&r), ["pay-note"], "{r}");
    let r = w
        .recall(json!({"project": "SHOP", "query": "narwhal"}))
        .await;
    assert_eq!(keys(&r), ["shop-note"], "{r}");
    // an anchor of another pot is refused, not empty
    w.refused(
        &w.a1,
        "recall",
        json!({"project": "PAY", "about": "task:SHOP-1"}),
    )
    .await;
    w.refused(
        &w.a1,
        "recall",
        json!({"project": "SHOP", "about": "file:backend:src/x.rs"}),
    )
    .await;
    // links neither (see links_follow_the_rules_and_stay_in_the_pot); neighbours stay inside as well
    let v = w
        .tool(
            &w.a1,
            "memory_neighbors",
            json!({"project": "SHOP", "key": "shop-note"}),
        )
        .await;
    assert_eq!(v["items"].as_array().unwrap().len(), 1, "{v}");
    assert_eq!(v["items"][0]["task"], "SHOP-1");
    w.refused(
        &w.a1,
        "memory_neighbors",
        json!({"project": "PAY", "key": "shop-note"}),
    )
    .await;
}

#[tokio::test]
async fn a_link_to_a_repository_that_left_the_pot_is_stale() {
    let w = world().await;
    w.remember(
        "PAY",
        "on-code",
        "About the code",
        "Note.",
        json!({"about": "symbol:backend:src/lib.rs::run,file:backend:src/lib.rs"}),
    )
    .await;
    let m = w
        .tool(
            &w.a1,
            "get_memory",
            json!({"project": "PAY", "key": "on-code"}),
        )
        .await;
    assert_eq!(m["links"][0]["stale"], false, "{m}");
    assert_eq!(m["links"][0]["repo"], "backend");
    // the repository leaves the pot: the links stay, marked stale and named by their url
    w.tool(
        &w.root,
        "remove_repo",
        json!({"project": "PAY", "name": "backend"}),
    )
    .await;
    let m = w
        .tool(
            &w.a1,
            "get_memory",
            json!({"project": "PAY", "key": "on-code"}),
        )
        .await;
    assert_eq!(m["links"].as_array().unwrap().len(), 2, "{m}");
    for l in m["links"].as_array().unwrap() {
        assert_eq!(l["stale"], true, "{l}");
        assert_eq!(l["repo"], BACKEND_NORM);
    }
    // and an agent can still clear them
    let v = w
        .tool(&w.a1, "unlink_memory", json!({"project": "PAY", "key": "on-code", "to": format!("file:{BACKEND_NORM}:src/lib.rs")}))
        .await;
    assert_eq!(v["links"].as_array().unwrap().len(), 1, "{v}");
}

#[tokio::test]
async fn saving_links_what_the_text_names() {
    let w = world().await;
    w.remember("PAY", "known", "Known", "A fact.", json!({}))
        .await;
    w.remember(
        "PAY",
        "learned-on-two",
        "Learned on two",
        "x",
        json!({"task": "PAY-2"}),
    )
    .await;
    // PAY-1 and `known` link themselves, the task it was learned on does not, `missing` and words do not
    let m = w
        .remember(
            "PAY",
            "writer",
            "Writer",
            "Follows PAY-1, builds on `known`, ignores `missing`, `two words` and SHOP-1; learned on PAY-2.",
            json!({"task": "PAY-2"}),
        )
        .await;
    assert_eq!(m["task"], "PAY-2");
    let m = w
        .tool(
            &w.a1,
            "get_memory",
            json!({"project": "PAY", "key": "writer"}),
        )
        .await;
    let mut got: Vec<(String, String, String)> = m["links"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| {
            (
                l["rel"].as_str().unwrap().into(),
                l["to"].as_str().unwrap().into(),
                l["origin"].as_str().unwrap().into(),
            )
        })
        .collect();
    got.sort();
    assert_eq!(
        got,
        vec![
            (
                "relates_to".to_string(),
                "memory:known".to_string(),
                "auto".to_string()
            ),
            (
                "relates_to".to_string(),
                "task:PAY-1".to_string(),
                "auto".to_string()
            ),
        ],
        "{m}"
    );
    // saving the same text again makes no second link
    w.remember(
        "PAY",
        "writer",
        "Writer",
        "Follows PAY-1, builds on `known`.",
        json!({}),
    )
    .await;
    let m = w
        .tool(
            &w.a1,
            "get_memory",
            json!({"project": "PAY", "key": "writer"}),
        )
        .await;
    assert_eq!(m["links"].as_array().unwrap().len(), 2, "{m}");
}

#[tokio::test]
async fn neighbors_walks_links_and_pages() {
    let w = world().await;
    for k in ["root", "one", "two", "three"] {
        w.remember(
            "PAY",
            k,
            &format!("Memory {k}"),
            &format!("Body of {k}."),
            json!({}),
        )
        .await;
    }
    w.link("PAY", "root", "memory:one", None).await;
    w.link("PAY", "root", "task:PAY-1", None).await;
    w.link("PAY", "root", "file:backend:src/lib.rs", None).await;
    w.link("PAY", "two", "memory:one", Some("derived_from"))
        .await;
    w.link("PAY", "three", "memory:two", Some("supersedes"))
        .await;

    let v = w
        .tool(
            &w.a1,
            "memory_neighbors",
            json!({"project": "PAY", "key": "root"}),
        )
        .await;
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), 3, "{v}");
    let kinds: Vec<&str> = items
        .iter()
        .map(|i| i["target_kind"].as_str().unwrap())
        .collect();
    assert!(
        kinds.contains(&"memory") && kinds.contains(&"task") && kinds.contains(&"file"),
        "{v}"
    );
    let m = items.iter().find(|i| i["target_kind"] == "memory").unwrap();
    assert_eq!(m["memory"]["key"], "one");
    assert_eq!(m["direction"], "out");
    assert_eq!(
        (m["depth"].as_i64(), m["stale"].as_bool()),
        (Some(1), Some(false))
    );
    assert!(v.get("nextCursor").is_none() || v["nextCursor"].is_null());

    // depth 2: who links to `one` as well; depth 3: and to `two`
    let v = w
        .tool(
            &w.a1,
            "memory_neighbors",
            json!({"project": "PAY", "key": "root", "depth": 2}),
        )
        .await;
    let two = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["memory"]["key"] == "two")
        .unwrap()
        .clone();
    assert_eq!(
        (
            two["depth"].as_i64(),
            two["direction"].as_str(),
            two["via"].as_str()
        ),
        (Some(2), Some("in"), Some("one"))
    );
    assert!(
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["memory"]["key"] != "three")
    );
    let v = w
        .tool(
            &w.a1,
            "memory_neighbors",
            json!({"project": "PAY", "key": "root", "depth": 3}),
        )
        .await;
    assert!(
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["memory"]["key"] == "three"),
        "{v}"
    );
    // a relation filter
    let v = w
        .tool(
            &w.a1,
            "memory_neighbors",
            json!({"project": "PAY", "key": "root", "depth": 3, "rel": "about"}),
        )
        .await;
    assert_eq!(v["items"].as_array().unwrap().len(), 1, "{v}");
    w.refused(
        &w.a1,
        "memory_neighbors",
        json!({"project": "PAY", "key": "root", "rel": "likes"}),
    )
    .await;
    w.refused(
        &w.a1,
        "memory_neighbors",
        json!({"project": "PAY", "key": "ghost"}),
    )
    .await;

    // pages walk the same list
    let mut seen = vec![];
    let mut cursor: Option<String> = None;
    loop {
        let mut a = json!({"project": "PAY", "key": "root", "depth": 3, "page": {"limit": 2}});
        if let Some(c) = &cursor {
            a["page"]["cursor"] = json!(c);
        }
        let v = w.tool(&w.a1, "memory_neighbors", a).await;
        assert!(v["items"].as_array().unwrap().len() <= 2);
        for i in v["items"].as_array().unwrap() {
            seen.push(i.to_string());
        }
        match v["nextCursor"].as_str() {
            Some(c) => cursor = Some(c.to_string()),
            None => break,
        }
    }
    let all = w
        .tool(
            &w.a1,
            "memory_neighbors",
            json!({"project": "PAY", "key": "root", "depth": 3}),
        )
        .await;
    let all: Vec<String> = all["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i.to_string())
        .collect();
    assert_eq!(seen, all);
}

// ------------------------------------------------------------------------------------------------ vectors

#[tokio::test]
async fn recall_is_hybrid_with_an_embedding_endpoint() {
    let mock = MockEmbed::start().await;
    let w = world_with(Some(mock)).await;
    let m = w
        .remember(
            "PAY",
            "retries",
            "Retry policy",
            "Retry payments with exponential backoff.",
            json!({"kind": "decision"}),
        )
        .await;
    assert_eq!(m["kind"], "decision");
    w.remember(
        "PAY",
        "other",
        "Other",
        "Something else entirely.",
        json!({}),
    )
    .await;

    // saved memories are embedded with the configured model
    assert_eq!(
        w.count("select count(*) from memories where embedding is not null and embedded_at is not null and model_id is not null")
            .await,
        2
    );
    // the query that is the memory's own embedding text finds it by words and by vector
    let q = embed_text(
        "decision",
        "Retry policy",
        &[],
        "Retry payments with exponential backoff.",
    );
    let r = w.recall(json!({"project": "PAY", "query": q})).await;
    let hit = by_key(&r, "retries");
    let mut lanes: Vec<String> = hit["matched"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l.as_str().unwrap().to_string())
        .collect();
    lanes.sort();
    assert_eq!(lanes, ["text", "vector"], "{r}");
    assert_eq!(keys(&r)[0], "retries", "both lanes agree: first");
    assert!(hit["rank"].as_f64().unwrap() > 0.0);

    // a changed memory is dirty until the leader's scheduled embedding runs (a recall never embeds)
    sqlx::query(
        "update memories set title = 'Retry rules', revision = revision + 1 where key = 'retries'",
    )
    .execute(&w.app.state.db)
    .await
    .unwrap();
    assert_eq!(
        w.count("select count(*) from memories where embedded_at < updated_at")
            .await,
        1
    );
    w.recall(json!({"project": "PAY", "query": "anything"}))
        .await;
    assert_eq!(
        w.count("select count(*) from memories where embedded_at < updated_at")
            .await,
        1,
        "a recall does not wait for the embedding endpoint"
    );
    assert_eq!(
        corntchap::memory_links::embed_pending(&w.app.state.db, &w.app.state.config.kg).await,
        1
    );
    assert_eq!(
        w.count(
            "select count(*) from memories where embedded_at < updated_at or embedded_at is null"
        )
        .await,
        0
    );
    // one registered model, shared with the code graph
    assert_eq!(
        w.count("select count(*) from kg_models where name = 'mock-embed'")
            .await,
        1
    );
    // dirty again: until the scheduled embedding runs the memory is still found by its words
    sqlx::query("update memories set embedded_at = null")
        .execute(&w.app.state.db)
        .await
        .unwrap();
    let r = w
        .recall(json!({"project": "PAY", "query": "exponential"}))
        .await;
    assert!(keys(&r).contains(&"retries".to_string()), "{r}");
}

#[tokio::test]
async fn without_an_embedding_endpoint_recall_is_words_and_links() {
    let w = world().await;
    w.remember(
        "PAY",
        "retries",
        "Retry policy",
        "Retry payments with exponential backoff.",
        json!({}),
    )
    .await;
    let r = w
        .recall(json!({"project": "PAY", "query": "exponential"}))
        .await;
    assert_eq!(r[0]["matched"], json!(["text"]), "{r}");
    assert_eq!(
        w.count("select count(*) from memories where embedding is not null")
            .await,
        0
    );
    // listing without a query carries no relevance
    let r = w.recall(json!({"project": "PAY"})).await;
    assert!(r[0].get("rank").is_none() || r[0]["rank"].is_null());
}

/// REST and MCP save and recall the same way: `about` and `supersedes` link, the embedding endpoint embeds,
/// `about` anchors a recall.
#[tokio::test]
async fn rest_saves_and_recalls_like_mcp() {
    let mock = MockEmbed::start().await;
    let w = world_with(Some(mock)).await;
    let (st, v) = w
        .app
        .post(
            &w.a1,
            "/projects/PAY/pantry",
            json!({"key": "old-way", "title": "Old way", "body": "The old way to retry."}),
        )
        .await;
    assert_eq!(st, 200, "{v}");
    let (st, v) = w
        .app
        .post(
            &w.a1,
            "/projects/PAY/pantry",
            json!({"key": "new-way", "title": "New way", "body": "The new way to retry.",
                   "about": ["file:backend:src/pay/mod.rs", "task:PAY-1"], "supersedes": "old-way"}),
        )
        .await;
    assert_eq!(st, 200, "{v}");
    // linked, and embedded on save
    assert_eq!(
        w.count("select count(*) from memory_links l join memories m on m.id = l.memory_id where m.key = 'new-way'")
            .await,
        3
    );
    assert_eq!(
        w.count("select count(*) from memories where key = 'new-way' and embedding is not null")
            .await,
        1
    );
    // recall over REST: the anchor narrows, the superseded memory is gone
    let (st, v) = w
        .app
        .get(
            &w.a2,
            "/projects/PAY/pantry?about=file:backend:src/pay/mod.rs",
        )
        .await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(keys(&v), ["new-way"], "{v}");
    let (_, v) = w.app.get(&w.a2, "/projects/PAY/pantry?q=retry").await;
    assert!(!keys(&v).contains(&"old-way".to_string()), "{v}");
    assert!(keys(&v).contains(&"new-way".to_string()), "{v}");
}

/// The scheduled embedding: dirty memories (saved over REST or by `complete`) get vectors without a recall.
#[tokio::test]
async fn dirty_memories_are_embedded_on_a_schedule() {
    let mock = MockEmbed::start().await;
    let w = world_with(Some(mock)).await;
    w.remember("PAY", "one", "One", "First.", json!({})).await;
    w.remember("SHOP", "two", "Two", "Second.", json!({})).await;
    exec(&w.app.state.db, "update memories set embedded_at = null").await;
    let n = corntchap::memory_links::embed_pending(&w.app.state.db, &w.app.state.config.kg).await;
    assert_eq!(n, 2);
    assert_eq!(
        w.count("select count(*) from memories where embedded_at is null or embedding is null")
            .await,
        0
    );
    // nothing dirty: nothing to do
    assert_eq!(
        corntchap::memory_links::embed_pending(&w.app.state.db, &w.app.state.config.kg).await,
        0
    );
}
