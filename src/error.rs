//! The failures commands report and decide on.

use crate::text::join;
use reqwest::header::HeaderMap;
use serde::Deserialize;
use serde_json::Value;
use std::fmt;
use url::Url;

pub type Result<T, E = Error> = std::result::Result<T, E>;

pub const NOT_FOUND_TYPE: &str = "NOT_FOUND";
pub const FORBIDDEN_TYPE: &str = "FORBIDDEN";
pub const RATE_LIMITED_TYPE: &str = "RATE_LIMITED";
pub const SCOPES_TYPE: &str = "INSUFFICIENT_SCOPES";
pub const SECONDARY_LIMIT_TEXT: &str = "secondary rate limit";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Message(String),
    /// Another failure with the text that explains where it happened.
    #[error("{prefix}{source}{suffix}")]
    Wrapped {
        prefix: String,
        #[source]
        source: Box<Error>,
        suffix: String,
    },
    /// Several failures, one to a line.
    #[error("{}", join(.0, "\n"))]
    Joined(Vec<Error>),
    #[error(transparent)]
    Http(Box<HttpError>),
    #[error(transparent)]
    GraphQl(GraphQlError),
    #[error(transparent)]
    BoardAccess(BoardAccessError),
    #[error("GitHub rate limit reached: {0}")]
    RateLimited(String),
    /// Another agent holds the claim.
    #[error("ticket is already claimed: #{0}")]
    AlreadyClaimed(i64),
    /// A project has no open handoff.
    #[error("no open handoff in {0}")]
    NoHandoff(String),
    /// A handoff whose body does not say where the work stopped.
    #[error("{reason}")]
    HandoffUnreadable { number: i64, reason: String },
    /// A project whose board the metadata does not hold, which is treated like a
    /// stale ID.
    #[error("{0}")]
    BoardMissing(String),
    /// A branch or commit GitHub cannot find in a repository.
    #[error("{0}")]
    NotOnRemote(String),
    #[error("context canceled")]
    Canceled,
    /// Why a request in flight was cancelled.
    #[error("{0}")]
    Interrupted(&'static str),
    /// Output could not be written.
    #[error("{}", crate::text::os_reason(.0))]
    Output(std::io::Error),
}

impl Error {
    pub fn message(text: impl Into<String>) -> Self {
        Self::Message(text.into())
    }

    /// Say where a failure happened, as "where: failure".
    pub fn at(self, place: impl fmt::Display) -> Self {
        self.wrap(format!("{place}: "), "")
    }

    pub fn wrap(self, prefix: impl Into<String>, suffix: impl Into<String>) -> Self {
        Self::Wrapped {
            prefix: prefix.into(),
            source: Box::new(self),
            suffix: suffix.into(),
        }
    }

    /// The first failure this one holds that `pick` accepts.
    fn find<'a, T>(&'a self, pick: &impl Fn(&'a Self) -> Option<T>) -> Option<T> {
        pick(self).or_else(|| match self {
            Self::Wrapped { source, .. } => source.find(pick),
            Self::Joined(errors) => errors.iter().find_map(|error| error.find(pick)),
            _ => None,
        })
    }

    pub fn http(&self) -> Option<&HttpError> {
        self.find(&|error| match error {
            Self::Http(http) => Some(&**http),
            _ => None,
        })
    }

    pub fn graph_ql(&self) -> Option<&GraphQlError> {
        self.find(&|error| match error {
            Self::GraphQl(graph_ql) => Some(graph_ql),
            _ => None,
        })
    }

    pub fn board_access(&self) -> Option<&BoardAccessError> {
        self.find(&|error| match error {
            Self::BoardAccess(access) => Some(access),
            _ => None,
        })
    }

    pub fn has_type(&self, error_type: &str) -> bool {
        self.graph_ql()
            .is_some_and(|error| error.item(error_type).is_some())
    }

    /// GitHub has no such ticket, repository or ID.
    pub fn is_unknown_id(&self) -> bool {
        self.has_type(NOT_FOUND_TYPE)
    }

    fn has_status(&self, status: u16) -> bool {
        self.http().is_some_and(|error| error.status == status)
    }

    pub fn is_not_found(&self) -> bool {
        self.has_status(404)
    }

    pub fn is_unprocessable(&self) -> bool {
        self.has_status(422)
    }

    /// GitHub refused a ref because it exists.
    pub fn is_claim_conflict(&self) -> bool {
        self.http()
            .is_some_and(|error| error.status == 422 && error.message.contains("already exists"))
    }

    pub fn is_board_missing(&self) -> bool {
        self.find(&|error| matches!(error, Self::BoardMissing(_)).then_some(()))
            .is_some()
    }

