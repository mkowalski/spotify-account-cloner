# Spotify Account Migration Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox syntax for tracking.

**Goal:** Deliver a previewable, resumable two-account Spotify migration CLI.

**Architecture:** The migration engine uses separate read and write interfaces. An HTTP adapter implements Spotify's documented endpoints. A disk journal serializes playlist creation and recovery.

**Tech Stack:** Rust, Cargo, Serde, reqwest, Clap.

**Spec:** `docs/superpowers/specs/2026-12-17-migration-design.md`

## Global Constraints

Use Spotify's documented Personal endpoints; tests never access Spotify. Only explicit apply can authorize destination writes. Keep passwords and tokens out of files.

## Review Focus

- Mixed timestamp precision/offsets: `library_order_uses_instants`.
- Repeated tracks after an interrupted append: `resumes_exact_prefix`.
- Uncertain playlist creation: `ambiguous_create_is_recovered`.
- Foreign pagination target: `rejects_untrusted_pagination`.
- Wrong OAuth account or callback: `rejects_same_account`, `callback_requires_exact_state`.

## Tasks

- [x] `src/migrate.rs`, `src/journal.rs`: verify ordering, skip/resume and persistent locking; implement ordered library writes and playlist staging.
- [x] `src/spotify.rs`, `src/oauth.rs`: verify response shapes, pagination validation and PKCE; implement REST and browser auth.
- [x] `src/main.rs`, `README.md`: verify the CLI boundary; wire account selection, reporting, and usage.
- [x] Run `cargo test --locked --offline`, `cargo fmt --check`, and `cargo clippy --locked --offline --all-targets -- -D warnings`.

The final pass added tests for retry after a definite creation rejection and for checking playlist contents before publishing a copy. All 28 tests passed. Live API access remains unverified.
