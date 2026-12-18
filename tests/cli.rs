use std::process::Command;

#[test]
fn export_and_apply_can_be_combined() {
    let directory = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_spotify-migrate"))
        .args([
            "--client-id",
            "",
            "--export-source",
            "snapshot.json",
            "--apply",
            "--state-dir",
        ])
        .arg(directory.path())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("provide a Spotify app client ID"));
}

#[test]
fn existing_export_is_rejected_before_authorization() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("snapshot.json");
    std::fs::write(&path, "keep this").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_spotify-migrate"))
        .args(["--client-id", "fixture", "--export-source"])
        .arg(&path)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("already exists") && !stderr.contains("accounts.spotify.com"));
    assert_eq!(std::fs::read_to_string(path).unwrap(), "keep this");
}

#[test]
fn apply_preflight_failure_still_gets_a_run_audit() {
    let dir = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_spotify-migrate"))
        .args(["--client-id", "", "--apply", "--state-dir"])
        .arg(dir.path())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let paths: Vec<_> = std::fs::read_dir(dir.path().join("audit"))
        .unwrap()
        .collect();
    assert_eq!(paths.len(), 2);
    let audit = paths
        .into_iter()
        .map(|entry| entry.unwrap().path())
        .find(|path| !path.to_string_lossy().ends_with(".http.jsonl"))
        .unwrap();
    let trace = audit.with_extension("http.jsonl");
    assert_eq!(std::fs::read_to_string(&trace).unwrap(), "");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(&format!("HTTP trace: {}", trace.display())));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(trace).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let events: Vec<serde_json::Value> = std::fs::read_to_string(audit)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(events[0]["event"], "run_started");
    assert_eq!(events[1]["event"], "run_failed");
    assert!(!dir.path().join("state.json").exists());
}

#[test]
fn preview_does_not_create_run_artifacts() {
    let dir = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_spotify-migrate"))
        .args(["--client-id", "", "--state-dir"])
        .arg(dir.path())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
}

#[test]
fn help_describes_preview_and_explicit_writes() {
    let output = Command::new(env!("CARGO_BIN_EXE_spotify-migrate"))
        .arg("--help")
        .output()
        .unwrap();
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.contains("read-only preview"));
    assert!(help.contains("--apply"));
}

#[test]
fn playlists_only_is_available_and_requires_an_existing_journal_to_apply() {
    let help = Command::new(env!("CARGO_BIN_EXE_spotify-migrate"))
        .arg("--help")
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&help.stdout).contains("--playlists-only"));

    let dir = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_spotify-migrate"))
        .args([
            "--client-id",
            "fixture",
            "--playlists-only",
            "--apply",
            "--state-dir",
        ])
        .arg(dir.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("existing migration state"), "{error}");
    assert!(!error.contains("accounts.spotify.com"));
}

#[test]
fn invalid_user_id_fails_before_authorization() {
    let output = Command::new(env!("CARGO_BIN_EXE_spotify-migrate"))
        .args(["--client-id", "fixture", "--follow-user", "one,two"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("Spotify user ID"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("accounts.spotify.com"));
}

#[test]
fn refuses_password_arguments() {
    let output = Command::new(env!("CARGO_BIN_EXE_spotify-migrate"))
        .arg("--password")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("unexpected argument"));
}

#[test]
fn pending_create_recovery_requires_apply() {
    let output = Command::new(env!("CARGO_BIN_EXE_spotify-migrate"))
        .args([
            "--client-id",
            "fixture",
            "--retry-pending-create",
            "source1",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("--apply") && !error.contains("accounts.spotify.com"));
}
