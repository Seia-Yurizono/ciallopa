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
        ALTER TABLE requests DROP COLUMN img_in; ALTER TABLE requests DROP COLUMN img_cached;
        ALTER TABLE requests DROP COLUMN img_out; ALTER TABLE requests DROP COLUMN img_state;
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
                    account: vec![RAW.into()],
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

const ADMIN: &str = "sk-scope-admin-0123456789";
const DEV: &str = "sk-scope-user-0123456789";
const SPECIAL: &str = "云,+%";
const ENCODED: &str = "%E4%BA%91%2C%2B%25";

fn scope_app(dir: &std::path::Path) -> (axum::Router, Arc<Recorder>, i64) {
    let mut cfg = Config::parse(&format!(
        r#"
        instance_id = "idle-box"
        api_keys = [{{label="idle",key="{ADMIN}",admin=true}},{{label="dev",key="{DEV}"}}]
    "#
    ))
    .unwrap();
    cfg.usage.path = dir.join("usage.db");
    let start = (ciallopa_usage::now_ms() / 3_600_000 - 2) * 3_600_000;
    let old = Recorder::open_as(&cfg.usage, SPECIAL).unwrap();
    let insert = |rec: &Recorder, offset, account: &str, model: &str, key: &str| {
        let mut r = Record::new(rec.ids.next_at(start + offset), Transport::Sse, "responses");
        r.status = 200;
        r.account = Some(account.into());
        r.model = Some(model.into());
        r.key = Some(key.into());
        assert!(rec.record(r));
    };
    insert(&old, -3, "removed", "m1", "dev");
    insert(&old, -2, "removed", " old ", "former");
    insert(&old, -1, "sub-a", "m1", "dev");
    insert(&old, 0, SPECIAL, SPECIAL, SPECIAL);
    old.shutdown();
    let rec = Recorder::open_as(&cfg.usage, "box").unwrap();
    insert(&rec, 1, "sub-a", "m1", "dev");
    insert(&rec, 2, "sub-a", "m1", "dev-test");
    insert(&rec, 3, "sub-b", "m1", "dev");
    insert(&rec, 4, "sub-a", "m2", "dev");
    rec.flush_blocking().unwrap();
    let app = ciallopa::build_app(super::support::proxy_state(
        cfg,
        Arc::new(super::support::FixedStore::new(&[
            "sub-a", "sub-b", "idle-sub",
        ])),
        Arc::new(super::support::RecordingRouter::default()),
        Some(rec.clone()),
    ));
    (app, rec, start)
}

async fn scope_get(app: &axum::Router, path: &str, key: &str, status: u16) -> Value {
    let req = Request::get(format!("/usage/v1/{path}"))
        .header("authorization", format!("Bearer {key}"))
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    let code = response.status();
    let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    assert_eq!(
        code.as_u16(),
        status,
        "{path}: {}",
        String::from_utf8_lossy(&body)
    );
    if status == 200 {
        serde_json::from_slice(&body).unwrap()
    } else {
        Value::Null
    }
}

const TOTALS: [(&str, &str); 3] = [
    ("summary", "/summary/total/count"),
    ("records", "/total"),
    ("records/counts", "/all"),
];

