//! `corntchap-cli worker`: unattended workers (a container, a systemd unit). A *pool* is an Ed25519
//! public key registered on the server; whoever holds the private key may mint one cook and the fire
//! that serves it per worker id, all in the pool's pot. `worker mint` writes everything a worker
//! needs into a config directory (credentials, config.toml with one `[[target]]`, opencode.json).
//!
//! Exit codes: 0 ok, 2 usage, 3 auth (the server refused the key, signature or token), 4 the pool is
//! full, 5 OpenCode (unreachable or it refused a session; `station add --wait-opencode`).

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, anyhow};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use clap::{Args, Subcommand};
use ed25519_dalek::{Signer, SigningKey};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    api::{Api, Credentials, Unauthorized, config_dir},
    ui::{self, dim_cell, ok_line, plain, s},
};

pub const USAGE: u8 = 2;
pub const AUTH: u8 = 3;
pub const POOL_FULL: u8 = 4;
pub const OPENCODE: u8 = 5;

/// An error that carries the process exit code.
#[derive(Debug)]
pub struct Exit {
    pub code: u8,
    pub msg: String,
}

impl std::fmt::Display for Exit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.msg)
    }
}

impl std::error::Error for Exit {}

pub fn exit(code: u8, msg: impl Into<String>) -> anyhow::Error {
    Exit {
        code,
        msg: msg.into(),
    }
    .into()
}

fn usage(msg: impl Into<String>) -> anyhow::Error {
    exit(USAGE, msg)
}

/// Give an untyped error (from the REST client) the exit code its HTTP status calls for.
pub fn classify(e: anyhow::Error) -> anyhow::Error {
    if e.downcast_ref::<Exit>().is_some() {
        return e;
    }
    let msg = format!("{e:#}");
    if e.downcast_ref::<Unauthorized>().is_some()
        || msg.contains("(HTTP 403")
        || msg.contains("not logged in")
    {
        return exit(AUTH, msg);
    }
    if msg.contains("(HTTP 409") && msg.contains("is full") {
        return exit(POOL_FULL, msg);
    }
    if msg.contains("(HTTP 400") || msg.contains("(HTTP 422") {
        return exit(USAGE, msg);
    }
    e
}

// ---------------------------------------------------------------- keys

/// DER prefix of a PKCS#8 v1 Ed25519 private key; the 32-byte seed follows.
const PKCS8_PREFIX: [u8; 16] = [
    0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20,
];
/// DER prefix of an Ed25519 SubjectPublicKeyInfo; the 32-byte public key follows.
const SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

fn pem(label: &str, der: &[u8]) -> String {
    let b = STANDARD.encode(der);
    let mut out = format!("-----BEGIN {label}-----\n");
    for chunk in b.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(chunk).unwrap_or_default());
        out.push('\n');
    }
    out.push_str(&format!("-----END {label}-----\n"));
    out
}

/// The DER bytes of the first PEM block, with its label.
fn unpem(text: &str) -> Option<(String, Vec<u8>)> {
    let mut lines = text.lines().map(str::trim);
    let label = lines
        .find_map(|l| l.strip_prefix("-----BEGIN ")?.strip_suffix("-----"))?
        .to_string();
    let mut body = String::new();
    for l in lines {
        if l.starts_with("-----END") {
            return Some((label, STANDARD.decode(body).ok()?));
        }
        body.push_str(l);
    }
    None
}

pub fn private_pem(key: &SigningKey) -> String {
    let mut der = PKCS8_PREFIX.to_vec();
    der.extend_from_slice(&key.to_bytes());
    pem("PRIVATE KEY", &der)
}

pub fn public_pem(key: &SigningKey) -> String {
    let mut der = SPKI_PREFIX.to_vec();
    der.extend_from_slice(&key.verifying_key().to_bytes());
    pem("PUBLIC KEY", &der)
}

/// An Ed25519 private key: a PKCS#8 PEM (what `worker keygen` and `openssl genpkey -algorithm ed25519`
/// write), or the 32-byte seed as 64 hex characters.
pub fn parse_private_key(text: &str) -> Result<SigningKey> {
    let t = text.trim();
    let seed: Vec<u8> = if t.contains("-----BEGIN") {
        let (label, der) = unpem(t).ok_or_else(|| anyhow!("not a valid PEM file"))?;
        if label != "PRIVATE KEY" {
            return Err(anyhow!(
                "the PEM is a {label}, not a PRIVATE KEY (PKCS#8 Ed25519)"
            ));
        }
        // PKCS#8 v1 or v2: the seed follows the algorithm identifier and `04 22 04 20`
        let marker = [0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20];
        let at = der
            .windows(marker.len())
            .position(|w| w == marker)
            .ok_or_else(|| anyhow!("the PEM is not an Ed25519 private key"))?
            + marker.len();
        der.get(at..at + 32)
            .ok_or_else(|| anyhow!("the PEM is truncated"))?
            .to_vec()
    } else if t.len() == 64 && t.bytes().all(|c| c.is_ascii_hexdigit()) {
        hex::decode(t)?
    } else {
        return Err(anyhow!(
            "not an Ed25519 private key: expected a PKCS#8 PEM (`corntchap-cli worker keygen`)"
        ));
    };
    let seed: [u8; 32] = seed
        .try_into()
        .map_err(|_| anyhow!("the key is not 32 bytes"))?;
    Ok(SigningKey::from_bytes(&seed))
}

/// The pool key from a file, from standard input (`-`) or from an inherited descriptor
/// (`/dev/fd/N`, which reads like any file). A container or installer that runs `worker mint` as an
/// unprivileged user hands the key over that way (`--key - < pool.key`), so the key file itself
/// never has to be readable by the user the CLI runs as.
fn load_key(path: &Path) -> Result<SigningKey> {
    let text = if path == Path::new("-") {
        let mut t = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin().lock(), &mut t)
            .map_err(|e| usage(format!("cannot read the pool key from standard input: {e}")))?;
        t
    } else {
        fs::read_to_string(path)
            .map_err(|e| usage(format!("cannot read the pool key {}: {e}", path.display())))?
    };
    parse_private_key(&text).map_err(|e| usage(format!("{}: {e:#}", path.display())))
}

// ---------------------------------------------------------------- signing

/// The identity of a server in a signed request: the lower-cased host of its URL, with the port when
/// it is not the scheme's default (`corn.example.com`, `127.0.0.1:8080`). The server compares it with
/// the host of its own `PUBLIC_URL`, so a signature for one server is no good at another.
pub fn server_identity(url: &str) -> Option<String> {
    let u = reqwest::Url::parse(url.trim()).ok()?;
    let host = u.host_str()?.to_ascii_lowercase();
    Some(match u.port() {
        Some(p) => format!("{host}:{p}"),
        None => host,
    })
}

/// `corntchap-worker-v1\n{METHOD}\n{host}\n{path}\n{pool}\n{ts}\n{nonce}\n{hex(sha256(body))}` with
/// `host` the [`server_identity`] and `path` relative to the API root (`/workers/mint`).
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
        "corntchap-worker-v1\n{}\n{host}\n{path}\n{pool}\n{ts}\n{nonce}\n{}",
        method.to_ascii_uppercase(),
        hex::encode(Sha256::digest(body))
    )
}

