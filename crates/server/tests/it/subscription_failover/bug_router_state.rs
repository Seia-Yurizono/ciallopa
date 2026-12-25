//! `without scope / reset_hdr / cold_pick / usage_poll`: what the router learns from an exhausted
//! account and how selection uses it.
use super::fixture::*;
use crate::support::{http_client, mgmt};
use ciallopa_core::Router as _;
use serde_json::{json, Value};

const OTHER_MODEL: &str = "gpt-5.5-mini";
pub const CREDIT_CODES: [&str; 3] = [
    "insufficient_quota",
    "usage_not_included",
    "credit_balance_exhausted",
];

/// Codes after which a second model still went to the exhausted account. The refusals of the
/// callers advise a retry after [`MINUTE`], which must cool the account as a whole.
pub async fn codes_that_leave_the_account_in_use(
    refusal: impl Fn(&str) -> Reply,
) -> Vec<&'static str> {
    let mut leaks = vec![];
    for code in CREDIT_CODES {
        let e = env(&["a", "b"]).await;
        e.on("a", Call::Http, refusal(code));
        e.post().await.assert_served("b");
        assert!(e.hit_with_model("a", MODEL), "fixture {code}");
        let second = e.post_model(OTHER_MODEL).await;
        if e.hit_with_model("a", OTHER_MODEL) {
            leaks.push(code);
            continue;
        }
        second.assert_served("b");
        assert!(e.hit_with_model("b", OTHER_MODEL), "{code}");
        assert_eq!(e.accounts_hit(Call::Http), ["a", "b", "b"], "{code}");
        e.assert_account_cooled_for("a", MINUTE);
    }
    leaks
}

/// I4: in a stream these codes cool the account (see `guards`); as HTTP 429 only one model.
#[tokio::test]
async fn http_credit_codes_cool_the_whole_account() {
    let leaks = codes_that_leave_the_account_in_use(|code| {
        Reply::json(
            429,
            json!({"error": {"code": code, "message": "no credits"}}),
        )
        .with(&[("retry-after", "60".into())])
    })
    .await;
    assert_eq!(
        leaks, [""; 0],
        "I4 CooldownCoversQuota: after these HTTP 429 codes another model still used account a"
    );
}

/// A full window's `reset-at` stands in for a missing body reset; windows with quota left and
/// shorter full ones do not decide.
#[tokio::test]
async fn http_quota_error_without_reset_uses_the_full_window() {
    let week = 6 * DAY;
    for (primary, secondary, expected) in [
        ((100, FIVE_HOURS), (40, week), FIVE_HOURS),
        ((100, HOUR), (100, week), week),
        ((30, HOUR), (100, week), week),
    ] {
        let e = env(&["a", "b"]).await;
        let mut headers = window_headers("primary", primary.0, 300, primary.1);
        headers.extend(window_headers("secondary", secondary.0, 10080, secondary.1));
        let headers: Vec<_> = headers
            .iter()
            .map(|(k, v)| (k.as_str(), v.clone()))
            .collect();
        e.on(
            "a",
            Call::Http,
            Reply::json(429, json!({"error": quota_error_without_reset()})).with(&headers),
        );
        e.post().await.assert_served("b");
        e.assert_account_cooled_for("a", expected);
    }
}

/// The same for an error event, which carries the window in its own `headers`.
#[tokio::test]
async fn stream_quota_error_without_reset_uses_the_full_window() {
    let e = env(&["a", "b"]).await;
    let headers: serde_json::Map<_, _> = window_headers("primary", 100, 300, FIVE_HOURS)
        .into_iter()
        .map(|(k, v)| (k, v.into()))
        .collect();
    e.on(
        "a",
        Call::Http,
        Reply::events(&[
            json!({"type": "error", "status": 429, "error": quota_error_without_reset(),
            "headers": headers}),
        ]),
    );
    e.post().await.assert_served("b");
    e.assert_account_cooled_for("a", FIVE_HOURS);
}

/// I5: `a` is a proven supporter with a used-up window; the catalog of `b` was never fetched.
#[tokio::test]
async fn new_request_prefers_quota_over_a_known_catalog() {
    let e = env(&["a", "b"]).await;
    e.router.observe_models(&"a".into(), [MODEL.into()].into());
    e.window_used("a", 100.).window_used("b", 10.);
    let answer = e.post().await;
    assert_eq!(
        answer.served_by(),
        Some("b"),
        "I5 PickAvoidsExhausted: a's window is 100% used and b has quota"
    );
}

