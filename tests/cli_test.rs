use assert_cmd::Command;
use predicates::prelude::*;

#[test]
fn test_cli_version() {
    Command::cargo_bin("hyprflow")
        .unwrap()
        .arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::contains("hyprflow"));
}

#[test]
fn test_cli_help() {
    Command::cargo_bin("hyprflow")
        .unwrap()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("save"))
        .stdout(predicate::str::contains("restore"))
        .stdout(predicate::str::contains("list"))
        .stdout(predicate::str::contains("delete"));
}

#[test]
fn test_cli_list_empty() {
    let tmp = tempfile::tempdir().unwrap();
    Command::cargo_bin("hyprflow")
        .unwrap()
        .arg("list")
        .env("XDG_DATA_HOME", tmp.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("No saved sessions"));
}

#[test]
fn test_cli_delete_nonexistent() {
    let tmp = tempfile::tempdir().unwrap();
    Command::cargo_bin("hyprflow")
        .unwrap()
        .args(["delete", "nonexistent"])
        .env("XDG_DATA_HOME", tmp.path())
        .assert()
        .failure();
}

#[test]
fn test_cli_config_shows_paths() {
    Command::cargo_bin("hyprflow")
        .unwrap()
        .arg("config")
        .assert()
        .success()
        .stdout(predicate::str::contains("Config path"))
        .stdout(predicate::str::contains("Sessions dir"));
}

#[test]
fn test_autosave_help() {
    let mut cmd = Command::cargo_bin("hyprflow").unwrap();
    cmd.args(["autosave", "--help"]);
    cmd.assert()
        .success()
        .stdout(predicate::str::contains("autosave"));
}

#[test]
fn test_save_help_shows_workspace_option() {
    assert_cmd::cargo::cargo_bin_cmd!("hyprflow")
        .args(["save", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("--workspace"))
        .stdout(predicate::str::contains("-w"))
        .stdout(predicate::str::contains("[aliases: -W]"));
}

#[test]
fn test_cli_list_and_restore_single_workspace_session() {
    let tmp = tempfile::tempdir().unwrap();
    let sessions_dir = tmp.path().join("hyprflow").join("sessions");
    std::fs::create_dir_all(&sessions_dir).unwrap();

    let session_json = r#"{
        "name": "ws2",
        "created_at": "2026-03-08T10:00:00Z",
        "hyprland_version": "0.54.1",
        "workspace": 2,
        "monitors": [],
        "clients": [
            {
                "class": "kitty",
                "title": "shell",
                "workspace": 2,
                "monitor": "DP-1",
                "at": [0, 0],
                "size": [800, 600],
                "floating": false,
                "fullscreen": 0,
                "focus_history_id": 0,
                "launch": {
                    "command": "kitty",
                    "args": [],
                    "hint": null
                }
            }
        ],
        "brave_profiles": []
    }"#;
    std::fs::write(sessions_dir.join("ws2.json"), session_json).unwrap();

    assert_cmd::cargo::cargo_bin_cmd!("hyprflow")
        .arg("list")
        .env("XDG_DATA_HOME", tmp.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("ws2"))
        .stdout(predicate::str::contains("[ws=2]"));

    assert_cmd::cargo::cargo_bin_cmd!("hyprflow")
        .args(["restore", "ws2", "--dry-run"])
        .env("XDG_DATA_HOME", tmp.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("ws=2 kitty"))
        .stdout(predicate::str::contains("movetoworkspacesilent 2,address:0xNEW"));
}