/// The `Authorization` header value of a signed request.
#[allow(clippy::too_many_arguments)]
pub fn authorization(
    key: &SigningKey,
    method: &str,
    host: &str,
    path: &str,
    pool: &str,
    ts: i64,
    nonce: &str,
    body: &[u8],
) -> String {
    let m = signing_string(method, host, path, pool, ts, nonce, body);
    let sig = key.sign(m.as_bytes()).to_bytes();
    format!(
        "CT-Ed25519 pool={pool},ts={ts},nonce={nonce},sig={}",
        URL_SAFE_NO_PAD.encode(sig)
    )
}

fn random_hex(n: usize) -> Result<String> {
    let mut b = vec![0u8; n];
    getrandom::fill(&mut b).map_err(|e| anyhow!("no randomness: {e}"))?;
    Ok(hex::encode(b))
}

fn http_error(status: reqwest::StatusCode, v: &Value, text: &str) -> anyhow::Error {
    let msg = v["message"].as_str().unwrap_or(text).trim().to_string();
    match status.as_u16() {
        401 => exit(
            AUTH,
            "the server refused the signature (unknown pool, wrong key, a clock more than 5 minutes off, or a replayed request)",
        ),
        403 => exit(AUTH, format!("{msg} (HTTP 403)")),
        409 if msg.contains("is full") => exit(POOL_FULL, format!("{msg} (HTTP 409)")),
        400 | 422 => exit(USAGE, format!("{msg} (HTTP {status})")),
        _ => anyhow!("{msg} (HTTP {status})"),
    }
}

/// POST `body` to `/api/v1{path}` signed with the pool key (`path` relative to the API root).
async fn signed_post(
    server: &str,
    pool: &str,
    key: &SigningKey,
    path: &str,
    body: &Value,
) -> Result<Value> {
    let url = format!("{}/api/v1{path}", server.trim_end_matches('/'));
    let host = server_identity(server)
        .ok_or_else(|| usage(format!("bad server URL {server}: it has no host")))?;
    let body = serde_json::to_vec(body)?;
    let header = authorization(
        key,
        "POST",
        &host,
        path,
        pool,
        chrono::Utc::now().timestamp(),
        &random_hex(16)?,
        &body,
    );
    let resp = Api::new(server, None)
        .http
        .post(&url)
        .header("authorization", header)
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .with_context(|| format!("request to {server} failed"))?;
    let status = resp.status();
    let text = resp.text().await?;
    let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if !status.is_success() {
        return Err(http_error(status, &v, &text));
    }
    Ok(v)
}

// ---------------------------------------------------------------- files

/// Write `data` to `path` through a temp file and a rename, so a reader never sees half a file.
/// New files are created with `mode` (unix) from the start, never briefly world-readable.
pub fn write_atomic(path: &Path, data: &[u8], mode: u32) -> Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = path.with_file_name(format!(".{name}.tmp{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let res = (|| -> Result<()> {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(mode);
        }
        #[cfg(not(unix))]
        let _ = mode;
        let mut f = opts.open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res.with_context(|| format!("writing {}", path.display()))
}

fn write_private(path: &Path, data: &str) -> Result<()> {
    write_atomic(path, data.as_bytes(), 0o600)
}

fn abs(p: &Path) -> PathBuf {
    std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())
}

fn toml_str(v: &str) -> String {
    toml::Value::String(v.to_string()).to_string()
}

/// What `worker mint` records about the worker (no secrets): `worker.json`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct WorkerFile {
    pub server: String,
    pub pool: Option<String>,
    pub worker: String,
    pub cook: String,
    pub fire: String,
    pub team: String,
    pub pot: String,
    #[serde(default)]
    pub agent_kind: String,
    #[serde(default)]
    pub max_leases: i64,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub minted_at: String,
    /// Where `cook.token` and `opencode.json` were written, when not next to this file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_dir: Option<String>,
}

/// What `worker mint` writes into the config directory, the relay's: both tokens, the relay's
/// `[[target]]` and what it recorded about the worker. The fire token is in here only.
const RELAY_FILES: [&str; 3] = ["credentials.toml", "config.toml", "worker.json"];
/// What it writes into the agent directory (the config directory unless `--agent-dir` says
/// otherwise): the cook token and OpenCode's config, which are all the agent's OpenCode needs.
const AGENT_FILES: [&str; 2] = ["cook.token", "opencode.json"];

fn minted_files() -> Vec<&'static str> {
    RELAY_FILES
        .iter()
        .chain(AGENT_FILES.iter())
        .copied()
        .collect()
}

/// The worker this config directory was minted for, if any.
pub fn local_worker() -> Option<WorkerFile> {
    read_worker(&config_dir())
}

fn read_worker(dir: &Path) -> Option<WorkerFile> {
    serde_json::from_str(&fs::read_to_string(dir.join("worker.json")).ok()?).ok()
}

/// How the worker's OpenCode is reached and which model it uses.
#[derive(Args, Clone)]
pub struct RuntimeArgs {
    /// Where the files go (default: the CLI's config directory, CORNTCHAP_CONFIG_DIR).
    #[arg(long)]
    pub dir: Option<PathBuf>,
    /// Where `cook.token` and `opencode.json` go (default: --dir). Give the agent's OpenCode a
    /// directory of its own when it runs as another user than the relay: the relay's `credentials.toml`
    /// (with the fire token, which acts for the worker's owner) then stays out of the agent's reach.
    #[arg(long)]
    pub agent_dir: Option<PathBuf>,
    /// The worker's OpenCode server (`config.toml`'s `[[target]]` url).
    #[arg(long, default_value = "http://127.0.0.1:4096")]
    pub opencode_url: String,
    /// The environment variable that holds OpenCode's server password (`password_env` of the target).
    #[arg(long)]
    pub opencode_password_env: Option<String>,
    /// The model id: with an LLM endpoint, served by it; otherwise OpenCode's `provider/model`.
    #[arg(long)]
    pub model: Option<String>,
    /// The OpenAI-compatible endpoint, e.g. https://llm.example.com/v1 (written into opencode.json).
    #[arg(long, conflicts_with = "llm_base_url_env")]
    pub llm_base_url: Option<String>,
    /// Name of an environment variable OpenCode reads the endpoint from (`{env:NAME}`).
    #[arg(long)]
    pub llm_base_url_env: Option<String>,
    /// File with the endpoint's API key (OpenCode reads it as `{file:PATH}`; the key is never copied).
    #[arg(long)]
    pub llm_key_file: Option<PathBuf>,
}

impl RuntimeArgs {
    fn dir(&self) -> PathBuf {
        self.dir.clone().unwrap_or_else(config_dir)
    }
    /// The agent directory: the flag, else the one worker.json recorded, else the config directory.
    fn agent_dir(&self, recorded: Option<&str>) -> PathBuf {
        self.agent_dir
            .clone()
            .or_else(|| recorded.map(PathBuf::from))
            .unwrap_or_else(|| self.dir())
    }
}

