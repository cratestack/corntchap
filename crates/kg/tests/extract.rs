//! Extraction tests over a small repository fixture (a Rust crate, a TypeScript file and a docs folder with links
//! and backticked mentions). No database.
use kg::extract::{ExtractOptions, read_archive, snapshot};
use kg::model::{Rel, Snapshot};
use kg::store::embed_sha;
use lci_codegraph::RawInput;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/repo")
}

fn load_files() -> Vec<(String, Vec<u8>)> {
    fn walk(dir: &Path, root: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(&p, root, out);
            } else {
                let rel = p
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push((rel, std::fs::read(&p).unwrap()));
            }
        }
    }
    let mut v = Vec::new();
    walk(&root(), &root(), &mut v);
    v
}

fn opts() -> ExtractOptions {
    ExtractOptions {
        model_name: "test-model".into(),
        ..Default::default()
    }
}

fn run(files: Vec<(String, Vec<u8>)>, o: &ExtractOptions) -> Snapshot {
    snapshot(
        "abc123",
        files.into_iter().map(|(p, b)| RawInput::new(p, b)),
        o,
    )
    .unwrap()
}

fn fixture() -> Snapshot {
    run(load_files(), &opts())
}

fn node<'a>(s: &'a Snapshot, qual: &str) -> &'a kg::model::NodeRow {
    s.nodes.iter().find(|n| n.qual == qual).unwrap_or_else(|| {
        panic!(
            "no node {qual}; have {:#?}",
            s.nodes.iter().map(|n| &n.qual).collect::<Vec<_>>()
        )
    })
}

fn has_edge(s: &Snapshot, rel: Rel, src: &str, dst: &str) -> bool {
    let id = |q: &str| node(s, q).cg_id.clone();
    let (a, b) = (id(src), id(dst));
    s.edges
        .iter()
        .any(|e| e.rel == rel && e.src == a && e.dst == b)
}

fn quals(s: &Snapshot) -> BTreeSet<String> {
    s.nodes.iter().map(|n| n.qual.clone()).collect()
}

#[test]
fn files_kinds_and_stats() {
    let s = fixture();
    assert_eq!(s.sha, "abc123");
    let f = |p: &str| {
        s.files
            .iter()
            .find(|f| f.path == p)
            .unwrap_or_else(|| panic!("no file {p}"))
    };
    assert_eq!(f("src/lib.rs").language, "rust");
    assert_eq!(f("src/lib.rs").kind, "code");
    assert_eq!(f("web/greeter.ts").language, "typescript");
    assert_eq!(f("docs/guide.md").language, "markdown");
    assert_eq!(f("docs/guide.md").kind, "doc");
    assert_eq!(f("Cargo.toml").kind, "config");
    assert_eq!(f("src/main.rs").lines, 3);
    assert_eq!(
        f("src/main.rs").bytes as usize,
        std::fs::read(root().join("src/main.rs")).unwrap().len()
    );
    assert_eq!(
        f("src/main.rs").content_sha,
        kg::store::sha256(&std::fs::read(root().join("src/main.rs")).unwrap())
    );
    let paths: Vec<&String> = s.files.iter().map(|f| &f.path).collect();
    assert!(
        paths.windows(2).all(|w| w[0] < w[1]),
        "files are ordered by path"
    );
    assert_eq!(s.stats["files"], s.files.len());
    assert_eq!(s.stats["languages"]["rust"], 4);
    assert!(s.stats["links_to"].as_u64().unwrap() >= 5);
}

