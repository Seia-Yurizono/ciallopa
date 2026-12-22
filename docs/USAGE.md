# Usage log (per-request records)

The [usage crate](../crates/usage) records local traffic. See [PERFORMANCE.md](PERFORMANCE.md)
for measurements with synthetic data.

Current metric definitions, exact record lookup and pagination are described in [METRICS.md](METRICS.md).

## Goals / non-goals
- One row per finished request (HTTP/SSE) or per turn (WS `response.create` → terminal event).
- **No waiting for the recorder queue or SQLite on the forwarding path.** Parsing and
  observation still have a cost. Losing records under overload is acceptable; holding
  requests behind the recorder is not.
- Personal multi-account scale (≤ ~1M rows / 30 days). No multi-tenant billing, no exact
  accounting guarantees.

## Write path
```
handler ──Tracker (per request/turn)──▶ Drop ──try_send──▶ bounded std::sync::mpsc (queue_size)
                                                      full ⇒ drop + counters.dropped++
writer OS thread "usage-writer":  recv first msg → collect until batch_size or flush_ms
                                  → one INSERT OR IGNORE transaction → hourly purge chunk
```
- `Tracker` lives in `crates/forward/src/usage.rs`. The record is built when the tracker is
  dropped (stream end, client disconnect, idle timeout, error), so every exit path records.
- Enqueue path: one `Box<Record>` + nonblocking `try_send` per request. Responses SSE
  observations use complete events and the JSON object's top-level `type`, shared with
  the truncation check; model text or nested metadata cannot declare a terminal event or
  first output. Single-line `data:` borrows the observation buffer. Only created/terminal
  events build a full JSON value for usage metadata; WS output classification uses the same
  type rule.
- The SSE observer retains at most 8 MiB of an unfinished event, replacing the previous
  separate Tracker buffer. With usage enabled this replaces the former 8 MiB Tracker plus
  1 MiB quota observer; with usage disabled the observation allowance grows from 1 to 8 MiB.
  This is a per-stream inspection allowance, not a process memory limit.
  Beyond that observation limit, bodies still pass through. If the stream ends without a
  reliably observed terminal event, the row uses `observation_incomplete` / `local` and
  the new outcome `unknown`, rather than inferring success or client cancellation from
  byte substrings. A later normally sized terminal event restores its actual outcome;
  actual transport errors and client cancellation retain their own classifications.
  This is not strict validation of arbitrarily large events, and no missing tokens are reconstructed.
- The recorder uses bundled SQLite through `rusqlite` on a dedicated writer thread.
- PRAGMAs: `journal_mode=WAL`, `synchronous=NORMAL` (no fsync per commit; a power loss can
  lose recent committed rows while SQLite maintains transaction consistency), `busy_timeout=5s`.
  File mode 0600.
- Graceful shutdown (Ctrl-C / SIGTERM) attempts to drain the queue (`Recorder::shutdown`)
  within the process's final flush budget; see the shutdown limits below.

### Native Images lifecycle

Native Images responses retain one tracker through response-body completion, failure or
cancellation. Records keep the requested or defaulted model, chosen account and any retries
and attempt chain. `transport` follows the actual reply (HTTP or SSE).

The observer checks for a nonempty final image in native JSON or SSE using borrowed
deserialization, which avoids allocating a separate large Base64 string. SSE observation
continues to EOF. For multiple images, cumulative usage snapshots must be monotonic and are
counted only once. An error at the end of the stream invalidates earlier success. Image token
counts come from reported usage. Missing image output is recorded as `image_output_missing`.

Live key quota shares settle after the downstream response Body confirms delivery of
validated output. Cancelled or disconnected requests and responses that exceed observation
limits add no share. SQLite startup replay uses the same eligibility rules.

