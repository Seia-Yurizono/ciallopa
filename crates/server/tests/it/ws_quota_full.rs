//! A WebSocket pinned to an account whose window is full (the upstream keeps serving from
//! purchased credits) moves to an account with quota at the start of the next turn.
#![allow(clippy::unwrap_used)]
use super::support::{completed, dial_ws, ws_turns, Ws};
use super::support::{http_client, proxy_state, serve, FixedStore as Store};
use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::{routing::get, Router};
use ciallopa_core::Router as _;
use ciallopa_core::*;
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tokio_tungstenite::tungstenite::{Error as WsError, Message as C};

const KEY: &str = "sk-cpa-0123456789abcdef";
const MODEL: &str = "gpt-5.5";
const CAP: &str = "api_key_spend_limit_exceeded";

type Log = Arc<Mutex<Vec<(String, &'static str)>>>;

async fn env(ids: Vec<&'static str>) -> (String, Arc<ciallopa_routing::CpaRouter>, Log) {
    env_with(&ids, &format!("[\"{KEY}\"]"), None).await
}

async fn env_with(
    ids: &[&str],
    keys: &str,
    usage: Option<Arc<ciallopa_usage::Recorder>>,
) -> (String, Arc<ciallopa_routing::CpaRouter>, Log) {
    let log: Log = Default::default();
    let l = log.clone();
    let http_log = log.clone();
    let up = Router::new().route(
        "/backend-api/codex/responses",
        get(
            move |h: axum::http::HeaderMap, ws: WebSocketUpgrade| async move {
                let a = h
                    .get("chatgpt-account-id")
                    .map(|v| v.to_str().unwrap().to_string())
                    .unwrap_or_default();
                l.lock().unwrap().push((a.clone(), "handshake"));
                ws_turns(ws, move |_| {
                    l.lock().unwrap().push((a.clone(), "turn"));
                    vec![completed("r")]
                })
            },
        )
        .post(move |h: axum::http::HeaderMap| async move {
            let account = h["chatgpt-account-id"].to_str().unwrap().to_owned();
            http_log.lock().unwrap().push((account, "http"));
            axum::Json(json!({"usage": {"output_tokens": 1}}))
        }),
    );
    let up_addr = serve(up).await;
    let cfg = Config::parse(&format!(
        "api_keys = {keys}\nupstream = \"http://{up_addr}/backend-api\"\n"
    ))
    .unwrap();
    let router = Arc::new(ciallopa_routing::CpaRouter::new(cfg.routing.clone()));
    let state = proxy_state(cfg, Arc::new(Store::new(ids)), router.clone(), usage);
    (serve(ciallopa::build_app(state)).await, router, log)
}

fn week(pct: f64) -> QuotaSnapshot {
    QuotaSnapshot {
        primary: Some(QuotaWindow {
            used_percent: pct,
            window_minutes: Some(10080),
            resets_at: Some(SystemTime::now() + Duration::from_secs(86_400)),
        }),
        secondary: None,
        plan: None,
    }
}

fn full(r: &ciallopa_routing::CpaRouter, id: &str) {
    let req = RouteRequest {
        model: MODEL.into(),
        ..Default::default()
    };
    r.report(
        &req,
        &id.to_owned(),
        &Outcome::Success {
            quota: Some(week(100.0)),
        },
    );
}

async fn connect(proxy: &str) -> Ws {
    dial(proxy).await.unwrap()
}

async fn dial(proxy: &str) -> Result<Ws, WsError> {
    dial_as(proxy, KEY).await
}

async fn dial_as(proxy: &str, key: &str) -> Result<Ws, WsError> {
    dial_ws(proxy, key, &[]).await.map(|(ws, _)| ws)
}

async fn turn(s: &mut Ws, extra: &str) -> String {
    s.send(C::Text(
        format!(r#"{{"type":"response.create","model":"{MODEL}"{extra},"input":[]}}"#).into(),
    ))
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match s.next().await.unwrap().unwrap() {
                C::Close(Some(f)) => return format!("close {}", u16::from(f.code)),
                m => {
                    let text = m.to_text().unwrap();
                    if !text.contains("codex.rate_limits") {
                        return text.to_string();
                    }
                }
            }
        }
    })
    .await
    .unwrap()
}

fn turns(log: &Log) -> Vec<String> {
    log.lock()
        .unwrap()
        .iter()
        .filter(|x| x.1 == "turn")
        .map(|x| x.0.clone())
        .collect()
}

