//! Honest wake reachability checks in `wake_from`, `pass`, and `comment`:
//! - cloud cook with 0 wake targets (`no_target`): withheld with `restaurant.decided`, `woken: []`,
//!   and a note on pass / broadcast / comment.
//! - local cook with no lit fire (`no_fire`): wake event emitted for replay, `warning: "no_fire"`,
//!   and note explaining no fire is lit (including dark fire, station bound to dark fire, and
//!   dedicated worker fire).
//! - local cook with lit fire but no station in pot (`no_station`): wake event emitted,
//!   `warning: "no_station"`, and note mentioning `[[target]]` fallback.
//! - healthy local cook (lit fire + station in pot): no warning, no note.
mod common;
use corntchap::admin;
use serde_json::{Value, json};

fn ok(r: &Value, what: &str) -> Value {
    assert_ne!(r["isError"], true, "{what}: {r}");
    common::TestApp::payload(r)
}

async fn wakes_for(app: &common::TestApp, name: &str) -> i64 {
    sqlx::query_scalar("select count(*) from events where kind = 'wake' and payload->>'agent' = $1")
        .bind(name)
        .fetch_one(&app.state.db)
        .await
        .unwrap()
}

#[tokio::test]
async fn cloud_cook_with_no_wake_target_is_withheld_honestly() {
    let app = common::start(false).await;
    let (_, tok) = admin::init_admin(&app.state.db, Some("octo"))
        .await
        .unwrap();
    let root = tok.unwrap();
    app.add_user("alice").await;
    app.post(&root, "/teams", json!({"name": "acme"})).await;
    app.post(&root, "/teams/acme/members", json!({"principal": "alice"}))
        .await;
    let alice = admin::operator_token(&app.state.db, "alice", None)
        .await
        .unwrap();
    app.post(
        &root,
        "/projects",
        json!({"team": "acme", "key": "PAY", "name": "Payments"}),
    )
    .await;
    app.post(
        &alice,
        "/agents",
        json!({"name": "copi", "kind": "copilot", "runtime": "cloud"}),
    )
    .await;
    app.post(&root, "/teams/acme/members", json!({"principal": "copi"}))
        .await;

    // 1. Direct pass message from owner -> withheld with `no_target`, 0 wakes, 0 usage rows.
    let sent = ok(
        &app.mcp(
            &alice,
            "pass",
            json!({"project": "PAY", "message": "wake up", "to": "copi"}),
        )
        .await,
        "dm no-target cloud cook",
    );
    assert_eq!(sent["woken"], json!([]), "{sent}");
    assert!(
        sent["note"]
            .as_str()
            .unwrap_or("")
            .contains("no wake target configured"),
        "{sent}"
    );
    assert_eq!(wakes_for(&app, "copi").await, 0);
    let usage_rows: i64 = sqlx::query_scalar(
        "select count(*) from usage_daily u join principals p on p.id = u.principal_id where p.name = 'copi'",
    )
    .fetch_one(&app.state.db)
    .await
    .unwrap();
    assert_eq!(usage_rows, 0);
    let decision: Option<(String, String)> = sqlx::query_as(
        "select payload->>'decision', payload->>'reason' from events
         where kind = 'restaurant.decided' and payload->>'agent' = 'copi'
         order by seq desc limit 1",
    )
    .fetch_optional(&app.state.db)
    .await
    .unwrap();
    assert_eq!(
        decision,
        Some(("wake.withheld".into(), "no_target".into())),
        "expected wake.withheld/no_target decision"
    );

    // 2. Broadcast on pass -> skips the no-target cloud cook, omits it from `woken`, and notes it.
    let bcast = ok(
        &app.mcp(
            &alice,
            "pass",
            json!({"project": "PAY", "message": "hello everyone", "broadcast": true}),
        )
        .await,
        "broadcast with no-target cloud cook",
    );
    assert_eq!(bcast["woken"], json!([]), "{bcast}");
    assert!(
        bcast["note"]
            .as_str()
            .unwrap_or("")
            .contains("no wake target configured"),
        "{bcast}"
    );
    assert_eq!(wakes_for(&app, "copi").await, 0);

    // 3. Task comment mentioning the no-target cloud cook -> `woken: []`, note says no wake target
    //    (not mislabeled as fire-and-forget).
    let (_, task) = app
        .post(&alice, "/projects/PAY/tasks", json!({"title": "Setup"}))
        .await;
    let tid = task["id"].as_str().unwrap();
    let cm = ok(
        &app.mcp(
            &alice,
            "comment",
            json!({"id": tid, "body": "@copi can you take this?"}),
        )
        .await,
        "comment mention no-target cloud cook",
    );
    assert_eq!(cm["woken"], json!([]), "{cm}");
    let cnote = cm["note"].as_str().unwrap_or("");
    assert!(cnote.contains("no wake target configured"), "{cm}");
    assert!(!cnote.contains("fire-and-forget"), "{cm}");
    assert_eq!(wakes_for(&app, "copi").await, 0);

    common::assert_no_anonymous_events(&app.state.db).await;
}

