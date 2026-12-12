//! One process contract: the second signal closes an unfinished response and exits.
#![cfg(unix)]
#![allow(clippy::unwrap_used)]
use super::support::{start_server_with_logs, wait_log};
use axum::{
    body::{Body, Bytes},
    response::Response,
    routing::post,
    Router,
};
use futures::StreamExt;
use std::time::Duration;

#[tokio::test]
async fn second_signal_bounds_shutdown_with_an_unfinished_response() {
    let dir = tempfile::tempdir().unwrap();
    let up = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_addr = up.local_addr().unwrap();
    let app = Router::new().route(
        "/backend-api/codex/responses",
        post(|| async {
            let stream = futures::stream::once(async {
                Ok::<_, std::io::Error>(Bytes::from_static(
                    b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"held\"}\n\n",
                ))
            })
            .chain(futures::stream::pending());
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(stream))
                .unwrap()
        }),
    );
    let mock = tokio::spawn(async move {
        axum::serve(up, app).await.unwrap();
    });
    let auth = dir.path().join("auth");
    std::fs::create_dir(&auth).unwrap();
    std::fs::write(auth.join("local.json"), r#"{"type":"codex","email":"local@invalid","access_token":"fake-local-token","account_id":"local","expired":"2099-01-01T00:00:00Z"}"#).unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        format!(
            r#"
listen = "127.0.0.1:0"
api_keys = ["sk-local-shutdown-test-0123456789"]
upstream = "http://{up_addr}/backend-api"
auth_dir = "{}"
[usage]
path = "{}"
[ui]
reset_credits_refresh_mins = 0
[log]
level = "info"
"#,
            auth.display(),
            dir.path().join("usage.db").display()
        ),
    )
    .unwrap();
    let (mut child, addr, mut lines) = start_server_with_logs(&path, &[]).await;
    let response = reqwest::Client::new()
        .post(format!("http://{addr}/v1/responses"))
        .bearer_auth("sk-local-shutdown-test-0123456789")
        .body(r#"{"stream":true,"input":[]}"#)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let pid = child.id().unwrap() as libc::pid_t;
    // This PID belongs to the child above; kill_on_drop also cleans up on assertion failure.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    wait_log(&mut lines, "draining forwarded requests", 5).await;
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    let exited = tokio::time::timeout(Duration::from_secs(15), child.wait())
        .await
        .expect("second signal must bypass the 60 s drain")
        .unwrap();
    assert!(exited.success());
    drop(response);
    mock.abort();
}
