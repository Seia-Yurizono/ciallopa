//! What a client is told about quota and recovery describes the pool, not the one account that
//! happened to answer: errors ([`settle`]) and usage meters ([`headers`], [`event`], [`usage`]).
//! The router always observes the account's own values first.
use crate::attempt::{Cooling, SendInfo};
use crate::{errors, timing, AppState};
use axum::response::Response;
use bytes::{Bytes, BytesMut};
use ciallopa_core::catalog::ErrorCode;
use ciallopa_core::{
    AccountId, CooldownReason, PoolRecovery, QuotaSnapshot, QuotaWindow, RouteRequest,
};
use ciallopa_routing::quota::{is_named_meter, limit_flag, parse_usage_body, FULL_FRACTION};
use ciallopa_routing::{parse_quota_at, parse_quota_event_headers_value};
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use serde_json::{json, Value};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Upstream reset times and router cooldowns are measured at slightly different moments.
const CLOCK_SLACK: Duration = Duration::from_secs(5);

/// Longest hold a request gets while every account cools down (`cooldown_wait_secs`).
pub(crate) fn hold_budget(st: &AppState) -> Duration {
    timing::Timing::capture(&st.config.load()).cooldown_wait
}

/// Another account than `account`, not tried yet, is usable or recovers within the hold left.
pub(crate) fn another_in_time(
    st: &AppState,
    route: &RouteRequest,
    account: &AccountId,
    held: Duration,
) -> bool {
    let mut route = route.clone();
    route.exclude.push(account.clone());
    match st.router.pool_recovery(&route, &st.accounts.accounts()) {
        None => false,
        Some(PoolRecovery::Usable) => true,
        Some(PoolRecovery::Cooling {
            retry_after,
            reason,
            ..
        }) => matches!(
            Cooling::decide(hold_budget(st), retry_after, reason, held, Duration::MAX),
            Cooling::Hold(_)
        ),
    }
}

/// The refusal for a pool that recovers in `retry_after`, without holding any longer.
pub(crate) fn refusal(
    st: &AppState,
    retry_after: Duration,
    quota: bool,
    reason: CooldownReason,
) -> Response {
    Cooling::decide(
        hold_budget(st),
        retry_after,
        reason,
        Duration::ZERO,
        Duration::ZERO,
    )
    .respond(st, retry_after, quota)
}

/// Check a final error that names a usage limit or a recovery time against the whole pool,
/// accounts tried by this request included. A true one passes unchanged. Otherwise the client
/// gets the transient failure of an account that still has quota, or the pool's first recovery.
pub(crate) fn settle(
    st: &AppState,
    route: &RouteRequest,
    info: &mut SendInfo,
    response: Response,
) -> Response {
    let mut route = route.clone();
    route.exclude.clone_from(&info.unfit);
    let recovery = st.router.pool_recovery(&route, &st.accounts.accounts());
    let mut response = settled(st, &route, recovery, info, response);
    let Some(errors::Origin(account)) = response.extensions().get().cloned() else {
        return response;
    };
    headers(st, &route, &account, response.headers_mut());
    if let Some(PoolRecovery::Cooling { retry_after, .. }) = recovery {
        if shared(st, &route, &account) {
            drop_later_resets(response.headers_mut(), retry_after + CLOCK_SLACK);
        }
    }
    response
}

/// `route.exclude` holds only the accounts that cannot serve the request at all.
fn settled(
    st: &AppState,
    route: &RouteRequest,
    recovery: Option<PoolRecovery>,
    info: &mut SendInfo,
    response: Response,
) -> Response {
    let Some(told) = response.extensions().get::<errors::Recovery>().copied() else {
        return response;
    };
    let origin = response.extensions().get::<errors::Origin>();
    match recovery {
        None => response,
        // Advice of an upstream that is short of capacity, not a claim about the pool.
        Some(PoolRecovery::Usable) if !told.usage_limit && origin.is_some() => response,
        Some(PoolRecovery::Usable) => info.transient.take().unwrap_or_else(|| {
            errors::local(
                StatusCode::SERVICE_UNAVAILABLE,
                errors::SRC_LOCAL,
                ErrorCode::ServerIsOverloaded.as_str(),
                None,
            )
        }),
        Some(PoolRecovery::Cooling {
            retry_after,
            quota,
            reason,
        }) => {
            let in_time = match told.after {
                Some(after) => after <= retry_after + CLOCK_SLACK,
                // Nothing to check. It is the pool's answer only if the account is the pool.
                None => {
                    !told.usage_limit || origin.is_none_or(|origin| !shared(st, route, &origin.0))
                }
            };
            if in_time && (reason == CooldownReason::UsageLimit || !told.usage_limit) {
                return response;
            }
            // An earlier transient failure would not say when this cooldown ends.
            refusal(st, retry_after, quota, reason)
        }
    }
}

