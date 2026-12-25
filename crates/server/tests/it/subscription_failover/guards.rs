//! Green on the audited code: the fixtures reach the intended paths, and a fix must not trade one
//! false answer for another.
use super::bug_router_state::{codes_that_leave_the_account_in_use, refresh_usage, usage_body};
use super::fixture::*;
use ciallopa_core::{Outcome, Router as _};
use serde_json::json;
use std::time::Duration;

/// The HTTP 429 counterpart of `bug_sse_prelude::waits_for_an_account_recovering_within_the_hold`.
#[tokio::test]
async fn http_quota_waits_for_an_account_recovering_within_the_hold() {
    let e = env(&["a", "b"]).await;
    e.warm_up_on_a().await;
    e.on("a", Call::Http, quota_429(FIVE_HOURS))
        .busy("b", MODEL, WITHIN_HOLD);
    e.post().await.assert_served("b");
    assert_eq!(e.accounts_hit(Call::Http), ["a", "a", "b"]);
    e.assert_held_until_b_recovered(Call::Http);
}

#[tokio::test]
async fn quota_errors_switch_to_a_usable_account() {
    for refusal in [quota_429(FIVE_HOURS), quota_in_stream(FIVE_HOURS)] {
        let e = env(&["a", "b"]).await;
        e.on("a", Call::Http, refusal);
        e.post().await.assert_served("b");
        // The next request does not ask the exhausted account again.
        e.post().await.assert_served("b");
        assert_eq!(e.accounts_hit(Call::Http), ["a", "b", "b"]);
    }
}

/// A pool that is really used up still says so, with its first reset.
#[tokio::test]
async fn used_up_pool_still_answers_usage_limit_with_the_first_reset() {
    let e = env(&["a", "b"]).await;
    let mut ws = e.connect_on_a().await;
    e.router.content_ok(&"b".into(), MODEL);
    e.exhausted("a", FIVE_HOURS).exhausted("b", HOUR);
    let refused = e.dial().await.expect_err("used-up pool");
    for answer in [e.post().await, refused, incremental_turn(&mut ws).await] {
        answer.assert_pool_used_up(HOUR);
    }
    assert!(e.accounts_hit(Call::Http).is_empty());
}

/// Closing 1012 here would loop: the only other account cannot serve the model.
#[tokio::test]
async fn incremental_turn_is_refused_when_the_other_account_lacks_the_model() {
    let e = env(&["a", "b"]).await;
    let mut ws = e.connect_on_a().await;
    e.router.report(
        &ciallopa_core::RouteRequest {
            model: MODEL.into(),
            ..Default::default()
        },
        &"b".into(),
        &Outcome::ModelUnsupported { retry_after: None },
    );
    e.exhausted("a", HOUR);
    let answer = incremental_turn(&mut ws).await;
    answer.assert_pool_used_up(HOUR);
}

/// The stream counterpart of `bug_router_state::http_credit_codes_cool_the_whole_account`.
#[tokio::test]
async fn stream_credit_codes_cool_the_whole_account() {
    let leaks = codes_that_leave_the_account_in_use(|code| {
        Reply::events(&[json!({"type": "error", "status": 429,
            "error": {"code": code, "message": "no credits"}, "headers": {"retry-after": "60"}})])
    })
    .await;
    assert_eq!(leaks, [""; 0]);
}

/// A temporary per-model limit is not an exhausted subscription.
#[tokio::test]
async fn http_rate_limit_cools_only_its_model() {
    let e = env(&["a", "b"]).await;
    e.on(
        "a",
        Call::Http,
        Reply::json(429, json!({"error": {"code": "rate_limit_exceeded"}}))
            .with(&[("retry-after", "60".into())]),
    );
    e.post().await.assert_served("b");
    assert!(e.router.cooling_until(&"a".into()).is_none());
    assert!(e.router.model_cooling_until(&"a".into(), MODEL).is_some());
}

/// Quota does not help on an account whose fetched catalog lacks the model.
#[tokio::test]
async fn known_missing_model_does_not_win_by_quota() {
    let e = env(&["a", "b"]).await;
    e.router.observe_models(&"a".into(), [MODEL.into()].into());
    e.router
        .observe_models(&"b".into(), ["gpt-other".into()].into());
    e.window_used("a", 100.).window_used("b", 10.);
    e.post().await.assert_served("a");
}

/// `limit_reached` with purchased credits still serves: avoid it, but never cool it.
#[tokio::test]
async fn usage_refresh_keeps_an_account_with_credits_as_the_last_resort() {
    let e = env(&["a", "b"]).await;
    e.on(
        "a",
        Call::Usage,
        Reply::json(200, usage_body(true, true, 100, true)),
    );
    refresh_usage(&e, "a").await;
    e.post().await.assert_served("b");
    e.busy("b", MODEL, Duration::from_secs(MINUTE));
    e.post().await.assert_served("a");
}
