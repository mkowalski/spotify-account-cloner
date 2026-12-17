use std::process::Command;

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
