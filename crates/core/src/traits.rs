use crate::{
    Account, AccountId, AccountPatch, AuthError, Credentials, ImportOutcome, Outcome, RouteError,
    RouteRequest, Selection, SkippedAuthFile,
};
use crate::{
    CycleShareBaseline, CycleShareHydration, CycleShareSnapshot, ExternalCredits,
    ExternalCreditsError, ExternalCreditsUpdate, ExternalFit, ModelCooldown, PoolRecovery,
    QuotaSnapshot,
};
use async_trait::async_trait;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::SystemTime;

#[async_trait]
pub trait AccountStore: Send + Sync + 'static {
    /// Cheap, sorted snapshot of all known accounts (including disabled; router filters).
    fn accounts(&self) -> Arc<[Account]>;
    /// Changes whenever a new account snapshot is published.
    fn generation(&self) -> u64;
    fn len(&self) -> usize {
        self.accounts().len()
    }
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Owned copy for admin callers.
    async fn list(&self) -> Vec<Account> {
        self.accounts().to_vec()
    }
    /// Valid credentials; refreshes (with per-account lock) if expiring within 5 min.
    async fn credentials(&self, id: &AccountId) -> Result<Credentials, AuthError>;
    /// Called by forwarding after an upstream 401: refresh now, ignoring expiry.
    async fn force_refresh(&self, id: &AccountId) -> Result<Credentials, AuthError>;
    /// Admin-requested refresh (same as `force_refresh`, reported upstream as manual).
    async fn manual_refresh(&self, id: &AccountId) -> Result<Credentials, AuthError>;
    /// Re-scan auth_dir (new logins / imports).
    async fn reload(&self) -> Result<(), AuthError>;
    /// Accounts whose refresh token was rejected (`refresh_token_reused`, `invalid_grant`, ...):
    /// excluded from routing until re-login. Default: none.
    async fn relogin_required(&self) -> Vec<AccountId> {
        vec![]
    }
    /// Change `disabled` / `weight` / `priority` (same locks as token refresh).
    async fn update_account(
        &self,
        _id: &AccountId,
        _p: &AccountPatch,
    ) -> Result<Account, AuthError> {
        Err(AuthError::Unimplemented)
    }
    /// Delete the account's auth file (same locks as token refresh).
    async fn remove_account(&self, _id: &AccountId) -> Result<(), AuthError> {
        Err(AuthError::Unimplemented)
    }
    /// Import a Codex CLI `auth.json` (or CPA codex auth file) document; returns the account id.
    async fn import_account(&self, _doc: &serde_json::Value) -> Result<AccountId, AuthError> {
        Err(AuthError::Unimplemented)
    }
    /// Import a document only when its account is not present yet (same ChatGPT account id,
    /// or the same email when either side has no account id). Does not re-scan; the caller
    /// reloads once after a batch.
    async fn import_new_account(
        &self,
        _doc: &serde_json::Value,
    ) -> Result<ImportOutcome, AuthError> {
        Err(AuthError::Unimplemented)
    }
    /// Files of the auth directory that the last scan did not load, with the reason.
    async fn skipped(&self) -> Vec<SkippedAuthFile> {
        vec![]
    }
}

