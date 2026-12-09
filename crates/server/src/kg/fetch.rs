//! Getting the source of one commit: the forge's archive (GitHub `tarball/{sha}` with the App installation
//! token, or anonymously for a public repository on github.com) or, for dev and tests, a local directory
//! named in `KG_LOCAL_REPOS`.
//!
//! The token is sent only to the connection's API host: the archive endpoint answers with a redirect to
//! codeload, which is followed without the header.

use std::path::{Path, PathBuf};
use std::time::Duration;

use lci_codegraph::RawInput;
use tokio::io::AsyncWriteExt;

use super::{Failure, Reason};
use crate::state::{AppState, KgConfig};

pub const GITHUB_API: &str = "https://api.github.com";
const MAX_REDIRECTS: usize = 5;

/// `host/owner/name` (a `project_repos.norm_url`) as (host, `owner/name`). Deeper paths keep the first two
/// segments (GitHub's shape; GitLab subgroups come with their `Forge`).
pub fn split_norm_url(norm: &str) -> Option<(String, String)> {
    let mut parts = norm.trim_matches('/').split('/');
    let host = parts.next().filter(|h| !h.is_empty())?;
    let owner = parts.next().filter(|o| !o.is_empty())?;
    let name = parts.next().filter(|n| !n.is_empty())?;
    Some((host.to_string(), format!("{owner}/{name}")))
}

/// `GET {api}/repos/{owner}/{name}/tarball/{sha}`.
pub fn archive_url(api: &str, full_name: &str, sha: &str) -> String {
    format!(
        "{}/repos/{full_name}/tarball/{}",
        api.trim_end_matches('/'),
        encode_path(sha)
    )
}

/// Percent-encodes what a URL path cannot carry, keeping `/` (branch names have them).
fn encode_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn same_origin(a: &url::Url, b: &url::Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

/// Seconds to wait when an answer is GitHub's rate limit: a 403 or 429 with `retry-after`, or with
/// `x-ratelimit-remaining: 0` (then until `x-ratelimit-reset`, an epoch second; a minute when it is missing).
/// None: this is not a rate limit (a 403 for lack of access).
pub fn rate_limited(
    status: reqwest::StatusCode,
    h: &reqwest::header::HeaderMap,
    now: i64,
) -> Option<i64> {
    if !matches!(status.as_u16(), 403 | 429) {
        return None;
    }
    let num = |k: &str| {
        h.get(k)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<i64>().ok())
    };
    if let Some(s) = num("retry-after") {
        return Some(s.clamp(1, 3600));
    }
    if num("x-ratelimit-remaining") == Some(0) {
        return Some(
            num("x-ratelimit-reset")
                .map(|r| r - now)
                .unwrap_or(60)
                .clamp(1, 3600),
        );
    }
    None
}

/// Where a repository is read from on its forge.
#[derive(Clone, Debug)]
pub struct Remote {
    pub host: String,
    /// `owner/name`.
    pub full_name: String,
    /// The REST base, no trailing slash.
    pub api: String,
    /// The installation token; None reads a public repository anonymously.
    pub token: Option<String>,
}

/// A reqwest error as text without its URL: codeload's redirect carries a token in the URL, and the error text
/// ends up in `kg_repos.error`, `kg_jobs.error`, events and logs.
fn redact(e: reqwest::Error) -> String {
    e.without_url().to_string()
}

fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(20))
        .read_timeout(Duration::from_secs(120))
        .user_agent("corntchap")
        .build()
        .expect("http client")
}

/// The forge access for `norm_url`: the installation of a connected GitHub App that covers it, else
/// anonymous for a public repository on github.com, else `unsupported_host`.
pub async fn remote(st: &AppState, norm_url: &str) -> Result<Remote, Failure> {
    let Some((host, full_name)) = split_norm_url(norm_url) else {
        return Err(Failure::new(
            Reason::UnsupportedHost,
            format!("{norm_url} is not a host/owner/name repository url"),
        ));
    };
    let access = crate::forge::sync::access_for(st, &host, &full_name)
        .await
        .map_err(|e| Failure::new(Reason::Fetch, format!("asking the forge connection: {e}")))?;
    if let Some(a) = access {
        return Ok(Remote {
            host,
            full_name,
            api: a.api_url().trim_end_matches('/').to_string(),
            token: Some(a.token().to_string()),
        });
    }
    if host == "github.com" {
        return Ok(Remote {
            host,
            full_name,
            api: GITHUB_API.to_string(),
            token: None,
        });
    }
    Err(Failure::new(
        Reason::UnsupportedHost,
        format!(
            "{host} is not a git host corntchap can read yet: only GitHub (github.com, or a GitHub Enterprise with a connected App) is supported"
        ),
    ))
}

