use crate::{
    audit::Audit,
    journal::{CopyState, Journal},
};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, FixedOffset};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::HashSet;

#[derive(Debug)]
pub struct Entry {
    uri: String,
    added_at: Option<DateTime<FixedOffset>>,
}

impl Entry {
    pub fn new(uri: impl Into<String>, added_at: Option<&str>) -> Result<Self> {
        Ok(Self {
            uri: uri.into(),
            added_at: added_at
                .map(DateTime::parse_from_rfc3339)
                .transpose()
                .context("invalid Spotify saved-item timestamp")?,
        })
    }
}

pub fn library_order(mut items: Vec<Entry>) -> Vec<String> {
    // Stable sort preserves the caller's fallback order for missing dates and ties.
    items.sort_by_key(|item| item.added_at);
    let mut seen = HashSet::new();
    items
        .into_iter()
        .map(|item| item.uri)
        .filter(|uri| seen.insert(uri.clone()))
        .collect()
}

#[derive(Debug)]
pub struct Playlist {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub public: bool,
    pub collaborative: bool,
    pub items: Vec<String>,
}

#[derive(Default)]
pub struct Snapshot {
    pub library: Vec<String>,
    pub playlists: Vec<Playlist>,
    pub warnings: Vec<String>,
}

#[derive(Default)]
pub struct Report {
    pub saved: usize,
    pub copied: usize,
    pub warnings: Vec<String>,
}

/// An error context used only when the server definitively did not create a playlist.
#[derive(Debug)]
pub struct CreateRejected;

impl std::fmt::Display for CreateRejected {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Spotify rejected playlist creation")
    }
}

pub trait Destination {
    fn contains(&mut self, uris: &[String]) -> Result<Vec<bool>>;
    /// Returns false when Spotify definitively rejects this particular URI.
    fn save(&mut self, uri: &str) -> Result<bool>;
    fn find_staging(&mut self, marker: &str) -> Result<Option<String>>;
    fn staging_is_listed(&mut self, id: &str) -> Result<bool>;
    fn create_staging(&mut self, marker: &str) -> Result<String>;
    fn read_items(&mut self, id: &str) -> Result<Vec<Option<String>>>;
    fn append(&mut self, id: &str, uris: &[String]) -> Result<String>;
    fn playlist_revision(&mut self, id: &str) -> Result<String>;
    fn finish(&mut self, id: &str, playlist: &Playlist) -> Result<()>;
}

pub fn check_accounts(source: &str, destination: &str) -> Result<()> {
    ensure!(
        !source.is_empty() && !destination.is_empty(),
        "Spotify account identity missing"
    );
    ensure!(
        source != destination,
        "source and destination are the same Spotify account"
    );
    Ok(())
}

/// Recheck an uncertain creation before allowing an explicitly requested retry.
pub fn retry_pending_create(
    source_id: &str,
    api: &mut impl Destination,
    journal: &mut Journal,
) -> Result<()> {
    let Some(CopyState::Creating { marker }) = journal.get(source_id) else {
        anyhow::bail!("source playlist {source_id} has no pending creation in this journal");
    };
    if let Some(id) = api.find_staging(&marker)? {
        journal.record(source_id, CopyState::Staging { id })
    } else {
        journal.forget_creating(source_id)
    }
}

pub fn apply(
    snapshot: &Snapshot,
    api: &mut impl Destination,
    journal: &mut Journal,
) -> Result<Report> {
    apply_audited(snapshot, api, journal, &mut Audit::default())
}

