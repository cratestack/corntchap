//! Extraction: turns the files of one commit into the rows of the code graph (docs/plans/knowledge-graph.md, section 3).
//!
//! CPU-bound and pure (no database): call it inside `spawn_blocking`. Code goes through `lci_codegraph::Indexer`;
//! markdown is read here with pulldown-cmark (one chunk and node per heading section, `links_to` and `mentions` edges)
//! until codegraph's own markdown support is in the pinned revision.
use crate::mentions;
use crate::model::{ChunkRow, EdgeRow, FileRow, NodeRow, Rel, Snapshot};
use crate::qual;
use crate::store::{embed_sha, sha256};
use anyhow::{Context, Result, bail};
use lci_codegraph::{
    Chunk, Graph, IgnoreConfig, IgnoreList, IndexOptions, Indexer, RawInput, lang,
};
use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use serde_json::json;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Longest section chunk, in chars: longer sections are windowed on line boundaries.
const SECTION_WINDOW: usize = 4_000;
/// Callers/callees listed in an embedding header (codegraph's own default).
const CONTEXT_REFS: usize = 8;
const SIGNATURE_MAX: usize = 300;
const BINARY_SNIFF: usize = 512;

#[derive(Clone, Debug)]
pub struct ExtractOptions {
    /// Gitignore-style globs on top of codegraph's defaults (`node_modules/`, `target/`, ...).
    pub ignore_globs: Vec<String>,
    /// More indexable files than this fail the extraction.
    pub max_files: usize,
    pub extract_pdfs: bool,
    /// Cap of an embedding input, in chars.
    pub embed_max_chars: usize,
    /// Embedding model name, the first part of `embed_sha`.
    pub model_name: String,
    /// Most bytes an archive may unpack to, all entries counted (`KG_MAX_UNPACKED_MB`): a small download that
    /// inflates past it (a gzip bomb) fails instead of filling the disk or the clock.
    pub max_unpacked_bytes: u64,
    /// Set by the caller when the job's deadline passes: the extraction stops at the next file and fails.
    pub cancel: Option<Arc<AtomicBool>>,
}

impl ExtractOptions {
    /// Fails when the caller cancelled the extraction (checked once per file).
    pub fn check_cancelled(&self) -> Result<()> {
        if self
            .cancel
            .as_ref()
            .is_some_and(|c| c.load(Ordering::Relaxed))
        {
            bail!("the extraction was cancelled (KG_INDEX_TIMEOUT_MIN)");
        }
        Ok(())
    }
}

/// Reads through a byte budget: past it every read fails, so a decompression bomb stops where it crosses the cap.
struct Budget<R> {
    inner: R,
    left: u64,
    cap: u64,
}

impl<R: Read> Read for Budget<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n as u64 > self.left {
            self.left = 0;
            return Err(std::io::Error::other(format!(
                "the archive unpacks to more than {} MB (KG_MAX_UNPACKED_MB)",
                self.cap / (1024 * 1024)
            )));
        }
        self.left -= n as u64;
        Ok(n)
    }
}

impl Default for ExtractOptions {
    fn default() -> Self {
        ExtractOptions {
            ignore_globs: Vec::new(),
            max_files: 50_000,
            extract_pdfs: false,
            embed_max_chars: 8_000,
            model_name: String::new(),
            max_unpacked_bytes: 2048 * 1024 * 1024,
            cancel: None,
        }
    }
}

struct Filter {
    list: IgnoreList,
    dirs: HashMap<String, bool>,
}

impl Filter {
    fn new(globs: &[String]) -> Result<Self> {
        let list = IgnoreList::build(
            &IgnoreConfig::builder()
                .root("/")
                .extra_globs(globs.to_vec())
                .build(),
        )?;
        Ok(Filter {
            list,
            dirs: HashMap::new(),
        })
    }

    /// True when the file or any directory above it is ignored.
    fn ignored(&mut self, path: &str) -> bool {
        let mut dir = String::new();
        let parts: Vec<&str> = path.split('/').collect();
        for part in &parts[..parts.len().saturating_sub(1)] {
            if !dir.is_empty() {
                dir.push('/');
            }
            dir.push_str(part);
            let hit = match self.dirs.get(&dir) {
                Some(h) => *h,
                None => {
                    let h = self.list.is_ignored(Path::new(&dir), true);
                    self.dirs.insert(dir.clone(), h);
                    h
                }
            };
            if hit {
                return true;
            }
        }
        self.list.is_ignored(Path::new(path), false)
    }
}

fn normalize(path: &str) -> Option<String> {
    let p = path.replace('\\', "/");
    let mut out: Vec<&str> = Vec::new();
    for c in p.split('/') {
        match c {
            "" | "." => {}
            ".." => return None,
            c => out.push(c),
        }
    }
    (!out.is_empty()).then(|| out.join("/"))
}

fn is_markdown(path: &str) -> bool {
    let l = path.to_ascii_lowercase();
    l.ends_with(".md") || l.ends_with(".markdown")
}

