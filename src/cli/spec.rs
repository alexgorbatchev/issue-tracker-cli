//! The command tree: every command, argument, and flag, and how help shows them.

use crate::{config, tracker::MAX_INSPECT};
use clap::{Arg, ArgAction, Command};
use cli_command_kit::{HelpOptions, Mode, SkillSource, Spec as Entry, TechInfo, TreeOptions};

pub const ROOT: &str = "issue-tracker";

/// What a command does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Print help: a group with nothing of its own to do.
    Help,
    /// Print the help of the commands named as arguments.
    HelpFor,
    Skill,
    Completion(clap_complete::Shell),
    AuthRefresh,
    ProjectAdd,
    ProjectInspect,
    ProjectList,
    ProjectRm,
    ProjectMove,
    ProjectSync,
    ProjectScan,
    ProjectImport,
    IssueClaim,
    IssueClose,
    IssueCreate,
    IssueEdit,
    IssueInspect,
    IssueList,
    IssueMove,
    IssueRelease,
    IssueReopen,
    AttachmentAdd,
    AttachmentPull,
    AttachmentRm,
    AttachmentPrune,
    Blocker {
        add: bool,
    },
    CommentAdd,
    Label {
        add: bool,
    },
    StatusSet,
    EpicCreate,
    EpicList,
    EpicInspect,
    EpicAdd,
    EpicRm,
    EpicClose,
    EpicCloseEligible,
    EpicPromote,
    EpicDemote,
    HandoffCreate,
    HandoffShow,
    HandoffTake,
    HandoffUntake,
    HandoffDrop,
}

/// How many arguments a command takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arity {
    Any,
    None,
    Exactly(usize),
    AtLeast(usize),
    AtMost(usize),
    Between(usize, usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Switch,
    Text,
    Number,
    Texts,
    Numbers,
}

/// A flag. `default` is the value help shows.
#[derive(Clone, Copy, Debug)]
pub struct Flag {
    pub name: &'static str,
    pub short: Option<char>,
    pub kind: Kind,
    pub default: Option<&'static str>,
    pub help: &'static str,
}

/// One command.
#[derive(Clone, Debug)]
pub struct Spec {
    pub name: &'static str,
    pub about: &'static str,
    long: String,
    /// The arguments as help names them, such as `<epic> <ticket...>`.
    labels: &'static str,
    pub arity: Arity,
    pub flags: Vec<Flag>,
    pub required: Option<&'static str>,
    /// Flags that exclude each other.
    pub exclusive: Vec<&'static [&'static str]>,
    pub one_required: Option<&'static [&'static str]>,
    pub children: Vec<Spec>,
    /// What each argument is, where it needs saying.
    args: Vec<(&'static str, String)>,
    mutates: bool,
    /// Acts as the account setting even in agent mode.
    pub owner_only: bool,
    /// Listed for agents only.
    generated: bool,
    hidden: bool,
    pub action: Action,
}

const OWNER_NOTE: &str = "Runs as the account setting, or else the default GitHub login (GH_TOKEN, or the GitHub CLI's active account), even when agent_account applies, because only the tracker's owner can make these changes.";

impl Spec {
    fn new(name: &'static str, about: &'static str, action: Action) -> Self {
        Self {
            name,
            about,
            long: String::new(),
            labels: "",
            arity: Arity::None,
            flags: Vec::new(),
            required: None,
            exclusive: Vec::new(),
            one_required: None,
            children: Vec::new(),
            args: Vec::new(),
            mutates: false,
            owner_only: false,
            generated: false,
            hidden: false,
            action,
        }
    }

    /// A command that only holds others.
    fn group(name: &'static str, about: &'static str, children: Vec<Self>) -> Self {
        let mut spec = Self::new(name, about, Action::Help);
        spec.arity = Arity::Any;
        spec.children = children;
        spec.children.sort_by_key(|child| child.name);
        spec
    }