pub fn apply_audited(
    snapshot: &Snapshot,
    api: &mut impl Destination,
    journal: &mut Journal,
    audit: &mut Audit,
) -> Result<Report> {
    let mut report = Report::default();
    for batch in snapshot.library.chunks(40) {
        let present = match api.contains(batch) {
            Ok(present) if present.len() == batch.len() => present,
            response => {
                let error = response.err().unwrap_or_else(|| {
                    anyhow::anyhow!("Spotify returned an incomplete membership check")
                });
                audit.record(
                    "library_check_failed",
                    json!({"uris": batch, "error": error.to_string()}),
                )?;
                return Err(error).context("check destination library");
            }
        };
        for (uri, present) in batch.iter().zip(present) {
            let status = if present {
                "already_present"
            } else {
                // One request per URI avoids relying on ordering inside a bulk save.
                audit.record("library_save_started", json!({"uri": uri}))?;
                match api.save(uri) {
                    Ok(true) => {
                        report.saved += 1;
                        "added"
                    }
                    Ok(false) => {
                        let issue = format!("destination rejected {uri}");
                        eprintln!("Skipped: {issue}");
                        report.warnings.push(issue);
                        "rejected"
                    }
                    Err(error) => {
                        audit.record("library_item", json!({"uri": uri, "status": "unconfirmed", "error": error.to_string()}))?;
                        return Err(error).with_context(|| format!("save {uri}"));
                    }
                }
            };
            audit.record("library_item", json!({"uri": uri, "status": status}))?;
        }
    }

    for playlist in &snapshot.playlists {
        let result = copy_playlist(playlist, api, journal, &mut report.warnings, audit)
            .with_context(|| format!("copy source playlist {:?} ({})", playlist.name, playlist.id));
        match result {
            Ok(true) => report.copied += 1,
            Ok(false) => {}
            Err(error) => {
                audit.record(
                    "playlist_failed",
                    json!({"source_id": playlist.id, "error": format!("{error:#}")}),
                )?;
                return Err(error);
            }
        }
    }
    Ok(report)
}

fn copy_playlist(
    playlist: &Playlist,
    api: &mut impl Destination,
    journal: &mut Journal,
    warnings: &mut Vec<String>,
    audit: &mut Audit,
) -> Result<bool> {
    let source_digest = item_digest(&playlist.items);
    let (id, checkpoint) = match journal.get(&playlist.id) {
        Some(CopyState::Complete { id }) => {
            audit.record(
                "playlist_already_complete",
                json!({"source_id": playlist.id, "destination_id": id}),
            )?;
            return Ok(false);
        }
        Some(CopyState::Staging { id }) => {
            require_listed(api, &id)?;
            (id, None)
        }
        Some(CopyState::Acknowledged {
            id,
            source_digest: saved_digest,
            count,
            revision,
        }) => {
            require_listed(api, &id)?;
            (
                id,
                (saved_digest == source_digest).then_some((count, revision)),
            )
        }
        Some(CopyState::Verified {
            id,
            source_items,
            observed_items,
        }) => {
            require_listed(api, &id)?;
            ensure!(
                source_items == playlist.items && api.read_items(&id)? == observed_items,
                "items changed since verifying destination copy {id}"
            );
            return finish_copy(playlist, api, journal, id, &observed_items, warnings, audit);
        }
        phase => {
            let id = if let Some(CopyState::Creating { marker }) = phase {
                let id = api.find_staging(&marker)?.with_context(|| {
                    format!("prior create outcome unknown; no private staging playlist named {marker:?} was found; see --retry-pending-create in README")
                })?;
                audit.record(
                    "playlist_staging_recovered",
                    json!({"source_id": playlist.id, "destination_id": id, "marker": marker}),
                )?;
                id
            } else {
                let marker = format!("Migration staging {}", crate::oauth::random_string::<18>()?);
                audit.record(
                    "playlist_create_started",
                    json!({"source_id": playlist.id, "marker": marker}),
                )?;
                journal.record(
                    &playlist.id,
                    CopyState::Creating {
                        marker: marker.clone(),
                    },
                )?;
                match api.create_staging(&marker) {
                    Ok(id) => {
                        audit.record("playlist_created", json!({"source_id": playlist.id, "destination_id": id, "marker": marker}))?;
                        id
                    }
                    Err(error) if error.downcast_ref::<CreateRejected>().is_some() => {
                        journal.forget_creating(&playlist.id)?;
                        audit.record(
                            "playlist_create_rejected",
                            json!({"source_id": playlist.id, "error": error.to_string()}),
                        )?;
                        return Err(error);
                    }
                    Err(error) => return Err(error).context(format!("staging name: {marker:?}")),
                }
            };
            journal.record(&playlist.id, CopyState::Staging { id: id.clone() })?;
            (id, None)
        }
    };
    let existing = api.read_items(&id)?;
    if !is_prefix(&existing, &playlist.items) {
        let matches_checkpoint = match checkpoint {
            Some((count, revision)) if count == existing.len() && count <= playlist.items.len() => {
                !revision.is_empty() && api.playlist_revision(&id)? == revision
            }
            _ => false,
        };
        ensure!(
            matches_checkpoint,
            "destination copy {id} is not an exact prefix of the source and has no matching checkpoint; no items were overwritten"
        );
    }
    audit.record(
        "playlist_prefix_verified",
        json!({"source_id": playlist.id, "destination_id": id, "count": existing.len()}),
    )?;
    let mut last_revision = None;
    let mut count = existing.len();
    for batch in playlist.items[existing.len()..].chunks(100) {
        audit.record(
            "playlist_append_started",
            json!({
                "source_id": playlist.id, "destination_id": id, "offset": count, "uris": batch
            }),
        )?;
        let revision = api.append(&id, batch)?;
        count += batch.len();
        journal.record(
            &playlist.id,
            CopyState::Acknowledged {
                id: id.clone(),
                source_digest: source_digest.clone(),
                count,
                revision: revision.clone(),
            },
        )?;
        audit.record("playlist_append_acknowledged", json!({
            "source_id": playlist.id, "destination_id": id, "offset": count - batch.len(), "count": batch.len(), "revision": revision
        }))?;
        last_revision = Some(revision);
    }
    let observed = if let Some(revision) = last_revision {
        let written = api.read_items(&id)?;
        ensure!(
            written.len() == playlist.items.len() && written.starts_with(&existing),
            "could not verify items in destination copy {id}; rerun with the same journal"
        );
        if !is_prefix(&written, &playlist.items) {
            // Only trust differing item identities if Spotify still reports the
            // revision returned by our acknowledged append.
            ensure!(
                !revision.is_empty() && api.playlist_revision(&id)? == revision,
                "destination copy {id} changed after the last acknowledged append"
            );
        }
        written
    } else {
        existing
    };
    if !is_prefix(&observed, &playlist.items) {
        journal.record(
            &playlist.id,
            CopyState::Verified {
                id: id.clone(),
                source_items: playlist.items.clone(),
                observed_items: observed.clone(),
            },
        )?;
    }
    finish_copy(playlist, api, journal, id, &observed, warnings, audit)
}

