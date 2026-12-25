//! Quota / retry-after parsing. Ports CPA `helps/codex_quota.go`
//! (`ParseCodexQuotaEventHeaders`), `codex_retry_after.go` and
//! `codex_executor_terminal.go` (`parseCodexRetryAfter`, `isCodexUsageLimitError`).
use ciallopa_core::{
    retry_after::{parse, Format},
    CycleShareBaseline, CycleShareKeyUsage, CycleShareSnapshot, ExternalCredits,
    ExternalCreditsError, ExternalCreditsUpdate, ExternalFit, QuotaSnapshot, QuotaWindow,
    RESET_TOLERANCE_SECS,
};
use http::{HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;
use std::collections::BTreeSet;
use std::time::{Duration, SystemTime};

// Relative reset headers can carry subsecond precision.
const RESET_TOLERANCE_MS: i64 = RESET_TOLERANCE_SECS * 1000;
const MAX_ADDITIONAL: usize = 8;
/// CPA `codexMaxHeaderRetryAfter`.
pub const MAX_HEADER_RETRY_AFTER: Duration = Duration::from_secs(6 * 3600);

fn hget<'a>(h: &'a HeaderMap, n: &str) -> Option<&'a str> {
    h.get(n)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn window(h: &HeaderMap, prefix: &str, now: SystemTime) -> Option<QuotaWindow> {
    let used: f64 = hget(h, &format!("{prefix}-used-percent"))?.parse().ok()?;
    if !(0.0..=100.0).contains(&used) || used.is_nan() {
        return None;
    }
    let window_minutes = hget(h, &format!("{prefix}-window-minutes"))
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|m| *m > 0);
    let resets_at = hget(h, &format!("{prefix}-reset-at"))
        .and_then(|s| s.parse::<i64>().ok())
        .filter(|s| *s > 0)
        .and_then(|s| SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(s as u64)))
        .or_else(|| {
            hget(h, &format!("{prefix}-reset-after-seconds"))
                .and_then(|s| s.parse::<f64>().ok())
                .and_then(|s| Duration::try_from_secs_f64(s).ok())
                .and_then(|duration| now.checked_add(duration))
        });
    Some(QuotaWindow {
        used_percent: used,
        window_minutes,
        resets_at,
    })
}

/// Lowercased `x-codex-plan-type` header (`free`, `plus`, `pro`, …).
pub fn parse_plan(headers: &HeaderMap) -> Option<String> {
    hget(headers, "x-codex-plan-type").map(str::to_ascii_lowercase)
}

/// Base (`x-codex-primary-*` / `x-codex-secondary-*`) windows and plan from response headers.
pub fn parse_quota(headers: &HeaderMap) -> Option<QuotaSnapshot> {
    parse_quota_at(headers, SystemTime::now())
}

/// A named meter can reuse the same primary/secondary fields as the subscription.
/// Native image selectors instead point at separate x-image-gen-* / x-imagegen-premium-* headers.
pub fn is_named_meter(headers: &HeaderMap) -> bool {
    let named = |id: &str| !id.eq_ignore_ascii_case("codex");
    [
        "x-codex-metered-limit-name",
        "x-codex-limit-id",
        "x-codex-limit-name",
    ]
    .iter()
    .any(|key| hget(headers, key).is_some_and(named))
        || hget(headers, "x-codex-active-limit").is_some_and(|id| {
            named(id)
                && !id.eq_ignore_ascii_case("image_gen")
                && !id.eq_ignore_ascii_case("imagegen_premium")
        })
}

pub fn parse_quota_at(headers: &HeaderMap, now: SystemTime) -> Option<QuotaSnapshot> {
    if is_named_meter(headers) {
        return None;
    }
    let s = QuotaSnapshot {
        primary: window(headers, "x-codex-primary", now),
        secondary: window(headers, "x-codex-secondary", now),
        plan: parse_plan(headers),
    };
    (s.primary.is_some() || s.secondary.is_some() || s.plan.is_some()).then_some(s)
}

#[test]
fn named_headers_cannot_publish_subscription_windows_or_change_the_plan() {
    let mut h = HeaderMap::new();
    h.insert("x-codex-plan-type", HeaderValue::from_static("pro"));
    h.insert(
        "x-codex-secondary-used-percent",
        HeaderValue::from_static("100"),
    );
    for key in [
        "x-codex-active-limit",
        "x-codex-limit-id",
        "x-codex-metered-limit-name",
    ] {
        h.insert(key, HeaderValue::from_static("codex"));
        assert!(parse_quota(&h).unwrap().secondary.is_some());
        h.insert(key, HeaderValue::from_static("another_meter"));
        assert!(parse_quota(&h).is_none(), "{key}");
        h.remove(key);
    }
    let payload = br#"{"type":"codex.rate_limits","limit_id":"other","metered_limit_name":"codex","plan_type":"plus"}"#;
    assert!(parse_quota(&parse_quota_event_headers(payload).unwrap()).is_none());
}

