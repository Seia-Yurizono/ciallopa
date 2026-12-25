//! `without pool_meter` (I6, a product decision): a client of the pool sees a used-up meter, or a
//! reset time, only when it is true of the pool. Dropping the fields and reporting pool values
//! both pass; the raw values of one account do not. A pool of one, or a key that may use only one
//! account, is that account: its raw values must stay.
use super::fixture::*;
use axum::http::HeaderMap;
use ciallopa_core::Router as _;
use serde_json::{json, Map, Value};
use std::time::SystemTime;

/// `a` serves from purchased credits with a used-up window. Its resets are far from those of `b`.
/// The upstream flags only the first as `limit_reached`; the percentage tells the second.
const USED_UP: [Meter; 2] = [
    Meter {
        primary: (100, FIVE_HOURS),
        secondary: (60, 6 * DAY),
    },
    Meter {
        primary: (40, FIVE_HOURS),
        secondary: (100, 6 * DAY),
    },
];
/// `b` has quota left in both windows.
const B: Meter = Meter {
    primary: (10, 2 * HOUR),
    secondary: (20, 3 * DAY),
};
fn flagged(meter: &Meter) -> bool {
    meter.primary.0 == 100
}
const USAGE_PATHS: [&str; 2] = ["/backend-api/wham/usage", "/api/codex/usage"];

async fn pool() -> Env {
    let e = env(&["a", "b"]).await;
    e.metered("b", &B);
    e
}

// ---------------- what the upstream says about `a` ----------------

fn meter_headers(meter: &Meter) -> Vec<(String, String)> {
    let mut headers = vec![];
    for (name, (used, reset), minutes) in meter.windows() {
        headers.extend(window_headers(name, used, minutes, reset));
        headers.push((
            format!("x-codex-{name}-reset-after-seconds"),
            reset.to_string(),
        ));
    }
    if flagged(meter) {
        headers.push(("x-codex-limit-reached".into(), "true".into()));
    }
    headers
}

fn with(reply: Reply, headers: &[(String, String)]) -> Reply {
    let headers: Vec<_> = headers
        .iter()
        .map(|(k, v)| (k.as_str(), v.clone()))
        .collect();
    reply.with(&headers)
}

fn limits_event(meter: &Meter) -> Value {
    let mut limits = json!({"allowed": true, "limit_reached": flagged(meter)});
    for (name, (used, reset), minutes) in meter.windows() {
        limits[name] = json!({"used_percent": used, "window_minutes": minutes,
            "reset_after_seconds": reset, "reset_at": unix_now() + reset});
    }
    json!({"type": "codex.rate_limits", "plan_type": "plus", "rate_limits": limits})
}

fn served_with(event: &Value) -> Reply {
    let mut events = served_events("a");
    events.insert(0, event.clone());
    Reply::events(&events)
}

/// The balance tells whose answer it is.
fn usage_answer(meter: &Meter, balance: &str) -> Value {
    let reached = flagged(meter);
    let mut limits = json!({"allowed": !reached, "limit_reached": reached});
    for (name, (used, reset), minutes) in meter.windows() {
        limits[format!("{name}_window")] = json!({"used_percent": used,
            "limit_window_seconds": minutes * 60, "reset_after_seconds": reset,
            "reset_at": unix_now() + reset});
    }
    json!({"plan_type": "plus", "rate_limit": limits,
        "credits": {"has_credits": true, "unlimited": false, "balance": balance}})
}

// ---------------- what the client sees ----------------

/// One shown window: every field is absent, or it is the one of `b`.
#[track_caller]
fn assert_window_of_b(
    name: &str,
    (used, reset): (u32, u64),
    field: impl Fn(&str) -> Option<Value>,
) {
    let number = |key: &str| {
        field(key).map(|v| {
            let n = v.as_f64().or_else(|| v.as_str()?.parse().ok());
            n.unwrap_or_else(|| panic!("{name} {key}: {v}"))
        })
    };
    if let Some(shown) = number("used") {
        assert_eq!(
            shown,
            f64::from(used),
            "I6 MeterIsPoolLevel: {name} used percent"
        );
    }
    for (key, now) in [("after", 0), ("at", unix_now())] {
        if let Some(shown) = number(key) {
            let left = (shown as u64).saturating_sub(now);
            assert!(
                about(reset).contains(&left),
                "I6 MeterIsPoolLevel: {name} of b resets in {reset}s, shown ({key}) {left}s"
            );
        }
    }
}

#[track_caller]
fn assert_pool_headers(headers: &HeaderMap) {
    for (name, window, _) in B.windows() {
        assert_window_of_b(name, window, |key| {
            let key = match key {
                "used" => "used-percent",
                "after" => "reset-after-seconds",
                _ => "reset-at",
            };
            let v = headers.get(format!("x-codex-{name}-{key}"))?;
            Some(v.to_str().unwrap().into())
        });
    }
    let reached = headers.get("x-codex-limit-reached");
    assert!(reached.is_none_or(|v| v != "true"), "{headers:?}");
}

