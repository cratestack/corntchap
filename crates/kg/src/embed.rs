//! Embedding client for any OpenAI-compatible `POST {base_url}/embeddings` endpoint.
//!
//! Batching, bounded concurrency, `max_chars` truncation, retry (429 with `Retry-After`, 5xx, network),
//! responses re-sorted by `index`, and a query-side prefix with a small time-limited LRU cache.
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::json;
use tokio::sync::Semaphore;

#[derive(Clone, Debug)]
pub struct EmbedConfig {
    pub base_url: String,
    pub model: String,
    /// Sent as `dimensions` and checked against every returned vector.
    pub dims: Option<i32>,
    pub api_key: Option<String>,
    pub batch: usize,
    pub concurrency: usize,
    pub max_chars: usize,
    pub query_prefix: String,
    pub timeout: Duration,
}

#[derive(Debug, thiserror::Error)]
pub enum EmbedError {
    /// Worth retrying later: network, 429 or 5xx after the in-call retries.
    #[error("transient embedding error: {0}")]
    Transient(String),
    /// Retrying will not help: 4xx, malformed response.
    #[error("fatal embedding error: {0}")]
    Fatal(String),
    #[error("embedding dimension mismatch: expected {expected}, got {got}")]
    Dims { expected: i32, got: usize },
}

const ATTEMPTS: u32 = 4;
const BACKOFF: Duration = Duration::from_millis(100);
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);
const CACHE_CAP: usize = 1024;
const CACHE_TTL: Duration = Duration::from_secs(600);

#[derive(Default)]
struct Cache {
    tick: u64,
    map: HashMap<String, (Instant, u64, Vec<f32>)>,
}

impl Cache {
    fn get(&mut self, k: &str) -> Option<Vec<f32>> {
        self.tick += 1;
        let tick = self.tick;
        match self.map.get_mut(k) {
            Some((at, used, v)) if at.elapsed() < CACHE_TTL => {
                *used = tick;
                Some(v.clone())
            }
            Some(_) => {
                self.map.remove(k);
                None
            }
            None => None,
        }
    }

    fn put(&mut self, k: String, v: Vec<f32>) {
        self.tick += 1;
        if self.map.len() >= CACHE_CAP && !self.map.contains_key(&k) {
            self.map.retain(|_, (at, _, _)| at.elapsed() < CACHE_TTL);
            if self.map.len() >= CACHE_CAP
                && let Some(old) = self
                    .map
                    .iter()
                    .min_by_key(|(_, (_, used, _))| *used)
                    .map(|(k, _)| k.clone())
            {
                self.map.remove(&old);
            }
        }
        self.map.insert(k, (Instant::now(), self.tick, v));
    }
}

struct Inner {
    cfg: EmbedConfig,
    http: reqwest::Client,
    url: String,
    cache: Mutex<Cache>,
}

#[derive(Clone)]
pub struct Embedder {
    inner: Arc<Inner>,
}

#[derive(Deserialize)]
struct Resp {
    data: Vec<Item>,
}
#[derive(Deserialize)]
struct Item {
    index: usize,
    embedding: Vec<f32>,
}

impl Embedder {
    pub fn new(c: EmbedConfig) -> Self {
        let http = reqwest::Client::builder()
            .timeout(c.timeout)
            .build()
            .expect("reqwest client");
        let url = format!("{}/embeddings", c.base_url.trim_end_matches('/'));
        Self {
            inner: Arc::new(Inner {
                cfg: c,
                http,
                url,
                cache: Mutex::default(),
            }),
        }
    }

    /// Embed `inputs` (each cut to `max_chars` characters), in order. Batches of `batch`, at most
    /// `concurrency` requests in flight.
    pub async fn embed(&self, inputs: &[String]) -> Result<Vec<Vec<f32>>, EmbedError> {
        self.embed_with(inputs, ATTEMPTS).await
    }

    /// [`Embedder::embed`] with one attempt and no backoff: for request paths (a claim, a recall, a search) that
    /// must answer without the endpoint. Callers wrap it in a short timeout too.
    pub async fn embed_once(&self, inputs: &[String]) -> Result<Vec<Vec<f32>>, EmbedError> {
        self.embed_with(inputs, 1).await
    }

    async fn embed_with(
        &self,
        inputs: &[String],
        attempts: u32,
    ) -> Result<Vec<Vec<f32>>, EmbedError> {
        let cfg = &self.inner.cfg;
        let texts: Vec<String> = inputs.iter().map(|s| truncate(s, cfg.max_chars)).collect();
        let sem = Arc::new(Semaphore::new(cfg.concurrency.max(1)));
        let mut set = tokio::task::JoinSet::new();
        for (n, chunk) in texts.chunks(cfg.batch.max(1)).enumerate() {
            let (inner, sem, chunk) = (self.inner.clone(), sem.clone(), chunk.to_vec());
            set.spawn(async move {
                let _permit = sem.acquire().await.expect("semaphore open");
                (n, inner.request(&chunk, attempts).await)
            });
        }
        let mut parts: Vec<Option<Vec<Vec<f32>>>> =
            vec![None; texts.len().div_ceil(cfg.batch.max(1))];
        let mut first_err: Option<(usize, EmbedError)> = None;
        while let Some(joined) = set.join_next().await {
            let (n, res) = joined.map_err(|e| EmbedError::Fatal(format!("embedding task: {e}")))?;
            match res {
                Ok(v) => parts[n] = Some(v),
                Err(e) => {
                    set.abort_all();
                    if first_err.as_ref().is_none_or(|(m, _)| n < *m) {
                        first_err = Some((n, e));
                    }
                }
            }
        }
        if let Some((_, e)) = first_err {
            return Err(e);
        }
        Ok(parts.into_iter().flatten().flatten().collect())
    }