## Fields
| column | meaning |
|---|---|
| `id` | request id = `start_ms << 20 \| seq` — unique, time-ordered, the rowid. API shows it as 16 hex chars. Duplicate ids are ignored (`INSERT OR IGNORE`). |
| `attempt_at_ms` | v24, exact upstream attempt start (Unix ms) for cycle-share replay. A replayed WS turn uses the start of the frame send on the new connection. NULL on legacy rows and requests with no recorded attempt. |
| `account` / `first_account` | final selected account; first selected account only when failover changed it. HTTP and initial WS handshake cancellation before headers retain the selected candidate, even if credential acquisition or the network attempt has not completed; null when none was selected. Successful WS handshakes add no separate business row |
| `model`, `effort` | from body / `response.create` (`reasoning.effort`; `disabled` stored as `persistent`) |
| `transport` | 1 sse, 2 ws, 3 http (ordinary JSON/non-stream; Images follows its actual reply) |
| `endpoint` | `responses`, `compact`, `images`, `prewarm` (Codex WS `response.create` with `generate:false`). For prewarm summary filters, see [API](#api-behind-the-same-client-key). |
| `status` | recorded HTTP response status (WS turn: 200 or the status of a local error frame); 0 when no status was recorded, such as cancellation before response headers. |
| `error` | error code, NULL = ok. Upstream HTTP errors keep the upstream's own `error.code` / `error.type` (e.g. `server_is_overloaded`, `invalid_prompt`, `usage_limit_reached`), else `http_<status>`. Local / network / stream codes: see [Error sources](#error-sources). |
| `err_source` | v9: `client`, `local`, `network`, `upstream` or `stream` (NULL = ok) |
| `up_status` | v9: last upstream HTTP status of the request; differs from `status` when the client got a local error (e.g. upstream 503 then no account left) |
| `retries` | pre-first-byte retries (transport / 408 / 5xx) |
| `switches` | account switches (401/402/403/404/429 failover, quota-before-output replay) |
| `ttft_ms` | Tracker start → first event carrying model output: any `*.delta` (output text, reasoning summary/text, tool-call arguments) or `response.output_item.done`. `response.created`, `in_progress`, `output_item.added`, `codex.*` / `responsesapi.*` metadata and rate-limit frames are not output. Same event rule for SSE and WS. Non-stream: → response headers |
| `duration_ms` | Tracker start → end of body / stream / turn |
| `in_tok`, `out_tok`, `cached_tok`, `reasoning_tok` | reported request totals from `response.usage` or the native Images usage object |
| `img_in`, `img_cached`, `img_out`, `img_state` | v26: nullable image input, cached input and output token counts, plus modality state (0 absent, 1 known, 2 unknown modality, 3 conflicting snapshots) |
| `cw_tok` | `input_tokens_details.cache_write_tokens` (part of `in_tok`) |
| `tier` | `service_tier` actually served: terminal event's `response.service_tier` (wins), else `response.created`'s, else the request body's; `auto` from a response is ignored (`priority` = Fast mode, `flex`, `default`/`auto` = standard). Pricing uses this. |
| `req_tier` | v5: request body's `service_tier` (`fast` stored as `priority`), kept even when downgraded |
| `resp_model`, `resp_effort` | v5: `response.model` / `response.reasoning.effort` (`disabled` stored as `persistent`; terminal event wins over `response.created`; SSE and WS) |
| `incomplete` | `response.incomplete` reason (`incomplete_details.reason`, else `unknown`). Passed through untouched, tokens recorded, **not** an error and never a cooldown (Codex treats it as a terminal turn and still counts its tokens). `interrupted` is a normal end (outcome `completed`, shown as `interrupted`); `content_filter` is its own 未完成 cause; any other reason is 上游截断, shown as `incomplete_<reason>`. |
| `thread`, `turn` | Codex thread / turn id from the `thread-id` header, `x-codex-turn-metadata` (JSON `thread_id`, `turn_id`) or body `client_metadata` (WS `response.create`). Stored for a future authoritative cost lookup; nothing queries upstream yet. Values > 128 chars are ignored. |
| `key` | **label** of the client key that made the request (`[[api_keys]] label`, or `key-<sha256[..8]>` for plain keys). The raw key is never stored. |
| `instance` | `instance_id` of the ciallopa that wrote the row (default: hostname) |
| `plan`, `p_pct`, `p_reset`, `s_pct`, `s_reset` | upstream quota snapshot for the recorded attempt. HTTP uses response headers and can update them from SSE `codex.rate_limits` events. WS turns use `codex.rate_limits` frames. Successful WS handshakes can write a separate `quota_obs` row. A window without `window-minutes` whose reset is "now" (free plan's empty secondary) is treated as absent. |

HTTP timings start at forwarding ingress. WebSocket timings start at the turn or,
for a failed handshake, at handshake ingress. See [METRICS.md](METRICS.md) for sample
rules and differences in older records.

Not recorded: `/models`, `/wham/*` and other passthrough, WS handshakes that succeed (only turns).

## Error sources
| `err_source` | Meaning | Codes |
|---|---|---|
| `client` | the client went away **before** the terminal event | `client_closed` (not counted as an upstream failure; the message says how long the upstream had been silent, e.g. `upstream silent for 301.2s`, or `no upstream data yet`, so a client-side idle timeout is visible). Closing after `response.completed` / `incomplete` / `failed` is a normal end (Codex hangs up as soon as it has the terminal event) and is not recorded as an error |
| `local` | ciallopa itself could not serve the request | `no_account`, `no_usable_account` (all disabled / excluded / need relogin), `all_cooling` (the request cannot wait for an eligible account to recover), `all_quota_exhausted` (every account out of usage quota), `first_quota_reset` (every account cooling, the first to recover is out of usage quota), `model_cooldown` (WS: the pinned account is cooling and another known supporter can take a full replay), `quota_full` (WS: the session's account has a full quota window, so upstream would bill 点数, while another account still has quota; redialled on another account when the turn can be replayed, otherwise closed with 1012 so Codex replays it; panel label 额度已满，换号重放), `preparation_timeout` (the preparation budget ran out; no further attempt), `error_body_too_large`, `shutdown`, `internal`; the record message gives the time to the first recovery |
| `network` | no usable upstream response | `connect`, `dns`, `tls`, `timeout`, `timeout_connect`, `header_timeout`, `error_body_timeout`, `error_body_read`, `transport` (HTTP and the WS handshake use the same breakdown: `dns`, `tls`, `timeout_connect`, else `connect`), `idle_timeout`, `stream_read_error` (the 200 body broke mid-stream: reset, broken chunking, TLS error), WS `upstream_ws_eof` (the upstream connection ended without a close frame), `upstream_ws_read_error` (reset, TLS or protocol error while reading), `upstream_ws_send_error` (forwarding a client frame failed); with an egress proxy: `proxy_connect` (proxy unreachable, auth or tunnel refused, proxy-side DNS failure), `proxy_timeout` (connect through the proxy timed out). Proxy errors fail the request at once (every account shares the proxy, so no account switching) and never cool an account; the panel labels them 代理. `cf_blocked` (a Cloudflare error page such as `error code: 1010`, browser signature banned, plain text, JSON or HTML) and `challenge` (a Cloudflare challenge page or `cf-mitigated`) on a 403: Cloudflare in front of the upstream blocks this host's egress, so the request fails at once with a neutral 502, no account switching and no cooldown (see [Cloudflare blocks](#cloudflare-blocks)) |
| `upstream` | upstream HTTP error, passed through verbatim | upstream `error.code` / `error.type`, else `http_<status>`; `invalid_encrypted_content` (also when the upstream reports it inside a 200 stream or WS turn, see below; panel label 加密推理被拒) |
| `stream` | error inside a 200 stream | the event's upstream code, bucketed like an HTTP error body (`response.error`, then `error`, then the event's own `code`; `code` before `type`, at most 64 chars), e.g. `rate_limit_exceeded`, `context_length_exceeded`, `server_is_overloaded`; quota codes (`usage_limit_reached`, `insufficient_quota`, `usage_not_included`, `credit_balance_exhausted`, or a 429 whose text says usage limit) log as `usage_limit`; a 429 with no code as `rate_limit_exceeded`; no code at all: `upstream_error_event` (`error` event) / `response_failed`. Also `stream_truncated` (the body ended cleanly without a terminal event; a read error is `stream_read_error` / `network`), Images `image_output_missing`, WS `upstream_ws_close` (the upstream sent a close frame mid-turn; the close code and reason are in the detail). An upstream close 1009, read mid-turn or within 200 ms after a failed send, is `upstream_ws_too_big` instead (source `upstream`, class `request`): the client gets 1009 too, the account is not cooled or switched. Rows written before this split carry `upstream_closed`. A WS `error` frame ends the turn only where Codex 0.172.0 treats it as fatal: the code `websocket_connection_limit_reached` or `previous_response_not_found`; a `status` / `status_code` from 100 to 999 outside 2xx; or one of the codes in Codex's `parse_terminal_provider_error` list, whatever the frame's `status` says: `insufficient_quota`, `credit_balance_exhausted`, `usage_not_included`, `invalid_prompt`, `misalignment_policy_violation`, `api_key_spend_limit_exceeded`, `project_spend_limit_exceeded`, `organization_spend_limit_exceeded`, `cyber_policy`, `bio_policy`, `inference_hook_denied`, `context_length_exceeded`, `invalid_access_program`, `unsupported_access_program`, `content_policy_violation`, `access_program_not_enabled`, `budget_reached`, `audio_too_large`, `audio_too_short`, `invalid_audio`, `invalid_audio_data`, `invalid_audio_format`, `missing_audio_sample_rate`, `flex_unavailable`, `model_not_found` (exact names, no prefix matching). Quota and overload error frames end it too. A standalone `service_unavailable_error` leaves the turn open. Any other error frame is forwarded, logged as a warning and kept in the detail body, and the turn continues; before the first output it is held back with the preamble like other bookkeeping frames. WS lifecycle codes `websocket_connection_limit_reached` and `previous_response_not_found` are recorded but counted as cancelled (Codex reconnects or resends the history), not as failures |

A rate limit (`rate_limit_exceeded`, the per-turn capacity limit `turn_rate_limit_exceeded` ("Codex is at capacity", panel label 容量不足), or any 429 without a quota code, including a `response.failed` event or code-only WS `error` frame with either code) cools only that model on
that account; only quota codes cool the whole account. Request-side codes (see `request`
below) never count against the account.

`crates/core/src/catalog.rs` defines the known gateway, upstream and legacy error codes,
their labels, descriptions and classification flags. Unknown upstream codes pass through verbatim.

### Failure classes
Every failure (status ≥ 400 or an error code, except cancellations and unknown outcomes) has
one class, returned as `failure_classes` per summary group, total and day bucket, so quota
exhaustion is counted as a failure yet charted apart from real faults:

| class | rule (first match) |
|---|---|
| `quota` | Codes in `QUOTA_ERRORS` (`usage_limit`, `usage_limit_reached`, `all_quota_exhausted`, `first_quota_reset`, `key_account_cap`) |
| `rate_limit` | any other 429 sent to the client, an upstream 429, or in-stream `rate_limit_exceeded` / `turn_rate_limit_exceeded` |
| `request` | the upstream rejected the request content: `context_length_exceeded`, `invalid_request_error`, `invalid_prompt`, `invalid_value`, `unsupported_parameter`, `unsupported_value`, `string_above_max_length`, `upstream_ws_too_big`. Not counted in 上游出错 |
| `upstream` / `network` / `stream` / `local` | by `err_source` |
| `other` | no source recorded (old rows) |

`group=error` and `group=err_source` give the codes and origin behind each class (a local
`all_quota_exhausted` is `quota` with source `local`).

Key share or full-window rejections are recorded as `local / key_account_cap`. The client
sees 429 `api_key_spend_limit_exceeded` without retry advice. Admins can inspect or change
the share at `/ui/accounts?tab=keys`. Query
`/usage/v1/summary?group=key&error=key_account_cap&exclude_prewarm=false` for per-key block
counts including WS prewarm.

Rates (business requests: prewarm, and nothing else, is left out of the denominator):
- **Failure rate** (`failures / count`) covers every failure class. Cancellations and unknown
  outcomes do not add failures. Admission limits can reject work before a request row exists.
  See `GET /admin/v1/runtime` for process counters.
- **upstream failure rate** (`upstream_failures / count`, field `upstream_failure_rate`):
  failures whose `err_source` is `upstream`, i.e. an error HTTP response from the upstream,
  including upstream quota and rate-limit 429s. Local (including the locally synthesized
  `all_quota_exhausted` / `first_quota_reset`), network, in-stream and `request`-class errors are excluded.
  It answers "how often did the upstream itself say no", independent of ciallopa and the path.

What the client receives:
- Complete upstream errors within the buffering bounds ⇒ the most meaningful one is returned verbatim (status, body and
  `retry-after`, `x-codex-*`, `x-request-id`, `cf-ray`, …). Priority: usage-limit 429 > other 429 >
  5xx/408 > 401/402 > 403 > 404; an upstream 5xx is never turned into a 429.
- HTTP and replayable turns on established WebSockets wait for the earliest recovery within
  `routing.cooldown_wait_secs` (default 20). A disconnect ends the hold. WS handshakes wait
  up to 10 seconds and return 503 with the remaining delay for a capacity recovery beyond that.
  An incremental turn pinned to a cooling account gets close 1012 if another known supporter
  can serve it now. Otherwise it receives a local error frame and the connection stays open.
- Beyond the wait, the earliest recovery determines the local response. Overload, rate limits
  and transient failures return 503 `server_is_overloaded` with `Retry-After` and
  `retry-after-ms`. The usage record shows 503, `all_cooling`, source `local`.
  Long authentication, billing and workspace cooldowns return 503 without retry advice.
  An empty pool also returns 503 without retry advice. Network failures use 502 or 504.
- Usage quota exhaustion returns 429 `usage_limit_reached` with `resets_at` and
  `resets_in_seconds`. It omits `plan_type` and retry headers.
- Ordinary upstream 429 and 5xx responses keep positive retry advice up to 20 seconds.
  Local capacity errors and upstream 503 `server_is_overloaded` or `policy_capacity_unavailable`
  use the [capacity limit](SETTINGS.md#retry-after-and-retry-after-ms).
- A stream that ends without a terminal event (upstream cut, stream error, idle timeout) ends with
  `event: response.failed` (`code: server_error`, "stream disconnected before completion") so Codex
  retries the turn.
- The upstream rejected the encrypted reasoning in the request history ⇒ an
  `invalid_encrypted_content` error with a clear message (see below).
- Responses carry no proxy-specific headers or wording; source and code exist only in the log.

### Preparation budgets and buffered response limits

`upstream_opts.response_header_timeout_secs` (default 300) bounds each HTTP attempt from sending
the request through receiving its response headers. It includes uploading the request, so
large inputs and non-streaming generation need a suitably generous value. A header timeout is
logged as `header_timeout` and uses the existing network failover rules without cooling an account.

`upstream_opts.preparation_timeout_secs` (default 600) is shared across all HTTP attempts and
account switches, including SSE replay. It charges credential acquisition/refresh, waiting for
headers, reading error bodies, cooldown holds and retry waits. Normal successful SSE bootstrap
and generation do not consume this budget, even before the first output. Once exhausted, no
new attempt starts: the client gets 504 and the record says `preparation_timeout`. Both values
are positive seconds (up to 86400) and apply to new HTTP requests after reload.

WS also uses `preparation_timeout_secs`: one budget covers the initial credential/handshake
sequence; each turn gets a fresh budget shared across its pre-output reconnects and retry
waits. Normal generation and frame writes are outside it. WS captures preparation and idle
limits before the initial handshake; reconnect to adopt changed values. Successful replay
restarts upstream idle. Exhaustion records `preparation_timeout` / `local` (a local budget, not a network fault): a failed initial
handshake returns 504, while an active turn closes with 1012 for client replay. Closing an
abandoned upstream connection is bounded cleanup, not a prerequisite that can hold up redial.
The per-attempt response-header budget remains HTTP-only.

These gateway limits do not extend a client's own wait. Codex 0.164 defaults to a 15-second
WS connection timeout; its SSE idle clock waits for complete events, so comment heartbeats
can keep bytes moving without resetting that clock. Client retry, gateway attempt and account
switch counts are different scopes. [Recovery boundaries](RECOVERY.md) records the verified combinations; do not
multiply defaults into a universal per-turn attempt limit.

During a backpressured WS upstream write, the relay can observe a client Close/EOF and abandon
the upstream connection without flushing or replaying the partial frame. It may retain one
following downstream message in order, then stops reading until the write completes. Close
behind more queued messages remains subject to that backpressure. This adds neither a general
frame-write timeout nor a promise of immediate cancellation during every reconnect/downstream
write. Existing preparation and Force shutdown bounds still apply to those phases.

HTTP error bodies are limited to 1 MiB and an absolute 10-second read budget. A continuously
dripping error body cannot extend that deadline. An oversized, timed-out or interrupted body is
not forwarded as a complete upstream error: the client gets 502/504; the record keeps the
upstream status/request ID, an incomplete-body explanation and a redacted attempt prefix.
Codes are `error_body_too_large` (source `local`), `error_body_timeout` or `error_body_read`.

Each `/models` fetch accepts up to 8 MiB. The gateway caches the merged catalog for
five minutes when all candidate accounts respond successfully and for 15 seconds
when only some succeed. The cache holds at most
64 query variants and 16 MiB of bodies. If all fetches fail, the gateway returns 502/504
and leaves the result uncached.
Normal response streams retain their idle timeout without an absolute generation time limit.
Codex gives up on a silent stream after 300s (`stream_idle_timeout_ms`), so a
`stream_idle_timeout_secs` above 300 is reported as a warning at startup and on reload: Codex
disconnects first, and the row is `client_closed` (Codex retries) instead of `idle_timeout`.

### Encrypted reasoning rejected (`invalid_encrypted_content`)
Codex sends the `encrypted_content` of earlier reasoning and compaction items back on every turn.
The upstream can only decrypt it under the account (organization) that produced it, and rejects
anything else with `invalid_encrypted_content` ("The encrypted content for item rs_… could not be
verified. Reason: …", e.g. `organization_id did not match the target organization`,
`item_id did not match the target item id`, `could not be decrypted or parsed`). No retry on any
account can fix the request, and nothing in the history is stripped or rewritten, the same as
official Codex. ciallopa only makes the error clear:

| where | upstream sends | client receives |
|---|---|---|
| HTTP, before any output | `200` + SSE `event: error` (Codex ignores it and reconnects the stream 5 times) | HTTP `400` `{"error":{"message":…,"type":"invalid_request_error","param":"input","code":"invalid_encrypted_content"}}`; Codex shows it once and stops |
| HTTP `400` JSON | the same error object | the same `400`, clear message |
| HTTP, after output | SSE `error` event | `event: response.failed` with the same `code` and the clear message (Codex retries the turn; the retry is rejected before output and gets the `400`) |
| WebSocket | `error` frame with `status: 400` | the same frame and fields, clear message (`status: 400`, fatal for Codex) |

The message is: "The encrypted reasoning content in this conversation's history was rejected
upstream (it was most likely created under a different account or organization) and cannot be
reused. Start a new session to continue." The request log records code
`invalid_encrypted_content`, source `upstream` (panel: 加密推理被拒), and keeps the upstream message
and event in the error detail. It is a request-content problem: no retry, no account switch, no
cooldown, and it does not count toward any error streak or reset one. Equivalent rejections are
recognised too: the upstream wording under no code or under `thinking_signature_invalid`.

Upstream 408 / 5xx and transport errors, excluding recognized overload described below: the
request moves to another usable account after a short jitter (20–120 ms), at most `max_attempts`
times (default 1) per client request. These budgeted failovers do not retry the same account:
when no other account is usable, or the budget is spent, the
last upstream response (status, body, `Retry-After` within 1–20 s) goes back to the client at once, and the
client retries with its own backoff. This bounds the gateway's part of transient retries;
client retries can still multiply attempts (Codex retries 5xx 4 times per request and reconnects
the turn 5 times). Account errors and overload have separate rules, so `max_attempts` is not
a total upstream-attempt limit.
A WebSocket handshake is the exception: Codex does not retry a failed handshake itself, so
ciallopa retries it up to 4 times, on another usable account when there is one, otherwise on the
same account with backoff (or `Retry-After`, capped at 60 s). An account is cooled only after **3 consecutive** 5xx (any success resets the count), for
`transient_cooldown_secs` (default 15) or the upstream `Retry-After`, capped at 60 s. The last
usable account is never cooled; network errors never cool.

### Account errors (401 / 402 / 403 / 404 / 429)
These move the request to another usable account at once (HTTP requests and WS handshakes alike)
and do not use the `max_attempts` budget. The client sees nothing of the switch; when no account
is left, the most meaningful upstream response goes back verbatim (see above).

| upstream answer | cooldown | scope |
|---|---|---|
| 402 `{"detail":{"code":"deactivated_workspace"}}` (ChatGPT workspace deactivated) | `deactivated_cooldown_secs` (default 86400) | account |
| any other 402 (payment / billing) | `payment_required_cooldown_secs` (default 1800) | account |
| Confirmed model rejection on HTTP 400/404, SSE or WS (`model_not_found`, `model_not_supported`, `unsupported_model`, `invalid_model`, or a message naming the model as not supported / not found / not available / not existing) | 12 h, or upstream `Retry-After` | that model on that account |
| any other 404 (e.g. `{"detail":"Not Found"}`) | `not_found_cooldown_secs` (default 600), or upstream `Retry-After` | that model on that account |
| 401 after one token refresh, ordinary 403 (exceptions below) | 30 min | account |
| Usage-limit 429 | from the body (`resets_at` / `resets_in_seconds`) or `Retry-After` | account |

The gateway passes through a 403 with `daybreak_red_strong_session_required` immediately,
even with `Retry-After`. It keeps the account available. On WS, the same code ends the
current turn and leaves the connection open.

A model rejection is confirmed immediately if another eligible account lists the model or
has delivered output, `response.completed` or `response.incomplete` for it. This evidence
counts during temporary cooldowns and is cleared on plan changes and manual cooldown resets.
The attempt details retain the upstream rejection. Recovery time and quota status exclude
confirmed incompatible accounts when other candidates remain. Without positive evidence,
the gateway tries up to three switches and records the cooldown only upon actual output
or normal completion elsewhere. HTTP status errors and SSE share this budget. A typo that
fails everywhere leaves no cooldown.

The three `*_cooldown_secs` keys live in `[upstream_opts]`, are hot-reloaded (next request) and
`0` means fail over without cooling. A usage-limit 429 never shortens a longer cooldown the
account already has for another reason (e.g. 402). The log line (`warn`) names the 402 kind and
the cooldown; the request log keeps the upstream code (`deactivated_workspace`, else `http_402`)
and the accounts page shows the reason (工作区已停用（402）, 上游 402 付费问题, 上游 404).

### Cloudflare blocks
A 403 whose body is a Cloudflare page rather than an upstream answer is not an account error:
a whole-body `error code: 1xxx` (e.g. 1010, browser signature banned; 1020, firewall rule), the
JSON form (`"cloudflare_error": true` or `"error_name": "browser_signature_banned"`), a Cloudflare
"you have been blocked" HTML page, or a challenge page / `cf-mitigated` header. Cloudflare blocks
the host's egress (IP, egress proxy, TLS or HTTP fingerprint), which every account shares, so:

- the request fails at once: no account switching, no retry, no account or model cooldown, the
  session binding stays;
- the client gets the same neutral `502 Bad gateway` body as other gateway failures, never the
  Cloudflare page; the request log keeps `err_source = network`, code `cf_blocked` / `challenge`,
  upstream status 403, the `cf-ray` and the Cloudflare code;
- a `warn` log line names the code and `cf-ray` (at most once a minute while it lasts, and again
  when the kind changes);
- `GET /usage/v1/quota` carries `egress_block` (`code`, `cf_code`, `upstream_status`, `cf_ray`,
  `account`, `first_at_ms`, `last_at_ms`, `count`, `active`; `null` if none since start) and the
  overview shows a red banner while `active`, i.e. until the next normal upstream response. The
  state is in memory only.

### Successes that started before a cooldown
Each upstream attempt (HTTP request, WS handshake) records when it was sent. A success only
clears an account's cooldowns, error streaks and session binding when the attempt was sent after
the account's latest cooldown. A long request that was already in flight when another request
cooled the account (for example a usage limit) only updates the quota snapshot, so the cooled
account stays out of rotation. WS `codex.rate_limits` snapshots count as the handshake's attempt.

### Overloaded / "at capacity"
`server_is_overloaded`, `slow_down`, `service_unavailable_error`, `policy_capacity_unavailable`
(Codex 0.166 retries it like an overload), or an error that only says
"…overloaded…" / "…at capacity…" with no other code. It usually arrives as HTTP 200 followed by
an in-stream `error` event and `response.failed`; it can also be an HTTP 503 / 502 / 400 / 429
body. The gateway treats these errors as capacity limits for the requested model.
- **Before any output** (SSE: only envelope events have arrived — `response.created`,
  `response.in_progress`, `response.queued`, `response.metadata`, `codex.rate_limits`,
  keepalives — or empty announcements: a `response.output_item.added` message with no content
  or reasoning item with no summary, and a `response.content_part.added` /
  `reasoning_summary_part.added` with empty text, a `function_call` with empty arguments or a
  `custom_tool_call` with empty input. These are held until the first other event and dropped
  on a switch, so the client never sees them twice. WS: the same frames of the current turn): the request is replayed on another usable account, each account at
  most once per request, after a 20–120 ms jitter. This does not use `max_attempts`. Session
  affinity is unchanged: a session only moves when its account errors or cools down.
- **No other account usable** (one account, or every account already overloaded) and still
  nothing sent: ciallopa waits about `overload_retry_wait_secs` (default 3, jittered to 2–5 s; an
  upstream `Retry-After` is honored up to 10 s) and retries once on the same account, because
  Codex does not retry an in-stream overload itself. One such retry per HTTP request and per WS
  turn; `0` disables it.
- **After output** (text, reasoning, tool call), or when that retry is spent: the upstream error
  is passed through verbatim (the rest of the stream included), and the client decides. No 429
  is ever synthesized for overload.
  The request is logged as failed (`server_is_overloaded`, source `stream`), and the overload
  counts toward the streak for that account and model. An HTTP overload after output
  never starts a cooldown mid-stream.
- `x-retry-metadata: NO_MORE_RETRY` forbids another try on the same account (it skips the
  wait-and-retry and ends the WS handshake retries on the last account); switching to another account is still allowed.
- In-stream retry advice: an SSE or WS error event may carry its own JSON `headers`. As in Codex
  0.172.0, `error.headers` (or `response.error.headers`) comes before the event's top-level
  `headers`, and the first object with a valid `Retry-After` wins (names match in any case;
  `retry-after-ms` stands in when that object has no valid `Retry-After`). That advice and an
  event's `x-retry-metadata` beat the HTTP response's own headers. It drives the wait above, a
  `NO_MORE_RETRY` in it skips the wait, and a stream rate limit (`rate_limit_exceeded`,
  `turn_rate_limit_exceeded`) without a reset time in the body takes it as the model cooldown
  (capped like an HTTP 429's `Retry-After`).
- Each upstream attempt contributes at most one overload. A WS replay starts a fresh
  attempt. Duplicate overload frames and idle tails still reach the client.
- After `overload_streak` (default 2) consecutive overloads for the same account and model,
  the pair cools for `overload_cooldown_secs` (default 120), doubling up to
  `overload_cooldown_max_secs` (default 600). A request without a model uses account-wide
  backoff. In-stream retry advice can extend a triggered cooldown up to that maximum.
  Output or normal completion resets the model's backoff. HTTP 200 headers and WS 101
  alone leave it intact.
- A known supporter can cool only when another known supporter is usable now. An account
  with unknown support can cool when any other eligible account is usable. The accounts page
  lists `overloaded` under the affected model and keeps the account-wide 24-hour ratio of
  overloaded attempts to total attempts in memory.
- Log: source `stream` (in-stream) or `upstream` (HTTP body), error code as sent upstream (for
  example `server_is_overloaded`); the attempt chain records each switch with `kind: stream`.

## Error details
Stored for failed requests (status ≥ 400 or `error` set) and for successful requests that
retried or switched accounts (attempt chain only), in `error_detail`. That includes an HTTP
stream that switched accounts before output and a WS turn replayed on another account or after
an overload wait. A confirmed model rejection followed by a local cooldown response keeps
the rejected attempt even when no other account could be tried.
- `body`: upstream error body (HTTP error response, in-stream `error` / `response.failed` /
  `response.incomplete` event, WS error / quota frame, WS handshake failure, or the local
  JSON error such as `no_account`). Capture stops at 64 KiB; the stored text is redacted and
  then capped at **16 KiB** (`truncated = true`, `body_len` = original byte length).
- `message`: upstream `error.message` or a descriptive local message (`upstream stream idle
  for 300s (timeout)`, `no account available`, `upstream websocket closed mid-turn (code …)`,
  `upstream websocket ended without a close frame (…)`, `upstream websocket read failed (transport error: <cause>)`, `client disconnected before the response completed; upstream silent for 12.3s`, …). The transport cause is also
  logged as a warning for read-side failures that interrupt a turn.
- `attempts` (v9): JSON array, at most 8 entries (`{"dropped": n}` marks omitted middle ones):
  `account`, `t_ms` (since request start), `kind` (`http` / `transport` / `refresh` / `stream`), `status`,
  `upstream_request_id` (when available from that response or WS handshake),
  `code`, `action` (`ok`, `retry(<ms>ms)`, `switch`, `cooldown(<s>s)+switch`, `cooldown+switch`, `refresh+retry`,
  `wait+retry`, `stop`) and `body` (first 512 bytes, redacted). Written by the same batched writer as the row.
- `up_req_id` (v9): upstream `x-request-id` / `x-oai-request-id` / `cf-ray`.
- `headers`: only `x-codex-*`, `cf-ray`, `retry-after`, `content-type`, `x-request-id`,
  `x-oai-request-id`, `openai-*request-id`/`openai-processing-ms`; never cookies or auth.
- Redaction (body, message, headers): `Bearer`/`Basic` credentials, JWT-like `eyJ…` tokens,
  `sk-`/`rt_`/`sess-` style tokens, `cookie`/`set-cookie`/`authorization`/`*token*`/`api_key`/
  `password`/`secret`/`session` values (JSON keys and `k=v` / `k: v` text) and e-mail
  addresses become `[REDACTED…]`.
- Purged with the same `retention_days` cutoff as `requests`.
- See [UI.md](UI.md) for the request list, filters and detail view.
- `GET /usage/v1/records` filters: `source=upstream,network` (comma list), `error=<code>`,
  `retried=1`.

## Schema

[The schema and migration](../crates/usage/src/schema.rs) define `user_version = 27`.
An empty file starts at v27. Existing databases must be v24 (v0.8.4), v25, v26 or v27.
Upgrade older databases with v0.8.4 first. Back up the database and ensure all account
files are present and readable before the first start.

The upgrade from v24 backfills `outcome`, `cause`, hourly aggregates and cycle revisions.
Before restoring the router or binding the listener, the server checks `kv.alias_key`.
With the legacy key it reconstructs aliases for currently loaded account IDs and restores
the matching labels, reset receipts and account keys in `cycle_share_state_v2` and
`cycle_share_baselines_v1`. A single immediate transaction commits those changes and
removes the key. A failure aborts startup and leaves the key for retry. An account absent
at that start cannot be resolved later from its old alias alone.

Schema v26 stores native image usage in four integer columns on `requests`.
`img_in`, `img_cached` and `img_out` are nullable. `img_state` is `NOT NULL DEFAULT 0`.
Image usage aggregates directly into `hourly_rollup`. Ordinary native image rows contribute
zero to `raw_pricing` and do not force fallback to a scan of the raw request table.

The v27 upgrade reads retained requests once to rebuild hourly problem counts and
`hourly_send` in the migration transaction. It preserves older summary-only hours.
For each account and ingress hour, `max_sent_ms` includes delayed attempts. Restart
replay starts at the earliest hour that can reach the checkpoint and still filters and
orders individual sends by time and request ID.

Summary comparisons cache current and total-only results separately within one shared
budget. Long-context thresholds, signed token corrections and mixed image output can
require per-request pricing. Summaries and account totals read those bills only for
the affected hours and dimensions, retaining the other hourly metrics.

- `attempt_at_ms` records the upstream attempt start. For older NULL values, replay uses
  the request ID time plus the available send offset or preparation time. Standalone
  observations fall back to the time encoded in the ID.
- Request-linked `quota_obs` rows are written when quota changes (for example, used %, window
  length or plan changes, or a reset time moves by more than 120 s). WS upgrade observations
  and `/wham/usage` snapshots have their own rows. Within an attempt, partial quota updates
  for the same plan preserve live windows from earlier observations. Named meters other
  than `codex` leave the subscription windows and cycle-share baseline unchanged. On an account switch,
  including a WS redial or an HTTP SSE prelude switch, the tracker clears the old quota
  snapshot and provisional model/tier so they cannot be written under the replacement account.
  Purge keeps each account's latest row.
- `requests_thread(thread) WHERE thread IS NOT NULL` serves session views; the
  `requests_account(account)` index keeps quota/cycle scans proportional to one account,
  including request-id ranges and ordering through the implicit rowid.
  Time ranges and retention still use the ordered request id. Other strings live in `labels`;
  sessions live in `threads`. The writer caches at most 10,000 labels.
- Usage queries share a read-only connection pool. Each read transaction has its own
  snapshot. Current and previous summaries are separate reads. Reset writes and startup
  key/value operations use separate write connections.

## Retention
- `retention_days` (default 90; `0` = keep forever, no purge at all). Error details follow the
  same cutoff. The writer purges at startup and then hourly, in
  chunks of 20 000 rows per transaction (~20 ms each) so a large backlog never stalls inserts.
- SQLite reuses freed pages. Purge removes hourly aggregates for expired hours and
  rebuilds the partially retained hour from its remaining requests.

## Failure modes
| failure | effect |
|---|---|
| queue full (writer slow / disk stall / DB locked) | records dropped, `dropped` counter, warn log at powers of two; no request latency change (measured) |
| DB locked > 5 s (external writer) | that batch fails, `write_errors += rows`, writer continues |
| DB cannot be opened at startup | warning, usage log disabled, proxy runs normally |
| kill -9 / crash | committed rows survive; WAL replayed on next open; `integrity_check` ok (20/20 runs) |
| client disconnects mid-stream | dropping the downstream Body cancels its producer, including while the upstream is silent; before a terminal event it records `client_closed` (source `client`), after it the completed result is retained |

## API (behind the same client key)
Scope filters include `account=`, `model=`, `key=<label>` and `instance=`.
The account match is exact and case-sensitive. `model`, key **label**
(not the secret key), and `instance` match literal substrings after Unicode lowercase
conversion. All supplied filters must match. Set `exact_model=1`, `exact_key=1` or
`exact_instance=1` to select a complete label.

The usage database and session affinity file store account IDs as supplied, which can include
email addresses. Protect these files and their backups. `log.redact_emails` controls log output.

Admin keys see stored account IDs. Other keys see `acct_` followed by the first eight lowercase
hex digits of HMAC-SHA256 over the ID. The server generates a random 32-byte key in memory
at startup and never persists it. Fetch fresh IDs after a restart. Filters accept only a
configured account's current masked ID for non-admin callers. Raw or unknown IDs return HTTP 400.

`%`, `_` and backslash are ordinary characters, not SQL wildcards (URL-encode parameter values,
e.g. `key=%25` searches for a literal `%`). Unicode lowercase is locale-independent, using
Rust's Unicode tables on the server and the browser's on the client; very new characters can
differ with Unicode-version support. It is not accent stripping, normalization or full case
folding: `ÜBER` matches `über`, `İ` lowers to `i` + combining dot, `ß` does not equal `ss`, and
precomposed `é` is not decomposed `e` + combining acute. Absent parameters leave that dimension
unrestricted. Suggestions remain bounded recent/configured names, not an exhaustive result set;
a free-text query searches the stored labels, not just the cached suggestions.

Matching scans the distinct label dictionary once per filtered query (not the request rows and
not an SQL UDF). Matching ids are bound as JSON arrays for SQL membership tests, avoiding the
bind-variable limit even for broad fragments. This is read-only: no schema change, index
backfill, dependency addition or per-request disk writes.
See [METRICS.md](METRICS.md) for the current outcome, sampling, cursor and bucket contracts.
- `GET /usage/v1/summary?…&exclude_prewarm=1` (`true` also works) drops prewarm rows from
  every aggregate. Omitted, empty, `0` or `false` includes them in token and cost totals.
  Ordinary request counts, failures and latency still exclude prewarm. With
  `error=key_account_cap`, including prewarm also counts those rejections in the filtered
  summary's `count` and `failures`.
  `GET /admin/v1/accounts` excludes prewarm rows from `usage_24h` by default.
  Pass `?include_prewarm=1` to include their tokens and cost.
- `GET /usage/v1/scope-values` → `{"model":[…],"key":[…],"instance":[…],"rows_scanned_max":200000,"cache_secs":60}`;
  each entry is `{"value","count","last_ms"}`, most used first, then most recent, at most 50 per
  field. Computed from the newest 200 000 rows (within retention) and cached 60 s; configured key
  labels and this `instance_id` without traffic are appended with `"configured":true`. Feeds the
  筛选范围 suggestions; free text is still accepted.
- `GET /usage/v1/scope-values?all=1[&from=<ms>][&to=<ms>]` → `{"account":[…],"model":[…],"key":[…],"instance":[…],"rows_scanned_max":null,"cache_secs":0}`
  lists every distinct label, uncached and unbounded, in the same order with labels untrimmed.
  Non-admin callers see only their own key's rows and configured accounts as masked IDs.
  Without `from`/`to` it covers all retained rows and appends idle configured accounts, keys and
  this `instance_id` with `"configured":true`. With either bound it lists only labels of rows in
  the inclusive `[from, to]` window and appends nothing; a missing bound leaves that end open, and
  `from > to` returns HTTP 400. Complete hours read the hourly rollup and partial hours the exact
  row ids, so counts include prewarm, failed and cancelled rows at any bound. The 筛选 panel and
  the request search ask for the active time range (rolling ranges omit `to`).
- `GET /usage/v1/records?limit=100&before=<ms>&since=<ms>&errors=1&<filters>`
  → `{"records":[…],"total":…, "next_before_id":…}` newest first (limit ≤ 1000).
  Use `before_id=<16-hex-id>` for exclusive ID pagination; it takes precedence over legacy offset.
  `before`/`since` remain time filters. Rows default to all records including prewarm;
  `exclude_prewarm=1` limits both rows and total to business requests, matching `summary.count`
  within the same scope. Other request filters still intersect. Each page and its total
  share one read snapshot. Totals and problem counts use complete hours plus exact boundary
  rows for scope, tier and prewarm filters. Thread and error filters use raw rows. Rows include
  `key`, `instance`, `plan`, `primary_used_pct`, `primary_reset_at`, `secondary_*`,
  `cache_write_tokens`, `service_tier`, `requested_service_tier`, `response_model`, `response_effort`, `incomplete`,
  `model_mismatch` (null = no response model; false = same ignoring case and a `-YYYY-MM-DD` snapshot
  suffix; true = different), `thread_id`, `turn_id`, `cost_usd`, `price_status`
  (`ok` | `unknown_price` | `no_tokens`), `has_detail`, `failure_class` (null unless the row is a
  failure). `failure_class=<class>` keeps only failures of that class (implies `outcome=failed`;
  another `outcome` matches nothing; an unknown class → 400). Each row also has `problem`
  (`error` | `unfinished` | null), `cause`, `upstream_fault`, `rescued` and `next` (see
  *Request problems*). `problem=all|error|upstream|unfinished` with an optional
  `cause=<cause>` filters by those buckets. Unknown values or a cause without a problem return 400.
  `thread=<id>` keeps one Codex session (thread id): the full id, or a fragment of at least 8
  chars of `[A-Za-z0-9-]` found anywhere in the id (ASCII case-insensitive; a leading `…` is
  ignored). It composes with the time range and every other filter. The reply then carries
  `"thread"`: the resolved full id (the input itself when no session has it, which matches
  nothing). A fragment shared by several sessions → 400; UUIDv7 ids of one minute share their
  leading chars, so prefer the tail.
- `GET /usage/v1/records/counts?<same filters>` returns `all`, `error`, `upstream`,
  `unfinished` and their `causes`. Counts ignore problem, cause and paging filters.
- `GET /usage/v1/records/{request_id}` → `{record: …}` for a preserved success, failure or prewarm.
  It does not require captured error detail. Returns 404 if the record is absent and 400 for an invalid ID.
- `GET /usage/v1/records/{request_id}/detail` → `{request_id, ts_ms, message, body, body_len,
  truncated, headers:{…}}` (404 if none, 400 if the id is not 16 hex chars). See *Error details*.
- `GET /usage/v1/records/{request_id}/observation` returns phase timings and IDs
  (404 if absent, 400 for an invalid ID). See [Gateway observation](#gateway-observation).
- `GET /usage/v1/summary?range=24h&group=key,instance&<filters>` (or `7d`, `30m`, …; or
  `from=<ms>&to=<ms>`). `group` accepts a comma-separated list of `account`, `model`,
  `key`, `instance`, `effort`, `transport`, `endpoint`, `tier`, `response_model`,
  `error` or `err_source`. The default is `account,model`. Unknown names return 400.
  The response includes `summary` with totals and groups, plus `recorder` process
  counters. See [METRICS.md](METRICS.md) for sample and percentile definitions.
- `compare=1` adds `previous` with `from`, `to`, `total` and `buckets` for the preceding
  equal-length window. Without comparison, `previous` is null.
- `bucket=day` or `bucket=hour` adds time buckets. `tz` is minutes east of UTC (−840 to 840,
  default 0). Each bucket includes `start_ms` and an exclusive `end_ms`. Empty buckets are omitted.
- `GET /usage/v1/quota` → `{"accounts":[{account, email, disabled, needs_relogin, quota:
  {plan, observed_at_ms, observed_by, primary:{used_pct, resets_at, window_minutes, estimate},
  secondary:{…}}}], "note": …}`. `estimate` includes
  `capacity_credits` / `remaining_credits` / `capacity_lo` / `capacity_hi` / `coverage_gap` /
  `capacity_api_usd` (capacity at the cycle's average API $/credit; `capacity_api_lo` for the lower bound alone) /
  `credits_used` / `confidence` / `api_cost_usd` / `over_credits` / `over_api_usd`. `quota.credits` tracks
  purchased credits. Every configured account is listed (`quota: null` if never
  observed); accounts seen in the log but no longer configured carry `configured: false`.
- `GET /usage/v1/quota/history` (optional `account=<id>`, `from`/`to` ms; without
  `account`, every account with history) →
  `{from_ms, to_ms, accounts:[{account, events:[{kind, window, at_ms, prev_pct, next_pct,
  prev_reset, next_reset, card_source}], cycles:[{window, started_ms, ended_ms,
  cycle_reset_at, close_kind, capacity_credits, capacity_lo, capacity_hi, credits_used,
  api_cost_usd, over_credits, over_api_usd, coverage_gap, confidence, trend, open}]}]}`.
- 404 when `[usage] enabled = false`.
- `POST /admin/v1/accounts/{id}/quota-refresh` and `POST /admin/v1/accounts/quota-refresh` (all
  accounts, four at a time; admin key, JSON body, same-origin) ask upstream `GET /wham/usage`
  (5 s, Codex client headers, egress proxy) for the current windows. Read-only; one call per
  account per 30 s (`QUOTA_REFRESH_MIN`), a repeat inside that answers `rate_limited` without an
  upstream call. An optional background poll (`[ui] quota_refresh_mins`–`quota_refresh_max_mins`,
  default `0` = off; 1–60 when on) runs the same path for accounts whose 「自动刷新额度」 switch
  is on (same usage-limit cooldown clear when `allowed == true && limit_reached == false`).
  Every opted-in account is scheduled on its own: its next refresh is drawn uniformly in [min, max] minutes
  after its last one, and the first one (server start, switch just turned on, range just
  turned on) also waits a random [min, max], so accounts are never asked in lockstep. Next
  times are kept in memory only. After a successful card reset the gateway also
  queries `/wham/usage`.
  Result per account: `{account, ok:true, quota:{plan, primary, secondary}, observed_at_ms,
  usage_available_count, allowed, limit_reached, cooldown_cleared?}` or
  `{account, ok:false, error:{kind: rate_limited|http|network|timeout|credentials|token_invalid|decode,
  status?, message, retry_after_s?}}`; the batch call returns `{ok, skipped, failed, results}`
  (`skipped`: `rate_limited` accounts, `failed`: the rest). A successful answer is stored as a quota snapshot with `observed_by: "manual"` through the usage writer's
  batches (written even when unchanged, so its time shows the freshness).
  `usage_available_count` (`rate_limit_reset_credits.available_count`), `allowed`
  (`rate_limit.allowed`) and `limit_reached` (`rate_limit.limit_reached`) are `null` when
  upstream omits them; they are kept in memory on the account's reset-credit entry for display.
  When both `allowed == true` and `limit_reached == false`, the refresh clears usage-limit
  cooldowns. Per-model rate-limit and capacity cooldowns and other cooldowns stay. The
  response carries `cooldown_cleared` (`true` if a live usage-limit cooldown was dropped).
  A missing `allowed` never clears.

## Quota estimate
**The used % comes from upstream and includes usage by other clients (Codex app, other
proxies) and other ciallopa instances on the same account.** Capacity is estimated in
**included-usage credits** using the official credit rate card. The native estimate sees
requests recorded in this database. If another client uses a separate database, you can
[enter its credits](#external-credits) for the active long window.

Each account has a separate estimate for each window (primary / secondary).

1. Match snapshots by `resets_at` (±120 seconds). A response snapshot precedes its
   request's tokens. At each snapshot, sum included credits from the first snapshot's
   request up to, but excluding, the current request. The cycle total `U` also includes
   later requests in the same cycle. Count prewarms for replay completeness only.
   Exclude them from billing and keep purchased-credit usage separate.
2. Use the model and tier's published included-credit rates. For GPT-6.3 Astra,
   purchased credits cost 200/10/1000 per million fresh input, cached input and output
   tokens at Standard and twice that at Fast; included usage on Plus, Pro and Business
   uses one third of those rates at each speed. For positive-token requests without a
   rate, use the cycle-share token weights only to measure how much usage lacks a price.
   If that weight is at least 10% of the combined weight of priced and unpriced included
   usage, report `unpriced` and withhold capacity, upper bound and remaining credits,
   even when the span is too short to fit. A positive `U` remains a lower bound. Missing
   prices alone do not indicate use by other clients, so `coverage_gap` stays false.
3. Keep the first snapshot of each consecutive equal-percent run. Exclude readings
   at or above 99.5% from the fit. The slope `s` in credits per percentage point is the
   median of all positive-cost pair slopes spanning at least 5 points, weighted by
   their percentage differences (Theil–Sen). With no qualifying pair, the estimate
   is unavailable.
4. For first and last fitted percentages `p0` and `p1`, subtract credits spent since
   the last fitted snapshot from `(100 − p1) × s` to get remaining credits `R`, floored
   at zero. A full latest snapshot forces `R = 0`. Capacity is `U + p0 × s + R`.
   Rounding to integer percentages allows a one-point error in the total span `Δp`.
   For aligned cost `Δc`, report the range from `max(U, 100 × Δc / (Δp + 1))` to
   `100 × Δc / (Δp − 1)` only if it contains the estimate. Otherwise keep the estimate
   with `fallback` confidence and only the positive usage floor.
5. A step of at least 5 points suggests missing usage (`coverage_gap`) when its
   rounding-adjusted upper rate is below the whole span's lower rate
   `L = Δc / (Δp + 1)`. When all included usage is priced, also group consecutive
   smaller steps with `0 < d < 5` points and cost `c < 0.8 × L × d`. Each maximal
   run spanning at least 5 points with `Σc / (Σd − 1) < L` is a candidate. Exclude
   these runs only if at least one contains 5 consecutive points of zero spend or
   has a stretch of normal spend on each side. Each such stretch must cover at
   least 5 points in consecutive small steps with `c ≥ L × d`.
6. Exclude each gap once. Use the remaining cost divided by the remaining span
   as the slope for `fallback` capacity and remaining credits. The tail and full
   window rules still apply. Capacity is the larger of `100 × slope` and `U`,
   with `U` as its lower bound and no upper bound. If fewer than 5 points or no
   positive cost remain, show only a positive usage floor when available.
7. A past reset gives `window_reset` and an absent window gives `no_window`.

When a window resets, the event and the just-closed cycle's estimate are written in the
same SQLite transaction as the triggering `quota_obs` row (no extra writes on the hot
path). Classes, independently per window:

| `kind` | Meaning |
|---|---|
| `natural` | `used_percent` dropped and `resets_at` moved at/after the scheduled time (including the delayed case where `resets_at` jumped first while usage still showed ~100%) |
| `manual_card` | qualifying percent drop matched to an eligible local `reset_consume` success (`code=reset`) not from the auto-use path |
| `auto_card` | same, but the consume was the 「快到期时自动使用」 path (`key = "(auto)"`) |
| `external_card` | available card count dropped alongside a moved reset time, without eligible local consumption evidence |
| `early_reset` | official extra reset and paid instant reset, merged (UI: 「提前重置」) |
| `limit_change` | percent dropped by at least 5 points (or halved from ≥ 10%) without `resets_at` moving, eligible local card evidence, or the delayed rollover shape. Stored as an event only: the cycle follows `resets_at` and goes on (no cycle row) |
| *(not stored)* | only `resets_at` moved (idle slide / jitter), or a smaller dip in the same window (rounding: headers are integers, `/wham/usage` may be fractional) |

For a qualifying drop, matched local card evidence takes priority over external-card and
natural/early-reset inference. It does not require the reset time to move in that same
snapshot: the upstream may report the new time before reporting the percentage drop.
The small-dip guard still applies; a receipt alone cannot create an event.

Local matching selects the latest successful consumption by id for the same account whose
`finished_ms` is between five minutes before and 30 seconds after the observation. Since
schema v21, `reset_consume.p_reset_obs_id` / `s_reset_obs_id` record the observation that
used that receipt, at most once per window. Primary and secondary can each use the same
receipt, including in separate snapshots across a database reopen. An already-used latest
receipt does not fall back to an older receipt; a later independent consumption can explain
a new reset. The claim, event, closed estimate and observation share one transaction.

These two nullable columns are internal; API responses are unchanged. Claims live with the
existing consumption audit rows (which are not currently removed by usage retention), so
purging observations/events cannot reactivate a receipt. The v21 upgrade leaves old claims
NULL and does not infer historical ownership or rewrite existing events/estimates. Thus it
cannot deduplicate pre-upgrade history, and a pre-upgrade receipt still within the matching
interval can be matched once per window after upgrade. The classifier's generated tests
characterize precedence for supplied evidence; database history tests verify matching and
single attribution. Cycle segmentation by `resets_at` is unchanged.

Snapshots are classified in id order. If a newer snapshot moves a reset backward by
more than 120 seconds, keep the prior percentage, reset time and duration for that
window unless the known plan or duration changed. Updates to the other window still
apply. This prevents an old reset bouncing back and closing the same cycle twice.

A request gets its id when it starts and writes its record when it finishes. If it
started before the newest snapshot, its observation still counts toward the historical
estimate. It cannot close a cycle or count as a drop. Before v0.5.4
both cases could write spurious rows: a limit change wrote a row that was only a prefix of the
cycle that went on, and an old-window response finishing after a reset closed the old cycle a
second time (with the new window's first requests counted in its used credits).

Each cycle row stores `capacity_credits` (and lo/hi), `credits_used`, `api_cost_usd` (sum of
nominal API list prices for the included requests in that cycle, the existing `cost_usd` formula;
requests paid from 点数 are priced separately in `over_api_usd`),
`coverage_gap`, `confidence`, and `card_source` (`manual` / `auto`) when a local card was
used. In-progress cycles are computed at read time. A request that finishes late within an
already closed cycle updates its stored totals and estimate in the writer transaction.
Historical API dollar amounts keep the prices recorded at close.
Trends compare capacity with the median of earlier closed cycles
for the same window, plan and duration. Below 0.7× is `down` and above 1.4× is `up`.
Skip old `limit_change` prefixes. Only the earliest close for each
window and start contributes. A cycle with no retained duration has no trend.
Rows older than the usage retention period (default 90 days) are purged with the
rest of the log.

The history endpoint defaults to the last 30 days. An explicit
`from`/`to` range uses Unix milliseconds. The subscription drawer shows recent cycles.

**Purchased credits (点数).** In this UI 「额度」 is the subscription quota (unit: credits) and
「点数」 the credits bought on top. When a window is full and the account still has 点数, upstream
keeps serving and bills 点数. Purchased Fast and Ultrafast are ×2 and ×6 for legacy models.
For GPT-6.2 Astra and Sol they are ×2 and ×3 through 2027-02-28 Pacific time, then ×2 and ×6.
For the estimate:
- A request made while its own window was already full (used ≥ 99.5% with that window still
  live) is paid from 点数 and left out of `credits_used`; it is counted in `over_credits`
  (purchased rates) and `over_api_usd`, and not in the cycle's `api_cost_usd` (额度 only since
  schema v20; the v20 upgrade subtracts `over_api_usd` from rows written by v19, while cycles
  closed before v19 have no split and keep their total).
- Plus: while only the 5h window is full, weekly is not moving either (both are billed from
  点数). Requests in such a run are left out of the weekly numerator when the weekly percent
  did not move by at least 1 across the run.
- Snapshots at ≥ 99.5% are censored (they only say "at least full"), and a run of identical
  percents counts as one step when checking for a coverage gap.
- `GET /usage/v1/quota` carries `quota.credits: {has_credits, unlimited, balance,
  overage_limit_reached?, spend_control_reached?}` from the last `x-codex-credits-*` headers or
  `/wham/usage` `credits` (like Codex `/status` "Credits"), `null` when upstream never sent it.
  These fields are stored in `quota_obs.cr_flags` /
  `cr_balance` (v19). A balance-only change is written at most once per 60 s per account and only
  when it moved by ≥ 1% (min 1); a change of the flags is written at once; responses without the
  headers keep the last known state.

`primary` and `secondary` identify upstream slots. Use `window_minutes` to distinguish
short and long windows. A single weekly window can occupy the primary slot.

## Cost (notional)
**For subscription (ChatGPT plan) traffic the cost is notional**: what the same tokens would
cost on the OpenAI API at list price, not what is billed. Nothing is stored: rows keep exact
token counts and `cost_usd` is computed at query time from the price table, so a price fix
re-prices history.

Price table: `[usage] prices` (default `~/.ciallopa/prices.toml`; missing ⇒ all costs null).
Maintain the file locally. Entries are
`[[model]]` with `model`, optional `tier` (`standard` | `flex` | `priority-fast` |
`ultrafast`), `in`, `cache` (cache read), `write` (cache write), `out` in USD per 1M tokens,
optional `long = {threshold, in_x, out_x}`, `flex_x`, `fast_x`, `ultra_x`
(defaults: Flex ×0.5, Fast ×2, Ultrafast ×6 — the official API list-price multipliers;
GPT-6 Astra and GPT-6.1 Sol Ultrafast are published at 6× Standard),
`effective_from` / `effective_until` (`YYYY-MM-DD`, inclusive, UTC), `note`. The file can be
edited by hand; changes are picked up without a restart.

```
cost = (in − cached − cache_write)·P_in + cached·P_cache + cache_write·P_write + out·P_out
```
- `out` already includes reasoning tokens (not added again). Missing `cache` / `write` price ⇒ `in`.
- Long context: total input (incl. cached) > `long.threshold` ⇒ `P_in`, `P_cache`, `P_write`
  × `in_x`, `P_out` × `out_x` (OpenAI: 272K, ×2 / ×1.5).
- Tier: an entry with that tier wins; else the standard entry × `flex_x` (default 0.5),
  `fast_x` (default 2; per model, e.g. gpt-5.5 = 2.5) or `ultra_x` (default 6; GPT-6 Astra
  and GPT-6.1 Sol Ultrafast are published at 6× Standard). `[defaults]` sets the global multipliers.
- Dates: on the request's UTC date a dated entry wins over an undated one; with no matching
  entry the row is unpriced. Use dated entries for promotional prices.
- Unknown model / tier / date ⇒ `cost_usd: null`, `price_status: "unknown_price"`; summaries
  count those rows in `unknown_price` and list them in `unknown_price_models`. A group's
  `cost_usd` sums only priced rows (null if none) — never a fake 0; `unknown_price > 0` means
  it is a lower bound.
- Model names match exactly (case-insensitive); add aliases as extra entries.

### Native image pricing

For `gpt-image-2`, included subscription Credits per million tokens are **200 / 50 / 750**
for image tokens and **125 / 31.25 / 250** for text tokens, in uncached input, cached input and
output order. An unknown model has unknown Credits and uses **50 / 5 / 200** as the
Standard key-share weight per million tokens.

The built-in API equivalent for `gpt-image-2` is **$8 / $2 / $30** per million image tokens
and **$5 / $1.25** per million uncached or cached text input tokens, respectively.
Built-in image prices require a nonempty price catalog. Price resolution checks the
`ignore` list first, then a custom price, then the built-in price. If none applies
the cost is `null`.

### Local price table

The settings watcher reloads the file on changes. `GET /admin/v1/prices` reports its
path, modification time, model count, custom and ignored entries, and recently observed
models without a standard price.

## Client keys & instance
```toml
instance_id = "vps-1"               # default: hostname
# plain list still works (label = key-<sha256 prefix>)
# api_keys = ["sk-..."]
[[api_keys]]
label = "laptop"                    # 1–64 chars, unique
key = "sk-..."                      # ≥ 16 chars, unique
admin = true                        # optional; required for /admin/v1/* and reset-credit consume
# quota_share_percent = 50           # optional share of the included long-cycle quota
```
Key matching is constant time across all keys. The forwarder receives the label, admin flag
and quota share. Usage records identify the key by label.
Plain string keys and labeled keys without `admin = true` may only call the proxy and
`/usage/v1/*` reads. Management (`/admin/v1/*` and `POST /usage/v1/reset-credits/refresh`,
including config reload, settings writes, account management and reset-credit consume) needs
at least one admin key; if none is configured those routes answer 403 for every key.
When both `X-Api-Key` and `Authorization: Bearer` are sent, `X-Api-Key` wins — send only one.

### Long-cycle attribution

`GET /admin/v1/accounts` reports effective usage per key and
`cycle_share.unattributed_pct` in percentage points. The latter is the cycle high-water
mark minus the baseline, all effective shares and any pending increase, floored at zero.
A small downward correction can raise the remaining percentage in `/admin/v1/keys/status`
without undoing attribution. The remaining percentage uses the current reading directly.

When a new high arrives before any local usage weights, HTTP headers and SSE or
WebSocket rate-limit events reserve the increase for that attempt alone. Further
increases from the same attempt accumulate. An increase from a different attempt
replaces the reservation and leaves the old amount unattributed. Refused responses,
manual or automatic refreshes, WebSocket handshakes and prewarms have no claim.
Before an SSE or WebSocket replay the router releases the failed attempt's reservation,
even when the retry uses the same account and usage row. At rollover the baseline returns
to zero and the previous cycle's weights and rates expire. After a reset card, local
usage since the reset still counts toward the first observation.

Once local weights exist, the router splits each increase in proportion to those
weights. To estimate how much local usage can explain, it keeps the shortest suffix
of priced steps under 5 points covering at least 5 points. It needs at least three
steps with the lowest rate at least 75% of the highest. The reference is the highest
stable lower rate seen this cycle, computed as `credits / (points + 1)` to allow for
rounding. A preceding step about to leave the suffix counts toward the three-step
minimum if the extended run is stable. The router carries up to one point of rounding
credit across local increases, including when a stream reports quota before usage.
Unassigned growth or an abandoned reservation clears the credit. Without a reference
or with any unpriced usage, the full increase is shared.
For priced usage with a reference, the local share is at most
`carry_pct + weight / ref_slope`. This also applies when a priced completion claims its
own pending increase. In that case the weight counts once in the key's credits and
the router carries only the rounding credit forward.

The usage writer saves cycle baselines, reset markers, settled usage, pending attempt
IDs and amounts, interval weights and their pricing status, recent steps, reference
rate and rounding credit under `cycle_share_state_v2` in `usage.db` (`kv`). Changed checkpoints
commit in the same transaction as each batch of requests or quota observations. Startup
rebuilds missing or partial per-key credit totals (`key_credits`) of checkpoints written by
older versions from retained requests, without changing settled shares. At startup, the
router merges quota observations per window through the checkpoint, so a newer same-plan
5h-only snapshot preserves a still-live long window. It restores the ledger and replays
the remaining quota observations and eligible completions in attempt-time order. At the
checkpoint millisecond, stored request IDs identify completions the ledger already includes.
Replay binds a quota observation only to a matching completed, non-prewarm request row. Old v2
checkpoints with no pending attempt ID leave pending points unattributed and preserve
settled shares and the replay cursor. No SQLite schema change is required.
If the v2 entry is absent, startup reads `cycle_share_baselines_v1` and reconstructs
attribution from the retained observations and completions since each baseline. For accounts
without a checkpoint, startup still restores live windows from `quota_obs`, including
accounts with only a 5h window. Observations from before a successful quota reset or from
a prior plan do not carry forward.

Both live attribution and replay exclude WS prewarm (`generate:false`) from key usage.
HTTP SSE and WS `response.incomplete` contribute only for `reason == "interrupted"` with
valid usage. Native Images attribution requires confirmed image output and downstream
delivery. For Responses, model and tier use the terminal response, then `response.created`,
then the request as a fallback. With `usage.enabled = false`, enforcement and the user share
view still use the in-memory ledger. Each attempt receives a process-local negative ID
in place of the usage row ID. After restart, the first live long-window observation
anchors a new baseline in this mode.

Cycle attribution Credits include estimated weights for unknown models. Summary Credits
count only models with known rates (built-in or configured), so the totals can differ.
Live and replay attribution resolve the weight and included price together. Unknown models use 50/5/200
credits per million uncached input, cached input and output tokens at Standard, ×2.0 at
`PriorityFast` and ×6.0 at `Ultrafast`. `StandardFast` models such as `gpt-6.3-astra` use
twice their included Standard rate for `PriorityFast` and the included Standard rate for
unpublished speeds (for `gpt-6.3-astra`, ⅓× Standard and Flex, ⅔× Fast and ⅓× otherwise).
`StandardOnly` models such as `gpt-6.2-astra-law` keep their own Standard rates at every
speed. An optional `credits.toml` beside `[usage] prices` (default
`~/.ciallopa/credits.toml`; `data/credits.toml` under Docker Compose) can add or override
`[models."<slug>"]` (`input`, `cached`, `output`, optional `speed` preset and explicit
multipliers) and `[aliases]` entries and reloads live on edit, `SIGHUP`, or config reload.
`standard_included` (default 1, greater than 0 and at most 100) scales Standard, Flex and
the preset Fast and Ultrafast multipliers for included usage. Explicit `fast_included`
and `ultrafast_included` values take precedence. Purchased rates are independent.

### External credits

When two instances use the same subscription with separate logs, check that their
cycle dates and starting percentages cover the same usage. In the source drawer, expand
the live long window under **30 天额度周期** and copy **本机**. Use **各用户用量**
for individual local amounts. Enter each amount once under **补录外部点数** on the
destination. For example, to split 6,000 credits between a known user (1,500) and
other clients, enter 1,500 for the user and 4,500 under **其他 / 外部**. Copying **合计**
back would count previous entries twice. Skip traffic already in the destination log.

Each [save](SETTINGS.md#external-credits) replaces the amounts for one active long
cycle. The router reserves pending increases for their original attempts. For the
remaining growth it estimates the external fraction from entered credits and local
weights that have already contributed to a settlement. It uses unattributed growth
first, then reduces local shares proportionally when local credit totals are complete.
Amounts assigned to a key count toward that key's cap, even if the key has made no
local requests. **其他 / 外部** uses no key budget. A change can release a blocked key
or make its next request receive 429.

The adjustment stays fixed as new requests settle. The admin snapshot keeps local
`keys[].credits`, optional `keys[].external_credits` and effective `keys[].used_pct`
separate. `cycle_share.external` holds the entered amounts and `as_of_ms`. The v2
checkpoint restores these values, the adjustment and any saved fit across restart.
Clearing the amounts reveals the original ledger including subsequent local traffic.
Rollover, a successful reset card, a plan change or account removal clears the entry.

For an edited live long window, both quota and open history return `external_credits`
and `total_credits` (local `credits_used` plus the entry). Local request counts, credits,
API cost and purchased-credit amounts stay unchanged. Closed history and summaries
use local records only.

At save time, an aligned observation span of at least 5 points ending below 99.5%
can supply a fixed rate when less than 10% of local usage weight is unpriced. The first
observation must be at or after the router baseline. Divide the aligned local credits
plus the entry by the observed percentage-point increase. The resulting capacity is
100 times that rate, floored at total usage. The estimate has `fallback` confidence,
total usage as its lower bound and no upper bound. Remaining credits follow the
latest percentage less local spending since the last fitted observation, capped by
unused capacity and zero when full. Capacity in USD uses the local paired rate.
Without a saved fit, or if the local unpriced share reaches 10%, the native estimate
applies. When there is no point estimate, total usage supplies a lower bound.

## Config
```toml
[usage]
enabled = true                      # default true
path = "~/.ciallopa/usage.db"       # + -wal / -shm siblings
retention_days = 90                 # 0 = keep forever
queue_size = 8192                   # in-memory records between proxy and writer
batch_size = 256                    # rows per transaction (≈97% of max throughput)
flush_ms = 50                       # max wait before committing a partial batch
```
Set `prices` under `[usage]` to select the local price table (default `~/.ciallopa/prices.toml`).

## Web UI (`/ui`)

See [UI.md](UI.md) for the Chinese management pages and [SETTINGS.md](SETTINGS.md)
for admin permissions and live settings.

## Reset credits (重置卡)
Manual, plus an opt-in per-account automatic use. Nothing else consumes a credit. Integration
tests verify that card-list and quota refreshes never spend a card, including when manual
consumption is enabled. The shared consume path is reached from the admin handler and the
opt-in automatic use.

**快到期时自动使用** (订阅 page, per account, default off; needs `allow_config_write`): when on,
the account's earliest-expiring available card is used once it is within
`[ui] reset_credits_auto_lead_mins` (default 10, 5–1440) of its expiry, so a card is not wasted.
`allow_reset_consume` does not gate it. One background sweep (sleeps ≤ 60 s, first run 20 s after
start) does this: under the same per-account lock as the button it re-lists the account's cards
upstream, re-checks the switch, the account (gone / disabled / needs re-login are skipped) and the
lead time, then calls the same consume path with key label `(auto)`. `nothing_to_reset` gives up on
that card silently; other failures are retried at most 5 times per card, ≥ 60 s apart, never after
the card expires; an unresolved attempt is retried with the same `redeem_request_id` (also after a
restart, from the consume log). Switches are stored in the usage DB (debounced 2 s, flushed on
shutdown); the next scheduled attempt is reported in `auto_next_ms`. Several instances sharing one account are not
coordinated. Recovery and race tests: `crates/server/tests/it/auto_reset.rs`.

Recovery reads each account's recent history using its account ID, independently
of the page's last-20 / global-500 display limits. Automatic attempts persist the known card
expiry before sending, and retain it across retries and restarts. If upstream removes the
card, that saved expiry still schedules cleanup. An automatic pending card whose expiry is
confirmed by the current listing or saved expiry is recorded as `expired` (its upstream
outcome remains unknown) and stops blocking other cards, even before the next card enters
its automatic window.
Expiry itself schedules this locked cleanup; cleanup never spends a card. A pending card
that is still live or has no known expiry remains protected, including after the retry cap.
Schema v18 adds the nullable `credit_expires_ms` field; old records with no known expiry
retain the existing protection rather than inventing a date.
Failed discovery without any known cards retries after 60 s; successful discovery keeps its
15-minute cache lifetime. The configured quota and reset-credit refresh intervals are unchanged.

Retry spacing uses the persisted attempt time, so switching automatic use off/on or
restarting keeps the 60-second interval, the request id and the five-attempt budget.

Upstream (mirrors codex-rs `backend-client/src/client/rate_limit_resets.rs`), per account with
`Authorization: Bearer <access token>`, `ChatGPT-Account-Id`, `User-Agent: codex_cli_rs/<pinned>`,
`originator: codex_cli_rs`:
- `GET {upstream}/wham/rate-limit-reset-credits` (5 s) →
  `{available_count, credits: [{id, reset_type, status, granted_at, expires_at?, title?, description?}]}`
- `POST {upstream}/wham/rate-limit-reset-credits/consume` (10 s), body
  `{redeem_request_id, credit_id?}` → `{code: reset | nothing_to_reset | no_credit | already_redeemed, windows_reset}`

Config (`[ui]`):

| key | default | |
|---|---|---|
| `allow_reset_consume` | `false` | enable the manual consume API + page button (not the automatic use) |
| `reset_credits_refresh_mins` | `0` | background listing refresh (read-only), shortest gap between rounds; `0` = on demand only; 1–60 when on |
| `reset_credits_refresh_max_mins` | `0` | longest gap; each round is drawn at random in [min, max]; `0` = same as min (fixed); else min–60 |
| `quota_refresh_mins` | `0` | background 刷新额度 for accounts with 「自动刷新额度」 on, shortest gap per account; `0` = off; 1–60 when on |
| `quota_refresh_max_mins` | `0` | longest gap; each account draws its own next time in [min, max]; `0` = same as min (fixed); else min–60 |
| `reset_credits_auto_lead_mins` | `10` | 快到期时自动使用: minutes before expiry (5–1440) |

A config with only `*_mins` (v0.2.1 and earlier) loads as a fixed interval. `*_max_mins` below
`*_mins`, or either outside 1–60, is a configuration error. The settings page shows each range
as a switch plus 最短–最长 and fills 5–10 when switched on.

API (client key):
- `GET /usage/v1/reset-credits` → `{consume_enabled, can_consume, is_admin, refresh_mins, refresh_max_mins, quota_refresh_mins, quota_refresh_max_mins, accounts: [{account, email,
  disabled, reset_credits: {fetched_ms, available_count, credits, nearest_expires_at, error,
  error_ms, usage_available_count, allowed, limit_reached, usage_observed_ms, usage_error,
  usage_error_ms, usage_consecutive_failures} | null, auto, auto_next_ms, quota_auto}], attempts: [last 20
  consume attempts]}`. A failed `/wham/usage` fetch preserves the last successful observation
  and its timestamp, records the error kind and optional HTTP status, and increments the
  consecutive failure count. The next success clears the error and resets the count.
  This includes manual, scheduled and post-consumption fetches. The card listing remains
  authoritative for consumption. The 账号 page shows
  the newer of the two counts and 「已达额度上限」 until a newer quota observation replaces it. Cache is in memory (re-fetched
  after restart); `nearest_expires_at` = earliest expiry among `status == "available"`.
  `can_consume` = consume switch on **and** the calling key is admin (the page shows the button
  only then).
- `POST /usage/v1/reset-credits/refresh` — admin-only, JSON + same-origin (optional `{"account": "<id>"}`) → same body.
- `POST /admin/v1/accounts/{id}/quota-refresh/auto` — `{"enabled": true|false}` (needs `allow_config_write` and `[usage]`); per-account 「自动刷新额度」.
- `POST /admin/v1/accounts/{id}/reset-credits/consume` — `{"confirm": "<id>", "credit_id"?,
  "redeem_request_id"?}`. Guards: switch off → 403; key only via header (middleware), JSON
  content type (browser cross-origin forms cannot send it without a CORS preflight, which is
  never granted), a cross-site `Origin` / `Sec-Fetch-Site` → 403 (cookies such as Cloudflare
  Access's `CF_Authorization` are ignored, see [SETTINGS.md](SETTINGS.md)), `confirm` must equal the path id → 400, unknown
  account → 404, usage log disabled → 503. One consume per account at a time.
  Response: `{account, redeem_request_id, reused_redeem_request_id, attempt, status, code,
  windows_reset, reset_credits, rate_limit?}`; after `reset` the listing is re-fetched and
  `/wham/usage` `rate_limit` is returned (quota cards update on the next proxied response).
  A `reset` clears the account's usage-limit cooldowns. Per-model rate-limit and capacity
  cooldowns and other cooldowns (401/403, 402, 404, 5xx, overload) stay. The response then
  carries `cooldown_cleared` (`true` if a live usage-limit cooldown was dropped).
  A successful 刷新额度 with `allowed && !limit_reached` clears the same cooldowns
  without consuming a card.
  Also per account `auto` (switch) and `auto_next_ms` (next planned automatic use or `null`), and
  top level `auto_lead_mins`, `auto_available` (usage DB present).
- `POST /admin/v1/accounts/{id}/reset-credits/auto` (admin key, `allow_config_write`, same-origin
  JSON) `{"enabled": bool}` → `{account, auto, changed}`.

Idempotency: every attempt is a row in `reset_consume` (schema v6) with status `pending` →
`done` (any of the 4 codes) / `failed` (definitive 4xx) / `superseded` / `expired` (automatic card
expiry confirmed, upstream outcome still unknown). Unknown outcome (timeout,
transport error, 5xx, 408/429, unparseable 2xx) stays `pending`; the next consume for the same
account + `credit_id` within 24 h reuses that `redeem_request_id` (upstream answers
`already_redeemed` if the first one went through). A new id is minted only after a definitive
answer.

After `already_redeemed`, one read-only usage query checks whether quota has recovered. Only
an explicit `allowed: true` and `limit_reached: false` clears the old usage-limit cooldown; the
receipt itself never triggers another reset.

## Client fingerprint for internal requests
ciallopa's own upstream calls (token refresh / code exchange / device login, `/wham/usage`,
reset-credit list / consume) send the `User-Agent` + `originator` of the **latest Codex client
seen** on an authenticated forwarded request (HTTP or WS handshake), instead of a fixed value.
Forwarded requests themselves are never changed.

- Accepted only as a matching pair, as built by codex-rs `get_codex_user_agent()`:
  `originator` ∈ {`codex_cli_rs`, `codex-tui`} and UA = `{originator}/{MAJOR.MINOR.PATCH[-pre]}…`
  (printable ASCII, ≤ 512 bytes, not `0.0.0`). curl, browsers, third-party clients,
  `codex_exec`, IDE/desktop originators and unauthenticated requests are ignored.
- Latest valid one wins (one global value). Persisted in the usage DB (`kv`, schema v8) or, with
  `[usage] enabled = false`, `client_fingerprint.json` next to the usage path; re-validated on
  restore. The fallback uses `codex_cli_rs/0.179.0` + `codex_cli_rs`.
- `GET /usage/v1/client-fingerprint` → `{user_agent, originator, source: learned|default,
  learned_at_ms, key}` (key = client key label).

## Infrastructure cookies (`[upstream_opts] cloudflare_cookies`, default off)

Official Codex keeps a jar of Cloudflare service cookies plus the `__oailb` routing cookie for
ChatGPT hosts and replays them on HTTP and WebSocket requests. With `cloudflare_cookies = true`
ciallopa does the same, but with **one in-memory jar per account** (attached to the account's own
connection pool, dropped when the account disappears) so these cookies never link accounts.

- Stored names: `__cf_bm`, `__cflb`, `__cfruid`, `__cfseq`, `__cfwaitingroom`, `__oailb`,
  `_cfuvid`, `cf_clearance`, `cf_ob_info`, `cf_use_ob`, `cf_chl_*`. Everything else
  (session/auth/account cookies) is discarded.
- Only `https` ChatGPT hosts (`chatgpt.com`, `*.chatgpt.com`, `chat.openai.com`,
  `chatgpt-staging.com`, `*.chatgpt-staging.com`); `wss` shares the https scope. Domain, path,
  `Max-Age`/`Expires` are honoured (reqwest cookie jar). Nothing is persisted to disk.
- Sources: forwarded HTTP responses, WS handshake responses (including rejected upgrades), and
  internal requests (reset credits). Token refresh goes to `auth.openai.com` and never carries
  cookies.
- Always, regardless of the flag: the client's `Cookie` header is never forwarded upstream and
  upstream `Set-Cookie` is never returned to clients.

## Egress address family (`ipv6`, default off)
- `ipv6 = false`: direct connections (Codex HTTP and WebSocket traffic, token refresh, usage
  polling, login, the proxy test) and connections to the proxy host use IPv4
  addresses only; no IPv6 connection is attempted. A host with only IPv6 addresses (or an IPv6
  literal upstream / proxy address) then fails to connect.
- `ipv6 = true`: IPv6 and IPv4 are both used, with Happy Eyeballs:
  - WebSocket dialer: addresses interleaved IPv6-first; a new attempt starts every 250 ms or as
    soon as the previous one fails; the first connection wins, the others are dropped; when all
    fail, one error lists every address.
  - HTTP (reqwest / hyper-util connector): the family of the first resolved address is tried
    first and the other family starts after 300 ms (hyper-util's fixed delay; reqwest does not
    expose it).
- With a proxy, the setting only affects reaching the proxy host; the proxy resolves the target
  names (`socks5h`, HTTP `CONNECT`) and picks the address family itself.

## Graceful shutdown
On SIGTERM / Ctrl-C the listener stops accepting and new forwarding admission closes.
HTTP/SSE and active WebSocket turns get `shutdown_drain_secs` (default 5 s, 0–60) to finish.
An idle WebSocket closes normally (1000); an active one closes normally after its current turn,
allowing the client to reconnect. At the deadline, or on a second stop signal, remaining work is
cancelled. A Responses SSE stream or WS turn first receives everything upstream already
delivered (at most 0.5 s), then a retryable `response.failed` (`gateway_restarting`,
`error.headers.retry-after: 2`), then the end of the body or a 1001 close; Codex replays the
turn after 2 s. A WS turn sent while draining gets the same event. Other HTTP bodies may be
truncated. Unfinished tracked work records `shutdown` / `local`, rather than a client
cancellation. A keep-alive HTTP request admitted while draining gets 503 `shutdown` with
`Retry-After: 2`.

The process then allows up to 3 s for closing, 5 s for the final usage/fingerprint flush and
2 s for runtime shutdown. Queued records are best effort within those bounds; a blocked disk
write or forced kill can prevent persistence. With the default drain the application budget is
about 15 s, within the packaged 20 s Docker/systemd stop timeout; a longer drain needs a stop
timeout of at least `shutdown_drain_secs` + 15 s. See [DEPLOYMENT.md](DEPLOYMENT.md) for traffic draining and
replacement limits.

## Disk writes

ciallopa batches or rate-limits anything that can hit the disk under normal traffic (same idea as
Redis `save <seconds> <changes>`, Grafana settings debounce, or a single coalescing writer
thread):

| Path | Policy |
|---|---|
| Usage SQLite (`[usage]`) | The writer batches up to `batch_size` rows or `flush_ms` and updates hourly aggregates in the same transaction. |
| Learned client fingerprint | One background writer; coalesces to the latest UA/originator; saves on change, at most once per 60 s, and at most hourly for an unchanged pair. Request path never blocks on I/O. Flushed on graceful shutdown. |
| Auth files (`auth_dir`) | Only on login / import / token refresh / admin account edits — never per forward. |
| Config write-back + `.bak` | Only on an explicit admin save. |

Anything that would thrash the disk per request is a bug; prefer in-memory + a single coalescing
writer (see `ciallopa_core::fingerprint`).

## Gateway observation

An optional `request_obs` row shares the request ID. It retains `prep_ms`, `cred_ms`,
`hold_ms`, `headers_at_ms`, `send_to_headers_ms`, `response_id`, `up_req_id` (returned as
`upstream_request_id`) and `down_incomplete`. Missing values are null. See
[request phase timings](METRICS.md#请求阶段耗时) for the measurement boundaries.
