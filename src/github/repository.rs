//! The GitHub repository of the working directory, found the way the GitHub CLI does.

use crate::{
    error::{Error, Result},
    github::gh::{self, variable},
    process, text,
};
use regex::Regex;
use std::{
    collections::HashMap,
    process::{Output, Stdio},
    sync::LazyLock,
};

/// A repository on any host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repository {
    pub host: String,
    pub owner: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RemoteUrl {
    scheme: String,
    host: String,
    path: String,
}

impl RemoteUrl {
    /// Read a remote's URL, including the host:path form of SSH.
    fn parse(raw: &str) -> Option<Self> {
        let known = [
            "ssh:",
            "git+ssh:",
            "git:",
            "http:",
            "git+https:",
            "https:",
            "ftp:",
            "ftps:",
            "file:",
        ];
        let scp = !known.iter().any(|scheme| raw.starts_with(scheme))
            && raw.contains(':')
            && !raw.contains('\\');
        let raw = if scp {
            format!("ssh://{}", raw.replacen(':', "/", 1))
        } else {
            raw.to_owned()
        };
        if raw.chars().any(|c| c.is_ascii_control()) {
            return None;
        }
        let Some((scheme, rest)) = raw.split_once(':') else {
            return Some(Self {
                scheme: String::new(),
                host: String::new(),
                path: raw,
            });
        };
        let rest = rest.split(['?', '#']).next().unwrap_or(rest);
        let (authority, path) = match rest.strip_prefix("//") {
            Some(rest) => rest
                .find('/')
                .map_or((rest, ""), |slash| rest.split_at(slash)),
            None => ("", rest),
        };
        let path = text::path_unescape(path).ok()?;
        let host = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        if host.contains(' ') {
            return None;
        }
        let (host, port) = host.split_once(':').unwrap_or((host, ""));
        if !port.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let scheme = match scheme.to_lowercase().as_str() {
            "git+ssh" => "ssh".to_owned(),
            "git+https" => "https".to_owned(),
            other => other.to_owned(),
        };
        let path = if scheme == "ssh" && path.starts_with("//") {
            path[1..].to_owned()
        } else {
            path
        };
        Some(Self {
            scheme,
            host: host.to_owned(),
            path,
        })
    }

    fn repository(&self) -> Result<Repository> {
        if self.host.is_empty() {
            return Err("no hostname detected".into());
        }
        let parts: Vec<_> = self.path.trim_matches('/').splitn(3, '/').collect();
        let [owner, name] = parts[..] else {
            return Err(format!("invalid path: {}", self.path).into());
        };
        Ok(Repository {
            host: self.host.trim_start_matches("www.").to_lowercase(),
            owner: owner.to_owned(),
            name: name.strip_suffix(".git").unwrap_or(name).to_owned(),
        })
    }
}

#[derive(Debug, Default)]
struct Remote {
    name: String,
    fetch: Option<RemoteUrl>,
    push: Option<RemoteUrl>,
    resolved: String,
}

impl Remote {
    /// The remote's repository from its fetch URL, or else its push URL.
    fn repository(&self) -> Option<Repository> {
        [&self.fetch, &self.push]
            .into_iter()
            .flatten()
            .find_map(|url| url.repository().ok())
    }

    fn score(&self) -> u8 {
        match self.name.to_lowercase().as_str() {
            "upstream" => 3,
            "github" => 2,
            "origin" => 1,
            _ => 0,
        }
    }
}

fn git(args: &[&str]) -> Result<Output> {
    let path = gh::look_up("git")
        .map_err(|error| error.wrap("could not find git executable in PATH. error: ", ""))?;
    let output = process::command(&path)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| {
            Error::message(format!(
                "failed to run git: . error: {}",
                gh::start_error(&path, &error)
            ))
        })?;
    if output.status.success() {
        return Ok(output);
    }
    Err(Error::message(format!(
        "failed to run git: {}. error: {}",
        String::from_utf8_lossy(&output.stderr),
        text::exit_reason(output.status)
    )))
}

