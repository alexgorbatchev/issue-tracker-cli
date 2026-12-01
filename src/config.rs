//! Settings from the XDG config file and environment variables, with the environment
//! taking precedence.

use crate::{
    error::{Error, Result},
    github::gh::variable,
    text,
};
use std::path::{Path, PathBuf};

const APP: &str = "issue-tracker";
const DEFAULT_STALE_DAYS: i64 = 3;

/// Names the tracker repository as owner/name.
pub const REPO_ENV: &str = "ISSUE_TRACKER_REPO";
/// Sets the days without activity before Doing tickets are stale.
pub const STALE_DAYS_ENV: &str = "ISSUE_TRACKER_STALE_DAYS";
/// Makes commands refuse a tracker that is not private.
pub const REQUIRE_PRIVATE_ENV: &str = "ISSUE_TRACKER_REQUIRE_PRIVATE";
/// Names the gh login to use instead of the active one.
pub const ACCOUNT_ENV: &str = "ISSUE_TRACKER_ACCOUNT";
/// Names the gh login to use in agent mode.
pub const AGENT_ACCOUNT_ENV: &str = "ISSUE_TRACKER_AGENT_ACCOUNT";

/// Resolved settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub repo: String,
    pub stale_days: i64,
    pub require_private: bool,
    pub account: String,
    pub agent_account: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            repo: String::new(),
            stale_days: DEFAULT_STALE_DAYS,
            require_private: false,
            account: String::new(),
            agent_account: String::new(),
        }
    }
}

impl Config {
    /// Read the config file when it exists, then apply the environment.
    pub fn load() -> Result<Self> {
        let mut config = Self::default();
        config.read_file(&xdg_dir("XDG_CONFIG_HOME", ".config")?.join("config.toml"))?;
        config.apply_environment()?;
        if config.stale_days < 1 {
            return Err(Error::message(format!(
                "stale_days must be at least 1, got {}",
                config.stale_days
            )));
        }
        Ok(config)
    }

    /// The gh login to use, so that people can write as themselves while agents write
    /// as another account. `None` means gh's own choice.
    pub fn login(&self, agent: bool) -> Option<&str> {
        let account = if agent && !self.agent_account.is_empty() {
            &self.agent_account
        } else {
            &self.account
        };
        (!account.is_empty()).then_some(account)
    }

    fn read_file(&mut self, path: &Path) -> Result<()> {
        let text = match std::fs::read(path) {
            Ok(bytes) => String::from_utf8(bytes)
                .map_err(|_| Error::message("parsing config: toml: invalid UTF-8"))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(
                    Error::message(text::path_error("open", path, &error)).at("reading config")
                );
            }
        };
        let table: toml::Table = text.parse().map_err(|error: toml::de::Error| {
            Error::message(format!("parsing config: toml: {}", error.message()))
        })?;
        for (key, value) in &table {
            self.set(&key.to_lowercase(), value)
                .map_err(|error| error.at("parsing config"))?;
        }
        Ok(())
    }

    fn set(&mut self, key: &str, value: &toml::Value) -> Result<()> {
        let mismatch = |field: &str, kind: &str| {
            let found = match value {
                toml::Value::String(_) => "string",
                toml::Value::Integer(_) => "integer",
                toml::Value::Float(_) => "float",
                toml::Value::Boolean(_) => "boolean",
                toml::Value::Datetime(_) => "datetime",
                toml::Value::Array(_) => "array",
                toml::Value::Table(_) => "table",
            };
            Error::message(format!(
                "toml: cannot decode TOML {found} into struct field config.Config.{field} of type {kind}"
            ))
        };
        let string = |field| {
            value
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| mismatch(field, "string"))
        };
        match key {
            "repo" => self.repo = string("Repo")?,
            "account" => self.account = string("Account")?,
            "agent_account" => self.agent_account = string("AgentAccount")?,
            "stale_days" => {
                self.stale_days = value
                    .as_integer()
                    .ok_or_else(|| mismatch("StaleDays", "int"))?;
            }
            "require_private" => {
                self.require_private = value
                    .as_bool()
                    .ok_or_else(|| mismatch("RequirePrivate", "bool"))?;
            }
            _ => {}
        }
        Ok(())
    }

    fn apply_environment(&mut self) -> Result<()> {
        for (name, setting) in [
            (REPO_ENV, &mut self.repo),
            (ACCOUNT_ENV, &mut self.account),
            (AGENT_ACCOUNT_ENV, &mut self.agent_account),
        ] {
            if let Some(value) = variable(name) {
                *setting = value;
            }
        }
        if let Some(value) = variable(STALE_DAYS_ENV) {
            self.stale_days = parse_int(&value).map_err(|reason| {
                Error::message(format!(
                    "{STALE_DAYS_ENV} must be a whole number of days: strconv.Atoi: parsing {}: {reason}",
                    text::quote(&value)
                ))
            })?;
        }
        if let Some(value) = variable(REQUIRE_PRIVATE_ENV) {
            self.require_private = parse_bool(&value).ok_or_else(|| {
                Error::message(format!(
                    "{REQUIRE_PRIVATE_ENV} must be true or false: strconv.ParseBool: parsing {}: invalid syntax",
                    text::quote(&value)
                ))
            })?;
        }
        Ok(())
    }
}

