# Spotify account migration

Copy the transferable state of one Spotify account into another using the Personal Web API. Authorize each account in Spotify's browser flow. Never collect passwords. Read the full source before writing; default to a preview. Apply is additive. Preserve the source and existing destination data.

Save missing library items oldest-first when dates exist; use reverse API order as a fallback for untimestamped saved media. Copy owned playlists with their details and ordered items, including duplicate entries. Save followed playlists by reference. Follow known user IDs supplied by the operator and migrate followed artists automatically. Playlist folders, original timestamps, contributor identities and account-local data do not have public transfer endpoints.

Use a locked, account-bound local journal to correlate source playlists with destination copies. Recover interrupted appends from the ordered destination prefix. Use a private staging playlist and persist a unique creation marker before writing, so an uncertain create can be recovered without creating duplicates. Leave diverged or completed copies alone. Keep OAuth tokens in memory. Verify against fakes and loopback HTTP fixtures only.
