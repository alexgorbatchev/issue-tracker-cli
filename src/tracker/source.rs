//! Open issues of other repositories: counting them by author, and moving them into
//! the tracker.

use super::{
    Client, Project, Repo, STATE_OPEN, STATUS_TODO, equal_fold,
    metadata::Nodes,
    ticket::{IdNode, status_mutation},
};
use crate::{
    error::{At, Error, Result},
    text::quote,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::HashMap, time::Duration};

/// Keeps a moved issue's mutations near 450 an hour, because GitHub allows about 500
/// content creation requests an hour and does not say whether a request holding two
/// mutations counts once. Each issue takes four.
const IMPORT_INTERVAL: Duration = Duration::from_secs(4 * 3600 / 450);
/// Bounds one query to about 10 points.
const SCAN_BATCH: usize = 10;

/// Selects authors only. Keep titles, bodies, and comment text out of it, because
/// public issues are untrusted input.
const SOURCE_FIELDS: &str = "isPrivate
    issues(states: OPEN, first: 100, after: $cursor, orderBy: {field: CREATED_AT, direction: ASC}) {
      nodes { id number author { login } comments(first: 100) { nodes { author { login } } pageInfo { hasNextPage } } }
      pageInfo { hasNextPage endCursor }
    }";

/// One repository's open issues counted by who wrote them. It holds no issue text,
/// because public issues are untrusted input.
#[derive(Debug)]
pub struct RepoScan {
    pub repo: String,
    pub private: bool,
    pub open: usize,
    pub movable: usize,
    /// Issues with text from anyone untrusted, including in a private repository where
    /// they can move.
    pub others: usize,
}

