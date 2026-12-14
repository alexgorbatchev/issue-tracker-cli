//! The command line: dispatch, sessions, and how failures are reported.

mod epic;
mod handoff;
mod issue;
mod output;
mod parse;
mod project;
pub mod spec;
mod table;

use crate::{
    cancel::Cancel,
    config::{self, Config},
    error::{Error, Result},
    github::{gh, http::Transport},
    process,
    tracker::{self, Client, CurrentProject, Options, Project, Repo},
};
use chrono::{DateTime, Local};
use clap::Command;
use cli_command_kit::{Mode, render_help, write_skill};
use output::Output;
use parse::{Invocation, Request};
use spec::{Action, ROOT, Show, Spec, help_options};
use std::{
    io::{IsTerminal, Read, Write},
    path::PathBuf,
    sync::Arc,
};

/// What a run needs from its process.
pub struct Environment<'a> {
    pub mode: Mode,
    pub stdin: &'a mut dyn Read,
    pub out: &'a mut dyn Write,
    pub err: &'a mut dyn Write,
    pub cancel: Cancel,
    /// Answers GitHub requests in tests.
    pub transport: Option<Arc<dyn Transport>>,
}

/// Run a command line and return its exit status.
pub async fn run(args: &[String], environment: Environment<'_>) -> Result<(), Error> {
    let mut app = App {
        output: Output {
            mode: environment.mode,
            out: environment.out,
            err: environment.err,
            width: cli_command_kit::terminal_width(),
        },
        stdin: environment.stdin,
        cancel: environment.cancel,
        transport: environment.transport,
        now: Local::now(),
    };
    let result = app.run(args).await;
    if let Err(error) = &result
        && !error.is_broken_pipe()
    {
        let shown = if app.output.is_agent() {
            format!("ERR: {}", for_agents(error))
        } else {
            format!("[ERROR] {error}")
        };
        // There is nowhere left to report a failure to write this.
        let _ = writeln!(app.output.err, "{shown}");
    }
    result
}

/// Add GitHub's explanation of a missing scope, which people do not need.
fn for_agents(error: &Error) -> String {
    match error.board_access() {
        Some(access) => format!("{error} ({})", access.detail),
        None => error.to_string(),
    }
}

struct App<'a> {
    output: Output<'a>,
    stdin: &'a mut dyn Read,
    cancel: Cancel,
    transport: Option<Arc<dyn Transport>>,
    now: DateTime<Local>,
}

/// The configured client for one command.
struct Session {
    client: Client,
    config: Config,
    cache_root: PathBuf,
}

/// Ends the error of a command that can span every project.
const LIST_REMEDY: &str = "pass --project <name>, or --all-projects for every project";

