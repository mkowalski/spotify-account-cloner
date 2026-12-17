use anyhow::{Result, ensure};
use clap::Parser;
use spotify_migrate::{
    journal::Journal,
    migrate::{Snapshot, apply, check_accounts, retry_pending_create},
    oauth::{authorize, http_client},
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

    /// Private local directory for the account-pair journal; reuse it on retries.
    #[arg(long, default_value = ".spotify-migrate")]
    state_dir: PathBuf,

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
    ensure!(
        !options.client_id.trim().is_empty(),
        "provide a Spotify app client ID"
    );
    let client = http_client()?;
    let source_session = authorize(
        &client,
        &options.client_id,
        options.port,
        "SOURCE",
        READ_SCOPES,
    )?;
    let mut source = Spotify::personal(client.clone(), source_session);
    let source_account = source.account()?;
    identify("Source", &source_account);

    let mut scopes = READ_SCOPES.to_vec();
    if options.apply {
        scopes.extend_from_slice(WRITE_SCOPES);
        if options.covers.is_some() {
            scopes.push("ugc-image-upload");
        }
    }
    let session = authorize(
        &client,
        &options.client_id,
        options.port,
        "DESTINATION",
        &scopes,
    )?;
    let mut destination = Spotify::personal(client, session);
    let destination_account = destination.account()?;
    identify("Destination", &destination_account);
    check_accounts(&source_account.account_id, &destination_account.account_id)?;

    let snapshot = source.snapshot(&source_account, &options.follow_user)?;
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
        println!("Cancelled. No Spotify data was changed.");
        return Ok(ExitCode::SUCCESS);
    }
    let mut journal = Journal::open(
        &options.state_dir,
        &source_account.account_id,
        &destination_account.account_id,
    )?;
    if let Some(id) = options.retry_pending_create {
        ensure!(
            snapshot.playlists.iter().any(|playlist| playlist.id == id),
            "source playlist {id:?} is not among the owned playlists available to copy"
        );
        retry_pending_create(&id, &mut destination, &mut journal)?;
    }
    let report = apply(&snapshot, &mut destination, &mut journal)?;
    let warnings = report.warnings.len() + snapshot.warnings.len();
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
