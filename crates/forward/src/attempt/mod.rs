mod engine;
mod policy;
mod transport;

use engine::Refusal;
pub(crate) use engine::{Accepted, Dialed, Loop, Phase, Transport};
use policy::FinalError;
pub(crate) use policy::{quota_plan, Action, Cooled, Next, OverloadPlan, Policy};
use transport::HttpTransport;

use crate::errors;
use crate::headers::downstream_headers;
use crate::usage::{QuotaAttempt, Tracker};
use crate::AppState;
use axum::body::Body;
use axum::response::Response;
use bytes::Bytes;
use ciallopa_core::{AccountId, AuthError, CooldownReason, Outcome, RouteError, RouteRequest};
use http::{HeaderMap, Method, StatusCode};
use std::time::Duration;

pub(crate) struct Outbound {
    pub method: Method,
    /// Relative to `upstream.base_url`, with query.
    pub path: String,
    pub headers: HeaderMap,
    pub body: Bytes,
    pub route: RouteRequest,
    /// ChatGPT may omit Content-Type, so retain the client streaming hint.
    pub expect_sse: bool,
    /// Direct Responses always decode; other routes keep passthrough encoding.
    pub decode_response: bool,
    pub tier: ciallopa_usage::Tier,
}

pub(crate) struct Chosen {
    pub tier: ciallopa_usage::Tier,
    pub resp: reqwest::Response,
    pub attempt: QuotaAttempt,
    pub route: RouteRequest,
    /// Captured before upstream work; keep the same idle limit through body completion.
    pub idle: Duration,
}

pub(crate) fn buffered(status: u16, headers: &HeaderMap, body: Bytes) -> Response {
    let mut r = Response::new(Body::from(body));
    *r.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    *r.headers_mut() = downstream_headers(headers);
    r.headers_mut().remove(http::header::CONTENT_LENGTH);
    r
}

#[derive(Default)]
pub(crate) struct SendInfo {
    pub retries: u32,
    /// Accounts tried and abandoned (failover), in order.
    pub tried: Vec<AccountId>,
    /// Every upstream attempt with ciallopa's reaction (bounded).
    pub attempts: crate::errors::Attempts,
    pub overload_waited: bool,
    pub model_unsupported_switches: usize,
    pub deferred_model_unsupported: Vec<(AccountId, Option<Duration>)>,
    pub held: Duration,
    /// Last failure of an account that still has quota (5xx, network, overload).
    pub transient: Option<Response>,
    /// Accounts this request showed cannot serve it (credentials, payment, model).
    pub unfit: Vec<AccountId>,
    phase: Phase,
    /// The last account-bound phase, so a timeout while selecting/holding still names it.
    prior: Phase,
}

impl SendInfo {
    pub(crate) fn content_ok(&mut self, st: &AppState, route: &RouteRequest, account: &AccountId) {
        st.router.content_ok(account, &route.model);
        if !route.model.is_empty() {
            for (id, retry_after) in self.deferred_model_unsupported.drain(..) {
                st.router
                    .report(route, &id, &Outcome::ModelUnsupported { retry_after });
            }
        }
    }

    fn leave_account(&mut self) {
        let prev = std::mem::take(&mut self.phase);
        if !matches!(prev, Phase::Selecting | Phase::Holding) {
            self.prior = prev;
        }
    }
}

/// Successful SSE bootstrap/streaming stays outside the cumulative preparation budget.
pub(crate) struct Preparation {
    budget: crate::budget::PreparationBudget,
    header_timeout: Duration,
    pub(crate) idle: Duration,
}

impl Preparation {
    pub(crate) fn new(st: &AppState) -> Self {
        let timing = crate::timing::Timing::capture(&st.config.load());
        Self {
            budget: crate::budget::PreparationBudget::new(timing.preparation),
            header_timeout: timing.header,
            idle: timing.idle,
        }
    }

    pub(crate) async fn run<T>(
        &mut self,
        future: impl std::future::Future<Output = T>,
    ) -> Result<T, Response> {
        self.budget.run(future).await
    }
}

#[derive(Debug, PartialEq)]
pub(crate) enum Cooling {
    /// Hold the request this long, then select again.
    Hold(Duration),
    /// The first account to recover is out of usage quota: `usage_limit_reached` with its reset.
    Quota,
    /// Advertise recovery to the client when the request cannot be held.
    RetryAfter(Duration),
    /// The first recovery is beyond the wait: answer 503 without Retry-After.
    Long,
}

/// Longest hold of a WebSocket handshake: Codex abandons a handshake after 15 s.
pub(crate) const WS_HOLD_MAX: Duration = Duration::from_secs(10);

/// Maximum account switches on `model_not_found` / `model_not_in_accessible_catalog` within
/// one request or turn. Enough to cross plan tiers without storming a large pool on a typo.
pub(crate) const MAX_MODEL_UNSUPPORTED_SWITCHES: usize = 3;

