# Live settings

`config.toml` is the only source of truth. ciallopa never keeps settings anywhere else: the
management page and the admin API edit the same file, and every change — however it is made —
goes through one apply pipeline.

## Apply pipeline

Triggers:

| Trigger | Notes |
|---|---|
| File change | The config file, the price table (`[usage] prices`) and `auth_dir` are watched. Events are debounced (500 ms); a change whose content equals what is already applied (own write-back, `touch`) is skipped. |
| `SIGHUP` | `kill -HUP <pid>` / `systemctl reload ciallopa` with the packaged unit — reload config and re-scan accounts. |
| `POST /admin/v1/config/reload` | Same as SIGHUP; also the "重新加载配置" button on the 系统 page (`/ui/system`). |
| `PUT /admin/v1/config`, key add / delete | Write-back (below), then the same reload. |

`systemctl reload` returns after delivering the signal. Configuration validation and apply
run asynchronously; check `last_reload` on the 系统 page or admin API, or the service log,
for the result. A successful command does not mean an invalid configuration was accepted.

Steps: read → parse + validate (types, ranges, durations, key rules, log filter) → semantic
checks (an HTTP client can be built with `proxy_url`; the price table parses) → diff against the
running config → build new components → publish component updates and the configuration
snapshot. Validation/build failure leaves the running process
untouched; the error is returned, logged and shown on the 系统 page (`last_reload`,
`file_error`; the settings page repeats `file_error`).

Each `SharedConfig::load()` returns a complete configuration snapshot (`ArcSwap`). This is
not one transaction spanning every component or every stage of a request: routing, client
pools and error policy are consulted at the boundaries below. HTTP header/preparation/idle
timeouts are captured together before upstream work and kept through retries and response
streaming, including Images; a reload cannot shorten an already-running stream's idle limit.

## What applies when

The settings schema declares when each field takes effect.

| `effect` | Meaning | Keys |
|---|---|---|
| `hot` | Read the next time the value is used (next request, decision, poll or stop signal). Running requests and open WebSockets are not interrupted. | every hot key not listed below |
| `new_connection` | Like `hot`, but an already-open client WebSocket keeps the value it connected with and is not closed; new requests and new WebSockets use the new one. | `ws_compression`, `ws_max_connections`, `ws_max_message_mb`, `upstream_opts.stream_idle_timeout_secs`, `upstream_opts.preparation_timeout_secs`, `upstream_opts.connect_timeout_secs` |
| `ws_after_turn` | The effective egress changes (see `proxy_url`, `proxy_enabled`, `ipv6` below): an idle WebSocket closes at once, one running a turn closes after that turn's terminal event, both with 1000. There is no deadline: a turn that never ends keeps its old connection. Codex 0.171.0 (local mock upstream, matrix C12) reconnects on its next request with no visible error and no HTTP fallback. | `proxy_url`, `proxy_enabled`, `ipv6` |
| `restart` | Written to the file, reported as `pending_restart`. | see **Restart** below |

`effect` is `hot` / `restart` plus the two finer values, all applied by the reload except `restart`;
a client that only needs "restart or not" compares with `restart`. The validate and reload `diff`
entries carry the same `effect`, except that `proxy_url` / `proxy_enabled` stay `hot` when the
effective proxy does not change (an address edited while the proxy is off moves no connection).

**Hot** (applied by the reload at these boundaries):

