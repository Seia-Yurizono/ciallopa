//! Mock upstream completions and quota observations separately. Exercise the
//! real HTTP routes, cycle ledger, recorder, and restart path.
use super::{
    assert_cap, get, http_client, json, post, proxy_state, serve, sse, Arc, Config, CpaRouter,
    IntoResponse, Json, ReplayProxy, Router, Store, Value, WebSocketUpgrade, KEY, LIMITED_KEY,
    WEEK,
};
use ciallopa_core::Router as _;

const ILLYA: &str = "sk-illya-0123456789abcdef";
const PRICED: &str = "gpt-6.2-astra";

struct Fixture {
    config: Config,
    accounts: Arc<Store>,
    _dir: tempfile::TempDir,
}

impl Fixture {
    async fn new(rin_limit: u8) -> Self {
        Self::with_refresh(rin_limit, 50).await
    }

    async fn with_refresh(rin_limit: u8, refresh_pct: u8) -> Self {
        let reset = ciallopa_usage::now_ms() / 1000 + 3600;
        let output = || json!({"type": "response.output_text.delta", "delta": "hello"});
        let responses = post(move |Json(body): Json<Value>| async move {
            let event = body["instructions"].as_str().unwrap();
            if event == "truncate" {
                return (
                    [
                        ("x-codex-primary-used-percent", "10".to_owned()),
                        ("x-codex-primary-window-minutes", WEEK.to_string()),
                        ("x-codex-primary-reset-at", reset.to_string()),
                    ],
                    sse(&[output()]),
                )
                    .into_response();
            }
            let mut done = json!({"type": "response.completed", "response": {"id": "ok"}});
            if let Some(amount) = event.strip_prefix("spend ") {
                // Standard output on PRICED costs 1,000 included credits per million.
                done["response"]["usage"] = json!({
                    "input_tokens": 0, "output_tokens": amount.parse::<u64>().unwrap() * 1000
                });
                return sse(&[done]);
            }
            let (pct, reset) = if event == "reset" {
                (0, reset + 604_800)
            } else {
                (event.parse::<u8>().unwrap(), reset)
            };
            let limits = json!({"type": "codex.rate_limits", "plan_type": "pro", "rate_limits": {
                "primary": {"used_percent": pct, "window_minutes": WEEK, "reset_at": reset}
            }});
            sse(&[limits, done])
        })
        .get(move |upgrade: WebSocketUpgrade| async move {
            upgrade.on_upgrade(move |mut socket| async move {
                socket.recv().await.unwrap().unwrap();
                for event in [super::limits(10), output()] {
                    socket
                        .send(axum::extract::ws::Message::text(event.to_string()))
                        .await
                        .unwrap();
                }
                // End the upstream turn after committing output, before usage.
            })
        });
        // A manual refresh has no pending forwarding attempt that could claim the increase.
        let usage = get(move || async move {
            Json(json!({"plan_type": "pro", "rate_limit": {
                "allowed": true, "limit_reached": false,
                "primary_window": {
                    "used_percent": refresh_pct, "limit_window_seconds": 604800, "reset_at": reset
                }
            }}))
        });
        let upstream = serve(
            Router::new()
                .route("/backend-api/codex/responses", responses)
                .route("/backend-api/wham/usage", usage),
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let config = Config::parse(&format!(
            r#"
upstream = "http://{upstream}/backend-api"
api_keys = [
    {{label="admin", key="{KEY}"}},
    {{label="rin", key="{LIMITED_KEY}", quota_share_percent={rin_limit}}},
    {{label="illya", key="{ILLYA}", quota_share_percent=30}},
]
[routing]
quota_avoid_threshold = 0.0
cooldown_wait_secs = 0
[upstream_opts]
compress_requests = false
[usage]
path = "{}"
[ui]
quota_refresh_mins = 0
reset_credits_refresh_mins = 0
"#,
            dir.path().join("usage.db").display()
        ))
        .unwrap();
        let accounts = Arc::new(Store::new(&["a"]));
        accounts.update(|a| a[0].plan_type = Some("pro".into()));
        Self {
            config,
            accounts,
            _dir: dir,
        }
    }

    async fn start(&self) -> ReplayProxy {
        let e = ReplayProxy::start(&self.config, self.accounts.clone(), true).await;
        e.usage.set_prices(
            ciallopa_usage::PriceTable::parse(
                "[[model]]\nmodel='gpt-6.2-astra'\nin=5.0\ncache=0.5\nout=30.0\n",
            )
            .unwrap(),
        );
        e
    }
}

async fn refresh(addr: impl std::fmt::Display) {
    let refresh: Value = http_client()
        .post(format!("http://{addr}/admin/v1/accounts/a/quota-refresh"))
        .header("cookie", crate::support::root_cookie(&addr).await)
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(refresh["ok"], true, "{refresh}");
}

fn put(addr: impl std::fmt::Display, id: &str) -> reqwest::RequestBuilder {
    http_client().put(format!(
        "http://{addr}/admin/v1/accounts/{id}/external-credits"
    ))
}

fn buckets(share: &Value, other: f64, by_key: Value) -> Value {
    json!({
        "baseline_started_ms": share["baseline_started_ms"].as_i64().unwrap(),
        "resets_at_ms": share["resets_at_ms"].as_i64().unwrap(),
        "other": other, "by_key": by_key
    })
}

fn key<'a>(data: &'a Value, label: &str) -> &'a Value {
    data["keys"]
        .as_array()
        .unwrap()
        .iter()
        .find(|k| k["label"] == label)
        .unwrap_or_else(|| panic!("missing {label} in {data}"))
}

