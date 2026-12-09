//! What commands print: one-line results, tab-separated rows for agents, and tables
//! for people.

use super::table;
use crate::{
    config::fold_home,
    error::{Error, Result},
    text::join,
    tracker::{
        Project, ProjectSummary, RepoScan, STATUS_DOING, STATUS_DONE, STATUS_TODO, Ticket,
        TicketDetail, Visibility,
    },
};
use chrono::{DateTime, FixedOffset, Local, SecondsFormat, TimeDelta, Utc};
use cli_command_kit::Mode;
use std::{
    collections::{BTreeMap, HashSet},
    fmt::{Display, Write as _},
    io::Write,
    path::PathBuf,
};

/// The board a project summary shows when the account cannot read its board.
const NO_BOARD: &str = "missing or inaccessible";

/// Where output goes, and who reads it.
pub struct Output<'a> {
    pub mode: Mode,
    pub out: &'a mut dyn Write,
    pub err: &'a mut dyn Write,
    /// The terminal's width, or zero when there is none.
    pub width: usize,
}

impl Output<'_> {
    pub fn is_agent(&self) -> bool {
        self.mode == Mode::Agent
    }

    fn prefix<'p>(&self, agent: &'p str, person: &'p str) -> &'p str {
        if self.is_agent() { agent } else { person }
    }

    pub fn write(&mut self, text: &str) -> Result<()> {
        self.out.write_all(text.as_bytes()).map_err(Error::Output)
    }

    pub fn line(&mut self, text: impl Display) -> Result<()> {
        self.write(&format!("{text}\n"))
    }

    /// Print a one-line result.
    pub fn report(&mut self, text: impl Display) -> Result<()> {
        let prefix = self.prefix("OK: ", "[OK] ");
        self.line(format!("{prefix}{text}"))
    }

    /// Warn beside a result.
    pub fn warn_inline(&mut self, text: impl Display) -> Result<()> {
        let prefix = self.prefix("WARN: ", "[WARN] ");
        self.line(format!("{prefix}{text}"))
    }

    /// Warn on standard error.
    pub fn warn(&mut self, text: impl Display) -> Result<()> {
        let prefix = self.prefix("WARN: ", "[WARN] ");
        writeln!(self.err, "{prefix}{text}").map_err(Error::Output)
    }

    pub fn warn_visibility(&mut self, project: &str, visibility: Visibility) -> Result<()> {
        let description = match visibility {
            Visibility::Private => return Ok(()),
            Visibility::Public => "is public",
            Visibility::Unknown => {
                "has unknown visibility (repository missing or inaccessible); treat as public until privacy is confirmed"
            }
        };
        self.warn_inline(format!(
            "{project} {description}: keep ticket text, attachments, and tracker identity private; use bare ticket numbers in branch names, not commit messages or PR text"
        ))
    }

    /// A board status in upper case for people. Agents get the board's own name, which
    /// is what --status and the skill use.
    pub fn status(&self, status: &str) -> String {
        if self.is_agent() {
            status.to_owned()
        } else {
            status.to_uppercase()
        }
    }

    /// Print rows: tab-separated for agents, in a table for people, or what there is
    /// none of.
    fn rows(&mut self, header: &[&str], rows: &[Vec<String>], none: Option<&str>) -> Result<()> {
        if self.is_agent() {
            let lines: String = rows.iter().map(|row| row.join("\t") + "\n").collect();
            return self.write(&lines);
        }
        if rows.is_empty()
            && let Some(none) = none
        {
            return if none.is_empty() {
                Ok(())
            } else {
                self.line(none)
            };
        }
        self.line(table::render(header, rows, self.width))
    }

    /// Print a list scoped to a project, or to every project. A table leaves out the
    /// Project column when every ticket belongs to the scoped project, which the reader
    /// already knows.
    pub fn tickets(
        &mut self,
        tickets: &[Ticket],
        project: Option<&str>,
        stale_days: i64,
        now: DateTime<Local>,
    ) -> Result<()> {
        // A table wraps labels at the spaces after their commas.
        let separator = if self.is_agent() { "," } else { ", " };
        let mut rows: Vec<Vec<String>> = tickets
            .iter()
            .map(|ticket| {
                let mut status = self.status(&ticket.status);
                if ticket.is_stale(stale_days, now) {
                    status.push_str(" (stale)");
                }
                vec![
                    ticket.number.to_string(),
                    status,
                    ticket.priority().unwrap_or_default(),
                    ticket.project_name().to_owned(),
                    ticket.other_labels().join(separator),
                    ticket.title.clone(),
                ]
            })
            .collect();
        let mut header = vec!["#", "Status", "Priority", "Project", "Labels", "Title"];
        let scoped = project.is_some_and(|project| {
            tickets
                .iter()
                .all(|ticket| ticket.project_name() == project)
        });
        if scoped && !self.is_agent() {
            header.remove(3);
            for row in &mut rows {
                row.remove(3);
            }
        }
        self.rows(&header, &rows, None)
    }

    /// Name each ticket with more than one priority label, which ranks by its most
    /// urgent one until someone removes the others.
    pub fn warn_priority_conflicts(&mut self, tickets: &[Ticket]) -> Result<()> {
        for ticket in tickets {
            if let Some(text) = priority_conflict(ticket) {
                self.warn(text)?;
            }
        }
        Ok(())
    }

    /// A scope's tickets for a person who got an empty result: its open tickets by
    /// board status, then its closed ones.
    pub fn status_counts(
        &self,
        scope: Option<&str>,
        open: &BTreeMap<String, usize>,
        closed: usize,
    ) -> String {
        let columns = [STATUS_TODO, STATUS_DOING, STATUS_DONE];
        let count = |status: &str| open.get(status).copied().unwrap_or_default();
        let mut parts: Vec<_> = columns
            .iter()
            .map(|status| format!("{} {}", count(status), self.status(status)))
            .collect();
        let known: usize = columns.iter().map(|status| count(status)).sum();
        let unset = open.values().sum::<usize>() - known;
        if unset > 0 {
            parts.push(format!("{unset} without a status"));
        }
        format!(
            "{}: {}; {closed} closed",
            scope.unwrap_or("All projects"),
            parts.join(", ")
        )
    }

    pub fn projects(&mut self, projects: &[Project]) -> Result<()> {
        let rows: Vec<_> = projects
            .iter()
            .map(|project| {
                vec![
                    project.name.clone(),
                    project.repo.clone(),
                    project.visibility.to_string(),
                    project.board_url.clone(),
                    project_path(project).to_owned(),
                ]
            })
            .collect();
        self.rows(
            &["Project", "Repository", "Visibility", "Board", "Path"],
            &rows,
            Some("0 projects registered."),
        )
    }

    pub fn summary(&mut self, summary: &ProjectSummary) -> Result<()> {
        let project = &summary.project;
        let board = if project.board_url.is_empty() {
            NO_BOARD
        } else {
            &project.board_url
        };
        self.write(&format!(
            "project: {}\nrepository: {}\npath: {}\nvisibility: {}\nboard: {}\nopen: {}\nclosed: {}\n",
            project.name,
            project.repo,
            project_path(project),
            project.visibility,
            board,
            summary.open,
            summary.closed
        ))
    }

    /// Warn once for each public or unknown project, then print the tickets separated
    /// by blank lines.
    pub fn details(&mut self, details: &[&TicketDetail], show_sub_issues: bool) -> Result<()> {
        let mut warned = HashSet::new();
        for detail in details {
            if let Some(project) = &detail.ticket.project
                && detail.visibility != Visibility::Private
                && warned.insert(project)
            {
                self.warn_visibility(project, detail.visibility)?;
            }
        }
        for detail in details {
            if let Some(text) = priority_conflict(&detail.ticket) {
                self.warn_inline(text)?;
            }
        }
        for (i, detail) in details.iter().enumerate() {
            if i > 0 {
                self.line("")?;
            }
            let text = self.detail(detail, show_sub_issues);
            self.write(&text)?;
        }
        Ok(())
    }

    fn detail(&self, detail: &TicketDetail, show_sub_issues: bool) -> String {
        let ticket = &detail.ticket;
        let mut text = format!(
            "number: {}\ntitle: {}\nstate: {}\nstatus: {}\nproject: {}\nurl: {}\n",
            ticket.number,
            ticket.title,
            ticket.state,
            self.status(&ticket.status),
            ticket.project_name(),
            ticket.url
        );
        let mut field = |name: &str, value: &str| {
            if !value.is_empty() {
                // Writing to a string cannot fail.
                let _ = writeln!(text, "{name}: {value}");
            }
        };
        field("priority", &ticket.priority().unwrap_or_default());
        field("labels", &ticket.other_labels().join(","));
        let parent = ticket.parent.map(|number| number.to_string());
        let kind = if ticket.parent_epic { "epic" } else { "parent" };
        field(kind, &parent.unwrap_or_default());
        field("blocked_by", &join(&ticket.blockers, ","));
        field("blocking", &join(&detail.blocking, ","));
        if show_sub_issues {
            for sub in &detail.sub_issues {
                let shown = format!("{} {} {}", sub.number, sub.state, sub.title);
                field("sub_issue", &shown);
            }
        }
        for url in &detail.attachments {
            field("attachment", url);
        }
        // Writing to a string cannot fail.
        let _ = write!(text, "body:\n{}\n", detail.body);
        for comment in &detail.comments {
            let _ = write!(
                text,
                "comment: {} {}\n{}\n",
                comment.author,
                timestamp(comment.created),
                comment.body
            );
        }
        text
    }

    pub fn paths(&mut self, paths: &[PathBuf]) -> Result<()> {
        let lines: String = paths.iter().map(|path| fold_home(path) + "\n").collect();
        self.write(&lines)
    }

    pub fn scans(&mut self, scans: &[RepoScan]) -> Result<()> {
        let rows: Vec<_> = scans
            .iter()
            .map(|scan| {
                vec![
                    scan.repo.clone(),
                    if scan.private { "private" } else { "public" }.to_owned(),
                    scan.open.to_string(),
                    scan.movable.to_string(),
                    scan.others.to_string(),
                ]
            })
            .collect();
        self.rows(
            &[
                "Repository",
                "Visibility",
                "Open",
                "Can move",
                "From others",
            ],
            &rows,
            Some("0 repositories with open issues."),
        )
    }

    pub fn epics(&mut self, epics: &[Ticket]) -> Result<()> {
        let rows: Vec<_> = epics
            .iter()
            .map(|epic| {
                vec![
                    epic.number.to_string(),
                    epic.project_name().to_owned(),
                    format!(
                        "{}/{}",
                        epic.sub_issues - epic.open_sub_issues,
                        epic.sub_issues
                    ),
                    self.status(&epic.status),
                    epic.title.clone(),
                ]
            })
            .collect();
        self.rows(
            &["#", "Project", "Done", "Status", "Title"],
            &rows,
            Some("0 epics."),
        )
    }

    pub fn epic_tickets(&mut self, tickets: &[Ticket]) -> Result<()> {
        let rows: Vec<_> = tickets
            .iter()
            .map(|ticket| {
                vec![
                    ticket.number.to_string(),
                    ticket.state.clone(),
                    self.status(&ticket.status),
                    ticket.project_name().to_owned(),
                    ticket.title.clone(),
                ]
            })
            .collect();
        // With none, the progress line that follows already says 0 of 0.
        self.rows(
            &["#", "State", "Status", "Project", "Title"],
            &rows,
            Some(""),
        )
    }
}

