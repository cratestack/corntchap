//! Module digests: the deterministic part of `explain_code`, one row per directory (and the root, path `""`).
//!
//! A module is a directory with everything below it. `deps`/`used_by` list the directories (the leaf directory of the
//! file) the module calls into and is called from, outside itself.
use crate::model::{EdgeRow, FileRow, ModuleRow, NodeRow, Rel};
use crate::store::sha256;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};

const TOP: usize = 15;
const ENTRY: usize = 15;
const DEPS: usize = 15;
const DOCS: usize = 20;

fn is_symbol(kind: &str) -> bool {
    !matches!(kind, "file" | "doc" | "section")
}

fn dir_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(d, _)| d)
}

/// `a/b/c` -> `["", "a", "a/b", "a/b/c"]`; `""` -> `[""]`.
fn with_ancestors(dir: &str) -> Vec<&str> {
    let mut v = vec![""];
    for (i, c) in dir.char_indices() {
        if c == '/' {
            v.push(&dir[..i]);
        }
    }
    if !dir.is_empty() {
        v.push(dir);
    }
    v
}

fn under(dir: &str, module: &str) -> bool {
    module.is_empty()
        || dir == module
        || (dir.len() > module.len()
            && dir.starts_with(module)
            && dir.as_bytes()[module.len()] == b'/')
}

#[derive(Default)]
struct Acc {
    files: i32,
    symbols: i32,
    lines: i32,
    langs: BTreeMap<String, i32>,
    top: Vec<usize>,
    mains: Vec<usize>,
    /// node index -> callers from outside the module
    ext_callers: HashMap<usize, i32>,
    deps: BTreeMap<String, i32>,
    used_by: BTreeMap<String, i32>,
    docs: BTreeSet<(u8, String, String)>,
}

