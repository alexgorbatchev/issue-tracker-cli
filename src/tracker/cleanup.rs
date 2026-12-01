//! Deleting attached files.

use super::{
    Client, TicketDetail,
    assets::linked_name,
    ticket::{ATTACHMENT_URL, MAX_INSPECT},
};
use crate::{
    error::{At, Error, Result},
    github::http::Method,
    text::quote,
};
use regex::{Captures, Regex};
use std::{
    collections::{BTreeMap, HashSet},
    sync::LazyLock,
};

/// Replaces a link to a deleted attachment.
const REMOVED_NOTE: &str = "(attachment removed)";

/// Matches the names `upload_asset` writes: the ticket's number, a random part, and the
/// file's name.
static ASSET_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([0-9]+)-[0-9a-f]{8}-.").expect("the pattern is valid"));

/// The ticket an asset belongs to, when this tool named it.
fn asset_ticket(name: &str) -> Option<&str> {
    Some(ASSET_NAME.captures(name)?.get(1)?.as_str())
}

impl Client {
    /// Delete a ticket's files from the attachments release, then mark their links in
    /// its body and comments as removed. Deleting comes first, because removing a
    /// leaked secret matters more than tidy text. Takes asset names or links.
    pub async fn remove_attachments(&self, number: i64, files: &[String]) -> Result<Vec<String>> {
        let mut names = Vec::with_capacity(files.len());
        for file in files {
            if ATTACHMENT_URL.is_match(file) {
                return Err(Error::message(format!(
                    "{file} is in GitHub's attachment storage, which the API cannot delete from: remove its link with issue edit"
                )));
            }
            let name = linked_name(file)
                .map_err(|reason| Error::message(format!("reading {file}: {reason}")))?;
            if asset_ticket(&name) != Some(number.to_string().as_str()) {
                return Err(Error::message(format!(
                    "{file} is not an attachment of #{number}"
                )));
            }
            names.push(name);
        }
        let detail = self.inspect_ticket(number).await?;
        let ids = self.asset_ids().await?;
        if let Some(name) = names.iter().find(|name| !ids.contains_key(*name)) {
            return Err(Error::message(format!(
                "attachment {name} is not in the attachments release"
            )));
        }
        for name in &names {
            self.delete_asset(ids[name])
                .await
                .at(format!("deleting {name}"))?;
        }
        self.unlink_assets(&detail, &names).await.at(format!(
            "deleted {}, but marking their links failed",
            names.join(", ")
        ))?;
        Ok(names)
    }

    async fn delete_asset(&self, id: i64) -> Result<()> {
        let path = format!("repos/{}/releases/assets/{id}", self.repo);
        self.rest(Method::DELETE, &path, None).await.map(drop)
    }

    /// Replace the links to the named assets in a ticket's body and comments with a
    /// note, keeping a link's text, in one request.
    async fn unlink_assets(&self, detail: &TicketDetail, names: &[String]) -> Result<()> {
        let asset = self.release_asset_url();
        let link = Regex::new(&format!(
            r"!?\[([^\]]*)\]\(({})\)",
            self.release_asset_pattern()
        ))
        .expect("an escaped name keeps the pattern valid");
        let removed =
            |target: &str| linked_name(target).is_ok_and(|name| names.iter().any(|n| *n == name));
        let unlink = |text: &str| {
            let text = link.replace_all(text, |found: &Captures| {
                if !removed(&found[2]) {
                    return found[0].to_owned();
                }
                format!("{} {REMOVED_NOTE}", &found[1]).trim().to_owned()
            });
            asset
                .replace_all(&text, |found: &Captures| {
                    if removed(&found[0]) {
                        REMOVED_NOTE.to_owned()
                    } else {
                        found[0].to_owned()
                    }
                })
                .into_owned()
        };
        let mut fields = Vec::new();
        let body = unlink(&detail.body);
        if body != detail.body {
            fields.push(format!(
                "body: updateIssue(input: {{id: {}, body: {}}}) {{ clientMutationId }}",
                quote(&detail.ticket.id),
                quote(&body)
            ));
        }
        for (i, comment) in detail.comments.iter().enumerate() {
            let body = unlink(&comment.body);
            if body != comment.body {
                fields.push(format!(
                    "comment{i}: updateIssueComment(input: {{id: {}, body: {}}}) {{ clientMutationId }}",
                    quote(&comment.id),
                    quote(&body)
                ));
            }
        }
        self.write(&fields).await
    }

    /// List the assets of the attachments release that their ticket no longer links to,
    /// and delete them when asked. A failed write after an upload, or an edit that drops
    /// a link, leaves such an asset. Assets whose names this tool did not write are left
    /// alone.
    pub async fn prune_attachments(&self, remove: bool) -> Result<Vec<String>> {
        let Some(release) = self.find_release().await?.filter(|id| *id != 0) else {
            return Ok(Vec::new());
        };
        let ids = self.list_assets(release).await?;
        let mut by_ticket: BTreeMap<i64, Vec<&String>> = BTreeMap::new();
        for name in ids.keys() {
            if let Some(number) = asset_ticket(name) {
                by_ticket
                    .entry(number.parse().unwrap_or(i64::MAX))
                    .or_default()
                    .push(name);
            }
        }
        let numbers: Vec<_> = by_ticket.keys().copied().collect();
        let mut linked = HashSet::new();
        for batch in numbers.chunks(MAX_INSPECT) {
            let (details, _) = self.read_details(batch).await?;
            for link in details.iter().flat_map(|detail| &detail.attachments) {
                linked.extend(linked_name(link));
            }
        }
        let mut unlinked: Vec<String> = by_ticket
            .into_values()
            .flatten()
            .filter(|name| !linked.contains(*name))
            .cloned()
            .collect();
        unlinked.sort_unstable();
        if remove {
            for name in &unlinked {
                self.delete_asset(ids[name])
                    .await
                    .at(format!("deleting {name}"))?;
            }
        }
        Ok(unlinked)
    }
}
