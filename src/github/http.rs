//! HTTP to GitHub: one request at a time, GitHub's documented rate-limit responses,
//! and redirects that never carry the token to another site.

use crate::{
    cancel::Cancel,
    error::{Error, HttpError, Result, SECONDARY_LIMIT_TEXT, reset_time},
    github::{proxy::Proxies, sanitize},
    text,
};
use regex::Regex;
use reqwest::header::{
    ACCEPT, AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue,
    LOCATION, REFERER, USER_AGENT,
};
use serde::Deserialize;
use serde_json::Value;
use std::{
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, LazyLock},
    time::Duration,
};
use url::Url;

pub use reqwest::Method;

const MAX_LIMIT_RETRIES: u32 = 2;
const MAX_LIMIT_WAIT: i64 = 120;
const SECONDARY_LIMIT_WAIT: i64 = 60;
const MAX_REDIRECTS: usize = 10;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

#[derive(Clone, Debug, Default)]
pub enum Body {
    #[default]
    Empty,
    Text(String),
    /// A file sent as it is read. It is sent once: neither a retry nor a redirect
    /// repeats it.
    File(PathBuf, u64),
}

#[derive(Clone, Debug)]
pub struct Request {
    pub method: Method,
    pub url: Url,
    pub headers: HeaderMap,
    pub body: Body,
}

impl Request {
    pub fn new(method: Method, url: &str, body: Body) -> Result<Self> {
        let url = Url::parse(url)
            .map_err(|error| Error::message(format!("parse {}: {error}", text::quote(url))))?;
        Ok(Self {
            method,
            url,
            headers: HeaderMap::new(),
            body,
        })
    }

    pub fn header(mut self, name: HeaderName, value: &str) -> Result<Self> {
        self.headers.insert(name, header_value(value)?);
        Ok(self)
    }
}

fn header_value(value: &str) -> Result<HeaderValue> {
    HeaderValue::from_str(value).map_err(|_| Error::message("net/http: invalid header field value"))
}

/// A response whose body is read as it arrives.
pub struct Response {
    pub status: u16,
    pub headers: HeaderMap,
    pub url: Url,
    pub body: ResponseBody,
    /// Stops reading the body.
    pub cancel: Cancel,
}

pub enum ResponseBody {
    Bytes(Vec<u8>),
    Stream(reqwest::Response),
}

impl Response {
    fn content_type(&self) -> &str {
        self.headers
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
    }

    pub fn media_type(&self) -> String {
        self.content_type().to_owned()
    }

    pub async fn chunk(&mut self) -> Result<Option<Vec<u8>>> {
        match &mut self.body {
            ResponseBody::Bytes(bytes) if bytes.is_empty() => Ok(None),
            ResponseBody::Bytes(bytes) => Ok(Some(std::mem::take(bytes))),
            ResponseBody::Stream(stream) => tokio::select! {
                biased;
                () = self.cancel.cancelled() => Err(Error::Interrupted(self.cancel.reason())),
                chunk = stream.chunk() => Ok(chunk
                    .map_err(|error| Error::message(cause(&error)))?
                    .map(|chunk| chunk.to_vec())),
            },
        }
    }

    pub async fn bytes(mut self) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        while let Some(chunk) = self.chunk().await? {
            bytes.extend(chunk);
        }
        Ok(bytes)
    }
}

/// Sends one request. Tests answer in process; the live one is [`Network`].
pub trait Transport {
    fn send<'a>(&'a self, request: &'a Request) -> BoxFuture<'a, Result<Response>>;
}

/// The live transport.
pub struct Network {
    client: reqwest::Client,
    proxies: Proxies,
}

impl Network {
    pub fn new() -> Result<Self> {
        let proxies = Proxies::from_env();
        let chosen = proxies.clone();
        reqwest::Client::builder()
            .proxy(reqwest::Proxy::custom(move |url| chosen.of(url)))
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(30))
            .build()
            .map(|client| Self { client, proxies })
            .map_err(|error| Error::message(format!("creating GitHub client: {}", cause(&error))))
    }
}

