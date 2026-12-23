//! Local demo for the /ui page: deterministic synthetic usage (two instances, XSS-looking names,
//! API keys `dev` and `dev-test` for exact drill-down, every error source, `key_account_cap`,
//! `image_output_missing` and native image rows with a token split), mock subscriptions with quota
//! windows, reset cards, a cycle history, cooling accounts (account-wide, one model, image
//! endpoints only), and live runtime counters. No provider traffic.
//! Management users (synthetic passwords, printed on startup): `demo-root` (root), `demo-admin`
//! (admin) and `demo-viewer` (viewer). `UI_DEMO_UNCLAIMED=1` seeds no users, so `/ui` opens the
//! first-run setup form.
//! `cargo run --example ui_demo -- 127.0.0.1:8399 [new-data-dir]`
#![allow(clippy::unwrap_used)]
use ciallopa::users::Role;
use ciallopa_core::{Config, Router};
use ciallopa_forward::AppState;
use ciallopa_usage::{now_ms, ErrorDetail, Observation, QuotaObs, Record, Recorder, Transport};
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

pub const DEMO_KEY: &str = "sk-demo-0123456789abcdef";
/// Synthetic management users of the demo: (username, role, password).
pub const DEMO_USERS: [(&str, Role, &str); 3] = [
    ("demo-root", Role::Root, "Demo-root-pass-1"),
    ("demo-admin", Role::Admin, "Demo-admin-pass-1"),
    ("demo-viewer", Role::Viewer, "Demo-viewer-pass-1"),
];
const EVIL: &str = "<img src=x onerror=\"window.__xss=1\">";
const MIN: i64 = 60_000;
const HOUR: i64 = 3_600_000;
const RETIRED: &str = "gpt-5.4-retired";
const DAY: i64 = 86_400_000;

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let listen = args.get(1).cloned().unwrap_or("127.0.0.1:8399".into());
    let tmp = args.get(2).is_none().then(|| {
        tempfile::Builder::new()
            .prefix("ciallopa-ui-demo-")
            .tempdir()
            .unwrap()
    });
    let dir = match args.get(2) {
        Some(path) => {
            let dir = std::path::PathBuf::from(path);
            if let Err(err) = std::fs::create_dir(&dir) {
                eprintln!("Cannot create demo directory {path} (must not already exist): {err}");
                std::process::exit(1);
            }
            dir
        }
        None => tmp.as_ref().unwrap().path().to_path_buf(),
    };
    println!("ui demo data: {}", dir.display());
    let auths = dir.join("auths");
    std::fs::create_dir(&auths).unwrap();
    for (id, extra) in [
        ("alice", json!({"plan_type": "plus"})),
        ("bob", json!({"plan_type": "pro"})),
        ("carol", json!({"needs_relogin": true, "disabled": true})),
        ("evil", json!({"email": EVIL})),
        ("dave", json!({"plan_type": "team"})),
        ("erin", json!({"plan_type": "plus", "disabled": true})),
        ("frank", json!({"plan_type": "free"})),
    ] {
        let mut v = json!({"type": "codex", "access_token": "x", "refresh_token": "y",
            "expired": "2999-01-01T00:00:00Z", "email": format!("{id}@example.com"),
            "account_id": format!("acct-demo-{id}")});
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        ciallopa_auth::file::write_auth_file(&auths, id, &v).unwrap();
    }
    let fake_up = fake_upstream().await;
    let cfg_text = format!(
        "listen = \"{listen}\"\nupstream = \"http://{fake_up}/backend-api\"\ninstance_id = \"demo-vps\"\n\
         auth_dir = \"{}\"\n\
         [[api_keys]]\nlabel = \"laptop\"\nkey = \"{DEMO_KEY}\"\n\
         [[api_keys]]\nlabel = \"dev\"\nkey = \"sk-demo-dev-0123456789\"\nquota_share_percent = 25\n\
         [[api_keys]]\nlabel = \"dev-test\"\nkey = \"sk-demo-devtest-0123456789\"\n\
         allowed_accounts = [\"alice\", \"erin\", \"gone-sub\"]\n\
         [[api_keys]]\nlabel = \"{}\"\nkey = \"sk-demo-evil-0123456789\"\n\
         [usage]\npath = \"{}\"\nprices = \"{}\"\nretention_days = 0\n\
         [ui]\nusers_path = \"{}\"\nreset_credits_refresh_mins = 0\n",
        auths.display(),
        EVIL.replace('"', "\\\""),
        dir.join("usage.db").display(),
        dir.join("prices.toml").display(),
        dir.join("users.db").display(),
    );
    let cfg_path = dir.join("config.toml");
    std::fs::write(&cfg_path, cfg_text).unwrap();
    let cfg = Config::load(&cfg_path).unwrap();
    let rec = Recorder::open_as(&cfg.usage, &cfg.instance_id).unwrap();
    // A second proxy instance writing to the same log.
    let rec2 = Recorder::open_as(&cfg.usage, "home-nas").unwrap();
    // gpt-6-luna stays unpriced, so the pages show the unpriced-model hint.
    let prices =
        "[[model]]\nmodel = \"gpt-5.5\"\nin = 5.0\ncache = 0.5\nout = 30.0\nfast_x = 2.5\n\
         [[model]]\nmodel = \"gpt-5.6-sol\"\nin = 4.0\ncache = 0.4\nwrite = 5.0\nout = 20.0\n\
         [[model]]\nmodel = \"gpt-5.6-terra\"\nin = 2.0\ncache = 0.2\nwrite = 2.5\nout = 12.0\n";
    std::fs::write(dir.join("prices.toml"), prices).unwrap();
    rec.set_prices(ciallopa_usage::PriceTable::parse(prices).unwrap());

    let now = now_ms();
    traffic(&rec, &rec2, now);
    stale_quota(&rec2, now);
    special_rows(&rec, now);
    error_code_rows(&rec, now);
    alice_history(&rec, now);
    bob_history(&rec, now);
    let router = Arc::new(ciallopa_routing::CpaRouter::new(cfg.routing.clone()));
    // Anchor each current weekly cycle so startup replays its demo traffic by key.
    for (id, days_ago) in [("alice", 6), ("bob", 5)] {
        let start = UNIX_EPOCH + Duration::from_millis((now - days_ago * DAY) as u64);
        router.reset_account_quota(&id.into(), start);
    }
    rec.track_cycle_share_baselines(router.clone());
    rec.flush_blocking().unwrap();
    rec2.flush_blocking().unwrap();
    drop(rec2);
    let state = AppState {
        usage: Some(rec),
        accounts: Arc::new(
            ciallopa_auth::FileAccountStore::open(cfg.auth_dir.clone())
                .await
                .unwrap(),
        ),
        router,
        upstream: Arc::new(ciallopa_upstream::UpstreamClient::new(&cfg).unwrap()),
        config: Arc::new(cfg.into()),
        egress: Default::default(),
    };
    ciallopa::hydrate_cycle_shares(&state).await;
    // bob is cooling (usage limit, 25 min), so the accounts page shows the cooldown.
    state.router.report(
        &Default::default(),
        &"bob".to_string(),
        &ciallopa_core::types::Outcome::RateLimited {
            retry_after: Some(Duration::from_secs(25 * 60)),
            usage_limit: true,
            quota: None,
        },
    );
    // Frank stays normal while this model is cooling.
    state.router.report(
        &ciallopa_core::types::RouteRequest {
            model: "gpt-5.6-sol".into(),
            ..Default::default()
        },
        &"frank".to_string(),
        &ciallopa_core::types::Outcome::ModelUnsupported { retry_after: None },
    );
    // Dave stays normal for text while the image endpoints cool down (20 min).
    state.router.report(
        &ciallopa_core::types::RouteRequest {
            images: true,
            ..Default::default()
        },
        &"dave".to_string(),
        &ciallopa_core::types::Outcome::ImageRateLimited {
            retry_after: Some(Duration::from_secs(20 * 60)),
        },
    );
    // Runtime counters: two held requests, one held WebSocket, one refusal of each kind that the
    // admission limits produce (synthetic load, never forwarded).
    let drain = state.upstream.drain.clone();
    let held = (
        [drain.admit(0).unwrap(), drain.admit(0).unwrap()],
        drain.ws_slot(0).unwrap(),
    );
    let _ = (drain.admit(1).is_err(), drain.ws_slot(1).is_err());
    let settings = ciallopa::settings::Settings::new(state, Some(cfg_path), None);
    let unclaimed = std::env::var_os("UI_DEMO_UNCLAIMED").is_some_and(|v| v == "1");
    if !unclaimed {
        let users = settings.users.get().unwrap();
        for (name, role, password) in DEMO_USERS {
            let hash = ciallopa::users::hash_password(password.into()).await;
            users.insert(name, role, &hash).unwrap();
            println!(
                "ui demo user: {name} ({}) password {password}",
                role.as_str()
            );
        }
    }
    let ln = tokio::net::TcpListener::bind(&listen).await.unwrap();
    println!("ui demo on http://{listen}/ui (fake upstream {fake_up})");
    let warm = listen.clone();
    tokio::spawn(async move {
        if unclaimed {
            return;
        }
        // The account list loads asynchronously: ask for the reset cards twice, as root.
        let http = reqwest::Client::builder()
            .cookie_store(true)
            .build()
            .unwrap();
        let (name, _, password) = DEMO_USERS[0];
        let _ = http
            .post(format!("http://{warm}/admin/v1/session/login"))
            .json(&json!({"username": name, "password": password}))
            .send()
            .await;
        for ms in [300, 1500] {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            let _ = http
                .post(format!("http://{warm}/usage/v1/reset-credits/refresh"))
                .json(&json!({}))
                .send()
                .await;
        }
    });
    axum::serve(ln, ciallopa::build_app_with(settings))
        .await
        .unwrap();
    drop(held);
}

