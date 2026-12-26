//! One ticket: reading it, creating it, and changing it.

use super::{
    Client, Project, STATE_CLOSED, STATE_OPEN, STATUS_DOING, STATUS_DONE, STATUS_TODO, Visibility,
    decode, encode,
    epic::{LABEL_EPIC, Relative},
    equal_fold,
    handoff::LABEL_HANDOFF,
    metadata::{COMPONENT_FIELD, LABEL_PREFIX, Metadata, Nodes, PageInfo},
};
use crate::{
    error::{At, Error, Result},
    github::http::Method,
    text::{path_error, path_escape, quote},
};
use chrono::{DateTime, Days, FixedOffset, Local, TimeDelta};
use regex::Regex;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::LazyLock,
    time::Duration,
};

const RELATION_LIMIT: usize = 100;
const COMMENTS_LIMIT: usize = 100;
/// The largest page GitHub serves. A shorter page could hide the blocked label or a
/// routing label, and each ticket holds only a few labels.
pub const LABELS_LIMIT: usize = 100;
/// GitHub's maximum per parent, so one page holds them all.
pub const SUB_ISSUES_LIMIT: usize = 100;
/// The most characters GitHub accepts in an issue or comment body.
const MAX_BODY: usize = 65536;

const LABEL_BLOCKED: &str = "blocked";
const BOARD_ITEM_READS: usize = 3;
const BOARD_ITEM_WAIT: Duration = Duration::from_secs(2);

/// What routes a ticket and gives its board status, without its relations. An epic
/// reads its tickets with these.
pub static BOARD_TICKET_FIELDS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "id number title state url createdAt updatedAt
  labels(first: {LABELS_LIMIT}) {{ nodes {{ name }} }}
  projectItems(first: 5) {{
    nodes {{
      id updatedAt project {{ id }}
      fieldValueByName(name: \"Status\") {{ ... on ProjectV2ItemFieldSingleSelectValue {{ name }} }}
      component: fieldValueByName(name: {}) {{ ... on ProjectV2ItemFieldSingleSelectValue {{ name }} }}
    }}
  }}",
        quote(COMPONENT_FIELD)
    )
});

/// The shared selection for one ticket. Reading blockers, parents, and board status
/// here keeps list and claim commands to a single request.
pub static TICKET_FIELDS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{}
  issueDependenciesSummary {{ blockedBy }}
  parent {{
    number state issueDependenciesSummary {{ blockedBy }} labels(first: {LABELS_LIMIT}) {{ nodes {{ name }} }}
    parent {{ number state issueDependenciesSummary {{ blockedBy }} }}
  }}
  subIssueStates: subIssues(first: {SUB_ISSUES_LIMIT}) {{ nodes {{ state }} }}",
        *BOARD_TICKET_FIELDS
    )
});

pub static DETAIL_FIELDS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{}
      body
      blockedBy(first: {RELATION_LIMIT}) {{ nodes {{ number state }} pageInfo {{ hasNextPage endCursor }} }}
      blocking(first: {RELATION_LIMIT}) {{ nodes {{ number state }} pageInfo {{ hasNextPage endCursor }} }}
      labels(first: {LABELS_LIMIT}) {{ pageInfo {{ hasNextPage endCursor }} }}
      subIssues(first: {SUB_ISSUES_LIMIT}) {{ nodes {{ number title state }} }}
      comments(first: {COMMENTS_LIMIT}) {{ nodes {{ id author {{ login }} createdAt body }} pageInfo {{ hasNextPage endCursor }} }}",
        *TICKET_FIELDS
    )
});

/// Reads a ticket with its parent in full, so that closing the last open ticket of an
/// epic can close the epic without another read.
static CLOSE_FIELDS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{fields}
  epicParent: parent {{ {fields} }}",
        fields = *TICKET_FIELDS
    )
});

type Time = DateTime<FixedOffset>;

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct IssueRef {
    number: i64,
    state: String,
}

/// A label connection read for names only.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct LabelNames {
    nodes: Vec<Name>,
    #[serde(rename = "pageInfo")]
    page_info: PageInfo,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct Name {
    name: String,
}

