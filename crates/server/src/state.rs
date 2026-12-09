use std::{ops::Deref, sync::Arc, time::Duration};

use authkestra::resource::Guard;
use axum::extract::FromRef;
use sqlx::PgPool;
use tokio::sync::broadcast;
use uuid::Uuid;

#[derive(Clone, Debug)]
pub struct Config {
    pub database_url: String,
    pub public_url: String,
    pub bind: String,
    /// Refuse non-loopback requests that did not arrive over TLS (`X-Forwarded-Proto: https`).
    pub require_https: bool,
    pub oidc: Option<OidcConfig>,
    pub run_background: bool,
    /// S3-compatible file storage (RustFS in dev); files are off without it.
    pub storage: Option<crate::files::StorageConfig>,
    /// Days the pass (chat) is kept; durable knowledge belongs in the pantry.
    pub pass_retention_days: i64,
    /// Minutes a cook has to answer a person's comment before its main station is woken again.
    pub comment_nudge_minutes: i64,
    /// How often cloud cooks are checked for ready work they have not been woken for (`CLOUD_SWEEP_SECONDS`).
    pub cloud_sweep: Duration,
    /// The wait between work wakes of one cloud cook.
    pub cloud_coalesce: Duration,
    /// Who a github-comment wake mentions when its target names nobody (`GITHUB_MENTION`).
    pub github_mention: String,
    /// The code knowledge graph (docs/plans/knowledge-graph.md): worker, fetch and embedding settings.
    pub kg: KgConfig,
}

/// Who runs the indexing loop of the server process (`KG_WORKER`). `Inline` is the default so a one-binary install
/// still indexes; a large install (big monorepos, many pots) should run `corntchap kg-worker` separately and set
/// `KG_WORKER=off` on the server, so extraction can never starve the API process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KgWorkerMode {
    /// `serve` runs the worker loop in-process (default: a one-binary install still indexes).
    Inline,
    /// Only a separate `corntchap kg-worker` indexes.
    Off,
}

/// The embedding endpoint (`KG_EMBED_*`); without it everything works except the vector lane.
#[derive(Clone, Debug, PartialEq)]
pub struct KgEmbed {
    pub url: String,
    pub model: String,
    pub dims: Option<i32>,
    pub api_key: Option<String>,
    pub batch: usize,
    pub concurrency: usize,
    pub max_chars: usize,
    pub query_prefix: String,
}

/// `KG_*` settings (plan section 8).
#[derive(Clone, Debug)]
pub struct KgConfig {
    pub worker: KgWorkerMode,
    pub concurrency: usize,
    /// Where archives are downloaded (`KG_WORK_DIR`); the OS temp dir when unset.
    pub work_dir: Option<std::path::PathBuf>,
    pub max_archive_mb: u64,
    /// Most megabytes an archive may unpack to, all entries counted (`KG_MAX_UNPACKED_MB`).
    pub max_unpacked_mb: u64,
    pub max_files: usize,
    pub index_timeout_min: u64,
    pub ignore_globs: Vec<String>,
    pub extract_pdfs: bool,
    pub poll_minutes: u64,
    pub orphan_days: i64,
    pub exact_max: i64,
    pub embed: Option<KgEmbed>,
    /// Dev and tests: `norm_url -> directory` read instead of a forge (`KG_LOCAL_REPOS=norm_url=/path,...`).
    pub local_repos: std::collections::HashMap<String, std::path::PathBuf>,
}

pub const DEFAULT_EMBED_QUERY_PREFIX: &str = "";

impl Default for KgConfig {
    fn default() -> Self {
        KgConfig {
            worker: KgWorkerMode::Inline,
            concurrency: 1,
            work_dir: None,
            max_archive_mb: 512,
            max_unpacked_mb: 2048,
            max_files: 50_000,
            index_timeout_min: 30,
            ignore_globs: vec![],
            extract_pdfs: false,
            poll_minutes: 30,
            orphan_days: 7,
            exact_max: 50_000,
            embed: None,
            local_repos: Default::default(),
        }
    }
}

