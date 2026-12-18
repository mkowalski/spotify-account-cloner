use anyhow::{Context, Result, ensure};
use clap::Parser;
use serde_json::json;
use spotify_migrate::{
    audit::Audit,
    export::{SourceExport, check_new_path},
    http_trace::HttpTrace,
    journal::Journal,
    migrate::{Snapshot, apply_audited, check_accounts, retry_pending_create},
    oauth::{OAuthCache, authorize_with_cache, http_client},
    spotify::{Account, READ_SCOPES, Spotify, WRITE_SCOPES, valid_user_id},
};
use std::{collections::BTreeMap, io, path::PathBuf, process::ExitCode};

#[derive(Parser)]
#[command(
    version,
    about = "Copy transferable Spotify account data. Defaults to a read-only preview."
)]
struct Options {
    /// Spotify Developer Dashboard app client ID (no client secret required).
    #[arg(long, env = "SPOTIFY_CLIENT_ID")]
    client_id: String,

    /// Port in the registered http://127.0.0.1:<port>/callback redirect URI.
    #[arg(long, default_value_t = 8888, value_parser = clap::value_parser!(u16).range(1..))]
    port: u16,

    /// Write to the destination after confirming both accounts.
    #[arg(long)]
    apply: bool,

    /// Only copy owned playlists, skipping library saves and recorded copies.
    #[arg(long, conflicts_with = "follow_user")]
    playlists_only: bool,

    /// Export the source library to JSON; with --apply, create or reuse the snapshot.
    #[arg(long, value_name = "FILE")]
    export_source: Option<PathBuf>,

    /// Private local directory for the account-pair journal; reuse it on retries.
    #[arg(long, default_value = ".spotify-migrate")]
    state_dir: PathBuf,

    /// Reuse Spotify authorization via private refresh-token files in the state directory.
    #[arg(long)]
    cache_oauth: bool,

    /// Retry one uncertain creation after verifying the staging copy is absent.
    #[arg(long, requires = "apply")]
    retry_pending_create: Option<String>,

    /// Follow this known source-contact Spotify user ID (repeatable).
    #[arg(long, value_parser = parse_user_id)]
    follow_user: Vec<String>,

    /// Directory of user-supplied JPEG covers named <source-playlist-id>.jpg.
    #[arg(long)]
    covers: Option<PathBuf>,
}

fn parse_user_id(id: &str) -> std::result::Result<String, String> {
    if valid_user_id(id) {
        Ok(id.to_owned())
    } else {
        Err("expected a Spotify user ID (letters, digits, dots, underscores or hyphens)".into())
    }
}

fn identify(role: &str, account: &Account) {
    eprintln!(
        "{role}: {:?} (Spotify user ID: {:?}, account ID: {:?})",
        account.display_name.as_deref().unwrap_or(&account.id),
        account.id,
        account.account_id
    );
}

fn select_playlists_only(snapshot: &mut Snapshot) {
    snapshot.library.clear();
}

fn print_preview(snapshot: &Snapshot) {
    let mut counts = BTreeMap::new();
    for uri in &snapshot.library {
        if let Some(kind) = uri.split(':').nth(1) {
            *counts.entry(kind).or_insert(0usize) += 1;
        }
    }
    println!("Source candidates (before checking destination membership):");
    for (kind, count) in counts {
        println!("  {kind}: {count}");
    }
    println!("  owned playlists: {}", snapshot.playlists.len());
    for playlist in &snapshot.playlists {
        println!(
            "    {:?} ({}, {} items, {})",
            playlist.name,
            playlist.id,
            playlist.items.len(),
            if playlist.public { "public" } else { "private" }
        );
    }
    for warning in &snapshot.warnings {
        eprintln!("Notice: {warning}");
    }
}

fn run(options: Options) -> Result<ExitCode> {
    let (mut audit, audit_path) = if options.apply {
        let (audit, path) = Audit::start(&options.state_dir)?;
        eprintln!("Run audit: {}", path.display());
        (audit, Some(path))
    } else {
        (Audit::default(), None)
    };
    let result = (|| {
        let trace = if let Some(path) = audit_path {
            let (trace, path) = HttpTrace::start(&path)?;
            eprintln!("HTTP trace: {}", path.display());
            trace
        } else {
            HttpTrace::default()
        };
        run_with_audit(options, &mut audit, &trace)
    })();
    if let Err(error) = &result {
        // The CLI prints the full error chain; the audit records its safe
        // contextual summary, without OAuth responses or callback URLs.
        if let Err(audit_error) = audit.record("run_failed", json!({"error": error.to_string()})) {
            eprintln!("Could not finalize run audit: {audit_error:#}");
        }
    }
    result
}

