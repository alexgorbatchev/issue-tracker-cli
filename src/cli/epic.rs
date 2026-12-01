//! Epic commands.

use super::{App, Session, parse::Invocation, parse_numbers};
use crate::{
    error::Result,
    tracker::{EpicOptions, ListOptions, Ticket},
};

impl App<'_> {
    pub(super) async fn epic_create(&mut self, run: &Invocation<'_>) -> Result<()> {
        let session = self.open(run)?;
        let body = self.read_body(run)?;
        let project = session
            .require_project(run.name("project").as_deref(), "pass --project <name>")
            .await?;
        let epic = session
            .client
            .create_epic(EpicOptions {
                project: project.name,
                title: run.text("title"),
                body,
                add: run.numbers("add"),
                blocked_by: run.numbers("blocked-by"),
                labels: run.texts("label"),
                attachments: run.texts("attach"),
            })
            .await?;
        self.output.report(format!(
            "created epic #{} in {}: {}",
            epic.number,
            epic.project_name(),
            epic.url
        ))
    }

    pub(super) async fn epic_list(&mut self, run: &Invocation<'_>) -> Result<()> {
        let session = self.open(run)?;
        let options = ListOptions {
            project: session.list_scope(run).await?,
            state: run.text("state"),
            epic: true,
            ..ListOptions::default()
        };
        let listing = session.client.list_tickets(&options).await?;
        self.output.epics(&listing.tickets)
    }

    pub(super) async fn epic_inspect(&mut self, run: &Invocation<'_>) -> Result<()> {
        let (session, number) = self.open_ticket(run)?;
        let epic = session.client.inspect_epic(number).await?;
        // The ticket rows below replace the sub_issue lines.
        self.output.details(&[&epic.detail], false)?;
        self.output.epic_tickets(&epic.tickets)?;
        let (done, total) = (epic.done(), epic.tickets.len());
        self.output.report(format!(
            "#{number}: {done} of {total} done, {} open",
            total - done
        ))
    }

    pub(super) async fn epic_add(&mut self, run: &Invocation<'_>) -> Result<()> {
        let (session, epic) = self.open_ticket(run)?;
        let tickets = parse_numbers(&run.args[1..])?;
        let added = session
            .client
            .add_to_epic(epic, &tickets, run.switch("move"))
            .await?;
        self.output
            .report(format!("added {added} ticket(s) to epic #{epic}"))
    }

    pub(super) async fn epic_rm(&mut self, run: &Invocation<'_>) -> Result<()> {
        let (session, epic) = self.open_ticket(run)?;
        let tickets = parse_numbers(&run.args[1..])?;
        session.client.remove_from_epic(epic, &tickets).await?;
        self.output.report(format!(
            "removed {} ticket(s) from epic #{epic}",
            tickets.len()
        ))
    }

    pub(super) async fn epic_close(&mut self, run: &Invocation<'_>) -> Result<()> {
        let (session, epic) = self.open_ticket(run)?;
        session.client.close_epic(epic, &run.text("reason")).await?;
        self.output.report(format!("closed epic #{epic}"))
    }

    pub(super) async fn epic_close_eligible(&mut self, run: &Invocation<'_>) -> Result<()> {
        let session = self.open(run)?;
        let project = session.list_scope(run).await?;
        let options = ListOptions {
            project: project.clone(),
            closable: true,
            ..ListOptions::default()
        };
        let listing = session.client.list_tickets(&options).await?;
        if listing.tickets.is_empty() {
            return self
                .report_none(&session, "no eligible epics", project, listing.tally)
                .await;
        }
        for epic in &listing.tickets {
            self.close_eligible(&session, epic, run.switch("dry-run"))
                .await?;
        }
        Ok(())
    }

    async fn close_eligible(
        &mut self,
        session: &Session,
        epic: &Ticket,
        dry_run: bool,
    ) -> Result<()> {
        let number = epic.number;
        let verb = if dry_run {
            "would close"
        } else if session.client.close_eligible_epic(number).await? {
            "closed"
        } else {
            return self
                .output
                .report(format!("skipped #{number}: no longer eligible"));
        };
        self.output.report(format!(
            "{verb} #{number} in {}: {}",
            epic.project_name(),
            epic.title
        ))
    }

    pub(super) async fn epic_promote(&mut self, run: &Invocation<'_>) -> Result<()> {
        let (session, number) = self.open_ticket(run)?;
        session.client.promote_epic(number).await?;
        self.output.report(format!("promoted #{number} to an epic"))
    }

    pub(super) async fn epic_demote(&mut self, run: &Invocation<'_>) -> Result<()> {
        let (session, number) = self.open_ticket(run)?;
        session.client.demote_epic(number).await?;
        self.output.report(format!("demoted epic #{number}"))
    }
}
