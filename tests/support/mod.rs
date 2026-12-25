//! A local GitHub for the built binary: an HTTPS proxy that answers every host from
//! routes and records the requests, and a scratch machine to run the binary on.

#![allow(dead_code)]

use serde_json::{Map, Value, json};
use std::{
    collections::BTreeMap,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{self, pki_types::PrivateKeyDer},
};

/// Answers requests whose description contains `match`. The description is the query
/// for GraphQL requests, and "METHOD host/path" for everything else.
#[derive(Clone, Debug)]
pub struct Route {
    pub matches: String,
    pub status: u16,
    pub body: String,
    pub headers: Vec<(String, String)>,
    /// How often the route answers; zero means without limit.
    pub times: u32,
}

impl Route {
    pub fn new(matches: &str, status: u16, body: &str) -> Self {
        Self {
            matches: matches.into(),
            status,
            body: body.into(),
            headers: Vec::new(),
            times: 0,
        }
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn once(mut self) -> Self {
        self.times = 1;
        self
    }
}

#[derive(Default)]
struct State {
    routes: Vec<(Route, bool)>,
    requests: Vec<Value>,
    proxied: Vec<String>,
}

/// A running local GitHub.
pub struct GitHub {
    pub port: u16,
    state: Arc<Mutex<State>>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for GitHub {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// The certificate authority and the server's identity, made once per test run.
struct Identity {
    acceptor: TlsAcceptor,
    ca: String,
    /// The gh every machine has. It logs how it was run and then does what the machine
    /// says. Writing it once, before anything runs, keeps a program from being started
    /// while it is still open for writing.
    gh: PathBuf,
}

fn identity() -> &'static Identity {
    static IDENTITY: OnceLock<Identity> = OnceLock::new();
    IDENTITY.get_or_init(|| {
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        params.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign];
        let ca_key = rcgen::KeyPair::generate().unwrap();
        let ca = params.self_signed(&ca_key).unwrap();
        let issuer = rcgen::Issuer::new(params, ca_key);
        let hosts = [
            "api.github.com",
            "github.com",
            "uploads.github.com",
            "storage.example.com",
            "api.example.com",
            "api.invalid",
            "other.github.com",
        ];
        let key = rcgen::KeyPair::generate().unwrap();
        let leaf = rcgen::CertificateParams::new(hosts.map(String::from).to_vec())
            .unwrap()
            .signed_by(&key, &issuer)
            .unwrap();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![leaf.der().clone()],
                PrivateKeyDer::try_from(key.serialize_der()).unwrap(),
            )
            .unwrap();
        let gh = Path::new(env!("CARGO_TARGET_TMPDIR")).join("gh");
        let written = gh.with_extension(std::process::id().to_string());
        write(
            &written,
            r#"#!/bin/sh
root="$HOME/.."
[ "$GH_TOKEN" ] && echo "token $GH_TOKEN" >> "$root/gh.log"
echo "args $*" >> "$root/gh.log"
case "$*" in
*--body-file*) sed "s/^/in /" >> "$root/gh.log"; echo >> "$root/gh.log" ;;
esac
. "$root/gh.sh"
"#,
        );
        std::fs::set_permissions(&written, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::rename(&written, &gh).unwrap();
        Identity {
            gh,
            acceptor: TlsAcceptor::from(Arc::new(config)),
            ca: ca.pem(),
        }
    })
}

impl GitHub {
    pub async fn start(routes: Vec<Route>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(State {
            routes: routes.into_iter().map(|route| (route, true)).collect(),
            ..State::default()
        }));
        let shared = state.clone();
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let state = shared.clone();
                tokio::spawn(async move {
                    // A client that goes away ends its connection.
                    let _ = connect(stream, state).await;
                });
            }
        });
        Self {
            port,
            state,
            server,
        }
    }

    /// How clients asked to be connected, and to where.
    pub fn proxied(&self) -> Vec<String> {
        self.state.lock().unwrap().proxied.clone()
    }

    pub fn requests(&self) -> Vec<Value> {
        self.state.lock().unwrap().requests.clone()
    }
}

/// Answer as an HTTP proxy or a SOCKS one, whichever the client speaks.
async fn connect(stream: TcpStream, state: Arc<Mutex<State>>) -> std::io::Result<()> {
    let mut stream = BufReader::new(stream);
    let socks = stream.fill_buf().await?.first() == Some(&5);
    let (proxy, host, reply) = if socks {
        socks_request(&mut stream).await?
    } else {
        connect_request(&mut stream).await?
    };
    state.lock().unwrap().proxied.push(proxy);
    stream.write_all(&reply).await?;
    let tls = identity().acceptor.accept(stream.into_inner()).await?;
    serve(BufReader::new(tls), &host, &state).await
}

