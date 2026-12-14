//! Registered repositories and components, their labels, and their boards.

use super::{
    Client, ListOptions, Project, Repo, STATE_CLOSED, STATE_OPEN, Tally, Ticket,
    description::{BoardUpdate, RepoDetails, board_description},
    equal_fold,
    listing::{ListRepository, REGISTRATION_FIELDS, label_scope, registration_variables},
    metadata::{
        Board, COMPONENT_FIELD, LABEL_PREFIX, Metadata, NamedOption, option_ids,
        parse_registration, valid_component, valid_dir,
    },
    ticket::label_mutation,
};
use crate::{
    config::AGENT_ACCOUNT_ENV,
    error::{At, Error, NOT_FOUND_TYPE, Result},
    github::{gh, repository},
    text::{quote, slash_base},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

const BOARD_VIEW: &str = "Board";
/// GitHub rejects longer label names and descriptions, which hold the registration.
const MAX_LABEL_NAME: usize = 50;
const MAX_LABEL_DESCRIPTION: usize = 100;

/// Ticket statuses, which are the columns of every project board.
pub const STATUS_TODO: &str = "Todo";
pub const STATUS_DOING: &str = "Doing";
pub const STATUS_DONE: &str = "Done";

const BOARD_COLUMNS: [(&str, &str); 3] = [
    (STATUS_TODO, "GRAY"),
    (STATUS_DOING, "BLUE"),
    (STATUS_DONE, "GREEN"),
];

/// Starts the description of a removed project's label, which stays on its closed
/// tickets. The registration it keeps names the only repository that may take the
/// label back. The description no longer parses as a registration.
const REMOVED_PREFIX: &str = "removed: ";

/// A project and its ticket counts.
#[derive(Debug, Default)]
pub struct ProjectSummary {
    pub project: Project,
    pub open: usize,
    pub closed: usize,
}

/// What the working directory's repository is registered as.
pub enum CurrentProject {
    Registered(Project),
    /// Nothing, and its name is held by another registration of this repository.
    Taken {
        name: String,
        by: String,
    },
    Unregistered,
}

/// The working directory's github.com repository, or why it has none: no git checkout,
/// no remote on a known GitHub host, or a repository on another host.
pub fn current_repo() -> Result<Repo> {
    let found = repository::current().map_err(|error| repository::missing_reason(&error))?;
    let (host, owner, name) = (found.host, found.owner, found.name);
    if host != gh::HOST {
        return Err(Error::message(format!(
            "{host}/{owner}/{name} is on {host}, and projects are {} repositories",
            gh::HOST
        )));
    }
    Ok(Repo { owner, name })
}

/// One option of a single-select board field. Updating a field's options replaces
/// them, so each existing one is sent back whole with its ID, which keeps the values
/// tickets already have.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
struct FieldOption {
    #[serde(skip_serializing_if = "String::is_empty")]
    id: String,
    name: String,
    color: String,
    description: String,
}

const FIELD_OPTIONS: &str =
    "projectV2Field { ... on ProjectV2SingleSelectField { id options { id name } } }";

#[derive(Default, Deserialize)]
#[serde(default)]
struct FieldNode {
    id: String,
    options: Vec<NamedOption>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct FieldResult {
    #[serde(rename = "projectV2Field")]
    field: FieldNode,
}

/// Read beside a registration's other reads to name the account the registration runs
/// as and the agent account's user ID.
const AGENT_FIELDS: &str = "viewer { login } agent: user(login: $agent) { id }";

/// Gives the agent account Write access to a board. `$board` and `$agent` are IDs.
const GRANT: &str = "grant: updateProjectV2Collaborators(input: {projectId: $board, collaborators: [{userId: $agent, role: WRITER}]}) { clientMutationId }";

#[derive(Default, Deserialize)]
#[serde(default)]
struct Login {
    login: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct UserNode {
    id: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct AgentFields {
    viewer: Login,
    agent: Option<UserNode>,
}

fn no_agent(agent: &str) -> Error {
    Error::message(format!(
        "agent_account {agent} is not a GitHub user: correct agent_account in config.toml or {AGENT_ACCOUNT_ENV}"
    ))
}

/// Whether GitHub reported the query field named `field` not found.
fn missing(error: &Error, field: &str) -> bool {
    error.graph_ql().is_some_and(|errors| {
        errors.0.iter().any(|item| {
            item.error_type == NOT_FOUND_TYPE
                && item.path.first().and_then(Value::as_str) == Some(field)
        })
    })
}

/// The agent account's user ID to give Write access, or `None` when the registration
/// already runs as that account.
fn grantee(agent: &str, fields: AgentFields) -> Result<Option<String>> {
    if equal_fold(&fields.viewer.login, agent) {
        return Ok(None);
    }
    match fields.agent {
        Some(user) if !user.id.is_empty() => Ok(Some(user.id)),
        _ => Err(no_agent(agent)),
    }
}

fn registered(project: &Project, as_what: &str) -> Error {
    Error::message(format!(
        "project {} is already registered for {as_what}",
        quote(&project.name)
    ))
}

/// The description project rm writes. A component registered before removals were
/// recorded may leave no room for the prefix, so its label keeps only the repository,
/// which always fits because the label name bounds its length.
fn removed_description(project: &Project) -> String {
    let description = format!("{REMOVED_PREFIX}{}", project.label_description());
    if description.chars().count() <= MAX_LABEL_DESCRIPTION {
        return description;
    }
    format!("{REMOVED_PREFIX}{}", project.repo)
}

/// Whether a registration may take back a label whose description held, without the
/// removed prefix, another. A component label that kept only its repository goes back
/// to a component of that repository; the label name already names the component.
fn takes_back(held: &str, description: &str) -> bool {
    if equal_fold(held, description) {
        return true;
    }
    description
        .split_once(':')
        .is_some_and(|(repo, _)| !held.contains(':') && equal_fold(held, repo))
}

fn check_label_length(label: &str, remedy: &str) -> Result<()> {
    let length = label.chars().count();
    if length > MAX_LABEL_NAME {
        return Err(Error::message(format!(
            "label {label} is {length} characters, over GitHub's {MAX_LABEL_NAME}{remedy}"
        )));
    }
    Ok(())
}

/// Refuse a component registration whose removed form would not fit a label
/// description, so that project rm keeps its whole registration and only that
/// registration takes the label back. A repository's fits always, because its label
/// name is shorter still.
fn check_description(description: &str) -> Result<()> {
    let length = REMOVED_PREFIX.chars().count() + description.chars().count();
    if length > MAX_LABEL_DESCRIPTION {
        return Err(Error::message(format!(
            "registration {description} is {length} characters with {}, over GitHub's {MAX_LABEL_DESCRIPTION} for a label description",
            quote(REMOVED_PREFIX)
        )));
    }
    Ok(())
}

impl Client {
    /// The registered projects, read from GitHub.
    pub async fn projects(&self) -> Result<Vec<Project>> {
        Ok(self.refresh_metadata().await?.projects.clone())
    }

    /// Look up a registered project by name.
    pub async fn resolve_project(&self, name: &str) -> Result<Project> {
        self.lookup_project(name).await
    }

    /// The project of a repository and the working directory's place in its checkout.
    /// The deepest component holding the directory wins. A repository missing from the
    /// cache may have been registered on another machine, so the cache is refreshed
    /// before it counts as unregistered.
    pub async fn project_in(&self, repo: &Repo) -> Result<CurrentProject> {
        let (name, dir) = (repo.to_string(), repository::current_dir());
        if let Some(project) = self.metadata().await?.project_at(&name, &dir) {
            return Ok(CurrentProject::Registered(project.clone()));
        }
        let meta = self.refresh_metadata().await?;
        if let Some(project) = meta.project_at(&name, &dir) {
            return Ok(CurrentProject::Registered(project.clone()));
        }
        // A repository's project name can already be held by another registration: an
        // older one that gave another owner's repository its short name, or a
        // component.
        let name = self.project_name(repo);
        Ok(match meta.project(&name) {
            Some(taken) => CurrentProject::Taken {
                by: taken.repo.clone(),
                name,
            },
            None => CurrentProject::Unregistered,
        })
    }

    /// The name a repository is registered under: its short name when the tracker's
    /// owner owns it, and owner/name for any other owner, so that repositories of the
    /// same name under different owners can both be projects.
    pub(super) fn project_name(&self, repo: &Repo) -> String {
        if equal_fold(&repo.owner, &self.repo.owner) {
            repo.name.clone()
        } else {
            repo.to_string()
        }
    }

    /// Register a code repository and give the agent account Write access to its board.
    /// Writing the label comes last, so a failed run leaves nothing registered and can
    /// simply be repeated. A repository already registered under another name, as other
    /// owners' repositories once were, keeps that name. Repeating a registration gives
    /// the agent account the access it lacks.
    pub async fn add_project(&self, repo: &Repo) -> Result<Project> {
        let meta = self.refresh_metadata().await?;
        let name = match meta.repo_project(repo) {
            Some(found) => found.name.clone(),
            None => self.project_name(repo),
        };
        if let Some(project) = meta.project(&name) {
            if project.is_component() || !repo.matches(&project.repo) {
                return Err(registered(project, &project.repo));
            }
            if !project.board_id.is_empty() {
                self.share_board(&project.board_id).await?;
                return Ok(project.clone());
            }
        }
        let label = format!("{LABEL_PREFIX}{name}");
        check_label_length(&label, "")?;
        let label_id = self.claim_label(&label, &repo.to_string()).await?;
        let (details, agent) = self.read_repo(repo).await?;
        let description = board_description(&details.description, &details.url);
        let board = match meta.board(&name) {
            Some(board) => {
                // A board left by a failed run may predate its description.
                let update = BoardUpdate {
                    project: name.clone(),
                    board_id: board.id.clone(),
                    description,
                };
                self.write_descriptions(&[update]).await?;
                self.grant(&board.id, agent.as_deref()).await?;
                board.clone()
            }
            None => {
                self.create_board(&meta, &name, &description, agent.as_deref())
                    .await?
            }
        };
        let label_id = self
            .write_label(&meta, label_id, &label, &repo.to_string())
            .await?;
        let meta = self.refresh_metadata().await?;
        // GitHub can list a new board among the tracker's projects a moment after
        // creating it, so the cache gets the board this run created or found.
        let mut project = self
            .keep_board((*meta).clone(), &board)?
            .project(&name)
            .cloned()
            .unwrap_or_default();
        project.label_id = label_id;
        project.name = name;
        project.repo = repo.to_string();
        project.attach(&board);
        Ok(project)
    }

    /// Add a board the metadata does not list yet and save it.
    fn keep_board(&self, mut meta: Metadata, board: &Board) -> Result<Metadata> {
        if meta.board(&board.title).is_none() {
            meta.boards.push(board.clone());
            meta.link_boards();
            self.save_metadata(meta.clone())?;
        }
        Ok(meta)
    }

    /// The agent account a registration gives Write access to its board, unless none is
    /// configured or the registration runs as it by name.
    fn agent_login(&self) -> Option<&str> {
        let agent = self.agent_account.as_deref()?;
        let running = self.account.as_deref();
        (!running.is_some_and(|account| equal_fold(account, agent))).then_some(agent)
    }

    /// The agent account's user ID for a registration that reads nothing else. The
    /// running account can be gh's active login, whose name only GitHub knows.
    async fn read_agent(&self) -> Result<Option<String>> {
        let Some(agent) = self.agent_login() else {
            return Ok(None);
        };
        let query = format!("query($agent: String!) {{ {AGENT_FIELDS} }}");
        match self
            .query::<AgentFields>(&query, json!({ "agent": agent }))
            .await
            .ok()
        {
            Ok(fields) => grantee(agent, fields),
            Err(error) if missing(&error, "agent") => Err(no_agent(agent)),
            Err(error) => Err(error.at("reading agent account")),
        }
    }

    /// Give the agent account Write access to a board the registration did not create.
    async fn share_board(&self, board_id: &str) -> Result<()> {
        let agent = self.read_agent().await?;
        self.grant(board_id, agent.as_deref()).await
    }

    /// Give the agent account Write access to a board. GitHub keeps one role per
    /// collaborator, so this sets that role to Write.
    async fn grant(&self, board_id: &str, agent: Option<&str>) -> Result<()> {
        let Some(agent) = agent else {
            return Ok(());
        };
        let mutation = format!("mutation($board: ID!, $agent: ID!) {{ {GRANT} }}");
        self.run(&mutation, json!({ "board": board_id, "agent": agent }))
            .await
            .at("granting board access")
    }

    /// Confirm a code repository exists and read what its board describes, with the
    /// agent account's user ID when the board is to be shared with it.
    async fn read_repo(&self, repo: &Repo) -> Result<(RepoDetails, Option<String>)> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Response {
            repository: RepoDetails,
            #[serde(flatten)]
            agent: AgentFields,
        }
        let agent = self.agent_login();
        let mut variables = json!({ "owner": repo.owner, "name": repo.name });
        let (parameter, fields) = match agent {
            Some(agent) => {
                variables["agent"] = agent.into();
                (", $agent: String!", format!(" {AGENT_FIELDS}"))
            }
            None => ("", String::new()),
        };
        let query = format!(
            "query($owner: String!, $name: String!{parameter}) {{ repository(owner: $owner, name: $name) {{ description url }}{fields} }}"
        );
        let response = match self.query::<Response>(&query, variables).await.ok() {
            Ok(response) => response,
            Err(error) => {
                return Err(match agent {
                    Some(agent) if missing(&error, "agent") => no_agent(agent),
                    _ if error.is_unknown_id() => {
                        Error::message(format!("repository {repo} not found"))
                    }
                    _ => error,
                });
            }
        };
        let user = agent.map(|agent| grantee(agent, response.agent));
        Ok((response.repository, user.transpose()?.flatten()))
    }

    async fn create_board(
        &self,
        meta: &Metadata,
        title: &str,
        description: &str,
        agent: Option<&str>,
    ) -> Result<Board> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct BoardNode {
            id: String,
            url: String,
            field: FieldNode,
        }
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Created {
            #[serde(rename = "projectV2")]
            board: BoardNode,
        }
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Response {
            #[serde(rename = "createProjectV2")]
            created: Created,
        }
        let mutation = r#"mutation($owner: ID!, $repository: ID!, $title: String!) {
  createProjectV2(input: {ownerId: $owner, repositoryId: $repository, title: $title}) {
    projectV2 { id url field(name: "Status") { ... on ProjectV2SingleSelectField { id } } }
  }
}"#;
        let variables = json!({
            "owner": meta.owner_id,
            "repository": meta.repository_id,
            "title": title,
        });
        let response: Response = self
            .query(mutation, variables)
            .await
            .ok()
            .at("creating board")?;
        let node = response.created.board;
        let status_options = self
            .write_columns(&node.id, &node.field.id, description, agent)
            .await?;
        Ok(Board {
            id: node.id,
            title: title.to_owned(),
            url: node.url,
            status_field_id: node.field.id,
            status_options,
            ..Board::default()
        })
    }

    /// Replace the default status options, add a board layout view, set the
    /// description, and give the agent account Write access in one request, because a
    /// new project opens as a table with an In Progress column.
    async fn write_columns(
        &self,
        board_id: &str,
        field_id: &str,
        description: &str,
        agent: Option<&str>,
    ) -> Result<BTreeMap<String, String>> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Response {
            columns: FieldResult,
        }
        let columns: Vec<_> = BOARD_COLUMNS
            .iter()
            .map(|(name, color)| {
                format!(
                    "{{name: {}, color: {color}, description: \"\"}}",
                    quote(name)
                )
            })
            .collect();
        let board = quote(board_id);
        let mut variables = json!({ "description": description });
        let (parameters, grant) = match agent {
            Some(agent) => {
                variables["board"] = board_id.into();
                variables["agent"] = agent.into();
                (", $board: ID!, $agent: ID!", format!("\n  {GRANT}"))
            }
            None => ("", String::new()),
        };
        let mutation = format!(
            "mutation($description: String!{parameters}) {{
  columns: updateProjectV2Field(input: {{fieldId: {}, singleSelectOptions: [{}]}}) {{
    projectV2Field {{ ... on ProjectV2SingleSelectField {{ options {{ id name }} }} }}
  }}
  view: createProjectV2View(input: {{projectId: {board}, name: {}, layout: BOARD_LAYOUT}}) {{ clientMutationId }}
  describe: updateProjectV2(input: {{projectId: {board}, shortDescription: $description}}) {{ clientMutationId }}{grant}
}}",
            quote(field_id),
            columns.join(", "),
            quote(BOARD_VIEW),
        );
        let response: Response = self
            .query(&mutation, variables)
            .await
            .ok()
            .at("configuring board")?;
        Ok(option_ids(response.columns.field.options))
    }

    /// Register a directory of a registered repository as a project of its own, named
    /// repository/component after the directory unless a component is given. It uses
    /// the repository's board, and gives the agent account Write access to it the way a
    /// repository's registration does.
    pub async fn add_component(&self, repo: &Repo, dir: &str, component: &str) -> Result<Project> {
        valid_dir(dir)?;
        let component = if component.is_empty() {
            slash_base(dir)
        } else {
            component
        };
        valid_component(component)?;
        let meta = self.refresh_metadata().await?;
        let root = meta.repo_project(repo).ok_or_else(|| {
            Error::message(format!(
                "repository {repo} is not registered: run project add {repo} first"
            ))
        })?;
        let root = self.require_board(root.clone())?;
        // The repository's registered name, not the one it would get today, so that a
        // repository registered under an older rule keeps its components beside it.
        let project = Project {
            name: format!("{}/{component}", root.name),
            repo: repo.to_string(),
            path: dir.to_owned(),
            ..Project::default()
        };
        check_label_length(&project.label(), ": pass a shorter --name")?;
        check_description(&project.registration())?;
        // Another owner's repository is named owner/name, which a component name can
        // equal; rewriting its label would take that registration over.
        if let Some(taken) = meta.project(&project.name)
            && !taken.is_component()
        {
            return Err(registered(taken, &taken.repo));
        }
        for other in meta.components(&root) {
            match (other.name == project.name, other.path == dir) {
                // Repeating a registration gives a component registered before the
                // Component field its option, and the agent account its access.
                (true, true) => {
                    self.share_board(&root.board_id).await?;
                    let meta = self.ensure_component_option(&meta, &root, other).await?;
                    return Ok(meta.project(&other.name).cloned().unwrap_or_default());
                }
                (true, false) => return Err(registered(other, &other.registration())),
                (false, true) => {
                    return Err(Error::message(format!(
                        "{dir} is already registered as project {}",
                        quote(&other.name)
                    )));
                }
                (false, false) => {}
            }
        }
        let registration = project.registration();
        let label_id = self.claim_label(&project.label(), &registration).await?;
        self.share_board(&root.board_id).await?;
        let mut meta = self.ensure_component_option(&meta, &root, &project).await?;
        let label_id = self
            .write_label(&meta, label_id, &project.label(), &registration)
            .await?;
        // The component shares everything else with its repository, so the cache is
        // updated here instead of read again from GitHub.
        let component = Project {
            name: project.name,
            path: project.path,
            label_id,
            ..meta.project(&root.name).cloned().unwrap_or_default()
        };
        meta.projects.push(component.clone());
        self.save_metadata(meta)?;
        Ok(component)
    }

    /// Give the repository's board a Component option for the component, creating the
    /// field on first use, and record it in the cache.
    async fn ensure_component_option(
        &self,
        meta: &Metadata,
        root: &Project,
        component: &Project,
    ) -> Result<Metadata> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Response {
            #[serde(rename = "createProjectV2Field")]
            created: FieldResult,
        }
        let mut meta = meta.clone();
        if root
            .component_options
            .contains_key(component.component_name())
        {
            return Ok(meta);
        }
        let option = FieldOption {
            name: component.component_name().to_owned(),
            color: "GRAY".into(),
            description: component.path.clone(),
            ..FieldOption::default()
        };
        let result = if root.component_field_id.is_empty() {
            let mutation = format!(
                "mutation($board: ID!, $name: String!, $options: [ProjectV2SingleSelectFieldOptionInput!]) {{
  createProjectV2Field(input: {{projectId: $board, dataType: SINGLE_SELECT, name: $name, singleSelectOptions: $options}}) {{ {FIELD_OPTIONS} }}
}}"
            );
            let variables = json!({
                "board": root.board_id,
                "name": COMPONENT_FIELD,
                "options": [option],
            });
            let response: Response = self
                .query(&mutation, variables)
                .await
                .ok()
                .at("creating Component field")?;
            response.created
        } else {
            let mut options = self.field_options(&root.component_field_id).await?;
            options.push(option);
            self.write_field_options(&root.component_field_id, &options)
                .await?
        };
        let options = option_ids(result.field.options);
        meta.set_component_field(&root.name, &result.field.id, &options);
        self.save_metadata(meta.clone())?;
        Ok(meta)
    }

    /// Delete a component's option from its repository's board, and the field with its
    /// last option. GitHub clears the value on every ticket that had it, so those
    /// tickets fall back to the repository.
    async fn remove_component_option(&self, component: &Project) -> Result<()> {
        let name = component.component_name();
        if !component.component_options.contains_key(name) {
            return Ok(());
        }
        let field = &component.component_field_id;
        let mut options = self.field_options(field).await?;
        options.retain(|option| option.name != name);
        if !options.is_empty() {
            return self.write_field_options(field, &options).await.map(drop);
        }
        let mutation = "mutation($field: ID!) { deleteProjectV2Field(input: {fieldId: $field}) { clientMutationId } }";
        self.run(mutation, json!({ "field": field }))
            .await
            .at("deleting Component field")
    }

    /// Read a field's options with their colors and descriptions, which the cache does
    /// not hold.
    async fn field_options(&self, field_id: &str) -> Result<Vec<FieldOption>> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Node {
            options: Vec<FieldOption>,
        }
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Response {
            node: Node,
        }
        let query = "query($id: ID!) { node(id: $id) { ... on ProjectV2SingleSelectField { options { id name color description } } } }";
        let response: Response = self
            .query(query, json!({ "id": field_id }))
            .await
            .ok()
            .at("reading Component options")?;
        Ok(response.node.options)
    }

    async fn write_field_options(
        &self,
        field_id: &str,
        options: &[FieldOption],
    ) -> Result<FieldResult> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Response {
            #[serde(rename = "updateProjectV2Field")]
            updated: FieldResult,
        }
        let mutation = format!(
            "mutation($field: ID!, $options: [ProjectV2SingleSelectFieldOptionInput!]) {{
  updateProjectV2Field(input: {{fieldId: $field, singleSelectOptions: $options}}) {{ {FIELD_OPTIONS} }}
}}"
        );
        let response: Response = self
            .query(&mutation, json!({ "field": field_id, "options": options }))
            .await
            .ok()
            .at("updating Component options")?;
        Ok(response.updated)
    }

    /// Read the label a registration will write and return its ID, or `None` when there
    /// is no label. A label with tickets that names another registration is refused,
    /// because writing it would move those tickets to this repository; a label with no
    /// tickets moves nothing and is reused. It runs before anything is written, so a
    /// refusal leaves nothing behind.
    async fn claim_label(&self, name: &str, description: &str) -> Result<Option<String>> {
        #[derive(Default, Deserialize)]
        #[serde(default, rename_all = "camelCase")]
        struct Issues {
            total_count: usize,
        }
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Label {
            id: String,
            description: String,
            issues: Issues,
        }
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Repository {
            label: Option<Label>,
        }
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Response {
            repository: Repository,
        }
        let query = "query($owner: String!, $name: String!, $label: String!) { repository(owner: $owner, name: $name) { label(name: $label) { id description issues { totalCount } } } }";
        let response: Response = self
            .query(query, self.variables(json!({ "label": name })))
            .await
            .ok()
            .at("reading label")?;
        let Some(label) = response.repository.label else {
            return Ok(None);
        };
        let removed = label.description.strip_prefix(REMOVED_PREFIX);
        let held = removed.unwrap_or(&label.description);
        let tickets = label.issues.total_count;
        if tickets == 0 || takes_back(held, description) {
            return Ok(Some(label.id));
        }
        let project = name.strip_prefix(LABEL_PREFIX).unwrap_or(name);
        Err(Error::Message(if label.description.is_empty() {
            format!(
                "label {name} has no registration and holds {tickets} tickets, perhaps of a project removed before removals were recorded: if they belong to {description}, set the label's description to {} on GitHub and repeat; otherwise rename the label first",
                quote(&format!("{REMOVED_PREFIX}{description}"))
            )
        } else if removed.is_some() {
            format!(
                "label {name} holds the {tickets} tickets of removed project {held}: rename the label on GitHub before registering {description}"
            )
        } else if parse_registration(project, &label.description).is_some() {
            format!("label {name} is registered for {}", label.description)
        } else {
            format!(
                "label {name} holds {tickets} tickets and its description {} is not a registration: rename the label on GitHub before registering {description}",
                quote(&label.description)
            )
        }))
    }

    /// Create a routing label, or register the existing label `claim_label` returned.
    /// The description maps the project to its repository.
    async fn write_label(
        &self,
        meta: &Metadata,
        label_id: Option<String>,
        name: &str,
        description: &str,
    ) -> Result<String> {
        if let Some(label_id) = label_id {
            self.describe_label(&label_id, description).await?;
            return Ok(label_id);
        }
        let mutation = r#"mutation($repository: ID!, $name: String!, $description: String!) {
  createLabel(input: {repositoryId: $repository, name: $name, color: "0969da", description: $description}) { label { id } }
}"#;
        let variables = json!({
            "repository": meta.repository_id,
            "name": name,
            "description": description,
        });
        self.create_label(mutation, variables)
            .await
            .at("creating label")
    }

    async fn describe_label(&self, label_id: &str, description: &str) -> Result<()> {
        let mutation = "mutation($id: ID!, $description: String!) { updateLabel(input: {id: $id, description: $description}) { clientMutationId } }";
        self.run(
            mutation,
            json!({ "id": label_id, "description": description }),
        )
        .await
        .at("updating label")
    }

    /// Unregister a project with no open tickets and mark its label removed, so closed
    /// tickets keep their label and only this repository can take it back. A repository
    /// also loses its board, so closed tickets that were only on the board get the
    /// label first, or they would lose their project with it. A repository with
    /// components keeps them until they are removed, because they use its board.
    pub async fn remove_project(&self, name: &str) -> Result<()> {
        let (summary, on_board) = self
            .with_project(name, async |meta, project| {
                let Some(counted) = self.summarize(meta, project).await? else {
                    return Ok(None);
                };
                if let Some(component) = meta.components(project).first() {
                    return Err(Error::message(format!(
                        "project {} has components: remove {} first",
                        quote(name),
                        component.name
                    )));
                }
                Ok(Some(counted))
            })
            .await?;
        if summary.open > 0 {
            return Err(Error::message(format!(
                "project {} has {} open tickets: close or move them first",
                quote(name),
                summary.open
            )));
        }
        let project = summary.project;
        let fields: Vec<_> = on_board
            .iter()
            .enumerate()
            .map(|(i, ticket)| {
                label_mutation(
                    &format!("label{i}"),
                    "addLabelsToLabelable",
                    &ticket.id,
                    &project.label_id,
                )
            })
            .collect();
        self.write(&fields).await.at("labelling closed tickets")?;
        if project.is_component() {
            // The option goes first, so a failure leaves the component registered and
            // the removal can simply be repeated.
            self.remove_component_option(&project).await?;
        } else if !project.board_id.is_empty() {
            let mutation = "mutation($id: ID!) { deleteProjectV2(input: {projectId: $id}) { clientMutationId } }";
            self.run(mutation, json!({ "id": project.board_id }))
                .await
                .at("deleting board")?;
        }
        self.describe_label(&project.label_id, &removed_description(&project))
            .await?;
        self.refresh_metadata().await.map(drop)
    }

    /// Point a repository's project at the repository's new owner or name. The project
    /// takes the name a new registration of that repository would get, and its label,
    /// its components' labels, and its board are renamed in place, so every ticket,
    /// open or closed, keeps its project and its status. An open handoff's slot moves
    /// with it. Everything is checked before anything is written, and the project's
    /// own label is written last, so a failed move can simply be repeated.
    pub async fn move_project(&self, name: &str, repo: &Repo) -> Result<Project> {
        let meta = self.refresh_metadata().await?;
        let project = meta.known_project(name)?;
        if project.is_component() {
            return Err(Error::message(format!(
                "project {} is a component, which follows its repository: move project {}",
                quote(name),
                project.root()
            )));
        }
        if project.repo == repo.to_string() {
            return Err(registered(project, &project.repo));
        }
        if let Some(other) = meta.repo_project(repo)
            && other.name != project.name
        {
            return Err(registered(other, &other.repo));
        }
        let renamed = self.project_name(repo);
        if let Some(taken) = meta.project(&renamed)
            && taken.name != project.name
        {
            return Err(registered(taken, &taken.repo));
        }
        let moved = |from: &Project| -> Project {
            let name = match from.is_component() {
                true => format!("{renamed}/{}", from.component_name()),
                false => renamed.clone(),
            };
            Project {
                name,
                repo: repo.to_string(),
                ..from.clone()
            }
        };
        let mut family: Vec<(&Project, Project)> = meta
            .components(project)
            .into_iter()
            .map(|component| (component, moved(component)))
            .collect();
        // The project's own label goes last, because it is what registers the move.
        family.push((project, moved(project)));
        for (_, to) in &family {
            check_label_length(&to.label(), "")?;
            if to.is_component() {
                check_description(&to.registration())?;
            }
        }
        let details = self.read_move(repo, &family).await?;
        self.move_slot(&project.repo, &repo.to_string()).await?;
        let mut fields = Vec::new();
        let mut variables = serde_json::Map::new();
        if !project.board_id.is_empty() {
            fields.push(
                "board: updateProjectV2(input: {projectId: $board, title: $title, shortDescription: $description}) { clientMutationId }"
                    .to_owned(),
            );
            variables.insert("board".into(), project.board_id.clone().into());
            variables.insert("title".into(), renamed.clone().into());
            let description = board_description(&details.description, &details.url);
            variables.insert("description".into(), description.into());
        }
        for (i, (from, to)) in family.iter().enumerate() {
            fields.push(format!(
                "label{i}: updateLabel(input: {{id: $id{i}, name: $name{i}, description: $registration{i}}}) {{ clientMutationId }}"
            ));
            variables.insert(format!("id{i}"), from.label_id.clone().into());
            variables.insert(format!("name{i}"), to.label().into());
            variables.insert(format!("registration{i}"), to.label_description().into());
        }
        let parameters: Vec<_> = variables
            .keys()
            .map(|key| {
                let kind = if key == "board" || key.starts_with("id") {
                    "ID!"
                } else {
                    "String!"
                };
                format!("${key}: {kind}")
            })
            .collect();
        let mutation = format!(
            "mutation({}) {{\n  {}\n}}",
            parameters.join(", "),
            fields.join("\n  ")
        );
        self.run(&mutation, Value::Object(variables))
            .await
            .at("moving project")?;
        let mut meta = (*self.refresh_metadata().await?).clone();
        // GitHub can list a renamed board under its old title a moment after renaming
        // it, so the cache gets the title this move wrote.
        if meta.board(&renamed).is_none()
            && let Some(board) = meta
                .boards
                .iter_mut()
                .find(|board| board.id == project.board_id)
        {
            renamed.clone_into(&mut board.title);
            meta.link_boards();
            meta = (*self.save_metadata(meta)?).clone();
        }
        Ok(meta
            .project(&renamed)
            .cloned()
            .unwrap_or_else(|| moved(project)))
    }

    /// Read what the moved project's board describes and confirm that no label holds
    /// a name the move gives, in one request. Renaming a label onto another would fail
    /// partway through the move.
    async fn read_move(&self, repo: &Repo, family: &[(&Project, Project)]) -> Result<RepoDetails> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct LabelId {
            id: String,
        }
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Response {
            code: RepoDetails,
            repository: BTreeMap<String, Option<LabelId>>,
        }
        let renamed: Vec<_> = family
            .iter()
            .filter(|(from, to)| !equal_fold(&from.label(), &to.label()))
            .map(|(_, to)| to.label())
            .collect();
        let mut variables = json!({ "codeOwner": repo.owner, "codeName": repo.name });
        let mut parameters = String::from("$codeOwner: String!, $codeName: String!");
        let mut tracker = String::new();
        if !renamed.is_empty() {
            parameters.push_str(", $owner: String!, $name: String!");
            let labels: Vec<_> = (0..renamed.len())
                .map(|i| {
                    parameters.push_str(&format!(", $label{i}: String!"));
                    format!("label{i}: label(name: $label{i}) {{ id }}")
                })
                .collect();
            tracker = format!(
                "\n  repository(owner: $owner, name: $name) {{ {} }}",
                labels.join(" ")
            );
            for (i, label) in renamed.iter().enumerate() {
                variables[format!("label{i}")] = label.clone().into();
            }
            variables = self.variables(variables);
        }
        let query = format!(
            "query({parameters}) {{\n  code: repository(owner: $codeOwner, name: $codeName) {{ description url }}{tracker}\n}}"
        );
        let response = match self.query::<Response>(&query, variables).await.ok() {
            Ok(response) => response,
            Err(error) if missing(&error, "code") => {
                return Err(Error::message(format!("repository {repo} not found")));
            }
            Err(error) => return Err(error.at("reading repository")),
        };
        for (i, label) in renamed.iter().enumerate() {
            if response
                .repository
                .get(&format!("label{i}"))
                .is_some_and(Option::is_some)
            {
                return Err(Error::message(format!(
                    "label {label} already exists: rename or delete it on GitHub before moving the project"
                )));
            }
        }
        Ok(response.code)
    }

    /// Count a project's tickets. A repository's counts include its components'. A
    /// board created or shared since the cache was written is an ordinary cache miss,
    /// so a project without one refreshes once.
    pub async fn project_summary(&self, project: &Project) -> Result<ProjectSummary> {
        if project.board_id.is_empty() && !self.is_fresh() {
            self.refresh_metadata().await?;
        }
        let (summary, _) = self
            .with_project(&project.name, async |meta, project| {
                self.summarize(meta, project).await
            })
            .await?;
        Ok(summary)
    }

    /// Count labelled tickets in one request. Board-only tickets are read rather than
    /// counted, because a search count would include tickets labelled for another
    /// project. `None` means the cached components are stale.
    async fn summarize(
        &self,
        meta: &Metadata,
        project: &Project,
    ) -> Result<Option<(ProjectSummary, Vec<Ticket>)>> {
        #[derive(Default, Deserialize)]
        #[serde(default, rename_all = "camelCase")]
        struct Count {
            issue_count: usize,
        }
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Response {
            repository: ListRepository,
            open: Count,
            closed: Count,
        }
        let place = "counting tickets";
        let labels = meta.scope_labels(project);
        let on_board = self
            .board_only_tickets(
                meta,
                project,
                &[STATE_OPEN, STATE_CLOSED],
                &ListOptions::default(),
                &mut Tally::default(),
            )
            .await
            .at(place)?;
        let query = format!(
            "query($owner: String!, $name: String!, $open: String!, $closed: String!, $registrations: String, $checkRegistrations: Boolean!) {{
  repository(owner: $owner, name: $name) {{ {REGISTRATION_FIELDS} }}
  open: search(query: $open, type: ISSUE, first: 1) {{ issueCount }}
  closed: search(query: $closed, type: ISSUE, first: 1) {{ issueCount }}
}}"
        );
        let base = format!("repo:{} {} is:issue", self.repo, label_scope(&labels));
        let mut variables: Value = self.variables(registration_variables(project));
        variables["open"] = format!("{base} is:open").into();
        variables["closed"] = format!("{base} is:closed").into();
        let response: Response = self.query(&query, variables).await.ok().at(place)?;
        if meta.stale_components(project, &response.repository.registrations.nodes) {
            return Ok(None);
        }
        let open = on_board.iter().filter(|ticket| ticket.is_open()).count();
        let summary = ProjectSummary {
            project: project.clone(),
            open: response.open.issue_count + open,
            closed: response.closed.issue_count + on_board.len() - open,
        };
        Ok(Some((summary, on_board)))
    }

    /// Explain a project registered without a usable board.
    pub fn no_board(&self, project: &Project) -> Error {
        let account = match &self.account {
            Some(account) => format!("GitHub account {account}"),
            None => "the current GitHub account".to_owned(),
        };
        Error::BoardMissing(format!(
            "project {} is registered but its board is missing or inaccessible to {account}: ask the tracker owner to run issue-tracker project add {}, which recreates a missing board and gives the configured agent account Write access to it",
            project.name, project.repo
        ))
    }
}
