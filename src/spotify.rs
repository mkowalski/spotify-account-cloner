use crate::{
    migrate::{CreateRejected, Destination, Entry, Playlist, Snapshot, library_order},
    oauth::Session,
};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::{
    Method, StatusCode,
    blocking::{Client, RequestBuilder, Response},
    header::RETRY_AFTER,
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{ErrorKind, Read},
    path::Path,
    thread,
    time::Duration,
};
use url::Url;

pub const READ_SCOPES: &[&str] = &[
    "user-library-read",
    "user-follow-read",
    "playlist-read-private",
    "playlist-read-collaborative",
];
pub const WRITE_SCOPES: &[&str] = &[
    "user-library-modify",
    "user-follow-modify",
    "playlist-modify-private",
    "playlist-modify-public",
];
const API: &str = "https://api.spotify.com/v1/";
const PLAYLIST_PARAMS: &[(&str, &str)] = &[("additional_types", "episode")];

#[derive(Debug, Deserialize)]
pub struct Account {
    pub account_id: String,
    pub id: String,
    pub display_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Owner {
    id: String,
    account_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PlaylistSummary {
    id: String,
    name: String,
    description: Option<String>,
    public: Option<bool>,
    #[serde(default)]
    collaborative: bool,
    owner: Owner,
}

impl PlaylistSummary {
    fn owned_by(&self, account: &Account) -> bool {
        self.owner.id == account.id || self.owner.account_id.as_deref() == Some(&account.account_id)
    }
}

#[derive(Deserialize)]
struct Page<T> {
    items: Vec<T>,
    next: Option<String>,
}

#[derive(Debug)]
struct HttpError {
    status: StatusCode,
    operation: String,
    quota_exceeded: bool,
    retry_after: Option<u64>,
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} returned HTTP {}", self.operation, self.status)?;
        if self.quota_exceeded {
            write!(f, " (quota exceeded)")?;
        }
        if let Some(seconds) = self.retry_after {
            write!(f, "; Retry-After: {seconds} s")?;
        }
        Ok(())
    }
}

impl std::error::Error for HttpError {}

fn has_status(error: &anyhow::Error, statuses: &[StatusCode]) -> bool {
    error
        .downcast_ref::<HttpError>()
        .is_some_and(|error| statuses.contains(&error.status))
}

pub struct Spotify {
    client: Client,
    session: Session,
    base: Url,
    covers: HashMap<String, String>,
}

impl Spotify {
    pub fn personal(client: Client, session: Session) -> Self {
        Self::new(
            client,
            session,
            Url::parse(API).expect("valid Spotify API URL"),
        )
    }

    fn new(client: Client, session: Session, base: Url) -> Self {
        Self {
            client,
            session,
            base,
            covers: HashMap::new(),
        }
    }

    fn url(&self, endpoint: &str, params: &[(&str, &str)]) -> Url {
        let mut url = self.base.join(endpoint).expect("valid Spotify endpoint");
        if !params.is_empty() {
            url.query_pairs_mut().extend_pairs(params);
        }
        url
    }

    fn send(&mut self, request: RequestBuilder, operation: &str) -> Result<Response> {
        let mut refreshed = false;
        let mut rate_retries = 0;
        loop {
            let response = request
                .try_clone()
                .context("clone Spotify request")?
                .bearer_auth(self.session.access(&self.client)?)
                .send()
                .map_err(|error| error.without_url())
                .with_context(|| operation.to_owned())?;
            let status = response.status();
            if status.is_success() {
                return Ok(response);
            }
            if status == StatusCode::UNAUTHORIZED && !refreshed {
                self.session.refresh(&self.client)?;
                refreshed = true;
                continue;
            }
            let mut error = HttpError {
                status,
                operation: operation.into(),
                quota_exceeded: false,
                retry_after: None,
            };
            if status == StatusCode::TOO_MANY_REQUESTS {
                error.retry_after = response
                    .headers()
                    .get(RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.parse().ok());
                let mut body = Vec::new();
                // Only inspect a small error body. Never log response contents.
                if response.take(8192).read_to_end(&mut body).is_err() {
                    return Err(error).context("could not read Spotify rate-limit response");
                }
                error.quota_exceeded = serde_json::from_slice::<Value>(&body)
                    .is_ok_and(|value| value["error"]["reason"] == "QUOTA_EXCEEDED");
                let delay = error.retry_after.unwrap_or(1);
                if !error.quota_exceeded && rate_retries < 2 && delay <= 30 {
                    rate_retries += 1;
                    thread::sleep(Duration::from_secs(delay));
                    continue;
                }
            }
            return Err(error.into());
        }
    }

