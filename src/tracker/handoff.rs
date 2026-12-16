//! Handoffs: tickets that hand work to the next agent, one open per repository.

use super::{
    Client, Project, Repo, STATE_OPEN, STATUS_TODO, Ticket,
    metadata::Nodes,
    ticket::{
        CloseOptions, CreateOptions, REASON_COMPLETED, REASON_NOT_PLANNED, TICKET_FIELDS,
        TicketNode, check_body_length, comment_mutation, status_mutation,
    },
};
use crate::{
    error::{At, Error, Result},
    github::http::Method,
    text::{path_escape, quote},
};
use serde::Deserialize;
use serde_json::{Value, json};

/// Marks a ticket that hands work to the next agent. It keeps the ticket out of ready
/// work, because picking it up takes handoff take.
pub const LABEL_HANDOFF: &str = "handoff";
/// Holds one ref per repository while a handoff is open. Creating it is atomic, which
/// keeps a project to one open handoff. The ref names the repository as owner/name, so
/// no slot's ref is a directory of another's.
const REF_PREFIX: &str = "handoffs/";

const BRANCH: &str = "Branch: ";
const COMMIT: &str = "Commit: ";
const TICKET: &str = "Ticket: #";

/// A ticket that hands work to the next agent: where the work stopped and what it
/// needs.
#[derive(Clone, Debug, Default)]
pub struct Handoff {
    pub ticket: Ticket,
    pub branch: String,
    pub sha: String,
    pub related: Option<i64>,
    pub text: String,
}

/// A handoff to create.
#[derive(Clone, Debug, Default)]
pub struct HandoffOptions {
    pub project: String,
    pub title: String,
    pub text: String,
    pub branch: String,
    pub sha: String,
    /// The ticket the work belongs to.
    pub related: i64,
}

/// A handoff that was picked up.
#[derive(Debug)]
pub struct TakenHandoff {
    pub handoff: Handoff,
    /// Its branch no longer contains its commit.
    pub moved: bool,
    /// Why that could not be checked.
    pub unchecked: Option<Error>,
    /// A cleanup step that failed after the handoff was closed.
    pub failure: Option<Error>,
}

/// A ticket with the body that holds its handoff. Take closes one as completed, drop
/// as not planned.
#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct HandoffNode {
    #[serde(flatten)]
    ticket: TicketNode,
    body: String,
    state_reason: String,
}

impl Handoff {
    fn body(&self) -> String {
        let mut body = format!("{BRANCH}{}\n{COMMIT}{}", self.branch, self.sha);
        if let Some(related) = self.related {
            body.push_str(&format!("\n{TICKET}{related}"));
        }
        if !self.text.is_empty() {
            body.push_str(&format!("\n\n{}", self.text));
        }
        body
    }

    /// Read the lines create wrote at the top of the body. The text after the first
    /// blank line is the handoff's own. `None` when those lines are missing.
    fn parse(ticket: Ticket, body: &str) -> Option<Self> {
        let body = body.replace("\r\n", "\n");
        let (header, text) = body.split_once("\n\n").unwrap_or((&body, ""));
        let mut handoff = Self {
            ticket,
            text: text.to_owned(),
            ..Self::default()
        };
        for line in header.split('\n') {
            if let Some(branch) = line.strip_prefix(BRANCH) {
                branch.clone_into(&mut handoff.branch);
            } else if let Some(sha) = line.strip_prefix(COMMIT) {
                sha.clone_into(&mut handoff.sha);
            } else if let Some(number) = line.strip_prefix(TICKET) {
                handoff.related = number.parse().ok().filter(|number| *number != 0);
            }
        }
        (!handoff.branch.is_empty() && !handoff.sha.is_empty()).then_some(handoff)
    }
}

fn missing_lines(number: i64, remedy: &str) -> Error {
    Error::message(format!(
        "handoff #{number} has no {} and {} lines at the top of its body: {remedy}",
        quote(BRANCH.trim()),
        quote(COMMIT.trim())
    ))
}

