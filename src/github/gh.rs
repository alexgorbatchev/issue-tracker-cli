//! The GitHub CLI's login: its settings, its tokens, and the binary itself.

use crate::{
    error::{Error, Result},
    text,
};
use std::{
    collections::BTreeSet,
    env,
    ffi::OsString,
    path::PathBuf,
    process::{Command, Stdio},
};
use yaml_rust2::{Yaml, YamlLoader};

pub const HOST: &str = "github.com";
const LOCALHOST: &str = "github.localhost";
const TENANCY: &str = "ghe.com";

pub(crate) fn variable(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}

/// The GitHub CLI's hosts file, empty when there is none. `None` when it or the CLI's
/// settings file cannot be read.
pub struct Config {
    hosts: Vec<(String, Yaml)>,
}

impl Config {
    pub fn read() -> Option<Self> {
        let dir = config_dir()?;
        mapping(&dir.join("config.yml"))?;
        Some(Self {
            hosts: mapping(&dir.join("hosts.yml"))?,
        })
    }

    pub fn host_names(&self) -> impl Iterator<Item = &str> {
        self.hosts.iter().map(|(name, _)| name.as_str())
    }

    pub fn get(&self, host: &str, key: &str) -> Option<String> {
        let (_, entry) = self.hosts.iter().find(|(name, _)| name == host)?;
        scalar(&entry[key]).filter(|value| !value.is_empty())
    }
}

/// The entries of a YAML file's top-level mapping. `None` when it is not one.
fn mapping(path: &std::path::Path) -> Option<Vec<(String, Yaml)>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(Vec::new()),
        Err(_) => return None,
    };
    let documents = YamlLoader::load_from_str(&text).ok()?;
    match documents.into_iter().next() {
        None | Some(Yaml::Null | Yaml::BadValue) => Some(Vec::new()),
        Some(Yaml::Hash(entries)) => Some(
            entries
                .into_iter()
                .filter_map(|(key, value)| Some((scalar(&key)?, value)))
                .collect(),
        ),
        Some(_) => None,
    }
}

fn scalar(value: &Yaml) -> Option<String> {
    match value {
        Yaml::String(text) | Yaml::Real(text) => Some(text.clone()),
        Yaml::Integer(number) => Some(number.to_string()),
        Yaml::Boolean(value) => Some(value.to_string()),
        _ => None,
    }
}

fn config_dir() -> Option<PathBuf> {
    if let Some(dir) = variable("GH_CONFIG_DIR") {
        return Some(dir.into());
    }
    if let Some(dir) = variable("XDG_CONFIG_HOME") {
        return Some(PathBuf::from(dir).join("gh"));
    }
    if cfg!(windows)
        && let Some(dir) = variable("AppData")
    {
        return Some(PathBuf::from(dir).join("GitHub CLI"));
    }
    Some(
        crate::config::home()
            .unwrap_or_default()
            .join(".config")
            .join("gh"),
    )
}

/// The names GitHub's hosts go by: subdomains of github.com are github.com.
pub fn normalize(host: &str) -> String {
    let host = host.to_lowercase();
    for site in [HOST, LOCALHOST] {
        if host.ends_with(&format!(".{site}")) {
            return site.to_owned();
        }
    }
    if let Some(tenant) = host.strip_suffix(&format!(".{TENANCY}")) {
        let tenant = tenant.rsplit('.').next().unwrap_or(tenant);
        return format!("{tenant}.{TENANCY}");
    }
    host
}

/// The token of GitHub's own host, from the environment or the hosts file.
fn plain_token(config: Option<&Config>) -> Option<String> {
    variable("GH_TOKEN")
        .or_else(|| variable("GITHUB_TOKEN"))
        .or_else(|| config?.get(HOST, "oauth_token"))
}

/// The token of the default login, which gh may keep in the system's keyring.
pub fn default_token() -> Option<String> {
    if let Some(token) = plain_token(Config::read().as_ref()) {
        return Some(token);
    }
    let output = Command::new(path().ok()?)
        .args(["auth", "token", "--secure-storage", "--hostname", HOST])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let token = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!token.is_empty()).then_some(token)
}