#[tokio::test]
async fn repeated_scope_across_rollups_pages_and_comparison() {
    let dir = tempfile::tempdir().unwrap();
    let (app, rec, start) = scope_app(dir.path());
    let window = format!("from={start}&to={}&exclude_prewarm=1", start + 3_599_999);
    let multi = format!("account=sub-a&account={ENCODED}&account=missing&model={ENCODED}&model=m1&exact_model=1&key=dev&key={ENCODED}&exact_key=1&instance=box&instance={ENCODED}&exact_instance=1");
    for (scope, expected) in [
        ("account=sub-a&key=dev&exact_key=1", 2),
        (&multi, 2),
        (
            "account=sub-a&account=sub-b&key=dev&key=dev-test&exact_key=1",
            4,
        ),
        ("key=DEV&key=missing&model=1&model=2", 4),
        ("key=missing&key=absent", 0),
        ("account=missing&account=absent", 0),
        (
            "instance=box&instance=unknown&exact_instance=1&model=m1&model=m3",
            3,
        ),
    ] {
        for (path, ptr) in TOTALS {
            let body = scope_get(&app, &format!("{path}?{window}&{scope}"), ADMIN, 200).await;
            assert_eq!(
                body.pointer(ptr).and_then(Value::as_u64),
                Some(expected),
                "{path} {scope}"
            );
        }
    }
    let summary = scope_get(
        &app,
        &format!("summary?{window}&{multi}&compare=1&group=account,model"),
        ADMIN,
        200,
    )
    .await;
    assert_eq!(summary["previous"]["total"]["count"], 1);
    let page = format!("records?{window}&{multi}&limit=1");
    let first = scope_get(&app, &page, ADMIN, 200).await;
    assert_eq!(first["records"][0]["key"], "dev");
    let cursor = first["next_before_id"].as_str().unwrap();
    let second = scope_get(&app, &format!("{page}&before_id={cursor}"), ADMIN, 200).await;
    assert_eq!(second["total"], 2);
    assert_eq!(second["records"][0]["key"], SPECIAL);
    assert!(second["next_before_id"].is_null());
    for bad in [
        "records?limit=x",
        "records?limit=1&limit=2",
        "summary?from=x",
        "summary?exact_model=1&exact_model=0",
    ] {
        scope_get(&app, bad, ADMIN, 400).await;
    }
    rec.shutdown();
}

#[tokio::test]
async fn full_scope_retains_history_and_limits_non_admin_visibility() {
    let dir = tempfile::tempdir().unwrap();
    let (app, rec, start) = scope_app(dir.path());
    for i in 0..55 {
        let mut row = Record::new(rec.ids.next_at(start + 10 + i), Transport::Sse, "responses");
        row.model = Some(format!("private-{i}"));
        row.key = Some("dev-test".into());
        row.account = Some("sub-b".into());
        row.status = 200;
        assert!(rec.record(row));
    }
    rec.flush_blocking().unwrap();
    let recent = scope_get(&app, "scope-values", ADMIN, 200).await;
    assert_eq!(recent["model"].as_array().unwrap().len(), 50);
    assert!(recent.get("account").is_none());
    let all = scope_get(&app, "scope-values?all=1", ADMIN, 200).await;
    let values = |field: &str| all[field].as_array().unwrap();
    assert_eq!(values("model").len(), 59);
    assert_eq!(values("model")[0]["value"], "m1");
    assert_eq!(values("model")[0]["count"], 5);
    assert_eq!(values("model")[0]["last_ms"], start + 3);
    assert_eq!(values("model").last().unwrap()["value"], " old ");
    let exact = scope_get(&app, "records?model=%20old%20&exact_model=1", ADMIN, 200).await;
    assert_eq!(exact["total"], 1);
    assert!(values("account")
        .iter()
        .any(|v| v["value"] == "removed" && v["count"] == 2));
    for (field, idle) in [
        ("account", "idle-sub"),
        ("key", "idle"),
        ("instance", "idle-box"),
    ] {
        assert_eq!(
            values(field).last().unwrap(),
            &serde_json::json!({"value":idle,"count":0,"last_ms":null,"configured":true})
        );
    }
    let user = scope_get(&app, "scope-values?all=1", DEV, 200).await;
    assert_eq!(user["key"].as_array().unwrap().len(), 1);
    assert_eq!(user["key"][0]["value"], "dev");
    assert_eq!(user["key"][0]["count"], 5);
    let accounts = user["account"].as_array().unwrap();
    assert_eq!(accounts.len(), 3);
    assert!(accounts
        .iter()
        .all(|v| v["value"].as_str().unwrap().starts_with("acct_")));
    assert_eq!(accounts[0]["count"], 3);
    assert_eq!(accounts[1]["count"], 1);
    for hidden in [
        "sub-a", "sub-b", "removed", "dev-test", "private-", "former",
    ] {
        assert!(!user.to_string().contains(hidden), "{hidden}");
    }
    let a = accounts[0]["value"].as_str().unwrap();
    let b = accounts[1]["value"].as_str().unwrap();
    for (path, ptr) in TOTALS {
        for extra in ["", "&key=dev&key=dev-test&exact_key=1"] {
            let valid = format!("{path}?account={a}&account={b}{extra}");
            let data = scope_get(&app, &valid, DEV, 200).await;
            assert_eq!(data.pointer(ptr).unwrap(), 4);
        }
        let others = scope_get(&app, &format!("{path}?key=dev-test&key=former"), DEV, 200).await;
        assert_eq!(others.pointer(ptr).unwrap(), 0);
        scope_get(&app, &format!("{path}?account={a}&account=sub-b"), DEV, 400).await;
    }
    assert_eq!(scope_get(&app, "scope-values", ADMIN, 200).await, recent);
    rec.shutdown();
}