impl Client {
    /// Open a project's one handoff. The slot ref is created first, so a second handoff
    /// fails before anything else is written, and is deleted again when the ticket
    /// cannot be created.
    pub async fn create_handoff(&self, options: HandoffOptions) -> Result<Handoff> {
        if options.branch.is_empty() || options.sha.is_empty() {
            return Err("a handoff needs a branch and a commit: pass --branch and --sha".into());
        }
        if options.related < 0 {
            return Err(Error::message(format!(
                "invalid ticket #{}",
                options.related
            )));
        }
        let project = self.lookup_board(&options.project).await?;
        let repo = Repo::parse(&project.repo)?;
        let (sha, contained) = self
            .compare_commit(&repo, &options.sha, &options.branch)
            .await?;
        if !contained {
            return Err(Error::message(format!(
                "branch {} of {repo} does not contain commit {sha}: push the commit first",
                options.branch
            )));
        }
        let mut handoff = Handoff {
            branch: options.branch,
            sha,
            related: Some(options.related).filter(|number| *number != 0),
            text: options.text,
            ..Handoff::default()
        };
        let body = handoff.body();
        check_body_length(&body)?;
        // A new ticket carries the label from creation, so it is never ready work in
        // between.
        let label = self
            .ensure_label(
                LABEL_HANDOFF,
                "8250df",
                "Work handed to the next agent: issue-tracker handoff take",
            )
            .await?;
        self.create_slot(&project).await?;
        let created = self
            .try_create(
                &CreateOptions {
                    project: project.name.clone(),
                    title: options.title,
                    body,
                    label_ids: vec![label],
                    ..CreateOptions::default()
                },
                false,
            )
            .await;
        match created {
            Ok(ticket) => {
                handoff.ticket = ticket;
                Ok(handoff)
            }
            Err(unfinished) if unfinished.may_exist => Err(unfinished.error),
            Err(unfinished) => Err(unfinished.error.and(self.delete_slot(&project).await)),
        }
    }

    /// Read a project's open handoff, or report that there is none.
    pub async fn show_handoff(&self, name: &str) -> Result<Handoff> {
        let project = self.lookup_project(name).await?;
        self.find_handoff(&project).await
    }

    /// Pick up a project's open handoff: claim the ticket through the atomic claim ref,
    /// so one of two agents wins, then close it as completed and free the slot. It
    /// reports whether the branch still contains the commit. Once the handoff is
    /// closed, a failure comes back with the handoff, so its contents are never lost.
    pub async fn take_handoff(&self, name: &str) -> Result<TakenHandoff> {
        let project = self.lookup_project(name).await?;
        let repo = Repo::parse(&project.repo)?;
        let mut handoff = self.find_handoff(&project).await?;
        let number = handoff.ticket.number;
        self.create_claim(number).await?;
        // The listing can predate another agent's pickup, which deletes its claim once
        // the ticket is closed, so the claim is confirmed against a fresh read.
        let ticket = match self.read_ticket(number).await {
            Ok(ticket) if ticket.is_open() => ticket,
            Ok(_) => {
                return Err(Error::AlreadyClaimed(number).and(self.delete_claim(number).await));
            }
            Err(error) => return Err(error.and(self.delete_claim(number).await)),
        };
        // The check only feeds a warning, so it runs before closing and never blocks it.
        let compared = self
            .compare_commit(&repo, &handoff.sha, &handoff.branch)
            .await;
        let (moved, unchecked) = match compared {
            Ok((_, contained)) => (!contained, None),
            Err(error) if error.is_not_on_remote() => (true, None),
            Err(error) => (false, Some(error)),
        };
        // The ticket is not in Doing, so closing writes only the close, and the claim is
        // deleted here, where its failure cannot lose the closed handoff.
        if let Err(error) = self
            .close(&ticket, &CloseOptions::reason(REASON_COMPLETED))
            .await
        {
            return Err(error.and(self.delete_claim(number).await));
        }
        handoff.ticket = ticket;
        let place = format!("took handoff #{number}, but ");
        let failure = match self.delete_claim(number).await {
            Err(error) => Some(error.wrap(place, "")),
            Ok(()) => self
                .delete_slot(&project)
                .await
                .err()
                .map(|error| error.wrap(place, ": run issue-tracker handoff drop --free-slot")),
        };
        Ok(TakenHandoff {
            handoff,
            moved,
            unchecked,
            failure,
        })
    }