/// Only the live long cycle covers included quota for key shares.
pub fn long_window(q: &QuotaSnapshot, now: SystemTime) -> Option<&QuotaWindow> {
    q.primary
        .iter()
        .chain(&q.secondary)
        .find(|w| w.is_long() && w.resets_at.is_some_and(|t| t > now))
}

pub(super) fn ms(t: SystemTime) -> i64 {
    t.duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

#[derive(Default, PartialEq)]
pub(super) struct CycleShareState {
    pub baseline: CycleShareBaseline,
    pub current_used_pct: f64,
}

impl CycleShareState {
    pub fn reset(at: SystemTime) -> Self {
        Self {
            baseline: CycleShareBaseline {
                baseline_started_ms: ms(at),
                key_credits_complete: true,
                fresh_reset: true,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn advance_cursor(&mut self, at: SystemTime) -> bool {
        let at = ms(at);
        if self.baseline.checkpoint_at_ms.is_none_or(|last| at > last) {
            self.baseline.checkpoint_at_ms = Some(at);
            self.baseline.checkpoint_usage_count = 0;
            self.baseline.checkpoint_usage_ids.clear();
            return true;
        }
        false
    }

    fn unassign(ledger: &mut CycleShareBaseline) {
        // Keep the high-water mark. This growth is no longer explained by a
        // local completion, so a rounding credit cannot cross it.
        ledger.pending_attempt_id = None;
        ledger.pending_pct = 0.0;
        ledger.carry_pct = 0.0;
        ledger.recent_clean_steps.clear();
    }

    pub fn abandon_attempt(&mut self, attempt_id: i64) -> bool {
        if self.baseline.pending_attempt_id != Some(attempt_id) {
            return false;
        }
        Self::unassign(&mut self.baseline);
        true
    }

    pub fn observe(
        state: &mut Option<Self>,
        window: &QuotaWindow,
        at: SystemTime,
        now: SystemTime,
        attempt_id: Option<i64>,
    ) -> bool {
        let resets_at_ms = ms(window.resets_at.expect("live window"));
        let window_minutes = window.window_minutes.expect("long window") as u32;
        let pct = window.used_percent;
        let cycle = state.get_or_insert_with(|| Self {
            baseline: CycleShareBaseline {
                baseline_started_ms: ms(at),
                key_credits_complete: true,
                baseline_used_pct: pct,
                resets_at_ms,
                window_minutes,
                high_water_pct: pct,
                ..Default::default()
            },
            current_used_pct: pct,
        });
        let old = &cycle.baseline;
        if !old.fresh_reset
            && window_minutes == old.window_minutes
            && resets_at_ms.saturating_add(RESET_TOLERANCE_MS) < old.resets_at_ms
        {
            return false;
        }
        // Match the usage classifier's five-point threshold. A small correction
        // within the same cycle is not a reset unless usage goes all the way to zero.
        let restarted = !old.fresh_reset
            && (old.resets_at_ms <= ms(now)
                || resets_at_ms > old.resets_at_ms.saturating_add(RESET_TOLERANCE_MS)
                || cycle.current_used_pct - pct >= 5.0
                || (cycle.current_used_pct > 0.0 && pct == 0.0));
        if restarted {
            *cycle = Self::reset(at);
        }
        let advanced = cycle.advance_cursor(at);
        let ledger = &mut cycle.baseline;
        let changed = restarted
            || advanced
            || ledger.window_minutes != window_minutes
            || ledger.resets_at_ms != resets_at_ms
            || ledger.fresh_reset
            || cycle.current_used_pct != pct;
        ledger.window_minutes = window_minutes;
        ledger.resets_at_ms = resets_at_ms;
        ledger.fresh_reset = false;
        cycle.current_used_pct = pct;
        ledger.last_used_pct = Some(pct);
        let delta = pct - ledger.high_water_pct;
        if delta <= 0.0 {
            return changed;
        }
        ledger.high_water_pct = pct;
        let total: f64 = ledger.interval_weights.values().sum();
        let superseded =
            ledger.pending_attempt_id.is_some() && ledger.pending_attempt_id != attempt_id;
        if superseded || (total == 0.0 && attempt_id.is_none()) {
            Self::unassign(ledger);
        }
        if total == 0.0 {
            if attempt_id.is_some() {
                // A stream can report its quota before its usage. Keep the
                // rounding credit until we know whether this attempt completes.
                ledger.pending_attempt_id = attempt_id;
                ledger.pending_pct += delta;
            }
            return true;
        }
        let priced = std::mem::replace(&mut ledger.iw_all_priced, true);
        Self::learn_slope(ledger, delta, total, priced);
        let local = Self::local_pct(ledger, delta, total, priced).unwrap_or(delta);
        for (label, weight) in std::mem::take(&mut ledger.interval_weights) {
            *ledger.settled_pct.entry(label).or_default() += local * (weight / total);
        }
        ledger.unsettled_weight = Some(0.0);
        ledger.settled_at_ms = ledger.checkpoint_at_ms;
        true
    }

    /// Only a stable run of small, fully priced steps can raise this cycle's
    /// reference. A single expensive completion must not set the rate.
    fn learn_slope(ledger: &mut CycleShareBaseline, delta: f64, total: f64, priced: bool) {
        const MIN_SPAN: f64 = 5.0;
        let steps = &mut ledger.recent_clean_steps;
        if !priced || delta >= MIN_SPAN {
            steps.clear();
            return;
        }
        steps.push((delta, total));
        let mut start = steps.len();
        let (mut span, mut credits) = (0.0, 0.0);
        let (mut min, mut max) = (f64::INFINITY, 0.0_f64);
        for (index, &(d, w)) in steps.iter().rev().enumerate() {
            // Before dropping the previous endpoint, also use its lower bound
            // if the extended run is still stable. This tightens the one-point
            // rounding bound without retaining a longer history.
            let extending = span >= MIN_SPAN;
            let count = index + 1;
            if !extending {
                start = steps.len() - count;
            }
            span += d;
            credits += w;
            min = min.min(w / d);
            max = max.max(w / d);
            if span >= MIN_SPAN && count >= 3 && min >= 0.75 * max {
                let candidate = credits / (span + 1.0);
                ledger.ref_slope = Some(ledger.ref_slope.map_or(candidate, |s| s.max(candidate)));
            }
            if extending {
                break;
            }
        }
        steps.drain(..start);
    }

    /// Preserve at most one point of rounding credit for the next increase.
    fn local_pct(
        ledger: &mut CycleShareBaseline,
        delta: f64,
        weight: f64,
        priced: bool,
    ) -> Option<f64> {
        let slope = ledger.ref_slope.filter(|_| priced)?;
        let available = ledger.carry_pct + weight / slope;
        let local = delta.min(available);
        ledger.carry_pct = (available - local).clamp(0.0, 1.0);
        Some(local)
    }

    pub fn record(
        &mut self,
        label: &str,
        weight: f64,
        sent_at: SystemTime,
        request_id: Option<i64>,
        priced: bool,
    ) -> bool {
        if weight <= 0.0 || !weight.is_finite() || ms(sent_at) < self.baseline.baseline_started_ms {
            return false;
        }
        self.advance_cursor(sent_at);
        let ledger = &mut self.baseline;
        if ledger.checkpoint_at_ms == Some(ms(sent_at)) {
            ledger.checkpoint_usage_count += 1;
            if let Some(id) = request_id {
                ledger.checkpoint_usage_ids.push(id);
            }
        }
        *ledger.key_credits.entry(label.to_owned()).or_default() += weight;
        let mut settled = 0.0;
        let mut consumed = false;
        if ledger.pending_pct > 0.0
            && request_id.is_some()
            && ledger.pending_attempt_id == request_id
        {
            let pending = std::mem::take(&mut ledger.pending_pct);
            ledger.pending_attempt_id = None;
            // Only a weight consumed here is an independent step. Otherwise
            // it will be part of the next interval and must not teach twice.
            if priced && ledger.ref_slope.is_some() {
                Self::learn_slope(ledger, pending, weight, priced);
            } else {
                ledger.recent_clean_steps.clear();
            }
            let local = Self::local_pct(ledger, pending, weight, priced);
            settled = local.unwrap_or(pending);
            consumed = local.is_some();
            ledger.settled_at_ms = ledger.checkpoint_at_ms;
        } else {
            // Without a slope a pending owner also joins the next interval,
            // but its weight has already explained the pending increase.
            *ledger.unsettled_weight.get_or_insert(0.0) += weight;
        }
        *ledger.settled_pct.entry(label.to_owned()).or_default() += settled;
        // With a reference, any unspent part is already in carry_pct.
        if !consumed {
            *ledger.interval_weights.entry(label.to_owned()).or_default() += weight;
            ledger.iw_all_priced &= priced;
        }
        true
    }

    fn distributable(&self) -> f64 {
        (100.0 - self.baseline.baseline_used_pct).max(0.0)
    }

    fn growth(&self) -> f64 {
        let b = &self.baseline;
        (b.high_water_pct - b.baseline_used_pct - b.pending_pct).max(0.0)
    }

    pub fn set_external(
        &mut self,
        update: ExternalCreditsUpdate,
        fit: Option<ExternalFit>,
        as_of_ms: i64,
    ) -> Result<bool, ExternalCreditsError> {
        let b = &self.baseline;
        if update.baseline_started_ms != b.baseline_started_ms
            || !ciallopa_core::same_reset_ms(update.resets_at_ms, b.resets_at_ms)
        {
            return Err(ExternalCreditsError::StaleCycle);
        }
        let total = update.checked_total()?;
        if total == 0.0 {
            return Ok(self.baseline.external.take().is_some());
        }
        let mut external = ExternalCredits {
            other: update.other,
            by_key: update.by_key,
            as_of_ms,
            adjustment_pct: Default::default(),
            fit,
        };
        external.by_key.retain(|_, v| *v != 0.0);
        if let Some(old) = self
            .baseline
            .external
            .as_mut()
            .filter(|old| old.other == external.other && old.by_key == external.by_key)
        {
            // A wider span can now support a fit without redistributing later settlements.
            if old.fit.is_none() && external.fit.is_some() {
                old.fit = external.fit;
                return Ok(true);
            }
            return Ok(false);
        }

        // Consume unattributed growth first. Never take points away from
        // settled keys if the checkpoint lacks complete local credit totals.
        let b = &self.baseline;
        let growth = self.growth();
        let settled: f64 = b.settled_pct.values().sum();
        let unassigned = (growth - settled).max(0.0);
        let local = if b.key_credits_complete {
            (b.key_credits.values().sum::<f64>() - b.unsettled_weight.unwrap_or_default()).max(0.0)
        } else {
            0.0
        };
        // Multiply first so an exact cap (e.g. 50 * 58 / 100 = 29) stays
        // reachable. Scale first only for inputs that overflow the product.
        let portion = |points: f64, part: f64, whole: f64| {
            let product = points * part;
            if product.is_finite() {
                product / whole
            } else {
                points * (part / whole)
            }
        };
        let combined = local + total; // Positive because a zero replacement cleared the overlay.
        let assigned = portion(growth, total, combined);
        if b.key_credits_complete && settled > 0.0 {
            let reduction = (assigned - unassigned).max(0.0);
            for (key, pct) in &b.settled_pct {
                external
                    .adjustment_pct
                    .insert(key.clone(), -portion(reduction, *pct, settled));
            }
        }
        // Cancel the external total before dividing to avoid rounding twice.
        for (key, credits) in &external.by_key {
            *external.adjustment_pct.entry(key.clone()).or_default() +=
                portion(growth, *credits, combined);
        }
        self.baseline.external = Some(external);
        Ok(true)
    }

    fn effective_used(&self, label: &str) -> f64 {
        let b = &self.baseline;
        let adjustment = b
            .external
            .as_ref()
            .and_then(|e| e.adjustment_pct.get(label));
        (b.settled_pct.get(label).copied().unwrap_or_default()
            + adjustment.copied().unwrap_or_default())
        .max(0.0)
    }

    pub fn exhausted(&self, label: Option<&str>, share: u8) -> bool {
        let available = self.distributable();
        let used = label.map_or(0.0, |label| self.effective_used(label));
        ciallopa_core::share_at_least(used, available * f64::from(share) / 100.0)
    }

    pub fn snapshot(&self) -> CycleShareSnapshot {
        let ledger = &self.baseline;
        let mut labels: BTreeSet<_> = ledger
            .settled_pct
            .keys()
            .chain(ledger.key_credits.keys())
            .collect();
        if let Some(e) = &ledger.external {
            labels.extend(e.by_key.keys().chain(e.adjustment_pct.keys()));
        }
        let mut keys = Vec::with_capacity(labels.len());
        let mut total = 0.0;
        for label in labels {
            let used_pct = self.effective_used(label);
            let credits = ledger.key_credits.get(label).copied().unwrap_or_default();
            let external_credits = ledger
                .external
                .as_ref()
                .and_then(|e| e.by_key.get(label).copied());
            if used_pct == 0.0 && credits == 0.0 && external_credits.unwrap_or_default() == 0.0 {
                continue;
            }
            total += used_pct;
            keys.push(CycleShareKeyUsage {
                label: label.clone(),
                weight_share: 0.0,
                used_pct,
                credits,
                external_credits,
            });
        }
        if total > 0.0 {
            for key in &mut keys {
                key.weight_share = key.used_pct / total;
            }
        }
        CycleShareSnapshot {
            window_minutes: ledger.window_minutes,
            resets_at_ms: ledger.resets_at_ms,
            baseline_started_ms: ledger.baseline_started_ms,
            baseline_used_pct: ledger.baseline_used_pct,
            current_used_pct: self.current_used_pct,
            distributable_pct: self.distributable(),
            unattributed_pct: (self.growth() - total).max(0.0),
            keys,
            external: ledger.external.clone(),
        }
    }
}

/// Purchased credits (点数) from `x-codex-credits-*`, parsed like Codex
/// (`parse_credits_snapshot`): both flags are required, the balance is optional.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CreditsHeader {
    pub has_credits: bool,
    pub unlimited: bool,
    pub balance: Option<f64>,
}

fn header_bool(h: &HeaderMap, n: &str) -> Option<bool> {
    let raw = hget(h, n)?;
    if raw.eq_ignore_ascii_case("true") || raw == "1" {
        Some(true)
    } else if raw.eq_ignore_ascii_case("false") || raw == "0" {
        Some(false)
    } else {
        None
    }
}

pub fn parse_credits(h: &HeaderMap) -> Option<CreditsHeader> {
    Some(CreditsHeader {
        has_credits: header_bool(h, "x-codex-credits-has-credits")?,
        unlimited: header_bool(h, "x-codex-credits-unlimited")?,
        balance: hget(h, "x-codex-credits-balance")
            .and_then(|b| b.parse::<f64>().ok())
            .filter(|b| b.is_finite()),
    })
}

/// A live window at this used fraction is full: the upstream keeps serving from purchased
/// credits (点数) when the account has them, so it is avoided while others have quota.
pub const FULL_FRACTION: f64 = 1.0;

/// Highest live used fraction (0..=1) across windows; windows whose reset passed are ignored.
pub fn max_used_fraction(q: &QuotaSnapshot, now: SystemTime) -> f64 {
    [&q.primary, &q.secondary]
        .into_iter()
        .flatten()
        .filter(|w| w.resets_at.is_none_or(|r| r > now))
        .map(|w| w.used_percent / 100.0)
        .fold(0.0, f64::max)
}

/// Time until every full window has reset: a used-up account serves again only then.
pub fn full_window_delay(q: &QuotaSnapshot, now: SystemTime) -> Option<Duration> {
    [&q.primary, &q.secondary]
        .into_iter()
        .flatten()
        .filter(|w| w.used_percent / 100.0 >= FULL_FRACTION)
        .filter_map(|w| w.resets_at?.duration_since(now).ok())
        .filter(|delay| !delay.is_zero())
        .max()
}

/// `limit_reached` / `allowed` of a `rate_limit(s)` object: `Some(true)` = used up.
pub fn limit_flag(limits: &Value) -> Option<bool> {
    let flag = |paths: &[&str]| first(limits, paths).and_then(Value::as_bool);
    let reached = flag(&["limit_reached", "limitReached"]);
    let allowed = flag(&["allowed"]);
    (reached.is_some() || allowed.is_some())
        .then_some(reached == Some(true) || allowed == Some(false))
}

/// Subscription windows and plan of a `GET /wham/usage` answer.
pub fn parse_usage_body(body: &Value, now: SystemTime) -> QuotaSnapshot {
    let window = |name: &str| {
        let w = body.get("rate_limit")?.get(name)?;
        let used_percent = w.get("used_percent")?.as_f64()?;
        let seconds = |k: &str| {
            let n = w.get(k)?.as_u64().filter(|n| *n > 0)?;
            Some(Duration::from_secs(n))
        };
        (0.0..=100.0).contains(&used_percent).then(|| QuotaWindow {
            used_percent,
            window_minutes: seconds("limit_window_seconds").map(|d| d.as_secs() / 60),
            resets_at: seconds("reset_at")
                .and_then(|d| SystemTime::UNIX_EPOCH.checked_add(d))
                .or_else(|| now.checked_add(seconds("reset_after_seconds")?)),
        })
    };
    QuotaSnapshot {
        primary: window("primary_window"),
        secondary: window("secondary_window"),
        plan: first_str(body, &["plan_type"]).map(|p| p.to_ascii_lowercase()),
    }
}

// ---------------- event frames (SSE / WS) → headers ----------------

#[derive(PartialEq)]
enum Kind {
    Other,
    Error,
    RateLimits,
}

fn event_kind(p: &[u8]) -> Kind {
    let end = p.len().min(256);
    let ws = |c: u8| matches!(c, b' ' | b'\t' | b'\r' | b'\n');
    let mut i = 0;
    while i + 6 < end {
        if &p[i..i + 6] != b"\"type\"" {
            i += 1;
            continue;
        }
        let mut j = i + 6;
        while j < end && ws(p[j]) {
            j += 1;
        }
        if j >= end || p[j] != b':' {
            i += 1;
            continue;
        }
        j += 1;
        while j < end && ws(p[j]) {
            j += 1;
        }
        for error in [&b"\"error\""[..], b"\"response.failed\""] {
            if p[j..end].starts_with(error) {
                return Kind::Error;
            }
        }
        let rl = b"\"codex.rate_limits\"";
        if j + rl.len() <= end && &p[j..j + rl.len()] == rl {
            return Kind::RateLimits;
        }
        i += 1;
    }
    Kind::Other
}

fn first<'a>(v: &'a Value, paths: &[&str]) -> Option<&'a Value> {
    paths
        .iter()
        .find_map(|p| v.get(*p).filter(|x| !x.is_null()))
}

fn scalar(v: &Value) -> Option<String> {
    let s = match v {
        Value::String(s) => s.trim().to_string(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        _ => return None,
    };
    (!s.is_empty()).then_some(s)
}

fn first_str(v: &Value, paths: &[&str]) -> Option<String> {
    paths.iter().find_map(|p| first(v, &[p]).and_then(scalar))
}

fn set(h: &mut HeaderMap, name: &str, val: &str) -> bool {
    match (
        HeaderName::from_bytes(name.as_bytes()),
        HeaderValue::from_str(val),
    ) {
        (Ok(n), Ok(v)) => {
            h.insert(n, v);
            true
        }
        _ => false,
    }
}

fn set_from(h: &mut HeaderMap, name: &str, obj: &Value, paths: &[&str]) -> bool {
    match first(obj, paths).and_then(scalar) {
        Some(s) => set(h, name, &s),
        None => false,
    }
}

fn as_i64(v: &Value) -> i64 {
    match v {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Value::String(s) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}
fn as_f64(v: &Value) -> f64 {
    match v {
        Value::Number(n) => n.as_f64().unwrap_or(0.0),
        Value::String(s) => s.trim().parse().unwrap_or(0.0),
        _ => 0.0,
    }
}

fn add_rate_limit(h: &mut HeaderMap, prefix: &str, info: Option<&Value>) -> bool {
    let Some(info) = info.filter(|v| v.is_object()) else {
        return false;
    };
    let mut changed = set_from(h, &format!("{prefix}Allowed"), info, &["allowed"]);
    changed |= set_from(
        h,
        &format!("{prefix}Limit-Reached"),
        info,
        &["limit_reached", "limitReached"],
    );
    for (name, cap) in [("primary", "Primary"), ("secondary", "Secondary")] {
        let Some(w) = first(info, &[name]).filter(|v| v.is_object()) else {
            continue;
        };
        let used = first(w, &["used_percent", "usedPercent"]);
        let mins = first(w, &["window_minutes", "windowMinutes"]);
        let ra = first(w, &["reset_after_seconds", "resetAfterSeconds"]);
        let rat = first(w, &["reset_at", "resetAt"]);
        let has_ra = ra.is_some_and(|v| as_i64(v) >= 0);
        let has_rat = rat.is_some_and(|v| as_i64(v) > 0);
        let (Some(used), Some(mins)) = (used, mins) else {
            continue;
        };
        let u = as_f64(used);
        if !(0.0..=100.0).contains(&u) || as_i64(mins) <= 0 || (!has_ra && !has_rat) {
            continue;
        }
        let wp = format!("{prefix}{cap}-");
        set_from(
            h,
            &format!("{wp}Used-Percent"),
            w,
            &["used_percent", "usedPercent"],
        );
        set_from(
            h,
            &format!("{wp}Window-Minutes"),
            w,
            &["window_minutes", "windowMinutes"],
        );
        if has_ra {
            set_from(
                h,
                &format!("{wp}Reset-After-Seconds"),
                w,
                &["reset_after_seconds", "resetAfterSeconds"],
            );
        }
        if has_rat {
            set_from(h, &format!("{wp}Reset-At"), w, &["reset_at", "resetAt"]);
        }
        changed = true;
    }
    changed
}

fn valid_ident(v: &str) -> bool {
    let v = v.trim();
    !v.is_empty()
        && v.len() <= 256
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}
fn valid_text(v: &str) -> bool {
    let v = v.trim();
    !v.is_empty() && v.len() <= 256 && !v.contains(['\r', '\n'])
}
fn normalize_ident(v: &str) -> Option<String> {
    let v = v.trim();
    if v.is_empty() || v.len() > 128 {
        return None;
    }
    let mut out = String::new();
    let mut last_dash = false;
    for c in v.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
            out.push(c);
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    let id = out
        .trim_matches(|c| matches!(c, '-' | '_' | '.'))
        .to_string();
    (valid_ident(&id)).then_some(id)
}

fn is_quota_header_name(name: &str) -> bool {
    let l = name.trim().to_ascii_lowercase();
    if l == "retry-after" || l.starts_with("x-ratelimit-") {
        return true;
    }
    if matches!(
        l.as_str(),
        "x-codex-active-limit" | "x-codex-plan-type" | "x-codex-limit-id"
    ) || l.starts_with("x-codex-credits-")
    {
        return true;
    }
    if !l.starts_with("x-codex-") {
        return false;
    }
    [
        "-allowed",
        "-limit-reached",
        "-limit-name",
        "-used-percent",
        "-window-minutes",
        "-reset-after-seconds",
        "-reset-at",
        "-over-secondary-limit-percent",
    ]
    .iter()
    .any(|m| l.contains(m))
}

/// CPA `ParseCodexQuotaEventHeaders`: `codex.rate_limits` frames / `error` and `response.failed`
/// frames (with `headers` of the error or of the event) → synthetic quota headers. `None` for
/// anything else.
pub fn parse_quota_event_headers(payload: &[u8]) -> Option<HeaderMap> {
    let kind = event_kind(payload);
    if kind == Kind::Other {
        return None;
    }
    let root: Value = serde_json::from_slice(payload).ok()?;
    quota_event_headers(&root, kind)
}

/// Extract quota headers from an event whose JSON has already been parsed.
pub fn parse_quota_event_headers_value(root: &Value) -> Option<HeaderMap> {
    let kind = match root.get("type")?.as_str()? {
        "error" | "response.failed" => Kind::Error,
        "codex.rate_limits" => Kind::RateLimits,
        _ => return None,
    };
    quota_event_headers(root, kind)
}

fn quota_event_headers(root: &Value, kind: Kind) -> Option<HeaderMap> {
    let mut h = HeaderMap::new();
    if kind == Kind::Error {
        // The error's own headers win, so they are set last. A meter named by either names all.
        let objects = [
            root.get("headers"),
            root.pointer("/response/error/headers"),
            root.pointer("/error/headers"),
        ];
        for (k, v) in objects
            .into_iter()
            .flatten()
            .filter_map(Value::as_object)
            .flatten()
        {
            if is_quota_header_name(k) {
                if let Some(s) = scalar(v) {
                    set(&mut h, &k.trim().to_ascii_lowercase(), &s);
                }
            }
        }
        return (!h.is_empty()).then_some(h);
    }
    let mut has = add_rate_limit(
        &mut h,
        "X-Codex-",
        first(root, &["rate_limits", "rateLimit"]),
    );
    if let Some(add) = first(root, &["additional_rate_limits", "additionalRateLimits"]) {
        let items: Vec<(String, &Value)> = match add {
            Value::Object(m) => m.iter().map(|(k, v)| (k.trim().to_string(), v)).collect(),
            Value::Array(a) => a
                .iter()
                .map(|v| {
                    (
                        first_str(v, &["limit_name", "limitName", "name"]).unwrap_or_default(),
                        v,
                    )
                })
                .collect(),
            _ => vec![],
        };
        let mut n = 0;
        for (name, v) in items {
            if n >= MAX_ADDITIONAL {
                break;
            }
            if name.is_empty() {
                continue;
            }
            let Some(id) = normalize_ident(&name) else {
                continue;
            };
            let info = first(v, &["rate_limit", "rateLimit"]).unwrap_or(v);
            let prefix = format!("X-Codex-Additional-{id}-");
            if add_rate_limit(&mut h, &prefix, Some(info)) {
                if valid_text(&name) {
                    set(&mut h, &format!("{prefix}Limit-Name"), &name);
                }
                has = true;
                n += 1;
            }
        }
    }
    has |= add_rate_limit(
        &mut h,
        "X-Codex-Code-Review-",
        first(root, &["code_review_rate_limits", "codeReviewRateLimits"]),
    );
    if let Some(c) = first(root, &["credits"]).filter(|v| v.is_object()) {
        has |= set_from(
            &mut h,
            "X-Codex-Credits-Has-Credits",
            c,
            &["has_credits", "hasCredits"],
        );
        has |= set_from(&mut h, "X-Codex-Credits-Unlimited", c, &["unlimited"]);
        has |= set_from(&mut h, "X-Codex-Credits-Balance", c, &["balance"]);
    }
    if let Some(p) = first_str(root, &["plan_type", "planType"]) {
        if valid_text(&p) {
            has |= set(&mut h, "X-Codex-Plan-Type", &p);
        }
    }
    if !has {
        return None;
    }
    set_from(&mut h, "X-Codex-Limit-Id", root, &["limit_id", "limitId"]);
    set_from(
        &mut h,
        "X-Codex-Metered-Limit-Name",
        root,
        &["metered_limit_name", "meteredLimitName"],
    );
    if let Some(a) = first_str(
        root,
        &[
            "metered_limit_name",
            "meteredLimitName",
            "limit_name",
            "limitName",
        ],
    ) {
        if valid_ident(&a) {
            set(&mut h, "X-Codex-Active-Limit", &a);
        }
    }
    Some(h)
}

// ---------------- 429 handling ----------------

/// Codes of an exhausted subscription, whatever carries them (HTTP 429 or a stream). Codex
/// 0.172.0 maps `credit_balance_exhausted` to the same `QuotaExceeded` as `insufficient_quota`;
/// `subscription_sharing_usage_limit_exceeded` is an account-level subscription limit.
const USAGE_LIMIT_CODES: [&str; 5] = [
    "usage_limit_reached",
    "subscription_sharing_usage_limit_exceeded",
    "insufficient_quota",
    "usage_not_included",
    "credit_balance_exhausted",
];

/// Whether an error object's `type` or `code` says the subscription is used up.
pub fn is_usage_limit_error(error: &Value) -> bool {
    ["type", "code"].iter().any(|k| {
        error.get(*k).and_then(Value::as_str).is_some_and(|s| {
            USAGE_LIMIT_CODES
                .iter()
                .any(|c| s.trim().eq_ignore_ascii_case(c))
        })
    })
}

fn usage_limit_objs(body: &Value) -> impl Iterator<Item = &Value> {
    [
        body.get("error"),
        body.pointer("/response/error"),
        Some(body),
    ]
    .into_iter()
    .flatten()
    .filter(|q| is_usage_limit_error(q))
}

/// Account-level usage-limit errors ([`USAGE_LIMIT_CODES`]) in `type` or `code`.
pub fn is_usage_limit(body: &[u8]) -> bool {
    serde_json::from_slice::<Value>(body).is_ok_and(|v| is_usage_limit_value(&v))
}

pub fn is_usage_limit_value(body: &Value) -> bool {
    usage_limit_objs(body).next().is_some()
}

/// CPA `parseCodexRetryAfter`: 429 usage_limit body → `resets_at` (if future) else `resets_in_seconds`.
pub fn parse_codex_retry_after(status: u16, body: &[u8], now: SystemTime) -> Option<Duration> {
    if status != 429 || body.is_empty() {
        return None;
    }
    let v: Value = serde_json::from_slice(body).ok()?;
    codex_retry_after(&v, now)
}

fn codex_retry_after(body: &Value, now: SystemTime) -> Option<Duration> {
    for q in usage_limit_objs(body) {
        let at = q.get("resets_at").map(as_i64).unwrap_or(0);
        if at > 0 {
            if let Some(d) = SystemTime::UNIX_EPOCH
                .checked_add(Duration::from_secs(at as u64))
                .and_then(|t| t.duration_since(now).ok())
            {
                if !d.is_zero() {
                    return Some(d);
                }
            }
        }
        let secs = q.get("resets_in_seconds").map(as_i64).unwrap_or(0);
        if secs > 0 {
            let duration = Duration::from_secs(secs as u64);
            if now.checked_add(duration).is_some() {
                return Some(duration);
            }
        }
    }
    None
}

pub fn header_retry_after(headers: &HeaderMap, now: SystemTime) -> Option<Duration> {
    hget(headers, "retry-after")
        .and_then(|v| parse(v, now, Format::Http))
        .map(|d| d.min(MAX_HEADER_RETRY_AFTER))
}

/// Body reset time first, then `Retry-After` header (CPA `withCodexRetryAfterHeader`).
pub fn retry_after_for_429(headers: &HeaderMap, body: &[u8], now: SystemTime) -> Option<Duration> {
    parse_codex_retry_after(429, body, now).or_else(|| header_retry_after(headers, now))
}

/// Read 429 retry advice from a parsed event.
pub fn retry_after_for_429_value(
    headers: &HeaderMap,
    body: &Value,
    now: SystemTime,
) -> Option<Duration> {
    codex_retry_after(body, now).or_else(|| header_retry_after(headers, now))
}

/// CPA `isCloudflareChallengeErrorMessage` (callers: only for status < 500).
pub(crate) fn is_cloudflare_challenge(body_or_msg: &str) -> bool {
    let l = body_or_msg.trim().to_lowercase();
    l.contains("challenge-platform")
        || l.contains("cf-mitigated")
        || l.contains("cloudflare challenge")
        || (l.contains("just a moment") && l.contains("cloudflare"))
}

/// What kind of Cloudflare page answered instead of the upstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloudflareBlock {
    /// Managed / JS challenge (`cf-mitigated: challenge`, "Just a moment…").
    Challenge,
    /// Cloudflare error page or body that blocks the client, with its `1xxx` code when given
    /// (1010 = browser signature banned, 1020 = firewall rule, 1006–1009 = IP / country ban).
    Error(Option<u16>),
}

/// `NNNN` of a Cloudflare `1xxx` error code.
fn cf_code(s: &str) -> Option<u16> {
    let d: String = s.trim().chars().take_while(char::is_ascii_digit).collect();
    d.parse::<u16>().ok().filter(|n| (1000..2000).contains(n))
}

/// A Cloudflare challenge or block page in an upstream 403 (egress-level, not the account).
/// Real upstream auth errors (OpenAI JSON without Cloudflare markers) never match: the plain
/// text form must be the whole body, the JSON form needs `cloudflare_error: true` or the
/// Cloudflare error name, and an HTML page needs Cloudflare's own block markers.
pub fn cloudflare_block(cf_mitigated: bool, body: &[u8]) -> Option<CloudflareBlock> {
    let text = String::from_utf8_lossy(&body[..body.len().min(64 * 1024)]);
    if cf_mitigated || is_cloudflare_challenge(&text) {
        return Some(CloudflareBlock::Challenge);
    }
    let l = text.trim().to_ascii_lowercase();
    // Plain text: exactly `error code: 1010`.
    if let Some(rest) = l.strip_prefix("error code:") {
        if let Some(n) = cf_code(rest).filter(|_| rest.trim().len() == 4) {
            return Some(CloudflareBlock::Error(Some(n)));
        }
    }
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
        let cf = v.get("cloudflare_error").and_then(|x| x.as_bool()) == Some(true);
        let name = v.get("error_name").and_then(|x| x.as_str()).unwrap_or("");
        if cf || name == "browser_signature_banned" {
            let code = v.get("error_code").and_then(|x| {
                x.as_u64()
                    .and_then(|n| u16::try_from(n).ok())
                    .or_else(|| x.as_str().and_then(cf_code))
            });
            let code = code.or((name == "browser_signature_banned").then_some(1010));
            return Some(CloudflareBlock::Error(code));
        }
        return None;
    }
    // HTML block page ("Attention Required! | Cloudflare", "Sorry, you have been blocked").
    if l.contains("cloudflare")
        && (l.contains("cf-error-details")
            || l.contains("sorry, you have been blocked")
            || l.contains("attention required!")
            || l.contains("cf-error-code"))
    {
        let code = l
            .split_once("cf-error-code\">")
            .and_then(|(_, r)| cf_code(r))
            .or_else(|| l.split_once("error code ").and_then(|(_, r)| cf_code(r)))
            .or_else(|| l.split_once("error code: ").and_then(|(_, r)| cf_code(r)));
        return Some(CloudflareBlock::Error(code));
    }
    None
}
