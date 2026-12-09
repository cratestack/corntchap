//! Qualified names: stable across commits (no line numbers), unique per repository.
//!
//! Code: `path::Outer::name`, Rust impl blocks contribute their type (`Square`, or `<Square as Shape>` for a trait
//! impl) because codegraph labels every impl just `impl`. Doc sections: `path#slug-of-heading-path`. A name that
//! occurs twice gets `~2`, `~3` in start-line order.
use std::collections::HashMap;

/// One node to qualify.
#[derive(Clone, Debug, Default)]
pub struct Item {
    /// Index of the container (`contains`/`method` source) in the same slice.
    pub parent: Option<usize>,
    /// File of the node, the base of top-level names.
    pub path: String,
    pub start_line: i32,
    /// The node's own segment (`area`, `Square`, `impl Shape for Square`).
    pub seg: String,
    /// The segment its children use when it differs from `seg` (an impl block: the type).
    pub child_seg: Option<String>,
    /// A qual decided elsewhere (files, synthetic nodes, doc sections).
    pub fixed: Option<String>,
}

/// Quals for `items`, in the same order. Deterministic: ties between equal names go by start line, then position.
pub fn assign(items: &[Item]) -> Vec<String> {
    let n = items.len();
    let mut depth = vec![0usize; n];
    for i in 0..n {
        let (mut d, mut cur, mut guard) = (0, items[i].parent, 0);
        while let Some(p) = cur {
            d += 1;
            guard += 1;
            if guard > n {
                break;
            }
            cur = items[p].parent;
        }
        depth[i] = d;
    }
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| {
        (depth[a], &items[a].path, items[a].start_line, a).cmp(&(
            depth[b],
            &items[b].path,
            items[b].start_line,
            b,
        ))
    });
    let mut qual = vec![String::new(); n];
    let mut prefix = vec![String::new(); n];
    let mut seen: HashMap<String, u32> = HashMap::new();
    for i in order {
        let it = &items[i];
        if let Some(f) = &it.fixed {
            qual[i] = f.clone();
            prefix[i] = f.clone();
            continue;
        }
        // A parent in a cycle is processed later (depth is capped): treat it as absent.
        let parent_prefix = it
            .parent
            .filter(|&p| depth[p] < depth[i])
            .map(|p| prefix[p].clone())
            .unwrap_or_else(|| it.path.clone());
        let base = format!("{parent_prefix}::{}", it.seg);
        let count = seen.entry(base.clone()).or_insert(0);
        *count += 1;
        qual[i] = if *count == 1 {
            base
        } else {
            format!("{base}~{count}")
        };
        prefix[i] = match &it.child_seg {
            Some(c) => format!("{parent_prefix}::{c}"),
            None => qual[i].clone(),
        };
    }
    qual
}

/// `(own segment, child segment)` of a Rust impl block, from its header text (`impl<T> Shape for Square<T> where ...`).
/// `impl Square` is `("impl Square", "Square")`, `impl Shape for Square` is `("impl Shape for Square", "<Square as Shape>")`.
pub fn impl_segments(header: &str) -> Option<(String, String)> {
    let mut h = header.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some(i) = h.find('{') {
        h.truncate(i);
    }
    if let Some(i) = h.find(" where ") {
        h.truncate(i);
    }
    let h = h.trim().trim_end_matches(';').trim();
    let h = strip_generics(h);
    let h = h.trim();
    let h = h.strip_prefix("unsafe ").unwrap_or(h).trim_start();
    let h = h.strip_prefix("impl")?;
    if !h.starts_with(' ') && !h.starts_with('<') {
        return None;
    }
    let h = h.trim();
    let h = h.strip_prefix('!').unwrap_or(h).trim();
    let (tr, ty) = match h.split_once(" for ") {
        Some((t, y)) => (Some(simple_type(t)), simple_type(y)),
        None => (None, simple_type(h)),
    };
    let ty = ty.filter(|t| !t.is_empty())?;
    Some(match tr.flatten() {
        Some(t) => (format!("impl {t} for {ty}"), format!("<{ty} as {t}>")),
        None => (format!("impl {ty}"), ty),
    })
}

/// Removes balanced `<...>` groups (generics, type arguments).
fn strip_generics(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut depth = 0usize;
    let mut prev = ' ';
    for c in s.chars() {
        match c {
            '<' => depth += 1,
            '>' if depth > 0 && prev != '-' => depth -= 1,
            _ if depth == 0 => out.push(c),
            _ => {}
        }
        prev = c;
    }
    out
}

