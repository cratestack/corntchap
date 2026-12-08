//! The code knowledge graph, server side (docs/plans/knowledge-graph.md): the triggers that queue indexing
//! ([`enqueue`]), the fetch of a commit from its forge or a local checkout ([`fetch`]) and the worker loop
//! that indexes ([`worker`]). Extraction, embedding and storage live in the `kg` crate.

pub mod access;
pub mod enqueue;
pub mod fetch;
pub mod worker;

use serde_json::{Value, json};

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
        }
    }

    /// Retrying later cannot help until something outside changes (a push, a poll, a manual reindex).
    pub fn waits_for_a_trigger(self) -> bool {
        matches!(self, Reason::NoAccess | Reason::UnsupportedHost)
    }
}

/// A failed index job: the code and the sentence people read.
#[derive(Clone, Debug)]
pub struct Failure {
    pub reason: Reason,
    pub why: String,
}

impl Failure {
    pub fn new(reason: Reason, why: impl Into<String>) -> Self {
        Failure {
            reason,
            why: why.into(),
        }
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
    fn some_failures_wait_for_a_trigger() {
        assert!(Reason::NoAccess.waits_for_a_trigger());
        assert!(Reason::UnsupportedHost.waits_for_a_trigger());
        assert!(!Reason::Fetch.waits_for_a_trigger());
        assert_eq!(Reason::TooManyFiles.as_str(), "too_many_files");
    }
}