pub trait Router: Send + Sync + 'static {
    /// Pick an account among `accounts` honoring cooldown, priority, strategy,
    /// weights, session affinity and quota-threshold avoidance (new sessions only).
    fn select(&self, req: &RouteRequest, accounts: &[Account]) -> Result<Selection, RouteError>;
    /// Feed back the result of an attempt (cooldown, quota, rebind-on).
    fn report(&self, req: &RouteRequest, account: &AccountId, outcome: &Outcome);
    /// Observe quota without implying success or changing session bindings.
    fn observe_quota(&self, id: &AccountId, quota: &QuotaSnapshot, at: SystemTime) {
        self.observe_quota_for_attempt(id, quota, at, None);
    }
    /// Only a billable attempt can claim a quota increase before its completion.
    fn observe_quota_for_attempt(
        &self,
        _id: &AccountId,
        _quota: &QuotaSnapshot,
        _at: SystemTime,
        _attempt_id: Option<i64>,
    ) {
    }
    /// The upstream said whether the account's usage limit is reached (`limit_reached`,
    /// `allowed`), possibly before a window reads 100%. Selection avoids such an account like
    /// one with a full window; it never cools it, since purchased credits may still serve.
    fn observe_limit(&self, _id: &AccountId, _reached: bool, _at: SystemTime) {}
    /// Retire the failed stream's reservation before replaying the same usage row.
    fn abandon_quota_attempt(&self, _id: &AccountId, _attempt_id: i64) {}
    /// Successful reset only. Discard old quota and UsageLimit, retaining other cooldowns.
    /// Returns whether a live UsageLimit cooldown was cleared.
    fn reset_account_quota(&self, id: &AccountId, _at: SystemTime) -> bool {
        self.clear_quota_cooldown(id)
    }
    /// All keys contribute to interval attribution. Pass the actual attempt or turn send time.
    fn record_key_usage(&self, id: &AccountId, key_label: &str, weight: f64, sent_at: SystemTime) {
        self.record_key_usage_with_id(id, key_label, weight, sent_at, None);
    }
    /// Identify persisted completions that share a checkpoint millisecond.
    fn record_key_usage_with_id(
        &self,
        id: &AccountId,
        key_label: &str,
        weight: f64,
        sent_at: SystemTime,
        request_id: Option<i64>,
    ) {
        self.record_key_usage_priced(id, key_label, weight, sent_at, request_id, true);
    }
    /// A fallback weight can apportion usage but cannot bound its local cost.
    fn record_key_usage_priced(
        &self,
        _id: &AccountId,
        _key_label: &str,
        _weight: f64,
        _sent_at: SystemTime,
        _request_id: Option<i64>,
        _priced: bool,
    ) {
    }
    /// Restore once per account before accepting requests.
    fn hydrate_cycle_share(&self, _id: &AccountId, _data: CycleShareHydration) {}
    /// None until there is a live long window, including while a reset awaits refresh.
    fn cycle_share_snapshot(&self, _id: &AccountId) -> Option<CycleShareSnapshot> {
        None
    }
    /// Quota reads only need the overlay, without building the per-key report.
    fn external_credits(&self, id: &AccountId, resets_at_ms: i64) -> Option<ExternalCredits> {
        self.cycle_share_snapshot(id)
            .filter(|c| crate::same_reset_ms(c.resets_at_ms, resets_at_ms))?
            .external
    }
    /// Replace or clear the overlay only if the requested cycle is still live.
    fn set_external_credits(
        &self,
        _id: &AccountId,
        _update: ExternalCreditsUpdate,
        _fit: Option<ExternalFit>,
        _as_of_ms: i64,
    ) -> Result<CycleShareSnapshot, ExternalCreditsError> {
        Err(ExternalCreditsError::NoLiveCycle)
    }
    /// Revision of the persisted cycle-share state. Zero means no change tracking.
    fn cycle_share_generation(&self) -> u64 {
        0
    }
    /// Includes resets awaiting refresh. Persist this map in usage.db kv.
    fn cycle_share_baselines(&self) -> BTreeMap<AccountId, CycleShareBaseline> {
        BTreeMap::new()
    }
    /// Any live window is full, including the short window.
    fn has_full_window(&self, _id: &AccountId) -> bool {
        false
    }
    /// Check a pinned connection without rotating the pool or changing affinity.
    fn key_share_exhausted(&self, _req: &RouteRequest, _id: &AccountId) -> bool {
        false
    }
    /// Hot-reload of `[routing]`; runtime state (cooldowns, bindings) is kept.
    fn update_config(&self, _cfg: &crate::config::RoutingConfig) {}
    /// Forget everything about a removed account (bindings, cooldowns, quota).
    fn forget_account(&self, _id: &AccountId) {}
    /// End of the active account-wide cooldown, if any.
    fn cooling_until(&self, id: &AccountId) -> Option<std::time::SystemTime>;
    /// When the account is usable again for `model` (account- or model-level cooldown;
    /// None = usable now). Lets a connection pinned to an account re-check each request's model.
    fn model_cooling_until(&self, id: &AccountId, model: &str) -> Option<std::time::SystemTime>;
    /// Active per-model cooldowns, ordered by model name.
    fn model_cooldowns(&self, _id: &AccountId) -> Vec<ModelCooldown> {
        vec![]
    }
    /// End of the active image-endpoint cooldown, kept apart from the account-wide and
    /// per-model ones (text requests still use the account).
    fn image_cooling_until(&self, _id: &AccountId) -> Option<std::time::SystemTime> {
        None
    }
    /// Another of `accounts` than `current` could serve `req` now (enabled, not in
    /// `req.exclude`, not cooling for `req.model`): failing over to it can succeed.
    /// Implementations with more eligibility rules (weights) must apply them here too.
    fn usable_other(&self, req: &RouteRequest, current: &AccountId, accounts: &[Account]) -> bool {
        accounts.iter().any(|a| {
            a.id != *current
                && !a.disabled
                && req.allows(&a.id)
                && !req.exclude.contains(&a.id)
                && !self.key_share_exhausted(req, &a.id)
                && self.model_cooling_until(&a.id, &req.model).is_none()
        })
    }
    /// When the accounts eligible for `req` (not in `req.exclude`, not known to lack the model)
    /// recover. Accounts that need an operator (auth, payment, workspace) count only when there
    /// is no other. Read-only, unlike [`select`](Self::select). None = no such account.
    fn pool_recovery(&self, _req: &RouteRequest, _accounts: &[Account]) -> Option<PoolRecovery> {
        None
    }
    /// Windows of the least used other account that could serve `req` now and has quota left,
    /// whether or not this request already tried it (empty when never observed).
    /// None = no other account has quota.
    fn other_with_quota(
        &self,
        _req: &RouteRequest,
        _current: &AccountId,
        _accounts: &[Account],
    ) -> Option<QuotaSnapshot> {
        None
    }
    /// Positive catalog or output evidence, unless contradicted by a live rejection.
    fn is_known_supporter(&self, _id: &AccountId, _model: &str) -> bool {
        false
    }
    /// A different eligible account has positive evidence, even if temporarily cooling.
    fn has_eligible_supporter(
        &self,
        _req: &RouteRequest,
        _current: &AccountId,
        _accounts: &[Account],
    ) -> bool {
        false
    }
    /// A different eligible account with positive evidence can serve the request now.
    fn has_usable_supporter(
        &self,
        _req: &RouteRequest,
        _current: &AccountId,
        _accounts: &[Account],
    ) -> bool {
        false
    }
    /// The `current` account's window is full (it serves from purchased credits, if any) while
    /// another account [usable](Self::usable_other) for `req` is not full: a connection pinned
    /// to it should move at the next safe point.
    fn prefer_other(
        &self,
        _req: &RouteRequest,
        _current: &AccountId,
        _accounts: &[Account],
    ) -> bool {
        false
    }
    /// Observe the upstream-reported plan (`free`, `plus`, `pro`, …) for an account
    /// (e.g. from `/wham/usage` refreshes or response headers), so plan upgrades can clear
    /// earlier `ModelUnsupported` cooldowns.
    fn observe_plan(&self, _id: &AccountId, _plan: &str) {}
    /// Last upstream-reported plan for this account.
    fn observed_plan(&self, _id: &AccountId) -> Option<String> {
        None
    }
    /// Generation used to invalidate cached model catalogs after plan changes or resets.
    fn plan_generation(&self) -> u64 {
        0
    }
    /// Record a model catalog as a soft hint for cold selection.
    fn observe_models(&self, _id: &AccountId, _models: std::collections::HashSet<String>) {}
    /// Why the account is cooling down (`usage_limit`, `rate_limited`, `auth`, `transient`,
    /// `overloaded`, `challenge`, `model_unsupported`, `not_found`, `payment_required`,
    /// `workspace_deactivated`); None = not cooling.
    fn cooling_reason(&self, _id: &AccountId) -> Option<&'static str> {
        None
    }
    /// Whether an account-wide auth, payment, or workspace cooldown is active.
    fn is_hard_cooling(&self, id: &AccountId) -> bool {
        matches!(
            self.cooling_reason(id),
            Some("auth" | "payment_required" | "workspace_deactivated")
        )
    }
    /// One upstream attempt was made on this account (24 h overload ratio denominator).
    fn note_attempt(&self, id: &AccountId);
    /// Real output reached the client from this account: resets its overload streak/backoff.
    fn content_ok(&self, id: &AccountId, model: &str);
    /// Upstream attempts and overloaded ones on this account over the last 24 h (in memory).
    fn overload_stats(&self, _id: &AccountId) -> (u64, u64) {
        (0, 0)
    }
    /// Manual "clear cooldown": drop every cooldown and failure streak of the account.
    /// Returns whether anything was cleared.
    fn clear_cooldown(&self, _id: &AccountId) -> bool {
        false
    }
    /// Clear the account's usage-limit cooldowns and their backoff when upstream usage recovers.
    /// Per-model rate-limit and capacity cooldowns and all other cooldowns are kept.
    /// Returns whether a live cooldown was cleared.
    fn clear_quota_cooldown(&self, _id: &AccountId) -> bool {
        false
    }
}
