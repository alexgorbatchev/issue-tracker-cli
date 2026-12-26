//! What replaying recorded runs cannot show: waits between requests, long listings,
//! and text too long for a command line.

use super::*;
use crate::{
    error::Error,
    github::fake::{GitHub, Route, Waits, recorded_pause, route},
};
use serde_json::json;
use std::time::Duration;

#[tokio::test]
async fn inspection_reads_every_page_of_open_relationships_in_both_directions() {
    let nodes: Vec<_> = (11..=110)
        .map(|number| json!({"number": number, "state": "OPEN"}))
        .collect();
    let first = json!({"data":{"repository":{"isPrivate":true,
        "n1":{"number":1,
            "labels":{"nodes":[{"name":"first"}],"pageInfo":{"hasNextPage":true,"endCursor":"more labels"}},
            "blockedBy":{"nodes":nodes,"pageInfo":{"hasNextPage":true,"endCursor":"dependencies"}},
            "blocking":{"nodes":nodes,"pageInfo":{"hasNextPage":true,"endCursor":"dependents"}}
        },
        "n2":{"number":2,"blocking":{"nodes":[],"pageInfo":{"hasNextPage":false,"endCursor":null}}}
    }}});
    let next = json!({"data":{"repository":{"isPrivate":true,"issue":{
        "labels":{"nodes":[{"name":"repo:go-tui"},{"name":"last"}]},
        "blockedBy":{"nodes":[{"number":111,"state":"CLOSED"},{"number":112,"state":"OPEN"}]},
        "blocking":{"nodes":[{"number":113,"state":"OPEN"}],
            "pageInfo":{"hasNextPage":true,"endCursor":"next"}}
    }}}});
    let last = json!({"data":{"repository":{"isPrivate":true,"issue":{
        "blocking":{"nodes":[{"number":114,"state":"CLOSED"},{"number":115,"state":"OPEN"}]}
    }}}});
    let run = scratch(metadata().into_iter().chain([
        route("n2: issue", first.to_string()),
        route("dependencies", next.to_string()),
        route("next", last.to_string()),
    ]));
    run.client.metadata().await.unwrap();
    let warm = run.github.count();
    let details = run.client.inspect_tickets(&[2, 1, 2]).await.unwrap();
    assert_eq!(details.len(), 2);
    assert_eq!(details[0].ticket.number, 2);
    assert!(details[0].blocking.is_empty());
    assert_eq!(details[1].ticket.project.as_deref(), Some("go-tui"));
    assert_eq!(details[1].ticket.labels, ["first", "last"]);
    let first_page = 11..=110;
    assert_eq!(
        details[1].ticket.blockers,
        first_page.clone().chain([112]).collect::<Vec<_>>()
    );
    assert_eq!(
        details[1].blocking,
        first_page.chain([113, 115]).collect::<Vec<_>>()
    );
    let requests = &run.github.requests()[warm..];
    assert_eq!(requests.len(), 3);
    for field in ["blockedBy", "blocking"] {
        assert!(
            requests[0]
                .description
                .contains(&format!("{field}(first: 100)"))
        );
    }
    assert!(requests[1].description.contains("dependents"));
    assert!(requests[1].description.contains("more labels"));
    assert!(!requests[2].description.contains("labels"));
    assert!(!requests[2].description.contains("blockedBy"));
    assert_eq!(requests[2].variables["number"], 1);
}

#[test]
fn readiness_and_epic_closure_use_the_count_of_all_open_dependencies() {
    let mut value = json!({
        "number":1,"state":"OPEN","labels":{"nodes":[{"name":"repo:test"}]},
        "blockedBy":{"nodes":[{"number":10,"state":"CLOSED"}]},
        "issueDependenciesSummary":{"blockedBy":1}
    });
    let ticket = |v: &serde_json::Value| {
        serde_json::from_value::<ticket::TicketNode>(v.clone())
            .unwrap()
            .ticket()
    };
    assert!(!ticket(&value).is_ready());
    value["issueDependenciesSummary"]["blockedBy"] = json!(0);
    assert!(ticket(&value).is_ready());
    let parent = json!({"number":2,"state":"OPEN","issueDependenciesSummary":{"blockedBy":1}});
    value["parent"] = parent.clone();
    assert!(!ticket(&value).is_ready());
    value["parent"] = json!({"number":3,"state":"OPEN","parent":parent});
    assert!(!ticket(&value).is_ready());
    value["parent"]["parent"]["state"] = json!("CLOSED");
    assert!(ticket(&value).is_ready());
    value["labels"]["nodes"] = json!([{"name":"repo:test"},{"name":"epic"}]);
    value["subIssueStates"] = json!({"nodes":[{"state":"CLOSED"}]});
    assert!(ticket(&value).is_closable());
    value["issueDependenciesSummary"]["blockedBy"] = json!(1);
    assert!(!ticket(&value).is_closable());
}