fn remotes() -> Result<Vec<Remote>> {
    static LINE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(.+)[\t\n\f\r ]+(.+)[\t\n\f\r ]+\((push|fetch)\)")
            .expect("the pattern is valid")
    });
    let output = git(&["remote", "-v"])?;
    let mut remotes: Vec<Remote> = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let Some(found) = LINE.captures(line) else {
            continue;
        };
        let (name, kind) = (found[1].trim(), &found[3]);
        let Some(url) = RemoteUrl::parse(found[2].trim()) else {
            continue;
        };
        if remotes.last().is_none_or(|remote| remote.name != name) {
            remotes.push(Remote {
                name: name.to_owned(),
                ..Remote::default()
            });
        }
        let Some(remote) = remotes.last_mut() else {
            continue;
        };
        if kind == "fetch" {
            remote.fetch = Some(url);
        } else {
            remote.push = Some(url);
        }
    }
    if let Ok(output) = git(&["config", "--get-regexp", r"^remote\..*\.gh-resolved$"]) {
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let Some((key, value)) = line.split_once(' ') else {
                continue;
            };
            let name = key.split('.').nth(1).unwrap_or_default();
            if let Some(remote) = remotes.iter_mut().find(|remote| remote.name == name) {
                value.clone_into(&mut remote.resolved);
            }
        }
    }
    remotes.sort_by_key(|remote| std::cmp::Reverse(remote.score()));
    Ok(remotes)
}

/// Resolves SSH host aliases, asking ssh once for each.
#[derive(Default)]
struct Aliases(HashMap<String, Option<String>>);

impl Aliases {
    fn translate(&mut self, url: &mut Option<RemoteUrl>) {
        let Some(url) = url.as_mut().filter(|url| url.scheme == "ssh") else {
            return;
        };
        let resolved = self
            .0
            .entry(url.host.to_lowercase())
            .or_insert_with(|| resolve(&url.host));
        if let Some(host) = resolved {
            url.host = if host.eq_ignore_ascii_case("ssh.github.com") {
                gh::HOST.to_owned()
            } else {
                host.clone()
            };
        }
    }
}

fn resolve(host: &str) -> Option<String> {
    let output = process::command(gh::look_up("ssh").ok()?)
        .args(["-G", host])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return Some(host.to_owned());
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let resolved = text
        .lines()
        .filter_map(|line| line.strip_prefix("hostname "))
        .next_back();
    Some(resolved.unwrap_or(host).to_owned())
}

fn parse(value: &str, host: impl FnOnce() -> String) -> Result<Repository> {
    let url = value.starts_with("git@")
        || ["ssh:", "git+ssh:", "git:", "http:", "git+https:", "https:"]
            .iter()
            .any(|scheme| value.starts_with(scheme));
    if url {
        return RemoteUrl::parse(value)
            .ok_or_else(|| Error::message(format!("parse {}: invalid URL", text::quote(value))))?
            .repository();
    }
    let parts: Vec<_> = value.splitn(4, '/').collect();
    let repository = |host: String, owner: &str, name: &str| Repository {
        host,
        owner: owner.to_owned(),
        name: name.to_owned(),
    };
    match parts[..] {
        _ if parts.iter().any(|part| part.is_empty()) => {}
        [owner, name] => return Ok(repository(host(), owner, name)),
        [named, owner, name] => return Ok(repository(named.to_owned(), owner, name)),
        _ => {}
    }
    Err(Error::message(format!(
        "expected the \"[HOST/]OWNER/REPO\" format, got {}",
        text::quote(value)
    )))
}

/// The repository the working directory tracks.
pub fn current() -> Result<Repository> {
    if let Some(value) = variable("GH_REPO") {
        return parse(&value, gh::default_host);
    }
    let mut remotes = remotes()?;
    if remotes.is_empty() {
        return Err(
            "unable to determine current repository, no git remotes configured for this repository"
                .into(),
        );
    }
    let mut aliases = Aliases::default();
    for remote in &mut remotes {
        aliases.translate(&mut remote.fetch);
        aliases.translate(&mut remote.push);
    }
    let hosts = gh::known_hosts();
    let known: Vec<_> = remotes
        .iter()
        .filter_map(|remote| Some((remote, remote.repository()?)))
        .filter(|(_, repository)| {
            hosts
                .iter()
                .any(|host| host.eq_ignore_ascii_case(&repository.host))
        })
        .collect();
    let Some((_, first)) = known.first() else {
        return Err("unable to determine current repository, none of the git remotes configured for this repository point to a known GitHub host".into());
    };
    let Some((remote, repository)) = known.iter().find(|(remote, _)| !remote.resolved.is_empty())
    else {
        return Ok(first.clone());
    };
    if remote.resolved == "base" {
        return Ok(repository.clone());
    }
    let resolved = parse(&remote.resolved, || repository.host.clone())?;
    Ok(Repository {
        host: repository.host.clone(),
        ..resolved
    })
}

