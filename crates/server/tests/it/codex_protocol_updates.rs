//! TDD red-phase regression suite for the Codex protocol / diagnostics update (P0–P2).
//!
//! Black-box: a local mock upstream (HTTP SSE, WebSocket, `/codex/models`), the real
//! `CpaRouter`, the usage recorder (`/usage/v1/records*`) and a test-local `tracing`
//! capture. Every group has at least one assertion that fails on the 9027d11 baseline;
//! tests marked "guard" pin behaviour that must not regress and pass on the baseline.
//!
//! Contracts pinned here (field names are part of the contract):
//! - P0-1 `daybreak_red_strong_session_required`: terminal auth error. HTTP 403 goes to the
//!   client as is (no switch, no retry, no cooldown); a status-less WS `error` frame ends the
//!   turn on the same account.
//! - P0-2 a WS `response.create` replayed on another account carries no
//!   `client_metadata["x-codex-turn-state"]` of the account it left; every other byte of the
//!   message is unchanged.
//! - P1-1 a status-less soft WS `error` frame does not count as an observed terminal event.
//! - P1-2 the `upstream stream ended without an observed terminal event` WARN carries
//!   `upstream_age_ms`, `close_code` (absent / `none` when the close frame has no code),
//!   `close_frame_has_code`, `turn_phase` and `output_seen`; a code-less close is never
//!   reported as `code 1000`.
//! - P1-4 a partial `/models` catalog (some accounts failed) is cached for at most 30 s
//!   (15 s planned) on the tokio clock; a complete catalog keeps the 300 s cache.
//! - P1-5 `x-model-etag` (per model) is stripped like `x-models-etag`.
//! - P2-1 every `error_detail.attempts[]` entry keeps its own `upstream_request_id`.
//! - P2-2 top-level `client_metadata.turn_id` is recorded when the nested
//!   `x-codex-turn-metadata` has none (nested wins when both exist).
//!
//! Elsewhere: classifier / event-name / header unit tests in `ciallopa-forward`
//! (`classify`, `usage`, `headers`, `ws` test modules), P1-3 named windows in
//! `ciallopa-routing` `tests.rs`, the 0.179.0 UA baseline in `ciallopa-core`
//! (`config`, `fingerprint`) and the `/wham/usage` health fields in `reset_credits.rs`.
#![allow(clippy::unwrap_used)]
use super::support::{dial_ws, http_client, proxy_state, serve, units, FixedStore as Store, Ws};
use axum::extract::ws::{CloseFrame, Message, WebSocketUpgrade};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{body::Body, Router};
use bytes::Bytes;
use ciallopa_core::Router as _;
use ciallopa_core::*;
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message as C;

const KEY: &str = "sk-cpa-0123456789abcdef";
const ADMIN: &str = "sk-usage-admin-0123456789";
const MODEL: &str = "gpt-5.5";
const DAYBREAK: &str = "daybreak_red_strong_session_required";
const TURN_STATE: &str = "x-codex-turn-state";
const WARN_TEXT: &str = "upstream stream ended without an observed terminal event";

// ---------------------------------------------------------------- tracing capture

/// Structured fields of the "stream ended without a terminal event" WARN, captured with a
/// test-scoped dispatcher (no global subscriber, no new dependency).
#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<Value>>>);

impl Warnings {
    fn capture(&self) -> (tracing::Dispatch, tracing::subscriber::DefaultGuard) {
        // Keep an ordinary no-subscriber dispatcher registered as well, so a parallel test
        // without a subscriber cannot cache `never` for the shared warning callsite.
        let ordinary = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let capture = tracing::subscriber::set_default(self.clone());
        (ordinary, capture)
    }
    fn take(&self) -> Vec<Value> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

impl tracing::Subscriber for Warnings {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.fields().field("terminal_received").is_some()
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct Fields(serde_json::Map<String, Value>);
        impl tracing::field::Visit for Fields {
            fn record_u64(&mut self, f: &tracing::field::Field, v: u64) {
                self.0.insert(f.name().into(), v.into());
            }
            fn record_i64(&mut self, f: &tracing::field::Field, v: i64) {
                self.0.insert(f.name().into(), v.into());
            }
            fn record_f64(&mut self, f: &tracing::field::Field, v: f64) {
                self.0.insert(f.name().into(), v.into());
            }
            fn record_bool(&mut self, f: &tracing::field::Field, v: bool) {
                self.0.insert(f.name().into(), v.into());
            }
            fn record_str(&mut self, f: &tracing::field::Field, v: &str) {
                self.0.insert(f.name().into(), v.into());
            }
            fn record_debug(&mut self, f: &tracing::field::Field, v: &dyn std::fmt::Debug) {
                self.0.insert(f.name().into(), format!("{v:?}").into());
            }
        }
        let mut fields = Fields(serde_json::Map::new());
        event.record(&mut fields);
        self.0.lock().unwrap().push(fields.0.into());
    }
}

fn stream_end_warnings(w: &Warnings) -> Vec<Value> {
    w.take()
        .into_iter()
        .filter(|v| v["message"].as_str().is_some_and(|m| m.contains(WARN_TEXT)))
        .collect()
}

// ---------------------------------------------------------------- mock upstream

#[derive(Clone)]
enum ModelsReply {
    Status(u16),
    Models(Value),
}

#[derive(Default)]
struct Mock {
    /// (account, headers, body) per HTTP `POST /codex/responses`.
    http: Mutex<Vec<(String, HeaderMap, Bytes)>>,
    /// (account, headers) per WS handshake.
    handshakes: Mutex<Vec<(String, HeaderMap)>>,
    /// (account, text) per WS message the upstream received.
    turns: Mutex<Vec<(String, String)>>,
    /// Per-account `/codex/models` answer (default: a single shared model).
    models: Mutex<HashMap<String, ModelsReply>>,
    models_hits: Mutex<Vec<String>>,
}

