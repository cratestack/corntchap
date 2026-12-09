//! Symbol lookups and graph walks over `kg_nodes` / `kg_edges`.
//!
//! Walks ([`neighbors`], [`path`]) are an iterative, level-synchronous BFS in Rust with one edge query per level, not a
//! recursive CTE: a CTE cannot carry a global visited set, so on cyclic call graphs it enumerates every walk (all paths,
//! not all nodes) and only `union` deduplicates whole rows; per-node first-seen depth, `via`, a cap on discovered nodes
//! and early exit when a path target is found are all natural here and cost at most `depth` round trips. The BFS state
//! machine ([`Walk`]) is pure and unit tested over an in-memory adjacency.
use super::{
    BODY_CHARS, DocRef, Error, Keys, Paging, SYMBOL_COLS, SYMBOL_FROM, Symbol, SymbolDetail,
    escape_like, key_int, key_text, symbols_by_ids, truncate_chars,
};
use crate::model::Rel;
use anyhow::Result;
use sqlx::PgConnection;
use std::collections::HashMap;
use uuid::Uuid;

/// The direction an edge is followed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dir {
    /// Against the edge: callers.
    In,
    /// With the edge: callees.
    Out,
    /// Either (only as a request).
    Both,
}

/// One node reached by a walk.
#[derive(Clone, Debug, PartialEq)]
pub struct Hop {
    pub symbol: Symbol,
    /// The edge that led here.
    pub rel: Rel,
    /// `In` or `Out`: how that edge was followed.
    pub direction: Dir,
    /// Edges from the start: 1 for a direct neighbour.
    pub depth: u8,
    /// The node the walk came from.
    pub via: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Resolved {
    One(Symbol),
    /// Several matches, best rank first, at most 20.
    Many(Vec<Symbol>),
    None,
}

// ---- find ----------------------------------------------------------------------------------------------------------

const FIND_ORDER: &str = "tier,name,id";

/// Symbols by name: exact (case-insensitive), then prefix, then trigram; `kind` and `path` (prefix) narrow it.
pub async fn find(
    db: &mut PgConnection,
    repo: Uuid,
    name: &str,
    kind: Option<&str>,
    path: Option<&str>,
    page: &Paging,
) -> Result<(Vec<Symbol>, Option<String>)> {
    let after = page.after(FIND_ORDER, 3)?;
    let (a_tier, a_name, a_id): (Option<i32>, Option<String>, Option<i64>) = match &after {
        None => (None, None, None),
        Some(k) => (
            Some(key_int(k, 0)?),
            Some(key_text(k, 1)?),
            Some(key_int(k, 2)?),
        ),
    };
    let sql = format!(
        "select * from (
           select {SYMBOL_COLS},
                  case when lower(n.name) = lower($2) then 0
                       when lower(n.name) like lower($3) || '%' escape '\\' then 1 else 2 end as tier
             from {SYMBOL_FROM}
            where n.repo_id = $1
              and (lower(n.name) = lower($2) or lower(n.name) like lower($3) || '%' escape '\\' or n.name % $2)
              and (case when $4::text is null then n.kind not in ('file', 'doc') else n.kind = $4 end)
              and ($5::text is null or f.path like $5 || '%' escape '\\')) s
          where $6::int is null or (s.tier, s.name, s.id) > ($6::int, $7::text, $8::bigint)
          order by s.tier, s.name, s.id
          limit $9"
    );
    #[derive(sqlx::FromRow)]
    struct Tiered {
        #[sqlx(flatten)]
        s: Symbol,
        tier: i32,
    }
    let rows: Vec<Tiered> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(repo)
        .bind(name)
        .bind(escape_like(name))
        .bind(kind)
        .bind(path.map(escape_like))
        .bind(a_tier)
        .bind(a_name)
        .bind(a_id)
        .bind(page.fetch())
        .fetch_all(&mut *db)
        .await?;
    let rows = rows
        .into_iter()
        .map(|r| {
            let keys: Keys = vec![
                Some(r.tier.to_string()),
                Some(r.s.name.clone()),
                Some(r.s.id.to_string()),
            ];
            (r.s, keys)
        })
        .collect();
    Ok(page.finish(rows, FIND_ORDER))
}

// ---- resolve -------------------------------------------------------------------------------------------------------