    fn json<T: DeserializeOwned>(
        &mut self,
        method: Method,
        url: Url,
        body: Option<Value>,
    ) -> Result<T> {
        let operation = format!("{method} {}", url.path());
        let mut request = self.client.request(method, url);
        if let Some(body) = body {
            request = request.json(&body);
        }
        self.send(request, &operation)?
            .json()
            .map_err(|error| error.without_url())
            .with_context(|| format!("decode {operation}"))
    }

    fn pages<T: DeserializeOwned>(
        &mut self,
        endpoint: &str,
        params: &[(&str, &str)],
        envelope: Option<&str>,
    ) -> Result<Vec<T>> {
        let mut url = self.url(endpoint, &[("limit", "50")]);
        let expected_path = url.path().to_owned();
        let mut visited = HashSet::new();
        let mut items = Vec::new();
        loop {
            for (key, value) in params {
                if !url.query_pairs().any(|(name, _)| name == *key) {
                    url.query_pairs_mut().append_pair(key, value);
                }
            }
            ensure!(
                visited.insert(url.clone()),
                "Spotify pagination loop at {expected_path}"
            );
            let page = if let Some(key) = envelope {
                let mut value: Value = self.json(Method::GET, url, None)?;
                serde_json::from_value::<Page<T>>(value[key].take())
                    .with_context(|| format!("decode Spotify {key} page"))?
            } else {
                self.json(Method::GET, url, None)?
            };
            items.extend(page.items);
            match page.next {
                Some(next) => {
                    url = validate_next(
                        &self.base,
                        &expected_path,
                        Url::parse(&next)
                            .map_err(|_| anyhow::anyhow!("invalid Spotify pagination URL"))?,
                    )?
                }
                None => return Ok(items),
            }
        }
    }

    pub fn account(&mut self) -> Result<Account> {
        self.json(Method::GET, self.url("me", &[]), None)
    }

    fn playlists(&mut self) -> Result<Vec<PlaylistSummary>> {
        self.pages("me/playlists", &[], None)
    }

    pub fn snapshot(&mut self, source: &Account, follow_users: &[String]) -> Result<Snapshot> {
        let mut snapshot = Snapshot::default();
        let mut entries = Vec::new();
        for (kind, path) in [
            ("track", "me/tracks"),
            ("album", "me/albums"),
            ("episode", "me/episodes"),
            ("show", "me/shows"),
            ("audiobook", "me/audiobooks"),
        ] {
            let items: Vec<Value> = self.pages(path, &[], None)?;
            for item in items.iter().rev() {
                entries.extend(saved_entry(item, kind, &mut snapshot.warnings)?);
            }
        }
        let artists: Vec<Value> =
            self.pages("me/following", &[("type", "artist")], Some("artists"))?;
        for artist in artists {
            entries.extend(saved_entry(&artist, "artist", &mut snapshot.warnings)?);
        }
        for user in follow_users {
            ensure!(valid_user_id(user), "invalid Spotify user ID: {user:?}");
            entries.push(Entry::new(format!("spotify:user:{user}"), None)?);
        }

        let mut seen = HashSet::new();
        for summary in self.playlists()?.into_iter().rev() {
            if !seen.insert(summary.id.clone()) {
                continue;
            }
            ensure!(valid_catalog_id(&summary.id), "invalid source playlist ID");
            if !summary.owned_by(source) {
                entries.push(Entry::new(
                    format!("spotify:playlist:{}", summary.id),
                    None,
                )?);
                if summary.collaborative {
                    snapshot.warnings.push(format!(
                        "following collaborative playlist {:?} by reference; access and collaborator roles are not copied",
                        summary.name
                    ));
                }
                continue;
            }
            let items = match self.read_items(&summary.id) {
                Ok(items) => items,
                Err(error)
                    if has_status(&error, &[StatusCode::FORBIDDEN, StatusCode::NOT_FOUND]) =>
                {
                    snapshot.warnings.push(format!(
                        "cannot read owned playlist {:?}: {error}",
                        summary.name
                    ));
                    continue;
                }
                Err(error) => return Err(error),
            };
            let total = items.len();
            let items: Vec<_> = items.into_iter().flatten().collect();
            if items.len() < total {
                snapshot.warnings.push(format!(
                    "playlist {:?} ({}): skipped {} local, unavailable, or unsupported item(s)",
                    summary.name,
                    summary.id,
                    total - items.len()
                ));
            }
            snapshot.playlists.push(Playlist {
                id: summary.id,
                name: summary.name,
                description: summary.description,
                public: summary.public.unwrap_or(false),
                collaborative: summary.collaborative && summary.public != Some(true),
                items,
            });
        }
        snapshot.library = library_order(entries);
        Ok(snapshot)
    }

