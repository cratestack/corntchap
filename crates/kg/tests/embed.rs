use std::time::{Duration, Instant};

use kg::embed::mock::{Fault, MockEmbed, vector};
use kg::embed::{EmbedConfig, EmbedError, Embedder};

fn cfg(m: &MockEmbed) -> EmbedConfig {
    EmbedConfig {
        base_url: m.base_url.clone(),
        model: "m".into(),
        dims: Some(8),
        api_key: Some("sekret".into()),
        batch: 2,
        concurrency: 2,
        max_chars: 5,
        query_prefix: "Q: ".into(),
        timeout: Duration::from_secs(5),
    }
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

#[tokio::test]
async fn batches_truncates_and_authenticates() {
    let m = MockEmbed::start().await;
    let e = Embedder::new(cfg(&m));
    let out = e
        .embed(&s(&["aaaaaaaaaa", "b", "c", "d", "é1234567"]))
        .await
        .unwrap();
    assert_eq!(out.len(), 5);
    assert_eq!(out[0], vector("aaaaa"));
    assert_eq!(out[4], vector("é1234"));
    let mut reqs = m.requests();
    reqs.sort_by_key(|r| r.inputs[0].clone());
    assert_eq!(
        reqs.iter().map(|r| r.inputs.len()).collect::<Vec<_>>(),
        vec![2, 2, 1]
    );
    assert!(
        reqs.iter()
            .all(|r| r.model == "m" && r.dimensions == Some(8))
    );
    assert!(
        reqs.iter()
            .all(|r| r.authorization.as_deref() == Some("Bearer sekret"))
    );
    assert!(e.embed(&[]).await.unwrap().is_empty());
}

#[tokio::test]
async fn resorts_by_index() {
    let m = MockEmbed::start().await;
    m.set_reverse(true);
    let e = Embedder::new(EmbedConfig {
        batch: 10,
        ..cfg(&m)
    });
    let out = e.embed(&s(&["one", "two", "three"])).await.unwrap();
    assert_eq!(out, vec![vector("one"), vector("two"), vector("three")]);
}

#[tokio::test]
async fn retry_after_is_honoured() {
    let m = MockEmbed::start().await;
    m.push_fault(Fault::Status {
        code: 429,
        body: "slow down".into(),
        retry_after: Some("1".into()),
    });
    let e = Embedder::new(cfg(&m));
    let t = Instant::now();
    let out = e.embed(&s(&["x"])).await.unwrap();
    assert!(
        t.elapsed() >= Duration::from_secs(1),
        "waited {:?}",
        t.elapsed()
    );
    assert_eq!(out, vec![vector("x")]);
    assert_eq!(m.requests().len(), 2);
}

#[tokio::test]
async fn server_errors_retry_then_transient() {
    let m = MockEmbed::start().await;
    m.push_fault(Fault::Status {
        code: 503,
        body: "down".into(),
        retry_after: None,
    });
    let e = Embedder::new(cfg(&m));
    assert_eq!(
        e.embed(&s(&["x"])).await.unwrap().len(),
        1,
        "one 503 is retried"
    );
    for _ in 0..4 {
        m.push_fault(Fault::Status {
            code: 500,
            body: "boom".into(),
            retry_after: None,
        });
    }
    match e.embed(&s(&["y"])).await {
        Err(EmbedError::Transient(msg)) => assert!(msg.contains("boom"), "{msg}"),
        other => panic!("expected Transient, got {other:?}"),
    }
    assert_eq!(m.requests().len(), 2 + 4);
}

#[tokio::test]
async fn bad_request_is_fatal_with_body() {
    let m = MockEmbed::start().await;
    m.push_fault(Fault::Status {
        code: 400,
        body: "input too long".into(),
        retry_after: None,
    });
    let e = Embedder::new(cfg(&m));
    match e.embed(&s(&["x"])).await {
        Err(EmbedError::Fatal(msg)) => assert!(msg.contains("input too long"), "{msg}"),
        other => panic!("expected Fatal, got {other:?}"),
    }
    assert_eq!(m.requests().len(), 1, "no retry");
}

#[tokio::test]
async fn dims_mismatch() {
    let m = MockEmbed::start().await;
    m.set_dims(4);
    let e = Embedder::new(cfg(&m));
    match e.embed(&s(&["x"])).await {
        Err(EmbedError::Dims {
            expected: 8,
            got: 4,
        }) => {}
        other => panic!("expected Dims, got {other:?}"),
    }
}

#[tokio::test]
async fn query_prefix_and_cache() {
    let m = MockEmbed::start().await;
    let e = Embedder::new(cfg(&m));
    let a = e.query("hi").await.unwrap();
    let b = e.query("hi").await.unwrap();
    assert_eq!(a, b);
    assert_eq!(a, vector("Q: hi"));
    assert_eq!(m.requests().len(), 1, "second call served from cache");
    assert_eq!(m.requests()[0].inputs, vec!["Q: hi"]);
    e.query("other").await.unwrap();
    assert_eq!(m.requests().len(), 2);
}

fn refuse() -> Fault {
    Fault::Status {
        code: 400,
        body: "input too long".into(),
        retry_after: None,
    }
}

#[tokio::test]
async fn request_paths_make_one_attempt() {
    let m = MockEmbed::start().await;
    let e = Embedder::new(cfg(&m));
    m.push_fault(Fault::Status {
        code: 503,
        body: "busy".into(),
        retry_after: None,
    });
    // one attempt: the 503 is the answer (embed would have retried and succeeded)
    let err = e.embed_once(&s(&["a"])).await.unwrap_err();
    assert!(matches!(err, EmbedError::Transient(_)), "{err}");
    assert_eq!(m.requests().len(), 1);
    m.push_fault(Fault::Status {
        code: 503,
        body: "busy".into(),
        retry_after: None,
    });
    assert!(e.query_once("q").await.is_err());
    assert_eq!(m.requests().len(), 2);
    // and the same call works when the endpoint does
    assert_eq!(e.embed_once(&s(&["a"])).await.unwrap().len(), 1);
    assert_eq!(e.query_once("q").await.unwrap().len(), 8);
}

#[tokio::test]
async fn a_refused_input_is_marked_and_the_rest_keep_their_vectors() {
    let m = MockEmbed::start().await;
    let e = Embedder::new(EmbedConfig {
        batch: 10,
        ..cfg(&m)
    });
    // the whole batch is refused, then the first half's single input; the others go through
    m.push_fault(refuse());
    m.push_fault(refuse());
    let out = e.embed_lenient(&s(&["aaa", "bbb"])).await.unwrap();
    assert_eq!(out.len(), 2);
    assert!(out[0].is_none(), "the refused input is marked");
    assert_eq!(out[1].as_deref(), Some(vector("bbb").as_slice()));
    // an endpoint that is down is an error, not a verdict on the inputs
    let m2 = MockEmbed::start().await;
    let e2 = Embedder::new(EmbedConfig {
        batch: 10,
        ..cfg(&m2)
    });
    for _ in 0..4 {
        m2.push_fault(Fault::Status {
            code: 503,
            body: "down".into(),
            retry_after: None,
        });
    }
    let err = e2.embed_lenient(&s(&["a", "b"])).await.unwrap_err();
    assert!(matches!(err, EmbedError::Transient(_)), "{err}");
}
