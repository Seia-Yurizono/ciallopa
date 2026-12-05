//! Separate test process because the production Aliaser is installed once per process.
#![allow(clippy::unwrap_used)]

use axum::body::{to_bytes, Body};
use ciallopa_core::{AccountStore, Aliaser, Config};
use ciallopa_forward::AppState;
use ciallopa_usage::{QuotaObs, Recorder};
use http::Request;
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;

#[tokio::test]
async fn quota_and_history_reveal_account_only_to_admin() {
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
    let aliaser = rec.load_or_create_aliaser().unwrap();
    ciallopa_core::set_current(aliaser.clone());
    let alias = aliaser.alias(ACCOUNT);
    assert!(Aliaser::looks_like_alias(&alias));
    assert!(rec.observe_quota(
        ACCOUNT,
        "manual",
        QuotaObs {
            p_pct: Some(12.0),
            p_reset: Some(ciallopa_usage::now_ms() / 1000 + 3600),
            p_window_min: Some(300),
            ..Default::default()
        }
    ));
    rec.flush_blocking().unwrap();
    let epoch = rec.reset_estimate(ACCOUNT, None, None).await.unwrap();
    let app = ciallopa::build_app(AppState {
        accounts: Arc::new(accounts),
        upstream: Arc::new(ciallopa_upstream::UpstreamClient::new(&cfg).unwrap()),
        router: Arc::new(ciallopa_routing::CpaRouter::new(cfg.routing.clone())),
        config: Arc::new(cfg.into()),
        usage: Some(rec.clone()),
        egress: Default::default(),
    });

    for (path, history) in [
        ("/usage/v1/quota", false),
        ("/usage/v1/quota/history", true),
    ] {
        for (key, account) in [(ADMIN, ACCOUNT), (USER, alias.as_str())] {
            let response = app
                .clone()
                .oneshot(
                    Request::get(path)
                        .header("authorization", format!("Bearer {key}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), 200, "{path}");
            let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
            let body = std::str::from_utf8(&bytes).unwrap();
            if key == USER {
                assert!(
                    !body.contains(ACCOUNT) && !body.contains(EMAIL),
                    "ordinary key exposed account identity at {path}: {body}"
                );
            }
            let json: Value = serde_json::from_str(body).unwrap();
            assert_eq!(
                json["accounts"].as_array().unwrap().len(),
                1,
                "{path}: {json}"
            );
            let row = &json["accounts"][0];
            assert_eq!(row["account"], account, "{path}: {row}");
            if history {
                assert_eq!(row["epochs"][0]["id"], epoch.epoch_id, "{row}");
            } else {
                assert_eq!(row["quota"]["primary"]["used_pct"], 12.0, "{row}");
                if key == ADMIN {
                    assert_eq!(row["email"], EMAIL, "{row}");
                }
            }
        }
    }
    // An ordinary key filters history by the alias it got from /usage/v1/quota.
    let response = app
        .clone()
        .oneshot(
            Request::get(format!("/usage/v1/quota/history?account={alias}"))
                .header("authorization", format!("Bearer {USER}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let json: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap()).unwrap();
    assert_eq!(json["accounts"][0]["account"], alias.as_str(), "{json}");
    rec.shutdown();
}