impl LabelNames {
    pub fn has(&self, name: &str) -> bool {
        self.nodes.iter().any(|label| equal_fold(&label.name, name))
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct DependencySummary {
    /// GitHub counts open dependencies here, including those past the first page.
    blocked_by: usize,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct AncestorNode {
    number: i64,
    state: String,
    issue_dependencies_summary: DependencySummary,
    labels: LabelNames,
    parent: Option<Box<AncestorNode>>,
}

impl AncestorNode {
    fn blocked(&self) -> bool {
        self.state == STATE_OPEN && self.issue_dependencies_summary.blocked_by > 0
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct IdNode {
    pub id: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct ItemNode {
    id: String,
    updated_at: Option<Time>,
    project: IdNode,
    field_value_by_name: Name,
    component: Name,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TicketNode {
    id: String,
    pub number: i64,
    title: String,
    state: String,
    url: String,
    pub created_at: Option<Time>,
    updated_at: Option<Time>,
    pub labels: LabelNames,
    issue_dependencies_summary: DependencySummary,
    blocked_by: Nodes<IssueRef>,
    parent: Option<AncestorNode>,
    /// Counts states itself because `subIssuesSummary` leaves tickets closed as not
    /// planned out of its completed count.
    sub_issue_states: Nodes<IssueRef>,
    project_items: Nodes<ItemNode>,
}

/// One issue in the tracker.
#[derive(Clone, Debug, Default)]
pub struct Ticket {
    pub id: String,
    pub number: i64,
    pub title: String,
    pub state: String,
    pub url: String,
    pub project: Option<String>,
    pub labels: Vec<String>,
    /// The board column, empty when the ticket has none.
    pub status: String,
    pub parent: Option<i64>,
    pub parent_epic: bool,
    pub blockers: Vec<i64>,
    pub(super) has_blockers: bool,
    pub parent_blocked: bool,
    pub sub_issues: usize,
    pub open_sub_issues: usize,
    pub activity: Option<Time>,
    pub created: Option<Time>,
    pub(super) item: Option<BoardItem>,
    /// The project came from the ticket's board rather than from a label.
    pub(super) board_routed: bool,
    pub(super) items: Vec<BoardItem>,
}

/// A ticket's place on one board. A ticket can be on several, because GitHub Projects
/// is not limited to the boards this tool manages.
#[derive(Clone, Debug, Default)]
pub(super) struct BoardItem {
    pub id: String,
    pub board_id: String,
    pub status: String,
    pub component: String,
}

fn open_numbers(refs: &[IssueRef]) -> Vec<i64> {
    refs.iter()
        .filter(|issue| issue.state == STATE_OPEN)
        .map(|issue| issue.number)
        .collect()
}

impl TicketNode {
    pub fn ticket(&self) -> Ticket {
        let mut ticket = Ticket {
            id: self.id.clone(),
            number: self.number,
            title: self.title.clone(),
            state: self.state.clone(),
            url: self.url.clone(),
            created: self.created_at,
            blockers: open_numbers(&self.blocked_by.nodes),
            has_blockers: self.issue_dependencies_summary.blocked_by > 0,
            activity: self.updated_at,
            sub_issues: self.sub_issue_states.nodes.len(),
            open_sub_issues: open_numbers(&self.sub_issue_states.nodes).len(),
            ..Ticket::default()
        };
        for label in &self.labels.nodes {
            let Some(name) = label.name.strip_prefix(LABEL_PREFIX) else {
                ticket.labels.push(label.name.clone());
                continue;
            };
            // A component's label is more specific than its repository's.
            let specific = ticket
                .project
                .as_ref()
                .is_some_and(|project| project.starts_with(&format!("{name}/")));
            if !specific {
                ticket.project = Some(name.to_owned()).filter(|name| !name.is_empty());
            }
        }
        if let Some(parent) = &self.parent {
            ticket.parent = Some(parent.number).filter(|number| *number != 0);
            ticket.parent_epic = parent.labels.has(LABEL_EPIC);
            ticket.parent_blocked =
                parent.blocked() || parent.parent.as_ref().is_some_and(|node| node.blocked());
        }
        for item in &self.project_items.nodes {
            ticket.items.push(BoardItem {
                id: item.id.clone(),
                board_id: item.project.id.clone(),
                status: item.field_value_by_name.name.clone(),
                component: item.component.name.clone(),
            });
            ticket.activity = ticket.activity.max(item.updated_at);
        }
        ticket
    }
}

impl Ticket {
    /// Make a ticket's item on the board the current one, and report whether the
    /// ticket is on it.
    pub(super) fn use_board(&mut self, board_id: &str) -> bool {
        let Some(item) = self.items.iter().find(|item| item.board_id == board_id) else {
            return false;
        };
        self.status.clone_from(&item.status);
        self.item = Some(item.clone());
        true
    }

    fn route_to(&mut self, meta: &Metadata) -> bool {
        for project in &meta.projects {
            // A component shares its repository's board, whose Component value picks
            // it.
            if !project.is_component() && self.use_board(&project.board_id) {
                self.route_by_board(meta, &project.name);
                return true;
            }
        }
        false
    }

    /// Give a ticket the project its current board item stands for.
    pub(super) fn route_by_board(&mut self, meta: &Metadata, root: &str) {
        let component = self
            .item
            .as_ref()
            .map_or("", |item| item.component.as_str());
        self.project = Some(meta.board_project(root, component));
        self.board_routed = true;
    }

    /// Whether a ticket can be picked up: routed to a project, open, unblocked, with
    /// no blocked ancestor and no open sub-issues, not in progress, and neither a
    /// handoff nor an epic. An unrouted ticket waits for someone to give it a project.
    /// A parent waits for its children, so the work gets claimed rather than its
    /// container, and an epic is a container even before it has tickets. The blocked
    /// label covers waits with no ticket to name, such as a person's input.
    pub fn is_ready(&self) -> bool {
        self.project.is_some()
            && self.state == STATE_OPEN
            && !self.has_blockers
            && !self.parent_blocked
            && self.open_sub_issues == 0
            && self.status != STATUS_DOING
            && self.status != STATUS_DONE
            && !self.is_labelled(LABEL_BLOCKED)
            && !self.is_handoff()
            && !self.is_epic()
    }

    /// Whether the ticket hands work to the next agent. It is picked up with handoff
    /// take, not claimed as ready work.
    pub fn is_handoff(&self) -> bool {
        self.is_labelled(LABEL_HANDOFF)
    }

    /// Whether the ticket groups other tickets. Agents claim its tickets, never the
    /// epic itself.
    pub fn is_epic(&self) -> bool {
        self.is_labelled(LABEL_EPIC)
    }

    pub fn is_open(&self) -> bool {
        self.state == STATE_OPEN
    }

    pub fn is_closed(&self) -> bool {
        self.state == STATE_CLOSED
    }

    /// Whether the ticket is an open epic whose tickets are all closed. A claimed epic
    /// stays open, because closing it would take the ticket from whoever holds it, and
    /// so does a blocked one, because something still has to happen first.
    pub fn is_closable(&self) -> bool {
        self.is_epic()
            && self.is_open()
            && self.sub_issues > 0
            && self.open_sub_issues == 0
            && self.status != STATUS_DOING
            && !self.has_blockers
            && !self.is_labelled(LABEL_BLOCKED)
    }

    pub fn is_labelled(&self, name: &str) -> bool {
        self.labels.iter().any(|label| equal_fold(label, name))
    }

    /// Whether the ticket is in Doing with no activity for a number of days.
    pub fn is_stale(&self, days: i64, now: DateTime<Local>) -> bool {
        self.is_open()
            && self.status == STATUS_DOING
            && self
                .activity
                .is_none_or(|activity| activity < days_before(now, days))
    }

    pub fn project_name(&self) -> &str {
        self.project.as_deref().unwrap_or_default()
    }
}

/// The same time of day a number of days earlier.
fn days_before(now: DateTime<Local>, days: i64) -> DateTime<Local> {
    let count = Days::new(days.unsigned_abs());
    let shifted = if days < 0 {
        now.checked_add_days(count)
    } else {
        now.checked_sub_days(count)
    };
    shifted
        .or_else(|| now.checked_sub_signed(TimeDelta::try_days(days)?))
        .unwrap_or(if days < 0 {
            DateTime::<chrono::Utc>::MAX_UTC.into()
        } else {
            DateTime::<chrono::Utc>::MIN_UTC.into()
        })
}

/// A comment on a ticket.
#[derive(Clone, Debug, Default)]
pub struct Comment {
    pub author: String,
    pub created: Option<Time>,
    pub body: String,
    pub(super) id: String,
}

/// A ticket with its text, relations, and attachment URLs.
#[derive(Clone, Debug, Default)]
pub struct TicketDetail {
    pub ticket: Ticket,
    pub body: String,
    pub comments: Vec<Comment>,
    pub blocking: Vec<i64>,
    pub sub_issues: Vec<SubIssue>,
    pub attachments: Vec<String>,
    pub visibility: Visibility,
}

/// A child ticket.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct SubIssue {
    pub number: i64,
    pub title: String,
    pub state: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct Author {
    login: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct CommentNode {
    id: String,
    author: Author,
    created_at: Option<Time>,
    body: String,
}

impl From<CommentNode> for Comment {
    fn from(node: CommentNode) -> Self {
        Self {
            author: node.author.login,
            created: node.created_at,
            body: node.body,
            id: node.id,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DetailNode {
    #[serde(flatten)]
    pub ticket: TicketNode,
    body: String,
    blocking: Nodes<IssueRef>,
    sub_issues: Nodes<SubIssue>,
    comments: Nodes<CommentNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RelationPage {
    blocked_by: Option<Nodes<IssueRef>>,
    blocking: Option<Nodes<IssueRef>>,
    labels: Option<LabelNames>,
}

fn next_relation_page(
    number: i64,
    field: &str,
    current: &PageInfo,
    seen: &mut HashSet<String>,
) -> Result<Option<String>> {
    if !current.has_next_page {
        return Ok(None);
    }
    let cursor = &current.end_cursor;
    if cursor.is_empty() || !seen.insert(format!("{field}:{cursor}")) {
        return Err(Error::message(format!(
            "reading {field} on ticket #{number}: missing or repeated page cursor"
        )));
    }
    let (limit, selection) = if field == "labels" {
        (LABELS_LIMIT, "name")
    } else {
        (RELATION_LIMIT, "number state")
    };
    Ok(Some(format!(
        "{field}(first: {limit}, after: {}) {{ nodes {{ {selection} }} pageInfo {{ hasNextPage endCursor }} }}",
        quote(cursor)
    )))
}

pub static ATTACHMENT_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"https://github\.com/user-attachments/(?:assets|files)/[A-Za-z0-9._~%/-]+")
        .expect("the pattern is valid")
});

/// The most tickets one inspect reads together on the first page.
pub const MAX_INSPECT: usize = 50;

pub fn unique_numbers(numbers: impl IntoIterator<Item = i64>) -> Vec<i64> {
    let mut seen = HashSet::new();
    numbers
        .into_iter()
        .filter(|number| seen.insert(*number))
        .collect()
}

/// Name tickets in errors: "ticket #1" or "tickets #1, #2".
fn ticket_numbers(numbers: &[i64]) -> String {
    let parts: Vec<_> = numbers.iter().map(|number| format!("#{number}")).collect();
    let noun = if parts.len() == 1 {
        "ticket"
    } else {
        "tickets"
    };
    format!("{noun} {}", parts.join(", "))
}

/// The links in a ticket's text that patterns match, in order and each once.
fn find_attachments(body: &str, comments: &[Comment], patterns: &[&Regex]) -> Vec<String> {
    let mut urls: Vec<String> = Vec::new();
    for text in std::iter::once(body).chain(comments.iter().map(|comment| comment.body.as_str())) {
        for link in patterns.iter().flat_map(|pattern| pattern.find_iter(text)) {
            if !urls.iter().any(|url| url == link.as_str()) {
                urls.push(link.as_str().to_owned());
            }
        }
    }
    urls
}

/// A new ticket.
#[derive(Clone, Debug, Default)]
pub struct CreateOptions {
    pub project: String,
    pub title: String,
    pub body: String,
    pub discovered_from: Option<i64>,
    /// The epic the ticket belongs to.
    pub epic: Option<i64>,
    pub blocked_by: Vec<i64>,
    pub blocking: Vec<i64>,
    pub labels: Vec<String>,
    pub attachments: Vec<String>,
    /// Labels the ticket carries from creation, such as a handoff's.
    pub label_ids: Vec<String>,
    /// Tickets that become the new ticket's sub-issues, for a new epic.
    pub children: Vec<i64>,
}

impl CreateOptions {
    fn reservation(&self) -> String {
        let kind = if self.label_ids.is_empty() {
            "issue"
        } else {
            "epic"
        };
        Sha256::digest(encode(&json!([self.project, kind, self.title.trim()])))
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    fn text(&self) -> String {
        let Some(from) = self.discovered_from else {
            return self.body.clone();
        };
        let line = format!("Discovered while working on #{from}");
        if self.body.is_empty() {
            return line;
        }
        format!("{}\n\n{line}", self.body)
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CreatedTicket {
    id: String,
    url: String,
    number: i64,
}

impl CreatedTicket {
    fn confirmed(&self) -> bool {
        self.number > 0 && !self.id.is_empty() && !self.url.is_empty()
    }
}

/// A ticket that could not be finished. Keep the handoff slot if GitHub may have
/// received the create, even if it never returned the ticket number.
pub(super) struct Unfinished {
    pub may_exist: bool,
    pub error: Error,
}

impl From<Error> for Unfinished {
    fn from(error: Error) -> Self {
        Self {
            may_exist: false,
            error,
        }
    }
}

/// Refuse a body GitHub would reject, before any request. GitHub counts characters,
/// not bytes.
pub fn check_body_length(body: &str) -> Result<()> {
    let length = body.chars().count();
    if length > MAX_BODY {
        return Err(Error::message(format!(
            "body is {length} characters, over GitHub's {MAX_BODY}: attach long output as a file with --attach"
        )));
    }
    Ok(())
}

/// Stop before any request when a file to attach cannot be read.
pub fn check_files(files: &[String]) -> Result<()> {
    for file in files {
        std::fs::metadata(file).map_err(|error| {
            Error::message(path_error("stat", Path::new(file), &error)).at("attachment")
        })?;
    }
    Ok(())
}

/// Keep routing labels under project add and issue move, and the labels that make a
/// ticket an epic or a handoff under their own commands, which keep the rules those
/// tickets follow.
pub fn check_plain_labels(labels: &[String]) -> Result<()> {
    for label in labels {
        let name = quote(label);
        if label.starts_with(LABEL_PREFIX) {
            return Err(Error::message(format!(
                "label {name} routes a ticket: use issue move instead"
            )));
        }
        if equal_fold(label, LABEL_EPIC) {
            return Err(Error::message(format!(
                "label {name} makes a ticket an epic: use epic create, epic promote, or epic demote instead"
            )));
        }
        if equal_fold(label, LABEL_HANDOFF) {
            return Err(Error::message(format!(
                "label {name} makes a ticket a handoff: use handoff create instead"
            )));
        }
    }
    Ok(())
}

pub fn status_mutation(
    alias: &str,
    project: &Project,
    item_id: &str,
    status: &str,
) -> Result<String> {
    let option = project.status_options.get(status).ok_or_else(|| {
        Error::message(format!(
            "board for {} has no {status} column: run project add {}",
            project.name, project.repo
        ))
    })?;
    Ok(select_mutation(
        alias,
        project,
        item_id,
        &project.status_field_id,
        option,
    ))
}

fn select_mutation(
    alias: &str,
    project: &Project,
    item_id: &str,
    field_id: &str,
    option_id: &str,
) -> String {
    format!(
        "{alias}: updateProjectV2ItemFieldValue(input: {{projectId: {}, itemId: {}, fieldId: {}, value: {{singleSelectOptionId: {}}}}}) {{ clientMutationId }}",
        quote(&project.board_id),
        quote(item_id),
        quote(field_id),
        quote(option_id)
    )
}

/// Set a board item's Component value to the project's component, or clear it for the
/// repository. `None` when the board has no Component field or no option for the
/// component, so the value cannot route the ticket.
fn component_mutation(alias: &str, project: &Project, item_id: &str) -> Option<String> {
    if project.component_field_id.is_empty() {
        return None;
    }
    if !project.is_component() {
        return Some(format!(
            "{alias}: clearProjectV2ItemFieldValue(input: {{projectId: {}, itemId: {}, fieldId: {}}}) {{ clientMutationId }}",
            quote(&project.board_id),
            quote(item_id),
            quote(&project.component_field_id)
        ));
    }
    let option = project.component_options.get(project.component_name())?;
    Some(select_mutation(
        alias,
        project,
        item_id,
        &project.component_field_id,
        option,
    ))
}

/// Set a new item's Component value, which only a component's ticket gets.
fn component_of_new_item(project: &Project, item_id: &str) -> Option<String> {
    component_mutation("component", project, item_id).filter(|_| project.is_component())
}

fn block_mutation(alias: &str, issue_id: &str, blocker_id: &str) -> String {
    format!(
        "{alias}: addBlockedBy(input: {{issueId: {}, blockingIssueId: {}}}) {{ clientMutationId }}",
        quote(issue_id),
        quote(blocker_id)
    )
}

pub fn sub_issue_mutation(
    alias: &str,
    name: &str,
    issue_id: &str,
    sub_issue_id: &str,
    replace: bool,
) -> String {
    let replace = if replace { ", replaceParent: true" } else { "" };
    format!(
        "{alias}: {name}(input: {{issueId: {}, subIssueId: {}{replace}}}) {{ clientMutationId }}",
        quote(issue_id),
        quote(sub_issue_id)
    )
}

pub fn comment_mutation(ticket: &Ticket, body: &str) -> String {
    format!(
        "comment: addComment(input: {{subjectId: {}, body: {}}}) {{ clientMutationId }}",
        quote(&ticket.id),
        quote(body)
    )
}

/// Ticket fields to change. Absent fields stay unchanged.
#[derive(Clone, Debug, Default)]
pub struct EditOptions {
    pub title: Option<String>,
    pub body: Option<String>,
    pub attachments: Vec<String>,
}

pub const REASON_COMPLETED: &str = "completed";
pub const REASON_NOT_PLANNED: &str = "not-planned";
const REASON_DUPLICATE: &str = "duplicate";

/// The evidence for closing a ticket: merged pull requests, a pull request whose head
/// landed without GitHub marking it merged, or a reason. The comment, when set, is
/// posted with the close.
#[derive(Clone, Debug, Default)]
pub struct CloseOptions {
    pub pull_requests: Vec<String>,
    pub landed: Option<String>,
    pub reason: Option<String>,
    pub comment: Option<String>,
}

impl CloseOptions {
    pub fn reason(reason: &str) -> Self {
        Self {
            reason: Some(reason.to_owned()),
            ..Self::default()
        }
    }

    fn state_reason(&self) -> Result<&'static str> {
        match self.reason.as_deref().unwrap_or_default() {
            "" | REASON_COMPLETED => Ok("COMPLETED"),
            REASON_NOT_PLANNED => Ok("NOT_PLANNED"),
            REASON_DUPLICATE => Ok("DUPLICATE"),
            reason => Err(Error::message(format!(
                "invalid reason {}: expected {REASON_COMPLETED}, {REASON_NOT_PLANNED}, or {REASON_DUPLICATE}",
                quote(reason)
            ))),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct CloseNode {
    #[serde(flatten)]
    ticket: TicketNode,
    epic_parent: Option<TicketNode>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RepositoryReply {
    repository: HashMap<String, Value>,
}

impl RepositoryReply {
    fn is_private(&self) -> Option<Result<bool>> {
        let value = self.repository.get("isPrivate")?;
        Some(value.as_bool().ok_or_else(|| {
            Error::message(format!("json: expected a boolean, got {value}"))
                .at("reading tracker visibility")
        }))
    }

    fn node<N: DeserializeOwned>(&self, number: i64) -> Result<Option<N>> {
        self.repository
            .get(&format!("n{number}"))
            .map(|node| {
                serde_json::from_value(node.clone()).map_err(|error| {
                    Error::message(format!("json: {error}")).at(format!("reading ticket #{number}"))
                })
            })
            .transpose()
    }
}

impl Client {
    pub(super) async fn read_ticket(&self, number: i64) -> Result<Ticket> {
        let node: TicketNode = self.read_issue(number, &TICKET_FIELDS).await?;
        self.routed(node.ticket())
            .await
            .at(format!("reading ticket #{number}"))
    }

    /// Read one issue of the tracker with the given fields.
    pub(super) async fn read_issue<N>(&self, number: i64, fields: &str) -> Result<N>
    where
        N: DeserializeOwned,
    {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Repository<N> {
            #[serde(default)]
            is_private: bool,
            issue: Option<N>,
        }
        #[derive(Deserialize)]
        struct Response<N> {
            repository: Option<Repository<N>>,
        }
        impl<N> Default for Response<N> {
            fn default() -> Self {
                Self { repository: None }
            }
        }
        let query = format!(
            "query($owner: String!, $name: String!, $number: Int!) {{
  repository(owner: $owner, name: $name) {{ isPrivate issue(number: $number) {{ {fields} }} }}
}}"
        );
        let reply = self
            .query::<Response<N>>(&query, self.variables(json!({ "number": number })))
            .await;
        let repository = match reply.error {
            Some(error) if !error.is_unknown_id() => {
                return Err(error.at(format!("reading ticket #{number}")));
            }
            Some(_) => None,
            None => reply.data.repository,
        };
        match repository {
            Some(Repository {
                is_private,
                issue: Some(issue),
            }) => {
                self.check_private(is_private)?;
                Ok(issue)
            }
            _ => Err(Error::message(format!(
                "ticket #{number} not found in {}",
                self.repo
            ))),
        }
    }

    /// Give a ticket with no routing label the project whose board holds it, so a
    /// ticket created inside a board needs no label. A label wins when the two
    /// disagree. An unknown board or project can be one registered on another machine,
    /// so it refreshes the cached IDs once. A ticket takes its item and status only
    /// from its project's board, because GitHub lists a ticket's boards in no
    /// particular order and an item on another board rejects that board's fields. A
    /// ticket on no registered board has no item, so writes leave its other boards
    /// alone.
    pub(super) async fn routed(&self, mut ticket: Ticket) -> Result<Ticket> {
        if ticket.items.is_empty() {
            return Ok(ticket);
        }
        let mut meta = self.metadata().await?;
        if let Some(name) = ticket.project.clone() {
            if meta.project(&name).is_none() && self.check_boards() {
                meta = self.refresh_metadata().await?;
            }
            let board = meta
                .project(&name)
                .map_or("", |project| project.board_id.as_str());
            ticket.use_board(board);
            return Ok(ticket);
        }
        if ticket.route_to(&meta) || !self.check_boards() {
            return Ok(ticket);
        }
        ticket.route_to(&*self.refresh_metadata().await?);
        Ok(ticket)
    }

    /// Whether this is the first ticket of the run on an unknown board or project.
    fn check_boards(&self) -> bool {
        !std::mem::replace(&mut self.state.borrow_mut().boards_checked, true)
    }

    /// Read a ticket with everything an agent needs to work on it.
    pub(super) async fn inspect_ticket(&self, number: i64) -> Result<TicketDetail> {
        let mut details = self.inspect_tickets(&[number]).await?;
        Ok(details.remove(0))
    }

    /// Read tickets in the order given, each repeated number once. Batch the first
    /// page, then finish each ticket's comments, labels and relationships.
    pub async fn inspect_tickets(&self, numbers: &[i64]) -> Result<Vec<TicketDetail>> {
        let numbers = unique_numbers(numbers.iter().copied());
        if numbers.len() > MAX_INSPECT {
            return Err(Error::message(format!(
                "inspect at most {MAX_INSPECT} tickets at once, not {}",
                numbers.len()
            )));
        }
        let (details, missing) = self.read_details(&numbers).await?;
        if !missing.is_empty() {
            return Err(Error::message(format!(
                "{} not found in {}",
                ticket_numbers(&missing),
                self.repo
            )));
        }
        Ok(details)
    }

    /// Batch the first page of up to [`MAX_INSPECT`] tickets and report missing numbers.
    pub(super) async fn read_details(
        &self,
        numbers: &[i64],
    ) -> Result<(Vec<TicketDetail>, Vec<i64>)> {
        let mut query = "query($owner: String!, $name: String!) {\n  repository(owner: $owner, name: $name) {\n    isPrivate".to_owned();
        for number in numbers {
            query.push_str(&format!(
                "\n    n{number}: issue(number: {number}) {{\n      {}\n    }}",
                *DETAIL_FIELDS
            ));
        }
        query.push_str("\n  }\n}");
        let reply = self
            .query::<RepositoryReply>(&query, self.variables(Value::Null))
            .await;
        let place = || format!("reading {}", ticket_numbers(numbers));
        let error = match reply.error {
            Some(error) if !error.is_unknown_id() => return Err(error.at(place())),
            error => error,
        };
        let mut nodes = Vec::new();
        let mut missing = Vec::new();
        for &number in numbers {
            match reply.data.node::<DetailNode>(number)? {
                Some(node) => nodes.push((number, node)),
                None => missing.push(number),
            }
        }
        // A not-found error with no missing ticket is about something else.
        if let Some(error) = error.filter(|_| missing.is_empty()) {
            return Err(error.at(place()));
        }
        if nodes.is_empty() {
            return Ok((Vec::new(), missing));
        }
        let is_private = reply.data.is_private().unwrap_or_else(|| {
            Err(Error::message("unexpected end of JSON input").at("reading tracker visibility"))
        })?;
        self.check_private(is_private)?;
        let mut details = Vec::with_capacity(nodes.len());
        for (number, node) in nodes {
            details.push(self.detail(number, node).await?);
        }
        Ok((details, missing))
    }

    /// Ask for the unfinished connections together. Do not silently truncate a
    /// ticket when GitHub omits a requested connection or returns a stale cursor.
    async fn complete_relations(&self, number: i64, issue: &mut DetailNode) -> Result<()> {
        let mut seen = HashSet::new();
        loop {
            let mut fields = Vec::new();
            for (name, info) in [
                ("blockedBy", &issue.ticket.blocked_by.page_info),
                ("blocking", &issue.blocking.page_info),
                ("labels", &issue.ticket.labels.page_info),
            ] {
                if let Some(field) = next_relation_page(number, name, info, &mut seen)? {
                    fields.push(field);
                }
            }
            if fields.is_empty() {
                return Ok(());
            }
            let page: RelationPage = self.read_issue(number, &fields.join(" ")).await?;
            let missing =
                |name| Error::message(format!("reading {name} on ticket #{number}: missing page"));
            for (name, connection, next) in [
                ("blockedBy", &mut issue.ticket.blocked_by, page.blocked_by),
                ("blocking", &mut issue.blocking, page.blocking),
            ] {
                if connection.page_info.has_next_page {
                    let next = next.ok_or_else(|| missing(name))?;
                    connection.nodes.extend(next.nodes);
                    connection.page_info = next.page_info;
                }
            }
            let labels = &mut issue.ticket.labels;
            if labels.page_info.has_next_page {
                let next = page.labels.ok_or_else(|| missing("labels"))?;
                labels.nodes.extend(next.nodes);
                labels.page_info = next.page_info;
            }
        }
    }

    pub(super) async fn detail(&self, number: i64, mut issue: DetailNode) -> Result<TicketDetail> {
        self.complete_relations(number, &mut issue).await?;
        let ticket = self
            .routed(issue.ticket.ticket())
            .await
            .at(format!("reading ticket #{number}"))?;
        let mut detail = TicketDetail {
            ticket,
            body: issue.body,
            blocking: open_numbers(&issue.blocking.nodes),
            sub_issues: issue.sub_issues.nodes,
            comments: issue.comments.nodes.into_iter().map(Into::into).collect(),
            ..TicketDetail::default()
        };
        if issue.comments.page_info.has_next_page {
            let cursor = issue.comments.page_info.end_cursor;
            detail
                .comments
                .extend(self.remaining_comments(number, cursor).await?);
        }
        detail.attachments = find_attachments(
            &detail.body,
            &detail.comments,
            &[&ATTACHMENT_URL, &self.release_asset_url()],
        );
        if let Some(name) = &detail.ticket.project
            && let Ok(meta) = self.metadata().await
            && let Some(project) = meta.project(name)
        {
            detail.visibility = project.visibility;
        }
        Ok(detail)
    }

    async fn remaining_comments(&self, number: i64, mut cursor: String) -> Result<Vec<Comment>> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Issue {
            comments: Nodes<CommentNode>,
        }
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Repository {
            issue: Issue,
        }
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Response {
            repository: Repository,
        }
        let query = format!(
            "query($owner: String!, $name: String!, $number: Int!, $after: String) {{
  repository(owner: $owner, name: $name) {{
    issue(number: $number) {{
      comments(first: {COMMENTS_LIMIT}, after: $after) {{ nodes {{ id author {{ login }} createdAt body }} pageInfo {{ hasNextPage endCursor }} }}
    }}
  }}
}}"
        );
        let mut comments = Vec::new();
        loop {
            let variables = self.variables(json!({ "number": number, "after": cursor }));
            let response: Response = self
                .query(&query, variables)
                .await
                .ok()
                .at("reading comments")?;
            let page = response.repository.issue.comments;
            comments.extend(page.nodes.into_iter().map(Comment::from));
            if !page.page_info.has_next_page {
                return Ok(comments);
            }
            cursor = page.page_info.end_cursor;
        }
    }

    /// Resolve ticket numbers to node IDs in one request.
    pub(super) async fn issue_ids(&self, numbers: &[i64]) -> Result<HashMap<i64, String>> {
        let nodes: HashMap<i64, IdNode> = self.read_nodes(numbers, "id").await?;
        Ok(nodes
            .into_iter()
            .map(|(number, node)| (number, node.id))
            .collect())
    }

    /// Read several tickets with the given fields in one request. A ticket GitHub does
    /// not have fails the read.
    pub(super) async fn read_nodes<N>(
        &self,
        numbers: &[i64],
        fields: &str,
    ) -> Result<HashMap<i64, N>>
    where
        N: DeserializeOwned,
    {
        if numbers.is_empty() {
            return Ok(HashMap::new());
        }
        let selection: String = numbers
            .iter()
            .map(|number| format!(" n{number}: issue(number: {number}) {{ {fields} }}"))
            .collect();
        let query = format!(
            "query($owner: String!, $name: String!) {{ repository(owner: $owner, name: $name) {{ isPrivate{selection} }} }}"
        );
        let reply = self
            .query::<RepositoryReply>(&query, self.variables(Value::Null))
            .await
            .ok()
            .map_err(|error| {
                if error.is_unknown_id() {
                    let numbers = crate::text::join(numbers, " ");
                    Error::message(format!(
                        "one of tickets [{numbers}] does not exist in {}",
                        self.repo
                    ))
                } else {
                    error.at("reading tickets")
                }
            })?;
        self.check_private(reply.is_private().transpose()?.unwrap_or(false))?;
        let mut nodes = HashMap::with_capacity(numbers.len());
        for &number in numbers {
            let node = reply.node(number)?.ok_or_else(|| {
                Error::message(format!("ticket #{number} not found in {}", self.repo))
            })?;
            nodes.insert(number, node);
        }
        Ok(nodes)
    }

    /// Create a ticket on its project board with status Todo. A failure after creation
    /// names the ticket so the caller can finish it instead of duplicating it.
    pub async fn create_ticket(&self, options: &CreateOptions) -> Result<Ticket> {
        self.try_create(options, true)
            .await
            .map_err(|unfinished| unfinished.error)
    }

    pub(super) async fn try_create(
        &self,
        options: &CreateOptions,
        reserve: bool,
    ) -> Result<Ticket, Unfinished> {
        let mut body = options.text();
        check_files(&options.attachments)?;
        check_plain_labels(&options.labels)?;
        check_body_length(&body)?;
        self.lookup_project(&options.project).await?;
        let related = [&options.blocked_by, &options.blocking, &options.children]
            .into_iter()
            .flatten()
            .copied()
            .chain(options.epic);
        let relatives = self.relatives(&unique_numbers(related)).await?;
        let relative = |number: i64| -> &Relative {
            relatives
                .get(&number)
                .expect("every related ticket was read")
        };
        if let Some(epic) = options.epic {
            relative(epic).check_epic(epic)?;
            relative(epic).check_room(epic, 1)?;
        }
        for &child in &options.children {
            relative(child).check_new_child(child)?;
        }
        let ids: HashMap<i64, String> = relatives
            .iter()
            .map(|(number, relative)| (*number, relative.id.clone()))
            .collect();
        let project = self.lookup_board(&options.project).await?;
        let reservation = if reserve {
            let key = options.reservation();
            let marker = format!("<!-- issue-tracker:create:{key} -->");
            if !body.is_empty() {
                body.push_str("\n\n");
            }
            body.push_str(&marker);
            check_body_length(&body)?;
            // The reservation is shared across machines and outlives the command.
            // Never release it on an ambiguous response or a failed lookup.
            if let Err(error) = self.create_ref(&format!("ticket-creates/{key}")).await? {
                if !error.is_claim_conflict() {
                    return Err(error.at("reserving ticket creation").into());
                }
                return Err(match self.find_created_ticket(&project, &options.title, &marker).await? {
                    Some(created) => Error::message(format!(
                        "ticket #{} already exists: inspect it and finish any missing setup instead of creating it again ({})",
                        created.number, created.url
                    )),
                    None => Error::message(format!("ticket creation is already reserved (ticket-creates/{key}) but no matching ticket is visible in the project's latest 100 tickets; no new ticket was submitted")),
                }.into());
            }
            Some((key, marker))
        } else {
            None
        };
        let meta = self.metadata().await?;
        let project = self.require_board(meta.known_project(&project.name)?.clone())?;
        let created = match self
            .insert_ticket(&meta, &project, options, &body, &ids)
            .await
        {
            Ok(created) => created,
            Err(error) => {
                // Authentication, permission and rate-limit rejections happen before
                // the mutation executes. Other failures don't prove that it didn't.
                if error
                    .http()
                    .is_some_and(|http| matches!(http.status, 401 | 403 | 429))
                {
                    let release = if let Some((key, _)) = &reservation {
                        self.rest(
                            Method::DELETE,
                            &format!("{}/ticket-creates/{key}", self.refs_path()),
                            None,
                        )
                        .await
                        .map(drop)
                        .at("releasing rejected ticket creation")
                    } else {
                        Ok(())
                    };
                    return Err(error.and(release).into());
                }
                let Some((key, marker)) = reservation else {
                    return Err(Unfinished {
                        may_exist: true,
                        error,
                    });
                };
                let unconfirmed = || {
                    format!(
                        "ticket creation was not confirmed; retry the same title to check reservation ticket-creates/{key} without creating another ticket"
                    )
                };
                match self
                    .find_created_ticket(&project, &options.title, &marker)
                    .await
                {
                    Ok(Some(created)) => created,
                    Ok(None) => return Err(error.at(unconfirmed()).into()),
                    Err(read) => return Err(error.and(Err(read)).at(unconfirmed()).into()),
                }
            }
        };
        let ticket = Ticket {
            id: created.id.clone(),
            number: created.number,
            title: options.title.clone(),
            url: created.url,
            state: STATE_OPEN.into(),
            project: Some(project.name.clone()),
            status: STATUS_TODO.into(),
            ..Ticket::default()
        };
        let unfinished = |step: &str, error: Error| Unfinished {
            may_exist: true,
            error: error.at(format!(
                "ticket #{} was created but {step} failed",
                ticket.number
            )),
        };
        self.link_created(project, &created.id, created.number, options, &ids)
            .await
            .map_err(|error| unfinished("linking it", error))?;
        self.add_attachments(created.number, Some(&body), &options.attachments)
            .await
            .map_err(|error| unfinished("attaching", error))?;
        Ok(ticket)
    }

    async fn find_created_ticket(
        &self,
        project: &Project,
        title: &str,
        marker: &str,
    ) -> Result<Option<CreatedTicket>> {
        #[derive(Deserialize)]
        struct Candidate {
            #[serde(flatten)]
            issue: CreatedTicket,
            title: String,
            state: String,
            body: String,
        }
        let query = "query($owner: String!, $name: String!, $label: String!) {
  repository(owner: $owner, name: $name) {
    issues(first: 100, labels: [$label], orderBy: {field: CREATED_AT, direction: DESC}) {
      nodes { id number url title state body }
    }
  }
}";
        let mut data: Value = self
            .query(query, self.variables(json!({ "label": project.label() })))
            .await
            .ok()
            .at("checking whether the ticket was created")?;
        let nodes = data
            .pointer_mut("/repository/issues/nodes")
            .ok_or("GitHub returned no recent ticket list")?;
        let candidates: Vec<Candidate> = serde_json::from_value(nodes.take())
            .map_err(|error| Error::message(format!("reading recent tickets: {error}")))?;
        let mut matches = candidates.into_iter().filter(|candidate| {
            candidate.issue.confirmed()
                && candidate.title.trim() == title.trim()
                && candidate.body.lines().any(|line| line == marker)
        });
        let found = matches.next();
        if matches.next().is_some() {
            return Err(Error::message(
                "multiple tickets match this creation; inspect them before continuing",
            ));
        }
        if let Some(candidate) = &found
            && candidate.state != STATE_OPEN
        {
            return Err(Error::message(format!(
                "ticket #{} already exists and is not open; inspect it before continuing ({})",
                candidate.issue.number, candidate.issue.url
            )));
        }
        Ok(found.map(|candidate| candidate.issue))
    }

    async fn insert_ticket(
        &self,
        meta: &Metadata,
        project: &Project,
        options: &CreateOptions,
        body: &str,
        ids: &HashMap<i64, String>,
    ) -> Result<CreatedTicket> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Created {
            issue: CreatedTicket,
        }
        #[derive(Default, Deserialize)]
        #[serde(default, rename_all = "camelCase")]
        struct Response {
            create_issue: Created,
        }
        let mut labels = vec![&project.label_id];
        labels.extend(&options.label_ids);
        let mut input = json!({
            "repositoryId": meta.repository_id,
            "title": options.title,
            "body": body,
            "labelIds": labels,
        });
        if let Some(epic) = options.epic {
            input["parentIssueId"] = ids[&epic].clone().into();
        }
        let mutation = "mutation($input: CreateIssueInput!) {
  createIssue(input: $input) { issue { id number url } }
}";
        let response = self
            .query::<Response>(mutation, json!({ "input": input }))
            .await;
        let issue = response.data.create_issue.issue;
        if issue.confirmed() {
            return Ok(issue);
        }
        Err(response
            .error
            .unwrap_or_else(|| {
                Error::message("GitHub returned no valid issue in the create response")
            })
            .at("creating ticket"))
    }

    async fn link_created(
        &self,
        project: Project,
        id: &str,
        number: i64,
        options: &CreateOptions,
        ids: &HashMap<i64, String>,
    ) -> Result<()> {
        // createIssue is not given the board because it adds the item asynchronously,
        // which would race this add on every ticket.
        let (project, item_id) = self
            .with_fresh_ids(async |meta| {
                let fresh = self.require_board(meta.known_project(&project.name)?.clone())?;
                let item_id = self.add_to_board(&fresh, id).await?;
                Ok((fresh, item_id))
            })
            .await?;
        let mut fields = vec![status_mutation("status", &project, &item_id, STATUS_TODO)?];
        fields.extend(component_of_new_item(&project, &item_id));
        for (i, number) in options.blocked_by.iter().enumerate() {
            fields.push(block_mutation(&format!("blockedBy{i}"), id, &ids[number]));
        }
        for (i, number) in options.blocking.iter().enumerate() {
            fields.push(block_mutation(&format!("blocking{i}"), &ids[number], id));
        }
        for (i, number) in options.children.iter().enumerate() {
            fields.push(sub_issue_mutation(
                &format!("child{i}"),
                "addSubIssue",
                id,
                &ids[number],
                false,
            ));
        }
        self.write(&fields).await?;
        if options.labels.is_empty() {
            return Ok(());
        }
        self.add_labels(number, &options.labels).await
    }

    /// Change a ticket's title or body, and attach files to the body.
    pub async fn edit_ticket(&self, number: i64, options: &EditOptions) -> Result<()> {
        if options.title.is_none() && options.body.is_none() && options.attachments.is_empty() {
            return Err("nothing to change: pass a title, body, or attachment".into());
        }
        if let Some(body) = &options.body {
            check_body_length(body)?;
        }
        if options.attachments.is_empty() {
            return self.update_issue(number, options).await;
        }
        check_files(&options.attachments)?;
        if options.title.is_some() {
            let title = EditOptions {
                title: options.title.clone(),
                ..EditOptions::default()
            };
            self.update_issue(number, &title).await?;
        }
        self.add_attachments(number, options.body.as_deref(), &options.attachments)
            .await
    }

    async fn update_issue(&self, number: i64, options: &EditOptions) -> Result<()> {
        #[derive(Serialize)]
        struct Input<'a> {
            id: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            title: &'a Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            body: &'a Option<String>,
        }
        let ids = self.issue_ids(&[number]).await?;
        let input = Input {
            id: &ids[&number],
            title: &options.title,
            body: &options.body,
        };
        let mutation = "mutation($input: UpdateIssueInput!) { updateIssue(input: $input) { clientMutationId } }";
        self.run(mutation, json!({ "input": input })).await
    }

    /// Add or remove blockers of a ticket.
    pub async fn set_blockers(&self, number: i64, blockers: &[i64], add: bool) -> Result<()> {
        let numbers: Vec<_> = std::iter::once(number)
            .chain(blockers.iter().copied())
            .collect();
        let ids = self.issue_ids(&numbers).await?;
        let fields: Vec<_> = blockers
            .iter()
            .enumerate()
            .map(|(i, blocker)| {
                let (alias, issue, blocker) = (format!("m{i}"), &ids[&number], &ids[blocker]);
                if add {
                    return block_mutation(&alias, issue, blocker);
                }
                format!(
                    "{alias}: removeBlockedBy(input: {{issueId: {}, blockingIssueId: {}}}) {{ clientMutationId }}",
                    quote(issue),
                    quote(blocker)
                )
            })
            .collect();
        self.write(&fields).await
    }

    /// Move an unclaimed ticket to Todo or Done. Doing belongs to claims.
    pub async fn set_status(&self, number: i64, status: &str) -> Result<()> {
        if status == STATUS_DOING {
            return Err("use issue claim to move a ticket to Doing".into());
        }
        if status != STATUS_TODO && status != STATUS_DONE {
            return Err(Error::message(format!(
                "invalid status {}: expected Todo or Done",
                quote(status)
            )));
        }
        let ticket = self.read_ticket(number).await?;
        if ticket.status == STATUS_DOING {
            return Err(Error::message(format!(
                "ticket #{number} is claimed: use issue release or issue close"
            )));
        }
        self.write_status(&ticket, status).await
    }

    pub(super) async fn write_status(&self, ticket: &Ticket, status: &str) -> Result<()> {
        let Some(name) = &ticket.project else {
            return Err(Error::message(format!(
                "ticket #{} has no project label",
                ticket.number
            )));
        };
        self.with_fresh_ids(async |meta| {
            let project = self.require_board(meta.known_project(name)?.clone())?;
            let mut fields = Vec::new();
            let item_id = match &ticket.item {
                Some(item) if !item.id.is_empty() => item.id.clone(),
                _ => {
                    let item_id = self.add_to_board(&project, &ticket.id).await?;
                    fields.extend(component_of_new_item(&project, &item_id));
                    item_id
                }
            };
            fields.push(status_mutation("status", &project, &item_id, status)?);
            self.write(&fields).await
        })
        .await
    }

    async fn add_to_board(&self, project: &Project, content_id: &str) -> Result<String> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Added {
            item: IdNode,
        }
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Response {
            #[serde(rename = "addProjectV2ItemById")]
            added: Added,
        }
        let mutation = "mutation($board: ID!, $content: ID!) {
  addProjectV2ItemById(input: {projectId: $board, contentId: $content}) { item { id } }
}";
        let variables = json!({ "board": project.board_id, "content": content_id });
        match self.query::<Response>(mutation, variables).await.ok() {
            Ok(response) => Ok(response.added.item.id),
            Err(error) if error.is_on_board() => self.read_board_item(project, content_id).await,
            Err(error) => Err(error.at("adding ticket to board")),
        }
    }

    /// Find an item GitHub reports as added. The read can briefly lag behind that
    /// report, so it retries before giving up.
    pub(super) async fn read_board_item(
        &self,
        project: &Project,
        content_id: &str,
    ) -> Result<String> {
        #[derive(Default, Deserialize)]
        #[serde(default, rename_all = "camelCase")]
        struct Node {
            project_items: Nodes<ItemNode>,
        }
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Response {
            node: Node,
        }
        let query = "query($content: ID!) {
  node(id: $content) { ... on Issue { projectItems(first: 100) { nodes { id project { id } } } } }
}";
        for attempt in 0..BOARD_ITEM_READS {
            if attempt > 0 {
                self.plain.limited.wait(BOARD_ITEM_WAIT).await?;
            }
            let response: Response = self
                .query(query, json!({ "content": content_id }))
                .await
                .ok()
                .at("reading board item")?;
            let items = response.node.project_items.nodes;
            if let Some(item) = items
                .into_iter()
                .find(|item| item.project.id == project.board_id)
            {
                return Ok(item.id);
            }
        }
        Err("ticket is on the board, but its item cannot be read yet".into())
    }

    /// A label's ID, creating the label on first use.
    pub(super) async fn ensure_label(
        &self,
        name: &str,
        color: &str,
        description: &str,
    ) -> Result<String> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Repository {
            id: String,
            label: Option<IdNode>,
        }
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Response {
            repository: Repository,
        }
        let query = "query($owner: String!, $name: String!, $label: String!) { repository(owner: $owner, name: $name) { id label(name: $label) { id } } }";
        let response: Response = self
            .query(query, self.variables(json!({ "label": name })))
            .await
            .ok()
            .at(format!("reading {name} label"))?;
        if let Some(label) = response.repository.label {
            return Ok(label.id);
        }
        let mutation = "mutation($repository: ID!, $name: String!, $color: String!, $description: String!) {
  createLabel(input: {repositoryId: $repository, name: $name, color: $color, description: $description}) { label { id } }
}";
        let variables = json!({
            "repository": response.repository.id,
            "name": name,
            "color": color,
            "description": description,
        });
        self.create_label(mutation, variables)
            .await
            .at(format!("creating {name} label"))
    }

    pub(super) async fn create_label(&self, mutation: &str, variables: Value) -> Result<String> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Created {
            label: IdNode,
        }
        #[derive(Default, Deserialize)]
        #[serde(default, rename_all = "camelCase")]
        struct Response {
            create_label: Created,
        }
        let response: Response = self.query(mutation, variables).await.ok()?;
        Ok(response.create_label.label.id)
    }

