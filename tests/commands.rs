//! Runs of the built binary that a recording cannot hold: signals, pipes, terminals,
//! help, and completion scripts.

#![cfg(target_os = "linux")]

mod support;

use std::{process::Stdio, time::Duration};
use support::{GitHub, Machine, Outcome, Setup, binary};
use tokio::{io::AsyncReadExt, net::TcpListener};

fn setup(args: &[&str]) -> Setup {
    Setup {
        args: args.iter().map(ToString::to_string).collect(),
        token: "tok".into(),
        repo: "o/tracker".into(),
        ..Setup::default()
    }
}

async fn run(setup: &Setup) -> Outcome {
    let github = GitHub::start(Vec::new()).await;
    Machine::new(setup)
        .run(&binary(), setup, &github)
        .await
        .unwrap()
}

#[tokio::test]
async fn signals_cancel_a_request_in_flight() {
    for (signal, name) in [("-INT", "interrupt"), ("-TERM", "terminated")] {
        // A proxy that accepts connections and never answers.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let setup = setup(&["issue", "list", "--all-projects"]);
        let machine = Machine::new(&setup);
        let mut command = machine.command(&binary(), &setup, port);
        let child = command.env("AGENT", "1").spawn().unwrap();
        let (_stream, _) = listener.accept().await.unwrap();
        let pid = child.id().unwrap().to_string();
        let killed = std::process::Command::new("kill")
            .args([signal, &pid])
            .status()
            .unwrap();
        assert!(killed.success());
        let output = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!(
                "ERR: listing tickets: Post \"https://api.github.com/graphql\": {name} signal received\n"
            )
        );
    }
}

#[tokio::test]
async fn a_closed_pipe_ends_the_run_by_signal() {
    use std::os::unix::process::ExitStatusExt;
    let setup = setup(&["--help"]);
    let machine = Machine::new(&setup);
    let mut command = machine.command(&binary(), &setup, 1);
    let mut child = command.spawn().unwrap();
    drop(child.stdout.take());
    let mut stderr = child.stderr.take().unwrap();
    let status = child.wait().await.unwrap();
    let mut text = String::new();
    stderr.read_to_string(&mut text).await.unwrap();
    // The reader went away before or after the help was written.
    if status.code().is_none() {
        assert_eq!((status.signal(), text.as_str()), (Some(13), ""));
    }
}

#[tokio::test]
async fn output_that_cannot_be_written_fails_the_run() {
    for args in [&["--help"][..], &["--version"], &["skill"]] {
        let setup = setup(args);
        let machine = Machine::new(&setup);
        let full = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .unwrap();
        let output = machine
            .command(&binary(), &setup, 1)
            .stdout(full)
            .spawn()
            .unwrap()
            .wait_with_output()
            .await
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("no space left on device"), "{stderr}");
    }
}

async fn refresh(gh: &str) -> Outcome {
    let mut setup = setup(&["-qec", "", "/dev/null"]);
    setup.args[1] = format!("{} auth refresh", binary().display());
    setup.gh = Some(gh.into());
    let github = GitHub::start(Vec::new()).await;
    Machine::new(&setup)
        .run("/usr/bin/script".as_ref(), &setup, &github)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_person_at_a_terminal_can_refresh_access() {
    let done = refresh("echo approve in the browser").await;
    assert_eq!(
        done.stdout,
        "approve in the browser\r\n[OK] project board access granted\r\n"
    );
    assert_eq!(
        done.gh,
        "token tok\nargs auth refresh --hostname github.com --scopes project\n"
    );
    let failed = refresh("exit 3").await;
    assert_eq!(failed.status, Some(1));
    assert!(
        failed
            .stdout
            .contains("[ERROR] refreshing GitHub login: gh execution failed: exit status 3"),
        "{}",
        failed.stdout
    );
    let mut missing = setup(&["-qec", "", "/dev/null"]);
    missing.args[1] = format!("{} auth refresh", binary().display());
    missing
        .env
        .insert("GH_PATH".into(), "/nonexistent/gh".into());
    let github = GitHub::start(Vec::new()).await;
    let failed = Machine::new(&missing)
        .run("/usr/bin/script".as_ref(), &missing, &github)
        .await
        .unwrap();
    assert!(
        failed.stdout.contains(
            "refreshing GitHub login: gh execution failed: fork/exec /nonexistent/gh: no such file or directory"
        ),
        "{}",
        failed.stdout
    );
}

#[tokio::test]
async fn help_needs_no_configuration() {
    let alert = "ALERT: Agents must read `AGENT=1 issue-tracker skill` before using this tool.\n";
    for args in [&[][..], &["help"], &["-h"], &["issue"], &["issue", "nope"]] {
        let mut setup = setup(args);
        setup.repo.clear();
        let person = run(&setup).await;
        assert_eq!((person.status, person.stderr.as_str()), (Some(0), ""));
        assert!(person.stdout.contains("├─ claim [number]") || args.is_empty() || args.len() == 1);
        assert!(!person.stdout.contains("completion"), "{}", person.stdout);
        setup.env.insert("AGENT".into(), " Yes ".into());
        let agent = run(&setup).await;
        assert!(agent.stdout.starts_with(alert), "{}", agent.stdout);
    }
    let mut setup = setup(&["issue", "list", "--help"]);
    setup.env.insert("AGENT".into(), "1".into());
    let agent = run(&setup).await;
    for line in [
        "command: issue-tracker issue list",
        "usage: issue-tracker issue list [flags]",
        "  --limit int: Maximum tickets to show; 0 shows all (default: \"100\")",
        "  -h, --help bool: help for list",
    ] {
        assert!(
            agent.stdout.lines().any(|found| found == line),
            "{line}\n{}",
            agent.stdout
        );
    }
    setup.args = ["project", "rm", "--help"].map(String::from).to_vec();
    let agent = run(&setup).await;
    assert!(
        agent
            .stdout
            .contains("because only the tracker's owner can make these changes."),
        "{}",
        agent.stdout
    );
    assert!(agent.stdout.contains("mutates_db: true"));
}

#[tokio::test]
async fn completion_scripts_load() {
    for (shell, check) in [
        ("bash", Some("bash")),
        ("zsh", None),
        ("fish", None),
        ("powershell", None),
    ] {
        let done = run(&setup(&["completion", shell])).await;
        assert_eq!(done.status, Some(0));
        assert!(done.stdout.contains("close-eligible"), "{shell}");
        let Some(program) = check else {
            continue;
        };
        let mut child = tokio::process::Command::new(program)
            .arg("-n")
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut stdin, done.stdout.as_bytes())
            .await
            .unwrap();
        drop(stdin);
        assert!(child.wait().await.unwrap().success());
    }
    let plain = run(&setup(&["completion", "zsh", "--no-descriptions"])).await;
    assert!(!plain.stdout.contains("Close epics whose tickets"));
}

#[tokio::test]
async fn a_skill_is_not_installed_over_another() {
    let mut setup = setup(&["skill", "install", "."]);
    setup
        .files
        .insert("issue-tracker/SKILL.md".into(), "mine".into());
    let done = run(&setup).await;
    assert_eq!(done.status, Some(1));
    assert!(done.stderr.starts_with("[ERROR] "), "{}", done.stderr);
}