#[tokio::test]
async fn ws_full_turn_moves_to_an_account_with_quota() {
    let (proxy, router, log) = env(vec!["a", "b"]).await;
    let mut s = connect(&proxy).await;
    assert!(turn(&mut s, "").await.contains("response.completed"));
    let pinned = turns(&log)[0].trim_start_matches("acct-").to_string();
    let other = if pinned == "a" { "b" } else { "a" };
    full(&router, &pinned);
    assert!(turn(&mut s, "").await.contains("response.completed"));
    assert_eq!(
        turns(&log),
        [format!("acct-{pinned}"), format!("acct-{other}")]
    );
    // Stays on the new account for the following turns.
    assert!(turn(&mut s, "").await.contains("response.completed"));
    assert_eq!(turns(&log).last().unwrap(), &format!("acct-{other}"));
}

#[tokio::test]
async fn ws_full_incremental_turn_closes_for_replay() {
    let (proxy, router, log) = env(vec!["a", "b"]).await;
    let mut s = connect(&proxy).await;
    assert!(turn(&mut s, "").await.contains("response.completed"));
    let pinned = turns(&log)[0].trim_start_matches("acct-").to_string();
    full(&router, &pinned);
    // previous_response_id lives on this connection only: the client replays elsewhere.
    let r = turn(&mut s, r#","previous_response_id":"resp_1""#).await;
    assert_eq!(r, "close 1012");
    assert_eq!(turns(&log).len(), 1, "nothing sent to the full account");
}

#[tokio::test]
async fn ws_stays_when_every_account_is_full() {
    let (proxy, router, log) = env(vec!["a", "b"]).await;
    let mut s = connect(&proxy).await;
    assert!(turn(&mut s, "").await.contains("response.completed"));
    full(&router, "a");
    full(&router, "b");
    let r = turn(&mut s, r#","previous_response_id":"resp_1""#).await;
    assert!(
        r.contains("response.completed"),
        "credits are the last resort: {r}"
    );
    let t = turns(&log);
    assert_eq!(t.len(), 2);
    assert_eq!(t[0], t[1]);
}

#[tokio::test]
async fn ws_key_share_redials_blocks_and_hot_reload_resumes_same_socket() {
    let log: Log = Default::default();
    let upstream_log = log.clone();
    let up = serve(Router::new().route(
        "/backend-api/codex/responses",
        get(move |h: axum::http::HeaderMap, ws: WebSocketUpgrade| {
            let upstream_log = upstream_log.clone();
            async move {
            let account = h["chatgpt-account-id"].to_str().unwrap().to_owned();
            upstream_log.lock().unwrap().push((account.clone(), "handshake"));
            ws.on_upgrade(move |mut socket| async move {
                while let Some(Ok(Message::Text(_))) = socket.recv().await {
                    upstream_log.lock().unwrap().push((account.clone(), "turn"));
                    let limits = json!({"type": "codex.rate_limits", "rate_limits": {
                        "primary": {"used_percent": 60, "window_minutes": 10080, "reset_after_seconds": 86400}
                    }});
                    let done = json!({"type": "response.completed", "response": {
                        "id": account, "usage": {"output_tokens": 25}
                    }});
                    for event in [limits, done] {
                        socket.send(Message::Text(event.to_string().into())).await.unwrap();
                    }
                }
            })
            }
        }),
    ))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        format!(
            r#"
upstream = "http://{up}/backend-api"
api_keys = [{{label="rin", key="{KEY}", admin=true, quota_share_percent=50}}]
[routing]
strategy = "weighted-round-robin"
[usage]
enabled = false
[ui]
allow_config_write = true
quota_refresh_mins = 0
reset_credits_refresh_mins = 0
"#
        ),
    )
    .unwrap();
    let cfg = Config::load(&path).unwrap();
    let router = Arc::new(ciallopa_routing::CpaRouter::new(cfg.routing.clone()));
    for id in ["a", "b"] {
        router.observe_quota(&id.into(), &week(0.0), SystemTime::now());
    }
    let store = Store::new(&["a", "b", "zero"]);
    store.update(|accounts| accounts[2].weight = 0);
    let state = proxy_state(cfg, Arc::new(store), router.clone(), None);
    let settings = ciallopa::settings::Settings::new(state, Some(path), None);
    let proxy = serve(ciallopa::build_app_with(settings)).await;

    let mut ws = connect(&proxy).await;
    let first: Value = serde_json::from_str(&turn(&mut ws, "").await).unwrap();
    assert_eq!(first["type"], "response.completed");
    let second: Value = serde_json::from_str(&turn(&mut ws, "").await).unwrap();
    assert_eq!(second["type"], "response.completed");
    assert_ne!(first["response"]["id"], second["response"]["id"]);

    let blocked: Value = serde_json::from_str(&turn(&mut ws, "").await).unwrap();
    assert_eq!(blocked["type"], "error");
    assert_eq!(blocked["status"], 429);
    assert_eq!(blocked["error"]["code"], CAP);
    assert_eq!(blocked["error"]["type"], CAP);
    assert!(blocked["headers"].is_null());
    assert_eq!(turns(&log).len(), 2);

    let Err(WsError::Http(r)) = dial(&proxy).await else {
        panic!("an exhausted key must fail the handshake");
    };
    assert_eq!(r.status(), 429);
    assert!(!r.headers().contains_key("retry-after"));
    assert!(!r.headers().contains_key("retry-after-ms"));
    let body: Value = serde_json::from_slice(r.body().as_ref().unwrap()).unwrap();
    assert_eq!(body["error"]["code"], CAP);
    assert_eq!(body["error"]["type"], CAP);

    let get = |path: &str| {
        http_client()
            .get(format!("http://{proxy}{path}"))
            .bearer_auth(KEY)
    };
    let status: Value = get("/admin/v1/keys/status")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!status.to_string().contains(KEY));
    let key = &status["keys"][0];
    assert_eq!(key["pool_share"]["n"], 2);
    assert_eq!(key["pool_share"]["out"], 2);
    assert_eq!(key["pool_share"]["ratio"], 1.0);
    assert_eq!(key["pool_share"]["icon"], "lock");
    for row in key["accounts"].as_array().unwrap() {
        assert_eq!(row["budget"], 50.0);
        assert_eq!(row["used"], 60.0);
        assert_eq!(row["spent"], true);
        assert_eq!(row["available"], false);
        // Use above the limit still reads as exactly the whole limit.
        assert_eq!(row["ratio"], 1.0);
        assert_eq!(row["reachable"], 1.0);
        let current = row["current"].as_f64().unwrap();
        assert_eq!(row["remaining_pct"], (100.0 - current).clamp(0.0, 100.0));
    }
    let config = get("/admin/v1/config")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let r = http_client()
        .put(format!("http://{proxy}/admin/v1/config/keys/rin"))
        .bearer_auth(KEY)
        .header("if-match", config.headers()["etag"].clone())
        .json(&json!({"quota_share_percent": 80}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "{}", r.text().await.unwrap());
    let resumed: Value = serde_json::from_str(&turn(&mut ws, "").await).unwrap();
    assert_eq!(resumed["type"], "response.completed");
    assert_eq!(resumed["response"]["id"], second["response"]["id"]);

    // A fresh cycle opened after the handshake accepts quota and usage from the
    // next turn. Using the connection's original timestamp would discard both.
    let account = resumed["response"]["id"].as_str().unwrap();
    let id = account.strip_prefix("acct-").unwrap();
    router.reset_account_quota(&id.to_owned(), SystemTime::now());
    assert!(turn(&mut ws, "").await.contains("response.completed"));
    let data: Value = get("/admin/v1/accounts")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(data["usage_enabled"], false);
    let active = data["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == id)
        .unwrap();
    let share = &active["cycle_share"];
    assert_eq!(share["baseline_used_pct"], 0.0);
    assert_eq!(share["current_used_pct"], 60.0);
    assert_eq!(
        share["keys"],
        json!([{"label": "rin", "weight_share": 1.0, "used_pct": 60.0, "credits": 0.005}])
    );
    assert_eq!(
        log.lock()
            .unwrap()
            .iter()
            .filter(|(_, event)| *event == "handshake")
            .count(),
        2
    );
    assert_eq!(turns(&log).len(), 4);
}

#[tokio::test]
async fn full_five_hour_window_blocks_both_http_and_ws_capped_keys() {
    const RIN: &str = "sk-rin-0123456789abcdef";
    const FULL_SHARE: &str = "sk-full-share-0123456789";
    let dir = tempfile::tempdir().unwrap();
    let rec = ciallopa_usage::Recorder::open(&ciallopa_core::config::UsageConfig {
        path: dir.path().join("usage.db"),
        ..Default::default()
    })
    .unwrap();
    let keys = format!(
        r#"[{{label="illya", key="{KEY}", admin=true}}, {{label="rin", key="{RIN}", quota_share_percent=50}}, {{label="full", key="{FULL_SHARE}", quota_share_percent=100}}]"#
    );
    let (proxy, router, log) = env_with(&["a"], &keys, Some(rec.clone())).await;
    let mut rin = dial_as(&proxy, RIN).await.unwrap();
    let mut full_share = dial_as(&proxy, FULL_SHARE).await.unwrap();
    let id = "a".to_string();
    let now = SystemTime::now();
    router.observe_quota(
        &id,
        &QuotaSnapshot {
            primary: Some(QuotaWindow {
                used_percent: 100.0,
                window_minutes: Some(300),
                resets_at: Some(now + Duration::from_secs(3600)),
            }),
            secondary: week(30.0).primary,
            plan: Some("pro".into()),
        },
        now,
    );
    let http = |key: &str| {
        http_client()
            .post(format!("http://{proxy}/v1/responses"))
            .bearer_auth(key)
            .json(&json!({"model": MODEL}))
            .send()
    };
    for (socket, key) in [(&mut rin, RIN), (&mut full_share, FULL_SHARE)] {
        let blocked: Value = serde_json::from_str(&turn(socket, "").await).unwrap();
        assert_eq!(blocked["status"], 429, "{blocked}");
        assert_eq!(blocked["error"]["code"], CAP);
        assert!(blocked["headers"]["retry-after"].is_null(), "{blocked}");
        assert!(blocked["headers"]["retry-after-ms"].is_null(), "{blocked}");
        let rejected = http(key).await.unwrap();
        assert_eq!(rejected.status(), 429);
        assert!(!rejected.headers().contains_key("retry-after"));
        assert!(!rejected.headers().contains_key("retry-after-ms"));
        assert_eq!(
            rejected.json::<Value>().await.unwrap()["error"]["code"],
            CAP
        );
    }
    let prewarm: Value =
        serde_json::from_str(&turn(&mut rin, r#","generate":false"#).await).unwrap();
    assert_eq!(prewarm["status"], 429);
    assert_eq!(prewarm["error"]["code"], CAP);
    assert_eq!(
        *log.lock().unwrap(),
        [
            ("acct-a".into(), "handshake"),
            ("acct-a".into(), "handshake")
        ]
    );

    let get = |path: &str| {
        http_client()
            .get(format!("http://{proxy}{path}"))
            .bearer_auth(KEY)
    };
    let account: Value = get("/admin/v1/accounts")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(account["accounts"][0]["quota_full"], true);
    let status: Value = get("/admin/v1/keys/status")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["keys"][0]["pool_share"]["kind"], "unlimited");
    let unlimited = &status["keys"][0]["accounts"][0];
    assert_eq!(unlimited["available"], true);
    assert!(unlimited["ratio"].is_null() && unlimited["reachable"].is_null());
    assert_eq!(unlimited["remaining_pct"], 70.0);
    for key in &status["keys"].as_array().unwrap()[1..] {
        let row = &key["accounts"][0];
        assert_eq!(row["full"], true);
        assert_eq!(row["temp"], true);
        assert_eq!(row["spent"], false);
        // Nothing used yet; the long window's 70 points left cover the whole limit.
        assert_eq!(row["ratio"], 0.0);
        assert_eq!(row["reachable"], 1.0);
        assert_eq!(row["remaining_pct"], 70.0);
        assert_eq!(key["pool_share"]["icon"], "clock");
    }
    assert_eq!(
        account["accounts"][0]["cycle_share"]["current_used_pct"],
        30.0
    );
    assert_eq!(account["accounts"][0]["status"], "normal");
    assert!(router.cooling_until(&id).is_none());
    assert!(router.model_cooling_until(&id, MODEL).is_none());

    rec.flush_blocking().unwrap();
    for (path, expected) in [
        (
            "/usage/v1/summary?group=key&key=rin&error=key_account_cap&exclude_prewarm=false",
            3,
        ),
        (
            "/usage/v1/summary?group=key&key=rin&error=key_account_cap&exclude_prewarm=1",
            2,
        ),
        (
            "/usage/v1/summary?group=key&key=rin&exclude_prewarm=false",
            2,
        ),
    ] {
        let data: Value = get(path)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let groups = data["summary"]["groups"].as_array().unwrap();
        assert_eq!(groups.len(), 1, "{data}");
        assert_eq!(groups[0]["group"], json!({"key": "rin"}));
        assert_eq!(groups[0]["count"], expected, "{path}: {data}");
        assert_eq!(
            groups[0]["key_cap_count"],
            if path.ends_with("=1") { 2 } else { 3 }
        );
    }
    for key in [RIN, FULL_SHARE] {
        let Err(WsError::Http(rejected)) = dial_as(&proxy, key).await else {
            panic!("capped key must fail the handshake");
        };
        assert_eq!(rejected.status(), 429);
        assert!(!rejected.headers().contains_key("retry-after"));
        assert!(!rejected.headers().contains_key("retry-after-ms"));
        let body: Value = serde_json::from_slice(rejected.body().as_ref().unwrap()).unwrap();
        assert_eq!(body["error"]["code"], CAP);
    }
    assert_eq!(http(KEY).await.unwrap().status(), 200);
    let mut unlimited = dial_as(&proxy, KEY).await.unwrap();
    assert!(turn(&mut unlimited, "")
        .await
        .contains("response.completed"));
    assert_eq!(turns(&log), ["acct-a"]);
    rec.shutdown();
}