#[test]
fn node_kinds_lines_and_rust_impl_quals() {
    let s = fixture();
    // Kinds come from the chunk of the node; methods are functions reached through `method` edges.
    assert_eq!(node(&s, "src/shape.rs").kind, "file");
    assert_eq!(node(&s, "src/shape.rs::Shape").kind, "trait");
    assert_eq!(node(&s, "src/shape.rs::Square").kind, "struct");
    assert_eq!(node(&s, "src/lib.rs::total").kind, "function");
    assert_eq!(node(&s, "src/shape.rs::Square::new").kind, "method");
    assert_eq!(node(&s, "web/greeter.ts::Greeter").kind, "class");
    assert_eq!(node(&s, "web/greeter.ts::Greeter::greet").kind, "method");
    assert_eq!(node(&s, "web/greeter.ts::shout").kind, "function");
    assert_eq!(node(&s, "docs/guide.md").kind, "doc");
    assert_eq!(node(&s, "docs/guide.md#guide/install").kind, "section");

    // Impl blocks are qualified by the type read from the code (codegraph labels them just `impl`).
    assert_eq!(node(&s, "src/shape.rs::impl Square").kind, "impl");
    assert_eq!(node(&s, "src/shape.rs::impl Shape for Square").kind, "impl");
    let new = node(&s, "src/shape.rs::Square::new");
    assert_eq!(new.name, "new");
    assert_eq!(
        node(&s, "src/shape.rs::<Square as Shape>::area").name,
        "area"
    );
    // The trait's own declaration keeps its place.
    node(&s, "src/shape.rs::Shape::area");

    // 1-based lines, end line included, first line as the signature.
    assert_eq!((new.start_line, new.end_line), (Some(10), Some(12)));
    assert_eq!(
        new.signature.as_deref(),
        Some("pub fn new(side: f64) -> Self {")
    );
    let sq = node(&s, "src/shape.rs::Square");
    assert_eq!((sq.start_line, sq.end_line), (Some(5), Some(7)));
    let file = node(&s, "src/shape.rs");
    assert_eq!(file.start_line, Some(1));
    assert_eq!(file.path.as_deref(), Some("src/shape.rs"));
    let g = node(&s, "docs/guide.md#guide/install");
    assert_eq!((g.start_line, g.end_line), (Some(5), Some(7)));
    assert_eq!(g.signature.as_deref(), Some("## Install"));
    assert_eq!(g.name, "Install");

    // Unique everywhere.
    let ids: BTreeSet<&String> = s.nodes.iter().map(|n| &n.cg_id).collect();
    assert_eq!(ids.len(), s.nodes.len());
    assert_eq!(quals(&s).len(), s.nodes.len());
}

#[test]
fn quals_are_stable_when_lines_shift() {
    let before = fixture();
    let mut files = load_files();
    for (p, b) in files.iter_mut() {
        if p == "src/shape.rs" || p == "web/greeter.ts" {
            let mut shifted = b"// a comment\n// another\n\n".to_vec();
            shifted.extend_from_slice(b);
            *b = shifted;
        }
        if p == "docs/guide.md" {
            let mut shifted = b"Preface paragraph.\n\n".to_vec();
            shifted.extend_from_slice(b);
            *b = shifted;
        }
    }
    let after = run(files, &opts());
    // Everything of the shifted files kept its qual (plus the preface has no node: it belongs to the file).
    assert_eq!(quals(&before), quals(&after));
    let a = node(&before, "src/shape.rs::Square::new")
        .start_line
        .unwrap();
    let b = node(&after, "src/shape.rs::Square::new")
        .start_line
        .unwrap();
    assert_eq!(b, a + 3, "the node moved, its qual did not");
    // The graph ids carry the line, the quals are what stays.
    assert_ne!(
        node(&before, "src/shape.rs::Square::new").cg_id,
        node(&after, "src/shape.rs::Square::new").cg_id
    );
}

#[test]
fn duplicate_names_get_suffixes_in_line_order() {
    let src = "fn run() {}\n\nfn run() {}\n\nfn run() {}\n";
    let s = run(vec![("a.rs".into(), src.as_bytes().to_vec())], &opts());
    let runs: Vec<(&str, i32)> = s
        .nodes
        .iter()
        .filter(|n| n.name == "run")
        .map(|n| (n.qual.as_str(), n.start_line.unwrap()))
        .collect();
    assert_eq!(
        runs,
        [("a.rs::run", 1), ("a.rs::run~2", 3), ("a.rs::run~3", 5)]
    );
}