/// `norm_url=/path` pairs separated by commas; a malformed pair is an error naming it.
pub fn parse_local_repos(
    s: &str,
) -> Result<std::collections::HashMap<String, std::path::PathBuf>, String> {
    let mut out = std::collections::HashMap::new();
    for pair in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (url, path) = pair
            .split_once('=')
            .filter(|(u, p)| !u.trim().is_empty() && !p.trim().is_empty())
            .ok_or_else(|| format!("KG_LOCAL_REPOS: {pair:?} is not norm_url=/path"))?;
        out.insert(
            crate::repos::normalize_git_url(url),
            std::path::PathBuf::from(path.trim()),
        );
    }
    Ok(out)
}

impl KgConfig {
    /// Reads `KG_*` through `env` (the process environment in `main`, a map in tests). Unparseable numbers
    /// keep their default; `KG_WORKER` other than `inline` or `off` is an error.
    pub fn from_lookup(env: impl Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        fn num<T: std::str::FromStr>(v: Option<String>, d: T) -> T {
            v.and_then(|v| v.trim().parse().ok()).unwrap_or(d)
        }
        let mut c = KgConfig::default();
        c.worker = match env("KG_WORKER").as_deref().map(str::trim) {
            None | Some("inline") => KgWorkerMode::Inline,
            Some("off") => KgWorkerMode::Off,
            Some(o) => anyhow::bail!("KG_WORKER is inline or off, not {o:?}"),
        };
        c.concurrency = num(env("KG_WORKER_CONCURRENCY"), c.concurrency).max(1);
        c.work_dir = env("KG_WORK_DIR").map(Into::into);
        c.max_archive_mb = num(env("KG_MAX_ARCHIVE_MB"), c.max_archive_mb).max(1);
        c.max_unpacked_mb = num(env("KG_MAX_UNPACKED_MB"), c.max_unpacked_mb).max(1);
        c.max_files = num(env("KG_MAX_FILES"), c.max_files).max(1);
        c.index_timeout_min = num(env("KG_INDEX_TIMEOUT_MIN"), c.index_timeout_min).max(1);
        c.ignore_globs = env("KG_IGNORE_GLOBS")
            .map(|g| {
                g.split([',', '\n'])
                    .map(str::trim)
                    .filter(|x| !x.is_empty())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        c.extract_pdfs = matches!(
            env("KG_EXTRACT_PDFS").as_deref().map(str::trim),
            Some("1" | "true" | "yes" | "on")
        );
        c.poll_minutes = num(env("KG_POLL_MINUTES"), c.poll_minutes).max(1);
        c.orphan_days = num(env("KG_ORPHAN_DAYS"), c.orphan_days).max(0);
        c.exact_max = num(env("KG_EXACT_MAX"), c.exact_max).max(0);
        if let Some(l) = env("KG_LOCAL_REPOS") {
            c.local_repos = parse_local_repos(&l).map_err(anyhow::Error::msg)?;
        }
        if let Some(url) = env("KG_EMBED_URL") {
            let model = env("KG_EMBED_MODEL")
                .ok_or_else(|| anyhow::anyhow!("KG_EMBED_MODEL is required with KG_EMBED_URL"))?;
            let api_key = match env("KG_EMBED_API_KEY_FILE") {
                Some(f) => Some(
                    std::fs::read_to_string(&f)
                        .map_err(|e| anyhow::anyhow!("KG_EMBED_API_KEY_FILE {f}: {e}"))?
                        .trim()
                        .to_string(),
                ),
                None => None,
            };
            c.embed = Some(KgEmbed {
                url,
                model,
                dims: env("KG_EMBED_DIMS").and_then(|d| d.trim().parse().ok()),
                api_key,
                batch: num(env("KG_EMBED_BATCH"), 32usize).max(1),
                concurrency: num(env("KG_EMBED_CONCURRENCY"), 2usize).max(1),
                max_chars: num(env("KG_EMBED_MAX_CHARS"), 8000usize).max(1),
                query_prefix: env("KG_EMBED_QUERY_PREFIX")
                    .map(|p| p.replace("\\n", "\n"))
                    .unwrap_or_else(|| DEFAULT_EMBED_QUERY_PREFIX.to_string()),
            });
        }
        Ok(c)
    }
}

/// The restaurant: the server itself as an actor (principal row of migration 0040). Events and comments
/// of the server's own decisions name it; it has no credentials and cannot be messaged or assigned.
pub const RESTAURANT: Uuid = Uuid::from_u128(0x0000_0000_0000_4000_8000_5245_5354_5552);

pub const DEFAULT_GITHUB_MENTION: &str = "@cook";

/// `codex` and `@codex` both mean `@codex`.
pub fn mention(m: &str) -> String {
    let m = m.trim();
    if m.starts_with('@') {
        m.to_string()
    } else {
        format!("@{m}")
    }
}

#[derive(Clone, Debug)]
pub struct OidcConfig {
    /// Issuer URL used for discovery (`<issuer>/.well-known/openid-configuration`).
    /// With Keycloak's backchannel-dynamic hostname this can be an internal URL while the
    /// issuer inside tokens stays the public one.
    pub issuer: String,
    pub client_id: String,
    pub client_secret: String,
    /// Issuer URL as browsers and API clients see it (defaults to `issuer`). Advertised as the
    /// OAuth authorization server and used to rewrite the end-session URL for the browser.
    pub public_issuer: Option<String>,
    /// IdP role/group that makes a person a super-admin (`OIDC_ADMIN_ROLE`, default `corntchap-admin`).
    pub admin_role: String,
    /// IdP role/group that makes a person an orchestrator (`OIDC_ORCHESTRATOR_ROLE`, default
    /// `corntchap-orchestrator`). The admin role wins when a person has both.
    pub orchestrator_role: String,
}

impl OidcConfig {
    /// The issuer people are identified under: (this, `sub`) is who a person is. The public issuer when set, else the
    /// discovery issuer, without a trailing slash.
    pub fn identity_issuer(&self) -> &str {
        self.public_issuer
            .as_deref()
            .unwrap_or(&self.issuer)
            .trim_end_matches('/')
    }
}

pub const DEFAULT_ADMIN_ROLE: &str = "corntchap-admin";
pub const DEFAULT_ORCHESTRATOR_ROLE: &str = "corntchap-orchestrator";

/// What a person may do on the instance. `SuperAdmin` runs the instance (people, forges, any-URL cloud
/// targets, every team); an `Orchestrator` creates and manages their own teams, pots, cooks and fires; a
/// `Member` works in the teams they are put in and manages the cooks they own. Cooks and fires are always
/// `Member` (they act through their owner, see `admin::acting`). Ordered: a higher role can do what a lower one can.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    #[default]
    Member,
    Orchestrator,
    SuperAdmin,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Member => "member",
            Role::Orchestrator => "orchestrator",
            Role::SuperAdmin => "super_admin",
        }
    }
}

