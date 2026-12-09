//! Workers: a pool is an Ed25519 public key that may mint cooks, one per worker, each with the fire
//! (relay) that serves it, all in one pot. A worker (a container, a systemd unit) signs its mint
//! request with the pool's private key; a person may mint with their own token instead.
//!
//! Signed requests carry `Authorization: CT-Ed25519 pool=<name>,ts=<unix s>,nonce=<id>,sig=<base64url>`;
//! the signature is over [`signing_string`]. The window is +-[`WINDOW_S`] seconds and a nonce is
//! single-use. Minting again rotates the tokens of the worker's cook and fire, which shuts out any
//! duplicate instance of the same worker.

use authkestra::axum::Auth as Authn;
use axum::{
    Json,
    body::Bytes,
    extract::{OriginalUri, Path, Query, State},
    http::{HeaderMap, Method},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ed25519_dalek::{Signature, VerifyingKey};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use std::collections::HashMap;
use uuid::Uuid;

use crate::{
    admin, auth,
    error::{Error, Result, invalid},
    service,
    state::{AppState, Principal, Role},
};

/// The signed string starts with this, so a signature for something else cannot be replayed here.
pub const DOMAIN: &str = "corntchap-worker-v1";
/// Most seconds a request's timestamp may differ from the server's clock.
pub const WINDOW_S: i64 = 300;
/// The scheme of the `Authorization` header of a signed request.
pub const SCHEME: &str = "CT-Ed25519";

type J = Result<Json<Value>>;

/// The exact string a worker signs:
/// `corntchap-worker-v1\n{METHOD}\n{host}\n{path}\n{pool}\n{ts}\n{nonce}\n{hex(sha256(body))}`
/// with `host` the server identity ([`server_identity`]: the host of the URL the worker was told to
/// use, so a signature for one server is no good at another) and `path` relative to the API root
/// ([`api_path`]), e.g. `/workers/mint`: a proxy prefix in front of `/api/v1` changes neither.
pub fn signing_string(
    method: &str,
    host: &str,
    path: &str,
    pool: &str,
    ts: i64,
    nonce: &str,
    body: &[u8],
) -> String {
    format!(
        "{DOMAIN}\n{}\n{host}\n{path}\n{pool}\n{ts}\n{nonce}\n{}",
        method.to_ascii_uppercase(),
        hex::encode(auth::sha256(body))
    )
}

/// The identity of a server in a signed request: the lower-cased host of its URL, with the port when
/// it is not the scheme's default (`corn.example.com`, `127.0.0.1:8080`). `None` for a URL without a host.
pub fn server_identity(url: &str) -> Option<String> {
    let u = url::Url::parse(url.trim()).ok()?;
    let host = u.host_str()?.to_ascii_lowercase();
    Some(match u.port() {
        Some(p) => format!("{host}:{p}"),
        None => host,
    })
}

/// The request path relative to the API root: `/api/v1/workers/mint` and
/// `/corntchap/api/v1/workers/mint` (behind a proxy prefix) are both `/workers/mint`.
pub fn api_path(path: &str) -> &str {
    match path.find("/api/v1/") {
        Some(i) => &path[i + "/api/v1".len()..],
        None => path,
    }
}

/// What the `Authorization: CT-Ed25519 ...` header says.
#[derive(Debug, PartialEq, Eq)]
pub struct Signed {
    pub pool: String,
    pub ts: i64,
    pub nonce: String,
    pub sig: Vec<u8>,
}

/// Base64 in either alphabet, with or without padding.
pub fn decode_b64(s: &str) -> Option<Vec<u8>> {
    let s: String = s
        .trim()
        .trim_end_matches('=')
        .chars()
        .map(|c| match c {
            '+' => '-',
            '/' => '_',
            c => c,
        })
        .collect();
    URL_SAFE_NO_PAD.decode(s).ok()
}

/// `CT-Ed25519 pool=..,ts=..,nonce=..,sig=..` (any order); `None` when it is not that scheme or is malformed.
pub fn parse_authorization(header: &str) -> Option<Signed> {
    let rest = header.trim();
    let (scheme, rest) = rest.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case(SCHEME) {
        return None;
    }
    let (mut pool, mut ts, mut nonce, mut sig) = (None, None, None, None);
    for part in rest.split(',') {
        let (k, v) = part.trim().split_once('=')?;
        match k.trim() {
            "pool" => pool = Some(v.trim().to_string()),
            "ts" => ts = v.trim().parse::<i64>().ok(),
            "nonce" => nonce = Some(v.trim().to_string()),
            "sig" => sig = decode_b64(v),
            _ => {}
        }
    }
    let nonce = nonce?;
    // a nonce is an opaque token: it ends up in the signed string, which has no room for a newline
    let nonce_ok = (8..=64).contains(&nonce.len())
        && nonce
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.' | b'~'));
    if !nonce_ok {
        return None;
    }
    Some(Signed {
        pool: pool.filter(|p| !p.is_empty())?,
        ts: ts?,
        nonce,
        sig: sig?,
    })
}

/// The request's timestamp is within [`WINDOW_S`] of `now` (both unix seconds).
pub fn in_window(ts: i64, now: i64) -> bool {
    (now - ts).abs() <= WINDOW_S
}

/// An Ed25519 public key as people write it: 32 raw bytes in base64 (either alphabet) or hex, the
/// 44-byte SubjectPublicKeyInfo DER (base64), or that as a `BEGIN PUBLIC KEY` PEM.
pub fn parse_public_key(s: &str) -> Result<[u8; 32]> {
    const SPKI: [u8; 12] = [
        0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
    ];
    let bad = || {
        Error::Invalid(
            "public_key: an Ed25519 public key (32 bytes, base64 or hex; or its SPKI PEM)".into(),
        )
    };
    let body: String = if s.contains("-----BEGIN") {
        s.lines()
            .filter(|l| !l.trim_start().starts_with("-----"))
            .map(str::trim)
            .collect()
    } else {
        s.trim().to_string()
    };
    let bytes = if body.len() == 64 && body.bytes().all(|c| c.is_ascii_hexdigit()) {
        hex::decode(&body).map_err(|_| bad())?
    } else {
        decode_b64(&body).ok_or_else(bad)?
    };
    let raw: [u8; 32] = match bytes.len() {
        32 => bytes.try_into().map_err(|_| bad())?,
        44 if bytes[..12] == SPKI => bytes[12..].try_into().map_err(|_| bad())?,
        _ => return Err(bad()),
    };
    VerifyingKey::from_bytes(&raw).map_err(|_| bad())?;
    Ok(raw)
}

/// Does `sig` sign `message` under `public_key`? (Strict verification: no small-order keys, no malleable signatures.)
pub fn verify(public_key: &[u8], message: &str, sig: &[u8]) -> bool {
    let (Ok(key), Ok(sig)) = (<[u8; 32]>::try_from(public_key), <[u8; 64]>::try_from(sig)) else {
        return false;
    };
    let Ok(key) = VerifyingKey::from_bytes(&key) else {
        return false;
    };
    key.verify_strict(message.as_bytes(), &Signature::from_bytes(&sig))
        .is_ok()
}

/// Worker ids and pool names: lower-case letters, digits, '.', '_' and '-' (not at the ends).
fn worker_id(s: &str) -> Result<String> {
    let s = s.trim();
    if s.len() > 40 || s.chars().any(|c| c.is_ascii_uppercase()) {
        return invalid("worker: lower-case letters, digits, '.', '_' and '-' (at most 40)");
    }
    admin::norm_handle_syntax(s).map_err(|_| {
        Error::Invalid("worker: lower-case letters, digits, '.', '_' and '-' (at most 40)".into())
    })
}

#[derive(sqlx::FromRow, Clone)]
struct Pool {
    id: Uuid,
    name: String,
    owner_id: Uuid,
    team_id: Uuid,
    project_id: Uuid,
    agent_kind: String,
    name_prefix: String,
    max_workers: i32,
    max_leases: i32,
    public_key: Vec<u8>,
    disabled: bool,
}

const POOL_COLS: &str = "id, name, owner_id, team_id, project_id, agent_kind, name_prefix, max_workers, max_leases, public_key, disabled_at is not null as disabled";

/// Who is calling a worker endpoint.
enum Caller {
    /// A request signed with a pool's key.
    Pool(Pool),
    /// A person (or a cook granted `manage`) with a bearer token.
    Person(Principal),
}

async fn caller(
    state: &AppState,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<Caller> {
    let signed = headers
        .get(http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .filter(|v| {
            v.trim_start()
                .to_ascii_lowercase()
                .starts_with("ct-ed25519")
        });
    let Some(header) = signed else {
        let p = auth::authenticate_request(state, method, headers).await?;
        return Ok(Caller::Person(p.worker()?));
    };
    // every failure of a signed request is the same 401: it says nothing about which part was wrong
    let s = parse_authorization(header).ok_or(Error::Unauthorized)?;
    let pool: Pool = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {POOL_COLS} from worker_pools where name = $1"
    )))
    .bind(&s.pool)
    .fetch_optional(&state.db)
    .await?
    .ok_or(Error::Unauthorized)?;
    let now = chrono::Utc::now().timestamp();
    let host = server_identity(&state.config.public_url).ok_or_else(|| {
        Error::Internal("PUBLIC_URL has no host: signed requests cannot be checked".into())
    })?;
    let message = signing_string(
        method.as_str(),
        &host,
        api_path(path),
        &s.pool,
        s.ts,
        &s.nonce,
        body,
    );
    if !in_window(s.ts, now) || !verify(&pool.public_key, &message, &s.sig) {
        return Err(Error::Unauthorized);
    }
    // single use (only a request that verified may burn a nonce)
    let fresh = sqlx::query(
        "insert into worker_mint_nonces (pool_id, nonce) values ($1, $2) on conflict do nothing",
    )
    .bind(pool.id)
    .bind(&s.nonce)
    .execute(&state.db)
    .await?
    .rows_affected();
    if fresh == 0 {
        return Err(Error::Unauthorized);
    }
    if pool.disabled {
        return Err(Error::Forbidden(format!(
            "worker pool {} is disabled",
            pool.name
        )));
    }
    Ok(Caller::Pool(pool))
}