#[test]
fn calls_edges_and_fans() {
    let s = fixture();
    assert!(has_edge(
        &s,
        Rel::Calls,
        "src/lib.rs::total",
        "src/shape.rs::Square::new"
    ));
    assert!(has_edge(
        &s,
        Rel::Calls,
        "src/lib.rs::total",
        "src/shape.rs::<Square as Shape>::area"
    ));
    assert!(has_edge(
        &s,
        Rel::Calls,
        "src/lib.rs::report",
        "util/fmt.rs::fmt_num"
    ));
    assert!(has_edge(
        &s,
        Rel::Calls,
        "web/greeter.ts::shout",
        "web/greeter.ts::Greeter::greet"
    ));
    // containment: file -> definition, impl -> method
    assert!(has_edge(
        &s,
        Rel::Contains,
        "src/shape.rs",
        "src/shape.rs::Square"
    ));
    assert!(has_edge(
        &s,
        Rel::Method,
        "src/shape.rs::impl Square",
        "src/shape.rs::Square::new"
    ));
    assert!(has_edge(
        &s,
        Rel::Method,
        "web/greeter.ts::Greeter",
        "web/greeter.ts::Greeter::greet"
    ));
    let total = node(&s, "src/lib.rs::total");
    assert_eq!((total.fan_in, total.fan_out), (1, 2));
    assert_eq!(node(&s, "web/greeter.ts::Greeter::greet").fan_in, 1);
    // Every edge joins two nodes of the snapshot, and none repeats.
    let ids: BTreeSet<&String> = s.nodes.iter().map(|n| &n.cg_id).collect();
    assert!(
        s.edges
            .iter()
            .all(|e| ids.contains(&e.src) && ids.contains(&e.dst))
    );
    let uniq: BTreeSet<(&String, &String, &str)> = s
        .edges
        .iter()
        .map(|e| (&e.src, &e.dst, e.rel.as_str()))
        .collect();
    assert_eq!(uniq.len(), s.edges.len());
    // Called code outranks uncalled code.
    assert!(
        node(&s, "src/shape.rs::<Square as Shape>::area").rank
            > node(&s, "src/shape.rs::helper_two").rank
    );
    assert!(s.nodes.iter().all(|n| (0.0..=1.0).contains(&n.rank)));
}

#[test]
fn chunks_have_one_based_lines_node_links_and_deterministic_embed_shas() {
    let s = fixture();
    let c = s
        .chunks
        .iter()
        .find(|c| c.path == "src/lib.rs" && c.symbol.as_deref() == Some("total"))
        .unwrap();
    assert_eq!(c.chunk_type, "function");
    assert_eq!(
        c.node.as_deref(),
        Some(node(&s, "src/lib.rs::total").cg_id.as_str())
    );
    assert!(c.content.starts_with("pub fn total"));
    assert!(c.terms.contains("total") && c.terms.contains("lib"));
    // graph-aware header: callees and callers
    assert!(
        c.embed_input.contains("// file: src/lib.rs"),
        "{}",
        c.embed_input
    );
    assert!(c.embed_input.contains("// calls: "), "{}", c.embed_input);
    assert!(
        c.embed_input.contains("new() [src/shape.rs]"),
        "{}",
        c.embed_input
    );
    assert!(
        c.embed_input
            .contains("// called by: report() [src/lib.rs]"),
        "{}",
        c.embed_input
    );
    assert!(c.embed_input.ends_with(c.content.trim_end()) || c.embed_input.contains(&c.content));
    assert_eq!(c.embed_sha, embed_sha("test-model", &c.embed_input));

    // Same input, same shas; another model, other shas.
    let again = fixture();
    let shas = |s: &Snapshot| s.chunks.iter().map(|c| c.embed_sha).collect::<Vec<_>>();
    assert_eq!(shas(&s), shas(&again));
    let other = run(
        load_files(),
        &ExtractOptions {
            model_name: "other".into(),
            ..opts()
        },
    );
    assert!(shas(&s).iter().zip(shas(&other)).all(|(a, b)| *a != b));

    // The order the files arrive in changes nothing.
    let mut files = load_files();
    files.reverse();
    let shuffled = run(files, &opts());
    assert_eq!(format!("{:?}", s.nodes), format!("{:?}", shuffled.nodes));
    assert_eq!(format!("{:?}", s.edges), format!("{:?}", shuffled.edges));
    assert_eq!(format!("{:?}", s.chunks), format!("{:?}", shuffled.chunks));
    assert_eq!(
        format!("{:?}", s.modules),
        format!("{:?}", shuffled.modules)
    );

    // The input is capped.
    let capped = run(
        load_files(),
        &ExtractOptions {
            embed_max_chars: 60,
            ..opts()
        },
    );
    assert!(
        capped
            .chunks
            .iter()
            .all(|c| c.embed_input.chars().count() <= 60)
    );
}