#[tokio::test]
async fn inspection_returns_an_error_if_an_unfinished_page_is_missing() {
    let run = scratch([
        route(
            "n1: issue",
            json!({"data":{"repository":{"isPrivate":true,
                "n1":{"labels":{"nodes":[],"pageInfo":{"hasNextPage":true,"endCursor":"missing"}}}
            }}})
            .to_string(),
        ),
        route(
            "missing",
            json!({"data":{"repository":{"isPrivate":true,"issue":{}}}}).to_string(),
        ),
    ]);
    let error = run.client.inspect_tickets(&[1]).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("labels on ticket #1: missing page")
    );
    assert_eq!(run.github.count(), 2);
}

#[tokio::test]
async fn inspection_rejects_a_page_that_cannot_advance() {
    let page = json!({"blocking":{"nodes":[],"pageInfo":{"hasNextPage":true,"endCursor":"stuck"}}});
    let run = scratch([
        route(
            "n1: issue",
            json!({"data":{"repository":{"isPrivate":true,"n1":page}}}).to_string(),
        ),
        route(
            "stuck",
            json!({"data":{"repository":{"isPrivate":true,"issue":page}}}).to_string(),
        )
        .once(),
    ]);
    let error = run.client.inspect_tickets(&[1]).await.unwrap_err();
    assert!(error.to_string().contains("blocking"));
    assert_eq!(run.github.count(), 2);
}

struct Scratch {
    client: Client,
    github: Arc<GitHub>,
    waits: Waits,
    _cache: tempfile::TempDir,
}

fn scratch(routes: impl IntoIterator<Item = Route>) -> Scratch {
    scratch_as(routes, None, None)
}