/// The reason under a client error, whose own text repeats the URL.
fn cause(error: &(dyn std::error::Error + 'static)) -> String {
    let mut deepest = error;
    while let Some(source) = deepest.source() {
        deepest = source;
    }
    match deepest.downcast_ref::<std::io::Error>() {
        Some(io) => text::os_reason(io),
        None => deepest.to_string(),
    }
}

impl Transport for Network {
    fn send<'a>(&'a self, request: &'a Request) -> BoxFuture<'a, Result<Response>> {
        Box::pin(async move {
            self.proxies.check(&request.url)?;
            let mut builder = self
                .client
                .request(request.method.clone(), request.url.clone())
                .headers(request.headers.clone());
            match &request.body {
                Body::Empty => {}
                Body::Text(text) => builder = builder.body(text.clone()),
                Body::File(path, size) => {
                    let file = tokio::fs::File::open(path)
                        .await
                        .map_err(|error| Error::message(text::path_error("open", path, &error)))?;
                    builder = builder.header(CONTENT_LENGTH, *size).body(file);
                }
            }
            let response = builder
                .send()
                .await
                .map_err(|error| Error::message(cause(&error)))?;
            Ok(Response {
                status: response.status().as_u16(),
                headers: response.headers().clone(),
                url: request.url.clone(),
                body: ResponseBody::Stream(response),
                cancel: Cancel::default(),
            })
        })
    }
}

/// Waits between requests. Tests record the waits instead.
pub type Pause = Arc<dyn Fn(Duration) -> BoxFuture<'static, ()>>;

pub fn sleep() -> Pause {
    Arc::new(|wait| Box::pin(tokio::time::sleep(wait)))
}

/// The seconds since the epoch. Tests fix it.
pub type Clock = Arc<dyn Fn() -> i64>;

/// Applies GitHub's documented responses to rate limiting, and stops on cancellation.
#[derive(Clone)]
pub struct Limited {
    pub next: Arc<dyn Transport>,
    pub pause: Pause,
    pub now: Clock,
    pub cancel: Cancel,
}

impl Limited {
    pub fn new(next: Arc<dyn Transport>, cancel: Cancel) -> Self {
        Self {
            next,
            pause: sleep(),
            now: Arc::new(|| chrono::Utc::now().timestamp()),
            cancel,
        }
    }

    /// Wait, unless the command is cancelled first.
    pub async fn wait(&self, wait: Duration) -> Result<()> {
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => Err(Error::Canceled),
            () = (self.pause)(wait) => Ok(()),
        }
    }

    pub async fn until_cancelled<T>(&self, work: impl Future<Output = Result<T>>) -> Result<T> {
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => Err(Error::Interrupted(self.cancel.reason())),
            result = work => result,
        }
    }

    async fn send(&self, request: &Request) -> Result<Response> {
        for attempt in 0.. {
            let mut response = self.until_cancelled(self.next.send(request)).await?;
            response.cancel = self.cancel.clone();
            let (response, wait) = self.retry_delay(response, attempt).await?;
            let Some(wait) = wait else {
                return Ok(response);
            };
            if attempt == MAX_LIMIT_RETRIES
                || wait > MAX_LIMIT_WAIT
                || matches!(request.body, Body::File(..))
            {
                return Ok(response);
            }
            drop(response);
            let wait = u64::try_from(wait).unwrap_or(0);
            self.wait(Duration::from_secs(wait)).await?;
        }
        unreachable!("the loop returns by the last attempt")
    }

    /// The seconds to wait before a retry, in GitHub's order: retry-after, then
    /// x-ratelimit-reset, then at least one minute with exponential backoff for a
    /// named secondary limit.
    async fn retry_delay(
        &self,
        response: Response,
        attempt: u32,
    ) -> Result<(Response, Option<i64>)> {
        if response.status != 403 && response.status != 429 {
            return Ok((response, None));
        }
        let header = |name| {
            response
                .headers
                .get(name)
                .and_then(|value: &HeaderValue| value.to_str().ok())
        };
        if let Some(seconds) = header("retry-after").and_then(|value| value.parse::<i64>().ok()) {
            return Ok((response, Some(seconds)));
        }
        if header("x-ratelimit-remaining") == Some("0") {
            let reset = reset_time(&response.headers).unwrap_or(i64::MIN);
            let wait = reset.saturating_sub((self.now)());
            return Ok((response, Some(wait)));
        }
        let (status, headers, url) = (
            response.status,
            response.headers.clone(),
            response.url.clone(),
        );
        let body = response
            .bytes()
            .await
            .map_err(|error| error.at("reading GitHub response"))?;
        let limited = String::from_utf8_lossy(&body)
            .to_lowercase()
            .contains(SECONDARY_LIMIT_TEXT);
        let response = Response {
            status,
            headers,
            url,
            body: ResponseBody::Bytes(body),
            cancel: self.cancel.clone(),
        };
        Ok((response, limited.then_some(SECONDARY_LIMIT_WAIT << attempt)))
    }
}

