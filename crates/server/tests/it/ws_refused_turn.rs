//! A WebSocket turn refused locally (`503`, no allowed subscription left) retires the idle
//! upstream socket: it is closed in the background, and later client control frames
//! (Ping/Pong) never touch it nor tear down the client connection.
#![allow(clippy::unwrap_used)]
use super::support::{completed, dial_ws, proxy_state, serve, FixedStore};
use axum::extract::ws::{Message as UpMsg, WebSocketUpgrade};
use axum::http::HeaderMap;
use axum::routing::get;
use axum::Router;
use ciallopa_core::Config;
use futures::{SinkExt, StreamExt};
use serde_json::Value;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message as C;

const KEY: &str = "sk-cpa-ws-refused-0123456789abcdef";

type Hits = Arc<Mutex<Vec<(&'static str, String)>>>;

fn push(hits: &Hits, kind: &'static str, account: &str) {
    hits.lock().unwrap().push((kind, account.to_string()));
}

fn count(hits: &Hits, kind: &str) -> usize {
    hits.lock()
        .unwrap()
        .iter()
        .filter(|(k, _)| *k == kind)
        .count()
}

async fn upstream(hits: Hits) -> String {
    let app = Router::new().route(
        "/backend-api/codex/responses",
        get(move |h: HeaderMap, ws: WebSocketUpgrade| async move {
            let a = h
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer tok-"))
                .unwrap_or("?")
                .to_string();
            push(&hits, "handshake", &a);
            ws.on_upgrade(move |mut socket| async move {
                while let Some(Ok(m)) = socket.recv().await {
                    match m {
                        UpMsg::Ping(_) => push(&hits, "ping", &a),
                        UpMsg::Pong(_) => push(&hits, "pong", &a),
                        UpMsg::Text(_) => {
                            push(&hits, "turn", &a);
                            let created = format!(
                                r#"{{"type":"response.created","response":{{"id":"r-{a}"}}}}"#
                            );
                            for frame in [created, completed(&format!("r-{a}"))] {
                                if socket.send(UpMsg::Text(frame.into())).await.is_err() {
                                    break;
                                }
                            }
                        }
                        _ => {}
                    }
                }
                push(&hits, "ws-closed", &a);
            })
        }),
    );
    serve(app).await
}

fn config(up: &str, allowed: &str) -> Config {
    Config::parse(&format!(
        "api_keys = [{{ label = \"k\", key = \"{KEY}\", allowed_accounts = [{allowed}] }}]\n\
         upstream = \"http://{up}/backend-api\"\n"
    ))
    .unwrap()
}

async fn turn(ws: &mut super::support::Ws) -> Value {
    ws.send(C::text(
        r#"{"type":"response.create","model":"gpt-5.5","input":[]}"#,
    ))
    .await
    .unwrap();
    loop {
        let m = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("turn timed out");
        match m {
            Some(Ok(C::Text(t))) => {
                let v: Value = serde_json::from_str(&t).unwrap();
                if v["type"] == "response.completed" || v["type"] == "error" {
                    return v;
                }
            }
            Some(Ok(_)) => {}
            other => panic!("client socket ended: {other:?}"),
        }
    }
}

#[tokio::test]
async fn refused_turn_retires_upstream_and_keeps_client_pings_local() {
    let hits = Hits::default();
    let up = upstream(hits.clone()).await;
    let cfg = config(&up, "\"a\"");
    let router = Arc::new(ciallopa_routing::CpaRouter::new(cfg.routing.clone()));
    let state = proxy_state(cfg, Arc::new(FixedStore::new(&["a", "b"])), router, None);
    let shared = state.config.clone();
    let proxy = serve(ciallopa::build_app(state)).await;

    let (mut ws, _) = dial_ws(&proxy, KEY, &[]).await.unwrap();
    assert_eq!(turn(&mut ws).await["type"], "response.completed");

    // No allowed subscription left: the turn is refused locally and the idle upstream
    // socket is handed to the background close.
    shared.store(config(&up, "\"ghost-id\""));
    let refused = turn(&mut ws).await;
    assert_eq!(refused["type"], "error", "{refused}");
    assert_eq!(refused["status"], 503, "{refused}");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while count(&hits, "ws-closed") == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "retired upstream socket still open"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // Client control frames on the idle connection stay local: the client socket answers
    // and stays open, and the retired upstream never sees them.
    ws.send(C::Ping(b"keepalive".to_vec().into()))
        .await
        .unwrap();
    ws.send(C::Pong(b"unsolicited".to_vec().into()))
        .await
        .unwrap();
    let pong = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match ws.next().await {
                Some(Ok(C::Pong(p))) => return p,
                Some(Ok(_)) => {}
                other => panic!("client socket ended after a Ping: {other:?}"),
            }
        }
    })
    .await
    .expect("no Pong for the client Ping");
    assert_eq!(&pong[..], b"keepalive");
    assert_eq!(count(&hits, "ping") + count(&hits, "pong"), 0);

    // The same client socket serves the next turn on a fresh upstream connection.
    shared.store(config(&up, "\"a\""));
    let back = turn(&mut ws).await;
    assert_eq!(back["type"], "response.completed", "{back}");
    assert_eq!(count(&hits, "handshake"), 2);
}