#[test]
fn chunk_lines_one_based() {
    let s = fixture();
    let c = s
        .chunks
        .iter()
        .find(|c| c.path == "src/lib.rs" && c.symbol.as_deref() == Some("total"))
        .unwrap();
    // `pub fn total` is on line 8 of lib.rs, its closing brace on line 11.
    assert_eq!((c.start_line, c.end_line), (8, 11));
    let m = node(&s, "src/lib.rs::total");
    assert_eq!((m.start_line, m.end_line), (Some(8), Some(11)));
}

#[test]
fn markdown_sections_chunk_per_heading_with_heading_path() {
    let s = fixture();
    let secs: Vec<_> = s
        .chunks
        .iter()
        .filter(|c| c.path == "docs/guide.md")
        .collect();
    assert_eq!(secs.len(), 4);
    assert!(secs.iter().all(|c| c.chunk_type == "section"));
    let deep = secs
        .iter()
        .find(|c| c.heading.as_deref() == Some("Guide > Install > Shell completions"))
        .unwrap();
    assert_eq!(
        deep.symbol.as_deref(),
        Some("Guide > Install > Shell completions")
    );
    assert_eq!((deep.start_line, deep.end_line), (9, 16));
    assert!(deep.content.starts_with("### Shell completions"));
    assert!(
        deep.content.contains("```rust"),
        "fenced code stays in the section chunk"
    );
    assert!(
        deep.embed_input
            .contains("// section: Guide > Install > Shell completions")
    );
    assert_eq!(
        deep.node.as_deref(),
        Some("docs/guide.md#guide/install/shell-completions")
    );
    // the sections contain each other
    assert!(has_edge(
        &s,
        Rel::Contains,
        "docs/guide.md",
        "docs/guide.md#guide"
    ));
    assert!(has_edge(
        &s,
        Rel::Contains,
        "docs/guide.md#guide",
        "docs/guide.md#guide/install"
    ));
    assert!(has_edge(
        &s,
        Rel::Contains,
        "docs/guide.md#guide/install",
        "docs/guide.md#guide/install/shell-completions"
    ));
    // text before the first heading is a chunk of the file, same heading twice gets a suffix
    let intro = s
        .chunks
        .iter()
        .find(|c| c.path == "README.md" && c.heading.is_none())
        .unwrap();
    assert_eq!(intro.node.as_deref(), Some("README.md"));
    node(&s, "README.md#shapes");
    node(&s, "README.md#shapes~2");
}

#[test]
fn long_sections_are_windowed() {
    let mut md = String::from("# Big\n\n");
    for i in 0..400 {
        md.push_str(&format!("line number {i} of a long section of prose\n"));
    }
    let s = run(vec![("big.md".into(), md.into_bytes())], &opts());
    let cs: Vec<_> = s.chunks.iter().filter(|c| c.path == "big.md").collect();
    assert!(cs.len() > 2, "{} chunks", cs.len());
    assert!(cs.iter().all(|c| c.node.as_deref() == Some("big.md#big") && c.heading.as_deref() == Some("Big")));
    assert_eq!(cs[0].start_line, 1);
    assert!(
        cs.windows(2).all(|w| w[1].start_line == w[0].end_line + 1),
        "windows are contiguous"
    );
    assert_eq!(cs.last().unwrap().end_line, 402);
}

