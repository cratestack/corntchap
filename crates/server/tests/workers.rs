//! Workers: pools of cooks minted by a signing key, and the signature scheme itself.
mod common;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use common::TestApp;
use corntchap::{admin, workers::signing_string};
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{Value, json};

// ---- the test vector (docs/plans/workers.md, "Test vector"): every signer must reproduce it ----

/// The private key: the 32 bytes 00 01 02 ... 1f.
const VECTOR_SEED_HEX: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
const VECTOR_PUBLIC_HEX: &str = "03a107bff3ce10be1d70dd18e74bc09967e4d6309ba50d5f1ddc8664125531b8";
const VECTOR_METHOD: &str = "POST";
/// The server identity (host of the server URL) and the path relative to the API root.
const VECTOR_HOST: &str = "corn.example.com";
const VECTOR_PATH: &str = "/workers/mint";
const VECTOR_POOL: &str = "farm";
const VECTOR_TS: i64 = 1_700_000_000;
const VECTOR_NONCE: &str = "n0nce-abc123";
const VECTOR_BODY: &str = r#"{"worker":"3"}"#;
/// sha256 of VECTOR_BODY.
const VECTOR_BODY_SHA256: &str = "c42e574057cff1aad8ee6273ac719a6c5c70cf6e338516300eeeaf34da7819b0";
const VECTOR_SIG_HEX: &str = "ecdcf6e65b13b7aab6b5e3230ebc91ac8e9aa2c7fd99b1b858724957823661aa92d85e264b28855200f2b7228508800bba4731bbfd065ad15f1366872a88fb04";

fn vector_message() -> String {
    signing_string(
        VECTOR_METHOD,
        VECTOR_HOST,
        VECTOR_PATH,
        VECTOR_POOL,
        VECTOR_TS,
        VECTOR_NONCE,
        VECTOR_BODY.as_bytes(),
    )
}

#[test]
fn the_test_vector_signs_the_same_everywhere() {
    let seed: [u8; 32] = hex::decode(VECTOR_SEED_HEX).unwrap().try_into().unwrap();
    let key = SigningKey::from_bytes(&seed);
    assert_eq!(
        hex::encode(key.verifying_key().to_bytes()),
        VECTOR_PUBLIC_HEX
    );
    let message = vector_message();
    assert_eq!(
        message,
        format!(
            "corntchap-worker-v1\nPOST\ncorn.example.com\n/workers/mint\nfarm\n1700000000\nn0nce-abc123\n{VECTOR_BODY_SHA256}"
        )
    );
    let sig = key.sign(message.as_bytes()).to_bytes();
    assert_eq!(hex::encode(sig), VECTOR_SIG_HEX);
    // and the server accepts exactly that
    assert!(corntchap::workers::verify(
        &key.verifying_key().to_bytes(),
        &message,
        &sig
    ));
    let header = format!(
        "CT-Ed25519 pool={VECTOR_POOL},ts={VECTOR_TS},nonce={VECTOR_NONCE},sig={}",
        URL_SAFE_NO_PAD.encode(sig)
    );
    let parsed = corntchap::workers::parse_authorization(&header).unwrap();
    assert_eq!(parsed.sig, sig.to_vec());
}

// ---- the server ----

const SEED: [u8; 32] = [7; 32];

fn key() -> SigningKey {
    SigningKey::from_bytes(&SEED)
}

struct W {
    app: TestApp,
    root: String,
}

async fn world() -> W {
    let app = common::start(false).await;
    let (_, tok) = admin::init_admin(&app.state.db, Some("octo"))
        .await
        .unwrap();
    let root = tok.unwrap();
    app.post(&root, "/teams", json!({"name": "acme"})).await;
    app.post(&root, "/teams", json!({"name": "other"})).await;
    for (team, key) in [("acme", "PAY"), ("acme", "OPS"), ("other", "ZZZ")] {
        app.post(
            &root,
            "/projects",
            json!({"team": team, "key": key, "name": key}),
        )
        .await;
    }
    W { app, root }
}