    fn long(mut self, long: &str) -> Self {
        long.clone_into(&mut self.long);
        self
    }

    fn takes(mut self, labels: &'static str, arity: Arity) -> Self {
        self.labels = labels;
        self.arity = arity;
        self
    }

    fn arg(mut self, name: &'static str, description: impl Into<String>) -> Self {
        self.args.push((name, description.into()));
        self
    }

    fn number(self) -> Self {
        self.arg("<number>", "Ticket number in the tracker repository")
    }

    fn epic(self) -> Self {
        self.arg("<epic>", "Epic's ticket number in the tracker repository")
    }

    fn mutates(mut self) -> Self {
        self.mutates = true;
        self
    }

    /// Mark a command that changes what only the tracker's owner can: boards under the
    /// owner, labels, and issues moved between the owner's repositories. An agent
    /// account lacks those rights, so such a command acts as the account setting
    /// instead, and its help says so.
    fn owner_only(mut self) -> Self {
        self.owner_only = true;
        self.long = format!("{} {OWNER_NOTE}", self.long).trim().to_owned();
        self
    }

    fn flag(mut self, kind: Kind, name: &'static str, help: &'static str) -> Self {
        self.flags.push(Flag {
            name,
            short: None,
            kind,
            default: None,
            help,
        });
        self
    }

    fn switch(self, name: &'static str, help: &'static str) -> Self {
        self.flag(Kind::Switch, name, help)
    }

    fn text(self, name: &'static str, help: &'static str) -> Self {
        self.flag(Kind::Text, name, help)
    }

    fn texts(self, name: &'static str, help: &'static str) -> Self {
        self.flag(Kind::Texts, name, help)
    }

    fn numbers(self, name: &'static str, help: &'static str) -> Self {
        self.flag(Kind::Numbers, name, help)
    }

    /// Show a default for the flag added last.
    fn default(mut self, value: &'static str) -> Self {
        if let Some(flag) = self.flags.last_mut() {
            flag.default = Some(value);
        }
        self
    }

    fn required(mut self, name: &'static str) -> Self {
        self.required = Some(name);
        self
    }

    fn exclusive(mut self, names: &'static [&'static str]) -> Self {
        self.exclusive.push(names);
        self
    }

    fn body(self) -> Self {
        self.text("body", "Text of the ticket or comment")
            .text(
                "body-file",
                "File holding the text; use - for standard input",
            )
            .exclusive(&["body", "body-file"])
    }

    fn attach(self) -> Self {
        self.texts("attach", "File to upload; repeatable. The text places it where it references the path, as in ![shot](./shot.png), or it is appended")
    }

    fn title(self, help: &'static str) -> Self {
        self.text("title", help).required("title")
    }

    pub fn child(&self, name: &str) -> Option<&Self> {
        self.children.iter().find(|child| child.name == name)
    }

    /// Every flag, help and the root's version included, by name.
    pub fn all_flags(&self) -> Vec<Flag> {
        let generated = |name, short, help| Flag {
            name,
            short: Some(short),
            kind: Kind::Switch,
            default: None,
            help,
        };
        let mut flags = self.flags.clone();
        flags.push(generated("help", 'h', ""));
        if self.name == ROOT {
            flags.push(generated("version", 'v', "version for issue-tracker"));
        }
        flags.sort_by_key(|flag| flag.name);
        flags
    }

    /// The command as clap defines it, for help and completion. Parsing has its own
    /// definition, because arguments are checked after flags.
    pub fn command(&self, path: &str, show: Show) -> Command {
        let mut usage = path.to_owned();
        for part in [self.labels, "[flags]"] {
            if !part.is_empty() {
                usage.push_str(&format!(" {part}"));
            }
        }
        if !self.children.is_empty() {
            usage.push_str(" [command]");
        }
        let hide = match show {
            Show::People => self.hidden || self.generated,
            Show::Agents => self.hidden,
            Show::All => false,
        };
        let mut command = Command::new(self.name)
            .about(self.about)
            .override_usage(usage)
            .disable_help_flag(true)
            .disable_help_subcommand(true)
            .disable_version_flag(true)
            .hide(hide);
        if self.name == ROOT {
            command = command.version(env!("CARGO_PKG_VERSION"));
        }
        if !self.long.is_empty() {
            command = command.long_about(self.long.clone());
        }
        for label in self.labels.split_whitespace() {
            let name = label.trim_matches(['<', '>', '[', ']']);
            command = command.arg(
                Arg::new(name)
                    .value_name(name)
                    .required(label.starts_with('<')),
            );
        }
        for flag in self.all_flags() {
            command = command.arg(flag.arg(self.name));
        }
        // The kit adds its own skill command.
        for child in self.children.iter().filter(|child| child.name != "skill") {
            command = command.subcommand(child.command(&format!("{path} {}", child.name), show));
        }
        command
    }

    fn catalog(&self, path: &str, options: &mut HelpOptions) {
        let args = self
            .args
            .iter()
            .map(|(name, description)| entry(name, description))
            .collect();
        if !self.args.is_empty() || self.mutates {
            options.catalog.insert(
                path.to_owned(),
                TechInfo {
                    args,
                    mutates_db: self.mutates,
                    ..TechInfo::default()
                },
            );
        }
        for child in &self.children {
            child.catalog(&format!("{path} {}", child.name), options);
        }
    }
}