/// `suffix` tells the usage answer (`primary_window`) from the event (`primary`).
#[track_caller]
fn assert_pool_limits(limits: &Value, suffix: &str) {
    assert_ne!(limits["limit_reached"], true, "{limits}");
    assert_ne!(limits["allowed"], false, "{limits}");
    for (name, window, _) in B.windows() {
        let shown = &limits[format!("{name}{suffix}")];
        assert_window_of_b(name, window, |key| {
            let key = match key {
                "used" => "used_percent",
                "after" => "reset_after_seconds",
                _ => "reset_at",
            };
            shown.get(key).cloned()
        });
    }
}

/// Everything of a usage answer or event that is not its meter.
fn rest(body: &Value) -> Map<String, Value> {
    let mut body = body.as_object().unwrap().clone();
    body.retain(|k, _| k != "rate_limit" && k != "rate_limits");
    body
}

/// The served stream is complete, and its only usage event describes the pool.
#[track_caller]
fn assert_pool_stream(answer: &Answer, raw: &Value) {
    answer.assert_served("a");
    let mut meters = answer.values();
    meters.retain(|v| v["type"] == "codex.rate_limits");
    for meter in &meters {
        assert_pool_limits(&meter["rate_limits"], "");
        assert_eq!(rest(meter), rest(raw));
    }
    assert!(meters.len() <= 1, "{meters:?}");
}

/// The rewrite is for the client only: the router keeps `a`'s own windows and avoids it.
async fn assert_router_knows_a_is_used_up(e: &Env, meter: &Meter) {
    let quota = e
        .router
        .quota_snapshot(&"a".into())
        .expect("a was observed");
    for ((name, (used, reset), _), seen) in meter
        .windows()
        .into_iter()
        .zip([quota.primary, quota.secondary])
    {
        let seen = seen.unwrap_or_else(|| panic!("{name} of a was not observed"));
        assert_eq!(seen.used_percent, f64::from(used), "{name}");
        let left = seen.resets_at.unwrap().duration_since(SystemTime::now());
        assert!(about(reset).contains(&left.unwrap().as_secs()), "{name}");
    }
    assert!(e.router.has_full_window(&"a".into()));
    assert!(e.router.cooling_until(&"a".into()).is_none(), "a serves");
    e.on("b", Call::Http, Reply::served("b"));
    e.post().await.assert_served("b");
}

#[tokio::test]
async fn http_success_headers() {
    for a in USED_UP {
        let e = pool().await;
        e.on(
            "a",
            Call::Http,
            with(Reply::served("a"), &meter_headers(&a)),
        );
        let answer = e.post().await;
        answer.assert_served("a");
        assert_pool_headers(&answer.headers);
        assert_router_knows_a_is_used_up(&e, &a).await;
    }
}

#[tokio::test]
async fn ws_handshake_headers() {
    for a in USED_UP {
        let e = pool().await;
        e.on(
            "a",
            Call::Handshake,
            with(Reply::served("a"), &meter_headers(&a)),
        );
        let (_ws, headers) = e.dial().await.expect("open socket");
        assert_eq!(e.accounts_hit(Call::Handshake), ["a"], "fixture");
        assert_pool_headers(&headers);
        assert_router_knows_a_is_used_up(&e, &a).await;
    }
}

#[tokio::test]
async fn sse_rate_limits_event() {
    for a in USED_UP {
        let e = pool().await;
        let event = limits_event(&a);
        e.on("a", Call::Http, served_with(&event));
        assert_pool_stream(&e.post().await, &event);
        assert_router_knows_a_is_used_up(&e, &a).await;
    }
}

#[tokio::test]
async fn ws_rate_limits_event() {
    for a in USED_UP {
        let e = pool().await;
        let event = limits_event(&a);
        e.on("a", Call::Turn, served_with(&event));
        assert_pool_stream(&turn(&mut e.connect().await, "").await, &event);
        assert_eq!(e.accounts_hit(Call::Turn), ["a"]);
        assert_router_knows_a_is_used_up(&e, &a).await;
    }
}

