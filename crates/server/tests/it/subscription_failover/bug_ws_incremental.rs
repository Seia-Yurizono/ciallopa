//! `without ws_inc`: an incremental turn (`previous_response_id`) on an exhausted account. Close
//! 1012 makes Codex reconnect and replay the full input; an error frame ends its turn.
use super::fixture::*;
use crate::support::Ws;
use ciallopa_core::Router as _;
use std::time::{Duration, SystemTime};

const REPLAY: u16 = 1012;

/// `a` ran out between turns; the next turn is incremental. The replay after 1012 must succeed.
/// With `b_recovers_in`, `b` is still cooling down when that turn arrives.
async fn assert_replayed_on_b(e: &Env, b_recovers_in: Option<Duration>) {
    let mut ws = e.connect_on_a().await;
    e.exhausted("a", FIVE_HOURS);
    // The cooldown of `b` starts here, so a slow connect cannot use it up.
    if let Some(cooldown) = b_recovers_in {
        e.busy("b", MODEL, cooldown);
    }
    let answer = incremental_turn(&mut ws).await;
    assert_eq!(
        e.b_is_cooling(),
        b_recovers_in.is_some(),
        "fixture: state of b when the turn was closed"
    );
    assert_eq!(
        answer.status, REPLAY,
        "expected close 1012 for a replay on b, got {answer:?}"
    );
    assert_eq!(answer.text, "", "nothing may precede the close");
    // The closed turn was never sent, so the replay does not run it twice.
    assert_eq!(e.accounts_hit(Call::Turn), ["a"]);
    let replay = turn(&mut e.connect().await, "").await;
    replay.assert_served("b");
    assert_eq!(e.accounts_hit(Call::Turn), ["a", "b"]);
}

/// I1: `b` is healthy; it only never served this model, so nothing in memory proves support.
#[tokio::test]
async fn healthy_account_without_proven_support_gets_a_replay() {
    assert_replayed_on_b(&env(&["a", "b"]).await, None).await;
}

/// I3: `b` recovers within the hold that a replayed full turn would get.
#[tokio::test]
async fn account_recovering_within_the_hold_gets_a_replay() {
    assert_replayed_on_b(&env(&["a", "b"]).await, Some(WITHIN_HOLD)).await;
}

/// I3, with support for the model proven: today a 503 instead of the 429.
#[tokio::test]
async fn proven_supporter_recovering_within_the_hold_gets_a_replay() {
    let e = env(&["a", "b"]).await;
    e.router.content_ok(&"b".into(), MODEL);
    assert_replayed_on_b(&e, Some(WITHIN_HOLD)).await;
}

/// A refused turn was not sent, and the connection still serves the next incremental one.
async fn assert_connection_survives(e: &Env, ws: &mut Ws) {
    assert_eq!(e.accounts_hit(Call::Turn), ["a"]);
    e.router.reset_account_quota(&"a".into(), SystemTime::now());
    incremental_turn(ws).await.assert_served("a");
    assert_eq!(e.accounts_hit(Call::Turn), ["a", "a"]);
    assert_eq!(e.accounts_hit(Call::Handshake), ["a"]);
}

/// I2: both accounts are out of quota; `b` resets first but is not a proven supporter.
#[tokio::test]
async fn refusal_reports_the_first_reset_of_the_pool() {
    let e = env(&["a", "b"]).await;
    let mut ws = e.connect_on_a().await;
    e.exhausted("a", FIVE_HOURS).exhausted("b", HOUR);
    incremental_turn(&mut ws).await.assert_pool_used_up(HOUR);
    assert_connection_survives(&e, &mut ws).await;
}

/// I2: `b` has quota and is only short of capacity for a minute.
#[tokio::test]
async fn refusal_reports_the_capacity_recovery_of_another_account() {
    let e = env(&["a", "b"]).await;
    let mut ws = e.connect_on_a().await;
    e.exhausted("a", FIVE_HOURS)
        .busy("b", MODEL, Duration::from_secs(MINUTE));
    incremental_turn(&mut ws)
        .await
        .assert_pool_overloaded(MINUTE);
    assert_connection_survives(&e, &mut ws).await;
}

/// I3 for a key with a quota share: it used up its share of `a`, and `b` recovers within the hold.
#[tokio::test]
async fn used_up_key_share_waits_for_an_account_recovering_within_the_hold() {
    let e = env_sharing(&["a", "b"], 50).await;
    let mut ws = e.connect_on_a().await;
    e.window_used("a", 100.).busy("b", MODEL, WITHIN_HOLD);
    let answer = incremental_turn(&mut ws).await;
    assert!(e.b_is_cooling(), "fixture: b recovered too early");
    assert_eq!((answer.status, answer.text.as_str()), (REPLAY, ""));
    let replay = turn(&mut e.connect().await, "").await;
    replay.assert_served("b");
    assert_eq!(e.accounts_hit(Call::Turn), ["a", "b"]);
}

/// Guard: a replay cannot help when `b` stays away beyond the hold, or its share is used up too.
#[tokio::test]
async fn used_up_key_share_is_refused_without_a_candidate_in_time() {
    for share_left_on_b in [true, false] {
        let e = env_sharing(&["a", "b"], 50).await;
        let mut ws = e.connect_on_a().await;
        e.window_used("a", 100.);
        if share_left_on_b {
            e.busy("b", MODEL, Duration::from_secs(MINUTE));
        } else {
            e.window_used("b", 100.).busy("b", MODEL, WITHIN_HOLD);
        }
        let answer = incremental_turn(&mut ws).await;
        assert_eq!(answer.status, 429, "{answer:?}");
        assert!(answer.text.contains("api_key_spend_limit_exceeded"));
        assert_eq!(e.accounts_hit(Call::Turn), ["a"]);
    }
}

/// One turn gets one hold budget (2 s), however often it redials: 1.2 s for `a`, which then
/// runs out, leaves too little for the 1.2 s that `b` still needs.
#[tokio::test]
async fn redials_of_one_turn_share_the_hold_budget() {
    let e = env(&["a", "b"]).await;
    let mut ws = e.connect_on_a().await;
    e.on("a", Call::Turn, quota_in_stream(FIVE_HOURS))
        .busy("a", MODEL, Duration::from_millis(1200))
        .busy("b", MODEL, Duration::from_millis(2400));
    let answer = turn(&mut ws, "").await;
    assert_eq!(e.accounts_hit(Call::Turn), ["a", "a"], "{answer:?}");
    assert_eq!((answer.status, answer.text.as_str()), (REPLAY, ""));
}
