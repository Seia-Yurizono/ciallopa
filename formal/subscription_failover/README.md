# Subscription failover model

[SubscriptionFailover.tla](SubscriptionFailover.tla) models one client request over a pool of
subscriptions whose 5 h / 7 d windows run out: account quota and cooldowns, HTTP / SSE / WebSocket
switching and holding, and what the client is told. `Fixes` selects the design. All fixes on is the
intended behaviour; all off is the code audited at `main@cfb8d15`. The Rust counterpart replays the
counterexamples against the real app in
[subscription_failover](../../crates/server/tests/it/subscription_failover/mod.rs).

## Run

Java 11+ and [tla2tools.jar](https://github.com/tlaplus/tlaplus/releases/tag/v1.7.4) (checked with
TLC 2.19). Nothing needs installing system-wide.

```sh
export TLA2TOOLS=/path/tla2tools.jar JAVA=/path/java
python3 formal/subscription_failover/check.py                    # design + every ablation, ~25 s
python3 formal/subscription_failover/check.py --trace sse_hold   # counterexamples of one gap
cargo test --locked -p ciallopa --test it subscription_failover::
```

`check.py` fails when the intended design breaks a property, when leaving out one fix breaks other
properties than the table says, or when it breaks none.

## Properties

| | Property | Statement |
| --- | --- | --- |
| I1 | `NoQuotaErrorWhileUsable` | `usage_limit_reached` only when no account is usable |
| I2 | `RecoveryIsPoolMin` | an advertised recovery is at most the pool's first recovery |
| I3 | `NoRefusalWithinHold` | no refusal while an untried account recovers within the remaining hold |
| | `ClientNotParked` | I1 + I2 from the client: it is not waiting while the pool can serve it |
| I4 | `CooldownCoversQuota` | a confirmed used-up window cools the account, for every model, until it resets |
| I5 | `PickAvoidsExhausted` | selection leaves an account known to be used up while another has quota |
| I6 | `MeterIsPoolLevel` | a served response shows a used-up window only when no other account has quota |
| | `EventuallyAnswered`, `EventuallyServed` | every hold/switch/replay chain ends; the request is served in the end |

Both liveness properties also hold for the audited code: its fault is keeping clients away too long,
not losing requests. I6 is a product decision about the pool-level view, separate from the defects.

## Gap, broken properties, tests

| Fix left out | Counterexample | Breaks | Rust module |
| --- | --- | --- | --- |
| `ws_inc` | incremental turn on used-up `a`; `b` usable or recovering, support unproven → `a`'s 5 h | I1 I2 I3 | `bug_ws_incremental` |
| `final_err` | `a` 429 and `b` 5xx / timeout / cooling / earlier reset, in either order → one raw 429 | I1 I2 | `bug_final_error` |
| `sse_hold` | quota error inside a 200 stream before output → delivered raw, no hold | I1 I2 I3 | `bug_sse_prelude` |
| `scope` | `insufficient_quota` and similar as HTTP 429 → only one model cools | I4 | `bug_router_state::http_credit_codes_*` |
| `reset_hdr` | no reset in the body, `x-codex-*-reset-at` ignored → 1 s backoff | I4 | `bug_router_state::*_without_reset_*` |
| `cold_pick` | known catalog wins over quota | I5 | `bug_router_state::new_request_prefers_*` |
| `usage_poll` | `/wham/usage` `limit_reached` below 100% not passed to routing | I5 | `bug_router_state::usage_refresh_*` |
| `pool_meter` | headers, `codex.rate_limits` and usage queries show one account | I6 | `policy_pool_meter` |

`guards` are green on the audited code and must stay green: they bound how far a fix may go.

## Limits of the model

Two accounts and one request by default; one tick is a recovery within `cooldown_wait_secs`, two a
short one beyond it, four "5 h / 7 d". Left out: concurrent requests, session affinity, key quota
shares, allowlists, credentials, overload streaks, the 10 s WebSocket handshake hold cap, and
output that was already committed. The Rust tests cover the wiring, not the real upstream's rules.