#[test]
fn markdown_links_become_links_to_edges() {
    let s = fixture();
    // file link and file#section link, from a section of README
    assert!(has_edge(
        &s,
        Rel::LinksTo,
        "README.md#shapes",
        "docs/guide.md"
    ));
    assert!(has_edge(
        &s,
        Rel::LinksTo,
        "README.md#shapes",
        "docs/guide.md#guide/install"
    ));
    // `../README.md`, `#install` (same file), `api.md#notes`
    assert!(has_edge(
        &s,
        Rel::LinksTo,
        "docs/guide.md#guide/usage",
        "README.md"
    ));
    assert!(has_edge(
        &s,
        Rel::LinksTo,
        "docs/guide.md#guide/usage",
        "docs/guide.md#guide/install"
    ));
    assert!(has_edge(
        &s,
        Rel::LinksTo,
        "docs/guide.md#guide/usage",
        "docs/api.md#api/notes"
    ));
    assert!(has_edge(
        &s,
        Rel::LinksTo,
        "docs/api.md#api/notes",
        "docs/guide.md#guide/install/shell-completions"
    ));
    // web links and links to files that do not exist make nothing
    let links: Vec<_> = s.edges.iter().filter(|e| e.rel == Rel::LinksTo).collect();
    assert_eq!(links.len(), 6, "{links:?}");
}

#[test]
fn markdown_mentions_resolve_by_unique_name() {
    let s = fixture();
    // `Square::area` -> the one impl method; `src/shape.rs` -> the file
    assert!(has_edge(
        &s,
        Rel::Mentions,
        "docs/guide.md#guide",
        "src/shape.rs::<Square as Shape>::area"
    ));
    assert!(has_edge(
        &s,
        Rel::Mentions,
        "docs/guide.md#guide",
        "src/shape.rs"
    ));
    assert!(has_edge(
        &s,
        Rel::Mentions,
        "docs/guide.md#guide/install",
        "src/lib.rs::total"
    ));
    assert!(has_edge(
        &s,
        Rel::Mentions,
        "docs/guide.md#guide/install/shell-completions",
        "src/shape.rs::helper"
    ));
    assert!(has_edge(
        &s,
        Rel::Mentions,
        "docs/api.md#api/notes",
        "web/greeter.ts::Greeter"
    ));
    assert!(has_edge(
        &s,
        Rel::Mentions,
        "docs/api.md#api/notes",
        "web/greeter.ts::shout"
    ));
    assert!(has_edge(
        &s,
        Rel::Mentions,
        "docs/api.md#api/notes",
        "web/greeter.ts"
    ));
    let mentions: Vec<_> = s.edges.iter().filter(|e| e.rel == Rel::Mentions).collect();
    // `area` alone is ambiguous (trait declaration and impl), `Greeter` inside a fence is ignored, PAY-12 is a task,
    // not code: nothing else resolved.
    assert_eq!(mentions.len(), 7, "{mentions:?}");
    assert!(!s.edges.iter().any(|e| e.rel == Rel::Mentions && e.dst == node(&s, "src/shape.rs::Shape::area").cg_id));
    // a mentioned symbol is ranked by it
    assert!(node(&s, "src/shape.rs::helper").rank > node(&s, "src/shape.rs::helper_two").rank);
}

