//! Replays recorded runs against the built binary and compares everything it does: exit
//! status, output, every request with its headers and body, the metadata cache, the
//! files it writes, and how it runs gh.
//!
//! The recordings in `tests/parity/scenarios.json` came from the last Go revision of
//! this tool. Long values are kept once, in a table. To record a deliberate change,
//! run `PARITY_RECORD=1 cargo test --test parity` and review the difference.

#![cfg(target_os = "linux")]

mod support;

use regex::Regex;
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
};
use support::{GitHub, Machine, Outcome, Route, Setup, binary};

const WORKERS: usize = 8;

/// A value short enough to stay in place.
const SHORT: usize = 60;

fn data() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/parity/scenarios.json")
}

/// Put the values a table holds back in their places.
fn expand(value: &Value, table: &[Value]) -> Value {
    match value {
        Value::Object(fields) => match fields.get("$") {
            Some(index) if fields.len() == 1 => {
                let index = usize::try_from(index.as_u64().unwrap()).unwrap();
                expand(&table[index], table)
            }
            _ => fields
                .iter()
                .map(|(name, value)| (name.clone(), expand(value, table)))
                .collect::<Map<_, _>>()
                .into(),
        },
        Value::Array(items) => items.iter().map(|item| expand(item, table)).collect(),
        value => value.clone(),
    }
}

/// Keeps every long value once.
#[derive(Default)]
struct Table {
    lines: Vec<String>,
    indexes: HashMap<String, usize>,
}

impl Table {
    fn keep(&mut self, value: &Value) -> Value {
        let line = value.to_string();
        if line.len() <= SHORT {
            return value.clone();
        }
        let next = self.lines.len();
        let index = *self.indexes.entry(line.clone()).or_insert(next);
        if index == next {
            self.lines.push(line);
        }
        json!({ "$": index })
    }

    fn shrink(&mut self, value: &Value) -> Value {
        match value {
            Value::Object(fields) => {
                let fields = fields
                    .iter()
                    .map(|(name, value)| (name.clone(), self.shrink(value)))
                    .collect::<Map<_, _>>();
                self.keep(&fields.into())
            }
            Value::Array(items) => {
                let items = items.iter().map(|item| self.shrink(item)).collect();
                self.keep(&Value::Array(items))
            }
            value => self.keep(value),
        }
    }
}

fn text(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

fn texts(value: &Value) -> BTreeMap<String, String> {
    let fields = value.as_object().into_iter().flatten();
    fields
        .map(|(name, value)| (name.clone(), text(value).unwrap()))
        .collect()
}

/// Times are recorded as how long ago they were.
fn with_times(text: &str) -> String {
    static NOW: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\{\{now-(\d+)\}\}").unwrap());
    NOW.replace_all(text, |found: &regex::Captures| {
        let seconds: i64 = found[1].parse().unwrap();
        (chrono::Utc::now() - chrono::TimeDelta::seconds(seconds))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string()
    })
    .into_owned()
}

fn setup(input: &Value) -> (Setup, Vec<Route>) {
    let list = |value: &Value| -> Vec<String> {
        let items = value.as_array().into_iter().flatten();
        items.map(|item| text(item).unwrap()).collect()
    };
    let routes = input["routes"].as_array().into_iter().flatten();
    let mut routes: Vec<_> = routes
        .map(|route| Route {
            matches: text(&route["Match"]).unwrap_or_default(),
            status: route["Status"]
                .as_u64()
                .and_then(|status| u16::try_from(status).ok())
                .filter(|status| *status != 0)
                .unwrap_or(200),
            body: with_times(&text(&route["Body"]).unwrap_or_default()),
            headers: texts(&route["Headers"]).into_iter().collect(),
            times: u32::try_from(route["Times"].as_u64().unwrap_or(0)).unwrap(),
        })
        .collect();
    let setup = Setup {
        args: list(&input["args"]),
        env: texts(&input["env"]),
        stdin: text(&input["stdin"]).unwrap_or_default(),
        files: texts(&input["files"]),
        cache: text(&input["cache"]),
        token: text(&input["token"]).unwrap_or_default(),
        repo: text(&input["repo"]).unwrap_or_default(),
        config: text(&input["config"]),
        hosts: text(&input["hosts"]),
        git: input["git"].as_object().map(|git| {
            let part = |name: &str| git.get(name).and_then(text);
            (part("origin"), part("prefix").unwrap_or_default())
        }),
        git_config: list(&input["git"]["config"]),
        gh: text(&input["gh"]),
    };
    // The Go recordings predate ticket reservations. Handoffs already have a slot.
    if matches!(&setup.args[..], [kind, action, ..] if (kind == "issue" || kind == "epic") && action == "create")
    {
        routes.push(Route::new(
            "POST api.github.com/repos/o/tracker/git/refs",
            201,
            "{}",
        ));
        routes.push(Route::new(
            "issues(first: 100, labels: [$label]",
            200,
            r#"{"data":{"repository":{"issues":{"nodes":[]}}}}"#,
        ));
    }
    (setup, routes)
}

/// Replace what differs from run to run: random names and ages.
fn steady(outcome: &Outcome) -> Value {
    static ASSET: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"assets\?name=(\d+)-[0-9a-f]{8}-").unwrap());
    static AGE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(age: |, )-?\d+[mhd]( old:|\n)").unwrap());
    let mut value = outcome.to_json();
    for name in ["stdout", "stderr"] {
        let text = value[name].as_str().unwrap();
        value[name] = AGE
            .replace_all(text, "${1}AGE${2}")
            .replace(env!("CARGO_PKG_VERSION"), "VERSION")
            .into();
    }
    for request in value["requests"].as_array_mut().unwrap() {
        let text = request["request"].as_str().unwrap();
        request["request"] = ASSET
            .replace_all(text, "assets?name=$1-RANDOM-")
            .into_owned()
            .into();
    }
    value
}