impl std::fmt::Display for Role {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Role {
    type Err = String;
    /// The stored spelling (`super_admin`); the CLI's `super-admin` is accepted too.
    fn from_str(s: &str) -> Result<Self, String> {
        match s.trim().to_lowercase().replace('-', "_").as_str() {
            "member" => Ok(Role::Member),
            "orchestrator" => Ok(Role::Orchestrator),
            "super_admin" => Ok(Role::SuperAdmin),
            other => Err(format!(
                "unknown role {other:?}: super_admin, orchestrator or member"
            )),
        }
    }
}

impl sqlx::Type<sqlx::Postgres> for Role {
    fn type_info() -> sqlx::postgres::PgTypeInfo {
        <str as sqlx::Type<sqlx::Postgres>>::type_info()
    }
    fn compatible(ty: &sqlx::postgres::PgTypeInfo) -> bool {
        <str as sqlx::Type<sqlx::Postgres>>::compatible(ty)
    }
}

impl<'r> sqlx::Decode<'r, sqlx::Postgres> for Role {
    fn decode(value: sqlx::postgres::PgValueRef<'r>) -> Result<Self, sqlx::error::BoxDynError> {
        let s = <&str as sqlx::Decode<sqlx::Postgres>>::decode(value)?;
        Ok(s.parse::<Role>()?)
    }
}

impl<'q> sqlx::Encode<'q, sqlx::Postgres> for Role {
    fn encode_by_ref(
        &self,
        buf: &mut sqlx::postgres::PgArgumentBuffer,
    ) -> Result<sqlx::encode::IsNull, sqlx::error::BoxDynError> {
        <&str as sqlx::Encode<sqlx::Postgres>>::encode_by_ref(&self.as_str(), buf)
    }
}

impl Config {
    pub fn new(database_url: String, public_url: String, bind: String) -> Self {
        let public_url = public_url.trim_end_matches('/').to_string();
        let require_https = public_url.starts_with("https://");
        Config {
            database_url,
            public_url,
            bind,
            require_https,
            oidc: None,
            run_background: true,
            storage: None,
            pass_retention_days: 7,
            comment_nudge_minutes: 10,
            cloud_sweep: Duration::from_secs(60),
            cloud_coalesce: Duration::from_secs(300),
            github_mention: DEFAULT_GITHUB_MENTION.into(),
            kg: KgConfig::default(),
        }
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Principal {
    pub id: Uuid,
    pub kind: String,
    pub name: String,
    pub owner_id: Option<Uuid>,
    pub role: Role,
    pub max_leases: i64,
    pub runtime: Option<String>,
    pub agent_kind: Option<String>,
    /// The bearer token this request authenticated with (None for sessions and MCP contexts).
    #[serde(skip)]
    pub token_id: Option<Uuid>,
    /// Cooks only: what their owner granted beyond working tasks (plan, manage, admin).
    #[serde(default)]
    pub grants: Vec<String>,
}

impl Principal {
    pub fn is_user(&self) -> bool {
        self.kind == "user"
    }
    /// Runs the instance: people, forges, any-URL cloud targets, every team and cook.
    pub fn is_super_admin(&self) -> bool {
        self.role == Role::SuperAdmin
    }
    /// Orchestrator or above: may own teams and pots.
    pub fn can_orchestrate(&self) -> bool {
        self.role >= Role::Orchestrator
    }
    pub fn granted(&self, g: &str) -> bool {
        self.grants.iter().any(|x| x == g)
    }
    /// People, and cooks granted `plan`: the people-side task actions (edit or toss any task,
    /// restore, unblock, tick without a lease, forget any memory).
    pub fn can_plan(&self) -> bool {
        self.is_user() || (self.is_agent() && self.granted("plan"))
    }
    pub fn is_agent(&self) -> bool {
        self.kind == "agent"
    }
    pub fn is_relay(&self) -> bool {
        self.kind == "relay"
    }
    /// Users and agents work tasks; relays only listen for wakes.
    pub fn worker(self) -> crate::error::Result<Principal> {
        if self.is_relay() {
            Err(crate::error::Error::Forbidden(
                "this is a fire (relay) token: fires only carry wake-ups and cannot read or change tasks. \
                 Give the agent its cook token instead (corntchap-cli cook rotate <name>, or Cooks > MCP config in the console)"
                    .into(),
            ))
        } else {
            Ok(self)
        }
    }
}

pub struct Inner {
    pub db: PgPool,
    pub config: Config,
    pub http: reqwest::Client,
    /// Fan-out of event sequence numbers (from Postgres LISTEN/NOTIFY).
    pub events: broadcast::Sender<i64>,
    pub guard: Arc<Guard<Principal>>,
    /// OIDC provider, discovered lazily so the server can start before the IdP is up.
    pub oidc: tokio::sync::OnceCell<authkestra::oidc::OidcProvider>,
    pub storage: Option<Arc<crate::files::Storage>>,
    /// Flips to true when the server starts shutting down: the endless streams (relay wakes,
    /// the live feed) and long-polls end so the graceful drain finishes at once.
    pub stopping: tokio::sync::watch::Sender<bool>,
}

#[derive(Clone)]
pub struct AppState(pub Arc<Inner>);

impl Deref for AppState {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        &self.0
    }
}

impl FromRef<AppState> for Arc<Guard<Principal>> {
    fn from_ref(s: &AppState) -> Self {
        s.guard.clone()
    }
}

impl AppState {
    pub fn new(db: PgPool, config: Config) -> Self {
        let (events, _) = broadcast::channel(1024);
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("corntchap")
            .build()
            .expect("http client");
        let guard = crate::auth::build_guard(db.clone(), &config.public_url);
        let storage = config
            .storage
            .clone()
            .and_then(|c| match crate::files::Storage::new(c) {
                Ok(s) => Some(Arc::new(s)),
                Err(e) => {
                    tracing::error!("file storage disabled: {e}");
                    None
                }
            });
        AppState(Arc::new(Inner {
            db,
            config,
            http,
            events,
            guard,
            oidc: tokio::sync::OnceCell::new(),
            storage,
            stopping: tokio::sync::watch::channel(false).0,
        }))
    }