    /// Add labels to a ticket. GitHub creates a name it does not know yet.
    pub async fn add_labels(&self, number: i64, labels: &[String]) -> Result<()> {
        check_plain_labels(labels)?;
        self.add_any_labels(number, labels).await
    }

    pub(super) async fn add_any_labels(&self, number: i64, labels: &[String]) -> Result<()> {
        let path = format!("repos/{}/issues/{number}/labels", self.repo);
        let body = encode(&json!({ "labels": labels }));
        self.rest(Method::POST, &path, Some(body))
            .await
            .map(drop)
            .map_err(|error| error.describe().at(format!("labeling ticket #{number}")))
    }

    /// Remove labels from a ticket, one request per label.
    pub async fn remove_labels(&self, number: i64, labels: &[String]) -> Result<()> {
        check_plain_labels(labels)?;
        self.remove_any_labels(number, labels).await
    }

    pub(super) async fn remove_any_labels(&self, number: i64, labels: &[String]) -> Result<()> {
        for label in labels {
            let path = format!(
                "repos/{}/issues/{number}/labels/{}",
                self.repo,
                path_escape(label)
            );
            self.rest(Method::DELETE, &path, None)
                .await
                .map_err(|error| {
                    let place = format!("removing label {} from ticket #{number}", quote(label));
                    error.describe().at(place)
                })?;
        }
        Ok(())
    }

