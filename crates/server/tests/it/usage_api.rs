#![allow(clippy::unwrap_used)]
use axum::body::{to_bytes, Body};
use ciallopa_core::Config;
use ciallopa_usage::{Record, Recorder, Transport};
use http::Request;
use serde_json::Value;
use std::sync::Arc;
use tower::ServiceExt;

#[tokio::test]
async fn seeded_records_summary_and_observation_contracts() {
    let dir = tempfile::tempdir().unwrap();
    let key = "sk-cpa-0123456789abcdef";
    let mut cfg = Config::parse(&format!("api_keys = [\"{key}\"]")).unwrap();
    cfg.usage.path = dir.path().join("usage.db");
    let rec = Recorder::open(&cfg.usage).unwrap();
    let now = ciallopa_usage::now_ms() - 1000;
    for (age, error) in [
        (5_400_000, Some("connect")),
        (0, None),
        (0, Some("connect")),
    ] {
        let mut row = Record::new(rec.ids.next_at(now - age), Transport::Sse, "responses");
        row.status = if error.is_some() { 502 } else { 200 };
        row.error = error.map(str::to_owned);
        row.err_source = error.map(|_| "network");
        assert!(rec.record(row));
    }
    rec.flush_blocking().unwrap();
    let app = ciallopa::build_app(super::support::proxy_state(
        cfg,
        Arc::new(super::support::FixedStore::new(&[])),
        Arc::new(super::support::RecordingRouter::default()),
        Some(rec.clone()),
    ));
    let window = format!("from={}&to={now}", now - 3_600_000);
    let summary =
        format!("/usage/v1/summary?{window}&group=error,err_source&compare=1&bucket=hour&tz=0");
    let records = format!("/usage/v1/records?{window}&failure_class=network");
    for (path, auth, status) in [
        ("/usage/v1/summary", false, 401),
        ("/usage/v1/quota", false, 401),
        ("/usage/v1/records/0000000000000001/observation", false, 401),
        ("/usage/v1/records/xyz/observation", true, 400),
        ("/usage/v1/records/0000000000000001/observation", true, 404),
        ("/usage/v1/records?failure_class=bogus", true, 400),
        (&summary, true, 200),
        (&records, true, 200),
        ("/usage/v1/records?from=2&to=1", true, 400),
    ] {
        let mut req = Request::get(path);
        if auth {
            req = req.header("authorization", format!("Bearer {key}"));
        }
        let r = app
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), status, "{path}");
        if status != 200 {
            continue;
        }
        let v: Value =
            serde_json::from_slice(&to_bytes(r.into_body(), 1 << 20).await.unwrap()).unwrap();
        if path.starts_with("/usage/v1/summary") {
            assert_eq!(v["summary"]["total"]["count"], 2);
            assert_eq!(
                v["summary"]["total"]["failure_classes"],
                serde_json::json!({"network":1})
            );
            let group = v["summary"]["groups"]
                .as_array()
                .unwrap()
                .iter()
                .find(|g| g["group"]["error"] == "connect")
                .unwrap();
            assert_eq!(group["group"]["err_source"], "network");
            assert_eq!(v["previous"]["total"]["count"], 1);
            assert_eq!(
                v["previous"]["to"].as_i64().unwrap() - v["previous"]["from"].as_i64().unwrap(),
                3_600_000
            );
        } else {
            assert_eq!(v["total"], 1);
            assert_eq!(v["records"][0]["failure_class"], "network");
        }
    }
    rec.shutdown();
}

const RAW: &str = "codex-abc-alice@example.org-plus";
// Python hmac.digest(bytes(range(32)), RAW.encode(), "sha256")[:4].hex()
const LEGACY: &str = "acct_e268f79a";

