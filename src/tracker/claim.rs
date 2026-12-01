//! Claims. A claim is a ref in the tracker repository: GitHub rejects a second create
//! of the same ref, which makes it atomic where labels, assignees, and project fields
//! would accept both writers. GraphQL cannot see this namespace, so claims use REST.

use super::{Client, ListOptions, STATUS_DOING, STATUS_TODO, Tally, Ticket, metadata::Metadata};
use crate::{
    error::{Error, Result},
    github::http::Method,
    text::quote,
};

const CLAIM_PREFIX: &str = "claims/";

impl Client {
    /// Take a ticket for the caller.
    pub async fn claim_ticket(&self, number: i64) -> Result<Ticket> {
        let ticket = self.read_ticket(number).await?;
        if !ticket.is_open() {
            return Err(Error::message(format!("ticket #{number} is closed")));
        }
        if ticket.is_epic() {
            return Err(Error::message(format!(
                "ticket #{number} is an epic: claim one of its tickets"
            )));
        }
        self.claim(ticket).await
    }

    /// Claim the most urgent ready ticket, oldest first within a priority, moving on
    /// when another agent wins a candidate. Returns no ticket when none is ready, and
    /// what the listing read.
    pub async fn claim_next(&self, project: Option<String>) -> Result<(Option<Ticket>, Tally)> {
        let options = ListOptions {
            project,
            ready: true,
            ..ListOptions::default()
        };
        let listing = self.list_tickets(&options).await?;
        for candidate in listing.tickets {
            match self.claim(candidate).await {
                Err(error) if error.is_already_claimed() => {}
                Err(error) => return Err(error),
                Ok(ticket) => return Ok((Some(ticket), listing.tally)),
            }
        }
        Ok((None, listing.tally))
    }

    async fn claim(&self, mut ticket: Ticket) -> Result<Ticket> {
        let number = ticket.number;
        if ticket.project.is_none() {
            return Err(Error::message(format!(
                "ticket #{number} has no project: give it a repo: label on GitHub or run issue move {number} <project>"
            )));
        }
        self.create_claim(number).await?;
        if let Err(error) = self.write_status(&ticket, STATUS_DOING).await {
            return Err(error.and(self.delete_claim(number).await));
        }
        ticket.status = STATUS_DOING.into();
        Ok(ticket)
    }

    pub(super) async fn create_claim(&self, number: i64) -> Result<()> {
        let path = format!("{CLAIM_PREFIX}{number}");
        self.create_ref(&path).await?.map_err(|error| {
            if error.is_claim_conflict() {
                Error::AlreadyClaimed(number)
            } else {
                error.describe().at(format!("claiming ticket #{number}"))
            }
        })
    }

    /// Create a ref at the tracker's default branch. The cached commit can vanish after
    /// a history rewrite, so it is refreshed and the create retried once. The outer
    /// failure is the refresh's, the inner one GitHub's refusal.
    pub(super) async fn create_ref(&self, name: &str) -> Result<Result<()>> {
        let meta = self.metadata().await?;
        let created = self.post_ref(name, &meta).await;
        match created {
            Err(error) if error.is_unprocessable() && !error.is_claim_conflict() => {
                let meta = self.refresh_metadata().await?;
                Ok(self.post_ref(name, &meta).await)
            }
            created => Ok(created),
        }
    }

    async fn post_ref(&self, name: &str, meta: &Metadata) -> Result<()> {
        let body = format!(
            "{{\"ref\": \"refs/{name}\", \"sha\": {}}}",
            quote(&meta.head_oid)
        );
        self.rest(Method::POST, &self.refs_path(), Some(body))
            .await
            .map(drop)
    }

    pub(super) fn refs_path(&self) -> String {
        format!("repos/{}/git/refs", self.repo)
    }

    /// Give up a claim and return the ticket to Todo.
    pub async fn release_ticket(&self, number: i64) -> Result<()> {
        let ticket = self.read_ticket(number).await?;
        self.delete_claim(number).await?;
        self.write_status(&ticket, STATUS_TODO).await
    }

    /// Remove the claim ref. A ref that is already gone needs no action.
    pub(super) async fn delete_claim(&self, number: i64) -> Result<()> {
        let path = format!("{}/{CLAIM_PREFIX}{number}", self.refs_path());
        match self.rest(Method::DELETE, &path, None).await {
            Err(error) if !error.is_unprocessable() => {
                Err(error.describe().at(format!("releasing ticket #{number}")))
            }
            _ => Ok(()),
        }
    }
}