/// A pool-signed mint acts as the pool's owner: they must still be an enabled user and a member of
/// the pool's team, so a person who left the team (or was disabled) takes their pools' keys with them.
async fn pool_owner_active(c: &mut PgConnection, pool: &Pool) -> Result<()> {
    let ok: bool = sqlx::query_scalar(
        "select exists (select 1 from principals u
                        join team_members tm on tm.principal_id = u.id and tm.team_id = $2
                        where u.id = $1 and u.kind = 'user' and u.disabled_at is null)",
    )
    .bind(pool.owner_id)
    .bind(pool.team_id)
    .fetch_one(c)
    .await?;
    if ok {
        Ok(())
    } else {
        Err(Error::Forbidden(format!(
            "the owner of worker pool {} is disabled or no longer in its team",
            pool.name
        )))
    }
}

fn json_body(body: &[u8]) -> Result<Value> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(json!({}));
    }
    serde_json::from_slice(body).map_err(|_| Error::Invalid("the body is JSON".into()))
}

fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .map(String::from)
}

/// A person who owns things: what a pool's owner acts as.
async fn user_by_id(c: &mut PgConnection, id: Uuid) -> Result<Principal> {
    let row: Option<(String, Role, i64)> = sqlx::query_as(
        "select name, role, max_leases from principals where id = $1 and kind = 'user' and disabled_at is null",
    )
    .bind(id)
    .fetch_optional(c)
    .await?;
    let (name, role, max_leases) =
        row.ok_or_else(|| Error::Forbidden("the pool's owner is gone or disabled".into()))?;
    Ok(Principal {
        id,
        kind: "user".into(),
        name,
        owner_id: None,
        role,
        max_leases,
        runtime: None,
        agent_kind: None,
        token_id: None,
        grants: vec![],
    })
}

