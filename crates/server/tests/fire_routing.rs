//! One station, one fire: a wake for a station (or a cook's relay targets) bound to a fire reaches
//! only that fire; everything unbound still goes to every fire of the owner.
mod common;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use common::TestApp;
use corntchap::{admin, stations};
use futures::StreamExt;
use serde_json::{Value, json};

struct World {
    app: TestApp,
    root: String,
    doug: String,
}

async fn world() -> World {
    let app = common::start(true).await;
    let (_, tok) = admin::init_admin(&app.state.db, Some("octo"))
        .await
        .unwrap();
    let root = tok.unwrap();
    app.post(&root, "/teams", json!({"name": "acme"})).await;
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
            json!({"name": "doug", "kind": "opencode", "runtime": "local", "max_leases": 5}),
        )
        .await;
    let doug = ag["token"].as_str().unwrap().to_string();
    app.post(&root, "/teams/acme/members", json!({"principal": "doug"}))
        .await;
    World { app, root, doug }
}

struct Fire {
    name: String,
    token: String,
    id: String,
}

impl World {
    async fn fire(&self, name: &str) -> Fire {
        let (st, r) = self
            .app
            .post(&self.root, "/relays", json!({"name": name}))
            .await;
        assert_eq!(st, 200, "{r}");
        let token = r["token"].as_str().unwrap().to_string();
        let (st, me) = self.app.get(&token, "/relay/me").await;
        assert_eq!(st, 200, "{me}");
        assert_eq!(me["name"], name);
        assert_eq!(me["owner"], "octo");
        Fire {
            name: name.into(),
            token,
            id: me["id"].as_str().unwrap().to_string(),
        }
    }

    /// A session of doug (or another cook), optionally bound to a fire.
    async fn station(&self, session: &str, fire: Option<&str>) -> String {
        let mut b = json!({"project": "PAY", "runtime": "opencode", "session": session});
        if let Some(f) = fire {
            b["fire"] = json!(f);
        }
        let (st, v) = self.app.post(&self.doug, "/stations", b).await;
        assert_eq!(st, 200, "{v}");
        v["id"].as_str().unwrap().to_string()
    }

    async fn target(&self, fire: Option<&str>) {
        let mut b = json!({"type": "relay"});
        if let Some(f) = fire {
            b["fire"] = json!(f);
        }
        let (st, v) = self
            .app
            .post(&self.root, "/agents/doug/wake-targets", b)
            .await;
        assert_eq!(st, 200, "{v}");
    }

    /// The owner's message to doug (or one of its stations): a wake.
    async fn message(&self, to: &str) -> Value {
        let r = self
            .app
            .mcp(
                &self.root,
                "pass",
                json!({"project": "PAY", "message": "ping", "to": to}),
            )
            .await;
        assert_ne!(r["isError"], true, "{r}");
        self.last_wake().await
    }

    async fn last_wake(&self) -> Value {
        sqlx::query_scalar(
            "select payload from events where kind = 'wake' order by seq desc limit 1",
        )
        .fetch_one(&self.app.state.db)
        .await
        .unwrap()
    }
}

/// An open relay stream, collecting what it receives.
struct Tap(Arc<Mutex<String>>);