impl W {
    async fn pool(&self, name: &str, max_workers: i64) -> (u16, Value) {
        self.app
            .post(
                &self.root,
                "/worker-pools",
                json!({"name": name, "team": "acme", "pot": "PAY",
                       "public_key": URL_SAFE_NO_PAD.encode(key().verifying_key().to_bytes()),
                       "max_workers": max_workers, "max_leases": 2}),
            )
            .await
    }

    /// A signed request. `tweak` may change the pieces before they are signed or sent.
    async fn signed(&self, path: &str, pool: &str, body: &str, how: Sign) -> (u16, Value) {
        let now = chrono::Utc::now().timestamp();
        let ts = now + how.ts_shift;
        let nonce = how
            .nonce
            .unwrap_or_else(|| format!("n-{}", uuid::Uuid::new_v4().simple()));
        // what the worker signs: the host of the server URL it was given, the path from the API root
        let host = how.signed_host.map(String::from).unwrap_or_else(|| {
            corntchap::workers::server_identity(&self.app.base).expect("a base URL has a host")
        });
        let signed_path = how
            .signed_path
            .unwrap_or_else(|| corntchap::workers::api_path(path));
        let message = signing_string(
            "POST",
            &host,
            signed_path,
            pool,
            ts,
            &nonce,
            body.as_bytes(),
        );
        let signer = how.signer.unwrap_or_else(key);
        let sig = URL_SAFE_NO_PAD.encode(signer.sign(message.as_bytes()).to_bytes());
        let header = format!("CT-Ed25519 pool={pool},ts={ts},nonce={nonce},sig={sig}");
        let sent_body = how.sent_body.unwrap_or(body);
        let r = self
            .app
            .http
            .post(format!("{}{}", self.app.base, path))
            .header("authorization", header)
            .header("content-type", "application/json")
            .body(sent_body.to_string())
            .send()
            .await
            .unwrap();
        let st = r.status().as_u16();
        (st, r.json().await.unwrap_or(Value::Null))
    }

    async fn mint(&self, pool: &str, worker: &str) -> (u16, Value) {
        self.signed(
            "/api/v1/workers/mint",
            pool,
            &json!({"worker": worker}).to_string(),
            Sign::default(),
        )
        .await
    }
}

#[derive(Default)]
struct Sign {
    ts_shift: i64,
    nonce: Option<String>,
    signed_path: Option<&'static str>,
    signed_host: Option<&'static str>,
    signer: Option<SigningKey>,
    sent_body: Option<&'static str>,
}

