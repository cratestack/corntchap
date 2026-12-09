//! DB tests for the query side of the code graph. They skip (with a message) when the server has no pgvector.
//! Rows come from `store::apply` on a hand-built snapshot (the shape `extract::snapshot` produces).
mod common;
use common::*;
use kg::model::*;
use kg::query::{
    self, Dir, Error, ExplainKind, Hit, HitKind, Lane, Paging, Resolved, Scope, SearchArgs, Symbol,
};
use kg::{models, store};
use sqlx::PgPool;
use uuid::Uuid;

macro_rules! db {
    () => {
        match fresh_db().await {
            Some(d) => d,
            None => return,
        }
    };
}

fn edge(src: &str, dst: &str, rel: Rel) -> EdgeRow {
    EdgeRow {
        src: src.into(),
        dst: dst.into(),
        rel,
    }
}

fn file_node(path: &str) -> NodeRow {
    NodeRow {
        cg_id: path.into(),
        path: Some(path.into()),
        qual: path.into(),
        kind: "file".into(),
        name: path.into(),
        start_line: None,
        end_line: None,
        signature: None,
        fan_in: 0,
        fan_out: 0,
        rank: 0.0,
    }
}

fn module(path: &str, files: i32, symbols: i32, top: &[&str], docs: &[&str]) -> ModuleRow {
    ModuleRow {
        path: path.into(),
        files,
        symbols,
        lines: 10 * files,
        langs: serde_json::json!({"rust": files}),
        top: top
            .iter()
            .map(|q| serde_json::json!({"qual": q, "kind": "function", "fan_in": 1}))
            .collect(),
        entry: serde_json::json!([{"qual": "route:GET:/x"}]),
        deps: serde_json::json!([{"path": "pkg", "calls": 2}]),
        used_by: serde_json::json!([]),
        docs: docs
            .iter()
            .map(|q| serde_json::json!({"qual": q, "heading": "Install"}))
            .collect(),
        digest_sha: store::sha256(path.as_bytes()),
    }
}

/// a.rs: alpha(1) beta(5) twin(20), b.rs: gamma(1) twin(20), pkg/c.rs: chain n0 -> ... -> n5 and `island`,
/// README.md: section Install (mentions alpha). Calls: alpha -> beta -> gamma -> alpha (a cycle), route -> gamma.
fn fixture(sha: &str, model: &str) -> Snapshot {
    let mut s = snapshot(sha, model, "fn alpha() {}\nfn beta() {}");
    s.files.push(file("pkg/c.rs", "fn n0() {}"));
    s.files.push(FileRow {
        kind: "doc",
        language: "markdown".into(),
        ..file("README.md", "# Install\nuse alpha")
    });
    s.nodes.push(file_node("a.rs"));
    s.nodes.push(node("a.rs", "twin", 20));
    s.nodes.push(node("b.rs", "twin", 20));
    s.nodes.push(node("pkg/c.rs", "island", 40));
    for i in 0..6 {
        s.nodes.push(node("pkg/c.rs", &format!("n{i}"), 1 + 3 * i));
    }
    s.nodes.push(NodeRow {
        cg_id: "README.md#install".into(),
        path: Some("README.md".into()),
        qual: "README.md#install".into(),
        kind: "section".into(),
        name: "Install".into(),
        start_line: Some(1),
        end_line: Some(2),
        signature: Some("# Install".into()),
        fan_in: 0,
        fan_out: 0,
        rank: 0.0,
    });
    s.nodes[0].rank = 0.5; // alpha
    s.edges
        .push(edge("a.rs#5:beta", "b.rs#1:gamma", Rel::Calls));
    for i in 0..5 {
        s.edges.push(edge(
            &format!("pkg/c.rs#{}:n{i}", 1 + 3 * i),
            &format!("pkg/c.rs#{}:n{}", 1 + 3 * (i + 1), i + 1),
            Rel::Calls,
        ));
    }
    s.edges.push(edge("a.rs", "a.rs#1:alpha", Rel::Contains));
    s.edges.push(edge("a.rs", "a.rs#5:beta", Rel::Contains));
    s.edges
        .push(edge("README.md#install", "a.rs#1:alpha", Rel::Mentions));
    // beta's chunk repeats "alpha": the text lane prefers it to alpha's own
    s.chunks[1].content = "fn beta() { alpha(); alpha(); alpha(); }".into();
    s.chunks[1].terms = "a.rs beta alpha alpha alpha".into();
    s.chunks.push(ChunkRow {
        path: "README.md".into(),
        node: Some("README.md#install".into()),
        chunk_type: "section".into(),
        symbol: None,
        heading: Some("Install > Shell completions".into()),
        start_line: 1,
        end_line: 2,
        content: "Install the toolchain with cargo, then call alpha".into(),
        terms: "README.md Install Shell completions".into(),
        embed_input: "x".into(),
        embed_sha: store::embed_sha(model, "readme"),
    });
    s.modules = vec![
        module("", 4, 12, &["a.rs::alpha"], &["README.md#install"]),
        module("pkg", 1, 7, &["pkg/c.rs::n0"], &[]),
    ];
    s
}