| Keys | Effect |
|---|---|
| `api_keys` | New keys work and removed keys get 401 from the next request. Open WebSockets pick up quota-share changes on the next turn. If the key's label was removed, that turn gets a 401 `invalid_api_key` error frame. |
| `max_inflight_requests` | Default 64. HTTP holds one slot from before reading the body through response EOF/drop. A WS turn holds one slot from the client request to its terminal event, cancel or close; an idle WS holds none (connections are bounded by `ws_max_connections`), and the handshake itself is outside this limit. A WS turn at capacity is not forwarded: the client gets an error frame with status 503 `gateway_busy` and `retry-after: 3`, the connection stays open, and the `inflight` rejection counter increases. At capacity, new forwarding requests receive 503 `gateway_busy` with `Retry-After: 3`, without a queue or reading their bodies. Lowering the limit never interrupts existing work. `0` disables rejection but continues counting; re-enabling the limit includes that existing work. Health, admin and usage routes, and GET `/v1/models`, `/backend-api/codex/models`, `/backend-api/wham/usage`, `/api/codex/usage`, are outside the limit. See `GET /admin/v1/runtime` for cumulative rejection counts since startup. |
| `max_buffered_body_mb` | Default 256 MiB; `0` = unlimited, otherwise at least `max_body_mb` (max 65536). Total request bytes buffered at once across all forwarding routes: HTTP request bodies and client WebSocket messages. A body reserves its declared `Content-Length` before any byte is read (chunked bodies reserve as they arrive) and keeps it until every copy is freed (retries, in-stream replay, the zstd-compressed copy). Without room a request waits at most 1 s, then gets the same 503 `gateway_busy` with `Retry-After: 3`; the rest of its body is read and discarded first (at most 10 s) so the client sees the response, not a reset; the part already read and its reservation are released before that. The next body reads the new value. A client WebSocket message reserves its size (at most the whole budget) when it arrives and, as for HTTP, keeps it only while its replay copy exists: it is released when output is committed to the client (the first output frame, or held preamble frames past 1 MiB), when the turn ends or when the next client message arrives, while the turn keeps its `max_inflight_requests` slot until it ends. Without room it waits at most 1 s, then the client gets an error frame with status 503 `gateway_busy` and `retry-after: 3`, and the connection stays open. Process memory is about 1.4–2× this budget for HTTP (the parsed JSON and the compressed copy exist at the same time). WebSocket receive and inflate buffers exist before a message can be counted. With a finite connection cap, `ws_max_connections` × `ws_max_message_mb` describes the logical size of one maximum-size message per connection. Process RSS can exceed that product. Responses are not counted. `buffered_bytes` on `GET /admin/v1/runtime` reports the current reservation. |
| `ws_max_connections` | Default 24; `0` = unlimited. Client WebSockets open at once, idle ones included. Over the cap the handshake gets 503 `gateway_busy` with `Retry-After: 3` / `retry-after-ms: 3000` and Codex falls back to HTTP for that turn. Lowering it never closes open connections; the next handshake reads the new value. |
| `ws_max_message_mb` | Default 16 MiB (1–4096). Largest client WebSocket message (and frame) after permessage-deflate inflation; a larger one closes the connection with 1009 *message too big*. Applies to new connections. The 101 advertises `x-codex-websocket-max-message-bytes` = min(upstream value, this limit), which Codex 0.170+ uses to send larger turns over HTTP. The default of 16 limits per-connection buffering; it is not the upstream's limit. The advertised value never exceeds the upstream's own, so raising this only helps when the upstream advertises more than 16 MiB and the host has memory for it (see ARCHITECTURE.md, WS 消息大小上限; the upstream value is logged at DEBUG). With the defaults (24 × 16 MiB), the worst-case test peaked at 1026 MiB RSS on a 2 GB host. |
| `shutdown_drain_secs` | Default 5 (0–60). Read when SIGTERM/SIGINT arrives, so a saved value applies to the next stop. See the shutdown paragraph below. |
| `max_body_mb` | The next request reads the new limit, on forwarding and management routes. A request already reading its body keeps the limit it started with. |
| `proxy_url`, `proxy_enabled`, `ipv6` | Per-account clients (and token-refresh clients) are dropped and rebuilt on next use. An already-issued HTTP attempt keeps its client and uses that client's egress when classifying connection errors; the next attempt, including a retry of the same request, can use the new egress. When the effective egress changes (`proxy_enabled` and a non-empty `proxy_url`), an idle client WebSocket is closed normally (1000) at once and one running a turn finishes it on the old connection first, then is closed the same way, on both legs; Codex reconnects on its next request through the new egress. Not counted as an error, no cooldown. A change of `ipv6` counts as an egress change. |
| `upstream_opts.connect_timeout_secs` | Model-upstream HTTP clients are rebuilt on next use; the next WS handshake reads the new value. Already-issued attempts retain their clients. OAuth token refresh keeps its separate fixed 10-second connect limit and 30-second whole-request limit. |
| `ws_compression` | Next WebSocket handshake. Open connections keep what they negotiated. |
| `upstream_opts.cloudflare_cookies` | Off: every account's jar is dropped. On: empty jars. Connections are kept. |
| `upstream_opts.stream_idle_timeout_secs`, `response_header_timeout_secs`, `preparation_timeout_secs` | Captured together at the next HTTP request's upstream dispatch. The idle limit covers SSE bootstrap and body streaming; header/preparation budgets do not count successful stream reads. WS captures idle and preparation limits before its initial handshake and retains them for the entire connection: one preparation budget covers initial credentials/handshake retries, and each turn gets a fresh budget shared across its pre-output reconnects and retry waits. WS frame writes retain normal backpressure without this budget; successful replay restarts upstream idle. Reconnect to adopt changed WS limits. The response-header budget remains HTTP-only. |
| `upstream_opts.compress_requests` | When the next HTTP request body is prepared; its retries reuse the prepared bytes. |
| `upstream_opts.gzip_responses` | Default `true`. Captured when the next direct HTTP Responses request is prepared; every retry and pre-output SSE replay keeps that value. `true` asks for gzip, `false` asks for identity. Gzip responses are stream-decoded before error/SSE handling in either case, so downstream receives plaintext. Changing this setting does not rebuild clients or change compact, models, Images, passthrough, OAuth or WS. |
| `upstream_opts.max_attempts`, `transient_cooldown_secs` | HTTP captures these at the start of each selection/retry sequence; a replay after a pre-output SSE error starts a new sequence and can see updated values. The retry count remains cumulative for that request. WS uses a fixed handshake retry limit of 4, independent of `max_attempts`, and reads transient cooldown when handling an error. |
| `upstream_opts.overload_streak`, `overload_cooldown_secs`, `overload_cooldown_max_secs`, `overload_retry_wait_secs`, `deactivated_cooldown_secs`, `payment_required_cooldown_secs`, `not_found_cooldown_secs` | Next error/cooldown decision, including errors from in-flight work. Overload streaks and backoff apply per account and model. Requests without a model use account-wide backoff. Active cooldowns and retry waits keep their original deadlines. |
| `routing.*` | Next selection. Cooldowns, quota snapshots, session bindings and round-robin cursors are kept; a new `session_affinity_ttl` applies to bindings written from then on. |
| `images.enabled` | Enabled by default. Setting `images.enabled = false` immediately returns a local 404 for all methods at or below `/v1/images`, `/backend-api/codex/images` and `/api/codex/images`, including passthrough requests. |
| `images.default_originator` | Next `/v1/images/*` request that omits `originator`. Defaults to `codex_exec`. |
| `images.default_user_agent` | Next `/v1/images/*` request without a `User-Agent` starting with `codex`. Defaults to `codex_exec/<pinned Codex version>`. |
| `log.level` | Immediately, unless `RUST_LOG` is set (it takes precedence; the page says so). |
| `usage.retention_days` | Picked up by the writer within a minute. |
| `usage.prices` (file content) | Reloaded; costs are computed at query time, so history is re-priced. |
| `ui.session_idle_ttl`, `ui.session_max_ttl` | Defaults `12h` and `168h`. Use `s`, `m` or `h` with `5m ≤ idle ≤ max ≤ 720h`. Both limits apply to existing sessions on the next request. The browser retains the cookie lifetime issued at login. |
| `ui.users_path` | Restart only. **File only.** The management users database (default `~/.ciallopa/users.db`, mode `0600`). |
| `ui.reset_credits_refresh_mins`, `ui.reset_credits_refresh_max_mins` | Range in minutes; the poller re-reads it at least every 30 s and redraws pending times from the start of their gap when it changes (`0` = on demand only; 1–60 when on; max `0` = same as min). |
| `ui.quota_refresh_mins`, `ui.quota_refresh_max_mins` | Background 刷新额度 range for accounts with 「自动刷新额度」 on, each account at its own random time; re-read at least every 30 s (`0` = off; 1–60 when on; max `0` = same as min). |
| `ui.reset_credits_auto_lead_mins` | Next automatic-use sweep (≤ 60 s); also re-checked right before a card is used. |

