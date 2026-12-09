// crates/kg/src/model.rs: the contract between extract, store and query.
pub type Sha = [u8; 32];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Rel {
    Contains,
    Method,
    Calls,
    LinksTo,
    Mentions,
    Imports,
    References,
} // as_str(): db text

#[derive(Clone, Debug)]
pub struct FileRow {
    pub path: String,
    pub language: String,
    pub kind: &'static str,
    pub content_sha: Sha,
    pub bytes: i32,
    pub lines: i32,
}
#[derive(Clone, Debug)]
pub struct NodeRow {
    pub cg_id: String,
    pub path: Option<String>,
    pub qual: String,
    pub kind: String,
    pub name: String,
    pub start_line: Option<i32>,
    pub end_line: Option<i32>,
    pub signature: Option<String>,
    pub fan_in: i32,
    pub fan_out: i32,
    pub rank: f32,
}
#[derive(Clone, Debug)]
pub struct EdgeRow {
    pub src: String,
    pub dst: String,
    pub rel: Rel,
} // cg ids
#[derive(Clone, Debug)]
pub struct ChunkRow {
    pub path: String,
    pub node: Option<String>,
    pub chunk_type: String,
    pub symbol: Option<String>,
    pub heading: Option<String>,
    pub start_line: i32,
    pub end_line: i32,
    pub content: String,
    pub terms: String,
    pub embed_input: String,
    pub embed_sha: Sha,
}
#[derive(Clone, Debug)]
pub struct ModuleRow {
    pub path: String,
    pub files: i32,
    pub symbols: i32,
    pub lines: i32,
    pub langs: serde_json::Value,
    pub top: serde_json::Value,
    pub entry: serde_json::Value,
    pub deps: serde_json::Value,
    pub used_by: serde_json::Value,
    pub docs: serde_json::Value,
    pub digest_sha: Sha,
}
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub sha: String,
    pub files: Vec<FileRow>,
    pub nodes: Vec<NodeRow>,
    pub edges: Vec<EdgeRow>,
    pub chunks: Vec<ChunkRow>,
    pub modules: Vec<ModuleRow>,
    pub stats: serde_json::Value,
}
#[derive(Clone, Debug)]
pub struct Model {
    pub id: i16,
    pub name: String,
    pub dims: i32,
}

impl Rel {
    pub const ALL: [Rel; 7] = [
        Rel::Contains,
        Rel::Method,
        Rel::Calls,
        Rel::LinksTo,
        Rel::Mentions,
        Rel::Imports,
        Rel::References,
    ];

    /// The text stored in `kg_edges.rel`.
    pub fn as_str(self) -> &'static str {
        match self {
            Rel::Contains => "contains",
            Rel::Method => "method",
            Rel::Calls => "calls",
            Rel::LinksTo => "links_to",
            Rel::Mentions => "mentions",
            Rel::Imports => "imports",
            Rel::References => "references",
        }
    }

    pub fn parse(s: &str) -> Option<Rel> {
        Rel::ALL.into_iter().find(|r| r.as_str() == s)
    }
}