    /// Preflight supplied covers before any destination writes.
    pub fn load_covers(&mut self, directory: &Path, playlists: &[Playlist]) -> Result<()> {
        ensure!(directory.is_dir(), "covers directory does not exist");
        for playlist in playlists {
            ensure!(valid_catalog_id(&playlist.id), "invalid source playlist ID");
            let path = directory.join(format!("{}.jpg", playlist.id));
            let file = match File::open(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(error).with_context(|| format!("read cover {}", path.display()));
                }
            };
            ensure!(
                file.metadata()?.is_file(),
                "cover {} must be a regular file",
                path.display()
            );
            let mut raw = Vec::new();
            file.take(192 * 1024 + 1).read_to_end(&mut raw)?;
            ensure!(
                raw.len() <= 192 * 1024,
                "cover {} exceeds Spotify's 256 KiB base64 limit",
                path.display()
            );
            ensure!(
                raw.starts_with(&[0xff, 0xd8, 0xff]) && raw.ends_with(&[0xff, 0xd9]),
                "cover {} must be a JPEG",
                path.display()
            );
            self.covers
                .insert(playlist.id.clone(), STANDARD.encode(raw));
        }
        Ok(())
    }
}

fn validate_next(base: &Url, expected_path: &str, next: Url) -> Result<Url> {
    ensure!(
        next.origin() == base.origin()
            && next.path() == expected_path
            && next.username().is_empty()
            && next.password().is_none()
            && next.fragment().is_none(),
        "Spotify returned an unexpected pagination target for {expected_path}"
    );
    Ok(next)
}

fn valid_catalog_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

pub fn valid_user_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

fn valid_uri(uri: &str, kind: &str) -> bool {
    uri.strip_prefix("spotify:")
        .and_then(|rest| rest.split_once(':'))
        .is_some_and(|(actual, id)| actual == kind && valid_catalog_id(id))
}

fn catalog_uri(item: &Value, kind: &str) -> Option<String> {
    if item["is_local"].as_bool() == Some(true) {
        return None;
    }
    let uri = item["linked_from"]["uri"]
        .as_str()
        .or(item["uri"].as_str())?;
    valid_uri(uri, kind).then(|| uri.to_owned())
}

fn saved_entry(item: &Value, kind: &str, warnings: &mut Vec<String>) -> Result<Option<Entry>> {
    let resource = item.get(kind).unwrap_or(item);
    match catalog_uri(resource, kind) {
        Some(uri) => Ok(Some(Entry::new(uri, item["added_at"].as_str())?)),
        None => {
            warnings.push(format!("skipped a saved {kind} without a transferable URI"));
            Ok(None)
        }
    }
}

fn playlist_item(wrapper: &Value) -> Option<String> {
    if wrapper["is_local"].as_bool() == Some(true) {
        return None;
    }
    let item = wrapper.get("item").or_else(|| wrapper.get("track"))?;
    catalog_uri(item, "track").or_else(|| catalog_uri(item, "episode"))
}

fn playlist_path(id: &str, suffix: &str) -> Result<String> {
    ensure!(
        valid_catalog_id(id),
        "invalid destination/source playlist ID"
    );
    Ok(format!("playlists/{id}{suffix}"))
}

