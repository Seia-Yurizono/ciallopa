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
async fn usage_reads_reveal_account_only_to_admin() {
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
    // One failed request with an attempt chain; the forwarder stores aliases in attempts.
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
        attempts: Some(json!([{"account": alias, "t_ms": 1, "kind": "stream", "action": "fail"}])),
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

    // Request log endpoints follow the same admin-only reveal boundary.
    let get = |path: String, key: &'static str| {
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
            assert_eq!(response.status(), 200, "{path}");
            let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
            String::from_utf8(bytes.to_vec()).unwrap()
        }
    };
    let pick: [(&str, &[&str]); 4] = [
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
        for (key, account) in [(ADMIN, ACCOUNT), (USER, alias.as_str())] {
            let body = get(path.clone(), key).await;
            if key == USER {
                assert!(
                    !body.contains(ACCOUNT) && !body.contains(EMAIL),
                    "ordinary key exposed account identity at {path}: {body}"
                );
            }
            let json: Value = serde_json::from_str(&body).unwrap();
            for ptr in fields {
                assert_eq!(
                    json.pointer(ptr).unwrap(),
                    account,
                    "{path} {ptr} ({key}): {json}"
                );
            }
        }
    }
    // An ordinary key filters the request log by the alias it was given.
    for path in [
        format!("/usage/v1/records?account={alias}"),
        format!("/usage/v1/summary?group=account&account={alias}"),
    ] {
        let body = get(path.clone(), USER).await;
        assert!(!body.contains(ACCOUNT), "{path}: {body}");
        let json: Value = serde_json::from_str(&body).unwrap();
        let hit = json["summary"]["total"]["count"]
            .as_i64()
            .or(json["total"].as_i64());
        assert_eq!(hit, Some(1), "{path}: {json}");
    }
    rec.shutdown();
}