async fn connect_request(
    stream: &mut BufReader<TcpStream>,
) -> std::io::Result<(String, String, Vec<u8>)> {
    let mut first = String::new();
    stream.read_line(&mut first).await?;
    let target = first.split(' ').nth(1).unwrap_or_default().to_owned();
    let mut proxy = format!("http {target}");
    loop {
        let mut line = String::new();
        stream.read_line(&mut line).await?;
        if line.to_lowercase().starts_with("proxy-authorization:") {
            proxy.push_str(line[20..].trim_end());
        }
        if line.trim().is_empty() {
            break;
        }
    }
    let host = target.split(':').next().unwrap_or_default().to_owned();
    let reply = b"HTTP/1.1 200 Connection established\r\n\r\n".to_vec();
    Ok((proxy, host, reply))
}

async fn socks_request(
    stream: &mut BufReader<TcpStream>,
) -> std::io::Result<(String, String, Vec<u8>)> {
    async fn counted(stream: &mut BufReader<TcpStream>) -> std::io::Result<Vec<u8>> {
        let size = stream.read_u8().await?;
        let mut bytes = vec![0; size.into()];
        stream.read_exact(&mut bytes).await?;
        Ok(bytes)
    }
    let mut proxy = "socks5".to_owned();
    stream.read_u8().await?;
    let password = counted(stream).await?.contains(&2);
    stream.write_all(&[5, if password { 2 } else { 0 }]).await?;
    stream.flush().await?;
    if password {
        stream.read_u8().await?;
        for _ in 0..2 {
            let part = counted(stream).await?;
            proxy.push_str(&format!(" {}", String::from_utf8_lossy(&part)));
        }
        stream.write_all(&[1, 0]).await?;
        stream.flush().await?;
    }
    let mut head = [0; 4];
    stream.read_exact(&mut head).await?;
    // Only names are expected, which the proxy resolves.
    assert_eq!(head[3], 3, "the client resolved the name itself");
    let host = String::from_utf8_lossy(&counted(stream).await?).into_owned();
    let port = stream.read_u16().await?;
    proxy.push_str(&format!(" {host}:{port}"));
    Ok((proxy, host, vec![5, 0, 0, 1, 0, 0, 0, 0, 0, 0]))
}

async fn serve(
    mut stream: BufReader<impl AsyncRead + AsyncWrite + Unpin>,
    host: &str,
    state: &Mutex<State>,
) -> std::io::Result<()> {
    loop {
        let mut line = String::new();
        if stream.read_line(&mut line).await? == 0 {
            return Ok(());
        }
        let mut parts = line.split(' ');
        let method = parts.next().unwrap_or_default().to_owned();
        let target = parts.next().unwrap_or_default().to_owned();
        let mut headers = BTreeMap::new();
        loop {
            let mut line = String::new();
            stream.read_line(&mut line).await?;
            let Some((name, value)) = line.trim_end().split_once(':') else {
                break;
            };
            headers.insert(name.to_lowercase(), value.trim().to_owned());
        }
        let body = read_body(&mut stream, &headers).await?;
        let response = answer(host, &method, &target, &headers, &body, state);
        stream.write_all(&response).await?;
        stream.flush().await?;
    }
}

async fn read_body(
    stream: &mut BufReader<impl AsyncRead + AsyncWrite + Unpin>,
    headers: &BTreeMap<String, String>,
) -> std::io::Result<Vec<u8>> {
    let mut body = Vec::new();
    if let Some(length) = headers.get("content-length") {
        body.resize(length.parse().unwrap(), 0);
        stream.read_exact(&mut body).await?;
    } else if headers.contains_key("transfer-encoding") {
        loop {
            let mut line = String::new();
            stream.read_line(&mut line).await?;
            let size = usize::from_str_radix(line.trim(), 16).unwrap();
            let start = body.len();
            body.resize(start + size, 0);
            stream.read_exact(&mut body[start..]).await?;
            stream.read_line(&mut line).await?;
            if size == 0 {
                break;
            }
        }
    }
    Ok(body)
}

const RECORDED: [&str; 6] = [
    "accept",
    "authorization",
    "content-type",
    "referer",
    "time-zone",
    "x-github-api-version",
];