/// What a mint needs to know, however it was authorized.
struct Spec {
    pool: Option<Pool>,
    owner: Uuid,
    team_id: Uuid,
    team: String,
    project_id: Uuid,
    pot: String,
    worker: String,
    cook: String,
    fire: String,
    agent_kind: String,
    max_leases: i64,
}

/// The agent kinds a worker's cook may have.
const AGENT_KINDS: &[&str] = &[
    "opencode",
    "claude-code",
    "codex",
    "copilot",
    "antigravity",
    "other",
];

/// A principal by name for a worker: reuse the row it already has, else create it. A name somebody
/// else holds is a conflict.
async fn ensure_principal(
    c: &mut PgConnection,
    existing: Option<Uuid>,
    kind: &str,
    name: &str,
    sp: &Spec,
) -> Result<Uuid> {
    if let Some(id) = existing {
        let alive: Option<Uuid> = sqlx::query_scalar(
            "select id from principals where id = $1 and kind = $2 and owner_id = $3",
        )
        .bind(id)
        .bind(kind)
        .bind(sp.owner)
        .fetch_optional(&mut *c)
        .await?;
        if let Some(id) = alive {
            if kind == "agent" {
                sqlx::query("update principals set agent_kind = $2, max_leases = $3 where id = $1")
                    .bind(id)
                    .bind(&sp.agent_kind)
                    .bind(sp.max_leases)
                    .execute(&mut *c)
                    .await?;
            }
            return Ok(id);
        }
    }
    admin::norm_handle_syntax(name)?;
    admin::ensure_not_a_handle(c, name).await?;
    let taken: Option<Uuid> = sqlx::query_scalar("select id from principals where name = $1")
        .bind(name)
        .fetch_optional(&mut *c)
        .await?;
    if taken.is_some() {
        return Err(Error::Conflict(format!(
            "the name {name} is already taken: pick another worker id (or pool name prefix)"
        )));
    }
    let id: Uuid = sqlx::query_scalar(
        "insert into principals (kind, name, owner_id, agent_kind, runtime, max_leases)
         values ($1, $2, $3, $4, $5, $6) returning id",
    )
    .bind(kind)
    .bind(name)
    .bind(sp.owner)
    .bind((kind == "agent").then_some(&sp.agent_kind))
    .bind((kind == "agent").then_some("local"))
    .bind(if kind == "agent" { sp.max_leases } else { 1 })
    .fetch_one(&mut *c)
    .await?;
    Ok(id)
}

