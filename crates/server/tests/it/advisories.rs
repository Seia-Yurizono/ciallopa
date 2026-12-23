//! Retired / deprecated settings are reported from the freshly parsed file by every entry
//! point that reads it: `root-password` (stderr), `doctor` (`config.parse` warns) and a live
//! reload (logged even when the legacy flag changes no effective value).
#![allow(clippy::unwrap_used)]
use super::support::{start_server_with_logs, wait_log};
use serde_json::Value;
use std::path::Path;

const KEY: &str = "sk-cpa-advisory-0123456789abcdef";
const RETIRED: &str = "ui.allow_config_write is retired and ignored";
const DEPRECATED: &str = "`admin` is deprecated and ignored";

fn write(path: &Path, legacy: bool) {
    let dir = path.parent().unwrap();
    let (admin, flag) = if legacy {
        (", admin = true", "allow_config_write = true\n")
    } else {
        ("", "")
    };
    std::fs::write(
        path,
        format!(
            "listen = \"127.0.0.1:0\"\n\
             api_keys = [{{ label = \"ops\", key = \"{KEY}\"{admin} }}]\n\
             upstream = \"http://127.0.0.1:1/backend-api\"\n\
             auth_dir = \"{auth}\"\n\
             [usage]\nenabled = false\n\
             [ui]\n{flag}users_path = \"{users}\"\n",
            auth = dir.join("auths").display(),
            users = dir.join("state").join("users.db").display(),
        ),
    )
    .unwrap();
}

async fn cli(config: &Path, args: &[&str]) -> (i32, String, String) {
    let home = config.parent().unwrap().join(".home");
    std::fs::create_dir_all(&home).unwrap();
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_ciallopa"))
        .arg("-c")
        .arg(config)
        .args(args)
        .env("HOME", home)
        .env_remove("RUST_LOG")
        .output()
        .await
        .unwrap();
    (
        out.status.code().unwrap(),
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
    )
}

#[tokio::test]
async fn root_password_and_doctor_report_legacy_settings() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("auths")).unwrap();
    let config = dir.path().join("config.toml");
    write(&config, true);

    let (status, stdout, stderr) = cli(&config, &["root-password"]).await;
    assert_eq!(status, 0, "{stdout}{stderr}");
    for want in [RETIRED, DEPRECATED] {
        assert!(stderr.contains(want), "{want} missing: {stderr}");
    }

    let (_, stdout, stderr) = cli(&config, &["doctor", "--json"]).await;
    let report: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stderr}"));
    let check = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "config.parse")
        .unwrap()
        .clone();
    assert_eq!(check["status"], "warn", "{check}");
    let text = check.to_string();
    for want in [RETIRED, DEPRECATED] {
        assert!(text.contains(want), "{want} missing: {check}");
    }

    write(&config, false);
    let (_, stdout, _) = cli(&config, &["doctor", "--json"]).await;
    let report: Value = serde_json::from_str(&stdout).unwrap();
    let check = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "config.parse")
        .unwrap();
    assert_eq!(check["status"], "pass", "{check}");
}

#[tokio::test(flavor = "multi_thread")]
async fn reload_logs_legacy_settings_that_change_no_effective_value() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("auths")).unwrap();
    let config = dir.path().join("config.toml");
    write(&config, false);
    let (child, _, mut lines) = start_server_with_logs(&config, &[]).await;

    write(&config, true);
    let pid = child.id().unwrap() as libc::pid_t;
    // This PID belongs to the child above; kill_on_drop cleans up on assertion failure.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGHUP) }, 0);
    wait_log(&mut lines, RETIRED, 10).await;
}