#[track_caller]
fn near(value: &Value, expected: f64) {
    assert!(
        value.as_f64().is_some_and(|n| (n - expected).abs() < 1e-6),
        "{value} != {expected}"
    );
}

impl ReplayProxy {
    async fn event(&self, key: &str, event: &str) {
        self.model_event(key, PRICED, event).await;
    }

    async fn model_event(&self, key: &str, model: &str, event: &str) {
        let r = self.post(key, model, event, "default").await;
        assert_eq!(r.status(), 200, "{event}: {}", r.text().await.unwrap());
        assert!(r.text().await.unwrap().contains("response.completed"));
        self.flush().await;
    }

    async fn settle(&self, credits: u32, pct: u8) {
        self.event(KEY, "0").await;
        self.event(LIMITED_KEY, &format!("spend {credits}")).await;
        self.event(KEY, &pct.to_string()).await;
    }

    async fn get(&self, path: &str) -> Value {
        http_client()
            .get(format!("http://{}{path}", self.addr))
            .header("cookie", &self.cookie)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    async fn share(&self) -> Value {
        self.get("/admin/v1/accounts").await["accounts"][0]["cycle_share"].take()
    }

    async fn status(&self, label: &str) -> Value {
        key(&self.get("/admin/v1/keys/status").await, label).clone()
    }

    async fn save(&self, body: &Value) {
        let r = put(self.addr, "a")
            .header("cookie", &self.cookie)
            .json(body)
            .send()
            .await
            .unwrap();
        assert!(
            r.status().is_success(),
            "PUT external-credits returned {} for {body}: {}",
            r.status(),
            r.text().await.unwrap()
        );
    }

    async fn estimates(&self) -> [Value; 2] {
        let live = self.get("/usage/v1/quota").await;
        let history = self.get("/usage/v1/quota/history").await;
        let row = history["accounts"][0]["cycles"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["open"] == true && row["window"] == "primary")
            .unwrap_or_else(|| panic!("no active cycle in {history}"));
        [
            live["accounts"][0]["quota"]["primary"]["estimate"].clone(),
            row.clone(),
        ]
    }
}

#[tokio::test]
async fn small_correction_does_not_assign_external_growth_to_rin() {
    let fixture = Fixture::new(50).await;
    let e = fixture.start().await;
    e.settle(4000, 42).await;
    refresh(e.addr).await;
    let original = e.share().await;
    near(&key(&original, "rin")["used_pct"], 42.);
    near(&original["unattributed_pct"], 8.);
    e.save(&buckets(&original, 100., json!({}))).await;
    let corrected = e.share().await;
    near(&corrected["external"]["other"], 100.);
    near(&key(&corrected, "rin")["used_pct"], 42.);
    near(&corrected["unattributed_pct"], 8.);
    e.save(&buckets(&original, 0., json!({}))).await;
    assert_eq!(e.share().await, original);
    e.shutdown().await;
}

#[tokio::test]
async fn hot_estimates_track_remaining_without_refitting_old_external_credits() {
    let control = Fixture::with_refresh(50, 80).await;
    let reference = control.start().await;
    reference.settle(900, 69).await;
    refresh(reference.addr).await;
    near(&reference.share().await["unattributed_pct"], 11.);
    let at_eighty = reference.estimates().await;
    reference.shutdown().await;

    let fixture = Fixture::with_refresh(50, 80).await;
    let e = fixture.start().await;
    e.settle(900, 69).await;
    let native = e.estimates().await;
    for row in &native {
        near(&row["credits_used"], 900.);
        near(&row["api_cost_usd"], 27.);
        assert!(row["requests"].as_i64().unwrap() > 0);
        near(&row["capacity_credits"], 90000. / 69.);
        assert!(row["capacity_hi"].is_number(), "{row}");
    }
    let share = e.share().await;
    e.save(&buckets(&share, 6000., json!({}))).await;
    assert_fit(&e.estimates().await, &native, 3100.);
    refresh(e.addr).await;
    assert_fit(&e.estimates().await, &at_eighty, 2000.);
    e.save(&buckets(&share, 0., json!({}))).await;
    for (row, expected) in e.estimates().await.iter().zip(&at_eighty) {
        assert_local(row, expected);
        for field in [
            "capacity_credits",
            "capacity_hi",
            "capacity_lo",
            "remaining_credits",
            "external_credits",
            "total_credits",
            "confidence",
        ] {
            assert_eq!(row[field], expected[field], "{field}: {row} vs {expected}");
        }
    }
    e.shutdown().await;
}

async fn code(request: reqwest::RequestBuilder) -> u16 {
    request.send().await.unwrap().status().as_u16()
}

#[tokio::test]
async fn write_requires_admin_session_and_same_origin() {
    let fixture = Fixture::new(50).await;
    let e = fixture.start().await;
    e.settle(4000, 50).await;
    let share = e.share().await;
    let body = buckets(&share, 6000., json!({}));
    let request = || put(e.addr, "a").json(&body);
    let anonymous = code(request()).await;
    let api_key = code(request().bearer_auth(KEY)).await;
    let viewer = crate::support::user_cookie(e.addr, &e.cookie, "viewer", "viewer").await;
    let read_only = code(request().header("cookie", &viewer)).await;
    let cross_origin = code(
        request()
            .header("cookie", &e.cookie)
            .header("origin", "https://other.invalid"),
    )
    .await;
    assert_eq!(e.share().await, share);
    e.shutdown().await;
    assert_eq!(
        [anonymous, api_key, read_only, cross_origin],
        [401, 401, 403, 403]
    );
}

#[tokio::test]
async fn rejects_unknown_account_missing_cycle_stale_drawer_and_invalid_amounts() {
    let fixture = Fixture::new(50).await;
    let e = fixture.start().await;
    let request = || put(e.addr, "a").header("cookie", &e.cookie);
    let now = ciallopa_usage::now_ms();
    let no_cycle = json!({
        "baseline_started_ms": now, "resets_at_ms": now + 3_600_000, "other": 100., "by_key": {}
    });
    let missing = code(request().json(&no_cycle)).await;
    e.settle(4000, 50).await;
    let share = e.share().await;
    let valid = buckets(&share, 6000., json!({}));
    let unknown = code(
        put(e.addr, "missing")
            .header("cookie", &e.cookie)
            .json(&valid),
    )
    .await;
    let mut stale = valid.clone();
    stale["baseline_started_ms"] = json!(valid["baseline_started_ms"].as_i64().unwrap() - 120_001);
    let baseline = code(request().json(&stale)).await;
    stale = valid.clone();
    stale["resets_at_ms"] = json!(valid["resets_at_ms"].as_i64().unwrap() + 120_001);
    let reset = code(request().json(&stale)).await;
    let mut invalid = Vec::new();
    for body in [
        buckets(&share, -1., json!({})),
        buckets(&share, 100., json!({"illya":-1.})),
        buckets(&share, 0., json!({"no-such-label":1.})),
    ] {
        invalid.push(code(request().json(&body)).await);
    }
    // serde_json::Value cannot represent these wire inputs.
    for number in ["NaN", "Infinity", "1e999"] {
        let body = buckets(&share, 0., json!({"illya":"invalid"}))
            .to_string()
            .replace("\"invalid\"", number);
        invalid.push(
            code(
                request()
                    .header("content-type", "application/json")
                    .body(body),
            )
            .await,
        );
    }
    assert_eq!(e.share().await, share);
    assert_eq!(
        ([unknown, missing, baseline, reset], invalid),
        ([404, 409, 409, 409], vec![400; 6])
    );
    // The exact tolerance boundary still names the active reset.
    stale["resets_at_ms"] = json!(valid["resets_at_ms"].as_i64().unwrap() + 120_000);
    e.save(&stale).await;
    near(&e.share().await["external"]["other"], 6000.);
    e.shutdown().await;
}

#[tokio::test]
async fn disabled_recorder_rejects_even_an_active_cycle() {
    let mut fixture = Fixture::new(50).await;
    fixture.config.usage.enabled = false;
    let router = Arc::new(CpaRouter::new(fixture.config.routing.clone()));
    let state = proxy_state(fixture.config, fixture.accounts, router, None);
    let addr = serve(ciallopa::build_app(state)).await;
    refresh(&addr).await;
    let cookie = crate::support::root_cookie(&addr).await;
    let accounts: Value = http_client()
        .get(format!("http://{addr}/admin/v1/accounts"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(accounts["usage_enabled"], false);
    let body = buckets(&accounts["accounts"][0]["cycle_share"], 100., json!({}));
    assert_eq!(
        code(put(&addr, "a").header("cookie", &cookie).json(&body)).await,
        503
    );
}

fn assert_status(status: &Value, used: f64, headroom: f64, spent: bool) {
    let row = &status["accounts"][0];
    near(&row["used"], used);
    near(&row["headroom_pct"], headroom);
    assert_eq!(row["spent"], spent, "{row}");
    assert_eq!(row["available"], !spent, "{row}");
}

#[tokio::test]
async fn replacement_unlocks_then_clear_restores_the_native_ledger_including_new_spend() {
    // The control admits the exact same completions without ever needing a correction.
    let control = Fixture::new(100).await;
    let native = control.start().await;
    native.settle(4000, 50).await;
    native.event(LIMITED_KEY, "50").await;
    native.event(LIMITED_KEY, "spend 400").await;
    native.event(KEY, "54").await;
    let expected = native.share().await;
    near(&key(&expected, "rin")["used_pct"], 54.);
    near(&key(&expected, "rin")["credits"], 4400.);
    native.shutdown().await;

    let fixture = Fixture::new(50).await;
    let e = fixture.start().await;
    e.settle(4000, 50).await;
    let share = e.share().await;
    assert_status(&e.status("rin").await, 50., 0., true);
    assert_cap(e.post(LIMITED_KEY, PRICED, "spend 400", "default").await).await;
    e.save(&buckets(&share, 6000., json!({}))).await;
    let adjusted = e.share().await;
    near(&key(&adjusted, "rin")["credits"], 4000.);
    near(&key(&adjusted, "rin")["used_pct"], 20.);
    near(&adjusted["unattributed_pct"], 30.);
    let status = e.status("rin").await;
    assert_status(&status, 20., 30., false);
    assert_eq!(
        status["share_anchors"],
        json!({"unlock":null,"keep10":60,"keep5":65,"fill":70})
    );
    e.event(LIMITED_KEY, "50").await;
    e.save(&buckets(&share, 7500., json!({}))).await;
    let revised = e.share().await;
    near(&revised["external"]["other"], 7500.);
    // 4,000 of 11,500 credits account for 400/23 of the 50 observed points.
    near(&key(&revised, "rin")["used_pct"], 400. / 23.);
    e.event(LIMITED_KEY, "spend 400").await;
    e.event(KEY, "54").await;
    near(&key(&e.share().await, "rin")["used_pct"], 400. / 23. + 4.);
    e.save(&buckets(&share, 0., json!({}))).await;
    let cleared = e.share().await;
    assert!(cleared["external"].is_null());
    for field in [
        "keys",
        "unattributed_pct",
        "baseline_used_pct",
        "current_used_pct",
        "distributable_pct",
        "window_minutes",
    ] {
        assert_eq!(cleared[field], expected[field], "{field}: {cleared}");
    }
    assert_status(&e.status("rin").await, 54., 0., true);
    assert_cap(e.post(LIMITED_KEY, PRICED, "spend 400", "default").await).await;
    e.shutdown().await;
}

#[tokio::test]
async fn identical_put_does_not_redistribute_a_later_one_point_settlement() {
    let fixture = Fixture::new(50).await;
    let e = fixture.start().await;
    e.settle(4000, 50).await;
    let body = buckets(&e.share().await, 6000., json!({}));
    e.save(&body).await;
    e.event(ILLYA, "spend 50").await;
    e.event(KEY, "51").await;
    let before = e.share().await;
    near(&key(&before, "rin")["used_pct"], 20.);
    near(&key(&before, "illya")["used_pct"], 1.);
    e.save(&body).await;
    let after = e.share().await;
    for label in ["rin", "illya"] {
        near(
            &key(&after, label)["used_pct"],
            key(&before, label)["used_pct"].as_f64().unwrap(),
        );
    }
    near(&after["unattributed_pct"], 30.);
    e.shutdown().await;
}

#[tokio::test]
async fn external_only_key_can_reach_its_cap_and_be_released() {
    let fixture = Fixture::new(50).await;
    let e = fixture.start().await;
    e.settle(4000, 50).await;
    let original = e.share().await;
    assert_eq!(original["keys"].as_array().unwrap().len(), 1);
    assert_status(&e.status("illya").await, 0., 30., false);
    e.save(&buckets(&original, 0., json!({"illya":6000.})))
        .await;
    let share = e.share().await;
    near(&share["external"]["by_key"]["illya"], 6000.);
    near(&share["external"]["other"], 0.);
    assert!(share["external"]["as_of_ms"].as_i64().unwrap() > 0);
    near(&key(&share, "illya")["credits"], 0.);
    near(&key(&share, "illya")["used_pct"], 30.);
    near(&key(&share, "rin")["used_pct"], 20.);
    near(&share["unattributed_pct"], 0.);
    let status = e.status("illya").await;
    assert_status(&status, 30., 0., true);
    assert_eq!(status["share_anchors"]["unlock"], 31);
    assert_cap(e.post(ILLYA, PRICED, "spend 1", "default").await).await;
    e.save(&buckets(&original, 0., json!({}))).await;
    assert_eq!(e.share().await, original);
    e.event(ILLYA, "spend 1").await;
    e.shutdown().await;
}

fn assert_local(actual: &Value, expected: &Value) {
    for field in ["credits_used", "api_cost_usd", "requests", "over_credits"] {
        assert_eq!(
            actual[field], expected[field],
            "{field}: {actual} vs {expected}"
        );
    }
}

fn assert_fit(rows: &[Value; 2], native: &[Value; 2], remaining: f64) {
    for (row, original) in rows.iter().zip(native) {
        assert_local(row, original);
        near(&row["external_credits"], 6000.);
        near(&row["total_credits"], 6900.);
        near(&row["capacity_lo"], 6900.);
        assert!(row["capacity_hi"].is_null(), "{row}");
        assert_eq!(row["confidence"], "fallback");
        near(&row["capacity_credits"], 10000.);
        near(&row["remaining_credits"], remaining);
    }
}

#[tokio::test]
async fn restart_restores_mixed_buckets_and_saved_fit_until_the_next_cycle() {
    let fixture = Fixture::with_refresh(50, 80).await;
    let e = fixture.start().await;
    e.settle(900, 69).await;
    let body = buckets(&e.share().await, 4500., json!({"illya":1500.}));
    e.save(&body).await;
    refresh(e.addr).await;
    let before = e.share().await;
    near(&before["external"]["other"], 4500.);
    near(&before["external"]["by_key"]["illya"], 1500.);
    near(&key(&before, "rin")["used_pct"], 9.);
    near(&key(&before, "illya")["used_pct"], 15.);
    near(&before["unattributed_pct"], 56.);
    let estimates = e.estimates().await;
    for row in &estimates {
        near(&row["capacity_credits"], 10000.);
        near(&row["remaining_credits"], 2000.);
    }
    e.shutdown().await;

    let restarted = fixture.start().await;
    let restored = restarted.share().await;
    assert_eq!(restored["external"], before["external"]);
    assert_eq!(restored["keys"], before["keys"]);
    near(&restored["unattributed_pct"], 56.);
    assert_status(&restarted.status("rin").await, 9., 20., false);
    assert_fit(&restarted.estimates().await, &estimates, 2000.);
    restarted.event(KEY, "reset").await;
    let fresh = restarted.share().await;
    assert_ne!(fresh["resets_at_ms"], before["resets_at_ms"]);
    assert!(fresh["external"].is_null(), "{fresh}");
    assert_status(&restarted.status("illya").await, 0., 30., false);
    assert_eq!(
        code(
            put(restarted.addr, "a")
                .header("cookie", &restarted.cookie)
                .json(&body)
        )
        .await,
        409
    );
    restarted.shutdown().await;
}

#[tokio::test]
async fn weighted_pool_uses_the_corrected_capacity_of_only_the_edited_account() {
    let fixture = Fixture::new(50).await;
    let e = fixture.start().await;
    e.settle(4000, 50).await;
    let share = e.share().await;
    // Direct subsequent upstream traffic to B, then make both accounts routable.
    fixture.accounts.update(|accounts| {
        let mut b = accounts[0].clone();
        b.id = "b".into();
        b.chatgpt_account_id = Some("acct-b".into());
        accounts[0].disabled = true;
        accounts.push(b);
    });
    e.settle(1000, 25).await;
    fixture
        .accounts
        .update(|accounts| accounts[0].disabled = false);
    let before = e.status("rin").await;
    assert_eq!(before["pool_share"]["weighted"], true, "{before}");
    near(&before["pool_share"]["credits"]["budget"], 6000.);
    near(&before["pool_share"]["credits"]["used"], 5000.);
    e.save(&buckets(&share, 6000., json!({}))).await;
    let after = e.status("rin").await;
    assert_eq!(after["pool_share"]["weighted"], true);
    // A grows from 8k to 20k, B stays 4k. Half of each belongs to rin.
    near(&after["pool_share"]["credits"]["budget"], 12000.);
    near(&after["pool_share"]["credits"]["used"], 5000.);
    near(&after["pool_share"]["ratio"], 5. / 12.);
    assert_eq!(after["accounts"][1], before["accounts"][1]);
    e.shutdown().await;
}

#[tokio::test]
async fn five_points_above_a_nonzero_baseline_are_enough_to_fit() {
    let fixture = Fixture::new(50).await;
    let e = fixture.start().await;
    e.event(KEY, "20").await;
    e.event(LIMITED_KEY, "spend 100").await;
    e.event(KEY, "25").await;
    let native = e.estimates().await;
    for row in &native {
        near(&row["delta_pct"], 5.);
        near(&row["capacity_credits"], 2000.);
    }
    e.save(&buckets(&e.share().await, 400., json!({}))).await;
    for row in e.estimates().await {
        near(&row["capacity_credits"], 10000.);
        near(&row["remaining_credits"], 7500.);
    }
    e.shutdown().await;
}

async fn assert_lower_bound(e: &ReplayProxy, total: f64) {
    for row in e.estimates().await {
        near(&row["total_credits"], total);
        assert!(row["capacity_credits"].is_null(), "{row}");
        assert!(row["capacity_hi"].is_null(), "{row}");
        assert!(row["remaining_credits"].is_null(), "{row}");
        near(&row["capacity_lo"], total);
        assert_eq!(row["confidence"], "lower_only");
    }
}

#[tokio::test]
async fn full_window_first_save_and_replacement_discard_contradictory_capacity() {
    let fixture = Fixture::new(100).await;
    let e = fixture.start().await;
    e.settle(900, 50).await;
    e.event(LIMITED_KEY, "spend 200").await;
    e.event(KEY, "100").await;
    let share = e.share().await;
    for extra in [6000., 8000.] {
        e.save(&buckets(&share, extra, json!({}))).await;
        assert_lower_bound(&e, 1100. + extra).await;
    }
    e.shutdown().await;
}

async fn grow_past_fit_threshold(e: &ReplayProxy) -> Value {
    e.settle(400, 4).await;
    let body = buckets(&e.share().await, 6000., json!({}));
    e.save(&body).await;
    e.event(LIMITED_KEY, "spend 4600").await;
    e.event(KEY, "50").await;
    body
}

#[tokio::test]
async fn four_point_save_still_bounds_capacity_after_growth() {
    let fixture = Fixture::new(100).await;
    let e = fixture.start().await;
    grow_past_fit_threshold(&e).await;
    assert_lower_bound(&e, 11000.).await;
    e.shutdown().await;
}

#[tokio::test]
async fn identical_save_backfills_only_the_missing_fit_and_persists_it() {
    let fixture = Fixture::new(100).await;
    let e = fixture.start().await;
    let body = grow_past_fit_threshold(&e).await;
    let mut expected = e
        .router
        .cycle_share_baselines()
        .remove("a")
        .unwrap()
        .external
        .unwrap();
    assert!(expected.fit.is_none());
    expected.fit = Some(ciallopa_core::ExternalFit {
        local_credits: 5000.,
        delta_pct: 50.,
    });
    e.save(&body).await;
    assert_eq!(
        e.router.cycle_share_baselines()["a"].external.as_ref(),
        Some(&expected)
    );
    for row in e.estimates().await {
        near(&row["capacity_credits"], 22000.);
        near(&row["remaining_credits"], 11000.);
    }
    let generation = e.router.cycle_share_generation();
    e.save(&body).await;
    assert_eq!(e.router.cycle_share_generation(), generation);
    e.shutdown().await;
    let restored = fixture.start().await;
    assert_eq!(
        restored.router.cycle_share_baselines()["a"]
            .external
            .as_ref(),
        Some(&expected)
    );
    restored.shutdown().await;
}

async fn assert_interrupted_growth(e: &ReplayProxy) {
    e.flush().await;
    let share = e.share().await;
    near(&share["current_used_pct"], 10.);
    near(&key(&share, "rin")["used_pct"], 5.);
    e.save(&buckets(&share, 500., json!({}))).await;
    let adjusted = e.share().await;
    near(&key(&adjusted, "rin")["used_pct"], 5.);
    near(&adjusted["unattributed_pct"], 5.);
    assert_eq!(
        e.router.cycle_share_baselines()["a"].pending_attempt_id,
        None
    );
}

#[tokio::test]
async fn truncated_sse_releases_header_growth_before_external_save() {
    let fixture = Fixture::new(100).await;
    let e = fixture.start().await;
    e.settle(500, 5).await;
    let r = e.post(KEY, PRICED, "truncate", "default").await;
    let body = r.text().await.unwrap();
    assert!(
        body.contains("hello") && body.contains("response.failed"),
        "{body}"
    );
    assert_interrupted_growth(&e).await;
    e.shutdown().await;
}

#[tokio::test]
async fn interrupted_ws_turn_releases_growth_before_external_save() {
    let fixture = Fixture::new(100).await;
    let e = fixture.start().await;
    e.settle(500, 5).await;
    let mut ws = e.dial(KEY).await.unwrap();
    let output = super::ws_event(&mut ws, PRICED, "truncate", true).await;
    assert_eq!(output["delta"], "hello");
    drop(ws);
    assert_interrupted_growth(&e).await;
    e.shutdown().await;
}

#[tokio::test]
async fn restart_preserves_settlements_after_cumulative_small_corrections() {
    let fixture = Fixture::new(100).await;
    let e = fixture.start().await;
    e.event(KEY, "40").await;
    e.event(LIMITED_KEY, "spend 100").await;
    e.event(KEY, "41").await;
    e.save(&buckets(&e.share().await, 100., json!({}))).await;
    e.event(KEY, "37").await;
    e.event(KEY, "34").await;
    let before = e.share().await;
    near(&before["baseline_used_pct"], 40.);
    near(&before["current_used_pct"], 34.);
    near(&before["external"]["other"], 100.);
    near(&key(&before, "rin")["used_pct"], 0.5);
    e.shutdown().await;
    let restored = fixture.start().await;
    assert_eq!(restored.share().await, before);
    restored.shutdown().await;
}

async fn assert_no_fit(pct: u8, unpriced: bool) {
    let fixture = Fixture::new(50).await;
    let e = fixture.start().await;
    e.event(KEY, "0").await;
    e.event(LIMITED_KEY, "spend 900").await;
    if unpriced {
        // 500k output tokens at the fallback weight of 200/M make 100 of 1,000.
        e.model_event(LIMITED_KEY, "unknown-model", "spend 500")
            .await;
    }
    e.event(KEY, &pct.to_string()).await;
    let native = e.estimates().await;
    for row in &native {
        near(&row["credits_used"], 900.);
        assert!(row["capacity_credits"].is_null(), "{row}");
        if unpriced {
            assert_eq!(row["confidence"], "unpriced");
        }
    }
    e.save(&buckets(&e.share().await, 6000., json!({}))).await;
    for (row, original) in e.estimates().await.iter().zip(&native) {
        assert_local(row, original);
        near(&row["external_credits"], 6000.);
        near(&row["total_credits"], 6900.);
        assert!(row["capacity_credits"].is_null(), "{row}");
    }
    e.shutdown().await;
}

#[tokio::test]
async fn external_credits_cannot_fit_a_four_point_span() {
    assert_no_fit(4, false).await;
}

#[tokio::test]
async fn external_credits_cannot_fit_a_full_window() {
    assert_no_fit(100, false).await;
}

#[tokio::test]
async fn external_credits_cannot_dilute_ten_percent_unpriced_usage() {
    assert_no_fit(50, true).await;
}