fn legacy_db(dir: &std::path::Path) -> ciallopa_core::config::UsageConfig {
    let cfg = ciallopa_core::config::UsageConfig {
        path: dir.join("v24.db"),
        retention_days: 0,
        ..Default::default()
    };
    Recorder::open(&cfg).unwrap().shutdown();
    let c = rusqlite::Connection::open(&cfg.path).unwrap();
    let now = ciallopa_usage::now_ms() - 1000;
    c.execute_batch(&format!(
        "
        DROP TABLE hourly_rollup; DROP TABLE hourly_scope; DROP TABLE cycle_revision;
        ALTER TABLE requests DROP COLUMN outcome; ALTER TABLE requests DROP COLUMN cause;
        ALTER TABLE request_obs ADD COLUMN up_events INTEGER;
        INSERT INTO labels VALUES (1,'{LEGACY}');
        INSERT INTO requests(id,account,transport,status,retries,switches,duration_ms,in_tok)
          VALUES ({now} << 20,1,1,200,0,0,10,17);
        INSERT INTO quota_obs(id,account,s_pct,s_win,s_reset)
          VALUES ({now} << 20,1,32,10080,{now}/1000+86400);
        INSERT INTO quota_reset_events(account,window,kind,at_ms,obs_id)
          VALUES (1,'secondary','natural',{now},{now} << 20);
        INSERT INTO reset_consume(account,credit_id,redeem_request_id,started_ms,status)
          VALUES ('{LEGACY}','card','same-receipt',{now},'pending');
        INSERT INTO kv VALUES ('alias_key','AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=');
        PRAGMA user_version=24;"
    ))
    .unwrap();
    let state = serde_json::json!({(LEGACY): {
        "window_minutes":10080, "resets_at_ms":now+86400000, "baseline_started_ms":now-1000,
        "baseline_used_pct":2.0, "fresh_reset":false, "high_water_pct":32.0,
        "settled_pct":{"team":30.0}, "checkpoint_at_ms":now, "key_credits_complete":true,
        "key_credits":{"team":42.0}
    }});
    for key in ["cycle_share_state_v2", "cycle_share_baselines_v1"] {
        c.execute("INSERT INTO kv VALUES (?,?)", [key, &state.to_string()])
            .unwrap();
    }
    cfg
}

