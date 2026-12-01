//! Epics: tickets that group other tickets.

use super::{
    Client, STATUS_DOING, Ticket, TicketDetail,
    metadata::Nodes,
    ticket::{
        BOARD_TICKET_FIELDS, CloseOptions, CreateOptions, DETAIL_FIELDS, DetailNode, LABELS_LIMIT,
        LabelNames, REASON_COMPLETED, REASON_NOT_PLANNED, SUB_ISSUES_LIMIT, TICKET_FIELDS,
        TicketNode, check_plain_labels, sub_issue_mutation, unique_numbers,
    },
};
use crate::{
    error::{At, Error, Result},
    text::quote,
};
use serde::Deserialize;
use std::{collections::HashMap, sync::LazyLock};

/// Marks a ticket that groups other tickets. It keeps the ticket out of ready work
/// from creation, before it has any tickets of its own.
pub const LABEL_EPIC: &str = "epic";
const LABEL_COLOR: &str = "3e4b9e";
const LABEL_DESCRIPTION: &str = "Groups tickets: issue-tracker epic inspect";

/// A ticket read for the checks that relate it to an epic.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Relative {
    pub id: String,
    state: String,
    labels: LabelNames,
    parent: Number,
    sub_issues_summary: Summary,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct Number {
    number: i64,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct Summary {
    total: usize,
}

impl Relative {
    fn is_epic(&self) -> bool {
        self.labels.has(LABEL_EPIC)
    }

    fn parent(&self) -> Option<i64> {
        Some(self.parent.number).filter(|number| *number != 0)
    }

    /// Refuse a ticket that cannot take new tickets.
    pub fn check_epic(&self, number: i64) -> Result<()> {
        if !self.is_epic() {
            return Err(Error::message(format!(
                "ticket #{number} is not an epic: run epic promote {number} first"
            )));
        }
        if self.state != super::STATE_OPEN {
            return Err(Error::message(format!(
                "epic #{number} is closed: reopen it first"
            )));
        }
        Ok(())
    }

    /// Refuse adding tickets past GitHub's limit of sub-issues per parent, which counts
    /// closed tickets too.
    pub fn check_room(&self, number: i64, adding: usize) -> Result<()> {
        check_capacity(
            &format!("epic #{number}"),
            self.sub_issues_summary.total + adding,
        )
    }

    /// Refuse a ticket that cannot join an epic that does not exist yet.
    pub fn check_new_child(&self, number: i64) -> Result<()> {
        if self.is_epic() {
            return Err(nested_epic(number));
        }
        if let Some(parent) = self.parent() {
            return Err(Error::message(format!(
                "ticket #{number} already belongs to #{parent}: create the epic without it, then run epic add --move"
            )));
        }
        Ok(())
    }
}

fn nested_epic(number: i64) -> Error {
    Error::message(format!("ticket #{number} is an epic: epics do not nest"))
}

fn not_an_epic(number: i64, remedy: &str) -> Error {
    Error::message(format!("ticket #{number} is not an epic{remedy}"))
}

/// Refuse an epic that would hold more tickets than GitHub allows one parent, before
/// anything is written.
fn check_capacity(name: &str, total: usize) -> Result<()> {
    if total > SUB_ISSUES_LIMIT {
        return Err(Error::message(format!(
            "{name} would have {total} tickets, over GitHub's limit of {SUB_ISSUES_LIMIT} per epic: start another epic for the rest, or detach closed tickets with epic rm"
        )));
    }
    Ok(())
}

/// A new epic. `add` holds existing tickets that become its tickets.
#[derive(Clone, Debug, Default)]
pub struct EpicOptions {
    pub project: String,
    pub title: String,
    pub body: String,
    pub add: Vec<i64>,
    pub blocked_by: Vec<i64>,
    pub labels: Vec<String>,
    pub attachments: Vec<String>,
}

/// An epic with everything about it and its tickets, each routed to its project with
/// its board status.
#[derive(Debug, Default)]
pub struct EpicDetail {
    pub detail: TicketDetail,
    pub tickets: Vec<Ticket>,
}

impl EpicDetail {
    /// The epic's closed tickets, closed for any reason.
    pub fn done(&self) -> usize {
        self.tickets
            .iter()
            .filter(|ticket| ticket.is_closed())
            .count()
    }
}

static CHILD_FIELDS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "children: subIssues(first: {SUB_ISSUES_LIMIT}) {{ nodes {{ {} }} }}",
        *BOARD_TICKET_FIELDS
    )
});

