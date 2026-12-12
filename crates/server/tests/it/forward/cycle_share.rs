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
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Error as WsError, Message};

const LIMITED_KEY: &str = "sk-rin-0123456789abcdef";
const MODEL: &str = "gpt-6.3-astra";
const CAP: &str = "api_key_spend_limit_exceeded";

struct Env {
    app: Router,
    drain: Arc<ciallopa_upstream::drain::Drain>,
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
                (_, Some("raster")) => Json(json!({"data":[{"b64_json":"YQ=="}],"usage":{"input_tokens":0,"output_tokens":100}})).into_response(),
                (_, Some("dual")) => sse(&[json!({"type":"response.completed","response":{
                    "model":"gpt-6.2-astra","usage":{"input_tokens":100,"output_tokens":25},
                    "tool_usage":{"image_gen":{"input_tokens":100,"output_tokens":25}},
                    "output":[{"type":"image_generation_call","result":"YQ=="},{"type":"image_generation_call","result":"Yg=="}]
                }})]),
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
    let drain = state.upstream.drain.clone();
    let app = ciallopa::build_app(state);
    let base = format!("http://{}", serve(app.clone()).await);
    Env {
        app,
        drain,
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
async fn two_keys_split_image_quota_by_driver_and_raster_weights() {
    let e = env(&["a"]).await;
    e.quota("a", 0.);
    for (key, model, mode) in [
        (KEY, "gpt-image-2", "raster"),
        (LIMITED_KEY, "custom-image", "dual"),
    ] {
        let r = e.post("/v1/images/generations", key, model, mode).await;
        assert_eq!(r.status(), 200);
        let body = r.text().await.unwrap();
        if mode == "dual" {
            assert_eq!(body.matches("event: image_generation.completed").count(), 2);
        }
    }
    // Raster output = .075, driver + custom tool = .045 + .010.
    // Of 26 percentage points the two keys get 15 and 11.
    e.quota("a", 26.);
    let snapshot = e.router.cycle_share_snapshot(&"a".into()).unwrap();
    for (label, expected) in [("admin", 15.), ("rin", 11.)] {
        let share = snapshot.keys.iter().find(|k| k.label == label).unwrap();
        assert!((share.used_pct - expected).abs() < 1e-9, "{share:?}");
    }
    e.usage.flush_blocking().unwrap();
    let db = rusqlite::Connection::open(e.usage.path()).unwrap();
    let (input, cached, output, usage): (i64, i64, i64, String) = db
        .query_row(
            "SELECT in_tok,cached_tok,out_tok,image_usage FROM requests ORDER BY id DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!((input, cached, output), (200, 0, 50));
    let usage: Value = serde_json::from_str(&usage).unwrap();
    assert_eq!(usage["driver"]["model"], "gpt-6.2-astra");
    assert_eq!(usage["image"]["output"], 25);
    e.usage.shutdown();
}

#[tokio::test]
async fn dropped_or_forced_image_bodies_do_not_settle() {
    use tower::ServiceExt;
    for force in [false, true] {
        for (model, mode, stream) in [
            ("custom-image", "dual", false),
            ("custom-image", "dual", true),
            ("gpt-image-2", "raster", false),
        ] {
            let e = env(&["a"]).await;
            e.quota("a", 0.);
            let req = http::Request::post("/v1/images/generations")
                .header("authorization", format!("Bearer {LIMITED_KEY}"))
                .header("x-test-mode", mode)
                .body(axum::body::Body::from(
                    json!({"model":model,"prompt":"cat","stream":stream}).to_string(),
                ))
                .unwrap();
            let r = e.app.clone().oneshot(req).await.unwrap();
            assert_eq!(r.status(), 200);
            let mut body = r.into_body().into_data_stream();
            if stream {
                let first = body.next().await.unwrap().unwrap();
                assert!(std::str::from_utf8(&first).unwrap().contains("YQ=="));
            }
            if force {
                e.drain.force();
                assert!(body.next().await.unwrap().is_err());
            }
            drop(body);
            assert_eq!(e.drain.wait_idle(Duration::from_secs(3)).await, 0);
            assert!(e.router.cycle_share_baselines()["a"]
                .interval_weights
                .is_empty());
            e.usage.flush_blocking().unwrap();
            let rows = e
                .usage
                .recent(ciallopa_usage::RecentQuery {
                    limit: 5,
                    ..Default::default()
                })
                .await
                .unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(
                rows[0].error.as_deref(),
                Some(if force { "shutdown" } else { "client_closed" })
            );
            e.usage.shutdown();
        }
    }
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
type ClientWs =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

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
api_keys = [{{label="illya", key="{KEY}", admin=true}}, {{label="rin", key="{LIMITED_KEY}", quota_share_percent=50}}]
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
        let router = Arc::new(CpaRouter::new(self.config.routing.clone()));
        let usage = ciallopa_usage::Recorder::open(&self.config.usage).unwrap();
        usage.load_or_create_aliaser().unwrap();
        let state = proxy_state(
            self.config.clone(),
            Arc::new(accounts),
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
            router,
            usage,
            state,
            server,
        }
    }

    fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(&self.config.usage.path).unwrap()
    }
}

struct ReplayProxy {
    addr: std::net::SocketAddr,
    router: Arc<CpaRouter>,
    usage: Arc<ciallopa_usage::Recorder>,
    state: ciallopa_forward::AppState,
    server: tokio::task::JoinHandle<()>,
}

impl ReplayProxy {
    async fn post(&self, key: &str, model: &str, mode: &str, tier: &str) -> reqwest::Response {
        http_client()
            .post(format!("http://{}/v1/responses", self.addr))
            .bearer_auth(key)
            .json(&json!({"model": model, "instructions": mode, "service_tier": tier, "stream": true}))
            .send().await.unwrap()
    }

