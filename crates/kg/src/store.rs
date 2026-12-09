//! Writes of the code graph: change detection, vector reuse and the one-transaction `apply`.
use crate::model::{Model, Sha, Snapshot};
use anyhow::{Context, Result, bail};
use pgvector::HalfVector;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

/// Rows per insert statement (LCI ADR-0117: paged writes).
pub const PAGE: usize = 5_000;

pub fn sha256(bytes: &[u8]) -> Sha {
    Sha256::digest(bytes).into()
}

/// `embed_sha` = sha256(model name \0 embed_input): same text, same vector.
pub fn embed_sha(model_name: &str, embed_input: &str) -> Sha {
    let mut h = Sha256::new();
    h.update(model_name.as_bytes());
    h.update([0u8]);
    h.update(embed_input.as_bytes());
    h.finalize().into()
}

pub fn hex(sha: &Sha) -> String {
    sha.iter().map(|b| format!("{b:02x}")).collect()
}

fn to_sha(v: &[u8]) -> Result<Sha> {
    v.try_into()
        .map_err(|_| anyhow::anyhow!("a sha must be 32 bytes, got {}", v.len()))
}

/// pgvector text form `[0.1,0.2]`.
fn vec_text(v: &[f32]) -> String {
    let mut s = String::with_capacity(v.len() * 8 + 2);
    s.push('[');
    for (i, x) in v.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&x.to_string());
    }
    s.push(']');
    s
}

#[derive(Debug, Default, Clone)]
pub struct Changed {
    /// Paths new or whose content hash differs.
    pub changed: Vec<String>,
    /// Paths stored but absent from the snapshot.
    pub removed: Vec<String>,
    pub unchanged: usize,
}

pub async fn changed_files(
    db: &PgPool,
    repo: Uuid,
    files: &[crate::model::FileRow],
) -> Result<Changed> {
    let stored: HashMap<String, Vec<u8>> = sqlx::query_as::<_, (String, Vec<u8>)>(
        "select path, content_sha from kg_files where repo_id = $1",
    )
    .bind(repo)
    .fetch_all(db)
    .await?
    .into_iter()
    .collect();
    let mut out = Changed::default();
    let mut seen = HashSet::new();
    for f in files {
        seen.insert(f.path.as_str());
        match stored.get(&f.path) {
            Some(s) if s.as_slice() == f.content_sha => out.unchanged += 1,
            _ => out.changed.push(f.path.clone()),
        }
    }
    out.removed = stored
        .keys()
        .filter(|p| !seen.contains(p.as_str()))
        .cloned()
        .collect();
    out.removed.sort();
    Ok(out)
}

/// Vectors already computed for these `embed_sha`s with this model: chunks of any repository plus
/// `kg_pending_vectors` of any job.
pub async fn known_vectors(
    db: &PgPool,
    model: i16,
    shas: &[Sha],
) -> Result<HashMap<Sha, HalfVector>> {
    let mut out = HashMap::new();
    for page in shas.chunks(PAGE) {
        let keys: Vec<Vec<u8>> = page.iter().map(|s| s.to_vec()).collect();
        let rows: Vec<(Vec<u8>, HalfVector)> = sqlx::query_as(
            "select distinct on (embed_sha) embed_sha, embedding from (
               select embed_sha, embedding from kg_chunks
                where model_id = $1 and embedding is not null and embed_sha = any($2)
               union all
               select embed_sha, embedding from kg_pending_vectors where model_id = $1 and embed_sha = any($2)
             ) v order by embed_sha",
        )
        .bind(model)
        .bind(&keys)
        .fetch_all(db)
        .await?;
        for (k, v) in rows {
            out.insert(to_sha(&k)?, v);
        }
    }
    Ok(out)
}

/// Remembers vectors received for a running job, so a retry does not embed twice.
pub async fn save_pending(db: &PgPool, job: i64, model: i16, v: &[(Sha, Vec<f32>)]) -> Result<()> {
    for page in v.chunks(PAGE) {
        let shas: Vec<Vec<u8>> = page.iter().map(|(s, _)| s.to_vec()).collect();
        let vecs: Vec<String> = page.iter().map(|(_, e)| vec_text(e)).collect();
        sqlx::query(
            "insert into kg_pending_vectors (job_id, embed_sha, model_id, embedding)
             select $1, s, $2, e::halfvec from unnest($3::bytea[], $4::text[]) as t(s, e)
             on conflict (job_id, embed_sha) do nothing",
        )
        .bind(job)
        .bind(model)
        .bind(&shas)
        .bind(&vecs)
        .execute(db)
        .await?;
    }
    Ok(())
}