fn item_digest(items: &[String]) -> String {
    let mut digest = Sha256::new();
    for item in items {
        digest.update((item.len() as u64).to_le_bytes());
        digest.update(item.as_bytes());
    }
    format!("{:x}", digest.finalize())
}

fn require_listed(api: &mut impl Destination, id: &str) -> Result<()> {
    ensure!(
        api.staging_is_listed(id)?,
        "destination copy {id} is no longer listed; restore it in Spotify before retrying"
    );
    Ok(())
}

fn finish_copy(
    playlist: &Playlist,
    api: &mut impl Destination,
    journal: &mut Journal,
    id: String,
    observed: &[Option<String>],
    warnings: &mut Vec<String>,
    audit: &mut Audit,
) -> Result<bool> {
    let differing = observed
        .iter()
        .zip(&playlist.items)
        .filter(|(actual, expected)| actual.as_ref() != Some(expected))
        .count();
    if differing != 0 {
        let notice = format!(
            "playlist {:?}: Spotify returned a different or unavailable item at {differing} position(s) in the destination",
            playlist.name
        );
        eprintln!("Notice: {notice}");
        warnings.push(notice);
    }
    audit.record(
        "playlist_finalize_started",
        json!({"source_id": playlist.id, "destination_id": id, "different_item_count": differing}),
    )?;
    api.finish(&id, playlist)?;
    journal.record(&playlist.id, CopyState::Complete { id: id.clone() })?;
    audit.record(
        "playlist_complete",
        json!({"source_id": playlist.id, "destination_id": id, "different_item_count": differing}),
    )?;
    Ok(true)
}

fn is_prefix(actual: &[Option<String>], expected: &[String]) -> bool {
    actual.len() <= expected.len()
        && actual
            .iter()
            .zip(expected)
            .all(|(actual, expected)| actual.as_ref() == Some(expected))
}