/// Read a login's token from gh, which names one with --user and then ignores
/// `GH_TOKEN`.
pub fn account_token(account: &str) -> Result<String> {
    let path = path().map_err(|error| {
        error.at(format!(
            "using GitHub account {account} needs the gh binary"
        ))
    })?;
    let output = Command::new(&path)
        .args(["auth", "token", "--hostname", HOST, "--user", account])
        .stdin(Stdio::null())
        .output();
    let cause = match output {
        Err(error) => start_error(&path, &error),
        Ok(output) if !output.status.success() => {
            let detail = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            let status = text::exit_reason(output.status);
            if detail.is_empty() {
                status
            } else {
                format!("{status}: {detail}")
            }
        }
        Ok(output) => {
            let token = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            if !token.is_empty() {
                return Ok(token);
            }
            // An empty token would fall back to the active login, which is the
            // account this setting exists to avoid.
            "gh printed no token".to_owned()
        }
    };
    Err(Error::message(format!(
        "reading the token of GitHub account {account}: {cause}: log in with gh auth login --hostname {HOST}"
    )))
}

/// Why a program did not start.
pub fn start_error(path: &std::path::Path, error: &std::io::Error) -> String {
    format!("fork/exec {}: {}", path.display(), text::os_reason(error))
}

/// The gh binary.
pub fn path() -> Result<PathBuf> {
    match variable("GH_PATH") {
        Some(path) => Ok(path.into()),
        None => look_up("gh"),
    }
}

/// Find a program on PATH.
pub fn look_up(name: &str) -> Result<PathBuf> {
    let paths = env::var_os("PATH").unwrap_or_else(OsString::new);
    which::which_in_global(name, Some(paths))
        .ok()
        .and_then(|mut found| found.find(|path| path.is_absolute()))
        .ok_or_else(|| {
            let variable = if cfg!(windows) { "%PATH%" } else { "$PATH" };
            Error::message(format!(
                "exec: {}: executable file not found in {variable}",
                text::quote(name)
            ))
        })
}

/// The hosts the GitHub CLI is logged in to.
pub fn known_hosts() -> BTreeSet<String> {
    let config = Config::read();
    let mut hosts: BTreeSet<String> = variable("GH_HOST").into_iter().collect();
    if plain_token(config.as_ref()).is_some() {
        hosts.insert(HOST.into());
    }
    if let Some(config) = &config {
        hosts.extend(config.host_names().map(str::to_owned));
    }
    hosts
}

/// The host of a repository named without one.
pub fn default_host() -> String {
    if let Some(host) = variable("GH_HOST") {
        return host;
    }
    let config = Config::read();
    let mut names = config.iter().flat_map(Config::host_names);
    match (names.next(), names.next()) {
        (Some(only), None) => only.to_owned(),
        _ => HOST.to_owned(),
    }
}

/// The host API requests go to instead of GitHub's own, when gh has one configured.
pub fn api_host() -> Result<Option<String>> {
    let Some(host) = Config::read().and_then(|config| config.get(HOST, "api_host")) else {
        return Ok(None);
    };
    let bare = !host.contains(':')
        && host.trim() == host
        && url::Url::parse(&format!("http://{host}"))
            .is_ok_and(|url| url.host_str() == Some(host.as_str()) && url.path() == "/")
        && !host.contains(['/', '?', '#', '@']);
    if bare {
        return Ok(Some(host));
    }
    Err(Error::message(format!(
        "creating GitHub client: invalid api_host for {HOST}: {} must be a hostname without a scheme or port, for example \"api.example.com\"",
        text::quote(&host)
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_normalize_to_the_site_they_belong_to() {
        for (host, want) in [
            ("GitHub.com", "github.com"),
            ("api.github.com", "github.com"),
            ("api.github.localhost", "github.localhost"),
            ("api.acme.ghe.com", "acme.ghe.com"),
            ("git.example.com", "git.example.com"),
        ] {
            assert_eq!(normalize(host), want);
        }
    }
}
