//! Project, board, and repository IDs, which rarely change, and their cache. It holds
//! no ticket data.

use super::{Client, Repo, encode, equal_fold, prune};
use crate::{
    error::{At, Error, FORBIDDEN_TYPE, GraphQlItem, NOT_FOUND_TYPE, Result},
    github::{gh, http::parse_json},
    text::{clean, path_error, quote, read_file},
};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    io::Write,
    path::{Path, PathBuf},
    rc::Rc,
};

pub const LABEL_PREFIX: &str = "repo:";
/// The board field whose value routes a ticket to a component.
pub const COMPONENT_FIELD: &str = "Component";

/// A repository's privacy as established by GitHub.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Visibility {
    #[default]
    Unknown,
    Private,
    Public,
}

impl fmt::Display for Visibility {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unknown => "unknown",
            Self::Private => "private",
            Self::Public => "public",
        })
    }
}

/// A code repository registered with the tracker, or a component: one directory of a
/// registered repository with its own label on the repository's board.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub repo: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub path: String,
    /// Caches of older versions, which cannot tell public from unavailable, lack it.
    pub visibility: Visibility,
    #[serde(default)]
    pub label_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub board_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub board_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub status_field_id: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub status_options: BTreeMap<String, String>,
    /// The board's Component field and its option IDs by component name, empty until
    /// a component is registered.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub component_field_id: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub component_options: BTreeMap<String, String>,
}

impl Project {
    /// The project's routing label.
    pub fn label(&self) -> String {
        format!("{LABEL_PREFIX}{}", self.name)
    }

    /// Whether the project is registered for one directory of its repository.
    pub fn is_component(&self) -> bool {
        !self.path.is_empty()
    }

    /// The repository project whose board this project uses, which is the project
    /// itself unless it is a component.
    pub fn root(&self) -> &str {
        if self.is_component() {
            split_component(&self.name).0
        } else {
            &self.name
        }
    }

    /// A component's name within its repository, the name of its option in the
    /// board's Component field.
    pub fn component_name(&self) -> &str {
        split_component(&self.name).1
    }

    /// What a project's label description holds: owner/name for a repository, and
    /// owner/name:path for a component.
    pub fn label_description(&self) -> String {
        if self.is_component() {
            self.registration()
        } else {
            self.repo.clone()
        }
    }

    /// The label description that registers a component.
    pub fn registration(&self) -> String {
        format!("{}:{}", self.repo, self.path)
    }

    pub fn attach(&mut self, board: &Board) {
        self.board_id.clone_from(&board.id);
        self.board_url.clone_from(&board.url);
        self.status_field_id.clone_from(&board.status_field_id);
        self.status_options.clone_from(&board.status_options);
        self.component_field_id
            .clone_from(&board.component_field_id);
        self.component_options.clone_from(&board.component_options);
    }
}

/// Separate a component's name into its repository project's name, which can hold an
/// owner and a slash, and the component, which cannot.
fn split_component(name: &str) -> (&str, &str) {
    name.rsplit_once('/').unwrap_or((name, ""))
}

/// Accept a directory inside a repository, written relative to its top.
pub fn valid_dir(dir: &str) -> Result<()> {
    if dir.is_empty()
        || dir != clean(dir, '/')
        || dir == "."
        || dir.starts_with('/')
        || dir == ".."
        || dir.starts_with("../")
        || dir.contains(':')
    {
        return Err(Error::message(format!(
            "invalid path {}: expected a directory relative to the top of the repository",
            quote(dir)
        )));
    }
    Ok(())
}

/// Accept the part of a component's name after its repository.
pub fn valid_component(name: &str) -> Result<()> {
    if name.is_empty() || name.contains(['/', ':', ',', ' ', '\t', '\n']) {
        return Err(Error::message(format!(
            "invalid component name {}: expected one word without slashes, colons, commas, or spaces",
            quote(name)
        )));
    }
    Ok(())
}

/// Read a routing label. A repository's label is named after it, as name or
/// owner/name, and a component's after its repository's project and the component.
pub fn parse_registration(name: &str, description: &str) -> Option<Project> {
    let (value, dir) = match description.split_once(':') {
        Some((value, dir)) => (value, Some(dir)),
        None => (description, None),
    };
    let repo = Repo::parse(value).ok()?;
    let named = |root: &str| root == repo.name || root == repo.to_string();
    let registered = match dir {
        None => named(name),
        Some(dir) => {
            let (root, child) = split_component(name);
            named(root) && valid_component(child).is_ok() && valid_dir(dir).is_ok()
        }
    };
    registered.then(|| Project {
        name: name.to_owned(),
        repo: repo.to_string(),
        path: dir.unwrap_or_default().to_owned(),
        ..Project::default()
    })
}