#[tokio::test]
async fn usage_query() {
    for a in USED_UP {
        for path in USAGE_PATHS {
            let e = pool().await;
            let raw = usage_answer(&a, "a-balance");
            e.on("a", Call::Usage, Reply::json(200, raw.clone())).on(
                "b",
                Call::Usage,
                Reply::json(200, usage_answer(&B, "b-balance")),
            );
            let answer = e.get(path).await;
            assert_eq!(answer.status, 200, "{path}: {answer:?}");
            assert_eq!(e.accounts_hit(Call::Usage), ["a"], "{path}");
            let shown = answer.json();
            assert_pool_limits(&shown["rate_limit"], "_window");
            // Everything that is not a meter is the answer of `a`, unchanged.
            assert_eq!(rest(&shown), rest(&raw), "{path}");
            assert_router_knows_a_is_used_up(&e, &a).await;
        }
    }
}

/// The whole pool is used up, so a 429 is right, but not with the later reset of `a`.
#[tokio::test]
async fn quota_error_headers() {
    for a in USED_UP {
        let e = env(&["a", "b"]).await;
        let a_resets_in = if a.primary.0 == 100 {
            a.primary.1
        } else {
            a.secondary.1
        };
        e.on(
            "a",
            Call::Http,
            with(quota_429(a_resets_in), &meter_headers(&a)),
        )
        .exhausted("b", HOUR);
        let answer = e.post().await;
        answer.assert_pool_used_up(HOUR);
        assert_eq!(e.accounts_hit(Call::Http), ["a"], "fixture");
        for (name, value) in &answer.headers {
            let value = value.to_str().unwrap();
            let left = match name.as_str() {
                n if n.ends_with("-reset-at") => {
                    value.parse::<u64>().unwrap().saturating_sub(unix_now())
                }
                n if n.ends_with("-reset-after-seconds") => value.parse().unwrap(),
                _ => continue,
            };
            assert!(
                left <= HOUR + 5,
                "I6 MeterIsPoolLevel: the pool resets in {HOUR}s, but {name} says {left}s"
            );
        }
        e.assert_account_cooled_for("a", a_resets_in);
    }
}

// ---------------- the other way round: `a` is the whole pool of this client ----------------