/// What a client adds to every request it sends, redirects included.
#[derive(Clone, Default)]
struct Defaults {
    headers: Vec<(HeaderName, HeaderValue)>,
    authorization: Option<HeaderValue>,
    api_host: Option<String>,
}

/// An HTTP client that follows redirects.
#[derive(Clone)]
pub struct Client {
    pub limited: Limited,
    defaults: Defaults,
}

impl Client {
    /// A client whose requests carry only the headers they set. Their token stays
    /// with the site they were sent to.
    pub fn plain(limited: Limited) -> Self {
        Self {
            limited,
            defaults: Defaults::default(),
        }
    }

    /// A client for GitHub's API. It sends the token to github.com, its subdomains,
    /// and the configured API host only.
    pub fn api(limited: Limited, token: &str, api_host: Option<String>) -> Result<Self> {
        let mut headers = vec![
            (
                CONTENT_TYPE,
                HeaderValue::from_static("application/json; charset=utf-8"),
            ),
            (
                HeaderName::from_static("x-github-api-version"),
                HeaderValue::from_static("2022-11-28"),
            ),
            (
                ACCEPT,
                HeaderValue::from_static(
                    "application/vnd.github.merge-info-preview+json, application/vnd.github.nebula-preview",
                ),
            ),
        ];
        if let Some(zone) = time_zone() {
            headers.push((HeaderName::from_static("time-zone"), zone));
        }
        Ok(Self {
            limited,
            defaults: Defaults {
                headers,
                authorization: Some(header_value(&format!("token {token}"))?),
                api_host,
            },
        })
    }

    fn prepare(&self, request: &mut Request) {
        let agent = HeaderValue::from_static(concat!("issue-tracker/", env!("CARGO_PKG_VERSION")));
        request.headers.entry(USER_AGENT).or_insert(agent);
        for (name, value) in &self.defaults.headers {
            request.headers.entry(name).or_insert(value.clone());
        }
        let Some(authorization) = &self.defaults.authorization else {
            return;
        };
        let host = request.url.host_str().unwrap_or_default();
        let api = self.defaults.api_host.as_deref();
        if same_site(host, "github.com") || api.is_some_and(|api| host.eq_ignore_ascii_case(api)) {
            request
                .headers
                .entry(AUTHORIZATION)
                .or_insert(authorization.clone());
        }
    }

    /// Send a request and follow its redirects.
    pub async fn send(&self, first: Request) -> Result<Response> {
        let operation = {
            let method = first.method.as_str().to_lowercase();
            method[..1].to_uppercase() + &method[1..]
        };
        let mut request = first.clone();
        let mut keep_body = true;
        let mut keep_token = true;
        for hop in 0.. {
            let mut prepared = request.clone();
            self.prepare(&mut prepared);
            let url = prepared.url.clone();
            let place = |url: &str| format!("{operation} {}", text::quote(url));
            let response = self
                .limited
                .send(&prepared)
                .await
                .map_err(|error| error.at(place(url.as_str())))?;
            let method = match response.status {
                301..=303 => {
                    keep_body = false;
                    if matches!(request.method, Method::GET | Method::HEAD) {
                        request.method.clone()
                    } else {
                        Method::GET
                    }
                }
                307 | 308 if !matches!(first.body, Body::File(..)) => request.method.clone(),
                _ => return Ok(response),
            };
            let Some(location) = response
                .headers
                .get(LOCATION)
                .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
                .filter(|location| !location.is_empty())
            else {
                return Ok(response);
            };
            let target = url.join(&location).map_err(|error| {
                Error::message(format!(
                    "failed to parse Location header {}: {error}",
                    text::quote(&location)
                ))
                .at(place(url.as_str()))
            })?;
            if hop + 1 == MAX_REDIRECTS {
                return Err(
                    Error::message(format!("stopped after {MAX_REDIRECTS} redirects"))
                        .at(place(&location)),
                );
            }
            let (from, to) = (host(&first.url), host(&target));
            keep_token &= authority(&first.url) == authority(&target) || same_site(&to, &from);
            let mut headers = first.headers.clone();
            if !keep_token {
                headers.remove(AUTHORIZATION);
            }
            if !keep_body {
                headers.remove(CONTENT_TYPE);
            }
            if url.scheme() == "http" || target.scheme() == "https" {
                headers.insert(REFERER, header_value(url.as_str())?);
            }
            request = Request {
                method,
                url: target,
                headers,
                body: if keep_body {
                    first.body.clone()
                } else {
                    Body::Empty
                },
            };
        }
        unreachable!("the loop returns by the last redirect")
    }