/// Make the worker real, all in one transaction and again on every call: its cook (in the pool's
/// team), its fire, the cook's own relay target (marked `worker_managed`) bound to the fire, fresh tokens for both
/// (everything older is revoked), the `workers` row and a `worker.minted` event.
async fn ensure_worker(db: &PgPool, sp: Spec) -> Result<Value> {
    let mut tx = db.begin().await?;
    // serialize the mints of one pool, so max_workers holds
    if let Some(p) = &sp.pool {
        sqlx::query("select 1 from worker_pools where id = $1 for update")
            .bind(p.id)
            .execute(&mut *tx)
            .await?;
    }
    let row: Option<(Uuid, Option<Uuid>, Option<Uuid>)> = sqlx::query_as(
        "select id, cook_id, fire_id from workers
         where worker = $1 and (($2::uuid is not null and pool_id = $2) or ($2::uuid is null and pool_id is null and owner_id = $3))
         for update",
    )
    .bind(&sp.worker)
    .bind(sp.pool.as_ref().map(|p| p.id))
    .bind(sp.owner)
    .fetch_optional(&mut *tx)
    .await?;
    if row.is_none()
        && let Some(p) = &sp.pool
    {
        let n: i64 = sqlx::query_scalar("select count(*) from workers where pool_id = $1")
            .bind(p.id)
            .fetch_one(&mut *tx)
            .await?;
        if n >= p.max_workers as i64 {
            return Err(Error::Conflict(format!(
                "worker pool {} is full ({} of {} workers): retire one, or raise max_workers",
                p.name, n, p.max_workers
            )));
        }
    }
    let cook = ensure_principal(&mut tx, row.and_then(|r| r.1), "agent", &sp.cook, &sp).await?;
    let fire = ensure_principal(&mut tx, row.and_then(|r| r.2), "relay", &sp.fire, &sp).await?;
    sqlx::query(
        "insert into team_members (team_id, principal_id, role) values ($1, $2, 'member') on conflict do nothing",
    )
    .bind(sp.team_id)
    .bind(cook)
    .execute(&mut *tx)
    .await?;
    // the worker's own relay target, bound to the fire and to the pot. Only the one it manages
    // (`worker_managed`) is touched: a relay target the owner added by hand stays as it is.
    let keep: Option<Uuid> = sqlx::query_scalar(
        "select id from wake_targets where agent_id = $1 and type = 'relay' and worker_managed order by id limit 1",
    )
    .bind(cook)
    .fetch_optional(&mut *tx)
    .await?;
    let target = match keep {
        Some(t) => {
            sqlx::query("update wake_targets set fire_id = $2, projects = $3 where id = $1")
                .bind(t)
                .bind(fire)
                .bind(vec![sp.pot.clone()])
                .execute(&mut *tx)
                .await?;
            t
        }
        None => {
            sqlx::query_scalar(
                "insert into wake_targets (agent_id, type, projects, labels, config, fire_id, worker_managed)
                 values ($1, 'relay', $2, '{}', '{}', $3, true) returning id",
            )
            .bind(cook)
            .bind(vec![sp.pot.clone()])
            .bind(fire)
            .fetch_one(&mut *tx)
            .await?
        }
    };
    // rotate: only the tokens minted now work
    let mut tokens = vec![];
    for id in [cook, fire] {
        sqlx::query(
            "update tokens set revoked_at = now() where principal_id = $1 and revoked_at is null",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
        tokens.push(admin::mint_token(&mut tx, id, "worker", None).await?);
    }
    // the agent's own token: bound to the pot, so it works on the pot's MCP URL only (not on REST,
    // not on another pot). The unscoped cook token goes to the relay (REST: `station add`).
    let mcp_token = admin::mint_token(&mut tx, cook, "worker-mcp", None).await?;
    sqlx::query("update tokens set pot_id = $2 where token_hash = $1")
        .bind(crate::auth::sha256(mcp_token.as_bytes()))
        .bind(sp.project_id)
        .execute(&mut *tx)
        .await?;
    let created = row.is_none();
    match row {
        Some((id, _, _)) => {
            sqlx::query(
                "update workers set cook_id = $2, fire_id = $3, minted_at = now() where id = $1",
            )
            .bind(id)
            .bind(cook)
            .bind(fire)
            .execute(&mut *tx)
            .await?;
        }
        None => {
            sqlx::query(
                "insert into workers (pool_id, owner_id, worker, cook_id, fire_id) values ($1, $2, $3, $4, $5)",
            )
            .bind(sp.pool.as_ref().map(|p| p.id))
            .bind(sp.owner)
            .bind(&sp.worker)
            .bind(cook)
            .bind(fire)
            .execute(&mut *tx)
            .await?;
        }
    }
    service::emit(
        &mut tx,
        Some(sp.project_id),
        None,
        "worker.minted",
        Some(sp.owner),
        json!({"pool": sp.pool.as_ref().map(|p| p.name.clone()), "worker": sp.worker,
               "cook": sp.cook, "fire": sp.fire, "created": created}),
    )
    .await?;
    tx.commit().await?;
    Ok(json!({
        "pool": sp.pool.as_ref().map(|p| p.name.clone()),
        "worker": sp.worker,
        "cook": sp.cook, "cook_token": tokens[0], "mcp_token": mcp_token,
        "fire": sp.fire, "fire_token": tokens[1],
        "target": target,
        "team": sp.team, "pot": sp.pot,
        "agent_kind": sp.agent_kind, "max_leases": sp.max_leases,
        "created": created,
    }))
}

/// A pool's team name and pot key.
async fn pool_where(c: &mut PgConnection, pool: &Pool) -> Result<(String, String)> {
    Ok(sqlx::query_as(
        "select t.name, pr.key from teams t, projects pr where t.id = $1 and pr.id = $2",
    )
    .bind(pool.team_id)
    .bind(pool.project_id)
    .fetch_one(c)
    .await?)
}

fn pool_spec(pool: Pool, team: String, pot: String, worker: &str) -> Result<Spec> {
    let cook = format!("{}{}", pool.name_prefix, worker);
    admin::norm_handle_syntax(&cook)?;
    let fire = format!("{cook}-fire");
    admin::norm_handle_syntax(&fire)?;
    Ok(Spec {
        owner: pool.owner_id,
        team_id: pool.team_id,
        team,
        project_id: pool.project_id,
        pot,
        worker: worker.to_string(),
        cook,
        fire,
        agent_kind: pool.agent_kind.clone(),
        max_leases: pool.max_leases as i64,
        pool: Some(pool),
    })
}

/// A pool by name that `who` may manage (its owner; super-admins: any).
async fn managed_pool(c: &mut PgConnection, who: &Principal, name: &str) -> Result<Pool> {
    let pool: Option<Pool> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {POOL_COLS} from worker_pools where name = $1 and ($2 or owner_id = $3)"
    )))
    .bind(name.trim())
    .bind(who.is_super_admin())
    .bind(who.id)
    .fetch_optional(c)
    .await?;
    pool.ok_or_else(|| Error::NotFound(format!("no worker pool named {name}")))
}