async fn load(db: &PgPool, norm: &str, s: &Snapshot, m: Option<&Model>) -> Uuid {
    let repo = new_repo(db, norm).await;
    let job = new_job(db, repo).await;
    let ch = store::changed_files(db, repo, &s.files).await.unwrap();
    store::apply(db, repo, job, s, &ch, m).await.unwrap();
    repo
}

async fn id(db: &PgPool, repo: Uuid, qual: &str) -> i64 {
    sqlx::query_scalar("select id from kg_nodes where repo_id = $1 and qual = $2")
        .bind(repo)
        .bind(qual)
        .fetch_one(db)
        .await
        .unwrap()
}

fn names(v: &[Symbol]) -> Vec<&str> {
    v.iter().map(|s| s.name.as_str()).collect()
}

fn args(q: &str) -> SearchArgs {
    SearchArgs::new(q)
}

fn sym_name(h: &Hit) -> Option<&str> {
    h.symbol.as_ref().map(|s| s.name.as_str())
}

fn unit(i: usize) -> Vec<f32> {
    (0..4).map(|k| if k == i { 1.0 } else { 0.0 }).collect()
}

// ---- search ----------------------------------------------------------------------------------------------------

#[tokio::test]
async fn exact_name_ranks_first_and_text_works_without_a_model() {
    let db = db!();
    let repo = load(&db, "github.com/acme/api", &fixture("s1", "mock"), None).await;
    let hits = query::search(
        &mut db.acquire().await.unwrap(),
        &[repo],
        &args("alpha"),
        None,
        None,
        1000,
    )
    .await
    .unwrap();
    assert!(hits.len() >= 3, "{hits:?}");
    assert_eq!(sym_name(&hits[0]), Some("alpha"));
    assert!(hits[0].matched.contains(&Lane::Name));
    assert_eq!(hits[0].kind, HitKind::Symbol);
    assert_eq!(hits[0].path.as_deref(), Some("a.rs"));
    assert_eq!(hits[0].start_line, Some(1));
    assert!(hits[0].excerpt.contains("alpha"));
    // beta's chunk repeats the word and the text lane likes it, but it stays behind the exact name
    let beta = hits
        .iter()
        .position(|h| sym_name(h) == Some("beta"))
        .unwrap();
    assert!(beta > 0 && hits[beta].matched.contains(&Lane::Text));
    // no vector lane anywhere
    assert!(hits.iter().all(|h| !h.matched.contains(&Lane::Vector)));
}

