//! Reset credits (重置卡): listing, manual consume (each result code), idempotent retry,
//! disabled switch, CSRF guards, and "automatic only through the per-account switch"
//! against a mock upstream (the automatic use itself is tested in `tests/auto_reset.rs`).
#![allow(clippy::unwrap_used)]
use super::support::FixedStore as Store;
use axum::{
    extract::{
        ws::{Message, WebSocketUpgrade},
        State,
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use ciallopa_core::{Router as _, *};
use ciallopa_forward::AppState;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tokio::sync::oneshot;

const KEY: &str = "sk-cpa-0123456789abcdef";
const RIN_KEY: &str = "sk-rin-0123456789abcdef";

/// Records calls to clear usage-limit cooldowns.
#[derive(Default)]
struct NoRoute(Mutex<Vec<String>>);
impl ciallopa_core::Router for NoRoute {
    fn cooling_until(&self, _: &AccountId) -> Option<std::time::SystemTime> {
        None
    }
    fn model_cooling_until(&self, _: &AccountId, _: &str) -> Option<std::time::SystemTime> {
        None
    }
    fn note_attempt(&self, _: &AccountId) {}
    fn content_ok(&self, _: &AccountId, _: &str) {}

    fn clear_quota_cooldown(&self, id: &AccountId) -> bool {
        self.0.lock().unwrap().push(id.to_string());
        true
    }
    fn select(&self, _: &RouteRequest, a: &[Account]) -> Result<Selection, RouteError> {
        Ok(Selection {
            account: a[0].id.clone(),
            from_binding: false,
        })
    }
    fn report(&self, _: &RouteRequest, _: &AccountId, _: &Outcome) {}
}

type Hdrs = Vec<(String, String)>;
type Shared<T> = Arc<Mutex<Vec<T>>>;
type UsageGate = (oneshot::Sender<()>, oneshot::Receiver<()>);

#[derive(Clone, Default)]
struct Mock {
    /// Scripted consume replies (status, body); default `reset`.
    replies: Arc<Mutex<VecDeque<(u16, Value)>>>,
    /// Scripted `/wham/usage` bodies; default has `limit_reached: true` and no `allowed`.
    usage: Arc<Mutex<VecDeque<Value>>>,
    usage_gate: Arc<Mutex<Option<UsageGate>>>,
    /// Bearer tokens seen by `/wham/usage` (order = call order).
    usage_hits: Arc<Mutex<Vec<String>>>,
    consumes: Shared<(Hdrs, Value)>,
    lists: Shared<Hdrs>,
}

fn hs(h: &HeaderMap) -> Vec<(String, String)> {
    h.iter()
        .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_string()))
        .collect()
}

async fn up_list(State(m): State<Mock>, h: HeaderMap) -> Json<Value> {
    m.lists.lock().unwrap().push(hs(&h));
    Json(json!({
        "available_count": 2,
        "credits": [
            {"id": "rc_1", "reset_type": "rate_limit", "status": "available",
             "granted_at": "2026-10-01T00:00:00Z", "expires_at": "2026-12-01T00:00:00Z"},
            {"id": "rc_2", "reset_type": "rate_limit", "status": "available",
             "granted_at": "2026-10-02T00:00:00Z", "expires_at": "2026-11-01T00:00:00Z"},
            {"id": "rc_0", "reset_type": "rate_limit", "status": "redeemed",
             "granted_at": "2026-09-01T00:00:00Z", "expires_at": "2026-10-01T00:00:00Z"}
        ]
    }))
}

async fn up_consume(State(m): State<Mock>, h: HeaderMap, Json(b): Json<Value>) -> Response {
    m.consumes.lock().unwrap().push((hs(&h), b));
    let (s, v) = m
        .replies
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or((200, json!({"code": "reset", "windows_reset": 2})));
    (StatusCode::from_u16(s).unwrap(), Json(v)).into_response()
}

async fn up_usage(State(m): State<Mock>, h: HeaderMap) -> Response {
    let auth = h
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    m.usage_hits.lock().unwrap().push(auth);
    let v = m.usage.lock().unwrap().pop_front().unwrap_or_else(|| {
        json!({"rate_limit": {"limit_reached": true, "primary_window": {"used_percent": 0}},
            "rate_limit_reset_credits": {"available_count": 2}})
    });
    let gate = m.usage_gate.lock().unwrap().take();
    if let Some((started, release)) = gate {
        started.send(()).unwrap();
        release.await.unwrap();
    }
    if v.is_null() {
        StatusCode::BAD_GATEWAY.into_response()
    } else {
        Json(v).into_response()
    }
}

async fn up_ws_response(ws: WebSocketUpgrade) -> Response {
    let mut response = ws.on_upgrade(|mut socket| async move {
        while let Some(Ok(Message::Text(_))) = socket.recv().await {
            let done =
                json!({"type":"response.completed","response":{"usage":{"output_tokens":1}}});
            if socket
                .send(Message::Text(done.to_string().into()))
                .await
                .is_err()
            {
                break;
            }
        }
    });
    let h = response.headers_mut();
    h.insert("x-codex-primary-used-percent", "70".parse().unwrap());
    h.insert("x-codex-primary-window-minutes", "10080".parse().unwrap());
    h.insert(
        "x-codex-primary-reset-after-seconds",
        "604800".parse().unwrap(),
    );
    response
}

async fn up_response(Json(body): Json<Value>) -> Response {
    let model = body["model"].as_str().unwrap();
    if model == "split-quota" {
        let q = json!({"type":"codex.rate_limits","plan_type":"pro","rate_limits":{
            "primary":{"used_percent":10,"window_minutes":300,"reset_after_seconds":18000}
        }});
        let done = json!({"type":"response.completed","response":{"usage":{"output_tokens":1}}});
        return (
            [
                ("content-type", "text/event-stream"),
                ("x-codex-plan-type", "pro"),
                ("x-codex-primary-used-percent", "60"),
                ("x-codex-primary-window-minutes", "10080"),
                (
                    "x-codex-primary-reset-at",
                    &(ciallopa_usage::now_ms() / 1000 + 604800).to_string(),
                ),
            ],
            format!("data: {q}\n\ndata: {done}\n\n"),
        )
            .into_response();
    }
    if model == "reset-probe" {
        return Json(json!({"model": model})).into_response();
    }
    let (pct, input, tier) = if model == "gpt-6.2-sol" {
        ("20", 30_000, "priority")
    } else {
        ("60", 20_000, "default")
    };
    (
        [
            ("x-codex-plan-type", "pro".to_string()),
            ("x-codex-primary-used-percent", pct.to_string()),
            ("x-codex-primary-window-minutes", "10080".to_string()),
            (
                "x-codex-primary-reset-at",
                (ciallopa_usage::now_ms() / 1000 + 604800).to_string(),
            ),
        ],
        Json(
            json!({"model": model, "service_tier": tier, "usage": {"input_tokens": input, "output_tokens": 0}}),
        ),
    ).into_response()
}

struct Env {
    base: String,
    /// Root session on `base`.
    cookie: String,
    mock: Mock,
    router: Arc<NoRoute>,
    st: AppState,
    rc: ciallopa::reset_credits::ResetCredits,
    http: reqwest::Client,
    _dir: tempfile::TempDir,
}

use super::support::{app_state, http_client, serve};

async fn env() -> Env {
    env_with_router(true, None).await
}

