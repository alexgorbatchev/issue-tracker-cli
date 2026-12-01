//! Files attached to tickets and comments.

use super::{
    Client,
    assets::is_media,
    metadata::create_private_dirs,
    mime,
    ticket::{EditOptions, check_body_length, check_files},
};
use crate::{
    error::{At, Error, Result},
    github::{
        gh,
        http::{Body, Method, Request},
    },
    process,
    text::{clean_native, exit_reason, slash_base},
};
use reqwest::header::AUTHORIZATION;
use serde_json::json;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::io::AsyncWriteExt;

impl Client {
    /// Upload files to a ticket's body. With a body, it replaces the ticket's and the
    /// body's references to the files are pointed at them; otherwise the files are
    /// appended to the current body. Images and video go through gh, the one operation
    /// that runs it, because GitHub's attachment endpoint is undocumented.
    pub async fn add_attachments(
        &self,
        number: i64,
        body: Option<&str>,
        files: &[String],
    ) -> Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        check_files(files)?;
        let current = match body {
            Some(body) => Some(body.to_owned()),
            None if files.iter().all(|file| is_media(file)) => None,
            None => Some(self.ticket_body(number).await?),
        };
        let (text, media) = self
            .link_files(number, current.as_deref().unwrap_or_default(), files)
            .await?;
        check_body_length(&text)?;
        if media.is_empty() {
            let edit = EditOptions {
                body: Some(text),
                ..EditOptions::default()
            };
            return self.edit_body(number, &edit).await;
        }
        let mut args = vec!["issue".into(), "edit".into()];
        let stdin = current.map(|_| text);
        args.extend(self.gh_args(number, stdin.is_some(), &media));
        self.run_gh(stdin, &args).await
    }

    /// Change only a body, which cannot lead back here through an attachment.
    async fn edit_body(&self, number: i64, edit: &EditOptions) -> Result<()> {
        Box::pin(self.edit_ticket(number, edit)).await
    }

    /// Add a comment to a ticket, with files attached where its text references them,
    /// or after it.
    pub async fn add_comment(&self, number: i64, body: &str, files: &[String]) -> Result<()> {
        check_body_length(body)?;
        check_files(files)?;
        let (text, media) = self.link_files(number, body, files).await?;
        check_body_length(&text)?;
        if !media.is_empty() {
            let mut args = vec!["issue".into(), "comment".into()];
            args.extend(self.gh_args(number, true, &media));
            return self.run_gh(Some(text), &args).await;
        }
        let ids = self.issue_ids(&[number]).await?;
        let mutation = "mutation($id: ID!, $body: String!) { addComment(input: {subjectId: $id, body: $body}) { clientMutationId } }";
        self.run(mutation, json!({ "id": ids[&number], "body": text }))
            .await
    }

    fn gh_args(&self, number: i64, reads_body: bool, files: &[String]) -> Vec<String> {
        let mut args = vec![number.to_string(), "--repo".into(), self.repo.to_string()];
        if reads_body {
            args.extend(["--body-file".into(), "-".into()]);
        }
        for file in files {
            args.extend(["--attach".into(), file.clone()]);
        }
        args
    }

    /// Run gh with a body on standard input, so that gh can place the images the body
    /// references. It gets the client's token so that gh writes as the same account,
    /// which can differ from gh's active one.
    async fn run_gh(&self, stdin: Option<String>, args: &[String]) -> Result<()> {
        let path = gh::path().at("uploading attachments needs the gh binary")?;
        let failed = |reason: String| Error::message(format!("uploading attachments: {reason}"));
        let mut command = tokio::process::Command::from(process::command(&path));
        command
            .args(args)
            .env("GH_TOKEN", &self.token)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let run = async {
            let mut child = command
                .spawn()
                .map_err(|error| failed(format!("{}: ", gh::start_error(&path, &error))))?;
            let input = child.stdin.take();
            let feed = async {
                if let (Some(mut input), Some(text)) = (input, stdin) {
                    // gh may stop reading early; its exit status says whether it failed.
                    let _ = input.write_all(text.as_bytes()).await;
                }
            };
            let (output, ()) = tokio::join!(child.wait_with_output(), feed);
            output.map_err(|error| failed(error.to_string()))
        };
        let output = self.plain.limited.until_cancelled(run).await;
        let output = match output {
            Err(Error::Interrupted(_)) => return Err(failed("signal: killed: ".into())),
            output => output?,
        };
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(failed(format!(
            "{}: {}",
            exit_reason(output.status),
            stderr.trim()
        )))
    }

    /// Download a ticket's attachments into a directory and return their paths.
    pub async fn pull_attachments(&self, number: i64, dir: &Path) -> Result<Vec<PathBuf>> {
        check_outside_worktree(dir)?;
        let detail = self.inspect_ticket(number).await?;
        create_private_dirs(dir).at("creating attachment directory")?;
        let release_asset = self.release_asset_url();
        let mut ids: Option<HashMap<String, i64>> = None;
        let mut files = Vec::with_capacity(detail.attachments.len());
        for link in &detail.attachments {
            files.push(if release_asset.is_match(link) {
                let ids = match &mut ids {
                    Some(ids) => ids,
                    none => none.insert(self.asset_ids().await?),
                };
                self.download_asset(link, ids, dir).await?
            } else {
                self.download(link, dir).await?
            });
        }
        Ok(files)
    }

    /// Fetch one attachment. Its URL is GitHub's own, so the token only reaches
    /// github.com, and GitHub's redirect to its storage host goes without it.
    async fn download(&self, link: &str, dir: &Path) -> Result<PathBuf> {
        let request = Request::new(Method::GET, link, Body::Empty)?
            .header(AUTHORIZATION, &format!("Bearer {}", self.token))?;
        self.save(request, dir, |media_type| attachment_name(link, media_type))
            .await
    }
}

/// Stop a pull into a tracked location, where a later git add would publish a private
/// screenshot. Ignored paths inside a worktree are allowed.
fn check_outside_worktree(dir: &Path) -> Result<()> {
    let absolute = std::path::absolute(dir)
        .map(|path| PathBuf::from(clean_native(&path.to_string_lossy())))
        .map_err(|error| Error::message(error.to_string()).at("resolving attachment directory"))?;
    let Some(existing) = absolute.ancestors().find(|path| path.exists()) else {
        return Ok(());
    };
    let git = |args: &[&std::ffi::OsStr]| {
        process::command("git")
            .arg("-C")
            .arg(existing)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    };
    let inside = git(&["rev-parse".as_ref(), "--is-inside-work-tree".as_ref()]);
    if !inside || git(&["check-ignore".as_ref(), "-q".as_ref(), absolute.as_os_str()]) {
        return Ok(());
    }
    Err("attachment directory is inside a Git worktree and not ignored: choose an ignored or external directory".into())
}

fn attachment_name(url: &str, media_type: &str) -> String {
    let name = slash_base(url);
    let extension = match mime::extension(name) {
        "" => mime::extension_of(media_type).unwrap_or_default(),
        _ => "",
    };
    format!("{name}{extension}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downloads_are_named_after_their_link_and_type() {
        for (url, media_type, want) in [
            (
                "https://github.com/user-attachments/assets/abc",
                "image/png",
                "abc.png",
            ),
            (
                "https://github.com/user-attachments/files/1/report.pdf",
                "application/pdf",
                "report.pdf",
            ),
            ("https://github.com/user-attachments/assets/abc", "", "abc"),
            (
                "https://github.com/user-attachments/assets/abc",
                "application/x-unknown-thing",
                "abc",
            ),
        ] {
            assert_eq!(attachment_name(url, media_type), want);
        }
    }
}