/// Who a command tree is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Show {
    People,
    Agents,
    All,
}

impl From<Mode> for Show {
    fn from(mode: Mode) -> Self {
        match mode {
            Mode::Agent => Self::Agents,
            Mode::Human => Self::People,
        }
    }
}

impl Flag {
    fn arg(&self, command: &str) -> Arg {
        let help = if self.name == "help" {
            format!("help for {command}")
        } else {
            self.help.to_owned()
        };
        let arg = Arg::new(self.name).long(self.name).help(help);
        let arg = match self.short {
            Some(short) => arg.short(short),
            None => arg,
        };
        let arg = match self.default {
            Some(default) => arg.default_value(default),
            None => arg,
        };
        match self.kind {
            _ if self.name == "help" => arg.action(ArgAction::Help),
            _ if self.name == "version" => arg.action(ArgAction::Version),
            Kind::Switch => arg.action(ArgAction::SetTrue),
            Kind::Text => arg.action(ArgAction::Set),
            Kind::Number => arg.value_parser(clap::value_parser!(isize)),
            Kind::Texts => arg.action(ArgAction::Append),
            Kind::Numbers => arg
                .action(ArgAction::Append)
                .value_parser(clap::value_parser!(isize)),
        }
    }
}

fn entry(name: &str, description: &str) -> Entry {
    Entry {
        name: name.to_owned(),
        description: description.to_owned(),
    }
}

/// How help is rendered.
pub fn help_options() -> HelpOptions {
    let mut options = HelpOptions {
        tree: TreeOptions {
            hide_generated_commands: true,
            ..TreeOptions::default()
        },
        // The tree defines its own completion commands, one per shell.
        disable_completion: true,
        skill: Some(
            SkillSource::new("alexgorbatchev/issue-tracker-cli", "main")
                .expect("the fixed skill source names a GitHub repository"),
        ),
        ..HelpOptions::default()
    };
    root().catalog(ROOT, &mut options);
    let env = [
        (
            config::REPO_ENV,
            "Tracker repository as owner/name; overrides repo in config.toml",
        ),
        (
            config::STALE_DAYS_ENV,
            "Days without activity before a Doing ticket is reported as stale; overrides stale_days",
        ),
        (
            config::REQUIRE_PRIVATE_ENV,
            "Set to true to refuse a tracker that is not private; overrides require_private",
        ),
        (
            config::ACCOUNT_ENV,
            "gh login to use instead of the active one or GH_TOKEN; overrides account",
        ),
        (
            config::AGENT_ACCOUNT_ENV,
            "gh login to use when AGENT=1, instead of the account setting, except in project add, rm, sync, scan, and import; overrides agent_account",
        ),
    ];
    options.catalog.insert(
        ROOT.to_owned(),
        TechInfo {
            env: env
                .iter()
                .map(|(name, description)| entry(name, description))
                .collect(),
            ..TechInfo::default()
        },
    );
    options
}