#[tokio::test]
async fn local_cook_reachability_warnings_cover_fire_and_station_states() {
    let app = common::start(false).await;
    let (_, tok) = admin::init_admin(&app.state.db, Some("octo"))
        .await
        .unwrap();
    let root = tok.unwrap();
    app.add_user("alice").await;
    app.post(&root, "/teams", json!({"name": "acme"})).await;
    app.post(&root, "/teams/acme/members", json!({"principal": "alice"}))
        .await;
    let alice = admin::operator_token(&app.state.db, "alice", None)
        .await
        .unwrap();
    app.post(
        &root,
        "/projects",
        json!({"team": "acme", "key": "PAY", "name": "Payments"}),
    )
    .await;
    let (_, c) = app
        .post(
            &alice,
            "/agents",
            json!({"name": "loc", "kind": "opencode", "runtime": "local"}),
        )
        .await;
    let loc_tok = c["token"].as_str().unwrap().to_string();
    app.post(&root, "/teams/acme/members", json!({"principal": "loc"}))
        .await;
    app.post(&alice, "/agents/loc/wake-targets", json!({"type": "relay"}))
        .await;

    // 1. Owner has 0 fires -> wake emitted, warning = no_fire, note mentions no lit fire.
    let m1 = ok(
        &app.mcp(
            &alice,
            "pass",
            json!({"project": "PAY", "message": "ping 1", "to": "loc"}),
        )
        .await,
        "no fires",
    );
    assert_eq!(m1["woken"][0]["warning"], json!("no_fire"), "{m1}");
    assert!(
        m1["note"].as_str().unwrap_or("").contains("no lit fire"),
        "{m1}"
    );
    assert_eq!(wakes_for(&app, "loc").await, 1);

    // 2. Owner only has a dark fire (last_seen_at = 10 min ago) -> warning = no_fire.
    app.post(&alice, "/relays", json!({"name": "dark-fire"}))
        .await;
    sqlx::query(
        "update principals set last_seen_at = now() - interval '10 minutes'
         where name = 'dark-fire' and kind = 'relay'",
    )
    .execute(&app.state.db)
    .await
    .unwrap();
    let m2 = ok(
        &app.mcp(
            &alice,
            "pass",
            json!({"project": "PAY", "message": "ping 2", "to": "loc"}),
        )
        .await,
        "dark fire",
    );
    assert_eq!(m2["woken"][0]["warning"], json!("no_fire"), "{m2}");
    assert!(
        m2["note"].as_str().unwrap_or("").contains("no lit fire"),
        "{m2}"
    );

    // 3. Owner only has a dedicated worker fire (lit, in `workers`) -> loc is not that worker,
    //    so warning = no_fire.
    app.post(&alice, "/relays", json!({"name": "worker-fire"}))
        .await;
    sqlx::query(
        "update principals set last_seen_at = now() where name = 'worker-fire' and kind = 'relay'",
    )
    .execute(&app.state.db)
    .await
    .unwrap();
    let (_, w_cook) = app
        .post(
            &alice,
            "/agents",
            json!({"name": "wk1", "kind": "opencode", "runtime": "local"}),
        )
        .await;
    let _ = w_cook;
    sqlx::query(
        "insert into workers (owner_id, worker, cook_id, fire_id)
         select (select id from principals where name = 'alice'),
                'wk1',
                (select id from principals where name = 'wk1'),
                (select id from principals where name = 'worker-fire')",
    )
    .execute(&app.state.db)
    .await
    .unwrap();
    let m3 = ok(
        &app.mcp(
            &alice,
            "pass",
            json!({"project": "PAY", "message": "ping 3", "to": "loc"}),
        )
        .await,
        "only worker fire is lit",
    );
    assert_eq!(m3["woken"][0]["warning"], json!("no_fire"), "{m3}");

    // 4. Owner has a lit non-dedicated fire, but loc has 0 stations in PAY -> warning = no_station.
    app.post(&alice, "/relays", json!({"name": "lit-fire"}))
        .await;
    sqlx::query(
        "update principals set last_seen_at = now() where name = 'lit-fire' and kind = 'relay'",
    )
    .execute(&app.state.db)
    .await
    .unwrap();
    let m4 = ok(
        &app.mcp(
            &alice,
            "pass",
            json!({"project": "PAY", "message": "ping 4", "to": "loc"}),
        )
        .await,
        "lit fire without station",
    );
    assert_eq!(m4["woken"][0]["warning"], json!("no_station"), "{m4}");
    assert!(
        m4["note"]
            .as_str()
            .unwrap_or("")
            .contains("no registered station in PAY"),
        "{m4}"
    );

    // 5. Register a station bound to the dark fire while `lit-fire` is lit -> warning = no_fire.
    let (st, station) = app
        .post(
            &loc_tok,
            "/stations",
            json!({"project": "PAY", "runtime": "opencode", "session": "ses_dark", "fire": "dark-fire"}),
        )
        .await;
    assert_eq!(st, 200, "{station}");
    let m5 = ok(
        &app.mcp(
            &alice,
            "pass",
            json!({"project": "PAY", "message": "ping 5", "to": "loc"}),
        )
        .await,
        "station bound to dark fire",
    );
    assert_eq!(m5["woken"][0]["warning"], json!("no_fire"), "{m5}");

    // 6. Bind the station to `lit-fire` -> healthy local cook: no warning, no note.
    let (st, _) = app
        .post(
            &alice,
            &format!("/stations/{}/fire", station["id"].as_str().unwrap()),
            json!({"fire": "lit-fire"}),
        )
        .await;
    assert_eq!(st, 200);
    let m6 = ok(
        &app.mcp(
            &alice,
            "pass",
            json!({"project": "PAY", "message": "ping 6", "to": "loc"}),
        )
        .await,
        "healthy local cook",
    );
    assert!(
        m6["woken"][0]["warning"].is_null() && m6["note"].is_null(),
        "{m6}"
    );

    common::assert_no_anonymous_events(&app.state.db).await;
}
