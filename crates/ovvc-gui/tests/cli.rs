//! The GUI binary's argument surface, exercised without a display.

use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_ovvc-gui");

#[test]
fn help_and_version_are_available_without_a_display() {
    let help = Command::new(BIN).arg("--help").output().expect("run --help");
    assert!(help.status.success());
    let stdout = String::from_utf8_lossy(&help.stdout);
    assert!(stdout.contains("Desktop client for ovvc"));
    assert!(stdout.contains("--screenshot"));
    assert!(stdout.contains("--no-spawn-daemon"));

    let version = Command::new(BIN).arg("--version").output().expect("run --version");
    assert!(version.status.success());
    assert!(String::from_utf8_lossy(&version.stdout).contains("ovvc-gui"));
}

#[test]
fn an_unknown_flag_is_rejected() {
    let output = Command::new(BIN)
        .arg("--not-a-real-flag")
        .output()
        .expect("run with a bad flag");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("unexpected argument") || stderr.contains("error"));
}
