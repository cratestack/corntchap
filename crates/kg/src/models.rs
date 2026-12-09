//! Embedding models (`kg_models`) and the per-model HNSW index on `kg_chunks`.
use crate::model::Model;
use anyhow::{Result, bail};
use sqlx::PgPool;

fn from_row((id, name, dims): (i16, String, i32)) -> Model {
    Model { id, name, dims }
}

/// Name of the partial HNSW index of a model.
pub fn index_name(model: i16) -> String {
    format!("kg_chunks_vec_m{model}")
}

/// The `create index` statement of a model (expression + partial index, so the dimension is config, not migration).
pub fn index_ddl(m: &Model) -> String {
    format!(
        "create index concurrently if not exists {} on kg_chunks using hnsw ((embedding::halfvec({})) halfvec_cosine_ops) where model_id = {}",
        index_name(m.id),
        m.dims,
        m.id
    )
}

/// Registers `(name, dims)` (idempotent), makes it the active model when there is none, and creates its
/// HNSW index (outside a transaction, as `concurrently` requires).
pub async fn ensure(db: &PgPool, name: &str, dims: i32) -> Result<Model> {
    if !(1..=4000).contains(&dims) {
        bail!("embedding dims {dims} out of range 1..=4000 (HNSW on halfvec)");
    }
    sqlx::query(
        "insert into kg_models (name, dims) values ($1, $2) on conflict (name, dims) do nothing",
    )
    .bind(name)
    .bind(dims)
    .execute(db)
    .await?;
    let m = from_row(
        sqlx::query_as("select id, name, dims from kg_models where name = $1 and dims = $2")
            .bind(name)
            .bind(dims)
            .fetch_one(db)
            .await?,
    );
    // First model of the deployment becomes active; losing the race to another process is fine.
    sqlx::query(
        "update kg_models set active = true where id = $1 and not exists (select 1 from kg_models where active)",
    )
    .bind(m.id)
    .execute(db)
    .await
    .ok();
    sqlx::query(sqlx::AssertSqlSafe(index_ddl(&m)))
        .execute(db)
        .await?;
    Ok(m)
}

/// Drops the HNSW index of a model that is no longer active (after its vectors were replaced).
pub async fn drop_index(db: &PgPool, model: i16) -> Result<()> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "drop index concurrently if exists {}",
        index_name(model)
    )))
    .execute(db)
    .await?;
    Ok(())
}

pub async fn active(db: &PgPool) -> Result<Option<Model>> {
    Ok(
        sqlx::query_as("select id, name, dims from kg_models where active")
            .fetch_optional(db)
            .await?
            .map(from_row),
    )
}

/// Flips the active model (atomically; the unique partial index allows one).
pub async fn activate(db: &PgPool, id: i16) -> Result<()> {
    let mut tx = db.begin().await?;
    sqlx::query("update kg_models set active = false where active and id <> $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let n = sqlx::query("update kg_models set active = true where id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if n == 0 {
        bail!("no embedding model with id {id}");
    }
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ddl_is_partial_expression_hnsw() {
        let m = Model {
            id: 3,
            name: "x".into(),
            dims: 1024,
        };
        let d = index_ddl(&m);
        assert!(d.contains("kg_chunks_vec_m3"));
        assert!(d.contains("(embedding::halfvec(1024)) halfvec_cosine_ops"));
        assert!(d.ends_with("where model_id = 3"));
    }
}