/// Whether a path is worth reading at all: markdown, a language codegraph knows, or a PDF when enabled.
fn indexable(path: &str, extract_pdfs: bool) -> bool {
    is_markdown(path)
        || (extract_pdfs && lang::is_pdf(Path::new(path)))
        || lang::from_path(Path::new(path)).is_some()
}

/// Reads a `tar.gz` of one commit (a forge archive): the top folder is stripped, ignored paths and files codegraph
/// cannot index are dropped, and more than `max_files` indexable files is an error.
pub fn read_archive(path: &Path, o: &ExtractOptions) -> Result<Vec<RawInput<'static>>> {
    let file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut archive = tar::Archive::new(Budget {
        inner: flate2::read::GzDecoder::new(std::io::BufReader::new(file)),
        left: o.max_unpacked_bytes,
        cap: o.max_unpacked_bytes,
    });
    let mut filter = Filter::new(&o.ignore_globs)?;
    let mut out: Vec<RawInput<'static>> = Vec::new();
    for entry in archive.entries().context("reading the archive")? {
        o.check_cancelled()?;
        let mut entry = entry.context("reading an archive entry")?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let raw = entry
            .path()
            .context("archive path")?
            .to_string_lossy()
            .into_owned();
        let Some((_top, rest)) = raw
            .replace('\\', "/")
            .split_once('/')
            .map(|(a, b)| (a.to_string(), b.to_string()))
        else {
            continue;
        };
        let Some(p) = normalize(&rest) else { continue };
        if filter.ignored(&p) || !indexable(&p, o.extract_pdfs) {
            continue;
        }
        if entry.header().size().unwrap_or(0) > lci_codegraph::MAX_INPUT_BYTES as u64 {
            tracing::debug!(path = %p, "kg: file over the byte cap, skipped");
            continue;
        }
        if out.len() >= o.max_files {
            bail!(
                "the archive has more than {} indexable files (KG_MAX_FILES)",
                o.max_files
            );
        }
        let mut buf = Vec::with_capacity(entry.header().size().unwrap_or(0) as usize);
        entry
            .read_to_end(&mut buf)
            .with_context(|| format!("reading {p}"))?;
        out.push(RawInput::new(p, buf));
    }
    Ok(out)
}

struct Prepared<'a> {
    path: String,
    bytes: &'a [u8],
    text: Option<&'a str>,
    language: String,
    kind: &'static str,
    markdown: bool,
}

fn file_kind(path: &str, language: &str) -> &'static str {
    let ext = path
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "toml" | "yaml" | "yml" | "json" | "ini" | "cfg" | "properties" => "config",
        "md" | "markdown" | "txt" | "rst" | "adoc" | "pdf" => "doc",
        _ if matches!(language, "markdown" | "pdf") => "doc",
        _ => "code",
    }
}

fn line_count(s: &str) -> i32 {
    s.lines().count() as i32
}

fn first_line(s: &str) -> String {
    let l = s
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    l.chars().take(SIGNATURE_MAX).collect()
}

/// Builds the rows of one commit from raw inputs.
pub fn snapshot<'a>(
    sha: &str,
    inputs: impl IntoIterator<Item = RawInput<'a>>,
    o: &ExtractOptions,
) -> Result<Snapshot> {
    let mut filter = Filter::new(&o.ignore_globs)?;
    let mut stats_skipped: BTreeMap<&str, usize> = BTreeMap::new();
    let mut all: Vec<RawInput<'a>> = Vec::new();
    for mut i in inputs {
        o.check_cancelled()?;
        let Some(p) = normalize(&i.path) else {
            continue;
        };
        if filter.ignored(&p) {
            *stats_skipped.entry("ignored").or_default() += 1;
            continue;
        }
        i.path = Cow::Owned(p);
        all.push(i);
    }
    all.sort_by(|a, b| a.path.cmp(&b.path));
    all.dedup_by(|b, a| a.path == b.path);

    let mut prepared: Vec<Prepared<'_>> = Vec::new();
    for i in &all {
        o.check_cancelled()?;
        let path = i.path.to_string();
        let language: Option<String> = if let Some(l) = i.language.as_deref() {
            Some(l.to_string())
        } else if is_markdown(&path) {
            Some("markdown".into())
        } else if lang::is_pdf(Path::new(&path)) {
            o.extract_pdfs.then(|| "pdf".to_string())
        } else {
            lang::from_path(Path::new(&path)).map(str::to_string)
        };
        let Some(language) = language else {
            *stats_skipped.entry("unsupported").or_default() += 1;
            continue;
        };
        let bytes: &[u8] = &i.content;
        if language == "pdf" {
            prepared.push(Prepared {
                path: path.clone(),
                bytes,
                text: None,
                kind: "doc",
                language,
                markdown: false,
            });
            continue;
        }
        if bytes.len() > lci_codegraph::chunk::MAX_FILE_BYTES {
            *stats_skipped.entry("too_large").or_default() += 1;
            continue;
        }
        let Ok(text) = std::str::from_utf8(bytes) else {
            *stats_skipped.entry("binary").or_default() += 1;
            continue;
        };
        if bytes.iter().take(BINARY_SNIFF).any(|&b| b == 0) {
            *stats_skipped.entry("binary").or_default() += 1;
            continue;
        }
        let markdown = language == "markdown";
        prepared.push(Prepared {
            kind: file_kind(&path, &language),
            path,
            bytes,
            text: Some(text),
            language,
            markdown,
        });
    }
    if prepared.len() > o.max_files {
        bail!(
            "{} indexable files exceed the limit of {} (KG_MAX_FILES)",
            prepared.len(),
            o.max_files
        );
    }

    // Code and text through codegraph; markdown is ours.
    let mut indexer = Indexer::new(
        IndexOptions::builder()
            .build_graph(true)
            .extract_pdfs(o.extract_pdfs)
            .build(),
    );
    for p in prepared.iter().filter(|p| !p.markdown) {
        o.check_cancelled()?;
        indexer.push(RawInput {
            path: Cow::Borrowed(&p.path),
            content: Cow::Borrowed(p.bytes),
            language: Some(Cow::Borrowed(&p.language)),
        });
    }
    let out = indexer.finish();
    let cg_stats = serde_json::to_value(out.stats).unwrap_or_default();

    let mut b = Builder::new(o);
    for p in &prepared {
        o.check_cancelled()?;
        b.add_file(p);
    }
    b.add_graph(&prepared, out.graph, out.chunks);
    let md_files: Vec<MdFile> = prepared
        .iter()
        .filter(|p| p.markdown)
        .filter_map(|p| p.text.map(|t| parse_markdown(&p.path, t)))
        .collect();
    b.add_markdown(md_files);
    Ok(b.finish(sha, cg_stats, stats_skipped))
}