/// Name why no repository was found in one line. A friendlier reason replaces the
/// failure's only when git confirms it; any other is folded onto one line.
pub fn missing_reason(error: &Error) -> Error {
    let folded = text::fold(&error.to_string());
    if variable("GH_REPO").is_some() {
        return folded.into();
    }
    // git's messages are translated, and this one is matched.
    let probe = process::command("git")
        .args(["rev-parse", "--git-dir"])
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output();
    match probe {
        Err(_) => return folded.into(),
        Ok(output) if !output.status.success() => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return if stderr.contains("not a git repository") {
                "no git checkout here".into()
            } else {
                folded.into()
            };
        }
        Ok(_) => {}
    }
    let listed = process::command("git")
        .arg("remote")
        .stdin(Stdio::null())
        .output();
    if listed.is_ok_and(|output| output.status.success() && output.stdout.trim_ascii().is_empty()) {
        return "this checkout has no git remote".into();
    }
    if folded.contains("point to a known GitHub host") {
        return "no git remote points to a GitHub host the GitHub CLI is logged in to".into();
    }
    folded.into()
}

/// The working directory relative to the top of its checkout, empty at the top.
/// `GH_REPO` names a repository that need not be this checkout, so it selects the
/// whole repository.
pub fn current_dir() -> String {
    if variable("GH_REPO").is_some() {
        return String::new();
    }
    let output = process::command("git")
        .args(["rev-parse", "--show-prefix"])
        .stdin(Stdio::null())
        .output();
    match output {
        Ok(output) if output.status.success() => {
            let prefix = String::from_utf8_lossy(&output.stdout);
            let prefix = prefix.trim();
            prefix.strip_suffix('/').unwrap_or(prefix).to_owned()
        }
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(host: &str, owner: &str, name: &str) -> Repository {
        Repository {
            host: host.into(),
            owner: owner.into(),
            name: name.into(),
        }
    }

    #[test]
    fn remote_urls_name_a_repository() {
        for url in [
            "git@github.com:o/r.git",
            "ssh://git@github.com/o/r.git",
            "ssh://git@github.com:22/o/r",
            "git+ssh://git@github.com//o/r/",
            "https://token:x@www.GitHub.com/o/r.git",
            "git+https://github.com/o/r",
            "github.com:/o/r",
        ] {
            let repository = RemoteUrl::parse(url).unwrap().repository().unwrap();
            assert_eq!(repository, named("github.com", "o", "r"), "{url}");
        }
        for url in ["/srv/git/r.git", "https://github.com/o", "file:///srv/r"] {
            assert!(
                RemoteUrl::parse(url).unwrap().repository().is_err(),
                "{url}"
            );
        }
        for url in [
            "ssh://git@github.com:o/r",
            "https://github.com/%zz",
            "a b\x01",
        ] {
            assert!(RemoteUrl::parse(url).is_none(), "{url}");
        }
    }

    #[test]
    fn repositories_parse_with_and_without_a_host() {
        let host = || "ghe.example".to_owned();
        assert_eq!(parse("o/r", host).unwrap(), named("ghe.example", "o", "r"));
        assert_eq!(parse("h/o/r", host).unwrap(), named("h", "o", "r"));
        assert_eq!(
            parse("https://github.com/o/r", host).unwrap(),
            named("github.com", "o", "r")
        );
        for value in ["o", "o//r", "a/b/c/d", "https://github.com/%zz", "git:x"] {
            assert!(parse(value, host).is_err(), "{value}");
        }
    }
}