async fn env_with_router(
    usage_enabled: bool,
    routing: Option<Arc<dyn ciallopa_core::Router>>,
) -> Env {
    let mock = Mock::default();
    let up = Router::new()
        .route("/backend-api/wham/rate-limit-reset-credits", get(up_list))
        .route(
            "/backend-api/wham/rate-limit-reset-credits/consume",
            post(up_consume),
        )
        .route("/backend-api/wham/usage", get(up_usage))
        .route(
            "/backend-api/codex/images/generations",
            post(|| async {
                (
                    [
                        ("x-codex-primary-used-percent", "20".to_owned()),
                        ("x-codex-primary-window-minutes", "10080".to_owned()),
                        (
                            "x-codex-primary-reset-at",
                            (ciallopa_usage::now_ms() / 1000 + 604800).to_string(),
                        ),
                    ],
                    Json(json!({
                        "model":"gpt-image-2","data":[{"b64_json":"YQ=="}],
                        "usage":{"input_tokens":4000,"output_tokens":1000,
                            "input_tokens_details":{"image_tokens":2000,"cached_tokens":2000,
                                "cached_tokens_details":{"image_tokens":1000}}}
                    })),
                )
            }),
        )
        .route(
            "/backend-api/codex/responses",
            post(up_response).get(up_ws_response),
        )
        .with_state(mock.clone());
    let up = serve(up).await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = Config::parse(&format!(
        "instance_id = \"inst\"\napi_keys = [{{label = \"admin\", key = \"{KEY}\"}}, {{label = \"rin\", key = \"{RIN_KEY}\", quota_share_percent = 25}}]\nupstream = \"http://{up}/backend-api\"\n\
         [upstream_opts]\ncompress_requests = false\n[usage]\nenabled = {usage_enabled}\npath = \"{}\"\n[ui]\nreset_credits_refresh_mins = 0\nquota_refresh_mins = 0\n",
        dir.path().join("u.db").display()
    ))
    .unwrap();
    let usage =
        usage_enabled.then(|| ciallopa_usage::Recorder::open_as(&cfg.usage, "inst").unwrap());
    let router = Arc::new(NoRoute::default());
    let store = Store::new(&["a", "b"]);
    store.update(|accounts| {
        for a in accounts {
            a.email = Some(format!("{}@example.test", a.id));
            a.disabled = a.id == "b";
        }
    });
    let state = app_state(
        cfg,
        Arc::new(store),
        routing.unwrap_or_else(|| router.clone()),
        usage,
    );
    let s = ciallopa::settings::Settings::new(state.clone(), None, None);
    let rc = s.reset_credits();
    let p = serve(ciallopa::build_app_with(s)).await;
    Env {
        base: format!("http://{p}"),
        cookie: super::support::root_cookie(p).await,
        mock,
        router,
        st: state,
        rc,
        http: http_client(),
        _dir: dir,
    }
}