    /// Reassign a ticket to another project and keep its status.
    pub async fn move_ticket(&self, number: i64, target: &str) -> Result<()> {
        let mut ticket = self.read_ticket(number).await?;
        if ticket.project.as_deref() == Some(target) {
            if !ticket.status.is_empty() {
                return Ok(());
            }
            // A failed import can leave the label without a board status.
            return self.write_status(&ticket, STATUS_TODO).await;
        }
        let project = self.lookup_board(target).await?;
        // A component uses its repository's board, so moving between them keeps the
        // item and sets its Component value. A ticket routed by the board needs no
        // label for it.
        let item = ticket.item.take().filter(|item| !item.id.is_empty());
        let same_board = item
            .as_ref()
            .is_some_and(|item| item.board_id == project.board_id);
        let component = item
            .as_ref()
            .filter(|_| same_board)
            .and_then(|item| component_mutation("component", &project, &item.id));
        let mut fields = Vec::new();
        if component.is_none() || !ticket.board_routed {
            fields.push(label_mutation(
                "add",
                "addLabelsToLabelable",
                &ticket.id,
                &project.label_id,
            ));
        }
        if let Some(name) = ticket.project.as_ref().filter(|_| !ticket.board_routed) {
            let previous = self.lookup_project(name).await?;
            fields.push(label_mutation(
                "remove",
                "removeLabelsFromLabelable",
                &ticket.id,
                &previous.label_id,
            ));
        }
        fields.extend(component);
        if let Some(item) = item.filter(|_| !same_board) {
            fields.push(format!(
                "drop: deleteProjectV2Item(input: {{projectId: {}, itemId: {}}}) {{ clientMutationId }}",
                quote(&item.board_id),
                quote(&item.id)
            ));
        }
        self.write(&fields)
            .await
            .at(format!("moving ticket #{number}"))?;
        if same_board {
            return Ok(());
        }
        let status = match ticket.status.as_str() {
            "" => STATUS_TODO.to_owned(),
            status => status.to_owned(),
        };
        ticket.project = Some(target.to_owned());
        self.write_status(&ticket, &status).await
    }