async fn replay(input: &Value) -> Option<Value> {
    let (setup, routes) = setup(input);
    let github = GitHub::start(routes).await;
    let outcome = Machine::new(&setup).run(&binary(), &setup, &github).await?;
    Some(steady(&outcome))
}

fn describe(name: &str, want: &Value, got: &Value) -> String {
    let mut lines = vec![format!("{name}:")];
    for (field, want) in want.as_object().unwrap() {
        let got = &got[field];
        if want == got {
            continue;
        }
        match (want.as_array(), got.as_array()) {
            (Some(want), Some(got)) => {
                lines.push(format!("  {field}: want {}, got {}", want.len(), got.len()));
                for (i, (want, got)) in want.iter().zip(got).enumerate() {
                    if want != got {
                        lines.push(format!("  {field}[{i}]\n    want {want}\n    got  {got}"));
                    }
                }
            }
            _ => lines.push(format!("  {field}\n    want {want}\n    got  {got}")),
        }
    }
    lines.join("\n")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn runs_do_what_was_recorded() {
    let document: Value = serde_json::from_str(&std::fs::read_to_string(data()).unwrap()).unwrap();
    let table: Vec<Value> = serde_json::from_value(document["table"].clone()).unwrap();
    let only = std::env::var("PARITY_ONLY").unwrap_or_default();
    let recording = std::env::var_os("PARITY_RECORD").is_some();
    let slots = Arc::new(tokio::sync::Semaphore::new(WORKERS));
    let mut runs = Vec::new();
    for scenario in document["scenarios"].as_array().unwrap() {
        let mut scenario = expand(scenario, &table);
        if !recording && !scenario["name"].as_str().unwrap().contains(&only) {
            continue;
        }
        let slots = slots.clone();
        runs.push(tokio::spawn(async move {
            let _slot = slots.acquire().await.unwrap();
            let want = scenario.as_object_mut().unwrap().remove("expect");
            let got = replay(&scenario).await;
            (scenario, want, got)
        }));
    }
    let mut failures = Vec::new();
    let mut recorded = Vec::new();
    let mut table = Table::default();
    let count = runs.len();
    for run in runs {
        let (mut scenario, want, got) = run.await.unwrap();
        let name = scenario["name"].as_str().unwrap().to_owned();
        let Some(got) = got else {
            eprintln!("{name}: timed out");
            failures.push(format!("{name}: timed out"));
            continue;
        };
        if recording {
            scenario["expect"] = got;
            recorded.push(table.shrink(&scenario));
        } else if want.as_ref() != Some(&got) {
            failures.push(describe(&name, &want.unwrap_or(json!({})), &got));
        }
    }
    if recording {
        let scenarios: Vec<_> = recorded.iter().map(Value::to_string).collect();
        let text = format!(
            "{{\"table\":[\n{}\n],\"scenarios\":[\n{}\n]}}\n",
            table.lines.join(",\n"),
            scenarios.join(",\n")
        );
        std::fs::write(data(), text).unwrap();
        return;
    }
    let shown: Vec<_> = failures.iter().take(20).cloned().collect();
    assert!(
        failures.is_empty(),
        "{} of {count} runs differ\n{}",
        failures.len(),
        shown.join("\n\n")
    );
}