pub fn root() -> Spec {
    let mut root = Spec::group(
        ROOT,
        "Manage projects and tickets in one private GitHub repository",
        vec![
            Spec::group(
                "auth",
                "Manage GitHub access",
                vec![Spec::new(
                    "refresh",
                    "Give your GitHub login access to project boards",
                    Action::AuthRefresh,
                )],
            ),
            project(),
            issue(),
            epic(),
            handoff(),
            skill(),
            completion(),
            help(),
        ],
    )
    .long("issue-tracker keeps tickets for all your repositories in one private GitHub repository, with boards, atomic claims, and attachments.");
    root.arity = Arity::None;
    root
}

/// The kit defines and lists this command itself; this is how it parses.
fn skill() -> Spec {
    let install = Spec::new(
        "install",
        "Install the agent skill in a target directory",
        Action::Skill,
    )
    .takes("<dir>", Arity::Exactly(1));
    let mut skill = Spec::new(
        "skill",
        "Print instructions or install the agent skill",
        Action::Skill,
    );
    skill.children = vec![install];
    skill.generated = true;
    skill
}

fn help() -> Spec {
    let mut help = Spec::new("help", "Help about any command", Action::HelpFor)
        .long("Help provides help for any command in the application.\nSimply type issue-tracker help [path to command] for full details.")
        .takes("[command]", Arity::Any);
    help.hidden = true;
    help
}

fn completion() -> Spec {
    let shell = |name, about, shell, load: &str| {
        Spec::new(name, about, Action::Completion(shell))
            .long(load)
            .switch("no-descriptions", "disable completion descriptions")
    };
    let mut completion = Spec::group(
        "completion",
        "Generate the autocompletion script for the specified shell",
        vec![
            shell(
                "bash",
                "Generate the autocompletion script for bash",
                clap_complete::Shell::Bash,
                "Generate the autocompletion script for the bash shell.\n\nThis script depends on the 'bash-completion' package.\nIf it is not installed already, you can install it via your OS's package manager.\n\nTo load completions in your current shell session:\n\n\tsource <(issue-tracker completion bash)\n\nTo load completions for every new session, execute once:\n\n#### Linux:\n\n\tissue-tracker completion bash > /etc/bash_completion.d/issue-tracker\n\n#### macOS:\n\n\tissue-tracker completion bash > $(brew --prefix)/etc/bash_completion.d/issue-tracker\n\nYou will need to start a new shell for this setup to take effect.",
            ),
            shell(
                "fish",
                "Generate the autocompletion script for fish",
                clap_complete::Shell::Fish,
                "Generate the autocompletion script for the fish shell.\n\nTo load completions in your current shell session:\n\n\tissue-tracker completion fish | source\n\nTo load completions for every new session, execute once:\n\n\tissue-tracker completion fish > ~/.config/fish/completions/issue-tracker.fish\n\nYou will need to start a new shell for this setup to take effect.",
            ),
            shell(
                "powershell",
                "Generate the autocompletion script for powershell",
                clap_complete::Shell::PowerShell,
                "Generate the autocompletion script for powershell.\n\nTo load completions in your current shell session:\n\n\tissue-tracker completion powershell | Out-String | Invoke-Expression\n\nTo load completions for every new session, add the output of the above command\nto your powershell profile.",
            ),
            shell(
                "zsh",
                "Generate the autocompletion script for zsh",
                clap_complete::Shell::Zsh,
                "Generate the autocompletion script for the zsh shell.\n\nIf shell completion is not already enabled in your environment you will need\nto enable it.  You can execute the following once:\n\n\techo \"autoload -U compinit; compinit\" >> ~/.zshrc\n\nTo load completions in your current shell session:\n\n\tsource <(issue-tracker completion zsh)\n\nTo load completions for every new session, execute once:\n\n#### Linux:\n\n\tissue-tracker completion zsh > \"${fpath[1]}/_issue-tracker\"\n\n#### macOS:\n\n\tissue-tracker completion zsh > $(brew --prefix)/share/zsh/site-functions/_issue-tracker\n\nYou will need to start a new shell for this setup to take effect.",
            ),
        ],
    )
    .long("Generate the autocompletion script for issue-tracker for the specified shell.\nSee each sub-command's help for details on how to use the generated script.");
    completion.generated = true;
    completion
}