#[tokio::test]
async fn pool_rules() {
    let w = world().await;
    let (st, v) = w.pool("farm", 3).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(
        (
            v["team"].clone(),
            v["pot"].clone(),
            v["max_workers"].clone(),
            v["workers"].clone()
        ),
        (json!("acme"), json!("PAY"), json!(3), json!(0)),
        "{v}"
    );
    assert_eq!(v["name_prefix"], "farm-");
    assert_eq!(v["agent_kind"], "opencode");
    assert_eq!(v["disabled"], false);
    // the same name: 409
    assert_eq!(w.pool("farm", 3).await.0, 409);
    let good = URL_SAFE_NO_PAD.encode(key().verifying_key().to_bytes());
    let bad = |what: Value| {
        let mut b = json!({"name": "p2", "team": "acme", "pot": "PAY", "public_key": good});
        for (k, v) in what.as_object().unwrap() {
            b[k] = v.clone();
        }
        let (app, root) = (&w.app, w.root.clone());
        async move { app.post(&root, "/worker-pools", b).await.0 }
    };
    assert_eq!(bad(json!({"public_key": "not a key"})).await, 400);
    assert_eq!(bad(json!({"public_key": ""})).await, 400);
    assert_eq!(bad(json!({"agent_kind": "emacs"})).await, 400);
    assert_eq!(bad(json!({"max_workers": 0})).await, 400);
    assert_eq!(bad(json!({"name": "Not Lower"})).await, 400);
    assert_eq!(bad(json!({"name_prefix": "bad prefix!"})).await, 400);
    // a pot of another team, or no such pot
    assert_eq!(bad(json!({"pot": "ZZZ"})).await, 404);
    assert_eq!(bad(json!({"pot": "NOPE"})).await, 404);
    // a person who cannot see the pot cannot make a pool for it
    w.app.add_user("alice").await;
    let alice = admin::operator_token(&w.app.state.db, "alice", None)
        .await
        .unwrap();
    let (st, _) = w
        .app
        .post(
            &alice,
            "/worker-pools",
            json!({"name": "p3", "team": "acme", "pot": "PAY", "public_key": good}),
        )
        .await;
    assert_eq!(st, 404);
    // a cook cannot (it has no say over pools without `manage`)
    let (_, ag) = w
        .app
        .post(
            &w.root,
            "/agents",
            json!({"name": "rita", "kind": "opencode"}),
        )
        .await;
    let (st, _) = w
        .app
        .post(
            ag["token"].as_str().unwrap(),
            "/worker-pools",
            json!({"name": "p4", "team": "acme", "pot": "PAY", "public_key": good}),
        )
        .await;
    assert_eq!(st, 403);
    // listing: the owner sees it, alice does not
    let (_, l) = w.app.get(&w.root, "/worker-pools").await;
    assert_eq!(l.as_array().unwrap().len(), 1);
    let (_, l) = w.app.get(&alice, "/worker-pools").await;
    assert_eq!(l.as_array().unwrap().len(), 0);

    // MCP: create, list, delete
    let r = w
        .app
        .mcp(
            &w.root,
            "create_worker_pool",
            json!({"name": "viamcp", "team": "acme", "pot": "OPS", "public_key": good, "agent_kind": "codex", "name_prefix": "mc-"}),
        )
        .await;
    assert_ne!(r["isError"], true, "{r}");
    let r = w.app.mcp(&w.root, "list_worker_pools", json!({})).await;
    assert_eq!(
        TestApp::payload(&r)["items"].as_array().unwrap().len(),
        2,
        "{r}"
    );
    // a pool with workers is refused unless forced
    let (st, _) = w.mint("farm", "a").await;
    assert_eq!(st, 200);
    let (st, v) = w
        .app
        .rest(&w.root, reqwest::Method::DELETE, "/worker-pools/farm", None)
        .await;
    assert_eq!(st, 409, "{v}");
    let r = w
        .app
        .mcp(
            &w.root,
            "delete_worker_pool",
            json!({"name": "farm", "force": true}),
        )
        .await;
    assert_ne!(r["isError"], true, "{r}");
    assert_eq!(TestApp::payload(&r)["retired"], 1);
    let n: i64 = sqlx::query_scalar(
        "select count(*) from principals where name in ('farm-a', 'farm-a-fire')",
    )
    .fetch_one(&w.app.state.db)
    .await
    .unwrap();
    assert_eq!(n, 0, "its cook and fire went with it");
    let (st, _) = w
        .app
        .rest(
            &w.root,
            reqwest::Method::DELETE,
            "/worker-pools/viamcp",
            None,
        )
        .await;
    assert_eq!(st, 200);
    let (st, _) = w
        .app
        .rest(
            &w.root,
            reqwest::Method::DELETE,
            "/worker-pools/viamcp",
            None,
        )
        .await;
    assert_eq!(st, 404);
}

