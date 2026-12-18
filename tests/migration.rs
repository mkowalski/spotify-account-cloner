use anyhow::{Result, bail};
use serde_json::{Value, json};
use spotify_migrate::{
    audit::Audit,
    journal::Journal,
    migrate::{
        CreateRejected, Destination, Entry, Playlist, Snapshot, apply, apply_audited,
        check_accounts, library_order, retry_pending_create,
    },
};
use std::collections::{HashMap, HashSet};

#[derive(Default)]
struct Fake {
    saved: HashSet<String>,
    saves: Vec<String>,
    copies: HashMap<String, Vec<String>>,
    creates: usize,
    marker: Option<String>,
    finalized: bool,
    lost_create_reply: bool,
    lost_append_reply: bool,
    rejected_create: bool,
    drop_append: bool,
    relinked_item: Option<Option<String>>,
    relink_position: Option<usize>,
    revision_changed: bool,
    reject_second_batch: bool,
    reject_finish: bool,
    staging_removed: bool,
    rejected_save: Option<String>,
}

impl Destination for Fake {
    fn contains(&mut self, uris: &[String]) -> Result<Vec<bool>> {
        Ok(uris.iter().map(|uri| self.saved.contains(uri)).collect())
    }

    fn save(&mut self, uri: &str) -> Result<bool> {
        if self.rejected_save.as_deref() == Some(uri) {
            return Ok(false);
        }
        self.saved.insert(uri.into());
        self.saves.push(uri.into());
        Ok(true)
    }

    fn find_staging(&mut self, marker: &str) -> Result<Option<String>> {
        Ok((self.marker.as_deref() == Some(marker)).then(|| "copy".into()))
    }

    fn staging_is_listed(&mut self, id: &str) -> Result<bool> {
        Ok(!self.staging_removed && self.copies.contains_key(id))
    }

    fn create_staging(&mut self, marker: &str) -> Result<String> {
        if self.rejected_create {
            return Err(anyhow::anyhow!("quota exceeded").context(CreateRejected));
        }
        assert!(self.marker.is_none(), "duplicate playlist creation");
        self.creates += 1;
        self.marker = Some(marker.into());
        self.copies.insert("copy".into(), Vec::new());
        if self.lost_create_reply {
            bail!("lost create response");
        }
        Ok("copy".into())
    }

    fn read_items(&mut self, id: &str) -> Result<Vec<Option<String>>> {
        let mut items: Vec<_> = self.copies[id].iter().cloned().map(Some).collect();
        let position = self
            .relink_position
            .unwrap_or_else(|| items.len().saturating_sub(1));
        if let (Some(item), Some(observed)) = (&self.relinked_item, items.get_mut(position)) {
            *observed = item.clone();
        }
        Ok(items)
    }

    fn append(&mut self, id: &str, uris: &[String]) -> Result<String> {
        assert!(uris.len() <= 100);
        if self.reject_second_batch && !self.copies[id].is_empty() {
            bail!("quota exceeded after the first batch");
        }
        if !self.drop_append {
            self.copies.get_mut(id).unwrap().extend_from_slice(uris);
        }
        if self.lost_append_reply {
            bail!("lost append response");
        }
        Ok(self.copies[id].len().to_string())
    }

    fn playlist_revision(&mut self, id: &str) -> Result<String> {
        Ok(if self.revision_changed {
            "edited".into()
        } else {
            self.copies[id].len().to_string()
        })
    }

    fn finish(&mut self, id: &str, playlist: &Playlist) -> Result<()> {
        if self.reject_finish {
            bail!("Spotify rejected metadata update");
        }
        assert_eq!(id, "copy");
        assert_eq!(playlist.name, "Road trip");
        assert!(playlist.public);
        self.finalized = true;
        self.marker = None;
        Ok(())
    }
}

