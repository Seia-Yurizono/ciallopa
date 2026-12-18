//! Recheck live gates under the consume lock after relisting; retry unknown outcomes with the persisted id.
use crate::reset_credits::{
    consume_locked, refresh_account, ConsumeStatus, Credit, Entry, ResetCredits,
};
use ciallopa_core::Config;
use ciallopa_forward::AppState;
use ciallopa_usage::reset::{ConsumeAttempt, CreditRef};
use ciallopa_usage::{now_ms, Recorder};
use std::collections::HashMap;
use std::time::Duration;

pub const AUTO_LABEL: &str = "(auto)";
/// POSTs per card at most.
pub const MAX_TRIES: u32 = 5;
/// Minimum gap between two POSTs for the same card.
pub const RETRY_MS: i64 = 60_000;
/// The sweep sleeps at most this long.
pub const SWEEP_MAX: Duration = Duration::from_secs(60);
const SWEEP_MIN: Duration = Duration::from_secs(1);
const START_DELAY: Duration = Duration::from_secs(20);

fn env_ms(name: &str, default: i64) -> i64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(default)
}

fn retry_ms() -> i64 {
    env_ms("CIALLOPA_AUTO_RESET_RETRY_MS", RETRY_MS)
}

fn start_delay() -> Duration {
    let default_ms = i64::try_from(START_DELAY.as_millis()).unwrap_or(20_000);
    Duration::from_millis(
        u64::try_from(env_ms("CIALLOPA_AUTO_RESET_START_DELAY_MS", default_ms)).unwrap_or(20_000),
    )
}

fn sweep_min() -> Duration {
    let min_ms = u64::try_from(SWEEP_MIN.as_millis()).unwrap_or(1_000);
    let r_ms = u64::try_from(retry_ms()).unwrap_or(min_ms);
    Duration::from_millis(r_ms.min(min_ms).max(10))
}
/// Listings of switched-on accounts older than this are re-read by the sweep (read-only).
const LIST_MAX_AGE_MS: i64 = 15 * 60_000;
/// Failed discovery with previously known cards keeps its existing backoff.
const LIST_RETRY_MS: i64 = 5 * 60_000;
/// With no known cards, a short retry delay avoids missing cards close to expiry after
/// startup. Successful discovery still uses the normal 15 min cache lifetime.
const COLD_LIST_RETRY_MS: i64 = RETRY_MS;
// ---------------- decisions (pure) ----------------

pub(crate) fn lead_ms(cfg: &Config) -> i64 {
    i64::try_from(cfg.ui.reset_credits_auto_lead_mins)
        .unwrap_or(1440)
        .saturating_mul(60_000)
}

fn parse_ms(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|t| t.timestamp_millis())
}

/// Expiry of an available card (`None`: not available or no parsable expiry).
fn expiry(c: &Credit) -> Option<i64> {
    if c.status.as_deref().is_some_and(|s| s != "available") {
        return None;
    }
    c.expires_at.as_deref().and_then(parse_ms)
}

/// Automatic tries of one card, from the consume log.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct Hist {
    pub tries: u32,
    /// A definitive answer or confirmed expiry was recorded: never again.
    pub stop: bool,
    pub last_ms: i64,
}

pub(crate) fn history<'a>(
    rows: impl IntoIterator<Item = &'a ConsumeAttempt>,
    account: &str,
) -> HashMap<String, Hist> {
    let mut h: HashMap<String, Hist> = HashMap::new();
    for r in rows {
        if r.account != account || r.key.as_deref() != Some(AUTO_LABEL) {
            continue;
        }
        let Some(c) = &r.credit_id else { continue };
        let e = h.entry(c.clone()).or_default();
        // every row is one POST (a superseded row was a real send whose answer was lost)
        e.tries += 1;
        e.stop |= matches!(r.status, ConsumeStatus::Done | ConsumeStatus::Expired);
        e.last_ms = e.last_ms.max(r.started_ms);
    }
    h
}

/// Earliest time a card may be sent: inside its window, after the retry gap.
fn earliest(e: i64, h: Option<&Hist>, lead: i64) -> Option<i64> {
    let h = h.cloned().unwrap_or_default();
    if h.stop || h.tries >= MAX_TRIES {
        return None;
    }
    let mut t = e.saturating_sub(lead);
    if h.tries > 0 {
        t = t.max(h.last_ms.saturating_add(retry_ms()));
    }
    (t < e).then_some(t)
}