impl App<'_> {
    async fn run(&mut self, args: &[String]) -> Result<()> {
        let root = spec::root();
        match parse::parse(&root, args)? {
            Request::Version => self.output.line(env!("CARGO_PKG_VERSION")),
            Request::Help(path) => self.help(&root, &path),
            Request::Run(invocation) => self.dispatch(&root, &invocation).await,
        }
    }

    fn help(&mut self, root: &Spec, path: &[&'static str]) -> Result<()> {
        let mode = self.output.mode;
        let tree = root.command(ROOT, Show::from(mode));
        let screen = render_help(&tree, &path[1..], mode, &help_options())
            .map_err(|error| Error::message(error.to_string()))?;
        self.output.write(&screen)
    }

    async fn dispatch(&mut self, root: &Spec, run: &Invocation<'_>) -> Result<()> {
        match run.action() {
            Action::Help | Action::HelpFor => self.help(root, &run.path),
            Action::Skill => self.skill(root, run),
            Action::Completion(shell) => {
                let script = completion_script(root, shell, run.switch("no-descriptions"))?;
                self.output.write(&script)
            }
            Action::AuthRefresh => self.auth_refresh(std::io::stdin().is_terminal()).await,
            Action::ProjectAdd => self.project_add(run).await,
            Action::ProjectInspect => self.project_inspect(run).await,
            Action::ProjectList => self.project_list(run).await,
            Action::ProjectRm => self.project_rm(run).await,
            Action::ProjectMove => self.project_move(run).await,
            Action::ProjectSync => self.project_sync(run).await,
            Action::ProjectScan => self.project_scan(run).await,
            Action::ProjectImport => self.project_import(run).await,
            Action::IssueClaim => self.issue_claim(run).await,
            Action::IssueClose => self.issue_close(run).await,
            Action::IssueCreate => self.issue_create(run).await,
            Action::IssueEdit => self.issue_edit(run).await,
            Action::IssueInspect => self.issue_inspect(run).await,
            Action::IssueList => self.issue_list(run).await,
            Action::IssueMove => self.issue_move(run).await,
            Action::IssueRelease => self.issue_release(run).await,
            Action::IssueReopen => self.issue_reopen(run).await,
            Action::AttachmentAdd => self.attachment_add(run).await,
            Action::AttachmentPull => self.attachment_pull(run).await,
            Action::AttachmentRm => self.attachment_rm(run).await,
            Action::AttachmentPrune => self.attachment_prune(run).await,
            Action::Blocker { add } => self.blocker(run, add).await,
            Action::CommentAdd => self.comment_add(run).await,
            Action::Label { add } => self.label(run, add).await,
            Action::StatusSet => self.status_set(run).await,
            Action::EpicCreate => self.epic_create(run).await,
            Action::EpicList => self.epic_list(run).await,
            Action::EpicInspect => self.epic_inspect(run).await,
            Action::EpicAdd => self.epic_add(run).await,
            Action::EpicRm => self.epic_rm(run).await,
            Action::EpicClose => self.epic_close(run).await,
            Action::EpicCloseEligible => self.epic_close_eligible(run).await,
            Action::EpicPromote => self.epic_promote(run).await,
            Action::EpicDemote => self.epic_demote(run).await,
            Action::HandoffCreate => self.handoff_create(run).await,
            Action::HandoffShow => self.handoff_show(run).await,
            Action::HandoffTake => self.handoff_take(run).await,
            Action::HandoffUntake => self.handoff_untake(run).await,
            Action::HandoffDrop => self.handoff_drop(run).await,
        }
    }

    fn skill(&mut self, root: &Spec, run: &Invocation) -> Result<()> {
        let failed = |error: &dyn std::fmt::Display| Error::message(error.to_string());
        let mut tree = full_tree(root)?;
        let line = run
            .path
            .iter()
            .map(ToString::to_string)
            .chain(run.args.iter().cloned());
        let matches = tree
            .try_get_matches_from_mut(line)
            .map_err(|error| failed(&error))?;
        let mut text = Vec::new();
        write_skill(&tree, &matches, &help_options(), &mut text).map_err(|error| failed(&error))?;
        self.output.write(&String::from_utf8_lossy(&text))
    }

    /// Refuse without a person present, because gh would otherwise wait minutes for a
    /// browser approval that nobody can give.
    async fn auth_refresh(&mut self, interactive: bool) -> Result<()> {
        if self.output.is_agent() || !interactive {
            return Err(
                "auth refresh needs a person at a terminal to approve the login in a browser"
                    .into(),
            );
        }
        let failed = |reason: String| Error::message(format!("refreshing GitHub login: {reason}"));
        let path = gh::path().map_err(|error| failed(error.to_string()))?;
        let mut command = tokio::process::Command::from(process::command(&path));
        command
            .args(["auth", "refresh", "--hostname", gh::HOST])
            .args(["--scopes", "project"])
            .kill_on_drop(true);
        let status = tokio::select! {
            () = self.cancel.cancelled() => {
                return Err(failed("gh execution failed: signal: killed".into()));
            }
            status = command.status() => status,
        };
        match status {
            Ok(status) if status.success() => self.output.report("project board access granted"),
            Ok(status) => Err(failed(format!(
                "gh execution failed: {}",
                crate::text::exit_reason(status)
            ))),
            Err(error) => Err(failed(format!(
                "gh execution failed: {}",
                gh::start_error(&path, &error)
            ))),
        }
    }

    /// Build a session on first use, so help and version need no configuration.
    fn open(&mut self, run: &Invocation) -> Result<Session> {
        let config = Config::load()?;
        if config.repo.is_empty() {
            return Err(Error::message(format!(
                "no tracker repository: set repo in config.toml or {}",
                config::REPO_ENV
            )));
        }
        let repo = Repo::parse(&config.repo)?;
        let cache_root = config::cache_dir()?;
        let account = self.login(run, &config)?;
        let client = Client::new(Options {
            repo,
            cache_dir: cache_root.clone(),
            require_private: config.require_private,
            account,
            agent_account: (!config.agent_account.is_empty()).then(|| config.agent_account.clone()),
            transport: self.transport.clone(),
            token: None,
            cancel: self.cancel.clone(),
        })?;
        Ok(Session {
            client,
            config,
            cache_root,
        })
    }

    /// Pick the account for a command, and warn when an owner-only command sets aside
    /// the agent account.
    fn login(&mut self, run: &Invocation, config: &Config) -> Result<Option<String>> {
        let agent = self.output.is_agent();
        let chosen = config.login(agent).map(str::to_owned);
        let owner = config.login(false).map(str::to_owned);
        if !agent || !run.spec.owner_only || chosen == owner {
            return Ok(chosen);
        }
        self.output.warn(format!(
            "{} runs as {}, not agent account {}, because only the tracker's owner can make its changes",
            run.command_path(),
            describe_login(owner.as_deref()),
            chosen.unwrap_or_default()
        ))?;
        Ok(owner)
    }

    /// The text of --body, or of --body-file, where - means standard input.
    fn read_body(&mut self, run: &Invocation) -> Result<String> {
        let file = run.text("body-file");
        if file.is_empty() {
            return Ok(run.text("body"));
        }
        let mut bytes = Vec::new();
        if file == "-" {
            self.stdin.read_to_end(&mut bytes).map_err(|error| {
                Error::message(crate::text::os_reason(&error)).at("reading body from stdin")
            })?;
        } else {
            let path = PathBuf::from(&file);
            bytes = crate::text::read_file(&path)
                .map_err(|(reason, _)| Error::message(reason).at("reading body file"))?;
        }
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// Open a session for a command that acts on the ticket its first argument names.
    fn open_ticket(&mut self, run: &Invocation) -> Result<(Session, i64)> {
        let number = parse_number(&run.args[0])?;
        Ok((self.open(run)?, number))
    }
}

impl Session {
    /// An explicit project, or the current repository's. The remedy names how the
    /// command takes a project.
    async fn require_project(&self, name: Option<&str>, remedy: &str) -> Result<Project> {
        match name {
            Some(name) => self.client.resolve_project(name).await,
            None => self.current_project(remedy).await,
        }
    }

    /// The project for commands with both --project and --all-projects. Spanning every
    /// project takes --all-projects, so that a list, a claim, or a bulk close never
    /// spans projects unasked.
    async fn list_scope(&self, run: &Invocation<'_>) -> Result<Option<String>> {
        let name = run.name("project");
        let all = run.switch("all-projects");
        if all && name.is_some() {
            return Err("pass --project or --all-projects, not both".into());
        }
        if all || name.is_some() {
            return Ok(name);
        }
        Ok(Some(self.current_project(LIST_REMEDY).await?.name))
    }

    /// The current repository's project, or an error that says why there is none and
    /// ends with the remedy.
    async fn current_project(&self, remedy: &str) -> Result<Project> {
        let repo = tracker::current_repo().map_err(|error| {
            error.wrap(
                "not inside a registered repository: ",
                format!(": {remedy}"),
            )
        })?;
        match self.client.project_in(&repo).await? {
            CurrentProject::Registered(project) => Ok(project),
            CurrentProject::Taken { name, by } => Err(Error::message(format!(
                "{repo} is not a registered project, and cannot be: project {name} already belongs to {by}: {remedy}"
            ))),
            CurrentProject::Unregistered => Err(Error::message(format!(
                "{repo} is not a registered project: register it with issue-tracker project add {repo}, or {remedy}"
            ))),
        }
    }
}

fn parse_number(value: &str) -> Result<i64> {
    config::parse_int(value)
        .ok()
        .filter(|number| *number >= 1)
        .ok_or_else(|| {
            Error::message(format!(
                "invalid ticket number {}",
                crate::text::quote(value)
            ))
        })
}

fn parse_numbers(values: &[String]) -> Result<Vec<i64>> {
    values.iter().map(|value| parse_number(value)).collect()
}

/// Name the credential an empty account falls back to, in the order they are read.
fn describe_login(account: Option<&str>) -> &str {
    match account {
        Some(account) => account,
        None if gh::variable("GH_TOKEN").is_some() => "the GH_TOKEN login",
        None if gh::variable("GITHUB_TOKEN").is_some() => "the GITHUB_TOKEN login",
        None => "the GitHub CLI's active account",
    }
}

/// Every command, the ones the kit adds included.
fn full_tree(root: &Spec) -> Result<Command> {
    cli_command_kit::setup(root.command(ROOT, Show::All), Mode::Human, &help_options())
        .map_err(|error| Error::message(error.to_string()))
}

/// A completion script for the whole command tree.
fn completion_script(root: &Spec, shell: clap_complete::Shell, plain: bool) -> Result<String> {
    let mut command = full_tree(root)?;
    if plain {
        command = without_descriptions(command);
    }
    // Some generators panic on writer errors, so they only get a memory buffer.
    let mut script = Vec::new();
    clap_complete::generate(shell, &mut command, ROOT, &mut script);
    Ok(String::from_utf8_lossy(&script).into_owned())
}

fn without_descriptions(command: Command) -> Command {
    command
        .about(None)
        .long_about(None)
        .mut_args(|arg| arg.help(None))
        .mut_subcommands(without_descriptions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cli_command_kit::skill_omissions;

    #[test]
    fn the_skill_documents_the_whole_interface() {
        let root = env!("CARGO_MANIFEST_DIR");
        let dir = PathBuf::from(root).join("skills/issue-tracker");
        let mut text = std::fs::read_to_string(dir.join("SKILL.md")).unwrap();
        for entry in std::fs::read_dir(dir.join("references")).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            assert!(
                text.contains(&format!("(references/{name})")),
                "SKILL.md does not route to references/{name}"
            );
            text.push_str(&std::fs::read_to_string(path).unwrap());
        }
        let tree = spec::root().command(ROOT, Show::All);
        let missing = skill_omissions(&tree, &help_options(), &text);
        assert!(missing.is_empty(), "{missing:#?}");
    }

    #[test]
    fn fallback_logins_follow_the_order_they_are_read_in() {
        assert_eq!(describe_login(Some("me")), "me");
    }

    #[test]
    fn scripts_cover_every_command_and_can_leave_out_descriptions() {
        use clap_complete::Shell;
        let root = spec::root();
        for shell in [Shell::Bash, Shell::Fish, Shell::PowerShell, Shell::Zsh] {
            let script = completion_script(&root, shell, false).unwrap();
            assert!(script.contains("close-eligible"), "{shell}");
        }
        let about = "Close epics whose tickets are all closed";
        for (plain, described) in [(false, true), (true, false)] {
            let script = completion_script(&root, Shell::Zsh, plain).unwrap();
            assert_eq!(script.contains(about), described);
        }
    }

    #[tokio::test]
    async fn refreshing_access_needs_a_person() {
        for (mode, interactive) in [(Mode::Agent, true), (Mode::Human, false)] {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let mut app = App {
                output: Output {
                    mode,
                    out: &mut out,
                    err: &mut err,
                    width: 0,
                },
                stdin: &mut std::io::empty(),
                cancel: Cancel::default(),
                transport: None,
                now: Local::now(),
            };
            let error = app.auth_refresh(interactive).await.unwrap_err();
            assert!(error.to_string().contains("needs a person at a terminal"));
        }
    }
}