    /// [`Embedder::embed`] that survives an input the endpoint refuses (a fatal answer): the batch is halved and
    /// retried until the refused inputs stand alone, and those come back `None` (the others keep their vectors).
    /// A transient failure (the endpoint is down) is still an error: nothing is learned about the inputs.
    pub async fn embed_lenient(
        &self,
        inputs: &[String],
    ) -> Result<Vec<Option<Vec<f32>>>, EmbedError> {
        let mut out: Vec<Option<Vec<f32>>> = vec![None; inputs.len()];
        let mut work: Vec<(usize, usize)> = vec![(0, inputs.len())];
        while let Some((a, b)) = work.pop() {
            if a >= b {
                continue;
            }
            match self.embed(&inputs[a..b]).await {
                Ok(v) if v.len() == b - a => {
                    for (i, e) in v.into_iter().enumerate() {
                        out[a + i] = Some(e);
                    }
                }
                Ok(_) | Err(EmbedError::Fatal(_)) => {
                    if b - a > 1 {
                        let mid = a + (b - a) / 2;
                        work.push((mid, b));
                        work.push((a, mid));
                    }
                    // a single refused input stays None
                }
                // transient, or a dimension that is wrong for every input: not about one item
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }

    /// Embed a search query: `query_prefix` + `q`, cached (1024 entries, 10 minutes).
    pub async fn query(&self, q: &str) -> Result<Vec<f32>, EmbedError> {
        self.query_with(q, ATTEMPTS).await
    }

    /// [`Embedder::query`] with one attempt (see [`Embedder::embed_once`]).
    pub async fn query_once(&self, q: &str) -> Result<Vec<f32>, EmbedError> {
        self.query_with(q, 1).await
    }

    async fn query_with(&self, q: &str, attempts: u32) -> Result<Vec<f32>, EmbedError> {
        let key = format!("{}{}", self.inner.cfg.query_prefix, q);
        if let Some(v) = self.inner.cache.lock().unwrap().get(&key) {
            return Ok(v);
        }
        let v = self
            .embed_with(std::slice::from_ref(&key), attempts)
            .await?
            .pop()
            .ok_or_else(|| EmbedError::Fatal("empty embedding response".into()))?;
        self.inner.cache.lock().unwrap().put(key, v.clone());
        Ok(v)
    }
}

impl Inner {
    async fn request(&self, batch: &[String], attempts: u32) -> Result<Vec<Vec<f32>>, EmbedError> {
        let mut body = json!({"model": self.cfg.model, "input": batch});
        if let Some(d) = self.cfg.dims {
            body["dimensions"] = d.into();
        }
        let mut last = String::new();
        for attempt in 0..attempts {
            let mut req = self.http.post(&self.url).json(&body);
            if let Some(k) = &self.cfg.api_key {
                req = req.bearer_auth(k);
            }
            let delay = match req.send().await {
                Err(e) => {
                    last = format!("request: {}", e.without_url());
                    BACKOFF * 2u32.pow(attempt)
                }
                Ok(r) => {
                    let status = r.status();
                    if status.is_success() {
                        let resp: Resp = r
                            .json()
                            .await
                            .map_err(|e| EmbedError::Fatal(format!("bad response body: {e}")))?;
                        return self.finish(batch.len(), resp);
                    }
                    let retry_after = r
                        .headers()
                        .get(reqwest::header::RETRY_AFTER)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.trim().parse::<u64>().ok())
                        .map(|s| Duration::from_secs(s).min(MAX_RETRY_AFTER));
                    let text = r.text().await.unwrap_or_default();
                    if status.as_u16() == 429 {
                        last = format!("429: {text}");
                        retry_after.unwrap_or(BACKOFF * 2u32.pow(attempt))
                    } else if status.is_server_error() {
                        last = format!("{status}: {text}");
                        BACKOFF * 2u32.pow(attempt)
                    } else {
                        return Err(EmbedError::Fatal(format!("{status}: {text}")));
                    }
                }
            };
            if attempt + 1 < attempts {
                tokio::time::sleep(delay).await;
            }
        }
        Err(EmbedError::Transient(last))
    }

    fn finish(&self, expected: usize, mut resp: Resp) -> Result<Vec<Vec<f32>>, EmbedError> {
        if resp.data.len() != expected {
            return Err(EmbedError::Fatal(format!(
                "expected {expected} embeddings, got {}",
                resp.data.len()
            )));
        }
        resp.data.sort_by_key(|i| i.index);
        if resp.data.iter().enumerate().any(|(n, i)| i.index != n) {
            return Err(EmbedError::Fatal("embedding indexes are not 0..n".into()));
        }
        if let Some(d) = self.cfg.dims
            && let Some(bad) = resp.data.iter().find(|i| i.embedding.len() != d as usize)
        {
            return Err(EmbedError::Dims {
                expected: d,
                got: bad.embedding.len(),
            });
        }
        Ok(resp.data.into_iter().map(|i| i.embedding).collect())
    }
}

fn truncate(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((i, _)) => s[..i].to_string(),
        None => s.to_string(),
    }
}

/// Deterministic mock `/embeddings` server for tests; source in `tests/mock_embed.rs`.
#[cfg(feature = "test-support")]
#[path = "../tests/mock_embed.rs"]
pub mod mock;