The retired `[images].main_model` key is silently accepted when reading older
`config.toml` files. Its value is unused and omitted from the settings schema and
serialized configuration.

**Restart** (written to the file, reported as `pending_restart` with running and file value, and
shown as a banner until the process restarts): `listen`, `instance_id`, `upstream`, `auth_dir`,
`usage.enabled`, `usage.path`, `usage.queue_size`, `usage.batch_size`,
`usage.flush_ms`, `ui.enabled`.

`max_body_mb` is honored exactly (MiB, 1–4096; default 64). A larger declared `Content-Length`
gets a JSON 413 before the body is read. It applies to incoming HTTP bytes,
not decompressed JSON or WS frames (a zstd request body is inspected only up to the same decoded
size; a larger one is forwarded uninspected) (WebSocket messages and frames are limited by `ws_max_message_mb`, default 16 MiB).
The default was 16 until Codex 0.164 support. Real Codex requests can exceed 16 MiB: Codex keeps
images inline as base64 data URLs, resends the whole history on every HTTP request
(`store: false`), never compresses HTTP bodies for a custom provider, and keeps PNG/JPEG/WebP
bytes that already fit its size budget. One 2900×5367 PNG photo is about 4.2 MiB at high detail
and 18.5 MiB at original detail, so a session with a few pasted images would get stuck on 413
for every later turn. Bodies are read only after the API key check, but each in-flight request
buffers its body (plus the zstd copy), so lower this on memory-constrained hosts.
The in-flight limit bounds operation count; it is not a memory or throughput guarantee.

