//! Handoff commands.

use super::{App, Session, output::age, parse::Invocation};
use crate::{
    error::{Error, Result},
    process,
    tracker::{self, Handoff, HandoffOptions, Project},
};
use std::process::Stdio;

/// Ends the error of a handoff command run outside a registered repository.
const REMEDY: &str = "pass --project <name>";

impl App<'_> {
    pub(super) async fn handoff_create(&mut self, run: &Invocation<'_>) -> Result<()> {
        let session = self.open(run)?;
        let text = self.read_body(run)?;
        let project = session
            .require_project(run.name("project").as_deref(), REMEDY)
            .await?;
        let mut options = HandoffOptions {
            title: run.text("title"),
            text,
            branch: run.text("branch"),
            sha: run.text("sha"),
            related: run.number("ticket"),
            ..HandoffOptions::default()
        };
        if options.branch.is_empty() || options.sha.is_empty() {
            checkout_defaults(&project, &mut options)?;
        }
        options.project = project.name;
        let handoff = session.client.create_handoff(options).await?;
        let ticket = &handoff.ticket;
        self.output.report(format!(
            "created handoff #{} in {} at {} {}: {}",
            ticket.number,
            ticket.project_name(),
            handoff.branch,
            handoff.sha,
            ticket.url
        ))
    }

    pub(super) async fn handoff_show(&mut self, run: &Invocation<'_>) -> Result<()> {
        let (session, name) = self.handoff_scope(run).await?;
        match session.client.show_handoff(&name).await {
            Ok(handoff) => self.print_handoff(&session, &handoff).await,
            Err(error) if error.is_no_handoff() => self.output.report(error),
            Err(error) => Err(error),
        }
    }

    pub(super) async fn handoff_take(&mut self, run: &Invocation<'_>) -> Result<()> {
        let (session, name) = self.handoff_scope(run).await?;
        let taken = session.client.take_handoff(&name).await?;
        // A handoff taken with a later failure is closed, so it is printed first.
        let (branch, sha) = (&taken.handoff.branch, &taken.handoff.sha);
        let warning = match &taken.unchecked {
            _ if taken.moved => Some(format!(
                "branch {branch} no longer contains commit {sha}: check where the work went before resuming"
            )),
            Some(reason) => Some(format!(
                "could not check that branch {branch} still contains commit {sha}: {reason}"
            )),
            None => None,
        };
        let mut printed = warning.map_or(Ok(()), |warning| self.output.warn(warning));
        if printed.is_ok() {
            printed = self.print_handoff(&session, &taken.handoff).await;
        }
        match taken.failure {
            Some(error) => Err(error.and(printed)),
            None => printed,
        }
    }

    pub(super) async fn handoff_untake(&mut self, run: &Invocation<'_>) -> Result<()> {
        let (session, number) = self.open_ticket(run)?;
        let handoff = session
            .client
            .untake_handoff(number, &run.text("reason"))
            .await?;
        let ticket = &handoff.ticket;
        self.output.report(format!(
            "returned handoff #{} to {} at {} {}: {}",
            ticket.number,
            ticket.project_name(),
            handoff.branch,
            handoff.sha,
            ticket.title
        ))
    }

    pub(super) async fn handoff_drop(&mut self, run: &Invocation<'_>) -> Result<()> {
        let (session, name) = self.handoff_scope(run).await?;
        let dropped = session
            .client
            .drop_handoff(&name, &run.text("reason"), run.switch("free-slot"))
            .await?;
        match dropped {
            None => self.output.report(format!(
                "freed the handoff slot of {name}, which held no open handoff"
            )),
            Some(handoff) => self.output.report(format!(
                "dropped handoff #{} in {}: {}",
                handoff.ticket.number,
                handoff.ticket.project_name(),
                handoff.ticket.title
            )),
        }
    }

    /// Open a session and name the project a handoff command acts on.
    async fn handoff_scope(&mut self, run: &Invocation<'_>) -> Result<(Session, String)> {
        let session = self.open(run)?;
        let project = session
            .require_project(run.name("project").as_deref(), REMEDY)
            .await?;
        Ok((session, project.name))
    }

    /// Print where a handoff's work stopped, then its text. Agents get one OK: line with
    /// the number, project, branch, and commit tab-separated.
    async fn print_handoff(&mut self, session: &Session, handoff: &Handoff) -> Result<()> {
        let ticket = &handoff.ticket;
        let name = ticket.project_name();
        if let Ok(project) = session.client.resolve_project(name).await {
            self.output
                .warn_visibility(&project.name, project.visibility)?;
        }
        if self.output.is_agent() {
            self.output.line(format!(
                "OK: {}\t{name}\t{}\t{}",
                ticket.number, handoff.branch, handoff.sha
            ))?;
        } else {
            let related = match handoff.related {
                Some(number) => format!("\nticket: #{number}"),
                None => String::new(),
            };
            self.output.line(format!(
                "handoff: #{} {}\nproject: {name}\nbranch: {}\ncommit: {}{related}\nage: {}\nurl: {}",
                ticket.number,
                ticket.title,
                handoff.branch,
                handoff.sha,
                age(ticket.created, self.now),
                ticket.url
            ))?;
        }
        if handoff.text.is_empty() {
            return Ok(());
        }
        self.output.line(format!("\n{}", handoff.text))
    }
}

/// Fill a missing branch or commit from the current checkout, which has to be a
/// checkout of the project's repository.
fn checkout_defaults(project: &Project, options: &mut HandoffOptions) -> Result<()> {
    let missing = format!(
        "pass --branch and --sha, or run inside a checkout of {}",
        project.repo
    );
    let nothing = "no branch or commit to hand off: ";
    let repo =
        tracker::current_repo().map_err(|error| error.wrap(nothing, format!(": {missing}")))?;
    if repo.to_string().to_lowercase() != project.repo.to_lowercase() {
        return Err(Error::message(format!(
            "{nothing}this checkout is {repo}, not {}: {missing}",
            project.repo
        )));
    }
    if options.branch.is_empty() {
        options.branch = git(&["symbolic-ref", "--quiet", "--short", "HEAD"])
            .ok_or("no branch to hand off: the checkout has no current branch: pass --branch")?;
    }
    if options.sha.is_empty() {
        options.sha = git(&["rev-parse", "--verify", "HEAD"])
            .ok_or("no commit to hand off: the checkout has no commits: pass --sha")?;
    }
    Ok(())
}

fn git(args: &[&str]) -> Option<String> {
    let output = process::command("git")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}
