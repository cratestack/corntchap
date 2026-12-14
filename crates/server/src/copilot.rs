//! Waking a cook that runs as a GitHub Copilot Coding Agent task: the `github-copilot` cloud
//! wake target.
//!
//! A cook is a chef, independent of any single repository or issue: the target stores only auth
//! (and optional `model`, `custom_agent`, `api_url`, or fallback `repo`). At wake time corntchap
//! resolves `{owner}/{repo}` and `base_ref` dynamically from the eligible ready task's `repos` and
//! the pot's `project_repos`.
//!
//! What was verified about GitHub's Copilot Coding Agent Tasks REST API (docs.github.com):
//!
//! - VERIFIED, create: `POST {api}/agents/repos/{owner}/{repo}/tasks` with headers
//!   `Accept: application/vnd.github+json`, `X-GitHub-Api-Version: 2022-11-28`, and
//!   `Authorization: Bearer <token>` (user-to-server token: fine-grained PAT or GitHub App
//!   user-to-server OAuth token; installation access tokens are not supported). JSON body:
//!   `prompt` (required), optional `base_ref`, `model`, `custom_agent`, `create_pull_request`.
//!   Answers `201 Created` with `id` (UUID) and `url` (API URL).
//! - ASSUMED: when the response omits `html_url`, the task's web page is
//!   `https://{web_host}/{owner}/{repo}/agents/tasks/{id}`, kept only when `safe_session_url`
//!   accepts it. HTTP 429 honours `Retry-After` (default 120s).

use std::collections::HashSet;

use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    cloud::{Delivered, Failed, WakeText, cut},
    state::AppState,
    stations::RunStation,
};

/// GitHub's public REST API host.
pub const DEFAULT_URL: &str = "https://api.github.com";

/// GitHub API version header sent on Copilot coding agent requests.
const API_VERSION: &str = "2022-11-28";

/// What goes in front of the prompt sent to Copilot's coding agent.
pub const COPILOT_PROMPT: &str = concat!(
    crate::cloud::cloud_contract!(),
    " The corntchap MCP server is configured for this repository or organization. Each wake starts a new Copilot coding agent session on the target repository."
);

/// Limit on the prompt sent in one task request.
const MAX_TEXT: usize = 60_000;

fn fail(error: impl Into<String>) -> Failed {
    Failed {
        error: error.into(),
        retry_after: None,
        withheld: false,
    }
}

/// The git host (`project_repos.norm_url` prefix) that corresponds to `api_url`.
pub fn expected_git_host(api_url: &str) -> String {
    let Ok(u) = url::Url::parse(api_url.trim()) else {
        return "github.com".into();
    };
    match u.host_str().map(str::to_ascii_lowercase).as_deref() {
        None | Some("api.github.com" | "127.0.0.1" | "localhost") => "github.com".into(),
        Some(h) => h.to_string(),
    }
}

/// The web origin corresponding to `api_url`, for building task session links.
pub fn web_origin(api_url: &str) -> Option<String> {
    let u = url::Url::parse(api_url.trim()).ok()?;
    let host = u.host_str()?.to_ascii_lowercase();
    if matches!(host.as_str(), "api.github.com" | "127.0.0.1" | "localhost") {
        Some("https://github.com".into())
    } else {
        Some(format!("https://{host}"))
    }
}

/// Extract `owner/repo` from a normalized repository URL (`host/owner/repo`) when its host
/// matches `expected_host`.
pub fn owner_repo_from_norm_url(norm_url: &str, expected_host: &str) -> Option<String> {
    let mut parts = norm_url.trim().split('/');
    let host = parts.next()?;
    let owner = parts.next()?;
    let repo = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if !host.eq_ignore_ascii_case(expected_host) {
        return None;
    }
    let valid = |s: &str| {
        !s.is_empty() && !s.contains(|c: char| c.is_whitespace() || matches!(c, '?' | '#' | ':'))
    };
    (valid(owner) && valid(repo)).then(|| format!("{owner}/{repo}"))
}

fn non_empty_str<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v[key].as_str().map(str::trim).filter(|s| !s.is_empty())
}