/// A scratch client that runs as `account` with `agent` as the agent account.
fn scratch_as(
    routes: impl IntoIterator<Item = Route>,
    account: Option<&str>,
    agent: Option<&str>,
) -> Scratch {
    let cache = tempfile::tempdir().unwrap();
    let github = GitHub::new(routes);
    let mut client = Client::new(Options {
        repo: Repo::parse("o/tracker").unwrap(),
        cache_dir: cache.path().to_path_buf(),
        require_private: false,
        account: account.map(str::to_owned),
        agent_account: agent.map(str::to_owned),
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
async fn an_unconfirmed_create_is_reconciled_without_submitting_again() {
    let ref_post = "POST api.github.com/repos/o/tracker/git/refs";
    let issue_create = "createIssue(input";
    let issue_read = "issues(first: 100, labels: [$label]";
    let empty = r#"{"data":{"repository":{"issues":{"nodes":[]}}}}"#;
    let options = CreateOptions {
        project: "go-tui".into(),
        title: "Crash on startup".into(),
        body: "The scanner crashes".into(),
        ..CreateOptions::default()
    };
    let run = scratch(metadata().into_iter().chain([
        route(ref_post, "{}").status(201),
        route(issue_create, r#"{"data":{"createIssue":{"issue":null}}}"#),
        route(issue_read, empty),
    ]));
    let error = run
        .client
        .create_ticket(&options)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("ticket creation was not confirmed"),
        "{error}"
    );
    assert!(!error.contains("#0"), "{error}");
    let requests = run.github.requests();
    assert_eq!(requests.len(), 5);
    let body = requests[3].variables["input"]["body"].as_str().unwrap();
    assert!(body.starts_with("The scanner crashes\n\n"));
    let ref_body = &requests[2].body;
    let reference: Value = serde_json::from_str(ref_body).unwrap();
    let key = reference["ref"]
        .as_str()
        .unwrap()
        .strip_prefix("refs/ticket-creates/")
        .unwrap();
    assert!(body.ends_with(&format!("<!-- issue-tracker:create:{key} -->")));

    let visible = json!({"data": {"repository": {"issues": {"nodes": [
        {"id": "OTHER", "number": 51, "url": "https://t/51", "title": options.title, "state": "OPEN", "body": "The scanner crashes"},
        {"id": "I52", "number": 52, "url": "https://t/52", "title": "Other finding", "state": "OPEN", "body": body},
        {"id": "I50", "number": 50, "url": "https://t/50", "title": options.title, "state": "OPEN", "body": body}
    ]}}}})
    .to_string();
    for response in [
        route(issue_create, "{}").status(502),
        route(
            issue_create,
            r#"{"data":{"createIssue":{"issue":{"number":0,"id":"I0","url":"https://t/0"}}}}"#,
        ),
        route(
            issue_create,
            r#"{"data":null,"errors":[{"type":"NOT_FOUND","message":"gone"}]}"#,
        ),
    ] {
        let recovered = scratch(metadata().into_iter().chain([
            route(ref_post, "{}").status(201),
            response,
            route(issue_read, visible.clone()),
            route(
                "addProjectV2ItemById",
                r#"{"data":{"addProjectV2ItemById":{"item":{"id":"B50"}}}}"#,
            ),
            route("updateProjectV2ItemFieldValue", r#"{"data":{}}"#),
        ]));
        let ticket = recovered.client.create_ticket(&options).await.unwrap();
        assert_eq!(ticket.number, 50);
        let requests = recovered.github.requests();
        assert_eq!(requests.len(), 7);
        assert_eq!(requests[5].variables["content"], "I50");
        assert_eq!(
            requests
                .iter()
                .filter(|r| r.description.contains(issue_create))
                .count(),
            1
        );
    }

    let rejected = scratch(
        metadata().into_iter().chain([
            route(ref_post, "{}").status(201),
            route(issue_create, "{}").status(401),
            route(
                "DELETE api.github.com/repos/o/tracker/git/refs/ticket-creates/",
                "",
            )
            .status(204),
        ]),
    );
    let error = rejected
        .client
        .create_ticket(&options)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("HTTP 401"), "{error}");
    assert_eq!(rejected.github.count(), 5);
    assert!(rejected.github.requests()[4].description.ends_with(key));

    let retry = scratch(metadata().into_iter().chain([
        route(ref_post, r#"{"message":"Reference already exists"}"#).status(422),
        route(issue_read, empty).once(),
        route(issue_read, "{}").status(500).once(),
        route(issue_read, visible.replace("Other finding", &options.title)).once(),
        route(issue_read, visible.replace("OPEN", "CLOSED")).once(),
        route(issue_read, visible),
    ]));
    let retry_options = CreateOptions {
        title: "  Crash on startup ".into(),
        body: "More details".into(),
        ..options
    };
    for expected in [
        "no matching ticket is visible",
        "checking whether the ticket was created",
        "multiple tickets match",
        "ticket #50 already exists and is not open",
        "ticket #50 already exists",
    ] {
        let error = retry
            .client
            .create_ticket(&retry_options)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains(expected), "{error}");
    }
    let requests = retry.github.requests();
    assert_eq!(requests.len(), 12);
    for pair in requests[2..].as_chunks::<2>().0 {
        assert_eq!(pair[0].body, *ref_body);
        assert!(pair[1].description.contains(issue_read));
    }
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

const READ_AGENT: &str = "query($agent: String!)";
const GRANT_ROUTE: &str = "grant: updateProjectV2Collaborators";

fn agent_fields(viewer: &str) -> String {
    json!({"data": {"viewer": {"login": viewer}, "agent": {"id": "U9"}}}).to_string()
}

/// The routes a registration of o/new, which has no label or board yet, reads and writes.
fn new_project(viewer: &str) -> Vec<Route> {
    let mut routes = metadata();
    routes.extend([
        route(
            "label(name: $label)",
            r#"{"data":{"repository":{"label":null}}}"#,
        ),
        route(
            "{ description url }",
            json!({"data": {"repository": {"description": "d", "url": "https://github.com/o/new"},
                "viewer": {"login": viewer}, "agent": {"id": "U9"}}})
            .to_string(),
        ),
        route(
            "createProjectV2(input",
            r#"{"data":{"createProjectV2":{"projectV2":{"id":"B9","url":"https://b/9","field":{"id":"F9"}}}}}"#,
        ),
        route(
            "columns: updateProjectV2Field",
            r#"{"data":{"columns":{"projectV2Field":{"options":[{"id":"t","name":"Todo"}]}}}}"#,
        ),
        route(
            "createLabel(input",
            r#"{"data":{"createLabel":{"label":{"id":"L9"}}}}"#,
        ),
    ]);
    routes
}

fn sent<'a>(requests: &'a [crate::github::fake::Recorded], text: &str) -> Vec<&'a Value> {
    let found = requests
        .iter()
        .filter(|request| request.description.contains(text));
    found.map(|request| &request.variables).collect()
}

#[tokio::test]
async fn registering_a_project_gives_the_agent_account_write_access() {
    let run = scratch_as(new_project("owner"), None, Some("bot"));
    let project = run
        .client
        .add_project(&Repo::parse("o/new").unwrap())
        .await
        .unwrap();
    assert_eq!(
        (project.board_id.as_str(), project.label_id.as_str()),
        ("B9", "L9")
    );
    let requests = run.github.requests();
    // The agent is read with the repository and granted with the board's columns, so
    // sharing the board costs no request of its own.
    assert_eq!(requests.len(), 9);
    assert_eq!(sent(&requests, "{ description url }")[0]["agent"], "bot");
    let configured = sent(&requests, "columns: updateProjectV2Field");
    assert_eq!(
        (&configured[0]["board"], &configured[0]["agent"]),
        (&json!("B9"), &json!("U9"))
    );
    assert!(
        requests
            .iter()
            .any(|request| request.description.contains("role: WRITER")
                && request.description.contains("columns:"))
    );
}

#[tokio::test]
async fn repeating_a_registration_repairs_the_agent_accounts_access() {
    let mut routes = metadata();
    routes.push(route(READ_AGENT, agent_fields("owner")));
    routes.push(route(GRANT_ROUTE, r#"{"data":{}}"#));
    let run = scratch_as(routes, Some("owner"), Some("bot"));
    let project = run
        .client
        .add_project(&Repo::parse("o/go-tui").unwrap())
        .await
        .unwrap();
    assert_eq!(project.board_id, "B1");
    let requests = run.github.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(sent(&requests, READ_AGENT)[0]["agent"], "bot");
    assert_eq!(
        sent(&requests, GRANT_ROUTE)[0],
        &json!({"board": "B1", "agent": "U9"})
    );
}

#[tokio::test]
async fn no_access_is_granted_without_another_agent_account() {
    // No agent account: the registration reads and writes exactly what it did before.
    let run = scratch_as(new_project("owner"), None, None);
    run.client
        .add_project(&Repo::parse("o/new").unwrap())
        .await
        .unwrap();
    let requests = run.github.requests();
    assert_eq!(requests.len(), 9);
    assert!(
        sent(&requests, "{ description url }")[0]
            .get("agent")
            .is_none()
    );
    assert!(
        requests
            .iter()
            .all(|request| !request.description.contains("viewer")
                && !request.description.contains("updateProjectV2Collaborators"))
    );

    // The agent account runs the registration by name: nothing to read or grant.
    let run = scratch_as(metadata(), Some("Bot"), Some("bot"));
    run.client
        .add_project(&Repo::parse("o/go-tui").unwrap())
        .await
        .unwrap();
    assert_eq!(run.github.count(), 2);

    // gh's active login turns out to be the agent account.
    let run = scratch_as(new_project("BOT"), None, Some("bot"));
    run.client
        .add_project(&Repo::parse("o/new").unwrap())
        .await
        .unwrap();
    let requests = run.github.requests();
    assert!(
        sent(&requests, "columns: updateProjectV2Field")[0]
            .get("agent")
            .is_none()
    );
    assert!(
        requests
            .iter()
            .all(|request| !request.description.contains("updateProjectV2Collaborators"))
    );

    let mut routes = metadata();
    routes.push(route(READ_AGENT, agent_fields("bot")));
    let run = scratch_as(routes, None, Some("bot"));
    run.client
        .add_project(&Repo::parse("o/go-tui").unwrap())
        .await
        .unwrap();
    assert_eq!(run.github.count(), 3);
}

#[tokio::test]
async fn an_unknown_agent_account_is_refused_before_anything_is_written() {
    let unknown = json!({"data": {"viewer": {"login": "owner"}, "agent": null}, "errors": [
        {"type": "NOT_FOUND", "path": ["agent"], "message": "Could not resolve to a User with the login of 'ghost'."}]})
    .to_string();
    let refused = "agent_account ghost is not a GitHub user: correct agent_account in config.toml or ISSUE_TRACKER_AGENT_ACCOUNT";

    let mut routes = metadata();
    routes.push(route(READ_AGENT, unknown.clone()));
    let run = scratch_as(routes, None, Some("ghost"));
    let error = run
        .client
        .add_project(&Repo::parse("o/go-tui").unwrap())
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), refused);
    assert_eq!(run.github.count(), 3);

    let mut routes = metadata();
    routes.push(route(
        "label(name: $label)",
        r#"{"data":{"repository":{"label":null}}}"#,
    ));
    let mut repository: Value = serde_json::from_str(&unknown).unwrap();
    repository["data"]["repository"] = json!({"description": "d", "url": "u"});
    routes.push(route("{ description url }", repository.to_string()));
    let run = scratch_as(routes, None, Some("ghost"));
    let error = run
        .client
        .add_project(&Repo::parse("o/new").unwrap())
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), refused);
    let requests = run.github.requests();
    assert!(
        requests
            .iter()
            .all(|request| !request.description.contains("mutation"))
    );

    // A user GitHub returns without an ID is no more usable.
    let mut routes = metadata();
    routes.push(route(
        READ_AGENT,
        r#"{"data":{"viewer":{"login":"owner"},"agent":{}}}"#,
    ));
    let run = scratch_as(routes, None, Some("ghost"));
    let error = run
        .client
        .add_project(&Repo::parse("o/go-tui").unwrap())
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), refused);
}