impl Env {
    async fn consume(&self, acct: &str, body: Value) -> (u16, Value) {
        let r = self
            .http
            .post(format!(
                "{}/admin/v1/accounts/{acct}/reset-credits/consume",
                self.base
            ))
            .header("cookie", &self.cookie)
            .json(&body)
            .send()
            .await
            .unwrap();
        let s = r.status().as_u16();
        (s, r.json().await.unwrap_or(Value::Null))
    }
    async fn get(&self, path: &str) -> Value {
        self.http
            .get(format!("{}{path}", self.base))
            .header("cookie", &self.cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }
    /// A fresh viewer session on `base`.
    async fn viewer(&self) -> String {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let name = format!(
            "viewer{}",
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let addr = self.base.trim_start_matches("http://");
        super::support::user_cookie(addr, &self.cookie, &name, "viewer").await
    }
    fn n_consumes(&self) -> usize {
        self.mock.consumes.lock().unwrap().len()
    }
}

#[tokio::test]
async fn list_refresh_and_headers() {
    let e = env().await;
    let v = e.get("/usage/v1/reset-credits").await;
    // ROLE-16: no per-caller permission flags in the listing.
    for gone in ["consume_enabled", "can_consume", "is_admin"] {
        assert!(v.get(gone).is_none(), "{gone}: {v}");
    }
    assert!(v.get("auto_available").is_some(), "{v}");
    assert!(v["accounts"][0]["reset_credits"].is_null());
    let r: Value = e
        .http
        .post(format!("{}/usage/v1/reset-credits/refresh", e.base))
        .header("cookie", &e.cookie)
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rc = &r["accounts"][0]["reset_credits"];
    assert_eq!(rc["available_count"], 2);
    assert_eq!(rc["nearest_expires_at"], "2026-11-01T00:00:00Z");
    assert_eq!(rc["credits"].as_array().unwrap().len(), 3);
    let lists = e.mock.lists.lock().unwrap().clone();
    // both accounts, including the disabled "b"
    assert_eq!(lists.len(), 2);
    assert_eq!(r["accounts"][1]["reset_credits"]["available_count"], 2);
    // Refreshes run concurrently; arrival order does not identify the account.
    let h = lists
        .iter()
        .find(|headers| {
            headers
                .iter()
                .any(|(n, v)| n == "chatgpt-account-id" && v == "acct-a")
        })
        .expect("account a was refreshed");
    let get = |k: &str| h.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    assert_eq!(get("authorization").as_deref(), Some("Bearer tok-a"));
    assert_eq!(get("chatgpt-account-id").as_deref(), Some("acct-a"));
    assert!(ciallopa_core::fingerprint::validate(
        &get("user-agent").unwrap(),
        &get("originator").unwrap()
    )
    .is_some());
    assert!(get("cookie").is_none());
    // listing never consumes
    assert_eq!(e.n_consumes(), 0);
    // no key -> 401
    let s = e
        .http
        .get(format!("{}/usage/v1/reset-credits", e.base))
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(s, 401);
}

#[tokio::test]
async fn guards_session_role_confirm_json_origin() {
    let e = env().await;
    let url = format!("{}/admin/v1/accounts/a/reset-credits/consume", e.base);
    // wrong confirm
    assert_eq!(e.consume("a", json!({"confirm": "b"})).await.0, 400);
    assert_eq!(e.consume("a", json!({})).await.0, 400);
    // no session, or a runtime API key instead of one
    for key in [None, Some(KEY)] {
        let mut rb = e.http.post(&url).json(&json!({"confirm": "a"}));
        if let Some(key) = key {
            rb = rb.bearer_auth(key);
        }
        assert_eq!(rb.send().await.unwrap().status(), 401);
    }
    // ROLE-15: a viewer may not spend a credit
    let s = e
        .http
        .post(&url)
        .header("cookie", e.viewer().await)
        .json(&json!({"confirm": "a"}))
        .send()
        .await
        .unwrap();
    assert_eq!(s.status(), 403);
    // form body (no preflight) rejected
    let s = e
        .http
        .post(&url)
        .header("cookie", &e.cookie)
        .header("content-type", "text/plain")
        .body(r#"{"confirm":"a"}"#)
        .send()
        .await
        .unwrap();
    assert!(matches!(s.status().as_u16(), 400 | 415), "{}", s.status());
    // a cross-site browser call is rejected even with a valid session
    for (h, v) in [
        ("origin", "https://evil.example"),
        ("sec-fetch-site", "cross-site"),
    ] {
        let s = e
            .http
            .post(&url)
            .header("cookie", format!("{}; CF_Authorization=x", e.cookie))
            .header(h, v)
            .json(&json!({"confirm": "a"}))
            .send()
            .await
            .unwrap();
        assert_eq!(s.status(), 403, "{h}: {v}");
    }
    // unknown account
    assert_eq!(e.consume("zz", json!({"confirm": "zz"})).await.0, 404);
    assert_eq!(e.n_consumes(), 0);
}

#[tokio::test]
async fn reset_result_updates_cache_cooldown_and_audit() {
    let e = env().await;
    let (code, w) = ("reset", 2);
    e.mock
        .replies
        .lock()
        .unwrap()
        .push_back((200, json!({"code": code, "windows_reset": w})));
    let (s, v) = e.consume("a", json!({"confirm": "a"})).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["code"], code);
    assert_eq!(v["windows_reset"], w);
    assert_eq!(v["status"], "done");
    assert_eq!(v["reused_redeem_request_id"], false);
    assert_eq!(v["reset_credits"]["available_count"], 2);
    if code == "reset" {
        assert!(v["rate_limit"].is_object());
        assert_eq!(v["cooldown_cleared"], true);
    } else {
        assert!(v.get("cooldown_cleared").is_none(), "{v}");
    }
    // Only the successful reset lifts the usage-limit cooldown.
    assert_eq!(*e.router.0.lock().unwrap(), ["a"]);
    let c = e.mock.consumes.lock().unwrap().clone();
    assert_eq!(c.len(), 1);
    let ids: std::collections::HashSet<String> = c
        .iter()
        .map(|(_, b)| b["redeem_request_id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(ids.len(), 1);
    assert!(c[0].1.get("credit_id").is_none());
    let h = &c[0].0;
    assert!(h
        .iter()
        .any(|(k, v)| k == "authorization" && v == "Bearer tok-a"));
    assert!(h
        .iter()
        .any(|(k, v)| k == "content-type" && v == "application/json"));
    let v = e.get("/usage/v1/reset-credits").await;
    let at = v["attempts"].as_array().unwrap();
    assert_eq!(at.len(), 1);
    assert_eq!(at[0]["code"], "reset");
    // A manual use names no key and no user (the actor goes to the audit log only).
    assert!(at[0]["key"].is_null(), "{}", at[0]);
    assert_eq!(at[0]["instance"], "inst");
}

#[tokio::test]
async fn idempotent_retry_reuses_id() {
    let e = env().await;
    {
        let mut r = e.mock.replies.lock().unwrap();
        r.push_back((502, json!({"error": "bad gateway"})));
        r.push_back((200, json!({"code": "already_redeemed", "windows_reset": 0})));
    }
    let (s1, v1) = e
        .consume("a", json!({"confirm": "a", "credit_id": "rc_2"}))
        .await;
    assert_eq!(s1, 502, "{v1}");
    assert_eq!(v1["status"], "pending");
    // another account / credit gets its own id
    let (s2, v2) = e
        .consume("a", json!({"confirm": "a", "credit_id": "rc_2"}))
        .await;
    assert_eq!(s2, 200, "{v2}");
    assert_eq!(v2["reused_redeem_request_id"], true);
    assert_eq!(v1["redeem_request_id"], v2["redeem_request_id"]);
    let c = e.mock.consumes.lock().unwrap().clone();
    assert_eq!(c[0].1["redeem_request_id"], c[1].1["redeem_request_id"]);
    assert_eq!(c[1].1["credit_id"], "rc_2");
    // next attempt after a definitive answer is fresh
    let (_, v3) = e
        .consume("a", json!({"confirm": "a", "credit_id": "rc_2"}))
        .await;
    assert_ne!(v3["redeem_request_id"], v2["redeem_request_id"]);
    let at = e.get("/usage/v1/reset-credits").await["attempts"].clone();
    let st: Vec<&str> = at
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["status"].as_str().unwrap())
        .collect();
    assert_eq!(st, ["done", "done", "superseded"]);
    // explicit id from the client is honoured
    let (_, v4) = e
        .consume("b", json!({"confirm": "b", "redeem_request_id": "abc-123"}))
        .await;
    assert_eq!(v4["redeem_request_id"], "abc-123");
    assert_eq!(
        e.consume("b", json!({"confirm": "b", "redeem_request_id": "x y"}))
            .await
            .0,
        400
    );
}

#[tokio::test]
async fn recovered_receipt_checks_quota_once_before_clearing_cooldown() {
    let e = env().await;
    e.mock.replies.lock().unwrap().extend([
        (502, json!({"error": "response lost"})),
        (200, json!({"code": "already_redeemed", "windows_reset": 0})),
    ]);
    e.mock
        .usage
        .lock()
        .unwrap()
        .push_back(json!({"rate_limit": {
            "allowed": true, "limit_reached": false, "primary_window": {"used_percent": 0}
        }}));
    let body = json!({"confirm": "a", "credit_id": "rc_2"});
    let (_, first) = e.consume("a", body.clone()).await;
    let (_, recovered) = e.consume("a", body).await;
    assert_eq!(first["redeem_request_id"], recovered["redeem_request_id"]);
    assert_eq!(recovered["code"], "already_redeemed");
    assert_eq!(recovered["cooldown_cleared"], true);
    assert_eq!(*e.router.0.lock().unwrap(), ["a"]);
    assert_eq!(e.mock.usage_hits.lock().unwrap().len(), 1);
    let lists = e.mock.lists.lock().unwrap().len();
    for _ in 0..10 {
        e.get("/usage/v1/reset-credits").await;
    }
    assert_eq!(
        e.n_consumes(),
        2,
        "a receipt must not trigger another reset"
    );
    assert_eq!(e.mock.usage_hits.lock().unwrap().len(), 1);
    assert_eq!(e.mock.lists.lock().unwrap().len(), lists);
}

#[tokio::test]
async fn transient_http_errors_keep_the_request_id_and_do_not_query_quota() {
    for status in [408, 429, 500, 502, 503] {
        let e = env().await;
        e.mock
            .replies
            .lock()
            .unwrap()
            .push_back((status, json!({"detail": "retry later"})));
        let body = json!({"confirm": "a", "credit_id": "rc_2"});
        let (_, first) = e.consume("a", body.clone()).await;
        assert_eq!(first["status"], "pending", "HTTP {status}: {first}");
        assert!(e.mock.usage_hits.lock().unwrap().is_empty());
        assert!(e.mock.lists.lock().unwrap().is_empty());
        let (_, retry) = e.consume("a", body).await;
        assert_eq!(first["redeem_request_id"], retry["redeem_request_id"]);
        assert_eq!(retry["code"], "reset");
        assert_eq!(e.n_consumes(), 2);
    }
}

#[tokio::test]
async fn recovered_receipt_does_not_clear_cooldown_without_restored_quota() {
    for rate_limit in [
        json!({"allowed": false, "limit_reached": false}),
        json!({"allowed": true, "limit_reached": true}),
        json!({"limit_reached": false}),
    ] {
        let e = env().await;
        e.mock
            .replies
            .lock()
            .unwrap()
            .push_back((200, json!({"code": "already_redeemed"})));
        e.mock
            .usage
            .lock()
            .unwrap()
            .push_back(json!({"rate_limit": rate_limit}));
        let (_, response) = e
            .consume("a", json!({"confirm": "a", "credit_id": "rc_2"}))
            .await;
        assert_eq!(response["status"], "done");
        assert!(e.router.0.lock().unwrap().is_empty());
        assert!(response.get("cooldown_cleared").is_none());
        assert_eq!(e.mock.usage_hits.lock().unwrap().len(), 1);
        assert_eq!(e.n_consumes(), 1);
    }
}

#[tokio::test]
async fn failed_quota_refresh_keeps_the_same_throttle_and_never_consumes() {
    let e = env().await;
    e.mock
        .usage
        .lock()
        .unwrap()
        .push_back(json!({"unexpected": "no quota windows"}));
    let post = || {
        e.http
            .post(format!("{}/admin/v1/accounts/a/quota-refresh", e.base))
            .header("cookie", &e.cookie)
            .json(&json!({}))
            .send()
    };
    let first: Value = post().await.unwrap().json().await.unwrap();
    assert_eq!(first["error"]["kind"], "decode");
    for _ in 0..10 {
        let result: Value = post().await.unwrap().json().await.unwrap();
        assert_eq!(result["error"]["kind"], "rate_limited");
        assert!(result["error"]["retry_after_s"].as_u64().unwrap() <= 30);
    }
    assert_eq!(e.mock.usage_hits.lock().unwrap().len(), 1);
    assert!(e.mock.lists.lock().unwrap().is_empty());
    assert_eq!(e.n_consumes(), 0);
    assert!(!e.rc.auto().is_on("a"));
}

#[tokio::test]
async fn pending_blocks_a_different_spend() {
    // Core #2: account-level attempt with unknown outcome, then a card-level click must not
    // create a second redeem id (would spend two cards).
    let e = env().await;
    {
        let mut r = e.mock.replies.lock().unwrap();
        r.push_back((502, json!({"error": "bad gateway"})));
        r.push_back((200, json!({"code": "reset", "windows_reset": 1})));
    }
    let (s1, v1) = e.consume("a", json!({"confirm": "a"})).await;
    assert_eq!(s1, 502, "{v1}");
    let rid = v1["redeem_request_id"].clone();
    // different credit → 409 with the pending attempt, upstream untouched
    let (s2, v2) = e
        .consume("a", json!({"confirm": "a", "credit_id": "rc_1"}))
        .await;
    assert_eq!(s2, 409, "{v2}");
    assert_eq!(v2["pending"]["redeem_request_id"], rid);
    assert!(v2["pending"]["credit_id"].is_null());
    // a foreign explicit id is refused too
    let (s3, _) = e
        .consume("a", json!({"confirm": "a", "redeem_request_id": "other-1"}))
        .await;
    assert_eq!(s3, 409);
    assert_eq!(e.n_consumes(), 1);
    // retrying the same attempt is allowed and reuses the id
    let (s4, v4) = e
        .consume("a", json!({"confirm": "a", "redeem_request_id": rid}))
        .await;
    assert_eq!(s4, 200, "{v4}");
    assert_eq!(v4["redeem_request_id"], rid);
    let c = e.mock.consumes.lock().unwrap().clone();
    assert_eq!(c.len(), 2);
    assert_eq!(c[0].1["redeem_request_id"], c[1].1["redeem_request_id"]);
}

#[tokio::test]
async fn refresh_needs_a_session_and_csrf() {
    let e = env().await;
    let url = format!("{}/usage/v1/reset-credits/refresh", e.base);
    // no JSON content type
    let r = e
        .http
        .post(&url)
        .header("cookie", &e.cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    // a foreign cookie or an API key never authenticates (Cloudflare Access adds CF_Authorization)
    for rb in [
        e.http.post(&url).header("cookie", "CF_Authorization=x"),
        e.http.post(&url).bearer_auth(KEY),
    ] {
        assert_eq!(rb.json(&json!({})).send().await.unwrap().status(), 401);
    }
    // cross-site browser calls are rejected even with a valid session
    for hs in [
        &[("origin", "https://evil.example")][..],
        &[("origin", "null")][..],
        &[("sec-fetch-site", "cross-site")][..],
        &[
            ("sec-fetch-site", "same-site"),
            ("origin", "https://a.example"),
        ][..],
    ] {
        let mut rb = e
            .http
            .post(&url)
            .header("cookie", &e.cookie)
            .json(&json!({}));
        for (h, v) in hs {
            rb = rb.header(*h, *v);
        }
        assert_eq!(rb.send().await.unwrap().status(), 403, "{hs:?}");
    }
    assert!(e.mock.lists.lock().unwrap().is_empty());
    // the management page behind Cloudflare Access: same-origin fetch that carries the Access
    // cookie next to the session, and a public Origin that differs from the proxied Host
    let both = format!("{}; CF_Authorization=eyJ.x.y", e.cookie);
    let r = e
        .http
        .post(&url)
        .header("cookie", &both)
        .header("origin", "https://cpa.example.com")
        .header("x-forwarded-host", "cpa.example.com")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let r = e
        .http
        .post(&url)
        .header("cookie", &both)
        .header("origin", "https://cpa.example.com")
        .header("sec-fetch-site", "same-origin")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_ne!(r.status(), 400);
    assert_ne!(r.status(), 403);
}

#[tokio::test]
async fn listing_and_quota_refresh_never_spend_an_enabled_manual_credit() {
    let e = env().await;
    for path in [
        "/usage/v1/reset-credits/refresh",
        "/admin/v1/accounts/a/quota-refresh",
    ] {
        let response = e
            .http
            .post(format!("{}{path}", e.base))
            .header("cookie", &e.cookie)
            .json(&json!({"account": "a"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
    }
    for _ in 0..10 {
        e.get("/usage/v1/reset-credits").await;
    }
    assert_eq!(e.n_consumes(), 0);
    assert_eq!(e.mock.lists.lock().unwrap().len(), 1);
    assert_eq!(e.mock.usage_hits.lock().unwrap().len(), 1);
    assert!(!e.rc.auto().is_on("a"));
}

#[tokio::test]
async fn quota_refresh_stores_snapshot_and_rate_limits() {
    let e = env().await;
    let post = |path: &str| {
        e.http
            .post(format!("{}{path}", e.base))
            .header("cookie", &e.cookie)
            .json(&json!({}))
            .send()
    };
    let r: Value = post("/admin/v1/accounts/a/quota-refresh")
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["quota"]["primary"]["used_pct"], 0.0);
    // display-only fields of the same answer, also kept for the management page
    assert_eq!(r["usage_available_count"], 2, "{r}");
    assert!(r["allowed"].is_null(), "default mock omits allowed: {r}");
    assert_eq!(r["limit_reached"], true, "{r}");
    assert!(
        r.get("cooldown_cleared").is_none(),
        "missing allowed must not clear: {r}"
    );
    assert!(
        e.router.0.lock().unwrap().is_empty(),
        "clear_quota not called"
    );
    let l = e.get("/usage/v1/reset-credits").await;
    let a = l["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["account"] == "a")
        .unwrap();
    assert_eq!(a["reset_credits"]["usage_available_count"], 2, "{l}");
    assert_eq!(a["reset_credits"]["limit_reached"], true, "{l}");
    assert!(
        a["reset_credits"]["available_count"].is_null(),
        "listing untouched: {l}"
    );
    // the same account again within 30 s: not asked upstream
    let r: Value = post("/admin/v1/accounts/a/quota-refresh")
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r["error"]["kind"], "rate_limited", "{r}");
    let all: Value = post("/admin/v1/accounts/quota-refresh")
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(all["ok"], 1, "b asked, a skipped: {all}");
    assert_eq!(all["skipped"], 1, "{all}");
    assert_eq!(
        all["failed"], 0,
        "a rate-limited account is not a failure: {all}"
    );
    assert_eq!(all["results"][0]["error"]["kind"], "rate_limited");
    // stored with observer "manual" (usage writer batch)
    let mut seen = false;
    for _ in 0..50 {
        let q = e.get("/usage/v1/quota").await;
        if q["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x["quota"]["observed_by"] == "manual")
        {
            seen = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(seen, "manual snapshot stored");
    // CSRF rules as other management POSTs
    let s = e
        .http
        .post(format!("{}/admin/v1/accounts/a/quota-refresh", e.base))
        .header("cookie", &e.cookie)
        .body("{}")
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(s, 400);
    assert_eq!(e.n_consumes(), 0);
}

#[tokio::test]
async fn quota_refresh_cooldown_table() {
    // Each pair uses distinct accounts, so the per-account throttle remains exercised.
    for cases in [
        [
            (Some(true), Some(false), true),
            (Some(false), Some(false), false),
        ],
        [(Some(true), Some(true), false), (None, Some(false), false)],
    ] {
        let e = env().await;
        for (account, (allowed, reached, clears)) in ["a", "b"].into_iter().zip(cases) {
            let mut rate_limit =
                json!({"primary_window": {"used_percent": 10.0, "reset_after_seconds": 600}});
            if let Some(v) = allowed {
                rate_limit["allowed"] = json!(v);
            }
            if let Some(v) = reached {
                rate_limit["limit_reached"] = json!(v);
            }
            e.mock
                .usage
                .lock()
                .unwrap()
                .push_back(json!({"rate_limit": rate_limit,
                "rate_limit_reset_credits": {"available_count": 1}}));
            let r: Value = e
                .http
                .post(format!(
                    "{}/admin/v1/accounts/{account}/quota-refresh",
                    e.base
                ))
                .header("cookie", &e.cookie)
                .json(&json!({}))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(r["ok"], true, "{r}");
            assert_eq!(r["allowed"], json!(allowed), "{r}");
            assert_eq!(r["limit_reached"], json!(reached), "{r}");
            assert_eq!(r.get("cooldown_cleared").is_some(), clears, "{r}");
            assert_eq!(
                e.router.0.lock().unwrap().iter().any(|a| a == account),
                clears
            );
        }
        assert_eq!(e.n_consumes(), 0, "quota refresh never consumes a card");
    }
}

#[tokio::test]
async fn quota_auto_switch_and_opted_in_refresh() {
    let e = env().await;
    let list = e.get("/usage/v1/reset-credits").await;
    assert_eq!(list["quota_refresh_mins"], 0, "{list}");
    assert_eq!(list["refresh_mins"], 0, "{list}");
    assert_eq!(list["quota_refresh_max_mins"], 0, "{list}");
    assert_eq!(list["refresh_max_mins"], 0, "{list}");
    assert_eq!(list["accounts"][0]["quota_auto"], false);
    assert_eq!(list["accounts"][1]["quota_auto"], false);

    // viewers cannot change the switch
    let viewer = e.viewer().await;
    let s = e
        .http
        .post(format!("{}/admin/v1/accounts/a/quota-refresh/auto", e.base))
        .header("cookie", viewer)
        .json(&json!({"enabled": true}))
        .send()
        .await
        .unwrap()
        .status()
        .as_u16();
    assert_eq!(s, 403);

    let r = e
        .http
        .post(format!("{}/admin/v1/accounts/a/quota-refresh/auto", e.base))
        .header("cookie", &e.cookie)
        .json(&json!({"enabled": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "{}", r.text().await.unwrap_or_default());
    let list = e.get("/usage/v1/reset-credits").await;
    let a = list["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["account"] == "a")
        .unwrap();
    let b = list["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["account"] == "b")
        .unwrap();
    assert_eq!(a["quota_auto"], true, "{list}");
    assert_eq!(b["quota_auto"], false, "{list}");

    // Only opted-in `a` is asked (disabled `b` is not opted in).
    e.mock.usage_hits.lock().unwrap().clear();
    ciallopa::reset_credits::quota_refresh_opted_in(&e.st, &e.rc).await;
    let hits = e.mock.usage_hits.lock().unwrap().clone();
    assert_eq!(hits.len(), 1, "only opted-in account: {hits:?}");
    assert_eq!(hits[0], "Bearer tok-a");

    // Opt in `b` (disabled still refreshes when opted in, like manual).
    let r = e
        .http
        .post(format!("{}/admin/v1/accounts/b/quota-refresh/auto", e.base))
        .header("cookie", &e.cookie)
        .json(&json!({"enabled": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    e.mock.usage_hits.lock().unwrap().clear();
    ciallopa::reset_credits::quota_refresh_opted_in(&e.st, &e.rc).await;
    let mut hits = e.mock.usage_hits.lock().unwrap().clone();
    hits.sort();
    assert_eq!(hits, vec!["Bearer tok-b".to_string()], "{hits:?}");

    // Debounced persist
    let rec = e.st.usage.clone().unwrap();
    e.rc.flush(e.st.usage.as_ref().unwrap());
    let stored = rec.kv_get("quota_refresh_auto_accounts").unwrap();
    let mut ids: Vec<String> = serde_json::from_str(stored.as_deref().unwrap_or("[]")).unwrap();
    ids.sort();
    assert_eq!(ids, vec!["a", "b"]);
}

#[tokio::test]
async fn quota_auto_forget_on_account_removal_via_switch_off() {
    let e = env().await;
    e.rc.quota_auto().set("a", true);
    assert!(e.rc.quota_auto().is_on("a"));
    e.rc.forget("a");
    assert!(!e.rc.quota_auto().is_on("a"));
}

#[tokio::test]
async fn quota_shows_purchased_credits() {
    let e = env().await;
    e.mock.usage.lock().unwrap().push_back(json!({
        "plan_type": "pro",
        "rate_limit": {"limit_reached": true, "primary_window":
            {"used_percent": 100, "limit_window_seconds": 604800, "reset_after_seconds": 86400}},
        "credits": {"has_credits": true, "unlimited": false, "balance": "812.5"}
    }));
    let post = |path: String, body: Value| {
        e.http
            .post(format!("{}{path}", e.base))
            .header("cookie", &e.cookie)
            .json(&body)
            .send()
    };
    let r: Value = post("/admin/v1/accounts/a/quota-refresh".into(), json!({}))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r["ok"], true, "{r}");
    let mut credits = Value::Null;
    for _ in 0..50 {
        let q = e.get("/usage/v1/quota").await;
        credits = q["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["quota"]["observed_by"] == "manual")
            .map(|x| x["quota"]["credits"].clone())
            .unwrap_or(Value::Null);
        if !credits.is_null() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(credits["has_credits"], true, "{credits}");
    assert_eq!(credits["unlimited"], false, "{credits}");
    assert_eq!(credits["balance"], 812.5, "{credits}");
}

fn week(pct: f64, reset: SystemTime) -> QuotaSnapshot {
    QuotaSnapshot {
        plan: Some("pro".into()),
        primary: Some(QuotaWindow {
            used_percent: pct,
            window_minutes: Some(10080),
            resets_at: Some(reset),
        }),
        secondary: None,
    }
}

fn week_usage(pct: f64) -> Value {
    json!({"plan_type": "pro", "rate_limit": {
        "allowed": true, "limit_reached": false,
        "primary_window": {"used_percent": pct, "limit_window_seconds": 604800, "reset_after_seconds": 604800},
    }})
}

fn limited_route() -> RouteRequest {
    RouteRequest {
        model: "gpt-6.2-sol".into(),
        client_key_label: Some(Arc::from("rin")),
        quota_share_percent: Some(25),
        ..Default::default()
    }
}

#[tokio::test]
async fn manual_and_automatic_quota_sync_store_the_router_attempt_time() {
    let router = Arc::new(ciallopa_routing::CpaRouter::new(Default::default()));
    let e = env_with_router(true, Some(router.clone())).await;
    assert!(e.rc.quota_auto().set("b", true));
    e.mock
        .usage
        .lock()
        .unwrap()
        .extend([week_usage(20.0), week_usage(30.0)]);

    let reply: Value = e
        .http
        .post(format!("{}/admin/v1/accounts/a/quota-refresh", e.base))
        .header("cookie", &e.cookie)
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reply["ok"], true, "{reply}");
    ciallopa::reset_credits::quota_refresh_opted_in(&e.st, &e.rc).await;

    let rec = e.st.usage.as_ref().unwrap();
    rec.flush_blocking().unwrap();
    let db = rusqlite::Connection::open(&e.st.config.load().usage.path).unwrap();
    let baselines = router.cycle_share_baselines();
    for (id, pct) in [("a", 20.0), ("b", 30.0)] {
        let stored: (f64, Option<i64>) = db
            .query_row(
                "SELECT q.p_pct, q.attempt_at_ms FROM quota_obs q
                 JOIN labels a ON a.id=q.account WHERE a.name=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(stored, (pct, Some(baselines[id].baseline_started_ms)));
    }
}

#[tokio::test]
async fn reset_card_invalidates_cycle_when_usage_refresh_fails() {
    let router = Arc::new(ciallopa_routing::CpaRouter::new(Default::default()));
    let e = env_with_router(true, Some(router.clone())).await;
    let id = "a".to_string();
    let old = SystemTime::now() - Duration::from_secs(2);
    let end = old + Duration::from_secs(604800);
    router.observe_quota(&id, &week(0.0, end), old);
    router.record_key_usage(&id, "rin", 1.0, old);
    router.observe_quota(&id, &week(70.0, end), old);
    assert!(router.key_share_exhausted(&limited_route(), &id));
    let probe = || {
        e.http
            .post(format!("{}/v1/responses", e.base))
            .bearer_auth(RIN_KEY)
            .json(&json!({"model": "reset-probe"}))
            .send()
    };
    assert_eq!(probe().await.unwrap().status(), 429);

    let body = json!({"confirm": "a", "credit_id": "rc_1"});
    for (http, payload, expected) in [
        (400, json!({}), "failed"),
        (200, json!({"code": "nothing_to_reset"}), "done"),
        (200, json!({"code": "no_credit"}), "done"),
        (502, json!({}), "pending"),
    ] {
        e.mock.replies.lock().unwrap().push_back((http, payload));
        let (_, reply) = e.consume("a", body.clone()).await;
        assert_eq!(reply["status"], expected, "{reply}");
        assert!(router.key_share_exhausted(&limited_route(), &id));
        assert_eq!(
            router.cycle_share_snapshot(&id).unwrap().current_used_pct,
            70.0
        );
    }
    e.mock
        .usage
        .lock()
        .unwrap()
        .extend([week_usage(70.0), Value::Null]);
    let (started, sent) = oneshot::channel();
    let (release, wait) = oneshot::channel();
    *e.mock.usage_gate.lock().unwrap() = Some((started, wait));
    let refresh = || {
        e.http
            .post(format!("{}/admin/v1/accounts/a/quota-refresh", e.base))
            .header("cookie", &e.cookie)
            .json(&json!({}))
            .send()
    };
    let delayed = tokio::spawn(refresh());
    sent.await.unwrap();
    let (status, reply) = e.consume("a", body).await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["code"], "reset");
    assert!(!router.key_share_exhausted(&limited_route(), &id));
    assert!(router.cycle_share_snapshot(&id).is_none());
    let rec = e.st.usage.as_ref().unwrap();
    let saved: Value =
        serde_json::from_str(&rec.kv_get("cycle_share_state_v2").unwrap().unwrap()).unwrap();
    assert_eq!(saved[&id]["fresh_reset"], true);

    // A pre-reset request finishes after the card is consumed.
    router.observe_quota(&id, &week(70.0, end), old);
    router.record_key_usage(&id, "rin", 5.0, old);
    assert!(router.cycle_share_snapshot(&id).is_none());
    let r = probe().await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.json::<Value>().await.unwrap()["model"], "reset-probe");

    release.send(()).unwrap();
    let old_reply: Value = delayed.await.unwrap().unwrap().json().await.unwrap();
    assert_eq!(old_reply["ok"], true, "{old_reply}");
    assert!(
        router.cycle_share_snapshot(&id).is_none(),
        "stale refresh resurrected the reset window"
    );

    e.rc.forget(&id); // Allow a new query immediately instead of waiting for the poll throttle.
    e.mock.usage.lock().unwrap().push_back(week_usage(2.0));
    let reply: Value = refresh().await.unwrap().json().await.unwrap();
    assert_eq!(reply["ok"], true, "{reply}");
    let snap = router.cycle_share_snapshot(&id).unwrap();
    assert_eq!(snap.baseline_used_pct, 0.0);
    assert_eq!(snap.current_used_pct, 2.0);
    assert!(snap.keys.is_empty());
    let saved: Value =
        serde_json::from_str(&rec.kv_get("cycle_share_state_v2").unwrap().unwrap()).unwrap();
    assert_eq!(saved[&id]["fresh_reset"], false);
}

#[tokio::test]
async fn quota_refresh_and_account_cycle_share_work_without_usage_db() {
    let router = Arc::new(ciallopa_routing::CpaRouter::new(Default::default()));
    let e = env_with_router(false, Some(router.clone())).await;
    let id = "a".to_string();
    e.mock.usage.lock().unwrap().push_back(week_usage(20.0));
    let reply: Value = e
        .http
        .post(format!("{}/admin/v1/accounts/a/quota-refresh", e.base))
        .header("cookie", &e.cookie)
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reply["ok"], true, "{reply}");
    let a = e.get("/admin/v1/accounts").await;
    assert_eq!(a["usage_enabled"], false);
    let live = &a["accounts"][0]["cycle_share"];
    assert_eq!(live["window_minutes"], 10080);
    assert_eq!(live["baseline_used_pct"], 20.0);
    assert_eq!(live["current_used_pct"], 20.0);
    assert_eq!(live["distributable_pct"], 80.0);
    assert_eq!(live["keys"], json!([]));

    // The auto sweep shares the same sync path, even with no store installed.
    e.rc.forget(&id); // Reset only the management poll's 30s throttle.
    assert!(e.rc.quota_auto().set(&id, true));
    router.record_key_usage(&id, "rin", 1.0, SystemTime::now());
    e.mock.usage.lock().unwrap().push_back(week_usage(50.0));
    ciallopa::reset_credits::quota_refresh_opted_in(&e.st, &e.rc).await;
    let live = e.get("/admin/v1/accounts").await;
    assert_eq!(
        live["accounts"][0]["cycle_share"]["keys"],
        json!([{"label": "rin", "weight_share": 1.0, "used_pct": 30.0, "credits": 1.0}])
    );
    assert!(router.key_share_exhausted(&limited_route(), &id));
}

#[tokio::test]
async fn restart_reuses_windows_only_across_same_plan_observations() {
    use ciallopa_usage::QuotaObs;
    let router = Arc::new(ciallopa_routing::CpaRouter::new(Default::default()));
    let e = env_with_router(true, Some(router.clone())).await;
    let rec = e.st.usage.as_ref().unwrap();
    let id = "a".to_string();
    let plan = |name: &str| QuotaObs {
        plan: Some(name.into()),
        ..Default::default()
    };
    let week = QuotaObs {
        p_pct: Some(25.0),
        p_reset: Some(ciallopa_usage::now_ms() / 1000 + 604800),
        p_window_min: Some(10080),
        ..plan("plus")
    };
    let at = ciallopa_usage::now_ms() - 10;
    let observe = |quota, ms| {
        assert!(rec.observe_quota_with_id_at(rec.ids.next_at(ms), &id, "manual", quota, Some(ms)));
    };
    router.observe_quota(
        &id,
        &week.routing_snapshot(),
        SystemTime::UNIX_EPOCH + Duration::from_millis(at as u64),
    );
    observe(week, at);
    // Leave the checkpoint in place to exercise replay even after a plan change.
    for (offset, (name, expected)) in [("plus", Some(25.0)), ("free", None), ("plus", None)]
        .into_iter()
        .enumerate()
    {
        observe(plan(name), at + offset as i64 + 1);
        rec.flush_blocking().unwrap();
        let hydrated = Arc::new(ciallopa_routing::CpaRouter::new(Default::default()));
        ciallopa::hydrate_cycle_shares(&AppState {
            router: hydrated.clone(),
            ..e.st.clone()
        })
        .await;
        assert_eq!(
            hydrated
                .cycle_share_snapshot(&id)
                .map(|s| s.current_used_pct),
            expected,
            "{name}",
        );
    }
    rec.shutdown();
}

async fn restart_quota(e: &Env) -> AppState {
    let rec = e.st.usage.as_ref().unwrap();
    rec.flush_blocking().unwrap();
    rec.shutdown();
    let reopened = ciallopa_usage::Recorder::open_as(&e.st.config.load().usage, "inst").unwrap();
    let restarted = AppState {
        router: Arc::new(ciallopa_routing::CpaRouter::new(Default::default())),
        usage: Some(reopened),
        ..e.st.clone()
    };
    ciallopa::hydrate_cycle_shares(&restarted).await;
    restarted
}

#[tokio::test]
async fn restart_quota_full_short_only_manual_refresh_blocks_http_and_ws() {
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Error};
    let router = Arc::new(ciallopa_routing::CpaRouter::new(Default::default()));
    let e = env_with_router(true, Some(router.clone())).await;
    e.mock.usage.lock().unwrap().push_back(json!({
        "plan_type": "pro", "rate_limit": {"allowed": false, "limit_reached": true,
            "primary_window": {"used_percent": 100, "limit_window_seconds": 18000, "reset_after_seconds": 18000}}
    }));
    let refresh: Value = e
        .http
        .post(format!("{}/admin/v1/accounts/a/quota-refresh", e.base))
        .header("cookie", &e.cookie)
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(refresh["ok"], true, "{refresh}");
    let id = "a".to_owned();
    assert!(router.has_full_window(&id));
    assert!(router.cycle_share_baselines().is_empty());

    let restarted = restart_quota(&e).await;
    assert!(restarted.router.has_full_window(&id));
    assert!(restarted.router.cycle_share_baselines().is_empty());
    let addr = serve(ciallopa::build_app(restarted.clone())).await;
    let accounts: Value = e
        .http
        .get(format!("http://{addr}/admin/v1/accounts"))
        .header("cookie", super::support::mgmt(&addr).await)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(accounts["accounts"][0]["quota_full"], true);
    let post = |key| {
        e.http
            .post(format!("http://{addr}/v1/responses"))
            .bearer_auth(key)
            .json(&json!({"model":"reset-probe"}))
            .send()
    };
    let blocked = post(RIN_KEY).await.unwrap();
    assert_eq!(blocked.status(), 429);
    assert_eq!(
        blocked.json::<Value>().await.unwrap()["error"]["code"],
        "api_key_spend_limit_exceeded"
    );
    let mut req = format!("ws://{addr}/v1/responses")
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("x-api-key", RIN_KEY.parse().unwrap());
    let Err(Error::Http(blocked)) = tokio_tungstenite::connect_async(req).await else {
        panic!("expected WS cap rejection");
    };
    assert_eq!(blocked.status(), 429);
    assert_eq!(post(KEY).await.unwrap().status(), 200);
    restarted.usage.unwrap().shutdown();
}

#[tokio::test]
async fn restart_quota_keeps_week_header_after_short_only_sse_frame() {
    let router = Arc::new(ciallopa_routing::CpaRouter::new(Default::default()));
    let e = env_with_router(true, Some(router.clone())).await;
    let id = "a".to_owned();
    router.reset_account_quota(&id, SystemTime::now());
    let reply = e
        .http
        .post(format!("{}/v1/responses", e.base))
        .bearer_auth(RIN_KEY)
        .json(&json!({"model":"split-quota","stream":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status(), 200);
    assert!(reply.text().await.unwrap().contains("response.completed"));
    let before = router.cycle_share_snapshot(&id).unwrap();
    assert_eq!(before.current_used_pct, 60.);
    assert!(router.key_share_exhausted(&limited_route(), &id));
    let restarted = restart_quota(&e).await;
    assert_eq!(restarted.router.cycle_share_snapshot(&id), Some(before));
    assert!(restarted.router.key_share_exhausted(&limited_route(), &id));
    let live = router.cycle_share_baselines();
    assert_eq!(live[&id].checkpoint_usage_ids.len(), 1);
    assert_eq!(restarted.router.cycle_share_baselines(), live);
    restarted.usage.unwrap().shutdown();
}

#[tokio::test]
async fn short_window_only_refresh_preserves_exhaustion_across_restart() {
    let router = Arc::new(ciallopa_routing::CpaRouter::new(Default::default()));
    let e = env_with_router(true, Some(router.clone())).await;
    let request = |model: &str| {
        e.http
            .post(format!("{}/v1/responses", e.base))
            .json(&json!({"model": model}))
    };
    for (req, want) in [
        (request("gpt-6.2-sol").header("x-api-key", RIN_KEY), 200),
        (request("unknown-model").bearer_auth(KEY), 200),
        (request("gpt-6.2-sol").bearer_auth(RIN_KEY), 429),
    ] {
        let r = req.send().await.unwrap();
        let status = r.status().as_u16();
        if want == 429 {
            assert!(r.headers().get("retry-after").is_none());
        }
        let body = r.text().await.unwrap();
        assert_eq!(status, want, "{body}");
        if want == 429 {
            let body: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(body["error"]["code"], "api_key_spend_limit_exceeded");
        }
    }
    let id = "a".to_string();
    let before = router.cycle_share_snapshot(&id).unwrap();
    assert_eq!(before.baseline_used_pct, 20.0);
    assert_eq!(before.distributable_pct * 0.25, 20.0);
    assert_eq!(before.current_used_pct, 60.0);
    let rin = before.keys.iter().find(|key| key.label == "rin").unwrap();
    // The first completion owns the entire interval from 20% to 60%.
    assert_eq!(rin.used_pct, 40.0, "{before:?}");

    let rec = e.st.usage.as_ref().unwrap();
    rec.flush_blocking().unwrap();
    let checkpoint = rec.kv_get("cycle_share_state_v2").unwrap().unwrap();
    assert!(checkpoint.contains(&id));
    let summary = e
        .get("/usage/v1/summary?group=key&error=key_account_cap")
        .await;
    let groups = summary["summary"]["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 1, "{summary}");
    assert_eq!(groups[0]["group"], json!({"key": "rin"}));
    assert_eq!(groups[0]["count"], 1);
    assert_eq!(groups[0]["failure_classes"], json!({"quota": 1}));

    e.mock.usage.lock().unwrap().push_back(json!({
        "plan_type": "pro", "rate_limit": {"allowed": true, "limit_reached": false,
            "primary_window": {"used_percent": 10, "limit_window_seconds": 18000, "reset_after_seconds": 18000}}
    }));
    let refresh: Value = e
        .http
        .post(format!("{}/admin/v1/accounts/a/quota-refresh", e.base))
        .header("cookie", &e.cookie)
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(refresh["ok"], true, "{refresh}");
    assert_eq!(
        refresh["quota"]["primary"]["window_minutes"], 300,
        "{refresh}"
    );
    assert_eq!(router.cycle_share_snapshot(&id).unwrap(), before);
    assert_eq!(
        request("gpt-6.2-sol")
            .bearer_auth(RIN_KEY)
            .send()
            .await
            .unwrap()
            .status(),
        429
    );

    let restarted = restart_quota(&e).await;
    let reopened = restarted.usage.clone().unwrap();
    let restored = restarted.router.cycle_share_snapshot(&id).unwrap();
    assert_eq!(restored, before);
    assert!(restarted.router.key_share_exhausted(&limited_route(), &id));
    let base = serve(ciallopa::build_app(restarted.clone())).await;
    let rejected = e
        .http
        .post(format!("http://{base}/v1/responses"))
        .bearer_auth(RIN_KEY)
        .json(&json!({"model": "gpt-6.2-sol"}))
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), 429);
    assert!(!rejected.headers().contains_key("retry-after"));
    assert_eq!(
        rejected.json::<Value>().await.unwrap()["error"]["code"],
        "api_key_spend_limit_exceeded"
    );

    reopened.shutdown();
    reopened
        .kv_set("cycle_share_state_v2", "corrupt json")
        .unwrap();
    let empty = Arc::new(ciallopa_routing::CpaRouter::new(Default::default()));
    ciallopa::hydrate_cycle_shares(&AppState {
        router: empty.clone(),
        ..restarted
    })
    .await;
    assert!(empty.cycle_share_snapshot(&id).is_none());
    assert!(!empty.key_share_exhausted(&limited_route(), &id));
}

#[tokio::test]
async fn restart_does_not_revive_a_ws_handshake_quota_after_reset() {
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};
    let router = Arc::new(ciallopa_routing::CpaRouter::new(Default::default()));
    let e = env_with_router(true, Some(router.clone())).await;
    let mut req = format!("{}/v1/responses", e.base.replacen("http://", "ws://", 1))
        .into_client_request()
        .unwrap();
    req.headers_mut().insert("x-api-key", KEY.parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    let id = "a".to_string();
    let (baseline, store) = (
        router.cycle_share_snapshot(&id).unwrap(),
        e.st.usage.as_ref().unwrap(),
    );
    assert_eq!(baseline.baseline_used_pct, 70.0);
    store.flush_blocking().unwrap();
    let restore = || async {
        let r = Arc::new(ciallopa_routing::CpaRouter::new(Default::default()));
        ciallopa::hydrate_cycle_shares(&AppState {
            router: r.clone(),
            ..e.st.clone()
        })
        .await;
        r.cycle_share_snapshot(&id)
    };
    assert_eq!(restore().await.unwrap().current_used_pct, 70.0);

    e.mock.usage.lock().unwrap().push_back(Value::Null);
    let (status, reply) = e
        .consume("a", json!({"confirm":"a", "credit_id":"rc_1"}))
        .await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["code"], "reset");
    e.mock.usage.lock().unwrap().push_back(week_usage(2.0));
    let quota: Value = e
        .http
        .post(format!("{}/admin/v1/accounts/a/quota-refresh", e.base))
        .header("cookie", &e.cookie)
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(quota["ok"], true, "{quota}");
    ws.send(Message::text(
        r#"{"type":"response.create","model":"gpt-6.2-sol"}"#,
    ))
    .await
    .unwrap();
    let done = ws.next().await.unwrap().unwrap();
    assert!(done.into_text().unwrap().contains("response.completed"));
    ws.close(None).await.unwrap();
    store.flush_blocking().unwrap();
    let live = router.cycle_share_snapshot(&id).unwrap();
    assert_eq!(live.current_used_pct, 2.0);
    assert_eq!(live.keys.len(), 1);
    assert_eq!(live.keys[0].label, "admin");
    assert_eq!(live.keys[0].used_pct, 0.0);
    assert_eq!(json!(live)["unattributed_pct"], 2.0);
    let restored = restore().await.unwrap();
    assert_eq!(restored.current_used_pct, live.current_used_pct);
    assert_eq!(restored.baseline_used_pct, 0.0);
    assert_eq!(restored.keys, live.keys);
    assert_eq!(json!(restored)["unattributed_pct"], 2.0);
}

#[tokio::test]
async fn restart_preserves_native_image_modality_credits_and_quota() {
    let router = Arc::new(ciallopa_routing::CpaRouter::new(Default::default()));
    let e = env_with_router(true, Some(router.clone())).await;
    let reply = e
        .http
        .post(format!("{}/v1/images/generations", e.base))
        .bearer_auth(RIN_KEY)
        .json(&json!({"prompt":"A circle"}))
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status(), 200);
    assert_eq!(
        reply.json::<Value>().await.unwrap()["data"][0]["b64_json"],
        "YQ=="
    );
    let id = "a".to_string();
    let live = router.cycle_share_snapshot(&id).unwrap();
    assert_eq!(live.baseline_used_pct, 20.);
    assert_eq!(live.keys[0].label, "rin");
    // 1k each of fresh/cached text, fresh/cached image and image output.
    assert_eq!(
        router.cycle_share_baselines()["a"].key_credits["rin"],
        1.15625
    );
    let restarted = restart_quota(&e).await;
    assert_eq!(restarted.router.cycle_share_snapshot(&id).unwrap(), live);
    assert_eq!(
        restarted.router.cycle_share_baselines()["a"].key_credits["rin"],
        1.15625
    );
    restarted.usage.unwrap().shutdown();
}

// ---------------- TDD red phase (P2-2): `/wham/usage` refresh health ----------------

/// The `reset_credits` row of `account` in the admin listing.
async fn usage_health(e: &Env, account: &str) -> Value {
    let l = e.get("/usage/v1/reset-credits").await;
    l["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["account"] == account)
        .unwrap_or_else(|| panic!("{account}: {l}"))["reset_credits"]
        .clone()
}

fn is_unset(v: &Value) -> bool {
    v.is_null() || v.as_str() == Some("")
}

/// `GET /wham/usage` health per account, next to the existing `usage_observed_ms`:
/// `usage_error` / `usage_error_ms` describe the last failed fetch (cleared by the next
/// success) and `usage_consecutive_failures` counts failures since the last success. A
/// failure keeps the last good observation. Every `/wham/usage` fetch counts: the manual
/// refresh and the one that follows a consumed card alike (the 30 s manual throttle is why
/// the later steps go through consumes).
#[tokio::test]
async fn wham_usage_refresh_health_counts_failures_and_keeps_the_last_good_snapshot() {
    let e = env().await;
    e.mock.usage.lock().unwrap().extend([
        week_usage(20.0),
        Value::Null,
        Value::Null,
        week_usage(35.0),
    ]);

    // 1. success
    let r: Value = e
        .http
        .post(format!("{}/admin/v1/accounts/a/quota-refresh", e.base))
        .header("cookie", &e.cookie)
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r["ok"], true, "{r}");
    let h = usage_health(&e, "a").await;
    let observed = h["usage_observed_ms"].as_i64().expect("observed");
    assert_eq!(h["allowed"], true, "{h}");
    assert_eq!(h["limit_reached"], false, "{h}");
    assert!(is_unset(&h["usage_error"]), "{h}");
    assert!(h["usage_error_ms"].is_null(), "{h}");
    assert_eq!(h["usage_consecutive_failures"], 0, "{h}");

    // 2–3. two failed fetches (502) after consumed cards
    for failures in 1..=2u64 {
        let (status, reply) = e.consume("a", json!({"confirm": "a"})).await;
        assert_eq!(status, 200, "{reply}");
        assert_eq!(reply["code"], "reset", "{reply}");
        let h = usage_health(&e, "a").await;
        assert_eq!(h["usage_observed_ms"], observed, "last good kept: {h}");
        assert_eq!(h["allowed"], true, "last good kept: {h}");
        assert_eq!(h["limit_reached"], false, "last good kept: {h}");
        assert!(
            h["usage_error"].as_str().is_some_and(|s| !s.is_empty()),
            "{h}"
        );
        assert!(h["usage_error_ms"].as_i64().is_some_and(|ms| ms > 0), "{h}");
        assert_eq!(h["usage_consecutive_failures"], failures, "{h}");
    }
    assert_eq!(e.mock.usage_hits.lock().unwrap().len(), 3);

    // 4. success again clears the failure state
    while ciallopa_usage::now_ms() <= observed {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let (status, reply) = e.consume("a", json!({"confirm": "a"})).await;
    assert_eq!(status, 200, "{reply}");
    let h = usage_health(&e, "a").await;
    assert!(is_unset(&h["usage_error"]), "{h}");
    assert!(h["usage_error_ms"].is_null(), "{h}");
    assert_eq!(h["usage_consecutive_failures"], 0, "{h}");
    assert!(
        h["usage_observed_ms"]
            .as_i64()
            .is_some_and(|ms| ms > observed),
        "{h}"
    );
    assert_eq!(e.mock.usage_hits.lock().unwrap().len(), 4);
}
