//! Account selection with CPA semantics. **Owner: routing worker.**
//!
//! Ports `sdk/cliproxy/auth/selector.go` (RoundRobin / WeightedRoundRobin / FillFirst /
//! SessionAffinity), `session_cache.go`, `session/info.go` and the cooldown rules of
//! `conductor_cooldown.go` (`MarkResult` / `applyAuthFailureState`).
mod cache;
pub mod quota;
pub mod session;

#[cfg(test)]
use quota::is_cloudflare_challenge;
pub use quota::{
    cloudflare_block, is_usage_limit, long_window, parse_codex_retry_after, parse_credits,
    parse_plan, parse_quota, parse_quota_at, parse_quota_event_headers,
    parse_quota_event_headers_value, retry_after_for_429, CloudflareBlock, CreditsHeader,
};
#[cfg(test)]
use session::bound_session_identity;
pub use session::extract_session;

pub use cache::AffinityBinding;
use cache::SessionCache;
use ciallopa_core::config::{RebindOn, RoutingConfig, Strategy};
use ciallopa_core::{
    Account, AccountId, CooldownReason as ErrKind, CycleShareBaseline, CycleShareEvent,
    CycleShareHydration, CycleShareSnapshot, ExternalCreditsError, ExternalCreditsUpdate,
    ExternalFit, ModelCooldown, Outcome, PoolRecovery, QuotaSnapshot, RouteError, RouteRequest,
    Router, Selection,
};
use quota::{ms, CycleShareState};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

const PROVIDER: &str = "codex";
const MAX_KEYS: usize = 4096;
const MAX_WEIGHT: i64 = 1_000_000;
/// conductor_refresh.go constants.
pub const QUOTA_BACKOFF_BASE: Duration = Duration::from_secs(1);
pub const QUOTA_BACKOFF_MAX: Duration = Duration::from_secs(30 * 60);
pub const MIN_QUOTA_COOLDOWN_FLOOR: Duration = Duration::from_secs(10);
/// Default cooldown after `TRANSIENT_STREAK` consecutive upstream 5xx
/// (`[upstream_opts] transient_cooldown_secs`).
pub const TRANSIENT_COOLDOWN: Duration = Duration::from_secs(15);
pub const TRANSIENT_COOLDOWN_MAX: Duration = Duration::from_secs(60);
/// Consecutive upstream 5xx on one account before it is cooled.
pub const TRANSIENT_STREAK: u32 = 3;
pub const AUTH_COOLDOWN: Duration = Duration::from_secs(30 * 60);
/// 404 that explicitly says the model is not supported for the account.
pub const NOT_FOUND_COOLDOWN: Duration = Duration::from_secs(12 * 3600);

pub type Clock = Arc<dyn Fn() -> SystemTime + Send + Sync>;

/// Quota backoff is remembered after expiry, until success or a manual reset.
#[derive(Debug, Clone, Copy)]
enum Failure {
    Quota { window_end: SystemTime, level: u32 },
    UsageLimit { window_end: SystemTime, level: u32 },
    Auth,
    ModelUnsupported,
    NotFound,
    PaymentRequired,
    WorkspaceDeactivated,
    Transient,
    Overloaded,
}
impl Failure {
    fn kind(self) -> ErrKind {
        match self {
            Self::Quota { .. } => ErrKind::RateLimited,
            Self::UsageLimit { .. } => ErrKind::UsageLimit,
            Self::Auth => ErrKind::Auth,
            Self::ModelUnsupported => ErrKind::ModelUnsupported,
            Self::NotFound => ErrKind::NotFound,
            Self::PaymentRequired => ErrKind::PaymentRequired,
            Self::WorkspaceDeactivated => ErrKind::WorkspaceDeactivated,
            Self::Transient => ErrKind::Transient,
            Self::Overloaded => ErrKind::Overloaded,
        }
    }
    fn quota_window(self) -> Option<(SystemTime, u32)> {
        match self {
            Self::Quota { window_end, level } | Self::UsageLimit { window_end, level } => {
                Some((window_end, level))
            }
            _ => None,
        }
    }
}

#[derive(Debug, Default)]
enum Health {
    #[default]
    Healthy,
    Cooling {
        since: SystemTime,
        until: SystemTime,
        failure: Failure,
    },
    Remembered(Failure),
}
impl Health {
    fn failure(&self) -> Option<Failure> {
        match self {
            Self::Healthy => None,
            Self::Cooling { failure, .. } | Self::Remembered(failure) => Some(*failure),
        }
    }
    fn live_until(&self, now: SystemTime) -> Option<SystemTime> {
        match self {
            Self::Cooling { until, .. } if *until > now => Some(*until),
            _ => None,
        }
    }
    fn expire(&mut self, now: SystemTime) {
        if let Self::Cooling { until, failure, .. } = self {
            if *until <= now {
                *self = Self::Remembered(*failure);
            }
        }
    }
    /// Never shorten a live cooldown. Quota advice must extend it to replace its reason.
    fn merge_longer(&mut self, now: SystemTime, until: SystemTime, mut failure: Failure) {
        self.expire(now);
        let previous = self.live_until(now);
        if previous.is_some_and(|old| old >= until) && failure.quota_window().is_some() {
            // The deadline stays put, but this failure supersedes in-flight successes.
            if let Self::Cooling { since, .. } = self {
                *since = now;
            }
            return;
        }
        let until = previous.map_or(until, |old| old.max(until));
        match &mut failure {
            Failure::Quota { window_end, .. } | Failure::UsageLimit { window_end, .. } => {
                *window_end = until
            }
            _ => {}
        }
        *self = Self::Cooling {
            since: now,
            until,
            failure,
        };
    }
    fn on_ok(&mut self, sent_at: Option<SystemTime>) {
        if matches!(self, Self::Cooling { since, .. } if sent_at.is_some_and(|sent| sent <= *since))
        {
            return;
        }
        *self = Self::Healthy;
    }
    fn on_rate_limit(&mut self, now: SystemTime, hint: Option<Duration>, usage: bool) {
        let previous = self.failure().and_then(Failure::quota_window);
        let level = previous.map_or(0, |(_, level)| level);
        let (until, level) = if let Some(d) = hint {
            (now + d.max(MIN_QUOTA_COOLDOWN_FLOOR), level)
        } else if let Some((end, level)) = previous.filter(|(end, _)| *end > now) {
            (end, level)
        } else {
            let (delay, level) = next_quota_cooldown(level);
            (now + delay, level)
        };
        let failure = if usage {
            Failure::UsageLimit {
                window_end: until,
                level,
            }
        } else {
            Failure::Quota {
                window_end: until,
                level,
            }
        };
        self.merge_longer(now, until, failure);
    }
    fn clear_quota(&mut self, now: SystemTime) -> bool {
        if !matches!(self.failure(), Some(Failure::UsageLimit { .. })) {
            return false;
        }
        let live = self.live_until(now).is_some();
        *self = Self::Healthy;
        live
    }
}

#[derive(Default)]
struct OverloadState {
    streak: u32,
    level: u32,
}

/// The upstream declared the usage limit reached, at `used` of the fullest window.
struct LimitReached {
    until: SystemTime,
    used: f64,
}

