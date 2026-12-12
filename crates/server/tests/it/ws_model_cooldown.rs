//! WebSocket turns honour per-model cooldowns: the handshake has no model, so each
//! `response.create` re-checks its model on the pinned account (review item 16).
#![allow(clippy::unwrap_used)]
use super::support::{millis, proxy_state, serve, units, FixedStore as Store};
use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::{body::Body, response::Response, routing::post, Router};
use ciallopa_core::Router as _;
use ciallopa_core::*;
use futures::{SinkExt, StreamExt};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const KEY: &str = "sk-cpa-0123456789abcdef";
const MODEL: &str = "gpt-5.5";

type Log = Arc<Mutex<Vec<(String, &'static str, Duration)>>>;

fn acct(h: &axum::http::HeaderMap) -> String {
    h.get("chatgpt-account-id")
        .map(|v| v.to_str().unwrap().to_string())
        .unwrap_or_default()
}

async fn env(ids: Vec<&'static str>) -> (String, Arc<ciallopa_routing::CpaRouter>, Log, Instant) {
    env_usage(ids, None).await
}

async fn env_usage(
    ids: Vec<&'static str>,
    usage: Option<Arc<ciallopa_usage::Recorder>>,
) -> (String, Arc<ciallopa_routing::CpaRouter>, Log, Instant) {
    env_with(Store::new(&ids), "", usage).await
}

async fn env_with(
    store: Store,
    routing: &str,
    usage: Option<Arc<ciallopa_usage::Recorder>>,
) -> (String, Arc<ciallopa_routing::CpaRouter>, Log, Instant) {
    let t0 = Instant::now();
    let log: Log = Default::default();
    let (l1, l2) = (log.clone(), log.clone());
    let up = Router::new().route(
        "/backend-api/codex/responses",
        post(move |h: axum::http::HeaderMap| async move {
            l1.lock().unwrap().push((acct(&h), "http", t0.elapsed()));
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from(concat!(
                    "data: {\"type\":\"response.created\",\"response\":{\"id\":\"r\"}}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\"}}\n\n"
                )))
                .unwrap()
        })
        .get(
            move |h: axum::http::HeaderMap, ws: WebSocketUpgrade| async move {
                let a = acct(&h);
                l2.lock()
                    .unwrap()
                    .push((a.clone(), "ws-handshake", t0.elapsed()));
                ws.on_upgrade(move |mut s| async move {
                    while let Some(Ok(m)) = s.recv().await {
                        if let Message::Text(_) = m {
                            l2.lock()
                                .unwrap()
                                .push((a.clone(), "ws-turn", t0.elapsed()));
                            let _ = s
                                .send(Message::Text(
                                    r#"{"type":"response.completed","response":{"id":"r"}}"#.into(),
                                ))
                                .await;
                        }
                    }
                })
            },
        ),
    );
    let up_addr = serve(up).await;
    let cfg = Config::parse(&format!(
        "api_keys = [\"{KEY}\"]\nupstream = \"http://{up_addr}/backend-api\"\n[routing]\ncooldown_wait_secs = 20\n{routing}"
    ))
    .unwrap();
    let router = Arc::new(ciallopa_routing::CpaRouter::new(cfg.routing.clone()));
    let state = proxy_state(cfg, Arc::new(store), router.clone(), usage);
    (serve(ciallopa::build_app(state)).await, router, log, t0)
}

/// A per-model cooldown on `id` for MODEL, of `d` (404 not-found cooldown: model-scoped).
fn cool_model(r: &ciallopa_routing::CpaRouter, id: &str, d: Duration) {
    let req = RouteRequest {
        model: MODEL.into(),
        session: Default::default(),
        ..Default::default()
    };
    r.report(
        &req,
        &id.to_string(),
        &Outcome::NotFound {
            retry_after: None,
            cooldown: d,
        },
    );
}

