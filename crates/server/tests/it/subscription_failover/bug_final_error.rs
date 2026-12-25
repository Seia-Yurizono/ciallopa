//! `without final_err`: every attempt failed. The answer must describe the pool, not the raw 429
//! of whichever account ranked highest (HTTP) or came last (WebSocket).
use super::fixture::*;
use ciallopa_core::{Outcome, RouteRequest, Router as _};
use serde_json::{json, Value};
use std::time::Duration;

/// The usable account failed once, which cools nothing: the client should simply retry, and gets
/// that failure (`status`, `code`).
async fn assert_transient(first: Reply, second: Reply, status: u16, code: Value, why: &str) {
    let e = env(&["a", "b"]).await;
    e.on("a", Call::Http, first).on("b", Call::Http, second);
    let answer = e.post().await;
    assert_eq!(e.accounts_hit(Call::Http), ["a", "b"], "fixture");
    answer.assert_transient(status, code, why);
}

#[tokio::test]
async fn http_quota_then_server_error_is_transient() {
    assert_transient(
        quota_429(FIVE_HOURS),
        server_error(),
        500,
        json!("internal_error"),
        "b has quota and answered one 500",
    )
    .await;
}

#[tokio::test]
async fn http_quota_then_network_failure_is_transient() {
    assert_transient(
        quota_429(FIVE_HOURS),
        Reply::Hang,
        504,
        Value::Null,
        "b has quota and timed out once",
    )
    .await;
}

#[tokio::test]
async fn http_quota_then_overload_is_transient() {
    let busy = Reply::json(
        503,
        json!({"error": {"code": "server_is_overloaded", "message": "busy"}}),
    );
    assert_transient(
        quota_429(FIVE_HOURS),
        busy,
        503,
        json!("server_is_overloaded"),
        "b has quota and was overloaded once",
    )
    .await;
}

/// The other order, found by the model checker: the usable account failed first.
#[tokio::test]
async fn http_server_error_then_quota_is_transient() {
    assert_transient(
        server_error(),
        quota_429(FIVE_HOURS),
        500,
        json!("internal_error"),
        "a has quota and answered one 500",
    )
    .await;
}

#[tokio::test]
async fn http_reports_the_capacity_recovery_of_another_account() {
    let e = env(&["a", "b"]).await;
    e.on("a", Call::Http, quota_429(FIVE_HOURS))
        .busy("b", MODEL, Duration::from_secs(MINUTE));
    e.post().await.assert_pool_overloaded(MINUTE);
}

#[tokio::test]
async fn http_reports_the_known_earlier_reset_of_another_account() {
    let e = env(&["a", "b"]).await;
    e.on("a", Call::Http, quota_429(FIVE_HOURS))
        .exhausted("b", HOUR);
    e.post().await.assert_pool_used_up(HOUR);
}

/// Both run out during this request: equal rank, so the last raw 429 wins today.
#[tokio::test]
async fn http_reports_the_first_reset_when_every_attempt_ran_out() {
    let e = env(&["a", "b"]).await;
    e.on("a", Call::Http, quota_429(HOUR))
        .on("b", Call::Http, quota_429(FIVE_HOURS));
    let answer = e.post().await;
    assert_eq!(e.accounts_hit(Call::Http), ["a", "b"], "fixture");
    answer.assert_pool_used_up(HOUR);
}

#[tokio::test]
async fn ws_handshake_reports_the_capacity_recovery_of_another_account() {
    let e = env(&["a", "b"]).await;
    e.on("a", Call::Handshake, quota_429(FIVE_HOURS))
        .busy("b", "", Duration::from_secs(MINUTE));
    let refusal = e.dial().await.expect_err("no account can take the socket");
    refusal.assert_pool_overloaded(MINUTE);
}

