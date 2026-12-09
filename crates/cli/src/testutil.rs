//! Test helpers: a tiny HTTP server whose answers a closure decides.

use std::sync::{Arc, Mutex};

use serde_json::Value;

/// One request as the fake server saw it.
#[derive(Clone, Debug)]
pub struct Req {
    pub method: String,
    /// Path and query.
    pub path: String,
    pub head: String,
    pub body: String,
}

impl Req {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
}

pub type Seen = Arc<Mutex<Vec<Req>>>;

/// Serve on 127.0.0.1; `handler` answers `(status, json body)`. Returns the base URL and the log.
pub async fn serve<F>(handler: F) -> (String, Seen)
where
    F: Fn(&Req) -> (u16, Value) + Send + Sync + 'static,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let seen: Seen = Default::default();
    let (log, handler) = (seen.clone(), Arc::new(handler));
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = l.accept().await else {
                return;
            };
            let (log, handler) = (log.clone(), handler.clone());
            tokio::spawn(async move {
                let mut buf = vec![];
                let mut tmp = [0u8; 4096];
                let req = loop {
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
                        let mut first = head.lines().next().unwrap_or("").split_whitespace();
                        break Req {
                            method: first.next().unwrap_or("").to_string(),
                            path: first.next().unwrap_or("").to_string(),
                            body: String::from_utf8_lossy(&buf[p + 4..p + 4 + want]).to_string(),
                            head,
                        };
                    }
                };
                log.lock().unwrap().push(req.clone());
                let (code, out) = handler(&req);
                let body = out.to_string();
                let resp = format!(
                    "HTTP/1.1 {code} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    (base, seen)
}
