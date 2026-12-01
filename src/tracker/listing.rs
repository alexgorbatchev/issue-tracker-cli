//! Lists of tickets, and what a list learns about the tickets it filters out.

use super::{
    Client, Project, STATE_CLOSED, STATE_OPEN, Ticket, equal_fold,
    metadata::{LabelNode, Metadata, Nodes, PageInfo},
    priority,
    ticket::{TICKET_FIELDS, TicketNode},
};
use crate::{
    error::{At, Error, Result},
    text::{quote, slash_base},
};
use chrono::{DateTime, FixedOffset, Local, SecondsFormat};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};

const PAGE_SIZE: usize = 100;
/// The most results GitHub serves for one search query.
const SEARCH_CAP: usize = 1000;

/// Reads the routing labels of a repository's components with a listing. A component
/// registered on another machine causes no cache miss, so without this its tickets
/// would be left out of the repository's lists.
pub const REGISTRATION_FIELDS: &str = "registrations: labels(query: $registrations, first: 100) @include(if: $checkRegistrations) { nodes { id name description } }";

/// Filters tickets. An absent project means all projects. `unrouted` lists only
/// tickets with no project.
#[derive(Clone, Debug)]
pub struct ListOptions {
    pub project: Option<String>,
    pub unrouted: bool,
    pub state: String,
    pub status: String,
    pub label: String,
    pub priority: String,
    pub search: String,
    pub ready: bool,
    pub closable: bool,
    pub epic: bool,
    pub handoff: bool,
    pub stale: bool,
    pub stale_days: i64,
    /// The most tickets to return; 0 returns all.
    pub limit: i64,
    pub now: DateTime<Local>,
}

impl Default for ListOptions {
    fn default() -> Self {
        Self {
            project: None,
            unrouted: false,
            state: String::new(),
            status: String::new(),
            label: String::new(),
            priority: String::new(),
            search: String::new(),
            ready: false,
            closable: false,
            epic: false,
            handoff: false,
            stale: false,
            stale_days: 0,
            limit: 0,
            now: Local::now(),
        }
    }
}

impl ListOptions {
    /// Whether a filter GitHub does not apply is set, so its count excludes it.
    fn is_client_filtered(&self) -> bool {
        !self.status.is_empty()
            || !self.label.is_empty()
            || !self.priority.is_empty()
            || self.ready
            || self.closable
            || self.epic
            || self.handoff
            || self.stale
            || self.unrouted
    }

    fn matches(&self, ticket: &Ticket) -> bool {
        !((self.unrouted && ticket.project.is_some())
            || (!self.status.is_empty() && !equal_fold(&ticket.status, &self.status))
            || (!self.label.is_empty() && !ticket.is_labelled(&self.label))
            || (!self.priority.is_empty()
                && ticket.priority().as_deref() != Some(self.priority.as_str()))
            || (self.ready && !ticket.is_ready())
            || (self.closable && !ticket.is_closable())
            || (self.epic && !ticket.is_epic())
            || (self.handoff && !ticket.is_handoff())
            || (self.stale && !ticket.is_stale(self.stale_days, self.now)))
    }

    fn cut(&self, tickets: &mut Vec<Ticket>) {
        if let Ok(limit @ 1..) = usize::try_from(self.limit) {
            tickets.truncate(limit);
        }
    }

    fn states(&self) -> Result<&'static [&'static str]> {
        match self.state.as_str() {
            "" | "open" => Ok(&[STATE_OPEN]),
            "closed" => Ok(&[STATE_CLOSED]),
            "all" => Ok(&[STATE_OPEN, STATE_CLOSED]),
            state => Err(Error::message(format!(
                "invalid state {}: expected open, closed, or all",
                quote(state)
            ))),
        }
    }
}

/// What a listing read before filtering: open tickets by board status, closed tickets,
/// and the open handoffs. `open_read` and `closed_read` report that it read every
/// ticket in that state, which needs no search text and a read to the end.
#[derive(Clone, Debug, Default)]
pub struct Tally {
    pub open: BTreeMap<String, usize>,
    pub closed: usize,
    pub open_read: bool,
    pub closed_read: bool,
    pub handoffs: Vec<Ticket>,
    /// The epics with a ticket in Doing.
    active_epics: HashSet<i64>,
}

impl Tally {
    fn add(&mut self, ticket: &Ticket) {
        if ticket.is_closed() {
            self.closed += 1;
            return;
        }
        *self.open.entry(ticket.status.clone()).or_default() += 1;
        if ticket.is_handoff() {
            self.handoffs.push(ticket.clone());
        }
        if let Some(epic) = ticket.parent.filter(|_| ticket.parent_epic)
            && ticket.is_open()
            && ticket.status == super::STATUS_DOING
        {
            self.active_epics.insert(epic);
        }
    }
}

