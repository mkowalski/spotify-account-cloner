# Spotify Account Cloner

A Rust CLI that copies playlists and library data between two Spotify accounts. It previews by default, only writes after confirmation, and leaves the source untouched. It never asks for Spotify passwords: each account signs in directly on Spotify's site.

## How it works

```mermaid
flowchart TD
    A["Sign in to the source account in your browser"] --> B["Sign in to the destination account in your browser"]
    B --> C["CLI verifies the accounts are different"]
    C --> D["CLI reads the source library and playlists"]
    D --> E["Review the source inventory"]
    E --> F{"Running with --apply?"}
    F -->|No| G["Exit without changing either account"]
    F -->|Yes| H{"Confirm the account pair"}
    H -->|Decline| G
    H -->|Confirm| I["Save missing library items and follows"]
    I --> J["Copy owned playlists and record progress locally"]
```

The preview lists source candidates. It does not calculate what the destination already has. Apply checks for existing saves before adding anything and uses the local journal to recognize playlist copies from an earlier run.

## Setup

1. Install Rust 1.89 or newer. Create a Web API app in the [Spotify Developer Dashboard](https://developer.spotify.com/dashboard). In its settings, register the exact redirect URI **`http://127.0.0.1:8888/callback`**. If that port is busy, choose a different port in both the Dashboard and `--port`.
2. For a [Personal-tier app](https://developer.spotify.com/personal/documentation/web-api/concepts/access-tiers), the app owner needs Spotify Premium. Add both accounts in **User Management** if neither owns the app (otherwise add the non-owner). The Client ID is public; no Client Secret is needed.
3. Run the CLI on the same machine as the browser. Open each printed authorization URL in a separate browser profile or private session signed into the indicated account. Review the account IDs displayed before confirming.

```sh
git clone https://github.com/mkowalski/spotify-account-cloner.git
cd spotify-account-cloner
export SPOTIFY_CLIENT_ID='your-dashboard-client-id'
cargo run --locked --                 # read-only inventory
cargo run --locked -- --apply         # confirm, then copy
```

Check the displayed source and destination IDs before typing `yes` on apply runs. By default, OAuth tokens stay in memory and each run starts with a new sign-in.

On Unix, add `--cache-oauth` to skip signing in again on later runs:

```sh
cargo run --locked -- --apply --cache-oauth
```

Use the same `--state-dir`, Spotify client ID, and flag on subsequent runs. The first run still opens the browser for each account. The cache keeps source and destination credentials separate, and the destination has separate entries for preview, apply, and apply with cover uploads. Spotify can revoke refresh tokens; if it rejects one as invalid, the CLI asks for browser authorization again. Apply still requires account confirmation.

Only refresh tokens are saved, in owner-only files under `<state-dir>/oauth/` (`.spotify-migrate/oauth/` by default). These tokens are **not encrypted** and can grant access to your accounts. Use a trusted local state directory; do not share, sync, or commit the cache. To forget cached logins, delete the `oauth/` subdirectory while the CLI is stopped, leaving `state.json` intact. To revoke access at Spotify as well, remove the app from each account's Spotify apps page.

`--follow-user <spotify-user-id>` adds a known contact to migrate; repeat it for more than one. Spotify can write user follows but exposes no public endpoint to enumerate all the source's followed users. `--covers <directory>` uploads original JPEGs you supply for owned playlists. Name them `<source-playlist-id>.jpg` using the IDs in the preview; Spotify caps the base64 payload at 256 KiB (192 KiB of raw JPEG data). The API does not reliably distinguish original cover uploads from generated artwork, so the tool does not repost artwork served from Spotify URLs.

To copy only newly discovered owned playlists, use `--playlists-only --apply` with the original state directory. This skips library saves and playlists already recorded as complete; it does not update earlier copies or recognize copies made outside the journal. An existing journal is required for this mode.

## What transfers

| Source | Destination |
| --- | --- |
| Liked songs, saved albums, podcast shows and episodes, saved audiobooks | Adds only missing saves. Undated items, such as audiobooks, go first in reverse API listing order; that order may not be chronological. Dated items go oldest-first by `added_at`. Existing destination saves retain their dates, and Spotify assigns new timestamps. |
| Followed artists and playlists | Saves the same catalog IDs. A followed playlist stays linked to its original, subject to the destination's access. Users can be followed by explicitly supplied ID. Follows have no dates and are processed before dated saves. |
| Owned playlists | Creates a new playlist for each source ID, retaining the name, description, visibility, collaborative flag, empty playlists, and the exact display order of transferable tracks and episodes, including intentional duplicates. Spotify assigns new IDs, creation dates and item dates. Playlist creation follows reverse source listing order as a best effort. |

The public API cannot recreate the playlist folder tree, pins, exact library UI order, collaborators or followers on an owned playlist, or original item adders and timestamps. Manually re-create folders and invite collaborators in Spotify. Local audio, unavailable items, and unsupported playlist item types cannot be copied by URI; the tool reports omissions it encounters. Region restrictions may affect what the destination can save or play.

Listening and search history, recommendations, Wrapped, podcast progress, hidden items, queue, downloads, purchases/entitlements, profile and account settings, billing, subscriptions, and social followers have no supported bulk transfer. For an archive of what Spotify can export, see [Download your data](https://support.spotify.com/us/article/understanding-your-data/). The archive does not give the Web API a way to import that data.

## Export the source library

```sh
cargo run --locked -- --export-source "$HOME/spotify-source.json"
```

Without `--apply`, sign into the source account only. This command reads Spotify without changing either account or opening the migration journal. It refuses to overwrite a completed export.

For a migration with an export and audit in the same invocation, use:

```sh
cargo run --locked -- --apply --export-source "$HOME/spotify-source.json"
```

Apply uses the exported data instead of reading the source library again. If the file already exists, apply verifies that it belongs to the source account you sign into and uses that snapshot. Use a new filename when you want a fresh inventory.

**If Spotify reaches a quota:** wait for the reported `Retry-After`, then rerun the same command with the **same export path** (and the same migration state directory for `--apply`). The private `<export-file>.partial/` directory holds completed API pages, so the export continues without re-fetching them. A completed JSON file is published only when collection finishes. Keep your source library unchanged across retries so the saved pages and the new pages describe the same library. After checking the completed export, you can remove its `.partial/` directory.

The versioned export contains the source account identity, export time, liked tracks, saved albums, podcast episodes and shows, saved audiobooks, followed artists, and all playlists listed by Spotify. It keeps Spotify’s item metadata and timestamps where returned, including playlist item order, duplicates and null rows. A playlist with `items: null` and `items_http_status` was listed but its contents could not be read; an empty playlist has `items: []`. The export covers the library visible to Spotify’s Web API, not the additional personal data in Spotify’s privacy export.

## Check what happened on an apply run

Each `--apply` invocation prints the path to its own JSON Lines file under `.spotify-migrate/audit/` (or `<state-dir>/audit/`). Each line is an independent JSON object with an `at` timestamp, an `event` name, and `details`. For example:

```sh
jq -c 'select(.event == "library_item") | .details' .spotify-migrate/audit/run-XXXXXX.jsonl
```

Use the actual filename printed by the CLI. The audit records the account pair and candidate inventory, save outcomes (`already_present`, `added`, `rejected`, or `unconfirmed`), staging and playlist progress, acknowledged append batches, and the run’s final outcome. Playlist appends list the URIs and offset, including repeated tracks. An attempted write without an acknowledgement is not proof of success or failure. If the process is killed, the last line may be incomplete and there may be no final event; use the same journal to resume.

Each `--apply` also prints a matching `run-XXXXXX.http.jsonl` path in the same directory. The trace starts before source authorization and covers both accounts, including pre-confirmation reads, source export requests, writes, and retry attempts. Preview and export-only invocations do not create a trace. Reads served from a saved export or checkpoint do not generate HTTP events.

Match each `http_request` to its `http_response` or `http_error` by `details.id`. Requests include the account role, method and URL; responses include the status. The trace records application-visible headers and bodies, not raw network traffic. Body bytes are stored as `text` when valid UTF-8 and `base64` otherwise. Authorization and cookie headers are redacted; OAuth exchanges record only metadata, never token payloads or browser callback URLs. A request without an outcome does not prove that Spotify did or did not receive it. A response with `body_complete: false` records only the bytes read before a failure.

The files are local and private, but the trace can be large and may contain account profile data, playlists, cover uploads, and listening preferences. Keep them outside shared folders and version control. `state.json` remains the recovery journal, and audits do not reconstruct earlier runs.

## Restarting after an interruption

When ready to retry, use `--apply` with the same account pair and state directory. For an owned playlist, the CLI follows this path:

```mermaid
flowchart TD
    A["Read playlist progress from the local journal"] --> B{"What did the last run record?"}
    B -->|Complete| C["Skip the copy"]
    B -->|Copy in progress| D{"Copy still listed and progress verifiable?"}
    D -->|Yes| E["Resume remaining items or finish playlist details"]
    D -->|No| F["Stop and report what needs checking"]
    B -->|Creation result unknown| G{"Matching private staging playlist found?"}
    G -->|Yes| D
    G -->|No| H["Stop; verify creation failed before explicitly retrying"]
    B -->|No entry| I["Create a private staging playlist"]
    I --> E
```

- Re-run with the **same state directory** (`.spotify-migrate` by default) and the same source and destination. Back it up and keep it private: it contains account and playlist IDs and may temporarily contain item IDs. It contains no login credentials or tokens. New state directories are private on Unix; if you supply an existing directory, check its permissions. Only one run can use that directory at a time. Do not migrate the same destination from a second state directory concurrently.
- Existing saves and completed playlist copies are skipped. Completed copies are independent snapshots; later edits on either account are not synchronized. During the run, avoid editing source collections or destination migration playlists.
- An interrupted playlist resumes from an exact source prefix or a matching revision recorded after an acknowledged batch. If Spotify returns relinked or unavailable items at the same positions and the destination revision matches, the tool can publish the copy with a notice. If an interrupted add cannot be verified, or the playlist was edited, the tool stops to avoid duplicates. If the staging copy was removed, [restore it in Spotify](https://www.spotify.com/account/recover-playlists/) before retrying.
- If Spotify did not acknowledge playlist creation, check the destination for the private `Migration staging …` playlist named in the error. If it exists, leave it alone and rerun to recover it. If you have confirmed that creation failed and no copy exists, run `cargo run --locked -- --apply --retry-pending-create <source-playlist-id>` with the same state directory. The CLI rechecks for the staging playlist before retrying. Losing the journal can cause duplicate playlist copies.
- Short rate limits are retried at most twice. An account-quota error or a wait over 30 seconds stops the run; respect `Retry-After` before rerunning. Saved items are written individually to preserve insertion order, so a large library may span more than one quota window. On a fatal error, some destination writes may already have landed; rerun with the same journal.
- Exit codes: 0 for a clean apply, preview, or cancellation; 1 for a fatal error; 2 for invalid arguments; 3 for an apply that completed with notices or skipped items.

## Library research and API choices

- [RSpotify](https://github.com/ramsayleung/rspotify) is the Rust SDK and supports PKCE and the unified library methods. It is in maintenance mode. The CLI uses a narrow `reqwest` adapter so the HTTP contract, account binding, pagination checks and ambiguous-write recovery can be tested directly.
- [Spotipy](https://github.com/spotipy-dev/spotipy) is a Python wrapper with user OAuth, pagination and current `/items` and library methods. [Tekore](https://github.com/felix-hilden/tekore) is a typed Python client with synchronous/asynchronous modes and pagination helpers. Both are useful reference implementations; neither can transfer state outside the Web API.
- Spotify's [February 2026 API changes](https://developer.spotify.com/personal/documentation/web-api/references/changes/february-2026) introduced `/me/library`, `/me/playlists`, and `/playlists/{id}/items`. The [December 2026 changes](https://developer.spotify.com/personal/documentation/web-api/references/changes/december-2026) clarify playlist reads and Personal-tier access. The app uses the documented [Authorization Code with PKCE flow](https://developer.spotify.com/personal/documentation/web-api/concepts/authorization-code-pkce-flow) on a loopback callback, with in-memory tokens.

## Verification

```sh
cargo test --locked
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
```

Tests use pure functions, a fake destination with interrupted writes, and loopback HTTP fixtures. They need no Spotify account, API credentials or real Spotify API calls. A live migration has not been verified.