/// Read a decimal number, or say why it is not one.
pub fn parse_int(value: &str) -> Result<i64, &'static str> {
    value.parse().map_err(|error: std::num::ParseIntError| {
        use std::num::IntErrorKind::{NegOverflow, PosOverflow};
        match error.kind() {
            PosOverflow | NegOverflow => "value out of range",
            _ => "invalid syntax",
        }
    })
}

/// Read a yes or no the way flags and settings spell it.
pub fn parse_bool(value: &str) -> Option<bool> {
    match value {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

/// The directory for the metadata cache and pulled attachments. Every platform uses
/// ~/.cache, so they share one path.
pub fn cache_dir() -> Result<PathBuf> {
    xdg_dir("XDG_CACHE_HOME", ".cache")
}

/// The home directory the environment names.
pub fn home() -> Option<PathBuf> {
    variable(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from)
}

fn xdg_dir(name: &str, fallback: &str) -> Result<PathBuf> {
    if let Some(base) = variable(name) {
        return Ok(PathBuf::from(base).join(APP));
    }
    let home = home().ok_or_else(|| {
        let variable = if cfg!(windows) {
            "%userprofile%"
        } else {
            "$HOME"
        };
        Error::message(format!("finding home directory: {variable} is not defined"))
    })?;
    Ok(home.join(fallback).join(APP))
}

/// Replace a leading home directory with ~ for display. Only whole path segments
/// match, so a sibling of the home directory is left unchanged.
pub fn fold_home(path: &Path) -> String {
    let Some(home) = home() else {
        return path.display().to_string();
    };
    match path.strip_prefix(&home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => Path::new("~").join(rest).display().to_string(),
        Err(_) => path.display().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_prefers_the_agent_account_for_agents() {
        let mut config = Config::default();
        assert_eq!((config.login(true), config.login(false)), (None, None));
        config.account = "me".into();
        assert_eq!(config.login(true), Some("me"));
        config.agent_account = "bot".into();
        assert_eq!(
            (config.login(true), config.login(false)),
            (Some("bot"), Some("me"))
        );
    }

    #[test]
    fn files_set_what_they_name_and_refuse_other_types() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let read = |text: &str| {
            std::fs::write(&path, text).unwrap();
            let mut config = Config::default();
            config.read_file(&path).map(|()| config)
        };
        let config = read("Repo = \"o/r\"\nstale_days = 7\nrequire_private = true\naccount = \"a\"\nagent_account = \"b\"\nother = 1\n").unwrap();
        assert_eq!(
            config,
            Config {
                repo: "o/r".into(),
                stale_days: 7,
                require_private: true,
                account: "a".into(),
                agent_account: "b".into()
            }
        );
        for (text, want) in [
            (
                "repo = 1",
                "parsing config: toml: cannot decode TOML integer into struct field config.Config.Repo of type string",
            ),
            (
                "stale_days = 1.5",
                "TOML float into struct field config.Config.StaleDays of type int",
            ),
            ("stale_days = true", "TOML boolean"),
            (
                "require_private = \"x\"",
                "TOML string into struct field config.Config.RequirePrivate of type bool",
            ),
            ("account = []", "TOML array"),
            ("agent_account = {}", "TOML table"),
            ("repo = 2020-01-01", "TOML datetime"),
            ("repo = ", "parsing config: toml: "),
        ] {
            let error = read(text).unwrap_err().to_string();
            assert!(error.contains(want), "{error}");
        }
        std::fs::write(&path, b"\xff").unwrap();
        assert!(Config::default().read_file(&path).is_err());
        assert!(
            Config::default()
                .read_file(dir.path())
                .unwrap_err()
                .to_string()
                .starts_with("reading config: ")
        );
        assert!(
            Config::default()
                .read_file(&dir.path().join("missing"))
                .is_ok()
        );
    }

    #[test]
    fn numbers_and_switches_read_strictly() {
        assert_eq!(parse_int("+5"), Ok(5));
        assert_eq!(parse_int("x"), Err("invalid syntax"));
        assert_eq!(parse_int("99999999999999999999"), Err("value out of range"));
        assert_eq!(parse_bool("T"), Some(true));
        assert_eq!(parse_bool("False"), Some(false));
        assert_eq!(parse_bool("yes"), None);
    }

    #[test]
    fn only_whole_segments_of_the_home_directory_fold() {
        let home = home().unwrap();
        assert_eq!(fold_home(&home), "~");
        assert_eq!(
            fold_home(&home.join("a").join("b")),
            Path::new("~").join("a").join("b").display().to_string()
        );
        let sibling = PathBuf::from(format!("{}x", home.display()));
        assert_eq!(fold_home(&sibling), sibling.display().to_string());
    }
}