/// Whether `now` is inside the card's window `[e − lead, e)` (and past the retry gap).
pub(crate) fn due(e: i64, h: Option<&Hist>, lead: i64, now: i64) -> bool {
    earliest(e, h, lead).is_some_and(|t| now >= t) && now < e
}

/// When the next automatic use of this account will happen (for the page), if any.
pub(crate) fn next_due(
    credits: &[Credit],
    hist: &HashMap<String, Hist>,
    lead: i64,
    now: i64,
) -> Option<i64> {
    credits
        .iter()
        .filter_map(|c| {
            let e = expiry(c).filter(|e| *e > now)?;
            earliest(e, hist.get(&c.id), lead).map(|t| t.max(now))
        })
        .min()
}

/// Account-level schedule shared by the background sweep and the page. A live pending
/// protects its own retry gap/budget; a known expiry schedules its own locked cleanup.
pub(crate) fn next_account_due(
    credits: &[Credit],
    hist: &HashMap<String, Hist>,
    pending: Option<&ConsumeAttempt>,
    lead: i64,
    now: i64,
) -> Option<i64> {
    match decide(now, lead, credits, hist, pending) {
        Decision::Retry { .. } | Decision::Fresh { .. } | Decision::Expire => Some(now),
        Decision::Wait(at) => Some(at),
        Decision::Skip(_) => None,
    }
}

/// Prefer the current listing; retain the saved fact when upstream no longer lists the card.
fn pending_expiry(credits: &[Credit], pending: &ConsumeAttempt) -> Option<i64> {
    pending
        .credit_id
        .as_ref()
        .and_then(|id| credits.iter().find(|c| &c.id == id))
        .and_then(|c| c.expires_at.as_deref().and_then(parse_ms))
        .or(pending.credit_expires_ms)
}

/// The card to use now: the one expiring first among those inside their window.
fn pick<'a>(
    credits: &'a [Credit],
    hist: &HashMap<String, Hist>,
    lead: i64,
    now: i64,
) -> Option<&'a Credit> {
    credits
        .iter()
        .filter_map(|c| Some((expiry(c)?, c)))
        .filter(|(e, c)| due(*e, hist.get(&c.id), lead, now))
        .min_by_key(|(e, _)| *e)
        .map(|(_, c)| c)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    AccountGone,
    Disabled,
    Relogin,
    ManualPending,
    GivenUp,
    Backoff,
    Expired,
    NotDue,
    NothingDue,
    ListFailed,
    SwitchedOff,
    Db,
}
#[derive(Debug, PartialEq)]
enum Decision<'a> {
    Expire,
    Retry { credit: &'a str, rid: &'a str },
    Fresh { credit: &'a str },
    Wait(i64),
    Skip(SkipReason),
}

/// A pending attempt blocks fresh spends, including when its card disappeared from the list.
fn decide<'a>(
    now: i64,
    lead: i64,
    credits: &'a [Credit],
    hist: &HashMap<String, Hist>,
    pending: Option<&'a ConsumeAttempt>,
) -> Decision<'a> {
    if let Some(p) = pending {
        let Some(c) = p
            .credit_id
            .as_deref()
            .filter(|_| p.key.as_deref() == Some(AUTO_LABEL))
        else {
            return Decision::Skip(SkipReason::ManualPending);
        };
        if pending_expiry(credits, p).is_some_and(|e| now >= e) {
            return Decision::Expire;
        }
        let h = hist.get(c).cloned().unwrap_or_default();
        if h.stop || h.tries >= MAX_TRIES {
            return Decision::Skip(SkipReason::GivenUp);
        }
        let at = h.last_ms.saturating_add(retry_ms());
        if now < at {
            return Decision::Wait(at);
        }
        return Decision::Retry {
            credit: c,
            rid: &p.redeem_request_id,
        };
    }
    if let Some(c) = pick(credits, hist, lead, now) {
        Decision::Fresh { credit: &c.id }
    } else if let Some(at) = next_due(credits, hist, lead, now) {
        Decision::Wait(at)
    } else {
        Decision::Skip(SkipReason::NothingDue)
    }
}