/// `POST /workers/mint`. Signed by a pool: `{"worker": "3"}`. By a person: `{"pool": "farm", "worker": "3"}`
/// for a pool they own, or `{"team": "acme", "pot": "PAY", "name": "ocw-1", "agent_kind"?, "max_leases"?}`
/// for a worker of their own with no pool (the cook is `name`, its fire `name-fire`).
/// Answers the worker's cook and fire with a fresh token each, and the cook's pot-bound `mcp_token` for its agent (see [`ensure_worker`]).
pub async fn mint(
    State(state): State<AppState>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> J {
    let who = caller(&state, &method, uri.path(), &headers, &body).await?;
    let b = json_body(&body)?;
    let spec = match who {
        Caller::Pool(pool) => {
            let worker = worker_id(
                &s(&b, "worker").ok_or_else(|| Error::Invalid("worker is required".into()))?,
            )?;
            let mut c = state.db.acquire().await?;
            pool_owner_active(&mut c, &pool).await?;
            let (team, pot) = pool_where(&mut c, &pool).await?;
            pool_spec(pool, team, pot, &worker)?
        }
        Caller::Person(p) => {
            let p = admin::acting(&state.db, &p).await?;
            let mut c = state.db.acquire().await?;
            match s(&b, "pool") {
                Some(name) => {
                    let pool = managed_pool(&mut c, &p, &name).await?;
                    if pool.disabled {
                        return Err(Error::Forbidden(format!(
                            "worker pool {} is disabled",
                            pool.name
                        )));
                    }
                    let worker = worker_id(
                        &s(&b, "worker")
                            .ok_or_else(|| Error::Invalid("worker is required".into()))?,
                    )?;
                    let (team, pot) = pool_where(&mut c, &pool).await?;
                    pool_spec(pool, team, pot, &worker)?
                }
                None => {
                    let team = s(&b, "team")
                        .ok_or_else(|| Error::Invalid("team is required (or a pool)".into()))?;
                    let pot = s(&b, "pot")
                        .ok_or_else(|| Error::Invalid("pot is required (or a pool)".into()))?;
                    let name = worker_id(
                        &s(&b, "name").ok_or_else(|| Error::Invalid("name is required".into()))?,
                    )?;
                    let agent_kind = s(&b, "agent_kind").unwrap_or_else(|| "opencode".into());
                    if !AGENT_KINDS.contains(&agent_kind.as_str()) {
                        return invalid(format!("agent_kind: one of {}", AGENT_KINDS.join(", ")));
                    }
                    let (team_id, pot_row) = team_pot(&mut c, &p, &team, &pot).await?;
                    let fire = format!("{name}-fire");
                    admin::norm_handle_syntax(&fire)?;
                    Spec {
                        pool: None,
                        owner: p.id,
                        team_id,
                        team: team.to_lowercase(),
                        project_id: pot_row,
                        pot: pot.to_uppercase(),
                        worker: name.clone(),
                        cook: name,
                        fire,
                        agent_kind,
                        max_leases: b["max_leases"].as_i64().unwrap_or(1).clamp(1, 100),
                    }
                }
            }
        }
    };
    Ok(Json(Box::pin(ensure_worker(&state.db, spec)).await?))
}

/// The team (id) and pot (id) `p` names, which must belong together and be visible to `p`.
async fn team_pot(
    c: &mut PgConnection,
    p: &Principal,
    team: &str,
    pot: &str,
) -> Result<(Uuid, Uuid)> {
    let pr = service::project_by_key(c, p, &pot.to_uppercase()).await?;
    let ok: bool =
        sqlx::query_scalar("select exists (select 1 from teams where id = $1 and name = $2)")
            .bind(pr.team_id)
            .bind(team.trim())
            .fetch_one(&mut *c)
            .await?;
    if !ok {
        return Err(Error::NotFound(format!(
            "pot {} is not in team {team}",
            pot.to_uppercase()
        )));
    }
    Ok((pr.team_id, pr.id))
}

/// `POST /workers/retire`: `{"worker": "3"}` signed by a pool, or by a person `{"pool": "farm", "worker": "3"}`
/// / `{"name": "ocw-1"}`. Deletes the worker's cook and fire (leases released) and forgets it.
pub async fn retire(
    State(state): State<AppState>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> J {
    let who = caller(&state, &method, uri.path(), &headers, &body).await?;
    let b = json_body(&body)?;
    let (pool, owner, worker): (Option<Pool>, Principal, String) = match who {
        Caller::Pool(pool) => {
            let worker =
                s(&b, "worker").ok_or_else(|| Error::Invalid("worker is required".into()))?;
            let owner = user_by_id(&mut *state.db.acquire().await?, pool.owner_id).await?;
            (Some(pool), owner, worker)
        }
        Caller::Person(p) => {
            let p = admin::acting(&state.db, &p).await?;
            let mut c = state.db.acquire().await?;
            match s(&b, "pool") {
                Some(name) => {
                    let pool = managed_pool(&mut c, &p, &name).await?;
                    let worker = s(&b, "worker")
                        .ok_or_else(|| Error::Invalid("worker is required".into()))?;
                    // the person who manages the pool retires, so a disabled owner does not block cleanup
                    (Some(pool), p, worker)
                }
                None => {
                    let worker = s(&b, "name")
                        .or_else(|| s(&b, "worker"))
                        .ok_or_else(|| Error::Invalid("name is required".into()))?;
                    (None, p, worker)
                }
            }
        }
    };
    Ok(Json(
        Box::pin(retire_worker(&state.db, &owner, pool.as_ref(), &worker)).await?,
    ))
}

async fn retire_worker(
    db: &PgPool,
    owner: &Principal,
    pool: Option<&Pool>,
    worker: &str,
) -> Result<Value> {
    let row: Option<(Uuid, Option<String>, Option<String>, Option<Uuid>, String)> = sqlx::query_as(
        "select w.id, c.name, f.name, wp.project_id, w.worker
         from workers w
         left join principals c on c.id = w.cook_id
         left join principals f on f.id = w.fire_id
         left join worker_pools wp on wp.id = w.pool_id
         where w.worker = $1 and (($2::uuid is not null and w.pool_id = $2) or ($2::uuid is null and w.pool_id is null and w.owner_id = $3))",
    )
    .bind(worker)
    .bind(pool.map(|p| p.id))
    .bind(owner.id)
    .fetch_optional(db)
    .await?;
    let Some((id, cook, fire, project, worker)) = row else {
        return Err(Error::NotFound(format!("no worker {worker}")));
    };
    if let Some(c) = &cook {
        admin::delete_principal(db, owner, "agent", c).await?;
    }
    if let Some(f) = &fire {
        admin::delete_principal(db, owner, "relay", f).await?;
    }
    sqlx::query("delete from workers where id = $1")
        .bind(id)
        .execute(db)
        .await?;
    if let Some(project) = project {
        let mut c = db.acquire().await?;
        service::emit(
            &mut c,
            Some(project),
            None,
            "worker.retired",
            Some(owner.id),
            json!({"pool": pool.map(|p| p.name.clone()), "worker": worker, "cook": cook, "fire": fire}),
        )
        .await?;
    }
    Ok(json!({"retired": true, "worker": worker, "cook": cook, "fire": fire}))
}

const POOL_JSON: &str = "jsonb_build_object('name', wp.name, 'team', t.name, 'pot', pr.key,
    'owner', (select name from principals where id = wp.owner_id),
    'agent_kind', wp.agent_kind, 'name_prefix', wp.name_prefix,
    'max_workers', wp.max_workers, 'max_leases', wp.max_leases,
    'workers', (select count(*) from workers w where w.pool_id = wp.id),
    'public_key', encode(wp.public_key, 'base64'),
    'disabled', wp.disabled_at is not null, 'created_at', wp.created_at)";

/// The pools `p` manages (super-admins: all), by name, after `after`, at most `limit`.
async fn pool_rows(
    db: &PgPool,
    p: &Principal,
    after: Option<&str>,
    limit: Option<i64>,
) -> Result<Vec<Value>> {
    let who = admin::acting_or_self(db, p).await?;
    let sql = format!(
        "select {POOL_JSON} from worker_pools wp join teams t on t.id = wp.team_id join projects pr on pr.id = wp.project_id
         where ($1 or wp.owner_id = $2) and ($3::text is null or wp.name > $3) order by wp.name limit $4"
    );
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(who.is_super_admin())
        .bind(who.id)
        .bind(after)
        .bind(limit)
        .fetch_all(db)
        .await?)
}