#[test]
fn module_digests() {
    let s = fixture();
    let m = |p: &str| {
        s.modules
            .iter()
            .find(|m| m.path == p)
            .unwrap_or_else(|| panic!("no module {p:?}"))
    };
    let paths: Vec<&str> = s.modules.iter().map(|m| m.path.as_str()).collect();
    assert_eq!(paths, ["", "docs", "src", "util", "web"]);
    let root = m("");
    assert_eq!(root.files, s.files.len() as i32);
    assert_eq!(root.lines, s.files.iter().map(|f| f.lines).sum::<i32>());
    assert_eq!(root.langs["rust"], 4);
    assert_eq!(root.langs["markdown"], 3);
    // the directory above holds everything below it
    assert_eq!(m("src").files, 3);
    assert_eq!(m("util").files, 1);
    assert_eq!(m("util").symbols, 1);
    assert!(m("src").symbols > m("util").symbols);
    assert_eq!(m("docs").symbols, 0);
    // top: by rank, capped, with kind and fan-in
    let top = m("src").top.as_array().unwrap();
    assert!(top.len() <= 15 && !top.is_empty());
    assert_eq!(top[0]["qual"], "src/shape.rs::<Square as Shape>::area");
    assert_eq!(top[0]["kind"], "method");
    assert_eq!(top[0]["fan_in"], 1);
    // entry: mains and what other modules call
    let entry = m("src").entry.as_array().unwrap();
    assert!(
        entry
            .iter()
            .any(|e| e["qual"] == "src/main.rs::main" && e["why"] == "main"),
        "{entry:?}"
    );
    let util = m("util").entry.as_array().unwrap();
    assert!(
        util.iter()
            .any(|e| e["qual"] == "util/fmt.rs::fmt_num" && e["why"] == "called_from_outside"),
        "{util:?}"
    );
    // deps and used_by between directories
    assert!(
        m("src")
            .deps
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["path"] == "util" && d["calls"] == 1),
        "{}",
        m("src").deps
    );
    assert!(
        m("util")
            .used_by
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["path"] == "src" && d["calls"] == 1)
    );
    assert!(m("util").deps.as_array().unwrap().is_empty());
    assert!(m("").deps.as_array().unwrap().is_empty());
    // docs: the README, and sections about the module's code
    let docs = m("").docs.as_array().unwrap();
    assert!(docs.iter().any(|d| d["qual"] == "README.md"));
    assert!(
        m("web")
            .docs
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["qual"] == "docs/api.md#api/notes" && d["heading"] == "Notes")
    );

    // digest_sha: same input, same digest; a change to the module changes it, another module's does not.
    let again = fixture();
    assert_eq!(
        s.modules.iter().map(|m| m.digest_sha).collect::<Vec<_>>(),
        again
            .modules
            .iter()
            .map(|m| m.digest_sha)
            .collect::<Vec<_>>()
    );
    let mut files = load_files();
    for (p, b) in files.iter_mut() {
        if p == "web/greeter.ts" {
            b.extend_from_slice(b"\nexport function whisper(g: Greeter): string { return g.greet().toLowerCase(); }\n");
        }
    }
    let changed = run(files, &opts());
    let sha = |s: &Snapshot, p: &str| s.modules.iter().find(|m| m.path == p).unwrap().digest_sha;
    assert_ne!(sha(&s, "web"), sha(&changed, "web"));
    assert_ne!(sha(&s, ""), sha(&changed, ""));
    assert_eq!(sha(&s, "src"), sha(&changed, "src"));
    assert_eq!(sha(&s, "util"), sha(&changed, "util"));
}

#[test]
fn ignore_globs_and_defaults() {
    let mut files = load_files();
    files.push((
        "node_modules/dep/index.js".into(),
        b"export function leaked() {}\n".to_vec(),
    ));
    files.push((
        "target/debug/gen.rs".into(),
        b"fn generated() {}\n".to_vec(),
    ));
    files.push((
        "src/gen/big.min.js".into(),
        b"function minified() {}\n".to_vec(),
    ));
    let s = run(files.clone(), &opts());
    assert!(
        !s.files
            .iter()
            .any(|f| f.path.starts_with("node_modules/") || f.path.starts_with("target/"))
    );
    assert!(s.files.iter().any(|f| f.path == "src/gen/big.min.js"));

    let o = ExtractOptions {
        ignore_globs: vec!["*.min.js".into(), "docs/".into()],
        ..opts()
    };
    let s = run(files, &o);
    assert!(
        !s.files
            .iter()
            .any(|f| f.path.ends_with(".min.js") || f.path.starts_with("docs/"))
    );
    assert!(s.files.iter().any(|f| f.path == "README.md"));
    assert!(
        !s.edges.iter().any(|e| e.rel == Rel::Mentions),
        "no docs, no mentions"
    );
}

#[test]
fn skips_binary_and_unknown_files() {
    let mut files = load_files();
    files.push(("logo.png".into(), vec![0x89, b'P', b'N', b'G', 0, 1, 2]));
    files.push(("bin.rs".into(), vec![b'f', b'n', 0, 0, 1]));
    files.push(("notes.xyz".into(), b"unknown language".to_vec()));
    let s = run(files, &opts());
    assert!(
        !s.files
            .iter()
            .any(|f| matches!(f.path.as_str(), "logo.png" | "bin.rs" | "notes.xyz"))
    );
    assert_eq!(s.stats["skipped"]["binary"], 1);
    assert_eq!(s.stats["skipped"]["unsupported"], 2);
}

