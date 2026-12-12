//! `ovvc firewall check` must report the host firewall without root and use
//! the documented exit codes, and `ovvc doctor` must carry a firewall line.

use std::path::PathBuf;
use std::process::Command;

use serde_json::Value;
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_ovvc-cli");

fn verdict_word(value: &Value) -> String {
    match value {
        Value::String(word) => word.clone(),
        // A unit variant serializes as a string; `Unknown(reason)` is an
        // externally tagged object whose only key is the verdict.
        Value::Object(map) => map
            .keys()
            .next()
            .cloned()
            .unwrap_or_else(|| panic!("empty verdict object: {value}")),
        other => panic!("unexpected verdict shape: {other}"),
    }
}

#[test]
fn firewall_check_json_has_the_report_shape_and_exit_code() {
    let output = Command::new(BIN)
        .args(["firewall", "check", "--port", "9", "--json"])
        .output()
        .expect("run ovvc firewall check");

    let report: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "firewall --json was not JSON: {error}\n--- stdout ---\n{}\n--- stderr ---\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });

    assert_eq!(report["port"], 9, "{report}");
    let backends = report["backends"]
        .as_array()
        .unwrap_or_else(|| panic!("backends is not an array: {report}"));
    for backend in backends {
        assert!(backend["backend"].is_string(), "{backend}");
        assert!(backend["status"].is_string(), "{backend}");
        assert!(backend["detail"].is_string(), "{backend}");
        assert!(
            backend["port_allowed"].is_boolean() || backend["port_allowed"].is_null(),
            "{backend}"
        );
        assert!(
            backend["command"].is_string() || backend["command"].is_null(),
            "{backend}"
        );
    }
    let commands = report["commands"]
        .as_array()
        .unwrap_or_else(|| panic!("commands is not an array: {report}"));
    for command in commands {
        assert!(command.is_string(), "{command}");
    }

    let verdict = verdict_word(&report["verdict"]);
    let expected = match verdict.as_str() {
        "allowed" | "unknown" => 0,
        "blocked" => 1,
        other => panic!("unexpected verdict {other}: {report}"),
    };
    assert_eq!(
        output.status.code(),
        Some(expected),
        "verdict {verdict} must exit {expected}: {report}"
    );
}

#[test]
fn firewall_check_human_prints_the_stable_line() {
    let output = Command::new(BIN)
        .args(["firewall", "check", "--port", "9"])
        .output()
        .expect("run ovvc firewall check");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.starts_with("firewall: "), "{text}");

    let json = Command::new(BIN)
        .args(["firewall", "check", "--port", "9", "--json"])
        .output()
        .expect("run ovvc firewall check --json");
    let report: Value = serde_json::from_slice(&json.stdout).expect("valid JSON");
    let verdict = verdict_word(&report["verdict"]);
    let expected = match verdict.as_str() {
        "allowed" | "unknown" => 0,
        "blocked" => 1,
        other => panic!("unexpected verdict {other}"),
    };
    assert_eq!(output.status.code(), Some(expected), "{text}");
}

#[test]
fn doctor_reports_a_firewall_line() {
    let dir = TempDir::new().expect("temp dir");
    let data_dir = dir.path().join("data");
    let socket = dir.path().join("daemon.sock");
    std::fs::create_dir_all(&data_dir).expect("data dir");
    let config: PathBuf = dir.path().join("daemon.toml");
    std::fs::write(
        &config,
        format!(
            "data_dir = {:?}\nsocket = {:?}\n",
            data_dir.display().to_string(),
            socket.display().to_string()
        ),
    )
    .expect("write config");

    let run = |json: bool| {
        let mut command = Command::new(BIN);
        command
            .arg("--config")
            .arg(&config)
            .arg("--data-dir")
            .arg(&data_dir)
            .arg("doctor");
        if json {
            command.arg("--json");
        }
        command
            .env("OVVC_CONFIG_DIR", dir.path().join("config"))
            .env("OVVC_SYSTEM_CONFIG", dir.path().join("system.toml"))
            .env("HOME", dir.path().join("home"))
            .output()
            .expect("run ovvc doctor")
    };

    let json = run(true);
    let report: Value = serde_json::from_slice(&json.stdout).unwrap_or_else(|error| {
        panic!(
            "doctor --json was not JSON: {error}\n{}\n{}",
            String::from_utf8_lossy(&json.stdout),
            String::from_utf8_lossy(&json.stderr)
        )
    });
    let firewall = report["checks"]
        .as_array()
        .expect("check list")
        .iter()
        .find(|check| check["name"] == "firewall")
        .unwrap_or_else(|| panic!("doctor has no firewall check: {report}"));
    assert!(
        firewall["detail"]
            .as_str()
            .is_some_and(|detail| !detail.is_empty()),
        "{firewall}"
    );

    let human = run(false);
    let text = String::from_utf8_lossy(&human.stdout);
    assert!(text.contains("firewall:"), "{text}");
}