#[tokio::test]
async fn ws_handshake_reports_the_first_reset_when_every_attempt_ran_out() {
    let e = env(&["a", "b"]).await;
    e.on("a", Call::Handshake, quota_429(HOUR))
        .on("b", Call::Handshake, quota_429(FIVE_HOURS));
    let refusal = e.dial().await.expect_err("no account can take the socket");
    assert_eq!(e.accounts_hit(Call::Handshake), ["a", "b"], "fixture");
    refusal.assert_pool_used_up(HOUR);
}

/// A replayable turn leaves the exhausted `a`, and `b` turns out to be exhausted for longer.
#[tokio::test]
async fn ws_turn_reports_the_first_reset_after_a_refused_redial() {
    let e = env(&["a", "b"]).await;
    let mut ws = e.connect_on_a().await;
    e.exhausted("a", HOUR)
        .on("b", Call::Handshake, quota_429(FIVE_HOURS));
    let answer = turn(&mut ws, "").await;
    assert_eq!(e.accounts_hit(Call::Handshake), ["a", "b"], "fixture");
    answer.assert_pool_used_up(HOUR);
}

/// `a` was left with a capacity cooldown, then `b` ran out: the failure of `a` was true when it
/// came, but now the pool's first recovery is that cooldown. `recovery` is its length.
async fn assert_cooldown_replaces_the_failure(failure: Reply, earlier: &[Outcome], recovery: u64) {
    for refusal in [quota_429(FIVE_HOURS), quota_in_stream(FIVE_HOURS)] {
        let e = env(&["a", "b"]).await;
        let route = RouteRequest {
            model: MODEL.into(),
            ..Default::default()
        };
        for outcome in earlier {
            e.router.report(&route, &"a".into(), outcome);
        }
        assert!(e.router.model_cooling_until(&"a".into(), MODEL).is_none());
        e.on("a", Call::Http, failure.clone())
            .on("b", Call::Http, refusal);
        let answer = e.post().await;
        assert_eq!(e.accounts_hit(Call::Http), ["a", "b"], "fixture");
        assert!(e.router.model_cooling_until(&"a".into(), MODEL).is_some());
        answer.assert_pool_overloaded(recovery);
    }
}

/// The upstream advised 300 s, the router cools for 120 s.
#[tokio::test]
async fn overload_cooldown_replaces_the_longer_upstream_advice() {
    let base = Duration::from_secs(2 * MINUTE);
    let overloaded = Outcome::Overloaded {
        streak: 2,
        base,
        max: base,
        cool: true,
        retry_after: None,
    };
    let busy = Reply::json(
        503,
        json!({"error": {"code": "server_is_overloaded", "message": "busy"}}),
    )
    .with(&[("retry-after", "300".into())]);
    assert_cooldown_replaces_the_failure(busy, &[overloaded], 2 * MINUTE).await;
}

/// A plain 500 has no advice at all, but the pool knows its recovery.
#[tokio::test]
async fn server_error_cooldown_is_advertised() {
    let failed = || Outcome::ServerError {
        status: 500,
        cooldown: None,
    };
    assert_cooldown_replaces_the_failure(server_error(), &[failed(), failed()], 15).await;
}

fn rate_limited(retry_after: u64) -> Reply {
    Reply::json(
        429,
        json!({"error": {"code": "rate_limit_exceeded", "message": "slow down"}}),
    )
    .with(&[("retry-after", retry_after.to_string())])
}

/// The overload of `a` is the final error (`b` is refused for good) and advises 300 s, but `a`
/// cools for 120 s.
#[tokio::test]
async fn overload_advice_is_bounded_by_the_cooldown_when_the_other_account_is_unfit() {
    let base = Duration::from_secs(2 * MINUTE);
    for (status, advice) in [
        (503, ("retry-after", "300")),
        (503, ("retry-after-ms", "300000")),
        (400, ("retry-after", "300")),
    ] {
        let e = env(&["a", "b"]).await;
        e.router.report(
            &RouteRequest {
                model: MODEL.into(),
                ..Default::default()
            },
            &"a".into(),
            &Outcome::Overloaded {
                streak: 2,
                base,
                max: base,
                cool: true,
                retry_after: None,
            },
        );
        e.on(
            "a",
            Call::Http,
            Reply::json(
                status,
                json!({"error": {"code": "server_is_overloaded", "message": "busy"}}),
            )
            .with(&[(advice.0, advice.1.into())]),
        )
        .on(
            "b",
            Call::Http,
            Reply::json(
                403,
                json!({"error": {"code": "forbidden", "message": "no"}}),
            ),
        );
        let answer = e.post().await;
        assert_eq!(e.accounts_hit(Call::Http), ["a", "b"], "fixture");
        answer.assert_pool_overloaded(2 * MINUTE);
    }
}