#[tokio::test]
async fn minting_is_idempotent_and_rotates_the_tokens() {
    let w = world().await;
    assert_eq!(w.pool("farm", 5).await.0, 200);
    let (st, m1) = w.mint("farm", "w1").await;
    assert_eq!(st, 200, "{m1}");
    assert_eq!(
        (&m1["cook"], &m1["fire"]),
        (&json!("farm-w1"), &json!("farm-w1-fire"))
    );
    assert_eq!(
        (&m1["team"], &m1["pot"], &m1["created"]),
        (&json!("acme"), &json!("PAY"), &json!(true))
    );
    let (cook1, fire1) = (
        m1["cook_token"].as_str().unwrap().to_string(),
        m1["fire_token"].as_str().unwrap().to_string(),
    );
    // the cook works, in the pool's team, owned by the pool's owner
    let (st, me) = w.app.get(&cook1, "/me").await;
    assert_eq!(st, 200, "{me}");
    assert_eq!(me["name"], "farm-w1");
    let (_, members) = w.app.get(&w.root, "/teams/acme/members").await;
    assert!(members.to_string().contains("farm-w1"), "{members}");
    // the fire is its own principal, and the cook has one relay target bound to it
    let (st, fme) = w.app.get(&fire1, "/relay/me").await;
    assert_eq!(
        (st, &fme["name"], &fme["owner"]),
        (200, &json!("farm-w1-fire"), &json!("octo")),
        "{fme}"
    );
    let (_, targets) = w.app.get(&w.root, "/agents/farm-w1/wake-targets").await;
    assert_eq!(targets.as_array().unwrap().len(), 1, "{targets}");
    assert_eq!(targets[0]["type"], "relay");
    assert_eq!(targets[0]["fire"], "farm-w1-fire");
    assert_eq!(targets[0]["projects"], json!(["PAY"]));
    // a cook of the pool may take work in its pot (and only its pot)
    // The unscoped cook token (the relay's, for REST such as `station add`) sees what its team sees:
    // OPS is in the same team as PAY, so 200 is right here. The agent gets another token instead.
    app_can_see(&w, &cook1, "PAY", 200).await;
    app_can_see(&w, &cook1, "OPS", 200).await;
    // `mcp_token` (the agent's, written to cook.token) is bound to the pool's pot: it works on that
    // pot's MCP URL only, not on another pot's, on plain /mcp, or on REST.
    let mcp1 = m1["mcp_token"].as_str().unwrap().to_string();
    assert_ne!(mcp1, cook1);
    let call = |path: &'static str, token: String| {
        let (app, base) = (&w.app, w.app.base.clone());
        async move {
            app.http
                .post(format!("{base}{path}"))
                .bearer_auth(token)
                .header("accept", "application/json, text/event-stream")
                .header("MCP-Protocol-Version", "2025-11-25")
                .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                              "params": {"name": "whoami", "arguments": {}}}))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16()
        }
    };
    assert_eq!(call("/mcp/PAY", mcp1.clone()).await, 200, "its own pot");
    assert_eq!(
        call("/mcp/OPS", mcp1.clone()).await,
        401,
        "another pot of the team"
    );
    assert_eq!(call("/mcp", mcp1.clone()).await, 401, "no pot");
    assert_eq!(w.app.get(&mcp1, "/me").await.0, 401, "REST");
    // the event
    let (actor, kind): (String, String) = sqlx::query_as(
        "select a.name, e.kind from events e join principals a on a.id = e.actor_id where e.kind = 'worker.minted'",
    )
    .fetch_one(&w.app.state.db)
    .await
    .unwrap();
    assert_eq!((actor.as_str(), kind.as_str()), ("octo", "worker.minted"));

    // mint again: same names, new tokens, the old ones are dead, still one target
    let (st, m2) = w.mint("farm", "w1").await;
    assert_eq!(st, 200, "{m2}");
    assert_eq!(
        (&m2["cook"], &m2["created"]),
        (&json!("farm-w1"), &json!(false))
    );
    assert_ne!(m2["cook_token"], m1["cook_token"]);
    assert_ne!(m2["fire_token"], m1["fire_token"]);
    assert_eq!(
        w.app.get(&cook1, "/me").await.0,
        401,
        "the old cook token is revoked"
    );
    assert_eq!(
        w.app.get(&fire1, "/relay/me").await.0,
        401,
        "the old fire token is revoked"
    );
    assert_eq!(
        call("/mcp/PAY", mcp1.clone()).await,
        401,
        "the old MCP token is revoked"
    );
    assert_eq!(
        call("/mcp/PAY", m2["mcp_token"].as_str().unwrap().to_string()).await,
        200
    );
    assert_eq!(
        w.app.get(m2["cook_token"].as_str().unwrap(), "/me").await.0,
        200
    );
    let (_, targets) = w.app.get(&w.root, "/agents/farm-w1/wake-targets").await;
    assert_eq!(targets.as_array().unwrap().len(), 1);
    let (_, ws) = w.app.get(&w.root, "/workers?pool=farm").await;
    assert_eq!(ws.as_array().unwrap().len(), 1, "{ws}");
    assert_eq!(
        (&ws[0]["worker"], &ws[0]["cook"], &ws[0]["pot"]),
        (&json!("w1"), &json!("farm-w1"), &json!("PAY"))
    );
    // its fire was used just now: lit
    assert_eq!(
        w.app
            .get(m2["fire_token"].as_str().unwrap(), "/relay/me")
            .await
            .0,
        200
    );
    let (_, ws) = w.app.get(&w.root, "/workers").await;
    assert_eq!(ws[0]["fire_lit"], true, "{ws}");
    // a second worker is another cook and fire
    let (st, m3) = w.mint("farm", "w2").await;
    assert_eq!((st, &m3["cook"]), (200, &json!("farm-w2")), "{m3}");
    // a cook that lost its fire is given one again by the next mint
    sqlx::query("delete from principals where name = 'farm-w2-fire'")
        .execute(&w.app.state.db)
        .await
        .unwrap();
    let (st, m4) = w.mint("farm", "w2").await;
    assert_eq!((st, &m4["fire"]), (200, &json!("farm-w2-fire")), "{m4}");
    assert_eq!(
        w.app
            .get(m4["fire_token"].as_str().unwrap(), "/relay/me")
            .await
            .0,
        200
    );
    // a name somebody else holds is not taken over
    w.app
        .post(
            &w.root,
            "/agents",
            json!({"name": "farm-w9", "kind": "opencode"}),
        )
        .await;
    let (st, v) = w.mint("farm", "w9").await;
    assert_eq!(st, 409, "{v}");
    // bad worker ids
    for bad in ["W1", "a b", "", "-x"] {
        assert_eq!(w.mint("farm", bad).await.0, 400, "{bad:?}");
    }
}

