//! Project commands.

use super::{App, parse::Invocation};
use crate::{
    error::{Error, Result},
    tracker::{self, ImportOptions, Repo},
};

impl App<'_> {
    pub(super) async fn project_add(&mut self, run: &Invocation<'_>) -> Result<()> {
        let (dir, name) = (run.text("path"), run.text("name"));
        if !name.is_empty() && dir.is_empty() {
            return Err("--name names a component: pass --path too".into());
        }
        let session = self.open(run)?;
        let repo = match run.args.first() {
            Some(value) => Repo::parse(value)?,
            None => tracker::current_repo()
                .map_err(|error| error.wrap("not in a GitHub repository: ", ": pass owner/repo"))?,
        };
        let project = if dir.is_empty() {
            session.client.add_project(&repo).await?
        } else {
            session.client.add_component(&repo, &dir, &name).await?
        };
        let place = if project.is_component() {
            format!("{} in {}", project.path, project.repo)
        } else {
            project.repo.clone()
        };
        self.output
            .report(format!("registered project {} for {place}", project.name))
    }

    pub(super) async fn project_inspect(&mut self, run: &Invocation<'_>) -> Result<()> {
        let session = self.open(run)?;
        let name = run.args.first().filter(|name| !name.is_empty());
        let project = session
            .require_project(name.map(String::as_str), "name a project")
            .await?;
        let summary = session.client.project_summary(&project).await?;
        if summary.project.board_id.is_empty() {
            self.output
                .warn(session.client.no_board(&summary.project))?;
        }
        self.output.summary(&summary)
    }

    pub(super) async fn project_list(&mut self, run: &Invocation<'_>) -> Result<()> {
        let session = self.open(run)?;
        let projects = session.client.projects().await?;
        self.output.projects(&projects)
    }

    pub(super) async fn project_rm(&mut self, run: &Invocation<'_>) -> Result<()> {
        if !run.switch("yes") {
            return Err("this unregisters the project and deletes a repository's board: pass --yes to confirm".into());
        }
        let session = self.open(run)?;
        let name = &run.args[0];
        session.client.remove_project(name).await?;
        self.output.report(format!("removed project {name}"))
    }

    pub(super) async fn project_move(&mut self, run: &Invocation<'_>) -> Result<()> {
        let repo = Repo::parse(&run.args[1])?;
        let session = self.open(run)?;
        let name = &run.args[0];
        let project = session.client.move_project(name, &repo).await?;
        self.output.report(format!(
            "moved project {name} to {} for {}",
            project.name, project.repo
        ))
    }

    pub(super) async fn project_sync(&mut self, run: &Invocation<'_>) -> Result<()> {
        let all = run.switch("all-projects");
        if all && run.args.len() == 1 {
            return Err("name a project or pass --all-projects, not both".into());
        }
        let session = self.open(run)?;
        let projects = if all {
            session.client.projects().await?
        } else {
            let name = run.args.first().filter(|name| !name.is_empty());
            let remedy = "name a project, or pass --all-projects for every project";
            vec![
                session
                    .require_project(name.map(String::as_str), remedy)
                    .await?,
            ]
        };
        let result = session.client.sync_descriptions(projects).await?;
        self.output.report(format!(
            "updated {} of {} board descriptions",
            result.updated.len(),
            result.boards
        ))?;
        if result.problems.is_empty() {
            return Ok(());
        }
        Err(Error::message(format!(
            "could not sync {} projects: {}",
            result.problems.len(),
            result.problems.join("; ")
        )))
    }

    pub(super) async fn project_scan(&mut self, run: &Invocation<'_>) -> Result<()> {
        let session = self.open(run)?;
        let scans = session.client.scan_repos(&run.texts("author")).await?;
        self.output.scans(&scans)
    }

    pub(super) async fn project_import(&mut self, run: &Invocation<'_>) -> Result<()> {
        let repo = Repo::parse(&run.args[0])?;
        let session = self.open(run)?;
        let options = ImportOptions {
            repo: repo.clone(),
            authors: run.texts("author"),
            dry_run: run.switch("dry-run"),
            limit: run.number("limit"),
        };
        let output = &mut self.output;
        let result = session
            .client
            .import_issues(&options, |source, ticket| {
                output.report(format!("moved {repo}#{source} to #{ticket}"))
            })
            .await?;
        self.output.report(format!(
            "{repo}: moved {}, {} left to move, skipped {} with text from other people",
            result.moved, result.remaining, result.skipped
        ))
    }
}