/// OpenCode's `opencode.json` for a worker: the corntchap MCP server of its pot (bearer token read
/// from `cook.token`), the LLM provider, and permissions that never wait for a person.
pub fn opencode_json(w: &WorkerFile, cook_token: &Path, ra: &RuntimeArgs) -> Value {
    let mut cfg = json!({
        "$schema": "https://opencode.ai/config.json",
        "share": "disabled",
        "autoupdate": false,
        "permission": {"edit": "allow", "bash": "allow", "webfetch": "allow",
                       "external_directory": "deny", "doom_loop": "deny"},
        "mcp": {"corntchap": {
            "type": "remote",
            "url": format!("{}/mcp/{}", w.server.trim_end_matches('/'), w.pot),
            "enabled": true,
            "oauth": false,
            "headers": {"Authorization": format!("Bearer {{file:{}}}", abs(cook_token).display())},
        }},
    });
    let base = ra
        .llm_base_url_env
        .as_ref()
        .map(|e| format!("{{env:{e}}}"))
        .or_else(|| ra.llm_base_url.clone());
    match (&base, &ra.model) {
        (Some(base), Some(model)) => {
            let mut options = json!({"baseURL": base});
            if let Some(k) = &ra.llm_key_file {
                options["apiKey"] = json!(format!("{{file:{}}}", abs(k).display()));
            }
            cfg["provider"] = json!({"llm": {
                "npm": "@ai-sdk/openai-compatible",
                "name": "LLM",
                "options": options,
                "models": {model.clone(): {"name": model}},
            }});
            cfg["model"] = json!(format!("llm/{model}"));
            cfg["small_model"] = json!(format!("llm/{model}"));
        }
        (None, Some(model)) => cfg["model"] = json!(model),
        _ => {}
    }
    cfg
}

/// The relay's `config.toml`: one `[[target]]` for the worker's cook that says where its OpenCode is.
pub fn config_toml(w: &WorkerFile, ra: &RuntimeArgs) -> String {
    let mut t = format!(
        "# written by `corntchap-cli worker mint`; `worker opencode-config` rewrites it\n[[target]]\nagent        = {}\nadapter      = \"opencode\"\nurl          = {}\n",
        toml_str(&w.cook),
        toml_str(&ra.opencode_url)
    );
    if let Some(e) = &ra.opencode_password_env {
        t.push_str(&format!("password_env = {}\n", toml_str(e)));
    }
    t
}

fn write_runtime_files(
    dir: &Path,
    agent_dir: &Path,
    w: &WorkerFile,
    ra: &RuntimeArgs,
) -> Result<()> {
    write_private(&dir.join("config.toml"), &config_toml(w, ra))?;
    let oc = opencode_json(w, &agent_dir.join("cook.token"), ra);
    write_private(
        &agent_dir.join("opencode.json"),
        &(serde_json::to_string_pretty(&oc)? + "\n"),
    )
}

// ---------------------------------------------------------------- commands

#[derive(Subcommand)]
pub enum WorkerCmd {
    /// Generate a pool keypair: PKCS#8 PEM private key (0600) in FILE, the public key in FILE.pub.
    /// An existing valid key is kept (only its .pub is restored) unless --force.
    Keygen {
        #[arg(long)]
        out: PathBuf,
        /// Replace an existing key (workers signed with the old one can no longer mint).
        #[arg(long)]
        force: bool,
    },
    /// Worker pools: a public key that may mint workers into one pot.
    #[command(subcommand)]
    Pool(PoolCmd),
    /// Mint a worker: its cook, its fire, fresh tokens for both, and the files it runs from
    /// (credentials.toml, config.toml, worker.json in --dir; cook.token, opencode.json in --agent-dir, default --dir; all 0600).
    /// Signed with the pool key (--pool --key --worker), or as yourself: --pool --worker for a pool
    /// you own, or --team --pot --name for a worker with no pool. Minting again rotates the tokens.
    /// Exit codes: 0 ok, 2 usage, 3 auth, 4 pool full, 5 OpenCode.
    Mint(MintArgs),
    /// Rewrite opencode.json and config.toml from worker.json (a changed model, endpoint or OpenCode
    /// address) without minting, so the tokens stay.
    #[command(name = "opencode-config")]
    OpencodeConfig {
        #[command(flatten)]
        rt: RuntimeArgs,
        /// Print opencode.json instead of writing the files.
        #[arg(long)]
        stdout: bool,
    },
    /// List workers (the ones you own; super-admins: all).
    Ls {
        #[arg(long)]
        pool: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Retire a worker: its cook and fire are deleted (leases released). Signed with the pool key
    /// (--pool --key --worker), or as yourself (--pool --worker, or --name). Defaults come from
    /// worker.json of the config directory; its minted files are removed.
    Retire(RetireArgs),
}

#[derive(Subcommand)]
pub enum PoolCmd {
    /// Register a pool: the public key of a `worker keygen` pair, one pot, optional limits.
    Add {
        name: String,
        #[arg(long)]
        team: String,
        #[arg(long)]
        pot: String,
        /// File with the public key (the .pub of keygen; a private key file works too).
        #[arg(
            long,
            conflicts_with = "public_key",
            required_unless_present = "public_key"
        )]
        public_key_file: Option<PathBuf>,
        /// The public key itself: 32 bytes in base64 or hex, or an SPKI PEM.
        #[arg(long)]
        public_key: Option<String>,
        /// The workers' cook kind (default opencode).
        #[arg(long)]
        agent_kind: Option<String>,
        /// Cook name prefix: worker 3 becomes <prefix>3 (default <pool>-).
        #[arg(long)]
        name_prefix: Option<String>,
        #[arg(long)]
        max_workers: Option<i64>,
        /// How many tasks each worker's cook may hold at once.
        #[arg(long)]
        max_leases: Option<i64>,
        #[arg(long)]
        json: bool,
    },
    /// List your pools.
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// Delete a pool. It must have no workers unless --force, which retires them first.
    Rm {
        name: String,
        #[arg(long)]
        force: bool,
        /// Do not ask first (required without a terminal).
        #[arg(short = 'y', long)]
        yes: bool,
    },
}

#[derive(Args)]
pub struct MintArgs {
    /// The pool (signed with --key; as yourself without it, for a pool you own).
    #[arg(long, conflicts_with_all = ["team", "pot", "name"])]
    pub pool: Option<String>,
    /// The pool's private key (PKCS#8 PEM).
    #[arg(long, requires = "pool")]
    pub key: Option<PathBuf>,
    /// The worker id inside the pool: lower-case letters, digits, '.', '_' and '-' (at most 40).
    #[arg(long, requires = "pool")]
    pub worker: Option<String>,
    /// A worker with no pool: its team,
    #[arg(long, requires_all = ["pot", "name"])]
    pub team: Option<String>,
    /// its pot
    #[arg(long)]
    pub pot: Option<String>,
    /// and its cook's name (its fire is NAME-fire).
    #[arg(long)]
    pub name: Option<String>,
    /// Without a pool: the cook's kind (default opencode).
    #[arg(long, requires = "name")]
    pub agent_kind: Option<String>,
    /// Without a pool: how many tasks the cook may hold at once.
    #[arg(long, requires = "name")]
    pub max_leases: Option<i64>,
    /// The server (default: CORNTCHAP_SERVER, else the one `login` stored).
    #[arg(long)]
    pub server: Option<String>,
    #[command(flatten)]
    pub rt: RuntimeArgs,
    /// Mint again (rotating the tokens) although this directory is minted, or replace what is there.
    #[arg(long)]
    pub force: bool,
    #[arg(long)]
    pub json: bool,
}

#[derive(Args)]
pub struct RetireArgs {
    #[arg(long)]
    pub pool: Option<String>,
    #[arg(long, requires = "pool")]
    pub key: Option<PathBuf>,
    #[arg(long)]
    pub worker: Option<String>,
    /// A worker with no pool, by its cook's name.
    #[arg(long, conflicts_with_all = ["pool", "key", "worker"])]
    pub name: Option<String>,
    #[arg(long)]
    pub server: Option<String>,
    /// Config directory of the worker (default: the CLI's).
    #[arg(long)]
    pub dir: Option<PathBuf>,
    /// Do not ask first (as yourself; the pool key never asks).
    #[arg(short = 'y', long)]
    pub yes: bool,
    #[arg(long)]
    pub json: bool,
}