async fn app_can_see(w: &W, token: &str, pot: &str, want: u16) {
    let (st, v) = w.app.get(token, &format!("/projects/{pot}/tasks")).await;
    assert_eq!(st, want, "{pot}: {v}");
}

#[tokio::test]
async fn bad_signatures_are_all_401() {
    let w = world().await;
    assert_eq!(w.pool("farm", 5).await.0, 200);
    let path = "/api/v1/workers/mint";
    let body = r#"{"worker":"w1"}"#;
    let other = SigningKey::from_bytes(&[9; 32]);
    let cases: Vec<(&str, Sign)> = vec![
        (
            "another key",
            Sign {
                signer: Some(other),
                ..Default::default()
            },
        ),
        (
            "a stale timestamp",
            Sign {
                ts_shift: -301,
                ..Default::default()
            },
        ),
        (
            "a timestamp from the future",
            Sign {
                ts_shift: 301,
                ..Default::default()
            },
        ),
        (
            "a body changed after signing",
            Sign {
                sent_body: Some(r#"{"worker":"w2"}"#),
                ..Default::default()
            },
        ),
        (
            "a signature for another path",
            Sign {
                signed_path: Some("/workers/retire"),
                ..Default::default()
            },
        ),
        (
            "a signature for another server",
            Sign {
                signed_host: Some("evil.example.com"),
                ..Default::default()
            },
        ),
    ];
    for (what, how) in cases {
        let (st, v) = w.signed(path, "farm", body, how).await;
        assert_eq!(st, 401, "{what}: {v}");
    }
    // an unknown pool is the same 401
    let (st, _) = w.signed(path, "nope", body, Sign::default()).await;
    assert_eq!(st, 401);
    // the edges of the window are fine
    let (st, v) = w
        .signed(
            path,
            "farm",
            body,
            Sign {
                ts_shift: -290,
                ..Default::default()
            },
        )
        .await;
    assert_eq!(st, 200, "{v}");
    // a nonce is single-use: the same signed request twice
    let nonce = "fixed-nonce-0001".to_string();
    let (st, v) = w
        .signed(
            path,
            "farm",
            body,
            Sign {
                nonce: Some(nonce.clone()),
                ..Default::default()
            },
        )
        .await;
    assert_eq!(st, 200, "{v}");
    let (st, _) = w
        .signed(
            path,
            "farm",
            body,
            Sign {
                nonce: Some(nonce),
                ..Default::default()
            },
        )
        .await;
    assert_eq!(st, 401, "replayed");
    // no or malformed credentials
    for header in [
        "CT-Ed25519 pool=farm",
        "CT-Ed25519 pool=farm,ts=1,nonce=abcdefgh,sig=!!",
        "CT-Ed25519",
    ] {
        let r = w
            .app
            .http
            .post(format!("{}{path}", w.app.base))
            .header("authorization", header)
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 401, "{header}");
    }
    let r = w
        .app
        .http
        .post(format!("{}{path}", w.app.base))
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 401);
    // nothing was minted by the refused ones (only w1, twice)
    let n: i64 = sqlx::query_scalar("select count(*) from workers")
        .fetch_one(&w.app.state.db)
        .await
        .unwrap();
    assert_eq!(n, 1);
}