/// Deterministic xorshift, so every run shows the same mix relative to now.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[(self.next() % items.len() as u64) as usize]
    }
}

fn ok_tokens(r: &mut Record, input: i64, output: i64, ttft: u32) {
    r.input_tokens = Some(input);
    r.cached_tokens = Some(input * 6 / 10);
    r.output_tokens = Some(output);
    r.reasoning_tokens = Some(output / 4);
    r.ttft_ms = Some(ttft);
}

fn detail(message: &str, body: &str) -> Option<Box<ErrorDetail>> {
    let mut d = ErrorDetail {
        message: Some(message.into()),
        ..Default::default()
    };
    if !body.is_empty() {
        d.set_body(body.as_bytes());
    }
    Some(Box::new(d))
}

/// 14 days of traffic: four models, four users (`dev` and `dev-test` share a prefix), both
/// instances, every failure class, Fast / Flex tiers, retries, switches and Codex sessions.
fn traffic(rec: &Recorder, rec2: &Recorder, now: i64) {
    let mut rng = Rng(7);
    let models = ["gpt-5.5", "gpt-5.6-terra", "gpt-5.6-sol", "gpt-6-luna"];
    let keys = ["laptop", "laptop", "dev", "dev-test"];
    let n = 1400i64;
    for i in 0..n {
        let ts = now - 14 * DAY + i * (14 * DAY / n) + (rng.next() % 60_000) as i64;
        let rr = [rec2, rec, rec, rec][(rng.next() % 4) as usize];
        let transport = if i % 3 == 0 {
            Transport::Ws
        } else {
            Transport::Sse
        };
        let mut r = Record::new(rr.ids.next_at(ts), transport, "responses");
        let account = rng.pick(&["alice", "bob"]);
        r.account = Some(if i == n - 20 { "evil" } else { account }.into());
        r.model = Some(if i == n - 21 { EVIL } else { rng.pick(&models) }.into());
        r.key = Some(if i == n - 22 { EVIL } else { rng.pick(&keys) }.into());
        r.effort = Some(rng.pick(&["low", "medium", "high"]).into());
        r.status = 200;
        if rng.next().is_multiple_of(9) {
            r.retries = 1;
        }
        if rng.next().is_multiple_of(13) {
            r.switches = 1;
            r.first_account = Some(if account == "alice" { "bob" } else { "alice" }.into());
        }
        match (rng.next().is_multiple_of(14)).then(|| rng.next() % 6) {
            Some(kind) => {
                let (code, src, status) = [
                    ("usage_limit_reached", "upstream", 429),
                    ("rate_limit_exceeded", "upstream", 429),
                    ("server_error", "upstream", 502),
                    ("timeout_connect", "network", 504),
                    ("stream_truncated", "stream", 200),
                    ("all_cooling", "local", 503),
                ][kind as usize];
                r.error = Some(code.into());
                r.err_source = Some(src);
                r.status = status;
                if src == "upstream" {
                    r.upstream_status = Some(status);
                    let body = json!({"error": {"type": code,
                        "message": format!("upstream failed for demo@example.com {EVIL}"),
                        "debug": "Authorization: Bearer sk-demo-FAKEFAKEFAKEFAKEFAKE"},
                        "refresh_token": "rt_FAKEFAKEFAKEFAKEFAKEFAKE"});
                    let mut d = ErrorDetail::default();
                    d.add_header("content-type", "application/json");
                    d.add_header("x-request-id", "req_7f3a9c21e0b44d18");
                    d.add_header("retry-after", "120");
                    d.set_body(body.to_string().as_bytes());
                    r.detail = Some(Box::new(d));
                }
            }
            None => {
                let input = 2_000 + (rng.next() % 60_000) as i64;
                ok_tokens(
                    &mut r,
                    input,
                    100 + (rng.next() % 3_000) as i64,
                    300 + (rng.next() % 2_500) as u32,
                );
            }
        }
        r.duration_ms = r.ttft_ms.unwrap_or(500) + (rng.next() % 20_000) as u32;
        r.resp_model = r.model.clone();
        r.resp_effort = r.effort.clone();
        r.service_tier = Some("default".into());
        match rng.next() % 10 {
            0 => {
                r.req_tier = Some("priority".into());
                r.service_tier = Some("priority".into());
            }
            1 => r.req_tier = Some("priority".into()),
            2 => {
                r.req_tier = Some("flex".into());
                r.service_tier = Some("flex".into());
            }
            _ => {}
        }
        if i % 17 != 5 {
            let s = i / 12;
            r.thread_id = Some(format!(
                "019a2b3c-{:04x}-7000-8000-{:012x}",
                s % 0xffff,
                s * 7919
            ));
            r.turn_id = Some(format!("turn-{:04}", i % 12 + 1));
        }
        rr.record(r);
    }
    // Seen only 10 days ago: time-scoped 筛选 candidates omit it under 24h and list it under 30d.
    // `next_at` never goes back in time; a high sequence never collides with traffic ids.
    let id = ((now - 10 * DAY) << ciallopa_usage::SEQ_BITS) | 0xB_0000;
    let mut r = Record::new(id, Transport::Sse, "responses");
    r.account = Some("alice".into());
    r.model = Some(RETIRED.into());
    r.key = Some("laptop".into());
    r.status = 200;
    rec.record(r);
}