    /// Close a project's open handoff as not planned without claiming it, and free the
    /// slot. With no open handoff, `free_slot` frees a slot that a failed create left
    /// behind and returns `None`. A slot without a handoff can also belong to a create
    /// still running, so it is freed only when asked.
    pub async fn drop_handoff(
        &self,
        name: &str,
        reason: &str,
        free_slot: bool,
    ) -> Result<Option<Handoff>> {
        let project = self.lookup_project(name).await?;
        check_body_length(reason)?;
        let handoff = match self.find_handoff(&project).await {
            Ok(handoff) => handoff,
            Err(error) if error.is_no_handoff() && free_slot => {
                return if self.free_slot(&project).await? {
                    Ok(None)
                } else {
                    Err(error)
                };
            }
            Err(error) => return Err(error),
        };
        let options = CloseOptions {
            comment: Some(reason.to_owned()),
            ..CloseOptions::reason(REASON_NOT_PLANNED)
        };
        self.close(&handoff.ticket, &options).await?;
        self.delete_slot(&project).await.map_err(|error| {
            error.wrap(
                format!("dropped handoff #{}, but ", handoff.ticket.number),
                "",
            )
        })?;
        Ok(Some(handoff))
    }

    /// Give back a handoff that take closed, so the next agent can take it again. It
    /// takes the project's slot first, so it fails before writing anything when the
    /// project already holds another open handoff. It then deletes any claim that take
    /// left behind, and reopens the ticket in Todo, posting the reason as a comment.
    /// When either step fails, it frees the slot again.
    pub async fn untake_handoff(&self, number: i64, reason: &str) -> Result<Handoff> {
        check_body_length(reason)?;
        let mut handoff = self.read_taken_handoff(number).await?;
        let ticket = &handoff.ticket;
        let project = self.lookup_project(ticket.project_name()).await?;
        let mut fields = vec![format!(
            "reopen: reopenIssue(input: {{issueId: {}}}) {{ clientMutationId }}",
            quote(&ticket.id)
        )];
        if let Some(item) = ticket.item.as_ref().filter(|item| !item.id.is_empty())
            && !project.board_id.is_empty()
        {
            fields.push(status_mutation("status", &project, &item.id, STATUS_TODO)?);
        }
        if !reason.is_empty() {
            fields.push(comment_mutation(ticket, reason));
        }
        self.create_slot(&project).await?;
        // A closed ticket cannot be claimed, so the claim is deleted before the reopen,
        // where it cannot be another agent's.
        let reopened = match self.delete_claim(number).await {
            Ok(()) => self
                .write(&fields)
                .await
                .at(format!("reopening handoff #{number}")),
            failed => failed,
        };
        if let Err(error) = reopened {
            return Err(error.and(self.delete_slot(&project).await));
        }
        handoff.ticket.state = STATE_OPEN.into();
        handoff.ticket.status = STATUS_TODO.into();
        Ok(handoff)
    }

