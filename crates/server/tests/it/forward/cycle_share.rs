use super::scaffold::{usage_recorder, KEY};
use super::{http_client, proxy_state, serve, Store};
use axum::{
    extract::Json,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Router,
};
use ciallopa_core::{Config, QuotaSnapshot, QuotaWindow, Router as _};
use ciallopa_routing::CpaRouter;
use serde_json::{json, Value};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

const LIMITED_KEY: &str = "sk-rin-0123456789abcdef";
const MODEL: &str = "gpt-6.3-astra";
const CAP: &str = "api_key_spend_limit_exceeded";

struct Env {
    base: String,
    router: Arc<CpaRouter>,
    calls: Arc<Mutex<Vec<String>>>,
    usage: Arc<ciallopa_usage::Recorder>,
    _dir: tempfile::TempDir,
}

fn sse(events: &[Value]) -> Response {
    let body: String = events
        .iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect();
    ([("content-type", "text/event-stream")], body).into_response()
}

fn limits(pct: u8) -> Value {
    json!({"type": "codex.rate_limits", "rate_limits": {
        "primary": {"used_percent": pct, "window_minutes": 10080, "reset_after_seconds": 3600}
    }})
}

async fn env(ids: &[&str]) -> Env {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let log = calls.clone();
    let responses = post(move |h: HeaderMap| {
        let log = log.clone();
        async move {
            let account = h["chatgpt-account-id"].to_str().unwrap();
            log.lock().unwrap().push(account.to_owned());
            let mode = h.get("x-test-mode").and_then(|v| v.to_str().ok());
            let quota_error = json!({"type": "error", "status": 429, "error": {
                "type": "usage_limit_reached", "message": "upstream quota limit"
            }});
            let output = json!({"type": "response.output_text.delta", "delta": "hello"});
            match (account, mode) {
                ("acct-free", _) | (_, Some("404")) => (
                    StatusCode::NOT_FOUND,
                    Json(json!({"error": {"code": "model_not_found"}})),
                )
                    .into_response(),
                (_, Some("503")) => {
                    (StatusCode::SERVICE_UNAVAILABLE, "backend down").into_response()
                }
                (_, Some("prelude")) => sse(&[limits(35), quota_error]),
                (_, Some("midstream")) => sse(&[output, limits(65), quota_error]),
                (_, Some("probe")) => {
                    sse(&[json!({"type": "response.completed", "response": {"id": "probe"}})])
                }
                _ => sse(&[
                    output,
                    limits(70),
                    json!({"type": "response.completed", "response": {
                        "usage": {"input_tokens": 100, "output_tokens": 25}
                    }}),
                ]),
            }
        }
    });
    let up = serve(
        Router::new()
            .route("/backend-api/codex/responses", responses.clone())
            .route("/backend-api/codex/responses/compact", responses.clone())
            .route("/backend-api/codex/images/generations", responses)
            .route(
                "/backend-api/codex/models",
                get(|| async { Json(json!({"models": []})) }),
            )
            .route("/backend-api/wham/usage", get(|| async { Json(json!({})) })),
    )
    .await;
    let cfg = Config::parse(&format!(
        r#"
upstream = "http://{up}/backend-api"
api_keys = [{{label="admin", key="{KEY}", admin=true}}, {{label="rin", key="{LIMITED_KEY}", quota_share_percent=50}}]
[routing]
quota_avoid_threshold = 0.0
cooldown_wait_secs = 0
[ui]
quota_refresh_mins = 0
reset_credits_refresh_mins = 0
"#
    ))
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let usage = usage_recorder(dir.path());
    let accounts = Store::new(ids);
    accounts.update(|accounts| {
        for a in accounts {
            a.plan_type = Some(if a.id == "free" { "free" } else { "pro" }.into());
            if a.id == "free" {
                a.priority = 10;
            }
        }
    });
    let router = Arc::new(CpaRouter::new(cfg.routing.clone()));
    let state = proxy_state(cfg, Arc::new(accounts), router.clone(), Some(usage.clone()));
    let base = format!("http://{}", serve(ciallopa::build_app(state)).await);
    Env {
        base,
        router,
        calls,
        usage,
        _dir: dir,
    }
}

impl Env {
    fn quota(&self, id: &str, pct: f64) {
        let now = SystemTime::now();
        self.router.observe_quota(
            &id.to_owned(),
            &QuotaSnapshot {
                primary: Some(QuotaWindow {
                    used_percent: pct,
                    window_minutes: Some(10080),
                    resets_at: Some(now + Duration::from_secs(3600)),
                }),
                ..Default::default()
            },
            now,
        );
    }

    fn exhaust(&self, id: &str) {
        self.quota(id, 20.0);
        self.router
            .record_key_usage(&id.to_owned(), "rin", 1.0, SystemTime::now());
        self.quota(id, 70.0);
    }

    async fn post(&self, path: &str, key: &str, model: &str, mode: &str) -> reqwest::Response {
        http_client()
            .post(format!("{}{path}", self.base))
            .bearer_auth(key)
            .header("x-test-mode", mode)
            .json(&json!({"model": model, "prompt": "A circle", "stream": true}))
            .send()
            .await
            .unwrap()
    }

    async fn get_json(&self, path: &str) -> Value {
        http_client()
            .get(format!("{}{path}", self.base))
            .bearer_auth(KEY)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    }
}

async fn assert_cap(r: reqwest::Response) {
    assert_eq!(r.status(), 429);
    assert!(!r.headers().contains_key("retry-after"));
    assert!(!r.headers().contains_key("retry-after-ms"));
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["error"]["code"], CAP);
    assert_eq!(body["error"]["type"], CAP);
}