    async fn dial(&self, key: &str) -> Result<ClientWs, WsError> {
        let mut request = format!("ws://{}/v1/responses", self.addr)
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("authorization", format!("Bearer {key}").parse().unwrap());
        tokio_tungstenite::connect_async(request)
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
    ws.send(Message::text(
        json!({
            "type": "response.create", "model": model, "instructions": mode, "generate": generate
        })
        .to_string(),
    ))
    .await
    .unwrap();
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
    let b = e.usage.alias_account("b");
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
    let alias = e.usage.alias_account(&id);
    let baseline = &e.router.cycle_share_baselines()[&id];
    assert_eq!(baseline.baseline_used_pct, 20.0);
    assert!(baseline.interval_weights.is_empty());
    let initial_checkpoint = e.usage.kv_get(CHECKPOINT).unwrap().unwrap();
    let read_handshake = |db: &rusqlite::Connection| -> (i64, i64, f64) {
        db.query_row(
            "SELECT q.attempt_at_ms, q.p_win, q.p_pct FROM quota_obs q
             JOIN labels a ON a.id=q.account LEFT JOIN requests r ON r.id=q.id
             WHERE a.name=?1 AND r.id IS NULL",
            [&alias],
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
        [&alias],
        |row| row.get(0),
    ).unwrap();
    assert!(ws_sent >= baseline.baseline_started_ms);

    let http = e.post(LIMITED_KEY, MODEL, "sample", "priority").await;
    assert_eq!(http.status(), 200);
    assert!(http.text().await.unwrap().contains("acct-b"));
    e.flush().await;
    let before = e.router.cycle_share_snapshot(&id).unwrap();
    let live = &e.router.cycle_share_baselines()[&id];
    assert_eq!(live.interval_weights, [("rin".into(), 4.0)].into());
    let (request, at, observed): (i64, i64, i64) = fixture
        .db()
        .query_row(
            "SELECT r.id, r.attempt_at_ms, q.attempt_at_ms FROM requests r
         JOIN quota_obs q ON q.id=r.id JOIN labels a ON a.id=r.account WHERE a.name=?1",
            [&alias],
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

    // A's 90 points follow 6 credits from rin and 2 from illya. The
    // high-token prewarm and non-interrupted incomplete contribute zero.
    let a = e.router.cycle_share_snapshot(&"a".into()).unwrap();
    assert_eq!(a.current_used_pct, 90.0);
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