fn playlist(items: Vec<String>) -> Snapshot {
    Snapshot {
        playlists: vec![Playlist {
            id: "original".into(),
            name: "Road trip".into(),
            description: Some("A trip".into()),
            public: true,
            collaborative: false,
            items,
        }],
        ..Snapshot::default()
    }
}

fn reopen(dir: &tempfile::TempDir) -> Journal {
    Journal::open(dir.path(), "source", "destination").unwrap()
}

fn audit_events(path: &std::path::Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn audit_records_existing_added_and_rejected_items_for_this_run() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = reopen(&dir);
    let (mut audit, path) = Audit::start(dir.path()).unwrap();
    let mut api = Fake {
        saved: HashSet::from(["spotify:track:Existing".into()]),
        rejected_save: Some("spotify:episode:Unavailable".into()),
        ..Fake::default()
    };
    let snapshot = Snapshot {
        library: vec![
            "spotify:track:Existing".into(),
            "spotify:artist:New".into(),
            "spotify:episode:Unavailable".into(),
        ],
        ..Snapshot::default()
    };
    apply_audited(&snapshot, &mut api, &mut journal, &mut audit).unwrap();
    let events = audit_events(&path);
    let outcomes: Vec<_> = events
        .iter()
        .filter(|event| event["event"] == "library_item")
        .map(|event| event["details"].clone())
        .collect();
    assert_eq!(
        outcomes,
        [
            json!({"uri":"spotify:track:Existing","status":"already_present"}),
            json!({"uri":"spotify:artist:New","status":"added"}),
            json!({"uri":"spotify:episode:Unavailable","status":"rejected"}),
        ]
    );
    let (mut second, second_path) = Audit::start(dir.path()).unwrap();
    assert_ne!(path, second_path);
    apply_audited(&snapshot, &mut api, &mut journal, &mut second).unwrap();
    assert!(
        audit_events(&second_path)
            .iter()
            .any(|event| event["details"]
                == json!({"uri":"spotify:artist:New","status":"already_present"}))
    );
    assert_eq!(audit_events(&path), events);
}

#[test]
fn audit_keeps_an_unacknowledged_append_distinct_from_a_completed_copy() {
    let dir = tempfile::tempdir().unwrap();
    let mut api = Fake {
        lost_append_reply: true,
        ..Fake::default()
    };
    let snapshot = playlist(vec!["spotify:track:A".into()]);
    let (mut audit, path) = Audit::start(dir.path()).unwrap();
    assert!(apply_audited(&snapshot, &mut api, &mut reopen(&dir), &mut audit).is_err());
    let events = audit_events(&path);
    assert!(
        events
            .iter()
            .any(|event| event["event"] == "playlist_append_started"
                && event["details"]["uris"] == json!(["spotify:track:A"]))
    );
    assert!(
        events
            .iter()
            .any(|event| event["event"] == "playlist_failed")
    );
    assert!(
        !events
            .iter()
            .any(|event| event["event"] == "playlist_append_acknowledged"
                || event["event"] == "playlist_complete")
    );
    api.lost_append_reply = false;
    let (mut retry, retry_path) = Audit::start(dir.path()).unwrap();
    apply_audited(&snapshot, &mut api, &mut reopen(&dir), &mut retry).unwrap();
    let retried = audit_events(&retry_path);
    assert!(
        retried
            .iter()
            .any(|event| event["event"] == "playlist_complete"
                && event["details"]["destination_id"] == "copy")
    );
    assert!(
        !retried
            .iter()
            .any(|event| event["event"] == "playlist_append_started")
    );
}

#[test]
fn library_order_uses_instants() {
    let values = vec![
        Entry::new("last", Some("2024-01-01T01:30:00+01:00")).unwrap(),
        Entry::new("first", Some("2024-01-01T00:00:00Z")).unwrap(),
        Entry::new("middle", Some("2024-01-01T00:00:00.250Z")).unwrap(),
        Entry::new("middle", Some("2024-01-02T00:00:00Z")).unwrap(),
    ];
    assert_eq!(library_order(values), ["first", "middle", "last"]);
}

