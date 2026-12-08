//! Who may read which repository's graph (docs/plans/knowledge-graph.md, section 1): a caller reads a repository's
//! graph only through a pot it can see that has the repository, found by the pot's alias. The graph itself
//! (`kg_repos`) is shared by every pot with the same `norm_url`; the join below is the whole access check.

use sqlx::PgConnection;
use uuid::Uuid;

use crate::{
    error::{Error, Result},
    service::project_by_key,
    state::Principal,
};

/// One repository of a pot the caller can see.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeScope {
    pub project: Uuid,
    /// The pot's key.
    pub key: String,
    /// The repository's alias in the pot.
    pub alias: String,
    pub norm_url: String,
    /// `kg_repos.id`; None: the graph does not exist yet (the repository was never queued).
    pub repo: Option<Uuid>,
}

/// Every repository of the pot, first added first. A pot the caller cannot see is `NotFound`.
pub async fn scopes(c: &mut PgConnection, p: &Principal, project: &str) -> Result<Vec<CodeScope>> {
    let pr = project_by_key(c, p, &project.trim().to_uppercase()).await?;
    let rows: Vec<(String, String, Option<Uuid>)> = sqlx::query_as(
        "select r.name, r.norm_url, k.id
           from project_repos r left join kg_repos k on k.norm_url = r.norm_url
          where r.project_id = $1
          order by r.seq",
    )
    .bind(pr.id)
    .fetch_all(&mut *c)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(alias, norm_url, repo)| CodeScope {
            project: pr.id,
            key: pr.key.clone(),
            alias,
            norm_url,
            repo,
        })
        .collect())
}

/// The repository `repo` (an alias) of the pot; left out: the pot's only repository. A repository the pot does not
/// have is `NotFound`, whether or not another pot has it; with several repositories and none named the error lists them.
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