/// The request may use another account than `account`, now or after a cooldown.
fn shared(st: &AppState, route: &RouteRequest, account: &AccountId) -> bool {
    let mut route = route.clone();
    route.exclude.push(account.clone());
    st.router
        .pool_recovery(&route, &st.accounts.accounts())
        .is_some()
}

/// Drop every `x-codex-*` reset time later than `limit` from now, or unreadable.
fn drop_later_resets(h: &mut HeaderMap, limit: Duration) {
    let latest = (SystemTime::now() + limit)
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let later: Vec<HeaderName> = h
        .iter()
        .filter(|(name, value)| {
            let name = name.as_str();
            let limit = if name.ends_with("-reset-at") {
                latest
            } else if name.ends_with("-reset-after-seconds") {
                limit
            } else {
                return false;
            };
            name.starts_with("x-codex-")
                && !value
                    .to_str()
                    .ok()
                    .and_then(|v| v.trim().parse::<f64>().ok())
                    .is_some_and(|secs| secs <= limit.as_secs_f64())
        })
        .map(|(name, _)| name.clone())
        .collect();
    for name in later {
        h.remove(name);
    }
}

// ---------------- meters ----------------

fn is_full(used_percent: f64) -> bool {
    used_percent / 100.0 >= FULL_FRACTION
}

/// Windows to show instead of `account`'s used-up ones; `None` when the pool is used up too.
fn pool_windows(st: &AppState, route: &RouteRequest, account: &AccountId) -> Option<QuotaSnapshot> {
    st.router
        .other_with_quota(route, account, &st.accounts.accounts())
}

/// Percent (never rounded up to a full window), window minutes, seconds left, reset time.
fn window_fields(w: Option<&QuotaWindow>) -> Option<(u64, u64, u64, u64)> {
    let w = w.filter(|w| !is_full(w.used_percent))?;
    let reset = w.resets_at?;
    Some((
        w.used_percent as u64,
        w.window_minutes?,
        reset.duration_since(SystemTime::now()).ok()?.as_secs(),
        reset.duration_since(UNIX_EPOCH).ok()?.as_secs(),
    ))
}

/// `x-codex-limit-reached` / `x-codex-allowed` of the subscription, like [`limit_flag`].
fn header_limit_flag(h: &HeaderMap) -> Option<bool> {
    let flag = |name: &str| {
        let value = h.get(name)?.to_str().ok()?;
        value.trim().to_ascii_lowercase().parse::<bool>().ok()
    };
    let reached = flag("x-codex-limit-reached");
    let allowed = flag("x-codex-allowed");
    (!is_named_meter(h) && (reached.is_some() || allowed.is_some()))
        .then_some(reached == Some(true) || allowed == Some(false))
}

/// Tell the router what raw response headers say about the usage limit, after their windows.
/// The client may see the windows of another account instead ([`headers`]).
pub(crate) fn observe_limit_headers(
    st: &AppState,
    account: &AccountId,
    h: &HeaderMap,
    at: Option<SystemTime>,
) {
    if let (Some(reached), Some(at)) = (header_limit_flag(h), at) {
        st.router.observe_limit(account, reached, at);
    }
}

/// Subscription windows in downstream response headers.
pub(crate) fn headers(st: &AppState, route: &RouteRequest, account: &AccountId, h: &mut HeaderMap) {
    let full = parse_quota_at(h, SystemTime::now()).is_some_and(|q| {
        [q.primary, q.secondary]
            .iter()
            .flatten()
            .any(|w| is_full(w.used_percent))
    });
    if !full && header_limit_flag(h) != Some(true) {
        return;
    }
    let Some(pool) = pool_windows(st, route, account) else {
        return;
    };
    let stale: Vec<HeaderName> = h
        .keys()
        .filter(|k| {
            let k = k.as_str();
            k.starts_with("x-codex-primary-")
                || k.starts_with("x-codex-secondary-")
                || matches!(
                    k,
                    "x-codex-limit-reached" | "x-codex-allowed" | "x-codex-rate-limit-reached-type"
                )
        })
        .cloned()
        .collect();
    for name in stale {
        h.remove(name);
    }
    for (names, window) in [
        (
            [
                "x-codex-primary-used-percent",
                "x-codex-primary-window-minutes",
                "x-codex-primary-reset-after-seconds",
                "x-codex-primary-reset-at",
            ],
            &pool.primary,
        ),
        (
            [
                "x-codex-secondary-used-percent",
                "x-codex-secondary-window-minutes",
                "x-codex-secondary-reset-after-seconds",
                "x-codex-secondary-reset-at",
            ],
            &pool.secondary,
        ),
    ] {
        if let Some((used, minutes, after, at)) = window_fields(window.as_ref()) {
            for (name, value) in names.into_iter().zip([used, minutes, after, at]) {
                h.insert(name, HeaderValue::from(value));
            }
        }
    }
}