#[tokio::test]
async fn authenticated_http_share_caps_are_recorded_and_do_not_cool_accounts() {
    let e = env(&["spent", "open"]).await;
    e.exhaust("spent");
    e.quota("open", 20.0);
    let r = e.post("/v1/responses", LIMITED_KEY, MODEL, "").await;
    assert_eq!(r.status(), 200);
    assert!(r.text().await.unwrap().contains("response.completed"));
    let share = e.router.cycle_share_snapshot(&"open".into()).unwrap();
    // 70% observed after a 20% baseline assigns 50 points to the sole key. Its cap is 40.
    assert_eq!(share.current_used_pct, 70.0);
    assert_eq!(share.keys[0].label, "rin");
    assert_eq!(share.keys[0].used_pct, 50.0);

    for (path, model) in [
        ("/v1/responses", MODEL),
        ("/v1/responses/compact", MODEL),
        ("/v1/images/generations", "gpt-image-2"),
        ("/v1/images/generations", MODEL),
    ] {
        assert_cap(e.post(path, LIMITED_KEY, model, "").await).await;
    }
    assert_eq!(*e.calls.lock().unwrap(), ["acct-open"]);
    for path in ["/v1/models", "/backend-api/wham/usage", "/api/codex/usage"] {
        let r = http_client()
            .get(format!("{}{path}", e.base))
            .bearer_auth(LIMITED_KEY)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "{path}: {}", r.text().await.unwrap());
    }
    let unlimited = e.post("/v1/responses", KEY, MODEL, "").await;
    assert_eq!(unlimited.status(), 200);
    unlimited.bytes().await.unwrap();
    for id in ["spent", "open"] {
        assert!(e.router.cooling_until(&id.into()).is_none());
        assert!(e.router.model_cooling_until(&id.into(), MODEL).is_none());
    }
    e.usage.flush_blocking().unwrap();
    let data = e.get_json("/usage/v1/records?error=key_account_cap").await;
    let rows = data["records"].as_array().unwrap();
    assert_eq!(rows.len(), 4, "{data}");
    for row in rows {
        assert_eq!(row["status"], 429);
        assert_eq!(row["key"], "rin");
        assert_eq!(row["err_source"], "local");
        assert_eq!(row["error"], "key_account_cap");
    }
    let data = e
        .get_json("/usage/v1/summary?group=key&error=key_account_cap")
        .await;
    let groups = data["summary"]["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 1, "{data}");
    assert_eq!(groups[0]["group"], json!({"key": "rin"}));
    assert_eq!(groups[0]["count"], 4);
    assert_eq!(groups[0]["failure_classes"], json!({"quota": 4}));
}

#[tokio::test]
async fn last_eligible_http_account_preserves_upstream_errors_and_sse_quota() {
    for (mode, status, message) in [
        ("503", 503, "backend down"),
        ("404", 404, "model_not_found"),
        ("prelude", 200, "upstream quota limit"),
        ("midstream", 200, "upstream quota limit"),
    ] {
        let e = env(&["spent", "open"]).await;
        e.exhaust("spent");
        e.quota("open", 20.0);
        let r = e.post("/v1/responses", LIMITED_KEY, MODEL, mode).await;
        assert_eq!(r.status(), status, "{mode}: {}", r.text().await.unwrap());
        let body = r.text().await.unwrap();
        assert!(body.contains(message), "{mode}: {body}");
        assert!(!body.contains(CAP), "{mode}: {body}");
        let calls = e.calls.lock().unwrap();
        assert!(!calls.is_empty() && calls.iter().all(|id| id == "acct-open"));
        if mode == "midstream" {
            assert!(body.contains("response.output_text.delta"), "{body}");
        }
        if status == 200 {
            assert_eq!(e.router.cooling_reason(&"open".into()), Some("usage_limit"));
            let share = e.router.cycle_share_snapshot(&"open".into()).unwrap();
            assert_eq!(
                share.current_used_pct,
                if mode == "prelude" { 35.0 } else { 65.0 }
            );
        }
    }
}

#[tokio::test]
async fn exhausted_pro_and_model_unsupported_free_return_key_cap() {
    let e = env(&["pro", "free"]).await;
    e.exhaust("pro");
    // A successful fallback for an unlimited key confirms the model is supported
    // by the Pro account and establishes the Free account's model-only cooldown.
    let start = ciallopa_usage::now_ms();
    let r = e.post("/v1/responses", KEY, MODEL, "probe").await;
    assert_eq!(r.status(), 200);
    r.bytes().await.unwrap();
    assert_cap(e.post("/v1/responses", LIMITED_KEY, MODEL, "").await).await;
    assert_eq!(*e.calls.lock().unwrap(), ["acct-free", "acct-pro"]);

    let data = e.get_json("/admin/v1/accounts").await;
    let free = data["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == "free")
        .unwrap();
    assert_eq!(free["plan"], "free");
    assert_eq!(free["status"], "normal");
    assert!(free["cooling_until_ms"].is_null());
    let cooldowns = free["model_cooldowns"].as_array().unwrap();
    assert_eq!(cooldowns.len(), 1);
    assert_eq!(cooldowns[0]["model"], MODEL);
    assert_eq!(cooldowns[0]["reason"], "model_unsupported");
    let until = cooldowns[0]["until_ms"].as_i64().unwrap();
    let twelve_hours = 12 * 60 * 60 * 1000;
    assert!((start + twelve_hours..=ciallopa_usage::now_ms() + twelve_hours).contains(&until));
}
