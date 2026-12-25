# Changelog

## Unreleased

## v1.4.1

### Improvements

- Report pool-level quota status across downstream `x-codex-*` headers, SSE/WebSocket `codex.rate_limits` events, and `/wham/usage` / `/api/codex/usage` responses when multiple eligible subscriptions exist, preventing clients from entering local cooldowns while another subscription in the pool still has quota. Single-subscription pools and restricted API keys with one eligible subscription continue to receive that subscription's raw meter.

### Bug fixes

- HTTP, SSE, and WebSocket failover no longer returns a single exhausted subscription's `usage_limit_reached` error or later reset time when another eligible subscription is usable, failed transiently, or recovers sooner; full-pool refusals now consistently advertise the pool's earliest recovery time, omit later per-window reset headers, and synthesize a body reset time when a multi-account 429 carries recovery only in headers.
- Pre-output SSE quota failures now wait within `cooldown_wait_secs` for a recovering subscription instead of immediately returning the raw error stream, and incremental WebSocket turns (`previous_response_id`) now close with `1012` for full client replay whenever another eligible subscription is usable or recovers within the hold budget (including under `quota_share_percent` limits) while sharing one hold budget across redials of a single turn.
- Subscription exhaustion now cools the full account across all models for credit-exhaustion HTTP 429 codes (`insufficient_quota`, `usage_not_included`, `credit_balance_exhausted`), falls back to exhausted window reset headers (including nested stream error headers) when an error body omits `resets_at`, prefers subscriptions with remaining quota over unverified catalog hints, and honors explicit `limit_reached` / `allowed=false` flags from response headers and `/wham/usage` refreshes.

## v1.4.0

### Improvements

- Refine web management UI (`/ui`) typography and spacing across light and dark themes: standardize font sizes, weights, and line heights, match monospace x-height with slashed zeros for identifiers and paths while using tabular numerals for status codes, align KPI/directory-head baselines and request/quota columns, balance heading wrapping, and keep light-theme text at full stroke weight on macOS.
- Group dependent settings visually under their controlling switches without redundant inner dividers, display localized option labels and units for read-only settings and change reviews, prevent model names on `/ui/system` from breaking mid-identifier, and keep the overview trend header layout stable when switching metrics.
- Reflow `/ui/users` rows on mobile viewports into a stacked two-line layout, move the API key subscription allowlist beneath key names on narrow tablet viewports so columns remain readable, and enlarge touch targets for compact links, switches, and mobile key counters.

### Bug fixes

- Info popovers (`ⓘ`) opened inside subscription, request, or API key drawers no longer inherit the outer drawer's header and body layout styles.
- Long unbroken labels (such as long subscription email addresses) in key-value rows and info popovers now wrap cleanly instead of colliding with adjacent values.
- Directory headers without a search input no longer insert a stray line break on mid-width viewports, upload result notices in `/ui/accounts` stack skipped-file details vertically, and empty trend charts now render only the zero baseline instead of fractional ticks.

## v1.3.0

### Breaking changes

- Separate management users from runtime API keys: API keys now authenticate `/v1/*` and `/backend-api/*` forwarding routes exclusively and can no longer sign into `/ui` or call `/admin/v1/*` and `/usage/v1/*`. Management and usage routes now require a web UI session cookie and are mounted only when `ui.enabled = true`.
- Remove `[ui] allow_config_write`, `[ui] allow_reset_consume`, and API-key `admin = true` enforcement. Existing configuration files containing those fields continue to start with deprecation advisories, and write/reset-credit permissions are now governed directly by the signed-in user role (`root` / `admin`).
- Reject unknown fields and empty `allowed_accounts = []` entries in labeled `[[api_keys]]` tables so configuration typos fail closed instead of silently granting unrestricted access.

### Notable changes

- First-run management setup now creates a single `root` user directly in `/ui` (stored in a dedicated SQLite user database at `ui.users_path`, defaulting to `~/.ciallopa/users.db`). Use `ciallopa root-password [--username NAME]` (run as the service user, e.g. `sudo -u ciallopa HOME=/var/lib/ciallopa ...`) to initialize headless instances or recover a forgotten root password.
- **Downgrade warning**: `v1.2.4` and earlier silently ignore unknown fields in `[[api_keys]]`. Downgrading a config that uses `allowed_accounts` back to `v1.2.4` will silently treat restricted API keys as unrestricted; remove or isolate restricted keys before rolling back.

### New features

