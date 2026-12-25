use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

/// Stable local id of an account = auth file stem (e.g. `alice@example.com-plus`).
pub type AccountId = String;

/// Routing-relevant view of an account. Produced by `AccountStore`, consumed by `Router`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Account {
    pub id: AccountId,
    pub email: Option<String>,
    /// ChatGPT workspace/account id sent as `chatgpt-account-id`.
    pub chatgpt_account_id: Option<String>,
    pub plan_type: Option<String>,
    /// Higher first; default 0 (CPA semantics).
    pub priority: i32,
    /// For weighted-round-robin; default 1, <=0 excludes. Max 1_000_000.
    pub weight: i64,
    pub disabled: bool,
}

/// A `*.json` file in the auth directory that is not loaded as an account. Carries file
/// metadata only, never file contents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedAuthFile {
    /// File name inside the auth directory.
    pub file: String,
    pub reason: SkipReason,
    /// `type` of a non-codex file (`claude`, `gemini`, ...), or the I/O error of a failed read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Owner, group and permission bits of the file, when they can be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<u32>,
    /// The file still exists but cannot be read or parsed right now, and an account already
    /// loaded from it stays as it was (last good contents, cooldowns, bindings, connections).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub kept: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    /// The server user may not read the file.
    PermissionDenied,
    ReadError,
    InvalidJson,
    /// A CPA auth file of another provider (`type` other than `codex`).
    UnsupportedType,
    /// No `access_token` (for example a Codex CLI `auth.json`, which goes through import).
    MissingTokens,
    /// The file name cannot be an account id.
    InvalidName,
}

impl SkipReason {
    /// The file is still there but unreadable or unparsable (permissions, I/O error, a half
    /// written file): a rescan keeps an account already loaded from it instead of removing it.
    /// Only a file that is gone removes its account.
    pub fn keeps_account(self) -> bool {
        matches!(
            self,
            Self::PermissionDenied | Self::ReadError | Self::InvalidJson
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportOutcome {
    Added(AccountId),
    /// The same account is already present; nothing was written.
    Exists(AccountId),
}

/// Management change of an account's routing fields (stored in its auth file).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountPatch {
    pub disabled: Option<bool>,
    pub weight: Option<i64>,
    pub priority: Option<i32>,
}

#[derive(Clone, PartialEq)]
pub struct Credentials {
    pub account: AccountId,
    pub access_token: String,
    pub chatgpt_account_id: Option<String>,
}
impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("account", &self.account)
            .field("access_token", &"<redacted>")
            .field("chatgpt_account_id", &self.chatgpt_account_id)
            .finish()
    }
}

/// Session identity extracted from a client request (CPA session/info.go order).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionInfo {
    /// e.g. `codex:<thread>`, `pck:<prompt_cache_key>`, `conv:<id>`, `derived:<hash>`.
    pub key: Option<String>,
    pub parent_key: Option<String>,
    pub is_subagent: bool,
    /// Codex fork (`forked_from_thread_id`): inherits parent binding but is not a subagent.
    pub is_fork: bool,
}

/// Input to `Router::select`.
#[derive(Debug, Clone, Default)]
pub struct RouteRequest {
    /// Native image generation or editing, independent of the model name.
    pub images: bool,
    pub client_key_label: Option<std::sync::Arc<str>>,
    /// SHA-256 of the client key secret; matches the live key across hot reloads.
    pub key_digest: Option<[u8; 32]>,
    pub quota_share_percent: Option<u8>,
    /// Accounts the client key may use (sorted); `None` = unrestricted.
    pub allowed_accounts: Option<std::sync::Arc<[AccountId]>>,
    pub model: String,
    pub session: SessionInfo,
    /// Accounts already tried in this request (failover within one request).
    pub exclude: Vec<AccountId>,
    /// When the current upstream attempt was sent. A later `Success` only clears cooldowns
    /// recorded before this instant (an in-flight success must not undo a newer cooldown).
    pub attempt_at: Option<std::time::SystemTime>,
    /// Usage row ID or a process-local negative ID without a recorder.
    /// Handshakes and prewarm turns cannot claim quota and have no ID here.
    pub usage_request_id: Option<i64>,
}