    /// Send a request to GitHub's API and parse its JSON, or describe its refusal.
    pub async fn json(&self, request: Request) -> Result<Option<Value>> {
        let response = self.send(request).await?;
        let status = response.status;
        if !(200..300).contains(&status) {
            return Err(Error::Http(Box::new(http_error(response).await)));
        }
        if status == 204 || status == 205 {
            return Ok(None);
        }
        let body = body(response).await?;
        parse_json(&body).map(Some)
    }
}

fn host(url: &Url) -> String {
    url.host_str().unwrap_or_default().to_owned()
}

fn authority(url: &Url) -> (String, Option<u16>) {
    (host(url), url.port())
}

/// Whether a host is a domain or one of its subdomains.
fn same_site(host: &str, domain: &str) -> bool {
    let (host, domain) = (host.to_lowercase(), domain.to_lowercase());
    host == domain
        || host
            .strip_suffix(&domain)
            .is_some_and(|rest| rest.ends_with('.'))
}

/// The local time zone's name, which GitHub uses for dates.
fn time_zone() -> Option<HeaderValue> {
    let name = match std::env::var("TZ") {
        Ok(name) => {
            let name = name.trim_start_matches(':').to_owned();
            let known = name != "Local"
                && !name.contains("..")
                && !name.starts_with('/')
                && [
                    "/usr/share/zoneinfo",
                    "/usr/share/lib/zoneinfo",
                    "/usr/lib/locale/TZ",
                    "/etc/zoneinfo",
                ]
                .iter()
                .any(|dir| std::path::Path::new(dir).join(&name).is_file());
            if known { name } else { "UTC".into() }
        }
        Err(_) => iana_time_zone::get_timezone().ok()?,
    };
    HeaderValue::from_str(&name).ok()
}

static JSON_TYPE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new("[/+]json($|;)").expect("the pattern is valid"));

async fn body(response: Response) -> Result<Vec<u8>> {
    let json = JSON_TYPE.is_match(response.content_type());
    let bytes = response.bytes().await?;
    if json {
        return sanitize::json(&bytes);
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned().into_bytes())
}

pub fn parse_json(body: &[u8]) -> Result<Value> {
    let body = sanitize::surrogates(body);
    serde_json::from_slice(&body).map_err(|error| json_error(&body, &error))
}

pub fn json_error(body: &[u8], error: &serde_json::Error) -> Error {
    if error.is_eof() {
        return Error::message("unexpected end of JSON input");
    }
    let start = String::from_utf8_lossy(body);
    match start.trim_start().chars().next() {
        Some(c) if error.is_syntax() && !"{[\"-0123456789tfn".contains(c) => Error::message(
            format!("invalid character '{c}' looking for beginning of value"),
        ),
        _ => Error::message(error.to_string()),
    }
}

/// Parse GitHub's explanation of a refusal.
pub async fn http_error(response: Response) -> HttpError {
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct Refusal {
        message: Option<String>,
        errors: Option<Vec<Value>>,
    }
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct Item {
        code: Option<String>,
        field: Option<String>,
        message: Option<String>,
        resource: Option<String>,
    }
    let mut error = HttpError {
        status: response.status,
        message: String::new(),
        headers: response.headers.clone(),
        url: response.url.clone(),
    };
    if !JSON_TYPE.is_match(response.content_type()) {
        error.message = status_line(response.status);
        return error;
    }
    let bytes = match body(response).await {
        Ok(bytes) => bytes,
        Err(reason) => {
            error.message = reason.to_string();
            return error;
        }
    };
    let Ok(refusal) = serde_json::from_slice::<Refusal>(&sanitize::surrogates(&bytes)) else {
        return error;
    };
    let mut messages: Vec<String> = refusal
        .message
        .into_iter()
        .filter(|text| !text.is_empty())
        .collect();
    for item in refusal.errors.unwrap_or_default() {
        match item {
            Value::String(text) => messages.push(text),
            Value::Object(_) => {
                let item: Item = serde_json::from_value(item).unwrap_or_default();
                let code = item.code.unwrap_or_default();
                let mut text = item.message.unwrap_or_default();
                if !code.is_empty() && code != "custom" {
                    text = format!(
                        "{}.{} {}",
                        item.resource.unwrap_or_default(),
                        item.field.unwrap_or_default(),
                        explain(&code)
                    );
                }
                if !text.is_empty() {
                    messages.push(text);
                }
            }
            _ => {}
        }
    }
    error.message = messages.join("\n");
    error
}

fn status_line(status: u16) -> String {
    let reason = reqwest::StatusCode::from_u16(status)
        .ok()
        .and_then(|status| status.canonical_reason())
        .unwrap_or_default();
    format!("{status} {reason}")
}

