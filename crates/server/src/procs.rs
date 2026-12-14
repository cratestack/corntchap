#![allow(non_snake_case)]
//! The cratestack procedure registry: each MCP tool is a thin adapter onto `service`.

use cratestack::{CratestackContext, CratestackError, Value};
use uuid::Uuid;

use crate::{
    activity, admin, connect,
    error::Error,
    files, menus, pantry, pass, questions, reviews,
    schema::cratestack_schema::{self, procedures::*},
    service,
    state::{AppState, Principal},
    stations, stream, views,
};

fn csv(v: &Option<String>) -> Vec<String> {
    v.as_deref()
        .unwrap_or("")
        .split(',')
        .map(|x| x.trim().to_string())
        .filter(|x| !x.is_empty())
        .collect()
}

fn lines(v: &Option<String>) -> Vec<String> {
    v.as_deref()
        .unwrap_or("")
        .lines()
        .map(|x| {
            x.trim()
                .trim_start_matches("- [ ]")
                .trim_start_matches("- ")
                .trim()
                .to_string()
        })
        .filter(|x| !x.is_empty())
        .collect()
}

type Db = cratestack_schema::Cratestack;

#[derive(Clone)]
pub struct Procedures {
    pub state: AppState,
}

/// The caller's identity as the `auth Caller` block sees it.
pub fn ctx_fields(p: &Principal) -> Vec<(String, Value)> {
    let mut f = vec![
        ("id".to_string(), Value::String(p.id.to_string())),
        ("name".to_string(), Value::String(p.name.clone())),
        ("kind".to_string(), Value::String(p.kind.clone())),
        ("role".to_string(), Value::String(p.role.to_string())),
        ("maxLeases".to_string(), Value::Int(p.max_leases)),
    ];
    if let Some(o) = p.owner_id {
        f.push(("ownerId".to_string(), Value::String(o.to_string())));
    }
    if let Some(r) = &p.runtime {
        f.push(("runtime".to_string(), Value::String(r.clone())));
    }
    if let Some(k) = &p.agent_kind {
        f.push(("agentKind".to_string(), Value::String(k.clone())));
    }
    if !p.grants.is_empty() {
        f.push(("grants".to_string(), Value::String(p.grants.join(","))));
    }
    f
}

fn field_str(ctx: &CratestackContext, k: &str) -> Option<String> {
    match ctx.auth_field(k) {
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    }
}

fn principal(ctx: &CratestackContext) -> Result<Principal, CratestackError> {
    let bad = || CratestackError::Unauthorized("authentication required".into());
    let p = Principal {
        id: field_str(ctx, "id")
            .and_then(|s| s.parse().ok())
            .ok_or_else(bad)?,
        name: field_str(ctx, "name").ok_or_else(bad)?,
        kind: field_str(ctx, "kind").ok_or_else(bad)?,
        role: field_str(ctx, "role")
            .and_then(|r| r.parse().ok())
            .unwrap_or_default(),
        max_leases: match ctx.auth_field("maxLeases") {
            Some(Value::Int(n)) => *n,
            _ => 1,
        },
        owner_id: field_str(ctx, "ownerId").and_then(|s| s.parse::<Uuid>().ok()),
        runtime: field_str(ctx, "runtime"),
        agent_kind: field_str(ctx, "agentKind"),
        token_id: None,
        grants: field_str(ctx, "grants")
            .map(|g| g.split(',').map(str::to_string).collect())
            .unwrap_or_default(),
    };
    p.worker().map_err(map_err)
}

/// Wake targets as the typed view: `config` (which may hold secrets) becomes a short `target`.
fn wake_target_views(v: serde_json::Value) -> serde_json::Value {
    let rows = v.as_array().cloned().unwrap_or_default();
    serde_json::Value::Array(
        rows.into_iter()
            .map(|mut w| {
                let c = w["config"].take();
                let target = c["url"]
                    .as_str()
                    .map(str::to_string)
                    .or_else(|| {
                        c["repo"].as_str().map(|r| match &c["issue"] {
                            serde_json::Value::Null => r.to_string(),
                            i => format!(
                                "{r}#{}",
                                i.as_str()
                                    .map(str::to_string)
                                    .unwrap_or_else(|| i.to_string())
                            ),
                        })
                    })
                    .or_else(|| {
                        (w["type"].as_str() == Some("github-copilot")).then(|| {
                            c["api_url"]
                                .as_str()
                                .map(str::to_string)
                                .unwrap_or_else(|| "pot repositories".into())
                        })
                    });
                // the latest run's page, kept only when it passes `safe_session_url` for the target's type
                // (https on the type's own domain): `config` is user-supplied, so it is vetted here again
                let session_url = c["session_url"].as_str().and_then(|u| {
                    crate::stations::safe_session_url(w["type"].as_str().unwrap_or_default(), u)
                });
                if let Some(o) = w.as_object_mut() {
                    o.remove("config");
                    o.insert("target".into(), serde_json::json!(target));
                    o.insert("session_url".into(), serde_json::json!(session_url));
                    if let Some(id) = o.get("id").and_then(|x| x.as_str()).map(str::to_string) {
                        o.insert("id".into(), serde_json::json!(id));
                    }
                }
                w
            })
            .collect(),
    )
}

pub fn map_err(e: Error) -> CratestackError {
    match e {
        Error::NotFound(m) => CratestackError::NotFound(m),
        Error::Forbidden(m) => CratestackError::Forbidden(m),
        Error::Invalid(m) => CratestackError::BadRequest(m),
        Error::Conflict(m) => CratestackError::Conflict(m),
        Error::LeaseLost | Error::LeaseLostFor(_) => {
            CratestackError::Conflict(format!("lease_lost: {e}"))
        }
        Error::MaxLeases => CratestackError::Conflict(format!("max_leases: {e}")),
        Error::Unauthorized | Error::Insecure(_) => CratestackError::Unauthorized(e.to_string()),
        Error::Db(_) | Error::Internal(_) => {
            let _ = e.body(); // logs the cause
            CratestackError::Internal("internal error".into())
        }
    }
}

/// The typed claim reply has `memories` as a required list: present, empty when there are none.
fn claim_reply(
    r: crate::error::Result<serde_json::Value>,
) -> crate::error::Result<serde_json::Value> {
    r.map(|mut v| {
        if let Some(o) = v.as_object_mut() {
            o.entry("memories").or_insert_with(|| serde_json::json!([]));
        }
        v
    })
}

fn typed<T: serde::de::DeserializeOwned>(
    r: crate::error::Result<serde_json::Value>,
) -> Result<T, CratestackError> {
    let v = r.map_err(map_err)?;
    serde_json::from_value(v).map_err(|e| {
        tracing::error!("typed procedure output does not match the schema: {e}");
        CratestackError::Internal("internal error".into())
    })
}