/// A GitHub Project linked to the tracker repository.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Board {
    pub id: String,
    pub title: String,
    pub url: String,
    pub status_field_id: String,
    pub status_options: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub component_field_id: String,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub component_options: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Metadata {
    pub repository_id: String,
    pub owner_id: String,
    pub head_oid: String,
    pub is_private: bool,
    #[serde(serialize_with = "null_when_empty")]
    pub projects: Vec<Project>,
    #[serde(serialize_with = "null_when_empty")]
    pub boards: Vec<Board>,
}

fn null_when_empty<T: Serialize, S: Serializer>(items: &[T], s: S) -> Result<S::Ok, S::Error> {
    if items.is_empty() {
        s.serialize_none()
    } else {
        items.serialize(s)
    }
}

impl Metadata {
    /// The project registered for a whole repository, whatever its name.
    pub fn repo_project(&self, repo: &Repo) -> Option<&Project> {
        self.projects
            .iter()
            .find(|project| !project.is_component() && repo.matches(&project.repo))
    }

    pub fn project(&self, name: &str) -> Option<&Project> {
        self.projects.iter().find(|project| project.name == name)
    }

    pub fn known_project(&self, name: &str) -> Result<&Project> {
        self.project(name).ok_or_else(|| unknown_project(name))
    }

    /// The project for a directory of a repository: the component with the longest
    /// path holding it, or else the repository's own project.
    pub fn project_at(&self, repo: &str, dir: &str) -> Option<&Project> {
        let mut found: Option<&Project> = None;
        for project in &self.projects {
            if !equal_fold(&project.repo, repo) || !within(dir, &project.path) {
                continue;
            }
            if found.is_none_or(|found| project.path.len() > found.path.len()) {
                found = Some(project);
            }
        }
        found
    }

    /// The components registered under a repository project.
    pub fn components(&self, project: &Project) -> Vec<&Project> {
        if project.is_component() {
            return Vec::new();
        }
        self.family(&project.name)
    }

    fn family(&self, root: &str) -> Vec<&Project> {
        self.projects
            .iter()
            .filter(|other| other.is_component() && other.root() == root)
            .collect()
    }

    /// Record a repository board's Component field for its board and every project
    /// that uses it.
    pub fn set_component_field(
        &mut self,
        root: &str,
        field_id: &str,
        options: &BTreeMap<String, String>,
    ) {
        for board in self.boards.iter_mut().filter(|board| board.title == root) {
            field_id.clone_into(&mut board.component_field_id);
            board.component_options.clone_from(options);
        }
        for project in &mut self.projects {
            if project.root() == root {
                field_id.clone_into(&mut project.component_field_id);
                project.component_options.clone_from(options);
            }
        }
    }

    /// The routing labels of a project's repository and all its components: every
    /// label that routes a ticket away from their shared board.
    pub fn family_labels(&self, project: &Project) -> Vec<String> {
        let mut labels = vec![format!("{LABEL_PREFIX}{}", project.root())];
        labels.extend(self.family(project.root()).into_iter().map(Project::label));
        labels
    }

    /// Route an unlabelled ticket on a repository's board: to the component its
    /// Component value names, or else to the repository.
    pub fn board_project(&self, root: &str, component: &str) -> String {
        if component.is_empty() {
            return root.to_owned();
        }
        match self.project(&format!("{root}/{component}")) {
            Some(project) if project.is_component() => project.name.clone(),
            _ => root.to_owned(),
        }
    }

    /// The routing labels of a project's tickets. A repository covers the tickets of
    /// its components too.
    pub fn scope_labels(&self, project: &Project) -> Vec<String> {
        let mut labels = vec![project.label()];
        labels.extend(self.components(project).into_iter().map(Project::label));
        labels
    }

    /// Whether the labels read from GitHub register other components of a repository
    /// project than the cache holds.
    pub fn stale_components(&self, project: &Project, labels: &[LabelNode]) -> bool {
        if project.name.is_empty() || project.is_component() {
            return false;
        }
        let registered: HashMap<String, String> = labels
            .iter()
            .filter_map(|label| {
                let name = label.name.strip_prefix(LABEL_PREFIX)?;
                let found = parse_registration(name, &label.description)?;
                (found.is_component() && found.root() == project.name)
                    .then_some((found.name, found.path))
            })
            .collect();
        let cached = self.components(project);
        cached.len() != registered.len()
            || cached
                .iter()
                .any(|component| registered.get(&component.name) != Some(&component.path))
    }

