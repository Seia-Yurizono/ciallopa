#![cfg(unix)]
#![deny(clippy::unwrap_used)]

use super::support::wait_log;
use std::io;
use std::net::TcpListener;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

#[tokio::test]
async fn systemd_listener_survives_server_restart() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind activation socket");
    let addr = listener.local_addr().expect("activation socket address");
    let fd = listener.as_raw_fd();
    let dir = tempfile::tempdir().expect("create fixture directory");
    let config = dir.path().join("config.toml");
    std::fs::write(
        &config,
        format!(
            r#"
listen = "127.0.0.1:0"
api_keys = ["sk-local-activation-test-0123456789"]
auth_dir = "{}"
[usage]
enabled = false
[ui]
reset_credits_refresh_mins = 0
users_path = "{}"
"#,
            dir.path().join("auth").display(),
            dir.path().join("users.db").display()
        ),
    )
    .expect("write fixture config");
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("build health check client");
    let healthz = format!("http://{addr}/healthz");

    for _ in 0..2 {
        let mut command = Command::new("sh");
        command
            .args(["-c", r#"LISTEN_PID=$$ LISTEN_FDS=1 exec "$@""#, "sh"])
            .arg(env!("CARGO_BIN_EXE_ciallopa"))
            .arg("-c")
            .arg(&config)
            .arg("serve")
            // H-01: `~` (the affinity file beside the default usage path) stays in the fixture.
            .env("HOME", dir.path().join(".home"))
            .env("RUST_LOG", "info")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // SAFETY: The parent keeps fd open and the callback uses only async-signal-safe syscalls.
        unsafe {
            command.as_std_mut().pre_exec(move || {
                if libc::dup2(fd, 3) == -1 || libc::fcntl(3, libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command
            .spawn()
            .expect("start ciallopa with inherited listener");
        let stderr = child.stderr.take().expect("capture server logs");
        let mut lines = BufReader::new(stderr).lines();
        let line = wait_log(&mut lines, "ciallopa listening", 10).await;
        assert!(line.contains(&format!("listen={addr}")), "{line}");
        let response = client
            .get(&healthz)
            .send()
            .await
            .expect("query inherited port");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        drop(response);

        let pid = child.id().expect("running child PID") as libc::pid_t;
        // SAFETY: pid belongs to the live child spawned above.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
        let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await
            .expect("server should exit promptly")
            .expect("wait for server exit");
        assert!(status.success(), "server exited with {status}");
    }
}