async fn by_sql(db: &mut PgConnection, repo: Uuid, cond: &str, bind: &str) -> Result<Vec<Symbol>> {
    let sql = format!(
        "select {SYMBOL_COLS} from {SYMBOL_FROM} where n.repo_id = $1 and {cond} order by n.rank desc, n.id limit 21"
    );
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(repo)
        .bind(bind)
        .fetch_all(&mut *db)
        .await?)
}

fn verdict(mut v: Vec<Symbol>) -> Option<Resolved> {
    match v.len() {
        0 => None,
        1 => Some(Resolved::One(v.remove(0))),
        _ => {
            v.truncate(20);
            Some(Resolved::Many(v))
        }
    }
}

/// `path:line` -> (path, line)
fn path_line(sel: &str) -> Option<(&str, i32)> {
    let (p, l) = sel.rsplit_once(':')?;
    let l: i32 = l.parse().ok().filter(|l| *l >= 1)?;
    (!p.is_empty()).then_some((p, l))
}

/// A selector to a symbol: a `qual`, a codegraph id, `path:line` (the innermost definition at that line) or a bare
/// name (case-sensitive first, then not).
pub async fn resolve(db: &mut PgConnection, repo: Uuid, sel: &str) -> Result<Resolved> {
    let sel = sel.trim();
    if sel.is_empty() {
        return Ok(Resolved::None);
    }
    for cond in ["n.qual = $2", "n.cg_id = $2"] {
        if let Some(r) = verdict(by_sql(db, repo, cond, sel).await?) {
            return Ok(r);
        }
    }
    if let Some((p, line)) = path_line(sel) {
        let sql = format!(
            "select {SYMBOL_COLS} from {SYMBOL_FROM}
              where n.repo_id = $1 and f.path = $2 and n.kind not in ('file', 'doc')
                and n.start_line <= $3 and coalesce(n.end_line, n.start_line) >= $3
              order by (coalesce(n.end_line, n.start_line) - n.start_line), n.id limit 1"
        );
        let hit: Option<Symbol> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(repo)
            .bind(p)
            .bind(line)
            .fetch_optional(&mut *db)
            .await?;
        if let Some(s) = hit {
            return Ok(Resolved::One(s));
        }
    }
    for cond in ["n.name = $2", "lower(n.name) = lower($2)"] {
        if let Some(r) = verdict(by_sql(db, repo, cond, sel).await?) {
            return Ok(r);
        }
    }
    Ok(Resolved::None)
}

// ---- symbol --------------------------------------------------------------------------------------------------------

async fn related(
    db: &mut PgConnection,
    repo: Uuid,
    node: i64,
    sql_cond: &str,
    order: &str,
    limit: i64,
) -> Result<Vec<Symbol>> {
    let sql = format!(
        "select {SYMBOL_COLS} from {SYMBOL_FROM}
          where n.repo_id = $1 and n.id in (select {sql_cond}) order by {order} limit {limit}"
    );
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(repo)
        .bind(node)
        .fetch_all(&mut *db)
        .await?)
}

/// Doc sections (and doc files) that mention or link to any of `nodes`, at most `limit`, in file order.
pub(crate) async fn doc_refs(
    db: &mut PgConnection,
    repo: Uuid,
    nodes: &[i64],
    limit: i64,
) -> Result<Vec<DocRef>> {
    if nodes.is_empty() {
        return Ok(vec![]);
    }
    let sql = format!(
        "select distinct on (n.id) {SYMBOL_COLS}, ch.heading
           from kg_edges e
           join kg_nodes n on n.id = e.src
           left join kg_files f on f.id = n.file_id
           left join lateral (select heading from kg_chunks where node_id = n.id order by id limit 1) ch on true
          where e.repo_id = $1 and e.dst = any($2) and e.rel in ('mentions', 'links_to')
            and n.kind in ('section', 'doc')
          order by n.id limit {limit}"
    );
    let mut v: Vec<DocRef> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(repo)
        .bind(nodes)
        .fetch_all(&mut *db)
        .await?;
    v.sort_by(|a, b| {
        (&a.section.path, a.section.start_line, a.section.id).cmp(&(
            &b.section.path,
            b.section.start_line,
            b.section.id,
        ))
    });
    Ok(v)
}