- Add a three-tier management user system (`root`, `admin`, `viewer`) with username/password authentication, browser and password-manager friendly forms (password policy: 12–256 characters across at least 3 of 4 character classes), one-time generated passwords for user creation and resets, immediate cross-session revocation on password change/reset/deletion/demotion, and full `root` invisibility to lower roles.
- Add per-API-key subscription allowlists (`allowed_accounts`) across HTTP forwarding, exempt routes (`/v1/models`, `wham/usage`), model catalog caching, quota share accounting, session affinity rebinding, and live WebSocket turns. Restricted keys never fall back outside their allowed subscriptions and surface missing or disabled selections in `/ui/keys`.
- Add `ciallopa root-password` CLI recovery/bootstrap and `ciallopa doctor` read-only user database health and unclaimed-root checks.

### Improvements

- Split the web console navigation into dedicated `/ui/keys` (`API Key`) and `/ui/users` (`用户`) views, restore `API Key` terminology across overview, requests, and subscriptions, and compute pool oversold warnings per subscription rather than globally across disjoint allowlists.

## v1.2.4

### Improvements

- Rebuild the web management UI (`/ui`) on a unified design system across desktop, tablet, and mobile viewports in light and dark themes, introducing semantic verdict headers, latency and token breakdown bars, grouped detail sections, aligned mobile metric grids, and fixed-chevron navigation rows.
- Add an `更新凭据` action in subscription rows and drawers to replace credentials for a specific subscription while rejecting mismatched accounts, persist subscription and user drawers in URL state for browser back navigation, and prompt before discarding unsaved form drafts.
- Center the desktop manual external-credit dialog, refine tablet column sizing, and avoid duplicating partial-model cooldown badges when an entire subscription is cooling down.

### Bug fixes

- Overview quota summary now excludes manually disabled subscriptions while surfacing accounts that require re-login or are cooling down first, instead of hiding re-login-required accounts behind the `disabled` flag.

## v1.2.3

### Bug fixes

- Live cycle capacity estimation now switches to a lower-bound-only (`lower_only`) floor at combined local plus external credits when manual external credits have no usable fit and native capacity falls below the combined total, preventing contradictory capacity displays below recorded usage.
- Re-saving the same manual external-credit totals now backfills a newly available observation fit once the cycle reaches a valid span, while preserving existing share adjustments and timestamps.
- Interrupted or cancelled HTTP, SSE, Images, and WebSocket attempts now immediately release any unconsumed pre-completion quota reservation into unattributed usage, preventing subsequent external-credit recordings from under-counting settled local keys.
- Startup cycle-share restoration now preserves the last observed usage percentage and avoids re-running reset detection against older pre-checkpoint database snapshots, preventing false cycle resets across cumulative small downward adjustments or retried overload headers.

## v1.2.2

### New features

- Add manual external-credit recording (`PUT /admin/v1/accounts/{id}/external-credits` and a `补录外部点数` editor in the subscription drawer) for the active long cycle, allowing administrators to set or clear cumulative external credits attributed to unattributed usage (`other`) or specific client keys (`by_key`) without altering raw local request logs or API cost totals.

### Improvements

- Show exact copyable local credit figures alongside compact labels in the subscription drawer's 30-day cycle history and per-user usage list, and display local, external, and combined totals with the last recording timestamp to make cross-instance entry accurate and prevent double counting.
- Incorporate recorded external credits into live cycle capacity and remaining-credit estimates on `GET /usage/v1/quota`, `GET /usage/v1/quota/history`, and `GET /admin/v1/keys/status` using the aligned observation span captured at save time, keeping estimates stable as new usage accrues and reverting cleanly when cleared or when the cycle resets.

### Bug fixes

- Confirm cycle-share checkpoint persistence when saving manual external credits and return `503` if SQLite persistence fails, so retries can persist cleanly without silently dropping updates.

## v1.2.1

### Improvements

- Expose `unattributed_pct` on `GET /admin/v1/accounts` (`cycle_share`) and display a separate `其他 / 外部` row in the subscription drawer's per-user usage section when external or unattributed consumption occurs within a cycle.

### Bug fixes

- API key quota shares now bind pre-completion quota observations to their specific forwarding attempt and isolate external consumption into unattributed usage, so independent quota refreshes, WebSocket handshakes and prewarms, failed or retried attempts, and post-reset non-zero observations no longer charge the next unrelated key.
- API key quota shares now cap per-step local attribution using a conservative current-cycle reference rate with rounding carry once a steady fully priced segment is established, preventing concurrent external usage from inflating local keys' settled shares while preserving zero under-counting on pure local traffic.
- Quota capacity estimation now detects sustained low-credit and zero-credit external bursts across consecutive 1%–4% steps (while skipping unpriced cycles), surfacing `coverage_gap` and preventing external consumption from halving estimated cycle capacity and remaining credits.

## v1.2.0

### Improvements