/// Pick `(owner/repo, default_branch)` for this wake:
/// 1. For work wakes, the highest-priority eligible ready task naming a GitHub repository in `project_repos`.
/// 2. Otherwise (task names no repo, or direct pass message), the pot's GitHub repositories
///    (preferring those inside `cook_repos` when the cook is scoped).
/// 3. Finally, an optional fallback `repo` stored on the target config.
async fn resolve_repo(
    db: &sqlx::PgPool,
    target: Option<Uuid>,
    agent: &str,
    project_key: &str,
    config: &Value,
    is_work: bool,
) -> Result<Option<(String, Option<String>)>, sqlx::Error> {
    let api_url = non_empty_str(config, "api_url").unwrap_or(DEFAULT_URL);
    let host = expected_git_host(api_url);

    if project_key != "-" {
        let ids: Option<(Uuid, Uuid)> = sqlx::query_as(
            "select a.id, pr.id from principals a, projects pr
             where a.name = lower($1) and a.kind = 'agent' and pr.key = upper($2)",
        )
        .bind(agent)
        .bind(project_key)
        .fetch_optional(db)
        .await?;

        if let Some((agent_id, project_id)) = ids {
            let pot_repos: Vec<(String, String, Option<String>)> = sqlx::query_as(
                "select name, norm_url, default_branch from project_repos
                 where project_id = $1
                 order by seq asc, name asc",
            )
            .bind(project_id)
            .fetch_all(db)
            .await?;

            if is_work {
                let target_labels: Option<Vec<String>> = match target {
                    Some(tid) => {
                        sqlx::query_scalar(
                            "select coalesce(labels, '{}') from wake_targets where id = $1",
                        )
                        .bind(tid)
                        .fetch_optional(db)
                        .await?
                    }
                    None => None,
                };
                let task_sql = format!(
                    "select coalesce(t.repos, '{{}}') from tasks t
                     where t.project_id = $1
                       and (t.status = 'open' or (t.status = 'claimed' and t.lease_expires_at < now()))
                       and not exists (select 1 from task_deps d join tasks dt on dt.id = d.depends_on where d.task_id = t.id and dt.status not in ('done','cancelled'))
                       and not exists (select 1 from tasks sc where sc.parent_id = t.id and sc.status not in ('done','cancelled'))
                       and not exists (select 1 from question_links ql join questions qq on qq.id = ql.question_id where ql.task_id = t.id and ql.blocks and qq.status = 'open')
                       and ($2::text[] is null or cardinality($2::text[]) = 0 or t.labels && $2::text[])
                       and {scope}
                       and {takeable}
                       and not ({given_back})
                     order by t.priority desc, t.number asc",
                    scope = crate::repos::scope_sql("$3"),
                    takeable = crate::service::takeable_sql("$3"),
                    given_back = crate::service::given_back_sql("$3"),
                );
                let task_repos_list: Vec<Vec<String>> =
                    sqlx::query_scalar(sqlx::AssertSqlSafe(task_sql))
                        .bind(project_id)
                        .bind(target_labels)
                        .bind(agent_id)
                        .fetch_all(db)
                        .await?;

                for task_repos in task_repos_list {
                    for alias in task_repos {
                        if let Some((_, norm_url, branch)) =
                            pot_repos.iter().find(|(name, _, _)| *name == alias)
                            && let Some(owner_repo) = owner_repo_from_norm_url(norm_url, &host)
                        {
                            return Ok(Some((owner_repo, branch.clone())));
                        }
                    }
                }
            }

            let scoped: Vec<String> = sqlx::query_scalar(
                "select coalesce(repos, '{}') from cook_repos where agent_id = $1 and project_id = $2",
            )
            .bind(agent_id)
            .bind(project_id)
            .fetch_optional(db)
            .await?
            .unwrap_or_default();

            if !scoped.is_empty() {
                let allowed: HashSet<&str> = scoped.iter().map(String::as_str).collect();
                for (name, norm_url, branch) in &pot_repos {
                    if allowed.contains(name.as_str())
                        && let Some(owner_repo) = owner_repo_from_norm_url(norm_url, &host)
                    {
                        return Ok(Some((owner_repo, branch.clone())));
                    }
                }
            }

            for (_, norm_url, branch) in &pot_repos {
                if let Some(owner_repo) = owner_repo_from_norm_url(norm_url, &host) {
                    return Ok(Some((owner_repo, branch.clone())));
                }
            }
        }
    }

    if let Some(repo) = non_empty_str(config, "repo") {
        return Ok(Some((repo.to_string(), None)));
    }
    Ok(None)
}

async fn withhold_no_repo(db: &sqlx::PgPool, agent: &str, project_key: &str) {
    if project_key == "-" {
        return;
    }
    let Ok(Some((agent_id, project_id))) = sqlx::query_as::<_, (Uuid, Uuid)>(
        "select a.id, pr.id from principals a, projects pr
         where a.name = lower($1) and a.kind = 'agent' and pr.key = upper($2)",
    )
    .bind(agent)
    .bind(project_key)
    .fetch_optional(db)
    .await
    else {
        return;
    };
    let text = format!(
        "{agent} was not woken in {project_key}: no GitHub repository is attached to pot {project_key} (and no fallback repo is set on its github-copilot target). Add a GitHub repository to {project_key}."
    );
    if let Ok(mut tx) = db.begin().await {
        let d =
            crate::restaurant::Decision::new(Some(project_id), "wake.withheld", "no_repo", text)
                .cook(agent, agent_id)
                .keyed("no_repo");
        if crate::restaurant::decide(&mut tx, d).await.is_ok() {
            let _ = tx.commit().await;
        }
    }
}