async fn http(proxy: &str) -> u16 {
    super::support::http_client()
        .post(format!("http://{proxy}/v1/responses"))
        .bearer_auth(KEY)
        .body(format!(r#"{{"model":"{MODEL}","stream":true,"input":[]}}"#))
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

async fn ws_turn(proxy: &str) -> (u16, String) {
    ws_turn_with(proxy, "").await
}

async fn ws_turn_with(proxy: &str, extra: &str) -> (u16, String) {
    let mut req = format!("ws://{proxy}/v1/responses")
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("authorization", format!("Bearer {KEY}").parse().unwrap());
    let (mut s, r) = tokio_tungstenite::connect_async(req).await.unwrap();
    s.send(tokio_tungstenite::tungstenite::Message::Text(
        format!(r#"{{"type":"response.create","model":"{MODEL}"{extra},"input":[]}}"#).into(),
    ))
    .await
    .unwrap();
    let m = tokio::time::timeout(Duration::from_secs(15), s.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let text = match m {
        tokio_tungstenite::tungstenite::Message::Close(Some(f)) => {
            format!("close {}", u16::from(f.code))
        }
        m => m.to_text().unwrap().to_string(),
    };
    (r.status().as_u16(), text)
}

fn turns(log: &Log, from: usize) -> Vec<String> {
    log.lock().unwrap()[from..]
        .iter()
        .filter(|x| x.1 == "ws-turn")
        .map(|x| x.0.clone())
        .collect()
}

#[tokio::test]
async fn ws_turn_moves_off_an_account_cooling_for_its_model() {
    let (proxy, router, log, _) = env(vec!["a", "b"]).await;
    for _ in 0..4 {
        cool_model(&router, "a", units(60));
        let n = log.lock().unwrap().len();
        let (st, first) = ws_turn(&proxy).await;
        assert_eq!(st, 101);
        assert!(first.contains("response.completed"), "{first}");
        assert_eq!(
            turns(&log, n),
            ["acct-b"],
            "{:?}",
            &log.lock().unwrap()[n..]
        );
    }
    // Another model is not affected by the cooldown: no redial is needed for it.
    assert!(router
        .model_cooling_until(&"a".to_string(), "gpt-other")
        .is_none());
}

#[tokio::test]
async fn ws_turn_waits_out_a_short_model_cooldown_on_the_only_account() {
    let (proxy, router, log, _) = env(vec!["a"]).await;
    cool_model(&router, "a", units(2));
    let t = Instant::now();
    let (st, first) = ws_turn(&proxy).await;
    assert_eq!(st, 101);
    assert!(first.contains("response.completed"), "{first}");
    // Like HTTP: held until the cooldown ends, then sent on the (re-dialled) account.
    assert!(t.elapsed() >= millis(1500), "{:?}", t.elapsed());
    assert_eq!(turns(&log, 0), ["acct-a"]);
}

/// Weighted round robin never picks a zero-weight account, so it is no alternative: the
/// turn waits for the pinned account like with a single account.
#[tokio::test]
async fn ws_turn_waits_when_the_only_other_account_has_zero_weight() {
    let acct = |id: &str, weight| Account {
        id: id.into(),
        email: None,
        chatgpt_account_id: Some(format!("acct-{id}")),
        plan_type: None,
        priority: 0,
        weight,
        disabled: false,
    };
    let store = Store::with_accounts(vec![acct("a", 1), acct("b", 0)]);
    let (proxy, router, log, _) =
        env_with(store, "strategy = \"weighted-round-robin\"\n", None).await;
    cool_model(&router, "a", units(2));
    let t = Instant::now();
    let (st, first) = ws_turn(&proxy).await;
    assert_eq!(st, 101);
    assert!(first.contains("response.completed"), "{first}");
    assert!(t.elapsed() >= millis(1500), "{:?}", t.elapsed());
    assert_eq!(turns(&log, 0), ["acct-a"]);
}

#[tokio::test]
async fn ws_turn_reports_a_long_model_cooldown_like_http_without_sending() {
    let (proxy, router, log, _) = env(vec!["a"]).await;
    cool_model(&router, "a", units(60));
    let code = http(&proxy).await;
    let (st, first) = ws_turn(&proxy).await;
    assert_eq!(st, 101);
    let v: serde_json::Value = serde_json::from_str(&first).unwrap();
    assert_eq!(v["type"], "error", "{first}");
    assert_eq!(v["status"], code, "same status as HTTP: {first}");
    assert!(
        turns(&log, 0).is_empty(),
        "nothing reached the cooling account"
    );
}

/// The locally generated error frame names its turn's record, like an HTTP error does.
#[tokio::test]
async fn ws_local_error_frame_carries_the_turn_request_id() {
    let d = tempfile::tempdir().unwrap();
    let usage = ciallopa_usage::Recorder::open(&ciallopa_core::config::UsageConfig {
        path: d.path().join("usage.db"),
        flush_ms: 5,
        ..Default::default()
    })
    .unwrap();
    let (proxy, router, _log, _) = env_usage(vec!["a"], Some(usage)).await;
    cool_model(&router, "a", units(60));
    let (_, first) = ws_turn(&proxy).await;
    let v: serde_json::Value = serde_json::from_str(&first).unwrap();
    let mut id = None;
    for _ in 0..100 {
        let r: serde_json::Value = super::support::http_client()
            .get(format!("http://{proxy}/usage/v1/records?limit=5"))
            .bearer_auth(KEY)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        id = r["records"][0]["request_id"].as_str().map(str::to_string);
        if id.is_some() {
            break;
        }
        tokio::time::sleep(millis(20)).await;
    }
    assert_eq!(
        v["headers"]["x-request-id"],
        format!("cp-{}", id.unwrap()).as_str(),
        "{first}"
    );
}

#[tokio::test]
async fn ws_incremental_turn_on_a_cooling_account_closes_for_replay() {
    let (proxy, router, log, _) = env(vec!["a", "b"]).await;
    // Pin the next handshake to `a` and cool it for the model afterwards: the turn's
    // previous_response_id lives on this connection only, so the client must replay.
    cool_model(&router, "b", units(60));
    cool_model(&router, "a", units(60));
    let (st, first) = ws_turn_with(&proxy, r#","previous_response_id":"resp_1""#).await;
    assert_eq!(st, 101);
    assert_eq!(first, "close 1012");
    assert!(turns(&log, 0).is_empty());
}

#[tokio::test]
async fn ws_reconnects_use_the_learned_session_binding_and_key_model_hint() {
    const RIN: &str = "sk-rin-0123456789abcdef";
    const SOL: &str = "gpt-6.2-sol";
    const LUNA: &str = "gpt-6-luna";
    let log: Log = Default::default();
    let upstream_log = log.clone();
    let up = serve(Router::new().route(
        "/backend-api/codex/responses",
        axum::routing::get(move |h: axum::http::HeaderMap, ws: WebSocketUpgrade| {
            let log = upstream_log.clone();
            async move {
                let account = acct(&h);
                log.lock().unwrap().push((account.clone(), "ws-handshake", Duration::ZERO));
                ws.on_upgrade(move |mut socket| async move {
                    while let Some(Ok(Message::Text(text))) = socket.recv().await {
                        let body: serde_json::Value = serde_json::from_str(&text).unwrap();
                        log.lock().unwrap().push((account.clone(), "ws-turn", Duration::ZERO));
                        let event = if account == "acct-plus#2" && body["model"] == SOL {
                            serde_json::json!({"type": "error", "status": 400, "error": {
                                "code": "model_not_found", "subreason": "model_not_in_accessible_catalog",
                                "message": "model is not supported for this account"
                            }})
                        } else {
                            serde_json::json!({"type": "response.completed", "response": {"id": account}})
                        };
                        socket.send(Message::text(event.to_string())).await.unwrap();
                    }
                })
            }
        }),
    )).await;
    let store = Store::new(&["plus#2", "pro#1"]);
    store.update(|accounts| {
        for account in accounts {
            let (plan, priority) = if account.id == "plus#2" {
                ("plus", 5)
            } else {
                ("pro", 3)
            };
            account.plan_type = Some(plan.into());
            account.priority = priority;
        }
    });
    let cfg = Config::parse(&format!(
        r#"
upstream = "http://{up}/backend-api"
api_keys = [{{label="rin", key="{RIN}", quota_share_percent=50}}, {{label="illya", key="{KEY}"}}]
"#
    ))
    .unwrap();
    let router = Arc::new(ciallopa_routing::CpaRouter::new(cfg.routing.clone()));
    let state = proxy_state(cfg, Arc::new(store), router.clone(), None);
    let proxy = serve(ciallopa::build_app(state)).await;
    let turn = |key: &str, session: &str, model: &str, expected: &[(&str, &'static str)]| {
        let mut request = format!("ws://{proxy}/v1/responses")
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("authorization", format!("Bearer {key}").parse().unwrap());
        request
            .headers_mut()
            .insert("session_id", session.parse().unwrap());
        let event = serde_json::json!({"type": "response.create", "model": model, "input": []});
        let expected = expected
            .iter()
            .map(|(id, event)| (id.to_string(), *event))
            .collect::<Vec<_>>();
        let log = log.clone();
        async move {
            let start = log.lock().unwrap().len();
            let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
            socket
                .send(tokio_tungstenite::tungstenite::Message::text(
                    event.to_string(),
                ))
                .await
                .unwrap();
            let message = tokio::time::timeout(Duration::from_secs(5), socket.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let done: serde_json::Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
            assert_eq!(done["type"], "response.completed", "{done}");
            let actual = log.lock().unwrap()[start..]
                .iter()
                .map(|(id, event, _)| (id.clone(), *event))
                .collect::<Vec<_>>();
            assert_eq!(actual, expected);
            assert_eq!(done["response"]["id"], expected.last().unwrap().0);
        }
    };
    let plus = [("acct-plus#2", "ws-handshake"), ("acct-plus#2", "ws-turn")];
    let pro = [("acct-pro#1", "ws-handshake"), ("acct-pro#1", "ws-turn")];
    turn(RIN, "original", SOL, &[plus, pro].concat()).await;
    assert!(router.model_cooling_until(&"plus#2".into(), SOL).is_some());
    turn(RIN, "original", SOL, &pro).await;
    turn(RIN, "fresh", SOL, &pro).await;
    turn(KEY, "other", LUNA, &plus).await;
}

#[tokio::test]
async fn ws_disabling_or_removing_pinned_account_stops_next_turn() {
    let store = Arc::new(Store::new(&["a", "b"]));
    let log: Log = Default::default();
    let log_ws = log.clone();
    let t0 = Instant::now();
    let up = Router::new().route(
        "/backend-api/codex/responses",
        axum::routing::get(
            move |h: axum::http::HeaderMap, ws: WebSocketUpgrade| async move {
                let a = acct(&h);
                log_ws
                    .lock()
                    .unwrap()
                    .push((a.clone(), "ws-handshake", t0.elapsed()));
                ws.on_upgrade(move |mut s| async move {
                    while let Some(Ok(m)) = s.recv().await {
                        if let Message::Text(_) = m {
                            log_ws
                                .lock()
                                .unwrap()
                                .push((a.clone(), "ws-turn", t0.elapsed()));
                            let _ = s
                                .send(Message::Text(
                                    format!(r#"{{"type":"response.completed","response":{{"id":"{a}"}}}}"#)
                                        .into(),
                                ))
                                .await;
                        }
                    }
                })
            },
        ),
    );
    let up_addr = serve(up).await;
    let cfg = Config::parse(&format!(
        "api_keys = [\"{KEY}\"]\nupstream = \"http://{up_addr}/backend-api\"\n[routing]\nstrategy = \"fill-first\"\n"
    ))
    .unwrap();
    let router = Arc::new(ciallopa_routing::CpaRouter::new(cfg.routing.clone()));
    let state = proxy_state(cfg, store.clone(), router, None);
    let proxy = serve(ciallopa::build_app(state)).await;

    // 1. Turn 1 runs on "a"; disable "a"; replayable Turn 2 redials to "b" without hitting "a".
    let mut req = format!("ws://{proxy}/v1/responses")
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("authorization", format!("Bearer {KEY}").parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    let full = format!(r#"{{"type":"response.create","model":"{MODEL}","input":[]}}"#);
    ws.send(tokio_tungstenite::tungstenite::Message::text(full.clone()))
        .await
        .unwrap();
    let r1: serde_json::Value = serde_json::from_str(
        tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .to_text()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(r1["response"]["id"], "acct-a");

    store.update(|accounts| {
        accounts.iter_mut().find(|a| a.id == "a").unwrap().disabled = true;
    });
    ws.send(tokio_tungstenite::tungstenite::Message::text(full))
        .await
        .unwrap();
    let r2: serde_json::Value = serde_json::from_str(
        tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .to_text()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(r2["response"]["id"], "acct-b");

    // 2. Remove "b"; incremental Turn 3 (non-replayable) closes with 1012 without sending to "b".
    store.update(|accounts| accounts.retain(|a| a.id != "b"));
    let before = log.lock().unwrap().len();
    let inc = format!(
        r#"{{"type":"response.create","model":"{MODEL}","previous_response_id":"acct-b","input":[]}}"#
    );
    ws.send(tokio_tungstenite::tungstenite::Message::text(inc))
        .await
        .unwrap();
    let frame = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    match frame {
        tokio_tungstenite::tungstenite::Message::Close(Some(cf)) => {
            assert_eq!(u16::from(cf.code), 1012);
        }
        other => panic!("expected 1012 Close frame, got {other:?}"),
    }
    let after: Vec<_> = log.lock().unwrap()[before..].to_vec();
    assert!(
        after.is_empty(),
        "removed account must not receive turn 3: {after:?}"
    );
}
