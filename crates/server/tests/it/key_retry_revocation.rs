//! Same-account retries (after an upstream 401 credential refresh, after an overload wait,
//! and the `/v1/models` 401 retry) re-read the live API key: a key deleted mid-wait fails
//! with `invalid_api_key`, and an account dropped from the key's allowlist is never dialed
//! again — the request reselects from the narrowed allowlist instead.
#![allow(clippy::unwrap_used)]
use super::support::{http_client, proxy_state, serve, FixedStore};
use axum::body::Body;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use ciallopa_core::settings::SharedConfig;
use ciallopa_core::Config;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

const KEY: &str = "sk-cpa-retry-0123456789abcdef";
const OTHER: &str = "sk-cpa-other-0123456789abcdef";

#[derive(Clone, Copy)]
enum Refuse {
    /// `401` on the first hit: the engine refreshes credentials and retries the same account.
    Unauthorized,
    /// `503 server_is_overloaded` on the first hit with no other usable account: the engine
    /// waits and retries the same account.
    Overloaded,
}

/// Replacement config published at the moment the upstream refuses (i.e. during the
/// refresh or overload wait that precedes the same-account retry).
type Swap = Arc<Mutex<Option<(Arc<SharedConfig>, Config)>>>;

#[derive(Clone)]
struct Up {
    hits: Arc<Mutex<Vec<(&'static str, String)>>>,
    refuse: Refuse,
    swap: Swap,
}

impl Up {
    fn hit(&self, kind: &'static str, h: &HeaderMap) -> bool {
        let account = h
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer tok-"))
            .unwrap_or("?")
            .to_string();
        let mut hits = self.hits.lock().unwrap();
        hits.push((kind, account));
        let first = hits.len() == 1;
        if first {
            if let Some((shared, cfg)) = self.swap.lock().unwrap().take() {
                shared.store(cfg);
            }
        }
        first
    }