#[derive(Default, Deserialize)]
#[serde(default)]
struct EpicNode {
    #[serde(flatten)]
    detail: DetailNode,
    children: Nodes<TicketNode>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct FamilyNode {
    #[serde(flatten)]
    ticket: TicketNode,
    children: Nodes<TicketNode>,
}

impl Client {
    /// Read tickets for the epic checks in one request.
    pub(super) async fn relatives(&self, numbers: &[i64]) -> Result<HashMap<i64, Relative>> {
        let fields = format!(
            "id state labels(first: {LABELS_LIMIT}) {{ nodes {{ name }} }} parent {{ number }} subIssuesSummary {{ total }}"
        );
        self.read_nodes(numbers, &fields).await
    }

    /// Create an epic on its project's board with status Todo. The epic label is set by
    /// the create itself, so the epic is never ready work.
    pub async fn create_epic(&self, options: EpicOptions) -> Result<Ticket> {
        check_plain_labels(&options.labels)?;
        let children = unique_numbers(options.add);
        check_capacity("the epic", children.len())?;
        let label = self
            .ensure_label(LABEL_EPIC, LABEL_COLOR, LABEL_DESCRIPTION)
            .await?;
        self.create_ticket(&CreateOptions {
            project: options.project,
            title: options.title,
            body: options.body,
            blocked_by: options.blocked_by,
            labels: options.labels,
            attachments: options.attachments,
            label_ids: vec![label],
            children,
            ..CreateOptions::default()
        })
        .await
    }

    /// Make tickets the epic's tickets and report how many were added. A ticket already
    /// in the epic is left alone, and an epic never holds more than GitHub's limit of
    /// sub-issues per parent. `take` takes a ticket from another parent; without it,
    /// such a ticket fails the command before anything changes.
    pub async fn add_to_epic(&self, epic: i64, tickets: &[i64], take: bool) -> Result<usize> {
        let tickets = unique_numbers(tickets.iter().copied());
        let relatives = self.epic_family(epic, &tickets).await?;
        relatives[&epic].check_epic(epic)?;
        let mut fields = Vec::new();
        for number in tickets {
            let child = &relatives[&number];
            if number == epic {
                return Err(Error::message(format!(
                    "epic #{epic} cannot contain itself"
                )));
            }
            if child.is_epic() {
                return Err(nested_epic(number));
            }
            let parent = child.parent();
            match parent {
                Some(parent) if parent == epic => continue,
                Some(parent) if !take => {
                    return Err(Error::message(format!(
                        "ticket #{number} already belongs to #{parent}: pass --move to move it"
                    )));
                }
                _ => {}
            }
            fields.push(sub_issue_mutation(
                &format!("m{}", fields.len()),
                "addSubIssue",
                &relatives[&epic].id,
                &child.id,
                parent.is_some(),
            ));
        }
        relatives[&epic].check_room(epic, fields.len())?;
        self.write(&fields)
            .await
            .at(format!("adding tickets to epic #{epic}"))?;
        Ok(fields.len())
    }

    /// Detach tickets from an epic. Every ticket must belong to it.
    pub async fn remove_from_epic(&self, epic: i64, tickets: &[i64]) -> Result<()> {
        let tickets = unique_numbers(tickets.iter().copied());
        let relatives = self.epic_family(epic, &tickets).await?;
        if !relatives[&epic].is_epic() {
            return Err(not_an_epic(epic, ""));
        }
        let mut fields = Vec::with_capacity(tickets.len());
        for (i, number) in tickets.iter().enumerate() {
            let child = &relatives[number];
            if child.parent() != Some(epic) {
                return Err(Error::message(format!(
                    "ticket #{number} is not in epic #{epic}"
                )));
            }
            fields.push(sub_issue_mutation(
                &format!("m{i}"),
                "removeSubIssue",
                &relatives[&epic].id,
                &child.id,
                false,
            ));
        }
        self.write(&fields)
            .await
            .at(format!("removing tickets from epic #{epic}"))
    }

    async fn epic_family(&self, epic: i64, tickets: &[i64]) -> Result<HashMap<i64, Relative>> {
        let numbers = std::iter::once(epic).chain(tickets.iter().copied());
        self.relatives(&unique_numbers(numbers)).await
    }