/// `&'a mut dyn fmt::Display` -> `Display`.
fn simple_type(t: &str) -> Option<String> {
    let t = t
        .split_whitespace()
        .filter(|w| !w.starts_with('\'') && !matches!(*w, "mut" | "dyn" | "const" | "unsafe"))
        .collect::<Vec<_>>()
        .join(" ");
    let t = t.trim_start_matches(['&', '*']).trim();
    let last = t.rsplit("::").next()?.trim();
    (!last.is_empty()).then(|| last.to_string())
}

/// GitHub-style anchor of one heading: lowercase, spaces to `-`, punctuation dropped.
pub fn anchor(text: &str) -> String {
    let mut out = String::new();
    for c in text.trim().chars() {
        if c.is_alphanumeric() || c == '_' || c == '-' {
            out.extend(c.to_lowercase());
        } else if c == ' ' {
            out.push('-');
        }
    }
    out
}

/// Slug of a heading path (`["Install", "Shell completions"]` -> `install/shell-completions`).
pub fn slug(headings: &[String]) -> String {
    headings
        .iter()
        .map(|h| {
            let a = anchor(h);
            if a.is_empty() {
                "section".to_string()
            } else {
                a
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Words of an identifier split on case, digits, `_` and punctuation, lowercased: `parseHTTPRequest` -> parse http request.
pub fn split_ident(s: &str) -> Vec<String> {
    let chars: Vec<char> = s.chars().collect();
    let mut words: Vec<String> = Vec::new();
    let mut cur = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if !c.is_alphanumeric() {
            if !cur.is_empty() {
                words.push(std::mem::take(&mut cur));
            }
            continue;
        }
        if let Some(&p) = i.checked_sub(1).and_then(|j| chars.get(j)) {
            let next_lower = chars.get(i + 1).is_some_and(|n| n.is_lowercase());
            let boundary = p.is_alphanumeric()
                && ((p.is_lowercase() && c.is_uppercase())
                    || (p.is_alphabetic() && c.is_ascii_digit())
                    || (p.is_ascii_digit() && c.is_alphabetic())
                    || (p.is_uppercase() && c.is_uppercase() && next_lower));
            if boundary && !cur.is_empty() {
                words.push(std::mem::take(&mut cur));
            }
        }
        cur.extend(c.to_lowercase());
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(parent: Option<usize>, path: &str, line: i32, seg: &str) -> Item {
        Item {
            parent,
            path: path.into(),
            start_line: line,
            seg: seg.into(),
            ..Default::default()
        }
    }

    #[test]
    fn impl_headers() {
        assert_eq!(
            impl_segments("impl Square {").unwrap(),
            ("impl Square".into(), "Square".into())
        );
        assert_eq!(
            impl_segments("impl Shape for Square {").unwrap(),
            ("impl Shape for Square".into(), "<Square as Shape>".into())
        );
        assert_eq!(
            impl_segments(
                "impl<T: Clone + std::fmt::Debug> fmt::Display for Wrapper<T>\nwhere T: Copy {"
            )
            .unwrap()
            .1,
            "<Wrapper as Display>"
        );
        assert_eq!(
            impl_segments("unsafe impl Send for Raw {}").unwrap().1,
            "<Raw as Send>"
        );
        assert_eq!(
            impl_segments("impl<'a> From<&'a str> for Name<'a> {")
                .unwrap()
                .1,
            "<Name as From>"
        );
        assert!(impl_segments("fn main() {").is_none());
    }

    #[test]
    fn quals_do_not_depend_on_lines_and_dedupe_in_line_order() {
        let mk = |shift: i32| {
            vec![
                Item {
                    fixed: Some("a.rs".into()),
                    path: "a.rs".into(),
                    ..Default::default()
                },
                Item {
                    child_seg: Some("Sq".into()),
                    ..item(Some(0), "a.rs", 3 + shift, "impl Sq")
                },
                item(Some(1), "a.rs", 4 + shift, "area"),
                item(Some(0), "a.rs", 20 + shift, "run"),
                item(Some(0), "a.rs", 30 + shift, "run"),
            ]
        };
        let a = assign(&mk(0));
        let b = assign(&mk(100));
        assert_eq!(a, b);
        assert_eq!(
            a,
            [
                "a.rs",
                "a.rs::impl Sq",
                "a.rs::Sq::area",
                "a.rs::run",
                "a.rs::run~2"
            ]
        );
    }

    #[test]
    fn slugs_and_words() {
        assert_eq!(
            slug(&["Install".into(), "Shell completions!".into()]),
            "install/shell-completions"
        );
        assert_eq!(
            split_ident("parseHTTPRequest_v2"),
            ["parse", "http", "request", "v", "2"]
        );
    }
}