On SIGTERM/SIGINT the listener stops accepting connections and existing forwarding work
gets `shutdown_drain_secs` (default 5) to finish. Idle WS connections close normally; active
turns close after their terminal event. A Responses SSE stream or WS turn still running at the
deadline is cut in a fixed order: chunks/frames upstream already delivered are forwarded first
(at most 0.5 s), then a `response.failed` with code `gateway_restarting` and
`error.headers.retry-after: 2`, then the end of the body or a 1001 close. Codex treats that
code as retryable and replays the turn after 2 s; tool calls that already completed are not
run again. A WS turn sent while draining gets the same event and 1001. Other HTTP work is
cancelled. Then 3 seconds for closing, 5 seconds for usage/fingerprint flush and 2 seconds for
runtime shutdown. A second signal skips the remaining wait. Flush is best effort: the process does
not wait indefinitely for a blocked writer, and recent records can be lost on forced exit.
Interrupted unfinished streams use `shutdown` / `local` rather than `client_closed`.

Accounts: adding, editing or deleting files in `auth_dir` (also `ciallopa login` from another
shell) is picked up automatically. When an account disappears, its connection pool, cookie jar,
session bindings, cooldown state, turn-state ownership and reset-credit listing are dropped.

With session affinity enabled, a WebSocket handshake without a model prefers the most recently
refreshed usable binding with a model for the session or an inherited parent. Binding or
succeeding with a model clears conflicting empty-model bindings. A fresh selection uses the
key's last model as a soft hint. It skips accounts cooling for that model, including overload,
rate limits and confirmed incompatibility. When all candidates are blocked for the hint, the
handshake falls back to the full eligible pool. The usual quota preferences and
explicit account `priority` still apply within the resulting pool.

### Upstream response compression

For direct `POST /v1/responses` and `POST /backend-api/codex/responses` requests, including
queries, `gzip_responses` replaces the upstream `Accept-Encoding` with `gzip` or `identity`.
It is independent of the client's accepted response encodings and of the upload-only
`compress_requests` setting. Both SSE and ordinary HTTP replies from these routes are decoded
before forwarding; transformed responses do not retain the upstream compressed length or
encoding headers. Other routes preserve their existing encoding behavior.