// ---------------------------------------------------------------------------------------------------------------
// Row builder

struct N {
    row: NodeRow,
    /// Own segment kept for quals.
    parent: Option<usize>,
    label: String,
    fixed: bool,
}

struct Builder<'o> {
    o: &'o ExtractOptions,
    files: Vec<FileRow>,
    file_langs: HashMap<String, String>,
    nodes: Vec<N>,
    ids: HashMap<String, usize>,
    edges: Vec<(usize, usize, Rel)>,
    chunks: Vec<PendingChunk>,
    mention_edges: usize,
    link_edges: usize,
}

struct PendingChunk {
    path: String,
    node: Option<usize>,
    chunk_type: String,
    symbol: Option<String>,
    heading: Option<String>,
    start: i32,
    end: i32,
    content: String,
    language: String,
}

impl<'o> Builder<'o> {
    fn new(o: &'o ExtractOptions) -> Self {
        Builder {
            o,
            files: Vec::new(),
            file_langs: HashMap::new(),
            nodes: Vec::new(),
            ids: HashMap::new(),
            edges: Vec::new(),
            chunks: Vec::new(),
            mention_edges: 0,
            link_edges: 0,
        }
    }

    fn add_node(
        &mut self,
        row: NodeRow,
        parent: Option<usize>,
        label: String,
        fixed: bool,
    ) -> usize {
        if let Some(&i) = self.ids.get(&row.cg_id) {
            return i;
        }
        let i = self.nodes.len();
        self.ids.insert(row.cg_id.clone(), i);
        self.nodes.push(N {
            row,
            parent,
            label,
            fixed,
        });
        i
    }

    fn add_file(&mut self, p: &Prepared<'_>) {
        self.files.push(FileRow {
            path: p.path.clone(),
            language: p.language.clone(),
            kind: p.kind,
            content_sha: sha256(p.bytes),
            bytes: p.bytes.len() as i32,
            lines: p.text.map_or(0, line_count),
        });
        self.file_langs.insert(p.path.clone(), p.language.clone());
        let name = p.path.rsplit('/').next().unwrap_or(&p.path).to_string();
        let kind = if p.kind == "doc" { "doc" } else { "file" };
        let row = NodeRow {
            cg_id: p.path.clone(),
            path: Some(p.path.clone()),
            qual: p.path.clone(),
            kind: kind.into(),
            name: name.clone(),
            start_line: Some(1),
            end_line: p.text.map(line_count).filter(|n| *n > 0),
            signature: None,
            fan_in: 0,
            fan_out: 0,
            rank: 0.0,
        };
        self.add_node(row, None, name, true);
    }

