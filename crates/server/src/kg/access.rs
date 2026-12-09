//! Who may read which repository's graph (docs/plans/knowledge-graph.md, section 1). The graph itself (`kg_repos`)
//! is shared by every pot with the same `norm_url`, indexed once, but reading it takes two things:
//!
//! 1. a pot the caller can see that has the repository (found by the pot's alias), and
//! 2. that pot's team may read the graph: the repository is `public` (an anonymous GitHub `GET /repos/{owner}/{name}`
//!    said so at the last index), or the team is in `kg_repo_teams` (the team of the first pot that added it, and
//!    the teams a super-admin shared it with: [`share`]).
//!
//! A pot of another team that adds a private repository the instance's GitHub App covers gets `denied`: its tools
//! answer "belongs to another team" and its repository index shows `no_access`.

use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::{
    error::{Error, Result},
    service::project_by_key,
    state::Principal,
};

/// What a pot of another team is told about a private graph it may not read.
pub const DENIED: &str = "this repository's graph belongs to another team: only a super-admin can share it with yours (share_repo_index)";

/// SQL: may the team `team` (an expression) read the graph of the `kg_repos` row aliased `k`?
pub fn readable_sql(k: &str, team: &str) -> String {
    format!(
        "({k}.public or exists (select 1 from kg_repo_teams rt where rt.repo_id = {k}.id and rt.team_id = {team}))"
    )
}

/// One repository of a pot the caller can see.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeScope {
    pub project: Uuid,
    /// The pot's team: whose access the graph is checked against.
    pub team: Uuid,
    /// The pot's key.
    pub key: String,
    /// The repository's alias in the pot.
    pub alias: String,
    pub norm_url: String,
    /// `kg_repos.id` of a graph this pot may read; None: the graph does not exist yet (the repository was never
    /// queued) or `denied`.
    pub repo: Option<Uuid>,
    /// The graph exists and belongs to another team (the repository is private).
    pub denied: bool,
}

impl CodeScope {
    /// `NotFound` for a repository whose graph this pot may not read.
    pub fn require_readable(&self) -> Result<()> {
        if self.denied {
            Err(Error::NotFound(format!(
                "repository {} of pot {}: {DENIED}",
                self.alias, self.key
            )))
        } else {
            Ok(())
        }
    }
}

/// Every repository of the pot, first added first. A pot the caller cannot see is `NotFound`.
pub async fn scopes(c: &mut PgConnection, p: &Principal, project: &str) -> Result<Vec<CodeScope>> {
    let pr = project_by_key(c, p, &project.trim().to_uppercase()).await?;
    let sql = format!(
        "select r.name, r.norm_url, k.id, coalesce({}, false)
           from project_repos r left join kg_repos k on k.norm_url = r.norm_url
          where r.project_id = $1
          order by r.seq",
        readable_sql("k", "$2")
    );
    let rows: Vec<(String, String, Option<Uuid>, bool)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(pr.id)
        .bind(pr.team_id)
        .fetch_all(&mut *c)
        .await?;
    Ok(rows
        .into_iter()
        .map(|(alias, norm_url, graph, readable)| CodeScope {
            project: pr.id,
            team: pr.team_id,
            key: pr.key.clone(),
            alias,
            norm_url,
            denied: graph.is_some() && !readable,
            repo: graph.filter(|_| readable),
        })
        .collect())
}

/// The repository `repo` (an alias) of the pot; left out: the pot's only repository. A repository the pot does not
/// have is `NotFound`, whether or not another pot has it; with several repositories and none named the error lists them.
/// The scope may be `denied`: see [`CodeScope::require_readable`].
pub async fn scope(
    c: &mut PgConnection,
    p: &Principal,
    project: &str,
    repo: Option<&str>,
) -> Result<CodeScope> {
    let mut all = scopes(c, p, project).await?;
    let key = project.trim().to_uppercase();
    let at = pick(all.iter().map(|s| s.alias.as_str()), &key, repo)?;
    Ok(all.swap_remove(at))
}

