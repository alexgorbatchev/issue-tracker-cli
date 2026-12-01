//! Files GitHub's attachment endpoint refuses, kept as assets of a prerelease. They are
//! served only to people with access to the tracker.

use super::{Client, encode, mime, prune};
use crate::{
    error::{At, Error, Result},
    github::{
        gh,
        http::{Body, Method, Request, parse_json},
    },
    text::{clean_native, os_reason, path_error, path_unescape, query_escape, slash_base},
};
use regex::{Captures, Regex, escape};
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::LazyLock,
};

/// The tag of the prerelease that holds the files.
const TAG: &str = "attachments";

/// The files GitHub's attachment endpoint accepts, which gh uploads. Every other file
/// becomes an asset of the attachments release.
const MEDIA: [&str; 9] = [
    ".png", ".jpg", ".jpeg", ".gif", ".webp", ".svg", ".mp4", ".mov", ".webm",
];

pub fn is_media(file: &str) -> bool {
    let extension = mime::extension(file).to_lowercase();
    MEDIA.contains(&extension.as_str())
}

/// Matches a Markdown link or image target, such as the ./run.log in [log](./run.log).
static FILE_REFERENCE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\]\(([^()\t\n\f\r ]+)\)").expect("the pattern is valid"));

#[derive(Default, Deserialize)]
#[serde(default)]
struct Asset {
    id: i64,
    name: String,
    browser_download_url: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Release {
    id: i64,
}

fn append_paragraph(body: &str, paragraph: &str) -> String {
    if body.is_empty() {
        return paragraph.to_owned();
    }
    format!("{body}\n\n{paragraph}")
}

/// A file's own name.
fn base_name(file: &str) -> String {
    Path::new(file).file_name().map_or_else(
        || slash_base(file).to_owned(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// The asset name a link points at.
pub fn linked_name(link: &str) -> Result<String, String> {
    path_unescape(slash_base(link))
}

impl Client {
    /// Upload each file gh cannot to the attachments release and link it from the body:
    /// a reference such as [log](./run.log) is pointed at the asset, and a file the
    /// text does not reference is appended. Returns the body and the files left for gh.
    pub(super) async fn link_files(
        &self,
        number: i64,
        body: &str,
        files: &[String],
    ) -> Result<(String, Vec<String>)> {
        let (media, other): (Vec<_>, Vec<_>) =
            files.iter().cloned().partition(|file| is_media(file));
        let mut body = body.to_owned();
        if other.is_empty() {
            return Ok((body, media));
        }
        let release = self.attachments_release().await?;
        for file in other {
            let link = self.upload_asset(release, number, &file).await?;
            let path = clean_native(&file);
            let mut referenced = false;
            let linked = FILE_REFERENCE.replace_all(&body, |found: &Captures| {
                if clean_native(&found[1]) != path {
                    return found[0].to_owned();
                }
                referenced = true;
                format!("]({link})")
            });
            body = linked.into_owned();
            if !referenced {
                body = append_paragraph(&body, &format!("[{}]({link})", base_name(&file)));
            }
        }
        Ok((body, media))
    }

    /// The attachments release, or `None` when there is none.
    pub(super) async fn find_release(&self) -> Result<Option<i64>> {
        match self.read_release().await {
            Ok(id) => Ok(Some(id)),
            Err(error) if error.is_not_found() => Ok(None),
            Err(error) => Err(error.at("reading attachments release")),
        }
    }

    async fn read_release(&self) -> Result<i64> {
        let path = format!("repos/{}/releases/tags/{TAG}", self.repo);
        let found: Release = self.rest_json(Method::GET, &path, None).await?;
        Ok(found.id)
    }

    /// The attachments release, created on first use. Two agents can create it at once,
    /// so the one GitHub refuses reads the other's.
    async fn attachments_release(&self) -> Result<i64> {
        if let Some(id) = self.find_release().await? {
            return Ok(id);
        }
        let release = encode(&json!({
            "tag_name": TAG,
            "name": "Ticket attachments",
            "prerelease": true,
            "make_latest": "false",
            "body": "Files attached to tickets by issue-tracker. Deleting an asset breaks the links to it.",
        }));
        let path = format!("repos/{}/releases", self.repo);
        let created = self
            .rest_json::<Release>(Method::POST, &path, Some(release))
            .await;
        match created {
            Ok(release) => Ok(release.id),
            Err(error) if error.is_unprocessable() => self.read_release().await,
            Err(error) => Err(error),
        }
        .at("creating attachments release")
    }

    /// Store a file in the attachments release, named after its ticket and a random
    /// part so that names never collide, and return the URL people open it at.
    async fn upload_asset(&self, release: i64, number: i64, file: &str) -> Result<String> {
        let path = Path::new(file);
        let failed = |operation: &str, error: &std::io::Error| {
            Error::message(path_error(operation, path, error)).at("attachment")
        };
        let size = std::fs::File::open(path)
            .and_then(|file| file.metadata())
            .map_err(|error| failed("open", &error))?
            .len();
        let name = format!("{number}-{:08x}-{}", rand::random::<u32>(), base_name(file));
        let target = format!(
            "https://uploads.{}/repos/{}/releases/{release}/assets?name={}",
            gh::HOST,
            self.repo,
            query_escape(&name)
        );
        let body = Body::File(path.to_path_buf(), size);
        let request = Request::new(Method::POST, &target, body)?
            .header(CONTENT_TYPE, mime::type_of(path))?
            .header(ACCEPT, "application/vnd.github+json")?
            .header(AUTHORIZATION, &format!("Bearer {}", self.token))?;
        let place = format!("uploading {file}");
        let mut response = self.plain.send(request).await.at(&place)?;
        if response.status != 201 {
            // What arrives of the explanation is shown, however the rest fails.
            let mut body = Vec::new();
            while body.len() < 1024
                && let Ok(Some(chunk)) = response.chunk().await
            {
                body.extend(chunk);
            }
            let shown = String::from_utf8_lossy(&body[..body.len().min(1024)]);
            return Err(Error::message(format!(
                "{place}: HTTP {}: {}",
                response.status,
                shown.trim()
            )));
        }
        let body = response.bytes().await.at(&place)?;
        let asset: Asset = super::decode(Some(parse_json(&body).at(&place)?)).at(&place)?;
        Ok(asset.browser_download_url)
    }

    /// Matches the links `link_files` writes, for this tracker only.
    pub(super) fn release_asset_pattern(&self) -> String {
        format!(
            r"https://github\.com/{}/releases/download/{TAG}/[^\t\n\f\r ()<>\[\]]+",
            escape(&self.repo.to_string())
        )
    }

    pub(super) fn release_asset_url(&self) -> Regex {
        Regex::new(&self.release_asset_pattern()).expect("an escaped name keeps the pattern valid")
    }

    /// The attachments release's asset names and their IDs.
    pub(super) async fn asset_ids(&self) -> Result<HashMap<String, i64>> {
        match self.find_release().await? {
            Some(release) if release != 0 => self.list_assets(release).await,
            _ => Err("the tracker has no attachments release".into()),
        }
    }

    /// A release's asset names and their IDs, 100 per request.
    pub(super) async fn list_assets(&self, release: i64) -> Result<HashMap<String, i64>> {
        let mut ids = HashMap::new();
        for page in 1.. {
            let path = format!(
                "repos/{}/releases/{release}/assets?per_page=100&page={page}",
                self.repo
            );
            let assets: Vec<Asset> = match self.rest(Method::GET, &path, None).await {
                Ok(list) => serde_json::from_value(prune(
                    list.filter(|list| !list.is_null()).unwrap_or(json!([])),
                ))
                .map_err(|error| Error::message(format!("json: {error}"))),
                Err(error) => Err(error),
            }
            .at("listing attachments")?;
            let count = assets.len();
            ids.extend(assets.into_iter().map(|asset| (asset.name, asset.id)));
            if count < 100 {
                break;
            }
        }
        Ok(ids)
    }

    /// Fetch a release asset through the API, which redirects to GitHub's storage host
    /// without the token.
    pub(super) async fn download_asset(
        &self,
        link: &str,
        ids: &HashMap<String, i64>,
        dir: &Path,
    ) -> Result<PathBuf> {
        let name = linked_name(link)
            .map_err(|reason| Error::message(format!("reading {link}: {reason}")))?;
        let id = ids.get(&name).ok_or_else(|| {
            Error::message(format!(
                "attachment {name} is no longer in the attachments release"
            ))
        })?;
        let target = format!(
            "https://api.{}/repos/{}/releases/assets/{id}",
            gh::HOST,
            self.repo
        );
        let request = Request::new(Method::GET, &target, Body::Empty)?
            .header(ACCEPT, "application/octet-stream")?
            .header(AUTHORIZATION, &format!("Bearer {}", self.token))?;
        self.save(request, dir, |_| name).await
    }

    /// Write a download into a directory, under the name the response's type gives.
    pub(super) async fn save(
        &self,
        request: Request,
        dir: &Path,
        name: impl FnOnce(&str) -> String,
    ) -> Result<PathBuf> {
        let url = request.url.clone();
        let mut response = self
            .plain
            .send(request)
            .await
            .at("downloading attachment")?;
        if response.status != 200 {
            return Err(Error::message(format!(
                "downloading {url}: HTTP {}",
                response.status
            )));
        }
        let path = dir.join(name(&response.media_type()));
        let path = PathBuf::from(clean_native(&path.to_string_lossy()));
        let mut options = std::fs::OpenOptions::new();
        options.create(true).write(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&path).map_err(|error| {
            Error::message(path_error("open", &path, &error)).at("creating attachment file")
        })?;
        let place = "writing attachment";
        while let Some(chunk) = response.chunk().await.at(place)? {
            std::io::Write::write_all(&mut file, &chunk).map_err(|error| {
                Error::message(format!("write {}: {}", path.display(), os_reason(&error))).at(place)
            })?;
        }
        Ok(path)
    }
}
