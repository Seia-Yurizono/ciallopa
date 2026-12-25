## v1.4.1

### Improvements

- Report pool-level quota status across downstream `x-codex-*` headers, SSE/WebSocket `codex.rate_limits` events, and `/wham/usage` / `/api/codex/usage` responses when multiple eligible subscriptions exist, preventing clients from entering local cooldowns while another subscription in the pool still has quota. Single-subscription pools and restricted API keys with one eligible subscription continue to receive that subscription's raw meter.

### Bug fixes

- HTTP, SSE, and WebSocket failover no longer returns a single exhausted subscription's `usage_limit_reached` error or later reset time when another eligible subscription is usable, failed transiently, or recovers sooner; full-pool refusals now consistently advertise the pool's earliest recovery time, omit later per-window reset headers, and synthesize a body reset time when a multi-account 429 carries recovery only in headers.
- Pre-output SSE quota failures now wait within `cooldown_wait_secs` for a recovering subscription instead of immediately returning the raw error stream, and incremental WebSocket turns (`previous_response_id`) now close with `1012` for full client replay whenever another eligible subscription is usable or recovers within the hold budget (including under `quota_share_percent` limits) while sharing one hold budget across redials of a single turn.
- Subscription exhaustion now cools the full account across all models for credit-exhaustion HTTP 429 codes (`insufficient_quota`, `usage_not_included`, `credit_balance_exhausted`), falls back to exhausted window reset headers (including nested stream error headers) when an error body omits `resets_at`, prefers subscriptions with remaining quota over unverified catalog hints, and honors explicit `limit_reached` / `allowed=false` flags from response headers and `/wham/usage` refreshes.