impl Remote {
    fn no_access(&self, status: reqwest::StatusCode) -> Failure {
        Failure::new(
            Reason::NoAccess,
            format!(
                "GitHub answered {status} for {}: install the GitHub App on {}, or make it public",
                self.full_name, self.full_name
            ),
        )
    }

    fn get(&self, c: &reqwest::Client, url: &str, accept: &str) -> reqwest::RequestBuilder {
        let mut r = c
            .get(url)
            .header("accept", accept)
            .header("x-github-api-version", "2022-11-28");
        if let Some(t) = &self.token {
            r = r.bearer_auth(t);
        }
        r
    }

    /// The failure of an unsuccessful answer. A 403 or 429 that is GitHub's rate limit (`x-ratelimit-remaining: 0`
    /// or a `retry-after`) is transient, not `no_access`: it is retried after the wait GitHub names.
    fn check(&self, resp: &reqwest::Response) -> Result<(), Failure> {
        let status = resp.status();
        if status.is_success() {
            return Ok(());
        }
        if let Some(wait) = rate_limited(status, resp.headers(), chrono::Utc::now().timestamp()) {
            return Err(Failure::new(
                Reason::Fetch,
                format!(
                    "GitHub's rate limit for {} is used up (answered {status}); trying again in about {wait} s",
                    self.full_name
                ),
            )
            .retry_in(wait));
        }
        if matches!(status.as_u16(), 401 | 403 | 404) {
            Err(self.no_access(status))
        } else {
            Err(Failure::new(
                Reason::Fetch,
                format!("GitHub answered {status} for {}", self.full_name),
            ))
        }
    }

    /// Whether anybody can read the repository: an anonymous `GET /repos/{owner}/{repo}` that answers 200 with
    /// `private: false`. None when the answer settles nothing (rate limited, unreachable): the caller keeps what it knew.
    pub async fn is_public(&self) -> Option<bool> {
        let url = format!("{}/repos/{}", self.api, self.full_name);
        let resp = http()
            .get(&url)
            .header("accept", "application/vnd.github+json")
            .header("x-github-api-version", "2022-11-28")
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .ok()?;
        match resp.status().as_u16() {
            200 => {
                let v: serde_json::Value = resp.json().await.ok()?;
                Some(v["private"] == serde_json::Value::Bool(false))
            }
            401 | 404 => Some(false),
            _ => None,
        }
    }

    /// The forge's default branch.
    pub async fn default_branch(&self) -> Result<String, Failure> {
        let url = format!("{}/repos/{}", self.api, self.full_name);
        let resp = self
            .get(&http(), &url, "application/vnd.github+json")
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(|e| {
                Failure::new(
                    Reason::Fetch,
                    format!("could not reach {}: {}", self.api, redact(e)),
                )
            })?;
        self.check(&resp)?;
        let v: serde_json::Value = resp.json().await.map_err(|e| {
            Failure::new(
                Reason::Fetch,
                format!("unreadable repository answer: {}", redact(e)),
            )
        })?;
        v["default_branch"]
            .as_str()
            .map(String::from)
            .ok_or_else(|| {
                Failure::new(
                    Reason::Fetch,
                    "the repository has no default branch (empty?)",
                )
            })
    }

    /// The sha a branch points at.
    pub async fn head_sha(&self, branch: &str) -> Result<String, Failure> {
        let url = format!(
            "{}/repos/{}/commits/{}",
            self.api,
            self.full_name,
            encode_path(branch)
        );
        let resp = self
            .get(&http(), &url, "application/vnd.github.sha")
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(|e| {
                Failure::new(
                    Reason::Fetch,
                    format!("could not reach {}: {}", self.api, redact(e)),
                )
            })?;
        self.check(&resp)?;
        let sha = resp.text().await.map_err(|e| {
            Failure::new(
                Reason::Fetch,
                format!("unreadable commit answer: {}", redact(e)),
            )
        })?;
        let sha = sha.trim().to_string();
        if sha.is_empty() {
            return Err(Failure::new(
                Reason::Fetch,
                format!("no commit on {branch}"),
            ));
        }
        Ok(sha)
    }