    /// Reopen a closed ticket with status Todo.
    pub async fn reopen_ticket(&self, number: i64) -> Result<()> {
        let ticket = self.read_ticket(number).await?;
        let mutation =
            "mutation($id: ID!) { reopenIssue(input: {issueId: $id}) { clientMutationId } }";
        self.run(mutation, json!({ "id": ticket.id }))
            .await
            .at(format!("reopening ticket #{number}"))?;
        self.write_status(&ticket, STATUS_TODO).await
    }

    /// Close a ticket after confirming every pull request merged. When it was the last
    /// open ticket of its epic, the epic closes too, as completed, unless it is claimed
    /// or blocked. Returns that epic.
    pub async fn close_ticket(
        &self,
        number: i64,
        options: &CloseOptions,
    ) -> Result<Option<Ticket>> {
        let node: CloseNode = self.read_issue(number, &CLOSE_FIELDS).await?;
        let ticket = self
            .routed(node.ticket.ticket())
            .await
            .at(format!("reading ticket #{number}"))?;
        if ticket.is_epic() {
            return Err(Error::message(format!(
                "ticket #{number} is an epic: use epic close"
            )));
        }
        self.close(&ticket, options).await?;
        let Some(epic) = node.epic_parent else {
            return Ok(None);
        };
        let epic_number = epic.number;
        let mut epic = self.routed(epic.ticket()).await.at(format!(
            "closed #{number}, but reading its epic #{epic_number} failed"
        ))?;
        if ticket.is_open() {
            // The epic was read with this ticket still open.
            let Some(rest) = epic.open_sub_issues.checked_sub(1) else {
                return Ok(None);
            };
            epic.open_sub_issues = rest;
        }
        if !epic.is_closable() {
            return Ok(None);
        }
        self.close(&epic, &CloseOptions::reason(REASON_COMPLETED))
            .await
            .at(format!(
                "closed #{number}, but closing its epic #{epic_number} failed"
            ))?;
        Ok(Some(epic))
    }