/// A component's directory, and . for a whole repository.
fn project_path(project: &Project) -> &str {
    if project.is_component() {
        &project.path
    } else {
        "."
    }
}

fn priority_conflict(ticket: &Ticket) -> Option<String> {
    let conflicts = ticket.priority_conflicts();
    let first = conflicts.first()?;
    Some(format!(
        "#{} has priorities {}: ranked as {first}",
        ticket.number,
        conflicts.join(", ")
    ))
}

fn timestamp(time: Option<DateTime<FixedOffset>>) -> String {
    time.map_or_else(
        || "0001-01-01T00:00:00Z".to_owned(),
        |time| time.to_rfc3339_opts(SecondsFormat::Secs, true),
    )
}

/// How long ago a ticket was created, in whole minutes, hours, or days.
pub fn age(created: Option<DateTime<FixedOffset>>, now: DateTime<Local>) -> String {
    let created = created.unwrap_or_else(|| DateTime::<Utc>::MIN_UTC.into());
    let age: TimeDelta = now.signed_duration_since(created);
    if age < TimeDelta::hours(1) {
        format!("{}m", age.num_minutes())
    } else if age < TimeDelta::hours(48) {
        format!("{}h", age.num_hours())
    } else {
        format!("{}d", age.num_days())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages_round_down() {
        let now = Local::now();
        for (minutes, want) in [
            (0, "0m"),
            (59, "59m"),
            (60, "1h"),
            (47 * 60 + 59, "47h"),
            (48 * 60, "2d"),
            (10 * 24 * 60 + 1, "10d"),
        ] {
            let created = (now - TimeDelta::minutes(minutes)).fixed_offset();
            assert_eq!(age(Some(created), now), want);
        }
        assert!(age(None, now).ends_with('d'));
    }
}
