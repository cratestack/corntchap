//! Mentions of code in prose: candidates found in markdown (docs, memories) and resolved to defined symbols by
//! unique name. An ambiguous name makes no link.
use anyhow::Result;
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use sqlx::PgPool;
use std::collections::HashMap;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MentionKind {
    /// `Square::area`, `area()`, `Shape` (a name, optionally qualified).
    Identifier,
    /// `src/shape.rs`, `shape.rs`.
    Path,
    /// `PAY-12`.
    Task,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Mention {
    pub kind: MentionKind,
    /// Normalised: no backticks, no call parentheses, `./` removed.
    pub text: String,
}

/// A mention that resolved to code of one repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeRef {
    pub alias: String,
    pub repo: Uuid,
    pub path: String,
    /// `None` for a file mention.
    pub qual: Option<String>,
    pub mention: Mention,
}

const EXTENSIONS: &[&str] = &[
    "rs", "ts", "tsx", "js", "jsx", "mjs", "py", "java", "kt", "scala", "dart", "swift", "go", "c",
    "h", "cpp", "hpp", "cc", "md", "txt", "toml", "yaml", "yml", "json", "sql", "sh", "gradle",
    "cstack", "html", "css", "lock", "xml", "proto",
];

/// Backticked identifiers and paths, plus path-like words and task references in the plain text. Fenced and indented
/// code blocks are skipped. First appearance order, no duplicates.
pub fn candidates(markdown: &str) -> Vec<Mention> {
    let mut out: Vec<Mention> = Vec::new();
    let mut push = |m: Mention| {
        if !out.contains(&m) {
            out.push(m);
        }
    };
    let mut in_code_block = false;
    for ev in Parser::new_ext(
        markdown,
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH,
    ) {
        match ev {
            Event::Start(Tag::CodeBlock(_)) => in_code_block = true,
            Event::End(TagEnd::CodeBlock) => in_code_block = false,
            _ if in_code_block => {}
            Event::Code(c) => {
                if let Some(m) = classify(&c) {
                    push(m);
                }
            }
            Event::Text(t) => {
                for w in t.split_whitespace() {
                    let w = w.trim_matches(|c: char| ".,;:!?()[]{}\"'".contains(c));
                    match classify(w) {
                        Some(m) if m.kind == MentionKind::Task => push(m),
                        Some(m) if m.kind == MentionKind::Path && w.contains('/') => push(m),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn classify(raw: &str) -> Option<Mention> {
    let t = raw.trim();
    if t.is_empty() || t.len() > 200 {
        return None;
    }
    if is_task_ref(t) {
        return Some(Mention {
            kind: MentionKind::Task,
            text: t.to_string(),
        });
    }
    if is_path(t) {
        let t = t.trim_start_matches("./").trim_end_matches('/');
        return (!t.is_empty()).then(|| Mention {
            kind: MentionKind::Path,
            text: t.to_string(),
        });
    }
    let id = strip_call(t);
    is_identifier(&id).then_some(Mention {
        kind: MentionKind::Identifier,
        text: id,
    })
}

fn is_task_ref(t: &str) -> bool {
    match t.split_once('-') {
        Some((p, n)) => {
            (2..=10).contains(&p.len())
                && p.starts_with(|c: char| c.is_ascii_uppercase())
                && p.chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
                && !n.is_empty()
                && n.chars().all(|c| c.is_ascii_digit())
        }
        None => false,
    }
}

fn is_path(t: &str) -> bool {
    if t.contains(char::is_whitespace) || t.contains("://") || t.starts_with('-') {
        return false;
    }
    let ok = |c: char| c.is_alphanumeric() || "_-./@".contains(c);
    if !t.chars().all(ok) {
        return false;
    }
    let ext = t.rsplit_once('.').map(|(_, e)| e);
    let has_ext = ext.is_some_and(|e| EXTENSIONS.contains(&e));
    // `a/b` without an extension is a directory only when it has a slash; `x.rs` needs a known extension.
    has_ext || (t.contains('/') && !t.starts_with('/') && !t.contains(".."))
}

/// `area()`, `Square::area(&self)` -> `area`, `Square::area`.
fn strip_call(t: &str) -> String {
    let t = match t.find('(') {
        Some(i) if t.ends_with(')') => &t[..i],
        _ => t,
    };
    t.trim_end_matches('!')
        .trim_start_matches("self.")
        .trim_start_matches("Self::")
        .to_string()
}

fn is_identifier(t: &str) -> bool {
    if t.len() < 2 {
        return false;
    }
    let segs = segments(t);
    !segs.is_empty()
        && t.chars()
            .all(|c| c.is_alphanumeric() || "_$:.#".contains(c))
        && segs
            .iter()
            .all(|s| !s.is_empty() && !s.starts_with(|c: char| c.is_ascii_digit()))
}

/// `A::b`, `A.b` and `A#b` all name the segments `[A, b]`.
fn segments(t: &str) -> Vec<&str> {
    t.split(['.', '#', ':']).filter(|s| !s.is_empty()).collect()
}

/// A lookup of the definitions mentions can resolve to, with a payload `T` per definition.
pub struct Index<T> {
    by_name: HashMap<String, Vec<(Vec<String>, T)>>,
    files: Vec<(String, T)>,
}

impl<T> Default for Index<T> {
    fn default() -> Self {
        Index {
            by_name: HashMap::new(),
            files: Vec::new(),
        }
    }
}

impl<T> Index<T> {
    pub fn new() -> Self {
        Self::default()
    }

    /// `qual` is the symbol's qualified name; its segments are matched from the end.
    pub fn add_symbol(&mut self, name: &str, qual: &str, t: T) {
        let segs = qual_segments(qual);
        self.by_name
            .entry(name.to_string())
            .or_default()
            .push((segs, t));
    }

    pub fn add_file(&mut self, path: &str, t: T) {
        self.files.push((path.to_string(), t));
    }

    /// The one definition a mention names, or `None` (unknown or ambiguous). Tasks never resolve here.
    pub fn resolve(&self, m: &Mention) -> Option<&T> {
        match m.kind {
            MentionKind::Task => None,
            MentionKind::Identifier => {
                let segs = segments(&m.text);
                let name = segs.last()?;
                let hits: Vec<&(Vec<String>, T)> = self
                    .by_name
                    .get(*name)?
                    .iter()
                    .filter(|(q, _)| {
                        // the written qualifier must be the tail of the qual's own segments
                        q.len() >= segs.len()
                            && q[q.len() - segs.len()..]
                                .iter()
                                .zip(&segs)
                                .all(|(a, b)| a == b)
                    })
                    .collect();
                if hits.len() == 1 {
                    Some(&hits[0].1)
                } else {
                    None
                }
            }
            MentionKind::Path => {
                let exact: Vec<&T> = self
                    .files
                    .iter()
                    .filter(|(p, _)| *p == m.text)
                    .map(|(_, t)| t)
                    .collect();
                if exact.len() == 1 {
                    return Some(exact[0]);
                }
                if !exact.is_empty() {
                    return None;
                }
                let suffix = format!("/{}", m.text);
                let hits: Vec<&T> = self
                    .files
                    .iter()
                    .filter(|(p, _)| p.ends_with(&suffix))
                    .map(|(_, t)| t)
                    .collect();
                if hits.len() == 1 { Some(hits[0]) } else { None }
            }
        }
    }
}

/// Segments of a qual after the file path: `src/a.rs::<Sq as Shape>::area` -> `[Sq, area]`.
fn qual_segments(qual: &str) -> Vec<String> {
    let rest = qual.split_once("::").map(|(_, r)| r).unwrap_or(qual);
    rest.split("::")
        .map(|s| {
            let s = s.split('~').next().unwrap_or(s);
            match s.strip_prefix('<').and_then(|s| s.strip_suffix('>')) {
                Some(inner) => inner.split(" as ").next().unwrap_or(inner).to_string(),
                None => s.to_string(),
            }
        })
        .collect()
}

/// Resolves mentions against the indexed repositories `repos` (alias, `kg_repos.id`). A name that matches more than
/// one definition across them makes no link.
pub async fn resolve_mentions(
    db: &PgPool,
    repos: &[(String, Uuid)],
    m: &[Mention],
) -> Result<Vec<CodeRef>> {
    if repos.is_empty() || m.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<Uuid> = repos.iter().map(|r| r.1).collect();
    let alias = |id: Uuid| {
        repos
            .iter()
            .find(|r| r.1 == id)
            .map(|r| r.0.clone())
            .unwrap_or_default()
    };

    let names: Vec<String> = m
        .iter()
        .filter(|x| x.kind == MentionKind::Identifier)
        .filter_map(|x| segments(&x.text).last().map(|s| s.to_string()))
        .collect();
    let paths: Vec<String> = m
        .iter()
        .filter(|x| x.kind == MentionKind::Path)
        .map(|x| x.text.clone())
        .collect();

    let mut index: Index<(Uuid, String, Option<String>)> = Index::new();
    if !names.is_empty() {
        let rows: Vec<(Uuid, String, String, String, Option<String>)> = sqlx::query_as(
            "select n.repo_id, n.name, n.qual, n.kind, f.path
               from kg_nodes n left join kg_files f on f.id = n.file_id
              where n.repo_id = any($1) and n.name = any($2)
                and n.kind not in ('file', 'doc', 'section', 'impl', 'route', 'external_service')
              order by n.repo_id, n.qual",
        )
        .bind(&ids)
        .bind(&names)
        .fetch_all(db)
        .await?;
        for (repo, name, qual, _kind, path) in rows {
            index.add_symbol(
                &name,
                &qual.clone(),
                (repo, path.unwrap_or_default(), Some(qual)),
            );
        }
    }
    if !paths.is_empty() {
        let rows: Vec<(Uuid, String)> = sqlx::query_as(
            "select f.repo_id, f.path from kg_files f
              where f.repo_id = any($1)
                and exists (select 1 from unnest($2::text[]) t
                             where f.path = t or right(f.path, length(t) + 1) = '/' || t)
              order by f.repo_id, f.path",
        )
        .bind(&ids)
        .bind(&paths)
        .fetch_all(db)
        .await?;
        for (repo, path) in rows {
            index.add_file(&path.clone(), (repo, path, None));
        }
    }
    let mut out = Vec::new();
    for x in m {
        if let Some((repo, path, qual)) = index.resolve(x) {
            out.push(CodeRef {
                alias: alias(*repo),
                repo: *repo,
                path: path.clone(),
                qual: qual.clone(),
                mention: x.clone(),
            });
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(md: &str) -> Vec<(MentionKind, String)> {
        candidates(md)
            .into_iter()
            .map(|m| (m.kind, m.text))
            .collect()
    }

    #[test]
    fn finds_backticked_identifiers_paths_and_tasks() {
        let md = "Call `Square::area()` or `area` in `src/shape.rs`; see PAY-12 and docs/guide.md.\n\n```rust\nlet x = `ignored`; Hidden::thing();\n```\n\nAlso `two words` and `1abc`.";
        let got = kinds(md);
        assert_eq!(
            got,
            vec![
                (MentionKind::Identifier, "Square::area".into()),
                (MentionKind::Identifier, "area".into()),
                (MentionKind::Path, "src/shape.rs".into()),
                (MentionKind::Task, "PAY-12".into()),
                (MentionKind::Path, "docs/guide.md".into()),
            ]
        );
    }

    #[test]
    fn resolves_by_unique_name_and_qualifier() {
        let mut i: Index<u32> = Index::new();
        i.add_symbol("area", "a.rs::Square::area", 1);
        i.add_symbol("area", "a.rs::<Circle as Shape>::area", 2);
        i.add_symbol("Square", "a.rs::Square", 3);
        i.add_file("src/a.rs", 10);
        i.add_file("lib/a.rs", 11);
        i.add_file("lib/b.rs", 12);
        let id = |t: &str| Mention {
            kind: MentionKind::Identifier,
            text: t.into(),
        };
        let path = |t: &str| Mention {
            kind: MentionKind::Path,
            text: t.into(),
        };
        assert_eq!(i.resolve(&id("area")), None, "ambiguous");
        assert_eq!(i.resolve(&id("Square::area")), Some(&1));
        assert_eq!(i.resolve(&id("Circle::area")), Some(&2));
        assert_eq!(i.resolve(&id("Square")), Some(&3));
        assert_eq!(i.resolve(&id("missing")), None);
        assert_eq!(i.resolve(&path("a.rs")), None, "two files end with a.rs");
        assert_eq!(i.resolve(&path("src/a.rs")), Some(&10));
        assert_eq!(i.resolve(&path("b.rs")), Some(&12));
    }
}