/// Replace the windows of a used-up `rate_limit(s)` object; `false` leaves it as it is.
fn limits(
    st: &AppState,
    route: &RouteRequest,
    account: &AccountId,
    limits: Option<&mut Value>,
) -> bool {
    let Some(limits) = limits.filter(|l| l.is_object()) else {
        return false;
    };
    const WINDOWS: [(&str, bool, bool); 4] = [
        // name, primary, `/wham/usage` shape
        ("primary", true, false),
        ("secondary", false, false),
        ("primary_window", true, true),
        ("secondary_window", false, true),
    ];
    let full = WINDOWS.iter().any(|(name, ..)| {
        let used = &limits[*name];
        ["used_percent", "usedPercent"]
            .iter()
            .any(|k| used[*k].as_f64().is_some_and(is_full))
    });
    if !full && limit_flag(limits) != Some(true) {
        return false;
    }
    let Some(pool) = pool_windows(st, route, account) else {
        return false;
    };
    for (name, value) in [
        ("allowed", true),
        ("limit_reached", false),
        ("limitReached", false),
    ] {
        if let Some(flag) = limits.get_mut(name) {
            *flag = value.into();
        }
    }
    for (name, primary, usage) in WINDOWS {
        let Some(shown) = limits.get_mut(name) else {
            continue;
        };
        let window = if primary {
            &pool.primary
        } else {
            &pool.secondary
        };
        *shown = window_fields(window.as_ref()).map_or(Value::Null, |(used, mins, after, at)| {
            let mut w = json!({"used_percent": used, "reset_after_seconds": after, "reset_at": at});
            if usage {
                w["limit_window_seconds"] = (mins * 60).into();
            } else {
                w["window_minutes"] = mins.into();
            }
            w
        });
    }
    true
}

/// A `codex.rate_limits` event of the subscription, after its windows were observed.
/// Returns the event to send instead, if any.
pub(crate) fn event(
    st: &AppState,
    route: &RouteRequest,
    account: &AccountId,
    event: &Value,
) -> Option<Value> {
    if event["type"] != "codex.rate_limits"
        || parse_quota_event_headers_value(event).is_none_or(|h| is_named_meter(&h))
    {
        return None;
    }
    let key = ["rate_limits", "rateLimit"]
        .into_iter()
        .find(|k| event.get(*k).is_some_and(|v| !v.is_null()))?;
    if let (Some(reached), Some(at)) = (limit_flag(&event[key]), route.attempt_at) {
        st.router.observe_limit(account, reached, at);
    }
    let mut event = event.clone();
    limits(st, route, account, event.get_mut(key)).then_some(event)
}

/// A `GET /wham/usage` answer: observe it, then return the body to send instead, if any.
pub(crate) fn usage(
    st: &AppState,
    route: &RouteRequest,
    account: &AccountId,
    body: &[u8],
) -> Option<Bytes> {
    let mut body: Value = serde_json::from_slice(body).ok()?;
    let now = SystemTime::now();
    let at = route.attempt_at.unwrap_or(now);
    st.router
        .observe_quota(account, &parse_usage_body(&body, now), at);
    if let Some(reached) = body.get("rate_limit").and_then(limit_flag) {
        st.router.observe_limit(account, reached, at);
    }
    if !limits(st, route, account, body.get_mut("rate_limit")) {
        return None;
    }
    if let Some(reached_type) = body.get_mut("rate_limit_reached_type") {
        *reached_type = Value::Null;
    }
    Some(body.to_string().into())
}

/// The meter of one SSE response.
pub(crate) struct SseMeter {
    pub st: AppState,
    pub route: RouteRequest,
    pub account: AccountId,
}

impl SseMeter {
    /// The replacement of one raw SSE event, keeping its other fields.
    pub(crate) fn rewrite(&self, raw: &[u8]) -> Option<Bytes> {
        let text = std::str::from_utf8(raw).ok()?;
        if !text.contains("codex.rate_limits") {
            return None;
        }
        let data: Value = serde_json::from_str(&crate::sse::data(raw)?).ok()?;
        let data = event(&self.st, &self.route, &self.account, &data)?;
        let mut out: String = text
            .split(['\r', '\n'])
            .filter(|line| !line.is_empty() && !line.starts_with("data"))
            .flat_map(|line| [line, "\n"])
            .collect();
        out.push_str(&format!("data: {data}\n\n"));
        Some(out.into())
    }

    /// The same for a whole buffered prelude, whose last event may be incomplete.
    pub(crate) fn rewrite_all(&self, buf: Bytes) -> Bytes {
        let mut out = BytesMut::with_capacity(buf.len());
        let mut framer = crate::sse::Framer::new(buf.len());
        for frame in framer.push(buf) {
            let (crate::sse::Frame::Event(raw) | crate::sse::Frame::Oversize(raw)) = frame;
            out.extend_from_slice(&self.rewrite(&raw).unwrap_or(raw));
        }
        if let Some(tail) = framer.finish() {
            out.extend_from_slice(&tail);
        }
        out.freeze()
    }
}