#[test]
fn rejects_same_account() {
    assert!(check_accounts("same", "same").is_err());
    assert!(check_accounts("source", "destination").is_ok());
}

#[test]
fn previously_copied_playlists_are_skipped_when_new_ones_are_added() {
    let dir = tempfile::tempdir().unwrap();
    let mut api = Fake::default();
    let old = playlist(vec!["spotify:track:old".into()]);
    assert_eq!(apply(&old, &mut api, &mut reopen(&dir)).unwrap().copied, 1);

    let mut both = playlist(vec!["spotify:track:old".into()]);
    let mut new = playlist(vec!["spotify:track:new".into()])
        .playlists
        .remove(0);
    new.id = "new".into();
    both.playlists.push(new);
    assert_eq!(apply(&both, &mut api, &mut reopen(&dir)).unwrap().copied, 1);
    assert_eq!(api.creates, 2);
    assert_eq!(apply(&both, &mut api, &mut reopen(&dir)).unwrap().copied, 0);
    assert_eq!(api.creates, 2);
}

#[test]
fn existing_journal_is_required_for_playlist_only_resume() {
    let dir = tempfile::tempdir().unwrap();
    let error = Journal::open_existing(dir.path(), "source", "destination")
        .err()
        .expect("a missing journal must not be created");
    assert!(format!("{error:#}").contains("existing migration state"));
    assert!(!dir.path().join("state.json").exists());

    drop(reopen(&dir));
    assert!(Journal::open_existing(dir.path(), "source", "destination").is_ok());
}

#[test]
fn existing_likes_are_not_saved_again() {
    let dir = tempfile::tempdir().unwrap();
    let mut api = Fake::default();
    api.saved.insert("existing".into());
    let snapshot = Snapshot {
        library: vec!["old".into(), "existing".into(), "new".into()],
        ..Snapshot::default()
    };
    let mut journal = reopen(&dir);
    assert_eq!(apply(&snapshot, &mut api, &mut journal).unwrap().saved, 2);
    assert_eq!(apply(&snapshot, &mut api, &mut journal).unwrap().saved, 0);
    assert_eq!(api.saves, ["old", "new"]);
}

#[test]
fn resumes_exact_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let uris: Vec<String> = (0..201)
        .map(|n| format!("spotify:track:{}", n % 3))
        .collect();
    let snapshot = playlist(uris.clone());
    let mut api = Fake {
        lost_append_reply: true,
        ..Fake::default()
    };
    assert!(apply(&snapshot, &mut api, &mut reopen(&dir)).is_err());
    assert_eq!(api.copies["copy"].len(), 100);
    api.lost_append_reply = false;
    assert_eq!(
        apply(&snapshot, &mut api, &mut reopen(&dir))
            .unwrap()
            .copied,
        1
    );
    assert_eq!(api.copies["copy"], uris);
    assert!(api.finalized);
    assert_eq!(
        apply(&snapshot, &mut api, &mut reopen(&dir))
            .unwrap()
            .copied,
        0
    );
}

#[test]
fn ambiguous_create_is_recovered() {
    let dir = tempfile::tempdir().unwrap();
    let snapshot = playlist(vec![]);
    let mut api = Fake {
        lost_create_reply: true,
        ..Fake::default()
    };
    assert!(apply(&snapshot, &mut api, &mut reopen(&dir)).is_err());
    assert_eq!(
        apply(&snapshot, &mut api, &mut reopen(&dir))
            .unwrap()
            .copied,
        1
    );
    assert!(api.finalized);
}

#[test]
fn definitively_rejected_create_can_be_retried() {
    let dir = tempfile::tempdir().unwrap();
    let snapshot = playlist(vec![]);
    let mut api = Fake {
        rejected_create: true,
        ..Fake::default()
    };
    assert!(apply(&snapshot, &mut api, &mut reopen(&dir)).is_err());
    api.rejected_create = false;
    assert_eq!(
        apply(&snapshot, &mut api, &mut reopen(&dir))
            .unwrap()
            .copied,
        1
    );
}