#[tokio::test]
async fn v24_alias_upgrade_preserves_account_across_restarts() {
    use ciallopa_usage::{Filters, SummaryQuery};
    let dir = tempfile::tempdir().unwrap();
    let cfg = legacy_db(dir.path());
    for _ in 0..2 {
        let rec = Recorder::open(&cfg).unwrap();
        ciallopa::usage_api::migrate_legacy_accounts(&rec, [RAW]).unwrap();
        let shares = rec.load_cycle_shares([RAW.into()]).await.unwrap();
        let pending = rec.reset_pending(RAW).await.unwrap();
        let quota = rec.quota().await.unwrap();
        let history = rec
            .quota_history(Some(RAW), 0, ciallopa_usage::now_ms())
            .await
            .unwrap();
        let summary = rec
            .summary(SummaryQuery {
                filters: Filters {
                    account: Some(RAW.into()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            (
                shares.len(),
                pending.is_some(),
                quota.iter().any(|q| q.account == RAW),
                history[0].events.len(),
                summary.total.count
            ),
            (1, true, true, 1, 1),
            "shares, pending receipt, quota, history events, summary requests"
        );
        let share = &shares[0].1;
        assert_eq!(share.baseline.settled_pct["team"], 30.0);
        assert_eq!(share.baseline.key_credits["team"], 42.0);
        let (snapshot, _) = share.quota.as_ref().unwrap();
        assert_eq!(snapshot.secondary.as_ref().unwrap().used_percent, 32.0);
        assert_eq!(pending.unwrap().redeem_request_id, "same-receipt");
        assert_eq!(summary.total.input_tokens, 17);
        assert_eq!(rec.kv_get("alias_key").unwrap(), None);
        for key in ["cycle_share_state_v2", "cycle_share_baselines_v1"] {
            let state: Value = serde_json::from_str(&rec.kv_get(key).unwrap().unwrap()).unwrap();
            assert!(state.get(LEGACY).is_none());
            assert_eq!(state[RAW]["settled_pct"]["team"], 30.0);
        }
        rec.shutdown();
    }
}

#[tokio::test]
async fn v24_alias_upgrade_rolls_back_and_merges_existing_raw_account() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = legacy_db(dir.path());
    let c = rusqlite::Connection::open(&cfg.path).unwrap();
    c.execute("INSERT INTO labels VALUES (2,?)", [RAW]).unwrap();
    c.execute("INSERT INTO requests(id,account,first_account,transport,status,retries,switches,duration_ms)
        SELECT id+1,2,1,1,200,0,0,1 FROM requests", []).unwrap();
    let rec = Recorder::open(&cfg).unwrap();
    let v1 = "cycle_share_baselines_v1";
    let original = rec.kv_get(v1).unwrap().unwrap();
    rec.kv_set(v1, "{").unwrap();
    assert!(ciallopa::usage_api::migrate_legacy_accounts(&rec, [RAW]).is_err());
    assert!(rec.kv_get("alias_key").unwrap().is_some());
    assert!(rec.reset_pending(LEGACY).await.unwrap().is_some());
    assert_eq!(rec.quota().await.unwrap()[0].account, LEGACY);
    assert_eq!(
        rec.load_cycle_shares([LEGACY.into()]).await.unwrap()[0]
            .1
            .baseline
            .settled_pct["team"],
        30.0
    );
    rec.kv_set(v1, &original).unwrap();
    ciallopa::usage_api::migrate_legacy_accounts(&rec, [RAW]).unwrap();
    let summary = rec.summary(Default::default()).await.unwrap();
    assert_eq!(summary.groups.len(), 1);
    assert_eq!(summary.total.count, 2);
    assert_eq!(rec.quota().await.unwrap()[0].account, RAW);
    assert_eq!(
        c.query_row(
            "SELECT first_account FROM requests WHERE first_account IS NOT NULL",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        2
    );
    rec.shutdown();
}

#[tokio::test]
async fn v24_alias_upgrade_hydrates_before_listening_and_rotates_public_ids() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = legacy_db(dir.path());
    let auth = dir.path().join("auth");
    std::fs::create_dir(&auth).unwrap();
    for id in [RAW, "bob"] {
        std::fs::write(auth.join(format!("{id}.json")), serde_json::json!({
            "type":"codex", "access_token":"fake", "account_id":id, "disabled":id != RAW, "expired":"2099-01-01T00:00:00Z"
        }).to_string()).unwrap();
    }
    let config = dir.path().join("config.toml");
    let admin = "sk-migration-admin-0123456789";
    let user = "sk-migration-team-0123456789";
    std::fs::write(&config, format!(r#"
listen = "127.0.0.1:0"
upstream = "http://127.0.0.1:1/backend-api"
api_keys = [{{label="admin",key="{admin}",admin=true}}, {{label="team",key="{user}",quota_share_percent=20}}]
auth_dir = "{}"
[usage]
path = "{}"
[ui]
reset_credits_refresh_mins = 0
"#, auth.display(), cfg.path.display())).unwrap();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let mut masks = Vec::new();
    for _ in 0..2 {
        let (mut child, addr) = super::support::start_server(&config, &[]).await;
        let get = |path: &str, key: &str| {
            client
                .get(format!("http://{addr}/{path}"))
                .bearer_auth(key)
                .send()
        };
        let live: Value = get("admin/v1/accounts", admin)
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let account = live["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["id"] == RAW)
            .unwrap();
        let share = &account["cycle_share"]["keys"][0];
        assert_eq!(share["label"], "team");
        assert_eq!(share["used_pct"], 30.0);
        assert_eq!(share["credits"], 42.0);
        // The only enabled account has already spent more than the configured 20% share.
        let blocked = client
            .post(format!("http://{addr}/v1/responses"))
            .bearer_auth(user)
            .json(&serde_json::json!({"model":"gpt-5","stream":true,"input":[]}))
            .send()
            .await
            .unwrap();
        assert_eq!(blocked.status(), 429);
        let body: Value = blocked.json().await.unwrap();
        assert_eq!(body["error"]["code"], "api_key_spend_limit_exceeded");
        let public: Value = get("usage/v1/quota", user)
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let ids: Vec<_> = public["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["account"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(ids.len(), 2);
        assert!(ids.iter().all(|id| id.starts_with("acct_")));
        masks.push(ids);
        child.kill().await.unwrap();
    }
    assert_ne!(masks[0], masks[1]);
}
