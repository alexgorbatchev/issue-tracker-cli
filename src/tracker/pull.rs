//! Pull requests as evidence that a ticket's work landed.

use super::{Client, Repo, STATE_CLOSED, Ticket};
use crate::{
    config::parse_int,
    error::{At, Error, Result},
    github::http::Method,
    text::{path_escape, quote},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;

struct PullRef {
    repo: Repo,
    number: i64,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Pull {
    url: String,
    state: String,
    merged: bool,
    head_ref_oid: String,
    base_ref_name: String,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct PullRepository {
    pull_request: Option<Pull>,
}

impl Client {
    /// Read 88 or project#88. The ticket's project supplies the repository of a bare
    /// number, because the ticket already identifies it.
    async fn parse_pull(&self, ticket: &Ticket, value: &str) -> Result<PullRef> {
        let (name, digits) = match value.split_once('#') {
            Some((name, digits)) => (name, digits),
            None => (ticket.project_name(), value),
        };
        let number = parse_int(digits)
            .ok()
            .filter(|number| *number >= 1)
            .ok_or_else(|| {
                Error::message(format!(
                    "invalid pull request {}: expected a number or project#number",
                    quote(value)
                ))
            })?;
        if name.is_empty() {
            return Err(Error::message(format!(
                "ticket #{} has no project: use project#number",
                ticket.number
            )));
        }
        let project = self.lookup_project(name).await?;
        Ok(PullRef {
            repo: Repo::parse(&project.repo)?,
            number,
        })
    }

    /// Prove that a closed, unmerged pull request's head is on its base branch, and
    /// return the comment recording it. GitHub marks a pull request merged only when
    /// its head lands while it is open, so a closed one stays unmerged for good.
    pub(super) async fn landed_pull(&self, ticket: &Ticket, value: &str) -> Result<String> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Response {
            repository: PullRepository,
        }
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Comparison {
            status: String,
        }
        let PullRef { repo, number } = self.parse_pull(ticket, value).await?;
        let name = format!("pull request {repo}#{number}");
        let query = "query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) { url state merged headRefOid baseRefName }
  }
}";
        let variables = json!({ "owner": repo.owner, "name": repo.name, "number": number });
        let reply = self.query::<Response>(query, variables).await;
        if let Some(error) = reply.error.filter(|error| !error.is_unknown_id()) {
            return Err(error.at("reading pull request"));
        }
        let pull = reply
            .data
            .repository
            .pull_request
            .ok_or_else(|| Error::message(format!("{name} not found")))?;
        if pull.merged {
            return Err(Error::message(format!("{name} is merged: use --pr")));
        }
        if pull.state != STATE_CLOSED {
            return Err(Error::message(format!(
                "{name} is still open: refusing to close"
            )));
        }
        let path = format!(
            "repos/{repo}/compare/{}...{}?per_page=1",
            path_escape(&pull.base_ref_name),
            pull.head_ref_oid
        );
        let comparison: Comparison = self
            .rest_json(Method::GET, &path, None)
            .await
            .map_err(|error| error.describe().at(format!("comparing {name}")))?;
        if comparison.status != "behind" && comparison.status != "identical" {
            return Err(Error::message(format!(
                "{name} head {} is not on {}: refusing to close",
                pull.head_ref_oid, pull.base_ref_name
            )));
        }
        Ok(format!(
            "Landed from {} at {} on {}. GitHub does not report it as merged.",
            pull.url, pull.head_ref_oid, pull.base_ref_name
        ))
    }

    /// The URLs of pull requests, once every one of them is merged.
    pub(super) async fn merged_pulls(
        &self,
        ticket: &Ticket,
        values: &[String],
    ) -> Result<Vec<String>> {
        let mut refs = Vec::with_capacity(values.len());
        for value in values {
            refs.push(self.parse_pull(ticket, value).await?);
        }
        let mut query = "query {".to_owned();
        for (i, PullRef { repo, number }) in refs.iter().enumerate() {
            query.push_str(&format!(
                " r{i}: repository(owner: {}, name: {}) {{ pullRequest(number: {number}) {{ merged url }} }}",
                quote(&repo.owner),
                quote(&repo.name)
            ));
        }
        query.push_str(" }");
        let mut reply = self
            .query::<HashMap<String, PullRepository>>(&query, Value::Null)
            .await;
        if let Some(error) = reply.error.filter(|error| !error.is_unknown_id()) {
            return Err(error).at("reading pull requests");
        }
        let mut urls = Vec::with_capacity(refs.len());
        for (i, PullRef { repo, number }) in refs.iter().enumerate() {
            let pull = reply
                .data
                .remove(&format!("r{i}"))
                .and_then(|node| node.pull_request)
                .ok_or_else(|| Error::message(format!("pull request {repo}#{number} not found")))?;
            if !pull.merged {
                return Err(Error::message(format!(
                    "pull request {repo}#{number} is not merged: refusing to close"
                )));
            }
            urls.push(pull.url);
        }
        Ok(urls)
    }
}