/// Quota snapshots of accounts the other instance saw hours ago (dave, erin) and frank's free plan.
fn stale_quota(rec2: &Recorder, now: i64) {
    for (who, hours, p, s, plan) in [
        ("dave", 3, 12.0, 41.0, "team"),
        ("erin", 26, 100.0, 64.0, "plus"),
    ] {
        let at = now - hours * HOUR;
        let mut r = Record::new(rec2.ids.next_at(at), Transport::Sse, "responses");
        r.status = 200;
        r.model = Some("gpt-5.6-terra".into());
        r.key = Some("laptop".into());
        r.account = Some(who.into());
        ok_tokens(&mut r, 9_000, 800, 900);
        r.duration_ms = 6_000;
        r.quota = Some(QuotaObs {
            plan: Some(plan.into()),
            p_pct: Some(p),
            p_reset: Some(at / 1000 + 2 * 3600),
            p_window_min: Some(300),
            s_pct: Some(s),
            s_reset: Some(now / 1000 + 2 * 86400),
            s_window_min: Some(10080),
            ..Default::default()
        });
        rec2.record(r);
    }
    let at = now - 10 * MIN;
    let mut r = Record::new(rec2.ids.next_at(at), Transport::Sse, "responses");
    r.status = 200;
    r.model = Some("gpt-5.6-terra".into());
    r.key = Some("laptop".into());
    r.account = Some("frank".into());
    r.duration_ms = 3_000;
    let mut q = QuotaObs {
        plan: Some("free".into()),
        p_pct: Some(17.0),
        p_reset: Some(now / 1000 + 27 * 86400),
        p_window_min: Some(43200),
        ..Default::default()
    };
    q.set_credits(Some(true), Some(true), None, None, None);
    r.quota = Some(q);
    rec2.record(r);
}