    fn add_graph(&mut self, prepared: &[Prepared<'_>], graph: Graph, chunks: Vec<Chunk>) {
        let texts: HashMap<&str, &str> = prepared
            .iter()
            .filter_map(|p| p.text.map(|t| (p.path.as_str(), t)))
            .collect();
        // The chunk each node is the body of (the one-walk identity of codegraph's chunker).
        let mut chunk_of: HashMap<&str, Vec<&Chunk>> = HashMap::new();
        for c in &chunks {
            if let Some(id) = c.node_id.as_deref() {
                chunk_of.entry(id).or_default().push(c);
            }
        }
        let method_targets: HashSet<&str> = graph
            .edges
            .iter()
            .filter(|e| e.relation == "method")
            .map(|e| e.target.as_str())
            .collect();

        let mut pending_parent: Vec<(usize, String)> = Vec::new();
        for gn in &graph.nodes {
            let synthetic = gn.node_id.starts_with("route:") || gn.node_id.starts_with("service:");
            let is_file = gn.node_id == gn.source_file;
            if is_file {
                continue; // file nodes exist already
            }
            let path = (!synthetic && self.file_langs.contains_key(&gn.source_file))
                .then(|| gn.source_file.clone());
            if path.is_none() && !synthetic {
                continue;
            }
            let cs = chunk_of.get(gn.node_id.as_str());
            let first = cs.and_then(|v| v.iter().min_by_key(|c| c.start_line));
            let mut kind = if gn.node_id.starts_with("route:") {
                "route".to_string()
            } else if gn.node_id.starts_with("service:") {
                "external_service".to_string()
            } else if let Some(c) = first {
                c.chunk_type.clone()
            } else if gn.label.ends_with("()") {
                "function".to_string()
            } else {
                "symbol".to_string()
            };
            if kind == "function" && method_targets.contains(gn.node_id.as_str()) {
                kind = "method".into();
            }
            let mut name = gn.label.strip_suffix("()").unwrap_or(&gn.label).to_string();
            let end_line = cs
                .and_then(|v| v.iter().map(|c| c.end_line).max())
                .map(|e| e + 1);
            let signature = first
                .map(|c| first_line(&c.content))
                .filter(|s| !s.is_empty());
            let mut label = gn.label.clone();
            if gn.label == "impl" {
                kind = "impl".into();
                // codegraph labels impl blocks just `impl`: read the type from the header
                if let Some(text) = texts.get(gn.source_file.as_str()) {
                    let header = header_at(text, gn.start_line as usize);
                    if let Some((own, child)) = qual::impl_segments(&header) {
                        name = child;
                        label = own;
                    }
                }
            }
            let row = NodeRow {
                cg_id: gn.node_id.clone(),
                path: path.clone(),
                qual: String::new(),
                kind,
                name,
                start_line: path.is_some().then_some(gn.start_line as i32),
                end_line: if path.is_some() { end_line } else { None },
                signature,
                fan_in: 0,
                fan_out: 0,
                rank: 0.0,
            };
            let idx = self.add_node(row, None, label, synthetic);
            if synthetic {
                self.nodes[idx].row.qual = gn.node_id.clone();
            }
            pending_parent.push((idx, gn.node_id.clone()));
        }
        // Containers and edges.
        for e in &graph.edges {
            let (Some(&a), Some(&b)) = (self.ids.get(&e.source), self.ids.get(&e.target)) else {
                continue;
            };
            let Some(rel) = Rel::parse(&e.relation) else {
                continue;
            };
            if a == b {
                continue;
            }
            if matches!(rel, Rel::Contains | Rel::Method) && self.nodes[b].parent.is_none() {
                self.nodes[b].parent = Some(a);
            }
            self.edges.push((a, b, rel));
        }
        // Chunks: lines are 0-based in codegraph.
        for c in chunks {
            let node = c
                .node_id
                .as_deref()
                .and_then(|id| self.ids.get(id))
                .copied();
            self.chunks.push(PendingChunk {
                path: c.file_path.clone(),
                node,
                chunk_type: c.chunk_type.clone(),
                symbol: c.symbol_name.clone(),
                heading: None,
                start: c.start_line + 1,
                end: c.end_line + 1,
                content: c.content.clone(),
                language: c.language.clone(),
            });
        }
    }

    fn add_markdown(&mut self, mds: Vec<MdFile>) {
        // Pass 1: nodes, containment and chunks.
        struct Sec {
            node: usize,
            anchor: String,
        }
        let mut secs: HashMap<String, Vec<Sec>> = HashMap::new();
        let mut taken: HashSet<String> = HashSet::new();
        let mut per_file_nodes: Vec<Vec<usize>> = Vec::new();
        for md in &mds {
            let file_node = self.ids[&md.path];
            let mut anchors: HashMap<String, usize> = HashMap::new();
            let mut nodes: Vec<usize> = Vec::new();
            let mut list: Vec<Sec> = Vec::new();
            for s in &md.sections {
                if s.path.is_empty() {
                    // the text before the first heading belongs to the file
                    self.push_section_chunks(md, s, Some(file_node), None);
                    nodes.push(file_node);
                    continue;
                }
                let slug = qual::slug(&s.path);
                let mut cg = format!("{}#{slug}", md.path);
                let mut n = 1;
                while !taken.insert(cg.clone()) {
                    n += 1;
                    cg = format!("{}#{slug}~{n}", md.path);
                }
                let heading = s.path.join(" > ");
                let row = NodeRow {
                    cg_id: cg.clone(),
                    path: Some(md.path.clone()),
                    qual: cg.clone(),
                    kind: "section".into(),
                    name: s.path.last().cloned().unwrap_or_default(),
                    start_line: Some(s.start_line),
                    end_line: Some(s.end_line),
                    signature: Some(first_line(&s.text)).filter(|x| !x.is_empty()),
                    fan_in: 0,
                    fan_out: 0,
                    rank: 0.0,
                };
                let parent = s.parent.map(|p| nodes[p]).unwrap_or(file_node);
                let node = self.add_node(row, Some(parent), heading.clone(), true);
                self.edges.push((parent, node, Rel::Contains));
                nodes.push(node);
                let anchor_base = qual::anchor(s.path.last().map(String::as_str).unwrap_or(""));
                let count = anchors.entry(anchor_base.clone()).or_default();
                let anchor = if *count == 0 {
                    anchor_base.clone()
                } else {
                    format!("{anchor_base}-{count}")
                };
                *count += 1;
                list.push(Sec { node, anchor });
                self.push_section_chunks(md, s, Some(node), Some(heading));
            }
            secs.insert(md.path.clone(), list);
            per_file_nodes.push(nodes);
        }
        self.assign_quals();
        // Pass 2: links and mentions.
        let mut index: mentions::Index<usize> = mentions::Index::new();
        for (i, n) in self.nodes.iter().enumerate() {
            match n.row.kind.as_str() {
                "file" | "doc" => index.add_file(&n.row.qual, i),
                "section" | "impl" | "route" | "external_service" => {}
                _ => index.add_symbol(&n.row.name, &n.row.qual, i),
            }
        }
        let all_files: HashSet<String> = self.file_langs.keys().cloned().collect();
        for (md, nodes) in mds.iter().zip(&per_file_nodes) {
            let file_node = self.ids[&md.path];
            for (si, s) in md.sections.iter().enumerate() {
                let src = nodes[si];
                for m in mentions::candidates(&s.text) {
                    if let Some(&dst) = index.resolve(&m)
                        && dst != src
                        && dst != file_node
                    {
                        self.edges.push((src, dst, Rel::Mentions));
                        self.mention_edges += 1;
                    }
                }
            }
            for l in &md.links {
                let si = md
                    .sections
                    .iter()
                    .rposition(|s| s.start_byte <= l.offset)
                    .unwrap_or(0);
                let src = nodes.get(si).copied().unwrap_or(file_node);
                let Some((target, frag)) = resolve_link(&md.path, &l.dest, &all_files) else {
                    continue;
                };
                let Some(&tfile) = self.ids.get(&target) else {
                    continue;
                };
                let mut dst = tfile;
                if let Some(f) = frag
                    && let Some(list) = secs.get(&target)
                    && let Some(s) = list.iter().find(|s| s.anchor == f)
                {
                    dst = s.node;
                }
                if dst != src {
                    self.edges.push((src, dst, Rel::LinksTo));
                    self.link_edges += 1;
                }
            }
        }
    }

    /// Quals of every node: path-based for code, fixed for files, synthetic nodes and doc sections.
    fn assign_quals(&mut self) {
        let items: Vec<qual::Item> = self
            .nodes
            .iter()
            .map(|n| {
                let path = n.row.path.clone().unwrap_or_default();
                let start_line = n.row.start_line.unwrap_or(0);
                if n.fixed || n.row.kind == "file" || n.row.kind == "doc" {
                    return qual::Item {
                        path,
                        start_line,
                        fixed: Some(n.row.qual.clone()),
                        ..Default::default()
                    };
                }
                if n.row.kind == "impl" && n.label.starts_with("impl ") {
                    return qual::Item {
                        parent: n.parent,
                        path,
                        start_line,
                        seg: n.label.clone(),
                        child_seg: Some(n.row.name.clone()),
                        fixed: None,
                    };
                }
                qual::Item {
                    parent: n.parent,
                    path,
                    start_line,
                    seg: n.row.name.clone(),
                    child_seg: None,
                    fixed: None,
                }
            })
            .collect();
        let quals = qual::assign(&items);
        for (n, q) in self.nodes.iter_mut().zip(quals) {
            n.row.qual = q;
        }
    }

    fn push_section_chunks(
        &mut self,
        md: &MdFile,
        s: &Section,
        node: Option<usize>,
        heading: Option<String>,
    ) {
        let mut cur = String::new();
        let mut cur_start = s.start_line;
        for (start, line) in (s.start_line..).zip(s.text.split_inclusive('\n')) {
            if !cur.is_empty() && cur.chars().count() + line.chars().count() > SECTION_WINDOW {
                self.push_md_chunk(
                    md,
                    node,
                    &heading,
                    cur_start,
                    start - 1,
                    std::mem::take(&mut cur),
                );
                cur_start = start;
            }
            cur.push_str(line);
        }
        if !cur.trim().is_empty() {
            let end = cur_start + cur.trim_end().lines().count() as i32 - 1;
            self.push_md_chunk(md, node, &heading, cur_start, end.max(cur_start), cur);
        }
    }

    fn push_md_chunk(
        &mut self,
        md: &MdFile,
        node: Option<usize>,
        heading: &Option<String>,
        start: i32,
        end: i32,
        content: String,
    ) {
        let content = content.trim_end().to_string();
        if content.trim().is_empty() {
            return;
        }
        self.chunks.push(PendingChunk {
            path: md.path.clone(),
            node,
            chunk_type: "section".into(),
            symbol: heading.clone(),
            heading: heading.clone(),
            start,
            end,
            content,
            language: "markdown".into(),
        });
    }

    fn finish(
        mut self,
        sha: &str,
        cg_stats: serde_json::Value,
        skipped: BTreeMap<&str, usize>,
    ) -> Snapshot {
        // Edges: unique, no dangling.
        let mut edges: Vec<(usize, usize, Rel)> = self.edges.clone();
        edges.sort_by(|a, b| (a.0, a.1, a.2.as_str()).cmp(&(b.0, b.1, b.2.as_str())));
        edges.dedup();

        // Fan-in/out over calls; PageRank over calls + mentions.
        let n = self.nodes.len();
        let mut fan_in = vec![0i32; n];
        let mut fan_out = vec![0i32; n];
        let mut out_adj: Vec<Vec<usize>> = vec![Vec::new(); n];
        for &(a, b, r) in &edges {
            match r {
                Rel::Calls => {
                    fan_out[a] += 1;
                    fan_in[b] += 1;
                    out_adj[a].push(b);
                }
                Rel::Mentions => out_adj[a].push(b),
                _ => {}
            }
        }
        let rank = pagerank(&out_adj);
        for (i, nd) in self.nodes.iter_mut().enumerate() {
            nd.row.fan_in = fan_in[i];
            nd.row.fan_out = fan_out[i];
            nd.row.rank = rank[i];
        }

        // Chunks with graph-aware embedding inputs.
        let ctx = GraphCtx::new(&self.nodes, &edges);
        let mut chunk_rows: Vec<ChunkRow> = Vec::with_capacity(self.chunks.len());
        let mut pending = std::mem::take(&mut self.chunks);
        pending.sort_by(|a, b| {
            (&a.path, a.start, a.end, &a.symbol).cmp(&(&b.path, b.start, b.end, &b.symbol))
        });
        for c in pending {
            let embed_input = ctx.embed_input(&c, &self.nodes, self.o.embed_max_chars);
            let symbol = c
                .symbol
                .as_deref()
                .map(|s| s.strip_suffix("()").unwrap_or(s).to_string());
            let terms = terms(&c.path, symbol.as_deref(), c.heading.as_deref());
            chunk_rows.push(ChunkRow {
                path: c.path,
                node: c.node.map(|i| self.nodes[i].row.cg_id.clone()),
                chunk_type: c.chunk_type,
                symbol,
                heading: c.heading,
                start_line: c.start,
                end_line: c.end,
                content: c.content,
                terms,
                embed_sha: embed_sha(&self.o.model_name, &embed_input),
                embed_input,
            });
        }

        let mut node_rows: Vec<NodeRow> = self.nodes.into_iter().map(|n| n.row).collect();
        node_rows.sort_by(|a, b| {
            (&a.path, a.start_line, &a.cg_id).cmp(&(&b.path, b.start_line, &b.cg_id))
        });
        let mut files = std::mem::take(&mut self.files);
        files.sort_by(|a, b| a.path.cmp(&b.path));

        let edge_rows = edges_to_rows(&edges, &ctx.cg_ids);
        let modules = crate::digest::modules(&files, &node_rows, &edge_rows);
        let mut langs: BTreeMap<&str, usize> = BTreeMap::new();
        for f in &files {
            *langs.entry(f.language.as_str()).or_default() += 1;
        }
        let count_rel = |r: Rel| edge_rows.iter().filter(|e| e.rel == r).count();
        let stats = json!({
            "files": files.len(),
            "nodes": node_rows.len(),
            "edges": edge_rows.len(),
            "chunks": chunk_rows.len(),
            "modules": modules.len(),
            "languages": langs,
            "calls": count_rel(Rel::Calls),
            "links_to": count_rel(Rel::LinksTo),
            "mentions": count_rel(Rel::Mentions),
            "skipped": skipped,
            "codegraph": cg_stats,
        });
        Snapshot {
            sha: sha.to_string(),
            files,
            nodes: node_rows,
            edges: edge_rows,
            chunks: chunk_rows,
            modules,
            stats,
        }
    }
}

fn edges_to_rows(edges: &[(usize, usize, Rel)], cg_ids: &[String]) -> Vec<EdgeRow> {
    let mut rows: Vec<EdgeRow> = edges
        .iter()
        .map(|&(a, b, rel)| EdgeRow {
            src: cg_ids[a].clone(),
            dst: cg_ids[b].clone(),
            rel,
        })
        .collect();
    rows.sort_by(|a, b| (&a.src, &a.dst, a.rel.as_str()).cmp(&(&b.src, &b.dst, b.rel.as_str())));
    rows
}

/// PageRank, 20 iterations, damping 0.85, scaled so the top node is 1.
fn pagerank(out: &[Vec<usize>]) -> Vec<f32> {
    let n = out.len();
    if n == 0 {
        return Vec::new();
    }
    let d = 0.85f64;
    let mut r = vec![1.0 / n as f64; n];
    for _ in 0..20 {
        let mut next = vec![(1.0 - d) / n as f64; n];
        let mut dangling = 0.0;
        for (i, targets) in out.iter().enumerate() {
            if targets.is_empty() {
                dangling += r[i];
            } else {
                let share = d * r[i] / targets.len() as f64;
                for &t in targets {
                    next[t] += share;
                }
            }
        }
        let spread = d * dangling / n as f64;
        for x in &mut next {
            *x += spread;
        }
        r = next;
    }
    let max = r.iter().cloned().fold(0.0, f64::max).max(f64::MIN_POSITIVE);
    r.iter().map(|x| (x / max) as f32).collect()
}

/// Source text of a definition's header: from its 1-based line to the first `{` or `;` (at most 6 lines).
fn header_at(text: &str, line: usize) -> String {
    let mut out = String::new();
    for l in text.lines().skip(line.saturating_sub(1)).take(6) {
        out.push_str(l);
        out.push(' ');
        if l.contains('{') || l.trim_end().ends_with(';') {
            break;
        }
    }
    out
}

/// Words searched by name: path words, the symbol split on case and `_`, the heading.
fn terms(path: &str, symbol: Option<&str>, heading: Option<&str>) -> String {
    let mut seen = HashSet::new();
    let mut out: Vec<String> = Vec::new();
    let mut add = |w: String| {
        if w.len() > 1 && seen.insert(w.clone()) {
            out.push(w);
        }
    };
    for part in path.split(|c: char| !c.is_alphanumeric()) {
        for w in qual::split_ident(part) {
            add(w);
        }
    }
    for s in [symbol, heading].into_iter().flatten() {
        for w in qual::split_ident(s) {
            add(w);
        }
    }
    if let Some(s) = symbol {
        add(s.to_lowercase());
    }
    out.join(" ")
}

/// Graph facts for the `embed_input` header of codegraph chunks (same layout as codegraph's own embedding prep).
struct GraphCtx {
    cg_ids: Vec<String>,
    callees: HashMap<usize, Vec<usize>>,
    callers: HashMap<usize, Vec<usize>>,
    container: HashMap<usize, usize>,
}

impl GraphCtx {
    fn new(nodes: &[N], edges: &[(usize, usize, Rel)]) -> Self {
        let mut c = GraphCtx {
            cg_ids: nodes.iter().map(|n| n.row.cg_id.clone()).collect(),
            callees: HashMap::new(),
            callers: HashMap::new(),
            container: HashMap::new(),
        };
        for &(a, b, r) in edges {
            match r {
                Rel::Calls => {
                    c.callees.entry(a).or_default().push(b);
                    c.callers.entry(b).or_default().push(a);
                }
                Rel::Contains | Rel::Method
                    if nodes[a].row.kind != "file" && nodes[a].row.kind != "doc" =>
                {
                    c.container.insert(b, a);
                }
                _ => {}
            }
        }
        c
    }