/// Every pool `p` manages (the REST list).
pub async fn list_pools(db: &PgPool, p: &Principal) -> Result<Value> {
    Ok(Value::Array(pool_rows(db, p, None, None).await?))
}

/// A page of the pools (`workerPoolPage`, the `list_worker_pools` tool).
pub async fn pool_page(
    db: &PgPool,
    p: &Principal,
    page: &cratestack::CursorPageInput,
) -> Result<(Vec<Value>, Option<String>)> {
    let paging = crate::paging::paging(
        page,
        "name",
        1,
        crate::paging::DEFAULT_LIMIT,
        crate::paging::MAX_LIMIT,
    )?;
    let rows = pool_rows(db, p, paging.key(0).as_deref(), Some(paging.fetch())).await?;
    let rows = rows
        .into_iter()
        .map(|v| {
            let k = vec![v["name"].as_str().map(str::to_string)];
            (v, k)
        })
        .collect();
    Ok(crate::paging::finish(rows, &paging))
}

pub struct NewPool {
    pub name: String,
    pub team: String,
    pub pot: String,
    pub public_key: String,
    pub agent_kind: Option<String>,
    pub name_prefix: Option<String>,
    pub max_workers: Option<i64>,
    pub max_leases: Option<i64>,
}

/// Register a pool: its key may mint cooks, one per worker, in this pot only.
pub async fn create_pool(db: &PgPool, p: &Principal, n: NewPool) -> Result<Value> {
    let who = admin::acting(db, p).await?;
    let name = worker_id(&n.name).map_err(|_| {
        Error::Invalid("name: lower-case letters, digits, '.', '_' and '-' (at most 40)".into())
    })?;
    let key = parse_public_key(&n.public_key)?;
    let agent_kind = n.agent_kind.unwrap_or_else(|| "opencode".into());
    if !AGENT_KINDS.contains(&agent_kind.as_str()) {
        return invalid(format!("agent_kind: one of {}", AGENT_KINDS.join(", ")));
    }
    let prefix = n.name_prefix.unwrap_or_else(|| format!("{name}-"));
    let prefix = prefix.trim().to_lowercase();
    if prefix.is_empty()
        || prefix.len() > 30
        || !prefix.bytes().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-')
        })
        || prefix.starts_with("st_")
    {
        return invalid(
            "name_prefix: lower-case letters, digits, '.', '_' and '-' (at most 30); the cook of worker 3 is named prefix + 3",
        );
    }
    let max_workers = n.max_workers.unwrap_or(10);
    let max_leases = n.max_leases.unwrap_or(1);
    if !(1..=1000).contains(&max_workers) || !(1..=100).contains(&max_leases) {
        return invalid("max_workers is 1-1000 and max_leases 1-100");
    }
    let mut tx = db.begin().await?;
    let (team_id, project_id) = team_pot(&mut tx, &who, &n.team, &n.pot).await?;
    sqlx::query(
        "insert into worker_pools (name, owner_id, team_id, project_id, agent_kind, name_prefix, max_workers, max_leases, public_key)
         values ($1,$2,$3,$4,$5,$6,$7,$8,$9)",
    )
    .bind(&name)
    .bind(who.id)
    .bind(team_id)
    .bind(project_id)
    .bind(&agent_kind)
    .bind(&prefix)
    .bind(max_workers as i32)
    .bind(max_leases as i32)
    .bind(key.to_vec())
    .execute(&mut *tx)
    .await
    .map_err(|e| match Error::from(e) {
        Error::Conflict(_) => Error::Conflict(format!("a worker pool named {name} exists already")),
        e => e,
    })?;
    let sql = format!(
        "select {POOL_JSON} from worker_pools wp join teams t on t.id = wp.team_id join projects pr on pr.id = wp.project_id where wp.name = $1"
    );
    let out: Value = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(&name)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(out)
}

/// Delete a pool. One with workers is refused (409) unless `force`, which retires every worker first.
pub async fn delete_pool(db: &PgPool, p: &Principal, name: &str, force: bool) -> Result<Value> {
    let who = admin::acting(db, p).await?;
    let pool = managed_pool(&mut *db.acquire().await?, &who, name).await?;
    let workers: Vec<String> =
        sqlx::query_scalar("select worker from workers where pool_id = $1 order by worker")
            .bind(pool.id)
            .fetch_all(db)
            .await?;
    if !workers.is_empty() && !force {
        return Err(Error::Conflict(format!(
            "worker pool {} has {} worker{}: retire them (worker retire), or delete with force=true",
            pool.name,
            workers.len(),
            if workers.len() == 1 { "" } else { "s" }
        )));
    }
    // retired as the person cleaning up (the owner, or an admin), so a pool whose owner was disabled
    // can still be removed with its workers
    for w in &workers {
        Box::pin(retire_worker(db, &who, Some(&pool), w)).await?;
    }
    sqlx::query("delete from worker_pools where id = $1")
        .bind(pool.id)
        .execute(db)
        .await?;
    Ok(json!({"name": pool.name, "retired": workers.len()}))
}