fn mk(rec: &Recorder, at: i64, transport: Transport, endpoint: &'static str) -> Record {
    let mut r = Record::new(rec.ids.next_at(at), transport, endpoint);
    r.account = Some("alice".into());
    r.model = Some("gpt-5.6-terra".into());
    r.resp_model = r.model.clone();
    r.effort = Some("high".into());
    r.resp_effort = r.effort.clone();
    r.key = Some("laptop".into());
    r.service_tier = Some("default".into());
    r.status = 200;
    r.duration_ms = 6_000;
    r
}

/// The newest rows: a prewarm, a rescued switch with an attempt chain, local / network / stream /
/// client failures, an incomplete answer, observation timings, and per-user cap refusals.
fn special_rows(rec: &Recorder, now: i64) {
    let mut r = mk(rec, now - 30_000, Transport::Ws, "prewarm");
    r.input_tokens = Some(18_000);
    r.cached_tokens = Some(17_500);
    r.output_tokens = Some(0);
    r.duration_ms = 420;
    rec.record(r);
    let mut r = mk(rec, now - 60_000, Transport::Sse, "responses");
    ok_tokens(&mut r, 24_000, 1_200, 2_400);
    r.first_account = Some("bob".into());
    r.switches = 1;
    r.detail = Some(Box::new(ErrorDetail {
        attempts: Some(json!([
            {"account":"bob","t_ms":0,"kind":"stream","code":"server_is_overloaded","action":"switch",
             "body":"{\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"server_is_overloaded\"}}}"},
            {"account":"alice","t_ms":640,"kind":"http","status":200,"action":"ok"}
        ])),
        ..Default::default()
    }));
    rec.record(r);
    let mut r = mk(rec, now - 90_000, Transport::Sse, "responses");
    r.account = None;
    r.status = 503;
    r.error = Some("no_account".into());
    r.err_source = Some("local");
    r.duration_ms = 3;
    r.detail = detail("no usable account (1 needs relogin, 1 disabled)", "");
    rec.record(r);
    let mut r = mk(rec, now - 120_000, Transport::Sse, "responses");
    r.status = 504;
    r.error = Some("timeout_connect".into());
    r.err_source = Some("network");
    r.retries = 1;
    r.duration_ms = 30_050;
    r.detail = Some(Box::new(ErrorDetail {
        message: Some("connect timeout 30s".into()),
        attempts: Some(json!([
            {"account":"alice","t_ms":0,"kind":"transport","code":"timeout_connect","action":"switch"},
            {"account":"bob","t_ms":15020,"kind":"transport","code":"timeout_connect","action":"stop"}
        ])),
        ..Default::default()
    }));
    rec.record(r);
    let mut r = mk(rec, now - 150_000, Transport::Sse, "responses");
    ok_tokens(&mut r, 24_000, 1_200, 2_400);
    r.error = Some("stream_truncated".into());
    r.err_source = Some("stream");
    r.detail = detail("upstream stream ended without a terminal event", "");
    rec.record(r);
    let mut r = mk(rec, now - 180_000, Transport::Sse, "responses");
    r.error = Some("client_closed".into());
    r.err_source = Some("client");
    r.ttft_ms = Some(1_900);
    rec.record(r);
    let mut r = mk(rec, now - 210_000, Transport::Sse, "responses");
    ok_tokens(&mut r, 24_000, 1_200, 2_400);
    r.incomplete = Some("max_output_tokens".into());
    rec.record(r);
    // Downstream observation timings (thread demo-obs-thread).
    for (dt, transport, turn, gone) in [
        (240_000, Transport::Sse, "sse-normal", false),
        (270_000, Transport::Ws, "ws-normal", false),
        (300_000, Transport::Sse, "client-gone", true),
    ] {
        let mut r = mk(rec, now - dt, transport, "responses");
        ok_tokens(&mut r, 12_000, 600, 900);
        r.duration_ms = 4_200;
        r.thread_id = Some("demo-obs-thread".into());
        r.turn_id = Some(format!("demo-obs-{turn}"));
        if gone {
            r.error = Some("client_closed".into());
            r.err_source = Some("client");
            r.output_tokens = None;
        }
        r.obs = Some(Box::new(Observation {
            prep_ms: Some(8),
            cred_ms: Some(2),
            hold_ms: Some(1),
            headers_at_ms: Some(125),
            send_to_headers_ms: Some(117),
            response_id: Some(format!("resp_demo_{turn}")),
            upstream_request_id: Some(format!("req-demo-{turn}")),
            down_incomplete: Some(gone),
        }));
        rec.record(r);
    }
    // User `dev` reached its 25% share: refused before an account was chosen.
    for k in 0..3 {
        let mut r = mk(rec, now - (40 + k * 15) * MIN, Transport::Sse, "responses");
        r.key = Some("dev".into());
        r.account = None;
        r.status = 429;
        r.error = Some("key_account_cap".into());
        r.err_source = Some("local");
        r.duration_ms = 2;
        rec.record(r);
    }
}