    /// Read a handoff that take closed, refusing any other ticket.
    async fn read_taken_handoff(&self, number: i64) -> Result<Handoff> {
        let fields = format!("{} body stateReason", *TICKET_FIELDS);
        let node: HandoffNode = self.read_issue(number, &fields).await?;
        let ticket = self
            .routed(node.ticket.ticket())
            .await
            .at(format!("reading ticket #{number}"))?;
        let refusal = if !ticket.is_handoff() {
            format!("ticket #{number} is not a handoff")
        } else if ticket.is_open() {
            format!("handoff #{number} is open, so nobody has taken it")
        } else if node.state_reason != "COMPLETED" {
            format!("handoff #{number} was dropped, not taken: create a new handoff instead")
        } else if ticket.project.is_none() {
            format!("handoff #{number} has no project: give it a repo: label on GitHub")
        } else {
            return Handoff::parse(ticket, &node.body)
                .ok_or_else(|| missing_lines(number, "create a new handoff instead"));
        };
        Err(Error::Message(refusal))
    }

    /// Read a repository's open handoff. It lists the tracker's open handoffs through
    /// the issues connection, which reflects writes at once, unlike search, so a
    /// handoff created a moment ago is found. A tracker holds at most one per
    /// repository, so this is one request until more than 100 repositories hold one. A
    /// component's handoff belongs to its repository's slot.
    async fn find_handoff(&self, project: &Project) -> Result<Handoff> {
        #[derive(Default, Deserialize)]
        #[serde(default, rename_all = "camelCase")]
        struct Repository {
            is_private: bool,
            issues: Nodes<HandoffNode>,
        }
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Response {
            repository: Repository,
        }
        let place = "reading handoff";
        let query = format!(
            "query($owner: String!, $name: String!, $labels: [String!], $after: String) {{
  repository(owner: $owner, name: $name) {{
    isPrivate
    issues(labels: $labels, states: OPEN, first: 100, after: $after, orderBy: {{field: CREATED_AT, direction: ASC}}) {{
      nodes {{ {} body }}
      pageInfo {{ hasNextPage endCursor }}
    }}
  }}
}}",
            *TICKET_FIELDS
        );
        let mut variables = self.variables(json!({ "labels": [LABEL_HANDOFF], "after": null }));
        loop {
            let response: Response = self.query(&query, variables.clone()).await.ok().at(place)?;
            self.check_private(response.repository.is_private)?;
            let meta = self.metadata().await?;
            let issues = response.repository.issues;
            for node in issues.nodes {
                let ticket = self.routed(node.ticket.ticket()).await.at(place)?;
                let owner = meta.project(ticket.project_name());
                if owner.is_some_and(|owner| super::equal_fold(&owner.repo, &project.repo)) {
                    let number = ticket.number;
                    return Handoff::parse(ticket, &node.body).ok_or_else(|| {
                        Error::HandoffUnreadable {
                            number,
                            reason: missing_lines(number, "drop it and create it again")
                                .to_string(),
                        }
                    });
                }
            }
            if !issues.page_info.has_next_page {
                return Err(Error::NoHandoff(project.root().to_owned()));
            }
            variables["after"] = Value::String(issues.page_info.end_cursor);
        }
    }

    /// Take a repository's handoff slot. It points at the tracker's default branch,
    /// like a claim.
    async fn create_slot(&self, project: &Project) -> Result<()> {
        let name = format!("{REF_PREFIX}{}", project.repo);
        let Err(error) = self.create_ref(&name).await? else {
            return Ok(());
        };
        let root = project.root();
        if !error.is_claim_conflict() {
            return Err(error
                .describe()
                .at(format!("opening the handoff slot of {root}")));
        }
        let number = match self.find_handoff(project).await {
            Ok(open) => open.ticket.number,
            Err(Error::HandoffUnreadable { number, .. }) => number,
            Err(error) if error.is_no_handoff() => {
                return Err(Error::message(format!(
                    "the handoff slot of {root} is taken, but it has no open handoff: another handoff create may still be running, so retry in a moment; if none is, a create failed partway, and issue-tracker handoff drop --free-slot frees the slot"
                )));
            }
            Err(error) => {
                return Err(error.at(format!("{root} already has an open handoff")));
            }
        };
        Err(Error::message(format!(
            "{root} already has open handoff #{number}: take or drop it first"
        )))
    }

    /// Delete a repository's handoff slot and report whether there was one.
    async fn free_slot(&self, project: &Project) -> Result<bool> {
        let path = format!("{}/{REF_PREFIX}{}", self.refs_path(), project.repo);
        match self.rest(Method::DELETE, &path, None).await {
            Ok(_) => Ok(true),
            Err(error) if error.is_unprocessable() => Ok(false),
            Err(error) => Err(error
                .describe()
                .at(format!("freeing the handoff slot of {}", project.root()))),
        }
    }

    /// Move a repository's handoff slot to the repository's new owner or name, when
    /// the slot is taken. A slot already at the new name, left by a move that failed
    /// partway, is kept.
    pub(super) async fn move_slot(&self, from: &str, to: &str) -> Result<()> {
        let place = || format!("moving the handoff slot of {from}");
        let path = format!("repos/{}/git/ref/{REF_PREFIX}{from}", self.repo);
        match self.rest(Method::GET, &path, None).await {
            Ok(_) => {}
            Err(error) if error.is_not_found() => return Ok(()),
            Err(error) => return Err(error.describe().at(place())),
        }
        match self.create_ref(&format!("{REF_PREFIX}{to}")).await? {
            Err(error) if !error.is_claim_conflict() => {
                return Err(error.describe().at(place()));
            }
            _ => {}
        }
        let path = format!("{}/{REF_PREFIX}{from}", self.refs_path());
        match self.rest(Method::DELETE, &path, None).await {
            Err(error) if !error.is_unprocessable() => Err(error.describe().at(place())),
            _ => Ok(()),
        }
    }

    async fn delete_slot(&self, project: &Project) -> Result<()> {
        self.free_slot(project).await.map(drop)
    }

    /// Resolve a commit to its full SHA and report whether a branch contains it, in one
    /// request: the branch contains the commit when it is identical to it or ahead of
    /// it.
    async fn compare_commit(&self, repo: &Repo, sha: &str, branch: &str) -> Result<(String, bool)> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Commit {
            sha: String,
        }
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Comparison {
            status: String,
            base_commit: Commit,
        }
        let path = format!(
            "repos/{repo}/compare/{}...{}",
            path_escape(sha),
            path_escape(branch).replace("%2F", "/")
        );
        match self.rest_json::<Comparison>(Method::GET, &path, None).await {
            Ok(found) => {
                let contained = found.status == "identical" || found.status == "ahead";
                Ok((found.base_commit.sha, contained))
            }
            Err(error) if error.is_not_found() => Err(Error::NotOnRemote(format!(
                "branch {branch} or commit {sha} not found in {repo}: push them first"
            ))),
            Err(error) => Err(error.describe().at(format!(
                "comparing commit {sha} with branch {branch} of {repo}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bodies_keep_where_the_work_stopped_and_its_text() {
        let handoff = Handoff {
            branch: "feat/x".into(),
            sha: "abc".into(),
            related: Some(7),
            text: "First\n\nSecond".into(),
            ..Handoff::default()
        };
        let body = handoff.body();
        assert_eq!(
            body,
            "Branch: feat/x\nCommit: abc\nTicket: #7\n\nFirst\n\nSecond"
        );
        let read = Handoff::parse(Ticket::default(), &body.replace('\n', "\r\n")).unwrap();
        assert_eq!((read.branch.as_str(), read.sha.as_str()), ("feat/x", "abc"));
        assert_eq!(
            (read.related, read.text.as_str()),
            (Some(7), "First\n\nSecond")
        );
        let bare = Handoff::parse(Ticket::default(), "Branch: a\nCommit: b\nTicket: #x").unwrap();
        assert_eq!((bare.related, bare.text.as_str()), (None, ""));
        for body in ["", "Branch: a", "Commit: b", "text\n\nBranch: a\nCommit: b"] {
            assert!(Handoff::parse(Ticket::default(), body).is_none(), "{body}");
        }
    }
}
