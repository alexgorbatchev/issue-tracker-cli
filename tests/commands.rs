//! Runs of the built binary that a recording cannot hold: signals, pipes, terminals,
//! help, and completion scripts.

#![cfg(target_os = "linux")]

mod support;

use std::{process::Stdio, time::Duration};
use support::{GitHub, Machine, Outcome, Route, Setup, binary};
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

const PARTS: &str = "isPrivate issue(number: $number)";

/// Run a command whose answer never ends, and interrupt it once the request is in.
async fn interrupt(args: &[&str], routes: Vec<Route>, stalled: &str, files: &[&str]) -> Outcome {
    let mut setup = setup(args);
    setup.env.insert("AGENT".into(), "1".into());
    for file in files {
        setup.files.insert((*file).into(), "text".into());
    }
    let github = GitHub::start(routes).await;
    let machine = Machine::new(&setup);
    let child = machine
        .command(&binary(), &setup, github.port)
        .spawn()
        .unwrap();
    let asked = || {
        github
            .requests()
            .iter()
            .any(|request| request.to_string().contains(stalled))
    };
    while !asked() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Let the start of the answer arrive.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let pid = child.id().unwrap().to_string();
    std::process::Command::new("kill")
        .args(["-INT", &pid])
        .status()
        .unwrap();
    let output = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
        .await
        .expect("the run goes on after an interrupt")
        .unwrap();
    Outcome {
        status: output.status.code(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        ..Outcome::default()
    }
}

#[tokio::test]
async fn signals_cancel_an_answer_that_stalls() {
    let stall = |matches: &str, status, body: &str| {
        Route::new(matches, status, body).header("Content-Length", "9999")
    };
    let release = || Route::new("releases/tags", 200, r#"{"id":5}"#);
    let refused = "{\"message\":\"no\"";
    let link = r#"{"data":{"repository":{"isPrivate":true,"n1":{"id":"I1","number":1,"body":"https://github.com/user-attachments/assets/abc"}}}}"#;
    let cases: [(&[&str], Vec<Route>, &str, &str); 6] = [
        (
            &["issue", "release", "1"],
            vec![stall(PARTS, 200, "{\"data\"")],
            PARTS,
            "reading ticket #1: interrupt signal received",
        ),
        (
            &["issue", "release", "1"],
            vec![stall(PARTS, 403, refused)],
            PARTS,
            "reading ticket #1: Post \"https://api.github.com/graphql\": reading GitHub response: interrupt signal received",
        ),
        (
            &["issue", "release", "1"],
            vec![stall(PARTS, 500, refused)],
            PARTS,
            "reading ticket #1: HTTP 500: interrupt signal received (https://api.github.com/graphql)",
        ),
        (
            &["issue", "comment", "add", "1", "--attach", "run.log"],
            vec![release(), stall("POST uploads", 201, "{\"id\"")],
            "uploads",
            "uploading run.log: interrupt signal received",
        ),
        (
            &["issue", "comment", "add", "1", "--attach", "run.log"],
            vec![release(), stall("POST uploads", 500, refused)],
            "uploads",
            "uploading run.log: HTTP 500: {\"message\":\"no\"",
        ),
        (
            &["issue", "attachment", "pull", "1"],
            vec![
                Route::new("subIssues(first", 200, link),
                stall("GET github.com", 200, "part"),
            ],
            "user-attachments/assets/abc\"",
            "writing attachment: interrupt signal received",
        ),
    ];
    for (args, routes, stalled, want) in cases {
        let done = interrupt(args, routes, stalled, &["run.log"]).await;
        assert_eq!(done.stderr, format!("ERR: {want}\n"));
        assert_eq!(done.status, Some(1));
    }
}

async fn through(variables: &[(&str, &str)]) -> (Outcome, Vec<String>) {
    let github = GitHub::start(vec![Route::new("issues(first: 100", 200, "{}")]).await;
    let mut setup = setup(&["issue", "list", "--all-projects"]);
    setup.env.insert("AGENT".into(), "1".into());
    setup.env.insert("HTTPS_PROXY".into(), String::new());
    // A name that no resolver knows keeps a run without a proxy on this machine.
    setup.hosts = Some("github.com:\n    api_host: api.invalid\n".into());
    for (name, value) in variables {
        if *name == "HOST" {
            setup.hosts = Some(format!("github.com:\n    api_host: {value}\n"));
            continue;
        }
        let value = value.replace("PROXY", &format!("127.0.0.1:{}", github.port));
        setup.env.insert((*name).into(), value);
    }
    let done = Machine::new(&setup).run(&binary(), &setup, &github).await;
    (done.unwrap(), github.proxied())
}

#[tokio::test]
async fn proxies_come_from_the_variables_that_name_them() {
    let cases: [(&[(&str, &str)], &str); 9] = [
        (&[("HTTPS_PROXY", "http://PROXY")], "http api.invalid:443"),
        (&[("HTTPS_PROXY", "PROXY")], "http api.invalid:443"),
        (&[("https_proxy", "http://PROXY")], "http api.invalid:443"),
        (
            &[
                ("HTTPS_PROXY", "http://PROXY"),
                ("https_proxy", "http://127.0.0.1:1"),
            ],
            "http api.invalid:443",
        ),
        (
            &[("HTTPS_PROXY", "http://us%20er:p%40ss@PROXY")],
            "http api.invalid:443 Basic dXMgZXI6cEBzcw==",
        ),
        (
            &[("HTTPS_PROXY", "socks5://PROXY")],
            "socks5 api.invalid:443",
        ),
        (
            &[("HTTPS_PROXY", "socks5h://PROXY")],
            "socks5 api.invalid:443",
        ),
        (
            &[("HTTPS_PROXY", "socks5://user:pass@PROXY")],
            "socks5 user pass api.invalid:443",
        ),
        (
            &[
                ("HTTPS_PROXY", "http://PROXY"),
                ("ALL_PROXY", "http://127.0.0.1:1"),
                ("NO_PROXY", "example.com"),
            ],
            "http api.invalid:443",
        ),
    ];
    for (variables, want) in cases {
        let (done, proxied) = through(variables).await;
        assert_eq!(done.status, Some(0), "{variables:?} {}", done.stderr);
        assert_eq!(proxied, [want], "{variables:?}");
    }
}

#[tokio::test]
async fn other_settings_name_no_proxy() {
    // The proxy that would be used in their place refuses, so nothing leaves this
    // machine.
    let dead = "http://127.0.0.1:1";
    for other in ["ALL_PROXY", "all_proxy", "HTTP_PROXY", "http_proxy"] {
        let (done, proxied) = through(&[(other, "http://PROXY"), ("HTTPS_PROXY", dead)]).await;
        assert_eq!(done.status, Some(1), "{other}");
        assert!(proxied.is_empty(), "{other} {proxied:?}");
        // Loopback addresses have no proxy, so this run finds nothing listening there.
        let (done, proxied) = through(&[(other, "http://PROXY"), ("HOST", "127.0.0.2")]).await;
        assert_eq!(done.status, Some(1), "{other}");
        assert!(proxied.is_empty(), "{other} {proxied:?}");
    }
}

/// Run a shell line in which $TOOL is the binary.
async fn shell(line: &str, setup: &Setup, github: &GitHub) -> Outcome {
    let mut setup = setup.clone();
    setup
        .env
        .insert("TOOL".into(), binary().display().to_string());
    setup.args = vec!["-c".into(), line.into()];
    Machine::new(&setup)
        .run("/bin/sh".as_ref(), &setup, github)
        .await
        .unwrap()
}

#[tokio::test]
async fn an_ignored_child_signal_keeps_exit_statuses() {
    let mut setup = setup(&[]);
    setup.token.clear();
    setup.gh = Some("echo ghtok".into());
    setup.env.insert("AGENT".into(), "1".into());
    let github = GitHub::start(vec![Route::new("issues(first: 100", 200, "{}")]).await;
    // Shells do not pass on an ignored SIGCHLD, so env sets it.
    let line = r#"exec env --ignore-signal=CHLD "$TOOL" issue list --all-projects"#;
    let done = shell(line, &setup, &github).await;
    assert_eq!((done.status, done.stderr.as_str()), (Some(0), ""));
    let sent = &github.requests()[0]["headers"]["authorization"];
    assert_eq!(sent, "token ghtok");
}

#[tokio::test]
async fn a_low_limit_on_open_files_is_raised_for_the_run_alone() {
    let mut setup = setup(&[]);
    setup.env.insert("AGENT".into(), "1".into());
    let routes = || vec![Route::new("issues(first: 100", 200, "{}")];
    let github = GitHub::start(routes()).await;
    let line = r#"ulimit -Sn 8; exec "$TOOL" issue list --all-projects"#;
    let done = shell(line, &setup, &github).await;
    assert_eq!((done.status, done.stderr.as_str()), (Some(0), ""));

    setup.token.clear();
    setup.gh = Some("ulimit -Sn >> \"$root/gh.log\"; echo ghtok".into());
    let github = GitHub::start(routes()).await;
    let done = shell(&line.replace(" 8;", " 16;"), &setup, &github).await;
    assert_eq!((done.status, done.stderr.as_str()), (Some(0), ""));
    assert!(done.gh.ends_with("\n16\n"), "{}", done.gh);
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

#[test]
fn a_partly_published_release_can_be_published_again() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    for i in 0..6 {
        std::fs::write(at(&format!("{i}.tar.gz")), "x").unwrap();
        std::fs::write(at(&format!("{i}.zip")), "x").unwrap();
    }
    std::fs::write(at("notes"), "Notes").unwrap();
    let publish = || {
        std::process::Command::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/scripts/publish-release.sh"
        ))
        .args(["o/r", "v1", "notes"])
        .current_dir(&dir)
        .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
        .status()
        .unwrap()
        .success()
    };
    // The first upload stops partway. GitHub refuses a second release of a tag.
    let gh = r#"#!/bin/sh
case "$2" in
view) [ -e release ] ;;
create) [ ! -e release ] && touch release ;;
upload) [ -e tried ] && case "$*" in *checksums.txt*--clobber*) touch uploaded ;; esac || { touch tried; exit 1; } ;;
edit) [ -e uploaded ] && case "$*" in *--draft=false*) touch published ;; esac ;;
esac
"#;
    support::script(&at("gh"), gh);
    assert!(!publish());
    assert!(!at("published").exists());
    assert!(publish() && at("published").exists());
    // Publishing a finished release again changes nothing.
    assert!(publish());
    let sums = std::fs::read_to_string(at("checksums.txt")).unwrap();
    assert_eq!(sums.lines().count(), 12);
    std::fs::remove_file(at("0.zip")).unwrap();
    assert!(!publish());
}