impl Mock {
    fn http_accounts(&self) -> Vec<String> {
        self.http
            .lock()
            .unwrap()
            .iter()
            .map(|(a, _, _)| a.clone())
            .collect()
    }
    fn turn_accounts(&self) -> Vec<String> {
        self.turns
            .lock()
            .unwrap()
            .iter()
            .map(|(a, _)| a.clone())
            .collect()
    }
    fn turns_of(&self, account: &str) -> Vec<String> {
        self.turns
            .lock()
            .unwrap()
            .iter()
            .filter(|(a, _)| a == account)
            .map(|(_, t)| t.clone())
            .collect()
    }
    fn handshake_accounts(&self) -> Vec<String> {
        self.handshakes
            .lock()
            .unwrap()
            .iter()
            .map(|(a, _)| a.clone())
            .collect()
    }
    fn models_hits_of(&self, account: &str) -> usize {
        self.models_hits
            .lock()
            .unwrap()
            .iter()
            .filter(|a| *a == account)
            .count()
    }
    fn set_models(&self, account: &str, reply: ModelsReply) {
        self.models
            .lock()
            .unwrap()
            .insert(account.to_string(), reply);
    }
}

/// `a` for `chatgpt-account-id: acct-a`.
fn account_of(h: &HeaderMap) -> String {
    h.get("chatgpt-account-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .trim_start_matches("acct-")
        .to_string()
}

fn header<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a str> {
    h.get(name).and_then(|v| v.to_str().ok())
}

/// Per-account upstream request id: the failing account `a` and the rescuing account `b`.
fn upstream_request_id(account: &str) -> String {
    match account {
        "a" => "req-fail-from-a".into(),
        "b" => "req-ok-from-b".into(),
        other => format!("req-from-{other}"),
    }
}

fn ok_sse(account: &str) -> String {
    format!(
        concat!(
            "data: {{\"type\":\"response.created\",\"response\":{{\"id\":\"r-{a}\"}}}}\n\n",
            "data: {{\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}}\n\n",
            "data: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"r-{a}\",",
            "\"usage\":{{\"input_tokens\":3,\"output_tokens\":1}}}}}}\n\n"
        ),
        a = account
    )
}

/// HTTP behaviour by the client's `x-test-mode` header (forwarded upstream as is):
/// `daybreak`: `a` answers 403 `daybreak_red_strong_session_required` with `Retry-After: 1`;
/// `limit_a`: `a` answers 429 usage limit (switchable); otherwise a normal SSE completion.
/// Every answer carries `x-request-id` (see [`upstream_request_id`]) and per-account
/// `x-model-etag` / `x-models-etag` headers.
async fn up_http(State(m): State<Arc<Mock>>, h: HeaderMap, body: Bytes) -> Response {
    let account = account_of(&h);
    m.http
        .lock()
        .unwrap()
        .push((account.clone(), h.clone(), body));
    let mode = header(&h, "x-test-mode").unwrap_or_default();
    let rid = upstream_request_id(&account);
    let model_etag = format!("model-etag-{account}");
    let models_etag = format!("models-etag-{account}");
    let base = Response::builder()
        .header("x-request-id", rid.as_str())
        .header("x-model-etag", model_etag.as_str())
        .header("x-models-etag", models_etag.as_str());
    match (mode, account.as_str()) {
        ("daybreak", "a") => base
            .status(403)
            .header("content-type", "application/json")
            .header("retry-after", "1")
            .body(Body::from(
                json!({"error": {
                    "type": "invalid_request_error",
                    "code": DAYBREAK,
                    "message": "A strong session is required for this request."
                }})
                .to_string(),
            ))
            .unwrap(),
        ("limit_a", "a") => base
            .status(429)
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"error": {
                    "type": "usage_limit_reached",
                    "message": "The usage limit has been reached",
                    "resets_in_seconds": 600
                }})
                .to_string(),
            ))
            .unwrap(),
        _ => base
            .header("content-type", "text/event-stream")
            .body(Body::from(ok_sse(&account)))
            .unwrap(),
    }
}

enum Act {
    Text(String),
    Close(Option<u16>),
}