#[tokio::test]
async fn fuzzy_names_filters_and_limits() {
    let db = db!();
    let repo = load(&db, "github.com/acme/api", &fixture("s1", "mock"), None).await;
    let hits = query::search(
        &mut db.acquire().await.unwrap(),
        &[repo],
        &args("alpa"),
        None,
        None,
        1000,
    )
    .await
    .unwrap();
    assert_eq!(sym_name(&hits[0]), Some("alpha"), "trigram: {hits:?}");
    assert_eq!(hits[0].matched, vec![Lane::Name]);

    // docs only: the README section, with its heading
    let mut a = args("install cargo");
    a.scope = Scope::Docs;
    let hits = query::search(
        &mut db.acquire().await.unwrap(),
        &[repo],
        &a,
        None,
        None,
        1000,
    )
    .await
    .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].kind, HitKind::Section);
    assert_eq!(
        hits[0].heading.as_deref(),
        Some("Install > Shell completions")
    );
    assert_eq!(hits[0].path.as_deref(), Some("README.md"));
    a.scope = Scope::Code;
    assert!(
        query::search(
            &mut db.acquire().await.unwrap(),
            &[repo],
            &a,
            None,
            None,
            1000
        )
        .await
        .unwrap()
        .is_empty()
    );

    // path prefix and kind
    let mut a = args("alpha");
    a.path = Some("b.rs".into());
    assert!(
        query::search(
            &mut db.acquire().await.unwrap(),
            &[repo],
            &a,
            None,
            None,
            1000
        )
        .await
        .unwrap()
        .is_empty()
    );
    a.path = Some("a.rs".into());
    let hits = query::search(
        &mut db.acquire().await.unwrap(),
        &[repo],
        &a,
        None,
        None,
        1000,
    )
    .await
    .unwrap();
    assert!(hits.iter().all(|h| h.path.as_deref() == Some("a.rs")));
    a.kind = Some("struct".into());
    assert!(
        query::search(
            &mut db.acquire().await.unwrap(),
            &[repo],
            &a,
            None,
            None,
            1000
        )
        .await
        .unwrap()
        .is_empty()
    );

    let mut a = args("alpha");
    a.limit = 1;
    assert_eq!(
        query::search(
            &mut db.acquire().await.unwrap(),
            &[repo],
            &a,
            None,
            None,
            1000
        )
        .await
        .unwrap()
        .len(),
        1
    );
    assert!(
        query::search(
            &mut db.acquire().await.unwrap(),
            &[repo],
            &args("  "),
            None,
            None,
            1000
        )
        .await
        .unwrap()
        .is_empty()
    );
    assert!(
        query::search(
            &mut db.acquire().await.unwrap(),
            &[],
            &args("alpha"),
            None,
            None,
            1000
        )
        .await
        .unwrap()
        .is_empty()
    );
}

#[tokio::test]
async fn fusion_across_repositories() {
    let db = db!();
    let s = fixture("s1", "mock");
    let r1 = load(&db, "github.com/acme/api", &s, None).await;
    let r2 = load(&db, "github.com/acme/web", &s, None).await;
    let hits = query::search(
        &mut db.acquire().await.unwrap(),
        &[r1, r2],
        &args("alpha"),
        None,
        None,
        1000,
    )
    .await
    .unwrap();
    let exact: Vec<&Hit> = hits
        .iter()
        .filter(|h| sym_name(h) == Some("alpha"))
        .collect();
    assert_eq!(exact.len(), 2);
    assert_ne!(exact[0].repo, exact[1].repo);
    assert_eq!(sym_name(&hits[0]), Some("alpha"));
    assert_eq!(sym_name(&hits[1]), Some("alpha"));
    // one repository only: nothing from the other
    let hits = query::search(
        &mut db.acquire().await.unwrap(),
        &[r2],
        &args("alpha"),
        None,
        None,
        1000,
    )
    .await
    .unwrap();
    assert!(hits.iter().all(|h| h.repo == r2));
}