impl Tap {
    async fn open(app: &TestApp, fire: &Fire, last_event_id: Option<&str>) -> Tap {
        let mut r = app
            .http
            .get(format!("{}/api/v1/relay/stream", app.base))
            .bearer_auth(&fire.token);
        if let Some(id) = last_event_id {
            r = r.header("last-event-id", id);
        }
        let resp = r.send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let text = Arc::new(Mutex::new(String::new()));
        let sink = text.clone();
        tokio::spawn(async move {
            let mut s = resp.bytes_stream();
            while let Some(Ok(c)) = s.next().await {
                sink.lock().unwrap().push_str(&String::from_utf8_lossy(&c));
            }
        });
        // the first frame is the ping: connected
        let t = Tap(text);
        t.wait("event: ping", Duration::from_secs(5)).await;
        t
    }
    async fn wait(&self, what: &str, within: Duration) -> bool {
        let end = tokio::time::Instant::now() + within;
        while tokio::time::Instant::now() < end {
            if self.0.lock().unwrap().contains(what) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        false
    }
    async fn got_wake(&self) -> bool {
        self.wait("event: wake", Duration::from_secs(8)).await
    }
    async fn stays_quiet(&self) -> bool {
        !self.wait("event: wake", Duration::from_millis(1800)).await
    }
}

#[tokio::test]
async fn a_bound_station_is_woken_only_through_its_fire() {
    let w = world().await;
    let (fa, fb) = (w.fire("fa").await, w.fire("fb").await);
    // a legacy target that would broadcast, and a station bound to fa
    w.target(None).await;
    let s1 = w.station("ses_1", Some("fa")).await;
    let (ta, tb) = (
        Tap::open(&w.app, &fa, None).await,
        Tap::open(&w.app, &fb, None).await,
    );
    let wake = w.message(&s1).await;
    assert_eq!(wake["fires"], json!([fa.id]), "{wake}");
    assert_eq!(wake["station"]["fire"], json!(fa.id), "{wake}");
    assert!(ta.got_wake().await, "the bound fire gets the wake");
    assert!(tb.stays_quiet().await, "another fire does not");
    // replay from the start is filtered the same way
    let (ra, rb) = (
        Tap::open(&w.app, &fa, Some("0")).await,
        Tap::open(&w.app, &fb, Some("0")).await,
    );
    assert!(ra.got_wake().await, "fa replays it");
    assert!(rb.stays_quiet().await, "fb does not replay it");
    // the station says which fire serves it, lit: fa's relay stream is open
    let (_, list) = w.app.get(&w.doug, "/stations").await;
    assert_eq!(list[0]["fire"], "fa");
    assert_eq!(list[0]["fire_lit"], true);
}

#[tokio::test]
async fn unbound_wakes_still_reach_every_fire() {
    let w = world().await;
    let (fa, fb) = (w.fire("fa").await, w.fire("fb").await);
    w.target(None).await;
    let s1 = w.station("ses_1", None).await;
    let (ta, tb) = (
        Tap::open(&w.app, &fa, None).await,
        Tap::open(&w.app, &fb, None).await,
    );
    let wake = w.message(&s1).await;
    assert!(wake["fires"].is_null(), "{wake}");
    assert!(wake["station"]["fire"].is_null(), "{wake}");
    assert!(ta.got_wake().await && tb.got_wake().await);
    // an event written before routing existed (no `fires` at all) is a broadcast too
    sqlx::query(
        "insert into events (project_id, kind, actor_id, payload)
         select pr.id, 'wake', a.id, jsonb_build_object('agent', 'doug', 'agent_id', a.id, 'project', 'PAY')
         from projects pr, principals a where pr.key = 'PAY' and a.name = 'doug'",
    )
    .execute(&w.app.state.db)
    .await
    .unwrap();
    let before = ta.0.lock().unwrap().matches("event: wake").count();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(ta.0.lock().unwrap().matches("event: wake").count() > before);
    assert!(tb.0.lock().unwrap().matches("event: wake").count() > before);
}

#[tokio::test]
async fn a_cook_without_a_station_is_woken_through_its_targets_fires() {
    let w = world().await;
    let (fa, fb) = (w.fire("fa").await, w.fire("fb").await);
    w.target(Some("fa")).await;
    let (ta, tb) = (
        Tap::open(&w.app, &fa, None).await,
        Tap::open(&w.app, &fb, None).await,
    );
    let wake = w.message("doug").await;
    assert_eq!(wake["fires"], json!([fa.id]), "{wake}");
    assert!(ta.got_wake().await);
    assert!(tb.stays_quiet().await);
    // a second target on another fire: both
    w.target(Some("fb")).await;
    let wake = w.message("doug").await;
    let mut both = vec![fa.id.clone(), fb.id.clone()];
    both.sort();
    assert_eq!(wake["fires"], json!(both), "{wake}");
    // one unbound target makes it a broadcast again
    w.target(None).await;
    let wake = w.message("doug").await;
    assert!(wake["fires"].is_null(), "{wake}");
}

#[tokio::test]
async fn message_wakes_follow_the_station_they_name_or_the_main_one() {
    let w = world().await;
    let (fa, fb) = (w.fire("fa").await, w.fire("fb").await);
    let s1 = w.station("ses_1", Some("fa")).await;
    let s2 = w.station("ses_2", Some("fb")).await;
    let (st, _) = w
        .app
        .post(&w.doug, &format!("/stations/{s2}/main"), json!({}))
        .await;
    assert_eq!(st, 200);
    // to the cook: its main station answers, through its own fire
    let wake = w.message("doug").await;
    assert_eq!(wake["station"]["id"], json!(s2), "{wake}");
    assert_eq!(wake["fires"], json!([fb.id]));
    // to one session: that session's fire
    let wake = w.message(&s1).await;
    assert_eq!(wake["fires"], json!([fa.id]));
    // binding it elsewhere moves its wakes
    let (st, v) = w
        .app
        .post(
            &w.root,
            &format!("/stations/{s1}/fire"),
            json!({"fire": "fb"}),
        )
        .await;
    assert_eq!((st, &v["fire"]), (200, &json!("fb")), "{v}");
    assert_eq!(w.message(&s1).await["fires"], json!([fb.id]));
    // and unbinding makes it a broadcast (no target: nothing narrows it)
    let (st, v) = w
        .app
        .post(&w.root, &format!("/stations/{s1}/fire"), json!({}))
        .await;
    assert_eq!((st, &v["fire"]), (200, &Value::Null), "{v}");
    assert!(w.message(&s1).await["fires"].is_null());
    // the MCP tool does the same
    let r = w
        .app
        .mcp(&w.root, "set_station_fire", json!({"id": s1, "fire": "fa"}))
        .await;
    assert_ne!(r["isError"], true, "{r}");
    assert_eq!(TestApp::payload(&r)["fire"], "fa");
}

#[tokio::test]
async fn only_a_fire_of_the_cooks_owner_that_is_on_may_serve_it() {
    let w = world().await;
    let _fa = w.fire("fa").await;
    let fb = w.fire("fb").await;
    // somebody else's fire
    w.app.add_user("alice").await;
    let alice = admin::operator_token(&w.app.state.db, "alice", None)
        .await
        .unwrap();
    let (st, v) = w.app.post(&alice, "/relays", json!({"name": "af"})).await;
    assert_eq!(st, 200, "{v}");

    let (st, v) = w
        .app
        .post(
            &w.doug,
            "/stations",
            json!({"project": "PAY", "runtime": "opencode", "session": "x", "fire": "af"}),
        )
        .await;
    assert_eq!(st, 404, "{v}");
    let s1 = w.station("ses_1", None).await;
    let (st, _) = w
        .app
        .post(
            &w.root,
            &format!("/stations/{s1}/fire"),
            json!({"fire": "af"}),
        )
        .await;
    assert_eq!(st, 404);
    let (st, _) = w
        .app
        .post(
            &w.root,
            &format!("/stations/{s1}/fire"),
            json!({"fire": "nope"}),
        )
        .await;
    assert_eq!(st, 404);
    let (st, _) = w
        .app
        .post(
            &w.root,
            "/agents/doug/wake-targets",
            json!({"type": "relay", "fire": "af"}),
        )
        .await;
    assert_eq!(st, 404);
    // only a relay target has a fire
    let (st, _) = w
        .app
        .post(
            &w.root,
            "/agents/doug/wake-targets",
            json!({"type": "webhook", "fire": "fa"}),
        )
        .await;
    assert_eq!(st, 400);
    // a fire that was put out serves nothing new
    let (st, _) = w.app.post(&w.root, "/agents/fb/disable", json!({})).await;
    assert_eq!(st, 200);
    let (st, v) = w
        .app
        .post(
            &w.root,
            &format!("/stations/{s1}/fire"),
            json!({"fire": "fb"}),
        )
        .await;
    assert_eq!(st, 400, "{v}");
    let _ = fb;
    // the cook cannot bind someone else's station, a stranger cannot bind anything
    let (st, _) = w
        .app
        .post(
            &alice,
            &format!("/stations/{s1}/fire"),
            json!({"fire": "af"}),
        )
        .await;
    assert_eq!(st, 404);
}

#[tokio::test]
async fn deleting_a_fire_unbinds_what_it_served() {
    let w = world().await;
    let fa = w.fire("fa").await;
    let _fb = w.fire("fb").await;
    let s1 = w.station("ses_1", Some("fa")).await;
    w.target(Some("fa")).await;
    let r = w
        .app
        .mcp(&w.root, "delete_fire", json!({"name": "fa"}))
        .await;
    assert_ne!(r["isError"], true, "{r}");
    let (bound,): (i64,) = sqlx::query_as(
        "select (select count(*) from stations where fire_id is not null)
              + (select count(*) from wake_targets where fire_id is not null)",
    )
    .fetch_one(&w.app.state.db)
    .await
    .unwrap();
    assert_eq!(bound, 0);
    // the station is still there, served by any fire again
    let wake = w.message(&s1).await;
    assert!(wake["fires"].is_null(), "{wake}");
    assert!(wake["station"]["fire"].is_null());
    let _ = fa;
}

#[tokio::test]
async fn a_station_whose_fire_is_lit_is_woken_first() {
    let w = world().await;
    let (fa, fb) = (w.fire("fa").await, w.fire("fb").await);
    // the main station sits on the dark fire; the lit one has a younger station
    let dark = w.station("ses_dark", Some("fb")).await;
    let lit = w.station("ses_lit", Some("fa")).await;
    let any = w.station("ses_any", None).await;
    let (st, _) = w
        .app
        .post(&w.doug, &format!("/stations/{dark}/main"), json!({}))
        .await;
    assert_eq!(st, 200);
    sqlx::query("update principals set last_seen_at = now() where id = $1")
        .bind(uuid::Uuid::parse_str(&fa.id).unwrap())
        .execute(&w.app.state.db)
        .await
        .unwrap();
    sqlx::query("update principals set last_seen_at = now() - interval '1 hour' where id = $1")
        .bind(uuid::Uuid::parse_str(&fb.id).unwrap())
        .execute(&w.app.state.db)
        .await
        .unwrap();
    let (agent, project): (uuid::Uuid, uuid::Uuid) = sqlx::query_as(
        "select a.id, pr.id from principals a, projects pr where a.name = 'doug' and pr.key = 'PAY'",
    )
    .fetch_one(&w.app.state.db)
    .await
    .unwrap();
    let pick = || async {
        sqlx::query("update stations set last_woken_at = null")
            .execute(&w.app.state.db)
            .await
            .unwrap();
        let mut c = w.app.state.db.acquire().await.unwrap();
        let (_, st) = stations::pick_for_wake(&mut c, agent, project)
            .await
            .unwrap();
        st.expect("a station")
    };
    let picked = pick().await;
    assert_eq!(picked["id"], json!(lit), "lit fire first: {picked}");
    assert_eq!(picked["fire"], json!(fa.id));
    // the fire goes dark too: the unbound station (any fire serves it) before the dark ones
    sqlx::query("update principals set last_seen_at = now() - interval '1 hour' where id = $1")
        .bind(uuid::Uuid::parse_str(&fa.id).unwrap())
        .execute(&w.app.state.db)
        .await
        .unwrap();
    assert_eq!(pick().await["id"], json!(any));
}

/// A worker of the owner: its cook and its own (dedicated) fire. Returns the fire and the cook's token.
async fn worker(w: &World, name: &str) -> (Fire, String) {
    let (st, m) = w
        .app
        .post(
            &w.root,
            "/workers/mint",
            json!({"team": "acme", "pot": "PAY", "name": name}),
        )
        .await;
    assert_eq!(st, 200, "{m}");
    let token = m["fire_token"].as_str().unwrap().to_string();
    let (_, me) = w.app.get(&token, "/relay/me").await;
    (
        Fire {
            name: format!("{name}-fire"),
            token,
            id: me["id"].as_str().unwrap().to_string(),
        },
        m["cook_token"].as_str().unwrap().to_string(),
    )
}

async fn report(
    w: &World,
    fire: &Fire,
    agent: &str,
    exit: i32,
    station: Option<&str>,
) -> (u16, Value) {
    let mut b = json!({"agent": agent, "project": "PAY", "event": "finished", "exit_code": exit});
    if let Some(s) = station {
        b["station"] = json!(s);
    }
    w.app.post(&fire.token, "/relay/runs", b).await
}

#[tokio::test]
async fn a_first_successful_run_adopts_an_unbound_station_that_was_woken_through_the_fire() {
    let w = world().await;
    let (fa, fb) = (w.fire("fa").await, w.fire("fb").await);
    // doug's unbound relay target: its wakes are a broadcast to the owner's fires
    w.target(None).await;
    let s1 = w.station("ses_1", None).await;
    let bound = || async {
        let (_, list) = w.app.get(&w.doug, "/stations").await;
        list[0]["fire"].clone()
    };
    // no wake has named the station yet: nothing to adopt, whatever the exit code
    let (st, v) = report(&w, &fa, "doug", 0, Some(&s1)).await;
    assert_eq!((st, &v["adopted"]), (200, &json!(false)), "{v}");
    assert_eq!(bound().await, Value::Null);
    // a wake names it (broadcast)
    let wake = w.message(&s1).await;
    assert!(wake["fires"].is_null(), "{wake}");
    // a failed run binds nothing; neither does one that names no station
    assert_eq!(
        report(&w, &fa, "doug", 1, Some(&s1)).await.1["adopted"],
        false
    );
    assert_eq!(bound().await, Value::Null);
    let (st, _) = report(&w, &fa, "doug", 0, None).await;
    assert_eq!(st, 200);
    assert_eq!(bound().await, Value::Null);
    // the first success binds it; a later one from another fire does not move it
    assert_eq!(
        report(&w, &fa, "doug", 0, Some(&s1)).await.1["adopted"],
        true
    );
    assert_eq!(bound().await, json!("fa"));
    assert_eq!(
        report(&w, &fb, "doug", 0, Some(&s1)).await.1["adopted"],
        false
    );
    assert_eq!(bound().await, json!("fa"));
    // a fire adopts only stations of its own owner
    w.app.add_user("alice").await;
    let alice = admin::operator_token(&w.app.state.db, "alice", None)
        .await
        .unwrap();
    let (_, r) = w.app.post(&alice, "/relays", json!({"name": "af"})).await;
    let af = Fire {
        name: "af".into(),
        token: r["token"].as_str().unwrap().into(),
        id: String::new(),
    };
    let s2 = w.station("ses_2", None).await;
    let (st, _) = report(&w, &af, "doug", 0, Some(&s2)).await;
    assert_eq!(st, 404, "alice's fire does not know doug");
    let _ = af.name;
}

#[tokio::test]
async fn a_wake_routed_elsewhere_gives_a_fire_no_claim_on_the_station() {
    let w = world().await;
    let (fa, fb) = (w.fire("fa").await, w.fire("fb").await);
    // the wake lists fa only (a target bound to it), so fb has no claim on the unbound station
    w.target(Some("fa")).await;
    let s1 = w.station("ses_1", None).await;
    let wake = w.message(&s1).await;
    assert_eq!(wake["fires"], json!([fa.id]), "{wake}");
    assert_eq!(
        report(&w, &fb, "doug", 0, Some(&s1)).await.1["adopted"],
        false
    );
    assert_eq!(
        report(&w, &fa, "doug", 0, Some(&s1)).await.1["adopted"],
        true
    );
}

#[tokio::test]
async fn a_workers_fire_gets_only_what_lists_it() {
    let w = world().await;
    let fa = w.fire("fa").await;
    let (wf, wk_cook) = worker(&w, "wk").await;
    w.target(None).await;
    let s1 = w.station("ses_1", None).await;
    let (ta, tw) = (
        Tap::open(&w.app, &fa, None).await,
        Tap::open(&w.app, &wf, None).await,
    );
    // a broadcast wake for the owner's cook: the ordinary fire gets it, the worker's does not
    let wake = w.message(&s1).await;
    assert!(wake["fires"].is_null(), "{wake}");
    assert!(ta.got_wake().await);
    assert!(tw.stays_quiet().await, "a dedicated fire gets no broadcast");
    // nor a replay of the broadcast
    let rw = Tap::open(&w.app, &wf, Some("0")).await;
    assert!(
        rw.stays_quiet().await,
        "a dedicated fire replays no broadcast"
    );
    let ra = Tap::open(&w.app, &fa, Some("0")).await;
    assert!(ra.got_wake().await);
    // a wake for the worker's own cook lists its fire: it gets that one, the other fire does not
    let wake = w.message("wk").await;
    assert_eq!(wake["fires"], json!([wf.id]), "{wake}");
    assert!(tw.got_wake().await);
    let seen = ta.0.lock().unwrap().matches("event: wake").count();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(ta.0.lock().unwrap().matches("event: wake").count(), seen);
    // the worker's fire cannot report a run, or adopt a session, of the owner's other cooks
    assert_eq!(report(&w, &wf, "doug", 0, Some(&s1)).await.0, 404);
    let (_, list) = w.app.get(&w.doug, "/stations").await;
    assert_eq!(list[0]["fire"], Value::Null);
    // its cook may point its sessions at its own fire only
    let reg = |fire: &'static str| {
        let (app, tok) = (&w.app, wk_cook.clone());
        async move {
            app.post(
                &tok,
                "/stations",
                json!({"project": "PAY", "runtime": "opencode", "session": "ses_w", "fire": fire}),
            )
            .await
        }
    };
    assert_eq!(reg("fa").await.0, 403, "not the owner's other fire");
    let (st, v) = reg("wk-fire").await;
    assert_eq!((st, &v["fire"]), (200, &json!("wk-fire")), "{v}");
    // and its own run reports count
    assert_eq!(report(&w, &wf, "wk", 0, None).await.0, 200);
}