/// Applies a snapshot in one transaction: readers see the old snapshot until commit.
///
/// Files in `changed.removed` are deleted; nodes and chunks of `changed.changed` files are replaced; every
/// edge and synthetic node is replaced; ranks and fan counts are updated everywhere; modules are replaced.
/// Chunk vectors are reused by `embed_sha` (existing chunks, then the job's pending vectors); the rest stay
/// null. Returns the stats written to `kg_repos.stats`.
pub async fn apply(
    db: &PgPool,
    repo: Uuid,
    job: i64,
    s: &Snapshot,
    changed: &Changed,
    model: Option<&Model>,
) -> Result<serde_json::Value> {
    let mut tx = db.begin().await?;
    sqlx::query("set local statement_timeout = '15min'")
        .execute(&mut *tx)
        .await?;
    // One writer per repository for the whole apply, without a row lock: webhooks, `add_repo` and the poll keep
    // reading and upserting `kg_repos` while a long apply runs (the advisory lock is released at commit).
    sqlx::query("select pg_advisory_xact_lock(hashtextextended('kg:apply:' || $1::text, 0))")
        .bind(repo)
        .execute(&mut *tx)
        .await?;
    let exists: Option<(Uuid,)> = sqlx::query_as("select id from kg_repos where id = $1")
        .bind(repo)
        .fetch_optional(&mut *tx)
        .await?;
    if exists.is_none() {
        bail!("repository {repo} does not exist");
    }
    let changed_set: HashSet<&str> = changed.changed.iter().map(String::as_str).collect();

    // Vectors to carry over, collected before the old chunks go away.
    let mut vectors: HashMap<Vec<u8>, String> = HashMap::new();
    if let Some(m) = model {
        let want: Vec<Vec<u8>> = s
            .chunks
            .iter()
            .filter(|c| changed_set.contains(c.path.as_str()))
            .map(|c| c.embed_sha.to_vec())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        for page in want.chunks(PAGE) {
            let rows: Vec<(Vec<u8>, String)> = sqlx::query_as(
                "select distinct on (embed_sha) embed_sha, embedding::text from (
                   select embed_sha, embedding from kg_chunks
                    where model_id = $1 and embedding is not null and embed_sha = any($2)
                   union all
                   select embed_sha, embedding from kg_pending_vectors
                    where model_id = $1 and embed_sha = any($2)
                 ) v order by embed_sha",
            )
            .bind(m.id)
            .bind(page)
            .fetch_all(&mut *tx)
            .await?;
            vectors.extend(rows);
        }
    }

    // Files: removed and changed go (cascading to their nodes, chunks, edges), then upsert.
    let gone: Vec<String> = changed
        .removed
        .iter()
        .chain(changed.changed.iter())
        .cloned()
        .collect();
    if !gone.is_empty() {
        sqlx::query("delete from kg_nodes where repo_id = $1 and file_id in (select id from kg_files where repo_id = $1 and path = any($2))")
            .bind(repo)
            .bind(&gone)
            .execute(&mut *tx)
            .await?;
        sqlx::query("delete from kg_chunks where repo_id = $1 and file_id in (select id from kg_files where repo_id = $1 and path = any($2))")
            .bind(repo)
            .bind(&gone)
            .execute(&mut *tx)
            .await?;
    }
    if !changed.removed.is_empty() {
        sqlx::query("delete from kg_files where repo_id = $1 and path = any($2)")
            .bind(repo)
            .bind(&changed.removed)
            .execute(&mut *tx)
            .await?;
    }
    for page in s.files.chunks(PAGE) {
        sqlx::query(
            "insert into kg_files (repo_id, path, language, kind, content_sha, bytes, lines)
             select $1, p, l, k, c, b, n from unnest($2::text[], $3::text[], $4::text[], $5::bytea[], $6::int[], $7::int[]) as t(p, l, k, c, b, n)
             on conflict (repo_id, path) do update
               set language = excluded.language, kind = excluded.kind, content_sha = excluded.content_sha,
                   bytes = excluded.bytes, lines = excluded.lines
               where (kg_files.language, kg_files.kind, kg_files.content_sha, kg_files.bytes, kg_files.lines)
                     is distinct from (excluded.language, excluded.kind, excluded.content_sha, excluded.bytes, excluded.lines)",
        )
        .bind(repo)
        .bind(page.iter().map(|f| f.path.clone()).collect::<Vec<_>>())
        .bind(page.iter().map(|f| f.language.clone()).collect::<Vec<_>>())
        .bind(page.iter().map(|f| f.kind.to_string()).collect::<Vec<_>>())
        .bind(page.iter().map(|f| f.content_sha.to_vec()).collect::<Vec<_>>())
        .bind(page.iter().map(|f| f.bytes).collect::<Vec<_>>())
        .bind(page.iter().map(|f| f.lines).collect::<Vec<_>>())
        .execute(&mut *tx)
        .await?;
    }
    let file_ids: HashMap<String, i64> =
        sqlx::query_as::<_, (String, i64)>("select path, id from kg_files where repo_id = $1")
            .bind(repo)
            .fetch_all(&mut *tx)
            .await?
            .into_iter()
            .collect();

    // All edges are rebuilt. Synthetic nodes (no file: routes, services) are upserted like the others so their
    // ids stay stable; the ones gone from the snapshot are removed below.
    sqlx::query("delete from kg_edges where repo_id = $1")
        .bind(repo)
        .execute(&mut *tx)
        .await?;

    // Nodes: upsert everything; rows of unchanged files keep their id and are rewritten only when a value moved.
    for page in s.nodes.chunks(PAGE) {
        let mut file_col = Vec::with_capacity(page.len());
        for n in page {
            file_col.push(match &n.path {
                Some(p) => Some(*file_ids.get(p).with_context(|| {
                    format!("node {} is in {p}, which is not a snapshot file", n.cg_id)
                })?),
                None => None,
            });
        }
        sqlx::query(
            "insert into kg_nodes (repo_id, file_id, cg_id, qual, kind, name, start_line, end_line, signature, fan_in, fan_out, rank)
             select $1, f, c, q, k, n, sl, el, sg, fi, fo, r
               from unnest($2::bigint[], $3::text[], $4::text[], $5::text[], $6::text[], $7::int[], $8::int[], $9::text[], $10::int[], $11::int[], $12::real[])
                    as t(f, c, q, k, n, sl, el, sg, fi, fo, r)
             on conflict (repo_id, cg_id) do update
               set file_id = excluded.file_id, qual = excluded.qual, kind = excluded.kind, name = excluded.name,
                   start_line = excluded.start_line, end_line = excluded.end_line, signature = excluded.signature,
                   fan_in = excluded.fan_in, fan_out = excluded.fan_out, rank = excluded.rank
               where (kg_nodes.file_id, kg_nodes.qual, kg_nodes.kind, kg_nodes.name, kg_nodes.start_line, kg_nodes.end_line,
                      kg_nodes.signature, kg_nodes.fan_in, kg_nodes.fan_out, kg_nodes.rank)
                     is distinct from (excluded.file_id, excluded.qual, excluded.kind, excluded.name, excluded.start_line,
                      excluded.end_line, excluded.signature, excluded.fan_in, excluded.fan_out, excluded.rank)",
        )
        .bind(repo)
        .bind(&file_col)
        .bind(page.iter().map(|n| n.cg_id.clone()).collect::<Vec<_>>())
        .bind(page.iter().map(|n| n.qual.clone()).collect::<Vec<_>>())
        .bind(page.iter().map(|n| n.kind.clone()).collect::<Vec<_>>())
        .bind(page.iter().map(|n| n.name.clone()).collect::<Vec<_>>())
        .bind(page.iter().map(|n| n.start_line).collect::<Vec<_>>())
        .bind(page.iter().map(|n| n.end_line).collect::<Vec<_>>())
        .bind(page.iter().map(|n| n.signature.clone()).collect::<Vec<_>>())
        .bind(page.iter().map(|n| n.fan_in).collect::<Vec<_>>())
        .bind(page.iter().map(|n| n.fan_out).collect::<Vec<_>>())
        .bind(page.iter().map(|n| n.rank).collect::<Vec<_>>())
        .execute(&mut *tx)
        .await?;
    }
    // Nodes no longer in the snapshot (a symbol removed from a file that is unchanged cannot happen; this
    // covers a caller passing a stale `Changed`).
    let keep: Vec<String> = s.nodes.iter().map(|n| n.cg_id.clone()).collect();
    sqlx::query("delete from kg_nodes where repo_id = $1 and not (cg_id = any($2))")
        .bind(repo)
        .bind(&keep)
        .execute(&mut *tx)
        .await?;
    let node_ids: HashMap<String, i64> =
        sqlx::query_as::<_, (String, i64)>("select cg_id, id from kg_nodes where repo_id = $1")
            .bind(repo)
            .fetch_all(&mut *tx)
            .await?
            .into_iter()
            .collect();

    // Edges.
    let mut edges_written = 0usize;
    let mut edges_dropped = 0usize;
    let resolved: Vec<(i64, i64, &'static str)> = s
        .edges
        .iter()
        .filter_map(|e| match (node_ids.get(&e.src), node_ids.get(&e.dst)) {
            (Some(a), Some(b)) => Some((*a, *b, e.rel.as_str())),
            _ => {
                edges_dropped += 1;
                None
            }
        })
        .collect();
    for page in resolved.chunks(PAGE) {
        let r = sqlx::query(
            "insert into kg_edges (repo_id, src, dst, rel)
             select $1, a, b, r from unnest($2::bigint[], $3::bigint[], $4::text[]) as t(a, b, r)
             on conflict do nothing",
        )
        .bind(repo)
        .bind(page.iter().map(|e| e.0).collect::<Vec<_>>())
        .bind(page.iter().map(|e| e.1).collect::<Vec<_>>())
        .bind(page.iter().map(|e| e.2.to_string()).collect::<Vec<_>>())
        .execute(&mut *tx)
        .await?;
        edges_written += r.rows_affected() as usize;
    }

    // Chunks of changed files (the old ones were deleted above).
    let new_chunks: Vec<_> = s
        .chunks
        .iter()
        .filter(|c| changed_set.contains(c.path.as_str()))
        .collect();
    let mut embedded = 0usize;
    for page in new_chunks.chunks(PAGE) {
        let mut file_col = Vec::with_capacity(page.len());
        let mut node_col = Vec::with_capacity(page.len());
        let mut vec_col: Vec<Option<String>> = Vec::with_capacity(page.len());
        for c in page {
            file_col.push(
                *file_ids
                    .get(&c.path)
                    .with_context(|| format!("chunk in {}, not a snapshot file", c.path))?,
            );
            node_col.push(c.node.as_ref().and_then(|n| node_ids.get(n)).copied());
            let v = model
                .and_then(|_| vectors.get(c.embed_sha.as_slice()))
                .cloned();
            embedded += v.is_some() as usize;
            vec_col.push(v);
        }
        sqlx::query(
            "insert into kg_chunks (repo_id, file_id, node_id, chunk_type, symbol, heading, start_line, end_line, content, terms, embed_sha, model_id, embedding)
             select $1, f, nd, ct, sy, hd, sl, el, co, te, es, case when em is null then null else $13::smallint end, em::halfvec
               from unnest($2::bigint[], $3::bigint[], $4::text[], $5::text[], $6::text[], $7::int[], $8::int[], $9::text[], $10::text[], $11::bytea[], $12::text[])
                    as t(f, nd, ct, sy, hd, sl, el, co, te, es, em)",
        )
        .bind(repo)
        .bind(&file_col)
        .bind(&node_col)
        .bind(page.iter().map(|c| c.chunk_type.clone()).collect::<Vec<_>>())
        .bind(page.iter().map(|c| c.symbol.clone()).collect::<Vec<_>>())
        .bind(page.iter().map(|c| c.heading.clone()).collect::<Vec<_>>())
        .bind(page.iter().map(|c| c.start_line).collect::<Vec<_>>())
        .bind(page.iter().map(|c| c.end_line).collect::<Vec<_>>())
        .bind(page.iter().map(|c| c.content.clone()).collect::<Vec<_>>())
        .bind(page.iter().map(|c| c.terms.clone()).collect::<Vec<_>>())
        .bind(page.iter().map(|c| c.embed_sha.to_vec()).collect::<Vec<_>>())
        .bind(&vec_col)
        .bind(model.map(|m| m.id))
        .execute(&mut *tx)
        .await?;
    }
    // Chunks of unchanged files whose node moved ids cannot exist (their nodes were kept); relink defensively.
    sqlx::query("update kg_chunks set node_id = null where repo_id = $1 and node_id is not null and not exists (select 1 from kg_nodes n where n.id = kg_chunks.node_id)")
        .bind(repo)
        .execute(&mut *tx)
        .await?;

    // Modules.
    sqlx::query("delete from kg_modules where repo_id = $1")
        .bind(repo)
        .execute(&mut *tx)
        .await?;
    for m in &s.modules {
        sqlx::query(
            "insert into kg_modules (repo_id, path, files, symbols, lines, langs, top, entry, deps, used_by, docs, digest_sha)
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
        )
        .bind(repo)
        .bind(&m.path)
        .bind(m.files)
        .bind(m.symbols)
        .bind(m.lines)
        .bind(&m.langs)
        .bind(&m.top)
        .bind(&m.entry)
        .bind(&m.deps)
        .bind(&m.used_by)
        .bind(&m.docs)
        .bind(m.digest_sha.to_vec())
        .execute(&mut *tx)
        .await?;
    }

    // Counts of what is stored now.
    let (files, symbols, chunks, chunks_embedded): (i64, i64, i64, i64) = sqlx::query_as(
        "select (select count(*) from kg_files where repo_id = $1),
                (select count(*) from kg_nodes where repo_id = $1),
                (select count(*) from kg_chunks where repo_id = $1),
                (select count(*) from kg_chunks where repo_id = $1 and embedding is not null)",
    )
    .bind(repo)
    .fetch_one(&mut *tx)
    .await?;
    let mut stats = match &s.stats {
        serde_json::Value::Object(o) => o.clone(),
        _ => Default::default(),
    };
    for (k, v) in [
        ("files", files),
        ("symbols", symbols),
        ("chunks", chunks),
        ("embedded", chunks_embedded),
        ("edges", edges_written as i64),
        ("edges_dropped", edges_dropped as i64),
        ("changed_files", changed.changed.len() as i64),
        ("removed_files", changed.removed.len() as i64),
        ("unchanged_files", changed.unchanged as i64),
        ("embedded_reused", embedded as i64),
    ] {
        stats.insert(k.into(), v.into());
    }
    let stats = serde_json::Value::Object(stats);

    sqlx::query(
        "update kg_repos set indexed_sha = $2, indexed_at = now(), stats = $3, error = null,
                state = case when state = 'orphaned' then 'orphaned' else 'ready' end where id = $1",
    )
    .bind(repo)
    .bind(&s.sha)
    .bind(&stats)
    .execute(&mut *tx)
    .await?;
    sqlx::query("delete from kg_pending_vectors where job_id = $1")
        .bind(job)
        .execute(&mut *tx)
        .await?;
    finish(tx).await?;
    Ok(stats)
}

async fn finish(tx: Transaction<'_, Postgres>) -> Result<()> {
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_known_vector() {
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn embed_sha_depends_on_model_and_input() {
        let a = embed_sha("m", "x");
        assert_eq!(a, embed_sha("m", "x"));
        assert_ne!(a, embed_sha("n", "x"));
        assert_ne!(a, embed_sha("m", "y"));
    }

    #[test]
    fn vec_text_is_pgvector_literal() {
        assert_eq!(vec_text(&[1.0, 0.5, -2.0]), "[1,0.5,-2]");
        assert_eq!(vec_text(&[]), "[]");
    }

    #[test]
    fn rel_roundtrip() {
        use crate::model::Rel;
        for r in Rel::ALL {
            assert_eq!(Rel::parse(r.as_str()), Some(r));
        }
        assert_eq!(Rel::LinksTo.as_str(), "links_to");
        assert_eq!(Rel::parse("nope"), None);
    }
}
