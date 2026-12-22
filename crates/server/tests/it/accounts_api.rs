use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::{http::StatusCode, response::IntoResponse, routing::post, Json, Router};
use base64::Engine;
use serde_json::{json, Value};
use tokio::sync::Notify;

use super::support::{http_client, serve, start_server};

#[tokio::test]
async fn mixed_external_credits_stop_at_the_same_share_in_routing_and_status() {
    use super::support::{proxy_state, FixedStore};
    use ciallopa_core::{
        AccountStore, Config, ExternalCreditsUpdate, RouteError, RouteRequest, Router as _,
    };
    use ciallopa_routing::CpaRouter;
    use ciallopa_usage::{now_ms, QuotaObs};

    const ADMIN: &str = "sk-share-admin-0123456789";
    let cfg = Config::parse(&format!(
        "api_keys = [{{label='illya', key='{ADMIN}', admin=true, quota_share_percent=30}}]"
    ))
    .unwrap();
    let accounts = Arc::new(FixedStore::new(&["a"]));
    let router = Arc::new(CpaRouter::new(cfg.routing.clone()));
    let state = proxy_state(cfg, accounts.clone(), router.clone(), None);
    let addr = serve(ciallopa::build_app(state)).await;
    let id = "a".to_owned();
    let start = now_ms();
    let at = std::time::UNIX_EPOCH + Duration::from_millis(start as u64);
    let reset = start / 1000 + 3600;
    let quota = |pct| {
        QuotaObs {
            p_pct: Some(pct),
            p_window_min: Some(10080),
            p_reset: Some(reset),
            ..Default::default()
        }
        .routing_snapshot()
    };
    router.observe_quota(&id, &quota(0.), at);
    router.record_key_usage(&id, "rin", 670., at);
    router.observe_quota(&id, &quota(50.), at);
    let req = RouteRequest {
        client_key_label: Some("illya".into()),
        quota_share_percent: Some(30),
        ..Default::default()
    };
    // The first case lands exactly at 30. Also exercise a rounding error
    // after division and a real 0.001-point gap that must still route.
    for (credits, spent) in [(3000., true), (3000_f64.next_down(), true), (2999.9, false)] {
        let update = ExternalCreditsUpdate {
            baseline_started_ms: start,
            resets_at_ms: reset * 1000,
            other: 4330. - credits,
            by_key: [("illya".into(), credits)].into(),
        };
        let snapshot = router
            .set_external_credits(&id, update, None, start)
            .unwrap();
        let result = router.select(&req, &accounts.accounts());
        let status: Value = http_client()
            .get(format!("http://{addr}/admin/v1/keys/status"))
            .bearer_auth(ADMIN)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let key = &status["keys"][0];
        let row = &key["accounts"][0];
        assert_eq!(row["spent"], spent, "{row}, selection {result:?}");
        assert_eq!(row["available"], !spent);
        assert_eq!(key["share_anchors"]["unlock"].as_u64(), spent.then_some(31));
        if spent {
            assert_eq!(result, Err(RouteError::KeyQuotaShareExhausted));
            assert_eq!(row["headroom_pct"], 0.);
        } else {
            assert_eq!(result.unwrap().account, id);
        }
        if credits == 3000. {
            assert_eq!(snapshot.keys[0].used_pct, 30.);
        }
    }
}