    fn refs(&self, ids: Option<&Vec<usize>>, nodes: &[N]) -> Option<String> {
        let ids = ids?;
        let mut v: Vec<String> = ids
            .iter()
            .map(|&i| {
                format!(
                    "{} [{}]",
                    nodes[i].label_for_context(),
                    nodes[i].row.path.as_deref().unwrap_or("")
                )
            })
            .collect();
        v.sort();
        v.dedup();
        let total = v.len();
        if total > CONTEXT_REFS {
            Some(format!(
                "{} (+{} more)",
                v[..CONTEXT_REFS].join(", "),
                total - CONTEXT_REFS
            ))
        } else {
            Some(v.join(", "))
        }
    }

    fn embed_input(&self, c: &PendingChunk, nodes: &[N], max: usize) -> String {
        let mut h = String::new();
        let _ = writeln!(h, "// file: {}", c.path);
        let _ = writeln!(h, "// language: {}", c.language);
        match (&c.symbol, c.chunk_type.as_str()) {
            (Some(s), t) => {
                let _ = writeln!(h, "// {t}: {s}");
            }
            (None, t) => {
                let _ = writeln!(h, "// {t}");
            }
        }
        if let Some(i) = c.node {
            if let Some(&p) = self.container.get(&i) {
                let _ = writeln!(h, "// within: {}", nodes[p].label);
            }
            if let Some(r) = self.refs(self.callees.get(&i), nodes) {
                let _ = writeln!(h, "// calls: {r}");
            }
            if let Some(r) = self.refs(self.callers.get(&i), nodes) {
                let _ = writeln!(h, "// called by: {r}");
            }
        }
        h.push('\n');
        let hc = h.chars().count();
        if hc >= max {
            return h.chars().take(max).collect();
        }
        h.extend(c.content.chars().take(max - hc));
        h
    }
}

impl N {
    fn label_for_context(&self) -> &str {
        &self.label
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Markdown

struct Section {
    /// Heading path; empty for the text before the first heading.
    path: Vec<String>,
    /// Index of the parent section in the same file.
    parent: Option<usize>,
    start_byte: usize,
    start_line: i32,
    end_line: i32,
    text: String,
}

struct Link {
    offset: usize,
    dest: String,
}

struct MdFile {
    path: String,
    sections: Vec<Section>,
    links: Vec<Link>,
}

fn parse_markdown(path: &str, text: &str) -> MdFile {
    struct H {
        level: HeadingLevel,
        start: usize,
        text: String,
    }
    let mut headings: Vec<H> = Vec::new();
    let mut links: Vec<Link> = Vec::new();
    let mut in_heading = false;
    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    for (ev, range) in Parser::new_ext(text, opts).into_offset_iter() {
        match ev {
            Event::Start(Tag::Heading { level, .. }) => {
                in_heading = true;
                headings.push(H {
                    level,
                    start: range.start,
                    text: String::new(),
                });
            }
            Event::End(TagEnd::Heading(_)) => in_heading = false,
            Event::Text(t) | Event::Code(t) if in_heading => {
                if let Some(h) = headings.last_mut() {
                    h.text.push_str(&t);
                }
            }
            Event::Start(Tag::Link { dest_url, .. }) => links.push(Link {
                offset: range.start,
                dest: dest_url.to_string(),
            }),
            _ => {}
        }
    }
    let mut line_starts: Vec<usize> = vec![0];
    line_starts.extend(text.match_indices('\n').map(|(i, _)| i + 1));
    let line_of = |byte: usize| -> i32 { line_starts.partition_point(|&s| s <= byte) as i32 };

    let mut sections: Vec<Section> = Vec::new();
    let first = headings.first().map_or(text.len(), |h| h.start);
    if !text[..first].trim().is_empty() {
        let body = text[..first].trim_end();
        sections.push(Section {
            path: Vec::new(),
            parent: None,
            start_byte: 0,
            start_line: 1,
            end_line: line_of(body.len().saturating_sub(1)),
            text: body.to_string(),
        });
    }
    // (level, section index, text)
    let mut stack: Vec<(HeadingLevel, usize, String)> = Vec::new();
    for (i, h) in headings.iter().enumerate() {
        let end = headings.get(i + 1).map_or(text.len(), |n| n.start);
        let body = text[h.start..end].trim_end();
        while stack.last().is_some_and(|(l, _, _)| *l >= h.level) {
            stack.pop();
        }
        let parent = stack.last().map(|(_, s, _)| *s);
        let mut path: Vec<String> = stack.iter().map(|(_, _, t)| t.clone()).collect();
        let title = h.text.trim().to_string();
        path.push(if title.is_empty() {
            "section".to_string()
        } else {
            title.clone()
        });
        let idx = sections.len();
        sections.push(Section {
            path,
            parent,
            start_byte: h.start,
            start_line: line_of(h.start),
            end_line: line_of((h.start + body.len()).saturating_sub(1).max(h.start)),
            text: body.to_string(),
        });
        stack.push((
            h.level,
            idx,
            if title.is_empty() {
                "section".into()
            } else {
                title
            },
        ));
    }
    // `parent` indexes sections; rebase to the node list used by the builder (same indexing: one node per section,
    // the preamble's slot holds the file node).
    MdFile {
        path: path.to_string(),
        sections,
        links,
    }
}

/// A relative link to a file of the repository: `(path, fragment)`. Web links, mail links and absolute URLs are not
/// links to the repository.
fn resolve_link(
    from: &str,
    dest: &str,
    files: &HashSet<String>,
) -> Option<(String, Option<String>)> {
    let d = dest.trim();
    if d.is_empty() || d.starts_with("//") {
        return None;
    }
    if let Some((scheme, _)) = d.split_once(':')
        && !scheme.is_empty()
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))
        && scheme
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
    {
        return None;
    }
    let (p, frag) = match d.split_once('#') {
        Some((p, f)) => (p, Some(percent_decode(f).to_lowercase())),
        None => (d, None),
    };
    let p = percent_decode(p.split('?').next().unwrap_or(p));
    if p.is_empty() {
        return Some((from.to_string(), frag));
    }
    let joined = if let Some(abs) = p.strip_prefix('/') {
        abs.to_string()
    } else {
        let dir = from.rsplit_once('/').map_or("", |(d, _)| d);
        if dir.is_empty() {
            p.clone()
        } else {
            format!("{dir}/{p}")
        }
    };
    let mut parts: Vec<&str> = Vec::new();
    for c in joined.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            c => parts.push(c),
        }
    }
    let target = parts.join("/");
    if files.contains(&target) {
        return Some((target, frag));
    }
    for readme in ["README.md", "readme.md", "index.md"] {
        let t = if target.is_empty() {
            readme.to_string()
        } else {
            format!("{target}/{readme}")
        };
        if files.contains(&t) {
            return Some((t, frag));
        }
    }
    None
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Some(v) = std::str::from_utf8(&b[i + 1..i + 3])
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}