Turning `gzip_responses` off is a hot rollback for new requests. It stops requesting gzip,
but still decodes an upstream gzip reply to preserve the plaintext downstream contract.
Unknown, stacked or duplicate response encodings produce `unsupported_response_encoding`
rather than exposing encoded bytes to the SSE parser. Corrupt or truncated gzip before
business completion is `response_decode_error`; ordinary network read failures keep their
existing classification. An already delivered terminal event remains the business result:
it does not prove the gzip trailer was subsequently read or verified.

The upstream decides whether it compresses and how promptly it flushes. Local mock checks
establish gateway behavior, not a real provider's support, compression ratio or latency.

## API key quota shares

Set `quota_share_percent` on a `[[api_keys]]` entry or edit it in `/ui/keys`. Accepts
integers from 1 to 100. Omitting it gives the key unlimited access to quota. The share
budget is per account for a live quota window longer than 24 hours. It is the configured
share of the included quota remaining at the cycle baseline. For example, a 50% share
with 20% already used at the baseline allows 40 percentage points for that cycle.

Each increase above the cycle's high-water mark is shared in proportion to local usage
weights. A stable run of priced usage can limit the portion attributed to local keys.
When there are no weights yet, only the HTTP request or WebSocket turn that reported
the increase can claim it on completion. Standalone quota refreshes, WebSocket
handshakes and prewarms leave such increases unattributed. Later traffic from other
keys cannot dilute a settled share.

`GET /admin/v1/accounts` reports unassigned percentage points as
`cycle_share.unattributed_pct`. At 0.05 points or more, the subscription drawer shows
**其他 / 外部** even with no local keys. This can include usage by other clients or
usage the gateway could not match. It creates no key and spends no key's budget.
`GET /admin/v1/keys/status` already accounts for it in the live window's
`remaining_pct = 100 − current_used_pct`.

