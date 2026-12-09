//! `corntchap kg-reembed`: switches the deployment to the embedding model `KG_EMBED_MODEL`/`KG_EMBED_DIMS` names.
//!
//! 1. The new model is registered (inactive) and its HNSW index created.
//! 2. Every indexed repository's chunks are embedded under the new model into `kg_pending_vectors`, by `embed_sha`
//!    (equal text is embedded once). Readers keep using the active model meanwhile; an endpoint that fails here
//!    stops the command before anything has changed.
//! 3. The new model becomes the active one in one transaction.
//! 4. Every repository is rebuilt (`reason = 'model'`, a full rebuild): the vectors are all pending already, so it
//!    is a rewrite, no embedding calls. Chunks of a repository not yet rebuilt have no vector lane for a moment.
//! 5. The old model's HNSW index is dropped, and its leftover vectors removed. Memories are embedded again by the
//!    leader's scheduled `embed_pending` (their model id no longer matches).
//!
//! Run it once with the new `KG_EMBED_*` settings; servers and workers must then run with the same settings (they
//! refuse to start otherwise). Running it again resumes a switch that was interrupted.

use std::time::Duration;

use kg::{embed::Embedder, models};
use uuid::Uuid;

use super::{enqueue, worker};
use crate::state::AppState;

/// Switches the deployment to the configured model. Prints what it does.
pub async fn run(state: AppState) -> anyhow::Result<()> {
    let Some(cfg) = state.config.kg.embed.clone() else {
        anyhow::bail!("KG_EMBED_URL is not set: nothing to switch to");
    };
    let db = state.db.clone();
    let dims = match cfg.dims {
        Some(d) => d,
        None => {
            let v = Embedder::new(worker::embed_config(&cfg))
                .embed(&["dimension probe".to_string()])
                .await?;
            v.first().map(|e| e.len() as i32).unwrap_or(0)
        }
    };
    let active = models::active(&db).await?;
    let new = models::ensure(&db, &cfg.model, dims).await?;
    let w = worker::Worker::new(state.clone());
    let repos: Vec<(Uuid, String)> = sqlx::query_as(
        "select id, norm_url from kg_repos where state <> 'orphaned' and indexed_sha is not null order by indexed_at",
    )
    .fetch_all(&db)
    .await?;

    if active.as_ref().is_some_and(|a| a.id == new.id) {
        println!("{} ({dims} dims) is the active model already", new.name);
    } else if active.is_none() {
        println!("no model was active: {} ({dims} dims) is now", new.name);
    } else {
        let old = active.as_ref().map(|a| a.name.as_str()).unwrap_or("");
        println!(
            "switching from {old} to {} ({dims} dims): embedding {} repositories first",
            new.name,
            repos.len()
        );
        for (n, (id, norm)) in repos.iter().enumerate() {
            match Box::pin(w.prefill(*id, &new)).await {
                Ok(k) => println!("  [{}/{}] {norm}: {k} vectors", n + 1, repos.len()),
                // the rebuild below embeds it inline
                Err(e) if e.downcast_ref::<worker::Unreadable>().is_some() => {
                    println!("  [{}/{}] {norm}: skipped ({e:#})", n + 1, repos.len())
                }
                Err(e) => return Err(e),
            }
        }
        models::activate(&db, new.id).await?;
        println!("{} is the active model", new.name);
    }

    // Rebuild what still carries another model's vectors (all of them after a switch; the rest after a resume).
    let stale: Vec<(Uuid, String, Option<String>, String)> = sqlx::query_as(
        "select k.id, k.norm_url, k.indexed_sha, k.url from kg_repos k
          where k.state <> 'orphaned' and k.indexed_sha is not null
            and exists (select 1 from kg_chunks c where c.repo_id = k.id and c.model_id is distinct from $1)",
    )
    .bind(new.id)
    .fetch_all(&db)
    .await?;
    for (id, _, sha, _) in &stale {
        let mut c = db.acquire().await?;
        enqueue::insert_job(
            &mut c,
            *id,
            "index",
            sha.as_deref(),
            true,
            "model",
            0,
            0.0,
            None,
        )
        .await?;
    }
    println!("rebuilding {} repositories", stale.len());
    loop {
        // this process works the queue too (a server or worker with the new settings may share it)
        while Box::pin(w.run_once()).await? {}
        let left: i64 = sqlx::query_scalar(
            "select count(*) from kg_jobs where reason = 'model' and kind = 'index' and state in ('queued', 'running')",
        )
        .fetch_one(&db)
        .await?;
        if left == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }

    // The prefilled vectors were copied into the chunks by the rebuilds: the copies pending for them can go.
    sqlx::query(
        "delete from kg_pending_vectors where job_id in (select id from kg_jobs where kind = 'embed' and reason = 'model' and state = 'done')",
    )
    .execute(&db)
    .await?;

    // Models that are not active any more lose their index, and the vectors that are left of them.
    let retired: Vec<i16> = sqlx::query_scalar("select id from kg_models where not active")
        .fetch_all(&db)
        .await?;
    for id in retired {
        let left: i64 = sqlx::query_scalar("select count(*) from kg_chunks where model_id = $1")
            .bind(id)
            .fetch_one(&db)
            .await?;
        if left > 0 {
            sqlx::query(
                "update kg_chunks set embedding = null, model_id = null where model_id = $1",
            )
            .bind(id)
            .execute(&db)
            .await?;
        }
        models::drop_index(&db, id).await?;
        println!("dropped the index of model {id} ({left} stale vectors cleared)");
    }
    println!(
        "done: restart servers and workers with the same KG_EMBED_MODEL/KG_EMBED_DIMS if they were not"
    );
    Ok(())
}
