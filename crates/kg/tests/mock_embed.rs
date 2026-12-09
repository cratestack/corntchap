//! Deterministic OpenAI-compatible `/embeddings` mock (hash -> 8-dim unit vectors) with fault injection.
//! Compiled into the lib as `kg::embed::mock` under the `test-support` feature, so other crates reuse it.
#![allow(dead_code)]

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub const DIMS: usize = 8;

/// The vector the mock returns for `text` (unit length, `dims` components derived from sha256).
pub fn vector_dims(text: &str, dims: usize) -> Vec<f32> {
    let mut out = Vec::with_capacity(dims);
    let mut block = 0u32;
    while out.len() < dims {
        let mut h = Sha256::new();
        h.update(block.to_be_bytes());
        h.update(text.as_bytes());
        for b in h.finalize().chunks(4) {
            if out.len() < dims {
                out.push(
                    u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as f32 / u32::MAX as f32 - 0.5,
                );
            }
        }
        block += 1;
    }
    let norm = out
        .iter()
        .map(|x| x * x)
        .sum::<f32>()
        .sqrt()
        .max(f32::EPSILON);
    out.iter().map(|x| x / norm).collect()
}

pub fn vector(text: &str) -> Vec<f32> {
    vector_dims(text, DIMS)
}

/// One scripted failure, consumed by the next request.
#[derive(Clone, Debug)]
pub enum Fault {
    Status {
        code: u16,
        body: String,
        retry_after: Option<String>,
    },
}

#[derive(Clone, Debug)]
pub struct Recorded {
    pub model: String,
    pub inputs: Vec<String>,
    pub dimensions: Option<i64>,
    pub authorization: Option<String>,
}

struct Inner {
    faults: Mutex<VecDeque<Fault>>,
    log: Mutex<Vec<Recorded>>,
    dims: Mutex<usize>,
    reverse: Mutex<bool>,
}

pub struct MockEmbed {
    /// Pass as `EmbedConfig::base_url` (includes `/v1`).
    pub base_url: String,
    inner: Arc<Inner>,
    task: tokio::task::JoinHandle<()>,
}

impl MockEmbed {
    pub async fn start() -> Self {
        let inner = Arc::new(Inner {
            faults: Mutex::default(),
            log: Mutex::default(),
            dims: Mutex::new(DIMS),
            reverse: Mutex::new(false),
        });
        let app = Router::new()
            .route("/v1/embeddings", post(handle))
            .with_state(inner.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock embed");
        let addr: SocketAddr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            base_url: format!("http://{addr}/v1"),
            inner,
            task,
        }
    }

    /// Queue failures answered before any normal response, in order.
    pub fn push_fault(&self, f: Fault) {
        self.inner.faults.lock().unwrap().push_back(f);
    }

    /// Return vectors of this many components (default 8).
    pub fn set_dims(&self, d: usize) {
        *self.inner.dims.lock().unwrap() = d;
    }

    /// Answer `data` in reverse order (each item keeps its correct `index`).
    pub fn set_reverse(&self, r: bool) {
        *self.inner.reverse.lock().unwrap() = r;
    }

    /// Successful and failed requests alike, in arrival order.
    pub fn requests(&self) -> Vec<Recorded> {
        self.inner.log.lock().unwrap().clone()
    }
}

impl Drop for MockEmbed {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn handle(
    State(s): State<Arc<Inner>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let inputs: Vec<String> = match &body["input"] {
        Value::Array(a) => a
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect(),
        Value::String(x) => vec![x.clone()],
        _ => vec![],
    };
    s.log.lock().unwrap().push(Recorded {
        model: body["model"].as_str().unwrap_or_default().to_string(),
        inputs: inputs.clone(),
        dimensions: body["dimensions"].as_i64(),
        authorization: headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .map(String::from),
    });
    let fault = s.faults.lock().unwrap().pop_front();
    if let Some(Fault::Status {
        code,
        body,
        retry_after,
    }) = fault
    {
        let mut r = (StatusCode::from_u16(code).unwrap(), body).into_response();
        if let Some(v) = retry_after {
            r.headers_mut()
                .insert(header::RETRY_AFTER, v.parse().unwrap());
        }
        return r;
    }
    let dims = *s.dims.lock().unwrap();
    let mut data: Vec<Value> = inputs
        .iter()
        .enumerate()
        .map(|(i, t)| json!({"object": "embedding", "index": i, "embedding": vector_dims(t, dims)}))
        .collect();
    if *s.reverse.lock().unwrap() {
        data.reverse();
    }
    Json(json!({"object": "list", "model": body["model"], "data": data, "usage": {"prompt_tokens": 0, "total_tokens": 0}}))
        .into_response()
}