/// Tickets, how many match in all, and what the listing read.
#[derive(Debug, Default)]
pub struct Listing {
    pub tickets: Vec<Ticket>,
    pub total: usize,
    pub tally: Tally,
}

/// One page of tickets from either listing query.
struct Page {
    is_private: bool,
    nodes: Vec<TicketNode>,
    page_info: PageInfo,
    total: usize,
    registrations: Vec<LabelNode>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ListRepository {
    pub is_private: bool,
    pub registrations: Nodes<LabelNode>,
    issues: IssuePage,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct IssuePage {
    total_count: usize,
    issue_count: usize,
    nodes: Vec<TicketNode>,
    page_info: PageInfo,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ListResponse {
    repository: ListRepository,
    search: IssuePage,
}

/// Asks for the labels of a repository project's components. A component has none,
/// and an unscoped listing has no project to check.
pub fn registration_variables(project: &Project) -> Value {
    let check = !project.name.is_empty() && !project.is_component();
    let query = if check {
        format!("{}/", project.label())
    } else {
        String::new()
    };
    json!({ "registrations": query, "checkRegistrations": check })
}

/// The search qualifier matching any of the labels.
pub fn label_scope(labels: &[String]) -> String {
    if labels.is_empty() {
        return String::new();
    }
    let quoted: Vec<_> = labels.iter().map(|label| quote(label)).collect();
    format!("label:{}", quoted.join(","))
}

/// Merge board-only tickets into a list, oldest first, and apply the limit again.
fn oldest_first(
    mut tickets: Vec<Ticket>,
    on_board: Vec<Ticket>,
    options: &ListOptions,
) -> Vec<Ticket> {
    if on_board.is_empty() {
        return tickets;
    }
    tickets.extend(on_board);
    tickets.sort_by_key(|ticket| ticket.created);
    options.cut(&mut tickets);
    tickets
}

/// Where a listing reads its pages from.
enum Source<'a> {
    /// The issues connection, which filters by label only and reflects writes at once.
    Issues {
        labels: Option<Vec<String>>,
    },
    Search(Search<'a>),
}

/// Matches ticket text with GitHub search, which the issues connection lacks. A search
/// query stops at [`SEARCH_CAP`] results, so a longer one continues with a new query
/// from the last creation time. That query starts with the tickets created in the same
/// second, which were already served.
struct Search<'a> {
    terms: Vec<String>,
    text: &'a str,
    since: Option<DateTime<FixedOffset>>,
    served: usize,
    total: usize,
    seen: HashSet<i64>,
}

impl Client {
    /// Matching tickets, oldest first, and how many tickets match in all, which exceeds
    /// the tickets returned when the limit cuts the list. GitHub counts what it filters
    /// on the first page. A client-side filter has no such count, so it reads every
    /// page whatever the limit. A repository's list includes its components' tickets.
    /// Ready tickets come most urgent first, then within a priority the tickets of an
    /// epic with a ticket in Doing, then oldest first, so that the next claim takes the
    /// most urgent work and finishes a started epic.
    pub async fn list_tickets(&self, options: &ListOptions) -> Result<Listing> {
        let mut options = options.clone();
        if options.limit < 0 {
            return Err(Error::message(format!(
                "invalid limit {}: expected 0 or more",
                options.limit
            )));
        }
        if !options.priority.is_empty() {
            options.priority = priority::parse(&options.priority)?;
        }
        if !options.ready {
            return self.oldest_tickets(&options).await;
        }
        // Ready reads every page anyway, so sorting every match before the limit costs
        // no request.
        let all = ListOptions {
            limit: 0,
            ..options.clone()
        };
        let mut listing = self.oldest_tickets(&all).await?;
        priority::most_urgent_first(&mut listing.tickets, &listing.tally.active_epics);
        options.cut(&mut listing.tickets);
        Ok(listing)
    }

    async fn oldest_tickets(&self, options: &ListOptions) -> Result<Listing> {
        options.states()?;
        let nothing = Project::default();
        let listing = match (&options.project, options.unrouted) {
            (Some(_), true) => {
                return Err(
                    "unrouted tickets have no project: pass a project or unrouted, not both".into(),
                );
            }
            (None, true) => {
                let meta = self.metadata().await?;
                self.list(options, &meta, &nothing).await?
            }
            (None, false) => self.list(options, &Metadata::default(), &nothing).await?,
            (Some(name), false) => {
                return self
                    .with_project(name, async |meta, project| {
                        self.list(options, meta, project).await
                    })
                    .await;
            }
        };
        Ok(listing.unwrap_or_default())
    }

    /// Run a read of a project, and run it once more with refreshed metadata when the
    /// read reports, with `None`, that the cached components are stale.
    pub(super) async fn with_project<T: Default>(
        &self,
        name: &str,
        read: impl AsyncFn(&Metadata, &Project) -> Result<Option<T>>,
    ) -> Result<T> {
        let project = self.lookup_project(name).await?;
        let meta = self.metadata().await?;
        if let Some(result) = read(&meta, &project).await? {
            return Ok(result);
        }
        let meta = self.refresh_metadata().await?;
        let project = meta.known_project(name)?;
        Ok(read(&meta, project).await?.unwrap_or_default())
    }

    /// List one project's tickets, or every ticket when the project is empty. `None`
    /// means it stopped after the first page because the cached components are stale.
    async fn list(
        &self,
        options: &ListOptions,
        meta: &Metadata,
        project: &Project,
    ) -> Result<Option<Listing>> {
        let place = "listing tickets";
        let states = options.states()?;
        let mut tally = Tally::default();
        let mut labels = None;
        let mut on_board = Vec::new();
        if !project.name.is_empty() {
            labels = Some(meta.scope_labels(project));
            on_board = self
                .board_only_tickets(meta, project, states, options, &mut tally)
                .await
                .at(place)?;
        }
        let mut source = if options.unrouted {
            self.search(states, meta.unrouted_scope(), &options.search)
        } else if options.search.is_empty() {
            Source::Issues { labels }
        } else {
            let scope = label_scope(&labels.unwrap_or_default());
            self.search(states, scope, &options.search)
        };
        let limit = usize::try_from(options.limit).unwrap_or(0);
        let mut tickets = Vec::new();
        let mut matched = 0;
        let mut cursor = None;
        loop {
            let page = self
                .page(&mut source, states, project, cursor.as_deref())
                .await
                .at(place)?;
            self.check_private(page.is_private)?;
            if cursor.is_none() && meta.stale_components(project, &page.registrations) {
                return Ok(None);
            }
            for node in page.nodes {
                let ticket = self.routed(node.ticket()).await.at(place)?;
                tally.add(&ticket);
                if !options.matches(&ticket) {
                    continue;
                }
                matched += 1;
                if limit == 0 || tickets.len() < limit {
                    tickets.push(ticket);
                }
            }
            let full = limit > 0 && tickets.len() == limit && !options.is_client_filtered();
            if !full && page.page_info.has_next_page {
                cursor = Some(page.page_info.end_cursor);
                continue;
            }
            let found = if full { page.total } else { matched };
            let total = found + on_board.len();
            if !full && options.search.is_empty() && !options.unrouted {
                tally.open_read = states.contains(&STATE_OPEN);
                tally.closed_read = states.contains(&STATE_CLOSED);
            }
            return Ok(Some(Listing {
                tickets: oldest_first(tickets, on_board, options),
                total,
                tally,
            }));
        }
    }

    /// Read the tickets on a project's board that have no routing label of its
    /// repository or components. The issues connection filters by label only, so these
    /// need a search of their own. Each is routed by its Component value, and a
    /// component keeps only its own.
    pub(super) async fn board_only_tickets(
        &self,
        meta: &Metadata,
        project: &Project,
        states: &[&str],
        options: &ListOptions,
        tally: &mut Tally,
    ) -> Result<Vec<Ticket>> {
        if project.board_url.is_empty() {
            return Ok(Vec::new());
        }
        let mut scope = vec![format!(
            "project:{}/{}",
            self.repo.owner,
            slash_base(&project.board_url)
        )];
        scope.extend(
            meta.family_labels(project)
                .iter()
                .map(|label| format!("-label:{}", quote(label))),
        );
        let mut source = self.search(states, scope.join(" "), &options.search);
        let mut tickets = Vec::new();
        let mut cursor = None;
        loop {
            let page = self
                .page(&mut source, states, &Project::default(), cursor.as_deref())
                .await?;
            self.check_private(page.is_private)?;
            for node in page.nodes {
                let mut ticket = node.ticket();
                // The search cannot exclude a label from another project, which wins.
                if ticket.project.is_some() || !ticket.use_board(&project.board_id) {
                    continue;
                }
                ticket.route_by_board(meta, project.root());
                if project.is_component() && ticket.project.as_ref() != Some(&project.name) {
                    continue;
                }
                tally.add(&ticket);
                if options.matches(&ticket) {
                    tickets.push(ticket);
                }
            }
            if !page.page_info.has_next_page {
                return Ok(tickets);
            }
            cursor = Some(page.page_info.end_cursor);
        }
    }

    fn search<'a>(&self, states: &[&str], scope: String, text: &'a str) -> Source<'a> {
        let mut terms = vec![
            format!("repo:{}", self.repo),
            "is:issue".into(),
            "sort:created-asc".into(),
        ];
        if let [state] = states {
            terms.push(format!("is:{}", state.to_lowercase()));
        }
        if !scope.is_empty() {
            terms.push(scope);
        }
        Source::Search(Search {
            terms,
            text,
            since: None,
            served: 0,
            total: 0,
            seen: HashSet::new(),
        })
    }