#[tokio::test]
async fn a_failed_grant_fails_the_registration() {
    let mut routes = metadata();
    routes.push(route(READ_AGENT, agent_fields("owner")));
    routes.push(route(
        GRANT_ROUTE,
        r#"{"errors":[{"type":"FORBIDDEN","message":"no"}]}"#,
    ));
    let run = scratch_as(routes, None, Some("bot"));
    let error = run
        .client
        .add_project(&Repo::parse("o/go-tui").unwrap())
        .await
        .unwrap_err();
    assert!(
        error.to_string().starts_with("granting board access: "),
        "{error}"
    );

    let mut routes = metadata();
    routes.push(route(READ_AGENT, "{}").status(502));
    let run = scratch_as(routes, None, Some("bot"));
    let error = run
        .client
        .add_project(&Repo::parse("o/go-tui").unwrap())
        .await
        .unwrap_err();
    assert!(
        error.to_string().starts_with("reading agent account: "),
        "{error}"
    );
}

#[tokio::test]
async fn registering_a_component_shares_its_repositorys_board() {
    let mut routes = metadata();
    routes.extend([
        route(
            "label(name: $label)",
            r#"{"data":{"repository":{"label":null}}}"#,
        ),
        route(READ_AGENT, agent_fields("owner")),
        route(GRANT_ROUTE, r#"{"data":{}}"#),
        route(
            "createProjectV2Field(input",
            r#"{"data":{"createProjectV2Field":{"projectV2Field":{"id":"C","options":[{"id":"c1","name":"docs"}]}}}}"#,
        ),
        route(
            "createLabel(input",
            r#"{"data":{"createLabel":{"label":{"id":"LD"}}}}"#,
        ),
    ]);
    let run = scratch_as(routes, None, Some("bot"));
    let repo = Repo::parse("o/go-tui").unwrap();
    let component = run
        .client
        .add_component(&repo, "site/docs", "")
        .await
        .unwrap();
    assert_eq!(component.name, "go-tui/docs");
    let requests = run.github.requests();
    assert_eq!(
        sent(&requests, GRANT_ROUTE),
        [&json!({"board": "B1", "agent": "U9"})]
    );
    // The grant comes after the label check and before anything else is written.
    let order: Vec<_> = requests
        .iter()
        .map(|request| request.description.as_str())
        .filter(|query| query.contains("mutation"))
        .collect();
    assert!(order[0].contains(GRANT_ROUTE), "{order:?}");

    // Repeating it repairs the access too.
    let mut routes = component_metadata();
    routes.push(route(READ_AGENT, agent_fields("owner")));
    routes.push(route(GRANT_ROUTE, r#"{"data":{}}"#));
    let run = scratch_as(routes, None, Some("bot"));
    run.client
        .add_component(&repo, "site/docs", "")
        .await
        .unwrap();
    assert_eq!(sent(&run.github.requests(), GRANT_ROUTE).len(), 1);
}

/// Metadata with go-tui's docs component registered and given its Component option.
fn component_metadata() -> Vec<Route> {
    let repository = json!({
        "id": "R", "isPrivate": true, "owner": {"id": "O"},
        "defaultBranchRef": {"target": {"oid": "s"}},
        "labels": {"nodes": [
            {"id": "L1", "name": "repo:go-tui", "description": "o/go-tui"},
            {"id": "LD", "name": "repo:go-tui/docs", "description": "o/go-tui:site/docs"}]},
        "projectsV2": {"nodes": [{"id": "B1", "title": "go-tui", "url": "https://b/1",
            "field": {"id": "F", "options": [{"id": "t", "name": "Todo"}]},
            "fields": {"nodes": [{"id": "C", "name": "Component",
                "options": [{"id": "c1", "name": "docs"}]}]}}]},
    });
    vec![
        route(
            "labels(first: 100, query",
            json!({"data": {"repository": repository}}).to_string(),
        ),
        route(
            "r0: repository",
            r#"{"data":{"r0":{"isPrivate":true},"r1":{"isPrivate":true}}}"#,
        ),
    ]
}

/// Metadata where go-tui is registered but its board is not visible.
fn boardless() -> Vec<Route> {
    let repository = json!({
        "id": "R", "isPrivate": true, "owner": {"id": "O"},
        "defaultBranchRef": {"target": {"oid": "s"}},
        "labels": {"nodes": [{"id": "L1", "name": "repo:go-tui", "description": "o/go-tui"}]},
        "projectsV2": {"nodes": []},
    });
    vec![
        route(
            "labels(first: 100, query",
            json!({"data": {"repository": repository}}).to_string(),
        ),
        route("r0: repository", r#"{"data":{"r0":{"isPrivate":true}}}"#),
        route(
            "open: search",
            r#"{"data":{"open":{"issueCount":2},"closed":{"issueCount":5}}}"#,
        ),
    ]
}

#[tokio::test]
async fn a_summary_of_a_project_without_a_board_reads_the_boards_again() {
    let run = scratch_as(boardless(), Some("bot"), None);
    let project = run.client.resolve_project("go-tui").await.unwrap();
    assert!(project.board_id.is_empty());
    // Metadata read during this run is not read again.
    let summary = run.client.project_summary(&project).await.unwrap();
    assert_eq!((summary.open, summary.closed), (2, 5));
    assert!(summary.project.board_url.is_empty());
    assert_eq!(run.github.count(), 3);
    assert_eq!(
        run.client.no_board(&summary.project).to_string(),
        "project go-tui is registered but its board is missing or inaccessible to GitHub account bot: ask the tracker owner to run issue-tracker project add o/go-tui, which recreates a missing board and gives the configured agent account Write access to it"
    );

    // A cache written before the board was shared is read again once.
    let github = GitHub::new({
        let mut routes = metadata();
        routes.push(route(
            "search(query: $search",
            r#"{"data":{"repository":{"isPrivate":true},"search":{"nodes":[]}}}"#,
        ));
        routes.push(route(
            "open: search",
            r#"{"data":{"open":{"issueCount":0},"closed":{"issueCount":0}}}"#,
        ));
        routes
    });
    let client = Client::new(Options {
        repo: Repo::parse("o/tracker").unwrap(),
        cache_dir: run._cache.path().to_path_buf(),
        require_private: false,
        account: Some("bot".into()),
        agent_account: None,
        transport: Some(github.clone()),
        token: Some("tok".into()),
        cancel: Cancel::default(),
    })
    .unwrap();
    let project = client.resolve_project("go-tui").await.unwrap();
    assert_eq!(github.count(), 0);
    let summary = client.project_summary(&project).await.unwrap();
    assert_eq!(summary.project.board_url, "https://b/1");
    assert_eq!(count(&github, "labels(first: 100, query"), 1);
}

const READ_MOVE: &str = "code: repository";
const MOVE: &str = "label0: updateLabel";
const GET_SLOT: &str = "GET api.github.com/repos/o/tracker/git/ref/";
const CREATE_SLOT: &str = "POST api.github.com/repos/o/tracker/git/refs";
const DELETE_SLOT: &str = "DELETE api.github.com/repos/o/tracker/git/refs/";

/// The routes of moving go-tui and its docs component to n/tui, where `slot` answers
/// the read of go-tui's handoff slot.
fn moving(slot: u16) -> Vec<Route> {
    let mut routes = component_metadata();
    routes[0] = routes[0].clone().once();
    // GitHub still lists the board under its old title after renaming it.
    let repository = json!({
        "id": "R", "isPrivate": true, "owner": {"id": "O"},
        "defaultBranchRef": {"target": {"oid": "s"}},
        "labels": {"nodes": [
            {"id": "L1", "name": "repo:n/tui", "description": "n/tui"},
            {"id": "LD", "name": "repo:n/tui/docs", "description": "n/tui:site/docs"}]},
        "projectsV2": {"nodes": [{"id": "B1", "title": "go-tui", "url": "https://b/1",
            "field": {"id": "F", "options": [{"id": "t", "name": "Todo"}]},
            "fields": {"nodes": [{"id": "C", "name": "Component",
                "options": [{"id": "c1", "name": "docs"}]}]}}]},
    });
    routes.extend([
        route(
            "labels(first: 100, query",
            json!({"data": {"repository": repository}}).to_string(),
        ),
        route(
            READ_MOVE,
            json!({"data": {"code": {"description": "TUI kit", "url": "https://github.com/n/tui"},
                "repository": {"label0": null, "label1": null}}})
            .to_string(),
        ),
        route(GET_SLOT, "{}").status(slot),
        route(CREATE_SLOT, "{}").status(201),
        route(DELETE_SLOT, "").status(204),
        route(MOVE, r#"{"data":{}}"#),
    ]);
    routes
}

#[tokio::test]
async fn moving_a_project_renames_its_labels_and_board_and_carries_its_handoff_slot() {
    let run = scratch(moving(200));
    let project = run
        .client
        .move_project("go-tui", &Repo::parse("n/tui").unwrap())
        .await
        .unwrap();
    assert_eq!(
        (
            project.name.as_str(),
            project.repo.as_str(),
            project.board_id.as_str()
        ),
        ("n/tui", "n/tui", "B1")
    );
    let requests = run.github.requests();
    // Metadata, the check, the slot's read, create, and delete, the move, and metadata.
    assert_eq!(requests.len(), 9);
    let read = sent(&requests, READ_MOVE)[0];
    assert_eq!(
        (
            &read["codeOwner"],
            &read["codeName"],
            &read["label0"],
            &read["label1"]
        ),
        (
            &json!("n"),
            &json!("tui"),
            &json!("repo:n/tui/docs"),
            &json!("repo:n/tui")
        )
    );
    let moved = sent(&requests, MOVE)[0];
    assert_eq!(
        moved,
        &json!({
            "board": "B1", "title": "n/tui", "description": "TUI kit\n\nhttps://github.com/n/tui",
            "id0": "LD", "name0": "repo:n/tui/docs", "registration0": "n/tui:site/docs",
            "id1": "L1", "name1": "repo:n/tui", "registration1": "n/tui",
        })
    );
    let mutation = requests
        .iter()
        .find(|r| r.description.contains(MOVE))
        .unwrap();
    // The project's own label is renamed last, so a repeat finds the project.
    assert!(mutation.description.find("label0:") < mutation.description.find("label1:"));
    assert!(
        requests
            .iter()
            .any(|r| r.description.ends_with("git/ref/handoffs/o/go-tui"))
    );
    let created = requests
        .iter()
        .find(|r| r.description.starts_with("POST api"))
        .unwrap();
    assert!(
        created.body.contains("refs/handoffs/n/tui"),
        "{}",
        created.body
    );
    assert!(
        requests
            .iter()
            .any(|r| r.description.ends_with("git/refs/handoffs/o/go-tui")
                && r.description.starts_with("DELETE"))
    );
    // The renamed board is cached under its new title, so the project keeps it.
    let cached = run.client.resolve_project("n/tui/docs").await.unwrap();
    assert_eq!(cached.board_id, "B1");
    assert_eq!(run.github.count(), 9);
}

#[tokio::test]
async fn moving_a_project_without_a_handoff_leaves_the_slots_alone() {
    let run = scratch(moving(404));
    run.client
        .move_project("go-tui", &Repo::parse("n/tui").unwrap())
        .await
        .unwrap();
    let requests = run.github.requests();
    // Metadata, the check, the slot's read, the move, and metadata.
    assert_eq!(requests.len(), 7);
    assert_eq!(
        count(&run.github, CREATE_SLOT) + count(&run.github, DELETE_SLOT),
        0
    );
}

#[tokio::test]
async fn a_repeated_move_keeps_a_slot_a_failed_move_already_created() {
    let mut routes = moving(200);
    let conflict = r#"{"message":"Reference already exists"}"#;
    for route in &mut routes {
        if route.matches == CREATE_SLOT {
            *route = route.clone().status(422);
            route.body = conflict.into();
        }
    }
    let run = scratch(routes);
    run.client
        .move_project("go-tui", &Repo::parse("n/tui").unwrap())
        .await
        .unwrap();
    assert_eq!(count(&run.github, DELETE_SLOT), 1);
}

#[tokio::test]
async fn a_move_is_refused_before_anything_is_written() {
    let exists = json!({"data": {"code": {"description": "", "url": "https://github.com/n/tui"},
        "repository": {"label0": null, "label1": {"id": "LX"}}}})
    .to_string();
    let missing = json!({"data": {"code": null}, "errors": [
        {"type": "NOT_FOUND", "path": ["code"], "message": "Could not resolve to a Repository."}]})
    .to_string();
    let cases: Vec<(&str, &str, Option<String>, &str)> = vec![
        (
            "go-tui/docs",
            "n/tui",
            None,
            "project \"go-tui/docs\" is a component, which follows its repository: move project go-tui",
        ),
        (
            "go-tui",
            "o/go-tui",
            None,
            "project \"go-tui\" is already registered for o/go-tui",
        ),
        (
            "go-tui",
            "n/tui",
            Some(exists),
            "label repo:n/tui already exists: rename or delete it on GitHub before moving the project",
        ),
        (
            "go-tui",
            "n/tui",
            Some(missing),
            "repository n/tui not found",
        ),
        (
            "ghost",
            "n/tui",
            None,
            "unknown project \"ghost\": register it with project add",
        ),
    ];
    for (name, repo, read, refused) in cases {
        let mut routes = component_metadata();
        if let Some(read) = read {
            routes.push(route(READ_MOVE, read));
        }
        let run = scratch(routes);
        let error = run
            .client
            .move_project(name, &Repo::parse(repo).unwrap())
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), refused);
        let requests = run.github.requests();
        assert!(
            requests
                .iter()
                .all(|r| !r.description.starts_with("mutation")
                    && !r.description.contains("api.github.com/repos")),
            "{name} {repo}"
        );
    }

    // A repository registered as another project, and a name another project holds.
    let repository = json!({
        "id": "R", "isPrivate": true, "owner": {"id": "O"},
        "defaultBranchRef": {"target": {"oid": "s"}},
        "labels": {"nodes": [
            {"id": "L1", "name": "repo:go-tui", "description": "o/go-tui"},
            {"id": "L2", "name": "repo:lib", "description": "o/lib"},
            {"id": "L3", "name": "repo:tui", "description": "x/tui"}]},
        "projectsV2": {"nodes": []},
    });
    for (repo, refused) in [
        ("o/lib", "project \"lib\" is already registered for o/lib"),
        ("o/tui", "project \"tui\" is already registered for x/tui"),
    ] {
        let run = scratch([
            route(
                "labels(first: 100, query",
                json!({"data": {"repository": repository}}).to_string(),
            ),
            route("r0: repository", r#"{"data":{}}"#),
        ]);
        let error = run
            .client
            .move_project("go-tui", &Repo::parse(repo).unwrap())
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), refused);
        assert_eq!(run.github.count(), 2);
    }
}

#[tokio::test]
async fn a_case_change_renames_no_label_onto_another() {
    let mut routes = metadata();
    routes.extend([
        route(
            READ_MOVE,
            r#"{"data":{"code":{"description":"","url":"https://github.com/o/Go-Tui"}}}"#,
        ),
        route(GET_SLOT, "{}").status(404),
        route("label0: updateLabel", r#"{"data":{}}"#),
    ]);
    let run = scratch(routes);
    run.client
        .move_project("go-tui", &Repo::parse("o/Go-Tui").unwrap())
        .await
        .unwrap();
    let requests = run.github.requests();
    let read = requests
        .iter()
        .find(|r| r.description.contains(READ_MOVE))
        .unwrap();
    // No label changes its name, so none is looked up.
    assert!(!read.description.contains("label("));
    let moved = sent(&requests, MOVE)[0];
    assert_eq!(
        (&moved["name0"], &moved["registration0"]),
        (&json!("repo:Go-Tui"), &json!("o/Go-Tui"))
    );
}