/// The workers of the pools `p` manages and of its own workers with no pool (super-admins: all),
/// by pool (none last) and worker, after the cursor `after` = (pool or "", worker); one pool with
/// `pool`. Each with whether its fire is lit.
async fn worker_rows(
    db: &PgPool,
    p: &Principal,
    pool: Option<&str>,
    after: Option<(String, String)>,
    limit: Option<i64>,
) -> Result<Vec<(Value, String, String)>> {
    let who = admin::acting_or_self(db, p).await?;
    let (after_pool, after_worker) = match after {
        Some((a, b)) => (Some(a), Some(b)),
        None => (None, None),
    };
    // the sort key puts the pool-less workers last: '~' sorts after every pool name
    let rows: Vec<(Value, String, String)> = sqlx::query_as(
        "select jsonb_build_object('pool', wp.name, 'worker', w.worker,
            'cook', c.name, 'fire', f.name,
            'fire_lit', coalesce(f.disabled_at is null and f.last_seen_at > now() - interval '5 minutes', false),
            'last_seen_at', f.last_seen_at,
            'team', (select t.name from teams t where t.id = coalesce(wp.team_id, (select tm.team_id from team_members tm where tm.principal_id = w.cook_id limit 1))),
            'pot', (select pr.key from projects pr where pr.id = wp.project_id),
            'owner', (select name from principals where id = w.owner_id),
            'created_at', w.created_at, 'minted_at', w.minted_at),
            coalesce(wp.name, '~') as k1, w.worker as k2
         from workers w
         left join worker_pools wp on wp.id = w.pool_id
         left join principals c on c.id = w.cook_id
         left join principals f on f.id = w.fire_id
         where ($1 or w.owner_id = $2) and ($3::text is null or wp.name = $3)
           and ($4::text is null or (coalesce(wp.name, '~'), w.worker) > ($4, $5))
         order by k1, k2 limit $6",
    )
    .bind(who.is_super_admin())
    .bind(who.id)
    .bind(pool.map(str::trim).filter(|p| !p.is_empty()))
    .bind(after_pool)
    .bind(after_worker)
    .bind(limit)
    .fetch_all(db)
    .await?;
    Ok(rows)
}

/// Every worker `p` manages (the REST list).
pub async fn list_workers(db: &PgPool, p: &Principal, pool: Option<&str>) -> Result<Value> {
    let rows = worker_rows(db, p, pool, None, None).await?;
    Ok(Value::Array(rows.into_iter().map(|r| r.0).collect()))
}

/// A page of the workers (`workerPage`, the `list_workers` tool).
pub async fn worker_page(
    db: &PgPool,
    p: &Principal,
    pool: Option<&str>,
    page: &cratestack::CursorPageInput,
) -> Result<(Vec<Value>, Option<String>)> {
    let paging = crate::paging::paging(
        page,
        &format!("pool,worker:{}", pool.unwrap_or("")),
        2,
        crate::paging::DEFAULT_LIMIT,
        crate::paging::MAX_LIMIT,
    )?;
    let after = match (paging.key(0), paging.key(1)) {
        (Some(a), Some(b)) => Some((a, b)),
        _ => None,
    };
    let rows = worker_rows(db, p, pool, after, Some(paging.fetch())).await?;
    let rows = rows
        .into_iter()
        .map(|(v, a, b)| (v, vec![Some(a), Some(b)]))
        .collect();
    Ok(crate::paging::finish(rows, &paging))
}

// ---- REST ----

pub async fn pools_list(State(st): State<AppState>, Authn(p): Authn<Principal>) -> J {
    Ok(Json(list_pools(&st.db, &p).await?))
}

pub async fn pools_add(
    State(st): State<AppState>,
    Authn(p): Authn<Principal>,
    Json(b): Json<Value>,
) -> J {
    let num = |k: &str| b.get(k).and_then(Value::as_i64);
    Ok(Json(
        create_pool(
            &st.db,
            &p,
            NewPool {
                name: s(&b, "name").ok_or_else(|| Error::Invalid("name is required".into()))?,
                team: s(&b, "team").ok_or_else(|| Error::Invalid("team is required".into()))?,
                pot: s(&b, "pot").ok_or_else(|| Error::Invalid("pot is required".into()))?,
                public_key: s(&b, "public_key")
                    .ok_or_else(|| Error::Invalid("public_key is required".into()))?,
                agent_kind: s(&b, "agent_kind"),
                name_prefix: s(&b, "name_prefix"),
                max_workers: num("max_workers"),
                max_leases: num("max_leases"),
            },
        )
        .await?,
    ))
}