impl RouteRequest {
    /// Whether the client key may be routed to `id`.
    pub fn allows(&self, id: &str) -> bool {
        self.allowed_accounts
            .as_ref()
            .is_none_or(|list| list.iter().any(|a| a == id))
    }

    /// `accounts` limited to the client key's allowlist, in input order (borrowed when
    /// unrestricted). The single routing choke point for `allowed_accounts`.
    pub fn scope<'a>(&self, accounts: &'a [Account]) -> std::borrow::Cow<'a, [Account]> {
        match &self.allowed_accounts {
            None => std::borrow::Cow::Borrowed(accounts),
            Some(list) => std::borrow::Cow::Owned(
                accounts
                    .iter()
                    .filter(|a| list.iter().any(|id| id == &a.id))
                    .cloned()
                    .collect(),
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Selection {
    pub account: AccountId,
    /// True when chosen via an existing session binding.
    pub from_binding: bool,
}

/// Upstream reset timestamps can drift by up to two minutes between observations.
pub const RESET_TOLERANCE_SECS: i64 = 120;

pub fn same_reset(a: Option<i64>, b: Option<i64>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.abs_diff(b) <= RESET_TOLERANCE_SECS as u64,
        _ => a == b,
    }
}

pub fn same_reset_ms(a: i64, b: i64) -> bool {
    a.abs_diff(b) <= (RESET_TOLERANCE_SECS * 1000) as u64
}

pub fn is_long_window(window_minutes: Option<i64>) -> bool {
    window_minutes.is_some_and(|minutes| minutes > 1440)
}

/// Compare percentage points consistently at share limits and editor thresholds.
pub fn share_at_least(points: f64, threshold: f64) -> bool {
    const SHARE_EPS: f64 = 1e-12;
    points + SHARE_EPS >= threshold
}

#[test]
fn quota_boundaries() {
    assert!(same_reset(None, None));
    assert!(!same_reset(None, Some(1)));
    assert!(same_reset(Some(200), Some(80)));
    assert!(!same_reset(Some(80), Some(201)));
    assert!(!is_long_window(None));
    assert!(!is_long_window(Some(1440)));
    assert!(is_long_window(Some(1441)));
}

/// Quota window parsed from `x-codex-*` headers / usage_limit bodies.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QuotaWindow {
    pub used_percent: f64,
    pub window_minutes: Option<u64>,
    pub resets_at: Option<SystemTime>,
}