    /// Read an epic and its tickets in one request, plus one per further 100 comments
    /// on the epic.
    pub async fn inspect_epic(&self, number: i64) -> Result<EpicDetail> {
        let fields = format!("{}\n      {}", *DETAIL_FIELDS, *CHILD_FIELDS);
        let node: EpicNode = self.read_issue(number, &fields).await?;
        let detail = self.detail(number, node.detail).await?;
        if !detail.ticket.is_epic() {
            return Err(not_an_epic(
                number,
                &format!(": run issue inspect {number}"),
            ));
        }
        let mut tickets = Vec::with_capacity(node.children.nodes.len());
        for child in node.children.nodes {
            let ticket = self
                .routed(child.ticket())
                .await
                .at(format!("reading ticket #{}", child.number))?;
            tickets.push(ticket);
        }
        Ok(EpicDetail { detail, tickets })
    }

    /// Close an epic. Completed needs every ticket of the epic closed; not-planned
    /// leaves its open tickets as they are.
    pub async fn close_epic(&self, number: i64, reason: &str) -> Result<()> {
        if reason != REASON_COMPLETED && reason != REASON_NOT_PLANNED {
            return Err(Error::message(format!(
                "invalid reason {}: expected {REASON_COMPLETED} or {REASON_NOT_PLANNED}",
                quote(reason)
            )));
        }
        let epic = self.read_ticket(number).await?;
        if !epic.is_epic() {
            return Err(not_an_epic(number, ": use issue close"));
        }
        if reason == REASON_COMPLETED && epic.open_sub_issues > 0 {
            return Err(Error::message(format!(
                "epic #{number} has {} open ticket(s): close them first, or close the epic as {REASON_NOT_PLANNED}",
                epic.open_sub_issues
            )));
        }
        self.close(&epic, &CloseOptions::reason(reason)).await
    }

    /// Close an epic whose tickets are all closed, as completed, and report whether it
    /// did. The list that found the epic can be out of date, so this decides from a
    /// fresh read.
    pub async fn close_eligible_epic(&self, number: i64) -> Result<bool> {
        let ticket = self.read_ticket(number).await?;
        if !ticket.is_closable() {
            return Ok(false);
        }
        self.close(&ticket, &CloseOptions::reason(REASON_COMPLETED))
            .await?;
        Ok(true)
    }

    /// Make a ticket an epic. Its sub-issues become the epic's tickets, so none of them
    /// may be an epic, and the ticket may not belong to another ticket, because epics
    /// do not nest.
    pub async fn promote_epic(&self, number: i64) -> Result<()> {
        let fields = format!("{}\n  {}", *TICKET_FIELDS, *CHILD_FIELDS);
        let node: FamilyNode = self.read_issue(number, &fields).await?;
        let ticket = node.ticket.ticket();
        let refusal = if ticket.is_epic() {
            Some("is already an epic".to_owned())
        } else if !ticket.is_open() {
            Some("is closed: reopen it first".to_owned())
        } else if ticket.is_handoff() {
            Some("is a handoff".to_owned())
        } else {
            ticket
                .parent
                .map(|parent| format!("belongs to #{parent}: epics do not nest"))
        };
        if let Some(refusal) = refusal {
            return Err(Error::message(format!("ticket #{number} {refusal}")));
        }
        for child in &node.children.nodes {
            if child.labels.has(LABEL_EPIC) {
                return Err(Error::message(format!(
                    "sub-issue #{} of #{number} is an epic: epics do not nest",
                    child.number
                )));
            }
        }
        // The read carries no board status for an unrouted ticket; a claim can exist
        // only on a routed one.
        let routed = self
            .routed(ticket)
            .await
            .at(format!("reading ticket #{number}"))?;
        if routed.status == STATUS_DOING {
            return Err(Error::message(format!(
                "ticket #{number} is claimed: release or close it first"
            )));
        }
        self.add_any_labels(number, &[LABEL_EPIC.to_owned()]).await
    }

    /// Make an epic an ordinary ticket. It must have no tickets left.
    pub async fn demote_epic(&self, number: i64) -> Result<()> {
        let ticket = self.read_ticket(number).await?;
        if !ticket.is_epic() {
            return Err(not_an_epic(number, ""));
        }
        if ticket.sub_issues > 0 {
            return Err(Error::message(format!(
                "epic #{number} has {} ticket(s): detach them with epic rm first",
                ticket.sub_issues
            )));
        }
        self.remove_any_labels(number, &[LABEL_EPIC.to_owned()])
            .await
    }
}