    pub(super) async fn close(&self, ticket: &Ticket, options: &CloseOptions) -> Result<()> {
        let reason = options.state_reason()?;
        let mut fields = Vec::new();
        if !options.pull_requests.is_empty() {
            let urls = self.merged_pulls(ticket, &options.pull_requests).await?;
            fields.push(comment_mutation(
                ticket,
                &format!("Merged in {}", urls.join(", ")),
            ));
        }
        if let Some(landed) = options.landed.as_ref().filter(|value| !value.is_empty()) {
            let body = self.landed_pull(ticket, landed).await?;
            fields.push(comment_mutation(ticket, &body));
        }
        if let Some(comment) = options.comment.as_ref().filter(|text| !text.is_empty()) {
            fields.push(comment_mutation(ticket, comment));
        }
        fields.push(format!(
            "close: closeIssue(input: {{issueId: {}, stateReason: {reason}}}) {{ clientMutationId }}",
            quote(&ticket.id)
        ));
        if let (Some(name), Some(item)) = (&ticket.project, &ticket.item)
            && !item.id.is_empty()
            && let Ok(project) = self.lookup_project(name).await
            && !project.board_id.is_empty()
        {
            fields.push(status_mutation("status", &project, &item.id, STATUS_DONE)?);
        }
        self.write(&fields)
            .await
            .at(format!("closing ticket #{}", ticket.number))?;
        if ticket.status == STATUS_DOING {
            return self.delete_claim(ticket.number).await;
        }
        Ok(())
    }

