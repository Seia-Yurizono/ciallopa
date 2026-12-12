//! Forward routes with a real router, with and without SQLite replay.
use axum::{
    extract::ws::{Message, WebSocketUpgrade},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use ciallopa_core::{
    Account, AccountId, AccountStore, AuthError, Config, Credentials, CycleShareEvent,
    QuotaSnapshot, QuotaWindow, Router as _,
};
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

struct Store(Arc<[Account]>);
#[async_trait::async_trait]
impl AccountStore for Store {
    fn accounts(&self) -> Arc<[Account]> {
        self.0.clone()
    }
    fn generation(&self) -> u64 {
        0
    }
    async fn credentials(&self, id: &AccountId) -> Result<Credentials, AuthError> {
        Ok(Credentials {
            account: id.clone(),
            access_token: "test".into(),
            chatgpt_account_id: Some(id.clone()),
        })
    }
    async fn force_refresh(&self, id: &AccountId) -> Result<Credentials, AuthError> {
        self.credentials(id).await
    }
    async fn manual_refresh(&self, id: &AccountId) -> Result<Credentials, AuthError> {
        self.credentials(id).await
    }
    async fn reload(&self) -> Result<(), AuthError> {
        Ok(())
    }
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    addr.to_string()
}

fn limits(pct: u32) -> Value {
    json!({"type":"codex.rate_limits","rate_limits":{"primary":{"used_percent":pct,"window_minutes":10080,"reset_after_seconds":3600}}})
}

fn scenario(mode: &str, id: &str) -> Option<Vec<Value>> {
    let created = json!({"type":"response.created","response":{"model":"gpt-6.2-astra","service_tier":"priority"}});
    let usage = json!({"input_tokens":100,"output_tokens":25});
    Some(match mode {
        "interrupted" | "max_output_tokens" | "content_filter" => vec![
            created,
            json!({"type":"response.incomplete","response":{"incomplete_details":{"reason":mode},"usage":usage}}),
        ],
        "no-image" => {
            vec![json!({"type":"response.completed","response":{"usage":usage,"output":[]}})]
        }
        "switch" if id == "a" => vec![
            created,
            json!({"type":"codex.rate_limits","rate_limits":{"primary":{"used_percent":10,"window_minutes":43200,"reset_after_seconds":3600}}}),
            json!({"type":"response.failed","response":{"error":{"code":"server_is_overloaded","message":"overloaded"}}}),
        ],
        "switch" => vec![json!({"type":"response.completed","response":{"id":id,"usage":usage}})],
        _ => return None,
    })
}

async fn upstream(
    h: HeaderMap,
    axum::Extension(hits): axum::Extension<Arc<AtomicUsize>>,
) -> Response {
    hits.fetch_add(1, Ordering::Relaxed);
    let id = h["chatgpt-account-id"].to_str().expect("account");
    let mode = h
        .get("x-test-mode")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let content = json!({"type":"response.output_text.delta","delta":"result"});
    let usage = json!({"input_tokens":100,"output_tokens":25});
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
    if mode == "image-json" {
        return Json(json!({"data":[{"b64_json":"YQ=="}],"usage":usage})).into_response();
    }
    if mode == "json" {
        return Json(json!({"usage":usage})).into_response();
    }
    let final_image = json!({"type":"image_edit.completed","b64_json":"YQ==","usage":{"input_tokens":0,"output_tokens":100}});
    let data = scenario(mode, id).unwrap_or_else(|| match mode {
        "partial" => vec![json!({"type":"image_generation.partial_image","usage":usage,"b64_json":"YQ=="})],
        "empty" => vec![json!({"type":"image_generation.completed","usage":usage,"b64_json":" "})],
        "multi" => vec![final_image.clone(),final_image],
        "late-error" => vec![final_image,json!({"type":"error","error":{"message":"late"}})],
        "dual" | "null" | "wrapped-interrupted" | "wrapped-filter" => {
            let mut response = json!({"model":"gpt-6.2-astra","usage":null,
                "tool_usage":{"image_gen":{"input_tokens":100,"output_tokens":25}},
                "output":[{"type":"image_generation_call","result":"YQ=="}]});
            if mode == "dual" { response["usage"] = usage; }
            let ty = if mode.starts_with("wrapped-") {
                response["incomplete_details"] = json!({"reason":if mode == "wrapped-filter" {"content_filter"} else {"interrupted"}});
                "response.incomplete"
            } else { "response.completed" };
            vec![json!({"type":ty,"response":response})]
        }
        "image" => {
            vec![json!({"type":"image_generation.completed","usage":usage,"b64_json":"YQ=="})]
        }
        _ => vec![
            content,
            limits(if mode == "wrapped" { 0 } else { 60 }),
            json!({"type":"response.completed","response":{"usage":usage,"output":[{"type":"image_generation_call","result":"YQ=="}]}}),
        ],
    });
    let body: String = data.iter().map(|v| format!("data: {v}\n\n")).collect();
    let mut response = ([(http::header::CONTENT_TYPE, "text/event-stream")], body).into_response();
    if mode == "switch" && id == "a" {
        let h = response.headers_mut();
        h.insert(
            "x-codex-primary-used-percent",
            "10".parse().expect("header"),
        );
        h.insert(
            "x-codex-primary-window-minutes",
            "43200".parse().expect("header"),
        );
        h.insert(
            "x-codex-primary-reset-after-seconds",
            "3600".parse().expect("header"),
        );
    }
    response
}

async fn ws(h: HeaderMap, upgrade: WebSocketUpgrade) -> Response {
    let id = h["chatgpt-account-id"]
        .to_str()
        .expect("account")
        .to_owned();
    let full = id == "full";
    let second = id == "second";
    let mut response = upgrade.on_upgrade(move |mut socket| async move {
        while let Some(Ok(Message::Text(text))) = socket.recv().await {
            let request: Value = serde_json::from_str(&text).expect("turn");
            let mode = request["model"].as_str().unwrap_or_default();
            let done = json!({"type":"response.completed","response":{"id":id,"usage":{"output_tokens":50}}});
            for v in scenario(mode,&id).unwrap_or_else(|| vec![limits(60),done]) {
                if socket.send(Message::Text(v.to_string().into())).await.is_err() { return; }
            }
        }
    });
    if second {
        // Give the 101 and the subsequent replay distinct Unix milliseconds.
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    if full || second {
        let headers = response.headers_mut();
        headers.insert(
            "x-codex-primary-used-percent",
            if full { "100" } else { "0" }.parse().expect("value"),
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
    state: AppState,
    client: reqwest::Client,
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
        Self::configured(ids, Some(50), false).await
    }
    async fn configured(ids: &[&str], share: Option<u8>, record: bool) -> Self {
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
        if let ciallopa_core::config::ApiKeyEntry::Labeled {
            quota_share_percent,
            ..
        } = &mut cfg.api_keys[0]
        {
            *quota_share_percent = share;
        }
        cfg.usage.enabled = record;
        let usage = record.then(|| {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "ciallopa-cycle-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&dir).expect("temporary database directory");
            cfg.usage.path = dir.join("usage.db");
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
        let accounts: Vec<_> = ids
            .iter()
            .map(|id| Account {
                id: (*id).into(),
                email: None,
                chatgpt_account_id: None,
                plan_type: None,
                priority: 0,
                weight: 1,
                disabled: false,
            })
            .collect();
        let state = AppState {
            accounts: Arc::new(Store(accounts.into())),
            router: Arc::new(CpaRouter::new(cfg.routing.clone())),
            upstream: Arc::new(ciallopa_upstream::UpstreamClient::new(&cfg).expect("client")),
            config: Arc::new(cfg.into()),
            usage,
            egress: Default::default(),
        };
        let addr = serve(
            ciallopa_forward::routes(state.clone()).layer(axum::Extension(ClientKey {
                label: "rin".into(),
                admin: false,
                quota_share_percent: share,
            })),
        )
        .await;
        let env = Self {
            addr,
            state,
            client: reqwest::Client::new(),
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
        self.client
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
            let _ = std::fs::remove_dir_all(db.path().parent().expect("test database directory"));
        }
    }
}

fn unix_ms(at: SystemTime) -> i64 {
    at.duration_since(SystemTime::UNIX_EPOCH)
        .expect("attempt after epoch")
        .as_millis() as i64
}

fn assert_cap(body: &Value) {
    assert_eq!(body["error"]["code"], "api_key_spend_limit_exceeded");
    assert_eq!(body["error"]["type"], "api_key_spend_limit_exceeded");
}

#[tokio::test]
async fn http_and_image_routes_filter_and_attribute_without_recorder() {
    let env = Env::new(&["a", "b"]).await;
    env.observe("a", 100.);
    for (path, model, mode) in [
        ("/v1/responses", "m", "sse"),
        ("/v1/responses/compact", "m", "json"),
        ("/v1/images/generations", "gpt-image-2", "image-json"),
        ("/v1/images/generations", "gpt-image-2", "image"),
        ("/v1/images/generations", "wrapper", "sse"),
        (
            "/backend-api/codex/images/generations",
            "gpt-image-2",
            "image",
        ),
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
            env.client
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

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;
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
async fn ws_cap_is_terminal_for_one_turn_and_reload_or_reset_recovers_same_socket() {
    let env = Env::new(&["a"]).await;
    let (mut ws, _) = connect_async(env.ws_url()).await.expect("handshake");
    assert_eq!(turn(&mut ws, false).await["response"]["id"], "a");
    let blocked = turn(&mut ws, false).await;
    assert_eq!(blocked["type"], "error");
    assert_eq!(blocked["status"], 429);
    assert_cap(&blocked);
    assert!(blocked.get("headers").is_none());
    let Err(tungstenite::Error::Http(response)) = connect_async(env.ws_url()).await else {
        panic!("expected rejected handshake")
    };
    assert_eq!(response.status(), 429);
    assert!(!response.headers().contains_key("retry-after"));
    let original = env.state.config.load();
    env.state.config.store(
        Config::parse("api_keys=[{label='rin',key='sk-forward-test-key',quota_share_percent=80}]")
            .expect("reload"),
    );
    assert_eq!(turn(&mut ws, false).await["response"]["id"], "a");
    env.state.config.store((*original).clone());
    assert_cap(&turn(&mut ws, true).await);
    let id = "a".to_owned();
    env.state.router.reset_account_quota(&id, SystemTime::now());
    assert_eq!(turn(&mut ws, false).await["response"]["id"], "a");
    assert_eq!(
        env.state
            .router
            .cycle_share_snapshot(&id)
            .expect("cycle")
            .keys[0]
            .used_pct,
        60.
    );
    assert_cap(&turn(&mut ws, false).await);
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
async fn ws_prewarm_never_consumes_share() {
    for record in [false, true] {
        let env = Env::configured(&["a"], Some(50), record).await;
        let (mut ws, _) = connect_async(env.ws_url()).await.expect("handshake");
        let response = send_turn(
            &mut ws,
            json!({"type":"response.create","model":"m","generate":false}),
        )
        .await;
        assert_eq!(response["type"], "response.completed");
        let ledger = &env.state.router.cycle_share_baselines()["a"];
        assert!(ledger.settled_pct.is_empty(), "record={record}");
        assert_eq!(ledger.pending_pct, 60.);
        if record {
            assert!(matches!(
                env.replay("a").await.as_slice(),
                [CycleShareEvent::Quota { .. }]
            ));
        }
        assert_eq!(turn(&mut ws, false).await["type"], "response.completed");
        assert_cap(&turn(&mut ws, false).await);
    }
}

#[tokio::test]
async fn incomplete_and_created_metadata_match_sql_replay() {
    for ws in [false, true] {
        for mode in ["max_output_tokens", "content_filter", "interrupted"] {
            let env = Env::configured(&["a"], Some(50), true).await;
            if ws {
                let (mut socket, _) = connect_async(env.ws_url()).await.expect("handshake");
                let event =
                    send_turn(&mut socket, json!({"type":"response.create","model":mode})).await;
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

#[tokio::test]
async fn wrapper_missing_image_is_never_attributed() {
    let env = Env::configured(&["a"], Some(50), true).await;
    let response = env
        .post("/v1/images/generations", "wrapper", "no-image")
        .await;
    assert_eq!(response.status(), 502);
    response.bytes().await.expect("response body");
    assert!(env.state.router.cycle_share_baselines()["a"]
        .settled_pct
        .is_empty());
    assert!(env.replay("a").await.is_empty());
}

#[tokio::test]
async fn short_window_full_only_blocks_capped_keys() {
    for share in [Some(50), Some(100), None] {
        let env = Env::configured(&["a"], share, false).await;
        let (mut ws, _) = connect_async(env.ws_url()).await.expect("handshake");
        let now = SystemTime::now();
        let window = |minutes, pct| {
            Some(QuotaWindow {
                window_minutes: Some(minutes),
                used_percent: pct,
                resets_at: Some(now + Duration::from_secs(3600)),
            })
        };
        let id = "a".to_owned();
        env.state.router.observe_quota(
            &id,
            &QuotaSnapshot {
                primary: window(300, 100.),
                secondary: window(10080, 30.),
                ..Default::default()
            },
            now,
        );
        let response = env.post("/v1/responses/compact", "m", "json").await;
        let event = turn(&mut ws, false).await;
        if share.is_some() {
            assert_eq!(response.status(), 429);
            assert!(!response.headers().contains_key("retry-after"));
            assert_cap(&response.json().await.expect("cap error"));
            assert_eq!(event["status"], 429);
            assert_cap(&event);
            assert!(event["headers"].get("retry-after").is_none());
            let Err(tungstenite::Error::Http(r)) = connect_async(env.ws_url()).await else {
                panic!("expected handshake refusal")
            };
            assert_eq!(r.status(), 429);
            assert!(!r.headers().contains_key("retry-after"));
            assert_cap(
                &serde_json::from_slice(r.body().as_ref().expect("error body")).expect("cap error"),
            );
        } else {
            assert_eq!(response.status(), 200);
            assert_eq!(event["response"]["id"], "a");
        }
        assert!(env.state.router.cooling_until(&id).is_none());
    }
}

#[tokio::test]
async fn switched_attempt_keeps_only_final_account_quota_and_metadata() {
    for ws in [true, false] {
        let env = Env::configured(&["a", "second"], Some(50), true).await;
        if ws {
            let (mut socket, _) = connect_async(env.ws_url()).await.expect("handshake");
            let event = send_turn(
                &mut socket,
                json!({"type":"response.create","model":"switch"}),
            )
            .await;
            assert_eq!(event["response"]["id"], "second");
        } else {
            let body = env
                .post("/v1/responses", "switch", "switch")
                .await
                .text()
                .await
                .expect("response body");
            assert!(body.contains("second"), "{body}");
        }
        let live = env.state.router.cycle_share_baselines();
        assert_eq!(live["a"].window_minutes, 43200);
        let events = env.replay("second").await;
        let usage = if ws {
            let [CycleShareEvent::Quota { quota, at }, usage] = events.as_slice() else {
                panic!("{events:?}")
            };
            assert_eq!(
                quota
                    .primary
                    .as_ref()
                    .expect("primary quota")
                    .window_minutes,
                Some(10080)
            );
            assert!(matches!(usage, CycleShareEvent::Usage { sent_at, .. } if at < sent_at));
            usage
        } else {
            let [usage] = events.as_slice() else {
                panic!("{events:?}")
            };
            usage
        };
        let CycleShareEvent::Usage {
            weight, sent_at, ..
        } = usage
        else {
            panic!("{events:?}")
        };
        assert_eq!(*weight, 0.01);
        assert_eq!(live["second"].interval_weights["rin"], 0.01);
        assert_eq!(live["second"].checkpoint_at_ms, Some(unix_ms(*sent_at)));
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

#[tokio::test]
async fn wrapped_image_uses_request_model_and_exact_send_time() {
    let env = Env::configured(&["a"], Some(50), true).await;
    // No served model is present. Price the driver using its actual request model.
    let mut cfg = (*env.state.config.load()).clone();
    cfg.images.main_model = "gpt-6.2-astra".into();
    env.state.config.store(cfg);
    let response = env
        .post("/v1/images/generations", "custom-image", "wrapped")
        .await;
    assert_eq!(response.status(), 200);
    response.bytes().await.expect("response body");
    let events = env.replay("a").await;
    let [CycleShareEvent::Quota { at, .. }, CycleShareEvent::Usage {
        sent_at, weight, ..
    }] = events.as_slice()
    else {
        panic!("{events:?}")
    };
    assert_eq!(at, sent_at);
    assert_eq!(*weight, 0.045);
    assert_eq!(
        env.state.router.cycle_share_baselines()["a"].interval_weights["rin"],
        0.045
    );
    assert_eq!(
        env.state.router.cycle_share_baselines()["a"].checkpoint_at_ms,
        Some(unix_ms(*sent_at))
    );
}

#[tokio::test]
async fn image_delivery_weights_match_sql_replay() {
    // 100 raster output at 750/M = .075. Custom tool fallback = .010,
    // plus .045 when the separate Astra usage is also present.
    for (model, mode, expected) in [
        ("gpt-image-2", "json", None),
        ("gpt-image-2", "partial", None),
        ("gpt-image-2", "empty", None),
        ("gpt-image-2", "late-error", None),
        ("gpt-image-2", "multi", Some(0.075)),
        ("wrapper", "dual", Some(0.055)),
        ("wrapper", "null", Some(0.01)),
        ("wrapper", "wrapped-interrupted", Some(0.01)),
        ("wrapper", "wrapped-filter", None),
    ] {
        for record in [false, true] {
            let env = Env::configured(&["a"], Some(50), record).await;
            let res = env.post("/v1/images/generations", model, mode).await;
            assert_eq!(res.status(), 200);
            let body = res.text().await.expect("body");
            if mode == "multi" {
                assert_eq!(body.matches("image_edit.completed").count(), 2);
            }
            if mode == "late-error" {
                assert!(body.contains("late"));
            }
            let live = env.state.router.cycle_share_baselines()["a"]
                .interval_weights
                .get("rin")
                .copied();
            assert_eq!(live, expected, "{mode}, record={record}");
            if record {
                let events = env.replay("a").await;
                let weights: Vec<_> = events
                    .iter()
                    .filter_map(|e| match e {
                        CycleShareEvent::Usage { weight, .. } => Some(*weight),
                        _ => None,
                    })
                    .collect();
                assert_eq!(weights, expected.into_iter().collect::<Vec<_>>(), "{mode}");
            }
        }
    }
}
