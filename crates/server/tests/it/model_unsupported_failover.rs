//! Failover and plan-downgrade routing for `model_not_found` / `model_not_in_accessible_catalog`
//! across WebSocket (fresh & reused connections) and HTTP (400 & SSE prelude), plus bogus-model
//! safeguards and natural recovery upon renewal.
#![allow(clippy::unwrap_used)]

use super::support::{http_client, millis, proxy_state, serve, FixedStore as Store};
use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::{body::Body, response::Response, routing::post, Router};
use bytes::Bytes;
use ciallopa_core::Router as _;
use ciallopa_core::*;
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as C;

const KEY: &str = "sk-cpa-0123456789abcdef";
const SOL: &str = "gpt-6.2-sol";
const ASTRA: &str = "gpt-6.2-astra";
const TYPO: &str = "gpt-does-not-exist";

fn model_not_found_frame(model: &str) -> String {
    json!({
        "type": "error",
        "status": 400,
        "error": {
            "code": "model_not_found",
            "message": format!("The '{model}' model is not supported when using Codex with a ChatGPT account."),
            "subreason": "model_not_in_accessible_catalog",
            "type": "invalid_request_error"
        }
    })
    .to_string()
}

#[derive(Default)]
struct Rules {
    /// `(account, model)` pairs that return `model_not_found` on WS and HTTP.
    deny: HashSet<(String, String)>,
    /// If true, HTTP returns 200 SSE with an in-stream `error` frame instead of HTTP 400.
    http_sse_error: bool,
}

type Log = Arc<Mutex<Vec<(String, &'static str, String)>>>;

struct Env {
    proxy: String,
    router: Arc<ciallopa_routing::CpaRouter>,
    rules: Arc<Mutex<Rules>>,
    log: Log,
    usage: Option<Arc<ciallopa_usage::Recorder>>,
    _dir: Option<tempfile::TempDir>,
}

impl Drop for Env {
    fn drop(&mut self) {
        if let Some(u) = &self.usage {
            u.shutdown();
        }
    }
}

impl Env {
    fn hits(&self, kind: &str) -> Vec<(String, String)> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|x| x.1 == kind)
            .map(|x| (x.0.clone(), x.2.clone()))
            .collect()
    }
}

