//! Reading the command line: which command it names, its flags, and its arguments.
//!
//! Flags may come anywhere, before the command's name included. Clap reads them; the
//! checks that follow run in a fixed order, so the same mistake always gets the same
//! message.

use super::spec::{Action, Arity, Flag, Kind, Spec};
use crate::{
    config::{parse_bool, parse_int},
    error::{Error, Result},
    text::{join, quote},
};
use clap::{
    Arg, ArgAction, ArgMatches, Command,
    error::{ContextKind, ContextValue, ErrorKind},
};

const ARGS: &str = "\0args";

/// A command with its flags and arguments.
#[derive(Debug)]
pub struct Invocation<'a> {
    pub spec: &'a Spec,
    /// The command's full name.
    pub path: Vec<&'static str>,
    pub args: Vec<String>,
    matches: ArgMatches,
}

/// What a command line asks for.
#[derive(Debug)]
pub enum Request<'a> {
    Run(Invocation<'a>),
    Help(Vec<&'static str>),
    Version,
}

impl Invocation<'_> {
    pub fn action(&self) -> Action {
        self.spec.action
    }

    pub fn command_path(&self) -> String {
        self.path.join(" ")
    }

    /// Whether a flag was given.
    pub fn is_set(&self, name: &str) -> bool {
        self.matches.contains_id(name)
    }

    fn values<T: Clone + Send + Sync + 'static>(&self, name: &str) -> Vec<T> {
        self.matches
            .get_many::<T>(name)
            .map(|values| values.cloned().collect())
            .unwrap_or_default()
    }

    pub fn switch(&self, name: &str) -> bool {
        self.values(name).pop().unwrap_or(false)
    }

    /// A flag's text, or its default.
    pub fn text(&self, name: &str) -> String {
        let default = || {
            let flag = self.spec.flags.iter().find(|flag| flag.name == name);
            flag.and_then(|flag| flag.default)
                .unwrap_or_default()
                .to_owned()
        };
        self.values(name).pop().unwrap_or_else(default)
    }

    /// A flag's text, or `None` when it is empty or absent.
    pub fn name(&self, name: &str) -> Option<String> {
        Some(self.text(name)).filter(|text| !text.is_empty())
    }

    pub fn texts(&self, name: &str) -> Vec<String> {
        self.values(name)
    }

    /// A flag's number, or its default.
    pub fn number(&self, name: &str) -> i64 {
        self.values(name).pop().unwrap_or_else(|| {
            let flag = self.spec.flags.iter().find(|flag| flag.name == name);
            flag.and_then(|flag| flag.default)
                .and_then(|value| value.parse().ok())
                .unwrap_or_default()
        })
    }

    pub fn numbers(&self, name: &str) -> Vec<i64> {
        self.values::<Vec<i64>>(name).concat()
    }
}

/// The words of a command line that are not flags. A flag that is not a known switch
/// takes the word after it.
fn words<'a>(spec: &Spec, args: &'a [String]) -> Vec<(usize, &'a str)> {
    let mut words = Vec::new();
    let mut skip = false;
    for (i, arg) in args.iter().enumerate() {
        if std::mem::take(&mut skip) {
            continue;
        }
        if arg == "--" {
            break;
        }
        let takes_next = match arg.strip_prefix("--") {
            Some(name) => !name.contains('=') && !is_switch(spec, name),
            None => arg.starts_with('-') && arg.len() == 2 && !arg.contains('='),
        };
        if takes_next {
            if args.len() - i <= 2 {
                break;
            }
            skip = true;
        } else if !arg.is_empty() && !arg.starts_with('-') {
            words.push((i, arg.as_str()));
        }
    }
    words
}

fn is_switch(spec: &Spec, name: &str) -> bool {
    spec.flags
        .iter()
        .any(|flag| flag.name == name && flag.kind == Kind::Switch)
}