    pub fn is_no_handoff(&self) -> bool {
        self.find(&|error| matches!(error, Self::NoHandoff(_)).then_some(()))
            .is_some()
    }

    pub fn is_already_claimed(&self) -> bool {
        self.find(&|error| matches!(error, Self::AlreadyClaimed(_)).then_some(()))
            .is_some()
    }

    pub fn is_not_on_remote(&self) -> bool {
        self.find(&|error| matches!(error, Self::NotOnRemote(_)).then_some(()))
            .is_some()
    }

    /// An add that lost to GitHub adding the same board item, as its built-in
    /// sub-issue workflow does for a new ticket whose parent is on the board. Any
    /// other error in the same response is a real failure.
    pub fn is_on_board(&self) -> bool {
        self.graph_ql().is_some_and(|error| {
            !error.0.is_empty()
                && error.0.iter().all(|item| {
                    item.message
                        .contains("Content already exists in this project")
                })
        })
    }

    /// The reader of standard output went away.
    pub fn is_broken_pipe(&self) -> bool {
        self.find(&|error| match error {
            Self::Output(io) if io.kind() == std::io::ErrorKind::BrokenPipe => Some(()),
            _ => None,
        })
        .is_some()
    }

    /// Turn rate-limit failures into [`Error::RateLimited`] with a reset time, and
    /// missing scopes into [`Error::BoardAccess`].
    pub fn describe(self) -> Self {
        if let Some(http) = self.http().filter(|http| http.is_limited()) {
            return Self::RateLimited(match reset_time(&http.headers) {
                Some(reset) => format!("retry after {}", local_time(reset)),
                None => http.message.clone(),
            });
        }
        if self.has_type(RATE_LIMITED_TYPE) {
            return Self::RateLimited(self.to_string());
        }
        // GitHub repeats a scope failure for every field in the query.
        if let Some(item) = self.graph_ql().and_then(|error| error.item(SCOPES_TYPE)) {
            return Self::BoardAccess(BoardAccessError {
                detail: item.message.clone(),
                account: None,
            });
        }
        self
    }

    /// Join a failure with the one that followed while undoing its work.
    pub fn and(self, undo: Result<()>) -> Self {
        match undo {
            Ok(()) => self,
            Err(undo) => Self::Joined(vec![self, undo]),
        }
    }
}

impl From<String> for Error {
    fn from(text: String) -> Self {
        Self::Message(text)
    }
}

impl From<&str> for Error {
    fn from(text: &str) -> Self {
        Self::message(text)
    }
}

/// Add the place a failure happened.
pub trait At<T> {
    fn at(self, place: impl fmt::Display) -> Result<T>;
}

impl<T> At<T> for Result<T> {
    fn at(self, place: impl fmt::Display) -> Self {
        self.map_err(|error| error.at(place))
    }
}

/// The time GitHub says a rate limit resets.
pub fn reset_time(headers: &HeaderMap) -> Option<i64> {
    headers
        .get("x-ratelimit-reset")?
        .to_str()
        .ok()?
        .parse()
        .ok()
}

fn local_time(seconds: i64) -> String {
    chrono::DateTime::from_timestamp(seconds, 0).map_or_else(
        || seconds.to_string(),
        |time| {
            time.with_timezone(&chrono::Local)
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        },
    )
}

/// An error response from GitHub's API.
#[derive(Debug)]
pub struct HttpError {
    pub status: u16,
    pub message: String,
    pub headers: HeaderMap,
    pub url: Url,
}

impl HttpError {
    fn is_limited(&self) -> bool {
        match self.status {
            429 => true,
            403 => {
                self.headers
                    .get("x-ratelimit-remaining")
                    .is_some_and(|value| value == "0")
                    || self.message.to_lowercase().contains(SECONDARY_LIMIT_TEXT)
            }
            _ => false,
        }
    }
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            status,
            message,
            url,
            ..
        } = self;
        match message.split_once('\n') {
            Some((first, rest)) => write!(f, "HTTP {status}: {first} ({url})\n{rest}"),
            None if message.is_empty() => write!(f, "HTTP {status} ({url})"),
            None => write!(f, "HTTP {status}: {message} ({url})"),
        }
    }
}

impl std::error::Error for HttpError {}

/// The errors of one GraphQL response.
#[derive(Debug)]
pub struct GraphQlError(pub Vec<GraphQlItem>);

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct GraphQlItem {
    pub message: String,
    #[serde(rename = "type")]
    pub error_type: String,
    pub path: Vec<Value>,
}

impl GraphQlError {
    pub fn item(&self, error_type: &str) -> Option<&GraphQlItem> {
        self.0.iter().find(|item| item.error_type == error_type)
    }
}