- Add a dedicated 系统 (`/ui/system`) page collecting live process metrics, configuration status and reload controls, egress and client identity, usage recorder and refusal counters, and the local price table with subscription directory details; rewrite legacy `/ui/settings#runtime` and `/ui/settings#prices` links to `/ui/system` while keeping unsaved settings draft guards, and move the global egress chip and overview live-load section into 系统.
- Redesign the management UI for clearer visual hierarchy and less clutter across light and dark themes: increase page/card surface contrast to remove redundant card, KPI, and key-value borders, unify spacing and typography, align `ⓘ` buttons and grouped-table footers, filter subscriptions from the clickable status legend instead of stacked banners, load 30-day cycle history on demand inside the subscription drawer, and move the compact 72 px request distribution chart above problem tabs.
- Focus the Requests table on six fixed columns (`时间`, `状态`, `模型`, `用户`, `订阅`, `耗时`) so subscription and model names stay readable across 768–1920 px viewports, and flatten request details into four borderless sections with next-step links first and empty fields hidden.
- Reload the latest configuration while preserving unsaved drafts on `412`/`428` settings save conflicts, and synchronize shared navigation/system configuration state immediately across Settings, System, and Users writes.

## v1.1.4

### Notable changes

- Upgrade the usage database automatically to schema v27 to store hourly problem-split rollups and support bounded ingress-hour startup replay while preserving existing request logs, cycle estimates, and reset credits. Rolling back to `< v1.1.4` requires restoring a pre-upgrade `usage.db` backup.

### Improvements

- Align Codex 0.179 protocol handling and diagnostics: scope turn state on full creates and redials, distinguish soft in-stream errors from terminal events, preserve terminal authentication errors, track per-attempt upstream request IDs, report WebSocket close details without inventing HTTP status codes, isolate non-`codex` named quota meters from subscription cycle baselines, retry partial model catalogs sooner, strip per-model validators, and update default fallback client fingerprints to `0.179.0`.
- Expose `/wham/usage` refresh health (`usage_error`, `usage_error_ms`, `usage_consecutive_failures`) on `GET /usage/v1/reset-credits` independently from reset-credit card listings while preserving the last successful quota observation on transient fetch failures.
- Normalize Codex's `persistent` reasoning mode wire value (`disabled`) to `persistent` on both request and response usage records without modifying forwarded upstream payloads, and fall back to `response_effort` in the Requests table when a client omits `reasoning.effort`.

### Performance improvements

- Speed up usage summaries, comparison windows, request totals, and account totals over multi-hour scopes by counting complete hours and problem splits from hourly rollups, caching comparison periods, and repricing only affected hourly buckets.
- Reduce per-event JSON parsing overhead on SSE and WebSocket forwarding streams by sharing a lightweight borrowed event view across accounting and live attribution.

### Bug fixes

- WebSocket forwarding now preserves close code `1009` during downstream lookahead while writing or replaying buffered frames.

## v1.1.3

### Improvements

- Extend `GET /admin/v1/keys/status` with a top-level `pool` summary (routable and live-cycle counts, long-window remaining range, earliest reset time, and total assigned share with `oversold` status), per-key `share_anchors` (`unlock`, `keep10`, `keep5`, `fill`), per-account `headroom_pct`, and read-only preview queries (`?label=<L>&share=<1-100|none>`).
- Add subscription pool remaining headroom, earliest reset time, and total assigned share (with an oversold indicator above 100%) to the Users page header.
- Add server-computed quick-share buttons, live read-only headroom preview, and clearer hints distinguishing `100%` (stops at full window without spending purchased credits) from empty (unlimited) and noting that saved shares persist across cycle resets in the quota edit popup.

## v1.1.2

### Improvements

- Group Settings search and filter results (`@modified`, `@unsaved`) by section with titled cards matching the sidebar directory order, and align the active Settings section highlight with the main sidebar.
- Add a subtle 1 px CSS hover lift to expanded desktop sidebar navigation icons while respecting `prefers-reduced-motion` and keeping the collapsed icon rail and mobile tab bar still.

## v1.1.1

### New features

- Add in-memory HttpOnly cookie sessions (`ciallopa_session`) for the management UI, shared across browser tabs with configurable `[ui].session_idle_ttl` (default `12h`) and `[ui].session_max_ttl` (default `168h`), login failure rate limiting, and same-origin write checks. Explicit `X-Api-Key` and `Authorization: Bearer` headers continue to take precedence, and API forwarding still requires a client key header.

### Improvements

- Replace the management UI monochrome SVG mark and favicon with a pixel-art Murasame multi-size `favicon.ico` (16/32/48px) and crisp 64px `/ui/logo.png` asset (`image-rendering: pixelated`).

## v1.1.0