/// One recent row per error code whose wording matters, so the request list shows them together.
fn error_code_rows(rec: &Recorder, now: i64) {
    const FAILED: &str = r#"{"type":"response.failed","response":{"status":"failed","error":{"code":"context_length_exceeded"}}}"#;
    let rows = [
        (
            "response_failed",
            "stream",
            Transport::Sse,
            "Your input exceeds the context window.",
            FAILED,
        ),
        (
            "websocket_connection_limit_reached",
            "stream",
            Transport::Ws,
            "Connection limit (60 minutes).",
            "",
        ),
        (
            "upstream_ws_close",
            "stream",
            Transport::Ws,
            "upstream websocket closed mid-turn (1011)",
            "",
        ),
        (
            "idle_timeout",
            "network",
            Transport::Sse,
            "upstream stream idle timeout",
            "",
        ),
        (
            "preparation_timeout",
            "local",
            Transport::Sse,
            "preparation budget exhausted",
            "",
        ),
        (
            "invalid_request_error",
            "upstream",
            Transport::Sse,
            "Invalid value for 'reasoning.effort'.",
            "",
        ),
        (
            "image_output_missing",
            "stream",
            Transport::Http,
            "upstream finished without an image",
            "",
        ),
    ];
    // Ids only grow, so these come first: the newest row stays an error with a detail.
    image_rows(rec, now - (rows.len() as i64 + 1) * 1_000);
    for (k, (code, src, transport, msg, body)) in rows.into_iter().enumerate() {
        let image = code == "image_output_missing";
        let mut r = mk(
            rec,
            now - (k as i64 + 1) * 1_000,
            transport,
            if image { "images" } else { "responses" },
        );
        if image {
            r.model = Some("gpt-image-2".into());
            r.resp_model = r.model.clone();
            r.key = Some("dev-test".into());
            r.status = 502;
        }
        if src == "upstream" {
            r.status = 400;
            r.upstream_status = Some(400);
        }
        r.error = Some(code.into());
        r.err_source = Some(src);
        r.detail = detail(msg, body);
        rec.record(r);
    }
}