/// `a` has quota again in 10 s; the short rate limit of `b` advises 20 s.
#[tokio::test]
async fn rate_limit_advice_is_bounded_by_an_earlier_reset() {
    let e = env(&["a", "b"]).await;
    e.on("a", Call::Http, quota_in_stream(10))
        .on("b", Call::Http, rate_limited(20));
    let answer = e.post().await;
    assert_eq!(e.accounts_hit(Call::Http), ["a", "b"], "fixture");
    answer.assert_pool_used_up(10);
}

/// 429s whose reset is only in headers, which the client does not get to see: (reply, reset).
fn quota_429_with_reset_in_headers() -> [(Reply, u64); 2] {
    let refusal = || Reply::json(429, json!({"error": quota_error_without_reset()}));
    let window = window_headers("primary", 100, 300, HOUR / 2);
    let window: Vec<_> = window
        .iter()
        .map(|(k, v)| (k.as_str(), v.clone()))
        .collect();
    [
        (refusal().with(&[("retry-after", "60".into())]), MINUTE),
        (refusal().with(&window), HOUR / 2),
    ]
}

#[tokio::test]
async fn reset_known_only_from_headers_is_told_in_the_error() {
    for (refusal, first) in quota_429_with_reset_in_headers() {
        let e = env(&["a", "b"]).await;
        e.on("a", Call::Http, refusal.clone()).exhausted("b", HOUR);
        e.post().await.assert_pool_used_up(first);
        assert_eq!(e.accounts_hit(Call::Http), ["a"], "fixture");
        e.assert_account_cooled_for("a", first);

        let e = env(&["a", "b"]).await;
        e.on("a", Call::Handshake, refusal.clone())
            .exhausted("b", HOUR);
        let refused = e.dial().await.expect_err("used-up pool");
        refused.assert_pool_used_up(first);

        let e = env(&["a", "b"]).await;
        let mut ws = e.connect_on_a().await;
        e.exhausted("a", HOUR).on("b", Call::Handshake, refusal);
        let answer = turn(&mut ws, "").await;
        assert_eq!(e.accounts_hit(Call::Handshake), ["a", "b"], "fixture");
        answer.assert_pool_used_up(first);
    }
}

/// Guard: where one account is the whole pool, its errors keep their status and body, and the
/// capacity advice of an account that is not cooling stays.
#[tokio::test]
async fn errors_of_the_only_account_pass_unchanged() {
    let busy = Reply::json(
        503,
        json!({"error": {"code": "server_is_overloaded", "message": "busy"}}),
    )
    .with(&[("retry-after", "300".into())]);
    let [(by_advice, _), (by_window, _)] = quota_429_with_reset_in_headers();
    for (refusal, retry_after) in [
        (busy, Some("300")),
        (rate_limited(20), Some("20")),
        (by_advice, None),
        (by_window, None),
    ] {
        let Reply::Answer { status, body, .. } = &refusal else {
            unreachable!()
        };
        for e in [env(&["a"]).await, env_allowing(&["a", "b"], "a").await] {
            e.on("a", Call::Http, refusal.clone());
            let answer = e.post().await;
            assert_eq!((answer.status, &answer.text), (*status, body));
            let told = answer.headers.get("retry-after");
            assert_eq!(told.map(|v| v.to_str().unwrap()), retry_after);
        }
    }
}