// Every method boxes its body. The generated MCP `execute` is one match over all tools, and an unoptimised
// build keeps each arm's future (which embeds the method's) in that one poll frame at once: with unboxed
// bodies the frame was ~1.4 MB of a 2 MB thread stack and every new tool pushed it closer to overflow.
impl ProcedureRegistry for Procedures {
    async fn whoami(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: whoami::Args,
        _z: whoami::Authorized,
    ) -> Result<whoami::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(service::whoami(&self.state.db, &p, a.project.as_deref()).await)
        })
        .await
    }

    async fn project_overview(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        _a: project_overview::Args,
        _z: project_overview::Authorized,
    ) -> Result<project_overview::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(service::list_projects(&self.state.db, &p).await)
        })
        .await
    }

    async fn pot_page(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: pot_page::Args,
        _z: pot_page::Authorized,
    ) -> Result<pot_page::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(service::pot_page(
                    &self.state.db,
                    &p,
                    a.q.as_deref(),
                    a.team.as_deref(),
                    a.cook.as_deref(),
                    &a.page.unwrap_or_default(),
                ))
                .await
                .map(|(items, next)| crate::paging::page_json(items, next)),
            )
        })
        .await
    }

    async fn task_page(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: task_page::Args,
        _z: task_page::Authorized,
    ) -> Result<task_page::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(service::task_page(
                    &self.state.db,
                    &p,
                    &a.project.to_uppercase(),
                    a.bucket.as_deref(),
                    a.label.as_deref(),
                    a.menu.as_deref(),
                    a.owner.as_deref(),
                    a.repo.as_deref(),
                    a.q.as_deref(),
                    a.holder.as_deref(),
                    a.status.as_deref(),
                    &a.page.unwrap_or_default(),
                ))
                .await,
            )
        })
        .await
    }

    async fn comment_page(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: comment_page::Args,
        _z: comment_page::Authorized,
    ) -> Result<comment_page::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(service::comment_page(&self.state.db, &p, &a.task, &a.page))
                    .await
                    .map(|(items, next)| crate::paging::page_json(items, next)),
            )
        })
        .await
    }

    async fn label_page(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: label_page::Args,
        _z: label_page::Authorized,
    ) -> Result<label_page::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(service::label_page(
                    &self.state.db,
                    &p,
                    &a.project,
                    a.q.as_deref(),
                    a.bucket.as_deref(),
                    &a.page,
                ))
                .await
                .map(|(items, next)| crate::paging::page_json(items, next)),
            )
        })
        .await
    }

    async fn task_detail(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: task_detail::Args,
        _z: task_detail::Authorized,
    ) -> Result<task_detail::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(service::get_task_n(&self.state.db, &p, &a.id, a.commentsLimit).await)
        })
        .await
    }

    async fn get_board(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: get_board::Args,
        _z: get_board::Authorized,
    ) -> Result<get_board::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                service::board_markdown(&self.state.db, &p, &a.project.to_uppercase())
                    .await
                    .map(|m| serde_json::json!({"markdown": m})),
            )
        })
        .await
    }

    async fn get_task_markdown(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: get_task_markdown::Args,
        _z: get_task_markdown::Authorized,
    ) -> Result<get_task_markdown::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                service::task_markdown_for(&self.state.db, &p, &a.id)
                    .await
                    .map(|m| serde_json::json!({"markdown": m})),
            )
        })
        .await
    }

    async fn task_create(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: task_create::Args,
        _z: task_create::Authorized,
    ) -> Result<task_create::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                service::create_task(
                    &self.state.db,
                    &p,
                    service::NewTask {
                        project: a.project.to_uppercase(),
                        title: a.title,
                        body: a.body.unwrap_or_default(),
                        items: lines(&a.items),
                        parent: a.parent,
                        depends_on: csv(&a.dependsOn),
                        labels: csv(&a.labels),
                        repos: csv(&a.repos),
                        priority: a.priority.unwrap_or(0),
                        menu: a.menu,
                        owner: a.owner,
                    },
                )
                .await,
            )
        })
        .await
    }

    async fn task_edit(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: task_edit::Args,
        _z: task_edit::Authorized,
    ) -> Result<task_edit::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let labels = a.labels.as_ref().map(|_| csv(&a.labels));
            let repos = a.repos.as_ref().map(|_| csv(&a.repos));
            typed(
                service::update_task(
                    &self.state.db,
                    &p,
                    &a.id,
                    service::TaskEdit {
                        title: a.title,
                        body: a.body,
                        labels,
                        repos,
                        priority: a.priority,
                        menu: a.menu,
                        owner: a.owner,
                    },
                )
                .await,
            )
        })
        .await
    }

    async fn claim_next(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: claim_next::Args,
        _z: claim_next::Authorized,
    ) -> Result<claim_next::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(claim_reply(
                Box::pin(service::claim_next(
                    &self.state.db,
                    &self.state.config.kg,
                    &p,
                    &a.project.to_uppercase(),
                    &csv(&a.labels),
                    a.menu.as_deref(),
                    a.station.as_deref(),
                    a.ttlS.map(|t| t as f64),
                ))
                .await,
            ))
        })
        .await
    }

    async fn set_lease_ttl(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: set_lease_ttl::Args,
        _z: set_lease_ttl::Authorized,
    ) -> Result<set_lease_ttl::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(admin::set_lease_ttl(&self.state.db, &p, &a.project, a.ttlS).await)
        })
        .await
    }

    async fn claim_task(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: claim_task::Args,
        _z: claim_task::Authorized,
    ) -> Result<claim_task::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(claim_reply(
                Box::pin(service::claim_task(
                    &self.state.db,
                    &self.state.config.kg,
                    &p,
                    &a.id,
                    a.station.as_deref(),
                    a.ttlS.map(|t| t as f64),
                ))
                .await,
            ))
        })
        .await
    }

    async fn heartbeat(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: heartbeat::Args,
        _z: heartbeat::Authorized,
    ) -> Result<heartbeat::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                service::heartbeat(&self.state.db, &p, &a.id, a.epoch, a.ttlS.map(|n| n as f64))
                    .await,
            )
        })
        .await
    }

    async fn check_item(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: check_item::Args,
        _z: check_item::Authorized,
    ) -> Result<check_item::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(service::check_item(&self.state.db, &p, &a.id, a.epoch, a.position, a.done).await)
        })
        .await
    }

    async fn comment(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: comment::Args,
        _z: comment::Authorized,
    ) -> Result<comment::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                service::comment(
                    &self.state.db,
                    &p,
                    &a.id,
                    &a.body,
                    a.epoch,
                    a.station.as_deref(),
                )
                .await,
            )
        })
        .await
    }

    async fn complete(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: complete::Args,
        _z: complete::Authorized,
    ) -> Result<complete::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                service::complete(
                    &self.state.db,
                    &p,
                    &a.id,
                    a.epoch,
                    &a.result,
                    a.noPropagate.unwrap_or(false),
                    &a.learned,
                )
                .await,
            )
        })
        .await
    }

    async fn release(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: release::Args,
        _z: release::Authorized,
    ) -> Result<release::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                service::release(
                    &self.state.db,
                    &p,
                    &a.id,
                    a.epoch,
                    &a.reason,
                    a.learned.as_deref(),
                )
                .await,
            )
        })
        .await
    }

    async fn block(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: block::Args,
        _z: block::Authorized,
    ) -> Result<block::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                service::block(
                    &self.state.db,
                    &p,
                    &a.id,
                    a.epoch,
                    &a.reason,
                    a.learned.as_deref(),
                )
                .await,
            )
        })
        .await
    }

    async fn changes_since(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: changes_since::Args,
        _z: changes_since::Authorized,
    ) -> Result<changes_since::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let project = a.project.map(|k| k.to_uppercase());
            typed(
                service::changes_since(
                    &self.state.db,
                    &p,
                    a.cursor,
                    project.as_deref(),
                    a.limit.unwrap_or(200),
                    a.before,
                )
                .await,
            )
        })
        .await
    }

    async fn cook_decisions(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: cook_decisions::Args,
        _z: cook_decisions::Authorized,
    ) -> Result<cook_decisions::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                crate::restaurant::cook_log(&self.state.db, &p, &a.agent, &a.page)
                    .await
                    .map(|(items, next)| crate::paging::page_json(items, next)),
            )
        })
        .await
    }

    async fn event_page(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: event_page::Args,
        _z: event_page::Authorized,
    ) -> Result<event_page::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(activity::event_page(
                    &self.state.db,
                    &p,
                    &a.project,
                    a.kinds.as_deref(),
                    a.actor.as_deref(),
                    a.task.as_deref(),
                    &a.page,
                ))
                .await
                .map(|(items, next)| crate::paging::page_json(items, next)),
            )
        })
        .await
    }

    async fn wait_for_work(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: wait_for_work::Args,
        _z: wait_for_work::Authorized,
    ) -> Result<wait_for_work::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let project = a.project.map(|k| k.to_uppercase());
            typed(
                stream::wait_for_work(
                    &self.state,
                    &p,
                    project.as_deref(),
                    a.timeoutS.unwrap_or(30),
                )
                .await,
            )
        })
        .await
    }

    async fn unblock_task(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: unblock_task::Args,
        _z: unblock_task::Authorized,
    ) -> Result<unblock_task::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(service::human_transition(&self.state.db, &p, &a.id, "unblock", None).await)
        })
        .await
    }

    async fn cancel_task(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: cancel_task::Args,
        _z: cancel_task::Authorized,
    ) -> Result<cancel_task::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                service::human_transition(&self.state.db, &p, &a.id, "cancel", a.reason.as_deref())
                    .await,
            )
        })
        .await
    }

    async fn restore_task(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: restore_task::Args,
        _z: restore_task::Authorized,
    ) -> Result<restore_task::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(service::human_transition(&self.state.db, &p, &a.id, "restore", None).await)
        })
        .await
    }

    async fn memory_recall(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: memory_recall::Args,
        _z: memory_recall::Authorized,
    ) -> Result<memory_recall::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let r = pantry::Recall {
                project: a.project,
                query: a.query,
                kind: a.kind,
                tags: csv(&a.tags),
                limit: a.limit,
            };
            typed(
                Box::pin(pantry::recall_hybrid(
                    &self.state.db,
                    &self.state.config.kg,
                    &p,
                    r,
                    a.about,
                    a.expand.unwrap_or(true),
                ))
                .await,
            )
        })
        .await
    }

    async fn memory_page(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: memory_page::Args,
        _z: memory_page::Authorized,
    ) -> Result<memory_page::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(pantry::page(
                    &self.state.db,
                    &p,
                    &a.project,
                    a.kind.as_deref(),
                    &csv(&a.tags),
                    &a.page,
                ))
                .await
                .map(|(items, next)| crate::paging::page_json(items, next)),
            )
        })
        .await
    }

    async fn tag_page(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: tag_page::Args,
        _z: tag_page::Authorized,
    ) -> Result<tag_page::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(pantry::tag_page(
                    &self.state.db,
                    &p,
                    &a.project,
                    a.q.as_deref(),
                    a.kind.as_deref(),
                    &a.page,
                ))
                .await
                .map(|(items, next)| crate::paging::page_json(items, next)),
            )
        })
        .await
    }

    async fn memory_get(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: memory_get::Args,
        _z: memory_get::Authorized,
    ) -> Result<memory_get::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(Box::pin(pantry::get(&self.state.db, &p, &a.project, &a.key)).await)
        })
        .await
    }

    async fn memory_digest(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: memory_digest::Args,
        _z: memory_digest::Authorized,
    ) -> Result<memory_digest::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                pantry::digest(&self.state.db, &p, &a.project)
                    .await
                    .map(|m| serde_json::json!({"markdown": m})),
            )
        })
        .await
    }

    async fn memory_remember(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: memory_remember::Args,
        _z: memory_remember::Authorized,
    ) -> Result<memory_remember::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let tags = a.tags.as_ref().map(|_| csv(&a.tags));
            let r = pantry::Remember {
                project: a.project,
                key: a.key,
                title: a.title.unwrap_or_default(),
                body: a.body,
                kind: a.kind,
                tags,
                task: a.task,
                append: a.append.unwrap_or(false),
                revision: a.revision,
                notify: a.notify.unwrap_or(false),
                station: a.station,
            };
            typed(
                Box::pin(pantry::remember_hybrid(
                    &self.state.db,
                    &self.state.config.kg,
                    &p,
                    r,
                    csv(&a.about),
                    a.supersedes,
                ))
                .await,
            )
        })
        .await
    }

    async fn memory_link(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: memory_link::Args,
        _z: memory_link::Authorized,
    ) -> Result<memory_link::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(crate::memory_links::link_memory(
                    &self.state.db,
                    &p,
                    &a.project,
                    &a.key,
                    &a.to,
                    a.rel.as_deref(),
                    a.note.as_deref(),
                ))
                .await,
            )
        })
        .await
    }

    async fn memory_unlink(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: memory_unlink::Args,
        _z: memory_unlink::Authorized,
    ) -> Result<memory_unlink::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(crate::memory_links::unlink_memory(
                    &self.state.db,
                    &p,
                    &a.project,
                    &a.key,
                    &a.to,
                    a.rel.as_deref(),
                ))
                .await,
            )
        })
        .await
    }

    async fn memory_neighbors(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: memory_neighbors::Args,
        _z: memory_neighbors::Authorized,
    ) -> Result<memory_neighbors::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(crate::memory_links::neighbors(
                    &self.state.db,
                    &p,
                    &a.project,
                    &a.key,
                    &csv(&a.rel),
                    a.depth,
                    &a.page.unwrap_or_default(),
                ))
                .await
                .map(|(items, next)| crate::paging::page_json(items, next)),
            )
        })
        .await
    }

    async fn memory_forget(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: memory_forget::Args,
        _z: memory_forget::Authorized,
    ) -> Result<memory_forget::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(pantry::forget(
                    &self.state.db,
                    &p,
                    &a.project,
                    &a.key,
                    a.notify.unwrap_or(false),
                    a.station,
                ))
                .await,
            )
        })
        .await
    }

    async fn menu_page(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: menu_page::Args,
        _z: menu_page::Authorized,
    ) -> Result<menu_page::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(menus::page(
                    &self.state.db,
                    &p,
                    &a.project,
                    a.status.as_deref(),
                    a.q.as_deref(),
                    &a.page.unwrap_or_default(),
                ))
                .await
                .map(|(items, next)| crate::paging::page_json(items, next)),
            )
        })
        .await
    }

    async fn menu_create(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: menu_create::Args,
        _z: menu_create::Authorized,
    ) -> Result<menu_create::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let n = menus::NewMenu {
                project: a.project,
                name: a.name,
                key: a.key,
                description: a.description,
                due_on: a.dueOn,
                position: a.position,
            };
            typed(menus::create(&self.state.db, &p, n).await)
        })
        .await
    }

    async fn menu_update(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: menu_update::Args,
        _z: menu_update::Authorized,
    ) -> Result<menu_update::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let e = menus::MenuEdit {
                name: a.name,
                description: a.description,
                due_on: a.dueOn,
                position: a.position,
                status: a.status,
            };
            typed(menus::update(&self.state.db, &p, &a.project, &a.key, e).await)
        })
        .await
    }

    async fn user_page(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: user_page::Args,
        _z: user_page::Authorized,
    ) -> Result<user_page::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let mut q = admin::DirQuery::text(a.q.as_deref());
            q.role = a
                .role
                .as_deref()
                .map(str::trim)
                .filter(|r| !r.is_empty())
                .map(String::from);
            q.disabled = a.disabled;
            q.not_in_team = a
                .notInTeam
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(String::from);
            typed(
                Box::pin(admin::dir_page(
                    &self.state.db,
                    &p,
                    "user",
                    q,
                    &a.page.unwrap_or_default(),
                ))
                .await
                .map(|(items, next)| crate::paging::page_json(items, next)),
            )
        })
        .await
    }

    async fn admin_set_role(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: admin_set_role::Args,
        _z: admin_set_role::Authorized,
    ) -> Result<admin_set_role::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let role = match a.role.parse::<crate::state::Role>() {
                Ok(r) => r,
                Err(e) => return typed(Err(crate::error::Error::Invalid(e))),
            };
            typed(crate::roles::set_role(&self.state.db, &p, &a.user, role).await)
        })
        .await
    }

    async fn team_page(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: team_page::Args,
        _z: team_page::Authorized,
    ) -> Result<team_page::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(admin::team_page(
                    &self.state.db,
                    &p,
                    a.q.as_deref(),
                    &a.page.unwrap_or_default(),
                ))
                .await
                .map(|(items, next)| crate::paging::page_json(items, next)),
            )
        })
        .await
    }

    async fn admin_add_team(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: admin_add_team::Args,
        _z: admin_add_team::Authorized,
    ) -> Result<admin_add_team::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let db = &self.state.db;
            typed(admin::create_team(db, &p, &a.name).await.map(|mut v| {
                v["id"] = serde_json::json!(
                    v["id"]
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| v["id"].to_string())
                );
                v
            }))
        })
        .await
    }

    async fn team_member_page(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: team_member_page::Args,
        _z: team_member_page::Authorized,
    ) -> Result<team_member_page::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(admin::member_page(
                    &self.state.db,
                    &p,
                    &a.team,
                    a.kind.as_deref(),
                    a.role.as_deref(),
                    a.q.as_deref(),
                    &a.page.unwrap_or_default(),
                ))
                .await
                .map(|(items, next)| crate::paging::page_json(items, next)),
            )
        })
        .await
    }

    async fn admin_add_member(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: admin_add_member::Args,
        _z: admin_add_member::Authorized,
    ) -> Result<admin_add_member::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let db = &self.state.db;
            typed(
                admin::add_member(
                    db,
                    &p,
                    &a.team,
                    &a.principal,
                    a.role.as_deref().unwrap_or("member"),
                )
                .await,
            )
        })
        .await
    }

    async fn admin_remove_member(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: admin_remove_member::Args,
        _z: admin_remove_member::Authorized,
    ) -> Result<admin_remove_member::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let db = &self.state.db;
            typed(admin::remove_member(db, &p, &a.team, &a.principal).await)
        })
        .await
    }

    async fn admin_add_project(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: admin_add_project::Args,
        _z: admin_add_project::Authorized,
    ) -> Result<admin_add_project::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let db = &self.state.db;
            typed(
                admin::create_project(
                    db,
                    &p,
                    &a.team,
                    &a.key,
                    &a.name,
                    a.repoUrl.as_deref(),
                    a.leaseTtlS,
                )
                .await,
            )
        })
        .await
    }

    async fn cook_page(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: cook_page::Args,
        _z: cook_page::Authorized,
    ) -> Result<cook_page::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let mut q = admin::DirQuery::text(a.q.as_deref());
            q.team = a
                .team
                .as_deref()
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty());
            q.owner = a
                .owner
                .as_deref()
                .map(|o| o.trim().to_lowercase())
                .filter(|o| !o.is_empty());
            q.disabled = a.disabled;
            q.state = a
                .state
                .as_deref()
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty());
            q.not_in_team = a
                .notInTeam
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(String::from);
            q.woken_by = a
                .wokenBy
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(String::from);
            typed(
                Box::pin(admin::dir_page(
                    &self.state.db,
                    &p,
                    "agent",
                    q,
                    &a.page.unwrap_or_default(),
                ))
                .await
                .map(|(items, next)| crate::paging::page_json(items, next)),
            )
        })
        .await
    }

    async fn fire_page(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: fire_page::Args,
        _z: fire_page::Authorized,
    ) -> Result<fire_page::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let mut q = admin::DirQuery::text(a.q.as_deref());
            q.lit = a.lit;
            typed(
                Box::pin(admin::dir_page(
                    &self.state.db,
                    &p,
                    "relay",
                    q,
                    &a.page.unwrap_or_default(),
                ))
                .await
                .map(|(items, next)| crate::paging::page_json(items, next)),
            )
        })
        .await
    }

    async fn fire_summary(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        _a: fire_summary::Args,
        _z: fire_summary::Authorized,
    ) -> Result<fire_summary::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(admin::fire_summary(&self.state.db, &p).await)
        })
        .await
    }

    async fn admin_add_cook(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: admin_add_cook::Args,
        _z: admin_add_cook::Authorized,
    ) -> Result<admin_add_cook::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let db = &self.state.db;
            typed(
                admin::create_principal(
                    db,
                    &p,
                    "agent",
                    &a.name,
                    a.agentKind.as_deref(),
                    a.runtime.as_deref(),
                    a.maxLeases,
                    a.owner.as_deref(),
                )
                .await,
            )
        })
        .await
    }

    async fn admin_add_fire(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: admin_add_fire::Args,
        _z: admin_add_fire::Authorized,
    ) -> Result<admin_add_fire::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let db = &self.state.db;
            typed(admin::create_principal(db, &p, "relay", &a.name, None, None, None, None).await)
        })
        .await
    }

    async fn admin_rotate(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: admin_rotate::Args,
        _z: admin_rotate::Authorized,
    ) -> Result<admin_rotate::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let db = &self.state.db;
            typed(admin::rotate(db, &p, &a.name).await)
        })
        .await
    }

    async fn admin_set_enabled(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: admin_set_enabled::Args,
        _z: admin_set_enabled::Authorized,
    ) -> Result<admin_set_enabled::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let db = &self.state.db;
            typed(admin::set_disabled(db, &p, &a.name, !a.enabled).await)
        })
        .await
    }

    async fn wake_target_page(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: wake_target_page::Args,
        _z: wake_target_page::Authorized,
    ) -> Result<wake_target_page::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(admin::wake_target_page(
                    &self.state.db,
                    &p,
                    &a.cook,
                    &a.page.unwrap_or_default(),
                ))
                .await
                .map(|(items, next)| {
                    let items = wake_target_views(serde_json::Value::Array(items));
                    crate::paging::page_json(items.as_array().cloned().unwrap_or_default(), next)
                }),
            )
        })
        .await
    }
    async fn forge_unfollowed_page(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: forge_unfollowed_page::Args,
        _z: forge_unfollowed_page::Authorized,
    ) -> Result<forge_unfollowed_page::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            if !p.is_user() || !p.is_super_admin() {
                return typed(Err(Error::Forbidden(
                    "only a super-admin sees the repositories no pot follows".into(),
                )));
            }
            typed(
                Box::pin(crate::forge::unfollowed::page(
                    &self.state.db,
                    a.q.as_deref(),
                    &a.page,
                ))
                .await
                .map(|(items, next)| crate::paging::page_json(items, next)),
            )
        })
        .await
    }

    async fn admin_add_wake_target(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: admin_add_wake_target::Args,
        _z: admin_add_wake_target::Authorized,
    ) -> Result<admin_add_wake_target::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let db = &self.state.db;
            typed({
                let mut config = serde_json::Map::new();
                if let Some(u) = a.url {
                    config.insert("url".into(), serde_json::json!(u));
                }
                if let Some(r) = a.repo {
                    config.insert("repo".into(), serde_json::json!(r));
                }
                if let Some(i) = a.issue {
                    config.insert("issue".into(), serde_json::json!(i));
                }
                if let Some(t) = a.token {
                    config.insert("token".into(), serde_json::json!(t));
                }
                if let Some(s) = a.secret {
                    config.insert("secret".into(), serde_json::json!(s));
                }
                if let Some(m) = a.mention {
                    config.insert("mention".into(), serde_json::json!(m));
                }
                for (k, v) in [
                    ("template", a.template),
                    ("preset", a.preset),
                    ("owner", a.owner),
                    ("organization", a.organization),
                    ("workspace", a.workspace),
                ] {
                    if let Some(v) = v {
                        config.insert(k.into(), serde_json::json!(v));
                    }
                }
                admin::add_wake_target(
                    db,
                    &p,
                    &a.cook,
                    a.r#type.as_deref().unwrap_or("relay"),
                    csv(&a.projects),
                    csv(&a.labels),
                    serde_json::Value::Object(config),
                    a.fire.as_deref(),
                )
                .await
                .map(|mut v| {
                    v["id"] =
                        serde_json::json!(v["id"].as_str().map(str::to_string).unwrap_or_default());
                    v
                })
            })
        })
        .await
    }

    async fn admin_delete_wake_target(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: admin_delete_wake_target::Args,
        _z: admin_delete_wake_target::Authorized,
    ) -> Result<admin_delete_wake_target::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let db = &self.state.db;
            typed(match a.id.parse::<Uuid>() {
                Ok(id) => admin::delete_wake_target(db, &p, id).await,
                Err(_) => Err(Error::Invalid(format!("bad wake target id {:?}", a.id))),
            })
        })
        .await
    }

    async fn cook_rename(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: cook_rename::Args,
        _z: cook_rename::Authorized,
    ) -> Result<cook_rename::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let db = &self.state.db;
            typed(admin::rename_principal(db, &p, "agent", &a.name, &a.newName).await)
        })
        .await
    }

    async fn cook_delete(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: cook_delete::Args,
        _z: cook_delete::Authorized,
    ) -> Result<cook_delete::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let db = &self.state.db;
            typed(admin::delete_principal(db, &p, "agent", &a.name).await)
        })
        .await
    }

    async fn fire_rename(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: fire_rename::Args,
        _z: fire_rename::Authorized,
    ) -> Result<fire_rename::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let db = &self.state.db;
            typed(admin::rename_principal(db, &p, "relay", &a.name, &a.newName).await)
        })
        .await
    }

    async fn fire_delete(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: fire_delete::Args,
        _z: fire_delete::Authorized,
    ) -> Result<fire_delete::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let db = &self.state.db;
            typed(admin::delete_principal(db, &p, "relay", &a.name).await)
        })
        .await
    }

    async fn pot_rename(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: pot_rename::Args,
        _z: pot_rename::Authorized,
    ) -> Result<pot_rename::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let db = &self.state.db;
            typed(admin::rename_project(db, &p, &a.key, &a.name).await)
        })
        .await
    }

    async fn pot_delete(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: pot_delete::Args,
        _z: pot_delete::Authorized,
    ) -> Result<pot_delete::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let db = &self.state.db;
            typed(
                admin::delete_project(db, self.state.storage.as_deref(), &p, &a.key, &a.confirm)
                    .await,
            )
        })
        .await
    }

    async fn team_rename(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: team_rename::Args,
        _z: team_rename::Authorized,
    ) -> Result<team_rename::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let db = &self.state.db;
            typed(admin::rename_team(db, &p, &a.name, &a.newName).await)
        })
        .await
    }

    async fn team_delete(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: team_delete::Args,
        _z: team_delete::Authorized,
    ) -> Result<team_delete::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let db = &self.state.db;
            typed(admin::delete_team(db, &p, &a.name, &a.confirm).await)
        })
        .await
    }

    async fn admin_set_grants(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: admin_set_grants::Args,
        _z: admin_set_grants::Authorized,
    ) -> Result<admin_set_grants::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let db = &self.state.db;
            typed(admin::set_grants(db, &p, &a.name, &csv(&Some(a.grants.clone()))).await)
        })
        .await
    }

    async fn task_split_by_repo(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: task_split_by_repo::Args,
        _z: task_split_by_repo::Authorized,
    ) -> Result<task_split_by_repo::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(crate::repos::split_by_repo(&self.state.db, &p, &a.id).await)
        })
        .await
    }

    async fn task_link_pr(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: task_link_pr::Args,
        _z: task_link_pr::Authorized,
    ) -> Result<task_link_pr::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            // boxed: its future is large and the whole request runs on one (test) thread's stack
            typed(Box::pin(crate::forge::link::link_pr(&self.state, &p, &a.id, &a.url)).await)
        })
        .await
    }

    async fn task_refresh_pr(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: task_refresh_pr::Args,
        _z: task_refresh_pr::Authorized,
    ) -> Result<task_refresh_pr::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(crate::forge::link::refresh_pr(&self.state, &p, &a.id, a.url.as_deref()).await)
        })
        .await
    }

    async fn forge_repo_dismiss(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: forge_repo_dismiss::Args,
        _z: forge_repo_dismiss::Authorized,
    ) -> Result<forge_repo_dismiss::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(crate::forge::pick::dismiss(&self.state, &p, &a.repo).await)
        })
        .await
    }

    async fn task_unlink_pr(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: task_unlink_pr::Args,
        _z: task_unlink_pr::Authorized,
    ) -> Result<task_unlink_pr::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(crate::forge::link::unlink_pr(&self.state.db, &p, &a.id, a.url.as_deref()).await)
        })
        .await
    }

    async fn repo_add(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: repo_add::Args,
        _z: repo_add::Authorized,
    ) -> Result<repo_add::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let r = crate::repos::add_repo(
                &self.state.db,
                &p,
                &a.project,
                &a.url,
                a.name.as_deref(),
                a.defaultBranch.as_deref(),
            )
            .await;
            if r.is_ok() {
                crate::forge::sync::spawn_backfill(&self.state, &a.project, vec![a.url.clone()]);
            }
            typed(r)
        })
        .await
    }

    async fn repo_page(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: repo_page::Args,
        _z: repo_page::Authorized,
    ) -> Result<repo_page::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(crate::repos::page(
                    &self.state.db,
                    &p,
                    &a.project,
                    a.q.as_deref(),
                    &a.page,
                ))
                .await
                .map(|(items, next)| crate::paging::page_json(items, next)),
            )
        })
        .await
    }

    async fn code_search(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: code_search::Args,
        _z: code_search::Authorized,
    ) -> Result<code_search::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(crate::code_tools::search(
                    &self.state,
                    &p,
                    &a.project,
                    a.repo.as_deref(),
                    &a.query,
                    a.scope.as_deref(),
                    a.kind.as_deref(),
                    a.path.as_deref(),
                    a.limit,
                    a.expand.unwrap_or(false),
                ))
                .await,
            )
        })
        .await
    }

    async fn symbol_find(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: symbol_find::Args,
        _z: symbol_find::Authorized,
    ) -> Result<symbol_find::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(crate::code_tools::find(
                    &self.state,
                    &p,
                    &a.project,
                    a.repo.as_deref(),
                    &a.name,
                    a.kind.as_deref(),
                    a.path.as_deref(),
                    &a.page.unwrap_or_default(),
                ))
                .await,
            )
        })
        .await
    }

    async fn symbol_get(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: symbol_get::Args,
        _z: symbol_get::Authorized,
    ) -> Result<symbol_get::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(crate::code_tools::get(
                    &self.state,
                    &p,
                    &a.project,
                    a.repo.as_deref(),
                    &a.symbol,
                ))
                .await,
            )
        })
        .await
    }

    async fn code_neighbors(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: code_neighbors::Args,
        _z: code_neighbors::Authorized,
    ) -> Result<code_neighbors::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(crate::code_tools::neighbors(
                    &self.state,
                    &p,
                    &a.project,
                    a.repo.as_deref(),
                    &a.symbol,
                    a.direction.as_deref(),
                    a.rel.as_deref(),
                    a.depth,
                    &a.page.unwrap_or_default(),
                ))
                .await,
            )
        })
        .await
    }

    async fn code_path(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: code_path::Args,
        _z: code_path::Authorized,
    ) -> Result<code_path::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(crate::code_tools::path(
                    &self.state,
                    &p,
                    &a.project,
                    a.repo.as_deref(),
                    &a.from,
                    &a.to,
                    a.rel.as_deref(),
                    a.undirected.unwrap_or(false),
                    a.maxDepth,
                ))
                .await,
            )
        })
        .await
    }

    async fn file_outline(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: file_outline::Args,
        _z: file_outline::Authorized,
    ) -> Result<file_outline::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(crate::code_tools::outline(
                    &self.state,
                    &p,
                    &a.project,
                    a.repo.as_deref(),
                    &a.path,
                    &a.page.unwrap_or_default(),
                ))
                .await,
            )
        })
        .await
    }

    async fn code_explain(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: code_explain::Args,
        _z: code_explain::Authorized,
    ) -> Result<code_explain::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(crate::code_tools::explain(
                    &self.state,
                    &p,
                    &a.project,
                    a.repo.as_deref(),
                    a.target.as_deref(),
                ))
                .await,
            )
        })
        .await
    }

    async fn repo_index_page(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: repo_index_page::Args,
        _z: repo_index_page::Authorized,
    ) -> Result<repo_index_page::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(crate::code_tools::index_page(
                    &self.state,
                    &p,
                    &a.project,
                    &a.page.unwrap_or_default(),
                ))
                .await,
            )
        })
        .await
    }

    async fn repo_reindex(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: repo_reindex::Args,
        _z: repo_reindex::Authorized,
    ) -> Result<repo_reindex::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(crate::code_tools::reindex(
                    &self.state,
                    &p,
                    &a.project,
                    &a.repo,
                    a.full.unwrap_or(false),
                ))
                .await,
            )
        })
        .await
    }

    async fn repo_share(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: repo_share::Args,
        _z: repo_share::Authorized,
    ) -> Result<repo_share::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(crate::kg::access::share(
                    &self.state.db,
                    &p,
                    &a.repo_url,
                    &a.team,
                ))
                .await,
            )
        })
        .await
    }

    async fn repo_add_many(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: repo_add_many::Args,
        _z: repo_add_many::Authorized,
    ) -> Result<repo_add_many::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(crate::forge::pick::add_many(&self.state, &p, &a.project, &a.repos).await)
        })
        .await
    }

    async fn forge_repos(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: forge_repos::Args,
        _z: forge_repos::Authorized,
    ) -> Result<forge_repos::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                crate::forge::pick::list(
                    &self.state,
                    &p,
                    a.project.as_deref(),
                    a.query.as_deref(),
                    a.installation,
                    a.limit,
                )
                .await,
            )
        })
        .await
    }

    async fn repo_link(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: repo_link::Args,
        _z: repo_link::Authorized,
    ) -> Result<repo_link::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                crate::repos::link_repo(
                    &self.state.db,
                    &p,
                    &a.project,
                    &a.repo,
                    &a.on,
                    a.mode.as_deref(),
                )
                .await,
            )
        })
        .await
    }

    async fn repo_unlink(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: repo_unlink::Args,
        _z: repo_unlink::Authorized,
    ) -> Result<repo_unlink::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(crate::repos::unlink_repo(&self.state.db, &p, &a.project, &a.repo, &a.on).await)
        })
        .await
    }

    async fn repo_remove(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: repo_remove::Args,
        _z: repo_remove::Authorized,
    ) -> Result<repo_remove::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(crate::repos::remove_repo(&self.state.db, &p, &a.project, &a.name).await)
        })
        .await
    }

    async fn cook_set_repos(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: cook_set_repos::Args,
        _z: cook_set_repos::Authorized,
    ) -> Result<cook_set_repos::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                crate::repos::set_cook_repos(
                    &self.state.db,
                    &p,
                    a.cook.as_deref(),
                    &a.project,
                    &csv(&a.repos),
                )
                .await,
            )
        })
        .await
    }

    async fn station_register(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: station_register::Args,
        _z: station_register::Authorized,
    ) -> Result<station_register::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let db = &self.state.db;
            typed(
                stations::register(
                    db,
                    &p,
                    stations::NewStation {
                        cook: a.cook,
                        project: a.project,
                        runtime: a.runtime,
                        session: a.session,
                        directory: a.directory,
                        label: a.label,
                        repo: a.repo,
                        confined: a.confined,
                        fire: a.fire,
                    },
                )
                .await,
            )
        })
        .await
    }

    async fn what_now(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: what_now::Args,
        _z: what_now::Authorized,
    ) -> Result<what_now::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                crate::what_now::what_now(&self.state.db, &p, &a.project, a.station.as_deref())
                    .await,
            )
        })
        .await
    }

    async fn my_work(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: my_work::Args,
        _z: my_work::Authorized,
    ) -> Result<my_work::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(crate::my_work::my_work(&self.state.db, &p, a.project.as_deref()).await)
        })
        .await
    }

    async fn my_work_page(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: my_work_page::Args,
        _z: my_work_page::Authorized,
    ) -> Result<my_work_page::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(crate::my_work::page(
                    &self.state.db,
                    &p,
                    &a.section,
                    a.project.as_deref(),
                    &a.page,
                ))
                .await
                .map(|(items, next)| crate::paging::page_json(items, next)),
            )
        })
        .await
    }

    async fn my_work_question_page(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: my_work_question_page::Args,
        _z: my_work_question_page::Authorized,
    ) -> Result<my_work_question_page::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(crate::my_work::question_page(
                    &self.state.db,
                    &p,
                    a.project.as_deref(),
                    a.pool.unwrap_or(false),
                    &a.page,
                ))
                .await
                .map(|(items, next)| crate::paging::page_json(items, next)),
            )
        })
        .await
    }

    async fn my_work_review_page(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: my_work_review_page::Args,
        _z: my_work_review_page::Authorized,
    ) -> Result<my_work_review_page::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(crate::my_work::review_page(
                    &self.state.db,
                    &p,
                    a.project.as_deref(),
                    &a.page,
                ))
                .await
                .map(|(items, next)| crate::paging::page_json(items, next)),
            )
        })
        .await
    }

    async fn my_work_comment_page(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: my_work_comment_page::Args,
        _z: my_work_comment_page::Authorized,
    ) -> Result<my_work_comment_page::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(crate::my_work::comment_page(
                    &self.state.db,
                    &p,
                    a.project.as_deref(),
                    &a.page,
                ))
                .await
                .map(|(items, next)| crate::paging::page_json(items, next)),
            )
        })
        .await
    }

    async fn set_pot_guide(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: set_pot_guide::Args,
        _z: set_pot_guide::Authorized,
    ) -> Result<set_pot_guide::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(crate::what_now::set_guide(&self.state.db, &p, &a.project, &a.guide).await)
        })
        .await
    }

    async fn station_page(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: station_page::Args,
        _z: station_page::Authorized,
    ) -> Result<station_page::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(stations::page(
                    &self.state.db,
                    &p,
                    a.project.as_deref(),
                    a.cook.as_deref(),
                    a.kind.as_deref(),
                    a.live,
                    a.q.as_deref(),
                    a.fire.as_deref(),
                    &a.page.unwrap_or_default(),
                ))
                .await
                .map(|(items, next)| crate::paging::page_json(items, next)),
            )
        })
        .await
    }

    async fn station_remove(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: station_remove::Args,
        _z: station_remove::Authorized,
    ) -> Result<station_remove::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let db = &self.state.db;
            typed(stations::remove(db, &p, &a.id).await)
        })
        .await
    }

    async fn activity_record(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: activity_record::Args,
        _z: activity_record::Authorized,
    ) -> Result<activity_record::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                activity::record(
                    &self.state.db,
                    &p,
                    activity::Record {
                        runtime: a.runtime,
                        session: a.session,
                        tool: a.tool,
                        files: a.files,
                        checkpoint: a.checkpoint,
                        summary: a.summary,
                    },
                )
                .await,
            )
        })
        .await
    }

    async fn activity_page(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: activity_page::Args,
        _z: activity_page::Authorized,
    ) -> Result<activity_page::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(activity::page(
                    &self.state.db,
                    &p,
                    &a.project,
                    a.station.as_deref(),
                    a.task.as_deref(),
                    a.cook.as_deref(),
                    &a.page.unwrap_or_default(),
                ))
                .await
                .map(|(items, next)| crate::paging::page_json(items, next)),
            )
        })
        .await
    }

    async fn review_request(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: review_request::Args,
        _z: review_request::Authorized,
    ) -> Result<review_request::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                reviews::request(
                    &self.state.db,
                    &p,
                    &a.task,
                    a.reviewer.as_deref(),
                    a.note.as_deref(),
                )
                .await,
            )
        })
        .await
    }

    async fn review_verdict(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: review_verdict::Args,
        _z: review_verdict::Authorized,
    ) -> Result<review_verdict::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                reviews::give(
                    &self.state.db,
                    &p,
                    a.id.as_deref(),
                    a.task.as_deref(),
                    &a.verdict,
                    a.body.as_deref(),
                )
                .await,
            )
        })
        .await
    }

    async fn review_page(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: review_page::Args,
        _z: review_page::Authorized,
    ) -> Result<review_page::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(reviews::page(
                    &self.state.db,
                    &p,
                    &a.project,
                    a.mine.unwrap_or(false),
                    a.state.as_deref(),
                    a.task.as_deref(),
                    &a.page.unwrap_or_default(),
                ))
                .await
                .map(|(items, next)| crate::paging::page_json(items, next)),
            )
        })
        .await
    }

    async fn review_cancel(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: review_cancel::Args,
        _z: review_cancel::Authorized,
    ) -> Result<review_cancel::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(reviews::cancel(&self.state.db, &p, &a.id).await)
        })
        .await
    }

    async fn question_ask(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: question_ask::Args,
        _z: question_ask::Authorized,
    ) -> Result<question_ask::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let db = &self.state.db;
            typed(
                questions::ask(
                    db,
                    &p,
                    questions::Ask {
                        project: a.project,
                        title: a.title,
                        description: a.description,
                        body: a.question,
                        kind: a.kind,
                        choices: a.choices.map(serde_json::Value::String),
                        options: lines(&a.options),
                        allow_other: a.allowOther.unwrap_or(false),
                        min: a.min,
                        max: a.max,
                        task: a.task,
                        to: a.to,
                        wait: a.wait.unwrap_or(false),
                        station: a.station,
                        blocks: a.blocks.unwrap_or(false),
                    },
                )
                .await,
            )
        })
        .await
    }

    async fn question_page(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: question_page::Args,
        _z: question_page::Authorized,
    ) -> Result<question_page::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(questions::page(
                    &self.state.db,
                    &p,
                    &a.project,
                    a.status.as_deref(),
                    a.q.as_deref(),
                    &a.page.unwrap_or_default(),
                ))
                .await
                .map(|(items, next)| crate::paging::page_json(items, next)),
            )
        })
        .await
    }

    async fn question_mine_page(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: question_mine_page::Args,
        _z: question_mine_page::Authorized,
    ) -> Result<question_mine_page::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(questions::mine_page(
                    &self.state.db,
                    &p,
                    a.status.as_deref(),
                    a.project.as_deref(),
                    &a.page.unwrap_or_default(),
                ))
                .await
                .map(|(items, next)| crate::paging::page_json(items, next)),
            )
        })
        .await
    }

    async fn question_get(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: question_get::Args,
        _z: question_get::Authorized,
    ) -> Result<question_get::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let db = &self.state.db;
            typed(questions::get(db, &p, &a.id).await)
        })
        .await
    }

    async fn question_pick(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: question_pick::Args,
        _z: question_pick::Authorized,
    ) -> Result<question_pick::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let db = &self.state.db;
            typed(questions::pick(db, &p, a.project.as_deref()).await)
        })
        .await
    }

    async fn question_answer(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: question_answer::Args,
        _z: question_answer::Authorized,
    ) -> Result<question_answer::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let db = &self.state.db;
            typed(
                questions::answer(
                    db,
                    &p,
                    &a.id,
                    questions::Reply {
                        choices: a.choices.map(serde_json::Value::String),
                        text: a.text,
                        answer: a.answer,
                    },
                    false,
                )
                .await,
            )
        })
        .await
    }

    async fn question_release(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: question_release::Args,
        _z: question_release::Authorized,
    ) -> Result<question_release::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let db = &self.state.db;
            typed(questions::release(db, &p, &a.id).await)
        })
        .await
    }

    async fn question_note(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: question_note::Args,
        _z: question_note::Authorized,
    ) -> Result<question_note::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let db = &self.state.db;
            typed(questions::note(db, &p, &a.id, &a.note).await)
        })
        .await
    }

    async fn question_link(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: question_link::Args,
        _z: question_link::Authorized,
    ) -> Result<question_link::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                crate::question_links::link(
                    &self.state.db,
                    &p,
                    &a.question,
                    &a.task,
                    a.blocks.unwrap_or(false),
                )
                .await,
            )
        })
        .await
    }

    async fn question_unlink(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: question_unlink::Args,
        _z: question_unlink::Authorized,
    ) -> Result<question_unlink::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(crate::question_links::unlink(&self.state.db, &p, &a.question, &a.task).await)
        })
        .await
    }

    async fn question_dismiss(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: question_dismiss::Args,
        _z: question_dismiss::Authorized,
    ) -> Result<question_dismiss::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let db = &self.state.db;
            typed(
                questions::answer(
                    db,
                    &p,
                    &a.id,
                    questions::Reply::plain(a.reason.as_deref().unwrap_or("")),
                    true,
                )
                .await,
            )
        })
        .await
    }

    async fn file_create_upload(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: file_create_upload::Args,
        _z: file_create_upload::Authorized,
    ) -> Result<file_create_upload::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let (db, st) = (&self.state.db, &self.state);
            typed(
                files::create_upload(
                    db,
                    st,
                    &p,
                    files::NewFile {
                        project: a.project,
                        name: a.name,
                        content_type: a.contentType,
                        size: Some(a.size),
                        task: a.task,
                        question: a.question,
                    },
                )
                .await,
            )
        })
        .await
    }

    async fn file_upload_inline(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: file_upload_inline::Args,
        _z: file_upload_inline::Authorized,
    ) -> Result<file_upload_inline::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let (db, st) = (&self.state.db, &self.state);
            typed(
                files::upload_inline(
                    db,
                    st,
                    &p,
                    files::NewFile {
                        project: a.project,
                        name: a.name,
                        content_type: a.contentType,
                        size: None,
                        task: a.task,
                        question: a.question,
                    },
                    &a.contentBase64,
                )
                .await,
            )
        })
        .await
    }

    async fn file_get(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: file_get::Args,
        _z: file_get::Authorized,
    ) -> Result<file_get::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let (db, st) = (&self.state.db, &self.state);
            typed(files::get(db, st, &p, &a.id).await)
        })
        .await
    }

    async fn file_page(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: file_page::Args,
        _z: file_page::Authorized,
    ) -> Result<file_page::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let (db, st) = (&self.state.db, &self.state);
            typed(
                Box::pin(files::page(
                    db,
                    st,
                    &p,
                    &a.project,
                    a.task.as_deref(),
                    a.question.as_deref(),
                    a.status.as_deref(),
                    a.q.as_deref(),
                    &a.page.unwrap_or_default(),
                ))
                .await
                .map(|(items, next)| crate::paging::page_json(items, next)),
            )
        })
        .await
    }

    async fn file_delete(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: file_delete::Args,
        _z: file_delete::Authorized,
    ) -> Result<file_delete::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            let (db, st) = (&self.state.db, &self.state);
            typed(files::delete(db, st, &p, &a.id).await)
        })
        .await
    }

    async fn pass_post(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: pass_post::Args,
        _z: pass_post::Authorized,
    ) -> Result<pass_post::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                pass::post(
                    &self.state.db,
                    &p,
                    pass::Post {
                        project: a.project,
                        body: a.message,
                        to: a.to,
                        task: a.task,
                        from_owner: a.fromOwner.unwrap_or(false),
                        broadcast: a.broadcast.unwrap_or(false),
                        station: a.station,
                    },
                )
                .await,
            )
        })
        .await
    }

    async fn pass_read(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: pass_read::Args,
        _z: pass_read::Authorized,
    ) -> Result<pass_read::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                pass::read(
                    &self.state.db,
                    &p,
                    &a.project,
                    a.chef.as_deref(),
                    a.after,
                    a.limit,
                    a.before,
                )
                .await,
            )
        })
        .await
    }

    async fn pass_conversation_page(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: pass_conversation_page::Args,
        _z: pass_conversation_page::Authorized,
    ) -> Result<pass_conversation_page::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(pass::conversation_page(
                    &self.state.db,
                    &p,
                    &a.project,
                    a.q.as_deref(),
                    a.unread,
                    &a.page,
                ))
                .await
                .map(|(items, next)| crate::paging::page_json(items, next)),
            )
        })
        .await
    }

    async fn usage_cook_page(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: usage_cook_page::Args,
        _z: usage_cook_page::Authorized,
    ) -> Result<usage_cook_page::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(crate::usage::cook_page(
                    &self.state.db,
                    &p,
                    a.project.as_deref(),
                    a.days,
                    a.q.as_deref(),
                    &a.page.unwrap_or_default(),
                ))
                .await
                .map(|(items, next)| crate::paging::page_json(items, next)),
            )
        })
        .await
    }

    async fn usage_report(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: usage_report::Args,
        _z: usage_report::Authorized,
    ) -> Result<usage_report::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                crate::usage::report(
                    &self.state.db,
                    &p,
                    a.project.as_deref(),
                    a.cook.as_deref(),
                    a.days,
                )
                .await,
            )
        })
        .await
    }

    async fn saved_view_page(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: saved_view_page::Args,
        _z: saved_view_page::Authorized,
    ) -> Result<saved_view_page::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(views::saved_page(
                    &self.state.db,
                    &p,
                    &a.project,
                    a.q.as_deref(),
                    &a.page.unwrap_or_default(),
                ))
                .await
                .map(|(items, next)| crate::paging::page_json(items, next)),
            )
        })
        .await
    }

    async fn view_save(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: view_save::Args,
        _z: view_save::Authorized,
    ) -> Result<view_save::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                views::save(
                    &self.state.db,
                    &p,
                    views::Save {
                        project: a.project,
                        name: a.name,
                        key: a.key,
                        description: a.description,
                        layout: a.layout,
                        where_sql: a.r#where,
                        order_sql: a.orderBy,
                    },
                )
                .await,
            )
        })
        .await
    }

    async fn view_delete(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: view_delete::Args,
        _z: view_delete::Authorized,
    ) -> Result<view_delete::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(views::delete(&self.state.db, &p, &a.project, &a.key).await)
        })
        .await
    }

    async fn view_page(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: view_page::Args,
        _z: view_page::Authorized,
    ) -> Result<view_page::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(views::page(
                    &self.state.db,
                    &p,
                    &a.project,
                    a.key.as_deref(),
                    a.r#where.as_deref(),
                    a.orderBy.as_deref(),
                    &views::Chips {
                        label: a.label.as_deref(),
                        menu: a.menu.as_deref(),
                        repo: a.repo.as_deref(),
                        owner: a.owner.as_deref(),
                        holder: a.holder.as_deref(),
                        q: a.q.as_deref(),
                        bucket: a.bucket.as_deref(),
                    },
                    &a.page.unwrap_or_default(),
                ))
                .await
                .map(|(items, next)| crate::paging::page_json(items, next)),
            )
        })
        .await
    }

    async fn cloud_connect(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: cloud_connect::Args,
        _z: cloud_connect::Authorized,
    ) -> Result<cloud_connect::Output, CratestackError> {
        Box::pin(async move {
        let p = principal(ctx)?;
        let st = &self.state;
        let r = match (
            a.code.as_deref().map(str::trim).filter(|c| !c.is_empty()),
            a.test.unwrap_or(false),
        ) {
            (Some(code), true) => connect::test(st, &p, code).await,
            (Some(code), false) => connect::status(st, &p, code).await,
            (None, _) => match a.kind.as_deref() {
                Some(k) => connect::open(st, &p, a.cook.as_deref(), k, a.projects.as_deref()).await,
                None => Err(Error::Invalid(
                    "kind is required to open a setup: claude-routine, github-comment, webhook, coder or devin"
                        .into(),
                )),
            },
        };
        typed(r)
        })
        .await
    }

    async fn cloud_connect_save(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: cloud_connect_save::Args,
        _z: cloud_connect_save::Authorized,
    ) -> Result<cloud_connect_save::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                connect::save(
                    &self.state,
                    &p,
                    &a.code,
                    connect::Save {
                        url: a.url,
                        token: a.token,
                        secret: a.secret,
                        repo: a.repo,
                        issue: a.issue,
                        mention: a.mention,
                        template: a.template,
                        preset: a.preset,
                        owner: a.owner,
                        organization: a.organization,
                        workspace: a.workspace,
                    },
                )
                .await,
            )
        })
        .await
    }

    async fn station_start(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: station_start::Args,
        _z: station_start::Authorized,
    ) -> Result<station_start::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                stations::start(
                    &self.state.db,
                    &p,
                    stations::Start {
                        cook: a.cook,
                        project: a.project,
                        task: a.task,
                        prompt: a.prompt,
                        directory: a.directory,
                        label: a.label,
                    },
                )
                .await,
            )
        })
        .await
    }

    async fn station_set_main(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: station_set_main::Args,
        _z: station_set_main::Authorized,
    ) -> Result<station_set_main::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(stations::set_main(&self.state.db, &p, &a.id, a.main.unwrap_or(true)).await)
        })
        .await
    }

    async fn station_set_fire(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: station_set_fire::Args,
        _z: station_set_fire::Authorized,
    ) -> Result<station_set_fire::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(stations::set_fire(
                    &self.state.db,
                    &p,
                    &a.id,
                    a.fire.as_deref(),
                ))
                .await,
            )
        })
        .await
    }

    async fn worker_pool_create(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: worker_pool_create::Args,
        _z: worker_pool_create::Authorized,
    ) -> Result<worker_pool_create::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(crate::workers::create_pool(
                    &self.state.db,
                    &p,
                    crate::workers::NewPool {
                        name: a.name,
                        team: a.team,
                        pot: a.pot,
                        public_key: a.public_key,
                        agent_kind: a.agent_kind,
                        name_prefix: a.name_prefix,
                        max_workers: a.max_workers,
                        max_leases: a.max_leases,
                    },
                ))
                .await,
            )
        })
        .await
    }

    async fn worker_pool_page(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: worker_pool_page::Args,
        _z: worker_pool_page::Authorized,
    ) -> Result<worker_pool_page::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(crate::workers::pool_page(
                    &self.state.db,
                    &p,
                    &a.page.unwrap_or_default(),
                ))
                .await
                .map(|(items, next)| crate::paging::page_json(items, next)),
            )
        })
        .await
    }

    async fn worker_pool_delete(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: worker_pool_delete::Args,
        _z: worker_pool_delete::Authorized,
    ) -> Result<worker_pool_delete::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(crate::workers::delete_pool(
                    &self.state.db,
                    &p,
                    &a.name,
                    a.force.unwrap_or(false),
                ))
                .await,
            )
        })
        .await
    }

    async fn worker_page(
        &self,
        _db: &Db,
        ctx: &CratestackContext,
        a: worker_page::Args,
        _z: worker_page::Authorized,
    ) -> Result<worker_page::Output, CratestackError> {
        Box::pin(async move {
            let p = principal(ctx)?;
            typed(
                Box::pin(crate::workers::worker_page(
                    &self.state.db,
                    &p,
                    a.pool.as_deref(),
                    &a.page.unwrap_or_default(),
                ))
                .await
                .map(|(items, next)| crate::paging::page_json(items, next)),
            )
        })
        .await
    }
}