    /// Streams the archive of `sha` to `dest`, at most `max_bytes` (`too_large` past it).
    pub async fn download(&self, sha: &str, dest: &Path, max_bytes: u64) -> Result<u64, Failure> {
        let c = http();
        let first = url::Url::parse(&archive_url(&self.api, &self.full_name, sha))
            .map_err(|e| Failure::new(Reason::Fetch, format!("bad archive url: {e}")))?;
        let api = url::Url::parse(&self.api)
            .map_err(|e| Failure::new(Reason::Fetch, format!("bad API url: {e}")))?;
        let mut url = first;
        let mut resp = None;
        for _ in 0..=MAX_REDIRECTS {
            // The token goes to the connection's own host only; codeload gets none.
            let mut r = c
                .get(url.clone())
                .header("accept", "application/vnd.github+json");
            if let (Some(t), true) = (&self.token, same_origin(&url, &api)) {
                r = r
                    .bearer_auth(t)
                    .header("x-github-api-version", "2022-11-28");
            }
            let got = r.send().await.map_err(|e| {
                Failure::new(
                    Reason::Fetch,
                    format!(
                        "could not reach {}: {}",
                        url.host_str().unwrap_or(""),
                        redact(e)
                    ),
                )
            })?;
            if got.status().is_redirection() {
                let Some(next) = got
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|l| l.to_str().ok())
                    .and_then(|l| url.join(l).ok())
                else {
                    return Err(Failure::new(
                        Reason::Fetch,
                        "a redirect without a usable Location",
                    ));
                };
                url = next;
                continue;
            }
            resp = Some(got);
            break;
        }
        let Some(mut resp) = resp else {
            return Err(Failure::new(
                Reason::Fetch,
                "too many redirects fetching the archive",
            ));
        };
        self.check(&resp)?;
        if resp.content_length().is_some_and(|n| n > max_bytes) {
            return Err(too_large(max_bytes));
        }
        let mut file = tokio::fs::File::create(dest).await.map_err(|e| {
            Failure::new(Reason::Fetch, format!("creating {}: {e}", dest.display()))
        })?;
        let mut written = 0u64;
        loop {
            let chunk = resp.chunk().await.map_err(|e| {
                Failure::new(
                    Reason::Fetch,
                    format!("the archive download broke: {}", redact(e)),
                )
            })?;
            let Some(chunk) = chunk else { break };
            written += chunk.len() as u64;
            if written > max_bytes {
                drop(file);
                let _ = tokio::fs::remove_file(dest).await;
                return Err(too_large(max_bytes));
            }
            file.write_all(&chunk).await.map_err(|e| {
                Failure::new(Reason::Fetch, format!("writing {}: {e}", dest.display()))
            })?;
        }
        file.flush().await.ok();
        Ok(written)
    }
}

fn too_large(max_bytes: u64) -> Failure {
    Failure::new(
        Reason::TooLarge,
        format!(
            "the archive is larger than {} MB (KG_MAX_ARCHIVE_MB)",
            max_bytes / (1024 * 1024)
        ),
    )
}

/// The directory `KG_LOCAL_REPOS` names for this repository.
pub fn local_dir<'a>(cfg: &'a KgConfig, norm_url: &str) -> Option<&'a PathBuf> {
    cfg.local_repos.get(norm_url)
}