#[tokio::test]
async fn native_images_share_public_scope_and_costs_but_respect_key_visibility() {
    use super::support::{proxy_state, serve, FixedStore, RecordingRouter};
    use axum::{routing::post, Json, Router};
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let upstream = serve(Router::new().route(
        "/codex/images/edits",
        post(|| async {
            Json(
                json!({"data":[{"b64_json":"YQ=="}],"model":"gpt-image-2","service_tier":"default",
            "usage":{"input_tokens":4000000,"output_tokens":1000000,"total_tokens":5000000,
                "input_tokens_details":{"text_tokens":2000000,"image_tokens":2000000,
                    "cached_tokens":2000000,"cached_tokens_details":{"image_tokens":1000000}}}}),
            )
        }),
    ))
    .await;
    let mut cfg = Config::parse(&format!(
        r#"api_keys=[{{label="admin",key="{ADMIN}",admin=true}},{{label="dev",key="{DEV}"}}]
        upstream="http://{upstream}""#
    ))
    .unwrap();
    cfg.usage.path = dir.path().join("usage.db");
    let rec = Recorder::open_as(&cfg.usage, "box").unwrap();
    rec.set_prices(
        ciallopa_usage::PriceTable::parse("[[model]]\nmodel='gpt-image-2'\nin=99\nout=99").unwrap(),
    );
    let app = ciallopa::build_app(proxy_state(
        cfg,
        Arc::new(FixedStore::new(&["sub-a"])),
        Arc::new(RecordingRouter::default()),
        Some(rec.clone()),
    ));
    let from = ciallopa_usage::now_ms() / 3600000 * 3600000;
    for (key, model) in [(DEV, "alias"), (ADMIN, "private-image")] {
        let req = Request::post("/backend-api/codex/images/edits")
            .header("authorization", format!("Bearer {key}"))
            .header("content-type", "application/json")
            .body(Body::from(json!({"model":model,"prompt":"x"}).to_string()))
            .unwrap();
        let response = app.clone().oneshot(req).await.unwrap();
        assert_eq!(response.status(), 200);
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap()["data"][0]["b64_json"],
            "YQ=="
        );
    }
    for model in ["alias", "text"] {
        let mut r = Record::new(rec.ids.next(), Transport::Sse, "responses");
        r.status = 200;
        r.account = Some("sub-a".into());
        r.model = Some(model.into());
        r.key = Some("dev".into());
        assert!(rec.record(r));
    }
    rec.flush_blocking().unwrap();
    let to = ciallopa_usage::now_ms() / 3600000 * 3600000 + 3599999;
    let window = format!("from={from}&to={to}");
    let scope =
        "model=alias&model=text&model=private-image&exact_model=1&key=admin&key=dev&exact_key=1";
    let user = scope_get(&app, "scope-values?all=1", DEV, 200).await;
    assert_eq!(user["model"][0]["value"], "alias");
    assert_eq!(user["model"][0]["count"], 2);
    assert_eq!(user["key"].as_array().unwrap().len(), 1);
    assert_eq!(user["key"][0]["value"], "dev");
    assert!(!user.to_string().contains("private-image"));
    let admin = scope_get(&app, "scope-values?all=1", ADMIN, 200).await;
    assert!(admin["model"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["value"] == "private-image"));
    let rows = scope_get(&app, &format!("records?{window}&{scope}"), DEV, 200).await;
    assert_eq!(rows["total"], 3);
    assert!(!rows.to_string().contains("private-image"));
    let row = rows["records"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["endpoint"] == "images")
        .unwrap();
    assert_eq!(row["model"], "alias");
    assert_eq!(row["response_model"], "gpt-image-2");
    assert_eq!(row["input_tokens"], 4000000);
    assert_eq!(row["cached_tokens"], 2000000);
    assert_eq!(row["output_tokens"], 1000000);
    assert_eq!(row["cost_usd"], 46.25);
    for (key, n, usd, credits) in [(DEV, 3, 46.25, 1156.25), (ADMIN, 4, 92.5, 2312.5)] {
        let summary = scope_get(
            &app,
            &format!("summary?{window}&{scope}&group=model"),
            key,
            200,
        )
        .await;
        let total = &summary["summary"]["total"];
        assert_eq!(total["count"], n);
        assert_eq!(total["cost_usd"], usd);
        assert_eq!(total["credits"], credits);
        let groups = summary["summary"]["groups"].as_array().unwrap();
        assert_eq!(
            groups
                .iter()
                .find(|g| g["group"]["model"] == "alias")
                .unwrap()["count"],
            2
        );
    }
    let accounts = rec.account_usage_24h(from, to, false).await.unwrap();
    assert_eq!(accounts["sub-a"].requests, 4);
    assert_eq!(accounts["sub-a"].cost_usd, Some(92.5));
    rec.shutdown();
}