/// Find the command a command line names, and the rest of the line.
pub fn find<'a>(root: &'a Spec, args: &[String]) -> (&'a Spec, Vec<&'static str>, Vec<String>) {
    let mut spec = root;
    let mut path = vec![root.name];
    let mut rest = args.to_vec();
    while let Some(&(i, word)) = words(spec, &rest).first()
        && let Some(child) = spec.child(word)
    {
        rest.remove(i);
        spec = child;
        path.push(child.name);
    }
    (spec, path, rest)
}

/// Read a command line.
pub fn parse<'a>(root: &'a Spec, args: &[String]) -> Result<Request<'a>> {
    let (spec, path, rest) = find(root, args);
    let flags = spec.all_flags();
    let definition = definition(spec, &flags);
    let matches = definition
        .clone()
        .try_get_matches_from(&rest)
        .map_err(|error| Error::Message(first_mistake(&definition, error, &flags, &rest)))?;
    let invocation = Invocation {
        spec,
        args: matches
            .get_many::<String>(ARGS)
            .map(|args| args.cloned().collect())
            .unwrap_or_default(),
        matches,
        path,
    };
    if invocation.switch("help") {
        return Ok(Request::Help(invocation.path));
    }
    if spec.name == root.name && invocation.switch("version") {
        return Ok(Request::Version);
    }
    if spec.action == Action::Help && spec.arity == Arity::Any {
        return Ok(Request::Help(invocation.path));
    }
    check_args(&invocation)?;
    check_flags(&invocation)?;
    Ok(match spec.action {
        Action::Help => Request::Help(invocation.path),
        Action::HelpFor => Request::Help(find(root, &invocation.args).1),
        _ => Request::Run(invocation),
    })
}

fn definition(spec: &Spec, flags: &[Flag]) -> Command {
    let mut command = Command::new(spec.name)
        .no_binary_name(true)
        .disable_help_flag(true)
        .disable_version_flag(true)
        .arg(
            Arg::new(ARGS)
                .num_args(0..)
                .action(ArgAction::Append)
                .value_parser(clap::value_parser!(String)),
        );
    for flag in flags {
        let arg = Arg::new(flag.name)
            .long(flag.name)
            .action(ArgAction::Append);
        let arg = match flag.short {
            Some(short) => arg.short(short),
            None => arg,
        };
        command = command.arg(match flag.kind {
            Kind::Switch => arg
                .num_args(0..=1)
                .require_equals(true)
                .default_missing_value("true")
                .value_parser(switch),
            kind => {
                let arg = arg.num_args(1).allow_hyphen_values(true);
                match kind {
                    Kind::Number => arg.value_parser(number),
                    Kind::Numbers => arg.value_parser(numbers),
                    _ => arg.value_parser(clap::value_parser!(String)),
                }
            }
        });
    }
    command
}

fn switch(value: &str) -> Result<bool, String> {
    parse_bool(value).ok_or_else(|| {
        format!(
            "strconv.ParseBool: parsing {}: invalid syntax",
            quote(value)
        )
    })
}

/// Read a number in the notation its prefix names.
fn number(value: &str) -> Result<i64, String> {
    based_number(value)
        .map_err(|reason| format!("strconv.ParseInt: parsing {}: {reason}", quote(value)))
}

fn based_number(value: &str) -> Result<i64, &'static str> {
    let (sign, digits) = match value.strip_prefix(['+', '-']) {
        Some(digits) => (&value[..1], digits),
        None => ("", value),
    };
    let lower = digits.to_lowercase();
    let (base, body) = match lower.as_bytes() {
        [b'0', b'x', ..] => (16, &lower[2..]),
        [b'0', b'b', ..] => (2, &lower[2..]),
        [b'0', b'o', ..] => (8, &lower[2..]),
        [b'0', _, ..] => (8, &lower[1..]),
        _ => (10, lower.as_str()),
    };
    // An underscore may follow a prefix or a digit, and must precede a digit.
    let prefixed = base != 10;
    let misplaced =
        body.ends_with('_') || body.contains("__") || (body.starts_with('_') && !prefixed);
    if misplaced || body.is_empty() || body.starts_with(['+', '-']) {
        return Err("invalid syntax");
    }
    let text = format!("{sign}{}", body.replace('_', ""));
    i64::from_str_radix(&text, base).map_err(|error| match error.kind() {
        std::num::IntErrorKind::PosOverflow | std::num::IntErrorKind::NegOverflow => {
            "value out of range"
        }
        _ => "invalid syntax",
    })
}