/// Every file under `dir` (not `.git`, not symlinks, nothing over the codegraph byte cap) as indexer inputs,
/// at most `max_files` of them (`too_many_files` past it).
pub fn read_local(dir: &Path, max_files: usize) -> Result<Vec<RawInput<'static>>, Failure> {
    fn walk(
        root: &Path,
        dir: &Path,
        max: usize,
        out: &mut Vec<RawInput<'static>>,
    ) -> Result<(), Failure> {
        let io = |e: std::io::Error, p: &Path| {
            Failure::new(Reason::Fetch, format!("reading {}: {e}", p.display()))
        };
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .map_err(|e| io(e, dir))?
            .collect::<Result<_, _>>()
            .map_err(|e| io(e, dir))?;
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let p = e.path();
            let t = e.file_type().map_err(|e| io(e, &p))?;
            if t.is_dir() {
                if e.file_name() != ".git" {
                    walk(root, &p, max, out)?;
                }
            } else if t.is_file() {
                let meta = e.metadata().map_err(|e| io(e, &p))?;
                if meta.len() > lci_codegraph::MAX_INPUT_BYTES as u64 {
                    continue;
                }
                if out.len() >= max {
                    return Err(Failure::new(
                        Reason::TooManyFiles,
                        format!("more than {max} files (KG_MAX_FILES)"),
                    ));
                }
                let rel = p
                    .strip_prefix(root)
                    .unwrap_or(&p)
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push(RawInput::new(
                    rel,
                    std::fs::read(&p).map_err(|e| io(e, &p))?,
                ));
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(dir, dir, max_files, &mut out)?;
    Ok(out)
}

/// A stand-in commit id for a local directory: a digest of its paths and contents (changes with any edit).
pub fn local_sha(inputs: &[RawInput<'_>]) -> String {
    use sha2::{Digest, Sha256};
    let mut items: Vec<(&str, [u8; 32])> = inputs
        .iter()
        .map(|i| (i.path.as_ref(), Sha256::digest(i.content.as_ref()).into()))
        .collect();
    items.sort();
    let mut h = Sha256::new();
    for (p, c) in items {
        h.update(p.as_bytes());
        h.update([0u8]);
        h.update(c);
    }
    let d: [u8; 32] = h.finalize().into();
    format!("local-{}", &kg::store::hex(&d)[..16])
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Router, extract::State, http::HeaderMap, http::StatusCode, response::IntoResponse,
        routing::get,
    };
    use std::sync::{Arc, Mutex};

    #[test]
    fn repo_urls_split_into_host_and_full_name() {
        assert_eq!(
            split_norm_url("github.com/acme/api"),
            Some(("github.com".into(), "acme/api".into()))
        );
        assert_eq!(
            split_norm_url("ghe.corp/acme/api/extra"),
            Some(("ghe.corp".into(), "acme/api".into()))
        );
        assert_eq!(split_norm_url("github.com/acme"), None);
        assert_eq!(split_norm_url(""), None);
    }

    #[test]
    fn the_archive_url_names_the_exact_commit() {
        assert_eq!(
            archive_url("https://api.github.com/", "acme/api", "abc123"),
            "https://api.github.com/repos/acme/api/tarball/abc123"
        );
        assert_eq!(
            archive_url("https://ghe.corp/api/v3", "acme/api", "feat/x y"),
            "https://ghe.corp/api/v3/repos/acme/api/tarball/feat/x%20y"
        );
    }

    #[test]
    fn origins_include_the_port() {
        let a = url::Url::parse("http://127.0.0.1:1/x").unwrap();
        assert!(same_origin(
            &a,
            &url::Url::parse("http://127.0.0.1:1/y").unwrap()
        ));
        assert!(!same_origin(
            &a,
            &url::Url::parse("http://127.0.0.1:2/y").unwrap()
        ));
        assert!(!same_origin(
            &a,
            &url::Url::parse("https://127.0.0.1:1/y").unwrap()
        ));
    }

    #[test]
    fn local_shas_follow_the_content() {
        let a = vec![RawInput::new("a.rs", b"fn a() {}".to_vec())];
        let b = vec![RawInput::new("a.rs", b"fn b() {}".to_vec())];
        assert_eq!(local_sha(&a), local_sha(&a));
        assert_ne!(local_sha(&a), local_sha(&b));
        assert!(local_sha(&a).starts_with("local-"));
    }

    /// What the codeload stand-in saw: the Authorization header of each request.
    type Seen = Arc<Mutex<Vec<Option<String>>>>;

    async fn forge(body: Vec<u8>) -> (String, Seen, Seen) {
        let api_seen: Seen = Default::default();
        let code_seen: Seen = Default::default();
        let code = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let code_url = format!("http://{}", code.local_addr().unwrap());
        let cs = code_seen.clone();
        let router = Router::new().route(
            "/blob",
            get(move |h: HeaderMap| {
                let cs = cs.clone();
                let body = body.clone();
                async move {
                    cs.lock().unwrap().push(
                        h.get("authorization")
                            .map(|v| v.to_str().unwrap().to_string()),
                    );
                    body
                }
            }),
        );
        tokio::spawn(async move { axum::serve(code, router).await.unwrap() });
        let api = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_url = format!("http://{}", api.local_addr().unwrap());
        #[derive(Clone)]
        struct S {
            seen: Seen,
            to: String,
        }
        async fn tarball(State(s): State<S>, h: HeaderMap) -> impl IntoResponse {
            s.seen.lock().unwrap().push(
                h.get("authorization")
                    .map(|v| v.to_str().unwrap().to_string()),
            );
            if h.get("authorization").map(|v| v.as_bytes()) != Some(b"Bearer tok") {
                return (StatusCode::NOT_FOUND, HeaderMap::new()).into_response();
            }
            let mut hm = HeaderMap::new();
            hm.insert("location", format!("{}/blob", s.to).parse().unwrap());
            (StatusCode::FOUND, hm).into_response()
        }
        let router = Router::new()
            .route("/repos/acme/api/tarball/abc", get(tarball))
            .with_state(S {
                seen: api_seen.clone(),
                to: code_url,
            });
        tokio::spawn(async move { axum::serve(api, router).await.unwrap() });
        (api_url, api_seen, code_seen)
    }

    fn remote_at(api: &str, token: Option<&str>) -> Remote {
        Remote {
            host: "github.com".into(),
            full_name: "acme/api".into(),
            api: api.to_string(),
            token: token.map(String::from),
        }
    }

    #[tokio::test]
    async fn the_token_goes_to_the_api_and_not_to_the_redirect_target() {
        let (api, api_seen, code_seen) = forge(b"archive-bytes".to_vec()).await;
        let dir = std::env::temp_dir().join(format!("kg-fetch-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("a.tgz");
        let n = remote_at(&api, Some("tok"))
            .download("abc", &dest, 1024)
            .await
            .unwrap();
        assert_eq!(n, 13);
        assert_eq!(std::fs::read(&dest).unwrap(), b"archive-bytes");
        assert_eq!(
            api_seen.lock().unwrap().as_slice(),
            [Some("Bearer tok".to_string())]
        );
        assert_eq!(
            code_seen.lock().unwrap().as_slice(),
            [None],
            "the redirect target never sees the token"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn an_unreadable_repository_is_no_access_and_a_big_archive_too_large() {
        let (api, _, _) = forge(vec![0u8; 4096]).await;
        let dir = std::env::temp_dir().join(format!("kg-fetch-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("a.tgz");
        let e = remote_at(&api, None)
            .download("abc", &dest, 1 << 20)
            .await
            .unwrap_err();
        assert_eq!(e.reason, Reason::NoAccess);
        assert!(
            e.why.contains("install the GitHub App on acme/api"),
            "{}",
            e.why
        );
        let e = remote_at(&api, Some("tok"))
            .download("abc", &dest, 100)
            .await
            .unwrap_err();
        assert_eq!(e.reason, Reason::TooLarge);
        assert!(!dest.exists(), "a partial archive is removed");
        std::fs::remove_dir_all(dir).ok();
    }

    fn headers(pairs: &[(&str, &str)]) -> reqwest::header::HeaderMap {
        let mut h = reqwest::header::HeaderMap::new();
        for (k, v) in pairs {
            h.insert(
                reqwest::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                v.parse().unwrap(),
            );
        }
        h
    }

    #[test]
    fn a_rate_limit_is_not_a_lack_of_access() {
        use reqwest::StatusCode as S;
        // retry-after wins, on 403 and 429
        assert_eq!(
            rate_limited(S::FORBIDDEN, &headers(&[("retry-after", "42")]), 1000),
            Some(42)
        );
        assert_eq!(
            rate_limited(
                S::TOO_MANY_REQUESTS,
                &headers(&[("retry-after", "7")]),
                1000
            ),
            Some(7)
        );
        // an used-up quota waits for its reset
        let h = headers(&[
            ("x-ratelimit-remaining", "0"),
            ("x-ratelimit-reset", "1090"),
        ]);
        assert_eq!(rate_limited(S::FORBIDDEN, &h, 1000), Some(90));
        assert_eq!(
            rate_limited(
                S::TOO_MANY_REQUESTS,
                &headers(&[("x-ratelimit-remaining", "0")]),
                1000
            ),
            Some(60)
        );
        // a 403 with quota left, or without any hint, is a refusal; other statuses never are
        assert_eq!(
            rate_limited(
                S::FORBIDDEN,
                &headers(&[("x-ratelimit-remaining", "12")]),
                1000
            ),
            None
        );
        assert_eq!(rate_limited(S::FORBIDDEN, &headers(&[]), 1000), None);
        assert_eq!(
            rate_limited(S::NOT_FOUND, &headers(&[("retry-after", "5")]), 1000),
            None
        );
    }

    /// A stand-in API answering `status` with `headers` to everything, and a repo document for `/repos/acme/api`.
    async fn api_answering(
        status: u16,
        hdrs: Vec<(&'static str, &'static str)>,
        body: &'static str,
    ) -> String {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let router = Router::new().fallback(get(move || {
            let hdrs = hdrs.clone();
            async move {
                let mut hm = HeaderMap::new();
                for (k, v) in hdrs {
                    hm.insert(k, v.parse().unwrap());
                }
                (StatusCode::from_u16(status).unwrap(), hm, body)
            }
        }));
        tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
        url
    }

    #[tokio::test]
    async fn a_rate_limited_download_is_retried_later_not_no_access() {
        let dir = std::env::temp_dir().join(format!("kg-fetch-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("a.tgz");
        let api = api_answering(403, vec![("x-ratelimit-remaining", "0")], "rate limited").await;
        let e = remote_at(&api, Some("tok"))
            .download("abc", &dest, 1024)
            .await
            .unwrap_err();
        assert_eq!(e.reason, Reason::Fetch, "{e}");
        assert!(e.retry_in.is_some_and(|s| (1..=3600).contains(&s)), "{e:?}");
        let api = api_answering(403, vec![("retry-after", "30")], "slow down").await;
        let e = remote_at(&api, None).default_branch().await.unwrap_err();
        assert_eq!((e.reason, e.retry_in), (Reason::Fetch, Some(30)));
        // a plain 403 is still a lack of access
        let api = api_answering(403, vec![], "no").await;
        let e = remote_at(&api, None).default_branch().await.unwrap_err();
        assert_eq!(e.reason, Reason::NoAccess);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn the_public_lookup_is_anonymous_and_settles_only_what_it_can() {
        let public = api_answering(
            200,
            vec![],
            r#"{"private": false, "default_branch": "main"}"#,
        )
        .await;
        assert_eq!(
            remote_at(&public, Some("tok")).is_public().await,
            Some(true)
        );
        let private = api_answering(200, vec![], r#"{"private": true}"#).await;
        assert_eq!(remote_at(&private, None).is_public().await, Some(false));
        let hidden = api_answering(404, vec![], "{}").await;
        assert_eq!(
            remote_at(&hidden, Some("tok")).is_public().await,
            Some(false)
        );
        // rate limited or broken: nothing is learned, the caller keeps what it knew
        let limited = api_answering(403, vec![("x-ratelimit-remaining", "0")], "{}").await;
        assert_eq!(remote_at(&limited, None).is_public().await, None);
        let broken = api_answering(500, vec![], "{}").await;
        assert_eq!(remote_at(&broken, None).is_public().await, None);
    }

    #[tokio::test]
    async fn an_error_never_carries_the_redirect_url_with_its_token() {
        // the API redirects to a codeload-like address with a token in the query; nothing listens there
        let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let to = format!(
            "http://{}/blob?token=SECRET-TOKEN",
            dead.local_addr().unwrap()
        );
        drop(dead);
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", l.local_addr().unwrap());
        let router = Router::new().fallback(get(move || {
            let to = to.clone();
            async move {
                let mut hm = HeaderMap::new();
                hm.insert("location", to.parse().unwrap());
                (StatusCode::FOUND, hm)
            }
        }));
        tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
        let dir = std::env::temp_dir().join(format!("kg-fetch-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let e = remote_at(&api, Some("tok"))
            .download("abc", &dir.join("a.tgz"), 1024)
            .await
            .unwrap_err();
        assert_eq!(e.reason, Reason::Fetch);
        assert!(!e.why.contains("SECRET-TOKEN"), "{}", e.why);
        assert!(!e.why.contains("token="), "{}", e.why);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_local_directory_is_read_without_git_and_capped() {
        let dir = std::env::temp_dir().join(format!("kg-local-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "fn a() {}\n").unwrap();
        std::fs::write(dir.join("README.md"), "# hi\n").unwrap();
        std::fs::write(dir.join(".git/config"), "x").unwrap();
        let got = read_local(&dir, 10).unwrap();
        let mut paths: Vec<_> = got.iter().map(|i| i.path.to_string()).collect();
        paths.sort();
        assert_eq!(paths, ["README.md", "src/a.rs"]);
        let e = read_local(&dir, 1).unwrap_err();
        assert_eq!(e.reason, Reason::TooManyFiles);
        std::fs::remove_dir_all(dir).ok();
    }
}