fn answer(
    host: &str,
    method: &str,
    target: &str,
    headers: &BTreeMap<String, String>,
    body: &[u8],
    state: &Mutex<State>,
) -> Vec<u8> {
    let text = String::from_utf8_lossy(body).into_owned();
    let mut request = Map::new();
    let path = target.split('?').next().unwrap_or_default();
    let path = percent_encoding::percent_decode_str(path).decode_utf8_lossy();
    let mut description = format!("{method} {host}{path}");
    request.insert("request".into(), format!("{method} {host}{target}").into());
    let sent: Map<_, _> = RECORDED
        .iter()
        .filter_map(|name| Some((*name, headers.get(*name)?.as_str())))
        // Asking for anything says no more than not asking.
        .filter(|sent| *sent != ("accept", "*/*"))
        .map(|(name, value)| (name.to_owned(), value.into()))
        .collect();
    request.insert("headers".into(), sent.into());
    let graph_ql = path.ends_with("/graphql");
    match serde_json::from_str::<Value>(&text) {
        Ok(mut value) if graph_ql && value["query"].is_string() => {
            description = value["query"].as_str().unwrap_or_default().to_owned();
            request.insert("query".into(), value["query"].take());
            request.insert("variables".into(), value["variables"].take());
        }
        _ if text.is_empty() => {}
        _ => {
            request.insert("body".into(), text.into());
        }
    }
    let mut state = state.lock().unwrap();
    state.requests.push(Value::Object(request));
    let route = state
        .routes
        .iter_mut()
        .find(|(route, live)| *live && description.contains(&route.matches));
    let route = match route {
        Some((route, live)) => {
            let answered = route.clone();
            if route.times > 0 {
                route.times -= 1;
                *live = route.times > 0;
            }
            answered
        }
        None => {
            let shown = description.replace('"', "'");
            Route::new("", 418, &format!(r#"{{"message":"no route for {shown}"}}"#))
        }
    };
    let reason = reqwest::StatusCode::from_u16(route.status)
        .unwrap()
        .canonical_reason()
        .unwrap_or("Answer");
    let mut response = format!("HTTP/1.1 {} {reason}\r\n", route.status);
    let mut names = Vec::new();
    for (name, value) in &route.headers {
        names.push(name.to_lowercase());
        response.push_str(&format!("{name}: {value}\r\n"));
    }
    if !names.contains(&"content-type".to_owned()) {
        response.push_str("Content-Type: application/json\r\n");
    }
    let body = if route.status == 204 {
        ""
    } else {
        // A route that promises more than its body never finishes its answer.
        if !names.contains(&"content-length".to_owned()) {
            response.push_str(&format!("Content-Length: {}\r\n", route.body.len()));
        }
        &route.body
    };
    format!("{response}\r\n{body}").into_bytes()
}

/// What a scratch machine holds before the binary runs.
#[derive(Clone, Debug, Default)]
pub struct Setup {
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub stdin: String,
    /// Files in the working directory.
    pub files: BTreeMap<String, String>,
    /// The metadata cache of `token` and the tracker.
    pub cache: Option<String>,
    pub token: String,
    pub repo: String,
    pub config: Option<String>,
    /// The GitHub CLI's hosts file.
    pub hosts: Option<String>,
    /// The checkout the working directory is: its remote, and the directory inside it.
    pub git: Option<(Option<String>, String)>,
    /// More Git settings of that checkout, as "key value".
    pub git_config: Vec<String>,
    /// The body of the gh on PATH, which first logs its arguments, input, and token.
    pub gh: Option<String>,
}

/// What a run did.
#[derive(Clone, Debug, Default)]
pub struct Outcome {
    pub status: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub requests: Vec<Value>,
    pub cache: Option<String>,
    /// Files the run wrote below the working directory's `out`, with their modes.
    pub files: BTreeMap<String, String>,
    pub gh: String,
}

impl Outcome {
    pub fn to_json(&self) -> Value {
        json!({
            "status": self.status,
            "stdout": self.stdout,
            "stderr": self.stderr,
            "requests": self.requests,
            "cache": self.cache,
            "files": self.files,
            "gh": self.gh,
        })
    }
}

fn cache_name(repo: &str, token: &str) -> String {
    use sha2::{Digest, Sha256};
    let key = format!("github.com\0{}\0{token}", repo.to_lowercase());
    let digest: String = Sha256::digest(key.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("metadata-{digest}.json")
}

fn git(dir: &Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A machine with nothing on it but what a test puts there.
pub struct Machine {
    _dir: tempfile::TempDir,
    pub root: PathBuf,
    pub work: PathBuf,
}

impl Machine {
    pub fn new(setup: &Setup) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mut work = root.join("work");
        std::fs::create_dir_all(&work).unwrap();
        for part in ["home", "cache", "config", "bin"] {
            std::fs::create_dir_all(root.join(part)).unwrap();
        }
        write(&root.join("ca.pem"), &identity().ca);
        if let Some((origin, prefix)) = &setup.git {
            git(&work, &["init", "-q", "-b", "main"]);
            if let Some(origin) = origin {
                git(&work, &["remote", "add", "origin", origin]);
            }
            for setting in &setup.git_config {
                let (key, value) = setting.split_once(' ').unwrap();
                git(&work, &["config", "--add", key, value]);
            }
            write(&work.join(".gitignore"), ".tmp/\n");
            work = work.join(prefix);
            std::fs::create_dir_all(&work).unwrap();
        }
        for (name, text) in &setup.files {
            write(&work.join(name), text);
        }
        if let Some(cache) = &setup.cache {
            let name = cache_name(&setup.repo, &setup.token);
            write(&root.join("cache/issue-tracker").join(name), cache);
        }
        if let Some(config) = &setup.config {
            write(&root.join("config/issue-tracker/config.toml"), config);
        }
        if let Some(hosts) = &setup.hosts {
            write(&root.join("config/gh/hosts.yml"), hosts);
        }
        write(&root.join("gh.sh"), setup.gh.as_deref().unwrap_or("exit 1"));
        std::os::unix::fs::symlink(&identity().gh, root.join("bin/gh")).unwrap();
        Self {
            _dir: dir,
            root,
            work,
        }
    }

    pub fn command(&self, binary: &Path, setup: &Setup, port: u16) -> tokio::process::Command {
        let at = |name: &str| self.root.join(name).display().to_string();
        let mut command = tokio::process::Command::new(binary);
        command
            .args(&setup.args)
            .current_dir(&self.work)
            .env_clear()
            .env("PATH", format!("{}:/usr/bin:/bin", at("bin")))
            .env("HOME", at("home"))
            .env("XDG_CACHE_HOME", at("cache"))
            .env("XDG_CONFIG_HOME", at("config"))
            .env("GIT_CEILING_DIRECTORIES", &self.root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("TZ", "UTC")
            .env("LC_ALL", "C")
            .env("SSL_CERT_FILE", at("ca.pem"))
            .env("SSL_CERT_DIR", at("none"))
            .env("HTTPS_PROXY", format!("http://127.0.0.1:{port}"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Ok(profile) = std::env::var("LLVM_PROFILE_FILE") {
            command.env("LLVM_PROFILE_FILE", profile);
        }
        if !setup.token.is_empty() {
            command.env("GH_TOKEN", &setup.token);
        }
        if !setup.repo.is_empty() {
            command.env("ISSUE_TRACKER_REPO", &setup.repo);
        }
        command.envs(&setup.env);
        command
    }

    /// Run a binary to its end and collect what it did.
    pub async fn run(&self, binary: &Path, setup: &Setup, github: &GitHub) -> Option<Outcome> {
        let mut child = self.command(binary, setup, github.port).spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let text = setup.stdin.clone();
        tokio::spawn(async move {
            // The command may not read its input.
            let _ = stdin.write_all(text.as_bytes()).await;
        });
        let output = tokio::time::timeout(Duration::from_secs(20), child.wait_with_output())
            .await
            .ok()?
            .unwrap();
        let root = self.root.display().to_string();
        let plain = |text: &str| text.replace(&root, "{DIR}");
        let name = cache_name(&setup.repo, &setup.token);
        let cache = std::fs::read_to_string(self.root.join("cache/issue-tracker").join(name));
        let mut files = BTreeMap::new();
        if let Ok(entries) = std::fs::read_dir(self.work.join("out")) {
            for entry in entries {
                let entry = entry.unwrap();
                let text = std::fs::read(entry.path()).unwrap_or_default();
                let text = String::from_utf8_lossy(&text).into_owned();
                let name = entry.file_name().to_string_lossy().into_owned();
                files.insert(name, format!("{} {text}", mode(&entry.path())));
            }
        }
        Some(Outcome {
            status: output.status.code(),
            stdout: plain(&String::from_utf8_lossy(&output.stdout)),
            stderr: plain(&String::from_utf8_lossy(&output.stderr)),
            requests: github.requests(),
            cache: cache.ok(),
            files,
            gh: plain(&std::fs::read_to_string(self.root.join("gh.log")).unwrap_or_default()),
        })
    }
}

fn mode(path: &Path) -> String {
    let mode = std::fs::metadata(path).unwrap().permissions().mode();
    format!("{:o}", mode & 0o777)
}

/// Write a program from another process, so that no thread starts it while it is still
/// open for writing.
pub fn script(path: &Path, text: &str) {
    let status = std::process::Command::new("sh")
        .args(["-c", r#"printf %s "$2" > "$1" && chmod 755 "$1""#, "sh"])
        .arg(path)
        .arg(text)
        .status()
        .unwrap();
    assert!(status.success());
}

/// The binary under test.
pub fn binary() -> PathBuf {
    std::env::var_os("PARITY_BIN")
        .map_or_else(|| env!("CARGO_BIN_EXE_issue-tracker").into(), PathBuf::from)
}