    /// Fetch the page after a cursor, with `None` for the first page.
    async fn page(
        &self,
        source: &mut Source<'_>,
        states: &[&str],
        project: &Project,
        cursor: Option<&str>,
    ) -> Result<Page> {
        match source {
            Source::Issues { labels } => {
                self.issues_page(states, labels.as_deref(), project, cursor)
                    .await
            }
            Source::Search(search) => self.search_page(search, project, cursor).await,
        }
    }

    async fn issues_page(
        &self,
        states: &[&str],
        labels: Option<&[String]>,
        project: &Project,
        cursor: Option<&str>,
    ) -> Result<Page> {
        let query = format!(
            "query($owner: String!, $name: String!, $states: [IssueState!], $labels: [String!], $after: String, $registrations: String, $checkRegistrations: Boolean!) {{
  repository(owner: $owner, name: $name) {{
    isPrivate
    {REGISTRATION_FIELDS}
    issues(first: {PAGE_SIZE}, after: $after, states: $states, labels: $labels, orderBy: {{field: CREATED_AT, direction: ASC}}) {{
      totalCount
      nodes {{ {} }}
      pageInfo {{ hasNextPage endCursor }}
    }}
  }}
}}",
            *TICKET_FIELDS
        );
        let mut variables = self.variables(registration_variables(project));
        variables["states"] = json!(states);
        variables["labels"] = json!(labels);
        variables["after"] = json!(cursor);
        let response: ListResponse = self.query(&query, variables).await.ok()?;
        let repository = response.repository;
        Ok(Page {
            is_private: repository.is_private,
            nodes: repository.issues.nodes,
            page_info: repository.issues.page_info,
            total: repository.issues.total_count,
            registrations: repository.registrations.nodes,
        })
    }

    async fn search_page(
        &self,
        search: &mut Search<'_>,
        project: &Project,
        cursor: Option<&str>,
    ) -> Result<Page> {
        let query = format!(
            "query($owner: String!, $name: String!, $search: String!, $after: String, $registrations: String, $checkRegistrations: Boolean!) {{
  repository(owner: $owner, name: $name) {{ isPrivate {REGISTRATION_FIELDS} }}
  search(query: $search, type: ISSUE, first: {PAGE_SIZE}, after: $after) {{
    issueCount
    nodes {{ ... on Issue {{ {} }} }}
    pageInfo {{ hasNextPage endCursor }}
  }}
}}",
            *TICKET_FIELDS
        );
        let mut terms = search.terms.clone();
        if let Some(since) = search.since {
            terms.push(format!("created:>={}", seconds(since)));
        }
        if !search.text.is_empty() {
            terms.push(search.text.to_owned());
        }
        let mut variables = self.variables(registration_variables(project));
        variables["search"] = terms.join(" ").into();
        variables["after"] = json!(cursor.filter(|cursor| !cursor.is_empty()));
        let response: ListResponse = self.query(&query, variables).await.ok()?;
        let result = response.search;
        if search.total == 0 {
            search.total = result.issue_count;
        }
        let read = result.nodes.len();
        let last = result.nodes.last().map(|node| node.created_at);
        let mut page = Page {
            is_private: response.repository.is_private,
            nodes: result
                .nodes
                .into_iter()
                .filter(|node| search.seen.insert(node.number))
                .collect(),
            page_info: result.page_info,
            total: search.total,
            registrations: response.repository.registrations.nodes,
        };
        search.served += read;
        let more = !page.page_info.has_next_page
            && search.served >= SEARCH_CAP
            && result.issue_count > search.served;
        let Some(last) = last.filter(|_| more) else {
            return Ok(page);
        };
        match last {
            Some(last) if search.since.is_none_or(|since| last > since) => {
                search.since = Some(last);
            }
            _ => {
                let time = last.map_or_else(|| "0001-01-01T00:00:00Z".into(), seconds);
                return Err(Error::message(format!(
                    "more than {SEARCH_CAP} tickets were created at {time}: search cannot page past them"
                )));
            }
        }
        search.served = 0;
        page.page_info = PageInfo {
            has_next_page: true,
            end_cursor: String::new(),
        };
        Ok(page)
    }
}

/// A time to the second, the way GitHub writes it.
pub fn seconds(time: DateTime<FixedOffset>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Secs, true)
}
