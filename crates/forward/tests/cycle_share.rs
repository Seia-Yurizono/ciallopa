//! Forward routes with a real router and no usage recorder.
use axum::{
    extract::ws::{Message, WebSocketUpgrade},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use ciallopa_core::{
    Account, AccountId, AccountStore, AuthError, Config, Credentials, QuotaSnapshot, QuotaWindow,
};
use ciallopa_forward::{AppState, ClientKey};
use ciallopa_routing::CpaRouter;
use futures::{SinkExt, StreamExt};
use http::HeaderMap;
use serde_json::{json, Value};
use std::{
    sync::Arc,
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

async fn upstream(h: HeaderMap) -> Response {
    let mode = h
        .get("x-test-mode")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let content = json!({"type":"response.output_text.delta","delta":"result"});
    let usage = json!({"input_tokens":100,"output_tokens":25});
    let data = match mode {
        "image" => {
            vec![json!({"type":"image_generation.completed","usage":usage,"b64_json":"YQ=="})]
        }
        "json" => return Json(json!({"usage":usage})).into_response(),
        _ => vec![
            content,
            limits(60),
            json!({"type":"response.completed","response":{"usage":usage,"output":[{"type":"image_generation_call","result":"YQ=="}]}}),
        ],
    };
    let body: String = data.iter().map(|v| format!("data: {v}\n\n")).collect();
    ([(http::header::CONTENT_TYPE, "text/event-stream")], body).into_response()
}

async fn ws(h: HeaderMap, upgrade: WebSocketUpgrade) -> Response {
    let id = h["chatgpt-account-id"]
        .to_str()
        .expect("account")
        .to_owned();
    let full = id == "full";
    let mut response = upgrade.on_upgrade(move |mut socket| async move {
        while let Some(Ok(Message::Text(_))) = socket.recv().await {
            let done = json!({"type":"response.completed","response":{"id":id,"usage":{"output_tokens":50}}});
            for v in [limits(60),done] {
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
    state: AppState,
    client: reqwest::Client,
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
        let backend = serve(
            Router::new()
                .route("/codex/responses", post(upstream).get(ws))
                .route("/codex/images/generations", post(upstream))
                .route("/codex/responses/compact", post(upstream))
                .route(
                    "/codex/models",
                    get(|| async { Json(json!({"models":[{"slug":"m"}]})) }),
                )
                .route("/wham/usage", get(|| async { "usage" })),
        )
        .await;
        let mut cfg = Config::parse(
            "api_keys=[{label='rin',key='sk-forward-test-key',quota_share_percent=50}]",
        )
        .expect("config");
        cfg.upstream = format!("http://{backend}");
        cfg.usage.enabled = false;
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
            usage: None,
            egress: Default::default(),
        };
        let addr = serve(
            ciallopa_forward::routes(state.clone()).layer(axum::Extension(ClientKey {
                label: "rin".into(),
                admin: false,
                quota_share_percent: Some(50),
            })),
        )
        .await;
        let env = Self {
            addr,
            state,
            client: reqwest::Client::new(),
        };
        for id in ids {
            env.observe(id, 0.);
        }
        env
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
        ("/v1/images/generations", "gpt-image-2", "json"),
        ("/v1/images/generations", "gpt-image-2", "image"),
        ("/v1/images/generations", "wrapper", "sse"),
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
        if v["type"] != "codex.rate_limits" {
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