/// I5: `GET /wham/usage` says `a` may not be used while its window still reads 99%.
#[tokio::test]
async fn usage_refresh_reporting_the_limit_moves_new_requests() {
    let e = env(&["a", "b"]).await;
    e.on(
        "a",
        Call::Usage,
        Reply::json(200, usage_body(false, true, 99, false)),
    );
    refresh_usage(&e, "a").await;
    let answer = e.post().await;
    assert_eq!(
        answer.served_by(),
        Some("b"),
        "I5 PickAvoidsExhausted: /wham/usage reported a as allowed=false, limit_reached=true"
    );
}

pub fn usage_body(allowed: bool, reached: bool, used: u32, credits: bool) -> Value {
    json!({"plan_type": "plus",
        "rate_limit": {"allowed": allowed, "limit_reached": reached,
            "primary_window": {"used_percent": used, "limit_window_seconds": 18000,
                "reset_after_seconds": FIVE_HOURS, "reset_at": unix_now() + FIVE_HOURS}},
        "credits": {"has_credits": credits, "unlimited": false,
            "balance": if credits { "50" } else { "0" }}})
}

pub async fn refresh_usage(e: &Env, account: &str) {
    let reply: Value = http_client()
        .post(format!(
            "http://{}/admin/v1/accounts/{account}/quota-refresh",
            e.proxy
        ))
        .header("cookie", mgmt(&e.proxy).await)
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reply["ok"], true, "fixture: {reply}");
}

/// The error's own `headers` count like those of the event, except for another meter.
#[tokio::test]
async fn stream_quota_error_with_nested_headers_uses_the_full_window() {
    let error = |headers: &Value| {
        let mut error = quota_error_without_reset();
        error["headers"] = headers.clone();
        error
    };
    for named in [false, true] {
        let mut headers: serde_json::Map<_, _> = window_headers("primary", 100, 300, FIVE_HOURS)
            .into_iter()
            .map(|(k, v)| (k, v.into()))
            .collect();
        if named {
            headers.insert("x-codex-limit-id".into(), "codex_other".into());
        }
        let headers = Value::Object(headers);
        for event in [
            json!({"type": "error", "status": 429, "error": error(&headers)}),
            json!({"type": "response.failed", "response": {"error": error(&headers)}}),
            json!({"type": "response.failed", "headers": headers,
                "response": {"error": quota_error_without_reset()}}),
        ] {
            let e = env(&["a", "b"]).await;
            e.on("a", Call::Http, Reply::events(&[event]));
            e.post().await.assert_served("b");
            if named {
                assert!(e.router.quota_snapshot(&"a".into()).is_none());
            } else {
                e.assert_account_cooled_for("a", FIVE_HOURS);
            }
        }
    }
}

/// I5: response headers say the limit is reached while the window still reads 99%. The client
/// sees the windows of `b` instead, so the router has to know.
#[tokio::test]
async fn response_headers_reporting_the_limit_move_new_requests() {
    let served = Reply::served("a");
    for (call, refusal) in [
        (Call::Http, None),
        (Call::Http, Some(server_error())),
        (Call::Handshake, None),
    ] {
        for (flag, named) in [
            (("x-codex-limit-reached", "true"), false),
            (("x-codex-allowed", "false"), false),
            (("x-codex-limit-reached", "true"), true),
        ] {
            let e = env(&["a", "b"]).await;
            e.window_used("a", 99.).window_used("b", 10.);
            let mut headers = vec![(flag.0, flag.1.to_string())];
            if named {
                headers.push(("x-codex-limit-id", "codex_other".into()));
            }
            let reply = refusal.clone().unwrap_or_else(|| served.clone());
            e.on("a", call, reply.with(&headers));
            if call == Call::Http {
                e.post().await;
            } else {
                e.connect().await;
            }
            assert_eq!(e.accounts_hit(call)[0], "a", "fixture");
            e.on("a", Call::Http, served.clone());
            let expected = if named { "a" } else { "b" };
            let next = e.post().await;
            assert_eq!(
                next.served_by(),
                Some(expected),
                "I5 PickAvoidsExhausted: {call:?} {flag:?}, named {named}"
            );
        }
    }
}