pub async fn run(cmd: WorkerCmd) -> Result<()> {
    run_inner(cmd).await.map_err(classify)
}

async fn run_inner(cmd: WorkerCmd) -> Result<()> {
    match cmd {
        WorkerCmd::Keygen { out, force } => keygen(&out, force),
        WorkerCmd::Pool(p) => pool(p).await,
        WorkerCmd::Mint(a) => mint(a).await,
        WorkerCmd::OpencodeConfig { rt, stdout } => opencode_config(rt, stdout),
        WorkerCmd::Ls { pool, json } => {
            let api = Api::from_creds(false)?;
            let mut r = api.raw(reqwest::Method::GET, "/workers");
            if let Some(p) = &pool {
                r = r.query(&[("pool", p)]);
            }
            let v = api.send(r).await?;
            crate::show(&v, json, workers_table);
            Ok(())
        }
        WorkerCmd::Retire(a) => retire(a).await,
    }
}

fn keygen(out: &Path, force: bool) -> Result<()> {
    let pubf = PathBuf::from(format!("{}.pub", out.display()));
    if out.exists() && !force {
        let key = load_key(out)?;
        if !pubf.exists() {
            write_atomic(&pubf, public_pem(&key).as_bytes(), 0o644)?;
        }
        ok_line(format!(
            "{} already holds a pool key; kept it (public key: {}). --force makes a new one.",
            out.display(),
            pubf.display()
        ));
        return Ok(());
    }
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).map_err(|e| anyhow!("no randomness: {e}"))?;
    let key = SigningKey::from_bytes(&seed);
    write_atomic(out, private_pem(&key).as_bytes(), 0o600)?;
    write_atomic(&pubf, public_pem(&key).as_bytes(), 0o644)?;
    ok_line(format!(
        "wrote the pool key {} (keep it secret) and its public key {}",
        out.display(),
        pubf.display()
    ));
    println!(
        "Next: corntchap-cli worker pool add <name> --team <TEAM> --pot <POT> --public-key-file {}",
        pubf.display()
    );
    Ok(())
}

async fn pool(cmd: PoolCmd) -> Result<()> {
    match cmd {
        PoolCmd::Add {
            name,
            team,
            pot,
            public_key_file,
            public_key,
            agent_kind,
            name_prefix,
            max_workers,
            max_leases,
            json,
        } => {
            let public_key = match (public_key, public_key_file) {
                (Some(k), _) => k.trim().to_string(),
                (None, Some(f)) => {
                    let text = fs::read_to_string(&f)
                        .map_err(|e| usage(format!("cannot read {}: {e}", f.display())))?;
                    if text.contains("PRIVATE KEY") {
                        // a private key file: send its public half only
                        hex::encode(
                            parse_private_key(&text)
                                .map_err(|e| usage(format!("{}: {e:#}", f.display())))?
                                .verifying_key()
                                .to_bytes(),
                        )
                    } else {
                        text.trim().to_string()
                    }
                }
                (None, None) => return Err(usage("--public-key-file or --public-key")),
            };
            let r = Api::from_creds(false)?
                .post(
                    "/worker-pools",
                    json!({"name": name, "team": team, "pot": pot, "public_key": public_key,
                           "agent_kind": agent_kind, "name_prefix": name_prefix,
                           "max_workers": max_workers, "max_leases": max_leases}),
                )
                .await?;
            if json {
                crate::out(&r);
            } else {
                ok_line(format!(
                    "pool {} registered for pot {} of team {} (cooks {}<id>, up to {} workers)",
                    s(&r, "name"),
                    s(&r, "pot"),
                    s(&r, "team"),
                    s(&r, "name_prefix"),
                    s(&r, "max_workers")
                ));
                println!(
                    "Next: a worker mints itself with `corntchap-cli worker mint --pool {} --key <pool.key> --worker <id>` (scripts/worker/setup-ubuntu.sh and deploy/worker do it for you).",
                    s(&r, "name")
                );
            }
            Ok(())
        }
        PoolCmd::Ls { json } => {
            let v = Api::from_creds(false)?.get("/worker-pools").await?;
            crate::show(&v, json, pools_table);
            Ok(())
        }
        PoolCmd::Rm { name, force, yes } => {
            let what = format!(
                "worker pool {name}{}",
                if force {
                    " and every worker in it (their cooks and fires)"
                } else {
                    ""
                }
            );
            if !crate::confirm_delete(&what, yes)? {
                return Ok(());
            }
            let api = Api::from_creds(false)?;
            let mut r = api.raw(reqwest::Method::DELETE, &format!("/worker-pools/{name}"));
            if force {
                r = r.query(&[("force", "true")]);
            }
            let v = api.send(r).await?;
            ok_line(format!(
                "pool {} deleted ({} worker(s) retired)",
                s(&v, "name"),
                v["retired"].as_i64().unwrap_or(0)
            ));
            Ok(())
        }
    }
}

/// How a request is authorized.
enum Who {
    /// Signed with a pool key.
    Pool {
        pool: String,
        key: Box<SigningKey>,
        server: String,
    },
    /// As the signed-in person.
    Person(Api),
}

fn server_of(flag: Option<&str>) -> Result<String> {
    flag.map(|s| s.trim_end_matches('/').to_string())
        .or_else(|| {
            Credentials::load()
                .server
                .map(|s| s.trim_end_matches('/').to_string())
        })
        .ok_or_else(|| usage("which server? pass --server URL (or set CORNTCHAP_SERVER)"))
}

fn person(server: &str) -> Result<Api> {
    let token = Credentials::load().token.ok_or_else(|| {
        exit(
            AUTH,
            "not signed in: run `corntchap-cli login <server-url>`, or sign with a pool key (--pool --key --worker)",
        )
    })?;
    Ok(Api::new(server, Some(token)))
}

impl Who {
    async fn post(&self, path: &str, body: Value) -> Result<Value> {
        match self {
            Who::Pool { pool, key, server } => signed_post(server, pool, key, path, &body).await,
            Who::Person(api) => api.post(path, body).await,
        }
    }
    fn server(&self) -> &str {
        match self {
            Who::Pool { server, .. } => server,
            Who::Person(api) => &api.server,
        }
    }
}

fn valid_id(what: &str, v: &str) -> Result<()> {
    let ok = !v.is_empty()
        && v.len() <= 40
        && v.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && v.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'));
    if ok {
        Ok(())
    } else {
        Err(usage(format!(
            "{what} {v:?}: lower-case letters, digits, '.', '_' and '-' (at most 40, starting with a letter or digit)"
        )))
    }
}