impl Cooling {
    /// Subtract earlier holds and apply the transport's single-hold cap.
    pub(crate) fn decide(
        budget: Duration,
        recovers_in: Duration,
        reason: CooldownReason,
        held: Duration,
        hold_cap: Duration,
    ) -> Self {
        let remaining = budget.saturating_sub(held);
        if !budget.is_zero() && recovers_in <= remaining.min(hold_cap) {
            // A little past the recovery instant so the next selection finds the account free.
            return Self::Hold(
                (recovers_in + Duration::from_millis(50)).max(Duration::from_millis(100)),
            );
        }
        if reason == CooldownReason::UsageLimit {
            return Self::Quota;
        }
        if matches!(
            reason,
            CooldownReason::Overloaded | CooldownReason::RateLimited | CooldownReason::Transient
        ) || (!budget.is_zero() && recovers_in <= remaining)
        {
            let secs = recovers_in.as_secs() + u64::from(recovers_in.subsec_nanos() != 0);
            return Self::RetryAfter(Duration::from_secs(secs));
        }
        Self::Long
    }

    /// The client response for a non-`Hold` verdict (`quota` = every account is out of quota).
    pub(crate) fn respond(&self, st: &AppState, recovers_in: Duration, quota: bool) -> Response {
        let cfg = st.config.load();
        let wait = cfg.routing.cooldown_wait_secs;
        match self {
            Self::Quota => errors::quota_exhausted(recovers_in, quota),
            Self::RetryAfter(d) => {
                let max =
                    Duration::from_secs(cfg.upstream_opts.overload_cooldown_max_secs.max(600));
                errors::all_cooling(recovers_in, wait, Some((*d).min(max)))
            }
            Self::Hold(_) | Self::Long => errors::all_cooling(recovers_in, wait, None),
        }
    }
}

/// Cancellation ends the cooldown hold; account for its elapsed time.
pub(crate) async fn hold(d: Duration, held: &mut Duration, tracker: Option<&mut Tracker>) {
    tracing::info!(
        wait_ms = d.as_millis() as u64,
        "every account is cooling down; holding the request until the first one recovers"
    );
    let t = std::time::Instant::now();
    Tracker::wait(tracker, d).await;
    *held += t.elapsed();
}

pub(crate) async fn send_tracked(
    st: &AppState,
    ob: Outbound,
    trk: &mut Option<Tracker>,
) -> Result<(Chosen, SendInfo), Response> {
    let mut info = SendInfo::default();
    let result = send_info(st, &ob, &mut info, &mut Preparation::new(st), trk.as_mut()).await;
    if let Some(t) = trk.as_mut() {
        t.rec.retries = info.retries;
        t.attempts(&info.attempts);
        let last = info.attempts.list.last().map(|a| &a.account);
        t.accounts(
            &info.tried,
            result.as_ref().ok().map(|c| &c.attempt.account).or(last),
        );
        if let Ok(c) = &result {
            t.quota(c.resp.headers());
            t.error_headers(c.resp.headers());
        } else if let Err(r) = &result {
            t.error_headers(r.headers());
        }
    }
    // Streaming image attempts still need the deferred model rejections.
    result.map(|chosen| (chosen, info))
}

pub(crate) async fn send_info(
    st: &AppState,
    ob: &Outbound,
    info: &mut SendInfo,
    budget: &mut Preparation,
    trk: Option<&mut Tracker>,
) -> Result<Chosen, Response> {
    let mut route = ob.route.clone();
    info.phase = Phase::Selecting;
    let policy = Policy::http(&st.config.load().upstream_opts);
    let transport = HttpTransport {
        st,
        ob,
        header_timeout: budget.header_timeout,
    };
    let result = budget
        .run(
            Loop {
                st,
                transport,
                policy,
                route: &mut route,
                info,
                tracker: trk,
            }
            .run(),
        )
        .await;
    let result = match result {
        Ok(result) => result,
        Err(mut response) => {
            let phase = match info.phase {
                Phase::Selecting | Phase::Holding => &info.prior,
                ref p => p,
            };
            phase.timeout(&mut info.attempts, &mut response);
            Err(response)
        }
    };
    info.tried.clone_from(&route.exclude);
    let chosen = result.map(|(accepted, account)| Chosen {
        resp: match accepted {
            Accepted::Connected(response) => response,
            Accepted::Passthrough {
                status,
                headers,
                body,
            } => rebuild(status, &headers, body),
        },
        attempt: QuotaAttempt::new(st, account, &route),
        route,
        idle: budget.idle,
        tier: ob.tier,
    })?;
    // SSE and native images must wait for actual output.
    if !chosen.route.images
        && !chosen.route.model.is_empty()
        && chosen.resp.status().is_success()
        && !crate::http::pump::is_sse(chosen.resp.headers(), ob.expect_sse)
    {
        info.content_ok(st, &chosen.route, &chosen.attempt.account);
    }
    Ok(chosen)
}