/// Two native image generations by `dev-test`: one with a known token split (priced by the
/// built-in image rates) and one whose split is unknown (unpriced).
fn image_rows(rec: &Recorder, at: i64) {
    use ciallopa_usage::{ImageModalityState, ImageTokens, ImageUsage};
    for (k, state) in [
        ImageModalityState::Known,
        ImageModalityState::UnknownModality,
    ]
    .into_iter()
    .enumerate()
    {
        let mut r = mk(rec, at - k as i64 * 1_000, Transport::Http, "images");
        r.model = Some("gpt-image-2".into());
        r.resp_model = r.model.clone();
        r.effort = None;
        r.resp_effort = None;
        r.key = Some("dev-test".into());
        r.duration_ms = 38_000;
        r.input_tokens = Some(1_500);
        r.cached_tokens = Some(300);
        r.output_tokens = Some(4_160);
        r.image_usage = Some(ImageUsage {
            state,
            tokens: ImageTokens {
                img_in: Some(1_000),
                img_cached: (state == ImageModalityState::Known).then_some(200),
                img_out: Some(4_160),
            },
        });
        rec.record(r);
    }
}

fn hist_id(seq: &mut i64, ms: i64) -> i64 {
    *seq += 1;
    (ms << ciallopa_usage::SEQ_BITS) | (0xC_0000 + *seq)
}

fn seed_card(path: &std::path::Path, account: &str, key: &str, at_ms: i64) {
    rusqlite::Connection::open(path)
        .unwrap()
        .execute(
            "INSERT INTO reset_consume(account, credit_id, redeem_request_id, key, instance, \
             started_ms, finished_ms, status, http_status, code) \
             VALUES (?1, ?2, ?3, ?4, 'demo-vps', ?5, ?6, 'done', 200, 'reset')",
            rusqlite::params![
                account,
                format!("demo-credit-{at_ms}"),
                format!("rr-{at_ms}"),
                key,
                at_ms - 2_000,
                at_ms
            ],
        )
        .unwrap();
}

/// One quota snapshot row (history ids use a high sequence so they never collide with traffic).
fn snap(rec: &Recorder, seq: &mut i64, account: &str, ms: i64, q: QuotaObs, tokens: i64) {
    let mut r = Record::new(hist_id(seq, ms), Transport::Sse, "responses");
    r.account = Some(account.into());
    r.model = Some("gpt-5.6-sol".into());
    r.status = 200;
    r.key = Some("laptop".into());
    r.input_tokens = Some(tokens);
    r.output_tokens = Some(tokens / 40);
    r.cached_tokens = Some(0);
    r.duration_ms = 4_000;
    r.quota = Some(q);
    rec.record(r);
}

