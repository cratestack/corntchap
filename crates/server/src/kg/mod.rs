//! The code knowledge graph, server side (docs/plans/knowledge-graph.md): the triggers that queue indexing
//! ([`enqueue`]), the fetch of a commit from its forge or a local checkout ([`fetch`]) and the worker loop
//! that indexes ([`worker`]). Extraction, embedding and storage live in the `kg` crate.

pub mod access;
pub mod enqueue;
pub mod fetch;
pub mod reembed;
pub mod worker;

use std::time::Duration;

use serde_json::{Value, json};

/// How long a request path (a claim, a recall, a search, a save) waits for the embedding endpoint, in one attempt:
/// past it the request answers without the vector lane.
pub const REQUEST_EMBED_TIMEOUT: Duration = Duration::from_secs(2);

/// A query vector for a request path: one attempt, [`REQUEST_EMBED_TIMEOUT`], no retries. None on any failure
/// (logged at debug: an endpoint that is down would otherwise fill the log with one line per request).
pub async fn embed_query_fast(e: &kg::embed::Embedder, q: &str, what: &str) -> Option<Vec<f32>> {
    match tokio::time::timeout(REQUEST_EMBED_TIMEOUT, e.query_once(q)).await {
        Ok(Ok(v)) => Some(v),
        Ok(Err(err)) => {
            tracing::debug!("{what}: query embedding failed, answering without vectors: {err}");
            None
        }
        Err(_) => {
            tracing::debug!(
                "{what}: query embedding took over {REQUEST_EMBED_TIMEOUT:?}, answering without vectors"
            );
            None
        }
    }
}

/// Why an index job failed (`kg.index_failed`'s reason code, `kg_repos.error.reason`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    NoAccess,
    UnsupportedHost,
    TooLarge,
    TooManyFiles,
    Fetch,
    ParseTimeout,
    Db,
    /// Too many failed attempts: only a new commit, a poll after a day or a manual reindex tries again.
    GaveUp,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Reason::NoAccess => "no_access",
            Reason::UnsupportedHost => "unsupported_host",
            Reason::TooLarge => "too_large",
            Reason::TooManyFiles => "too_many_files",
            Reason::Fetch => "fetch",
            Reason::ParseTimeout => "parse_timeout",
            Reason::Db => "db",
            Reason::GaveUp => "gave_up",
        }
    }

    /// Retrying later cannot help until something outside changes (a push, a poll, a manual reindex).
    pub fn waits_for_a_trigger(self) -> bool {
        matches!(
            self,
            Reason::NoAccess | Reason::UnsupportedHost | Reason::GaveUp
        )
    }
}

/// A failed index job: the code and the sentence people read.
#[derive(Clone, Debug)]
pub struct Failure {
    pub reason: Reason,
    pub why: String,
    /// A wait the forge asked for (a rate limit): the retry is not sooner than this.
    pub retry_in: Option<i64>,
}

impl Failure {
    pub fn new(reason: Reason, why: impl Into<String>) -> Self {
        Failure {
            reason,
            why: scrub_urls(&why.into()),
            retry_in: None,
        }
    }

    pub fn retry_in(mut self, secs: i64) -> Self {
        self.retry_in = Some(secs);
        self
    }

    /// `kg_repos.error` / `kg_jobs.error`.
    pub fn json(&self, attempts: i32) -> Value {
        json!({"reason": self.reason.as_str(), "why": self.why, "at": chrono::Utc::now(), "attempts": attempts})
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.reason.as_str(), self.why)
    }
}

impl From<sqlx::Error> for Failure {
    fn from(e: sqlx::Error) -> Self {
        Failure::new(Reason::Db, e.to_string())
    }
}

impl From<crate::error::Error> for Failure {
    fn from(e: crate::error::Error) -> Self {
        Failure::new(Reason::Db, e.to_string())
    }
}

/// Cuts the query string off every URL in `s` (`https://host/path?token=x` becomes `https://host/path?...`): nothing
/// that reaches `kg_repos.error`, events or logs may carry a token a URL held.
pub fn scrub_urls(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find("http") {
        let (head, tail) = rest.split_at(at);
        out.push_str(head);
        let is_url = tail.starts_with("http://") || tail.starts_with("https://");
        let end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | '"' | '\'' | '>' | ','))
            .unwrap_or(tail.len());
        let (url, after) = tail.split_at(end);
        if is_url && let Some(q) = url.find(['?', '#']) {
            out.push_str(&url[..q]);
            out.push_str("?...");
        } else {
            out.push_str(url);
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// The retry wait after `attempts` failed attempts: 1 minute, 5 minutes, 30 minutes, 2 hours, then daily.
pub fn backoff_secs(attempts: i32) -> i64 {
    match attempts {
        ..=1 => 60,
        2 => 5 * 60,
        3 => 30 * 60,
        4 => 2 * 3600,
        _ => 24 * 3600,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_follows_the_plan() {
        let w: Vec<i64> = (1..=6).map(backoff_secs).collect();
        assert_eq!(w, vec![60, 300, 1800, 7200, 86400, 86400]);
        assert_eq!(backoff_secs(0), 60);
    }

    #[test]
    fn urls_lose_their_query_strings() {
        assert_eq!(
            scrub_urls(
                "could not reach https://codeload.github.com/o/r/legacy.tar.gz/abc?token=SECRET (timeout)"
            ),
            "could not reach https://codeload.github.com/o/r/legacy.tar.gz/abc?... (timeout)"
        );
        assert_eq!(scrub_urls("nothing to see http"), "nothing to see http");
        assert_eq!(
            scrub_urls("GitHub answered 404 for acme/api"),
            "GitHub answered 404 for acme/api"
        );
    }

    #[test]
    fn some_failures_wait_for_a_trigger() {
        assert!(Reason::NoAccess.waits_for_a_trigger());
        assert!(Reason::UnsupportedHost.waits_for_a_trigger());
        assert!(Reason::GaveUp.waits_for_a_trigger());
        assert_eq!(Reason::GaveUp.as_str(), "gave_up");
        assert!(!Reason::Fetch.waits_for_a_trigger());
        assert_eq!(Reason::TooManyFiles.as_str(), "too_many_files");
    }
}