The [cycle ledger](USAGE.md#long-cycle-attribution) is saved as `cycle_share_state_v2`
and can restore an older baseline from `cycle_share_baselines_v1`. The separate
[capacity estimate](USAGE.md#quota-estimate) can flag gaps across consecutive small
increases when all included usage has a known price.

To keep capped keys on included quota, every share from 1 to 100 skips an account when
any observed live window reaches 100% used or more, including the 5h window. This applies
even when the account has no long-cycle budget. Unlimited keys are exempt from this hard
cap and follow normal routing. If all eligible accounts are blocked by the share budget
or full windows, the gateway returns 429 `api_key_spend_limit_exceeded` (`key_account_cap`
in usage), with no `Retry-After` and no account cooldown. An existing WebSocket receives
the same code in a 429 error frame and stays open for the next turn.

### External credits

In **订阅 → 各 API Key 用量 → 补录外部点数**, an admin or root user can replace the current
long cycle's external usage. This requires an enabled usage recorder and the
[JSON and same-origin checks](#write-rules).
The entry lives in the usage checkpoint. It leaves configuration, key limits and
local request records intact. See [usage and attribution](USAGE.md#external-credits)
for which numbers to copy and how they affect limits and capacity.

Send `PUT /admin/v1/accounts/{id}/external-credits` with the two timestamps from
that account's `cycle_share` in `GET /admin/v1/accounts`. An example body follows.

```json
{
  "baseline_started_ms": 1797379200000,
  "resets_at_ms": 1797984000000,
  "other": 4500,
  "by_key": {"phone": 1500}
}
```

Use finite non-negative amounts and configured key labels. Zero entries are
discarded. To undo, send the same cycle identifiers with `"other": 0` and
`"by_key": {}`, or choose **全部归零** and save. Repeating the same amounts
preserves the original adjustment, fit and timestamp. A successful response
returns `ok` and the updated `cycle_share` after checkpoint confirmation.

Invalid IDs, labels or amounts return 400 and an unknown account returns 404.
A missing live cycle, changed baseline or reset more than 120 seconds from the
current one returns 409. Refresh and check the new cycle before editing again.
A disabled recorder or failed checkpoint returns 503. The change may already be
active in memory, so retry the same amounts after restoring storage. A cycle
reset, plan change or account removal clears the entry automatically.

## Admin API

With `ui.enabled`, `/admin/v1/*` and `/usage/v1/*` accept only a management user session: the
HttpOnly `ciallopa_session` cookie set by setup or login. API keys never reach them (401), and
forwarding endpoints never accept the cookie. With `ui.enabled = false` none of these routes exist.
Older files may still carry `[ui] allow_config_write`, `[ui] allow_reset_consume` or `admin = true`
on a key: they load, are ignored and each logs an advisory at startup and on reload.

Management users live in `ui.users_path` (SQLite, `0600`). There is one `root`, plus `admin` and
`viewer` (普通用户) users that root creates. While no root exists, `GET /admin/v1/session` answers
`state: "setup"` and the page offers to create it; `ciallopa -c <config> root-password
[--username NAME]` creates root from the shell or resets its password (run it as the service
user, never as OS root on a packaged install). Usernames are 1–32 characters of `a-z 0-9 . _ -`
(stored lowercase). Passwords have 12–256 characters, are never trimmed, and need 3 of: lowercase,
uppercase, digit, other. Hashes are Argon2id.

Sessions live in memory: up to 16 per user (the least recently active one of that user is evicted)
and all of them end on restart. Every request re-reads the user, so deleting a user, changing its
role, resetting its password or running `root-password` takes effect on the next request. An
interactive request updates the activity timestamp once at least `min(5m, idle / 4)` has elapsed
since the last update. Requests marked `X-Ciallopa-Background: 1` and session probes leave activity
unchanged. The absolute limit always runs from login. Failed logins and wrong current passwords
are limited per IP and per username: after 10 failures within 5 minutes, attempts get 429
`rate_limited` with `Retry-After`; a success refunds its own attempt.

| Role | Allowed |
|---|---|
| `viewer` | Every read (`GET`), logout and its own password. |
| `admin` | Also settings (`PUT /admin/v1/config`, validate, reload, proxy test), every account action under `/admin/v1/accounts*` (including reset-credit consume) and `POST /usage/v1/reset-credits/refresh`. |
| `root` | Also API keys (`/admin/v1/config/keys*`) and users (`POST`/`PATCH`/`DELETE /admin/v1/users*`). |

A call the role does not allow gets 403 `{"error":{"code":"insufficient_role",…}}`. The same rule
produces the `can` flags of `GET /admin/v1/session` (`config`, `accounts`, `keys`, `users`).
Non-root users never see root: `GET /admin/v1/users` omits it and `last_reload.source` shows
`admin` for page writes.

| Route | |
|---|---|
| `GET /admin/v1/session` | `state` (`setup` / `login` / `ready`), `user` (`{username, role}` or null), `can`, `password_policy` (`min_length`, `max_length`, `min_classes`); when ready also `idle_ttl_secs`, `max_ttl_secs`, `expires_at_ms` and `idle_expires_at_ms`. |
| `POST /admin/v1/session/setup` | `{"username", "password"}` while no root exists: creates root, sets the cookie and returns the ready session. Afterwards (or when another window won) 409; bad username 400, weak password 422. |
| `POST /admin/v1/session/login` | `{"username", "password"}` → the ready session and the cookie. Wrong or unknown credentials get the same 401 `invalid username or password`. |
| `POST /admin/v1/session/logout` | Send `{}` to revoke the session and clear the cookie across tabs. |
| `POST /admin/v1/session/password` | `{"current_password", "new_password"}` → signs out the user's other sessions and renews this one. Wrong current password 400 `invalid_current_password`, weak password 422. |
| `GET /admin/v1/users` | `{users: [{username, role, created_at_ms, updated_at_ms, last_login_at_ms}]}`. |
| `POST /admin/v1/users` | `{"username", "role": "admin" \| "viewer"}` → `{ok, user, generated_password}`; the password is returned **once**. Taken name 409. |
| `PATCH /admin/v1/users/{username}` | `{"role": "admin" \| "viewer"}`; open tabs of that user follow on their next request. |
| `POST /admin/v1/users/{username}/reset-password` | `{"confirm": "<username>"}` → `{ok, username, generated_password}` and signs that user out. Root uses the session password route or `root-password` instead. |
| `DELETE /admin/v1/users/{username}` | `{"confirm": "<username>"}`; root cannot be deleted. |
| `GET /admin/v1/meta` | Error catalog and settings schema (`errors` and `settings_schema`). |
| `GET /admin/v1/config` | Version and ETag, path, `has_file`, masked file and running values, defaults, pending restart, reload status, file error, overrides and egress. |
| `GET /admin/v1/runtime` | Current `inflight`, `limit`, `ws_connections`, `ws_limit`, `buffered_bytes`, `buffered_limit`, `draining`, process counters in `refused_by_reason` and `rss_bytes` (null when unavailable). |
| `GET /admin/v1/prices` | Read-only status of the local price table and recent unpriced models. |
| `GET /admin/v1/keys/status` | Per-key subscription pool and cycle shares, each key scoped to the subscriptions it may use. Top-level `pool` has the routable (`n`) and live-cycle (`live`) subscription counts, their long-window `remaining_pct` range `[min, max]`, the earliest `resets_at_ms`, per-subscription `accounts`, `share_total` (sum of set shares), and `oversold` with `oversold_accounts: [{account, share_total}]` for each subscription whose keys' shares add up to more than 100. Each key adds `allowed` (`null` = every subscription, else `[{account, state: ok \| disabled \| missing}]`), `share_anchors` (`unlock` / `keep10` / `keep5` / `fill`, from the saved share; `null` when not applicable) and each row adds `headroom_pct`. `?label=<L>&share=<1–100\|none>[&allowed_mode=all\|only&account=<id>…]` previews one key at that share (and allowlist) without saving: same shape, only that key, `pool.share_total` recomputed. One parameter alone or a bad share → 400, unknown label → 404. |
| `POST /admin/v1/config/validate` | `{"changes": {"routing.strategy": "fill-first", …}}` → `{ok, errors, diff}`. Dry run; never writes. |
| `PUT /admin/v1/config` | Same body plus `If-Match: "<version>"`. Missing → 428, stale → 412. Returns `applied`, `pending_restart`, new `version`. `null` removes the key (built-in default). |
| `POST /admin/v1/config/reload` | Re-read the file and re-scan accounts. |
| `POST /admin/v1/config/keys` | `{"label": "phone", "quota_share_percent": 50, "allowed_accounts": ["alice"]}` + `If-Match` → a server-generated key, returned **once**. Share and allowlist are optional. Labels `.` and `..` are invalid. |
| `PUT /admin/v1/config/keys/{label}` | `{"quota_share_percent": 50, "allowed_accounts": null}` + `If-Match` replaces both (both fields required; `null` clears). Editing a plain key converts it to a table entry with the same derived label. |
| `DELETE /admin/v1/config/keys/{label}` | `If-Match`. |
| `POST /admin/v1/proxy/test` | `{"proxy_url"?: "…"}` (absent or the masked saved value = the saved address, `""` = direct; unsaved candidates allowed) → `GET <upstream origin>/cdn-cgi/trace` with a fresh client: no account, no credentials, no cookies, not the account pools. Returns `ok`, `direct`, `proxy` (masked), `target`, `latency_ms`, and `ip` / `loc` / `colo` / `status` on a response, or `stage` (`connect` / `timeout` / `transport`) and `error` on failure. Never writes; needs the admin role and the JSON/CSRF rule. |
| `GET /admin/v1/accounts` | id, email, plan, status (`normal` / `cooling` / `disabled` / `token_invalid`), account-wide cooldown end and reason (including `usage_limit`, `auth`, `workspace_deactivated` and `payment_required`), `model_cooldowns` (including `overloaded`), live `cycle_share`, `quota_full` (any live window is at least 100% used), weight, priority, last-24h requests and token counts. An account with only model cooldowns keeps status `normal`. |
| `PATCH /admin/v1/accounts/{id}` | `{"disabled"?, "weight"?, "priority"?}`; takes effect on the next selection. |
| `PUT /admin/v1/accounts/{id}/external-credits` | [Replace or clear external credits](#external-credits) for the identified live long cycle. |
| `DELETE /admin/v1/accounts/{id}` | `{"confirm": "<id>"}`; deletes the auth file and the runtime state above. |
| `POST /admin/v1/accounts/import` | `{"auth_json": {…}}` — a Codex CLI `auth.json` or CPA codex file. When the account already has a file, its tokens are **replaced**. `"dry_run": true` writes nothing and returns `{account, exists}`; the page uses it to ask before replacing. |
| `POST /admin/v1/accounts/login/device`, `GET /admin/v1/accounts/login/{id}` | Device-code login (URL + one-time code; the server polls and saves the account). |
| `POST /admin/v1/accounts/{id}/refresh` | `{"confirm": "<id>"}`; refresh the tokens now. Irreversible: the old refresh token stops working, so a Codex CLI sharing the same `auth.json` is logged out. ciallopa refreshes on its own before expiry. |
| `POST /admin/v1/accounts/reload` | Re-scan `auth_dir` → `{added, removed, accounts, auth_files}`. Only a file that is gone removes its account. A file that exists but cannot be read (`permission_denied`, `read_error`) or parsed (`invalid_json`, e.g. half-written) is listed in `auth_files.skipped` with its reason; if it belonged to a loaded account, the entry has `kept: true` and the account keeps its last good content and runtime state (cooldowns, session bindings, connection pool). The file watcher follows the same rule. |
| `POST /admin/v1/accounts/{id}/clear-cooldown` | `{}`; clears cooldowns, failure streaks, overload backoff and learned model support for the account (runtime only, audited; needs the admin role and the JSON/CSRF rule). |

## Write rules

- Writes need a session whose role allows them ([roles](#admin-api)); config writes also need a
  config file (`has_file`). Validate, reload and the proxy test only read what the operator
  already controls, but still need the admin role. Edit the local price table on disk.
- `allowed_accounts` on a key is never empty. Write APIs trim, de-duplicate and sort it and require
  every ID to name a current subscription; a file may keep IDs of deleted subscriptions, which
  then match nothing (the key stays restricted).
- All writes, including setup, login and logout, require `Content-Type: application/json` (else 400).
  Browsers must send `Sec-Fetch-Site` with `same-origin` or `none` when present. Otherwise
  an `Origin` header must match `Host` or `X-Forwarded-Host` (else 403). CLI clients can omit
  both browser headers.
- Not editable from the page: `listen`, `auth_dir`, `usage.path`, `usage.prices`, `ui.enabled`,
  `ui.users_path`, and key plaintext (keys can only be deleted or generated).
- Secrets are never returned: keys appear as label + `sk-…abcd`, a proxy password as `***`.
- Write-back uses `toml_edit`: only the changed keys are touched, comments and layout are kept.
  The file is replaced atomically (temp file + fsync + rename, original mode kept) and the
  previous content is saved as `<file>.bak`. If the reload rejects the new file, the previous
  content is restored.
- Auth files are changed under the same in-process lock and cross-process file lock as token
  refresh, so an edit never races a refresh.

## Audit log

Applied changes are logged under the `ciallopa::audit` target with
the actor (the management username when available), action,
source and the changed keys with masked old and new values. Account actions record the account
id and the changed fields, never tokens. Editing or clearing a key share records `admin:key-limit`.
The `external-credits` action records the operator, masked account and bucket amounts. User
changes record `user-add`, `user-role`, `user-reset-password` and `user-delete` with the actor and
target names (never passwords); `root-setup` and `password-change` mark the first root and own
password changes.

## `Retry-After` and `retry-after-ms`

Local capacity cooldowns return the remaining seconds rounded up in `Retry-After`, with
the matching `retry-after-ms`. The maximum is the larger of 600 seconds and
`upstream_opts.overload_cooldown_max_secs`. The same limit applies to advice on upstream
503 `server_is_overloaded` and `policy_capacity_unavailable` responses. Other upstream
429 and 5xx responses use a 20-second limit. Zero, HTTP dates and values over the limit are
discarded. Valid seconds take precedence. When only milliseconds are valid, the gateway
preserves the millisecond delay and rounds seconds up.

WS error frames carry the pair in `headers`. Local quota errors include `resets_at` without
retry headers. Authentication, payment and workspace cooldowns beyond the wait budget also
omit retry headers.