fn acct_of(h: &axum::http::HeaderMap) -> String {
    h.get("chatgpt-account-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim_start_matches("acct-")
        .to_string()
}

async fn env_with(accounts: Vec<Account>, with_usage: bool) -> Env {
    let log: Log = Default::default();
    let rules: Arc<Mutex<Rules>> = Default::default();
    let (l1, l2) = (log.clone(), log.clone());
    let (r1, r2) = (rules.clone(), rules.clone());

    let up = Router::new().route(
        "/backend-api/codex/responses",
        post(move |h: axum::http::HeaderMap, body: Bytes| {
            let log = l1.clone();
            let rules = r1.clone();
            async move {
                let a = acct_of(&h);
                let v: Value = serde_json::from_slice(&body).unwrap_or_default();
                let model = v["model"].as_str().unwrap_or("").to_string();
                log.lock().unwrap().push((a.clone(), "http", model.clone()));
                let (denied, sse_err) = {
                    let g = rules.lock().unwrap();
                    (
                        g.deny.contains(&(a.clone(), model.clone()))
                            || g.deny.contains(&("*".into(), model.clone())),
                        g.http_sse_error,
                    )
                };
                if denied {
                    let frame = model_not_found_frame(&model);
                    if sse_err {
                        return Response::builder()
                            .status(200)
                            .header("content-type", "text/event-stream")
                            .body(Body::from(format!("data: {frame}\n\n")))
                            .unwrap();
                    }
                    return Response::builder()
                        .status(400)
                        .header("content-type", "application/json")
                        .body(Body::from(frame))
                        .unwrap();
                }
                Response::builder()
                    .status(200)
                    .header("content-type", "text/event-stream")
                    .body(Body::from(format!(
                        "data: {{\"type\":\"response.created\",\"response\":{{\"id\":\"r-{a}\"}}}}\n\n\
                         data: {{\"type\":\"response.output_text.delta\",\"delta\":\"ok-{a}\"}}\n\n\
                         data: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"r-{a}\"}}}}\n\n"
                    )))
                    .unwrap()
            }
        })
        .get(move |h: axum::http::HeaderMap, ws: WebSocketUpgrade| {
            let log = l2.clone();
            let rules = r2.clone();
            async move {
                let a = acct_of(&h);
                log.lock()
                    .unwrap()
                    .push((a.clone(), "ws-handshake", String::new()));
                ws.on_upgrade(move |mut s| async move {
                    while let Some(Ok(m)) = s.recv().await {
                        let Message::Text(t) = m else { continue };
                        let v: Value = serde_json::from_str(t.as_str()).unwrap_or_default();
                        let model = v["model"].as_str().unwrap_or("").to_string();
                        log.lock()
                            .unwrap()
                            .push((a.clone(), "ws-turn", model.clone()));
                        let denied = {
                            let g = rules.lock().unwrap();
                            g.deny.contains(&(a.clone(), model.clone()))
                                || g.deny.contains(&("*".into(), model.clone()))
                        };
                        if denied {
                            let _ = s
                                .send(Message::Text(model_not_found_frame(&model).into()))
                                .await;
                        } else {
                            let _ = s
                                .send(Message::Text(
                                    format!(
                                        r#"{{"type":"response.created","response":{{"id":"r-{a}"}}}}"#
                                    )
                                    .into(),
                                ))
                                .await;
                            let _ = s
                                .send(Message::Text(
                                    format!(
                                        r#"{{"type":"response.output_text.delta","delta":"ok-{a}"}}"#
                                    )
                                    .into(),
                                ))
                                .await;
                            let _ = s
                                .send(Message::Text(
                                    format!(
                                        r#"{{"type":"response.completed","response":{{"id":"r-{a}"}}}}"#
                                    )
                                    .into(),
                                ))
                                .await;
                        }
                    }
                })
            }
        }),
    );

    let up_addr = serve(up).await;
    let cfg = Config::parse(&format!(
        "api_keys = [\"{KEY}\"]\nupstream = \"http://{up_addr}/backend-api\"\n[routing]\nstrategy = \"fill-first\"\n[upstream_opts]\ncompress_requests = false\n"
    ))
    .unwrap();
    let router = Arc::new(ciallopa_routing::CpaRouter::new(cfg.routing.clone()));
    let (usage, dir) = if with_usage {
        let d = tempfile::tempdir().unwrap();
        let u = ciallopa_usage::Recorder::open(&ciallopa_core::config::UsageConfig {
            path: d.path().join("usage.db"),
            flush_ms: 5,
            ..Default::default()
        })
        .unwrap();
        (Some(u), Some(d))
    } else {
        (None, None)
    };
    let state = proxy_state(
        cfg,
        Arc::new(Store::with_accounts(accounts)),
        router.clone(),
        usage.clone(),
    );
    Env {
        proxy: serve(ciallopa::build_app(state)).await,
        router,
        rules,
        log,
        usage,
        _dir: dir,
    }
}

fn acct(id: &str, plan: Option<&str>) -> Account {
    Account {
        id: id.into(),
        email: None,
        chatgpt_account_id: Some(format!("acct-{id}")),
        plan_type: plan.map(str::to_string),
        priority: 0,
        weight: 1,
        disabled: false,
    }
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn ws_connect(proxy: &str) -> Ws {
    let mut req = format!("ws://{proxy}/v1/responses")
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("authorization", format!("Bearer {KEY}").parse().unwrap());
    tokio_tungstenite::connect_async(req).await.unwrap().0
}

async fn ws_turn(ws: &mut Ws, model: &str, extra: &str) -> Vec<String> {
    ws.send(C::Text(
        format!(r#"{{"type":"response.create","model":"{model}"{extra},"input":[]}}"#).into(),
    ))
    .await
    .unwrap();
    let mut frames = Vec::new();
    loop {
        match tokio::time::timeout(Duration::from_secs(10), ws.next())
            .await
            .unwrap()
        {
            Some(Ok(C::Close(f))) => {
                frames.push(format!("close {}", f.map_or(1005, |f| u16::from(f.code))));
                return frames;
            }
            Some(Ok(C::Text(t))) => {
                let s = t.to_string();
                let done = s.contains("response.completed") || s.contains("\"type\":\"error\"");
                frames.push(s);
                if done {
                    return frames;
                }
            }
            Some(Ok(_)) => {}
            other => panic!("unexpected ws item {other:?} after {frames:?}"),
        }
    }
}

async fn wait_records(proxy: &str, want: usize) -> Vec<Value> {
    for _ in 0..100 {
        let r: Value = http_client()
            .get(format!("http://{proxy}/usage/v1/records?limit=20"))
            .bearer_auth(KEY)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let recs = r["records"].as_array().cloned().unwrap_or_default();
        if recs.len() >= want {
            return recs;
        }
        tokio::time::sleep(millis(20)).await;
    }
    panic!("timed out waiting for {want} usage records");
}

#[tokio::test]
async fn ws_model_not_found_fails_over_and_cools_only_that_model() {
    let e = env_with(vec![acct("a", Some("plus")), acct("b", Some("pro"))], true).await;
    e.rules
        .lock()
        .unwrap()
        .deny
        .insert(("a".into(), SOL.into()));

    let mut ws = ws_connect(&e.proxy).await;
    let frames = ws_turn(&mut ws, SOL, "").await;
    assert!(
        frames.iter().any(|f| f.contains("ok-b")),
        "expected transparent failover to b: {frames:?}"
    );
    assert_eq!(
        e.hits("ws-turn"),
        vec![("a".into(), SOL.into()), ("b".into(), SOL.into())]
    );
    assert!(e.router.model_cooling_until(&"a".into(), SOL).is_some());
    assert!(
        e.router.model_cooling_until(&"a".into(), ASTRA).is_none(),
        "cooldown must stay scoped to the rejected model"
    );
    assert!(e.router.cooling_until(&"b".into()).is_none());

    let recs = wait_records(&e.proxy, 1).await;
    assert_eq!(recs[0]["switches"], 1, "{recs:?}");
    assert!(recs[0]["error"].is_null(), "{recs:?}");

    // A fresh WS connection requesting the same model moves off `a` before sending anything to `a`.
    let before = e.hits("ws-turn").len();
    let mut ws2 = ws_connect(&e.proxy).await;
    let frames2 = ws_turn(&mut ws2, SOL, "").await;
    assert!(frames2.iter().any(|f| f.contains("ok-b")), "{frames2:?}");
    assert_eq!(&e.hits("ws-turn")[before..], &[("b".into(), SOL.into())]);
}

#[tokio::test]
async fn ws_incremental_model_not_found_closes_for_replay() {
    let e = env_with(vec![acct("a", Some("plus")), acct("b", Some("pro"))], false).await;
    let mut ws = ws_connect(&e.proxy).await;
    let first = ws_turn(&mut ws, SOL, "").await;
    assert!(first.iter().any(|f| f.contains("ok-a")), "{first:?}");

    // Account `a` loses access to SOL mid-session; next incremental turn cannot be replayed
    // verbatim onto `b`, so the proxy closes 1012 for Codex to reconnect and replay full input.
    e.rules
        .lock()
        .unwrap()
        .deny
        .insert(("a".into(), SOL.into()));
    let second = ws_turn(&mut ws, SOL, r#","previous_response_id":"r-a""#).await;
    assert_eq!(second, vec!["close 1012"]);
}

#[tokio::test]
async fn ws_invalid_model_on_all_accounts_is_bounded_and_never_cools() {
    let e = env_with(
        vec![
            acct("a", Some("plus")),
            acct("b", Some("plus")),
            acct("c", Some("pro")),
            acct("d", Some("pro")),
            acct("e", Some("pro")),
        ],
        false,
    )
    .await;
    e.rules
        .lock()
        .unwrap()
        .deny
        .insert(("*".into(), TYPO.into()));

    let mut ws = ws_connect(&e.proxy).await;
    let frames = ws_turn(&mut ws, TYPO, "").await;
    assert!(
        frames.iter().any(|f| f.contains("model_not_found")),
        "client must receive the real model_not_found error: {frames:?}"
    );
    // Bounded to initial attempt + MAX_MODEL_UNSUPPORTED_SWITCHES (3) = 4, not all 5 accounts.
    assert_eq!(e.hits("ws-turn").len(), 4, "{:?}", e.hits("ws-turn"));
    for id in ["a", "b", "c", "d", "e"] {
        assert!(
            e.router.cooling_until(&id.into()).is_none(),
            "account {id} must not be cooled for a universally invalid model"
        );
    }

    // The WS connection stays open and healthy for the next valid turn.
    let next = ws_turn(&mut ws, SOL, "").await;
    assert!(
        next.iter().any(|f| f.contains("response.completed")),
        "{next:?}"
    );
}

#[tokio::test]
async fn ws_downgraded_account_keeps_serving_usable_models_and_recovers_on_renewal() {
    let e = env_with(vec![acct("a", Some("plus")), acct("b", Some("pro"))], false).await;

    // Account `a` downgrades to `free`: SOL is unavailable on `a`, while ASTRA remains usable.
    e.router.observe_plan(&"a".into(), "free");
    e.rules
        .lock()
        .unwrap()
        .deny
        .insert(("a".into(), SOL.into()));

    // 1. Request for SOL hits `a` -> transparently fails over to `b` and cools only `(a, SOL)`.
    let mut ws = ws_connect(&e.proxy).await;
    let first = ws_turn(&mut ws, SOL, "").await;
    assert!(first.iter().any(|f| f.contains("ok-b")), "{first:?}");
    assert!(e.router.model_cooling_until(&"a".into(), SOL).is_some());
    assert!(e.router.model_cooling_until(&"a".into(), ASTRA).is_none());

    // 2. The HTTP request routes ASTRA to `a` and teaches the key's new model
    // hint before the empty-model WS handshake.
    let before_http = e.hits("http").len();
    let usable_http = http_client()
        .post(format!("http://{}/v1/responses", e.proxy))
        .bearer_auth(KEY)
        .body(format!(r#"{{"model":"{ASTRA}","stream":true,"input":[]}}"#))
        .send()
        .await
        .unwrap();
    assert_eq!(usable_http.status(), 200);
    assert!(usable_http.text().await.unwrap().contains("ok-a"));
    assert_eq!(
        &e.hits("http")[before_http..],
        &[("a".into(), ASTRA.into())]
    );
    let before_ws = e.hits("ws-turn").len();
    let mut ws2 = ws_connect(&e.proxy).await;
    let usable_ws = ws_turn(&mut ws2, ASTRA, "").await;
    assert!(
        usable_ws.iter().any(|f| f.contains("ok-a")),
        "{usable_ws:?}"
    );
    assert_eq!(
        &e.hits("ws-turn")[before_ws..],
        &[("a".into(), ASTRA.into())]
    );

    // 3. SOL continues skipping `a` directly without hitting `a`.
    let before_sol = e.hits("ws-turn").len();
    let mut ws3 = ws_connect(&e.proxy).await;
    let sol_again = ws_turn(&mut ws3, SOL, "").await;
    assert!(
        sol_again.iter().any(|f| f.contains("ok-b")),
        "{sol_again:?}"
    );
    assert_eq!(
        &e.hits("ws-turn")[before_sol..],
        &[("b".into(), SOL.into())]
    );

    // 4. Renewal (`free` -> `plus`) clears `(a, SOL)` cooldown immediately so `a` serves SOL again.
    e.rules
        .lock()
        .unwrap()
        .deny
        .remove(&("a".into(), SOL.into()));
    e.router.observe_plan(&"a".into(), "plus");
    assert!(e.router.model_cooling_until(&"a".into(), SOL).is_none());

    let before_renew = e.hits("ws-turn").len();
    let mut ws4 = ws_connect(&e.proxy).await;
    let fourth = ws_turn(&mut ws4, SOL, "").await;
    assert!(fourth.iter().any(|f| f.contains("ok-a")), "{fourth:?}");
    assert_eq!(
        &e.hits("ws-turn")[before_renew..],
        &[("a".into(), SOL.into())]
    );
}

#[tokio::test]
async fn http_400_and_sse_model_not_found_failover_and_bogus_model_safeguard() {
    let e = env_with(
        vec![
            acct("a", Some("plus")),
            acct("b", Some("pro")),
            acct("c", Some("pro")),
            acct("d", Some("pro")),
            acct("e", Some("pro")),
        ],
        false,
    )
    .await;
    e.rules
        .lock()
        .unwrap()
        .deny
        .insert(("a".into(), SOL.into()));

    // 1. HTTP 400 `model_not_found` on `a` fails over to `b` and cools `(a, SOL)`.
    let r = http_client()
        .post(format!("http://{}/v1/responses", e.proxy))
        .bearer_auth(KEY)
        .body(format!(r#"{{"model":"{SOL}","stream":true,"input":[]}}"#))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert!(r.text().await.unwrap().contains("ok-b"));
    assert!(e.router.model_cooling_until(&"a".into(), SOL).is_some());
    assert!(e.router.model_cooling_until(&"a".into(), ASTRA).is_none());

    // 2. HTTP 200 SSE prelude `error` `model_not_found` on `a` for `ASTRA` fails over to `b`
    // and cools `(a, ASTRA)`.
    {
        let mut g = e.rules.lock().unwrap();
        g.http_sse_error = true;
        g.deny.insert(("a".into(), ASTRA.into()));
    }
    let r2 = http_client()
        .post(format!("http://{}/v1/responses", e.proxy))
        .bearer_auth(KEY)
        .body(format!(r#"{{"model":"{ASTRA}","stream":true,"input":[]}}"#))
        .send()
        .await
        .unwrap();
    assert_eq!(r2.status(), 200);
    assert!(r2.text().await.unwrap().contains("ok-b"));
    assert!(e.router.model_cooling_until(&"a".into(), ASTRA).is_some());

    // 3. Universal invalid model (`TYPO`) on HTTP 400 stops at 4 attempts (3 switches) and cools
    // zero accounts.
    {
        let mut g = e.rules.lock().unwrap();
        g.http_sse_error = false;
        g.deny.insert(("*".into(), TYPO.into()));
    }
    let before = e.hits("http").len();
    let r3 = http_client()
        .post(format!("http://{}/v1/responses", e.proxy))
        .bearer_auth(KEY)
        .body(format!(r#"{{"model":"{TYPO}","stream":true,"input":[]}}"#))
        .send()
        .await
        .unwrap();
    assert_eq!(r3.status(), 400);
    assert!(r3.text().await.unwrap().contains("model_not_found"));
    assert_eq!(e.hits("http").len() - before, 4);
    for id in ["a", "b", "c", "d", "e"] {
        assert!(
            e.router.model_cooling_until(&id.into(), TYPO).is_none(),
            "account {id} must not be cooled for universal invalid model"
        );
    }
}