/// A node with its container, body, callers, callees, members and the docs that mention it.
pub async fn symbol(db: &mut PgConnection, repo: Uuid, node: i64) -> Result<SymbolDetail> {
    let sql = format!("select {SYMBOL_COLS} from {SYMBOL_FROM} where n.repo_id = $1 and n.id = $2");
    let symbol: Symbol = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(repo)
        .bind(node)
        .fetch_optional(&mut *db)
        .await?
        .ok_or_else(|| Error::NotFound(format!("no symbol {node}")))?;
    let container = related(
        db,
        repo,
        node,
        "src from kg_edges where dst = $2 and rel in ('contains', 'method')",
        "n.id",
        1,
    )
    .await?
    .into_iter()
    .next();
    let callers = related(
        db,
        repo,
        node,
        "src from kg_edges where dst = $2 and rel = 'calls'",
        "n.rank desc, n.id",
        10,
    )
    .await?;
    let callees = related(
        db,
        repo,
        node,
        "dst from kg_edges where src = $2 and rel = 'calls'",
        "n.rank desc, n.id",
        10,
    )
    .await?;
    let members = related(
        db,
        repo,
        node,
        "dst from kg_edges where src = $2 and rel in ('contains', 'method')",
        "n.start_line nulls last, n.id",
        30,
    )
    .await?;
    let docs = doc_refs(db, repo, &[node], 10).await?;
    let parts: Vec<String> = sqlx::query_scalar(
        "select content from kg_chunks where repo_id = $1 and node_id = $2 order by start_line, id",
    )
    .bind(repo)
    .bind(node)
    .fetch_all(&mut *db)
    .await?;
    let (body, truncated) = if parts.is_empty() {
        (None, false)
    } else {
        let (b, t) = truncate_chars(&parts.join("\n"), BODY_CHARS);
        (Some(b), t)
    };
    Ok(SymbolDetail {
        symbol,
        container,
        body,
        truncated,
        callers,
        callees,
        members,
        docs,
    })
}

// ---- walks ---------------------------------------------------------------------------------------------------------

/// An edge as seen from the node being expanded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Edge {
    pub from: i64,
    pub to: i64,
    pub rel: Rel,
    /// `In` or `Out`.
    pub dir: Dir,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Found {
    pub node: i64,
    pub rel: Rel,
    pub dir: Dir,
    pub depth: u8,
    pub via: i64,
}

/// Level-synchronous BFS state: feed it the edges leaving the current frontier, get the next one. It owns the visited
/// set, so cycles and diamonds are visited once, at their shallowest depth.
pub(crate) struct Walk {
    start: i64,
    seen: HashMap<i64, Found>,
    /// Discovery order (excluding the start).
    order: Vec<i64>,
    frontier: Vec<i64>,
    depth: u8,
    cap: usize,
    capped: bool,
}

impl Walk {
    pub fn new(start: i64, cap: usize) -> Walk {
        Walk {
            start,
            seen: HashMap::new(),
            order: vec![],
            frontier: vec![start],
            depth: 0,
            cap,
            capped: false,
        }
    }

    /// Nodes whose edges are wanted next; empty when the walk is over.
    pub fn frontier(&self) -> &[i64] {
        if self.capped { &[] } else { &self.frontier }
    }

    pub fn capped(&self) -> bool {
        self.capped
    }

    /// Nodes discovered, the start included.
    pub fn explored(&self) -> usize {
        self.seen.len() + 1
    }

    pub fn get(&self, node: i64) -> Option<&Found> {
        self.seen.get(&node)
    }

    pub fn found(&self) -> impl Iterator<Item = &Found> {
        self.order.iter().map(|n| &self.seen[n])
    }

    /// The edges out of the current frontier (any order; they are sorted here for a stable result).
    pub fn feed(&mut self, mut edges: Vec<Edge>) {
        edges.sort_by_key(|e| (e.from, e.to, e.rel.as_str(), e.dir == Dir::Out));
        self.depth += 1;
        let mut next = Vec::new();
        for e in edges {
            if e.to == self.start || self.seen.contains_key(&e.to) {
                continue;
            }
            if self.seen.len() >= self.cap {
                self.capped = true;
                break;
            }
            self.seen.insert(
                e.to,
                Found {
                    node: e.to,
                    rel: e.rel,
                    dir: e.dir,
                    depth: self.depth,
                    via: e.from,
                },
            );
            self.order.push(e.to);
            next.push(e.to);
        }
        self.frontier = next;
    }

