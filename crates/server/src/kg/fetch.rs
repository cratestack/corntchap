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

    fn check(&self, status: reqwest::StatusCode) -> Result<(), Failure> {
        if status.is_success() {
            Ok(())
        } else if matches!(status.as_u16(), 401 | 403 | 404) {
            Err(self.no_access(status))
        } else {
            Err(Failure::new(
                Reason::Fetch,
                format!("GitHub answered {status} for {}", self.full_name),
            ))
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
                Failure::new(Reason::Fetch, format!("could not reach {}: {e}", self.api))
            })?;
        self.check(resp.status())?;
        let v: serde_json::Value = resp.json().await.map_err(|e| {
            Failure::new(Reason::Fetch, format!("unreadable repository answer: {e}"))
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
                Failure::new(Reason::Fetch, format!("could not reach {}: {e}", self.api))
            })?;
        self.check(resp.status())?;
        let sha = resp
            .text()
            .await
            .map_err(|e| Failure::new(Reason::Fetch, format!("unreadable commit answer: {e}")))?;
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
                    format!("could not reach {}: {e}", url.host_str().unwrap_or("")),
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
        self.check(resp.status())?;
        if resp.content_length().is_some_and(|n| n > max_bytes) {
            return Err(too_large(max_bytes));
        }
        let mut file = tokio::fs::File::create(dest).await.map_err(|e| {
            Failure::new(Reason::Fetch, format!("creating {}: {e}", dest.display()))
        })?;
        let mut written = 0u64;
        loop {
            let chunk = resp.chunk().await.map_err(|e| {
                Failure::new(Reason::Fetch, format!("the archive download broke: {e}"))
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