fn project() -> Spec {
    let author = "Also trust text from this login. Repeatable";
    Spec::group(
        "project",
        "Manage the repositories registered with the tracker",
        vec![
            Spec::new("add", "Register a repository, or a directory of one, and create its label and board", Action::ProjectAdd)
                .long("Registers a repository with its own label and board. With --path, registers a directory of an already registered repository as a component: a project with its own label on the repository's board. When agent_account names another account, gives it Write access to the board; repeating the command restores that access.")
                .takes("[owner/repo]", Arity::AtMost(1))
                .arg("[owner/repo]", "Repository to register; defaults to the current repository")
                .text("path", "Register this directory, relative to the top of the repository, as a component")
                .text("name", "Component name after the repository's; defaults to the last element of --path")
                .mutates()
                .owner_only(),
            Spec::new("inspect", "Show a project's repository, board, and ticket counts", Action::ProjectInspect)
                .takes("[project]", Arity::AtMost(1))
                .arg("[project]", "Project name; defaults to the current repository"),
            Spec::new("list", "List registered projects", Action::ProjectList),
            Spec::new("move", "Point a project at its repository's new owner or name", Action::ProjectMove)
                .long("Renames a repository's project after its repository moved to another owner or was renamed on GitHub. The project takes the name a registration of the new repository would get, and its label, its components' labels, and its board are renamed in place, so every ticket keeps its project and status. An open handoff moves with it. Repeating it after a partial failure is safe.")
                .takes("<project> <owner/repo>", Arity::Exactly(2))
                .arg("<project>", "Project to move")
                .arg("<owner/repo>", "Repository's new owner and name")
                .mutates()
                .owner_only(),
            Spec::new("rm", "Unregister a project with no open tickets and delete a repository's board", Action::ProjectRm)
                .takes("<project>", Arity::Exactly(1))
                .arg("<project>", "Project to unregister")
                .switch("yes", "Confirm the removal")
                .mutates()
                .owner_only(),
            Spec::new("sync", "Copy a repository's description and link onto its project board", Action::ProjectSync)
                .long("Sets a project board's description to its repository's description, followed by a blank line and the repository's URL, and leaves boards that already match unchanged. A component shares its repository's board.")
                .takes("[project]", Arity::AtMost(1))
                .switch("all-projects", "Sync the board of every project")
                .owner_only(),
            Spec::new("scan", "Count open issues across your repositories by who wrote them", Action::ProjectScan)
                .texts("author", author)
                .owner_only(),
            Spec::new("import", "Move a repository's open issues into the tracker", Action::ProjectImport)
                .long("Moves every open issue of a private repository, and each issue of a public repository written entirely by trusted authors. A public issue cannot be moved back.")
                .takes("<owner/repo>", Arity::Exactly(1))
                .arg("<owner/repo>", "Repository whose open issues move into the tracker")
                .texts("author", author)
                .switch("dry-run", "Report what would move without changing anything")
                .flag(Kind::Number, "limit", "Maximum issues to move in this run. 0 moves all")
                .mutates()
                .owner_only(),
        ],
    )
}