#[tokio::test]
async fn windowed_full_scope_lists_only_values_seen_in_range() {
    let dir = tempfile::tempdir().unwrap();
    let (app, rec, start) = scope_app(dir.path());
    let list = |v: &Value, field: &str| -> Vec<(String, u64)> {
        v[field]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| {
                assert!(x.get("configured").is_none(), "{x}");
                (
                    x["value"].as_str().unwrap().to_owned(),
                    x["count"].as_u64().unwrap(),
                )
            })
            .collect()
    };
    let pairs = |v: &[(&str, u64)]| -> Vec<(String, u64)> {
        v.iter().map(|(s, n)| (s.to_string(), *n)).collect()
    };
    let path = format!("scope-values?all=1&from={}&to={}", start + 1, start + 3);
    let v = scope_get(&app, &path, ADMIN, 200).await;
    assert_eq!(list(&v, "model"), pairs(&[("m1", 3)]));
    assert_eq!(list(&v, "account"), pairs(&[("sub-a", 2), ("sub-b", 1)]));
    assert_eq!(list(&v, "key"), pairs(&[("dev", 2), ("dev-test", 1)]));
    assert_eq!(list(&v, "instance"), pairs(&[("box", 3)]));
    assert_eq!(v["model"][0]["last_ms"], start + 3);
    assert!(v["rows_scanned_max"].is_null());
    assert_eq!(v["cache_secs"], 0);
    // An open upper bound follows rolling ranges; an open lower bound reaches back.
    let v = scope_get(
        &app,
        &format!("scope-values?all=1&from={}", start + 1),
        ADMIN,
        200,
    )
    .await;
    assert_eq!(list(&v, "model"), pairs(&[("m1", 3), ("m2", 1)]));
    let v = scope_get(
        &app,
        &format!("scope-values?all=1&to={}", start - 1),
        ADMIN,
        200,
    )
    .await;
    assert_eq!(list(&v, "account"), pairs(&[("removed", 2), ("sub-a", 1)]));
    assert_eq!(list(&v, "model"), pairs(&[("m1", 2), (" old ", 1)]));
    assert_eq!(list(&v, "key"), pairs(&[("dev", 2), ("former", 1)]));
    assert_eq!(list(&v, "instance"), pairs(&[(SPECIAL, 3)]));
    let far = start + 10 * 3_600_000;
    let v = scope_get(&app, &format!("scope-values?all=1&from={far}"), ADMIN, 200).await;
    for field in ["account", "model", "key", "instance"] {
        assert_eq!(list(&v, field), vec![], "{field}");
    }
    // Non-admin callers see their own key and masked configured accounts only.
    let user = scope_get(
        &app,
        &format!("scope-values?all=1&from={}", start - 3),
        DEV,
        200,
    )
    .await;
    assert_eq!(list(&user, "key"), pairs(&[("dev", 5)]));
    let accounts = list(&user, "account");
    assert_eq!(accounts.iter().map(|a| a.1).collect::<Vec<_>>(), [3, 1]);
    assert!(accounts.iter().all(|a| a.0.starts_with("acct_")));
    for hidden in ["sub-a", "sub-b", "removed", "dev-test", "former", "idle"] {
        assert!(!user.to_string().contains(hidden), "{hidden}");
    }
    scope_get(&app, "scope-values?all=1&from=2&to=1", ADMIN, 400).await;
    scope_get(&app, "scope-values?all=1&from=x", ADMIN, 400).await;
    rec.shutdown();
}
