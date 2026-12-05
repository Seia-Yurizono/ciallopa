use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::{http::StatusCode, response::IntoResponse, routing::post, Json, Router};
use base64::Engine;
use serde_json::{json, Value};
use tokio::sync::Notify;

use super::support::{http_client, serve, start_server};

#[tokio::test]
async fn device_login_pending_then_persists_account_or_reports_failure() {
    const KEY: &str = "sk-device-admin-0123456789";
    const LOGIN: &str = "/admin/v1/accounts/login";
    const EMAIL: &str = "device@example.invalid";

    let polls = Arc::new(AtomicUsize::new(0));
    let first_poll = Arc::new(Notify::new());
    let allow_success = Arc::new(Notify::new());
    let mock = Router::new()
        .route("/api/accounts/deviceauth/usercode", post(|| async {
            Json(json!({"device_auth_id":"dev-test","user_code":"DEMO-CODE","interval":1}))
        }))
        .route("/api/accounts/deviceauth/token", post({
            let polls = polls.clone();
            let first_poll = first_poll.clone();
            let allow_success = allow_success.clone();
            move |Json(body): Json<Value>| async move {
                assert_eq!(body, json!({"device_auth_id":"dev-test","user_code":"DEMO-CODE"}));
                match polls.fetch_add(1, Ordering::SeqCst) {
                    0 => {
                        first_poll.notify_one();
                        StatusCode::FORBIDDEN.into_response() // OAuth authorization still pending
                    }
                    1 => {
                        allow_success.notified().await;
                        Json(json!({"authorization_code":"code-1","code_verifier":"ver-1"})).into_response()
                    }
                    _ => StatusCode::GONE.into_response(),
                }
            }
        }))
        .route("/oauth/token", post(|body: String| async move {
            assert!(body.contains("code=code-1") && body.contains("code_verifier=ver-1"), "{body}");
            let claims = json!({"email":EMAIL,"exp":4102444800_i64,
                "https://api.openai.com/auth":{"chatgpt_account_id":"acct-device","chatgpt_plan_type":"plus"}});
            let jwt = format!("e30.{}.sig", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string()));
            Json(json!({"access_token":jwt,"id_token":jwt,"refresh_token":"device-refresh","expires_in":3600}))
        }));
    let issuer = format!("http://{}", serve(mock).await);
    let dir = tempfile::tempdir().unwrap();
    let auth = dir.path().join("auth");
    std::fs::create_dir(&auth).unwrap();
    let config = dir.path().join("config.toml");
    std::fs::write(
        &config,
        format!(
            r#"
listen = "127.0.0.1:0"
api_keys = [{{label = "device-admin", key = "{KEY}", admin = true}}]
upstream = "{issuer}/backend-api"
auth_dir = "{}"
[usage]
enabled = false
[ui]
allow_config_write = true
reset_credits_refresh_mins = 0
"#,
            auth.display()
        ),
    )
    .unwrap();
    let (_child, addr) = start_server(&config, &[("CIALLOPA_OAUTH_ISSUER", &issuer)]).await;
    let http = http_client();
    let request = |method, path: String| {
        http.request(method, format!("http://{addr}{path}"))
            .bearer_auth(KEY)
            .timeout(Duration::from_secs(5))
    };
    let start = || async {
        request(reqwest::Method::POST, format!("{LOGIN}/device"))
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    };
    let get = |path: String| async {
        request(reqwest::Method::GET, path)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    };
    let wait_terminal = |path: String| async move {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let state = get(path.clone()).await;
                if state["status"] != "pending" {
                    break state;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("device login did not reach a terminal state")
    };

    let pending = start().await;
    assert_eq!(pending["status"], "pending", "{pending}");
    let path = format!("{LOGIN}/{}", pending["login_id"].as_str().unwrap());
    tokio::time::timeout(Duration::from_secs(5), first_poll.notified())
        .await
        .unwrap();
    let status = get(path.clone()).await;
    assert_eq!(
        status,
        json!({"status":"pending","url":format!("{issuer}/codex/device"),"code":"DEMO-CODE"})
    );
    allow_success.notify_one();
    let done = wait_terminal(path).await;
    assert_eq!(done["status"], "done", "{done}");
    let id = done["account"].as_str().unwrap();
    assert!(auth.join(format!("{id}.json")).is_file());
    let list = get("/admin/v1/accounts".into()).await;
    assert_eq!(list["accounts"][0]["id"], id, "{list}");
    assert_eq!(list["accounts"][0]["email"], EMAIL, "{list}");

    let failure = start().await;
    let failed = wait_terminal(format!("{LOGIN}/{}", failure["login_id"].as_str().unwrap())).await;
    assert_eq!(failed["status"], "error", "{failed}");
    assert!(
        failed["message"].as_str().unwrap().contains("410"),
        "{failed}"
    );
    let list = get("/admin/v1/accounts".into()).await;
    assert_eq!(list["accounts"].as_array().unwrap().len(), 1, "{list}");
    assert_eq!(polls.load(Ordering::SeqCst), 3);
}