#[derive(Default)]
struct AccountState {
    health: Health,
    images: Health,
    models: HashMap<String, Health>,
    quota: Option<QuotaSnapshot>,
    quota_at: Option<SystemTime>,
    quota_reset_at: Option<SystemTime>,
    limit: Option<LimitReached>,
    cycle: Option<CycleShareState>,
    observed_plan: Option<String>,
    observed_models: Option<HashSet<String>>,
    server_streak: u32,
    overload: OverloadState,
    // Success headers clear health, but only real content resets overload backoff.
    model_overloads: HashMap<String, OverloadState>,
    supported_models: HashSet<String>,
    /// (hour index, attempts, overloaded), last 24 h (memory only).
    stats: [(u64, u64, u64); 24],
    cooled_at: Option<SystemTime>,
}
impl AccountState {
    fn observe_plan(&mut self, plan: &str, cycle_changed: &mut bool) -> bool {
        let plan = plan.trim().to_ascii_lowercase();
        if plan.is_empty() || self.observed_plan.as_deref() == Some(plan.as_str()) {
            return false;
        }
        let upgraded = self.observed_plan.is_some() && plan != "free";
        if self.observed_plan.is_some() {
            self.quota = None;
            self.limit = None;
            *cycle_changed |= self.cycle.take().is_some();
        }
        self.observed_plan = Some(plan);
        self.observed_models = None;
        self.supported_models.clear();
        if upgraded {
            self.models
                .retain(|_, h| !matches!(h.failure(), Some(Failure::ModelUnsupported)));
        }
        true
    }
    fn stale(&self, at: SystemTime) -> bool {
        self.quota_reset_at.is_some_and(|reset| at < reset)
            || self.quota_at.is_some_and(|last| at < last)
    }

    fn restore_quota_snapshot(
        &mut self,
        q: &QuotaSnapshot,
        at: SystemTime,
        now: SystemTime,
        cycle_changed: &mut bool,
    ) -> bool {
        if self.stale(at) {
            return false;
        }
        let changed = q
            .plan
            .as_deref()
            .is_some_and(|plan| self.observe_plan(plan, cycle_changed));
        if q.primary.is_some() || q.secondary.is_some() {
            self.quota
                .get_or_insert_default()
                .merge_same_plan(q.clone(), now);
            self.quota_at = Some(at);
        } else if changed {
            self.quota_at = Some(at);
        }
        changed
    }

    fn apply_quota(
        &mut self,
        q: &QuotaSnapshot,
        at: SystemTime,
        now: SystemTime,
        attempt_id: Option<i64>,
        cycle_changed: &mut bool,
    ) -> bool {
        if self.stale(at) {
            return false;
        }
        let changed = q
            .plan
            .as_deref()
            .is_some_and(|plan| self.observe_plan(plan, cycle_changed));
        if q.primary.is_some() || q.secondary.is_some() {
            if let Some(window) = long_window(q, now) {
                *cycle_changed |=
                    CycleShareState::observe(&mut self.cycle, window, at, now, attempt_id);
            }
            let quota = self.quota.get_or_insert_default();
            quota.merge_same_plan(q.clone(), now);
            // Same five-point threshold as the cycle ledger: the window was reset early.
            let used = quota::max_used_fraction(quota, now);
            self.limit = self.limit.take().filter(|l| l.used - used < 0.05);
            self.quota_at = Some(at);
        } else if changed {
            self.quota_at = Some(at);
        }
        changed
    }

    /// Lasts until the fullest live window resets; without a known reset there is nothing to
    /// end it, so it is not kept.
    fn observe_limit(&mut self, reached: bool, at: SystemTime, now: SystemTime) {
        if self.stale(at) {
            return;
        }
        self.limit = self
            .quota
            .as_ref()
            .filter(|_| reached)
            .and_then(|q| {
                [&q.primary, &q.secondary]
                    .into_iter()
                    .flatten()
                    .filter_map(|w| Some((w.used_percent / 100.0, w.resets_at?)))
                    .filter(|(_, until)| *until > now)
                    .max_by(|a, b| a.0.total_cmp(&b.0))
            })
            .map(|(used, until)| LimitReached { until, used });
    }

    fn record_usage(
        &mut self,
        label: &str,
        weight: f64,
        sent_at: SystemTime,
        request_id: Option<i64>,
        priced: bool,
    ) -> bool {
        if self.quota_reset_at.is_some_and(|reset| sent_at < reset) {
            return false;
        }
        self.cycle
            .as_mut()
            .is_some_and(|cycle| cycle.record(label, weight, sent_at, request_id, priced))
    }

    /// Used fraction of the fullest live window; full when the upstream says so.
    fn used_fraction(&self, now: SystemTime) -> f64 {
        if self.limit.as_ref().is_some_and(|l| l.until > now) {
            return quota::FULL_FRACTION;
        }
        self.quota
            .as_ref()
            .map_or(0.0, |q| quota::max_used_fraction(q, now))
    }

    fn live_cycle(&self, now: SystemTime) -> Option<&CycleShareState> {
        long_window(self.quota.as_ref()?, now)?;
        self.cycle.as_ref()
    }

    fn clear_quota_cooldown(&mut self, now: SystemTime) -> bool {
        let mut live = self.health.clear_quota(now);
        self.models.retain(|_, s| {
            live |= s.clear_quota(now);
            !matches!(s, Health::Healthy)
        });
        live
    }
    fn bump(&mut self, now: SystemTime, attempts: u64, overloaded: u64) {
        let h = hour_of(now);
        let slot = &mut self.stats[(h % 24) as usize];
        if slot.0 != h {
            *slot = (h, 0, 0);
        }
        slot.1 += attempts;
        slot.2 += overloaded;
    }
    fn cooldowns(&self) -> impl Iterator<Item = &Health> {
        [&self.health, &self.images]
            .into_iter()
            .chain(self.models.values())
    }
    fn on_success(&mut self, model: &str, sent_at: Option<SystemTime>) -> bool {
        if sent_at
            .zip(self.cooled_at)
            .is_some_and(|(sent, cooled)| cooled >= sent)
        {
            return false;
        }
        self.health = Health::Healthy;
        self.models.remove(model);
        self.server_streak = 0;
        true
    }
    fn clear_cooldowns(&mut self, now: SystemTime) -> bool {
        let live = self.cooldowns().any(|s| s.live_until(now).is_some());
        self.health = Health::Healthy;
        self.images = Health::Healthy;
        self.models.clear();
        self.model_overloads.clear();
        self.supported_models.clear();
        self.server_streak = 0;
        self.overload = OverloadState::default();
        self.cooled_at = None;
        live
    }
}

#[derive(Default)]
struct SwState {
    current: HashMap<String, i64>,
    weights: HashMap<String, i64>,
}

struct State {
    rr_last: HashMap<String, String>,
    wrr: HashMap<String, SwState>,
    cache: SessionCache,
    last_models: HashMap<Arc<str>, String>,
    accounts: HashMap<AccountId, AccountState>,
    plan_generation: u64,
}

impl State {
    fn remember_model(&mut self, req: &RouteRequest, model: &str) {
        let Some(label) = &req.client_key_label else {
            return;
        };
        if req.images || model.is_empty() || self.last_models.get(label).is_some_and(|m| m == model)
        {
            return;
        }
        if self.last_models.len() >= MAX_KEYS && !self.last_models.contains_key(label) {
            self.last_models.clear();
        }
        self.last_models.insert(label.clone(), model.to_owned());
    }

    fn supports(&self, id: &AccountId, model: &str, now: SystemTime) -> bool {
        self.accounts.get(id).is_some_and(|a| {
            (a.supported_models.contains(model)
                || a.observed_models
                    .as_ref()
                    .is_some_and(|m| m.contains(model)))
                && !self.unsupported(id, model, now)
        })
    }