#[tokio::test]
async fn external_credits_retry_after_failed_checkpoint_persists_the_unchanged_overlay() {
    use super::support::{proxy_state, FixedStore};
    use ciallopa_core::{Config, Router as _};
    use ciallopa_routing::CpaRouter;
    use ciallopa_usage::{now_ms, QuotaObs, Recorder};

    const ADMIN: &str = "sk-external-admin-0123456789";
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::parse(&format!(
        "api_keys = [{{label='admin', key='{ADMIN}', admin=true}}]\n[ui]\nallow_config_write=true"
    ))
    .unwrap();
    cfg.usage.path = dir.path().join("usage.db");
    let recorder = Recorder::open(&cfg.usage).unwrap();
    let router = Arc::new(CpaRouter::new(cfg.routing.clone()));
    let state = proxy_state(
        cfg,
        Arc::new(FixedStore::new(&["a"])),
        router.clone(),
        Some(recorder.clone()),
    );
    let addr = serve(ciallopa::build_app(state)).await;
    let start = now_ms() - 1000;
    let reset = start / 1000 + 3600;
    let obs = QuotaObs {
        p_pct: Some(10.),
        p_reset: Some(reset),
        p_window_min: Some(300),
        s_pct: Some(20.),
        s_reset: Some(reset),
        s_window_min: Some(10080),
        ..Default::default()
    };
    let id = "a".to_owned();
    router.observe_quota(
        &id,
        &obs.routing_snapshot(),
        std::time::UNIX_EPOCH + Duration::from_millis(start as u64),
    );
    assert!(recorder.observe_quota_with_id(recorder.ids.next_at(start), &id, "manual", obs));
    recorder.flush().await.unwrap();
    let saved = || -> Value {
        serde_json::from_str(&recorder.kv_get("cycle_share_state_v2").unwrap().unwrap()).unwrap()
    };
    let before = saved();
    let c = rusqlite::Connection::open(recorder.path()).unwrap();
    c.execute_batch(
        "CREATE TRIGGER reject_share BEFORE INSERT ON kv WHEN NEW.k='cycle_share_state_v2'
         BEGIN SELECT RAISE(ABORT,'checkpoint rejected'); END;",
    )
    .unwrap();
    let put = |account: &str| {
        http_client()
            .put(format!(
                "http://{addr}/admin/v1/accounts/{account}/external-credits"
            ))
            .bearer_auth(ADMIN)
            .json(
                &json!({"baseline_started_ms":start, "resets_at_ms":reset*1000,
            "other": 200., "by_key": {"admin": 100.}}),
            )
    };
    assert_eq!(put(".invalid").send().await.unwrap().status(), 400);
    assert_eq!(put("a").send().await.unwrap().status(), 503);
    assert_eq!(saved(), before);
    let live = router.cycle_share_snapshot(&id).unwrap().external.unwrap();
    assert_eq!(live.total(), 300.);
    let generation = router.cycle_share_generation();
    let q = recorder.quota().await.unwrap();
    assert_eq!(q[0].primary.estimate.external_credits, None);
    assert_eq!(q[0].secondary.estimate.external_credits, Some(300.));
    assert_eq!(put("a").send().await.unwrap().status(), 503);
    c.execute_batch("DROP TRIGGER reject_share").unwrap();
    assert_eq!(put("a").send().await.unwrap().status(), 200);
    assert_eq!(router.cycle_share_generation(), generation);
    assert_eq!(saved()["a"]["external"], json!(live));

    // Close this window while the overlay is active. Neither the raw
    // estimate nor the new window should inherit its 300-credit floor.
    let next = QuotaObs {
        s_pct: Some(0.),
        s_reset: Some(reset + 604_800),
        s_window_min: Some(10080),
        ..Default::default()
    };
    router.observe_quota(&id, &next.routing_snapshot(), std::time::SystemTime::now());
    assert!(recorder.observe_quota(&id, "manual", next));
    recorder.flush().await.unwrap();
    assert!(saved()["a"]["external"].is_null());
    let history = recorder
        .quota_history(Some(&id), 0, i64::MAX)
        .await
        .unwrap();
    let closed = history[0]
        .cycles
        .iter()
        .find(|c| !c.open && c.window == "secondary")
        .unwrap();
    assert_eq!(closed.credits_used, Some(0.));
    assert_eq!(
        (
            closed.capacity_lo,
            closed.external_credits,
            closed.total_credits
        ),
        (None, None, None)
    );
    assert_eq!(
        recorder.quota().await.unwrap()[0]
            .secondary
            .estimate
            .external_credits,
        None
    );
    recorder.shutdown();
}