#[tokio::test]
async fn vector_lane_exact_scan_and_hnsw() {
    let db = db!();
    let m = models::ensure(&db, "mock", 4).await.unwrap();
    let s = fixture("s1", "mock");
    let repo = new_repo(&db, "github.com/acme/api").await;
    let job = new_job(&db, repo).await;
    // alpha, beta, gamma, then the README section: one axis each, found by what the chunk holds (the
    // snapshot's chunk order is not part of the contract)
    let axis = |c: &kg::model::ChunkRow| match c.symbol.as_deref() {
        Some(n) if n.ends_with("alpha") => 0,
        Some(n) if n.ends_with("beta") => 1,
        Some(n) if n.ends_with("gamma") => 2,
        _ => 3,
    };
    assert_eq!(s.chunks.len(), 4, "{:?}", s.chunks);
    let pend: Vec<(Sha, Vec<f32>)> = s
        .chunks
        .iter()
        .map(|c| (c.embed_sha, unit(axis(c))))
        .collect();
    store::save_pending(&db, job, m.id, &pend).await.unwrap();
    let ch = store::changed_files(&db, repo, &s.files).await.unwrap();
    let stats = store::apply(&db, repo, job, &s, &ch, Some(&m))
        .await
        .unwrap();
    assert_eq!(stats["embedded"], 4);

    // nothing matches the words: only the vector lane can answer
    let q = vec![0.0, 0.1, 0.9, 0.0];
    for exact_max in [1_000_000, 0] {
        let hits = query::search(
            &mut db.acquire().await.unwrap(),
            &[repo],
            &args("zzzz"),
            Some(&q),
            Some(&m),
            exact_max,
        )
        .await
        .unwrap();
        assert_eq!(
            sym_name(&hits[0]),
            Some("gamma"),
            "exact_max {exact_max}: {hits:?}"
        );
        assert_eq!(hits[0].matched, vec![Lane::Vector]);
        assert_eq!(hits.len(), 4, "every embedded chunk is a candidate");
        assert_eq!(sym_name(&hits[1]), Some("beta"));
    }
    // lanes agree: the name match and the vector put gamma first with both
    let hits = query::search(
        &mut db.acquire().await.unwrap(),
        &[repo],
        &args("gamma"),
        Some(&q),
        Some(&m),
        1000,
    )
    .await
    .unwrap();
    assert_eq!(sym_name(&hits[0]), Some("gamma"));
    assert!(hits[0].matched.contains(&Lane::Vector) && hits[0].matched.contains(&Lane::Name));
    // a vector of the wrong size is ignored, not an error
    let hits = query::search(
        &mut db.acquire().await.unwrap(),
        &[repo],
        &args("zzzz"),
        Some(&[1.0, 2.0]),
        Some(&m),
        1000,
    )
    .await
    .unwrap();
    assert!(hits.is_empty());
    // docs only through the vector lane
    let mut a = args("zzzz");
    a.scope = Scope::Docs;
    let hits = query::search(
        &mut db.acquire().await.unwrap(),
        &[repo],
        &a,
        Some(&unit(3)),
        Some(&m),
        1000,
    )
    .await
    .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].kind, HitKind::Section);
}

// ---- symbols ---------------------------------------------------------------------------------------------------

#[tokio::test]
async fn find_orders_exact_prefix_trigram_and_pages_are_stable() {
    let db = db!();
    let repo = load(&db, "github.com/acme/api", &fixture("s1", "mock"), None).await;
    let page = Paging::new(Some(50), None);
    let (v, next) = query::find(
        &mut db.acquire().await.unwrap(),
        repo,
        "alpha",
        None,
        None,
        &page,
    )
    .await
    .unwrap();
    assert_eq!(names(&v), vec!["alpha"]);
    assert!(next.is_none());
    let (v, _) = query::find(
        &mut db.acquire().await.unwrap(),
        repo,
        "alpa",
        None,
        None,
        &page,
    )
    .await
    .unwrap();
    assert_eq!(names(&v), vec!["alpha"], "trigram");
    let (v, _) = query::find(
        &mut db.acquire().await.unwrap(),
        repo,
        "ALP",
        None,
        None,
        &page,
    )
    .await
    .unwrap();
    assert_eq!(names(&v), vec!["alpha"], "prefix, any case");
    let (v, _) = query::find(
        &mut db.acquire().await.unwrap(),
        repo,
        "twin",
        Some("function"),
        Some("b.rs"),
        &page,
    )
    .await
    .unwrap();
    assert_eq!(v.len(), 1);
    assert_eq!(v[0].path.as_deref(), Some("b.rs"));
    let (v, _) = query::find(
        &mut db.acquire().await.unwrap(),
        repo,
        "twin",
        Some("struct"),
        None,
        &page,
    )
    .await
    .unwrap();
    assert!(v.is_empty());
    // `%` and `_` are not wildcards
    let (v, _) = query::find(
        &mut db.acquire().await.unwrap(),
        repo,
        "%",
        None,
        None,
        &page,
    )
    .await
    .unwrap();
    assert!(v.is_empty());

    // prefix `n`: n0..n5 (and `island`? no: not a prefix), paged by 2
    let mut got = vec![];
    let mut cursor = None;
    let mut pages = 0;
    loop {
        let (v, next) = query::find(
            &mut db.acquire().await.unwrap(),
            repo,
            "n",
            None,
            None,
            &Paging::new(Some(2), cursor.clone()),
        )
        .await
        .unwrap();
        pages += 1;
        got.extend(v.into_iter().map(|s| s.name));
        match next {
            Some(c) => cursor = Some(c),
            None => break,
        }
    }
    assert_eq!(got, vec!["n0", "n1", "n2", "n3", "n4", "n5"]);
    assert_eq!(pages, 3);

    // a cursor of another listing, and a forged one
    let (_, next) = query::find(
        &mut db.acquire().await.unwrap(),
        repo,
        "n",
        None,
        None,
        &Paging::new(Some(1), None),
    )
    .await
    .unwrap();
    let e = query::outline(
        &mut db.acquire().await.unwrap(),
        repo,
        "a.rs",
        &Paging::new(Some(1), next),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        e.downcast_ref::<Error>(),
        Some(Error::BadCursor(_))
    ));
    let forged = cratestack_core::encode_cursor(
        "tier,name,id",
        &[Some("x".into()), Some("n".into()), Some("1".into())],
    );
    let e = query::find(
        &mut db.acquire().await.unwrap(),
        repo,
        "n",
        None,
        None,
        &Paging::new(Some(1), Some(forged)),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        e.downcast_ref::<Error>(),
        Some(Error::BadCursor(_))
    ));
}

