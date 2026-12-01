//! Ticket commands.

use super::{App, Session, output::age, parse::Invocation, parse_number, parse_numbers};
use crate::{
    error::Result,
    tracker::{CloseOptions, CreateOptions, EditOptions, ListOptions, Tally, Ticket},
};
use std::path::PathBuf;

impl App<'_> {
    pub(super) async fn issue_claim(&mut self, run: &Invocation<'_>) -> Result<()> {
        let next = run.switch("next");
        if next != run.args.is_empty() {
            return Err("pass a ticket number or --next".into());
        }
        let session = self.open(run)?;
        if next {
            return self.claim_next(run, &session).await;
        }
        let number = parse_number(&run.args[0])?;
        let ticket = session.client.claim_ticket(number).await?;
        self.report_claim(&session, &ticket).await
    }

    async fn claim_next(&mut self, run: &Invocation<'_>, session: &Session) -> Result<()> {
        let project = session.list_scope(run).await?;
        let (claimed, seen) = session.client.claim_next(project.clone()).await?;
        // Open handoffs that were passed over may hold work to review before starting
        // something new.
        for ticket in &seen.handoffs {
            let project = ticket.project_name();
            self.output.warn(format!(
                "open handoff #{} in {project}, {} old: review it with issue-tracker handoff show --project {project}",
                ticket.number,
                age(ticket.created, self.now)
            ))?;
        }
        match claimed {
            Some(ticket) => self.report_claim(session, &ticket).await,
            None => {
                self.report_none(session, "no ready tickets", project, seen)
                    .await
            }
        }
    }

    /// Report that nothing qualified, and show people the scope's counts.
    pub(super) async fn report_none(
        &mut self,
        session: &Session,
        message: &str,
        project: Option<String>,
        seen: Tally,
    ) -> Result<()> {
        if self.output.is_agent() {
            return self.output.report(message);
        }
        let counts = self.count_tickets(session, project, seen).await?;
        self.output.report(format!("{message}. {counts}"))
    }

    async fn report_claim(&mut self, session: &Session, ticket: &Ticket) -> Result<()> {
        if let Ok(project) = session.client.resolve_project(ticket.project_name()).await {
            self.output
                .warn_visibility(&project.name, project.visibility)?;
        }
        self.output.report(format!(
            "claimed #{} in {}: {}",
            ticket.number,
            ticket.project_name(),
            ticket.title
        ))
    }

    /// Describe a scope after an empty result, for people. Only the states the empty
    /// read did not cover in full are read now.
    async fn count_tickets(
        &mut self,
        session: &Session,
        project: Option<String>,
        mut seen: Tally,
    ) -> Result<String> {
        let scope = ListOptions {
            project: project.clone(),
            ..ListOptions::default()
        };
        if !seen.open_read {
            seen.open = session.client.list_tickets(&scope).await?.tally.open;
        }
        if !seen.closed_read {
            // GitHub counts an unfiltered list on its first page, so one ticket is
            // enough.
            let closed = ListOptions {
                state: "closed".into(),
                limit: 1,
                ..scope
            };
            seen.closed = session.client.list_tickets(&closed).await?.total;
        }
        Ok(self
            .output
            .status_counts(project.as_deref(), &seen.open, seen.closed))
    }

    pub(super) async fn issue_close(&mut self, run: &Invocation<'_>) -> Result<()> {
        let (session, number) = self.open_ticket(run)?;
        let options = CloseOptions {
            pull_requests: run.texts("pr"),
            landed: run.name("landed-pr"),
            reason: run.name("reason"),
            ..CloseOptions::default()
        };
        let epic = session.client.close_ticket(number, &options).await?;
        self.output.report(format!("closed #{number}"))?;
        match epic {
            Some(epic) => self.output.report(format!(
                "closed epic #{} in {}: {}",
                epic.number,
                epic.project_name(),
                epic.title
            )),
            None => Ok(()),
        }
    }

    pub(super) async fn issue_create(&mut self, run: &Invocation<'_>) -> Result<()> {
        let session = self.open(run)?;
        let body = self.read_body(run)?;
        let project = session
            .require_project(run.name("project").as_deref(), "pass --project <name>")
            .await?;
        let set = |name| Some(run.number(name)).filter(|number| *number != 0);
        let options = CreateOptions {
            project: project.name,
            title: run.text("title"),
            body,
            discovered_from: set("discovered-from"),
            epic: set("epic"),
            blocked_by: run.numbers("blocked-by"),
            blocking: run.numbers("blocking"),
            labels: run.texts("label"),
            attachments: run.texts("attach"),
            ..CreateOptions::default()
        };
        let ticket = session.client.create_ticket(&options).await?;
        self.output.report(format!(
            "created #{} in {}: {}",
            ticket.number,
            ticket.project_name(),
            ticket.url
        ))
    }

    pub(super) async fn issue_edit(&mut self, run: &Invocation<'_>) -> Result<()> {
        let (session, number) = self.open_ticket(run)?;
        let body = if run.is_set("body") || run.is_set("body-file") {
            Some(self.read_body(run)?)
        } else {
            None
        };
        let options = EditOptions {
            title: run.is_set("title").then(|| run.text("title")),
            body,
            attachments: run.texts("attach"),
        };
        session.client.edit_ticket(number, &options).await?;
        self.output.report(format!("edited #{number}"))
    }

    pub(super) async fn issue_inspect(&mut self, run: &Invocation<'_>) -> Result<()> {
        let numbers = parse_numbers(&run.args)?;
        let session = self.open(run)?;
        let details = session.client.inspect_tickets(&numbers).await?;
        self.output
            .details(&details.iter().collect::<Vec<_>>(), true)
    }

    pub(super) async fn issue_list(&mut self, run: &Invocation<'_>) -> Result<()> {
        let session = self.open(run)?;
        let unrouted = run.switch("unrouted");
        let project = if unrouted {
            run.name("project")
        } else {
            session.list_scope(run).await?
        };
        let options = ListOptions {
            project,
            unrouted,
            state: run.text("state"),
            status: run.text("status"),
            label: run.text("label"),
            priority: run.text("priority"),
            search: run.text("search"),
            ready: run.switch("ready"),
            handoff: run.switch("handoff"),
            stale: run.switch("stale"),
            stale_days: if run.is_set("stale-days") {
                run.number("stale-days")
            } else {
                session.config.stale_days
            },
            limit: run.number("limit"),
            now: self.now,
            ..ListOptions::default()
        };
        let listing = session.client.list_tickets(&options).await?;
        let tickets = listing.tickets;
        if tickets.is_empty() && !self.output.is_agent() {
            return self.no_tickets(&session, options, listing.tally).await;
        }
        self.output.tickets(
            &tickets,
            options.project.as_deref(),
            options.stale_days,
            self.now,
        )?;
        self.output.warn_priority_conflicts(&tickets)?;
        if listing.total <= tickets.len() {
            return Ok(());
        }
        self.output.warn(format!(
            "showing the first {} of {} tickets: pass --limit 0 to list them all",
            tickets.len(),
            listing.total
        ))
    }

    /// Tell a person what the scope holds when a list comes back empty.
    async fn no_tickets(
        &mut self,
        session: &Session,
        options: ListOptions,
        seen: Tally,
    ) -> Result<()> {
        if options.unrouted {
            return self.output.line("0 unrouted tickets.");
        }
        let texts = [
            &options.search,
            &options.status,
            &options.label,
            &options.priority,
        ];
        let filtered = texts.iter().any(|text| !text.is_empty())
            || options.ready
            || options.handoff
            || options.stale;
        let counts = self.count_tickets(session, options.project, seen).await?;
        let prefix = if filtered { "No tickets match. " } else { "" };
        self.output.line(format!("{prefix}{counts}"))
    }

    pub(super) async fn issue_move(&mut self, run: &Invocation<'_>) -> Result<()> {
        let (session, number) = self.open_ticket(run)?;
        let target = &run.args[1];
        session.client.move_ticket(number, target).await?;
        self.output.report(format!("moved #{number} to {target}"))
    }

    pub(super) async fn issue_release(&mut self, run: &Invocation<'_>) -> Result<()> {
        let (session, number) = self.open_ticket(run)?;
        session.client.release_ticket(number).await?;
        self.output.report(format!("released #{number}"))
    }

    pub(super) async fn issue_reopen(&mut self, run: &Invocation<'_>) -> Result<()> {
        let (session, number) = self.open_ticket(run)?;
        session.client.reopen_ticket(number).await?;
        self.output.report(format!("reopened #{number}"))
    }

    pub(super) async fn attachment_add(&mut self, run: &Invocation<'_>) -> Result<()> {
        let (session, number) = self.open_ticket(run)?;
        let files = &run.args[1..];
        session.client.add_attachments(number, None, files).await?;
        self.output
            .report(format!("attached {} file(s) to #{number}", files.len()))
    }

    pub(super) async fn attachment_pull(&mut self, run: &Invocation<'_>) -> Result<()> {
        let (session, number) = self.open_ticket(run)?;
        let dir = match run.name("dir") {
            Some(dir) => PathBuf::from(dir),
            None => session.cache_root.join("attachments").join(&run.args[0]),
        };
        let files = session.client.pull_attachments(number, &dir).await?;
        self.output.paths(&files)
    }

    pub(super) async fn attachment_rm(&mut self, run: &Invocation<'_>) -> Result<()> {
        let (session, number) = self.open_ticket(run)?;
        let names = session
            .client
            .remove_attachments(number, &run.args[1..])
            .await?;
        self.output
            .report(format!("removed {} file(s) from #{number}", names.len()))
    }

    pub(super) async fn attachment_prune(&mut self, run: &Invocation<'_>) -> Result<()> {
        let session = self.open(run)?;
        let confirmed = run.switch("yes");
        let names = session.client.prune_attachments(confirmed).await?;
        for name in &names {
            self.output.line(name)?;
        }
        let count = names.len();
        if names.is_empty() {
            return self.output.report("no unlinked attachments");
        }
        if confirmed {
            return self
                .output
                .report(format!("deleted {count} unlinked attachment(s)"));
        }
        self.output.warn(format!(
            "found {count} unlinked attachment(s): pass --yes to delete them"
        ))
    }

    pub(super) async fn blocker(&mut self, run: &Invocation<'_>, add: bool) -> Result<()> {
        let (session, number) = self.open_ticket(run)?;
        let others = parse_numbers(&run.args[1..])?;
        session.client.set_blockers(number, &others, add).await?;
        self.output.report(format!("updated #{number}"))
    }

    pub(super) async fn comment_add(&mut self, run: &Invocation<'_>) -> Result<()> {
        let (session, number) = self.open_ticket(run)?;
        let text = self.read_body(run)?;
        let files = run.texts("attach");
        if text.is_empty() && files.is_empty() {
            return Err("comment is empty: pass --body, --body-file, or --attach".into());
        }
        session.client.add_comment(number, &text, &files).await?;
        self.output.report(format!("commented on #{number}"))
    }

    pub(super) async fn label(&mut self, run: &Invocation<'_>, add: bool) -> Result<()> {
        let (session, number) = self.open_ticket(run)?;
        let labels = &run.args[1..];
        if add {
            session.client.add_labels(number, labels).await?;
        } else {
            session.client.remove_labels(number, labels).await?;
        }
        self.output.report(format!("updated labels on #{number}"))
    }

    pub(super) async fn status_set(&mut self, run: &Invocation<'_>) -> Result<()> {
        let (session, number) = self.open_ticket(run)?;
        let status = &run.args[1];
        session.client.set_status(number, status).await?;
        self.output.report(format!("set #{number} to {status}"))
    }
}