    fn unsupported(&self, id: &AccountId, model: &str, now: SystemTime) -> bool {
        self.accounts
            .get(id)
            .and_then(|a| a.models.get(model))
            .is_some_and(|m| {
                m.live_until(now).is_some()
                    && matches!(m.failure(), Some(Failure::ModelUnsupported))
            })
    }

    /// The account's fetched catalog lacks the model (unlike a catalog never fetched).
    fn lacks(&self, id: &str, model: &str) -> bool {
        !model.is_empty()
            && self
                .accounts
                .get(id)
                .and_then(|a| a.observed_models.as_ref())
                .is_some_and(|models| !models.contains(model))
    }

    /// `other` has quota and may serve the model as well as `current` does: worth leaving a
    /// used-up `current` for.
    fn fresher(&self, other: &str, current: &str, model: &str, now: SystemTime) -> bool {
        used(self, other, now) < quota::FULL_FRACTION
            && (!self.lacks(other, model) || self.lacks(current, model))
    }
}

/// Both result reporting and selection use the same alias/fork policy.
struct BindingKeys {
    primary: String,
    fallback: Option<String>,
    aliased: bool,
    inherits_parent: bool,
    model_len: usize,
}
impl BindingKeys {
    fn new(req: &RouteRequest, model: &str, cfg: &RoutingConfig) -> Option<Self> {
        let session = &req.session;
        let primary = session
            .key
            .as_deref()
            .filter(|k| !k.is_empty() && cfg.session_affinity)?;
        let fallback = session
            .parent_key
            .as_deref()
            .filter(|k| !k.is_empty() && *k != primary)
            .map(|k| format!("{PROVIDER}::{k}::{model}"));
        Some(Self {
            primary: format!("{PROVIDER}::{primary}::{model}"),
            model_len: model.len(),
            fallback,
            aliased: !session.is_subagent && !session.is_fork,
            inherits_parent: session.is_fork
                || !session.is_subagent
                || cfg.session_affinity_subagents,
        })
    }
    fn bind(&self, cache: &mut SessionCache, id: &str, now: SystemTime) {
        if self.model_len > 0 {
            for key in self.reported_keys() {
                cache.remove_conflict(&key[..key.len() - self.model_len], id);
            }
        }
        if let Some(fallback) = self.fallback.as_ref().filter(|_| self.aliased) {
            cache.set_aliases(id, &[self.primary.clone(), fallback.clone()], now);
        } else {
            cache.set(&self.primary, id, now);
        }
    }
    fn success(&self, cache: &mut SessionCache, account: &str, now: SystemTime) {
        for key in self.reported_keys() {
            let touched = cache.touch(key, account, now);
            if self.model_len == 0 {
                continue;
            }
            let empty = &key[..key.len() - self.model_len];
            // A WS turn can succeed without a named select. Preserve any
            // different named binding intentionally retained on failover.
            if !touched && cache.get(key, now).is_none() && cache.get(empty, now).is_some() {
                cache.set(key, account, now);
            }
            cache.remove_conflict(empty, account);
        }
    }

    fn reported_keys(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.primary.as_str())
            .chain(self.fallback.as_deref().filter(|_| self.aliased))
    }
}

fn hour_of(t: SystemTime) -> u64 {
    t.duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs() / 3600)
        .unwrap_or(0)
}

pub struct CpaRouter {
    cfg: arc_swap::ArcSwap<RoutingConfig>,
    clock: Clock,
    st: Mutex<State>,
    cycle_share_gen: AtomicU64,
}

/// CPA `canonicalModelKey`: trim and strip a trailing `(thinking)` suffix.
pub fn canonical_model_key(model: &str) -> String {
    let m = model.trim();
    if let (Some(open), true) = (m.rfind('('), m.ends_with(')')) {
        let name = m[..open].trim();
        if !name.is_empty() {
            return name.to_string();
        }
    }
    m.to_string()
}

fn eff_weight(a: &Account) -> i64 {
    if a.weight > MAX_WEIGHT {
        0
    } else {
        a.weight
    }
}

/// Whether `select` considers the account at all (before cooldowns): enabled, not excluded
/// and, under weighted round robin, with a positive weight.
fn eligible(a: &Account, exclude: &[AccountId], weighted: bool) -> bool {
    !a.disabled && !exclude.contains(&a.id) && (!weighted || eff_weight(a) > 0)
}

/// CPA `nextQuotaCooldown`.
fn next_quota_cooldown(prev: u32) -> (Duration, u32) {
    let c = QUOTA_BACKOFF_BASE.saturating_mul(1u32.checked_shl(prev).unwrap_or(u32::MAX));
    if c >= QUOTA_BACKOFF_MAX {
        (QUOTA_BACKOFF_MAX, prev)
    } else {
        (c, prev + 1)
    }
}

impl CpaRouter {
    pub fn new(cfg: RoutingConfig) -> Self {
        Self::with_clock(cfg, Arc::new(SystemTime::now))
    }

