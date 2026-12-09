//! Projects and tickets held in one GitHub repository.

mod assets;
mod attachment;
mod claim;
mod cleanup;
mod description;
mod epic;
mod handoff;
mod listing;
mod metadata;
mod mime;
mod priority;
mod project;
mod pull;
mod source;
mod ticket;

#[cfg(test)]
mod tests;

pub use epic::{EpicDetail, EpicOptions};
pub use handoff::{Handoff, HandoffOptions, TakenHandoff};
pub use listing::{ListOptions, Tally};
pub use metadata::{Project, Visibility};
pub use project::{
    CurrentProject, ProjectSummary, STATUS_DOING, STATUS_DONE, STATUS_TODO, current_repo,
};
pub use source::{ImportOptions, ImportResult, RepoScan};
pub use ticket::{
    CloseOptions, Comment, CreateOptions, EditOptions, MAX_INSPECT, SubIssue, Ticket, TicketDetail,
};

use crate::{
    cancel::Cancel,
    error::{Error, GraphQlError, GraphQlItem, Result},
    github::{
        gh,
        http::{self, Body, Limited, Method, Request, Transport},
    },
    text::quote,
};
use metadata::Metadata;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use std::{cell::RefCell, fmt, path::PathBuf, rc::Rc, sync::Arc};

const STATE_OPEN: &str = "OPEN";
/// GitHub's state of a closed ticket.
pub const STATE_CLOSED: &str = "CLOSED";

/// A GitHub repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repo {
    pub owner: String,
    pub name: String,
}

impl Repo {
    /// Read an owner/name repository reference.
    pub fn parse(value: &str) -> Result<Self> {
        match value.split_once('/') {
            Some((owner, name))
                if !owner.is_empty()
                    && !name.is_empty()
                    && !name.contains(['/', ' '])
                    && !owner.contains(' ') =>
            {
                Ok(Self {
                    owner: owner.to_owned(),
                    name: name.to_owned(),
                })
            }
            _ => Err(Error::message(format!(
                "invalid repository {}: expected owner/name",
                quote(value)
            ))),
        }
    }

    fn matches(&self, other: &str) -> bool {
        equal_fold(&self.to_string(), other)
    }
}

impl fmt::Display for Repo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.owner, self.name)
    }
}

/// Compare the way GitHub does names and labels, without regard to case.
fn equal_fold(a: &str, b: &str) -> bool {
    a == b || a.to_lowercase() == b.to_lowercase()
}

/// How to reach the tracker. `transport` and `token` are for tests; without them the
/// live GitHub configuration applies.
#[derive(Clone)]
pub struct Options {
    pub repo: Repo,
    pub cache_dir: PathBuf,
    pub require_private: bool,
    /// A login in gh's keyring to use instead of the active one, or `GH_TOKEN`.
    pub account: Option<String>,
    /// The account agents use, which registering a project gives Write access to its
    /// board.
    pub agent_account: Option<String>,
    pub transport: Option<Arc<dyn Transport>>,
    pub token: Option<String>,
    pub cancel: Cancel,
}

#[derive(Default)]
struct State {
    meta: Option<Rc<Metadata>>,
    /// The metadata came from GitHub during this run, so a project without a board is
    /// not refreshed again.
    fresh: bool,
    /// Tickets on unregistered boards or projects refresh the metadata once.
    boards_checked: bool,
}

/// Talks to the tracker repository.
pub struct Client {
    repo: Repo,
    api: http::Client,
    plain: http::Client,
    api_base: String,
    token: String,
    account: Option<String>,
    agent_account: Option<String>,
    cache_dir: PathBuf,
    require_private: bool,
    state: RefCell<State>,
}

/// A GraphQL response: what GitHub returned, and the error that came with it.
struct Reply<T> {
    data: T,
    error: Option<Error>,
}

impl<T> Reply<T> {
    fn ok(self) -> Result<T> {
        match self.error {
            None => Ok(self.data),
            Some(error) => Err(error),
        }
    }
}

impl Client {
    pub fn new(options: Options) -> Result<Self> {
        let token = match (options.token, &options.account) {
            (Some(token), _) => token,
            (None, Some(account)) => gh::account_token(account)?,
            (None, None) => {
                gh::default_token().ok_or("not logged in to GitHub: run gh auth login")?
            }
        };
        let (transport, api_host): (Arc<dyn Transport>, _) = match options.transport {
            Some(transport) => (transport, None),
            None => (Arc::new(http::Network::new()?), gh::api_host()?),
        };
        let limited = Limited::new(transport, options.cancel);
        let host = api_host.clone().unwrap_or(format!("api.{}", gh::HOST));
        Ok(Self {
            repo: options.repo,
            api: http::Client::api(limited.clone(), &token, api_host)?,
            plain: http::Client::plain(limited),
            api_base: format!("https://{host}/"),
            token,
            account: options.account,
            agent_account: options.agent_account,
            cache_dir: options.cache_dir,
            require_private: options.require_private,
            state: RefCell::default(),
        })
    }

    /// Enforce `require_private` using a value read from GitHub.
    fn check_private(&self, is_private: bool) -> Result<()> {
        if self.require_private && !is_private {
            return Err(Error::message(format!(
                "tracker {} is not private: refusing to continue because require_private is on",
                self.repo
            )));
        }
        Ok(())
    }