fn created(account: &str) -> Act {
    Act::Text(
        json!({"type":"response.created","response":{"id":format!("r-{account}")}}).to_string(),
    )
}
fn delta() -> Act {
    Act::Text(r#"{"type":"response.output_text.delta","delta":"ok"}"#.into())
}
fn completed(account: &str) -> Act {
    Act::Text(
        json!({"type":"response.completed","response":{
            "id": format!("r-{account}"),
            "usage": {"input_tokens": 5, "output_tokens": 1}
        }})
        .to_string(),
    )
}

/// One upstream WS turn. The message's `tag` lists `kind@account` for the accounts that
/// misbehave; any other account completes the turn normally.
fn ws_acts(msg: &Value, account: &str) -> Vec<Act> {
    let tag = msg["tag"].as_str().unwrap_or_default();
    let kind = tag
        .split_whitespace()
        .find_map(|t| t.strip_suffix(&format!("@{account}")));
    match kind {
        // Hands out a turn state in-band (`response.metadata` headers), then completes.
        Some("meta") => vec![
            created(account),
            Act::Text(
                json!({"type":"response.metadata","headers":{
                    TURN_STATE: msg["issue_state"].as_str().unwrap_or_default()
                }})
                .to_string(),
            ),
            delta(),
            completed(account),
        ],
        Some("over") => vec![
            created(account),
            Act::Text(
                r#"{"type":"error","error":{"type":"service_unavailable_error","code":"server_is_overloaded","message":"overloaded"}}"#.into(),
            ),
        ],
        Some("quota") => vec![
            created(account),
            Act::Text(
                r#"{"type":"error","status":429,"error":{"type":"usage_limit_reached","resets_in_seconds":45}}"#.into(),
            ),
        ],
        // Status-less terminal auth error, then the upstream keeps the socket open.
        Some("daybreak") => vec![Act::Text(
            json!({"type":"error","error":{
                "type":"invalid_request_error",
                "code": DAYBREAK,
                "message":"A strong session is required for this request."
            }})
            .to_string(),
        )],
        // A status-less notice Codex ignores, then the upstream closes without a terminal.
        Some("softclose") => vec![
            created(account),
            Act::Text(
                r#"{"type":"error","error":{"code":"some_unlisted_soft_notice","message":"hi"}}"#
                    .into(),
            ),
            Act::Close(Some(1011)),
        ],
        Some("pre1012") => vec![created(account), Act::Close(Some(1012))],
        Some("stream1012") => vec![created(account), delta(), Act::Close(Some(1012))],
        Some("close1000") => vec![created(account), delta(), Act::Close(Some(1000))],
        Some("nocode") => vec![created(account), delta(), Act::Close(None)],
        Some("customtool") => vec![
            created(account),
            Act::Text(
                r#"{"type":"response.custom_tool_call_input.delta","item_id":"ctc_1","delta":"x"}"#
                    .into(),
            ),
            Act::Close(Some(1011)),
        ],
        _ => vec![created(account), delta(), completed(account)],
    }
}

/// WS handshake: refused (402 deactivated workspace) for accounts in `x-test-refuse`;
/// otherwise 101 with `x-request-id`, `x-model-etag` and `x-models-etag` of the account.
async fn up_ws(State(m): State<Arc<Mock>>, h: HeaderMap, ws: WebSocketUpgrade) -> Response {
    let account = account_of(&h);
    m.handshakes
        .lock()
        .unwrap()
        .push((account.clone(), h.clone()));
    if header(&h, "x-test-refuse").is_some_and(|v| v.split(',').any(|x| x == account)) {
        return Response::builder()
            .status(402)
            .header("content-type", "application/json")
            .body(Body::from(r#"{"detail":{"code":"deactivated_workspace"}}"#))
            .unwrap();
    }
    let (mock, a) = (m.clone(), account.clone());
    let mut r = ws.on_upgrade(move |mut socket| async move {
        while let Some(Ok(msg)) = socket.recv().await {
            let Message::Text(text) = msg else { continue };
            mock.turns
                .lock()
                .unwrap()
                .push((a.clone(), text.as_str().to_string()));
            let v: Value = serde_json::from_str(text.as_str()).unwrap_or_default();
            for act in ws_acts(&v, &a) {
                match act {
                    Act::Text(t) => {
                        if socket.send(Message::Text(t.into())).await.is_err() {
                            return;
                        }
                    }
                    Act::Close(code) => {
                        let frame = code.map(|code| CloseFrame {
                            code,
                            reason: "".into(),
                        });
                        let _ = socket.send(Message::Close(frame)).await;
                        return;
                    }
                }
            }
        }
    });
    let headers = r.headers_mut();
    headers.insert(
        "x-request-id",
        upstream_request_id(&account).parse().unwrap(),
    );
    headers.insert(
        "x-model-etag",
        format!("model-etag-{account}").parse().unwrap(),
    );
    headers.insert(
        "x-models-etag",
        format!("models-etag-{account}").parse().unwrap(),
    );
    r
}

async fn up_models(State(m): State<Arc<Mock>>, h: HeaderMap) -> Response {
    let account = account_of(&h);
    m.models_hits.lock().unwrap().push(account.clone());
    let reply = m
        .models
        .lock()
        .unwrap()
        .get(&account)
        .cloned()
        .unwrap_or_else(|| ModelsReply::Models(json!([{"slug": "shared-model"}])));
    match reply {
        ModelsReply::Status(s) => StatusCode::from_u16(s).unwrap().into_response(),
        ModelsReply::Models(models) => Response::builder()
            .header("content-type", "application/json")
            .header("x-model-etag", format!("model-etag-{account}"))
            .header("x-models-etag", format!("models-etag-{account}"))
            .body(Body::from(json!({ "models": models }).to_string()))
            .unwrap(),
    }
}

// ---------------------------------------------------------------- environment

struct Env {
    proxy: String,
    mock: Arc<Mock>,
    router: Arc<ciallopa_routing::CpaRouter>,
    _dir: tempfile::TempDir,
}

/// Fill-first pool (`a` first), the real router and a usage recorder; `extra` is appended
/// after the `[routing]` table.
async fn env(ids: &[&str], extra: &str) -> Env {
    env_with_unit(ids, extra, None).await
}

/// `unit`: one configured second (default [`super::support::TIME_UNIT`]).
async fn env_with_unit(ids: &[&str], extra: &str, unit: Option<Duration>) -> Env {
    let mock = Arc::new(Mock::default());
    let up = Router::new()
        .route("/backend-api/codex/responses", post(up_http).get(up_ws))
        .route("/backend-api/codex/models", get(up_models))
        .with_state(mock.clone());
    let up_addr = serve(up).await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = Config::parse(&format!(
        "api_keys = [\"{KEY}\", {{label='diagnostics', key='{ADMIN}'}}]\nupstream = \"http://{up_addr}/backend-api\"\n[routing]\nstrategy = \"fill-first\"\n{extra}"
    ))
    .unwrap();
    let usage = ciallopa_usage::Recorder::open(&ciallopa_core::config::UsageConfig {
        path: dir.path().join("usage.db"),
        flush_ms: 5,
        ..Default::default()
    })
    .unwrap();
    let router = Arc::new(ciallopa_routing::CpaRouter::new(cfg.routing.clone()));
    let state = proxy_state(cfg, Arc::new(Store::new(ids)), router.clone(), Some(usage));
    if let Some(unit) = unit {
        let mut config = (*state.config.load()).clone();
        config.upstream_opts.time_unit = unit;
        state.config.store(config);
    }
    Env {
        proxy: serve(ciallopa::build_app(state)).await,
        mock,
        router,
        _dir: dir,
    }
}

impl Env {
    fn post(&self) -> reqwest::RequestBuilder {
        http_client()
            .post(format!("http://{}/v1/responses", self.proxy))
            .bearer_auth(KEY)
    }

    async fn rows(&self) -> Vec<Value> {
        let r = http_client()
            .get(format!("http://{}/usage/v1/records?limit=50", self.proxy))
            .header("cookie", crate::support::mgmt(&self.proxy).await)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        let v: Value = r.json().await.unwrap();
        v["records"].as_array().cloned().unwrap_or_default()
    }

    /// Polls until `n` usage rows exist (rows are written when the turn's tracker ends).
    async fn wait_rows(&self, n: usize) -> Vec<Value> {
        for _ in 0..150 {
            let rows = self.rows().await;
            if rows.len() >= n {
                return rows;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        self.rows().await
    }

    async fn detail(&self, id: &str) -> reqwest::Response {
        http_client()
            .get(format!(
                "http://{}/usage/v1/records/{id}/detail",
                self.proxy
            ))
            .header("cookie", crate::support::mgmt(&self.proxy).await)
            .send()
            .await
            .unwrap()
    }

    async fn detail_json(&self, row: &Value) -> Value {
        let r = self.detail(row["request_id"].as_str().unwrap()).await;
        assert_eq!(r.status(), 200, "{row}");
        r.json().await.unwrap()
    }

    fn not_cooling(&self, id: &str) {
        let id: AccountId = id.into();
        assert_eq!(self.router.cooling_until(&id), None, "{id} cooling");
        assert!(!self.router.is_hard_cooling(&id), "{id} hard cooling");
        assert_eq!(
            self.router.model_cooling_until(&id, MODEL),
            None,
            "{id} model cooling"
        );
    }
}

async fn connect(e: &Env, headers: &[(&'static str, &str)]) -> Ws {
    dial_ws(&e.proxy, KEY, headers).await.unwrap().0
}

/// Reads client frames until `response.completed`, a text matching `stop`, or a close
/// (`close <code>`, 1005 without a code). Bounded: a missing frame fails the test.
async fn read_until(ws: &mut Ws, stop: impl Fn(&str) -> bool) -> Vec<String> {
    let mut got = Vec::new();
    loop {
        let m = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .unwrap_or_else(|_| panic!("no client frame within 5 s after {got:?}"));
        match m {
            Some(Ok(C::Close(f))) => {
                got.push(format!("close {}", f.map_or(1005, |f| u16::from(f.code))));
                return got;
            }
            Some(Ok(C::Text(t))) => {
                let t = t.to_string();
                let done = t.contains("response.completed") || stop(&t);
                got.push(t);
                if done {
                    return got;
                }
            }
            Some(Ok(_)) => {}
            other => panic!("{other:?} after {got:?}"),
        }
    }
}

async fn send(ws: &mut Ws, v: &Value) {
    ws.send(C::Text(v.to_string().into())).await.unwrap();
}

fn create(tag: &str) -> Value {
    json!({"type":"response.create","model":MODEL,"tag":tag,"input":[]})
}

fn has_header(h: &http::HeaderMap, name: &str) -> bool {
    h.contains_key(name)
}

// ================================================================ P0-1 daybreak

/// Codex #67964 over HTTP: a 403 `daybreak_red_strong_session_required` (even with a
/// `Retry-After`) is final. It reaches the client unchanged; the other account is never
/// tried, the same account is not retried, and the account is not cooled.
#[tokio::test]
async fn p0_http_403_daybreak_is_final_without_switch_retry_or_cooldown() {
    let e = env(&["a", "b"], "").await;
    let r = e
        .post()
        .header("x-test-mode", "daybreak")
        .body(format!(r#"{{"model":"{MODEL}","stream":true,"input":[]}}"#))
        .send()
        .await
        .unwrap();
    let status = r.status();
    let text = r.text().await.unwrap();
    assert_eq!(status, 403, "{text}");
    assert!(
        text.contains(DAYBREAK),
        "error code kept for the client: {text}"
    );
    assert_eq!(
        e.mock.http_accounts(),
        ["a"],
        "exactly one attempt on a, none on b"
    );
    e.not_cooling("a");

    // The account stays routable: the next ordinary request is served by `a` again.
    let r = e
        .post()
        .body(format!(r#"{{"model":"{MODEL}","stream":true,"input":[]}}"#))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert!(r.text().await.unwrap().contains("r-a"));
    assert_eq!(e.mock.http_accounts(), ["a", "a"]);
}

/// The same code as a status-less WS `error` frame ends the turn (the client gets the
/// error, the turn is recorded with its code) and the connection stays on `a`.
#[tokio::test]
async fn p0_ws_daybreak_error_frame_ends_the_turn_without_switch_or_cooldown() {
    let e = env(&["a", "b"], "").await;
    let mut ws = connect(&e, &[]).await;
    send(&mut ws, &create("daybreak@a")).await;
    let got = read_until(&mut ws, |t| t.contains(DAYBREAK)).await;
    assert!(
        got.last().unwrap().contains(DAYBREAK),
        "client receives the terminal error: {got:?}"
    );
    let rows = e.wait_rows(1).await;
    assert_eq!(rows.len(), 1, "turn settled by the error frame: {rows:?}");
    assert_eq!(rows[0]["error"], DAYBREAK, "{rows:?}");
    assert_eq!(rows[0]["account"], "a");
    e.not_cooling("a");

    // Next turn on the same connection: still `a`, no redial.
    send(&mut ws, &create("")).await;
    let next = read_until(&mut ws, |_| false).await;
    assert!(next.last().unwrap().contains("r-a"), "{next:?}");
    assert_eq!(e.mock.turn_accounts(), ["a", "a"]);
    assert_eq!(e.mock.handshake_accounts(), ["a"]);
}

// ================================================================ P0-2 body turn state

/// A full `response.create` with Codex-style metadata and tools (UUIDs included).
fn full_create(tag: &str, state: &str) -> Value {
    json!({
        "type": "response.create",
        "model": MODEL,
        "tag": tag,
        "instructions": "be brief",
        "input": [
            {"type":"message","role":"user","content":[{"type":"input_text","text":"hello 9f1c"}]},
            {"type":"function_call_output","call_id":"call_6b1d2a4e-8f7c-4b0e-9a51-3c2d1e0f9a87","output":"done"}
        ],
        "tools": [
            {"type":"function","name":"shell","description":"run","parameters":{"type":"object","properties":{"cmd":{"type":"string"}}},
             "strict":false,"id":"tool_0d9e8f7a-6b5c-4d3e-2f1a-0b9c8d7e6f5a"}
        ],
        "additional_tools": [
            {"type":"custom","name":"apply_patch","id":"3f2504e0-4f89-11d3-9a0c-0305e82c3301",
             "format":{"type":"grammar","syntax":"lark","definition":"start: /.+/"}}
        ],
        "client_metadata": {
            TURN_STATE: state,
            "originator": "codex_cli_rs",
            "turn_id": "t-keep",
            "x-codex-turn-metadata": "{\"turn_id\":\"t-keep\",\"session_id\":\"5a1b2c3d-4e5f-6a7b-8c9d-0e1f2a3b4c5d\"}"
        },
        "stream": true
    })
}

fn without_turn_state(mut v: Value) -> Value {
    if let Some(cm) = v["client_metadata"].as_object_mut() {
        cm.remove(TURN_STATE);
    }
    v
}

/// Turn 1 on `a` hands out `state-owned-by-a` in a `response.metadata` frame. Turn 2 is a
/// full `response.create` that carries it in `client_metadata`; `a` overloads before any
/// output, so the turn is replayed on `b`. `b` must not receive `a`'s turn state, and every
/// other field (metadata, input, tools, additional_tools, UUIDs) must arrive unchanged.
#[tokio::test]
async fn p0_ws_replay_to_another_account_strips_body_turn_state_and_keeps_the_rest() {
    let state = "state-owned-by-a";
    let e = env(&["a", "b"], "").await;
    let mut ws = connect(&e, &[]).await;
    let mut first = create("meta@a");
    first["issue_state"] = json!(state);
    send(&mut ws, &first).await;
    let got = read_until(&mut ws, |_| false).await;
    assert!(got.last().unwrap().contains("r-a"), "{got:?}");

    let request = full_create("over@a", state);
    send(&mut ws, &request).await;
    let got = read_until(&mut ws, |_| false).await;
    assert!(
        got.last().unwrap().contains("r-b"),
        "replayed on b: {got:?}"
    );

    let to_a = e.mock.turns_of("a");
    assert!(
        to_a.last().unwrap().contains(state),
        "the owning account still gets its own turn state"
    );
    let to_b = e.mock.turns_of("b");
    assert_eq!(to_b.len(), 1, "{to_b:?}");
    assert!(
        !to_b[0].contains(state),
        "a's turn state leaked to b: {}",
        to_b[0]
    );
    let got: Value = serde_json::from_str(&to_b[0]).unwrap();
    assert!(got["client_metadata"].get(TURN_STATE).is_none(), "{got}");
    assert_eq!(got["client_metadata"]["originator"], "codex_cli_rs");
    assert_eq!(got["client_metadata"]["turn_id"], "t-keep");
    assert_eq!(got["input"], request["input"]);
    assert_eq!(got["tools"], request["tools"]);
    assert_eq!(got["additional_tools"], request["additional_tools"]);
    assert_eq!(
        got,
        without_turn_state(request.clone()),
        "only the turn state may differ"
    );
}

/// Guard: while the turn stays on the account that issued it, the body turn state is kept,
/// both on the open connection and on a same-account redial.
#[tokio::test]
async fn p0_ws_body_turn_state_is_kept_on_the_owning_account() {
    let state = "state-owned-by-a-kept";
    let e = env(&["a"], "").await;
    let mut ws = connect(&e, &[]).await;
    let mut first = create("meta@a");
    first["issue_state"] = json!(state);
    send(&mut ws, &first).await;
    read_until(&mut ws, |_| false).await;
    let request = full_create("", state);
    send(&mut ws, &request).await;
    let got = read_until(&mut ws, |_| false).await;
    assert!(got.last().unwrap().contains("r-a"), "{got:?}");
    let to_a = e.mock.turns_of("a");
    assert_eq!(
        serde_json::from_str::<Value>(to_a.last().unwrap()).unwrap(),
        request
    );

    // A model cooldown on the only account redials the same account: still its own state.
    let cool = RouteRequest {
        model: MODEL.into(),
        ..Default::default()
    };
    e.router.report(
        &cool,
        &"a".to_string(),
        &Outcome::NotFound {
            retry_after: None,
            cooldown: units(2),
        },
    );
    send(&mut ws, &request).await;
    let got = read_until(&mut ws, |_| false).await;
    assert!(got.last().unwrap().contains("r-a"), "{got:?}");
    let to_a = e.mock.turns_of("a");
    assert_eq!(to_a.len(), 3, "{to_a:?}");
    assert!(to_a.last().unwrap().contains(state));
    assert!(e.mock.turns_of("b").is_empty());
}

/// Guard: an incremental turn (`previous_response_id`) is still never replayed on another
/// account; it closes 1012 for the client, and nothing reaches `b`.
#[tokio::test]
async fn p0_ws_incremental_turn_with_body_turn_state_still_closes_for_replay() {
    let state = "state-owned-by-a-incremental";
    let e = env(&["a", "b"], "").await;
    let mut ws = connect(&e, &[]).await;
    let mut first = create("meta@a");
    first["issue_state"] = json!(state);
    send(&mut ws, &first).await;
    read_until(&mut ws, |_| false).await;
    let mut request = full_create("quota@a", state);
    request["previous_response_id"] = json!("r-a");
    send(&mut ws, &request).await;
    let got = read_until(&mut ws, |_| false).await;
    assert_eq!(got.last().unwrap(), "close 1012", "{got:?}");
    assert!(e.mock.turns_of("b").is_empty());
    assert_eq!(e.mock.handshake_accounts(), ["a"]);
}

// ================================================================ P1-1 / P1-2 diagnostics

/// A status-less soft `error` notice (it does not end a WS turn) must not count as an
/// observed terminal event: when the upstream then closes, the WARN is still emitted with
/// `terminal_received = false`.
#[tokio::test]
async fn p1_ws_soft_error_then_close_still_warns_without_terminal() {
    let warnings = Warnings::default();
    let _capture = warnings.capture();
    let e = env(&["a"], "").await;
    let mut ws = connect(&e, &[]).await;
    send(&mut ws, &create("softclose@a")).await;
    let got = read_until(&mut ws, |_| false).await;
    assert!(got.last().unwrap().starts_with("close"), "{got:?}");
    let logs = stream_end_warnings(&warnings);
    assert_eq!(logs.len(), 1, "{logs:?}");
    assert_eq!(logs[0]["terminal_received"], false, "{}", logs[0]);
    assert_eq!(logs[0]["transport"], "ws");
}

/// New Codex event names are logged by their exact static name (not `unknown`).
#[tokio::test]
async fn p1_ws_new_codex_event_names_are_logged_by_name() {
    let warnings = Warnings::default();
    let _capture = warnings.capture();
    let e = env(&["a"], "").await;
    let mut ws = connect(&e, &[]).await;
    send(&mut ws, &create("customtool@a")).await;
    read_until(&mut ws, |_| false).await;
    let logs = stream_end_warnings(&warnings);
    assert_eq!(logs.len(), 1, "{logs:?}");
    assert_eq!(
        logs[0]["last_event"], "response.custom_tool_call_input.delta",
        "{}",
        logs[0]
    );
}

fn close_code_absent(log: &Value) -> bool {
    match log.get("close_code") {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.eq_ignore_ascii_case("none"),
        Some(_) => false,
    }
}

/// An upstream close frame with an explicit code (1012) before and after output: the WARN
/// carries the low-cardinality close diagnostics.
#[tokio::test]
async fn p1_ws_close_frame_with_code_has_low_cardinality_close_fields() {
    let warnings = Warnings::default();
    let _capture = warnings.capture();
    let e = env(&["a"], "").await;
    let mut phases = Vec::new();
    for (tag, output_seen) in [("pre1012@a", false), ("stream1012@a", true)] {
        warnings.take();
        let mut ws = connect(&e, &[]).await;
        send(&mut ws, &create(tag)).await;
        let got = read_until(&mut ws, |_| false).await;
        assert_eq!(got.last().unwrap(), "close 1012", "{tag}: {got:?}");
        let logs = stream_end_warnings(&warnings);
        assert_eq!(logs.len(), 1, "{tag}: {logs:?}");
        let log = &logs[0];
        assert_eq!(log["error_class"], "close_frame", "{tag}: {log}");
        assert!(
            log["upstream_age_ms"].as_u64().is_some()
                || log["upstream_age_ms"].as_i64().is_some_and(|v| v >= 0),
            "{tag}: upstream_age_ms: {log}"
        );
        assert!(
            log.get("close_code")
                .is_some_and(|c| c.to_string().contains("1012")),
            "{tag}: close_code: {log}"
        );
        assert_eq!(log["close_frame_has_code"], true, "{tag}: {log}");
        assert_eq!(log["output_seen"], output_seen, "{tag}: {log}");
        let phase = log["turn_phase"].as_str().unwrap_or_default().to_string();
        assert!(!phase.is_empty() && phase.len() <= 32, "{tag}: {log}");
        phases.push(phase);
    }
    assert_ne!(
        phases[0], phases[1],
        "turn_phase separates pre-output from streaming"
    );
}

/// A close frame without a status code is not a `1000` close: the WARN says the frame had
/// no code and invents none, and the recorded error message is distinct from an explicit
/// `code 1000` close.
#[tokio::test]
async fn p1_ws_code_less_close_frame_is_not_reported_as_1000() {
    let warnings = Warnings::default();
    let _capture = warnings.capture();
    let e = env(&["a"], "").await;
    let mut messages = HashMap::new();
    for tag in ["close1000@a", "nocode@a"] {
        warnings.take();
        let before = e.rows().await.len();
        let mut ws = connect(&e, &[]).await;
        send(&mut ws, &create(tag)).await;
        let got = read_until(&mut ws, |_| false).await;
        assert!(got.last().unwrap().starts_with("close"), "{tag}: {got:?}");
        let logs = stream_end_warnings(&warnings);
        assert_eq!(logs.len(), 1, "{tag}: {logs:?}");
        let log = &logs[0];
        if tag == "nocode@a" {
            assert_eq!(log["close_frame_has_code"], false, "{log}");
            assert!(close_code_absent(log), "no invented close_code: {log}");
        } else {
            assert_eq!(log["close_frame_has_code"], true, "{log}");
            assert!(
                log.get("close_code")
                    .is_some_and(|c| c.to_string().contains("1000")),
                "{log}"
            );
        }
        let rows = e.wait_rows(before + 1).await;
        assert_eq!(rows.len(), before + 1, "{tag}: {rows:?}");
        let row = rows
            .iter()
            .find(|r| {
                !messages
                    .values()
                    .any(|(id, _): &(String, String)| r["request_id"] == id.as_str())
            })
            .unwrap()
            .clone();
        let detail = e.detail_json(&row).await;
        let msg = detail["message"].as_str().unwrap_or_default().to_string();
        messages.insert(tag, (row["request_id"].as_str().unwrap().to_string(), msg));
    }
    let explicit = &messages["close1000@a"].1;
    let none = &messages["nocode@a"].1;
    assert!(explicit.contains("code 1000"), "{explicit}");
    assert!(
        !none.contains("code 1000"),
        "code-less close reported as 1000: {none}"
    );
    assert_ne!(explicit, none);
}

// ================================================================ P1-4 models TTL

const MODELS: &str = "/v1/models";

async fn models_env() -> Env {
    // Leave room for cold per-account clients in the parallel suite (fetch timeout 3 units).
    let e = env_with_unit(&["free", "pro"], "", Some(units(5))).await;
    e.mock
        .set_models("free", ModelsReply::Models(json!([{"slug": "free-model"}])));
    e
}

impl Env {
    async fn models(&self, etag: Option<&str>) -> reqwest::Response {
        let mut r = http_client()
            .get(format!("http://{}{MODELS}", self.proxy))
            .bearer_auth(KEY);
        if let Some(tag) = etag {
            r = r.header("if-none-match", tag);
        }
        r.send().await.unwrap()
    }
    async fn model_slugs(&self) -> Vec<String> {
        let r = self.models(None).await;
        assert_eq!(r.status(), 200);
        let v: Value = r.json().await.unwrap();
        let mut slugs: Vec<String> = v["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["slug"].as_str().unwrap().to_string())
            .collect();
        slugs.sort();
        slugs
    }
}

/// Moves the tokio clock (the clock the catalog cache is specified to use) by `d`.
async fn advance_tokio_clock(d: Duration) {
    tokio::time::pause();
    tokio::time::advance(d).await;
    tokio::time::resume();
}

/// A catalog merged while some account failed is a partial answer: it is cached briefly
/// (≤ 30 s, planned 15 s), so 20 s later the recovered Pro account is asked again and its
/// models appear.
#[tokio::test]
async fn p1_partial_models_catalog_expires_after_a_short_ttl() {
    let e = models_env().await;
    e.mock.set_models("pro", ModelsReply::Status(500));
    assert_eq!(e.model_slugs().await, ["free-model"]);
    assert_eq!(
        (e.mock.models_hits_of("free"), e.mock.models_hits_of("pro")),
        (1, 1)
    );
    // Still inside the short TTL: served from the cache.
    assert_eq!(e.model_slugs().await, ["free-model"]);
    assert_eq!(e.mock.models_hits_of("pro"), 1);

    e.mock.set_models(
        "pro",
        ModelsReply::Models(json!([{"slug": "pro-exclusive"}, {"slug": "free-model"}])),
    );
    advance_tokio_clock(Duration::from_secs(20)).await;
    assert_eq!(
        e.model_slugs().await,
        ["free-model", "pro-exclusive"],
        "partial catalog must not be served for 300 s"
    );
    assert_eq!(e.mock.models_hits_of("pro"), 2);
}

/// Guard: a complete catalog keeps the 300 s cache (and its ETag / 304) across 20 s.
#[tokio::test]
async fn p1_complete_models_catalog_keeps_the_long_ttl() {
    let e = models_env().await;
    e.mock.set_models(
        "pro",
        ModelsReply::Models(json!([{"slug": "pro-exclusive"}, {"slug": "free-model"}])),
    );
    let first = e.models(None).await;
    assert_eq!(first.status(), 200);
    let etag = first.headers()["etag"].to_str().unwrap().to_string();
    let hits = (e.mock.models_hits_of("free"), e.mock.models_hits_of("pro"));
    assert_eq!(hits, (1, 1));
    advance_tokio_clock(Duration::from_secs(20)).await;
    let again = e.models(Some(&etag)).await;
    assert_eq!(again.status(), 304);
    assert_eq!(again.headers()["etag"].to_str().unwrap(), etag);
    assert_eq!(
        (e.mock.models_hits_of("free"), e.mock.models_hits_of("pro")),
        hits,
        "complete catalog served from the cache"
    );
}

// ================================================================ P1-5 x-model-etag

/// Per-model `x-model-etag` values differ per account: neither it nor `x-models-etag`
/// reaches the client (HTTP answer, WS 101), while the pool `/models` ETag stays stable.
#[tokio::test]
async fn p1_per_model_etag_never_reaches_the_client() {
    // HTTP: `a` answers, then `a` fails over to `b`; both upstream answers carry their own tag.
    let e = env(&["a", "b"], "").await;
    for mode in ["", "limit_a"] {
        let r = e
            .post()
            .header("x-test-mode", mode)
            .body(format!(r#"{{"model":"{MODEL}","stream":true,"input":[]}}"#))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "{mode}");
        assert!(!has_header(r.headers(), "x-models-etag"), "{mode}");
        assert!(
            !has_header(r.headers(), "x-model-etag"),
            "{mode}: {:?}",
            r.headers().get("x-model-etag")
        );
        r.text().await.unwrap();
    }
    assert_eq!(e.mock.http_accounts(), ["a", "a", "b"]);

    // WS 101: from `a`, then (handshake refused on `a`) from `b`.
    let e = env(&["a", "b"], "").await;
    for refuse in ["", "a"] {
        let (_ws, resp) = dial_ws(&e.proxy, KEY, &[("x-test-refuse", refuse)])
            .await
            .unwrap();
        assert!(!has_header(resp.headers(), "x-models-etag"), "{refuse}");
        assert!(
            !has_header(resp.headers(), "x-model-etag"),
            "{refuse}: {:?}",
            resp.headers().get("x-model-etag")
        );
    }
    assert_eq!(e.mock.handshake_accounts(), ["a", "a", "b"]);

    // The pool catalog has its own stable validator.
    let e = env_with_unit(&["a", "b"], "", Some(units(5))).await;
    let first = e.models(None).await;
    assert_eq!(first.status(), 200);
    assert!(!has_header(first.headers(), "x-model-etag"));
    assert!(!has_header(first.headers(), "x-models-etag"));
    let etag = first.headers()["etag"].to_str().unwrap().to_string();
    let again = e.models(Some(&etag)).await;
    assert_eq!(again.status(), 304);
    assert_eq!(again.headers()["etag"].to_str().unwrap(), etag);
}

// ================================================================ P2-1 upstream request ids

fn attempt_of<'a>(attempts: &'a [Value], account: &str) -> &'a Value {
    attempts
        .iter()
        .find(|a| a["account"] == account)
        .unwrap_or_else(|| panic!("no attempt on {account}: {attempts:?}"))
}

/// HTTP: `a` fails with a switchable 429 (`x-request-id: req-fail-from-a`), `b` serves the
/// request (`req-ok-from-b`). Each attempt keeps its own upstream request id.
#[tokio::test]
async fn p2_http_switch_keeps_each_attempt_upstream_request_id() {
    let e = env(&["a", "b"], "").await;
    let r = e
        .post()
        .header("x-test-mode", "limit_a")
        .body(format!(r#"{{"model":"{MODEL}","stream":true,"input":[]}}"#))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert!(r.text().await.unwrap().contains("r-b"));
    assert_eq!(e.mock.http_accounts(), ["a", "b"]);
    let rows = e.wait_rows(1).await;
    assert_eq!(rows[0]["account"], "b", "{rows:?}");
    let detail = e.detail_json(&rows[0]).await;
    let attempts = detail["attempts"].as_array().unwrap();
    assert_eq!(
        attempt_of(attempts, "a")["upstream_request_id"],
        "req-fail-from-a",
        "{detail}"
    );
    assert_eq!(
        attempt_of(attempts, "b")["upstream_request_id"],
        "req-ok-from-b",
        "{detail}"
    );
}

/// WS: `a` overloads before output (its 101 carried `req-fail-from-a`), the turn is
/// redialed on `b` (`req-ok-from-b`). Each attempt keeps its own upstream request id.
#[tokio::test]
async fn p2_ws_redial_keeps_each_attempt_upstream_request_id() {
    let e = env(&["a", "b"], "").await;
    let mut ws = connect(&e, &[]).await;
    send(&mut ws, &create("over@a")).await;
    let got = read_until(&mut ws, |_| false).await;
    assert!(got.last().unwrap().contains("r-b"), "{got:?}");
    drop(ws);
    let rows = e.wait_rows(1).await;
    assert_eq!(rows[0]["account"], "b", "{rows:?}");
    let detail = e.detail_json(&rows[0]).await;
    let attempts = detail["attempts"].as_array().unwrap();
    assert_eq!(
        attempt_of(attempts, "a")["upstream_request_id"],
        "req-fail-from-a",
        "{detail}"
    );
    assert_eq!(
        attempt_of(attempts, "b")["upstream_request_id"],
        "req-ok-from-b",
        "{detail}"
    );
}

/// Guard: a first attempt that simply succeeds still writes no error detail.
#[tokio::test]
async fn p2_clean_first_success_writes_no_error_detail() {
    let e = env(&["a", "b"], "").await;
    let r = e
        .post()
        .body(format!(r#"{{"model":"{MODEL}","stream":true,"input":[]}}"#))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    r.text().await.unwrap();
    let rows = e.wait_rows(1).await;
    assert_eq!(rows[0]["has_detail"], false, "{rows:?}");
    let id = rows[0]["request_id"].as_str().unwrap();
    assert_eq!(e.detail(id).await.status(), 404);
}

// ================================================================ P2-2 turn id

/// `turn_id` comes from the nested `x-codex-turn-metadata` first and falls back to the
/// top-level `client_metadata.turn_id`; with neither it stays empty.
#[tokio::test]
async fn p2_top_level_client_metadata_turn_id_is_recorded() {
    let e = env(&["a"], "").await;
    let cases = [
        (
            "turn-top-only",
            json!({"turn_id": "turn-top-1"}),
            json!("turn-top-1"),
        ),
        (
            "turn-both",
            json!({
                "turn_id": "turn-top-2",
                "x-codex-turn-metadata": "{\"turn_id\":\"turn-nested-2\"}"
            }),
            json!("turn-nested-2"),
        ),
        (
            "turn-none",
            json!({"originator": "codex_cli_rs"}),
            Value::Null,
        ),
    ];
    for (model, metadata, _) in &cases {
        let r = e
            .post()
            .json(
                &json!({"model": model, "stream": true, "input": [], "client_metadata": metadata}),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "{model}");
        r.text().await.unwrap();
    }
    let rows = e.wait_rows(cases.len()).await;
    for (model, _, want) in &cases {
        let row = rows
            .iter()
            .find(|r| r["model"] == *model)
            .unwrap_or_else(|| panic!("{model}: {rows:?}"));
        assert_eq!(&row["turn_id"], want, "{model}: {row}");
    }

    // Same fallback for a WS `response.create`.
    let mut ws = connect(&e, &[]).await;
    let mut create = create("");
    create["model"] = json!("turn-ws-top");
    create["client_metadata"] = json!({"turn_id": "turn-ws-top-1"});
    send(&mut ws, &create).await;
    read_until(&mut ws, |_| false).await;
    drop(ws);
    let rows = e.wait_rows(cases.len() + 1).await;
    let row = rows
        .iter()
        .find(|r| r["model"] == "turn-ws-top")
        .unwrap_or_else(|| panic!("{rows:?}"));
    assert_eq!(row["turn_id"], "turn-ws-top-1", "{row}");
}