fn issue() -> Spec {
    Spec::group(
        "issue",
        "Manage tickets",
        vec![
            Spec::new("claim", "Take a ticket so that no other agent works on it", Action::IssueClaim)
                .takes("[number]", Arity::AtMost(1))
                .arg("[number]", "Ticket to claim; omit when using --next")
                .switch("next", "Claim the most urgent ready ticket, oldest first within a priority")
                .text("project", "Limit --next to this project; defaults to the current repository's project")
                .switch("all-projects", "Let --next claim from every project; needed outside a registered repository")
                .mutates(),
            close(),
            Spec::new("create", "Create a ticket in one project", Action::IssueCreate)
                .title("Ticket title")
                .body()
                .text("project", "Project for the ticket; defaults to the current repository's project")
                .attach()
                .texts("label", "Label to apply; repeatable")
                .flag(Kind::Number, "epic", "Epic the ticket belongs to; it must have room under GitHub's limit of 100 tickets per epic")
                .flag(Kind::Number, "discovered-from", "Ticket that surfaced this work; does not block anything")
                .numbers("blocked-by", "Tickets that must close first; repeatable")
                .numbers("blocking", "Tickets waiting on this one; repeatable")
                .mutates(),
            Spec::new("edit", "Change a ticket's title or body, or attach files to it", Action::IssueEdit)
                .takes("<number>", Arity::Exactly(1))
                .number()
                .text("title", "New ticket title")
                .body()
                .attach()
                .mutates(),
            Spec::new("inspect", "Show tickets with their comments and attachments", Action::IssueInspect)
                .takes("<number...>", Arity::Between(1, MAX_INSPECT))
                .arg("<number...>", format!("Tickets to show, at most {MAX_INSPECT}")),
            list(),
            Spec::new("move", "Reassign a ticket to another project", Action::IssueMove)
                .takes("<number> <project>", Arity::Exactly(2))
                .number()
                .arg("<project>", "Project that takes over the ticket")
                .mutates(),
            Spec::new("release", "Give up a claim and return the ticket to Todo", Action::IssueRelease)
                .takes("<number>", Arity::Exactly(1))
                .number()
                .mutates(),
            Spec::new("reopen", "Reopen a closed ticket", Action::IssueReopen)
                .takes("<number>", Arity::Exactly(1))
                .number()
                .mutates(),
            attachment(),
            Spec::group("blocker", "Manage the tickets blocking this one", vec![
                relation("add", "<number> <blocker...>", "Mark a ticket blocked by other tickets", Action::Blocker { add: true })
                    .arg("<blocker...>", "Tickets that must close first"),
                relation("rm", "<number> <blocker...>", "Remove blockers", Action::Blocker { add: false })
                    .arg("<blocker...>", "Blockers to remove"),
            ]),
            Spec::group("comment", "Manage comments", vec![
                Spec::new("add", "Add a comment", Action::CommentAdd)
                    .takes("<number>", Arity::Exactly(1))
                    .number()
                    .body()
                    .attach()
                    .mutates(),
            ]),
            Spec::group("label", "Manage a ticket's labels", vec![
                relation("add", "<number> <label...>", "Add labels", Action::Label { add: true })
                    .arg("<label...>", "Labels to add"),
                relation("rm", "<number> <label...>", "Remove labels", Action::Label { add: false })
                    .arg("<label...>", "Labels to remove"),
            ]),
            Spec::group("status", "Manage a ticket's board status", vec![
                Spec::new("set", "Move an unclaimed ticket to Todo or Done", Action::StatusSet)
                    .takes("<number> <status>", Arity::Exactly(2))
                    .number()
                    .arg("<status>", "Todo or Done")
                    .mutates(),
            ]),
        ],
    )
}