/// Send one wake to a GitHub Copilot coding agent target by starting a task on the resolved
/// repository.
pub async fn deliver(
    state: &AppState,
    target: Option<Uuid>,
    config: &Value,
    agent: &str,
    project: &str,
    text: &WakeText,
    _station: Option<&RunStation>,
) -> Result<Delivered, Failed> {
    let base = non_empty_str(config, "api_url")
        .unwrap_or(DEFAULT_URL)
        .trim_end_matches('/')
        .to_string();
    let token = non_empty_str(config, "token")
        .or_else(|| non_empty_str(config, "access_token"))
        .ok_or_else(|| fail("missing token"))?;

    let is_work = text.meta["reasons"]
        .as_array()
        .is_some_and(|r| r.iter().any(|x| x == "work"));

    let resolved = resolve_repo(&state.db, target, agent, project, config, is_work)
        .await
        .map_err(|e| fail(format!("resolving repository: {e}")))?;

    let Some((owner_repo, base_ref)) = resolved else {
        withhold_no_repo(&state.db, agent, project).await;
        return Err(Failed {
            error: format!(
                "no GitHub repository found for pot {project} (add a GitHub repo to the pot or set a fallback repo on the target)"
            ),
            retry_after: None,
            withheld: true,
        });
    };

    let prompt = cut(
        &format!("{COPILOT_PROMPT}\n\n{}", cut(&text.full, MAX_TEXT)),
        MAX_TEXT,
    );
    let mut body = json!({
        "prompt": prompt,
        "create_pull_request": true,
    });
    if let Some(branch) = base_ref.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        body["base_ref"] = json!(branch);
    }
    if let Some(model) = non_empty_str(config, "model") {
        body["model"] = json!(model);
    }
    if let Some(custom_agent) = non_empty_str(config, "custom_agent") {
        body["custom_agent"] = json!(custom_agent);
    }

    let resp = state
        .http
        .post(format!("{base}/agents/repos/{owner_repo}/tasks"))
        .bearer_auth(token)
        .header("accept", "application/vnd.github+json")
        .header("x-github-api-version", API_VERSION)
        .json(&body)
        .send()
        .await
        .map_err(|e| fail(format!("GitHub Copilot: {}", e.without_url())))?;

    let status = resp.status();
    if status.is_success() {
        let v: Value = resp.json().await.unwrap_or(Value::Null);
        let session_id = v["id"].as_str().map(String::from);
        let candidate_url = v["html_url"].as_str().map(String::from).or_else(|| {
            session_id.as_deref().and_then(|id| {
                web_origin(&base).map(|w| format!("{w}/{owner_repo}/agents/tasks/{id}"))
            })
        });
        let session_url = candidate_url
            .as_deref()
            .and_then(|u| crate::stations::safe_session_url("github-copilot", u));
        return Ok(Delivered {
            status: status.as_u16(),
            session_url,
            session_id,
            station: None,
            chars: prompt.chars().count(),
        });
    }

    let retry_after = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(std::time::Duration::from_secs)
        .or((status.as_u16() == 429).then(|| std::time::Duration::from_secs(120)));
    let detail = resp.text().await.unwrap_or_default();
    Err(Failed {
        error: format!("GitHub Copilot: HTTP {status}: {}", cut(&detail, 300)),
        retry_after,
        withheld: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_owner_repo_from_norm_url() {
        assert_eq!(
            owner_repo_from_norm_url("github.com/Acme/Shop", "github.com"),
            Some("Acme/Shop".into())
        );
        assert_eq!(
            owner_repo_from_norm_url("gitlab.com/acme/shop", "github.com"),
            None
        );
        assert_eq!(
            owner_repo_from_norm_url("github.com/acme/shop/extra", "github.com"),
            None
        );
        assert_eq!(
            owner_repo_from_norm_url("github.com/acme", "github.com"),
            None
        );
        assert_eq!(
            owner_repo_from_norm_url("ghe.internal/team/app", "ghe.internal"),
            Some("team/app".into())
        );
    }

    #[test]
    fn derives_expected_host_and_web_origin() {
        assert_eq!(expected_git_host("https://api.github.com"), "github.com");
        assert_eq!(expected_git_host("http://127.0.0.1:8080"), "github.com");
        assert_eq!(expected_git_host("http://localhost:9000"), "github.com");
        assert_eq!(
            expected_git_host("https://ghe.example.com/api/v3"),
            "ghe.example.com"
        );

        assert_eq!(
            web_origin("https://api.github.com"),
            Some("https://github.com".into())
        );
        assert_eq!(
            web_origin("http://127.0.0.1:12345"),
            Some("https://github.com".into())
        );
        assert_eq!(
            web_origin("https://ghe.example.com/api/v3"),
            Some("https://ghe.example.com".into())
        );
    }
}