#[test]
fn verifies_writes_before_publishing_copy() {
    let dir = tempfile::tempdir().unwrap();
    let snapshot = playlist(vec!["spotify:track:A".into()]);
    let mut api = Fake {
        drop_append: true,
        ..Fake::default()
    };
    assert!(apply(&snapshot, &mut api, &mut reopen(&dir)).is_err());
    assert!(!api.finalized);
    api.drop_append = false;
    assert!(apply(&snapshot, &mut api, &mut reopen(&dir)).is_ok());
    assert!(api.finalized);
}

#[test]
fn relinked_and_unavailable_items_complete_with_a_notice() {
    for destination_item in [Some("spotify:track:B2".into()), None] {
        let dir = tempfile::tempdir().unwrap();
        let snapshot = playlist(vec!["spotify:track:A".into(), "spotify:track:B".into()]);
        let mut api = Fake {
            relinked_item: Some(destination_item),
            ..Fake::default()
        };
        let report = apply(&snapshot, &mut api, &mut reopen(&dir)).unwrap();
        assert_eq!(report.copied, 1);
        assert_eq!(report.warnings.len(), 1);
        assert!(api.finalized);
        assert_eq!(
            apply(&snapshot, &mut api, &mut reopen(&dir))
                .unwrap()
                .copied,
            0
        );
    }
}

#[test]
fn relinked_copy_resumes_after_metadata_update_fails() {
    let dir = tempfile::tempdir().unwrap();
    let snapshot = playlist(vec!["spotify:track:A".into(), "spotify:track:B".into()]);
    let mut api = Fake {
        relinked_item: Some(Some("spotify:track:B2".into())),
        reject_finish: true,
        ..Fake::default()
    };
    let error = apply(&snapshot, &mut api, &mut reopen(&dir))
        .err()
        .expect("metadata should fail");
    assert!(format!("{error:#}").contains("rejected metadata update"));
    api.reject_finish = false;
    assert_eq!(
        apply(&snapshot, &mut api, &mut reopen(&dir))
            .unwrap()
            .copied,
        1
    );
    assert_eq!(api.copies["copy"], snapshot.playlists[0].items);
}

#[test]
fn changed_revision_cannot_be_explained_as_relinking() {
    let dir = tempfile::tempdir().unwrap();
    let snapshot = playlist(vec!["spotify:track:A".into(), "spotify:track:B".into()]);
    let mut api = Fake {
        relinked_item: Some(Some("spotify:track:C".into())),
        revision_changed: true,
        ..Fake::default()
    };
    let error = apply(&snapshot, &mut api, &mut reopen(&dir))
        .err()
        .expect("playlist changed");
    assert!(format!("{error:#}").contains("changed after the last acknowledged append"));
    assert!(!api.finalized);
}

#[test]
fn resumes_a_confirmed_relinked_batch_after_quota_interruption() {
    let dir = tempfile::tempdir().unwrap();
    let uri = "spotify:track:A".to_owned();
    let snapshot = playlist(vec![uri; 101]);
    let mut api = Fake {
        relinked_item: Some(None),
        relink_position: Some(99),
        reject_second_batch: true,
        ..Fake::default()
    };
    assert!(apply(&snapshot, &mut api, &mut reopen(&dir)).is_err());
    assert_eq!(api.copies["copy"].len(), 100);
    api.reject_second_batch = false;
    let report = apply(&snapshot, &mut api, &mut reopen(&dir)).unwrap();
    assert_eq!(api.copies["copy"].len(), 101);
    assert_eq!(report.copied, 1);
    assert_eq!(report.warnings.len(), 1);
}