#[tokio::test]
async fn a_pool_mints_at_most_max_workers() {
    let w = world().await;
    assert_eq!(w.pool("farm", 2).await.0, 200);
    assert_eq!(w.mint("farm", "a").await.0, 200);
    assert_eq!(w.mint("farm", "b").await.0, 200);
    let (st, v) = w.mint("farm", "c").await;
    assert_eq!(st, 409, "{v}");
    assert!(v["message"].as_str().unwrap().contains("full"), "{v}");
    // a worker it has minted already may mint again
    assert_eq!(w.mint("farm", "a").await.0, 200);
    // and retiring one makes room
    let (st, v) = w
        .signed(
            "/api/v1/workers/retire",
            "farm",
            r#"{"worker":"b"}"#,
            Sign::default(),
        )
        .await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(w.mint("farm", "c").await.0, 200);
}

#[tokio::test]
async fn a_disabled_pool_mints_nothing() {
    let w = world().await;
    assert_eq!(w.pool("farm", 2).await.0, 200);
    assert_eq!(w.mint("farm", "a").await.0, 200);
    sqlx::query("update worker_pools set disabled_at = now()")
        .execute(&w.app.state.db)
        .await
        .unwrap();
    let (st, v) = w.mint("farm", "a").await;
    assert_eq!(st, 403, "{v}");
    let (st, _) = w.mint("farm", "b").await;
    assert_eq!(st, 403);
    // retire is refused too
    let (st, _) = w
        .signed(
            "/api/v1/workers/retire",
            "farm",
            r#"{"worker":"a"}"#,
            Sign::default(),
        )
        .await;
    assert_eq!(st, 403);
}