/// Read comma-separated numbers.
fn numbers(value: &str) -> Result<Vec<i64>, String> {
    value
        .split(',')
        .map(|part| {
            parse_int(part)
                .map_err(|reason| format!("strconv.Atoi: parsing {}: {reason}", quote(part)))
        })
        .collect()
}

/// Say what the first mistake in a command line's flags is. The shortest part of the line
/// that holds a mistake ends with it.
fn first_mistake(
    definition: &Command,
    whole: clap::Error,
    flags: &[Flag],
    args: &[String],
) -> String {
    for end in 1..args.len() {
        let part = &args[..end];
        match definition.clone().try_get_matches_from(part) {
            // The next argument may be the value a flag still needs.
            Err(error) if !needs_value(&error, flags) => return explain(&error, flags, part),
            _ => {}
        }
    }
    explain(&whole, flags, args)
}

fn needs_value(error: &clap::Error, flags: &[Flag]) -> bool {
    error.kind() == ErrorKind::InvalidValue
        && invalid_flag(error, flags).is_some_and(|flag| flag.kind != Kind::Switch)
}

fn context(error: &clap::Error, kind: ContextKind) -> String {
    match error.get(kind) {
        Some(ContextValue::String(text)) => text.clone(),
        _ => String::new(),
    }
}

/// The flag an error is about, if it is a known one.
fn invalid_flag<'a>(error: &clap::Error, flags: &'a [Flag]) -> Option<&'a Flag> {
    let shown = context(error, ContextKind::InvalidArg);
    let name = shown
        .trim_start_matches('-')
        .split([' ', '=', '['])
        .next()?;
    flags.iter().find(|flag| flag.name == name)
}

/// The unknown letter in an argument such as -xyz, if it has one.
fn unknown_letter(arg: &str, flags: &[Flag]) -> Option<String> {
    let mut letters = arg.strip_prefix('-')?;
    if letters.starts_with('-') {
        return None;
    }
    while let Some(letter) = letters.chars().next() {
        if !flags.iter().any(|flag| flag.short == Some(letter)) {
            // Only the first byte of a letter is looked at.
            let shown = char::from(letters.as_bytes()[0]);
            return Some(format!("unknown shorthand flag: '{shown}' in -{letters}"));
        }
        letters = &letters[letter.len_utf8()..];
        if letters.len() > 1 && letters.starts_with('=') {
            return None;
        }
    }
    None
}

/// Say what is wrong with a command line that ends with its mistake.
fn explain(error: &clap::Error, flags: &[Flag], args: &[String]) -> String {
    let last = args.last().map_or("", String::as_str);
    let about = invalid_flag(error, flags);
    if about.is_none_or(|flag| flag.kind == Kind::Switch)
        && let Some(unknown) = unknown_letter(last, flags)
    {
        return unknown;
    }
    match (error.kind(), about) {
        (ErrorKind::UnknownArgument, _) if last.starts_with("--") => {
            let name = last[2..].split('=').next().unwrap_or_default();
            if name.is_empty() || name.starts_with('-') {
                format!("bad flag syntax: {last}")
            } else {
                format!("unknown flag: --{name}")
            }
        }
        (ErrorKind::InvalidValue, Some(flag)) if flag.kind != Kind::Switch => {
            format!("flag needs an argument: --{}", flag.name)
        }
        (_, Some(flag)) => {
            let value = context(error, ContextKind::InvalidValue);
            let reason = match flag.kind {
                Kind::Switch => switch(&value).err(),
                Kind::Number => number(&value).err(),
                Kind::Numbers => numbers(&value).err(),
                Kind::Text | Kind::Texts => None,
            };
            let shown = match flag.short {
                Some(short) => format!("-{short}, --{}", flag.name),
                None => format!("--{}", flag.name),
            };
            format!(
                "invalid argument {} for {} flag: {}",
                quote(&value),
                quote(&shown),
                reason.unwrap_or_else(|| error.to_string())
            )
        }
        _ => error.to_string().trim().to_owned(),
    }
}