#[test]
fn too_many_files_fail() {
    let err = snapshot(
        "x",
        load_files().into_iter().map(|(p, b)| RawInput::new(p, b)),
        &ExtractOptions {
            max_files: 3,
            ..opts()
        },
    );
    assert!(err.unwrap_err().to_string().contains("KG_MAX_FILES"));
}

fn write_archive(top: &str, extra: &[(&str, &[u8])]) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "kg-extract-{}.tar.gz",
        uuid::Uuid::new_v4().simple()
    ));
    let gz = flate2::write::GzEncoder::new(
        std::fs::File::create(&path).unwrap(),
        flate2::Compression::fast(),
    );
    let mut tar = tar::Builder::new(gz);
    // forges put a pax global header first
    let mut g = tar::Header::new_gnu();
    g.set_entry_type(tar::EntryType::XGlobalHeader);
    g.set_size(0);
    g.set_cksum();
    tar.append(&g, std::io::empty()).unwrap();
    let mut add = |name: String, data: &[u8]| {
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        tar.append_data(&mut h, name, data).unwrap();
    };
    for (p, b) in load_files() {
        add(format!("{top}/{p}"), &b);
    }
    for (p, b) in extra {
        add(format!("{top}/{p}"), b);
    }
    tar.into_inner().unwrap().finish().unwrap();
    path
}

#[test]
fn read_archive_strips_the_top_folder_and_filters() {
    let archive = write_archive(
        "acme-shapes-abc123",
        &[
            ("node_modules/x/index.js", b"function x() {}\n"),
            ("assets/logo.png", &[0x89, b'P', b'N', b'G']),
            ("src/gen.min.js", b"function g() {}\n"),
        ],
    );
    let o = ExtractOptions {
        ignore_globs: vec!["*.min.js".into()],
        ..opts()
    };
    let inputs = read_archive(&archive, &o).unwrap();
    let mut paths: Vec<String> = inputs.iter().map(|i| i.path.to_string()).collect();
    paths.sort();
    let mut want: Vec<String> = load_files().into_iter().map(|f| f.0).collect();
    want.sort();
    assert_eq!(
        paths, want,
        "top folder stripped; ignored, binary and unknown files dropped"
    );

    // the same snapshot as from the files directly
    let from_archive = snapshot("abc123", inputs, &o).unwrap();
    let direct = run(load_files(), &o);
    assert_eq!(
        format!("{:?}", from_archive.nodes),
        format!("{:?}", direct.nodes)
    );
    assert_eq!(
        format!("{:?}", from_archive.chunks),
        format!("{:?}", direct.chunks)
    );

    let err = read_archive(
        &archive,
        &ExtractOptions {
            max_files: 2,
            ..opts()
        },
    )
    .unwrap_err();
    assert!(err.to_string().contains("KG_MAX_FILES"), "{err}");
    std::fs::remove_file(archive).ok();
    assert!(read_archive(Path::new("/nonexistent/archive.tar.gz"), &opts()).is_err());
}

#[test]
fn an_archive_that_unpacks_past_the_cap_fails_and_a_cancelled_extraction_stops() {
    // a small download that inflates: 4 MB of zeros under a 1 MB cap
    let zeros = vec![0u8; 4 * 1024 * 1024];
    let archive = write_archive("acme-bomb-abc123", &[("data/zeros.bin", &zeros)]);
    let err = read_archive(
        &archive,
        &ExtractOptions {
            max_unpacked_bytes: 1024 * 1024,
            ..opts()
        },
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("KG_MAX_UNPACKED_MB"), "{err:#}");
    // under a generous cap the same archive reads
    assert!(read_archive(&archive, &opts()).is_ok());

    // a raised cancel flag stops the archive read and the extraction at the next file
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let o = ExtractOptions {
        cancel: Some(cancel),
        ..opts()
    };
    let err = read_archive(&archive, &o).unwrap_err();
    assert!(err.to_string().contains("cancelled"), "{err}");
    let err = snapshot(
        "abc",
        load_files().into_iter().map(|(p, b)| RawInput::new(p, b)),
        &o,
    )
    .unwrap_err();
    assert!(err.to_string().contains("cancelled"), "{err}");
    std::fs::remove_file(archive).ok();
}