    /// Ask the streams and long-polls to end (the server is shutting down).
    pub fn shut_down(&self) {
        self.stopping.send_replace(true);
    }

    /// Resolves once the server starts shutting down.
    pub async fn stopped(&self) {
        let mut rx = self.stopping.subscribe();
        let _ = rx.wait_for(|s| *s).await;
    }
}

#[cfg(test)]
mod kg_config_tests {
    use super::*;
    use std::collections::HashMap;

    fn lookup(pairs: &[(&str, &str)]) -> anyhow::Result<KgConfig> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        KgConfig::from_lookup(|k| m.get(k).cloned())
    }

    #[test]
    fn defaults_are_the_plans() {
        let c = lookup(&[]).unwrap();
        assert_eq!(c.worker, KgWorkerMode::Inline);
        assert_eq!(
            (
                c.concurrency,
                c.max_archive_mb,
                c.max_files,
                c.index_timeout_min
            ),
            (1, 512, 50_000, 30)
        );
        assert_eq!(
            (c.poll_minutes, c.orphan_days, c.exact_max),
            (30, 7, 50_000)
        );
        assert_eq!(c.max_unpacked_mb, 2048);
        assert!(!c.extract_pdfs && c.embed.is_none() && c.local_repos.is_empty());
    }

    #[test]
    fn settings_are_read_and_bad_numbers_keep_the_default() {
        let c = lookup(&[
            ("KG_WORKER", "off"),
            ("KG_WORKER_CONCURRENCY", "3"),
            ("KG_MAX_FILES", "many"),
            ("KG_MAX_UNPACKED_MB", "4096"),
            ("KG_POLL_MINUTES", "5"),
            ("KG_ORPHAN_DAYS", "1"),
            ("KG_EXTRACT_PDFS", "true"),
            ("KG_IGNORE_GLOBS", "vendor/**, *.min.js"),
            ("KG_WORK_DIR", "/work"),
        ])
        .unwrap();
        assert_eq!(c.worker, KgWorkerMode::Off);
        assert_eq!(c.max_unpacked_mb, 4096);
        assert_eq!(
            (c.concurrency, c.max_files, c.poll_minutes, c.orphan_days),
            (3, 50_000, 5, 1)
        );
        assert!(c.extract_pdfs);
        assert_eq!(c.ignore_globs, vec!["vendor/**", "*.min.js"]);
        assert_eq!(c.work_dir, Some("/work".into()));
        assert!(lookup(&[("KG_WORKER", "sometimes")]).is_err());
    }