impl QuotaWindow {
    pub fn is_long(&self) -> bool {
        is_long_window(self.window_minutes.and_then(|m| i64::try_from(m).ok()))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QuotaSnapshot {
    pub primary: Option<QuotaWindow>,
    pub secondary: Option<QuotaWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
}

impl QuotaSnapshot {
    /// Apply a newer observation after the caller has checked plan and reset boundaries.
    /// A partial response may report its only window in a different slot.
    pub fn merge_same_plan(&mut self, newer: Self, now: SystemTime) {
        let live = |w: &QuotaWindow| w.resets_at.is_none_or(|end| end > now);
        let primary = newer.primary.filter(live);
        let secondary = newer.secondary.filter(live);
        let changes_kind = |a: &Option<QuotaWindow>, b: &Option<QuotaWindow>| {
            a.as_ref().zip(b.as_ref()).is_some_and(|(a, b)| {
                a.window_minutes.is_some()
                    && b.window_minutes.is_some()
                    && a.is_long() != b.is_long()
            })
        };
        if (secondary.is_none() && changes_kind(&primary, &self.primary))
            || (primary.is_none() && changes_kind(&secondary, &self.secondary))
        {
            std::mem::swap(&mut self.primary, &mut self.secondary);
        }
        self.primary = primary.or_else(|| self.primary.take().filter(live));
        self.secondary = secondary.or_else(|| self.secondary.take().filter(live));
        if newer.plan.is_some() {
            self.plan = newer.plan;
        }
    }
}

/// Replacement amounts for a particular live cycle. Only the router can
/// compute the adjustments, and only the usage ledger supplies the fit.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalCreditsUpdate {
    pub baseline_started_ms: i64,
    pub resets_at_ms: i64,
    pub other: f64,
    pub by_key: BTreeMap<String, f64>,
}

impl ExternalCreditsUpdate {
    pub fn checked_total(&self) -> Result<f64, ExternalCreditsError> {
        let total = self.other + self.by_key.values().sum::<f64>();
        if !total.is_finite() || self.other < 0.0 || self.by_key.values().any(|&v| v < 0.0) {
            return Err(ExternalCreditsError::InvalidAmount);
        }
        Ok(total)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalCreditsError {
    NoLiveCycle,
    StaleCycle,
    InvalidAmount,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExternalCredits {
    pub other: f64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub by_key: BTreeMap<String, f64>,
    pub as_of_ms: i64,
    /// Fixed at replacement time. Later local settlements accrue normally.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub adjustment_pct: BTreeMap<String, f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fit: Option<ExternalFit>,
}

impl ExternalCredits {
    pub fn total(&self) -> f64 {
        self.other + self.by_key.values().sum::<f64>()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ExternalFit {
    pub local_credits: f64,
    pub delta_pct: f64,
}

/// One account's complete cycle_share_state_v2 entry. An old v1 baseline
/// deserializes with an empty ledger and no replay cursor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CycleShareCheckpoint {
    pub window_minutes: u32,
    pub resets_at_ms: i64,
    pub baseline_used_pct: f64,
    pub baseline_started_ms: i64,
    pub fresh_reset: bool,
    /// Reset detection compares consecutive observations, including small corrections.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_used_pct: Option<f64>,
    #[serde(default)]
    pub high_water_pct: f64,
    #[serde(default)]
    pub settled_pct: BTreeMap<String, f64>,
    #[serde(default)]
    pub pending_pct: f64,
    #[serde(default)]
    pub pending_attempt_id: Option<i64>,
    /// Conservative credits per percentage point in this cycle.
    #[serde(default)]
    pub ref_slope: Option<f64>,
    #[serde(default)]
    pub carry_pct: f64,
    /// Shortest recent suffix covering five points, as (points, credits).
    #[serde(default)]
    pub recent_clean_steps: Vec<(f64, f64)>,
    #[serde(default)]
    pub interval_weights: BTreeMap<String, f64>,
    #[serde(default = "default_priced")]
    pub iw_all_priced: bool,
    /// Cumulative attribution weights per key for the current cycle.
    #[serde(default)]
    pub key_credits: BTreeMap<String, f64>,
    /// Credits that have never contributed to a local settlement. Only old
    /// checkpoints lack this count, which is reconstructed before replay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsettled_weight: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external: Option<ExternalCredits>,
    /// Older checkpoints may only contain credits accumulated since the last upgrade.
    #[serde(default)]
    pub key_credits_complete: bool,
    /// Attempt time of the last distribution to one or more keys.
    #[serde(default)]
    pub settled_at_ms: Option<i64>,
    /// Latest attempt included, even when a tick or a completion is still pending.
    #[serde(default)]
    pub checkpoint_at_ms: Option<i64>,
    /// Positive-weight completions already included at exactly checkpoint_at_ms.
    /// A quota frame can precede its completion with the same attempt time.
    #[serde(default)]
    pub checkpoint_usage_count: usize,
    /// Exact row IDs at the cursor. Ingress order can differ from completion order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checkpoint_usage_ids: Vec<i64>,
}

fn default_priced() -> bool {
    true
}

impl Default for CycleShareCheckpoint {
    fn default() -> Self {
        Self {
            window_minutes: 0,
            resets_at_ms: 0,
            baseline_used_pct: 0.0,
            baseline_started_ms: 0,
            fresh_reset: false,
            last_used_pct: None,
            high_water_pct: 0.0,
            settled_pct: BTreeMap::new(),
            pending_pct: 0.0,
            pending_attempt_id: None,
            ref_slope: None,
            carry_pct: 0.0,
            recent_clean_steps: Vec::new(),
            interval_weights: BTreeMap::new(),
            iw_all_priced: true,
            key_credits: BTreeMap::new(),
            unsettled_weight: Some(0.0),
            external: None,
            key_credits_complete: false,
            settled_at_ms: None,
            checkpoint_at_ms: None,
            checkpoint_usage_count: 0,
            checkpoint_usage_ids: Vec::new(),
        }
    }
}

pub type CycleShareBaseline = CycleShareCheckpoint;

impl CycleShareCheckpoint {
    /// A legacy v2 pending increase has no owner. Leave it in the high-water
    /// mark so it becomes unattributed without moving the replay cursor.
    pub fn discard_unbound_pending(&mut self) {
        if self.pending_attempt_id.is_none() {
            self.pending_pct = 0.0;
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub enum CycleShareEvent {
    Quota {
        quota: QuotaSnapshot,
        at: SystemTime,
        #[serde(default)]
        attempt_id: Option<i64>,
    },
    Usage {
        #[serde(default)]
        request_id: Option<i64>,
        label: String,
        weight: f64,
        #[serde(default = "default_priced")]
        priced: bool,
        sent_at: SystemTime,
    },
}

/// Startup only. Restore the merged quota through the checkpoint, then apply
/// events in supplied order (quota before completion for the same attempt).
/// Include quota after checkpoint_at_ms and positive usage *at or after* it.
/// The loader omits checkpoint_usage_ids. The router skips any legacy count without IDs.
/// Without a cursor, replay both from baseline_started_ms inclusive.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct CycleShareHydration {
    /// Default (zero start) for a standalone quota snapshot without a checkpoint.
    pub baseline: CycleShareBaseline,
    pub quota: Option<(QuotaSnapshot, SystemTime)>,
    /// Legacy aggregate for a v1 baseline without chronological events.
    #[serde(default)]
    pub key_weights: BTreeMap<String, f64>,
    #[serde(default)]
    pub events: Vec<CycleShareEvent>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CycleShareSnapshot {
    pub window_minutes: u32,
    pub resets_at_ms: i64,
    pub baseline_used_pct: f64,
    pub current_used_pct: f64,
    pub distributable_pct: f64,
    /// Growth above the baseline left over after settled and pending usage.
    pub unattributed_pct: f64,
    pub baseline_started_ms: i64,
    pub keys: Vec<CycleShareKeyUsage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external: Option<ExternalCredits>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CycleShareKeyUsage {
    pub label: String,
    /// Fraction of settled points, zero before the first distribution.
    pub weight_share: f64,
    /// Effective percentage points of the account window, including adjustments.
    pub used_pct: f64,
    /// Cumulative attribution weight in credits, including token-based estimates.
    #[serde(default)]
    pub credits: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_credits: Option<f64>,
}

/// When the accounts that can serve a request do so again, as the router knows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolRecovery {
    /// At least one of them is not cooling down.
    Usable,
    /// The first recovery and why that account cools. `quota`: every one is out of quota.
    Cooling {
        retry_after: std::time::Duration,
        quota: bool,
        reason: CooldownReason,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CooldownReason {
    RateLimited,
    UsageLimit,
    Auth,
    ModelUnsupported,
    NotFound,
    PaymentRequired,
    WorkspaceDeactivated,
    Transient,
    Overloaded,
}

impl CooldownReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RateLimited => "rate_limited",
            Self::UsageLimit => "usage_limit",
            Self::Auth => "auth",
            Self::ModelUnsupported => "model_unsupported",
            Self::NotFound => "not_found",
            Self::PaymentRequired => "payment_required",
            Self::WorkspaceDeactivated => "workspace_deactivated",
            Self::Transient => "transient",
            Self::Overloaded => "overloaded",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelCooldown {
    pub model: String,
    pub until_ms: i64,
    pub reason: CooldownReason,
}

/// Result of one upstream attempt, reported by forwarding to the router.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Success {
        quota: Option<QuotaSnapshot>,
    },
    /// 429 / usage_limit_reached. `retry_after` from body reset time, else Retry-After.
    RateLimited {
        retry_after: Option<Duration>,
        usage_limit: bool,
        quota: Option<QuotaSnapshot>,
    },
    /// 429 limited to native image generation and editing.
    ImageRateLimited {
        retry_after: Option<Duration>,
    },
    /// 401/403 after a forced refresh also failed.
    AuthFailed,
    /// Connect/reset/EOF/idle failure: observable, but never cools credentials or moves bindings.
    Transport,
    /// 400/404 or in-stream error whose body explicitly says the model is not supported /
    /// accessible for this account (cooldown for that model: Retry-After else 12h).
    ModelUnsupported {
        retry_after: Option<Duration>,
    },
    /// Any other 404: likely transient (upstream blip, model rollout). That model on that
    /// account cools for Retry-After, else `cooldown` (`[upstream_opts] not_found_cooldown_secs`;
    /// zero = not cooled, only failed over).
    NotFound {
        retry_after: Option<Duration>,
        cooldown: Duration,
    },
    /// 402: account-level. `deactivated` = `deactivated_workspace` (the ChatGPT workspace was
    /// deactivated); otherwise a billing / payment problem. The whole account cools for
    /// `cooldown` (zero = not cooled, only failed over).
    PaymentRequired {
        deactivated: bool,
        cooldown: Duration,
    },
    /// Upstream 408 / 5xx. The account is cooled for `cooldown` only after
    /// `TRANSIENT_STREAK` consecutive failures; `None` never cools (feature off, or it is
    /// the last usable account). Any success resets the streak.
    ServerError {
        status: u16,
        cooldown: Option<Duration>,
    },
    /// Upstream capacity / account-level throttling (`server_is_overloaded`, `slow_down`,
    /// `service_unavailable_error`, "at capacity"), in-stream or as HTTP status. Never a quota
    /// or credential problem. After `streak` consecutive ones the model on that account
    /// (the whole account if the request has no model) cools for
    /// `base * 2^level` (capped at `max`, level grows per cooldown, reset by delivered content);
    /// `cool = false` (last usable account, or feature off) only counts. `retry_after` (the
    /// event's or response's `Retry-After`) only lengthens a cooldown the streak already
    /// triggers, never past `max`; it never starts one on its own.
    Overloaded {
        streak: u32,
        base: Duration,
        max: Duration,
        cool: bool,
        retry_after: Option<Duration>,
    },
    /// Cloudflare challenge or block page in front of the upstream (403 with `cf-mitigated`, a
    /// challenge page, or a Cloudflare `1xxx` error such as 1010). It blocks this host's egress,
    /// not the account, so it never cools an account or a model and never moves a binding.
    EgressBlocked,
    /// 4xx caused by the request itself; not the account's fault.
    ClientError {
        status: u16,
    },
}

#[cfg(test)]
mod route_scope_tests {
    use super::*;

    fn account(id: &str) -> Account {
        Account {
            id: id.into(),
            email: None,
            chatgpt_account_id: None,
            plan_type: None,
            priority: 0,
            weight: 1,
            disabled: false,
        }
    }

    #[test]
    fn scope_borrows_when_unrestricted_and_filters_in_order() {
        let pool = vec![account("a1"), account("a2"), account("a3")];
        let mut req = RouteRequest::default();
        let all = req.scope(&pool);
        assert!(matches!(all, std::borrow::Cow::Borrowed(_)));
        assert!(std::ptr::eq(all.as_ref().as_ptr(), pool.as_ptr()));
        assert!(req.allows("anything"));
        req.allowed_accounts = Some(vec!["a3".to_string(), "a1".to_string()].into());
        let ids: Vec<_> = req.scope(&pool).iter().map(|a| a.id.clone()).collect();
        assert_eq!(ids, ["a1", "a3"]);
        assert!(req.allows("a1") && !req.allows("a2"));
        req.allowed_accounts = Some(vec!["ghost".to_string()].into());
        assert!(req.scope(&pool).is_empty());
    }
}