/// `share_repo_index` (super-admins): lets `team` read the graph of `repo_url` (a url or `host/owner/name`). The graph
/// must exist: some pot added the repository. Returns the teams that may read it now.
pub async fn share(db: &PgPool, p: &Principal, repo_url: &str, team: &str) -> Result<Value> {
    crate::roles::require_super_admin(p, "share a repository's code graph with a team")?;
    let norm = crate::repos::normalize_git_url(repo_url);
    let team = team.trim();
    let mut tx = db.begin().await?;
    let repo: Option<(Uuid, bool)> =
        sqlx::query_as("select id, public from kg_repos where norm_url = $1")
            .bind(&norm)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((repo, public)) = repo else {
        return Err(Error::NotFound(format!(
            "no code graph for {norm}: no pot has added that repository"
        )));
    };
    let team_id: Uuid = sqlx::query_scalar("select id from teams where name = $1")
        .bind(team)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| Error::NotFound(format!("team {team} not found")))?;
    let added = sqlx::query(
        "insert into kg_repo_teams (repo_id, team_id) values ($1, $2) on conflict do nothing",
    )
    .bind(repo)
    .bind(team_id)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        > 0;
    let teams: Vec<String> = sqlx::query_scalar(
        "select t.name from kg_repo_teams rt join teams t on t.id = rt.team_id where rt.repo_id = $1 order by t.name",
    )
    .bind(repo)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(json!({"repo": norm, "team": team, "added": added, "public": public, "teams": teams}))
}

/// Which of the pot's aliases `repo` names (the position); pure, so the error texts are unit tested.
pub fn pick<'a>(
    aliases: impl Iterator<Item = &'a str>,
    key: &str,
    repo: Option<&str>,
) -> Result<usize> {
    let aliases: Vec<&str> = aliases.collect();
    let names = aliases.join(", ");
    match repo.map(str::trim).filter(|r| !r.is_empty()) {
        Some(r) => aliases
            .iter()
            .position(|a| *a == r)
            .or_else(|| aliases.iter().position(|a| a.eq_ignore_ascii_case(r)))
            .ok_or_else(|| {
                Error::NotFound(if aliases.is_empty() {
                    format!("pot {key} has no repository {r:?} (it has none: add_repo)")
                } else {
                    format!("pot {key} has no repository {r:?}; its repositories: {names}")
                })
            }),
        None => match aliases.len() {
            0 => Err(Error::NotFound(format!(
                "pot {key} has no repositories: add one with add_repo"
            ))),
            1 => Ok(0),
            _ => Err(Error::Invalid(format!(
                "pot {key} has several repositories ({names}): name one with repo"
            ))),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_single_repository_is_the_default() {
        assert_eq!(pick(["api"].into_iter(), "PAY", None).unwrap(), 0);
        assert_eq!(pick(["api"].into_iter(), "PAY", Some(" ")).unwrap(), 0);
    }

    #[test]
    fn several_repositories_need_a_name_and_the_error_lists_them() {
        let e = pick(["api", "web"].into_iter(), "PAY", None).unwrap_err();
        assert!(matches!(e, Error::Invalid(_)));
        assert!(e.to_string().contains("api, web"), "{e}");
        assert_eq!(
            pick(["api", "web"].into_iter(), "PAY", Some("web")).unwrap(),
            1
        );
        assert_eq!(
            pick(["api", "web"].into_iter(), "PAY", Some("WEB")).unwrap(),
            1
        );
    }

    #[test]
    fn a_repository_the_pot_lacks_is_not_found() {
        let e = pick(["api"].into_iter(), "PAY", Some("web")).unwrap_err();
        assert!(matches!(e, Error::NotFound(_)));
        assert!(e.to_string().contains("api"), "{e}");
        let e = pick([].into_iter(), "PAY", None).unwrap_err();
        assert!(matches!(e, Error::NotFound(_)));
    }
}