fn discovery_stale(entry: Option<&Entry>, now: i64) -> bool {
    entry.is_none_or(|e| {
        let fresh = e.fetched_ms.is_some_and(|f| now - f < LIST_MAX_AGE_MS);
        let retry = if e.credits.is_empty() {
            COLD_LIST_RETRY_MS
        } else {
            LIST_RETRY_MS
        };
        let failed_recently = e.error_ms.is_some_and(|f| now - f < retry);
        !fresh && !failed_recently
    })
}

/// What one account's turn in a sweep did (tests and logs).
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Skipped(SkipReason),
    Sent {
        credit: String,
        status: String,
        code: Option<String>,
    },
}

/// Clock in ms (injected by tests).
pub type Clock = dyn Fn() -> i64 + Send + Sync;

fn account_ok(account: Option<&ciallopa_core::Account>, relogin: bool) -> Result<(), SkipReason> {
    let Some(a) = account else {
        return Err(SkipReason::AccountGone);
    };
    if a.disabled {
        return Err(SkipReason::Disabled);
    }
    if relogin {
        return Err(SkipReason::Relogin);
    }
    Ok(())
}

/// One sweep over the switched-on accounts. Returns what happened per account and when the
/// next card becomes due (ms), if known.
pub async fn sweep_once(
    st: &AppState,
    rc: &ResetCredits,
    clock: &Clock,
) -> (Vec<(String, Event)>, Option<i64>) {
    let mut events = vec![];
    let mut next: Option<i64> = None;
    let Some(rec) = st.usage.clone() else {
        return (events, None);
    };
    let ids = rc.auto.ids();
    if ids.is_empty() {
        return (events, None);
    }
    let snapshot = st.accounts.accounts();
    let accounts: HashMap<_, _> = snapshot.iter().map(|a| (a.id.as_str(), a)).collect();
    let relogin = st.accounts.relogin_required().await;
    let mut cache = rc.snapshot();
    let histories = rec.reset_histories(&ids).await;
    for id in ids {
        if let Err(why) = account_ok(accounts.get(id.as_str()).copied(), relogin.contains(&id)) {
            events.push((id, Event::Skipped(why)));
            continue;
        }
        let Ok(histories) = &histories else {
            events.push((id, Event::Skipped(SkipReason::Db)));
            continue;
        };
        let rows = histories.get(&id).map_or(&[][..], Vec::as_slice);
        let lead = lead_ms(&st.config.load());
        let now = clock();
        let cached = cache.remove(&id);
        let wall = now_ms();
        let stale = discovery_stale(cached.as_ref(), wall);
        let credits = if stale {
            let entry = refresh_account(st, rc, &id).await;
            if entry.error.is_some() {
                events.push((id, Event::Skipped(SkipReason::ListFailed)));
                continue;
            }
            entry.credits
        } else {
            cached.map(|e| e.credits).unwrap_or_default()
        };
        let hist = history(rows, &id);
        let pending = rows.iter().find(|r| {
            r.status == ConsumeStatus::Pending
                && wall - r.started_ms <= ciallopa_usage::reset::PENDING_REUSE_MS
        });
        match decide(now, lead, &credits, &hist, pending) {
            Decision::Retry { .. } | Decision::Fresh { .. } | Decision::Expire => {
                let ev = attempt(st, rc, &rec, &id, clock).await;
                events.push((id, ev));
                let t = clock().saturating_add(retry_ms());
                next = Some(next.map_or(t, |n| n.min(t)));
            }
            Decision::Wait(t) => {
                next = Some(next.map_or(t, |n| n.min(t)));
                events.push((id, Event::Skipped(SkipReason::NotDue)));
            }
            Decision::Skip(why) => events.push((id, Event::Skipped(why))),
        }
    }
    (events, next)
}