    /// The nodes from the start to `to`, in order.
    pub fn path_to(&self, to: i64) -> Option<Vec<Found>> {
        let mut v = vec![];
        let mut at = to;
        while at != self.start {
            let f = *self.seen.get(&at)?;
            v.push(f);
            at = f.via;
        }
        v.reverse();
        Some(v)
    }
}

async fn fetch_edges(
    db: &mut PgConnection,
    repo: Uuid,
    frontier: &[i64],
    dir: Dir,
    rels: &[Rel],
) -> Result<Vec<Edge>> {
    let rels: Vec<String> = if rels.is_empty() {
        Rel::ALL.to_vec()
    } else {
        rels.to_vec()
    }
    .into_iter()
    .map(|r| r.as_str().to_string())
    .collect();
    let mut out = Vec::new();
    for d in [Dir::Out, Dir::In] {
        if dir != Dir::Both && dir != d {
            continue;
        }
        let sql = if d == Dir::Out {
            "select src, dst, rel from kg_edges where repo_id = $1 and src = any($2) and rel = any($3)"
        } else {
            "select dst, src, rel from kg_edges where repo_id = $1 and dst = any($2) and rel = any($3)"
        };
        let rows: Vec<(i64, i64, String)> = sqlx::query_as(sql)
            .bind(repo)
            .bind(frontier)
            .bind(&rels)
            .fetch_all(&mut *db)
            .await?;
        out.extend(rows.into_iter().filter_map(|(from, to, rel)| {
            Rel::parse(&rel).map(|rel| Edge {
                from,
                to,
                rel,
                dir: d,
            })
        }));
    }
    Ok(out)
}

async fn require(db: &mut PgConnection, repo: Uuid, node: i64) -> Result<()> {
    let ok: Option<i32> =
        sqlx::query_scalar("select 1 from kg_nodes where repo_id = $1 and id = $2")
            .bind(repo)
            .bind(node)
            .fetch_optional(&mut *db)
            .await?;
    ok.map(|_| ())
        .ok_or_else(|| Error::NotFound(format!("no symbol {node}")).into())
}

async fn hops(db: &mut PgConnection, found: Vec<Found>) -> Result<Vec<Hop>> {
    let ids: Vec<i64> = found.iter().map(|f| f.node).collect();
    let syms = symbols_by_ids(db, &ids).await?;
    Ok(found
        .into_iter()
        .filter_map(|f| {
            syms.get(&f.node).map(|s| Hop {
                symbol: s.clone(),
                rel: f.rel,
                direction: f.dir,
                depth: f.depth,
                via: f.via,
            })
        })
        .collect())
}

/// Nodes within `depth` (1..=6) edges of `node` along `rels` (empty: every relation) in direction `dir`, shallowest
/// first, then by rank. Every node appears once, at its shallowest depth, so cycles terminate. At most `cap` nodes are
/// discovered; the flag says the walk was cut.
pub async fn neighbors(
    db: &mut PgConnection,
    repo: Uuid,
    node: i64,
    dir: Dir,
    rels: &[Rel],
    depth: u8,
    cap: usize,
) -> Result<(Vec<Hop>, bool)> {
    require(db, repo, node).await?;
    let mut w = Walk::new(node, cap);
    for _ in 0..depth.clamp(1, 6) {
        if w.frontier().is_empty() {
            break;
        }
        let edges = fetch_edges(db, repo, w.frontier(), dir, rels).await?;
        w.feed(edges);
    }
    let capped = w.capped();
    let mut out = hops(db, w.found().copied().collect()).await?;
    out.sort_by(|a, b| {
        a.depth
            .cmp(&b.depth)
            .then(b.symbol.rank.total_cmp(&a.symbol.rank))
            .then(a.symbol.id.cmp(&b.symbol.id))
    });
    Ok((out, capped))
}

