use super::scaffold::{usage_recorder, KEY};
use super::{http_client, proxy_state, serve, Store};
use axum::{
    extract::{ws::WebSocketUpgrade, Json},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Router,
};
use ciallopa_core::{Config, QuotaSnapshot, QuotaWindow, Router as _};
use ciallopa_routing::CpaRouter;
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

mod external_credits;

const LIMITED_KEY: &str = "sk-rin-0123456789abcdef";
const MODEL: &str = "gpt-6.3-astra";
const CAP: &str = "api_key_spend_limit_exceeded";

struct Env {
    base: String,
    cookie: String,
    router: Arc<CpaRouter>,
    calls: Arc<Mutex<Vec<String>>>,
    release_completion: Arc<tokio::sync::Notify>,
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
    let release_completion = Arc::new(tokio::sync::Notify::new());
    let gate = release_completion.clone();
    let responses = post(move |h: HeaderMap| {
        let log = log.clone();
        let gate = gate.clone();
        async move {
            let account = h["chatgpt-account-id"].to_str().unwrap();
            log.lock().unwrap().push(account.to_owned());
            let mode = h.get("x-test-mode").and_then(|v| v.to_str().ok());
            let quota_error = json!({"type": "error", "status": 429, "error": {
                "type": "usage_limit_reached", "message": "upstream quota limit"
            }});
            let output = json!({"type": "response.output_text.delta", "delta": "hello"});
            let done = json!({"type": "response.completed", "response": {
                "usage": {"input_tokens": 100, "output_tokens": 25}
            }});
            match (account, mode) {
                (_, Some("refresh-retry")) if log.lock().unwrap().len() == 1 => (
                    StatusCode::UNAUTHORIZED,
                    [
                        ("x-codex-primary-used-percent", "60"),
                        ("x-codex-primary-window-minutes", "10080"),
                        ("x-codex-primary-reset-after-seconds", "3600"),
                    ],
                    Json(json!({"error":{"code":"unauthorized"}})),
                )
                    .into_response(),
                (_, Some("usage-only" | "refresh-retry")) => sse(&[output, done]),
                (_, Some("header")) => (
                    [
                        ("x-codex-primary-used-percent", "28"),
                        ("x-codex-primary-window-minutes", "10080"),
                        ("x-codex-primary-reset-after-seconds", "3600"),
                    ],
                    sse(&[output, done]),
                )
                    .into_response(),
                (_, Some("held")) => {
                    let first = format!("data: {}\n\ndata: {output}\n\n", limits(28));
                    let stream =
                        futures::stream::once(
                            async move { Ok::<_, std::convert::Infallible>(first) },
                        )
                        .chain(futures::stream::once(async move {
                            gate.notified().await;
                            Ok(format!("data: {done}\n\n"))
                        }));
                    (
                        [("content-type", "text/event-stream")],
                        axum::body::Body::from_stream(stream),
                    )
                        .into_response()
                }
                (_, Some("sharing-limit")) => (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({"error": {
                        "code": "subscription_sharing_usage_limit_exceeded",
                        "resets_in_seconds": 120
                    }})),
                )
                    .into_response(),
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
                _ => sse(&[output, limits(70), done]),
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
            .route("/backend-api/wham/usage", get(|| async {
                Json(json!({"plan_type": "pro", "rate_limit": {
                    "allowed": true, "limit_reached": false,
                    "primary_window": {"used_percent": 60, "limit_window_seconds": 604800, "reset_after_seconds": 3600}
                }}))
            })),
    )
    .await;
    let cfg = Config::parse(&format!(
        r#"
upstream = "http://{up}/backend-api"
api_keys = [{{label="admin", key="{KEY}"}}, {{label="rin", key="{LIMITED_KEY}", quota_share_percent=50}}]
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
    let addr = serve(ciallopa::build_app(state)).await;
    Env {
        base: format!("http://{addr}"),
        cookie: crate::support::root_cookie(&addr).await,
        router,
        calls,
        release_completion,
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
            .header("cookie", &self.cookie)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    async fn complete(&self, key: &str, mode: &str) {
        let r = self.post("/v1/responses", key, MODEL, mode).await;
        assert_eq!(r.status(), 200, "{}", r.text().await.unwrap());
        assert!(r.text().await.unwrap().contains("response.completed"));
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
async fn refresh_retry_usage_cannot_claim_the_rejected_attempts_quota() {
    let e = env(&["a"]).await;
    e.quota("a", 20.);
    e.complete(LIMITED_KEY, "refresh-retry").await;
    assert_eq!(*e.calls.lock().unwrap(), ["acct-a", "acct-a"]);
    let share = e.router.cycle_share_snapshot(&"a".into()).unwrap();
    assert_eq!(share.current_used_pct, 60.);
    assert!(share.keys[0].credits > 0.);
    assert_eq!(share.keys[0].used_pct, 0.);
    assert_eq!(share.unattributed_pct, 40.);
    e.complete(LIMITED_KEY, "usage-only").await;
}

async fn refresh_after_local_spend() -> Env {
    let e = env(&["a"]).await;
    // With a 20% baseline rin has 40 points to spend. It has spent 32.
    e.quota("a", 20.);
    e.router
        .record_key_usage(&"a".into(), "rin", 100., SystemTime::now());
    e.quota("a", 52.);
    let reply: Value = http_client()
        .post(format!("{}/admin/v1/accounts/a/quota-refresh", e.base))
        .header("cookie", &e.cookie)
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["quota"]["primary"]["used_pct"], 60.);
    e
}

#[tokio::test]
async fn manual_refresh_does_not_spend_the_next_keys_headroom() {
    let e = refresh_after_local_spend().await;
    // The first completion used to inherit all eight points and block the second.
    e.complete(LIMITED_KEY, "usage-only").await;
    e.complete(LIMITED_KEY, "usage-only").await;
    let data = e.get_json("/admin/v1/accounts").await;
    let share = &data["accounts"][0]["cycle_share"];
    assert_eq!(share["baseline_used_pct"], 20.);
    assert_eq!(share["current_used_pct"], 60.);
    assert_eq!(share["keys"][0]["used_pct"], 32.);
    assert_eq!(share["unattributed_pct"], 8., "{share}");
    let status = e.get_json("/admin/v1/keys/status").await;
    assert_eq!(status["pool"]["accounts"][0]["remaining_pct"], 40.);
    assert_eq!(status["pool"]["remaining_pct"], json!([40., 40.]));
}

#[tokio::test]
async fn admin_unattributed_uses_high_water_but_remaining_tracks_current() {
    let e = refresh_after_local_spend().await;
    // A small same-cycle correction restores headroom without undoing the
    // previous observation or changing who spent those points.
    e.quota("a", 59.);
    let data = e.get_json("/admin/v1/accounts").await;
    let share = &data["accounts"][0]["cycle_share"];
    assert_eq!(share["current_used_pct"], 59.);
    assert_eq!(share["keys"][0]["used_pct"], 32.);
    let status = e.get_json("/admin/v1/keys/status").await;
    assert_eq!(status["pool"]["accounts"][0]["remaining_pct"], 41.);
    let rin = status["keys"]
        .as_array()
        .unwrap()
        .iter()
        .find(|key| key["label"] == "rin")
        .unwrap();
    assert_eq!(rin["accounts"][0]["remaining_pct"], 41.);
    assert_eq!(share["unattributed_pct"], 8., "{share}");
}

#[tokio::test]
async fn same_attempt_quota_before_completion_settles_to_its_key() {
    for (mode, expected) in [("header", 8.), ("", 50.)] {
        let e = env(&["a"]).await;
        e.quota("a", 20.);
        e.complete(LIMITED_KEY, mode).await;
        let ledger = &e.router.cycle_share_baselines()["a"];
        assert_eq!(ledger.settled_pct["rin"], expected, "{mode}");
        assert_eq!(ledger.pending_pct, 0.);
    }
}

#[tokio::test]
async fn later_completion_cannot_claim_another_inflight_requests_quota() {
    let e = env(&["a"]).await;
    e.quota("a", 20.);
    let first = tokio::time::timeout(
        Duration::from_secs(5),
        e.post("/v1/responses", LIMITED_KEY, MODEL, "held"),
    )
    .await
    .expect("first SSE output");
    assert_eq!(first.status(), 200);
    let ledger = &e.router.cycle_share_baselines()["a"];
    assert_eq!(ledger.high_water_pct, 28.);
    assert_eq!(ledger.pending_pct, 8.);
    let pending = e.get_json("/admin/v1/accounts").await;
    e.complete(KEY, "usage-only").await;
    let before_release = e.router.cycle_share_baselines().remove("a").unwrap();
    e.release_completion.notify_one();
    assert!(first.text().await.unwrap().contains("response.completed"));
    assert_eq!(before_release.settled_pct["admin"], 0.);
    assert_eq!(before_release.pending_pct, 8.);
    let ledger = &e.router.cycle_share_baselines()["a"];
    assert_eq!(ledger.settled_pct["admin"], 0.);
    assert_eq!(ledger.settled_pct["rin"], 8.);
    assert_eq!(ledger.pending_pct, 0.);
    assert_eq!(
        pending["accounts"][0]["cycle_share"]["unattributed_pct"],
        0.
    );
}

#[tokio::test]
async fn subscription_sharing_limit_cools_account_across_models() {
    let e = env(&["a"]).await;
    let first = e.post("/v1/responses", KEY, MODEL, "sharing-limit").await;
    assert_eq!(first.status(), 429);
    let next = e.post("/v1/responses", KEY, "gpt-5.5", "probe").await;
    assert_eq!(next.status(), 429);
    assert_eq!(*e.calls.lock().unwrap(), ["acct-a"]);
    assert!(e.router.cooling_until(&"a".into()).is_some());
    e.usage.shutdown();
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

const CHECKPOINT: &str = "cycle_share_state_v2";
const WEEK: i64 = 10080;
const MONTH: i64 = 43200;

fn quota_events(account: &str, body: &Value, reset: i64) -> Vec<Value> {
    let quota = |pct, minutes, plan| {
        json!({
            "type": "codex.rate_limits",
            "plan_type": plan,
            "rate_limits": {"primary": {"used_percent": pct, "window_minutes": minutes, "reset_at": reset}}
        })
    };
    if body["type"] == "session.update" {
        return vec![];
    }
    let mode = body["instructions"].as_str().unwrap();
    let mut events = Vec::new();
    match mode {
        "switch" if account == "acct-a" => {
            return vec![
                quota(20, MONTH, "pro"),
                json!({"type": "error", "status": 400, "error": {
                    "code": "model_not_found", "subreason": "model_not_in_accessible_catalog",
                    "message": "model is not supported for this account"
                }}),
            ];
        }
        "open" => events.push(quota(0, WEEK, "pro")),
        "sample" => {
            let mut sample = quota(20, WEEK, "pro");
            sample["rate_limits"]["secondary"] = json!({
                "used_percent": 10, "window_minutes": 300, "reset_at": reset,
            });
            events.push(sample);
        }
        "advance" => events.push(quota(90, WEEK, "pro")),
        _ => {}
    }
    let mut response = json!({"id": account});
    if mode == "served" {
        response["model"] = json!(MODEL);
    }
    if !matches!(mode, "switch" | "advance") {
        let input = if mode == "max_output_tokens" || body["generate"] == false {
            1_000_000
        } else {
            10_000
        };
        response["usage"] = json!({"input_tokens": input, "output_tokens": 0});
    }
    let event = match mode {
        "interrupted" | "max_output_tokens" => {
            response["incomplete_details"] = json!({"reason": mode});
            "response.incomplete"
        }
        _ => "response.completed",
    };
    events.push(json!({"type": event, "response": response}));
    events
}

type ReplayLog = Arc<Mutex<Vec<(String, &'static str)>>>;
use crate::support::Ws as ClientWs;
struct ReplayFixture {
    config: Config,
    calls: ReplayLog,
    _dir: tempfile::TempDir,
}

impl ReplayFixture {
    async fn new() -> Self {
        let calls: ReplayLog = Default::default();
        let (http_calls, ws_calls) = (calls.clone(), calls.clone());
        let reset = ciallopa_usage::now_ms() / 1000 + 3600;
        let upstream = Router::new().route(
            "/backend-api/codex/responses",
            post(move |h: HeaderMap, Json(body): Json<Value>| async move {
                let account = h["chatgpt-account-id"].to_str().unwrap();
                http_calls.lock().unwrap().push((account.into(), "http"));
                sse(&quota_events(account, &body, reset))
            })
            .get(move |h: HeaderMap, upgrade: WebSocketUpgrade| {
                let calls = ws_calls.clone();
                async move {
                    let account = h["chatgpt-account-id"].to_str().unwrap().to_owned();
                    calls.lock().unwrap().push((account.clone(), "handshake"));
                    let on_b = account == "acct-b";
                    let mut response = upgrade.on_upgrade(move |mut socket| async move {
                        while let Some(Ok(axum::extract::ws::Message::Text(text))) =
                            socket.recv().await
                        {
                            calls.lock().unwrap().push((account.clone(), "turn"));
                            let body = serde_json::from_str(&text).unwrap();
                            for event in quota_events(&account, &body, reset) {
                                if socket
                                    .send(axum::extract::ws::Message::text(event.to_string()))
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                            }
                        }
                    });
                    if on_b {
                        let headers = response.headers_mut();
                        headers.insert("x-codex-plan-type", "pro".parse().unwrap());
                        headers.insert("x-codex-primary-used-percent", "20".parse().unwrap());
                        headers.insert(
                            "x-codex-primary-window-minutes",
                            WEEK.to_string().parse().unwrap(),
                        );
                        headers.insert(
                            "x-codex-primary-reset-at",
                            reset.to_string().parse().unwrap(),
                        );
                    }
                    response
                }
            }),
        );
        let upstream = serve(upstream).await;
        let dir = tempfile::tempdir().unwrap();
        let config = Config::parse(&format!(
            r#"
upstream = "http://{upstream}/backend-api"
api_keys = [{{label="illya", key="{KEY}"}}, {{label="rin", key="{LIMITED_KEY}", quota_share_percent=50}}]
[routing]
quota_avoid_threshold = 0.0
cooldown_wait_secs = 0
[upstream_opts]
compress_requests = false
[usage]
path = "{}"
[ui]
quota_refresh_mins = 0
reset_credits_refresh_mins = 0
"#,
            dir.path().join("usage.db").display()
        )).unwrap();
        Self {
            config,
            calls,
            _dir: dir,
        }
    }

    async fn start(&self, hydrate: bool) -> ReplayProxy {
        let accounts = Store::new(&["a", "b"]);
        accounts.update(|accounts| {
            accounts[0].priority = 5;
            accounts[1].priority = 3;
            for account in accounts {
                account.plan_type = Some("pro".into());
            }
        });
        ReplayProxy::start(&self.config, Arc::new(accounts), hydrate).await
    }

    fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(&self.config.usage.path).unwrap()
    }
}

struct ReplayProxy {
    addr: std::net::SocketAddr,
    cookie: String,
    router: Arc<CpaRouter>,
    usage: Arc<ciallopa_usage::Recorder>,
    state: ciallopa_forward::AppState,
    server: tokio::task::JoinHandle<()>,
}

impl ReplayProxy {
    async fn start(config: &Config, accounts: Arc<Store>, hydrate: bool) -> Self {
        let router = Arc::new(CpaRouter::new(config.routing.clone()));
        let usage = ciallopa_usage::Recorder::open(&config.usage).unwrap();
        let state = proxy_state(
            config.clone(),
            accounts,
            router.clone(),
            Some(usage.clone()),
        );
        if hydrate {
            ciallopa::hydrate_cycle_shares(&state).await;
        }
        let app = ciallopa::build_app(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });
        ReplayProxy {
            addr,
            cookie: crate::support::root_cookie(addr).await,
            router,
            usage,
            state,
            server,
        }
    }

    async fn post(&self, key: &str, model: &str, mode: &str, tier: &str) -> reqwest::Response {
        http_client()
            .post(format!("http://{}/v1/responses", self.addr))
            .bearer_auth(key)
            .json(&json!({"model": model, "instructions": mode, "service_tier": tier, "stream": true}))
            .send().await.unwrap()
    }

    async fn dial(&self, key: &str) -> Result<ClientWs, WsError> {
        crate::support::dial_ws(&self.addr.to_string(), key, &[])
            .await
            .map(|(ws, _)| ws)
    }

    async fn flush(&self) {
        assert_eq!(
            self.state
                .upstream
                .drain
                .wait_idle(Duration::from_secs(5))
                .await,
            0
        );
        self.usage.flush_blocking().unwrap();
    }

    async fn shutdown(self) {
        self.state.upstream.drain.start();
        self.flush().await;
        self.server.abort();
        assert!(self.server.await.unwrap_err().is_cancelled());
        self.usage.shutdown();
    }
}

async fn ws_event(ws: &mut ClientWs, model: &str, mode: &str, generate: bool) -> Value {
    ws_request(
        ws,
        json!({
            "type": "response.create", "model": model, "instructions": mode, "generate": generate
        }),
    )
    .await
}

async fn ws_request(ws: &mut ClientWs, body: Value) -> Value {
    ws.send(Message::text(body.to_string())).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let message = ws.next().await.unwrap().unwrap();
            let event: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
            if event["type"] != "codex.rate_limits" {
                return event;
            }
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn switched_ws_and_sse_requests_keep_quota_observations_on_their_own_accounts() {
    let fixture = ReplayFixture::new().await;
    let e = fixture.start(false).await;
    let mut ws = e.dial(LIMITED_KEY).await.unwrap();
    let switched = ws_event(&mut ws, MODEL, "switch", true).await;
    assert_eq!(switched["response"]["id"], "acct-b", "{switched}");
    ws.close(None).await.unwrap();
    let http = e.post(LIMITED_KEY, "gpt-6-luna", "switch", "default").await;
    assert_eq!(http.status(), 200);
    let body = http.text().await.unwrap();
    assert!(
        body.contains("response.completed") && body.contains("acct-b"),
        "{body}"
    );
    assert_eq!(
        *fixture.calls.lock().unwrap(),
        [
            ("acct-a", "handshake"),
            ("acct-a", "turn"),
            ("acct-b", "handshake"),
            ("acct-b", "turn"),
            ("acct-a", "http"),
            ("acct-b", "http")
        ]
        .map(|(a, event)| (a.to_string(), event))
    );
    assert_eq!(
        e.router
            .cycle_share_snapshot(&"a".into())
            .unwrap()
            .window_minutes,
        MONTH as u32
    );
    assert_eq!(
        e.router
            .cycle_share_snapshot(&"b".into())
            .unwrap()
            .window_minutes,
        WEEK as u32
    );

    e.flush().await;
    let db = fixture.db();
    let b = "b";
    let mut sql = db
        .prepare(
            "SELECT q.p_win, q.s_win, r.id FROM quota_obs q JOIN labels a ON a.id=q.account
         LEFT JOIN requests r ON r.id=q.id WHERE a.name=?1",
        )
        .unwrap();
    let observed = sql
        .query_map([&b], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, Option<i64>>(2)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    // B's only observation is its standalone 101 quota; neither switched request owns it.
    assert_eq!(observed, [(WEEK, None, None)]);
    let requests: i64 = db
        .query_row(
            "SELECT count(*) FROM requests r JOIN labels a ON a.id=r.account WHERE a.name=?1",
            [&b],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(requests, 2);
    e.shutdown().await;
}

#[tokio::test]
async fn ws_redial_baseline_and_http_first_weight_survive_one_millisecond_replay_boundary() {
    let fixture = ReplayFixture::new().await;
    let e = fixture.start(false).await;
    let mut ws = e.dial(LIMITED_KEY).await.unwrap();
    let switched = ws_event(&mut ws, MODEL, "switch", true).await;
    assert_eq!(switched["response"]["id"], "acct-b", "{switched}");
    ws.close(None).await.unwrap();
    e.flush().await;

    let id = "b".to_owned();
    let baseline = &e.router.cycle_share_baselines()[&id];
    assert_eq!(baseline.baseline_used_pct, 20.0);
    assert!(baseline.interval_weights.is_empty());
    let initial_checkpoint = e.usage.kv_get(CHECKPOINT).unwrap().unwrap();
    let read_handshake = |db: &rusqlite::Connection| -> (i64, i64, f64) {
        db.query_row(
            "SELECT q.attempt_at_ms, q.p_win, q.p_pct FROM quota_obs q
             JOIN labels a ON a.id=q.account LEFT JOIN requests r ON r.id=q.id
             WHERE a.name=?1 AND r.id IS NULL",
            [&id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap()
    };
    assert_eq!(
        read_handshake(&fixture.db()),
        (baseline.baseline_started_ms, WEEK, 20.0)
    );
    let ws_sent: i64 = fixture.db().query_row(
        "SELECT r.attempt_at_ms FROM requests r JOIN labels a ON a.id=r.account WHERE a.name=?1",
        [&id],
        |row| row.get(0),
    ).unwrap();
    assert!(ws_sent >= baseline.baseline_started_ms);

    let http = e.post(LIMITED_KEY, MODEL, "sample", "priority").await;
    assert_eq!(http.status(), 200);
    assert!(http.text().await.unwrap().contains("acct-b"));
    e.flush().await;
    let before = e.router.cycle_share_snapshot(&id).unwrap();
    let live = &e.router.cycle_share_baselines()[&id];
    assert_eq!(live.interval_weights, [("rin".into(), 4.0 / 3.0)].into());
    let (request, at, observed): (i64, i64, i64) = fixture
        .db()
        .query_row(
            "SELECT r.id, r.attempt_at_ms, q.attempt_at_ms FROM requests r
         JOIN quota_obs q ON q.id=r.id JOIN labels a ON a.id=r.account WHERE a.name=?1",
            [&id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(at, observed);
    assert_eq!(Some(at), live.checkpoint_at_ms);
    assert!(at >= baseline.baseline_started_ms);
    e.shutdown().await;

    let boundary = baseline.baseline_started_ms + 1;
    {
        let mut db = fixture.db();
        let tx = db.transaction().unwrap();
        // Replay the observed HTTP completion immediately after the persisted WS
        // baseline. Pin the gap so socket scheduling cannot change the boundary.
        assert_eq!(
            tx.execute(
                "UPDATE kv SET v=?1 WHERE k=?2",
                (&initial_checkpoint, CHECKPOINT)
            )
            .unwrap(),
            1
        );
        assert_eq!(
            tx.execute(
                "UPDATE requests SET attempt_at_ms=?1 WHERE id=?2",
                (boundary, request)
            )
            .unwrap(),
            1
        );
        assert_eq!(
            tx.execute(
                "UPDATE quota_obs SET attempt_at_ms=?1 WHERE id=?2",
                (boundary, request)
            )
            .unwrap(),
            1
        );
        tx.commit().unwrap();
    }
    let restarted = fixture.start(true).await;
    assert_eq!(
        read_handshake(&fixture.db()),
        (baseline.baseline_started_ms, WEEK, 20.0)
    );
    assert_eq!(restarted.router.cycle_share_snapshot(&id).unwrap(), before);
    let restored = &restarted.router.cycle_share_baselines()[&id];
    assert_eq!(restored.checkpoint_at_ms, Some(boundary));
    assert_eq!(restored.checkpoint_usage_count, 1);
    assert_eq!(restored.interval_weights, live.interval_weights);
    restarted.shutdown().await;
}

#[tokio::test]
async fn ws_unknown_event_needs_a_terminal_response_to_record_usage() {
    let fixture = ReplayFixture::new().await;
    let e = fixture.start(false).await;
    let mut ws = e.dial(KEY).await.unwrap();
    let response = ws_request(
        &mut ws,
        json!({"type":"vendor.turn","instructions":"open","model":MODEL}),
    )
    .await;
    assert_eq!(response["type"], "response.completed");
    ws.send(Message::text(
        r#"{"type":"session.update","note":"response.create"}"#,
    ))
    .await
    .unwrap();
    ws.close(None).await.unwrap();
    let live = e.router.cycle_share_baselines();
    e.shutdown().await;
    let (count, id): (i64, Option<i64>) = fixture
        .db()
        .query_row("SELECT count(*), max(id) FROM requests", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(count, 1);
    assert_eq!(live["a"].checkpoint_usage_ids, [id.unwrap()]);
    assert_eq!(live["a"].key_credits["illya"], 2.0 / 3.0);
}

#[tokio::test]
async fn ws_append_matches_requests_rollup_and_replayed_credits() {
    let fixture = ReplayFixture::new().await;
    let e = fixture.start(false).await;
    let mut ws = e.dial(KEY).await.unwrap();
    assert_eq!(
        ws_event(&mut ws, MODEL, "open", false).await["type"],
        "response.completed"
    );
    e.usage.flush_blocking().unwrap();
    let checkpoint = e.usage.kv_get(CHECKPOINT).unwrap().unwrap();

    ws.send(Message::text(
        r#"{"type":"session.update","model":"ignored"}"#,
    ))
    .await
    .unwrap();
    for body in [
        json!({"type":"response.append","instructions":"normal"}),
        json!({"type":"response.append","instructions":"served","model":"requested","service_tier":"priority"}),
    ] {
        assert_eq!(
            ws_request(&mut ws, body).await["type"],
            "response.completed"
        );
    }
    ws.close(None).await.unwrap();
    let live = &e.router.cycle_share_baselines()["a"];
    e.shutdown().await;
    let db = fixture.db();
    let rows = db
        .prepare(
            "SELECT r.id, r.attempt_at_ms, m.name, resp.name FROM requests r
         LEFT JOIN labels m ON m.id=r.model LEFT JOIN labels resp ON resp.id=r.resp_model
         WHERE r.outcome=0 ORDER BY r.id",
        )
        .unwrap()
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0].2, MODEL);
    assert_eq!(rows[0].3, None);
    assert_eq!(rows[1].2, "requested");
    assert_eq!(rows[1].3.as_deref(), Some(MODEL));
    assert_eq!(live.checkpoint_at_ms, Some(rows[1].1));
    assert_eq!(live.checkpoint_usage_ids.last(), Some(&rows[1].0));
    assert_eq!(live.key_credits["illya"], 2.0);
    let totals: (i64, i64) = db
        .query_row(
            "SELECT sum(req_count),sum(in_tok) FROM hourly_rollup WHERE prewarm=0",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(totals, (2, 20_000));

    // Force hydration to reconstruct both appends from SQL, not the final checkpoint.
    db.execute("UPDATE kv SET v=?1 WHERE k=?2", (&checkpoint, CHECKPOINT))
        .unwrap();
    let restarted = fixture.start(true).await;
    assert_eq!(
        restarted.router.cycle_share_baselines()["a"].key_credits,
        live.key_credits
    );
    restarted.shutdown().await;
}

#[tokio::test]
async fn mixed_two_key_traffic_preserves_attribution_and_429s_after_full_restart() {
    let fixture = ReplayFixture::new().await;
    let e = fixture.start(false).await;
    let open = e.post(LIMITED_KEY, MODEL, "open", "default").await;
    assert_eq!(open.status(), 200);
    assert!(open.text().await.unwrap().contains("acct-a"));
    let mut rin = e.dial(LIMITED_KEY).await.unwrap();
    let mut illya = e.dial(KEY).await.unwrap();

    let normal = ws_event(&mut illya, MODEL, "normal", true).await;
    assert_eq!(normal["response"]["id"], "acct-a");
    let prewarm = ws_event(&mut illya, MODEL, "normal", false).await;
    assert_eq!(prewarm["response"]["usage"]["input_tokens"], 1_000_000);
    let interrupted = e.post(LIMITED_KEY, MODEL, "interrupted", "priority").await;
    assert_eq!(interrupted.status(), 200);
    let body = interrupted.text().await.unwrap();
    assert!(
        body.contains("response.incomplete") && body.contains("interrupted"),
        "{body}"
    );
    let incomplete = ws_event(&mut illya, MODEL, "max_output_tokens", true).await;
    assert_eq!(incomplete["type"], "response.incomplete");
    assert_eq!(
        incomplete["response"]["incomplete_details"]["reason"],
        "max_output_tokens"
    );
    assert_eq!(
        ws_event(&mut illya, MODEL, "advance", true).await["response"]["id"],
        "acct-a"
    );

    // A's 90 points follow 2 included credits from rin and 2/3 from illya. The
    // high-token prewarm and non-interrupted incomplete contribute zero.
    let a = e.router.cycle_share_snapshot(&"a".into()).unwrap();
    assert_eq!(a.current_used_pct, 90.0);
    assert_eq!(a.keys[1].credits, 2.0);
    assert_eq!(
        a.keys
            .iter()
            .map(|key| (key.label.as_str(), key.used_pct))
            .collect::<Vec<_>>(),
        [("illya", 22.5), ("rin", 67.5)]
    );

    let switched = ws_event(&mut rin, MODEL, "normal", true).await;
    assert_eq!(switched["response"]["id"], "acct-b", "{switched}");
    let advance = e.post(LIMITED_KEY, MODEL, "advance", "default").await;
    assert_eq!(advance.status(), 200);
    assert!(advance.text().await.unwrap().contains("acct-b"));
    let b = e.router.cycle_share_snapshot(&"b".into()).unwrap();
    assert_eq!(b.baseline_used_pct, 20.0);
    assert_eq!(b.current_used_pct, 90.0);
    assert_eq!(b.keys.len(), 1);
    assert_eq!(b.keys[0].label, "rin");
    assert_eq!(b.keys[0].used_pct, 70.0);
    let blocked = ws_event(&mut rin, MODEL, "normal", true).await;
    assert_eq!(blocked["status"], 429);
    assert_eq!(blocked["error"]["code"], CAP);
    assert!(blocked["headers"]["retry-after"].is_null());
    assert!(blocked["headers"]["retry-after-ms"].is_null());
    rin.close(None).await.unwrap();
    illya.close(None).await.unwrap();

    async fn check_enforcement(e: &ReplayProxy, calls: &ReplayLog) {
        let previous = calls.lock().unwrap().len();
        assert_cap(e.post(LIMITED_KEY, MODEL, "normal", "default").await).await;
        let Err(WsError::Http(response)) = e.dial(LIMITED_KEY).await else {
            panic!("exhausted key reached an upstream");
        };
        assert_eq!(response.status(), 429);
        assert!(!response.headers().contains_key("retry-after"));
        assert!(!response.headers().contains_key("retry-after-ms"));
        let body: Value = serde_json::from_slice(response.body().as_ref().unwrap()).unwrap();
        assert_eq!(body["error"]["code"], CAP);
        assert_eq!(calls.lock().unwrap().len(), previous);
        let unlimited = e.post(KEY, MODEL, "normal", "default").await;
        assert_eq!(unlimited.status(), 200);
        assert!(unlimited
            .text()
            .await
            .unwrap()
            .contains("response.completed"));
    }
    check_enforcement(&e, &fixture.calls).await;
    // The final unlimited request records credits without advancing the quota.
    let before = ["a", "b"].map(|id| (id, e.router.cycle_share_snapshot(&id.into()).unwrap()));
    e.shutdown().await;
    let restarted = fixture.start(true).await;
    for (id, expected) in before {
        assert_eq!(
            restarted.router.cycle_share_snapshot(&id.into()).unwrap(),
            expected
        );
    }
    check_enforcement(&restarted, &fixture.calls).await;
    restarted.shutdown().await;
}

mod edges {
    //! Cases requiring no recorder or a deliberately frozen pre-request checkpoint.
    use super::{http_client, proxy_state, serve, Store};
    use axum::{
        extract::ws::{Message, WebSocketUpgrade},
        response::{IntoResponse, Response},
        routing::{get, post},
        Json, Router,
    };
    use ciallopa_core::{Config, CycleShareEvent, QuotaSnapshot, QuotaWindow, Router as _};
    use ciallopa_forward::{AppState, ClientKey};
    use ciallopa_routing::CpaRouter;
    use futures::{SinkExt, StreamExt};
    use http::HeaderMap;
    use serde_json::{json, Value};
    use std::{
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
        time::{Duration, SystemTime},
    };
    use tokio_tungstenite::{connect_async, tungstenite::Message as Frame};

    use super::limits;

    fn replay_events(first: bool, done: Value) -> Vec<Value> {
        if first {
            vec![
                limits(60),
                json!({"type":"error","error":{"code":"server_is_overloaded",
                    "type":"service_unavailable_error"},"headers":{"retry-after":"0.01"}}),
            ]
        } else {
            vec![done]
        }
    }

    fn scenario(mode: &str) -> Option<Vec<Value>> {
        let created = json!({"type":"response.created","response":{"model":"gpt-6.2-astra","service_tier":"priority"}});
        let usage = json!({"input_tokens":100,"output_tokens":25});
        Some(match mode {
            "model_not_found" | "usage_limit_reached" | "server_is_overloaded" => vec![
                json!({"type":"response.output_text.delta","delta":"first"}),
                json!({"type":"response.failed","response":{"error":{"code":mode}}}),
            ],
            "interrupted" | "max_output_tokens" | "content_filter" => vec![
                created,
                json!({"type":"response.incomplete","response":{"incomplete_details":{"reason":mode},"usage":usage}}),
            ],
            _ => return None,
        })
    }

    async fn upstream(
        h: HeaderMap,
        axum::Extension(hits): axum::Extension<Arc<AtomicUsize>>,
    ) -> Response {
        let attempt = hits.fetch_add(1, Ordering::Relaxed);
        let id = h["chatgpt-account-id"]
            .to_str()
            .unwrap()
            .trim_start_matches("acct-");
        let mode = h
            .get("x-test-mode")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        let content = json!({"type":"response.output_text.delta","delta":"result"});
        let usage = json!({"input_tokens":100,"output_tokens":25});
        if mode == "retry-quota" {
            let done = json!({"type":"response.completed","response":{"usage":usage}});
            return super::sse(&replay_events(attempt == 0, done));
        }
        if mode == "rounding" {
            // At 200 credits per million these alternate between 26.82 and 9.18.
            let input = if attempt.is_multiple_of(2) {
                134_100
            } else {
                45_900
            };
            return super::sse(&[
                limits(11 + attempt as u8),
                json!({"type":"response.completed","response":{"usage":{"input_tokens":input}}}),
            ]);
        }
        if id == "a" && matches!(mode, "refresh" | "overload") {
            let (status, code) = if mode == "refresh" {
                (http::StatusCode::UNAUTHORIZED, "unauthorized")
            } else {
                (
                    http::StatusCode::SERVICE_UNAVAILABLE,
                    "server_is_overloaded",
                )
            };
            return (
                status,
                [
                    ("x-codex-primary-used-percent", "100"),
                    ("x-codex-primary-window-minutes", "300"),
                    ("x-codex-primary-reset-after-seconds", "3600"),
                    ("retry-after", "0.01"),
                ],
                Json(json!({"error":{"code":code}})),
            )
                .into_response();
        }
        if mode.starts_with("native-") {
            if mode.starts_with("native-switch") && id == "a" {
                return (
                    http::StatusCode::BAD_REQUEST,
                    Json(json!({"error":{
                        "code":"model_not_found","subreason":"model_not_in_accessible_catalog",
                        "message":"model is not supported for this account"
                    }})),
                )
                    .into_response();
            }
            let usage = |output| {
                json!({"input_tokens":1000,"output_tokens":output,
                "input_tokens_details":{"image_tokens":400,"cached_tokens":200,
                    "cached_tokens_details":{"image_tokens":100}}})
            };
            let done = |n| {
                json!({"type":"image_generation.completed","b64_json":"YQ==",
                "model":"gpt-image-2","usage":usage(n)})
            };
            return match mode {
                "native-json" => Json(json!({
                    "model":"gpt-image-2", "data":[{"url":"https://example.test/a"}],
                    "usage":usage(100)
                }))
                .into_response(),
                "native-switch-missing" => Json(json!({})).into_response(),
                "native-json-no-usage" | "native-switch-json" => {
                    Json(json!({"data":[{"b64_json":"YQ=="}]})).into_response()
                }
                "native-no-usage" => {
                    super::sse(&[json!({"type":"image_generation.completed","b64_json":"YQ=="})])
                }
                "native-missing" => Json(json!({
                    "data":[{"b64_json":" "}],"usage":usage(100)
                }))
                .into_response(),
                "native-conflict" => super::sse(&[done(150), done(100)]),
                "native-error" => {
                    super::sse(&[done(100), json!({"type":"error","message":"late failure"})])
                }
                "native-switch-error" => {
                    super::sse(&[json!({"type":"error","message":"no content"})])
                }
                "native-truncated" => (
                    [("content-type", "text/event-stream")],
                    format!("data: {}\n\ndata: {{", done(100)),
                )
                    .into_response(),
                "native-multi" | "native-switch" => super::sse(&[done(50), done(100), done(100)]),
                _ => panic!("unknown image mode {mode}"),
            };
        }
        if mode == "json" {
            return Json(json!({"usage":usage})).into_response();
        }
        let data = scenario(mode).unwrap_or_else(|| match mode {
            "image" => {
                vec![json!({"type":"image_generation.completed","usage":usage,"b64_json":"YQ=="})]
            }
            _ => vec![
                content,
                limits(60),
                json!({"type":"response.completed","response":{"usage":usage}}),
            ],
        });
        super::sse(&data)
    }

    // Preserve duplicates and escaping on the wire, including a fake terminal
    // event inside the delta. Serializing a Value here would erase both cases.
    fn wire_events(kind: &str) -> [String; 3] {
        let usage = r#""output_tokens_details":{"reasoning_tokens":11},"output_tokens":100000,"input_tokens_details":{"cache_write_tokens":100000,"cached_tokens":200000},"input_tokens":1000000"#;
        let metadata = match kind {
            "done" => {
                format!(r#""service_tier":"default","tool_usage":{{"image_gen":{{{usage}}}}}"#)
            }
            "completed" => format!(
                r#""model":"wrong","model":"gpt-6.2-s\u006fl","service_tier":"auto","reasoning":{{"effort":"high"}},"usage":{{"input_tokens":1,{usage}}}"#
            ),
            "incomplete" => {
                format!(r#""incomplete_details":{{"reason":"content_filter"}},"usage":{{{usage}}}"#)
            }
            _ => unreachable!(),
        };
        let duplicate = if kind == "completed" {
            r#""type":"response.queued","#
        } else {
            ""
        };
        let body = r#"abc\"\\\n"#.repeat(32_768);
        [
            r#"{"response":{"model":"gpt-6.2-astra","service_tier":"priority","reasoning":{"effort":"medium"}},"type":"response.cre\u0061ted"}"#.into(),
            r#"{"delta":"{\"type\":\"response.completed\"}","extra":{"type":"response.failed","error":{"code":"usage_limit_reached"}},"type":"response.output_text.delta"}"#.into(),
            format!(r#"{{{duplicate}"response":{{"output":[{{"text":"{body}"}}],{metadata}}},"unknown":[true,null],"type":"response.{kind}"}}"#),
        ]
    }

    async fn ws(
        h: HeaderMap,
        upgrade: WebSocketUpgrade,
        axum::Extension(hits): axum::Extension<Arc<AtomicUsize>>,
    ) -> Response {
        let id = h["chatgpt-account-id"]
            .to_str()
            .unwrap()
            .trim_start_matches("acct-")
            .to_string();
        let full = id == "full";
        let mut response = upgrade.on_upgrade(move |mut socket| async move {
            while let Some(Ok(Message::Text(text))) = socket.recv().await {
                let first = hits.fetch_add(1, Ordering::Relaxed) == 0;
                let request: Value = serde_json::from_str(&text).expect("turn");
                if let Some(kind) = request["wire"].as_str() {
                    for frame in wire_events(kind) {
                        socket.send(Message::Text(frame.into())).await.unwrap();
                    }
                    continue;
                }
                let mode = request["model"].as_str().unwrap_or_default();
                let done = json!({"type":"response.completed","response":{"id":id,"usage":{"output_tokens":50}}});
                let events = match mode {
                    "retry-quota" => replay_events(first, done),
                    _ => scenario(mode).unwrap_or_else(|| vec![limits(60),done]),
                };
                for v in events {
                    if socket.send(Message::Text(v.to_string().into())).await.is_err() { return; }
                }
            }
        });
        if full {
            let headers = response.headers_mut();
            headers.insert(
                "x-codex-primary-used-percent",
                "100".parse().expect("value"),
            );
            headers.insert(
                "x-codex-primary-window-minutes",
                "10080".parse().expect("value"),
            );
            headers.insert(
                "x-codex-primary-reset-after-seconds",
                "3600".parse().expect("value"),
            );
        }
        response
    }

    struct Env {
        addr: String,
        app: Router,
        state: AppState,
        _dir: tempfile::TempDir,
        hits: Arc<AtomicUsize>,
    }
    impl Env {
        fn observe(&self, id: &str, pct: f64) {
            let now = SystemTime::now();
            self.state.router.observe_quota(
                &id.to_owned(),
                &QuotaSnapshot {
                    primary: Some(QuotaWindow {
                        window_minutes: Some(10080),
                        resets_at: Some(now + Duration::from_secs(3600)),
                        used_percent: pct,
                    }),
                    ..Default::default()
                },
                now,
            );
        }
        async fn new(ids: &[&str]) -> Self {
            Self::configured(ids, false).await
        }
        async fn configured(ids: &[&str], record: bool) -> Self {
            let hits = Arc::new(AtomicUsize::new(0));
            let backend = serve(
                Router::new()
                    .route("/codex/responses", post(upstream).get(ws))
                    .route("/codex/images/generations", post(upstream))
                    .route("/codex/responses/compact", post(upstream))
                    .route(
                        "/codex/models",
                        get(|| async { Json(json!({"models":[{"slug":"m"}]})) }),
                    )
                    .route("/wham/usage", get(|| async { "usage" }))
                    .layer(axum::Extension(hits.clone())),
            )
            .await;
            let mut cfg = Config::parse(
                "api_keys=[{label='rin',key='sk-forward-test-key',quota_share_percent=50}]",
            )
            .expect("config");
            cfg.upstream = format!("http://{backend}");
            cfg.usage.enabled = record;
            let dir = tempfile::tempdir().unwrap();
            cfg.usage.path = dir.path().join("usage.db");
            let usage = record.then(|| {
                let recorder =
                    ciallopa_usage::Recorder::open_as(&cfg.usage, "test").expect("open recorder");
                // Force monotonic IDs ahead of wall time. Legacy id + prep cannot pass as attempt_at_ms.
                recorder.ids.next_at(ciallopa_usage::now_ms() + 60_000);
                // Freeze a pre-request checkpoint so reads exercise SQL replay of the entire tail.
                let before = Arc::new(CpaRouter::new(cfg.routing.clone()));
                for id in ids {
                    before.reset_account_quota(
                        &id.to_string(),
                        SystemTime::now() - Duration::from_secs(1),
                    );
                }
                recorder.track_cycle_share_baselines(before);
                recorder
            });
            let key_digest = cfg.keys()[0].key_digest;
            let router = Arc::new(CpaRouter::new(cfg.routing.clone()));
            let state = proxy_state(cfg, Arc::new(Store::new(ids)), router, usage);
            let app = ciallopa_forward::routes(state.clone()).layer(axum::Extension(ClientKey {
                label: "rin".into(),
                key_digest,
                quota_share_percent: Some(50),
                allowed_accounts: None,
            }));
            let addr = serve(app.clone()).await;
            let env = Self {
                addr,
                app,
                state,
                _dir: dir,
                hits,
            };
            for id in ids {
                env.observe(id, 0.);
            }
            env
        }

        async fn replay(&self, id: &str) -> Vec<CycleShareEvent> {
            let db = self.state.usage.as_ref().expect("recorder enabled");
            tokio::time::timeout(Duration::from_secs(5), async {
                while db.stats().accepted == 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("request submitted");
            db.flush_blocking().expect("flush recorder");
            assert_eq!(db.stats().write_errors, 0);
            db.load_cycle_shares([id.to_string()])
                .await
                .expect("load cycle shares")
                .pop()
                .expect("account checkpoint")
                .1
                .events
        }
        async fn post(&self, path: &str, model: &str, mode: &str) -> reqwest::Response {
            http_client()
                .post(format!("http://{}{path}", self.addr))
                .header("x-test-mode", mode)
                .json(&json!({"model":model,"prompt":"x"}))
                .send()
                .await
                .expect("post")
        }
        fn ws_url(&self) -> String {
            format!("ws://{}/v1/responses", self.addr)
        }
    }

    impl Drop for Env {
        fn drop(&mut self) {
            if let Some(db) = &self.state.usage {
                db.shutdown();
            }
        }
    }

    fn assert_cap(body: &Value) {
        assert_eq!(body["error"]["code"], "api_key_spend_limit_exceeded");
        assert_eq!(body["error"]["type"], "api_key_spend_limit_exceeded");
    }

    const IMAGES: &str = "/v1/images/generations";

    #[tokio::test]
    async fn native_image_weights_match_sql_replay_with_and_without_recorder() {
        // Fresh/cached text = 500/100, fresh/cached image = 300/100, output = 100.
        // Conflicting snapshots use 800*50 + 200*5 + 100*200 per million.
        for (mode, expected) in [
            ("native-json", 0.205625),
            ("native-multi", 0.205625),
            ("native-conflict", 0.061),
        ] {
            for record in [true, false] {
                let e = Env::configured(&["a"], record).await;
                let r = e.post(IMAGES, "alias", mode).await;
                assert_eq!(r.status(), 200);
                assert!(!r.headers().contains_key("content-length"));
                r.bytes().await.unwrap();
                let live = &e.state.router.cycle_share_baselines()["a"];
                assert_eq!(live.interval_weights["rin"], expected, "{mode}");
                if record {
                    // Reopen the file with a fresh recorder and router. The frozen
                    // pre-request checkpoint forces SQL replay instead of a cache hit.
                    e.state.usage.as_ref().unwrap().shutdown();
                    let db =
                        ciallopa_usage::Recorder::open_as(&e.state.config.load().usage, "test")
                            .unwrap();
                    if mode != "native-conflict" {
                        let rows = db
                            .recent(ciallopa_usage::RecentQuery {
                                limit: 1,
                                ..Default::default()
                            })
                            .await
                            .unwrap();
                        let split = rows[0].image_usage.unwrap();
                        assert_eq!(
                            (split.input, split.cached, split.output),
                            (Some(400), Some(100), Some(100))
                        );
                    }
                    let (_, hydration) = db
                        .load_cycle_shares(["a".to_owned()])
                        .await
                        .unwrap()
                        .pop()
                        .unwrap();
                    let events = &hydration.events;
                    let [CycleShareEvent::Usage {
                        weight, sent_at, ..
                    }] = events.as_slice()
                    else {
                        panic!("{events:?}")
                    };
                    assert_eq!(*weight, expected, "{mode}");
                    assert_eq!(
                        live.checkpoint_at_ms,
                        Some(
                            sent_at
                                .duration_since(SystemTime::UNIX_EPOCH)
                                .unwrap()
                                .as_millis() as i64
                        )
                    );
                    let restored = CpaRouter::new(Default::default());
                    restored.hydrate_cycle_share(&"a".into(), hydration);
                    let after = &restored.cycle_share_baselines()["a"];
                    assert_eq!(after.interval_weights, live.interval_weights);
                    assert_eq!(after.key_credits, live.key_credits);
                    db.shutdown();
                }
            }
        }
    }

    #[tokio::test]
    async fn missing_images_and_late_stream_errors_cannot_settle() {
        for (mode, error) in [
            ("native-missing", "image_output_missing"),
            ("native-error", "upstream_error_event"),
            ("native-truncated", "stream_truncated"),
        ] {
            let e = Env::configured(&["a"], true).await;
            let r = e.post(IMAGES, "gpt-image-2", mode).await;
            assert_eq!(r.status(), 200);
            r.bytes().await.unwrap();
            e.assert_unsettled(error).await;
        }
    }

    impl Env {
        async fn assert_unsettled(&self, error: &str) {
            assert!(self.replay("a").await.is_empty());
            assert!(self.state.router.cycle_share_baselines()["a"]
                .interval_weights
                .is_empty());
            let rows = self
                .state
                .usage
                .as_ref()
                .unwrap()
                .recent(ciallopa_usage::RecentQuery {
                    limit: 2,
                    ..Default::default()
                })
                .await
                .unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].error.as_deref(), Some(error));
            assert_eq!((rows[0].input_tokens, rows[0].output_tokens), (None, None));
        }
    }

    #[tokio::test]
    async fn image_responses_confirm_deferred_rejections_only_on_content() {
        for (mode, success) in [
            ("native-switch", true),
            ("native-switch-error", false),
            ("native-switch-missing", false),
            ("native-switch-json", true),
        ] {
            let e = Env::new(&["a", "b"]).await;
            let r = e.post(IMAGES, "gpt-image-2", mode).await;
            assert_eq!(r.status(), 200);
            r.bytes().await.unwrap();
            assert_eq!(e.hits.load(Ordering::Relaxed), 2);
            let router = &e.state.router;
            let cooldown = router.model_cooling_until(&"a".into(), "gpt-image-2");
            assert_eq!(
                (
                    router.is_known_supporter(&"b".into(), "gpt-image-2"),
                    cooldown.is_some()
                ),
                (success, success),
                "{mode}"
            );
            if let Some(until) = cooldown {
                let remaining = until.duration_since(SystemTime::now()).unwrap().as_secs();
                assert!((11 * 3600..=12 * 3600).contains(&remaining));
            }
        }
    }

    #[tokio::test]
    async fn unconsumed_image_bodies_cancel_on_drop_and_force() {
        use tower::ServiceExt;
        for mode in [
            "native-no-usage",
            "native-json-no-usage",
            "native-json",
            "native-multi",
        ] {
            for force in [false, true] {
                let e = Env::configured(&["a"], true).await;
                let req = http::Request::post(IMAGES)
                    .header("x-test-mode", mode)
                    .body(axum::body::Body::from(r#"{"model":"gpt-image-2"}"#))
                    .unwrap();
                let response = e.app.clone().oneshot(req).await.unwrap();
                assert_eq!(response.status(), 200);
                // Leave the application body unpolled until the image has been observed.
                tokio::time::timeout(Duration::from_secs(3), async {
                    while !e
                        .state
                        .router
                        .is_known_supporter(&"a".into(), "gpt-image-2")
                    {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("image output observed");
                let drain = &e.state.upstream.drain;
                if force {
                    drain.force();
                    assert!(response
                        .into_body()
                        .into_data_stream()
                        .next()
                        .await
                        .unwrap()
                        .is_err());
                } else {
                    drop(response);
                }
                assert_eq!(drain.wait_idle(Duration::from_secs(3)).await, 0);
                e.assert_unsettled(if force { "shutdown" } else { "client_closed" })
                    .await;
            }
        }
    }

    #[tokio::test]
    async fn http_and_image_routes_filter_and_attribute_without_recorder() {
        let env = Env::new(&["a", "b"]).await;
        env.observe("a", 100.);
        for (path, model, mode) in [
            ("/v1/responses", "m", "sse"),
            ("/v1/responses/compact", "m", "json"),
            ("/v1/images/generations", "gpt-image-2", "native-json"),
            ("/v1/images/generations", "gpt-image-2", "image"),
        ] {
            let b = "b".to_owned();
            env.state.router.reset_account_quota(&b, SystemTime::now());
            env.observe("b", 0.);
            let ok = env.post(path, model, mode).await;
            assert_eq!(ok.status(), 200);
            let text = ok.text().await.expect("body");
            env.observe("b", 60.);
            let snapshot = env.state.router.cycle_share_snapshot(&b).expect("cycle");
            assert_eq!(snapshot.keys.len(), 1, "{path} {mode}: {text}");
            assert_eq!(snapshot.keys[0].label, "rin");
            assert_eq!(snapshot.keys[0].used_pct, 60.);
            let blocked = env.post(path, model, mode).await;
            assert_eq!(blocked.status(), 429, "{path}");
            assert!(!blocked.headers().contains_key("retry-after"));
            assert_cap(&blocked.json().await.expect("error"));
            assert!(env.state.router.cooling_until(&b).is_none());
        }
        for path in [
            "/v1/models",
            "/backend-api/wham/usage",
            "/api/codex/usage?x=1",
        ] {
            assert_eq!(
                http_client()
                    .get(format!("http://{}{path}", env.addr))
                    .send()
                    .await
                    .expect("get")
                    .status(),
                200,
                "{path}"
            );
        }
        assert_eq!(env.post("/backend-api/other", "m", "").await.status(), 429);
    }

    type Ws = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn turn(ws: &mut Ws, previous: bool) -> Value {
        let mut v = json!({"type":"response.create","model":"m","input":[]});
        if previous {
            v["previous_response_id"] = "id".into();
        }
        send_turn(ws, v).await
    }
    async fn send_turn(ws: &mut Ws, v: Value) -> Value {
        ws.send(Frame::text(v.to_string())).await.expect("send");
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(5), ws.next())
                .await
                .expect("turn deadline")
                .expect("frame")
                .expect("read");
            if let Frame::Close(Some(f)) = frame {
                return json!({"close":u16::from(f.code)});
            }
            let v: Value = serde_json::from_str(frame.to_text().expect("text")).expect("json");
            if v["type"] != "codex.rate_limits" && v["type"] != "response.created" {
                return v;
            }
        }
    }

    #[tokio::test]
    async fn consecutive_sse_headers_keep_rounding_credit_with_and_without_recording() {
        for record in [true, false] {
            let env = Env::configured(&["a"], record).await;
            let id = "a".to_owned();
            let router = &env.state.router;
            for pct in 1..=10 {
                router.record_key_usage(&id, "rin", 18., SystemTime::now());
                env.observe(&id, f64::from(pct));
            }
            assert!(router.cycle_share_baselines()[&id].ref_slope.is_some());
            let client = http_client();
            for _ in 0..40 {
                let response = client
                    .post(format!("http://{}/v1/responses", env.addr))
                    .header("x-test-mode", "rounding")
                    .json(&json!({"model":"gpt-6.2-astra","stream":true}))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status(), 200);
                assert!(response
                    .text()
                    .await
                    .unwrap()
                    .contains("response.completed"));
            }
            let share = router.cycle_share_snapshot(&id).unwrap();
            assert_eq!(share.current_used_pct, 50.);
            assert!((share.keys[0].credits - 900.).abs() < 1e-9, "{share:?}");
            assert_eq!(share.keys[0].used_pct, 50., "record={record}: {share:?}");
            assert_eq!(share.unattributed_pct, 0.);
            assert_eq!(env.post("/v1/responses", "m", "json").await.status(), 429);
        }
    }

    async fn same_account_replay(ws: bool) {
        let env = Env::configured(&["a"], true).await;
        if ws {
            let (mut socket, _) = connect_async(env.ws_url()).await.expect("handshake");
            let req = json!({"type":"response.create","model":"retry-quota","input":[]});
            assert_eq!(
                send_turn(&mut socket, req).await["type"],
                "response.completed"
            );
        } else {
            let response = env.post("/v1/responses", "m", "retry-quota").await;
            assert_eq!(response.status(), 200);
            assert!(response
                .text()
                .await
                .unwrap()
                .contains("response.completed"));
        }
        assert_eq!(env.hits.load(Ordering::Relaxed), 2);
        let share = env.state.router.cycle_share_snapshot(&"a".into()).unwrap();
        assert_eq!(share.current_used_pct, 60.);
        assert!(share.keys[0].credits > 0.);
        assert_eq!(share.keys[0].used_pct, 0.);
        assert_eq!(share.unattributed_pct, 60.);
        let events = env.replay("a").await;
        let [CycleShareEvent::Usage {
            request_id: Some(id),
            ..
        }] = events.as_slice()
        else {
            panic!("replay persisted the failed attempt's quota: {events:?}");
        };
        assert!(*id > 0);
        assert_eq!(
            env.state.router.cycle_share_baselines()["a"].checkpoint_usage_ids,
            [*id]
        );
    }

    #[tokio::test]
    async fn ws_replay_does_not_claim_failed_attempt_quota() {
        same_account_replay(true).await;
    }

    #[tokio::test]
    async fn sse_replay_does_not_claim_failed_attempt_quota() {
        same_account_replay(false).await;
    }

    #[tokio::test]
    async fn ws_replayable_turn_moves_but_pinned_history_requires_1012() {
        for previous in [false, true] {
            let env = Env::new(&["a", "b"]).await;
            let (mut ws, _) = connect_async(env.ws_url()).await.expect("handshake");
            let first = turn(&mut ws, false).await;
            assert_eq!(first["type"], "response.completed");
            let second = turn(&mut ws, previous).await;
            if previous {
                assert_eq!(second["close"], 1012);
            } else {
                assert_eq!(second["type"], "response.completed");
                assert_ne!(first["response"]["id"], second["response"]["id"]);
                assert_cap(&turn(&mut ws, false).await);
            }
        }
    }

    #[tokio::test]
    async fn ws_redial_checks_new_quota_from_upgrade_before_sending_input() {
        let env = Env::new(&["a", "full"]).await;
        let (mut ws, _) = connect_async(env.ws_url()).await.expect("handshake");
        assert_eq!(turn(&mut ws, false).await["response"]["id"], "a");
        assert_cap(&turn(&mut ws, false).await);
        assert_eq!(
            env.state
                .router
                .cycle_share_snapshot(&"full".into())
                .expect("cycle")
                .current_used_pct,
            100.
        );
    }

    #[tokio::test]
    async fn compact_uses_included_model_rates_for_weighted_split() {
        let env = Env::new(&["a"]).await;
        let id = "a".to_owned();
        // 100 input and 25 output cost 0.045 credits on Astra, 0.01125 on Sol.
        env.state
            .router
            .record_key_usage(&id, "other", 0.01125, SystemTime::now());
        let response = env
            .post("/v1/responses/compact", "gpt-6.2-astra", "json")
            .await;
        assert_eq!(response.status(), 200);
        response.bytes().await.expect("body");
        env.observe("a", 40.);
        let snapshot = env
            .state
            .router
            .cycle_share_snapshot(&id)
            .expect("snapshot");
        let rin = snapshot
            .keys
            .iter()
            .find(|k| k.label == "rin")
            .expect("attribution");
        assert!((rin.used_pct - 32.).abs() < 1e-9);
    }

    #[tokio::test]
    async fn ws_large_terminals_preserve_bytes_metadata_and_live_share() {
        for record in [true, false] {
            // Sol priority: (0.8*50 + 0.2*2.5 + 0.1*250)*2.
            // Astra standard: 0.8*200 + 0.2*10 + 0.1*1000.
            for (kind, model, tier, effort, weight) in [
                ("completed", "gpt-6.2-sol", "priority", "high", Some(131.)),
                ("done", "gpt-6.2-astra", "default", "medium", Some(262.)),
                ("incomplete", "gpt-6.2-astra", "priority", "medium", None),
            ] {
                let env = Env::configured(&["a"], record).await;
                let (mut ws, _) = connect_async(env.ws_url()).await.unwrap();
                let request = json!({"type":"response.create","wire":kind,"model":"requested",
                    "generate":"false","service_tier":"fast","reasoning":{"effort":"low"},
                    "client_metadata":{"thread_id":"old","x-codex-turn-metadata":r#"{"thread_id":"thread","turn_id":"turn"}"#}});
                ws.send(Frame::text(request.to_string())).await.unwrap();
                for expected in wire_events(kind) {
                    let frame = tokio::time::timeout(Duration::from_secs(5), ws.next())
                        .await
                        .unwrap()
                        .unwrap()
                        .unwrap();
                    assert!(
                        matches!(frame, Frame::Text(ref text) if text.as_str() == expected),
                        "{kind} changed on the wire"
                    );
                }
                let ledger = &env.state.router.cycle_share_baselines()["a"];
                assert_eq!(
                    ledger.interval_weights.get("rin").copied(),
                    weight,
                    "{record} {kind}"
                );
                if let Some(db) = &env.state.usage {
                    let events = env.replay("a").await;
                    match weight {
                        Some(expected) => assert!(
                            matches!(events.as_slice(), [CycleShareEvent::Usage { weight, .. }] if *weight == expected)
                        ),
                        None => assert!(events.is_empty()),
                    }
                    let rows = db
                        .recent(ciallopa_usage::RecentQuery {
                            limit: 2,
                            ..Default::default()
                        })
                        .await
                        .unwrap();
                    let [row] = rows.as_slice() else {
                        panic!("{rows:?}")
                    };
                    assert_eq!(row.model.as_deref(), Some("requested"));
                    assert_eq!(row.reasoning_effort.as_deref(), Some("low"));
                    assert_eq!(row.requested_service_tier.as_deref(), Some("priority"));
                    assert_eq!(row.thread_id.as_deref(), Some("thread"));
                    assert_eq!(row.turn_id.as_deref(), Some("turn"));
                    assert_eq!(row.response_model.as_deref(), Some(model));
                    assert_eq!(row.response_effort.as_deref(), Some(effort));
                    assert_eq!(row.service_tier.as_deref(), Some(tier));
                    assert_eq!(
                        row.incomplete.as_deref(),
                        (kind == "incomplete").then_some("content_filter")
                    );
                    assert!(row.ttft_ms.is_some());
                    assert_eq!(
                        (
                            row.input_tokens,
                            row.output_tokens,
                            row.cached_tokens,
                            row.reasoning_tokens,
                            row.cache_write_tokens
                        ),
                        (
                            Some(1_000_000),
                            Some(100_000),
                            Some(200_000),
                            Some(11),
                            Some(100_000)
                        )
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn committed_output_never_replays_on_another_available_account() {
        for code in [
            "usage_limit_reached",
            "server_is_overloaded",
            "model_not_found",
        ] {
            let env = Env::new(&["a", "b"]).await;
            let (mut ws, _) = connect_async(env.ws_url()).await.unwrap();
            let delta = send_turn(&mut ws, json!({"type":"response.create","model":code})).await;
            assert_eq!(delta["delta"], "first");
            let next = tokio::time::timeout(Duration::from_secs(5), ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            if code == "usage_limit_reached" {
                assert!(
                    matches!(next, Frame::Close(Some(ref f)) if u16::from(f.code) == 1012),
                    "{next:?}"
                );
            } else {
                assert_eq!(
                    next.to_text().unwrap(),
                    scenario(code).unwrap()[1].to_string()
                );
            }
            assert_eq!(env.hits.load(Ordering::Relaxed), 1, "WS {code}");
        }
        // SSE already covers late quota and overload in committed_errors_are_forwarded_and_recorded.
        let env = Env::new(&["a", "b"]).await;
        let body = env
            .post("/v1/responses", "m", "model_not_found")
            .await
            .text()
            .await
            .unwrap();
        assert!(
            body.contains("first") && body.contains("model_not_found"),
            "{body}"
        );
        assert_eq!(env.hits.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn ws_prewarm_never_consumes_share() {
        for record in [false, true] {
            let env = Env::configured(&["a"], record).await;
            let (mut ws, _) = connect_async(env.ws_url()).await.expect("handshake");
            let response = send_turn(
                &mut ws,
                json!({"type":"response.create","model":"m","generate":false}),
            )
            .await;
            assert_eq!(response["type"], "response.completed");
            let ledger = &env.state.router.cycle_share_baselines()["a"];
            assert!(ledger.settled_pct.is_empty(), "record={record}");
            assert_eq!(ledger.pending_pct, 0., "record={record}");
            assert_eq!(ledger.high_water_pct, 60.);
            if record {
                assert!(matches!(
                    env.replay("a").await.as_slice(),
                    [CycleShareEvent::Quota { .. }]
                ));
                let rows = env
                    .state
                    .usage
                    .as_ref()
                    .unwrap()
                    .recent(ciallopa_usage::RecentQuery {
                        limit: 1,
                        ..Default::default()
                    })
                    .await
                    .unwrap();
                assert_eq!(rows[0].outcome, ciallopa_usage::Outcome::Prewarm);
            }
            assert_eq!(turn(&mut ws, false).await["type"], "response.completed");
            assert_eq!(turn(&mut ws, false).await["type"], "response.completed");
            let share = env.state.router.cycle_share_snapshot(&"a".into()).unwrap();
            assert_eq!(share.keys[0].used_pct, 0., "{share:?}");
            assert_eq!(json!(share)["unattributed_pct"], 60.);
        }
    }

    #[tokio::test]
    async fn incomplete_and_created_metadata_match_sql_replay() {
        for ws in [false, true] {
            for mode in ["max_output_tokens", "content_filter", "interrupted"] {
                let env = Env::configured(&["a"], true).await;
                if ws {
                    let (mut socket, _) = connect_async(env.ws_url()).await.expect("handshake");
                    let event =
                        send_turn(&mut socket, json!({"type":"response.create","model":mode}))
                            .await;
                    assert_eq!(event["type"], "response.incomplete");
                } else {
                    let body = env
                        .post("/v1/responses", "m", mode)
                        .await
                        .text()
                        .await
                        .expect("response body");
                    assert!(body.contains("response.incomplete"));
                }
                let events = env.replay("a").await;
                let ledger = &env.state.router.cycle_share_baselines()["a"];
                if mode == "interrupted" {
                    // 100 input + 25 output at Astra priority rates.
                    assert_eq!(ledger.interval_weights["rin"], 0.09);
                    assert!(
                        matches!(
                            events.as_slice(),
                            [CycleShareEvent::Usage { weight: 0.09, .. }]
                        ),
                        "{events:?}"
                    );
                } else {
                    assert!(ledger.settled_pct.is_empty(), "ws={ws}, mode={mode}");
                    assert!(events.is_empty(), "{events:?}");
                }
            }
        }
    }

    async fn retry_after_full_header(mode: &str) {
        let env = Env::new(&["a"]).await;
        let response = env.post("/v1/responses", "m", mode).await;
        assert_eq!(env.hits.load(Ordering::Relaxed), 1);
        if mode == "overload" {
            // Reselection preserves the upstream refusal already saved before the wait.
            assert_eq!(response.status(), 503);
            assert_eq!(
                response.json::<Value>().await.expect("upstream error")["error"]["code"],
                "server_is_overloaded"
            );
        } else {
            assert_eq!(response.status(), 429);
            assert!(!response.headers().contains_key("retry-after"));
            assert_cap(&response.json().await.expect("cap error"));
        }
        assert!(env.state.router.cooling_until(&"a".into()).is_none());
    }

    #[tokio::test]
    async fn refresh_reselects_a_cooling_alternative_after_full_header() {
        let env = Env::new(&["a", "b"]).await;
        env.state.router.report(
            &ciallopa_core::RouteRequest {
                model: "m".into(),
                ..Default::default()
            },
            &"b".into(),
            &ciallopa_core::Outcome::NotFound {
                retry_after: None,
                cooldown: Duration::from_millis(500),
            },
        );
        let response = env.post("/v1/responses", "m", "refresh").await;
        assert_eq!(response.status(), 200);
        assert!(response
            .text()
            .await
            .expect("body")
            .contains("response.completed"));
        assert!(env.state.router.has_full_window(&"a".into()));
        assert_eq!(env.hits.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn refresh_does_not_redial_exhausted_account() {
        retry_after_full_header("refresh").await;
    }

    #[tokio::test]
    async fn overload_wait_does_not_redial_exhausted_account() {
        retry_after_full_header("overload").await;
    }

    #[tokio::test]
    async fn removed_key_rejects_next_ws_turn() {
        let env = Env::new(&["a"]).await;
        let (mut ws, _) = connect_async(env.ws_url()).await.expect("handshake");
        let mut cfg = (*env.state.config.load()).clone();
        cfg.api_keys.clear();
        env.state.config.store(cfg);
        let event = turn(&mut ws, false).await;
        assert_eq!(event["type"], "error");
        assert_eq!(event["status"], 401);
        assert_eq!(event["error"]["code"], "invalid_api_key");
        assert!(env.state.router.cycle_share_baselines()["a"]
            .settled_pct
            .is_empty());
    }

    #[tokio::test]
    async fn created_model_and_tier_apply_without_recorder() {
        for ws in [false, true] {
            let env = Env::new(&["a"]).await;
            if ws {
                let (mut socket, _) = connect_async(env.ws_url()).await.expect("handshake");
                send_turn(
                    &mut socket,
                    json!({"type":"response.create","model":"interrupted"}),
                )
                .await;
            } else {
                env.post("/v1/responses", "m", "interrupted")
                    .await
                    .bytes()
                    .await
                    .expect("response body");
            }
            assert_eq!(
                env.state.router.cycle_share_baselines()["a"].interval_weights["rin"],
                0.09
            );
        }
    }
}