    /// The search for tickets with none of the registered routing labels. Its results
    /// still hold tickets routed through a board or by a label registered since the
    /// cache was written, which routing drops afterwards.
    pub fn unrouted_scope(&self) -> String {
        let terms: Vec<_> = self
            .projects
            .iter()
            .map(|project| format!("-label:{}", quote(&project.label())))
            .collect();
        terms.join(" ")
    }

    pub fn board(&self, title: &str) -> Option<&Board> {
        self.boards.iter().find(|board| board.title == title)
    }

    fn collect(&mut self, page: PageRepository) {
        self.repository_id = page.id;
        self.owner_id = page.owner.id;
        self.head_oid = page.default_branch_ref.target.oid;
        self.is_private = page.is_private;
        for label in page.labels.nodes {
            let Some(name) = label.name.strip_prefix(LABEL_PREFIX) else {
                continue;
            };
            // An unregistered project keeps its label but loses its repository.
            let Some(mut project) = parse_registration(name, &label.description) else {
                continue;
            };
            project.label_id = label.id;
            self.projects.push(project);
        }
        for node in page.projects_v2.nodes {
            let mut board = Board {
                id: node.id,
                title: node.title,
                url: node.url,
                status_field_id: node.field.id,
                status_options: option_ids(node.field.options),
                ..Board::default()
            };
            for field in node.fields.nodes {
                if field.name == COMPONENT_FIELD {
                    board.component_field_id = field.id;
                    board.component_options = option_ids(field.options);
                }
            }
            self.boards.push(board);
        }
    }

    /// Give each project its board. A component uses its repository's board, so a
    /// ticket keeps its status when it moves between them.
    pub fn link_boards(&mut self) {
        for project in &mut self.projects {
            if let Some(board) = self
                .boards
                .iter()
                .find(|board| board.title == project.root())
            {
                project.attach(board);
            }
        }
    }
}

pub fn unknown_project(name: &str) -> Error {
    Error::message(format!(
        "unknown project {}: register it with project add",
        quote(name)
    ))
}