/// The shortest path from `from` to `to` along `rels` (empty: every relation), at most `max_depth` (1..=12) edges,
/// following edges forward, or both ways when `undirected`. Returns the hops (the nodes after `from`, each with the edge
/// that led to it; empty when `from == to`) and how many nodes were explored; `None` when there is none within the
/// depth or the walk hit `cap` explored nodes first.
#[allow(clippy::too_many_arguments)]
pub async fn path(
    db: &mut PgConnection,
    repo: Uuid,
    from: i64,
    to: i64,
    rels: &[Rel],
    undirected: bool,
    max_depth: u8,
    cap: usize,
) -> Result<(Option<Vec<Hop>>, usize)> {
    require(db, repo, from).await?;
    require(db, repo, to).await?;
    if from == to {
        return Ok((Some(vec![]), 1));
    }
    let dir = if undirected { Dir::Both } else { Dir::Out };
    let mut w = Walk::new(from, cap.saturating_sub(1));
    for _ in 0..max_depth.clamp(1, 12) {
        if w.frontier().is_empty() || w.get(to).is_some() {
            break;
        }
        let edges = fetch_edges(db, repo, w.frontier(), dir, rels).await?;
        w.feed(edges);
    }
    let explored = w.explored();
    match w.path_to(to) {
        Some(p) => Ok((Some(hops(db, p).await?), explored)),
        None => Ok((None, explored)),
    }
}

// ---- outline -------------------------------------------------------------------------------------------------------

const OUTLINE_ORDER: &str = "start_line,id";