/// The digest of every directory of the snapshot, ordered by path.
pub fn modules(files: &[FileRow], nodes: &[NodeRow], edges: &[EdgeRow]) -> Vec<ModuleRow> {
    let by_id: HashMap<&str, usize> = nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.cg_id.as_str(), i))
        .collect();
    // Where a node lives: its file, else (route:/service: nodes) the file of a neighbour.
    let mut place: Vec<Option<&str>> = nodes.iter().map(|n| n.path.as_deref()).collect();
    for e in edges {
        if let (Some(&a), Some(&b)) = (by_id.get(e.src.as_str()), by_id.get(e.dst.as_str())) {
            if place[a].is_none() && place[b].is_some() {
                place[a] = place[b];
            }
            if place[b].is_none() && nodes[a].path.is_some() {
                place[b] = nodes[a].path.as_deref();
            }
        }
    }

    let mut acc: BTreeMap<String, Acc> = BTreeMap::new();
    for f in files {
        for d in with_ancestors(dir_of(&f.path)) {
            let a = acc.entry(d.to_string()).or_default();
            a.files += 1;
            a.lines += f.lines;
            *a.langs.entry(f.language.clone()).or_default() += 1;
        }
    }
    for (i, n) in nodes.iter().enumerate() {
        let Some(p) = place[i] else { continue };
        if !is_symbol(&n.kind) {
            continue;
        }
        for d in with_ancestors(dir_of(p)) {
            let a = acc.entry(d.to_string()).or_default();
            a.symbols += 1;
            a.top.push(i);
            if (n.name == "main" && matches!(n.kind.as_str(), "function" | "method"))
                || n.kind == "route"
            {
                a.mains.push(i);
            }
        }
    }
    for e in edges {
        let (Some(&a), Some(&b)) = (by_id.get(e.src.as_str()), by_id.get(e.dst.as_str())) else {
            continue;
        };
        let (Some(pa), Some(pb)) = (place[a], place[b]) else {
            continue;
        };
        let (da, db) = (dir_of(pa), dir_of(pb));
        match e.rel {
            Rel::Calls => {
                for d in with_ancestors(da) {
                    if !under(db, d) {
                        *acc.entry(d.to_string())
                            .or_default()
                            .deps
                            .entry(db.to_string())
                            .or_default() += 1;
                    }
                }
                for d in with_ancestors(db) {
                    if !under(da, d) {
                        let x = acc.entry(d.to_string()).or_default();
                        *x.used_by.entry(da.to_string()).or_default() += 1;
                        *x.ext_callers.entry(b).or_default() += 1;
                    }
                }
            }
            Rel::Mentions if nodes[a].kind == "section" => {
                // a doc section about code of the module
                for d in with_ancestors(db) {
                    acc.entry(d.to_string()).or_default().docs.insert((
                        1,
                        nodes[a].qual.clone(),
                        nodes[a].name.clone(),
                    ));
                }
            }
            _ => {}
        }
    }
    // README files and their top-level sections belong to their own directory (and so to its ancestors' view only there).
    for n in nodes {
        let Some(p) = n.path.as_deref() else { continue };
        let file = p.rsplit('/').next().unwrap_or(p);
        if !file.to_ascii_lowercase().starts_with("readme") {
            continue;
        }
        let top_level =
            n.kind == "section" && !n.qual.split_once('#').is_some_and(|(_, s)| s.contains('/'));
        if n.kind == "doc" || top_level {
            let heading = if n.kind == "doc" {
                String::new()
            } else {
                n.name.clone()
            };
            acc.entry(dir_of(p).to_string())
                .or_default()
                .docs
                .insert((0, n.qual.clone(), heading));
        }
    }

    acc.into_iter()
        .map(|(path, mut a)| {
            let rank_order = |x: &usize, y: &usize| {
                nodes[*y].rank.total_cmp(&nodes[*x].rank).then_with(|| nodes[*x].qual.cmp(&nodes[*y].qual))
            };
            a.top.sort_by(rank_order);
            let top: Vec<Value> = a
                .top
                .iter()
                .take(TOP)
                .map(|&i| json!({"qual": nodes[i].qual, "kind": nodes[i].kind, "fan_in": nodes[i].fan_in}))
                .collect();

            let mut entry: Vec<Value> = Vec::new();
            a.mains.sort_by(rank_order);
            for &i in a.mains.iter().take(ENTRY) {
                let why = if nodes[i].kind == "route" { "route" } else { "main" };
                entry.push(json!({"qual": nodes[i].qual, "kind": nodes[i].kind, "why": why}));
            }
            let mut called: Vec<(usize, i32)> = a.ext_callers.iter().map(|(i, c)| (*i, *c)).collect();
            called.sort_by(|x, y| y.1.cmp(&x.1).then_with(|| nodes[x.0].qual.cmp(&nodes[y.0].qual)));
            for (i, c) in called {
                if entry.len() >= ENTRY {
                    break;
                }
                if is_symbol(&nodes[i].kind) && !a.mains.contains(&i) {
                    entry.push(json!({"qual": nodes[i].qual, "kind": nodes[i].kind, "why": "called_from_outside", "callers": c}));
                }
            }

            let ranked = |m: &BTreeMap<String, i32>| -> Vec<Value> {
                let mut v: Vec<(&String, &i32)> = m.iter().collect();
                v.sort_by(|x, y| y.1.cmp(x.1).then_with(|| x.0.cmp(y.0)));
                v.into_iter().take(DEPS).map(|(p, c)| json!({"path": p, "calls": c})).collect()
            };
            let docs: Vec<Value> =
                a.docs.iter().take(DOCS).map(|(_, q, h)| json!({"qual": q, "heading": if h.is_empty() { Value::Null } else { json!(h) }})).collect();
            let langs = json!(a.langs);
            let (deps, used_by) = (Value::Array(ranked(&a.deps)), Value::Array(ranked(&a.used_by)));
            let (top, entry, docs) = (Value::Array(top), Value::Array(entry), Value::Array(docs));
            let digest_sha = sha256(&serde_json::to_vec(&json!([a.files, a.symbols, a.lines, langs, top, entry, deps, used_by, docs])).unwrap_or_default());
            ModuleRow { path, files: a.files, symbols: a.symbols, lines: a.lines, langs, top, entry, deps, used_by, docs, digest_sha }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ancestors() {
        assert_eq!(with_ancestors("a/b"), ["", "a", "a/b"]);
        assert_eq!(with_ancestors(""), [""]);
        assert!(under("a/b", "a") && under("a", "a") && under("x", "") && !under("ab", "a"));
    }
}