/// alice (plus): 5-hour cycles closed naturally, early, by a manual card and an automatic card,
/// plus the open cycle; the weekly window keeps growing.
fn alice_history(rec: &Recorder, now: i64) {
    rec.flush_blocking().unwrap();
    let mut seq = 0i64;
    let s_reset = (now + 3 * DAY) / 1000;
    let mut cards = 3i64;
    let q = |p: f64, p_reset: i64, s: f64, cards: i64| {
        let mut q = QuotaObs {
            plan: Some("plus".into()),
            p_pct: Some(p),
            p_reset: Some(p_reset),
            p_window_min: Some(300),
            s_pct: Some(s),
            s_reset: Some(s_reset),
            s_window_min: Some(10_080),
            cards: Some(cards),
            ..Default::default()
        };
        q.set_credits(Some(false), Some(false), Some(0.0), None, None);
        q
    };
    for (k, (days, kind)) in [
        (13, "natural"),
        (11, "early_reset"),
        (9, "manual_card"),
        (7, "auto_card"),
        (4, "natural"),
        (2, "early_reset"),
    ]
    .into_iter()
    .enumerate()
    {
        let close = now - days * DAY;
        match kind {
            "manual_card" => seed_card(rec.path(), "alice", "laptop", close),
            "auto_card" => seed_card(rec.path(), "alice", "(auto)", close),
            _ => {}
        }
        let old_reset = if kind == "natural" {
            close / 1000 - 60
        } else {
            close / 1000 + 2 * 3600
        };
        let s = 5.0 + k as f64 * 6.0;
        for (ago, pct) in [
            (3 * HOUR, 12.0),
            (2 * HOUR, 30.0),
            (HOUR, 52.0),
            (20 * MIN, 72.0),
        ] {
            snap(
                rec,
                &mut seq,
                "alice",
                close - ago,
                q(pct, old_reset, s, cards),
                80_000,
            );
        }
        if kind.ends_with("_card") {
            cards -= 1;
        }
        snap(
            rec,
            &mut seq,
            "alice",
            close,
            q(2.0, close / 1000 + 300 * 60, s + 1.0, cards),
            80_000,
        );
    }
    let open = now / 1000 + 3 * 3600;
    for (ago, pct, s) in [
        (3 * HOUR, 15.0, 36.0),
        (2 * HOUR, 32.0, 38.0),
        (HOUR, 48.0, 40.0),
        (20 * MIN, 62.0, 42.0),
    ] {
        snap(
            rec,
            &mut seq,
            "alice",
            now - ago,
            q(pct, open, s, cards),
            80_000,
        );
    }
}

/// bob (pro): one weekly window, sent in the primary slot; snapshots every 8 hours for 20 days
/// with a purchased-credit balance that shrinks over time.
fn bob_history(rec: &Recorder, now: i64) {
    rec.flush_blocking().unwrap();
    let week = 7 * DAY;
    let mut seq = 0x8000i64;
    let mut reset = now - 13 * DAY;
    let mut t = reset - week + HOUR;
    while t < now - HOUR {
        if t >= reset {
            reset += week;
        }
        let into = (t - (reset - week)) as f64 / week as f64;
        let mut q = QuotaObs {
            plan: Some("pro".into()),
            p_pct: Some((into * 90.0).floor()),
            p_reset: Some(reset / 1000),
            p_window_min: Some(10_080),
            cards: Some(3),
            ..Default::default()
        };
        let balance = 812.5 + ((now - t) / DAY) as f64 * 25.0;
        q.set_credits(Some(true), Some(false), Some(balance), Some(false), None);
        snap(rec, &mut seq, "bob", t, q, 600_000);
        t += 8 * HOUR;
    }
}