pub async fn pools_delete(
    State(st): State<AppState>,
    Authn(p): Authn<Principal>,
    Path(name): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> J {
    let force = q.get("force").is_some_and(|v| v == "true" || v == "1");
    Ok(Json(delete_pool(&st.db, &p, &name, force).await?))
}

pub async fn workers_list(
    State(st): State<AppState>,
    Authn(p): Authn<Principal>,
    Query(q): Query<HashMap<String, String>>,
) -> J {
    Ok(Json(
        list_workers(&st.db, &p, q.get("pool").map(String::as_str)).await?,
    ))
}

/// `GET /relay/me`: who this fire is (a relay's own token): its id (what `fires` in a wake lists),
/// name and owner. The CLI's `station add` binds new stations to it.
pub async fn relay_me(State(st): State<AppState>, Authn(p): Authn<Principal>) -> J {
    if !p.is_relay() {
        return Err(Error::Forbidden("this is for a fire (relay) token".into()));
    }
    let owner: Option<String> = match p.owner_id {
        Some(o) => {
            sqlx::query_scalar("select name from principals where id = $1")
                .bind(o)
                .fetch_optional(&st.db)
                .await?
        }
        None => None,
    };
    Ok(Json(json!({"id": p.id, "name": p.name, "owner": owner})))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    const SEED_HEX: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
    const BODY: &str = r#"{"worker":"3"}"#;

    #[test]
    fn signing_string_is_exact() {
        let m = signing_string(
            "post",
            "corn.example.com",
            "/workers/mint",
            "farm",
            1_700_000_000,
            "n0nce-abc123",
            BODY.as_bytes(),
        );
        let want = format!(
            "corntchap-worker-v1\nPOST\ncorn.example.com\n/workers/mint\nfarm\n1700000000\nn0nce-abc123\n{}",
            hex::encode(auth::sha256(BODY.as_bytes()))
        );
        assert_eq!(m, want);
        // the empty body hashes to the well-known digest
        assert!(
            signing_string("GET", "h", "/x", "p", 1, "nonce-123", b"")
                .ends_with("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
        );
    }

    #[test]
    fn the_plan_test_vector_signs() {
        // docs/plans/workers.md: the same seed, string and signature
        let seed: [u8; 32] = hex::decode(SEED_HEX).unwrap().try_into().unwrap();
        let key = SigningKey::from_bytes(&seed);
        let m = signing_string(
            "POST",
            "corn.example.com",
            "/workers/mint",
            "farm",
            1_700_000_000,
            "n0nce-abc123",
            BODY.as_bytes(),
        );
        assert_eq!(
            hex::encode(key.sign(m.as_bytes()).to_bytes()),
            "ecdcf6e65b13b7aab6b5e3230ebc91ac8e9aa2c7fd99b1b858724957823661aa92d85e264b28855200f2b7228508800bba4731bbfd065ad15f1366872a88fb04"
        );
    }

    #[test]
    fn server_identity_and_api_path() {
        assert_eq!(
            server_identity("https://Corn.Example.com/").as_deref(),
            Some("corn.example.com")
        );
        // a default port is the same server; another port is another one
        assert_eq!(
            server_identity("https://corn.example.com:443").as_deref(),
            Some("corn.example.com")
        );
        assert_eq!(
            server_identity("http://127.0.0.1:8080/prefix").as_deref(),
            Some("127.0.0.1:8080")
        );
        assert_eq!(server_identity("not a url"), None);
        assert_eq!(api_path("/api/v1/workers/mint"), "/workers/mint");
        assert_eq!(api_path("/corntchap/api/v1/workers/mint"), "/workers/mint");
        assert_eq!(api_path("/workers/mint"), "/workers/mint");
    }

    #[test]
    fn a_signature_verifies_only_for_its_message_and_key() {
        let seed: [u8; 32] = hex::decode(SEED_HEX).unwrap().try_into().unwrap();
        let key = SigningKey::from_bytes(&seed);
        let public = key.verifying_key().to_bytes();
        let m = signing_string(
            "POST",
            "corn.example.com",
            "/workers/mint",
            "farm",
            1_700_000_000,
            "n0nce-abc123",
            BODY.as_bytes(),
        );
        let sig = key.sign(m.as_bytes()).to_bytes();
        assert!(verify(&public, &m, &sig));
        assert!(!verify(&public, &m.replace("farm", "farn"), &sig));
        // a signature for one server is no good at another
        assert!(!verify(
            &public,
            &m.replace("corn.example", "evil.example"),
            &sig
        ));
        let mut bad = sig;
        bad[0] ^= 1;
        assert!(!verify(&public, &m, &bad));
        let other = SigningKey::from_bytes(&[7u8; 32])
            .verifying_key()
            .to_bytes();
        assert!(!verify(&other, &m, &sig));
        assert!(!verify(&public[..31], &m, &sig));
        assert!(!verify(&public, &m, &sig[..63]));
    }

    #[test]
    fn the_authorization_header_parses() {
        let sig = URL_SAFE_NO_PAD.encode([9u8; 64]);
        let h = format!("CT-Ed25519 pool=farm,ts=1700000000,nonce=abcdefgh12,sig={sig}");
        let s = parse_authorization(&h).unwrap();
        assert_eq!(
            (s.pool.as_str(), s.ts, s.nonce.as_str()),
            ("farm", 1_700_000_000, "abcdefgh12")
        );
        assert_eq!(s.sig, vec![9u8; 64]);
        // any order, spaces after commas, padded standard base64 too
        let std = base64::engine::general_purpose::STANDARD.encode([9u8; 64]);
        let h = format!("ct-ed25519 sig={std}, nonce=abcdefgh12, ts=5, pool=farm");
        assert_eq!(parse_authorization(&h).unwrap().sig, vec![9u8; 64]);
        for bad in [
            "Bearer ct_abc",
            "CT-Ed25519 pool=farm,ts=1,nonce=abcdefgh12",
            "CT-Ed25519 pool=farm,ts=x,nonce=abcdefgh12,sig=AAAA",
            "CT-Ed25519 pool=farm,ts=1,nonce=short,sig=AAAA",
            "CT-Ed25519 pool=farm,ts=1,nonce=has space12,sig=AAAA",
            "CT-Ed25519 pool=,ts=1,nonce=abcdefgh12,sig=AAAA",
            "CT-Ed25519",
        ] {
            assert_eq!(parse_authorization(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_window_is_five_minutes_either_way() {
        assert!(in_window(1000, 1000));
        assert!(in_window(700, 1000));
        assert!(in_window(1300, 1000));
        assert!(!in_window(699, 1000));
        assert!(!in_window(1301, 1000));
    }

    #[test]
    fn public_keys_in_every_form() {
        let seed: [u8; 32] = hex::decode(SEED_HEX).unwrap().try_into().unwrap();
        let public = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
        let spki: Vec<u8> = [
            &[
                0x30u8, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
            ][..],
            &public[..],
        ]
        .concat();
        let std = base64::engine::general_purpose::STANDARD;
        let pem = format!(
            "-----BEGIN PUBLIC KEY-----\n{}\n-----END PUBLIC KEY-----\n",
            std.encode(&spki)
        );
        for form in [
            hex::encode(public),
            URL_SAFE_NO_PAD.encode(public),
            std.encode(public),
            std.encode(&spki),
            pem,
        ] {
            assert_eq!(parse_public_key(&form).unwrap(), public, "{form}");
        }
        assert!(parse_public_key("").is_err());
        assert!(parse_public_key("AAAA").is_err());
        assert!(parse_public_key(&hex::encode([0u8; 31])).is_err());
    }

    #[test]
    fn worker_ids() {
        assert_eq!(worker_id("w-3").unwrap(), "w-3");
        assert_eq!(worker_id("0").unwrap(), "0");
        for bad in ["", "W1", "a b", "-a", "a-", "x".repeat(41).as_str(), "a\nb"] {
            assert!(worker_id(bad).is_err(), "{bad:?}");
        }
    }
}