#[tokio::test]
async fn a_person_can_mint_with_their_own_token() {
    let w = world().await;
    // without a pool: a cook and fire of their own
    let (st, m) = w
        .app
        .post(
            &w.root,
            "/workers/mint",
            json!({"team": "acme", "pot": "PAY", "name": "solo"}),
        )
        .await;
    assert_eq!(st, 200, "{m}");
    assert_eq!(
        (&m["cook"], &m["fire"], &m["pool"]),
        (&json!("solo"), &json!("solo-fire"), &Value::Null)
    );
    assert_eq!(
        w.app.get(m["cook_token"].as_str().unwrap(), "/me").await.0,
        200
    );
    assert_eq!(
        w.app
            .get(m["fire_token"].as_str().unwrap(), "/relay/me")
            .await
            .0,
        200
    );
    let (_, targets) = w.app.get(&w.root, "/agents/solo/wake-targets").await;
    assert_eq!(targets[0]["fire"], "solo-fire");
    // again: rotates
    let (st, m2) = w
        .app
        .post(
            &w.root,
            "/workers/mint",
            json!({"team": "acme", "pot": "PAY", "name": "solo"}),
        )
        .await;
    assert_eq!((st, &m2["created"]), (200, &json!(false)), "{m2}");
    assert_eq!(
        w.app.get(m["cook_token"].as_str().unwrap(), "/me").await.0,
        401
    );
    // listed with no pool
    let (_, ws) = w.app.get(&w.root, "/workers").await;
    assert_eq!(ws[0]["pool"], Value::Null, "{ws}");
    assert_eq!(ws[0]["team"], "acme");
    // a pot of another team than the one named
    let (st, _) = w
        .app
        .post(
            &w.root,
            "/workers/mint",
            json!({"team": "other", "pot": "PAY", "name": "x"}),
        )
        .await;
    assert_eq!(st, 404);
    // missing pieces
    for b in [
        json!({"team": "acme", "pot": "PAY"}),
        json!({"pot": "PAY", "name": "x"}),
        json!({}),
    ] {
        assert_eq!(w.app.post(&w.root, "/workers/mint", b).await.0, 400);
    }
    // a person who cannot see the pot
    w.app.add_user("alice").await;
    let alice = admin::operator_token(&w.app.state.db, "alice", None)
        .await
        .unwrap();
    let (st, _) = w
        .app
        .post(
            &alice,
            "/workers/mint",
            json!({"team": "acme", "pot": "PAY", "name": "al"}),
        )
        .await;
    assert_eq!(st, 404);
    // a pool they own can be used with a token: no key needed
    assert_eq!(w.pool("farm", 3).await.0, 200);
    let (st, m) = w
        .app
        .post(
            &w.root,
            "/workers/mint",
            json!({"pool": "farm", "worker": "p1"}),
        )
        .await;
    assert_eq!((st, &m["cook"]), (200, &json!("farm-p1")), "{m}");
    // but not somebody else's
    let (st, _) = w
        .app
        .post(
            &alice,
            "/workers/mint",
            json!({"pool": "farm", "worker": "p2"}),
        )
        .await;
    assert_eq!(st, 404);
    // a fire token cannot mint
    let (st, _) = w
        .app
        .post(
            m["fire_token"].as_str().unwrap(),
            "/workers/mint",
            json!({"team": "acme", "pot": "PAY", "name": "z"}),
        )
        .await;
    assert_eq!(st, 403);
}

#[tokio::test]
async fn retiring_removes_the_cook_and_the_fire() {
    let w = world().await;
    assert_eq!(w.pool("farm", 3).await.0, 200);
    let (_, m) = w.mint("farm", "a").await;
    let cook = m["cook_token"].as_str().unwrap().to_string();
    // it holds a task: retiring releases it
    w.app
        .post(&w.root, "/projects/PAY/tasks", json!({"title": "work"}))
        .await;
    let (st, c) = w
        .app
        .post(&cook, "/projects/PAY/claim-next", json!({}))
        .await;
    assert_eq!(st, 200, "{c}");
    let (st, v) = w
        .signed(
            "/api/v1/workers/retire",
            "farm",
            r#"{"worker":"a"}"#,
            Sign::default(),
        )
        .await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(
        (&v["cook"], &v["fire"]),
        (&json!("farm-a"), &json!("farm-a-fire"))
    );
    let n: i64 = sqlx::query_scalar(
        "select (select count(*) from principals where name like 'farm-a%') + (select count(*) from workers)
              + (select count(*) from tasks where status = 'claimed')",
    )
    .fetch_one(&w.app.state.db)
    .await
    .unwrap();
    assert_eq!(n, 0);
    assert_eq!(w.app.get(&cook, "/me").await.0, 401);
    // not there any more
    let (st, _) = w
        .signed(
            "/api/v1/workers/retire",
            "farm",
            r#"{"worker":"a"}"#,
            Sign::default(),
        )
        .await;
    assert_eq!(st, 404);
    // and it can come back
    let (st, m) = w.mint("farm", "a").await;
    assert_eq!((st, &m["created"]), (200, &json!(true)), "{m}");
    // by a person, pool or no pool
    let (st, _) = w
        .app
        .post(
            &w.root,
            "/workers/retire",
            json!({"pool": "farm", "worker": "a"}),
        )
        .await;
    assert_eq!(st, 200);
    w.app
        .post(
            &w.root,
            "/workers/mint",
            json!({"team": "acme", "pot": "PAY", "name": "solo"}),
        )
        .await;
    let (st, _) = w
        .app
        .post(&w.root, "/workers/retire", json!({"name": "solo"}))
        .await;
    assert_eq!(st, 200);
    let (_, ws) = w.app.get(&w.root, "/workers").await;
    assert_eq!(ws.as_array().unwrap().len(), 0, "{ws}");
}