pub(crate) fn others_usable(
    st: &AppState,
    accounts: &[ciallopa_core::Account],
    route: &RouteRequest,
    id: &AccountId,
) -> bool {
    st.router.usable_other(route, id, accounts)
}

/// Report an outcome and name a newly applied cooldown for this model.
pub(crate) fn report_cooling(
    st: &AppState,
    route: &RouteRequest,
    id: &AccountId,
    outcome: &Outcome,
) -> Option<Cooled> {
    let before = st.router.model_cooling_until(id, &route.model).is_some();
    st.router.report(route, id, outcome);
    (!before && st.router.model_cooling_until(id, &route.model).is_some()).then_some(Cooled::Plain)
}

pub(crate) fn rebuild(status: u16, h: &HeaderMap, b: Bytes) -> reqwest::Response {
    let mut r = http::Response::new(b);
    *r.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    *r.headers_mut() = h.clone();
    reqwest::Response::from(r)
}

/// Disk I/O and transient refresh failures do not invalidate credentials.
pub(crate) fn cools_on_credentials_error(e: &AuthError) -> bool {
    !matches!(e, AuthError::Io(_) | AuthError::Refresh(_))
}

/// `x-retry-metadata: NO_MORE_RETRY`: do not retry on the same account (switching is fine).
pub(crate) fn no_more_retry(h: &HeaderMap) -> bool {
    h.get_all("x-retry-metadata")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| v.to_ascii_uppercase().contains("NO_MORE_RETRY"))
}

/// Never cool the last usable account. `retry_after` only lengthens a streak cooldown.
pub(crate) fn overload_outcome(
    st: &AppState,
    route: &RouteRequest,
    id: &AccountId,
    others: bool,
    retry_after: Option<Duration>,
) -> Outcome {
    let c = st.config.load();
    let o = &c.upstream_opts;
    Outcome::Overloaded {
        streak: o.overload_streak,
        base: Duration::from_secs(o.overload_cooldown_secs),
        max: Duration::from_secs(o.overload_cooldown_max_secs),
        cool: others
            && (!st.router.is_known_supporter(id, &route.model)
                || st
                    .router
                    .has_usable_supporter(route, id, &st.accounts.accounts())),
        retry_after,
    }
}

#[cfg(test)]
mod stream_lifecycle_tests {
    use super::*;

    #[tokio::test]
    async fn exhausted_preparation_budget_does_not_start_another_attempt() {
        let polled = std::cell::Cell::new(false);
        let mut budget = Preparation {
            budget: crate::budget::PreparationBudget::new(Duration::ZERO),
            header_timeout: Duration::from_secs(1),
            idle: Duration::from_secs(1),
        };
        let response = budget.run(async { polled.set(true) }).await.unwrap_err();
        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
        assert!(
            !polled.get(),
            "no credential lookup, routing or send after budget exhaustion"
        );
    }
}

#[cfg(test)]
mod quota_tests {
    use super::*;

    #[test]
    fn hold_boundaries_and_remaining_budget() {
        use CooldownReason::*;
        let secs = Duration::from_secs;
        for (delay, held, cap, reason, expected) in [
            (
                10,
                0,
                WS_HOLD_MAX,
                Overloaded,
                Cooling::Hold(Duration::from_millis(10050)),
            ),
            (
                12,
                0,
                WS_HOLD_MAX,
                Overloaded,
                Cooling::RetryAfter(secs(12)),
            ),
            (
                20,
                0,
                Duration::MAX,
                Overloaded,
                Cooling::Hold(Duration::from_millis(20050)),
            ),
            (
                20,
                1,
                Duration::MAX,
                Transient,
                Cooling::RetryAfter(secs(20)),
            ),
            (
                21,
                0,
                Duration::MAX,
                RateLimited,
                Cooling::RetryAfter(secs(21)),
            ),
            (21, 0, Duration::MAX, UsageLimit, Cooling::Quota),
            (21, 0, Duration::MAX, Auth, Cooling::Long),
            (21, 0, Duration::MAX, PaymentRequired, Cooling::Long),
            (21, 0, Duration::MAX, WorkspaceDeactivated, Cooling::Long),
        ] {
            assert_eq!(
                Cooling::decide(secs(20), secs(delay), reason, secs(held), cap),
                expected
            );
        }
    }

    #[test]
    fn credential_errors_that_cool() {
        assert!(!cools_on_credentials_error(&AuthError::Refresh(
            "timeout".into()
        )));
        assert!(!cools_on_credentials_error(&AuthError::Io(
            std::io::Error::other("x")
        )));
        assert!(cools_on_credentials_error(&AuthError::ReloginRequired));
    }
}