async fn mint(a: MintArgs) -> Result<()> {
    let dir = a.rt.dir();
    let agent_dir = a.rt.agent_dir(None);
    let server = server_of(a.server.as_deref())?;
    // who mints what
    let (who, body, pool_name, worker_id) = match (&a.pool, &a.key) {
        (Some(pool), Some(key)) => {
            let w = a
                .worker
                .clone()
                .ok_or_else(|| usage("--worker is required with --pool"))?;
            valid_id("worker", &w)?;
            (
                Who::Pool {
                    pool: pool.clone(),
                    key: Box::new(load_key(key)?),
                    server: server.clone(),
                },
                json!({"worker": w}),
                Some(pool.clone()),
                w,
            )
        }
        (Some(pool), None) => {
            let w = a
                .worker
                .clone()
                .ok_or_else(|| usage("--worker is required with --pool"))?;
            valid_id("worker", &w)?;
            (
                Who::Person(person(&server)?),
                json!({"pool": pool, "worker": w}),
                Some(pool.clone()),
                w,
            )
        }
        (None, _) => {
            let (Some(team), Some(pot), Some(name)) = (&a.team, &a.pot, &a.name) else {
                return Err(usage(
                    "say what to mint: --pool P --key FILE --worker ID (signed), --pool P --worker ID (as yourself), or --team T --pot POT --name NAME",
                ));
            };
            valid_id("name", name)?;
            let mut b = json!({"team": team, "pot": pot, "name": name});
            if let Some(k) = &a.agent_kind {
                b["agent_kind"] = json!(k);
            }
            if let Some(n) = a.max_leases {
                b["max_leases"] = json!(n);
            }
            (Who::Person(person(&server)?), b, None, name.clone())
        }
    };

    // idempotence: this directory is already this worker's; a login of someone else is not ours to replace
    let have = read_worker(&dir);
    if let Some(h) = &have
        && !a.force
    {
        let same = h.pool == pool_name && h.worker == worker_id && h.server == server;
        if same
            && RELAY_FILES.iter().all(|f| dir.join(f).is_file())
            && AGENT_FILES.iter().all(|f| agent_dir.join(f).is_file())
        {
            if a.json {
                crate::out(
                    &json!({"created": false, "minted": false, "worker": h.worker,
                    "cook": h.cook, "fire": h.fire, "dir": dir}),
                );
            } else {
                ok_line(format!(
                    "{} is already minted as worker {} (cook {}, fire {}); nothing changed. --force mints again and rotates the tokens.",
                    dir.display(),
                    h.worker,
                    h.cook,
                    h.fire
                ));
            }
            return Ok(());
        }
        if !same {
            return Err(usage(format!(
                "{} holds worker {} of {}: use another --dir, or --force to replace it",
                dir.display(),
                h.worker,
                h.pool.as_deref().unwrap_or("no pool")
            )));
        }
    } else if have.is_none()
        && !a.force
        && fs::read_to_string(dir.join("credentials.toml"))
            .ok()
            .and_then(|t| toml::from_str::<Credentials>(&t).ok())
            .is_some_and(|c| c.token.is_some() || c.relay_token.is_some())
    {
        return Err(usage(format!(
            "{} holds a login that is not a worker's: use another --dir, or --force to replace it",
            dir.display()
        )));
    }

    let r = who.post("/workers/mint", body).await?;
    let field = |k: &str| r[k].as_str().unwrap_or_default().to_string();
    let (cook_token, fire_token, mcp_token) =
        (field("cook_token"), field("fire_token"), field("mcp_token"));
    if cook_token.is_empty() || fire_token.is_empty() || mcp_token.is_empty() {
        return Err(anyhow!(
            "the server's answer has no tokens: is it a 1a server?"
        ));
    }
    let w = WorkerFile {
        server: who.server().to_string(),
        pool: r["pool"].as_str().map(String::from).or(pool_name),
        worker: field("worker"),
        cook: field("cook"),
        fire: field("fire"),
        team: field("team"),
        pot: field("pot"),
        agent_kind: field("agent_kind"),
        max_leases: r["max_leases"].as_i64().unwrap_or(1),
        target: r["target"].as_str().map(String::from),
        minted_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        agent_dir: (agent_dir != dir).then(|| abs(&agent_dir).display().to_string()),
    };
    // the tokens are rotated server-side already: write everything, the done-marker last
    let creds = Credentials {
        server: Some(w.server.clone()),
        token: Some(cook_token.clone()),
        relay_token: Some(fire_token),
    };
    write_private(
        &dir.join("credentials.toml"),
        &toml::to_string_pretty(&creds)?,
    )?;
    // the agent's file holds the pot-bound token (the pot's MCP URL only); the unscoped cook token
    // stays in credentials.toml, the relay's
    write_private(&agent_dir.join("cook.token"), &mcp_token)?;
    write_runtime_files(&dir, &agent_dir, &w, &a.rt)?;
    write_private(
        &dir.join("worker.json"),
        &(serde_json::to_string_pretty(&w)? + "\n"),
    )?;
    let created = r["created"].as_bool().unwrap_or(false);
    if a.json {
        crate::out(
            &json!({"created": created, "minted": true, "pool": w.pool, "worker": w.worker,
            "cook": w.cook, "fire": w.fire, "team": w.team, "pot": w.pot, "dir": abs(&dir),
            "files": minted_files()}),
        );
    } else {
        ok_line(format!(
            "{} worker {}{}: cook {}, fire {} in pot {} (files in {})",
            if created {
                "minted"
            } else {
                "minted again (tokens rotated)"
            },
            w.worker,
            w.pool
                .as_deref()
                .map(|p| format!(" of pool {p}"))
                .unwrap_or_default(),
            w.cook,
            w.fire,
            w.pot,
            dir.display()
        ));
    }
    Ok(())
}

fn opencode_config(rt: RuntimeArgs, stdout: bool) -> Result<()> {
    let dir = rt.dir();
    let w = read_worker(&dir).ok_or_else(|| {
        usage(format!(
            "{} has no worker.json: run `corntchap-cli worker mint` first",
            dir.display()
        ))
    })?;
    let agent_dir = rt.agent_dir(w.agent_dir.as_deref());
    if stdout {
        let oc = opencode_json(&w, &agent_dir.join("cook.token"), &rt);
        println!("{}", serde_json::to_string_pretty(&oc)?);
        return Ok(());
    }
    write_runtime_files(&dir, &agent_dir, &w, &rt)?;
    ok_line(format!(
        "wrote {} and {}",
        agent_dir.join("opencode.json").display(),
        dir.join("config.toml").display()
    ));
    Ok(())
}

async fn retire(a: RetireArgs) -> Result<()> {
    let dir = a.dir.clone().unwrap_or_else(config_dir);
    let local = read_worker(&dir);
    let server = match (&a.server, &local) {
        (Some(s), _) => s.trim_end_matches('/').to_string(),
        (None, Some(l)) => l.server.clone(),
        (None, None) => server_of(None)?,
    };
    let (who, body, label, signed, pool_name) = if let Some(name) = &a.name {
        (
            Who::Person(person(&server)?),
            json!({"name": name}),
            name.clone(),
            false,
            None,
        )
    } else {
        let pool = a
            .pool
            .clone()
            .or_else(|| local.as_ref().and_then(|l| l.pool.clone()))
            .ok_or_else(|| usage("which worker? --pool P --worker ID (or --name NAME)"))?;
        let worker = a
            .worker
            .clone()
            .or_else(|| local.as_ref().map(|l| l.worker.clone()))
            .ok_or_else(|| usage("--worker is required"))?;
        match &a.key {
            Some(k) => (
                Who::Pool {
                    pool: pool.clone(),
                    key: Box::new(load_key(k)?),
                    server: server.clone(),
                },
                json!({"worker": worker}),
                format!("{worker} of {pool}"),
                true,
                Some(pool.clone()),
            ),
            None => (
                Who::Person(person(&server)?),
                json!({"pool": pool, "worker": worker}),
                format!("{worker} of {pool}"),
                false,
                Some(pool.clone()),
            ),
        }
    };
    if !signed {
        let what = format!("worker {label}: its cook and fire are deleted");
        if !crate::confirm_delete(&what, a.yes)? {
            return Ok(());
        }
    }
    let r = who.post("/workers/retire", body).await?;
    // forget the local files only when they are this very worker's: the pool, the worker and the
    // server must all match what worker.json says, so retiring another worker (or the same id at
    // another server) never deletes the files of the one this directory holds
    if let Some(l) = &local
        && r["worker"].as_str() == Some(l.worker.as_str())
        && pool_name == l.pool
        && same_server(who.server(), &l.server)
    {
        let agent_dir = l.agent_dir.as_deref().map(PathBuf::from);
        for f in RELAY_FILES {
            let _ = fs::remove_file(dir.join(f));
        }
        for f in AGENT_FILES {
            let _ = fs::remove_file(agent_dir.as_deref().unwrap_or(&dir).join(f));
        }
    }
    if a.json {
        crate::out(&r);
    } else {
        ok_line(format!(
            "worker {} retired (cook {}, fire {} deleted)",
            s(&r, "worker"),
            s(&r, "cook"),
            s(&r, "fire")
        ));
    }
    Ok(())
}