impl Destination for Spotify {
    fn contains(&mut self, uris: &[String]) -> Result<Vec<bool>> {
        self.json(
            Method::GET,
            self.url("me/library/contains", &[("uris", &uris.join(","))]),
            None,
        )
    }

    fn save(&mut self, uri: &str) -> Result<bool> {
        let request = self
            .client
            .put(self.url("me/library", &[("uris", uri)]))
            .header(reqwest::header::CONTENT_LENGTH, "0");
        match self.send(request, "PUT /v1/me/library") {
            Ok(_) => Ok(true),
            Err(error) if has_status(&error, &[StatusCode::BAD_REQUEST, StatusCode::NOT_FOUND]) => {
                Ok(false)
            }
            // Spotify may reject a followed playlist that's private to the source.
            Err(error)
                if uri.starts_with("spotify:playlist:")
                    && has_status(&error, &[StatusCode::FORBIDDEN]) =>
            {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    fn find_staging(&mut self, marker: &str) -> Result<Option<String>> {
        let account = self.account()?;
        let mut matches = self.playlists()?.into_iter().filter(|item| {
            item.name == marker && item.public == Some(false) && item.owned_by(&account)
        });
        let found = matches.next();
        ensure!(
            matches.next().is_none(),
            "multiple private staging playlists match {marker:?}"
        );
        Ok(found.map(|item| item.id))
    }

    fn staging_is_listed(&mut self, id: &str) -> Result<bool> {
        Ok(self.playlists()?.iter().any(|playlist| playlist.id == id))
    }

    fn create_staging(&mut self, marker: &str) -> Result<String> {
        #[derive(Deserialize)]
        struct Created {
            id: String,
        }
        let result = self.json(
            Method::POST,
            self.url("me/playlists", &[]),
            Some(json!({"name": marker, "public": false})),
        );
        let response: Created = match result {
            Err(error)
                if has_status(
                    &error,
                    &[
                        StatusCode::BAD_REQUEST,
                        StatusCode::UNAUTHORIZED,
                        StatusCode::FORBIDDEN,
                        StatusCode::NOT_FOUND,
                        StatusCode::TOO_MANY_REQUESTS,
                    ],
                ) =>
            {
                return Err(error).context(CreateRejected);
            }
            other => other?,
        };
        ensure!(
            valid_catalog_id(&response.id),
            "invalid created playlist ID"
        );
        Ok(response.id)
    }

    fn read_items(&mut self, id: &str) -> Result<Vec<Option<String>>> {
        let items: Vec<Value> = self.pages(&playlist_path(id, "/items")?, PLAYLIST_PARAMS, None)?;
        Ok(items.iter().map(playlist_item).collect())
    }

    fn append(&mut self, id: &str, uris: &[String]) -> Result<String> {
        let revision: PlaylistRevision = self.json(
            Method::POST,
            self.url(&playlist_path(id, "/items")?, &[]),
            Some(json!({"uris": uris})),
        )?;
        Ok(revision.snapshot_id)
    }

    fn playlist_revision(&mut self, id: &str) -> Result<String> {
        let revision: PlaylistRevision = self.json(
            Method::GET,
            self.url(&playlist_path(id, "")?, &[("fields", "snapshot_id")]),
            None,
        )?;
        Ok(revision.snapshot_id)
    }

    fn finish(&mut self, id: &str, playlist: &Playlist) -> Result<()> {
        if let Some(cover) = self.covers.get(&playlist.id) {
            let request = self
                .client
                .put(self.url(&playlist_path(id, "/images")?, &[]))
                .header("Content-Type", "image/jpeg")
                .body(cover.clone());
            self.send(request, "PUT playlist cover")?;
        }
        let request = self
            .client
            .put(self.url(&playlist_path(id, "")?, &[]))
            .json(&json!({
                "name": playlist.name,
                "description": playlist.description.as_deref().unwrap_or_default(),
                "public": playlist.public,
                "collaborative": playlist.collaborative,
            }));
        self.send(request, "PUT playlist details")?;
        Ok(())
    }
}

#[derive(Deserialize)]
struct PlaylistRevision {
    snapshot_id: String,
}

#[cfg(test)]
#[path = "spotify_tests.rs"]
mod tests;