impl fmt::Display for GraphQlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let messages = self.0.iter().map(|item| {
            let path = join(
                item.path.iter().map(|part| match part {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                }),
                ".",
            );
            if path.is_empty() {
                item.message.clone()
            } else {
                format!("{} ({path})", item.message)
            }
        });
        write!(f, "GraphQL: {}", join(messages, ", "))
    }
}

impl std::error::Error for GraphQlError {}

/// A GitHub login without the project scope. Its message names the fix; `detail`
/// holds GitHub's own explanation for agents.
#[derive(Debug)]
pub struct BoardAccessError {
    pub detail: String,
    /// The configured login, which gh auth refresh reaches only while it is gh's
    /// active account.
    pub account: Option<String>,
}

impl fmt::Display for BoardAccessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.account {
            Some(account) => write!(
                f,
                "GitHub account {account} has no access to project boards: run gh auth switch --user {account} and issue-tracker auth refresh, then switch back"
            ),
            None => f.write_str(
                "your GitHub login has no access to project boards: run issue-tracker auth refresh",
            ),
        }
    }
}

impl std::error::Error for BoardAccessError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn http(status: u16, message: &str, headers: &[(&'static str, &'static str)]) -> Error {
        Error::Http(Box::new(HttpError {
            status,
            message: message.into(),
            headers: headers
                .iter()
                .map(|(name, value)| (name.parse().unwrap(), value.parse().unwrap()))
                .collect(),
            url: Url::parse("https://api.github.com/x").unwrap(),
        }))
    }

    fn graph_ql(error_type: &str, message: &str) -> Error {
        let item = GraphQlItem {
            error_type: error_type.into(),
            message: message.into(),
            ..GraphQlItem::default()
        };
        Error::GraphQl(GraphQlError(vec![item.clone(), item]))
    }

    #[test]
    fn describing_names_limits_and_missing_scopes() {
        let reset = [
            ("x-ratelimit-remaining", "0"),
            ("x-ratelimit-reset", "2000000000"),
        ];
        let cases = [
            (http(429, "slow down", &[]), true, "slow down"),
            (http(403, "", &reset), true, "retry after 2033-05-1"),
            (http(403, "a Secondary Rate Limit", &[]), true, "Secondary"),
            (http(403, "no", &[]), false, "no"),
            (graph_ql(RATE_LIMITED_TYPE, "out"), true, "out"),
            (
                graph_ql(SCOPES_TYPE, "scope"),
                false,
                "issue-tracker auth refresh",
            ),
            (Error::message("boom"), false, "boom"),
        ];
        for (error, limited, want) in cases {
            let described = error.at("place").describe();
            assert!(described.to_string().contains(want), "{described}");
            assert_eq!(matches!(described, Error::RateLimited(_)), limited);
        }
    }

    #[test]
    fn a_missing_scope_is_reported_once() {
        let error = graph_ql(SCOPES_TYPE, "needs read:project").describe();
        let access = error.board_access().unwrap();
        assert_eq!(access.detail, "needs read:project");
        assert!(!error.to_string().contains("needs read:project"));
    }

    #[test]
    fn a_configured_account_gets_a_remedy_for_that_account() {
        let error = BoardAccessError {
            detail: String::new(),
            account: Some("bot".into()),
        };
        assert_eq!(
            error.to_string(),
            "GitHub account bot has no access to project boards: run gh auth switch --user bot and issue-tracker auth refresh, then switch back"
        );
    }

    #[test]
    fn failures_are_found_through_context_and_joins() {
        let joined = Error::message("first").and(Err(http(422, "Reference already exists", &[])));
        assert!(joined.is_claim_conflict() && joined.is_unprocessable());
        assert_eq!(
            joined.to_string(),
            "first\nHTTP 422: Reference already exists (https://api.github.com/x)"
        );
        assert!(Error::message("alone").and(Ok(())).http().is_none());
        assert!(
            Error::Output(std::io::ErrorKind::BrokenPipe.into())
                .at("x")
                .is_broken_pipe()
        );
        assert!(!graph_ql("X", "Content already exists in this project").is_not_found());
        assert!(graph_ql("X", "Content already exists in this project").is_on_board());
    }

    #[test]
    fn http_errors_keep_their_first_line_beside_the_url() {
        assert_eq!(
            http(500, "", &[]).to_string(),
            "HTTP 500 (https://api.github.com/x)"
        );
        assert_eq!(
            http(422, "Bad\nmore", &[]).to_string(),
            "HTTP 422: Bad (https://api.github.com/x)\nmore"
        );
    }
}