/// The same server, whatever trailing slash or letter case the URL was written with.
fn same_server(a: &str, b: &str) -> bool {
    a.trim()
        .trim_end_matches('/')
        .eq_ignore_ascii_case(b.trim().trim_end_matches('/'))
}

fn workers_table(v: &Value) -> String {
    let rows = v
        .as_array()
        .into_iter()
        .flatten()
        .map(|w| {
            let lit = w["fire_lit"] == true;
            vec![
                plain(s(w, "pool")),
                plain(s(w, "worker")),
                plain(s(w, "cook")),
                plain(s(w, "fire")),
                plain(if lit { "lit" } else { "dark" }),
                dim_cell(
                    w["last_seen_at"]
                        .as_str()
                        .map(ui::age)
                        .unwrap_or_else(|| "never".into()),
                ),
                plain(s(w, "pot")),
            ]
        })
        .collect();
    ui::table(
        &["pool", "worker", "cook", "fire", "state", "seen", "pot"],
        rows,
        "no workers (mint one: `corntchap-cli worker mint`)",
    )
}

fn pools_table(v: &Value) -> String {
    let rows = v
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| {
            vec![
                plain(s(p, "name")),
                plain(format!("{} / {}", s(p, "team"), s(p, "pot"))),
                plain(s(p, "agent_kind")),
                plain(s(p, "name_prefix")),
                plain(format!("{}/{}", s(p, "workers"), s(p, "max_workers"))),
                plain(if p["disabled"] == true {
                    "disabled"
                } else {
                    "active"
                }),
            ]
        })
        .collect();
    ui::table(
        &["pool", "team / pot", "kind", "prefix", "workers", "state"],
        rows,
        "no worker pools (`corntchap-cli worker keygen`, then `worker pool add`)",
    )
}