    #[test]
    fn the_embedding_endpoint_needs_a_model() {
        assert!(lookup(&[("KG_EMBED_URL", "http://tei/v1")]).is_err());
        let c = lookup(&[
            ("KG_EMBED_URL", "http://tei/v1"),
            ("KG_EMBED_MODEL", "Qwen/Qwen3-Embedding-0.6B"),
            ("KG_EMBED_DIMS", "1024"),
            ("KG_EMBED_QUERY_PREFIX", "Query:\\n"),
        ])
        .unwrap();
        let e = c.embed.unwrap();
        assert_eq!(
            (e.dims, e.batch, e.concurrency, e.max_chars),
            (Some(1024), 32, 2, 8000)
        );
        assert_eq!(e.query_prefix, "Query:\n");
    }

    #[test]
    fn local_repos_are_normalized_pairs() {
        let m = parse_local_repos(
            "https://github.com/Acme/Api.git=/srv/api, gitlab.example/x/y=/srv/y",
        )
        .unwrap();
        assert_eq!(
            m["github.com/acme/api"],
            std::path::PathBuf::from("/srv/api")
        );
        assert_eq!(m.len(), 2);
        assert!(parse_local_repos("no-equals").is_err());
        assert!(parse_local_repos("=/x").is_err());
        assert!(parse_local_repos("").unwrap().is_empty());
    }
}
