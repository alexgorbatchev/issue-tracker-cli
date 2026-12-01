//! An in-process GitHub for tests. It answers requests by substring match and records
//! them, so tests can assert API call budgets.

use super::http::{Body, BoxFuture, Limited, Pause, Request, Response, ResponseBody, Transport};
use crate::{
    cancel::Cancel,
    error::{Error, Result},
};
use serde_json::Value;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

/// Answers requests whose description contains `matches`. The description is the query
/// for GraphQL requests, and "METHOD host/path" for everything else.
#[derive(Clone)]
pub struct Route {
    pub matches: &'static str,
    pub status: u16,
    pub body: String,
    pub headers: Vec<(&'static str, String)>,
    /// How often the route answers; zero means without limit.
    pub times: usize,
}

pub fn route(matches: &'static str, body: impl Into<String>) -> Route {
    Route {
        matches,
        status: 200,
        body: body.into(),
        headers: vec![("content-type", "application/json".into())],
        times: 0,
    }
}

impl Route {
    pub fn status(mut self, status: u16) -> Self {
        self.status = status;
        self
    }

    pub fn header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }

    pub fn once(mut self) -> Self {
        self.times = 1;
        self
    }
}

#[derive(Clone, Debug)]
pub struct Recorded {
    pub description: String,
    pub variables: Value,
    pub body: String,
}

#[derive(Default)]
pub struct GitHub {
    routes: Mutex<Vec<(Route, usize)>>,
    requests: Mutex<Vec<Recorded>>,
}

impl GitHub {
    pub fn new(routes: impl IntoIterator<Item = Route>) -> Arc<Self> {
        Arc::new(Self {
            routes: Mutex::new(routes.into_iter().map(|route| (route, 0)).collect()),
            requests: Mutex::default(),
        })
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.requests.lock().unwrap().clone()
    }

    pub fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

impl Transport for GitHub {
    fn send<'a>(&'a self, request: &'a Request) -> BoxFuture<'a, Result<Response>> {
        Box::pin(async move {
            let body = match &request.body {
                Body::Empty => String::new(),
                Body::Text(text) => text.clone(),
                Body::File(path, _) => std::fs::read_to_string(path)
                    .map_err(|error| Error::message(error.to_string()))?,
            };
            let mut sent: Value = serde_json::from_str(&body).unwrap_or_default();
            let description = match sent["query"].as_str() {
                Some(query) if request.url.path() == "/graphql" => query.to_owned(),
                _ => format!(
                    "{} {}{}",
                    request.method,
                    request.url.host_str().unwrap_or_default(),
                    request.url.path()
                ),
            };
            self.requests.lock().unwrap().push(Recorded {
                description: description.clone(),
                variables: sent["variables"].take(),
                body,
            });
            let mut routes = self.routes.lock().unwrap();
            let found = routes.iter_mut().find(|(route, used)| {
                (route.times == 0 || *used < route.times) && description.contains(route.matches)
            });
            let answer = match found {
                Some((route, used)) => {
                    *used += 1;
                    route.clone()
                }
                None => route("", "{\"message\":\"no route\"}").status(418),
            };
            Ok(Response {
                status: answer.status,
                headers: answer
                    .headers
                    .iter()
                    .map(|(name, value)| (name.parse().unwrap(), value.parse().unwrap()))
                    .collect(),
                url: request.url.clone(),
                body: ResponseBody::Bytes(answer.body.into_bytes()),
                cancel: Cancel::default(),
            })
        })
    }
}

/// The waits a test made instead of sleeping.
pub type Waits = Arc<Mutex<Vec<Duration>>>;

pub fn recorded_pause(waits: &Waits) -> Pause {
    let waits = waits.clone();
    Arc::new(move |wait| {
        waits.lock().unwrap().push(wait);
        Box::pin(std::future::ready(()))
    })
}

/// A transport that records its waits, at a fixed time.
pub fn limited(github: &Arc<GitHub>, waits: &Waits, now: i64) -> Limited {
    let mut limited = Limited::new(github.clone(), Cancel::default());
    limited.pause = recorded_pause(waits);
    limited.now = Arc::new(move || now);
    limited
}