/// Wait until `f` yields a value or `limit` passes; the last error says why not.
pub async fn wait_for<T, F, Fut>(limit: Duration, mut f: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let end = tokio::time::Instant::now() + limit;
    let mut pause = Duration::from_millis(500);
    loop {
        match f().await {
            Ok(v) => return Ok(v),
            Err(e) if tokio::time::Instant::now() + pause >= end => return Err(e),
            Err(_) => {
                tokio::time::sleep(pause).await;
                pause = (pause * 2).min(Duration::from_secs(4));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEED_HEX: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
    const BODY: &str = r#"{"worker":"3"}"#;

    fn seed_key() -> SigningKey {
        let seed: [u8; 32] = hex::decode(SEED_HEX).unwrap().try_into().unwrap();
        SigningKey::from_bytes(&seed)
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "cc-worker-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn the_plans_test_vector_signs_exactly() {
        let key = seed_key();
        assert_eq!(
            hex::encode(key.verifying_key().to_bytes()),
            "03a107bff3ce10be1d70dd18e74bc09967e4d6309ba50d5f1ddc8664125531b8"
        );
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
            m,
            "corntchap-worker-v1\nPOST\ncorn.example.com\n/workers/mint\nfarm\n1700000000\nn0nce-abc123\nc42e574057cff1aad8ee6273ac719a6c5c70cf6e338516300eeeaf34da7819b0"
        );
        let sig = key.sign(m.as_bytes()).to_bytes();
        assert_eq!(
            hex::encode(sig),
            "ecdcf6e65b13b7aab6b5e3230ebc91ac8e9aa2c7fd99b1b858724957823661aa92d85e264b28855200f2b7228508800bba4731bbfd065ad15f1366872a88fb04"
        );
        let h = authorization(
            &key,
            "post",
            "corn.example.com",
            "/workers/mint",
            "farm",
            1_700_000_000,
            "n0nce-abc123",
            BODY.as_bytes(),
        );
        assert_eq!(
            h,
            "CT-Ed25519 pool=farm,ts=1700000000,nonce=n0nce-abc123,sig=7Nz25lsTt6q2teMjDryRrI6aosf9mbG4WHJJV4I2YaqS2F4mSyiFUgDytyKFCIALukcxu_0GWtFfE2aHKoj7BA"
        );
    }

    #[test]
    fn the_server_identity_is_the_host_of_the_url() {
        assert_eq!(
            server_identity("https://Corn.Example.com/").as_deref(),
            Some("corn.example.com")
        );
        assert_eq!(
            server_identity("https://corn.example.com:443/x").as_deref(),
            Some("corn.example.com")
        );
        assert_eq!(
            server_identity("http://127.0.0.1:8080/prefix").as_deref(),
            Some("127.0.0.1:8080")
        );
        assert_eq!(server_identity("nonsense"), None);
    }

    #[test]
    fn keys_round_trip_through_pem() {
        let key = seed_key();
        let pem = private_pem(&key);
        assert!(pem.starts_with("-----BEGIN PRIVATE KEY-----\n"), "{pem}");
        assert_eq!(parse_private_key(&pem).unwrap().to_bytes(), key.to_bytes());
        // what openssl writes for this seed (a PKCS#8 v1 document)
        let der = {
            let mut d = PKCS8_PREFIX.to_vec();
            d.extend_from_slice(&key.to_bytes());
            d
        };
        assert_eq!(der.len(), 48);
        assert_eq!(
            parse_private_key(SEED_HEX).unwrap().to_bytes(),
            key.to_bytes()
        );
        let public = public_pem(&key);
        let (label, spki) = unpem(&public).unwrap();
        assert_eq!(label, "PUBLIC KEY");
        assert_eq!(&spki[..12], &SPKI_PREFIX);
        assert_eq!(&spki[12..], &key.verifying_key().to_bytes());
        assert!(parse_private_key(&public).is_err());
        assert!(parse_private_key("nonsense").is_err());
    }

    #[test]
    fn keygen_writes_0600_and_keeps_an_existing_key() {
        let d = tmp("keygen");
        let f = d.join("pool.key");
        keygen(&f, false).unwrap();
        let first = fs::read_to_string(&f).unwrap();
        assert!(d.join("pool.key.pub").is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&f).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        // run again: the key stays, a lost .pub is restored
        fs::remove_file(d.join("pool.key.pub")).unwrap();
        keygen(&f, false).unwrap();
        assert_eq!(fs::read_to_string(&f).unwrap(), first);
        let k = parse_private_key(&first).unwrap();
        assert_eq!(
            fs::read_to_string(d.join("pool.key.pub")).unwrap(),
            public_pem(&k)
        );
        keygen(&f, true).unwrap();
        assert_ne!(fs::read_to_string(&f).unwrap(), first);
        let _ = fs::remove_dir_all(d);
    }

    fn rt(dir: &Path) -> RuntimeArgs {
        RuntimeArgs {
            dir: Some(dir.to_path_buf()),
            agent_dir: None,
            opencode_url: "http://127.0.0.1:4096".into(),
            opencode_password_env: Some("OPENCODE_SERVER_PASSWORD".into()),
            model: Some("qwen3-coder".into()),
            llm_base_url: None,
            llm_base_url_env: Some("WORKER_LLM_BASE_URL".into()),
            llm_key_file: Some(PathBuf::from("/etc/w/llm.key")),
        }
    }

    fn wf() -> WorkerFile {
        WorkerFile {
            server: "https://corn.example.com/".into(),
            pool: Some("farm".into()),
            worker: "3".into(),
            cook: "farm-3".into(),
            fire: "farm-3-fire".into(),
            team: "acme".into(),
            pot: "PAY".into(),
            agent_kind: "opencode".into(),
            max_leases: 1,
            target: None,
            minted_at: "2026-12-09T00:00:00Z".into(),
            agent_dir: None,
        }
    }

    #[test]
    fn opencode_json_points_at_the_pot_and_reads_secrets_from_files() {
        let d = PathBuf::from("/var/lib/w/config");
        let v = opencode_json(&wf(), &d.join("cook.token"), &rt(&d));
        let m = &v["mcp"]["corntchap"];
        assert_eq!(m["type"], "remote");
        assert_eq!(m["url"], "https://corn.example.com/mcp/PAY");
        assert_eq!(m["oauth"], false);
        // the absolute path as this OS writes it (on Windows /var/... gets a drive and backslashes)
        assert_eq!(
            m["headers"]["Authorization"],
            format!("Bearer {{file:{}}}", abs(&d.join("cook.token")).display())
        );
        let p = &v["provider"]["llm"];
        assert_eq!(p["options"]["baseURL"], "{env:WORKER_LLM_BASE_URL}");
        assert_eq!(
            p["options"]["apiKey"],
            format!("{{file:{}}}", abs(Path::new("/etc/w/llm.key")).display())
        );
        assert!(p["models"]["qwen3-coder"].is_object());
        assert_eq!(v["model"], "llm/qwen3-coder");
        // no secret value appears in it
        assert!(!v.to_string().contains("ct_"));
    }

    #[test]
    fn config_toml_has_one_target_for_the_cook() {
        let d = PathBuf::from("/x");
        let t = config_toml(&wf(), &rt(&d));
        let c: crate::relay::RelayConfig = toml::from_str(&t).unwrap();
        assert_eq!(c.target.len(), 1);
        assert_eq!(c.target[0].agent, "farm-3");
        assert_eq!(c.target[0].adapter, "opencode");
        assert_eq!(c.target[0].url.as_deref(), Some("http://127.0.0.1:4096"));
        assert_eq!(
            c.target[0].password_env.as_deref(),
            Some("OPENCODE_SERVER_PASSWORD")
        );
    }

    /// A one-shot HTTP server: records each request (head and body) and answers `reply`.
    async fn fake_server(
        status: u16,
        reply: Value,
    ) -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let seen: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>> = Default::default();
        let log = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = l.accept().await else {
                    return;
                };
                let (log, reply) = (log.clone(), reply.clone());
                tokio::spawn(async move {
                    let mut buf = vec![];
                    let mut tmp = [0u8; 4096];
                    loop {
                        let n = sock.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                            continue;
                        };
                        let head = String::from_utf8_lossy(&buf[..p]).to_string();
                        let want = head
                            .lines()
                            .find_map(|l| {
                                l.to_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        if buf.len() >= p + 4 + want {
                            let body =
                                String::from_utf8_lossy(&buf[p + 4..p + 4 + want]).to_string();
                            log.lock().unwrap().push((head, body));
                            break;
                        }
                    }
                    let body = reply.to_string();
                    let resp = format!(
                        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        (base, seen)
    }

    fn mint_answer() -> Value {
        json!({"pool": "farm", "worker": "3", "cook": "farm-3", "cook_token": "ct_cook", "mcp_token": "ct_mcp",
               "fire": "farm-3-fire", "fire_token": "ct_fire", "target": "t-1", "team": "acme",
               "pot": "PAY", "agent_kind": "opencode", "max_leases": 1, "created": true})
    }

    fn mint_args(server: &str, dir: &Path, key: &Path, force: bool) -> MintArgs {
        MintArgs {
            pool: Some("farm".into()),
            key: Some(key.to_path_buf()),
            worker: Some("3".into()),
            team: None,
            pot: None,
            name: None,
            agent_kind: None,
            max_leases: None,
            server: Some(server.to_string()),
            rt: rt(dir),
            force,
            json: true,
        }
    }

    #[tokio::test]
    async fn mint_signs_writes_the_files_0600_and_is_idempotent() {
        let (server, seen) = fake_server(200, mint_answer()).await;
        let d = tmp("mint");
        let keyf = d.join("pool.key");
        write_private(&keyf, &private_pem(&seed_key())).unwrap();
        let cfg = d.join("cfg");
        mint(mint_args(&server, &cfg, &keyf, false)).await.unwrap();

        // the request carried a signature the pool's public key verifies
        let (head, body) = seen.lock().unwrap()[0].clone();
        assert_eq!(body, r#"{"worker":"3"}"#);
        let auth = head
            .lines()
            .find_map(|l| l.strip_prefix("authorization: "))
            .unwrap();
        let parts: std::collections::HashMap<&str, &str> = auth
            .strip_prefix("CT-Ed25519 ")
            .unwrap()
            .split(',')
            .filter_map(|p| p.split_once('='))
            .collect();
        assert_eq!(parts["pool"], "farm");
        let ts: i64 = parts["ts"].parse().unwrap();
        assert!((chrono::Utc::now().timestamp() - ts).abs() < 30);
        // the head names the request path with its API prefix; what is signed is the host of the
        // server URL and the path from the API root
        assert!(head.starts_with("POST /api/v1/workers/mint "), "{head}");
        let msg = signing_string(
            "POST",
            &server_identity(&server).unwrap(),
            "/workers/mint",
            "farm",
            ts,
            parts["nonce"],
            body.as_bytes(),
        );
        let sig = URL_SAFE_NO_PAD.decode(parts["sig"]).unwrap();
        let sig = ed25519_dalek::Signature::from_slice(&sig).unwrap();
        seed_key()
            .verifying_key()
            .verify_strict(msg.as_bytes(), &sig)
            .unwrap();

        // the files
        for f in minted_files() {
            let p = cfg.join(f);
            assert!(p.is_file(), "{f}");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    fs::metadata(&p).unwrap().permissions().mode() & 0o777,
                    0o600,
                    "{f}"
                );
            }
        }
        let creds: Credentials =
            toml::from_str(&fs::read_to_string(cfg.join("credentials.toml")).unwrap()).unwrap();
        assert_eq!(creds.token.as_deref(), Some("ct_cook"));
        assert_eq!(creds.relay_token.as_deref(), Some("ct_fire"));
        assert_eq!(creds.server.as_deref(), Some(server.as_str()));
        assert_eq!(
            fs::read_to_string(cfg.join("cook.token")).unwrap(),
            "ct_mcp"
        );
        let w = read_worker(&cfg).unwrap();
        assert_eq!(
            (w.cook.as_str(), w.fire.as_str(), w.pot.as_str()),
            ("farm-3", "farm-3-fire", "PAY")
        );
        assert!(
            !fs::read_to_string(cfg.join("worker.json"))
                .unwrap()
                .contains("ct_")
        );
        assert!(
            !fs::read_to_string(cfg.join("opencode.json"))
                .unwrap()
                .contains("ct_")
        );

        // again without --force: nothing happens (no second request); --force mints again
        mint(mint_args(&server, &cfg, &keyf, false)).await.unwrap();
        assert_eq!(seen.lock().unwrap().len(), 1);
        mint(mint_args(&server, &cfg, &keyf, true)).await.unwrap();
        assert_eq!(seen.lock().unwrap().len(), 2);
        // another worker in the same directory is refused without --force
        let mut other = mint_args(&server, &cfg, &keyf, false);
        other.worker = Some("4".into());
        let e = mint(other).await.unwrap_err();
        assert_eq!(e.downcast_ref::<Exit>().unwrap().code, USAGE);
        let _ = fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn mint_maps_server_answers_to_exit_codes() {
        let d = tmp("codes");
        let keyf = d.join("pool.key");
        write_private(&keyf, &private_pem(&seed_key())).unwrap();
        for (status, body, code) in [
            (401, json!({"error": "unauthorized"}), AUTH),
            (
                403,
                json!({"message": "worker pool farm is disabled"}),
                AUTH,
            ),
            (
                409,
                json!({"message": "worker pool farm is full (2 of 2 workers)"}),
                POOL_FULL,
            ),
            (400, json!({"message": "worker is required"}), USAGE),
        ] {
            let (server, _) = fake_server(status, body).await;
            let e = mint(mint_args(
                &server,
                &d.join(format!("c{status}")),
                &keyf,
                false,
            ))
            .await
            .unwrap_err();
            assert_eq!(e.downcast_ref::<Exit>().unwrap().code, code, "{status}");
        }
        // usage errors never reach the network
        let mut bad = mint_args("http://127.0.0.1:1", &d.join("x"), &keyf, false);
        bad.worker = Some("Upper".into());
        let e = mint(bad).await.unwrap_err();
        assert_eq!(e.downcast_ref::<Exit>().unwrap().code, USAGE);
        let _ = fs::remove_dir_all(d);
    }

    fn retire_args(server: Option<String>, key: &Path, dir: &Path) -> RetireArgs {
        RetireArgs {
            pool: None,
            key: Some(key.to_path_buf()),
            worker: None,
            name: None,
            server,
            dir: Some(dir.to_path_buf()),
            yes: false,
            json: true,
        }
    }

    #[tokio::test]
    async fn retire_signs_and_forgets_the_local_files() {
        // one server answers both the mint and the retire
        let mut reply = mint_answer();
        reply["retired"] = json!(true);
        let (server, seen) = fake_server(200, reply).await;
        let d = tmp("retire");
        let keyf = d.join("pool.key");
        write_private(&keyf, &private_pem(&seed_key())).unwrap();
        let cfg = d.join("cfg");
        mint(mint_args(&server, &cfg, &keyf, false)).await.unwrap();
        // pool and worker come from worker.json; the files go only when the server is the same one
        retire(retire_args(Some("http://127.0.0.1:1".into()), &keyf, &cfg))
            .await
            .unwrap_err();
        assert!(cfg.join("worker.json").exists());
        retire(retire_args(Some(server.clone()), &keyf, &cfg))
            .await
            .unwrap();
        let (head, body) = seen.lock().unwrap()[1].clone();
        assert!(head.starts_with("POST /api/v1/workers/retire "), "{head}");
        assert!(head.contains("pool=farm,"), "{head}");
        assert_eq!(body, r#"{"worker":"3"}"#);
        for f in minted_files() {
            assert!(!cfg.join(f).exists(), "{f} is gone");
        }
        let _ = fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn retire_keeps_the_files_of_another_worker() {
        let (server, _) = fake_server(200, mint_answer()).await;
        let d = tmp("retire-other");
        let keyf = d.join("pool.key");
        write_private(&keyf, &private_pem(&seed_key())).unwrap();
        let cfg = d.join("cfg");
        mint(mint_args(&server, &cfg, &keyf, false)).await.unwrap();
        // retiring worker 9 (the answer says worker 3, but the request was for another one) or the
        // same id of another pool leaves this directory alone
        let mut a = retire_args(Some(server.clone()), &keyf, &cfg);
        a.worker = Some("9".into());
        let (server2, _) = fake_server(
            200,
            json!({"retired": true, "worker": "9", "cook": "farm-9", "fire": "farm-9-fire"}),
        )
        .await;
        a.server = Some(server2);
        retire(a).await.unwrap();
        let mut b = retire_args(Some(server.clone()), &keyf, &cfg);
        b.pool = Some("other".into());
        retire(b).await.unwrap();
        for f in minted_files() {
            assert!(cfg.join(f).exists(), "{f} stays");
        }
        let _ = fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn the_fire_token_stays_out_of_the_agent_directory() {
        let (server, _) = fake_server(200, mint_answer()).await;
        let d = tmp("split");
        let keyf = d.join("pool.key");
        write_private(&keyf, &private_pem(&seed_key())).unwrap();
        let (cfg, agent) = (d.join("relay"), d.join("agent"));
        let mut a = mint_args(&server, &cfg, &keyf, false);
        a.rt.agent_dir = Some(agent.clone());
        mint(a).await.unwrap();
        for f in RELAY_FILES {
            assert!(cfg.join(f).is_file(), "{f}");
            assert!(!agent.join(f).exists(), "{f} is not in the agent directory");
        }
        for f in AGENT_FILES {
            assert!(agent.join(f).is_file(), "{f}");
            assert!(!cfg.join(f).exists(), "{f} is not in the relay directory");
        }
        // nothing the agent reads holds the fire token; the cook token is there, and opencode.json points at it
        for f in AGENT_FILES {
            assert!(
                !fs::read_to_string(agent.join(f))
                    .unwrap()
                    .contains("ct_fire")
            );
        }
        assert_eq!(
            fs::read_to_string(agent.join("cook.token")).unwrap(),
            "ct_mcp"
        );
        // compare the parsed value: the file escapes Windows backslashes
        let oc: Value =
            serde_json::from_str(&fs::read_to_string(agent.join("opencode.json")).unwrap())
                .unwrap();
        assert_eq!(
            oc["mcp"]["corntchap"]["headers"]["Authorization"],
            format!(
                "Bearer {{file:{}}}",
                abs(&agent.join("cook.token")).display()
            ),
            "{oc}"
        );
        // worker.json remembers where, so opencode-config rewrites the right file
        assert!(read_worker(&cfg).unwrap().agent_dir.is_some());
        let before = fs::read_to_string(agent.join("opencode.json")).unwrap();
        fs::remove_file(agent.join("opencode.json")).unwrap();
        let mut ra = rt(&cfg);
        ra.model = Some("qwen3-coder".into());
        opencode_config(ra, false).unwrap();
        assert_eq!(
            fs::read_to_string(agent.join("opencode.json")).unwrap(),
            before
        );
        assert!(!cfg.join("opencode.json").exists());
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn ids_are_checked_before_the_network() {
        for ok in ["3", "a-b_c.d", "ocw-1"] {
            valid_id("worker", ok).unwrap();
        }
        for bad in ["", "Abc", "-x", "a b", &"a".repeat(41)] {
            assert!(valid_id("worker", bad).is_err(), "{bad:?}");
        }
    }
}