struct SourceIssue {
    id: String,
    number: i64,
    movable: bool,
    trusted_only: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Login {
    login: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Authored {
    author: Login,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct SourceNode {
    id: String,
    number: i64,
    state: String,
    author: Login,
    comments: Nodes<Authored>,
}

impl Login {
    /// A deleted account can no longer be attributed, so it is never trusted.
    fn is_trusted(&self, authors: &[String]) -> bool {
        self.login
            .as_ref()
            .is_some_and(|login| authors.iter().any(|author| equal_fold(author, login)))
    }
}

impl SourceNode {
    /// Whether every author is known and trusted. An issue with more comments than one
    /// page does not qualify, because its authors stay unknown.
    fn is_trusted(&self, authors: &[String]) -> bool {
        self.author.is_trusted(authors)
            && !self.comments.page_info.has_next_page
            && self
                .comments
                .nodes
                .iter()
                .all(|comment| comment.author.is_trusted(authors))
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct SourcePage {
    is_private: bool,
    issues: Nodes<SourceNode>,
}

impl SourcePage {
    fn issues(&self, authors: &[String]) -> impl Iterator<Item = SourceIssue> {
        self.issues.nodes.iter().map(|node| {
            let trusted_only = node.is_trusted(authors);
            SourceIssue {
                id: node.id.clone(),
                number: node.number,
                movable: self.is_private || trusted_only,
                trusted_only,
            }
        })
    }
}

/// Moving a repository's open issues into the tracker.
#[derive(Debug)]
pub struct ImportOptions {
    pub repo: Repo,
    pub authors: Vec<String>,
    pub dry_run: bool,
    /// The most issues to move; 0 moves all.
    pub limit: i64,
}

/// What an import did. `remaining` is what a later run would still move.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ImportResult {
    pub moved: usize,
    pub remaining: usize,
    pub skipped: usize,
}

impl Client {
    /// List a repository's open issues with their authors, oldest first, from the page
    /// after a cursor.
    async fn read_source(
        &self,
        repo: &Repo,
        authors: &[String],
        mut cursor: Option<String>,
    ) -> Result<(bool, Vec<SourceIssue>)> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Response {
            repository: SourcePage,
        }
        let query = format!(
            "query($owner: String!, $name: String!, $cursor: String) {{
  repository(owner: $owner, name: $name) {{
    {SOURCE_FIELDS}
  }}
}}"
        );
        let mut issues = Vec::new();
        loop {
            let variables = json!({ "owner": repo.owner, "name": repo.name, "cursor": cursor });
            let response: Response = self
                .query(&query, variables)
                .await
                .ok()
                .at(format!("reading issues of {repo}"))?;
            let page = response.repository;
            issues.extend(page.issues(authors));
            if !page.issues.page_info.has_next_page {
                return Ok((page.is_private, issues));
            }
            cursor = Some(page.issues.page_info.end_cursor);
        }
    }

    /// Reread one public issue just before its transfer, because a run takes hours and
    /// anyone can comment on a queued issue meanwhile.
    async fn is_still_movable(&self, issue_id: &str, authors: &[String]) -> Result<bool> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Response {
            node: Option<SourceNode>,
        }
        let query = "query($id: ID!) {
  node(id: $id) { ... on Issue { state author { login } comments(first: 100) { nodes { author { login } } pageInfo { hasNextPage } } } }
}";
        let response: Response = self
            .query(query, json!({ "id": issue_id }))
            .await
            .ok()
            .at("rereading authors")?;
        Ok(response
            .node
            .is_some_and(|node| node.state == STATE_OPEN && node.is_trusted(authors)))
    }

    /// The owner's unarchived, non-fork repositories with open issues, leaving out the
    /// tracker.
    async fn repos_with_issues(&self) -> Result<Vec<Repo>> {
        #[derive(Default, Deserialize)]
        #[serde(default, rename_all = "camelCase")]
        struct Count {
            total_count: usize,
        }
        #[derive(Default, Deserialize)]
        #[serde(default, rename_all = "camelCase")]
        struct Node {
            name_with_owner: String,
            issues: Count,
        }
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Owner {
            repositories: Nodes<Node>,
        }
        #[derive(Default, Deserialize)]
        #[serde(default, rename_all = "camelCase")]
        struct Response {
            repository_owner: Owner,
        }
        let query = "query($owner: String!, $cursor: String) {
  repositoryOwner(login: $owner) {
    repositories(first: 100, after: $cursor, ownerAffiliations: [OWNER], isFork: false, isArchived: false, orderBy: {field: NAME, direction: ASC}) {
      nodes { nameWithOwner issues(states: OPEN) { totalCount } }
      pageInfo { hasNextPage endCursor }
    }
  }
}";
        let mut repos = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let response: Response = self
                .query(query, json!({ "owner": self.repo.owner, "cursor": cursor }))
                .await
                .ok()
                .at("listing repositories")?;
            let repositories = response.repository_owner.repositories;
            for node in repositories.nodes {
                if node.issues.total_count == 0 || self.repo.matches(&node.name_with_owner) {
                    continue;
                }
                repos.push(Repo::parse(&node.name_with_owner)?);
            }
            if !repositories.page_info.has_next_page {
                return Ok(repos);
            }
            cursor = Some(repositories.page_info.end_cursor);
        }
    }

    /// Read several repositories in one request, following up only on repositories with
    /// more than one page of issues.
    async fn scan_batch(&self, repos: &[Repo], authors: &[String]) -> Result<Vec<RepoScan>> {
        let fields: String = repos
            .iter()
            .enumerate()
            .map(|(i, repo)| {
                format!(
                    "r{i}: repository(owner: {}, name: {}) {{\n    {SOURCE_FIELDS}\n  }}\n",
                    quote(&repo.owner),
                    quote(&repo.name)
                )
            })
            .collect();
        let query = format!("query($cursor: String) {{\n{fields}}}");
        let mut response: HashMap<String, SourcePage> = self
            .query(&query, json!({ "cursor": null }))
            .await
            .ok()
            .at("reading issues")?;
        let mut scans = Vec::with_capacity(repos.len());
        for (i, repo) in repos.iter().enumerate() {
            let page = response.remove(&format!("r{i}")).unwrap_or_default();
            let mut issues: Vec<_> = page.issues(authors).collect();
            if page.issues.page_info.has_next_page {
                let cursor = page.issues.page_info.end_cursor.clone();
                let (_, rest) = self.read_source(repo, authors, Some(cursor)).await?;
                issues.extend(rest);
            }
            scans.push(RepoScan {
                repo: repo.to_string(),
                private: page.is_private,
                open: issues.len(),
                movable: issues.iter().filter(|issue| issue.movable).count(),
                others: issues.iter().filter(|issue| !issue.trusted_only).count(),
            });
        }
        Ok(scans)
    }

    fn trusted(&self, authors: &[String]) -> Vec<String> {
        std::iter::once(&self.repo.owner)
            .chain(authors)
            .cloned()
            .collect()
    }

    /// Report every unarchived, non-fork repository of the tracker's owner with open
    /// issues. The owner's text is always trusted; authors adds more logins.
    pub async fn scan_repos(&self, authors: &[String]) -> Result<Vec<RepoScan>> {
        let repos = self.repos_with_issues().await?;
        let trusted = self.trusted(authors);
        let mut scans = Vec::with_capacity(repos.len());
        for batch in repos.chunks(SCAN_BATCH) {
            scans.extend(self.scan_batch(batch, &trusted).await?);
        }
        Ok(scans)
    }

    /// Transfer a repository's movable issues into the tracker. A public issue cannot
    /// move back, so the tracker must be private, and only issues written entirely by
    /// trusted authors move. `on_move` reports each transfer as it finishes, because a
    /// run can take an hour.
    pub async fn import_issues(
        &self,
        options: &ImportOptions,
        mut on_move: impl FnMut(i64, i64) -> Result<()>,
    ) -> Result<ImportResult> {
        let repo = &options.repo;
        if options.limit < 0 {
            return Err(Error::message(format!(
                "invalid limit {}: expected 0 or more",
                options.limit
            )));
        }
        if self.repo.matches(&repo.to_string()) {
            return Err("the tracker cannot import from itself".into());
        }
        if !equal_fold(&repo.owner, &self.repo.owner) {
            return Err(Error::message(format!(
                "{repo} has a different owner than tracker {}: GitHub only transfers issues between repositories of one owner",
                self.repo
            )));
        }
        let meta = self.refresh_metadata().await?;
        if !meta.is_private {
            return Err(Error::message(format!(
                "tracker {} is not private: refusing to move issues into it",
                self.repo
            )));
        }
        let trusted = self.trusted(&options.authors);
        let (private, issues) = self.read_source(repo, &trusted, None).await?;
        let (movable, skipped): (Vec<_>, Vec<_>) =
            issues.into_iter().partition(|issue| issue.movable);
        let mut result = ImportResult {
            moved: 0,
            remaining: movable.len(),
            skipped: skipped.len(),
        };
        if options.dry_run || movable.is_empty() {
            return Ok(result);
        }
        let project = match meta.project(&repo.name) {
            Some(project) if !project.board_id.is_empty() && repo.matches(&project.repo) => {
                project.clone()
            }
            _ => self.add_project(repo).await?,
        };
        let limit = usize::try_from(options.limit).unwrap_or(0);
        for (i, issue) in movable.iter().enumerate() {
            if limit > 0 && result.moved == limit {
                break;
            }
            if i > 0 {
                self.plain.limited.wait(IMPORT_INTERVAL).await?;
            }
            let place = || format!("{repo}#{}", issue.number);
            if !private
                && !self
                    .is_still_movable(&issue.id, &trusted)
                    .await
                    .at(place())?
            {
                result.remaining -= 1;
                result.skipped += 1;
                continue;
            }
            let moved = self
                .transfer(&meta.repository_id, &issue.id)
                .await
                .at(place())?;
            if moved.number != 0 {
                result.moved += 1;
                result.remaining -= 1;
                on_move(issue.number, moved.number)?;
            }
            self.file_ticket(&project, &moved.id)
                .await
                .at(format!(
                    "moved to ticket #{}, finish it with issue move",
                    moved.number
                ))
                .at(place())?;
        }
        Ok(result)
    }

    async fn transfer(&self, repository_id: &str, issue_id: &str) -> Result<Moved> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Transferred {
            issue: Moved,
        }
        #[derive(Default, Deserialize)]
        #[serde(default, rename_all = "camelCase")]
        struct Response {
            transfer_issue: Transferred,
        }
        let mutation = "mutation($issue: ID!, $repository: ID!) {
  transferIssue(input: {issueId: $issue, repositoryId: $repository, createLabelsIfMissing: true}) { issue { id number } }
}";
        let variables = json!({ "issue": issue_id, "repository": repository_id });
        let response: Response = self
            .query(mutation, variables)
            .await
            .ok()
            .at("transferring")?;
        Ok(response.transfer_issue.issue)
    }

    /// Label a ticket, add it to the board, and set Todo in two requests. It uses the
    /// project it is given, because metadata read right after project add may not
    /// include the new board yet.
    async fn file_ticket(&self, project: &Project, content_id: &str) -> Result<()> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Added {
            item: IdNode,
        }
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Response {
            item: Added,
        }
        let mutation = "mutation($content: ID!, $label: ID!, $board: ID!) {
  label: addLabelsToLabelable(input: {labelableId: $content, labelIds: [$label]}) { clientMutationId }
  item: addProjectV2ItemById(input: {projectId: $board, contentId: $content}) { item { id } }
}";
        let variables: Value = json!({
            "content": content_id,
            "label": project.label_id,
            "board": project.board_id,
        });
        let item_id = match self.query::<Response>(mutation, variables).await.ok() {
            Ok(response) => response.item.item.id,
            Err(error) if error.is_on_board() => self.read_board_item(project, content_id).await?,
            Err(error) => return Err(error),
        };
        let field = status_mutation("status", project, &item_id, STATUS_TODO)?;
        self.write(&[field]).await
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Moved {
    id: String,
    number: i64,
}