#[tokio::test]
async fn device_login_pending_then_persists_account_or_reports_failure() {
    const KEY: &str = "sk-device-admin-0123456789";
    const LOGIN: &str = "/admin/v1/accounts/login";
    const EMAIL: &str = "device@example.invalid";

    let polls = Arc::new(AtomicUsize::new(0));
    let first_poll = Arc::new(Notify::new());
    let allow_success = Arc::new(Notify::new());
    let mock = Router::new()
        .route("/api/accounts/deviceauth/usercode", post(|| async {
            Json(json!({"device_auth_id":"dev-test","user_code":"DEMO-CODE","interval":1}))
        }))
        .route("/api/accounts/deviceauth/token", post({
            let polls = polls.clone();
            let first_poll = first_poll.clone();
            let allow_success = allow_success.clone();
            move |Json(body): Json<Value>| async move {
                assert_eq!(body, json!({"device_auth_id":"dev-test","user_code":"DEMO-CODE"}));
                match polls.fetch_add(1, Ordering::SeqCst) {
                    0 => {
                        first_poll.notify_one();
                        StatusCode::FORBIDDEN.into_response() // OAuth authorization still pending
                    }
                    1 => {
                        allow_success.notified().await;
                        Json(json!({"authorization_code":"code-1","code_verifier":"ver-1"})).into_response()
                    }
                    _ => StatusCode::GONE.into_response(),
                }
            }
        }))
        .route("/oauth/token", post(|body: String| async move {
            assert!(body.contains("code=code-1") && body.contains("code_verifier=ver-1"), "{body}");
            let claims = json!({"email":EMAIL,"exp":4102444800_i64,
                "https://api.openai.com/auth":{"chatgpt_account_id":"acct-device","chatgpt_plan_type":"plus"}});
            let jwt = format!("e30.{}.sig", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string()));
            Json(json!({"access_token":jwt,"id_token":jwt,"refresh_token":"device-refresh","expires_in":3600}))
        }));
    let issuer = format!("http://{}", serve(mock).await);
    let dir = tempfile::tempdir().unwrap();
    let auth = dir.path().join("auth");
    std::fs::create_dir(&auth).unwrap();
    let config = dir.path().join("config.toml");
    std::fs::write(
        &config,
        format!(
            r#"
listen = "127.0.0.1:0"
api_keys = [{{label = "device-admin", key = "{KEY}", admin = true}}]
upstream = "{issuer}/backend-api"
auth_dir = "{}"
[usage]
enabled = false
[ui]
allow_config_write = true
reset_credits_refresh_mins = 0
"#,
            auth.display()
        ),
    )
    .unwrap();
    let (_child, addr) = start_server(&config, &[("CIALLOPA_OAUTH_ISSUER", &issuer)]).await;
    let http = http_client();
    let request = |method, path: String| {
        http.request(method, format!("http://{addr}{path}"))
            .bearer_auth(KEY)
            .timeout(Duration::from_secs(5))
    };
    let start = || async {
        request(reqwest::Method::POST, format!("{LOGIN}/device"))
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    };
    let get = |path: String| async {
        request(reqwest::Method::GET, path)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    };
    let wait_terminal = |path: String| async move {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let state = get(path.clone()).await;
                if state["status"] != "pending" {
                    break state;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("device login did not reach a terminal state")
    };

    let pending = start().await;
    assert_eq!(pending["status"], "pending", "{pending}");
    let path = format!("{LOGIN}/{}", pending["login_id"].as_str().unwrap());
    tokio::time::timeout(Duration::from_secs(5), first_poll.notified())
        .await
        .unwrap();
    let status = get(path.clone()).await;
    assert_eq!(
        status,
        json!({"status":"pending","url":format!("{issuer}/codex/device"),"code":"DEMO-CODE"})
    );
    allow_success.notify_one();
    let done = wait_terminal(path).await;
    assert_eq!(done["status"], "done", "{done}");
    let id = done["account"].as_str().unwrap();
    assert!(auth.join(format!("{id}.json")).is_file());
    let list = get("/admin/v1/accounts".into()).await;
    assert_eq!(list["accounts"][0]["id"], id, "{list}");
    assert_eq!(list["accounts"][0]["email"], EMAIL, "{list}");

    let failure = start().await;
    let failed = wait_terminal(format!("{LOGIN}/{}", failure["login_id"].as_str().unwrap())).await;
    assert_eq!(failed["status"], "error", "{failed}");
    assert!(
        failed["message"].as_str().unwrap().contains("410"),
        "{failed}"
    );
    let list = get("/admin/v1/accounts".into()).await;
    assert_eq!(list["accounts"].as_array().unwrap().len(), 1, "{list}");
    assert_eq!(polls.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn usage_24h_matches_live_id_and_only_admin_sees_it() {
    use axum::body::{to_bytes, Body};
    use ciallopa_core::{AccountStore, Config};
    use ciallopa_forward::AppState;
    use ciallopa_usage::{QuotaObs, Recorder};
    use http::Request;
    use tower::ServiceExt;

    const ADMIN: &str = "sk-quota-admin-0123456789";
    const USER: &str = "sk-quota-user-0123456789";
    const ACCOUNT: &str = "codex-private-quota-fixture";
    const EMAIL: &str = "quota-private@example.invalid";
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::parse(&format!(
        "api_keys = [{{label = \"admin\", key = \"{ADMIN}\", admin = true}}, {{label = \"user\", key = \"{USER}\"}}]"
    )).unwrap();
    cfg.auth_dir = dir.path().join("auth");
    std::fs::create_dir(&cfg.auth_dir).unwrap();
    std::fs::write(cfg.auth_dir.join(format!("{ACCOUNT}.json")),
        json!({"type":"codex","email":EMAIL,"access_token":"fake","account_id":"fixture","expired":"2099-01-01T00:00:00Z"}).to_string()).unwrap();
    let accounts = ciallopa_auth::FileAccountStore::open(cfg.auth_dir.clone())
        .await
        .unwrap();
    assert_eq!(accounts.accounts()[0].id, ACCOUNT);
    cfg.usage.path = dir.path().join("usage.db");
    let rec = Recorder::open(&cfg.usage).unwrap();
    // Two points form an open cycle in v25.
    assert!(rec.observe_quota_with_id(
        rec.ids.next_at(ciallopa_usage::now_ms() - 60_000),
        ACCOUNT,
        "manual",
        QuotaObs {
            p_pct: Some(10.0),
            p_reset: Some(ciallopa_usage::now_ms() / 1000 + 3600),
            p_window_min: Some(300),
            ..Default::default()
        }
    ));
    assert!(rec.observe_quota(
        ACCOUNT,
        "manual",
        QuotaObs {
            s_pct: Some(100.0),
            s_reset: Some(ciallopa_usage::now_ms() / 1000 - 60),
            s_window_min: Some(10080),
            p_pct: Some(12.0),
            p_reset: Some(ciallopa_usage::now_ms() / 1000 + 3600),
            p_window_min: Some(300),
            ..Default::default()
        }
    ));
    rec.flush_blocking().unwrap();
    // One failed request with an attempt chain.
    let id = rec.ids.next_at(ciallopa_usage::now_ms() - 1000);
    let mut row = ciallopa_usage::Record::new(id, ciallopa_usage::Transport::Sse, "responses");
    row.account = Some(ACCOUNT.into());
    row.first_account = Some(ACCOUNT.into());
    row.model = Some("gpt-5.5".into());
    row.status = 500;
    row.error = Some("upstream_error_event".into());
    row.err_source = Some("stream");
    row.detail = Some(Box::new(ciallopa_usage::ErrorDetail {
        message: Some("boom".into()),
        attempts: Some(
            json!([{"account": ACCOUNT, "t_ms": 1, "kind": "stream", "action": "fail"}]),
        ),
        ..Default::default()
    }));
    assert!(rec.record(row));
    rec.flush_blocking().unwrap();
    let rid = format!("{id:016x}");
    let app = ciallopa::build_app(AppState {
        accounts: Arc::new(accounts),
        upstream: Arc::new(ciallopa_upstream::UpstreamClient::new(&cfg).unwrap()),
        router: Arc::new(ciallopa_routing::CpaRouter::new(cfg.routing.clone())),
        config: Arc::new(cfg.into()),
        usage: Some(rec.clone()),
        egress: Default::default(),
    });

    let get = |path: String, key: &'static str, expected: StatusCode| {
        let app = app.clone();
        async move {
            let response = app
                .oneshot(
                    Request::get(&path)
                        .header("authorization", format!("Bearer {key}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), expected, "{path}");
            let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
            let body = std::str::from_utf8(&bytes).unwrap();
            if key == USER {
                assert!(
                    !body.contains(ACCOUNT) && !body.contains(EMAIL),
                    "{path}: {body}"
                );
            }
            serde_json::from_str::<Value>(body).unwrap()
        }
    };
    let list = get("/admin/v1/accounts".into(), ADMIN, StatusCode::OK).await;
    assert_eq!(list["accounts"][0]["id"], ACCOUNT);
    assert_eq!(list["accounts"][0]["usage_24h"]["requests"], 1);
    assert_eq!(list["accounts"][0]["usage_24h"]["errors"], 1);
    let slot = &list["accounts"][0]["quota_slots"]["short"];
    assert_eq!(slot["remaining_pct"], 88.0);
    assert_eq!(slot["expired"], false);
    let expired = &list["accounts"][0]["quota_slots"]["long"];
    assert_eq!(expired["expired"], true);
    assert_eq!(expired["remaining_pct"], 100.0);
    let public = get("/usage/v1/quota".into(), USER, StatusCode::OK).await;
    let masked = public["accounts"][0]["account"].as_str().unwrap();
    let hex = masked.strip_prefix("acct_").unwrap();
    assert_eq!(hex.len(), 8);
    assert!(hex
        .bytes()
        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
    let pick: [(&str, &[&str]); 7] = [
        (
            "/usage/v1/quota",
            &["/accounts/0/account", "/accounts/0/quota/account"],
        ),
        ("/usage/v1/quota/history", &["/accounts/0/account"]),
        ("/usage/v1/reset-credits", &["/accounts/0/account"]),
        (
            "/usage/v1/records",
            &["/records/0/account", "/records/0/first_account"],
        ),
        (
            "/usage/v1/records/{rid}",
            &["/record/account", "/record/first_account"],
        ),
        ("/usage/v1/records/{rid}/detail", &["/attempts/0/account"]),
        (
            "/usage/v1/summary?group=account",
            &["/summary/groups/0/group/account"],
        ),
    ];
    for (path, fields) in pick {
        let path = path.replace("{rid}", &rid);
        for (key, account) in [(ADMIN, ACCOUNT), (USER, masked)] {
            let json = get(path.clone(), key, StatusCode::OK).await;
            if path == "/usage/v1/quota" {
                assert_eq!(json["accounts"].as_array().unwrap().len(), 1);
                let row = &json["accounts"][0];
                assert_eq!(row["quota"]["primary"]["used_pct"], 12.0);
                if key == ADMIN {
                    assert_eq!(row["email"], EMAIL);
                }
            }
            for ptr in fields {
                assert_eq!(
                    json.pointer(ptr)
                        .unwrap_or_else(|| panic!("{path} {ptr}: {json}")),
                    account,
                    "{path} {ptr} ({key}): {json}"
                );
            }
        }
    }
    // Only the public id may be used as a filter by a non-admin.
    for (path, pointer) in [
        ("records", "/total"),
        ("records/counts", "/all"),
        ("summary", "/summary/total/count"),
        ("quota/history", "/accounts/0/account"),
    ] {
        let url = |id: &str| format!("/usage/v1/{path}?account={id}");
        let json = get(url(masked), USER, StatusCode::OK).await;
        let expected = if path == "quota/history" {
            json!(masked)
        } else {
            json!(1)
        };
        assert_eq!(json.pointer(pointer).unwrap(), &expected, "{path}: {json}");
        get(url(ACCOUNT), USER, StatusCode::BAD_REQUEST).await;
    }
    rec.shutdown();
}