fn close() -> Spec {
    let mut close = Spec::new(
        "close",
        "Close a ticket after confirming its pull requests merged",
        Action::IssueClose,
    )
    .takes("<number>", Arity::Exactly(1))
    .number()
    .texts(
        "pr",
        "Merged pull request as a number or project#number; repeatable",
    )
    .text(
        "landed-pr",
        "Closed pull request whose head is on its base branch, as a number or project#number",
    )
    .text(
        "reason",
        "Close without a pull request: completed, not-planned, or duplicate",
    )
    .exclusive(&["pr", "landed-pr", "reason"])
    .mutates();
    close.one_required = Some(&["pr", "landed-pr", "reason"]);
    close
}

fn list() -> Spec {
    Spec::new(
        "list",
        "List tickets, oldest first; ready tickets most urgent first",
        Action::IssueList,
    )
    .text(
        "project",
        "Limit to a project; defaults to the current repository's project",
    )
    .switch(
        "all-projects",
        "List every project; needed outside a registered repository",
    )
    .text("state", "Ticket state: open, closed, or all")
    .default("open")
    .text("status", "Board status: Todo, Doing, or Done")
    .text("label", "Only tickets with this label")
    .text(
        "priority",
        "Only tickets whose most urgent priority label is this: P0, P1, P2, or P3",
    )
    .text("search", "Only tickets matching this GitHub search text")
    .switch("ready", "Only tickets that can be picked up now")
    .switch("handoff", "Only handoffs, which handoff take picks up")
    .switch("stale", "Only Doing tickets with no recent activity")
    .flag(
        Kind::Number,
        "stale-days",
        "Days without activity before a Doing ticket is stale; overrides the configured value",
    )
    .flag(
        Kind::Number,
        "limit",
        "Maximum tickets to show; 0 shows all",
    )
    .default("100")
    .switch(
        "unrouted",
        "Only tickets with no project label and on no project board, for triage",
    )
    .exclusive(&["unrouted", "project"])
    .exclusive(&["unrouted", "all-projects"])
    .exclusive(&["unrouted", "ready"])
    .exclusive(&["ready", "handoff"])
}

fn relation(name: &'static str, labels: &'static str, about: &'static str, action: Action) -> Spec {
    Spec::new(name, about, action)
        .takes(labels, Arity::AtLeast(2))
        .number()
        .mutates()
}

fn attachment() -> Spec {
    Spec::group(
        "attachment",
        "Manage files attached to a ticket",
        vec![
            Spec::new("add", "Upload files and append them to the ticket", Action::AttachmentAdd)
                .takes("<number> <file...>", Arity::AtLeast(2))
                .number()
                .arg("<file...>", "Image or video files to upload")
                .mutates(),
            Spec::new("pull", "Download a ticket's attachments", Action::AttachmentPull)
                .takes("<number>", Arity::Exactly(1))
                .number()
                .text("dir", "Download directory; defaults to the cache, and must be outside a Git worktree or ignored by it"),
            Spec::new("rm", "Delete files from the attachments release and mark their links removed", Action::AttachmentRm)
                .takes("<number> <file...>", Arity::AtLeast(2)),
            Spec::new("prune", "List attachment files their ticket no longer links to, and delete them with --yes", Action::AttachmentPrune)
                .switch("yes", "Delete the unlinked files instead of only listing them"),
        ],
    )
}