fn run_with_audit(options: Options, audit: &mut Audit, trace: &HttpTrace) -> Result<ExitCode> {
    ensure!(
        !options.client_id.trim().is_empty(),
        "provide a Spotify app client ID"
    );
    ensure!(
        !options.playlists_only || !options.apply || options.state_dir.join("state.json").is_file(),
        "existing migration state is required for --playlists-only --apply"
    );
    let saved_export = match &options.export_source {
        Some(path) if options.apply && path.symlink_metadata().is_ok() => {
            Some(SourceExport::read(path)?)
        }
        Some(path) => {
            check_new_path(path)?;
            ensure!(
                options.apply || (options.covers.is_none() && options.follow_user.is_empty()),
                "--covers and --follow-user require --apply when exporting"
            );
            None
        }
        None => None,
    };
    let client = http_client()?;
    let cache = options
        .cache_oauth
        .then(|| OAuthCache::open(&options.state_dir))
        .transpose()?;
    let source_trace = trace.for_account("source");
    let source_session = authorize_with_cache(
        &client,
        &options.client_id,
        options.port,
        "SOURCE",
        READ_SCOPES,
        &source_trace,
        cache.as_ref(),
    )
    .context("authorize source account")?;
    let mut source =
        Spotify::personal(client.clone(), source_session).with_http_trace(source_trace);
    let source_account = source.account()?;
    identify("Source", &source_account);
    let export = if let Some(path) = &options.export_source {
        let snapshot = if let Some(snapshot) = saved_export {
            snapshot.check_source(&source_account)?;
            println!("Using existing source snapshot: {}", path.display());
            snapshot
        } else {
            let snapshot = source.resumable_source_export(&source_account, path)?;
            println!("Source snapshot written to {}", path.display());
            snapshot
        };
        if !options.apply {
            return Ok(ExitCode::SUCCESS);
        }
        audit.record("source_snapshot", json!({"path":path}))?;
        Some(snapshot)
    } else {
        None
    };

    let mut scopes = READ_SCOPES.to_vec();
    if options.apply {
        scopes.extend_from_slice(WRITE_SCOPES);
        if options.covers.is_some() {
            scopes.push("ugc-image-upload");
        }
    }
    let destination_trace = trace.for_account("destination");
    let session = authorize_with_cache(
        &client,
        &options.client_id,
        options.port,
        "DESTINATION",
        &scopes,
        &destination_trace,
        cache.as_ref(),
    )
    .context("authorize destination account")?;
    let mut destination = Spotify::personal(client, session).with_http_trace(destination_trace);
    let destination_account = destination.account()?;
    identify("Destination", &destination_account);
    audit.record(
        "accounts_selected",
        json!({
            "source": source_account.account_id,
            "destination": destination_account.account_id,
        }),
    )?;
    check_accounts(&source_account.account_id, &destination_account.account_id)?;

    let mut snapshot = match export {
        Some(export) => export.migration_snapshot(&options.follow_user)?,
        None => source.snapshot(&source_account, &options.follow_user)?,
    };
    if options.playlists_only {
        select_playlists_only(&mut snapshot);
    }
    if options.apply {
        let playlists: Vec<_> = snapshot.playlists.iter()
            .map(|playlist| json!({"id": playlist.id, "name": playlist.name, "item_count": playlist.items.len()}))
            .collect();
        audit.record("source_inventory", json!({
            "library": snapshot.library, "owned_playlists": playlists, "notices": snapshot.warnings
        }))?;
    }
    if let Some(covers) = options.covers {
        destination.load_covers(&covers, &snapshot.playlists)?;
    }
    print_preview(&snapshot);
    if !options.apply {
        println!("Preview complete. No Spotify data was changed.");
        return Ok(ExitCode::SUCCESS);
    }

    eprintln!("Review the account IDs above. Type 'yes' to write to the DESTINATION:");
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    if answer.trim() != "yes" {
        audit.record("run_cancelled", json!({}))?;
        println!("Cancelled. No Spotify data was changed.");
        return Ok(ExitCode::SUCCESS);
    }
    let mut journal = if options.playlists_only {
        Journal::open_existing(
            &options.state_dir,
            &source_account.account_id,
            &destination_account.account_id,
        )?
    } else {
        Journal::open(
            &options.state_dir,
            &source_account.account_id,
            &destination_account.account_id,
        )?
    };
    if let Some(id) = options.retry_pending_create {
        ensure!(
            snapshot.playlists.iter().any(|playlist| playlist.id == id),
            "source playlist {id:?} is not among the owned playlists available to copy"
        );
        audit.record(
            "playlist_creation_retry_requested",
            json!({"source_id": id}),
        )?;
        retry_pending_create(&id, &mut destination, &mut journal)?;
    }
    let report = apply_audited(&snapshot, &mut destination, &mut journal, audit)?;
    let warnings = report.warnings.len() + snapshot.warnings.len();
    audit.record(
        "run_completed",
        json!({
            "saved": report.saved, "copied": report.copied, "notice_count": warnings
        }),
    )?;
    println!(
        "Saved {} library items or follows and copied {} owned playlists. Notices: {warnings}.",
        report.saved, report.copied
    );
    Ok(if warnings == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(3)
    })
}

fn main() -> ExitCode {
    match run(Options::parse()) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("Error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spotify_migrate::migrate::Playlist;

    #[test]
    fn playlists_only_removes_library_saves_but_keeps_owned_playlists() {
        let mut snapshot = Snapshot {
            library: vec!["spotify:album:one".into(), "spotify:playlist:two".into()],
            playlists: vec![Playlist {
                id: "owned".into(),
                name: "Owned".into(),
                description: None,
                public: false,
                collaborative: false,
                items: vec!["spotify:track:one".into()],
            }],
            warnings: vec![],
        };
        select_playlists_only(&mut snapshot);
        assert!(snapshot.library.is_empty());
        assert_eq!(snapshot.playlists.len(), 1);
        assert_eq!(snapshot.playlists[0].id, "owned");
        assert_eq!(snapshot.playlists[0].items, ["spotify:track:one"]);
    }
}