/// Whether `dir` is `path` or below it. An empty path is the whole repository.
fn within(dir: &str, path: &str) -> bool {
    path.is_empty()
        || dir == path
        || dir
            .strip_prefix(path)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// A label of the tracker repository.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct LabelNode {
    pub id: String,
    pub name: String,
    pub description: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Nodes<T: Default> {
    pub nodes: Vec<T>,
    #[serde(rename = "pageInfo")]
    pub page_info: PageInfo,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PageInfo {
    pub has_next_page: bool,
    pub end_cursor: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct NamedOption {
    pub id: String,
    pub name: String,
}

pub fn option_ids(options: Vec<NamedOption>) -> BTreeMap<String, String> {
    options
        .into_iter()
        .map(|option| (option.name, option.id))
        .collect()
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct IdNode {
    id: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Field {
    id: String,
    name: String,
    options: Vec<NamedOption>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct BoardNode {
    id: String,
    title: String,
    url: String,
    field: Field,
    /// Every field, to find the Component one: `field(name:)` fails the whole query
    /// on a board without it.
    fields: Nodes<Field>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Target {
    oid: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct BranchRef {
    target: Target,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct PageRepository {
    id: String,
    is_private: bool,
    owner: IdNode,
    default_branch_ref: BranchRef,
    labels: Nodes<LabelNode>,
    #[serde(rename = "projectsV2")]
    projects_v2: Nodes<BoardNode>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct MetadataPage {
    repository: PageRepository,
}

const METADATA_QUERY: &str = r#"query($owner: String!, $name: String!, $labels: String, $boards: String, $withLabels: Boolean!, $withBoards: Boolean!) {
  repository(owner: $owner, name: $name) {
    id
    isPrivate
    owner { id }
    defaultBranchRef { target { oid } }
    labels(first: 100, query: "repo:", after: $labels) @include(if: $withLabels) {
      nodes { id name description }
      pageInfo { hasNextPage endCursor }
    }
    projectsV2(first: 100, after: $boards) @include(if: $withBoards) {
      nodes {
        id
        title
        url
        field(name: "Status") {
          ... on ProjectV2SingleSelectField { id options { id name } }
        }
        fields(first: 50) {
          nodes { ... on ProjectV2SingleSelectField { id name options { id name } } }
        }
      }
      pageInfo { hasNextPage endCursor }
    }
  }
}"#;

impl Client {
    /// The cache of one tracker read with one credential. The credential itself, not
    /// the account setting, keys it: an environment token or active gh login can
    /// change without an account name, and a rotated token gets fresh metadata
    /// without an identity request.
    fn cache_path(&self) -> PathBuf {
        let key = format!(
            "{}\0{}\0{}",
            gh::HOST,
            self.repo.to_string().to_lowercase(),
            self.token
        );
        let digest: String = Sha256::digest(key.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        self.cache_dir.join(format!("metadata-{digest}.json"))
    }

    /// The cached IDs, read from GitHub on the first use.
    pub(super) async fn metadata(&self) -> Result<Rc<Metadata>> {
        if let Some(meta) = self.state.borrow().meta.clone() {
            return Ok(meta);
        }
        let path = self.cache_path();
        let data = match read_file(&path) {
            Ok(data) => data,
            Err((_, error)) if error.kind() == std::io::ErrorKind::NotFound => {
                return self.refresh_metadata().await;
            }
            Err((reason, _)) => {
                return Err(Error::message(reason).at("reading metadata cache"));
            }
        };
        let value = match parse_json(&data).map(prune) {
            Ok(Value::Null) => json!({}),
            Ok(value @ Value::Object(_)) => value,
            _ => return self.refresh_metadata().await,
        };
        // The privacy check comes first: a cache that cannot be used for anything else
        // still says that the tracker is not private.
        self.check_private(value["is_private"].as_bool().unwrap_or(false))?;
        let Ok(cached) = serde_json::from_value::<Metadata>(value) else {
            return self.refresh_metadata().await;
        };
        let cached = Rc::new(cached);
        self.state.borrow_mut().meta = Some(cached.clone());
        Ok(cached)
    }

    pub(super) fn save_metadata(&self, meta: Metadata) -> Result<Rc<Metadata>> {
        let dir = &self.cache_dir;
        create_private_dirs(dir).at("creating cache directory")?;
        let mut file = tempfile::Builder::new()
            .prefix("metadata-")
            .tempfile_in(dir)
            .map_err(|error| {
                Error::message(path_error("open", dir, &error)).at("creating metadata cache")
            })?;
        file.write_all(encode(&meta).as_bytes()).map_err(|error| {
            Error::message(path_error("write", file.path(), &error)).at("writing metadata cache")
        })?;
        let path = self.cache_path();
        file.persist(&path).map_err(|failed| {
            Error::message(format!(
                "replacing metadata cache: rename {} {}: {}",
                failed.file.path().display(),
                path.display(),
                crate::text::os_reason(&failed.error)
            ))
        })?;
        let meta = Rc::new(meta);
        self.state.borrow_mut().meta = Some(meta.clone());
        Ok(meta)
    }

    /// Rebuild the cache from GitHub. Both connections share one request per page, so
    /// this costs one request until a connection overflows.
    pub(super) async fn refresh_metadata(&self) -> Result<Rc<Metadata>> {
        let mut meta = Metadata::default();
        let mut variables = self.variables(
            json!({ "labels": null, "boards": null, "withLabels": true, "withBoards": true }),
        );
        loop {
            let page: MetadataPage = self
                .query(METADATA_QUERY, variables.clone())
                .await
                .ok()
                .at("reading tracker metadata")?;
            let labels = page.repository.labels.page_info.clone();
            let boards = page.repository.projects_v2.page_info.clone();
            meta.collect(page.repository);
            if !labels.has_next_page && !boards.has_next_page {
                break;
            }
            variables["labels"] = labels.end_cursor.into();
            variables["boards"] = boards.end_cursor.into();
            variables["withLabels"] = labels.has_next_page.into();
            variables["withBoards"] = boards.has_next_page.into();
        }
        self.check_private(meta.is_private)?;
        meta.link_boards();
        self.read_visibility(&mut meta).await?;
        let meta = self.save_metadata(meta)?;
        self.state.borrow_mut().fresh = true;
        Ok(meta)
    }

    /// Read every project's privacy. Repositories GitHub does not show stay unknown,
    /// while the batch's other results are used.
    async fn read_visibility(&self, meta: &mut Metadata) -> Result<()> {
        #[derive(Default, Deserialize)]
        #[serde(default, rename_all = "camelCase")]
        struct Node {
            is_private: Option<bool>,
        }
        if meta.projects.is_empty() {
            return Ok(());
        }
        let mut query = "query {".to_owned();
        for (i, project) in meta.projects.iter().enumerate() {
            let repo = Repo::parse(&project.repo)?;
            query.push_str(&format!(
                " r{i}: repository(owner: {}, name: {}) {{ isPrivate }}",
                quote(&repo.owner),
                quote(&repo.name)
            ));
        }
        query.push_str(" }");
        let mut reply = self
            .query::<HashMap<String, Node>>(&query, Value::Null)
            .await;
        if let Some(error) = reply.error {
            let unavailable: Option<Vec<String>> = error
                .graph_ql()
                .filter(|errors| !errors.0.is_empty())
                .and_then(|errors| {
                    errors
                        .0
                        .iter()
                        .map(|item| unavailable_alias(item, meta.projects.len()))
                        .collect()
                });
            let Some(unavailable) = unavailable else {
                return Err(error.at("reading project visibility"));
            };
            // Failed fields cannot establish privacy.
            for alias in unavailable {
                reply.data.remove(&alias);
            }
        }
        for (i, project) in meta.projects.iter_mut().enumerate() {
            let node = reply.data.get(&format!("r{i}"));
            project.visibility = match node.and_then(|node| node.is_private) {
                None => Visibility::Unknown,
                Some(true) => Visibility::Private,
                Some(false) => Visibility::Public,
            };
        }
        Ok(())
    }

    /// Find a project, refreshing once so that a project registered on another
    /// machine appears as an ordinary cache miss.
    pub(super) async fn lookup_project(&self, name: &str) -> Result<Project> {
        if let Some(project) = self.metadata().await?.project(name) {
            return Ok(project.clone());
        }
        self.refresh_metadata().await?.known_project(name).cloned()
    }

    /// Find a project whose board a command needs. A board created since the cache
    /// was written, by another run or another account, is an ordinary cache miss too,
    /// so a project without one refreshes once before it is reported.
    pub(super) async fn lookup_board(&self, name: &str) -> Result<Project> {
        let mut project = self.lookup_project(name).await?;
        if project.board_id.is_empty() && !self.is_fresh() {
            project = self.refresh_metadata().await?.known_project(name)?.clone();
        }
        self.require_board(project)
    }

    pub(super) fn require_board(&self, project: Project) -> Result<Project> {
        if project.board_id.is_empty() {
            return Err(self.no_board(&project));
        }
        Ok(project)
    }

    pub(super) fn is_fresh(&self) -> bool {
        self.state.borrow().fresh
    }

    /// Retry a write once with refreshed metadata when GitHub rejects a stale ID, or
    /// when the cached project has no board, which may have been created since.
    pub(super) async fn with_fresh_ids<T>(
        &self,
        write: impl AsyncFn(&Metadata) -> Result<T>,
    ) -> Result<T> {
        let meta = self.metadata().await?;
        match write(&meta).await {
            Err(error)
                if error.is_unknown_id() || (error.is_board_missing() && !self.is_fresh()) =>
            {
                write(&*self.refresh_metadata().await?).await
            }
            result => result,
        }
    }
}

/// The alias of a repository GitHub did not show, when an error says only that.
fn unavailable_alias(item: &GraphQlItem, count: usize) -> Option<String> {
    if item.error_type != NOT_FOUND_TYPE && item.error_type != FORBIDDEN_TYPE {
        return None;
    }
    let alias = match &item.path[..] {
        [Value::String(alias)] => alias,
        [Value::String(alias), Value::String(field)] if field == "isPrivate" => alias,
        _ => return None,
    };
    let index: usize = alias.strip_prefix('r')?.parse().ok()?;
    (index < count && *alias == format!("r{index}")).then(|| alias.clone())
}

/// Create a directory and its parents for their owner only.
pub fn create_private_dirs(dir: &Path) -> Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir).map_err(|error| {
        // A part of the path that exists as something else is the obstacle.
        let obstacle = dir
            .ancestors()
            .find(|path| path.metadata().is_ok_and(|found| !found.is_dir()));
        Error::message(match obstacle {
            Some(path) => format!("mkdir {}: not a directory", path.display()),
            None => path_error("mkdir", dir, &error),
        })
    })
}
