//! Live settings: reload pipeline (hot apply, pending restart, rejected reload unchanged,
//! live WebSocket kept), management config API (ETag / If-Match, comment-preserving
//! write-back, key management) and account management (removal cleanup). Management calls use
//! a root session; API keys only reach the forwarding routes.
#![allow(clippy::unwrap_used)]
use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::{response::Response, routing::get, Router};
use ciallopa::settings::Settings;
use ciallopa_core::Router as _;
use ciallopa_core::*;
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const KEY: &str = "sk-cpa-0123456789abcdef";

async fn up_ws(ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(|mut s| async move {
        while let Some(Ok(Message::Text(t))) = s.recv().await {
            let _ = s
                .send(Message::Text(
                    format!(r#"{{"type":"response.completed","echo":{t}}}"#).into(),
                ))
                .await;
        }
    })
}

use super::support::{app_state, http_client, root_cookie, serve};

async fn wait_until<F, Fut>(mut ready: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if ready().await {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "state did not converge before deadline"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

struct Env {
    proxy: String,
    path: PathBuf,
    up: String,
    auth: PathBuf,
    upstream: Arc<ciallopa_upstream::UpstreamClient>,
    router: Arc<ciallopa_routing::CpaRouter>,
    settings: Arc<Settings>,
    _dir: tempfile::TempDir,
    http: reqwest::Client,
    /// Root session (`None` when the UI is disabled).
    cookie: Option<String>,
}

fn base(up: &str, auth: &std::path::Path, extra: &str) -> String {
    format!(
        "# ciallopa test config\napi_keys = [{{label = \"admin\", key = \"{KEY}\"}}]   # client keys\nupstream = \"http://{up}/backend-api\"\nauth_dir = \"{}\"\n\n[routing]\n# how accounts are picked\nstrategy = \"round-robin\"\n\n[usage]\nenabled = false\n{extra}",
        auth.display()
    )
}

async fn env(extra: &str) -> Env {
    setup(extra, false).await
}

async fn setup(extra: &str, usage_enabled: bool) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let auth = dir.path().join("auths");
    std::fs::create_dir_all(&auth).unwrap();
    for id in ["a", "b"] {
        std::fs::write(
            auth.join(format!("{id}.json")),
            json!({"type":"codex","email":format!("{id}@x"),"access_token":format!("tok-{id}"),"account_id":format!("acc-{id}")}).to_string(),
        )
        .unwrap();
    }
    let up = serve(
        Router::new()
            .route("/backend-api/codex/responses", get(up_ws))
            .route(
                "/cdn-cgi/trace",
                get(|| async { "h=x\nip=192.0.2.1\nloc=JP\ncolo=NRT\n" }),
            ),
    )
    .await;
    let path = dir.path().join("config.toml");
    let mut text = base(&up, &auth, extra);
    if usage_enabled {
        text = text.replace(
            "enabled = false",
            &format!(
                "enabled = true\npath = '{}'",
                dir.path().join("usage.db").display()
            ),
        );
    }
    // H-01: the file names its own users DB, so reloads never move it back to `~`.
    let mut doc: toml_edit::DocumentMut = text.parse().unwrap();
    let ui = doc["ui"].or_insert(toml_edit::table());
    if ui.get("users_path").is_none() {
        ui["users_path"] = toml_edit::value(dir.path().join("users.db").display().to_string());
    }
    std::fs::write(&path, doc.to_string()).unwrap();
    let cfg = Config::load(&path).unwrap();
    let router = Arc::new(ciallopa_routing::CpaRouter::new(cfg.routing.clone()));
    let usage = usage_enabled.then(|| ciallopa_usage::Recorder::open(&cfg.usage).unwrap());
    let accounts = Arc::new(
        ciallopa_auth::FileAccountStore::open(auth.clone())
            .await
            .unwrap(),
    );
    let state = app_state(cfg, accounts, router.clone(), usage);
    let upstream = state.upstream.clone();
    let settings = Settings::new(state, Some(path.clone()), None);
    settings.init_known_accounts().await;
    let ui = settings.running().ui.enabled;
    let proxy = serve(ciallopa::build_app_with(settings.clone())).await;
    let cookie = if ui {
        Some(root_cookie(&proxy).await)
    } else {
        None
    };
    Env {
        proxy,
        path,
        up,
        auth,
        upstream,
        router,
        settings,
        _dir: dir,
        http: http_client(),
        cookie,
    }
}

impl Env {
    fn url(&self, p: &str) -> String {
        format!("http://{}{p}", self.proxy)
    }
    /// Management and usage routes with the root session, forwarding routes with the key.
    fn req(&self, m: reqwest::Method, p: &str) -> reqwest::RequestBuilder {
        let r = self.http.request(m, self.url(p));
        match &self.cookie {
            Some(c) if p.starts_with("/admin/") || p.starts_with("/usage/") => {
                r.header("cookie", c)
            }
            _ => r.bearer_auth(KEY),
        }
    }
    fn write(&self, extra: &str) {
        std::fs::write(&self.path, base(&self.up, &self.auth, extra)).unwrap();
    }
    async fn reload(&self) -> reqwest::Response {
        self.req(reqwest::Method::POST, "/admin/v1/config/reload")
            .json(&json!({}))
            .send()
            .await
            .unwrap()
    }
    async fn config(&self) -> (Value, String) {
        let r = self
            .req(reqwest::Method::GET, "/admin/v1/config")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        let etag = r.headers()["etag"].to_str().unwrap().to_string();
        (r.json().await.unwrap(), etag)
    }
}

#[tokio::test]
async fn reload_applies_hot_keeps_live_ws_and_records_pending() {
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message as M};
    let e = env("").await;
    let mut req = format!("ws://{}/backend-api/codex/responses", e.proxy)
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("authorization", format!("Bearer {KEY}").parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    ws.send(M::text(r#"{"type":"response.create","n":1}"#))
        .await
        .unwrap();
    assert!(ws
        .next()
        .await
        .unwrap()
        .unwrap()
        .to_text()
        .unwrap()
        .contains("echo"));
    e.upstream.pools.get("a").unwrap();
    assert_eq!(e.upstream.pools.len(), 1);

    // Hot: strategy, connect timeout (client rebuild), cookie jar, new key. Restart: listen.
    let k2 = "sk-cpa-second-key-0123456789";
    std::fs::write(
        &e.path,
        base(&e.up, &e.auth, "").replace(
            &format!("api_keys = [{{label = \"admin\", key = \"{KEY}\"}}]"),
            &format!("api_keys = [{{label = \"admin\", key = \"{KEY}\"}}, {{ label = \"two\", key = \"{k2}\" }}]\nlisten = \"127.0.0.1:1\""),
        ).replace("strategy = \"round-robin\"", "strategy = \"fill-first\"")
            + "[upstream_opts]\nconnect_timeout_secs = 5\ncloudflare_cookies = true\n",
    )
    .unwrap();
    let r = e.reload().await;
    assert_eq!(r.status(), 200);
    let j: Value = r.json().await.unwrap();
    let applied: Vec<&str> = j["applied"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["key"].as_str().unwrap())
        .collect();
    assert!(applied.contains(&"routing.strategy"), "{j}");
    assert!(applied.contains(&"upstream_opts.connect_timeout_secs"));
    assert!(!applied.contains(&"listen"));
    assert_eq!(j["pending_restart"][0]["key"], "listen");
    assert!(!j.to_string().contains(k2), "secret in response: {j}");
    assert_eq!(
        e.upstream.pools.len(),
        0,
        "timeout change drops clients (rebuilt lazily)"
    );
    assert!(e.upstream.pools.jar("a").is_some(), "jar preserved");
    let (c, _) = e.config().await;
    assert_eq!(c["running"]["routing.strategy"], "fill-first");
    assert_eq!(c["running"]["listen"], "127.0.0.1:8317");
    // the live WebSocket survives the reload
    ws.send(M::text(r#"{"type":"response.create","n":2}"#))
        .await
        .unwrap();
    assert!(ws
        .next()
        .await
        .unwrap()
        .unwrap()
        .to_text()
        .unwrap()
        .contains("\"n\":2"));
    // The new key works at once for client routes; API keys never reach management routes.
    let mut req = format!("ws://{}/backend-api/codex/responses", e.proxy)
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("authorization", format!("Bearer {k2}").parse().unwrap());
    let (mut ws2, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    ws2.send(M::text(r#"{"type":"response.create","n":3}"#))
        .await
        .unwrap();
    assert!(ws2
        .next()
        .await
        .unwrap()
        .unwrap()
        .to_text()
        .unwrap()
        .contains("\"n\":3"));
    for p in ["/admin/v1/config", "/usage/v1/client-fingerprint"] {
        let r = e.http.get(e.url(p)).bearer_auth(k2).send().await.unwrap();
        assert_eq!(r.status(), 401, "{p}");
    }
}

/// Egress proxy switch: idle WebSockets get a normal close (the client reconnects through
/// the new egress), a dead proxy is a `proxy_connect` error without account switching, and
/// the test endpoint probes unsaved candidates with a fresh client.
#[tokio::test]
async fn egress_switch_closes_idle_ws_and_proxy_test() {
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message as M};
    let e = env("[ui]\n").await;
    let with_top = |top: &str| {
        base(&e.up, &e.auth, "[ui]\n").replace("auth_dir = ", &format!("{top}\nauth_dir = "))
    };
    let ws_req = || {
        let mut req = format!("ws://{}/backend-api/codex/responses", e.proxy)
            .into_client_request()
            .unwrap();
        req.headers_mut()
            .insert("authorization", format!("Bearer {KEY}").parse().unwrap());
        req
    };
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_req()).await.unwrap();
    ws.send(M::text(r#"{"type":"response.create","n":1}"#))
        .await
        .unwrap();
    assert!(ws
        .next()
        .await
        .unwrap()
        .unwrap()
        .to_text()
        .unwrap()
        .contains("echo"));

    // Address saved but switched off: effective egress unchanged → the session stays.
    let g0 = e.upstream.egress_gen();
    std::fs::write(
        &e.path,
        with_top("proxy_url = \"socks5://127.0.0.1:1\"\nproxy_enabled = false"),
    )
    .unwrap();
    assert_eq!(e.reload().await.status(), 200);
    assert_eq!(e.upstream.egress_gen(), g0);
    ws.send(M::text(r#"{"type":"response.create","n":2}"#))
        .await
        .unwrap();
    assert!(ws
        .next()
        .await
        .unwrap()
        .unwrap()
        .to_text()
        .unwrap()
        .contains("\"n\":2"));

    // Switch on (immediate write through the API): the idle session is closed normally.
    let (_, etag) = e.config().await;
    let r = e
        .req(reqwest::Method::PUT, "/admin/v1/config")
        .header("if-match", etag)
        .json(&json!({"changes": {"proxy_enabled": true}}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(e.upstream.egress_gen(), g0 + 1);
    assert_eq!(
        e.upstream.pools.options().proxy_url,
        "socks5h://127.0.0.1:1",
        "socks5 normalized to proxy-side DNS"
    );
    let m = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .unwrap();
    match m {
        Some(Ok(M::Close(Some(f)))) => assert_eq!(u16::from(f.code), 1000),
        other => panic!("expected normal close, got {other:?}"),
    }
    let (c, _) = e.config().await;
    assert_eq!(c["egress"]["direct"], false);

    // Dead proxy: neutral 502, proxy code, one attempt (no account switching).
    match tokio_tungstenite::connect_async(ws_req()).await {
        Err(tokio_tungstenite::tungstenite::Error::Http(r)) => {
            assert_eq!(r.status(), 502);
            let b = String::from_utf8_lossy(r.body().as_deref().unwrap_or_default()).to_string();
            assert!(
                !b.to_lowercase().contains("ciallopa") && !b.contains("proxy"),
                "{b}"
            );
        }
        other => panic!("expected 502, got {:?}", other.map(|_| ())),
    }

    // Test endpoint: saved (dead) proxy fails at connect; direct candidate succeeds.
    let t = |body: Value| {
        e.req(reqwest::Method::POST, "/admin/v1/proxy/test")
            .json(&body)
            .send()
    };
    let j: Value = t(json!({})).await.unwrap().json().await.unwrap();
    assert_eq!(j["ok"], false, "{j}");
    assert_eq!(j["stage"], "connect", "{j}");
    let j: Value = t(json!({"proxy_url": ""}))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(j["ok"], true, "{j}");
    assert_eq!(j["direct"], true);
    assert_eq!(j["ip"], "192.0.2.1");
    assert_eq!(j["loc"], "JP");
    assert_eq!(j["colo"], "NRT");
    assert!(j["target"].as_str().unwrap().ends_with("/cdn-cgi/trace"));
    let r = t(json!({"proxy_url": "ftp://x"})).await.unwrap();
    assert_eq!(r.status(), 422);
    // CSRF rules: JSON only.
    let r = e
        .req(reqwest::Method::POST, "/admin/v1/proxy/test")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    // `ipv6` changes the egress too.
    let g = e.upstream.egress_gen();
    let (_, etag) = e.config().await;
    let r = e
        .req(reqwest::Method::PUT, "/admin/v1/config")
        .header("if-match", etag)
        .json(&json!({"changes": {"ipv6": true}}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(e.upstream.egress_gen(), g + 1);
    assert!(e.upstream.pools.options().ipv6);
}

/// Shutdown drain: an idle session is closed normally at once and the drain completes.
#[tokio::test]
async fn shutdown_drain_closes_idle_ws_normally() {
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message as M};
    let e = env("").await;
    let mut req = format!("ws://{}/backend-api/codex/responses", e.proxy)
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("authorization", format!("Bearer {KEY}").parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    ws.send(M::text(r#"{"type":"response.create","n":1}"#))
        .await
        .unwrap();
    assert!(ws
        .next()
        .await
        .unwrap()
        .unwrap()
        .to_text()
        .unwrap()
        .contains("echo"));
    assert_eq!(e.upstream.drain.active(), 1);
    let d = e.upstream.drain.clone();
    let h = tokio::spawn(async move {
        d.shutdown(Duration::from_secs(5), Duration::from_secs(1))
            .await
    });
    match tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .unwrap()
    {
        Some(Ok(M::Close(Some(f)))) => assert_eq!(u16::from(f.code), 1000),
        other => panic!("expected normal close, got {other:?}"),
    }
    drop(ws);
    assert_eq!(h.await.unwrap(), 0, "no session needed a forced close");
    assert_eq!(e.upstream.drain.active(), 0);
}

#[tokio::test]
async fn rejected_reload_leaves_running_config_unchanged() {
    let e = env("").await;
    let (before, _) = e.config().await;
    let secret = "sk-cpa-SECRETVALUE1234567890abcd";
    for (text, hint) in [
        (
            base(&e.up, &e.auth, "[upstream_opts]\nmax_attempts = 0\n"),
            "max_attempts",
        ),
        (
            base(&e.up, &e.auth, "").replace(KEY, ciallopa_core::config::EXAMPLE_API_KEY),
            "example key",
        ),
        (
            format!("proxy_url = \"socks5h://user:{secret}@host:1080\n"),
            "line",
        ),
    ] {
        let (_, old_version) = e.config().await;
        std::fs::write(&e.path, text).unwrap();
        assert_eq!(e.reload().await.status(), 422);
        let (after, version) = e.config().await;
        assert_eq!(before["running"], after["running"]);
        assert_ne!(old_version, version);
        assert_eq!(after["last_reload"]["ok"], false);
        for field in [&after["file_error"], &after["last_reload"]["error"]] {
            let error = field.as_str().unwrap();
            assert!(error.contains(hint), "{error}");
            assert!(
                !error.contains(secret) && !error.contains("user:") && !error.contains("host:1080"),
                "{error}"
            );
            if hint == "line" {
                assert!(error.contains("column"), "{error}");
            }
        }
    }
}

#[tokio::test]
async fn write_api_switch_etag_comments_keys() {
    let e = env("").await;
    let (_, etag) = e.config().await;
    let put = |etag: &str| {
        e.req(reqwest::Method::PUT, "/admin/v1/config")
            .header("if-match", etag)
            .json(&json!({"changes": {"routing.strategy": "fill-first"}}))
    };
    // Role-based writes: no config switch and no per-key session fields.
    let (c, etag) = (e.config().await.0, etag);
    assert!(c.get("write_enabled").is_none() && c.get("current_key_label").is_none());
    assert_eq!(c["has_file"], true);
    assert!(!c.to_string().contains("0123456789abcdef"), "key leaked");
    // stale version → 412, missing → 428
    assert_eq!(put("\"stale\"").send().await.unwrap().status(), 412);
    let r = e
        .req(reqwest::Method::PUT, "/admin/v1/config")
        .json(&json!({"changes": {"routing.strategy": "fill-first"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 428);
    // CSRF: no JSON body
    let r = e
        .req(reqwest::Method::PUT, "/admin/v1/config")
        .header("if-match", &etag)
        .body("changes=1")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    // dry run
    let v: Value = e
        .req(reqwest::Method::POST, "/admin/v1/config/validate")
        .json(&json!({"changes": {"routing.strategy": "fill-first", "listen": "0.0.0.0:1"}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["ok"], false);
    assert_eq!(v["errors"][0]["key"], "listen");
    let v: Value = e
        .req(reqwest::Method::POST, "/admin/v1/config/validate")
        .json(&json!({"changes": {"routing.strategy": "fill-first", "usage.flush_ms": 80}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["ok"], true);
    assert_eq!(v["diff"].as_array().unwrap().len(), 2);
    let before = std::fs::read_to_string(&e.path).unwrap();
    assert!(!before.contains("fill-first"), "validate never writes");
    // apply
    let r = e
        .req(reqwest::Method::PUT, "/admin/v1/config")
        .header("if-match", &etag)
        .json(&json!({"changes": {"routing.strategy": "fill-first", "usage.flush_ms": 80}}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let j: Value = r.json().await.unwrap();
    assert_eq!(j["applied"][0]["key"], "routing.strategy");
    assert_eq!(j["pending_restart"][0]["key"], "usage.flush_ms");
    let text = std::fs::read_to_string(&e.path).unwrap();
    assert!(text.contains("# ciallopa test config") && text.contains("# how accounts are picked"));
    assert!(text.contains("# client keys"));
    assert!(text.contains("strategy = \"fill-first\""));
    assert_eq!(
        std::fs::read_to_string(e.path.with_file_name("config.toml.bak")).unwrap(),
        before
    );
    assert_eq!(
        e.settings.running().routing.strategy,
        config::Strategy::FillFirst
    );
    // the old version is now stale
    assert_eq!(put(&etag).send().await.unwrap().status(), 412);
    // non-editable switches stay file-only
    let (_, etag) = e.config().await;
    let r = e
        .req(reqwest::Method::PUT, "/admin/v1/config")
        .header("if-match", &etag)
        .json(&json!({"changes": {"ui.users_path": "/tmp/elsewhere.db"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 422);

    // keys: generated server-side, shown once, usable at once; delete
    let r = e
        .req(reqwest::Method::POST, "/admin/v1/config/keys")
        .header("if-match", &etag)
        .json(&json!({"label": "phone"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let j: Value = r.json().await.unwrap();
    let k = j["key"].as_str().unwrap().to_string();
    assert!(k.starts_with("sk-cpa-") && k.len() > 40);
    let (c, etag) = e.config().await;
    assert!(!c.to_string().contains(&k));
    let models = |k: String| {
        let r = e.http.get(e.url("/v1/models")).bearer_auth(k).send();
        async move { r.await.unwrap().status() }
    };
    // usable at once, for forwarding only
    assert_ne!(models(k.clone()).await, 401);
    let r = e
        .http
        .get(e.url("/admin/v1/config"))
        .bearer_auth(&k)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    let r = e
        .req(reqwest::Method::DELETE, "/admin/v1/config/keys/phone")
        .header("if-match", &etag)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(models(k).await, 401);
}

#[tokio::test]
async fn account_management_and_removal_cleanup() {
    let e = env("").await;
    let patch = json!({"weight": 5, "priority": 2});
    let r = e
        .req(reqwest::Method::PATCH, "/admin/v1/accounts/b")
        .json(&patch)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let l: Value = e
        .req(reqwest::Method::GET, "/admin/v1/accounts")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let b = l["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == "b")
        .unwrap()
        .clone();
    assert_eq!(
        (b["weight"].as_i64(), b["priority"].as_i64()),
        (Some(5), Some(2))
    );
    assert_eq!(b["status"], "normal");
    assert!(!l.to_string().contains("tok-"), "tokens never listed");
    let disk: Value =
        serde_json::from_slice(&std::fs::read(e.auth.join("b.json")).unwrap()).unwrap();
    assert_eq!(disk["weight"], 5);
    assert_eq!(disk["access_token"], "tok-b", "tokens untouched");

    // runtime state of a
    e.upstream.pools.get("a").unwrap();
    e.upstream.pools.get("b").unwrap();
    let cool_a = || {
        for _ in 0..3 {
            ciallopa_core::Router::report(
                &*e.router,
                &RouteRequest {
                    model: "m".into(),
                    ..Default::default()
                },
                &"a".to_string(),
                &Outcome::ServerError {
                    status: 503,
                    cooldown: Some(ciallopa_routing::TRANSIENT_COOLDOWN),
                },
            );
        }
    };
    cool_a();
    assert!(e
        .router
        .model_cooling_until(&"a".to_string(), "m")
        .is_some());
    // Manual clear still works for a model-only cooldown and requires CSRF.
    let l: serde_json::Value = e
        .req(reqwest::Method::GET, "/admin/v1/accounts")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ra = l["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["id"] == "a")
        .unwrap()
        .clone();
    assert_eq!(ra["status"], "normal", "{ra}");
    assert_eq!(ra["model_cooldowns"][0]["reason"], "transient", "{ra}");
    let r = e
        .req(reqwest::Method::POST, "/admin/v1/accounts/a/clear-cooldown")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let r: serde_json::Value = e
        .req(reqwest::Method::POST, "/admin/v1/accounts/a/clear-cooldown")
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r["cleared"], true);
    assert!(e
        .router
        .model_cooling_until(&"a".to_string(), "m")
        .is_none());
    cool_a();
    assert!(e
        .router
        .model_cooling_until(&"a".to_string(), "m")
        .is_some());
    let r = e
        .req(reqwest::Method::DELETE, "/admin/v1/accounts/a")
        .json(&json!({"confirm": "b"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400, "confirm must match");
    let r = e
        .req(reqwest::Method::DELETE, "/admin/v1/accounts/a")
        .json(&json!({"confirm": "a"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert!(!e.auth.join("a.json").exists());
    assert_eq!(e.upstream.pools.len(), 1, "pool of a dropped, b kept");
    assert!(e.router.cooling_until(&"a".to_string()).is_none());
    let l: Value = e
        .req(reqwest::Method::GET, "/admin/v1/accounts")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(l["accounts"].as_array().unwrap().len(), 1);
    // import an auth.json document
    let r = e
        .req(reqwest::Method::POST, "/admin/v1/accounts/import")
        .json(&json!({"auth_json": {"tokens": {"access_token": "tok-c", "account_id": "acc-c"}}}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let l: Value = e
        .req(reqwest::Method::GET, "/admin/v1/accounts")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(l["accounts"].as_array().unwrap().len(), 2);
    // dry run: says where a document would go, writes nothing
    let files = || {
        let mut v: Vec<(String, Vec<u8>)> = std::fs::read_dir(&e.auth)
            .unwrap()
            .map(|f| f.unwrap().path())
            .map(|p| (p.display().to_string(), std::fs::read(&p).unwrap()))
            .collect();
        v.sort();
        v
    };
    let before = files();
    let dry = |doc: Value| {
        e.req(reqwest::Method::POST, "/admin/v1/accounts/import")
            .json(&json!({"auth_json": doc, "dry_run": true}))
            .send()
    };
    let r: Value = dry(json!({"tokens": {"access_token": "tok-c2", "account_id": "acc-c"}}))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r["exists"], true, "{r}");
    assert!(e
        .auth
        .join(format!("{}.json", r["account"].as_str().unwrap()))
        .exists());
    let r: Value = dry(json!({"tokens": {"access_token": "tok-n", "account_id": "acc-new"}}))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r["exists"], false, "{r}");
    assert_eq!(files(), before, "a dry run writes nothing");
    let r = dry(json!({"type": "claude", "access_token": "x"}))
        .await
        .unwrap();
    assert_eq!(r.status(), 400, "same validation as a real import");
    // refreshing spends the refresh token: the body must name the account
    for body in [None, Some(json!({})), Some(json!({"confirm": "a"}))] {
        let mut q = e.req(reqwest::Method::POST, "/admin/v1/accounts/b/refresh");
        if let Some(b) = body {
            q = q.json(&b);
        }
        let r = q.send().await.unwrap();
        assert!(matches!(r.status().as_u16(), 400 | 415), "{}", r.status());
    }
    assert_eq!(
        files(),
        before,
        "refresh refused before touching the account"
    );
    // upload of several files: new / already present / other provider / broken
    let r: Value = e
        .req(reqwest::Method::POST, "/admin/v1/accounts/import-files")
        .json(&json!({"files": [
            {"name": "codex-d.json", "content": json!({"type": "codex", "access_token": "SECRET-d", "account_id": "acc-d", "email": "d@x"}).to_string()},
            {"name": "again.json", "content": json!({"tokens": {"access_token": "SECRET-c2", "account_id": "acc-c"}}).to_string()},
            {"name": "claude.json", "content": json!({"type": "claude", "access_token": "SECRET-e"}).to_string()},
            {"name": "bad.json", "content": "{\"access_token\": \"SECRET-f"},
        ]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!r.to_string().contains("SECRET"), "no token echoed: {r}");
    assert_eq!(
        (
            r["added"].as_u64(),
            r["exists"].as_u64(),
            r["skipped"].as_u64()
        ),
        (Some(1), Some(1), Some(2))
    );
    let st: Vec<&str> = r["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["status"].as_str().unwrap())
        .collect();
    assert_eq!(st, ["added", "exists", "skipped", "skipped"]);
    assert_eq!(r["results"][2]["reason"], "unsupported_type");
    assert_eq!(r["results"][3]["reason"], "invalid_json");
    let l: Value = e
        .req(reqwest::Method::GET, "/admin/v1/accounts")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        l["accounts"].as_array().unwrap().len(),
        3,
        "usable without a restart"
    );
    // a file dropped into the directory that cannot load is reported by a rescan
    std::fs::write(e.auth.join("broken.json"), "{").unwrap();
    let r: Value = e
        .req(reqwest::Method::POST, "/admin/v1/accounts/reload")
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r["accounts"], 3);
    assert_eq!(r["auth_files"]["skipped"][0]["file"], "broken.json");
    assert_eq!(r["auth_files"]["skipped"][0]["reason"], "invalid_json");
}

#[tokio::test]
async fn file_watch_applies_and_external_auth_removal_cleans_up() {
    let e = env("").await;
    let _w = ciallopa::settings::spawn_watcher(e.settings.clone());
    e.write("[upstream_opts]\nmax_attempts = 2\n");
    e.upstream.pools.get("a").unwrap();
    std::fs::remove_file(e.auth.join("a.json")).unwrap();
    wait_until(|| async {
        e.settings.running().upstream_opts.max_attempts == 2 && e.upstream.pools.is_empty()
    })
    .await;
}

#[tokio::test]
async fn account_id_path_traversal_rejected_before_lock() {
    // Security #2: no lock file may appear outside auth_dir.
    let e = env("\n[ui]\n").await;
    let r = e
        .req(reqwest::Method::PATCH, "/admin/v1/accounts/%2F..%2Fpwn")
        .json(&json!({"weight": 2}))
        .send()
        .await
        .unwrap();
    assert!(r.status() == 400 || r.status() == 404, "{}", r.status());
    let parent = e.auth.parent().unwrap();
    let leaked: Vec<_> = std::fs::read_dir(parent)
        .unwrap()
        .flatten()
        .filter(|d| d.file_name().to_string_lossy().contains("pwn"))
        .collect();
    assert!(leaked.is_empty(), "{leaked:?}");
}

// Regression (rescan): a half-written or unreadable auth file used to count as a removed
// account: the watcher and the rescan API dropped its cooldowns, bindings and pool.
#[tokio::test]
async fn rescan_and_watcher_keep_accounts_whose_file_exists_but_cannot_load() {
    use std::os::unix::fs::PermissionsExt;
    let e = env("").await;
    let _w = ciallopa::settings::spawn_watcher(e.settings.clone());
    let a = "a".to_string();
    e.upstream.pools.get("a").unwrap();
    ciallopa_core::Router::report(
        &*e.router,
        &RouteRequest {
            model: "m".into(),
            ..Default::default()
        },
        &a,
        &Outcome::AuthFailed,
    );
    let until = e.router.cooling_until(&a).unwrap();
    let fa = e.auth.join("a.json");
    let full = std::fs::read_to_string(&fa).unwrap();
    let rescan = || async {
        e.req(reqwest::Method::POST, "/admin/v1/accounts/reload")
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    };
    let watched_reason = |reason: &'static str| {
        let e = &e;
        async move {
            let r: Value = e
                .req(reqwest::Method::GET, "/admin/v1/accounts")
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            r["auth_files"]["skipped"][0]["reason"] == reason
        }
    };
    let check = |r: &Value, reason: &str| {
        assert_eq!(r["removed"], json!([]), "{r}");
        assert_eq!(r["accounts"], 2, "{r}");
        let sk = &r["auth_files"]["skipped"][0];
        assert_eq!(sk["file"], "a.json", "{r}");
        assert_eq!(sk["reason"], reason, "{r}");
        assert_eq!(sk["kept"], true, "{r}");
        assert!(!r.to_string().contains("tok-"), "{r}");
        assert_eq!(e.router.cooling_until(&a), Some(until));
        assert!(!e.upstream.pools.is_empty(), "pool of a kept");
    };
    // Half-written in place (non-atomic writer): the watcher fires on the partial write.
    std::fs::write(&fa, &full[..full.len() / 2]).unwrap();
    wait_until(|| watched_reason("invalid_json")).await;
    check(&rescan().await, "invalid_json");
    // Unreadable.
    std::fs::write(&fa, &full).unwrap();
    std::fs::set_permissions(&fa, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(&fa).is_err() {
        wait_until(|| watched_reason("permission_denied")).await;
        check(&rescan().await, "permission_denied");
    }
    std::fs::set_permissions(&fa, std::fs::Permissions::from_mode(0o600)).unwrap();
    // Actually gone: removed and cleaned up.
    std::fs::remove_file(&fa).unwrap();
    let r = rescan().await;
    assert_eq!(r["removed"], json!(["a"]), "{r}");
    assert_eq!(r["auth_files"]["skipped"], json!([]), "{r}");
    assert!(e.router.cooling_until(&a).is_none());
    assert!(e.upstream.pools.is_empty(), "pool of a dropped");
}

#[tokio::test]
async fn max_body_mb_is_hot_for_forwarding_and_management_routes() {
    let e = env("\n[ui]\n").await;
    let big = json!({"changes": {"routing.strategy": "x".repeat(1536 * 1024)}});
    // 64 MiB default: a 1.5 MiB management body is read (and rejected on its merits).
    let r = e
        .req(reqwest::Method::POST, "/admin/v1/config/validate")
        .json(&big)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let (_, etag) = e.config().await;
    let r = e
        .req(reqwest::Method::PUT, "/admin/v1/config")
        .header("if-match", &etag)
        .json(&json!({"changes": {"max_body_mb": 1}}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let j: Value = r.json().await.unwrap();
    assert_eq!(j["applied"][0]["key"], "max_body_mb");
    assert!(j["pending_restart"].as_array().unwrap().is_empty(), "{j}");
    assert_eq!(e.settings.running().max_body_mb, 1);
    // The next requests use the new limit: management API and forwarding alike.
    let r = e
        .req(reqwest::Method::POST, "/admin/v1/config/validate")
        .json(&big)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 413);
    let r = e
        .req(reqwest::Method::POST, "/v1/responses")
        .header("content-type", "application/json")
        .body(format!(r#"{{"input":"{}"}}"#, "x".repeat(1536 * 1024)))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 413);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["error"]["message"], "Request body is too large.");
}

/// Refresh ranges: a v0.2.1 config (one value) loads as a fixed interval; a range is written
/// through the API and applied hot; min > max is refused with a clear message.
#[tokio::test]
async fn refresh_range_old_value_and_write() {
    let e = env("\n[ui]\nquota_refresh_mins = 15\nreset_credits_refresh_mins = 30\n").await;
    let (c, etag) = e.config().await;
    assert_eq!(c["running"]["ui.quota_refresh_mins"], 15, "{c}");
    assert_eq!(c["running"]["ui.quota_refresh_max_mins"], 0, "{c}");
    assert_eq!(c["running"]["ui.reset_credits_refresh_max_mins"], 0, "{c}");
    let v: Value = e
        .req(reqwest::Method::POST, "/admin/v1/config/validate")
        .json(&json!({"changes": {"ui.quota_refresh_mins": 10, "ui.quota_refresh_max_mins": 5}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["ok"], false, "{v}");
    assert!(
        v.to_string().contains(
            "ui.quota_refresh_max_mins (5) must not be less than ui.quota_refresh_mins (10)"
        ),
        "{v}"
    );
    let r = e
        .req(reqwest::Method::PUT, "/admin/v1/config")
        .header("if-match", &etag)
        .json(&json!({"changes": {"ui.quota_refresh_mins": 5, "ui.quota_refresh_max_mins": 10}}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "{}", r.text().await.unwrap_or_default());
    let (c, _) = e.config().await;
    assert_eq!(c["running"]["ui.quota_refresh_mins"], 5, "{c}");
    assert_eq!(c["running"]["ui.quota_refresh_max_mins"], 10, "{c}");
    let text = std::fs::read_to_string(&e.path).unwrap();
    assert!(text.contains("quota_refresh_max_mins = 10"), "{text}");
    assert!(text.contains("reset_credits_refresh_mins = 30"), "{text}");
}

#[tokio::test]
async fn disabled_usage_still_authenticates_and_config_has_no_key_identity() {
    let e = env("").await;
    let url = e.url("/usage/v1/summary");
    for key in ["invalid", KEY] {
        let r = e.http.get(&url).bearer_auth(key).send().await.unwrap();
        assert_eq!(r.status(), 401, "{key}");
    }
    let valid = e
        .req(reqwest::Method::GET, "/usage/v1/summary")
        .send()
        .await
        .unwrap();
    assert_eq!(valid.status(), 404);
    assert_eq!(
        valid.json::<Value>().await.unwrap()["error"]["message"],
        "usage log disabled"
    );
    let c = e.config().await.0;
    assert!(c.get("current_key_label").is_none() && c.get("write_enabled").is_none());
    assert_eq!(c["has_file"], true);
}
#[tokio::test]
async fn key_limits_hot_reload_with_masking_etag_and_plain_key_conversion() {
    use reqwest::Method;
    let e = env("\n[ui]\n").await;
    let plain = "sk-plain-0123456789abcdef";
    let label = ciallopa_core::config::default_key_label(plain);
    let raw = std::fs::read_to_string(&e.path).unwrap().replace(
        "}]   # client keys",
        &format!("}}, \"{plain}\"]   # client keys"),
    );
    std::fs::write(&e.path, raw).unwrap();
    assert_eq!(e.reload().await.status(), 200);
    let (_, etag) = e.config().await;
    let keys = "/admin/v1/config/keys";
    for dot in [".", ".."] {
        let r = e
            .req(Method::POST, keys)
            .header("If-Match", &etag)
            .json(&json!({"label": dot}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400, "{dot}");
    }
    let put = |tag: &str, body: Value| {
        e.req(Method::PUT, &format!("{keys}/{label}"))
            .header("If-Match", tag)
            .json(&body)
            .send()
    };
    for bad in [
        json!({}),
        json!({"quota_share_percent": 0}),
        json!({"quota_share_percent": 101}),
        json!({"quota_share_percent": 50.0}),
        json!({"quota_share_percent": "50"}),
        json!({"quota_share_percent": null, "admin": true}),
        json!({"quota_share_percent": 50}),
        json!({"allowed_accounts": null}),
    ] {
        assert_eq!(
            put(&etag, bad.clone()).await.unwrap().status(),
            400,
            "{bad}"
        );
    }
    for bad in [json!(0), json!(101), json!(50.5), json!("50")] {
        let r = e
            .req(Method::POST, keys)
            .header("If-Match", &etag)
            .json(&json!({"label": "new", "quota_share_percent": bad}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400);
    }
    let created = e
        .req(Method::POST, keys)
        .header("If-Match", &etag)
        .json(&json!({"label": "new", "quota_share_percent": 1}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 200);
    let current = created.headers()["etag"].to_str().unwrap().to_string();
    let created: Value = created.json().await.unwrap();
    assert_eq!(created["label"], "new");
    assert_eq!(created["quota_share_percent"], 1);
    assert_eq!(
        put(
            &etag,
            json!({"quota_share_percent": 50, "allowed_accounts": null})
        )
        .await
        .unwrap()
        .status(),
        412
    );

    let edited = put(
        &current,
        json!({"quota_share_percent": 50, "allowed_accounts": null}),
    )
    .await
    .unwrap();
    assert_eq!(edited.status(), 200);
    let tag = edited.headers()["etag"].to_str().unwrap().to_string();
    let edited: Value = edited.json().await.unwrap();
    assert_eq!(edited["applied"][0]["key"], "api_keys");
    let raw = std::fs::read_to_string(&e.path).unwrap();
    assert!(raw.contains("# client keys"));
    let stored = Config::parse(&raw)
        .unwrap()
        .keys()
        .into_iter()
        .find(|k| k.label == label)
        .unwrap();
    assert_eq!(stored.key, plain);
    assert_eq!(stored.quota_share_percent, Some(50));
    let (cfg, _) = e.config().await;
    assert!(!cfg.to_string().contains(plain));
    assert!(!cfg.to_string().contains(created["key"].as_str().unwrap()));
    for view in ["running", "values"] {
        let values = cfg[view]["api_keys"].as_array().unwrap();
        let k = values.iter().find(|k| k["label"] == label).unwrap();
        assert_eq!(k["quota_share_percent"], 50);
        assert!(k.get("admin").is_none());
        assert!(k["allowed_accounts_count"].is_null());
        assert!(k["hint"].is_string());
    }
    assert_eq!(
        put(
            &tag,
            json!({"quota_share_percent": null, "allowed_accounts": null})
        )
        .await
        .unwrap()
        .status(),
        200
    );
    let (cfg, _) = e.config().await;
    let keys = cfg["running"]["api_keys"].as_array().unwrap();
    assert!(keys
        .iter()
        .any(|k| k["label"] == label && k["quota_share_percent"].is_null()));
    assert!(!std::fs::read_to_string(&e.path)
        .unwrap()
        .contains("quota_share_percent = 50"));
}

#[tokio::test]
async fn accounts_keep_model_only_cooldowns_healthy() {
    use reqwest::Method;
    let e = env("").await;
    let id = "a".to_string();
    e.router.observe_plan(&id, "free");
    for model in ["gpt-6.3-astra", "gpt-6.2-sol"] {
        e.router.report(
            &RouteRequest {
                model: model.into(),
                ..Default::default()
            },
            &id,
            &Outcome::ModelUnsupported { retry_after: None },
        );
    }
    e.router.report(
        &RouteRequest {
            model: "gpt-6.4".into(),
            ..Default::default()
        },
        &id,
        &Outcome::Overloaded {
            streak: 1,
            base: Duration::from_secs(120),
            max: Duration::from_secs(600),
            cool: true,
            retry_after: None,
        },
    );
    e.router.report(
        &RouteRequest {
            images: true,
            ..Default::default()
        },
        &id,
        &Outcome::ImageRateLimited {
            retry_after: Some(Duration::from_secs(90)),
        },
    );
    let get = || async {
        let reply: Value = e
            .req(Method::GET, "/admin/v1/accounts")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        reply["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["id"] == "a")
            .unwrap()
            .clone()
    };
    let a = get().await;
    assert_eq!(a["plan"], "free");
    assert_eq!(a["status"], "normal");
    assert!(a["cooling_until_ms"].is_null());
    assert!(a["cooling_reason"].is_null());
    let models = a["model_cooldowns"].as_array().unwrap();
    assert_eq!(models.len(), 3);
    assert_eq!(models[2]["model"], "gpt-6.4");
    assert_eq!(models[2]["reason"], "overloaded");
    assert_eq!(models[0]["model"], "gpt-6.2-sol");
    assert_eq!(models[1]["model"], "gpt-6.3-astra");
    assert_eq!(models[1]["reason"], "model_unsupported");
    let until = models[1]["until_ms"].as_i64().unwrap();
    assert!(until > ciallopa_usage::now_ms() + 43_000_000);
    // An image cooldown is reported on its own and leaves the account normal.
    let image = a["image_cooling_until_ms"].as_i64().unwrap();
    assert!(image > ciallopa_usage::now_ms() + 80_000, "{a}");

    let clear: Value = e
        .req(Method::POST, "/admin/v1/accounts/a/clear-cooldown")
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(clear["cleared"], true);
    let a = get().await;
    assert_eq!(a["model_cooldowns"], json!([]));
    assert!(a["image_cooling_until_ms"].is_null(), "{a}");
}

#[tokio::test]
async fn credits_toml_reloads_and_rejects_invalid() {
    struct ResetOverride;
    impl Drop for ResetOverride {
        fn drop(&mut self) {
            ciallopa_usage::credits::set_override(Default::default());
        }
    }
    let _reset = ResetOverride;

    let tmp = tempfile::tempdir().unwrap();
    let prices = tmp.path().join("prices.toml");
    let credits = ciallopa_usage::credits::override_path(&prices);
    let e = env(&format!("prices = \"{}\"\n", prices.display())).await;
    let u = ciallopa_usage::prices::Usage {
        input: 1_000_000,
        cached: 0,
        cache_write: 0,
        output: 0,
    };
    assert_eq!(
        ciallopa_usage::credits::credits(Some("gpt-6.9-custom"), ciallopa_usage::Tier::Standard, u),
        None
    );

    // 1. Write valid credits.toml and reload -> live override active.
    std::fs::write(
        &credits,
        "[models.\"gpt-6.9-custom\"]\ninput = 320\ncached = 16\noutput = 1600\nspeed = \"standard_fast\"\n",
    )
    .unwrap();
    let r = e.reload().await;
    assert_eq!(r.status(), 200);
    assert_eq!(
        ciallopa_usage::credits::credits(
            Some("gpt-6.9-custom"),
            ciallopa_usage::Tier::PriorityFast,
            u
        ),
        Some(640.0)
    );

    // 2. Write invalid credits.toml -> reload rejected, previous override kept.
    std::fs::write(
        &credits,
        "[models.\"gpt-6.9-custom\"]\ninput = -5\ncached = 0\noutput = 0\n",
    )
    .unwrap();
    let r = e.reload().await;
    assert_eq!(r.status(), 422);
    assert_eq!(
        ciallopa_usage::credits::credits(Some("gpt-6.9-custom"), ciallopa_usage::Tier::Standard, u),
        Some(320.0)
    );

    // 3. Remove credits.toml and reload -> reverts to built-in table.
    std::fs::remove_file(&credits).unwrap();
    let r = e.reload().await;
    assert_eq!(r.status(), 200);
    assert_eq!(
        ciallopa_usage::credits::credits(Some("gpt-6.9-custom"), ciallopa_usage::Tier::Standard, u),
        None
    );
}

#[tokio::test]
async fn local_prices_reload_and_reject_invalid_replacement() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("prices.toml");
    let e = setup(&format!("prices = '{}'\n", path.display()), true).await;
    let _watcher = ciallopa::settings::spawn_watcher(e.settings.clone()).unwrap();
    let status = || async {
        e.req(reqwest::Method::GET, "/admin/v1/prices")
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    };
    assert_eq!(status().await["models"], 0);
    std::fs::write(
        &path,
        "[[model]]\nmodel='demo'\nin=2.0\nout=4.0\ncustom=true\n",
    )
    .unwrap();
    wait_until(|| async { status().await["models"] == 1 }).await;
    std::fs::write(&path, "[[model]]\nmodel='demo'\nin=-2.0\nout=4.0\n").unwrap();
    assert_eq!(e.reload().await.status(), 422);
    assert_eq!(status().await["custom"][0]["in"], 2.0);
}

#[tokio::test]
async fn unpriced_models_skip_builtin_image_prices() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("prices.toml");
    let e = setup(&format!("prices = '{}'\n", path.display()), true).await;
    let _watcher = ciallopa::settings::spawn_watcher(e.settings.clone()).unwrap();
    let rec =
        ciallopa_usage::Recorder::open_as(&Config::load(&e.path).unwrap().usage, "other").unwrap();
    for model in [
        "gpt-image-2",
        "gpt-image-2-2026-04-21",
        "gpt-image-1",
        "demo",
        "luna",
    ] {
        let mut r =
            ciallopa_usage::Record::new(rec.ids.next(), ciallopa_usage::Transport::Http, "images");
        r.status = 200;
        r.model = Some(model.into());
        r.input_tokens = Some(10);
        r.output_tokens = Some(10);
        assert!(rec.record(r));
    }
    rec.flush_blocking().unwrap();
    let status = || async {
        e.req(reqwest::Method::GET, "/admin/v1/prices")
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    };
    // An empty table prices nothing, built-in image models included.
    let empty = status().await;
    assert_eq!(
        empty["unpriced"],
        json!([
            "demo",
            "gpt-image-1",
            "gpt-image-2",
            "gpt-image-2-2026-04-21",
            "luna"
        ])
    );
    assert_eq!(empty["builtin_image"]["active"], false);
    std::fs::write(&path, "[[model]]\nmodel='demo'\nin=2.0\nout=4.0\n").unwrap();
    wait_until(|| async { status().await["models"] == 1 }).await;
    let j = status().await;
    assert_eq!(j["unpriced"], json!(["gpt-image-1", "luna"]));
    assert_eq!(j["builtin_image"]["active"], true);
    assert_eq!(j["builtin_image"]["models"][0], "gpt-image-2");
    assert_eq!(
        j["builtin_image"]["image"],
        json!({"in": 8.0, "cache": 2.0, "out": 30.0})
    );
    assert_eq!(
        j["builtin_image"]["text"],
        json!({"in": 5.0, "cache": 1.25})
    );
}

#[tokio::test]
async fn user_session_cookie_is_scoped_and_revocable() {
    async fn send(req: reqwest::RequestBuilder) -> reqwest::Response {
        req.send().await.unwrap()
    }
    let e = setup("", true).await;
    let session = e.url("/admin/v1/session");
    let probe = send(e.http.get(&session)).await;
    assert_eq!(probe.status(), 200);
    assert_eq!(probe.headers()["cache-control"], "no-store");
    let anonymous = probe.json::<Value>().await.unwrap();
    assert_eq!(anonymous["state"], "login");
    assert!(anonymous["user"].is_null());

    let login = |pw: &str| {
        e.http
            .post(format!("{session}/login"))
            .json(&json!({"username": "root", "password": pw}))
    };
    let cross = "https://other.example";
    let pw = super::support::ROOT_PW;
    assert_eq!(send(login(pw).header("origin", cross)).await.status(), 403);
    assert_eq!(send(login(&"a".repeat(8192))).await.status(), 413);
    let r = send(login(pw)).await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["cache-control"], "no-store");
    let set_cookie = r.headers()["set-cookie"].to_str().unwrap();
    let cookie = set_cookie.split_once(';').unwrap().0;
    assert!(cookie.starts_with("ciallopa_session="));
    let get = |path| e.http.get(e.url(path)).header("cookie", cookie);
    let info = send(get("/admin/v1/session"))
        .await
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(info["state"], "ready");
    assert_eq!(info["user"], json!({"username": "root", "role": "root"}));
    assert_eq!(info["idle_ttl_secs"], 43200);
    assert_eq!(info["max_ttl_secs"], 604800);
    assert_eq!(
        info["expires_at_ms"].as_u64().unwrap() - info["idle_expires_at_ms"].as_u64().unwrap(),
        561600000
    );

    // Any key may be deleted from a session: sessions are not tied to a key.
    let config = send(get("/admin/v1/config"))
        .await
        .json::<Value>()
        .await
        .unwrap();
    assert!(config.get("current_key_label").is_none());
    let delete = || {
        e.http
            .delete(e.url("/admin/v1/config/keys/admin"))
            .header("cookie", cookie)
            .header("if-match", config["version"].as_str().unwrap())
            .json(&json!({}))
    };
    assert_eq!(send(delete().header("origin", cross)).await.status(), 403);
    let deleted = send(delete()).await;
    assert_eq!(deleted.status(), 200);
    let version = deleted.json::<Value>().await.unwrap()["version"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(send(get("/admin/v1/config")).await.status(), 200);

    let edit = e
        .http
        .put(e.url("/admin/v1/config"))
        .header("cookie", cookie)
        .header("if-match", version)
        .json(&json!({"changes": {"ui.session_idle_ttl":"15m", "ui.session_max_ttl":"1h"}}));
    assert_eq!(send(edit).await.status(), 200);
    let changed = send(get("/admin/v1/session"))
        .await
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(changed["idle_ttl_secs"], 900);
    assert_eq!(changed["max_ttl_secs"], 3600);

    let post = |path| {
        e.http
            .post(e.url(path))
            .header("cookie", cookie)
            .json(&json!({}))
    };
    let logout = || post("/admin/v1/session/logout");
    assert_eq!(
        send(logout().header("sec-fetch-site", "cross-site"))
            .await
            .status(),
        403
    );
    let refresh = post("/usage/v1/reset-credits/refresh").header("origin", cross);
    assert_eq!(send(refresh).await.status(), 403);

    let protected = ["/admin/v1/meta", "/usage/v1/summary"];
    for path in protected {
        assert_eq!(send(get(path)).await.status(), 200, "{path}");
        // A junk API key next to the cookie is ignored.
        assert_eq!(send(get(path).bearer_auth("wrong")).await.status(), 200);
    }
    for path in [
        "/v1/models",
        "/backend-api/codex/models",
        "/api/codex/usage",
    ] {
        assert_eq!(send(get(path)).await.status(), 401, "{path}");
    }

    let r = send(logout()).await;
    assert_eq!(r.status(), 200);
    assert!(r.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .contains("Max-Age=0"));
    assert_eq!(r.json::<Value>().await.unwrap(), json!({"ok":true}));
    for path in protected {
        assert_eq!(send(get(path)).await.status(), 401);
        // No API-key fallback after logout.
        assert_eq!(send(get(path).bearer_auth(KEY)).await.status(), 401);
    }
    let after = send(get("/admin/v1/session"))
        .await
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(after["state"], "login");
    assert!(after["user"].is_null());
}
#[tokio::test]
async fn disabled_ui_does_not_expose_session_or_management_endpoints() {
    let e = env("[ui]\nenabled = false").await;
    for (method, path) in [
        (reqwest::Method::GET, "/admin/v1/session"),
        (reqwest::Method::POST, "/admin/v1/session/setup"),
        (reqwest::Method::POST, "/admin/v1/session/login"),
        (reqwest::Method::POST, "/admin/v1/session/logout"),
        (reqwest::Method::GET, "/admin/v1/config"),
        (reqwest::Method::GET, "/usage/v1/summary"),
    ] {
        assert_eq!(
            e.req(method, path)
                .json(&json!({}))
                .send()
                .await
                .unwrap()
                .status(),
            404,
            "{path}"
        );
    }
    assert!(!e.settings.users.path().exists());
}

/// `/admin/v1/keys/status` carries the config version of the exact snapshot its rows come
/// from; the page sends it as `If-Match`, so an edit based on stale rows is refused (412)
/// instead of silently overwriting a newer allowlist.
#[tokio::test]
async fn keys_status_version_pairs_with_its_rows_and_rejects_stale_edits() {
    use reqwest::Method;
    let e = env("\n[ui]\n").await;
    let status = || async {
        let r = e
            .req(Method::GET, "/admin/v1/keys/status")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        r.json::<Value>().await.unwrap()
    };
    let before = status().await;
    let (cfg, etag) = e.config().await;
    let v0 = before["config_version"].as_str().unwrap().to_string();
    assert_eq!(v0, cfg["version"].as_str().unwrap());
    assert_eq!(etag, format!("\"{v0}\""));

    let created = e
        .req(Method::POST, "/admin/v1/config/keys")
        .header("If-Match", format!("\"{v0}\""))
        .json(&json!({"label": "s", "allowed_accounts": ["a"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 200);
    let after = status().await;
    let v1 = after["config_version"].as_str().unwrap().to_string();
    assert_ne!(v1, v0);
    assert_eq!(v1, e.config().await.0["version"].as_str().unwrap());

    // Rows read before the key existed cannot edit or delete it.
    let put = |v: &str| {
        e.req(Method::PUT, "/admin/v1/config/keys/s")
            .header("If-Match", format!("\"{v}\""))
            .json(&json!({"quota_share_percent": null, "allowed_accounts": null}))
            .send()
    };
    assert_eq!(put(&v0).await.unwrap().status(), 412);
    let deleted = e
        .req(Method::DELETE, "/admin/v1/config/keys/s")
        .header("If-Match", format!("\"{v0}\""))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), 412);
    let kept = Config::load(&e.path).unwrap().keys();
    let s = kept.iter().find(|k| k.label == "s").unwrap();
    assert_eq!(s.allowed_accounts.as_deref(), Some(&["a".to_string()][..]));
    assert_eq!(put(&v1).await.unwrap().status(), 200);
}
