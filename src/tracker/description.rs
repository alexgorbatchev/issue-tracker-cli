//! Board descriptions, which repeat their repository's description and link to it.

use super::{Client, Project, Repo};
use crate::{
    error::{At, Result},
    text::quote,
};
use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};

/// GitHub's limit on a board's short description, in characters. A repository's
/// description can be longer.
const MAX_DESCRIPTION: usize = 300;
/// Bounds the boards one request reads or writes.
const BATCH: usize = 50;

/// What a board's description is made from.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct RepoDetails {
    pub description: String,
    pub url: String,
}

/// A board's short description: its repository's description, then a blank line and
/// the repository's URL. A description too long to fit beside the URL is cut and ends
/// with an ellipsis, so the link always survives.
pub fn board_description(description: &str, url: &str) -> String {
    let description = description.trim();
    if description.is_empty() {
        return url.to_owned();
    }
    let suffix = format!("\n\n{url}");
    let room = MAX_DESCRIPTION.saturating_sub(suffix.chars().count());
    if description.chars().count() <= room {
        return format!("{description}{suffix}");
    }
    let cut: String = description.chars().take(room.saturating_sub(1)).collect();
    format!("{}…{suffix}", cut.trim())
}

/// A board description to write, and the project it belongs to.
#[derive(Clone, Debug)]
pub struct BoardUpdate {
    pub project: String,
    pub board_id: String,
    pub description: String,
}

/// A description sync. Problems name the boards that were left unchanged and why; the
/// other boards are synced regardless.
#[derive(Debug, Default)]
pub struct DescriptionResult {
    pub boards: usize,
    pub updated: Vec<String>,
    pub problems: Vec<String>,
}

impl Client {
    /// Set each project's board description from its repository. A component shares its
    /// repository's board, so it syncs that board. Every board and repository is read
    /// in one request per 50 boards, and only the boards whose description differs are
    /// written, in one request per 50.
    pub async fn sync_descriptions(&self, projects: Vec<Project>) -> Result<DescriptionResult> {
        let mut result = DescriptionResult::default();
        let mut boards: Vec<Project> = Vec::new();
        let mut seen = HashSet::new();
        for mut project in projects {
            if project.board_id.is_empty() {
                result.problems.push(self.no_board(&project).to_string());
                continue;
            }
            if seen.insert(project.board_id.clone()) {
                project.name = project.root().to_owned();
                boards.push(project);
            }
        }
        result.boards = boards.len();
        let mut updates = Vec::new();
        for chunk in boards.chunks(BATCH) {
            updates.extend(
                self.compare_descriptions(chunk, &mut result.problems)
                    .await?,
            );
        }
        result.updated = updates
            .iter()
            .map(|update| update.project.clone())
            .collect();
        self.write_descriptions(&updates).await?;
        Ok(result)
    }

    /// Read the boards and their repositories in one request, and return the updates
    /// for boards whose description differs.
    async fn compare_descriptions(
        &self,
        boards: &[Project],
        problems: &mut Vec<String>,
    ) -> Result<Vec<BoardUpdate>> {
        #[derive(Default, Deserialize)]
        #[serde(default, rename_all = "camelCase")]
        struct Node {
            short_description: String,
            description: String,
            url: String,
        }
        let mut query = "query {".to_owned();
        for (i, project) in boards.iter().enumerate() {
            let repo = Repo::parse(&project.repo)?;
            query.push_str(&format!(
                " b{i}: node(id: {}) {{ ... on ProjectV2 {{ shortDescription }} }} r{i}: repository(owner: {}, name: {}) {{ description url }}",
                quote(&project.board_id),
                quote(&repo.owner),
                quote(&repo.name)
            ));
        }
        query.push_str(" }");
        let reply = self
            .query::<HashMap<String, Node>>(&query, Value::Null)
            .await;
        // A renamed or deleted repository or board is reported, not fatal, so that the
        // other boards still sync.
        if let Some(error) = reply.error.filter(|error| !error.is_unknown_id()) {
            return Err(error.at("reading board descriptions"));
        }
        let mut updates = Vec::new();
        for (i, project) in boards.iter().enumerate() {
            let Some(repo) = reply.data.get(&format!("r{i}")) else {
                problems.push(format!(
                    "repository {} of project {} not found",
                    project.repo, project.name
                ));
                continue;
            };
            let Some(board) = reply.data.get(&format!("b{i}")) else {
                problems.push(self.no_board(project).to_string());
                continue;
            };
            let want = board_description(&repo.description, &repo.url);
            if board.short_description != want {
                updates.push(BoardUpdate {
                    project: project.name.clone(),
                    board_id: project.board_id.clone(),
                    description: want,
                });
            }
        }
        Ok(updates)
    }

    /// Set board descriptions, 50 boards to a request. Descriptions travel as
    /// variables, because they are free text.
    pub(super) async fn write_descriptions(&self, updates: &[BoardUpdate]) -> Result<()> {
        for chunk in updates.chunks(BATCH) {
            let mut params = Vec::with_capacity(chunk.len());
            let mut fields = Vec::with_capacity(chunk.len());
            let mut variables = Map::new();
            for (i, update) in chunk.iter().enumerate() {
                params.push(format!("$d{i}: String!"));
                fields.push(format!(
                    "d{i}: updateProjectV2(input: {{projectId: {}, shortDescription: $d{i}}}) {{ clientMutationId }}",
                    quote(&update.board_id)
                ));
                variables.insert(format!("d{i}"), update.description.clone().into());
            }
            let mutation = format!("mutation({}) {{ {} }}", params.join(", "), fields.join(" "));
            self.run(&mutation, Value::Object(variables))
                .await
                .at("writing board descriptions")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_descriptions_are_cut_before_the_link() {
        let url = "https://github.com/o/r";
        assert_eq!(board_description("  ", url), url);
        assert_eq!(
            board_description(" A tool ", url),
            format!("A tool\n\n{url}")
        );
        let fits = "é".repeat(300 - 2 - url.len());
        assert_eq!(board_description(&fits, url), format!("{fits}\n\n{url}"));
        let long = board_description(&format!("{fits}é"), url);
        assert_eq!(long.chars().count(), 300);
        assert!(long.ends_with(&format!("é…\n\n{url}")), "{long}");
        let spaced = format!("{} {}", "a".repeat(300 - 4 - url.len()), "b".repeat(9));
        assert!(board_description(&spaced, url).contains("a…\n"));
    }
}