    fn refusal(&self) -> Response {
        let (status, body) = match self.refuse {
            Refuse::Unauthorized => (401, r#"{"error":{"code":"token_expired"}}"#),
            Refuse::Overloaded => (
                503,
                r#"{"error":{"type":"server_error","code":"server_is_overloaded","message":"busy"}}"#,
            ),
        };
        Response::builder()
            .status(status)
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap()
    }

    fn accounts(&self, kind: &str) -> Vec<String> {
        self.hits
            .lock()
            .unwrap()
            .iter()
            .filter(|(k, _)| *k == kind)
            .map(|(_, a)| a.clone())
            .collect()
    }
}

fn config(up: &str, keys: &str) -> Config {
    Config::parse(&format!(
        "api_keys = [{keys}]\nupstream = \"http://{up}/backend-api\"\n\
         [upstream_opts]\noverload_retry_wait_secs = 1\n"
    ))
    .unwrap()
}

fn only(accounts: &str) -> String {
    format!("{{ label = \"k\", key = \"{KEY}\", allowed_accounts = [{accounts}] }}")
}

fn other_key() -> String {
    format!("{{ label = \"o\", key = \"{OTHER}\" }}")
}

struct Env {
    proxy: String,
    up: Up,
}

/// Accounts `a` and `b`; the key starts restricted to `a`, so `a` is the only candidate and
/// every refusal retries the same account. `next_keys` is published while the refusal waits.
async fn env(refuse: Refuse, next_keys: &str) -> Env {
    let swap: Swap = Arc::default();
    let up = Up {
        hits: Arc::default(),
        refuse,
        swap: swap.clone(),
    };
    let (u1, u2) = (up.clone(), up.clone());
    let app = Router::new()
        .route(
            "/backend-api/codex/responses",
            post(move |h: HeaderMap| async move {
                if u1.hit("http", &h) {
                    return u1.refusal();
                }
                let a = &u1.accounts("http").last().cloned().unwrap();
                Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(Body::from(format!(
                        "data: {{\"type\":\"response.created\",\"response\":{{\"id\":\"r-{a}\"}}}}\n\n\
                         data: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"r-{a}\"}}}}\n\n"
                    )))
                    .unwrap()
            }),
        )
        .route(
            "/backend-api/codex/models",
            get(move |h: HeaderMap| async move {
                if u2.hit("models", &h) {
                    return u2.refusal();
                }
                axum::Json(json!({"models": [{"slug": "m"}]})).into_response()
            }),
        );
    let up_addr = serve(app).await;
    let cfg = config(&up_addr, &only("\"a\""));
    let router = Arc::new(ciallopa_routing::CpaRouter::new(cfg.routing.clone()));
    let state = proxy_state(cfg, Arc::new(FixedStore::new(&["a", "b"])), router, None);
    *swap.lock().unwrap() = Some((state.config.clone(), config(&up_addr, next_keys)));
    Env {
        proxy: serve(ciallopa::build_app(state)).await,
        up,
    }
}

impl Env {
    async fn responses(&self) -> (u16, String) {
        let r = http_client()
            .post(format!("http://{}/v1/responses", self.proxy))
            .bearer_auth(KEY)
            .header("content-type", "application/json")
            .body(r#"{"model":"gpt-5.5","stream":true,"input":[]}"#)
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    }

    async fn models(&self) -> (u16, String) {
        let r = http_client()
            .get(format!("http://{}/v1/models", self.proxy))
            .bearer_auth(KEY)
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    }
}

fn code(text: &str) -> Value {
    serde_json::from_str::<Value>(text).unwrap()["error"]["code"].clone()
}

#[tokio::test]
async fn refresh_retry_reselects_when_the_allowlist_drops_the_account() {
    let e = env(Refuse::Unauthorized, &only("\"b\"")).await;
    let (status, text) = e.responses().await;
    assert_eq!(status, 200, "{text}");
    assert!(text.contains("r-b"), "{text}");
    assert_eq!(
        e.up.accounts("http"),
        ["a", "b"],
        "revoked `a` was redialed"
    );
}

#[tokio::test]
async fn refresh_retry_stops_when_the_key_is_deleted() {
    let e = env(Refuse::Unauthorized, &other_key()).await;
    let (status, text) = e.responses().await;
    assert_eq!(status, 401, "{text}");
    assert_eq!(code(&text), "invalid_api_key", "{text}");
    assert_eq!(e.up.accounts("http"), ["a"]);
}

#[tokio::test]
async fn overload_wait_reselects_when_the_allowlist_drops_the_account() {
    let e = env(Refuse::Overloaded, &only("\"b\"")).await;
    let (status, text) = e.responses().await;
    assert_eq!(status, 200, "{text}");
    assert!(text.contains("r-b"), "{text}");
    assert_eq!(
        e.up.accounts("http"),
        ["a", "b"],
        "revoked `a` was redialed"
    );
}

#[tokio::test]
async fn overload_wait_stops_when_the_key_is_deleted() {
    let e = env(Refuse::Overloaded, &other_key()).await;
    let (status, text) = e.responses().await;
    assert_eq!(status, 401, "{text}");
    assert_eq!(code(&text), "invalid_api_key", "{text}");
    assert_eq!(e.up.accounts("http"), ["a"]);
}

#[tokio::test]
async fn models_refresh_retry_never_redials_a_revoked_account() {
    let e = env(Refuse::Unauthorized, &only("\"b\"")).await;
    let (status, text) = e.models().await;
    assert_ne!(status, 200, "{text}");
    assert_eq!(e.up.accounts("models"), ["a"], "revoked `a` was redialed");

    let e = env(Refuse::Unauthorized, &other_key()).await;
    let (status, text) = e.models().await;
    assert_eq!(status, 401, "{text}");
    assert_eq!(code(&text), "invalid_api_key", "{text}");
    assert_eq!(e.up.accounts("models"), ["a"]);
}
