//! A pool of subscriptions whose usage windows (5 h / 7 d) run out: switch to a usable one, and
//! never present one account's exhaustion or reset time as the pool's.
//!
//! Each test replays a counterexample of `formal/subscription_failover/SubscriptionFailover.tla`
//! against the real app, the real `CpaRouter` and a scripted loopback upstream. Property names:
//!
//! | Property | Meaning |
//! | --- | --- |
//! | I1 `NoQuotaErrorWhileUsable` | `usage_limit_reached` only when no account is usable |
//! | I2 `RecoveryIsPoolMin` | an advertised recovery is at most the pool's first recovery |
//! | I3 `NoRefusalWithinHold` | no refusal while an untried account recovers within the hold |
//! | I4 `CooldownCoversQuota` | an exhausted window cools the whole account until it resets |
//! | I5 `PickAvoidsExhausted` | selection leaves a used-up account while another has quota |
//! | I6 `MeterIsPoolLevel` | a used-up meter is shown only when the whole pool is used up |
//!
//! `bug_*` modules cover defects. `policy_pool_meter` covers the pool-level view of headers,
//! events and usage queries, a product decision that can turn green separately. `guards` hold on
//! the audited code already and keep a fix from going too far.
mod bug_final_error;
mod bug_router_state;
mod bug_sse_prelude;
mod bug_ws_incremental;
mod fixture;
mod guards;
mod policy_pool_meter;
