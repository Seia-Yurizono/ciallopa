//! `without sse_hold`: the quota error arrives inside a 200 stream before any output. Nothing was
//! sent to the client yet, so it deserves the same hold and pool answer as an HTTP 429.
use super::fixture::*;
use serde_json::{json, Value};
use std::time::Duration;

/// I3: an HTTP 429 in the same state is held and served by `b` (see `guards`).
#[tokio::test]
async fn waits_for_an_account_recovering_within_the_hold() {
    let e = env(&["a", "b"]).await;
    e.warm_up_on_a().await;
    e.on("a", Call::Http, quota_in_stream(FIVE_HOURS))
        .busy("b", MODEL, WITHIN_HOLD);
    // I3 NoRefusalWithinHold; nothing of the refused stream may show.
    e.post().await.assert_served("b");
    assert_eq!(e.accounts_hit(Call::Http), ["a", "a", "b"]);
    e.assert_held_until_b_recovered(Call::Http);
}

/// I1, found by the model checker: `a` failed once, has quota and is not cooling.
#[tokio::test]
async fn server_error_then_quota_is_not_a_quota_error() {
    let e = env(&["a", "b"]).await;
    e.on("a", Call::Http, server_error())
        .on("b", Call::Http, quota_in_stream(FIVE_HOURS));
    let answer = e.post().await;
    assert_eq!(e.accounts_hit(Call::Http), ["a", "b"], "fixture");
    answer.assert_transient(
        500,
        json!("internal_error"),
        "a has quota and answered one 500",
    );
}

#[tokio::test]
async fn reports_the_capacity_recovery_of_another_account() {
    let e = env(&["a", "b"]).await;
    e.on("a", Call::Http, quota_in_stream(FIVE_HOURS)).busy(
        "b",
        MODEL,
        Duration::from_secs(MINUTE),
    );
    e.post().await.assert_pool_overloaded(MINUTE);
}

#[tokio::test]
async fn reports_the_known_earlier_reset_of_another_account() {
    let e = env(&["a", "b"]).await;
    e.on("a", Call::Http, quota_in_stream(FIVE_HOURS))
        .exhausted("b", HOUR);
    e.post().await.assert_pool_used_up(HOUR);
}

/// Both run out during this request, one in the stream and one as an HTTP 429.
#[tokio::test]
async fn reports_the_first_reset_when_every_attempt_ran_out() {
    let e = env(&["a", "b"]).await;
    e.on("a", Call::Http, quota_in_stream(HOUR))
        .on("b", Call::Http, quota_429(FIVE_HOURS));
    let answer = e.post().await;
    assert_eq!(e.accounts_hit(Call::Http), ["a", "b"], "fixture");
    answer.assert_pool_used_up(HOUR);
}

/// I2: the meter held back with the refusal describes `a` alone, whether or not the error names
/// a reset itself.
#[tokio::test]
async fn buffered_meter_of_one_account_is_not_the_answer_of_the_pool() {
    let half_hour = HOUR / 2;
    for (error, primary, first) in [
        (quota_error_without_reset(), FIVE_HOURS, HOUR),
        // `a` itself recovers first, but its other window resets in days.
        (quota_error(half_hour), half_hour, half_hour),
    ] {
        let e = env(&["a", "b"]).await;
        e.on("a", Call::Http, metered_refusal(primary, &error))
            .exhausted("b", HOUR);
        let answer = e.post().await;
        assert!(!answer.text.contains("codex.rate_limits"), "{answer:?}");
        answer.assert_pool_used_up(first);
        assert_eq!(e.accounts_hit(Call::Http), ["a"], "fixture");
        e.assert_account_cooled_for("a", primary);
    }
}

/// The same when the error event carries the windows in its `headers`.
#[tokio::test]
async fn error_event_windows_of_one_account_are_not_the_answer_of_the_pool() {
    let e = env(&["a", "b"]).await;
    let headers: serde_json::Map<_, _> = window_headers("secondary", 60, 10080, 6 * DAY)
        .into_iter()
        .map(|(k, v)| (k, v.into()))
        .collect();
    e.on(
        "a",
        Call::Http,
        Reply::events(&[json!({"type": "error", "status": 429,
            "error": quota_error(MINUTE), "headers": headers})]),
    )
    .exhausted("b", HOUR);
    let answer = e.post().await;
    assert!(!answer.text.contains("x-codex-"), "{answer:?}");
    answer.assert_pool_used_up(MINUTE);
}

/// Guard: for a client whose whole pool is `a`, the raw stream is the truth.
#[tokio::test]
async fn buffered_meter_reaches_a_client_of_one_account() {
    let refusal = metered_refusal(FIVE_HOURS, &quota_error_without_reset());
    let Reply::Answer { body, .. } = &refusal else {
        unreachable!()
    };
    for e in [env(&["a"]).await, env_allowing(&["a", "b"], "a").await] {
        e.on("a", Call::Http, refusal.clone());
        let answer = e.post().await;
        assert_eq!((answer.status, &answer.text), (200, body));
    }
}

/// `a` shows a used-up 5 h window and a 7 d one with quota left, then refuses.
fn metered_refusal(primary_resets_in: u64, error: &Value) -> Reply {
    let window = |used: u32, minutes: u32, reset: u64| {
        json!({"used_percent": used, "window_minutes": minutes,
            "reset_after_seconds": reset, "reset_at": unix_now() + reset})
    };
    Reply::events(&[
        json!({"type": "codex.rate_limits", "plan_type": "plus", "rate_limits": {
            "allowed": false, "limit_reached": true,
            "primary": window(100, 300, primary_resets_in),
            "secondary": window(60, 10080, 6 * DAY)}}),
        json!({"type": "response.failed", "response": {"id": "r-limited", "error": error}}),
    ])
}