fn check_args(invocation: &Invocation) -> Result<()> {
    let count = invocation.args.len();
    let wrong = match invocation.spec.arity {
        Arity::Any => None,
        Arity::None => invocation.args.first().map(|arg| {
            format!(
                "unknown command {} for {}",
                quote(arg),
                quote(&invocation.command_path())
            )
        }),
        Arity::Exactly(n) => (count != n).then(|| format!("accepts {n} arg(s), received {count}")),
        Arity::AtLeast(n) => {
            (count < n).then(|| format!("requires at least {n} arg(s), only received {count}"))
        }
        Arity::AtMost(n) => {
            (count > n).then(|| format!("accepts at most {n} arg(s), received {count}"))
        }
        Arity::Between(min, max) => (count < min || count > max)
            .then(|| format!("accepts between {min} and {max} arg(s), received {count}")),
    };
    wrong.map_or(Ok(()), |wrong| Err(Error::Message(wrong)))
}

fn check_flags(invocation: &Invocation) -> Result<()> {
    let spec = invocation.spec;
    if let Some(name) = spec.required.filter(|name| !invocation.is_set(name)) {
        return Err(Error::message(format!(
            "required flag(s) {} not set",
            quote(name)
        )));
    }
    if let Some(group) = spec.one_required
        && !group.iter().any(|name| invocation.is_set(name))
    {
        return Err(Error::message(format!(
            "at least one of the flags in the group [{}] is required",
            join(group, " ")
        )));
    }
    let mut groups: Vec<_> = spec
        .exclusive
        .iter()
        .map(|group| (join(*group, " "), *group))
        .collect();
    groups.sort_unstable();
    for (shown, group) in groups {
        let mut set: Vec<_> = group
            .iter()
            .filter(|name| invocation.is_set(name))
            .collect();
        if set.len() > 1 {
            set.sort_unstable();
            return Err(Error::message(format!(
                "if any flags in the group [{shown}] are set none of the others can be; [{}] were all set",
                join(set, " ")
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::spec;

    fn read(line: &[&str]) -> Result<(String, Vec<String>), String> {
        let root = spec::root();
        let args: Vec<_> = line.iter().map(ToString::to_string).collect();
        match parse(&root, &args) {
            Ok(Request::Run(run)) => Ok((run.command_path(), run.args)),
            Ok(Request::Help(path)) => Ok((format!("help {}", path.join(" ")), vec![])),
            Ok(Request::Version) => Ok(("version".into(), vec![])),
            Err(error) => Err(error.to_string()),
        }
    }

    #[test]
    fn mistakes_get_their_own_message() {
        let cases: [(&[&str], &str); 39] = [
            (&["nope"], "unknown command \"nope\" for \"issue-tracker\""),
            (
                &["issue", "list", "x"],
                "unknown command \"x\" for \"issue-tracker issue list\"",
            ),
            (&["issue", "list", "--foo"], "unknown flag: --foo"),
            (&["issue", "list", "--foo=1"], "unknown flag: --foo"),
            (
                &["issue", "list", "-x"],
                "unknown shorthand flag: 'x' in -x",
            ),
            (
                &["issue", "list", "-xyz"],
                "unknown shorthand flag: 'x' in -xyz",
            ),
            (
                &["issue", "release", "-5"],
                "unknown shorthand flag: '5' in -5",
            ),
            (&["issue", "list", "--=x"], "bad flag syntax: --=x"),
            (&["issue", "list", "---x"], "bad flag syntax: ---x"),
            (
                &["issue", "list", "--label"],
                "flag needs an argument: --label",
            ),
            (
                &["issue", "list", "--limit", "x"],
                "invalid argument \"x\" for \"--limit\" flag: strconv.ParseInt: parsing \"x\": invalid syntax",
            ),
            (
                &["issue", "list", "--limit", "99999999999999999999"],
                "invalid argument \"99999999999999999999\" for \"--limit\" flag: strconv.ParseInt: parsing \"99999999999999999999\": value out of range",
            ),
            (
                &["issue", "list", "--ready=maybe"],
                "invalid argument \"maybe\" for \"--ready\" flag: strconv.ParseBool: parsing \"maybe\": invalid syntax",
            ),
            (
                &["issue", "list", "--help=x"],
                "invalid argument \"x\" for \"-h, --help\" flag: strconv.ParseBool: parsing \"x\": invalid syntax",
            ),
            (
                &["issue", "create", "--blocked-by", "1,x"],
                "invalid argument \"1,x\" for \"--blocked-by\" flag: strconv.Atoi: parsing \"x\": invalid syntax",
            ),
            (&["issue", "create"], "required flag(s) \"title\" not set"),
            (&["issue", "close"], "accepts 1 arg(s), received 0"),
            (
                &["issue", "close", "1"],
                "at least one of the flags in the group [pr landed-pr reason] is required",
            ),
            (
                &["issue", "close", "1", "--reason", "x", "--pr", "2"],
                "if any flags in the group [pr landed-pr reason] are set none of the others can be; [pr reason] were all set",
            ),
            (
                &["issue", "list", "--unrouted", "--ready", "--handoff"],
                "if any flags in the group [ready handoff] are set none of the others can be; [handoff ready] were all set",
            ),
            (
                &["issue", "inspect"],
                "accepts between 1 and 50 arg(s), received 0",
            ),
            (
                &["issue", "blocker", "add", "1"],
                "requires at least 2 arg(s), only received 1",
            ),
            (
                &["project", "inspect", "a", "b"],
                "accepts at most 1 arg(s), received 2",
            ),
            (
                &["handoff", "nope"],
                "unknown command \"nope\" for \"issue-tracker handoff\"",
            ),
            (&["issue", "--version"], "unknown flag: --version"),
            (
                &["completion", "bash", "x"],
                "unknown command \"x\" for \"issue-tracker completion bash\"",
            ),
            (&["--help", "--nope"], "unknown flag: --nope"),
            (&["skill", "install"], "accepts 1 arg(s), received 0"),
            (
                &["issue", "list", "-="],
                "unknown shorthand flag: '=' in -=",
            ),
            (
                &["issue", "list", "-=x"],
                "unknown shorthand flag: '=' in -=x",
            ),
            (
                &["issue", "list", "-hx"],
                "unknown shorthand flag: 'x' in -x",
            ),
            (
                &["issue", "list", "-h="],
                "unknown shorthand flag: '=' in -=",
            ),
            (
                &["issue", "list", "-é"],
                "unknown shorthand flag: 'Ã' in -é",
            ),
            (
                &["issue", "list", "--limit", "x", "--nope"],
                "invalid argument \"x\" for \"--limit\" flag: strconv.ParseInt: parsing \"x\": invalid syntax",
            ),
            (
                &["issue", "list", "--nope", "--limit", "x"],
                "unknown flag: --nope",
            ),
            (
                &["issue", "list", "--limit", "-x", "-y"],
                "invalid argument \"-x\" for \"--limit\" flag: strconv.ParseInt: parsing \"-x\": invalid syntax",
            ),
            (
                &["issue", "list", "-x", "---y"],
                "unknown shorthand flag: 'x' in -x",
            ),
            (
                &["issue", "list", "--ready=a", "--stale=b"],
                "invalid argument \"a\" for \"--ready\" flag: strconv.ParseBool: parsing \"a\": invalid syntax",
            ),
            (
                &["issue", "list", "--limit", "--nope", "--label"],
                "invalid argument \"--nope\" for \"--limit\" flag: strconv.ParseInt: parsing \"--nope\": invalid syntax",
            ),
        ];
        for (line, want) in cases {
            assert_eq!(read(line).unwrap_err(), want, "{line:?}");
        }
    }

    #[test]
    fn flags_come_anywhere() {
        let cases: [(&[&str], &str, &[&str]); 16] = [
            (
                &["epic", "add", "1", "--move", "2", "3"],
                "issue-tracker epic add",
                &["1", "2", "3"],
            ),
            (
                &["epic", "--move=true", "add", "1", "2"],
                "issue-tracker epic add",
                &["1", "2"],
            ),
            (
                &["issue", "--project", "x", "list"],
                "issue-tracker issue list",
                &[],
            ),
            (
                &["issue", "release", "--", "-5"],
                "issue-tracker issue release",
                &["-5"],
            ),
            (
                &["issue", "edit", "1", "--title", "--body"],
                "issue-tracker issue edit",
                &["1"],
            ),
            (
                &["issue", "edit", "1", "--title", "--", "--body=x"],
                "issue-tracker issue edit",
                &["1"],
            ),
            (
                &["issue", "comment", "add", "1", "--body", "- item"],
                "issue-tracker issue comment add",
                &["1"],
            ),
            (
                &["issue", "move", "1", ""],
                "issue-tracker issue move",
                &["1", ""],
            ),
            (&["issue", "nope"], "help issue-tracker issue", &[]),
            (
                &["completion", "nope"],
                "help issue-tracker completion",
                &[],
            ),
            (
                &["help", "issue", "list"],
                "help issue-tracker issue list",
                &[],
            ),
            (&["help", "nope"], "help issue-tracker", &[]),
            (&["--help", "issue", "list"], "help issue-tracker", &[]),
            (
                &["issue", "list", "-h"],
                "help issue-tracker issue list",
                &[],
            ),
            (&["-v", "extra"], "version", &[]),
            (&["handoff"], "help issue-tracker handoff", &[]),
        ];
        for (line, path, args) in cases {
            let (found, rest) = read(line).unwrap();
            assert_eq!(
                (found.as_str(), rest),
                (path, args.iter().map(ToString::to_string).collect()),
                "{line:?}"
            );
        }
    }

    #[test]
    fn values_are_read_as_their_flag_says() {
        let root = spec::root();
        let args: Vec<_> = [
            "issue",
            "create",
            "--title",
            "a",
            "--title=b",
            "--epic",
            "0x1f",
            "--blocked-by",
            "1,2",
            "--blocked-by=3",
            "--label",
            "x,y",
            "--label=",
        ]
        .map(String::from)
        .to_vec();
        let Ok(Request::Run(run)) = parse(&root, &args) else {
            panic!("the line runs a command");
        };
        assert_eq!(run.text("title"), "b");
        assert_eq!(run.number("epic"), 31);
        assert_eq!(run.numbers("blocked-by"), [1, 2, 3]);
        assert_eq!(run.texts("label"), ["x,y", ""]);
        assert!(run.is_set("epic") && !run.is_set("body"));
        assert_eq!((run.name("body"), run.number("discovered-from")), (None, 0));
        let args: Vec<_> = ["issue", "list", "--ready", "--ready=false"]
            .map(String::from)
            .to_vec();
        let Ok(Request::Run(run)) = parse(&root, &args) else {
            panic!("the line runs a command");
        };
        assert!(!run.switch("ready") && run.is_set("ready"));
        assert_eq!(
            (run.text("state").as_str(), run.number("limit")),
            ("open", 100)
        );
    }

    #[test]
    fn numbers_read_every_notation() {
        for (value, want) in [
            ("10", Ok(10)),
            ("+7", Ok(7)),
            ("-0x10", Ok(-16)),
            ("0b101", Ok(5)),
            ("0o17", Ok(15)),
            ("017", Ok(15)),
            ("1_000", Ok(1000)),
            ("0x_1", Ok(1)),
            ("0", Ok(0)),
            ("0_7", Ok(7)),
            ("", Err("invalid syntax")),
            ("_1", Err("invalid syntax")),
            ("1_", Err("invalid syntax")),
            ("1__0", Err("invalid syntax")),
            ("0x", Err("invalid syntax")),
            ("--1", Err("invalid syntax")),
            ("09", Err("invalid syntax")),
            ("9223372036854775808", Err("value out of range")),
            ("-9223372036854775809", Err("value out of range")),
        ] {
            assert_eq!(based_number(value), want, "{value}");
        }
    }
}