### Breaking changes

- Remove the legacy Responses-backed image generation wrapper and `images.main_model` configuration option; `/v1/images/{generations,edits}` and `/backend-api/codex/images/{generations,edits}` now accept only native Codex JSON `POST` image requests. Existing configurations containing `images.main_model` are still accepted silently on reload.

### Notable changes

- Upgrade the usage database automatically to schema v26 to store integer image modality token breakdowns while preserving existing request logs, hourly rollups, cycle estimates, and reset credits.
- Setting `images.enabled = false` (including hot reload from the Settings page) now disables all native image endpoints and `/backend-api/codex/images/*` or `/api/codex/images/*` passthrough paths immediately with HTTP `404`.

### New features

- Add native Codex JSON `POST` forwarding for `/v1/images/generations`, `/v1/images/edits`, `/backend-api/codex/images/generations`, and `/backend-api/codex/images/edits` with zero-allocation response observation, image-specific `429` cooldown isolation (`image_gen` / `imagegen_premium`), read-only session affinity, and built-in `gpt-image-2` modality billing and pricing.
- Add image token breakdowns in the Requests detail drawer (`image_usage` on usage record rows), read-only built-in image pricing in Settings (`builtin_image` on `GET /admin/v1/prices`), and dedicated image cooldown status and manual cooldown clearing in Subscriptions (`image_cooling_until_ms` on `GET /admin/v1/accounts`).

### Improvements

- Exclude prewarm requests by default in the Requests view and invert the filter toggle to `含预热` (`include_prewarm=1`), keeping Overview drill-down links aligned.
- Exclude built-in image-priced models from the unpriced model list, distinguish partially unpriced groups (`N 条未定价`) from unpriced models in Overview, hide non-applicable output speed on image requests, and add Chinese labels for upstream image client error codes.

## v1.0.6

### Improvements

- Scope filter candidates in the admin console's `筛选` popover (Overview and Requests) and Requests search suggestions to the active time window, showing only subscriptions, models, keys, and instances with traffic in that window rather than all retained history or idle configured entries.
- Keep already-selected filter values visible and checked with a `当前范围无记录` indicator after narrowing the time window so they can be unchecked directly from the popover.
- Support optional `from` and `to` millisecond bounds on `GET /usage/v1/scope-values?all=1` to return only labels seen within the requested time window.

## v1.0.5

### Improvements

- Unify the Users page and per-subscription breakdown cards onto one personal-quota scale (`配额` / `配额已用`), keeping subscription remaining percentages (`订阅剩`) aligned with the Overview and Subscriptions pages and moving per-subscription usage and baseline-adjusted caps into secondary captions.
- Display weighted estimated credit totals in the user quota drawer when available, explain baseline-adjusted caps in tooltips, and remove the static preview bar from the quota edit dialog.
- Add per-account `ratio`, `reachable`, `remaining_pct`, and `baseline_used_pct` fields to `GET /admin/v1/keys/status` without changing existing fields.

### Bug fixes

- Per-subscription status tags in the user drawer now distinguish a full long window (`订阅已满`) from a full short window or cooldown (`暂不可用`), instead of contradicting the remaining long-window percentage.

## v1.0.4

### Bug fixes

- WebSocket usage logs, hourly rollups, and quota estimates now record incremental turns such as `response.append` (and other billable terminal turns) consistently with per-key cycle-share attribution, while keeping silent control frames out of request logs.

## v1.0.3

### Improvements

- Use consistent Chinese terminology across the admin console and simplify the copy in Settings and the model catalog.
- Align numeric columns and use a consistent remaining-quota scale and color scheme.
- Review and apply filter changes together in both the `筛选` and `请求条件` popovers.
- Enable or disable subscriptions immediately and show re-login alerts above cooldown notices.
- Show newly created API keys once in a dialog that requires explicit acknowledgment before closing.
- Explore charts with the keyboard and see dates at midnight on hourly timelines that span multiple days.
- Improve light and dark theme contrast and make console layouts adapt more smoothly to narrow screens.

### Bug fixes

- Request rows show dates when the list includes requests from other days.
- Request latency bars stay proportional to total duration when TTFT is missing.
- Destructive confirmation dialogs without a required text entry focus Cancel by default.
- Requests and Users table headers stay visible when scrolling long lists on desktop.
- Subscription 30-day sparklines display their full height.
- Request problem tabs fit a 390 px screen without horizontal overflow.

## v1.0.2

### New features

- Add systemd socket activation to `ciallopa serve`. When systemd sets `LISTEN_PID` and `LISTEN_FDS`, the server adopts a pre-bound TCP listener on file descriptor 3 so systemd can keep the port open for zero-downtime restarts.