    /// A ticket's current body.
    pub(super) async fn ticket_body(&self, number: i64) -> Result<String> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Issue {
            body: String,
        }
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Repository {
            issue: Option<Issue>,
        }
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Response {
            repository: Repository,
        }
        let query = "query($owner: String!, $name: String!, $number: Int!) { repository(owner: $owner, name: $name) { issue(number: $number) { body } } }";
        let response: Response = self
            .query(query, self.variables(json!({ "number": number })))
            .await
            .ok()
            .at(format!("reading ticket #{number}"))?;
        match response.repository.issue {
            Some(issue) => Ok(issue.body),
            None => Err(Error::message(format!(
                "ticket #{number} not found in {}",
                self.repo
            ))),
        }
    }

    /// Read a REST response into a type.
    pub(super) async fn rest_json<T>(
        &self,
        method: Method,
        path: &str,
        body: Option<String>,
    ) -> Result<T>
    where
        T: DeserializeOwned + Default,
    {
        decode(self.rest(method, path, body).await?)
    }
}

pub fn label_mutation(alias: &str, name: &str, ticket_id: &str, label_id: &str) -> String {
    format!(
        "{alias}: {name}(input: {{labelableId: {}, labelIds: [{}]}}) {{ clientMutationId }}",
        quote(ticket_id),
        quote(label_id)
    )
}