fn epic() -> Spec {
    Spec::group(
        "epic",
        "Group tickets under epics, which agents never claim themselves",
        vec![
            Spec::new("create", "Create an epic in one project", Action::EpicCreate)
                .title("Epic title")
                .body()
                .text("project", "Project for the epic; defaults to the current repository's project")
                .numbers("add", "Existing ticket that becomes one of the epic's tickets; repeatable, at most 100, GitHub's limit per epic")
                .numbers("blocked-by", "Tickets that must close first; repeatable")
                .texts("label", "Label to apply; repeatable")
                .attach()
                .mutates(),
            Spec::new("list", "List epics with their progress, oldest first", Action::EpicList)
                .text("project", "Limit to a project; defaults to the current repository's project")
                .switch("all-projects", "List every project; needed outside a registered repository")
                .text("state", "Epic state: open, closed, or all")
                .default("open"),
            Spec::new("inspect", "Show an epic, its tickets, and how many are done", Action::EpicInspect)
                .takes("<epic>", Arity::Exactly(1))
                .epic(),
            Spec::new("add", "Make tickets the epic's tickets, up to GitHub's limit of 100 per epic", Action::EpicAdd)
                .takes("<epic> <ticket...>", Arity::AtLeast(2))
                .epic()
                .arg("<ticket...>", "Tickets that join the epic")
                .switch("move", "Take tickets that belong to another parent from it")
                .mutates(),
            Spec::new("rm", "Detach tickets from the epic", Action::EpicRm)
                .takes("<epic> <ticket...>", Arity::AtLeast(2))
                .epic()
                .arg("<ticket...>", "Tickets to detach from the epic")
                .mutates(),
            Spec::new("close", "Close an epic", Action::EpicClose)
                .takes("<epic>", Arity::Exactly(1))
                .epic()
                .text("reason", "completed, which needs every ticket closed, or not-planned")
                .required("reason")
                .mutates(),
            Spec::new("close-eligible", "Close epics whose tickets are all closed", Action::EpicCloseEligible)
                .text("project", "Limit to a project; defaults to the current repository's project")
                .switch("all-projects", "Cover every project; needed outside a registered repository")
                .switch("dry-run", "List the epics without closing them")
                .mutates(),
            Spec::new("promote", "Make a ticket an epic, keeping its sub-issues as the epic's tickets", Action::EpicPromote)
                .takes("<ticket>", Arity::Exactly(1))
                .arg("<ticket>", "Ticket that becomes an epic")
                .mutates(),
            Spec::new("demote", "Make an epic with no tickets an ordinary ticket", Action::EpicDemote)
                .takes("<epic>", Arity::Exactly(1))
                .epic()
                .mutates(),
        ],
    )
}

fn handoff() -> Spec {
    let mut handoff = Spec::group(
        "handoff",
        "Hand work to the next agent, one open handoff per project",
        vec![
            Spec::new("create", "Open the project's handoff at a branch and commit", Action::HandoffCreate)
                .title("Handoff title")
                .body()
                .text("project", "Project to hand off; defaults to the current repository's project")
                .text("branch", "Branch the work is on; defaults to the current checkout's branch")
                .text("sha", "Commit the work stopped at, full or abbreviated; defaults to the current checkout's HEAD")
                .flag(Kind::Number, "ticket", "Ticket the work belongs to; taking the handoff does not claim it")
                .mutates(),
            Spec::new("show", "Show the project's open handoff without taking it", Action::HandoffShow)
                .text("project", "Project whose handoff to show; defaults to the current repository's project"),
            Spec::new("take", "Pick up the project's open handoff: claim and close it, and print where to resume", Action::HandoffTake)
                .text("project", "Project whose handoff to take; defaults to the current repository's project")
                .mutates(),
            Spec::new("untake", "Give back a handoff you took: reopen it and retake the project's slot", Action::HandoffUntake)
                .takes("<number>", Arity::Exactly(1))
                .arg("<number>", "Handoff that handoff take closed")
                .text("reason", "Why the handoff is given back, posted as a comment")
                .mutates(),
            Spec::new("drop", "Close the project's open handoff without taking it, freeing the slot", Action::HandoffDrop)
                .text("project", "Project whose handoff to drop; defaults to the current repository's project")
                .text("reason", "Why the handoff is dropped, posted as a comment")
                .switch("free-slot", "With no open handoff, free a slot that a failed create left behind; never while a create may be running")
                .mutates(),
        ],
    )
    .long("A handoff is a ticket that records the branch and commit where work stopped. A project holds at most one open handoff; the next agent takes it, which claims and closes it at once.");
    handoff.arity = Arity::None;
    handoff
}