#[test]
fn refuses_to_overwrite_an_edited_staging_playlist() {
    let dir = tempfile::tempdir().unwrap();
    let snapshot = playlist(vec!["original track".into()]);
    let mut api = Fake {
        lost_create_reply: true,
        ..Fake::default()
    };
    assert!(apply(&snapshot, &mut api, &mut reopen(&dir)).is_err());
    api.copies
        .get_mut("copy")
        .unwrap()
        .push("destination edit".into());
    assert!(apply(&snapshot, &mut api, &mut reopen(&dir)).is_err());
    assert_eq!(api.copies["copy"], ["destination edit"]);
}

#[test]
fn uncertain_create_without_marker_does_not_create_again() {
    let dir = tempfile::tempdir().unwrap();
    let snapshot = playlist(vec![]);
    let mut api = Fake {
        lost_create_reply: true,
        ..Fake::default()
    };
    assert!(apply(&snapshot, &mut api, &mut reopen(&dir)).is_err());
    api.marker = None;
    api.lost_create_reply = false;
    assert!(apply(&snapshot, &mut api, &mut reopen(&dir)).is_err());
    assert!(!api.finalized);
    assert!(api.marker.is_none());
}

#[test]
fn does_not_write_to_a_removed_staging_playlist() {
    let dir = tempfile::tempdir().unwrap();
    let snapshot = playlist(vec!["spotify:track:A".into()]);
    let mut api = Fake {
        lost_append_reply: true,
        ..Fake::default()
    };
    assert!(apply(&snapshot, &mut api, &mut reopen(&dir)).is_err());
    api.lost_append_reply = false;
    api.staging_removed = true;
    let error = apply(&snapshot, &mut api, &mut reopen(&dir))
        .err()
        .expect("playlist was removed");
    assert!(format!("{error:#}").contains("no longer listed"));
    assert!(!api.finalized);
}

#[test]
fn explicit_pending_retry_keeps_a_found_copy() {
    let dir = tempfile::tempdir().unwrap();
    let snapshot = playlist(vec![]);
    let mut api = Fake {
        lost_create_reply: true,
        ..Fake::default()
    };
    assert!(apply(&snapshot, &mut api, &mut reopen(&dir)).is_err());
    let mut journal = reopen(&dir);
    retry_pending_create("original", &mut api, &mut journal).unwrap();
    assert_eq!(apply(&snapshot, &mut api, &mut journal).unwrap().copied, 1);
}

#[test]
fn explicit_pending_retry_allows_creation_when_marker_is_absent() {
    let dir = tempfile::tempdir().unwrap();
    let snapshot = playlist(vec![]);
    let mut api = Fake {
        lost_create_reply: true,
        ..Fake::default()
    };
    assert!(apply(&snapshot, &mut api, &mut reopen(&dir)).is_err());
    api.marker = None;
    api.lost_create_reply = false;
    let mut journal = reopen(&dir);
    retry_pending_create("original", &mut api, &mut journal).unwrap();
    assert_eq!(apply(&snapshot, &mut api, &mut journal).unwrap().copied, 1);
    assert!(api.finalized);
}

#[test]
fn journal_locks_and_binds_account_pair() {
    let dir = tempfile::tempdir().unwrap();
    let journal = reopen(&dir);
    assert!(Journal::open(dir.path(), "source", "destination").is_err());
    drop(journal);
    assert!(Journal::open(dir.path(), "destination", "source").is_err());
    assert!(Journal::open(dir.path(), "source", "destination").is_ok());
}

#[cfg(unix)]
#[test]
fn new_journal_permissions_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("new");
    let _journal = Journal::open(&state, "source", "destination").unwrap();
    assert_eq!(
        std::fs::metadata(&state).unwrap().permissions().mode() & 0o077,
        0
    );
    for filename in ["lock", "state.json"] {
        assert_eq!(
            std::fs::metadata(state.join(filename))
                .unwrap()
                .permissions()
                .mode()
                & 0o077,
            0,
            "{filename}"
        );
    }
}