    /// Send a GraphQL request. GitHub can return data with an error.
    async fn query<T>(&self, query: &str, variables: Value) -> Reply<T>
    where
        T: DeserializeOwned + Default,
    {
        let (data, error) = match self.graph_ql(query, &variables).await {
            Ok((data, errors)) => {
                let data = match prune(data) {
                    Value::Null => Ok(T::default()),
                    data => object(data).and_then(serde_json::from_value),
                };
                match data {
                    Ok(data) if errors.is_empty() => (data, None),
                    Ok(data) => (data, Some(Error::GraphQl(GraphQlError(errors)))),
                    Err(error) => (T::default(), Some(Error::message(format!("json: {error}")))),
                }
            }
            Err(error) => (T::default(), Some(error)),
        };
        let error = error.map(|error| match error.describe() {
            Error::BoardAccess(mut access) => {
                access.account.clone_from(&self.account);
                Error::BoardAccess(access)
            }
            error => error,
        });
        Reply { data, error }
    }

    async fn graph_ql(&self, query: &str, variables: &Value) -> Result<(Value, Vec<GraphQlItem>)> {
        let body = encode(&json!({ "query": query, "variables": variables }));
        let request = Request::new(
            Method::POST,
            &format!("{}graphql", self.api_base),
            Body::Text(body),
        )?;
        let Some(mut response) = self.api.json(request).await? else {
            return Ok((Value::Null, Vec::new()));
        };
        let kind = match &response {
            Value::Object(_) | Value::Null => None,
            Value::Array(_) => Some("array"),
            Value::String(_) => Some("string"),
            Value::Number(_) => Some("number"),
            Value::Bool(_) => Some("bool"),
        };
        if let Some(kind) = kind {
            return Err(Error::message(format!(
                "json: cannot unmarshal {kind} into Go value of type api.graphQLResponse"
            )));
        }
        let mut part = |name: &str| response.get_mut(name).map(Value::take).unwrap_or_default();
        let errors = match prune(part("errors")) {
            Value::Null => Vec::new(),
            errors => serde_json::from_value(errors)
                .map_err(|error| Error::message(format!("json: {error}")))?,
        };
        Ok((part("data"), errors))
    }

    /// Send a GraphQL request whose result is not read.
    async fn run(&self, query: &str, variables: Value) -> Result<()> {
        self.query::<Value>(query, variables).await.ok().map(drop)
    }

    /// Send several mutations as one request, which GitHub runs in order.
    async fn write(&self, fields: &[String]) -> Result<()> {
        if fields.is_empty() {
            return Ok(());
        }
        let mutation = format!("mutation {{ {} }}", fields.join(" "));
        self.run(&mutation, Value::Null).await
    }

    /// Send a REST request. `None` means GitHub answered without content.
    async fn rest(
        &self,
        method: Method,
        path: &str,
        body: Option<String>,
    ) -> Result<Option<Value>> {
        let body = body.map_or(Body::Empty, Body::Text);
        let request = Request::new(method, &format!("{}{path}", self.api_base), body)?;
        self.api.json(request).await
    }

    /// Variables naming the tracker, with more added.
    fn variables(&self, extra: Value) -> Value {
        let mut variables = Map::new();
        variables.insert("owner".into(), self.repo.owner.clone().into());
        variables.insert("name".into(), self.repo.name.clone().into());
        if let Value::Object(extra) = extra {
            variables.extend(extra);
        }
        Value::Object(variables)
    }
}

/// Encode JSON the way the tracker's other implementation does, with the characters
/// HTML gives meaning escaped, so caches and requests stay byte for byte the same.
fn encode(value: &impl serde::Serialize) -> String {
    let text = serde_json::to_string(value).expect("plain data always encodes");
    let mut encoded = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '<' | '>' | '&' | '\u{2028}' | '\u{2029}' => {
                encoded.push_str(&format!("\\u{:04x}", u32::from(c)));
            }
            c => encoded.push(c),
        }
    }
    encoded
}

/// Drop nulls, which mean the same as an absent field, so that every field that is
/// present has its own type.
fn prune(value: Value) -> Value {
    match value {
        Value::Object(fields) => Value::Object(
            fields
                .into_iter()
                .filter(|(_, value)| !value.is_null())
                .map(|(name, value)| (name, prune(value)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| match item {
                    Value::Null => Value::Object(Map::new()),
                    item => prune(item),
                })
                .collect(),
        ),
        value => value,
    }
}

/// Read an object. A list is refused, which would otherwise pass for its fields in order.
fn decode<T: DeserializeOwned + Default>(value: Option<Value>) -> Result<T> {
    match prune(value.unwrap_or_default()) {
        Value::Null => Ok(T::default()),
        value => object(value)
            .and_then(serde_json::from_value)
            .map_err(|error| Error::message(format!("json: {error}"))),
    }
}

fn object(value: Value) -> serde_json::Result<Value> {
    use serde::de::Error as _;
    match value {
        Value::Array(_) => Err(serde_json::Error::custom("expected an object, got a list")),
        value => Ok(value),
    }
}