/// One automatic attempt, entirely under the account's consume lock.
async fn attempt(
    st: &AppState,
    rc: &ResetCredits,
    rec: &Recorder,
    id: &str,
    clock: &Clock,
) -> Event {
    let lock = rc.lock_for(id);
    let g = lock.lock().await;
    // Re-list upstream first: the card may have been used (manually) or replaced meanwhile.
    let t0 = now_ms();
    let entry = refresh_account(st, rc, id).await;
    if entry.error_ms.is_some_and(|m| m >= t0) {
        tracing::warn!(account = %ciallopa_core::a(id), error = ?entry.error, "auto reset-card: listing failed; not sending");
        return Event::Skipped(SkipReason::ListFailed);
    }
    // Everything that may have changed while waiting for the lock or the listing.
    if !rc.auto.is_on(id) {
        return Event::Skipped(SkipReason::SwitchedOff);
    }
    let accounts = st.accounts.accounts();
    let account = accounts.iter().find(|a| a.id == id);
    if let Err(why) = account_ok(
        account,
        st.accounts.relogin_required().await.iter().any(|r| r == id),
    ) {
        return Event::Skipped(why);
    }
    let lead = lead_ms(&st.config.load());
    let now = clock();
    let rows = match rec.reset_recent_attempts(id).await {
        Ok(r) => r,
        Err(_) => return Event::Skipped(SkipReason::Db),
    };
    let hist = history(&rows, id);
    let mut pending = rows.iter().find(|r| r.status == ConsumeStatus::Pending);
    if let Some(p) = pending.filter(|p| {
        p.key.as_deref() == Some(AUTO_LABEL)
            && pending_expiry(&entry.credits, p).is_some_and(|e| now >= e)
    }) {
        if rec
            .reset_finish(
                p.id,
                ciallopa_usage::reset::ConsumeOutcome {
                    status: ConsumeStatus::Expired,
                    error: Some("automatic card expired; upstream outcome remains unknown".into()),
                    ..Default::default()
                },
            )
            .await
            .is_err()
        {
            return Event::Skipped(SkipReason::Db);
        }
        pending = None;
    }
    let (credit, rid) = match decide(now, lead, &entry.credits, &hist, pending) {
        Decision::Retry { credit, rid } => (credit.to_string(), Some(rid)),
        Decision::Fresh { credit } => (credit.to_string(), None),
        Decision::Wait(_) => {
            return Event::Skipped(if pending.is_some() {
                SkipReason::Backoff
            } else {
                SkipReason::NotDue
            })
        }
        Decision::Skip(SkipReason::NothingDue) => return Event::Skipped(SkipReason::NotDue),
        Decision::Skip(why) => return Event::Skipped(why),
        Decision::Expire => return Event::Skipped(SkipReason::Expired),
    };
    let expires_ms = pending
        .and_then(|p| pending_expiry(&entry.credits, p))
        .or_else(|| {
            entry
                .credits
                .iter()
                .find(|c| c.id == credit)
                .and_then(expiry)
        });
    let out = consume_locked(
        st,
        rc,
        rec,
        id,
        Some(CreditRef {
            id: &credit,
            expires_ms,
        }),
        rid,
        Some(AUTO_LABEL),
        now,
        &g,
    )
    .await;
    let account = ciallopa_core::a(id);
    match (out.status, out.code) {
        (Some(ConsumeStatus::Done), Some(super::ConsumeCode::Reset)) => {
            tracing::info!(%account, %credit, "auto reset-card used before expiry")
        }
        (Some(ConsumeStatus::Done), code) => {
            tracing::info!(%account, %credit, ?code, "auto reset-card: card ended")
        }
        _ => tracing::warn!(%account, %credit, ?out.status, "auto reset-card attempt not done"),
    }
    Event::Sent {
        credit,
        status: out.status.map_or("error", ConsumeStatus::as_str).into(),
        code: out.code.map(|c| c.as_str().into()),
    }
}

pub(crate) fn spawn(st: AppState, rc: ResetCredits) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let wake = rc.auto.wake();
        tokio::select! { _ = tokio::time::sleep(start_delay()) => {}, _ = wake.notified() => {} }
        let clock: &Clock = &now_ms;
        loop {
            let (_, next) = sweep_once(&st, &rc, clock).await;
            let wait = next
                .map(|n| {
                    Duration::from_millis(u64::try_from(n.saturating_sub(now_ms())).unwrap_or(0))
                })
                .unwrap_or(SWEEP_MAX)
                .clamp(sweep_min(), SWEEP_MAX);
            tokio::select! { _ = tokio::time::sleep(wait) => {}, _ = wake.notified() => {} }
        }
    })
}

#[cfg(test)]
#[path = "auto_reset/tests.rs"]
mod tests;