#[tokio::test]
async fn registering_with_the_unbind_marker_unbinds_a_bound_station() {
    let w = world().await;
    let _fa = w.fire("fa").await;
    let s1 = w.station("ses_1", Some("fa")).await;
    let fire_of = || async {
        let (_, list) = w.app.get(&w.doug, "/stations").await;
        list[0]["fire"].clone()
    };
    assert_eq!(fire_of().await, json!("fa"));
    // re-registering without a fire keeps the binding
    assert_eq!(w.station("ses_1", None).await, s1);
    assert_eq!(fire_of().await, json!("fa"));
    // the marker (station add --no-fire) unbinds it
    assert_eq!(w.station("ses_1", Some(stations::UNBIND_FIRE)).await, s1);
    assert_eq!(fire_of().await, Value::Null);
}

#[tokio::test]
async fn woken_by_takes_stations_and_targets_into_account() {
    let w = world().await;
    let _ = (w.fire("fa").await, w.fire("fb").await);
    let mut cooks = vec![];
    for name in ["c1", "c2", "c3", "c4"] {
        let (_, ag) = w
            .app
            .post(
                &w.root,
                "/agents",
                json!({"name": name, "kind": "opencode", "runtime": "local"}),
            )
            .await;
        w.app
            .post(&w.root, "/teams/acme/members", json!({"principal": name}))
            .await;
        cooks.push(ag["token"].as_str().unwrap().to_string());
    }
    let target = |cook: &'static str, fire: Option<&'static str>| {
        let app = &w.app;
        let root = w.root.clone();
        async move {
            let mut b = json!({"type": "relay"});
            if let Some(f) = fire {
                b["fire"] = json!(f);
            }
            let (st, v) = app
                .post(&root, &format!("/agents/{cook}/wake-targets"), b)
                .await;
            assert_eq!(st, 200, "{v}");
        }
    };
    target("c1", None).await; // any fire
    target("c2", Some("fa")).await; // fa only
    target("c3", Some("fb")).await; // fb only ...
    target("c4", Some("fb")).await; // ... and c4 has a station on fa as well
    let (st, v) = w
        .app
        .post(
            &cooks[3],
            "/stations",
            json!({"project": "PAY", "runtime": "opencode", "session": "s", "fire": "fa"}),
        )
        .await;
    assert_eq!(st, 200, "{v}");
    let woken_by = |fire: &'static str| {
        let app = &w.app;
        let root = w.root.clone();
        async move {
            let r = app.mcp(&root, "list_cooks", json!({"wokenBy": fire})).await;
            assert_ne!(r["isError"], true, "{r}");
            let mut names: Vec<String> = TestApp::payload(&r)["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| c["name"].as_str().unwrap().to_string())
                .collect();
            names.sort();
            names
        }
    };
    assert_eq!(woken_by("fa").await, ["c1", "c2", "c4"]);
    assert_eq!(woken_by("fb").await, ["c1", "c3", "c4"]);
}