/// `a` alone, and `a` beside a healthy `b` that the API key may not use.
async fn only_a() -> [(&'static str, Env); 2] {
    let restricted = env_allowing(&["a", "b"], "a").await;
    restricted.metered("b", &B);
    [("single", env(&["a"]).await), ("restricted", restricted)]
}

#[track_caller]
fn assert_raw_headers(scope: &str, shown: &HeaderMap, raw: &[(String, String)]) {
    for (name, value) in raw {
        let shown = shown.get(name).map(|v| v.to_str().unwrap());
        assert_eq!(shown, Some(value.as_str()), "{scope}: {name}");
    }
}

#[tokio::test]
async fn a_client_of_one_account_sees_its_own_meter() {
    for a in USED_UP {
        let headers = meter_headers(&a);
        let event = limits_event(&a);

        for (scope, e) in only_a().await {
            e.on("a", Call::Http, with(served_with(&event), &headers));
            let answer = e.post().await;
            answer.assert_served("a");
            assert_raw_headers(scope, &answer.headers, &headers);
            assert_eq!(answer.values()[0], event, "{scope}");
            // The router now knows the window is full, and `a` is still the answer.
            e.post().await.assert_served("a");
            assert_eq!(e.all_accounts_hit(), ["a", "a"], "{scope}");
        }

        for (scope, e) in only_a().await {
            e.on("a", Call::Handshake, with(Reply::served("a"), &headers))
                .on("a", Call::Turn, served_with(&event));
            let (mut ws, shown) = e.dial().await.expect("open socket");
            assert_raw_headers(scope, &shown, &headers);
            for extra in ["", r#","previous_response_id":"r-a""#] {
                let answer = turn(&mut ws, extra).await;
                answer.assert_served("a");
                assert_eq!(answer.values()[0], event, "{scope}");
            }
            assert_eq!(e.all_accounts_hit(), ["a", "a", "a"], "{scope}");
        }

        for path in USAGE_PATHS {
            for (scope, e) in only_a().await {
                let raw = usage_answer(&a, "a-balance");
                e.on("a", Call::Usage, Reply::json(200, raw.clone()));
                let answer = e.get(path).await;
                assert_eq!(answer.status, 200, "{scope} {path}: {answer:?}");
                assert_eq!(answer.json(), raw, "{scope} {path}");
                assert_eq!(e.all_accounts_hit(), ["a"], "{scope} {path}");
            }
        }
    }
}

/// A healthy account the key may not use neither softens the refusal nor invites a replay.
#[tokio::test]
async fn a_client_of_one_used_up_account_is_told_its_reset() {
    let headers = meter_headers(&USED_UP[0]);
    for (scope, e) in only_a().await {
        e.on("a", Call::Http, with(quota_429(FIVE_HOURS), &headers));
        let answer = e.post().await;
        answer.assert_pool_used_up(FIVE_HOURS);
        assert_raw_headers(scope, &answer.headers, &headers);
        // The next one is refused without asking.
        e.post().await.assert_pool_used_up(FIVE_HOURS);
        assert_eq!(e.all_accounts_hit(), ["a"], "{scope}");
    }

    // Inside a 200 stream the refusal is delivered as it came.
    for (scope, e) in only_a().await {
        e.on("a", Call::Http, quota_in_stream(FIVE_HOURS));
        let answer = e.post().await;
        assert_eq!(answer.status, 200, "{scope}: {answer:?}");
        answer.assert_usage_limit(FIVE_HOURS);
        assert_eq!(e.all_accounts_hit(), ["a"], "{scope}");
    }

    for (scope, e) in only_a().await {
        let mut ws = e.connect_on_a().await;
        e.exhausted("a", FIVE_HOURS);
        let incremental = incremental_turn(&mut ws).await;
        incremental.assert_pool_used_up(FIVE_HOURS);
        let full = turn(&mut ws, "").await;
        full.assert_pool_used_up(FIVE_HOURS);
        let refused = e.dial().await.expect_err("a is used up");
        refused.assert_pool_used_up(FIVE_HOURS);
        assert_eq!(e.all_accounts_hit(), ["a", "a"], "{scope}");
    }

    for (scope, e) in only_a().await {
        e.on("a", Call::Handshake, quota_429(FIVE_HOURS));
        let refused = e.dial().await.expect_err("a is used up");
        refused.assert_pool_used_up(FIVE_HOURS);
        assert_eq!(e.all_accounts_hit(), ["a"], "{scope}");
    }

    // A quota error inside a WebSocket turn always closes 1012, whatever the pool; the reconnect
    // is then refused with the reset, without asking anyone again.
    for (scope, e) in only_a().await {
        let mut ws = e.connect_on_a().await;
        e.on("a", Call::Turn, quota_in_stream(FIVE_HOURS));
        let closed = turn(&mut ws, "").await;
        assert_eq!((closed.status, closed.text.as_str()), (1012, ""), "{scope}");
        let refused = e.dial().await.expect_err("a is used up");
        refused.assert_pool_used_up(FIVE_HOURS);
        assert_eq!(e.all_accounts_hit(), ["a", "a", "a"], "{scope}");
    }
}

/// The 429 of `a` names the pool's first recovery, but its other window resets in days.
#[tokio::test]
async fn quota_error_headers_drop_the_later_reset_of_another_window() {
    let half_hour = HOUR / 2;
    let a = Meter {
        primary: (100, half_hour),
        secondary: (60, 6 * DAY),
    };
    let e = env(&["a", "b"]).await;
    let headers = meter_headers(&a);
    e.on("a", Call::Http, with(quota_429(half_hour), &headers))
        .exhausted("b", HOUR);
    let answer = e.post().await;
    answer.assert_pool_used_up(half_hour);
    let (later, kept): (Vec<_>, Vec<_>) = headers
        .into_iter()
        .partition(|(name, _)| name.starts_with("x-codex-secondary-reset-"));
    assert_eq!(later.len(), 2, "fixture");
    for (name, _) in later {
        assert!(!answer.headers.contains_key(&name), "{name}: {answer:?}");
    }
    assert_raw_headers("pool", &answer.headers, &kept);
}

/// An entity tag or digest of `a`'s answer does not fit the rewritten one, and a 304 for it would
/// bring back a view of the pool that is no longer true.
#[tokio::test]
async fn usage_query_has_no_validators_of_one_account() {
    const VALIDATORS: [&str; 3] = ["etag", "content-md5", "digest"];
    let tagged = |meter: &Meter| {
        let headers = VALIDATORS.map(|name| (name, "\"a-1\"".to_string()));
        Reply::json(200, usage_answer(meter, "a-balance")).with(&headers)
    };
    for path in USAGE_PATHS {
        let e = pool().await;
        e.on("a", Call::Usage, tagged(&USED_UP[0]));
        let answer = e
            .get_with(
                path,
                &[
                    ("if-none-match", "\"a-1\""),
                    ("if-modified-since", "Thu, 01 Jan 2026 00:00:00 GMT"),
                ],
            )
            .await;
        assert_pool_limits(&answer.json()["rate_limit"], "_window");
        assert_eq!(e.accounts_hit(Call::Usage), ["a"], "{path}");
        assert!(!e.sent_conditional_request(), "{path}");
        for name in VALIDATORS {
            assert!(!answer.headers.contains_key(name), "{path}: {name}");
        }

        // An answer passed on as it came keeps them.
        let e = pool().await;
        e.on("a", Call::Usage, tagged(&B));
        let answer = e.get(path).await;
        for name in VALIDATORS {
            assert_eq!(answer.headers[name], "\"a-1\"", "{path}: {name}");
        }
    }
}
