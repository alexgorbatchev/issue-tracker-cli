//! What replaying recorded runs cannot show: waits between requests, long listings,
//! and text too long for a command line.

use super::*;
use crate::{
    error::Error,
    github::fake::{GitHub, Route, Waits, recorded_pause, route},
};
use serde_json::json;
use std::time::Duration;

struct Scratch {
    client: Client,
    github: Arc<GitHub>,
    waits: Waits,
    _cache: tempfile::TempDir,
}

fn scratch(routes: impl IntoIterator<Item = Route>) -> Scratch {
    let cache = tempfile::tempdir().unwrap();
    let github = GitHub::new(routes);
    let mut client = Client::new(Options {
        repo: Repo::parse("o/tracker").unwrap(),
        cache_dir: cache.path().to_path_buf(),
        require_private: false,
        account: None,
        transport: Some(github.clone()),
        token: Some("tok".into()),
        cancel: Cancel::default(),
    })
    .unwrap();
    let waits = Waits::default();
    client.plain.limited.pause = recorded_pause(&waits);
    client.api.limited.pause = recorded_pause(&waits);
    Scratch {
        client,
        github,
        waits,
        _cache: cache,
    }
}

fn metadata() -> Vec<Route> {
    let repository = json!({
        "id": "R", "isPrivate": true, "owner": {"id": "O"},
        "defaultBranchRef": {"target": {"oid": "s"}},
        "labels": {"nodes": [{"id": "L1", "name": "repo:go-tui", "description": "o/go-tui"}]},
        "projectsV2": {"nodes": [{"id": "B1", "title": "go-tui", "url": "https://b/1",
            "field": {"id": "F", "options": [{"id": "t", "name": "Todo"}]}}]},
    });
    vec![
        route(
            "labels(first: 100, query",
            json!({"data": {"repository": repository}}).to_string(),
        ),
        route("r0: repository", r#"{"data":{"r0":{"isPrivate":true}}}"#),
    ]
}

fn issues(private: bool, authors: &[&str]) -> Route {
    let nodes: Vec<_> = authors
        .iter()
        .enumerate()
        .map(|(i, author)| {
            json!({"id": format!("S{}", i + 1), "number": i + 1, "author": {"login": author},
                "state": "OPEN", "comments": {"nodes": []}})
        })
        .collect();
    let repository = json!({"isPrivate": private, "issues": {"nodes": nodes}});
    route(
        "issues(states: OPEN, first: 100",
        json!({"data": {"repository": repository}}).to_string(),
    )
}

fn transfers(numbers: &[i64]) -> Vec<Route> {
    let mut routes: Vec<_> = numbers
        .iter()
        .map(|number| {
            let issue = json!({"id": format!("T{number}"), "number": number});
            route(
                "transferIssue(input",
                json!({"data": {"transferIssue": {"issue": issue}}}).to_string(),
            )
            .once()
        })
        .collect();
    routes.push(route(
        "item: addProjectV2ItemById",
        r#"{"data":{"item":{"item":{"id":"ITEM"}}}}"#,
    ));
    routes.push(route("updateProjectV2ItemFieldValue", r#"{"data":{}}"#));
    routes
}

fn import() -> ImportOptions {
    ImportOptions {
        repo: Repo::parse("o/go-tui").unwrap(),
        authors: Vec::new(),
        dry_run: false,
        limit: 0,
    }
}

fn count(github: &GitHub, text: &str) -> usize {
    let requests = github.requests();
    let found = requests
        .iter()
        .filter(|request| request.description.contains(text));
    found.count()
}

#[tokio::test]
async fn imports_move_trusted_issues_and_pace_themselves() {
    let mut routes = metadata();
    routes.push(issues(false, &["o", "stranger", "o"]));
    routes.push(route(
        "query($id: ID!)",
        r#"{"data":{"node":{"state":"OPEN","author":{"login":"O"}}}}"#,
    ));
    routes.extend(transfers(&[71, 72]));
    let run = scratch(routes);
    let mut moves = Vec::new();
    let result = run
        .client
        .import_issues(&import(), |from, to| {
            moves.push((from, to));
            Ok(())
        })
        .await
        .unwrap();
    let want = ImportResult {
        moved: 2,
        remaining: 0,
        skipped: 1,
    };
    assert_eq!((result, moves), (want, vec![(1, 71), (3, 72)]));
    assert_eq!(*run.waits.lock().unwrap(), [Duration::from_secs(32)]);
    let requests = run.github.requests();
    let moved: Vec<_> = requests
        .iter()
        .filter(|request| request.description.contains("transferIssue(input"))
        .map(|request| request.variables["issue"].as_str().unwrap())
        .collect();
    assert_eq!(moved, ["S1", "S3"]);
}

#[tokio::test]
async fn an_issue_that_stopped_qualifying_stays() {
    let mut routes = metadata();
    routes.push(issues(false, &["o", "o"]));
    routes.push(
        route(
            "query($id: ID!)",
            r#"{"data":{"node":{"state":"OPEN","author":{"login":"stranger"}}}}"#,
        )
        .once(),
    );
    routes.push(route("query($id: ID!)", r#"{"data":{"node":null}}"#));
    let run = scratch(routes);
    let result = run
        .client
        .import_issues(&import(), |_, _| Ok(()))
        .await
        .unwrap();
    assert_eq!((result.moved, result.remaining, result.skipped), (0, 0, 2));
}

#[tokio::test]
async fn imports_stop_where_they_fail() {
    let routes = || {
        let mut routes = metadata();
        routes.push(issues(true, &["o", "o"]));
        routes.extend(transfers(&[71, 72]));
        routes
    };

    let run = scratch(routes());
    let error = run
        .client
        .import_issues(&import(), |_, _| Err(Error::message("boom")))
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "boom");
    // The issue is filed before its move is reported.
    assert_eq!(count(&run.github, "updateProjectV2ItemFieldValue"), 1);

    let run = scratch(routes());
    run.client.plain.limited.cancel.cancel("stop");
    let error = run
        .client
        .import_issues(&import(), |_, _| Ok(()))
        .await
        .unwrap_err();
    assert!(error.to_string().ends_with(": stop"), "{error}");
    assert_eq!(run.github.count(), 0);

    let run = scratch(routes());
    let cancel = run.client.plain.limited.cancel.clone();
    let error = run
        .client
        .import_issues(&import(), |_, _| {
            cancel.cancel("stop");
            Ok(())
        })
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "context canceled");
    assert_eq!(count(&run.github, "transferIssue(input"), 1);
}

const BOUNDARY: &str = "2026-03-04T05:06:07Z";

fn search(first: usize, size: usize, total: usize, next: bool, created: &str) -> Route {
    let nodes: Vec<_> = (first..first + size)
        .map(|number| {
            json!({"id": format!("I{number}"), "number": number, "title": "t",
                "state": "OPEN", "createdAt": created})
        })
        .collect();
    let body = json!({"data": {"repository": {"isPrivate": true}, "search": {
        "issueCount": total, "nodes": nodes,
        "pageInfo": {"hasNextPage": next, "endCursor": format!("c{first}")}}}});
    route("search(query: $search", body.to_string()).once()
}

/// Ten pages, which is all GitHub serves of one query.
fn capped(total: usize) -> Vec<Route> {
    (0..10)
        .map(|page| search(page * 100 + 1, 100, total, page < 9, BOUNDARY))
        .collect()
}

fn searching() -> ListOptions {
    ListOptions {
        search: "crash".into(),
        ..ListOptions::default()
    }
}

#[tokio::test]
async fn listings_continue_past_the_search_cap() {
    let mut routes = capped(1003);
    // GitHub repeats the boundary ticket because created:>= includes its second.
    routes.push(search(1000, 4, 1003, false, "2026-03-04T05:06:08Z"));
    let run = scratch(routes);
    let listing = run.client.list_tickets(&searching()).await.unwrap();
    let mut numbers: Vec<_> = listing.tickets.iter().map(|ticket| ticket.number).collect();
    assert_eq!((numbers.len(), listing.total), (1003, 1003));
    numbers.dedup();
    assert_eq!(numbers.len(), 1003);
    let requests = run.github.requests();
    assert_eq!(requests.len(), 11);
    assert_eq!(
        requests[10].variables["search"],
        format!("repo:o/tracker is:issue sort:created-asc is:open created:>={BOUNDARY} crash")
    );
    assert!(requests[10].variables["after"].is_null());
    assert_eq!(requests[1].variables["after"], "c1");
}

#[tokio::test]
async fn listings_stop_at_the_cap_when_nothing_is_past_it() {
    let run = scratch(capped(1000));
    let listing = run.client.list_tickets(&searching()).await.unwrap();
    assert_eq!((listing.tickets.len(), run.github.count()), (1000, 10));
    // The total of the first page counts every match.
    let mut routes = capped(1003);
    routes.push(search(1000, 4, 4, false, BOUNDARY));
    let run = scratch(routes);
    let limited = ListOptions {
        limit: 1001,
        ..searching()
    };
    let listing = run.client.list_tickets(&limited).await.unwrap();
    assert_eq!((listing.tickets.len(), listing.total), (1001, 1003));
}

#[tokio::test]
async fn a_second_with_too_many_tickets_is_refused() {
    let mut routes = capped(2500);
    routes.extend((0..10).map(|page| search(page * 100 + 1, 100, 2500, page < 9, BOUNDARY)));
    let run = scratch(routes);
    let error = run.client.list_tickets(&searching()).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        format!(
            "listing tickets: more than 1000 tickets were created at {BOUNDARY}: search cannot page past them"
        )
    );
}

#[tokio::test]
async fn long_text_is_refused_before_any_request() {
    let long = "é".repeat(65537);
    let refused =
        "body is 65537 characters, over GitHub's 65536: attach long output as a file with --attach";
    let run = scratch([]);
    let client = &run.client;
    let body = Some(long.clone());
    let results = [
        client.add_comment(1, &long, &[]).await,
        client
            .edit_ticket(
                1,
                &EditOptions {
                    body,
                    ..EditOptions::default()
                },
            )
            .await,
        client
            .create_ticket(&CreateOptions {
                body: long.clone(),
                ..CreateOptions::default()
            })
            .await
            .map(drop),
        client.untake_handoff(1, &long).await.map(drop),
    ];
    for result in results {
        assert_eq!(result.unwrap_err().to_string(), refused);
    }
    assert_eq!(run.github.count(), 0);

    let run = scratch([
        route(
            "n1: issue(number: 1)",
            r#"{"data":{"repository":{"n1":{"id":"I1"}}}}"#,
        ),
        route("addComment", r#"{"data":{}}"#),
    ]);
    let fits = "é".repeat(65536);
    run.client.add_comment(1, &fits, &[]).await.unwrap();

    let run = scratch(metadata());
    let error = run
        .client
        .drop_handoff("go-tui", &long, false)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), refused);
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("run.log").display().to_string();
    std::fs::write(&file, "x").unwrap();
    let run = scratch([
        route("releases/tags", r#"{"id":5}"#),
        route(
            "POST uploads.github.com",
            r#"{"browser_download_url":"https://x/y"}"#,
        )
        .status(201),
    ]);
    let error = run.client.add_comment(1, &fits, &[file]).await.unwrap_err();
    assert!(error.to_string().starts_with("body is 65"), "{error}");
}