fn explain(code: &str) -> &str {
    match code {
        "missing" | "missing_field" => "is missing",
        "invalid" | "unprocessable" => "is invalid",
        "already_exists" => "already exists",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::fake::{GitHub, Route, Waits, limited, route};

    const NOW: i64 = 1_000_000;

    fn post(body: Body) -> Request {
        Request::new(
            Method::POST,
            "https://api.github.com/repos/o/r/git/refs",
            body,
        )
        .unwrap()
    }

    async fn send(routes: Vec<Route>, body: Body) -> (u16, Vec<u64>, usize) {
        let (github, waits) = (GitHub::new(routes), Waits::default());
        let response = limited(&github, &waits, NOW)
            .send(&post(body))
            .await
            .unwrap();
        let waits = waits
            .lock()
            .unwrap()
            .iter()
            .map(Duration::as_secs)
            .collect();
        (response.status, waits, github.count())
    }

    #[tokio::test]
    async fn limits_are_waited_out_as_github_asks() {
        let text = || Body::Text("{}".into());
        let refused = |status| route("refs", "{}").status(status);
        let done = || route("refs", "{}");
        let reset = |seconds: i64| {
            refused(403)
                .header("x-ratelimit-remaining", "0")
                .header("x-ratelimit-reset", (NOW + seconds).to_string())
        };
        let secondary = || {
            route(
                "refs",
                r#"{"message":"You have exceeded a Secondary Rate Limit"}"#,
            )
            .status(403)
        };
        let cases = [
            (
                vec![refused(429).header("retry-after", "7").once(), done()],
                (200, vec![7], 2),
            ),
            (vec![reset(30).once(), done()], (200, vec![30], 2)),
            (vec![reset(-30).once(), done()], (200, vec![0], 2)),
            (vec![reset(3600)], (403, vec![], 1)),
            (
                vec![refused(429).header("retry-after", "121")],
                (429, vec![], 1),
            ),
            (vec![secondary()], (403, vec![60, 120], 3)),
            (vec![refused(403)], (403, vec![], 1)),
            (vec![done()], (200, vec![], 1)),
        ];
        for (routes, want) in cases {
            assert_eq!(send(routes, text()).await, want);
        }
    }

    #[tokio::test]
    async fn a_file_is_sent_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x");
        std::fs::write(&path, "x").unwrap();
        let refused = route("refs", "{}").status(429).header("retry-after", "1");
        let sent = send(vec![refused], Body::File(path, 1)).await;
        assert_eq!(sent, (429, vec![], 1));
    }

    #[tokio::test]
    async fn a_refusal_that_is_no_limit_keeps_its_body() {
        let github = GitHub::new([route("refs", "denied").status(403)]);
        let limited = limited(&github, &Waits::default(), NOW);
        let response = limited.send(&post(Body::Empty)).await.unwrap();
        assert_eq!(response.bytes().await.unwrap(), b"denied");
    }

    #[tokio::test]
    async fn cancelling_stops_waits_and_requests() {
        let github = GitHub::new([route("refs", "{}")]);
        let limited = limited(&github, &Waits::default(), NOW);
        limited.wait(Duration::from_nanos(1)).await.unwrap();
        limited.cancel.cancel("stop asked for");
        let waited = limited.wait(Duration::from_secs(3600)).await;
        assert!(matches!(waited, Err(Error::Canceled)));
        let client = Client::plain(limited);
        let error = client.send(post(Body::Empty)).await.err().unwrap();
        assert_eq!(
            error.to_string(),
            "Post \"https://api.github.com/repos/o/r/git/refs\": stop asked for"
        );
        assert_eq!(github.count(), 0);
    }

    #[test]
    fn sites_hold_their_subdomains() {
        for (host, domain, same) in [
            ("github.com", "github.com", true),
            ("API.github.com", "github.com", true),
            ("notgithub.com", "github.com", false),
            ("github.com.example.com", "github.com", false),
        ] {
            assert_eq!(same_site(host, domain), same, "{host}");
        }
    }

    #[test]
    fn unreadable_json_is_named() {
        let error = |body: &str| parse_json(body.as_bytes()).unwrap_err().to_string();
        assert_eq!(error(""), "unexpected end of JSON input");
        assert_eq!(error("{\"a\":"), "unexpected end of JSON input");
        assert_eq!(
            error("<html>"),
            "invalid character \x27<\x27 looking for beginning of value"
        );
        assert!(error("{]").contains("line 1"));
        assert_eq!(status_line(502), "502 Bad Gateway");
    }
}