/// Fake chatgpt.com reset-credit and usage endpoints (never the real upstream): per-account card
/// lists where consume marks a card redeemed; `evil` answers errors.
async fn fake_upstream() -> std::net::SocketAddr {
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::{get, post};
    use axum::Json;
    use serde_json::Value;
    use std::collections::HashMap;
    use std::sync::Mutex;
    type Cards = Arc<Mutex<HashMap<String, Vec<Value>>>>;
    fn who(h: &HeaderMap) -> String {
        h.get("chatgpt-account-id")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string()
    }
    fn at(hours: i64) -> String {
        let secs = now_ms() / 1000 + hours * 3600;
        let t = chrono::DateTime::from_timestamp(secs, 0).unwrap();
        t.format("%Y-%m-%dT%H:%M:%SZ").to_string()
    }
    /// (title, status, granted days ago, expires in hours)
    fn start(w: &str) -> Vec<Value> {
        let spec: &[(Option<&str>, &str, i64, Option<i64>)] = if w.ends_with("alice") {
            &[
                (Some("Plus 月度重置"), "available", 20, Some(10 * 24)),
                (None, "available", 3, Some(6)),
                (Some("活动赠送"), "available", 1, None),
                (Some("上月重置"), "redeemed", 40, Some(-48)),
            ]
        } else if w.ends_with("dave") {
            &[(None, "available", 2, Some(5 * 24))]
        } else if w.ends_with("erin") {
            &[(Some("Plus 月度重置"), "available", 9, Some(20))]
        } else {
            &[]
        };
        spec.iter()
            .enumerate()
            .map(|(i, (title, st, granted, expires))| {
                let mut v = json!({"id": format!("rc_demo_{i}"), "reset_type": "rate_limit",
                    "status": st, "granted_at": at(-granted * 24)});
                if let Some(t) = title {
                    v["title"] = json!(t);
                }
                if let Some(e) = expires {
                    v["expires_at"] = json!(at(*e));
                }
                v
            })
            .collect()
    }
    let list = |State(c): State<Cards>, h: HeaderMap| async move {
        let w = who(&h);
        if w.ends_with("evil") {
            return Err((StatusCode::INTERNAL_SERVER_ERROR, "demo upstream error"));
        }
        let mut m = c.lock().unwrap();
        let v = m.entry(w.clone()).or_insert_with(|| start(&w)).clone();
        let n = v.iter().filter(|c| c["status"] == "available").count();
        Ok(Json(json!({"available_count": n, "credits": v})))
    };
    let consume = |State(c): State<Cards>, h: HeaderMap, Json(b): Json<Value>| async move {
        let w = who(&h);
        let mut m = c.lock().unwrap();
        let v = m.entry(w.clone()).or_insert_with(|| start(&w));
        let want = b
            .get("credit_id")
            .and_then(Value::as_str)
            .map(str::to_string);
        let hit = v
            .iter_mut()
            .filter(|c| c["status"] == "available")
            .filter(|c| want.as_deref().is_none_or(|id| c["id"] == id))
            .min_by_key(|c| c["expires_at"].as_str().unwrap_or("9999").to_string());
        match hit {
            Some(c) => {
                c["status"] = json!("redeemed");
                Json(json!({"code": "reset", "windows_reset": 2}))
            }
            None => Json(json!({"code": "no_credit", "windows_reset": 0})),
        }
    };
    let usage = |h: HeaderMap| async move {
        let now = now_ms() / 1000;
        let w = |pct: f64, secs: i64, left: i64| {
            json!({"used_percent": pct,
            "limit_window_seconds": secs, "reset_after_seconds": left, "reset_at": now + left})
        };
        let who = who(&h);
        if who.ends_with("evil") {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": "demo quota refresh failure"})),
            )
                .into_response();
        }
        Json(if who.ends_with("frank") {
            json!({"plan_type": "free", "rate_limit": {"allowed": true, "limit_reached": false,
                "primary_window": w(3.0, 2_592_000, 27 * 86_400), "secondary_window": null}})
        } else if who.ends_with("bob") {
            json!({"plan_type": "pro", "rate_limit": {"allowed": false, "limit_reached": true,
                "primary_window": w(100.0, 604_800, 4 * 86_400), "secondary_window": null},
                "rate_limit_reset_credits": {"available_count": 3}})
        } else {
            json!({"plan_type": "plus", "rate_limit": {"allowed": true, "limit_reached": false,
                "primary_window": w(12.0, 18_000, 2 * 3600), "secondary_window": w(40.0, 604_800, 3 * 86_400)}})
        })
        .into_response()
    };
    let app = axum::Router::new()
        .route("/backend-api/wham/rate-limit-reset-credits", get(list))
        .route(
            "/backend-api/wham/rate-limit-reset-credits/consume",
            post(consume),
        )
        .route("/backend-api/wham/usage", get(usage))
        .with_state(Cards::default());
    let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a = ln.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(ln, app).await.unwrap() });
    a
}