/// The definitions of a file (the sections of a doc) in source order; the file's own node is left out.
pub async fn outline(
    db: &mut PgConnection,
    repo: Uuid,
    path: &str,
    page: &Paging,
) -> Result<(Vec<Symbol>, Option<String>)> {
    let after = page.after(OUTLINE_ORDER, 2)?;
    let (a_line, a_id): (Option<i32>, Option<i64>) = match &after {
        None => (None, None),
        Some(k) => (Some(key_int(k, 0)?), Some(key_int(k, 1)?)),
    };
    let sql = format!(
        "select {SYMBOL_COLS} from {SYMBOL_FROM}
          where n.repo_id = $1 and f.path = $2 and n.kind not in ('file', 'doc')
            and ($3::int is null or (coalesce(n.start_line, 0), n.id) > ($3::int, $4::bigint))
          order by coalesce(n.start_line, 0), n.id
          limit $5"
    );
    let rows: Vec<Symbol> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(repo)
        .bind(path)
        .bind(a_line)
        .bind(a_id)
        .bind(page.fetch())
        .fetch_all(&mut *db)
        .await?;
    let rows = rows
        .into_iter()
        .map(|s| {
            let keys: Keys = vec![
                Some(s.start_line.unwrap_or(0).to_string()),
                Some(s.id.to_string()),
            ];
            (s, keys)
        })
        .collect();
    Ok(page.finish(rows, OUTLINE_ORDER))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// An in-memory graph: node -> [(to, rel)] out-edges.
    struct G(BTreeMap<i64, Vec<(i64, Rel)>>);

    impl G {
        fn new(edges: &[(i64, i64)]) -> G {
            let mut m: BTreeMap<i64, Vec<(i64, Rel)>> = BTreeMap::new();
            for (a, b) in edges {
                m.entry(*a).or_default().push((*b, Rel::Calls));
            }
            G(m)
        }
        fn edges(&self, frontier: &[i64], dir: Dir) -> Vec<Edge> {
            let mut v = vec![];
            for (a, outs) in &self.0 {
                for (b, rel) in outs {
                    if matches!(dir, Dir::Out | Dir::Both) && frontier.contains(a) {
                        v.push(Edge {
                            from: *a,
                            to: *b,
                            rel: *rel,
                            dir: Dir::Out,
                        });
                    }
                    if matches!(dir, Dir::In | Dir::Both) && frontier.contains(b) {
                        v.push(Edge {
                            from: *b,
                            to: *a,
                            rel: *rel,
                            dir: Dir::In,
                        });
                    }
                }
            }
            v
        }
        fn walk(&self, start: i64, dir: Dir, depth: u8, cap: usize) -> Walk {
            let mut w = Walk::new(start, cap);
            for _ in 0..depth {
                if w.frontier().is_empty() {
                    break;
                }
                let e = self.edges(w.frontier(), dir);
                w.feed(e);
            }
            w
        }
    }

    fn ids(w: &Walk) -> Vec<(i64, u8)> {
        w.found().map(|f| (f.node, f.depth)).collect()
    }

    #[test]
    fn depth_is_respected() {
        let g = G::new(&[(1, 2), (2, 3), (3, 4)]);
        assert_eq!(ids(&g.walk(1, Dir::Out, 1, 100)), vec![(2, 1)]);
        assert_eq!(ids(&g.walk(1, Dir::Out, 2, 100)), vec![(2, 1), (3, 2)]);
        assert_eq!(
            ids(&g.walk(1, Dir::Out, 9, 100)),
            vec![(2, 1), (3, 2), (4, 3)]
        );
    }

    #[test]
    fn cycles_and_diamonds_visit_each_node_once_at_the_shallowest_depth() {
        // 1 -> 2 -> 3 -> 1 (cycle), 1 -> 3 (shortcut), 2 -> 4, 3 -> 4 (diamond)
        let g = G::new(&[(1, 2), (2, 3), (3, 1), (1, 3), (2, 4), (3, 4)]);
        let w = g.walk(1, Dir::Out, 6, 100);
        assert_eq!(ids(&w), vec![(2, 1), (3, 1), (4, 2)]);
        assert!(!w.capped());
        assert!(w.frontier().is_empty(), "the walk ends by itself");
        assert_eq!(w.get(4).unwrap().via, 2, "ties go to the lowest id");
        // a self loop
        let g = G::new(&[(1, 1), (1, 2)]);
        assert_eq!(ids(&g.walk(1, Dir::Out, 3, 100)), vec![(2, 1)]);
    }

    #[test]
    fn direction_in_and_both() {
        let g = G::new(&[(1, 2), (3, 2), (2, 4)]);
        assert_eq!(ids(&g.walk(2, Dir::In, 1, 100)), vec![(1, 1), (3, 1)]);
        assert_eq!(ids(&g.walk(2, Dir::Out, 1, 100)), vec![(4, 1)]);
        assert_eq!(
            ids(&g.walk(2, Dir::Both, 1, 100)),
            vec![(1, 1), (3, 1), (4, 1)]
        );
        let w = g.walk(2, Dir::In, 1, 100);
        assert!(w.found().all(|f| f.dir == Dir::In));
    }

    #[test]
    fn cap_cuts_the_walk() {
        let g = G::new(&[(1, 2), (1, 3), (1, 4), (1, 5)]);
        let w = g.walk(1, Dir::Out, 3, 2);
        assert_eq!(ids(&w), vec![(2, 1), (3, 1)]);
        assert!(w.capped());
        assert!(w.frontier().is_empty());
        let w = g.walk(1, Dir::Out, 3, 4);
        assert!(!w.capped(), "exactly the cap is not over it");
        assert_eq!(w.explored(), 5);
    }

    #[test]
    fn path_is_shortest_and_none_when_out_of_reach() {
        let g = G::new(&[(1, 2), (2, 3), (3, 4), (1, 5), (5, 4), (4, 9)]);
        let w = g.walk(1, Dir::Out, 3, 100);
        let p = w.path_to(4).unwrap();
        assert_eq!(p.iter().map(|f| f.node).collect::<Vec<_>>(), vec![5, 4]);
        assert_eq!(p[1].via, 5);
        assert_eq!(p[0].via, 1);
        assert!(g.walk(1, Dir::Out, 2, 100).path_to(9).is_none(), "too deep");
        assert!(
            g.walk(9, Dir::Out, 5, 100).path_to(1).is_none(),
            "wrong way round"
        );
        let w = g.walk(9, Dir::Both, 5, 100);
        assert_eq!(
            w.path_to(1).unwrap().len(),
            3,
            "undirected: 9, 4, then 5 or 3, ... 1"
        );
        assert!(w.path_to(1).unwrap().iter().all(|f| f.dir == Dir::In));
        assert_eq!(w.path_to(9), Some(vec![]));
    }

    #[test]
    fn selector_shapes() {
        assert_eq!(path_line("src/a.rs:12"), Some(("src/a.rs", 12)));
        assert_eq!(path_line("a::b"), None);
        assert_eq!(path_line("a.rs:0"), None);
        assert_eq!(path_line(":3"), None);
        assert_eq!(path_line("route:GET:/x"), None);
    }
}