#[tokio::test]
async fn resolve_selectors() {
    let db = db!();
    let repo = load(&db, "github.com/acme/api", &fixture("s1", "mock"), None).await;
    let one = |r: Resolved| match r {
        Resolved::One(s) => s.name,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        one(
            query::resolve(&mut db.acquire().await.unwrap(), repo, "a.rs::alpha")
                .await
                .unwrap()
        ),
        "alpha"
    );
    assert_eq!(
        one(
            query::resolve(&mut db.acquire().await.unwrap(), repo, "a.rs#5:beta")
                .await
                .unwrap()
        ),
        "beta"
    );
    assert_eq!(
        one(
            query::resolve(&mut db.acquire().await.unwrap(), repo, "a.rs:6")
                .await
                .unwrap()
        ),
        "beta",
        "path:line"
    );
    assert_eq!(
        one(
            query::resolve(&mut db.acquire().await.unwrap(), repo, "gamma")
                .await
                .unwrap()
        ),
        "gamma"
    );
    assert_eq!(
        one(
            query::resolve(&mut db.acquire().await.unwrap(), repo, "GAMMA")
                .await
                .unwrap()
        ),
        "gamma"
    );
    match query::resolve(&mut db.acquire().await.unwrap(), repo, "twin")
        .await
        .unwrap()
    {
        Resolved::Many(v) => assert_eq!(v.len(), 2),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        query::resolve(&mut db.acquire().await.unwrap(), repo, "nothing")
            .await
            .unwrap(),
        Resolved::None
    );
    assert_eq!(
        query::resolve(&mut db.acquire().await.unwrap(), repo, "a.rs:99")
            .await
            .unwrap(),
        Resolved::None
    );
    assert_eq!(
        query::resolve(&mut db.acquire().await.unwrap(), repo, "")
            .await
            .unwrap(),
        Resolved::None
    );
    // another repository's symbols are not visible
    let other = load(&db, "github.com/acme/other", &fixture("s1", "mock"), None).await;
    let a = id(&db, repo, "a.rs::alpha").await;
    assert!(
        query::symbol(&mut db.acquire().await.unwrap(), other, a)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn symbol_detail() {
    let db = db!();
    let repo = load(&db, "github.com/acme/api", &fixture("s1", "mock"), None).await;
    let beta = id(&db, repo, "a.rs::beta").await;
    let d = query::symbol(&mut db.acquire().await.unwrap(), repo, beta)
        .await
        .unwrap();
    assert_eq!(d.symbol.name, "beta");
    assert_eq!(names(&d.callers), vec!["alpha"]);
    assert_eq!(names(&d.callees), vec!["gamma"]);
    assert_eq!(d.container.as_ref().map(|c| c.kind.as_str()), Some("file"));
    assert!(d.body.as_deref().unwrap().starts_with("fn beta()"));
    assert!(!d.truncated);
    let alpha = query::symbol(
        &mut db.acquire().await.unwrap(),
        repo,
        id(&db, repo, "a.rs::alpha").await,
    )
    .await
    .unwrap();
    assert_eq!(alpha.docs.len(), 1);
    assert_eq!(alpha.docs[0].section.name, "Install");
    assert_eq!(
        alpha.docs[0].heading.as_deref(),
        Some("Install > Shell completions")
    );
    let file = query::symbol(
        &mut db.acquire().await.unwrap(),
        repo,
        id(&db, repo, "a.rs").await,
    )
    .await
    .unwrap();
    assert_eq!(names(&file.members), vec!["alpha", "beta"], "source order");
    assert!(file.body.is_none());
    let e = query::symbol(&mut db.acquire().await.unwrap(), repo, -1)
        .await
        .unwrap_err();
    assert!(matches!(
        e.downcast_ref::<Error>(),
        Some(Error::NotFound(_))
    ));
}

// ---- walks -----------------------------------------------------------------------------------------------------

#[tokio::test]
async fn neighbors_depth_direction_cycles_and_cap() {
    let db = db!();
    let repo = load(&db, "github.com/acme/api", &fixture("s1", "mock"), None).await;
    let alpha = id(&db, repo, "a.rs::alpha").await;
    let calls = [Rel::Calls];
    let summary = |h: &[kg::query::Hop]| {
        h.iter()
            .map(|h| (h.symbol.name.clone(), h.depth))
            .collect::<Vec<_>>()
    };

    let (h, capped) = query::neighbors(
        &mut db.acquire().await.unwrap(),
        repo,
        alpha,
        Dir::Out,
        &calls,
        1,
        100,
    )
    .await
    .unwrap();
    assert_eq!(summary(&h), vec![("beta".to_string(), 1)]);
    assert!(!capped);
    assert_eq!(
        (h[0].rel, h[0].direction, h[0].via),
        (Rel::Calls, Dir::Out, alpha)
    );

    // alpha -> beta -> gamma -> alpha: the cycle ends the walk, alpha is never listed
    let (h, capped) = query::neighbors(
        &mut db.acquire().await.unwrap(),
        repo,
        alpha,
        Dir::Out,
        &calls,
        6,
        100,
    )
    .await
    .unwrap();
    assert_eq!(summary(&h), vec![("beta".into(), 1), ("gamma".into(), 2)]);
    assert!(!capped);

    // callers
    let (h, _) = query::neighbors(
        &mut db.acquire().await.unwrap(),
        repo,
        alpha,
        Dir::In,
        &calls,
        2,
        100,
    )
    .await
    .unwrap();
    let s = summary(&h);
    assert_eq!(s[0], ("gamma".to_string(), 1));
    assert!(
        s.contains(&("beta".to_string(), 2)) && s.contains(&("GET /x".to_string(), 2)),
        "{s:?}"
    );
    assert!(h.iter().all(|x| x.direction == Dir::In));

    // both ways, depth 1
    let (h, _) = query::neighbors(
        &mut db.acquire().await.unwrap(),
        repo,
        alpha,
        Dir::Both,
        &calls,
        1,
        100,
    )
    .await
    .unwrap();
    assert_eq!(h.len(), 2);

    // relation filter: the doc that mentions alpha, with an empty list meaning every relation
    let (h, _) = query::neighbors(
        &mut db.acquire().await.unwrap(),
        repo,
        alpha,
        Dir::In,
        &[Rel::Mentions],
        1,
        100,
    )
    .await
    .unwrap();
    assert_eq!(
        names(&h.iter().map(|x| x.symbol.clone()).collect::<Vec<_>>()),
        vec!["Install"]
    );
    let (h, _) = query::neighbors(
        &mut db.acquire().await.unwrap(),
        repo,
        alpha,
        Dir::In,
        &[],
        1,
        100,
    )
    .await
    .unwrap();
    assert_eq!(
        h.len(),
        3,
        "gamma (calls), the file (contains), the section (mentions)"
    );

    // cap
    let (h, capped) = query::neighbors(
        &mut db.acquire().await.unwrap(),
        repo,
        alpha,
        Dir::Both,
        &calls,
        3,
        1,
    )
    .await
    .unwrap();
    assert_eq!(h.len(), 1);
    assert!(capped);
    let (_, capped) = query::neighbors(
        &mut db.acquire().await.unwrap(),
        repo,
        alpha,
        Dir::Out,
        &calls,
        6,
        2,
    )
    .await
    .unwrap();
    assert!(!capped, "exactly the cap is not over it");
    let e = query::neighbors(
        &mut db.acquire().await.unwrap(),
        repo,
        -5,
        Dir::Out,
        &calls,
        1,
        10,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        e.downcast_ref::<Error>(),
        Some(Error::NotFound(_))
    ));
}

#[tokio::test]
async fn path_found_none_and_cap() {
    let db = db!();
    let repo = load(&db, "github.com/acme/api", &fixture("s1", "mock"), None).await;
    let calls = [Rel::Calls];
    let n0 = id(&db, repo, "pkg/c.rs::n0").await;
    let n5 = id(&db, repo, "pkg/c.rs::n5").await;
    let alpha = id(&db, repo, "a.rs::alpha").await;
    let gamma = id(&db, repo, "b.rs::gamma").await;
    let island = id(&db, repo, "pkg/c.rs::island").await;

    let (p, explored) = query::path(
        &mut db.acquire().await.unwrap(),
        repo,
        n0,
        n5,
        &calls,
        false,
        6,
        20_000,
    )
    .await
    .unwrap();
    let p = p.unwrap();
    assert_eq!(
        p.iter().map(|h| h.symbol.name.as_str()).collect::<Vec<_>>(),
        vec!["n1", "n2", "n3", "n4", "n5"]
    );
    assert_eq!(
        p.iter().map(|h| h.depth).collect::<Vec<_>>(),
        vec![1, 2, 3, 4, 5]
    );
    assert_eq!(p[0].via, n0);
    assert_eq!(explored, 6);

    // too deep; wrong way round unless undirected
    assert!(
        query::path(
            &mut db.acquire().await.unwrap(),
            repo,
            n0,
            n5,
            &calls,
            false,
            3,
            20_000
        )
        .await
        .unwrap()
        .0
        .is_none()
    );
    assert!(
        query::path(
            &mut db.acquire().await.unwrap(),
            repo,
            n5,
            n0,
            &calls,
            false,
            6,
            20_000
        )
        .await
        .unwrap()
        .0
        .is_none()
    );
    let (p, _) = query::path(
        &mut db.acquire().await.unwrap(),
        repo,
        n5,
        n0,
        &calls,
        true,
        6,
        20_000,
    )
    .await
    .unwrap();
    let p = p.unwrap();
    assert_eq!(p.len(), 5);
    assert!(p.iter().all(|h| h.direction == Dir::In));

    // shortest through a cycle: alpha -> beta -> gamma
    let (p, _) = query::path(
        &mut db.acquire().await.unwrap(),
        repo,
        alpha,
        gamma,
        &calls,
        false,
        6,
        20_000,
    )
    .await
    .unwrap();
    assert_eq!(p.unwrap().len(), 2);
    // nothing connects the island
    let (p, explored) = query::path(
        &mut db.acquire().await.unwrap(),
        repo,
        alpha,
        island,
        &calls,
        true,
        6,
        20_000,
    )
    .await
    .unwrap();
    assert!(p.is_none());
    assert!(explored >= 3);
    // same node: an empty path
    assert_eq!(
        query::path(
            &mut db.acquire().await.unwrap(),
            repo,
            alpha,
            alpha,
            &calls,
            false,
            6,
            10
        )
        .await
        .unwrap()
        .0,
        Some(vec![])
    );
    // the explored-nodes cap stops the walk
    let (p, explored) = query::path(
        &mut db.acquire().await.unwrap(),
        repo,
        n0,
        n5,
        &calls,
        false,
        6,
        3,
    )
    .await
    .unwrap();
    assert!(p.is_none());
    assert!(explored <= 3, "{explored}");
}

#[tokio::test]
async fn outline_is_in_source_order_and_pages() {
    let db = db!();
    let repo = load(&db, "github.com/acme/api", &fixture("s1", "mock"), None).await;
    let all = Paging::new(Some(50), None);
    let (v, next) = query::outline(&mut db.acquire().await.unwrap(), repo, "a.rs", &all)
        .await
        .unwrap();
    assert_eq!(
        names(&v),
        vec!["alpha", "beta", "twin"],
        "the file node is left out"
    );
    assert_eq!(
        v.iter().map(|s| s.start_line).collect::<Vec<_>>(),
        vec![Some(1), Some(5), Some(20)]
    );
    assert!(next.is_none());

    let mut got = vec![];
    let mut cursor = None;
    loop {
        let (v, next) = query::outline(
            &mut db.acquire().await.unwrap(),
            repo,
            "a.rs",
            &Paging::new(Some(1), cursor.clone()),
        )
        .await
        .unwrap();
        assert_eq!(v.len(), 1);
        got.extend(v.into_iter().map(|s| s.name));
        match next {
            Some(c) => cursor = Some(c),
            None => break,
        }
    }
    assert_eq!(got, vec!["alpha", "beta", "twin"]);
    let (v, _) = query::outline(&mut db.acquire().await.unwrap(), repo, "README.md", &all)
        .await
        .unwrap();
    assert_eq!(names(&v), vec!["Install"], "a doc: its sections");
    assert!(
        query::outline(&mut db.acquire().await.unwrap(), repo, "missing.rs", &all)
            .await
            .unwrap()
            .0
            .is_empty()
    );
}

// ---- explain ---------------------------------------------------------------------------------------------------

#[tokio::test]
async fn explain_root_module_file_and_symbol() {
    let db = db!();
    let repo = load(&db, "github.com/acme/api", &fixture("s1", "mock"), None).await;

    let e = query::explain(&mut db.acquire().await.unwrap(), repo, None)
        .await
        .unwrap();
    assert_eq!((e.kind, e.target.as_str()), (ExplainKind::Repo, ""));
    assert_eq!((e.files, e.symbols), (4, 12));
    assert_eq!(e.langs["rust"], 4);
    assert_eq!(names(&e.top), vec!["alpha"]);
    assert_eq!(
        e.docs.len(),
        1,
        "the digest's doc and the section mentioning alpha are one"
    );
    assert_eq!(e.docs[0].section.qual, "README.md#install");
    assert_eq!(e.entry[0]["qual"], "route:GET:/x");
    assert_eq!(e.deps[0]["path"], "pkg");
    assert!(e.summary.is_none());
    let kids: Vec<(&str, query::ChildKind)> = e
        .children
        .iter()
        .map(|c| (c.path.as_str(), c.kind))
        .collect();
    assert_eq!(
        kids,
        vec![
            ("pkg", query::ChildKind::Module),
            ("README.md", query::ChildKind::File),
            ("a.rs", query::ChildKind::File),
            ("b.rs", query::ChildKind::File)
        ]
    );
    assert!(!e.more_children);
    assert_eq!(
        query::explain(&mut db.acquire().await.unwrap(), repo, Some(""))
            .await
            .unwrap()
            .kind,
        ExplainKind::Repo
    );

    sqlx::query("update kg_modules set summary = 'Parses things', summary_model = 'm' where repo_id = $1 and path = 'pkg'")
        .bind(repo)
        .execute(&db)
        .await
        .unwrap();
    let e = query::explain(&mut db.acquire().await.unwrap(), repo, Some("pkg/"))
        .await
        .unwrap();
    assert_eq!((e.kind, e.target.as_str()), (ExplainKind::Module, "pkg"));
    assert_eq!(e.summary.as_deref(), Some("Parses things"));
    assert_eq!(e.summary_model.as_deref(), Some("m"));
    assert_eq!(names(&e.top), vec!["n0"]);
    assert_eq!(e.children.len(), 1);
    assert_eq!(e.children[0].path, "pkg/c.rs");
    assert_eq!(e.children[0].symbols, 7);

    let e = query::explain(&mut db.acquire().await.unwrap(), repo, Some("a.rs"))
        .await
        .unwrap();
    assert_eq!(e.kind, ExplainKind::File);
    assert_eq!((e.files, e.symbols), (1, 3));
    assert_eq!(names(&e.top)[0], "alpha", "by rank");
    assert_eq!(e.docs.len(), 1);

    let e = query::explain(&mut db.acquire().await.unwrap(), repo, Some("a.rs::beta"))
        .await
        .unwrap();
    assert_eq!(
        (e.kind, e.target.as_str()),
        (ExplainKind::Symbol, "a.rs::beta")
    );
    assert_eq!(names(&e.symbol.as_ref().unwrap().callers), vec!["alpha"]);

    let err = query::explain(&mut db.acquire().await.unwrap(), repo, Some("twin"))
        .await
        .unwrap_err();
    assert!(matches!(err.downcast_ref::<Error>(), Some(Error::Ambiguous(c)) if c.len() == 2));
    let err = query::explain(&mut db.acquire().await.unwrap(), repo, Some("nope/nothing"))
        .await
        .unwrap_err();
    assert!(matches!(
        err.downcast_ref::<Error>(),
        Some(Error::NotFound(_))
    ));

    // a repository with nothing indexed yet: an empty root
    let empty = new_repo(&db, "github.com/acme/empty").await;
    let e = query::explain(&mut db.acquire().await.unwrap(), empty, None)
        .await
        .unwrap();
    assert_eq!(
        (e.kind, e.files, e.children.len()),
        (ExplainKind::Repo, 0, 0)
    );
}