    pub fn with_clock(cfg: RoutingConfig, clock: Clock) -> Self {
        let ttl = cfg
            .ttl()
            .ok()
            .filter(|d| !d.is_zero())
            .unwrap_or(Duration::from_secs(24 * 3600));
        Self {
            cfg: arc_swap::ArcSwap::from_pointee(cfg),
            clock,
            cycle_share_gen: AtomicU64::new(1),
            st: Mutex::new(State {
                rr_last: HashMap::new(),
                wrr: HashMap::new(),
                cache: SessionCache::new(ttl, cache::DEFAULT_MAX_ENTRIES),
                last_models: HashMap::new(),
                accounts: HashMap::new(),
                plan_generation: 0,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    // Publish while holding the state lock so a baseline read sees the new state.
    fn mark_cycle_share_changed(&self, changed: bool) {
        if changed {
            self.cycle_share_gen.fetch_add(1, Ordering::Release);
        }
    }

    /// Whether another account meets the request eligibility rules and
    /// passes `extra`. Read-only: no cooldown expiry, binding or rotation change.
    fn any_other(
        &self,
        req: &RouteRequest,
        current: &AccountId,
        accounts: &[Account],
        exclude: &[AccountId],
        extra: impl Fn(&State, &AccountId, &str, SystemTime) -> bool,
    ) -> bool {
        let scoped = req.scope(accounts);
        let accounts = scoped.as_ref();
        let now = (self.clock)();
        let model = canonical_model_key(&req.model);
        let weighted = self.cfg.load().strategy == Strategy::WeightedRoundRobin;
        let st = self.lock();
        accounts.iter().any(|a| {
            a.id != *current
                && eligible(a, exclude, weighted)
                && !share_exhausted(&st, req, &a.id, now)
                && extra(&st, &a.id, &model, now)
        })
    }

    /// Last quota snapshot per account (for `status`).
    pub fn quota_snapshot(&self, id: &AccountId) -> Option<QuotaSnapshot> {
        self.lock().accounts.get(id).and_then(|a| a.quota.clone())
    }

    /// Changes whenever session bindings change (persistence writes only then).
    pub fn affinity_generation(&self) -> u64 {
        self.lock().cache.generation()
    }

    /// Live session bindings, oldest first, for persisting across restarts.
    pub fn affinity_export(&self) -> Vec<AffinityBinding> {
        let now = (self.clock)();
        self.lock().cache.export(now)
    }

    /// Restore persisted bindings at startup: expired ones and ones whose account `known`
    /// rejects are dropped. Returns the number restored.
    pub fn affinity_import(
        &self,
        bindings: Vec<AffinityBinding>,
        known: &dyn Fn(&str) -> bool,
    ) -> usize {
        let now = (self.clock)();
        self.lock().cache.import(bindings, now, known)
    }

    fn pick_strategy(
        st: &mut State,
        strategy: Strategy,
        model: &str,
        avail: &[&Account],
    ) -> Option<AccountId> {
        if avail.is_empty() {
            return None;
        }
        let key = format!("{PROVIDER}:{model}");
        match strategy {
            Strategy::FillFirst => Some(avail[0].id.clone()),
            Strategy::RoundRobin => {
                if !st.rr_last.contains_key(&key) && st.rr_last.len() >= MAX_KEYS {
                    st.rr_last.clear();
                }
                let last = st.rr_last.get(&key).cloned().unwrap_or_default();
                let idx = if last.is_empty() {
                    0
                } else {
                    let i = avail.partition_point(|a| a.id <= last);
                    if i >= avail.len() {
                        0
                    } else {
                        i
                    }
                };
                let id = avail[idx].id.clone();
                st.rr_last.insert(key, id.clone());
                Some(id)
            }
            Strategy::WeightedRoundRobin => {
                if !st.wrr.contains_key(&key) && st.wrr.len() >= MAX_KEYS {
                    st.wrr.clear();
                }
                let s = st.wrr.entry(key).or_default();
                let weights: HashMap<String, i64> = avail
                    .iter()
                    .filter(|a| eff_weight(a) > 0)
                    .map(|a| (a.id.clone(), eff_weight(a)))
                    .collect();
                // prepare(): reset credits only when a configured weight changed.
                let changed = !s.weights.is_empty()
                    && weights
                        .iter()
                        .any(|(k, w)| s.weights.get(k).is_some_and(|p| p != w));
                if changed {
                    s.current.clear();
                }
                s.weights
                    .extend(weights.iter().map(|(k, v)| (k.clone(), *v)));
                if s.current.len() > 1024 || s.weights.len() > 1024 {
                    s.current.retain(|k, _| weights.contains_key(k));
                    s.weights.retain(|k, _| weights.contains_key(k));
                }
                let mut picked: Option<(&str, i64)> = None;
                let mut total: i64 = 0;
                for a in avail {
                    let w = eff_weight(a);
                    if w <= 0 {
                        continue;
                    }
                    let c = s.current.entry(a.id.clone()).or_insert(0);
                    *c = c.saturating_add(w);
                    total = total.saturating_add(w);
                    if picked.is_none_or(|(_, pc)| *c > pc) {
                        picked = Some((&a.id, *c));
                    }
                }
                let (id, _) = picked?;
                let id = id.to_string();
                if let Some(c) = s.current.get_mut(&id) {
                    *c = c.saturating_sub(total);
                }
                Some(id)
            }
        }
    }
}

fn share_exhausted(st: &State, req: &RouteRequest, id: &str, now: SystemTime) -> bool {
    let Some(share) = req.quota_share_percent else {
        return false;
    };
    st.accounts.get(id).is_some_and(|a| {
        a.used_fraction(now) >= quota::FULL_FRACTION
            || a.live_cycle(now)
                .is_some_and(|cycle| cycle.exhausted(req.client_key_label.as_deref(), share))
    })
}

/// Error kind of the state that blocks the account the longest.
fn blocking_failure(
    st: &State,
    id: &AccountId,
    model: &str,
    images: bool,
    now: SystemTime,
) -> Option<(SystemTime, ErrKind)> {
    let a = st.accounts.get(id)?;
    std::iter::once(&a.health)
        .chain(a.models.get(model))
        .chain(images.then_some(&a.images))
        .filter_map(|s| Some((s.live_until(now)?, s.failure()?.kind())))
        .max_by_key(|(t, _)| *t)
}

/// The first recovery among cooling accounts, and whether every one is out of quota.
fn first_recovery(
    st: &State,
    cooling: &[&Account],
    model: &str,
    images: bool,
    now: SystemTime,
) -> Option<(Duration, bool, ErrKind)> {
    let mut quota = true;
    let (until, reason) = cooling
        .iter()
        .filter_map(|a| {
            let (until, reason) = blocking_failure(st, &a.id, model, images, now)?;
            quota &= reason == ErrKind::UsageLimit;
            Some((until, reason))
        })
        .min_by_key(|(until, _)| *until)?;
    Some((until.duration_since(now).unwrap_or_default(), quota, reason))
}

/// Failures that waiting does not fix: an operator has to act.
fn needs_operator(reason: ErrKind) -> bool {
    matches!(
        reason,
        ErrKind::Auth | ErrKind::PaymentRequired | ErrKind::WorkspaceDeactivated
    )
}

/// Last observed used fraction of the account's fullest live window (0 = unknown).
fn used(st: &State, id: &str, now: SystemTime) -> f64 {
    st.accounts.get(id).map_or(0.0, |a| a.used_fraction(now))
}

/// Expired auth/payment failures still prevent preserving an unavailable binding.
fn blocked_by_quota_or_auth(st: &State, a: &Account, model: &str, now: SystemTime) -> bool {
    if a.disabled {
        return true;
    }
    let Some(state) = st.accounts.get(&a.id) else {
        return false;
    };
    match state.health.failure().map(Failure::kind) {
        Some(kind) if needs_operator(kind) => return true,
        Some(ErrKind::UsageLimit) if state.health.live_until(now).is_some() => return true,
        _ => {}
    }
    state
        .models
        .get(model)
        .and_then(Health::failure)
        .is_some_and(|f| f.kind() != ErrKind::Transient)
}

impl Router for CpaRouter {
    fn update_config(&self, cfg: &RoutingConfig) {
        if let Some(ttl) = cfg.ttl().ok().filter(|d| !d.is_zero()) {
            self.lock().cache.set_ttl(ttl);
        }
        self.cfg.store(Arc::new(cfg.clone()));
    }
    fn forget_account(&self, id: &AccountId) {
        let mut st = self.lock();
        self.mark_cycle_share_changed(st.accounts.remove(id).is_some_and(|a| a.cycle.is_some()));
        st.cache.invalidate_auth(id);
        st.rr_last.retain(|_, v| v != id);
        for state in st.wrr.values_mut() {
            state.current.remove(id);
            state.weights.remove(id);
        }
    }
    fn cooling_until(&self, id: &AccountId) -> Option<SystemTime> {
        let now = (self.clock)();
        self.lock().accounts.get(id)?.health.live_until(now)
    }
    fn cooling_reason(&self, id: &AccountId) -> Option<&'static str> {
        let now = (self.clock)();
        let st = self.lock();
        let health = &st.accounts.get(id)?.health;
        health.live_until(now)?;
        Some(health.failure()?.kind().as_str())
    }
    fn is_hard_cooling(&self, id: &AccountId) -> bool {
        let now = (self.clock)();
        self.lock().accounts.get(id).is_some_and(|a| {
            a.health.live_until(now).is_some()
                && a.health.failure().is_some_and(|f| needs_operator(f.kind()))
        })
    }
    fn model_cooling_until(&self, id: &AccountId, model: &str) -> Option<SystemTime> {
        let now = (self.clock)();
        let model = canonical_model_key(model);
        blocking_failure(&self.lock(), id, &model, false, now).map(|(until, _)| until)
    }
    fn model_cooldowns(&self, id: &AccountId) -> Vec<ModelCooldown> {
        let now = (self.clock)();
        let st = self.lock();
        let Some(a) = st.accounts.get(id) else {
            return vec![];
        };
        let mut cooldowns: Vec<_> = a
            .models
            .iter()
            .filter_map(|(model, health)| {
                Some(ModelCooldown {
                    model: model.clone(),
                    until_ms: ms(health.live_until(now)?),
                    reason: health.failure()?.kind(),
                })
            })
            .collect();
        cooldowns.sort_unstable_by(|a, b| a.model.cmp(&b.model));
        cooldowns
    }
    fn image_cooling_until(&self, id: &AccountId) -> Option<SystemTime> {
        let now = (self.clock)();
        self.lock().accounts.get(id)?.images.live_until(now)
    }
    fn usable_other(&self, req: &RouteRequest, current: &AccountId, accounts: &[Account]) -> bool {
        self.any_other(
            req,
            current,
            accounts,
            &req.exclude,
            |st, id, model, now| blocking_failure(st, id, model, req.images, now).is_none(),
        )
    }
    fn is_known_supporter(&self, id: &AccountId, model: &str) -> bool {
        self.lock()
            .supports(id, &canonical_model_key(model), (self.clock)())
    }
    fn has_eligible_supporter(
        &self,
        req: &RouteRequest,
        current: &AccountId,
        accounts: &[Account],
    ) -> bool {
        // A previous attempt still proves support even though it cannot be retried.
        self.any_other(req, current, accounts, &[], State::supports)
    }
    fn has_usable_supporter(
        &self,
        req: &RouteRequest,
        current: &AccountId,
        accounts: &[Account],
    ) -> bool {
        self.any_other(
            req,
            current,
            accounts,
            &req.exclude,
            |st, id, model, now| {
                st.supports(id, model, now)
                    && blocking_failure(st, id, model, req.images, now).is_none()
            },
        )
    }
    fn prefer_other(&self, req: &RouteRequest, current: &AccountId, accounts: &[Account]) -> bool {
        self.any_other(
            req,
            current,
            accounts,
            &req.exclude,
            |st, id, model, now| {
                blocking_failure(st, id, model, req.images, now).is_none()
                    && used(st, current, now) >= quota::FULL_FRACTION
                    && st.fresher(id, current, model, now)
            },
        )
    }
    fn pool_recovery(&self, req: &RouteRequest, accounts: &[Account]) -> Option<PoolRecovery> {
        let scoped = req.scope(accounts);
        let now = (self.clock)();
        let model = canonical_model_key(&req.model);
        let weighted = self.cfg.load().strategy == Strategy::WeightedRoundRobin;
        let st = self.lock();
        let mut pool: Vec<&Account> = scoped
            .iter()
            .filter(|a| {
                eligible(a, &req.exclude, weighted)
                    && !share_exhausted(&st, req, &a.id, now)
                    && !st.unsupported(&a.id, &model, now)
            })
            .collect();
        let reason = |a: &Account| {
            blocking_failure(&st, &a.id, &model, req.images, now).map(|(_, reason)| reason)
        };
        if pool.iter().any(|a| reason(a).is_none()) {
            return Some(PoolRecovery::Usable);
        }
        let waits = |a: &Account| reason(a).is_some_and(|r| !needs_operator(r));
        if pool.iter().any(|a| waits(a)) {
            pool.retain(|a| waits(a));
        }
        let (retry_after, quota, reason) = first_recovery(&st, &pool, &model, req.images, now)?;
        Some(PoolRecovery::Cooling {
            retry_after,
            quota,
            reason,
        })
    }
    fn other_with_quota(
        &self,
        req: &RouteRequest,
        current: &AccountId,
        accounts: &[Account],
    ) -> Option<QuotaSnapshot> {
        let scoped = req.scope(accounts);
        let now = (self.clock)();
        let model = canonical_model_key(&req.model);
        let weighted = self.cfg.load().strategy == Strategy::WeightedRoundRobin;
        let st = self.lock();
        scoped
            .iter()
            .filter(|a| {
                a.id != *current
                    && eligible(a, &[], weighted)
                    && !share_exhausted(&st, req, &a.id, now)
                    && blocking_failure(&st, &a.id, &model, req.images, now).is_none()
                    && st.fresher(&a.id, current, &model, now)
            })
            .min_by(|a, b| used(&st, &a.id, now).total_cmp(&used(&st, &b.id, now)))
            .map(|a| {
                st.accounts
                    .get(&a.id)
                    .and_then(|a| a.quota.clone())
                    .unwrap_or_default()
            })
    }
    fn observe_plan(&self, id: &AccountId, plan: &str) {
        if plan.trim().is_empty() {
            return;
        }
        let mut st = self.lock();
        let mut cycle_changed = false;
        if st
            .accounts
            .entry(id.clone())
            .or_default()
            .observe_plan(plan, &mut cycle_changed)
        {
            st.plan_generation += 1;
        }
        self.mark_cycle_share_changed(cycle_changed);
    }
    fn observed_plan(&self, id: &AccountId) -> Option<String> {
        self.lock().accounts.get(id)?.observed_plan.clone()
    }
    fn plan_generation(&self) -> u64 {
        self.lock().plan_generation
    }
    fn observe_models(&self, id: &AccountId, models: HashSet<String>) {
        let models = models
            .into_iter()
            .map(|model| canonical_model_key(&model))
            .filter(|model| !model.is_empty())
            .collect();
        self.lock()
            .accounts
            .entry(id.clone())
            .or_default()
            .observed_models = Some(models);
    }
    fn clear_cooldown(&self, id: &AccountId) -> bool {
        let now = (self.clock)();
        let mut st = self.lock();
        let Some(a) = st.accounts.get_mut(id) else {
            return false;
        };
        let live = a.clear_cooldowns(now);
        let had_plan = a.observed_plan.take().is_some();
        let had_models = a.observed_models.take().is_some();
        if live || had_plan || had_models {
            st.plan_generation += 1;
        }
        live
    }
    fn clear_quota_cooldown(&self, id: &AccountId) -> bool {
        let now = (self.clock)();
        let mut st = self.lock();
        let Some(a) = st.accounts.get_mut(id) else {
            return false;
        };
        a.clear_quota_cooldown(now)
    }
    fn observe_quota_for_attempt(
        &self,
        id: &AccountId,
        quota: &QuotaSnapshot,
        at: SystemTime,
        attempt_id: Option<i64>,
    ) {
        let now = (self.clock)();
        let mut st = self.lock();
        let mut cycle_changed = false;
        if st.accounts.entry(id.clone()).or_default().apply_quota(
            quota,
            at,
            now,
            attempt_id,
            &mut cycle_changed,
        ) {
            st.plan_generation += 1;
        }
        self.mark_cycle_share_changed(cycle_changed);
    }

    fn observe_limit(&self, id: &AccountId, reached: bool, at: SystemTime) {
        let now = (self.clock)();
        self.lock()
            .accounts
            .entry(id.clone())
            .or_default()
            .observe_limit(reached, at, now);
    }

    fn abandon_quota_attempt(&self, id: &AccountId, attempt_id: i64) {
        let mut st = self.lock();
        self.mark_cycle_share_changed(
            st.accounts
                .get_mut(id)
                .and_then(|a| a.cycle.as_mut())
                .is_some_and(|cycle| cycle.abandon_attempt(attempt_id)),
        );
    }

    fn reset_account_quota(&self, id: &AccountId, at: SystemTime) -> bool {
        let now = (self.clock)();
        let mut st = self.lock();
        let a = st.accounts.entry(id.clone()).or_default();
        if a.quota_reset_at.is_some_and(|last| at <= last) {
            return false;
        }
        let cleared = a.clear_quota_cooldown(now);
        a.quota = None;
        a.limit = None;
        a.quota_at = None;
        a.quota_reset_at = Some(at);
        let cycle = Some(CycleShareState::reset(at));
        let changed = a.cycle != cycle;
        a.cycle = cycle;
        self.mark_cycle_share_changed(changed);
        cleared
    }

    fn record_key_usage_priced(
        &self,
        id: &AccountId,
        key_label: &str,
        weight: f64,
        sent_at: SystemTime,
        request_id: Option<i64>,
        priced: bool,
    ) {
        let mut st = self.lock();
        self.mark_cycle_share_changed(
            st.accounts
                .get_mut(id)
                .is_some_and(|a| a.record_usage(key_label, weight, sent_at, request_id, priced)),
        );
    }

    fn hydrate_cycle_share(&self, id: &AccountId, data: CycleShareHydration) {
        // A short-only observation has no ledger. Let a live long window anchor its own.
        if data.baseline.baseline_started_ms == 0 {
            if let Some((quota, at)) = data.quota {
                self.observe_quota(id, &quota, at);
            }
            return;
        }
        let now = (self.clock)();
        let mut st = self.lock();
        let a = st.accounts.entry(id.clone()).or_default();
        let previous_cycle = a.cycle.take();
        let mut baseline = data.baseline;
        // Infer the legacy interval before replay can advance either cursor.
        // A same-tick pending owner without a slope may already have settled.
        baseline.unsettled_weight.get_or_insert_with(|| {
            if baseline.interval_weights.is_empty() {
                0.0
            } else if baseline.ref_slope.is_some()
                || baseline.settled_at_ms != baseline.checkpoint_at_ms
                || !baseline.recent_clean_steps.is_empty()
            {
                baseline.interval_weights.values().sum()
            } else {
                // Without a slope on the exact settlement tick and with no clean-step
                // history, only a key with positive settled_pct could have kept its
                // pending-settled weight in interval_weights.
                baseline
                    .interval_weights
                    .iter()
                    .filter(|(label, _)| {
                        baseline.settled_pct.get(*label).copied().unwrap_or(0.0) <= 0.0
                    })
                    .map(|(_, weight)| *weight)
                    .sum()
            }
        });
        let start =
            SystemTime::UNIX_EPOCH + Duration::from_millis(baseline.baseline_started_ms as u64);
        a.quota_at = Some(start);
        if baseline.fresh_reset {
            a.quota_reset_at = Some(start);
        }
        let cursor = baseline.checkpoint_at_ms.or(baseline.settled_at_ms);
        // Older checkpoints tracked some completions by count alone.
        let mut included = baseline
            .checkpoint_usage_count
            .saturating_sub(baseline.checkpoint_usage_ids.len());
        baseline.high_water_pct = baseline.high_water_pct.max(baseline.baseline_used_pct);
        baseline.discard_unbound_pending();
        a.cycle = Some(CycleShareState {
            current_used_pct: baseline.last_used_pct.unwrap_or(baseline.baseline_used_pct),
            baseline,
        });
        if cursor.is_none() && data.events.is_empty() {
            for (label, weight) in data.key_weights {
                a.record_usage(&label, weight, start, None, true);
            }
        }
        let mut cycle_changed = false;
        let has_saved_pct = a
            .cycle
            .as_ref()
            .is_some_and(|c| c.baseline.last_used_pct.is_some());
        let mut changed = data.quota.is_some_and(|(q, at)| {
            if has_saved_pct {
                // Pre-cursor SQL snapshots can lag behind an observed retry/overload
                // header that was never written to quota_obs. Restore live windows and
                // plan for routing without re-running reset detection against stale pct.
                a.restore_quota_snapshot(&q, at, now, &mut cycle_changed)
            } else {
                a.apply_quota(&q, at, now, None, &mut cycle_changed)
            }
        });
        // Compare against the original cursor throughout, including when a
        // quota and completion in the tail share the same millisecond.
        for event in data.events {
            match event {
                CycleShareEvent::Quota {
                    quota,
                    at,
                    attempt_id,
                } if cursor.is_none_or(|last| ms(at) > last) => {
                    changed |= a.apply_quota(&quota, at, now, attempt_id, &mut cycle_changed);
                }
                CycleShareEvent::Usage {
                    request_id,
                    label,
                    weight,
                    priced,
                    sent_at,
                } if weight > 0.0 && weight.is_finite() => {
                    if cursor == Some(ms(sent_at)) {
                        // A known ID must not consume a count-only completion.
                        if request_id.is_some_and(|id| {
                            a.cycle
                                .as_ref()
                                .is_some_and(|c| c.baseline.checkpoint_usage_ids.contains(&id))
                        }) {
                            continue;
                        }
                        if included > 0 {
                            included -= 1;
                            continue;
                        }
                    }
                    if cursor.is_none_or(|last| ms(sent_at) >= last) {
                        a.record_usage(&label, weight, sent_at, request_id, priced);
                    }
                }
                _ => {}
            }
        }
        self.mark_cycle_share_changed(a.cycle != previous_cycle);
        if changed {
            st.plan_generation += 1;
        }
    }

    fn cycle_share_snapshot(&self, id: &AccountId) -> Option<CycleShareSnapshot> {
        let now = (self.clock)();
        Some(self.lock().accounts.get(id)?.live_cycle(now)?.snapshot())
    }

    fn external_credits(
        &self,
        id: &AccountId,
        resets_at_ms: i64,
    ) -> Option<ciallopa_core::ExternalCredits> {
        let st = self.lock();
        let b = &st.accounts.get(id)?.live_cycle((self.clock)())?.baseline;
        if !ciallopa_core::same_reset_ms(b.resets_at_ms, resets_at_ms) {
            return None;
        }
        b.external.clone()
    }

    fn set_external_credits(
        &self,
        id: &AccountId,
        update: ExternalCreditsUpdate,
        fit: Option<ExternalFit>,
        as_of_ms: i64,
    ) -> Result<CycleShareSnapshot, ExternalCreditsError> {
        let mut st = self.lock();
        let now = (self.clock)();
        let cycle = st
            .accounts
            .get_mut(id)
            .filter(|a| a.live_cycle(now).is_some())
            .and_then(|a| a.cycle.as_mut())
            .filter(|c| !c.baseline.fresh_reset && c.baseline.resets_at_ms > ms(now))
            .ok_or(ExternalCreditsError::NoLiveCycle)?;
        self.mark_cycle_share_changed(cycle.set_external(update, fit, as_of_ms)?);
        Ok(cycle.snapshot())
    }

    fn cycle_share_generation(&self) -> u64 {
        self.cycle_share_gen.load(Ordering::Acquire)
    }

    fn cycle_share_baselines(&self) -> BTreeMap<AccountId, CycleShareBaseline> {
        self.lock()
            .accounts
            .iter()
            .filter_map(|(id, a)| Some((id.clone(), a.cycle.as_ref()?.baseline.clone())))
            .collect()
    }

    fn has_full_window(&self, id: &AccountId) -> bool {
        let now = (self.clock)();
        used(&self.lock(), id, now) >= quota::FULL_FRACTION
    }

    fn key_share_exhausted(&self, req: &RouteRequest, id: &AccountId) -> bool {
        let now = (self.clock)();
        share_exhausted(&self.lock(), req, id, now)
    }

    fn note_attempt(&self, id: &AccountId) {
        let now = (self.clock)();
        self.lock()
            .accounts
            .entry(id.clone())
            .or_default()
            .bump(now, 1, 0);
    }
    fn content_ok(&self, id: &AccountId, model: &str) {
        let model = canonical_model_key(model);
        let mut st = self.lock();
        let a = st.accounts.entry(id.clone()).or_default();
        a.overload = OverloadState::default();
        if !model.is_empty() {
            a.model_overloads.remove(&model);
            a.supported_models.insert(model);
        }
    }
    fn overload_stats(&self, id: &AccountId) -> (u64, u64) {
        let h = hour_of((self.clock)());
        self.lock().accounts.get(id).map_or((0, 0), |a| {
            a.stats
                .iter()
                .filter(|s| s.0 + 24 > h && s.0 <= h)
                .fold((0, 0), |a, s| (a.0 + s.1, a.1 + s.2))
        })
    }
    fn select(&self, req: &RouteRequest, accounts: &[Account]) -> Result<Selection, RouteError> {
        // The key's allowlist bounds everything below, including preserved session bindings.
        let scoped = req.scope(accounts);
        let accounts = scoped.as_ref();
        let now = (self.clock)();
        let model = canonical_model_key(&req.model);
        let cfg = self.cfg.load_full();
        let keys = BindingKeys::new(req, &model, &cfg);
        let weighted = cfg.strategy == Strategy::WeightedRoundRobin;
        let by_id: HashMap<&str, &Account> = accounts.iter().map(|a| (a.id.as_str(), a)).collect();

        let mut cands: Vec<&Account> = accounts
            .iter()
            .filter(|a| eligible(a, &req.exclude, weighted))
            .collect();
        if cands.is_empty() {
            return Err(RouteError::NoAccounts);
        }
        cands.sort_by(|a, b| a.id.cmp(&b.id));
        let mut st = self.lock();
        for a in &cands {
            if let Some(state) = st.accounts.get_mut(&a.id) {
                state.health.expire(now);
                if let Some(health) = state.models.get_mut(&model) {
                    health.expire(now);
                }
            }
        }
        let before = cands.len();
        cands.retain(|a| !share_exhausted(&st, req, &a.id, now));
        // Confirmed model incompatibility cannot be fixed by waiting for quota.
        if cands.len() < before && cands.iter().all(|a| st.unsupported(&a.id, &model, now)) {
            return Err(RouteError::KeyQuotaShareExhausted);
        }
        let available: Vec<&Account> = cands
            .iter()
            .copied()
            .filter(|a| blocking_failure(&st, &a.id, &model, req.images, now).is_none())
            .collect();
        if available.is_empty() {
            // An incompatible account cannot restore service when its negative cache expires.
            if cands.iter().any(|a| !st.unsupported(&a.id, &model, now)) {
                cands.retain(|a| !st.unsupported(&a.id, &model, now));
            }
            let (retry_after, quota, reason) = first_recovery(&st, &cands, &model, req.images, now)
                .expect("all remaining candidates are cooling");
            return Err(RouteError::AllCoolingDown {
                retry_after,
                quota,
                reason,
            });
        }

        st.remember_model(req, &model);
        // Cold pick: prefer observed model support when available (joined by accounts of unknown
        // support once every supporter is full), then avoid accounts over the quota threshold,
        // then full ones, then pick from the highest priority tier.
        let thr = cfg.quota_avoid_threshold;
        let limits: Vec<f64> = [thr, quota::FULL_FRACTION]
            .into_iter()
            .filter(|l| *l > 0.0 && *l <= quota::FULL_FRACTION)
            .collect();
        let cold = |st: &mut State| -> Option<AccountId> {
            let filtered: Vec<&Account>;
            let mut pool = available.as_slice();
            let supported: Vec<_> = if model.is_empty() {
                // Soft hint only: retain the whole pool if the hinted model is blocked everywhere.
                if let Some(hint) = req
                    .client_key_label
                    .as_ref()
                    .and_then(|k| st.last_models.get(k))
                {
                    pool.iter()
                        .copied()
                        .filter(|a| blocking_failure(st, &a.id, hint, req.images, now).is_none())
                        .collect()
                } else {
                    Vec::new()
                }
            } else {
                let has_quota = |a: &&Account| used(st, &a.id, now) < quota::FULL_FRACTION;
                let mut supported: Vec<_> = pool
                    .iter()
                    .copied()
                    .filter(|a| {
                        st.accounts
                            .get(&a.id)
                            .and_then(|state| state.observed_models.as_ref())
                            .is_some_and(|models| models.contains(&model))
                    })
                    .collect();
                if !supported.is_empty() && !supported.iter().any(has_quota) {
                    supported.extend(
                        pool.iter()
                            .copied()
                            .filter(|a| has_quota(a) && !st.lacks(&a.id, &model)),
                    );
                }
                supported
            };
            if !supported.is_empty() {
                pool = &supported;
            }
            if let Some(below) = limits
                .iter()
                .map(|l| {
                    pool.iter()
                        .copied()
                        .filter(|a| used(st, &a.id, now) < *l)
                        .collect::<Vec<_>>()
                })
                .find(|p| !p.is_empty())
            {
                filtered = below;
                pool = &filtered;
            }
            let best = pool.iter().map(|a| a.priority).max()?;
            let tier: Vec<&Account> = pool
                .iter()
                .copied()
                .filter(|a| a.priority == best)
                .collect();
            Self::pick_strategy(st, cfg.strategy, &model, &tier)
        };
        // A bound session leaves a full account when another available one is not full.
        let moving = |st: &State, id: &str| {
            used(st, id, now) >= quota::FULL_FRACTION
                && available.iter().any(|a| st.fresher(&a.id, id, &model, now))
        };
        let fresh = |account: AccountId| {
            Ok(Selection {
                account,
                from_binding: false,
            })
        };

        let Some(keys) = keys else {
            return cold(&mut st)
                .map(fresh)
                .unwrap_or(Err(RouteError::NoAccounts));
        };
        let preserve_quota = cfg.session_affinity_rebind_on == RebindOn::Quota;
        // A new image binding would also steer the next empty-model WS handshake.
        let bind = |st: &mut State, id: &str| {
            if !req.images {
                keys.bind(&mut st.cache, id, now);
            }
        };
        let preserve = |st: &State, id: &str| {
            preserve_quota
                && !share_exhausted(st, req, id, now)
                && by_id
                    .get(id)
                    .is_some_and(|a| !blocked_by_quota_or_auth(st, a, &model, now))
        };
        let in_avail = |id: &str| {
            available
                .binary_search_by(|a| a.id.as_str().cmp(id))
                .is_ok()
        };

        if model.is_empty() {
            let prefixes = std::iter::once(keys.primary.as_str())
                .chain(keys.fallback.as_deref().filter(|_| keys.inherits_parent));
            if let Some(account) = st
                .cache
                .latest_model(prefixes, now, |id| in_avail(id) && !moving(&st, id))
            {
                bind(&mut st, &account);
                return Ok(Selection {
                    account,
                    from_binding: true,
                });
            }
        }
        let primary = if req.images {
            st.cache.get(&keys.primary, now)
        } else {
            st.cache.get_and_refresh(&keys.primary, now)
        };
        if let Some(cached) = primary {
            let leave = in_avail(&cached) && moving(&st, &cached);
            if in_avail(&cached) && !leave {
                bind(&mut st, &cached);
                return Ok(Selection {
                    account: cached,
                    from_binding: true,
                });
            }
            let Some(pick) = cold(&mut st) else {
                return Err(RouteError::NoAccounts);
            };
            if !leave && preserve(&st, &cached) {
                bind(&mut st, &cached);
            } else {
                bind(&mut st, &pick);
            }
            return fresh(pick);
        }
        if let Some(fk) = &keys.fallback {
            if let Some(cached) = st.cache.get(fk, now) {
                let leave = in_avail(&cached) && moving(&st, &cached);
                if in_avail(&cached) && keys.inherits_parent && !leave {
                    bind(&mut st, &cached);
                    return Ok(Selection {
                        account: cached,
                        from_binding: true,
                    });
                }
                if keys.aliased && !leave && preserve(&st, &cached) {
                    let Some(pick) = cold(&mut st) else {
                        return Err(RouteError::NoAccounts);
                    };
                    bind(&mut st, &cached);
                    return fresh(pick);
                }
            }
        }
        let Some(pick) = cold(&mut st) else {
            return Err(RouteError::NoAccounts);
        };
        bind(&mut st, &pick);
        fresh(pick)
    }

    fn report(&self, req: &RouteRequest, account: &AccountId, outcome: &Outcome) {
        let now = (self.clock)();
        let cfg = self.cfg.load_full();
        let model = canonical_model_key(&req.model);
        let keys = if req.images {
            None
        } else {
            BindingKeys::new(req, &model, &cfg)
        };
        // These failures never cool credentials or change bindings.
        if matches!(
            outcome,
            Outcome::Transport | Outcome::ClientError { .. } | Outcome::EgressBlocked
        ) {
            return;
        }
        let mut st = self.lock();
        if matches!(
            outcome,
            Outcome::Success { .. } | Outcome::ModelUnsupported { .. }
        ) {
            st.remember_model(req, &model);
        }
        let State {
            accounts,
            plan_generation,
            ..
        } = &mut *st;
        let a = accounts.entry(account.clone()).or_default();
        let at = req.attempt_at.unwrap_or(now);
        if matches!(
            outcome,
            Outcome::RateLimited {
                usage_limit: true,
                ..
            }
        ) && a.stale(at)
        {
            return;
        }
        let (quota, attempt_id) = match outcome {
            Outcome::Success { quota } => (quota.as_ref(), req.usage_request_id),
            Outcome::RateLimited { quota, .. } => (quota.as_ref(), None),
            _ => (None, None),
        };
        if let Some(quota) = quota {
            let mut cycle_changed = false;
            if a.apply_quota(quota, at, now, attempt_id, &mut cycle_changed) {
                *plan_generation += 1;
            }
            self.mark_cycle_share_changed(cycle_changed);
        }
        let kind = match outcome {
            Outcome::ImageRateLimited { retry_after } => {
                a.images.on_rate_limit(now, *retry_after, true);
                return;
            }
            Outcome::Success { .. } => {
                if req.images {
                    a.images.on_ok(req.attempt_at);
                }
                if !a.on_success(&model, req.attempt_at) {
                    return;
                }
                None
            }
            Outcome::RateLimited {
                retry_after,
                usage_limit,
                ..
            } => {
                if *usage_limit {
                    // Without advice the windows just observed say when quota returns.
                    let reset =
                        retry_after.or_else(|| quota::full_window_delay(a.quota.as_ref()?, now));
                    a.health.on_rate_limit(now, reset, true);
                    let until = a.health.live_until(now).expect("new usage cooldown");
                    let model = a.models.entry(model).or_default();
                    let level = model
                        .failure()
                        .and_then(Failure::quota_window)
                        .map_or(0, |(_, level)| level);
                    model.merge_longer(
                        now,
                        until,
                        Failure::UsageLimit {
                            window_end: until,
                            level,
                        },
                    );
                    Some(ErrKind::UsageLimit)
                } else {
                    a.models
                        .entry(model)
                        .or_default()
                        .on_rate_limit(now, *retry_after, false);
                    Some(ErrKind::RateLimited)
                }
            }
            Outcome::AuthFailed => {
                a.health
                    .merge_longer(now, now + AUTH_COOLDOWN, Failure::Auth);
                Some(ErrKind::Auth)
            }
            Outcome::ModelUnsupported { retry_after } => {
                if model.is_empty() {
                    return;
                }
                let delay = retry_after
                    .filter(|d| !d.is_zero())
                    .unwrap_or(NOT_FOUND_COOLDOWN);
                a.models.entry(model).or_default().merge_longer(
                    now,
                    now + delay,
                    Failure::ModelUnsupported,
                );
                Some(ErrKind::ModelUnsupported)
            }
            Outcome::NotFound {
                retry_after,
                cooldown,
            } => {
                let d = retry_after.filter(|d| !d.is_zero()).unwrap_or(*cooldown);
                if d.is_zero() {
                    return;
                }
                a.models
                    .entry(model)
                    .or_default()
                    .merge_longer(now, now + d, Failure::NotFound);
                Some(ErrKind::NotFound)
            }
            Outcome::PaymentRequired {
                deactivated,
                cooldown,
            } => {
                if cooldown.is_zero() {
                    return;
                }
                let failure = if *deactivated {
                    Failure::WorkspaceDeactivated
                } else {
                    Failure::PaymentRequired
                };
                a.health.merge_longer(now, now + *cooldown, failure);
                Some(failure.kind())
            }
            Outcome::Overloaded {
                streak,
                base,
                max,
                cool,
                retry_after,
            } => {
                a.bump(now, 0, 1);
                let e = if model.is_empty() {
                    &mut a.overload
                } else {
                    a.model_overloads.entry(model.clone()).or_default()
                };
                e.streak = e.streak.saturating_add(1);
                if !*cool || *streak == 0 || base.is_zero() || e.streak < *streak {
                    return;
                }
                let step = base.saturating_mul(1u32.checked_shl(e.level).unwrap_or(u32::MAX));
                let d = retry_after
                    .map_or(step, |ra| step.max(ra))
                    .min((*max).max(*base));
                e.streak = 0;
                e.level = e.level.saturating_add(1).min(16);
                let health = if model.is_empty() {
                    &mut a.health
                } else {
                    a.models.entry(model).or_default()
                };
                health.merge_longer(now, now + d, Failure::Overloaded);
                Some(ErrKind::Overloaded)
            }
            Outcome::ServerError { cooldown, .. } => {
                a.server_streak = a.server_streak.saturating_add(1);
                let Some(d) = cooldown
                    .filter(|d| !d.is_zero() && a.server_streak >= TRANSIENT_STREAK)
                    .map(|d| d.min(TRANSIENT_COOLDOWN_MAX))
                else {
                    return;
                };
                a.server_streak = 0;
                a.models
                    .entry(model)
                    .or_default()
                    .merge_longer(now, now + d, Failure::Transient);
                Some(ErrKind::Transient)
            }
            Outcome::Transport | Outcome::ClientError { .. } | Outcome::EgressBlocked => {
                unreachable!()
            }
        };
        if kind.is_some() {
            a.cooled_at = Some(now);
        }
        let Some(keys) = keys else {
            return;
        };
        if kind.is_some_and(|k| {
            cfg.session_affinity_rebind_on == RebindOn::Quota && k == ErrKind::Transient
        }) {
            return;
        }
        if kind.is_none() {
            keys.success(&mut st.cache, account, now);
        } else {
            for key in keys.reported_keys() {
                st.cache.compare_and_delete(key, account);
            }
        }
    }
}

#[cfg(test)]
mod tests;