#[tokio::test]
async fn a_pool_whose_owner_left_the_team_or_was_disabled_mints_nothing() {
    let w = world().await;
    w.app.add_user("alice").await;
    let alice = admin::operator_token(&w.app.state.db, "alice", None)
        .await
        .unwrap();
    let (st, v) = w
        .app
        .post(
            &w.root,
            "/teams/acme/members",
            json!({"principal": "alice"}),
        )
        .await;
    assert_eq!(st, 200, "{v}");
    let (st, v) = w
        .app
        .post(
            &alice,
            "/worker-pools",
            json!({"name": "afarm", "team": "acme", "pot": "PAY",
                   "public_key": URL_SAFE_NO_PAD.encode(key().verifying_key().to_bytes())}),
        )
        .await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(w.mint("afarm", "a").await.0, 200);
    // alice leaves the team: the pool's key mints nothing more (403, not the 401 of a bad signature)
    let (st, v) = w
        .app
        .rest(
            &w.root,
            reqwest::Method::DELETE,
            "/teams/acme/members/alice",
            None,
        )
        .await;
    assert_eq!(st, 200, "{v}");
    let (st, v) = w.mint("afarm", "a").await;
    assert_eq!(st, 403, "{v}");
    let (st, _) = w.mint("afarm", "b").await;
    assert_eq!(st, 403);
    // back in the team it works again; disabled it does not
    w.app
        .post(
            &w.root,
            "/teams/acme/members",
            json!({"principal": "alice"}),
        )
        .await;
    assert_eq!(w.mint("afarm", "a").await.0, 200);
    sqlx::query("update principals set disabled_at = now() where name = 'alice'")
        .execute(&w.app.state.db)
        .await
        .unwrap();
    let (st, v) = w.mint("afarm", "a").await;
    assert_eq!(st, 403, "{v}");
    // an admin can still clean the pool up, workers and all
    let (st, v) = w
        .app
        .rest(
            &w.root,
            reqwest::Method::DELETE,
            "/worker-pools/afarm?force=true",
            None,
        )
        .await;
    assert_eq!((st, &v["retired"]), (200, &json!(1)), "{v}");
    let n: i64 = sqlx::query_scalar("select count(*) from principals where name like 'afarm-a%'")
        .fetch_one(&w.app.state.db)
        .await
        .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn a_mint_leaves_the_relay_targets_the_owner_added() {
    let w = world().await;
    assert_eq!(w.pool("farm", 3).await.0, 200);
    let (st, m) = w.mint("farm", "w1").await;
    assert_eq!(st, 200, "{m}");
    // the owner gives the cook another relay target by hand
    let (st, v) = w
        .app
        .post(
            &w.root,
            "/agents/farm-w1/wake-targets",
            json!({"type": "relay", "projects": ["OPS"]}),
        )
        .await;
    assert_eq!(st, 200, "{v}");
    let (st, m) = w.mint("farm", "w1").await;
    assert_eq!(st, 200, "{m}");
    let (_, targets) = w.app.get(&w.root, "/agents/farm-w1/wake-targets").await;
    let t = targets.as_array().unwrap();
    assert_eq!(t.len(), 2, "{targets}");
    assert!(
        t.iter()
            .any(|x| x["fire"].is_null() && x["projects"] == json!(["OPS"])),
        "the hand-made target is untouched: {targets}"
    );
    assert!(t.iter().any(|x| x["fire"] == "farm-w1-fire"), "{targets}");
}
