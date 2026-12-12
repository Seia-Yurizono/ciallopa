# Usage log (per-request records)

Status: implemented on branch `usage-log` (crate `crates/usage`). Benchmarks with fake data:
`crates/usage/examples/usage_bench.rs`.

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
- SQLite via `rusqlite 0.39` (bundled SQLite, `libsqlite3-sys 0.37.0` = same as codex-rs).
  Not on the network path; `scripts/lock-check.sh` allowlists only `rusqlite` and its pure-Rust
  helpers, the TLS/h2/WS stack is unchanged.
- PRAGMAs: `journal_mode=WAL`, `synchronous=NORMAL` (no fsync per commit; a power loss can
  lose recent committed rows while SQLite maintains transaction consistency), `busy_timeout=5s`.
  File mode 0600.
- Graceful shutdown (Ctrl-C / SIGTERM) attempts to drain the queue (`Recorder::shutdown`)
  within the process's final flush budget; see the shutdown limits below.

### Images lifecycle and limits of its metrics

Images calls retain one tracker through response-body completion, failure or cancellation;
receiving HTTP headers alone is not success. Streaming paths use the existing producer-end
duration (upstream body read and channel sends), not a measurement of the client's final TCP
acknowledgment. Buffered wrapped JSON retains its tracker in the response Body. Ordinary
non-stream Responses likewise become complete only after upstream body EOF.

Images records keep the requested/default image model, chosen account, retries and attempt
chain. `transport` follows the actual client reply (SSE or HTTP). The Responses wrapper records
reported token fields and resolved response model/tier once image output is confirmed. The same
completion can then contribute to live key quota shares and startup replay. Missing image output
leaves a failure with no attributed usage. Image counts and payload sizes do not supply token
values, and the wrapper leaves TTFT unset.

Direct `/codex/images/*` replies are byte passthrough with HTTP status, idle-timeout and body
transport-error accounting. Their successful SSE payload is **not** parsed as Responses:
an `image_generation.completed` stream is never given a fabricated `response.failed` suffix.
When usage is enabled, complete `event: error` or top-level JSON `type: "error"` events in an
explicit SSE reply record the event's own code (as for an in-stream error, below; else
`upstream_error_event`) / `stream`, preserving HTTP 200 and upstream
request metadata. They do not trigger replay/cooldown or finalize the record before the Body
ends. Observation keeps at most 64 KiB per event, skips oversized events to their real delimiter,
then resumes; bytes are forwarded immediately. Nested fields and literal error text do not count.
Unknown event schemas, oversized errors and non-SSE JSON remain outside this observation contract;
a complete transfer is not a claim that every Images event schema has been semantically validated.

The Responses wrapper already knows the events it consumes. It records explicit failure,
missing image output (`image_output_missing`), a clean EOF before the terminal event
(`stream_truncated` / `stream`) and a body read error (`stream_read_error` / `network`), and emits
an error event for a truncated wrapped stream. Cancellation before headers keeps status 0
with `client_closed`; forced shutdown is `shutdown` / `local` (503 before headers, otherwise
the status already sent). These changes do not rewrite historical Images records that were
previously finalized at headers. A non-stream wrapped request whose upstream stream breaks or ends early
gets 502 (504 only for `idle_timeout`).

## Fields
| column | meaning |
|---|---|
| `id` | request id = `start_ms << 20 \| seq` — unique, time-ordered, the rowid. API shows it as 16 hex chars. Duplicate ids are ignored (`INSERT OR IGNORE`). |
| `attempt_at_ms` | v24, exact upstream attempt start (Unix ms) for cycle-share replay. A replayed WS turn uses the start of the frame send on the new connection. NULL on legacy rows and requests with no recorded attempt. |
| `account` / `first_account` | final selected account; first selected account only when failover changed it. HTTP and initial WS handshake cancellation before headers retain the selected candidate, even if credential acquisition or the network attempt has not completed; null when none was selected. Successful WS handshakes add no separate business row |
| `model`, `effort` | from body / `response.create` (`reasoning.effort`) |
| `transport` | 1 sse, 2 ws, 3 http (ordinary JSON/non-stream; Images follows its actual reply) |
| `endpoint` | `responses`, `compact`, `images`, `prewarm` (Codex WS `response.create` with `generate:false`). The panel shows prewarm greyed with a 预热 badge. For prewarm summary filters, see [API](#api-behind-the-same-client-key). |
| `status` | recorded HTTP response status (WS turn: 200 or the status of a local error frame); 0 when no status was recorded, such as cancellation before response headers. UI shows “–” / “未记录 HTTP 状态” for 0 |
| `error` | error code, NULL = ok. Upstream HTTP errors keep the upstream's own `error.code` / `error.type` (e.g. `server_is_overloaded`, `invalid_prompt`, `usage_limit_reached`), else `http_<status>`. Local / network / stream codes: see [Error sources](#error-sources). |
| `err_source` | v9: `client`, `local`, `network`, `upstream` or `stream` (NULL = ok) |
| `up_status` | v9: last upstream HTTP status of the request; differs from `status` when the client got a local error (e.g. upstream 503 then no account left) |
| `retries` | pre-first-byte retries (transport / 408 / 5xx) |
| `switches` | account switches (401/402/403/404/429 failover, quota-before-output replay) |
| `ttft_ms` | Tracker start → first event carrying model output: any `*.delta` (output text, reasoning summary/text, tool-call arguments) or `response.output_item.done`. `response.created`, `in_progress`, `output_item.added`, `codex.*` / `responsesapi.*` metadata and rate-limit frames are not output. Same event rule for SSE and WS. Non-stream: → response headers |
| `duration_ms` | Tracker start → end of body / stream / turn |
| `in_tok`, `out_tok`, `cached_tok`, `reasoning_tok` | from `response.usage` or `response.tool_usage.image_gen` when the token fields are supplied |
| `cw_tok` | `input_tokens_details.cache_write_tokens` (part of `in_tok`) |
| `tier` | `service_tier` actually served: terminal event's `response.service_tier` (wins), else `response.created`'s, else the request body's; `auto` from a response is ignored (`priority` = Fast mode, `flex`, `default`/`auto` = standard). Pricing uses this. |
| `req_tier` | v5: request body's `service_tier` (`fast` stored as `priority`), kept even when downgraded |
| `resp_model`, `resp_effort` | v5: `response.model` / `response.reasoning.effort` (terminal event wins over `response.created`; SSE and WS) |
| `incomplete` | `response.incomplete` reason (`incomplete_details.reason`, else `unknown`). Passed through untouched, tokens recorded, **not** an error and never a cooldown (Codex treats it as a terminal turn and still counts its tokens). `interrupted` is a normal end (outcome `completed`, shown as `interrupted`); `content_filter` is its own 未完成 cause; any other reason is 上游截断, shown as `incomplete_<reason>`. On the images wrapper an incomplete response without an image is a failure (`content_filter` or `incomplete_<reason>`, 502) |
| `thread`, `turn` | Codex thread / turn id from the `thread-id` header, `x-codex-turn-metadata` (JSON `thread_id`, `turn_id`) or body `client_metadata` (WS `response.create`). Stored for a future authoritative cost lookup; nothing queries upstream yet. Values > 128 chars are ignored. |
| `key` | **label** of the client key that made the request (`[[api_keys]] label`, or `key-<sha256[..8]>` for plain keys). The raw key is never stored. |
| `instance` | `instance_id` of the ciallopa that wrote the row (default: hostname) |
| `plan`, `p_pct`, `p_reset`, `s_pct`, `s_reset` | upstream quota snapshot for the recorded attempt. HTTP uses response headers and can update them from SSE `codex.rate_limits` events. WS turns use `codex.rate_limits` frames. Successful WS handshakes can write a separate `quota_obs` row. A window without `window-minutes` whose reset is "now" (free plan's empty secondary) is treated as absent. |
Timing starts at different points: Responses excludes Body reading and the initial JSON
inspection; Images excludes Body extraction but includes subsequent parsing; WS starts at
the turn, while a failed WS handshake includes its credential/connect/retry wait. These
are not uniform full-ingress latency measurements. Legacy per-record `tps` is computed at query time as
`1000 × out_tok / (duration_ms − (ttft_ms or 0))`, in token/s; nonpositive output or generation
time gives null. The current UI uses the stricter `generation_tps` sample rules described in
[METRICS.md](METRICS.md), not an average of this legacy row value.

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

Every recorded code is listed once in `crates/forward/src/codes.rs` (local codes, upstream
codes the panel explains, legacy codes). The panel shows the English code as the primary text
with its Chinese label beside it (row, detail and group lists); a test keeps the labels and that
list 1:1, so an unknown upstream code is shown verbatim without a label.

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
sees 429 `api_key_spend_limit_exceeded` without retry advice. The request detail links to
`/ui/keys`, where admins can inspect or change the share. Query
`/usage/v1/summary?group=key&error=key_account_cap&exclude_prewarm=false` for per-key block
counts including WS prewarm.

Panel labels: `quota` 额度用尽, `rate_limit` 限流, `request` 请求内容, `upstream` 上游错误, `network` 网络,
`stream` 流中断, `local` 本地, `other` 其他. `first_quota_reset` is shown as 额度用尽 like the
other quota codes; the code itself stays in the record.

Rates (business requests: prewarm, and nothing else, is left out of the denominator):
- **failure rate** (`failures / count`): every failure class; cancellations, unknown outcomes and
  refusals are not failures. Refusals are not requests at all (no row in `requests`), so they
  are in neither side and are reported apart (`refusals`).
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

Successful `/models` responses are buffered under an 8 MiB / 10-second bound, then cached for
five minutes (at most 64 query variants and 16 MiB total body bytes). Incomplete catalogs return 502/504 and are never cached.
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
| 401 after one token refresh, 403 (not a Cloudflare page, see below) | 30 min | account |
| Usage-limit 429 | from the body (`resets_at` / `resets_in_seconds`) or `Retry-After` | account |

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

A real 403 from the upstream (JSON error body) keeps the 30 min account cooldown above.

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
- `/ui`: the error column shows a colored source badge (`客户端` / `ciallopa` / `网络` /
  `上游 <status>` / `流内`) and the code; the status column shows `502←上游 503` when the client
  status differs from the last upstream one. The status chip is green for a 2xx success, amber
  for 429, orange-red for other 4xx failures and red with an outline for 5xx; cancelled,
  unknown-outcome and prewarm rows stay neutral (the code and its tooltip carry the meaning,
  colour only reinforces it). Filters: problem chips and causes (see *Request problems*), account,
  model and key; source, code, errors only and retried/switched only under 更多. Clicking a row
  opens the detail panel with a 结论 block, the attempt timeline, upstream request id, headers
  and body (copy button).
- `GET /usage/v1/records` filters: `source=upstream,network` (comma list), `error=<code>`,
  `retried=1`.

## Schema
```sql
CREATE TABLE labels(id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE);  -- interned strings
CREATE TABLE threads(id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE); -- v16, session ids
CREATE TABLE requests(
  id INTEGER PRIMARY KEY, account INTEGER, first_account INTEGER, model INTEGER, effort INTEGER,
  transport INTEGER NOT NULL, endpoint INTEGER, status INTEGER NOT NULL, error INTEGER,
  retries INTEGER NOT NULL, switches INTEGER NOT NULL, ttft_ms INTEGER, duration_ms INTEGER NOT NULL,
  in_tok INTEGER, out_tok INTEGER, cached_tok INTEGER, reasoning_tok INTEGER,
  key INTEGER, instance INTEGER, plan INTEGER,                -- labels.id
  p_pct REAL, p_reset INTEGER, s_pct REAL, s_reset INTEGER,
  tier INTEGER, cw_tok INTEGER, thread INTEGER, turn TEXT,    -- v3
  req_tier INTEGER, resp_model INTEGER, resp_effort INTEGER,  -- v5
  incomplete INTEGER,                                         -- v7
  err_source INTEGER, up_status INTEGER,                      -- v9
  attempt_at_ms INTEGER);                                     -- v24
CREATE INDEX requests_thread ON requests(thread) WHERE thread IS NOT NULL;
CREATE INDEX requests_account ON requests(account); -- v17; rowid already carries id
-- quota changes from requests, plus standalone observations
CREATE TABLE quota_obs(id INTEGER PRIMARY KEY, account INTEGER NOT NULL, instance INTEGER,
  plan INTEGER, p_pct REAL, p_reset INTEGER, p_win INTEGER, s_pct REAL, s_reset INTEGER, s_win INTEGER,
  cards INTEGER,                                  -- v15, available reset-card count when known
  cr_flags INTEGER, cr_balance REAL,              -- v19, 点数: 1 has, 2 unlimited, 4 overage reached, 8 spend control
  attempt_at_ms INTEGER);                        -- v24
CREATE INDEX quota_obs_account ON quota_obs(account, id);
-- v15: reset events and per-cycle capacity / API-cost estimates
CREATE TABLE quota_reset_events (
  id INTEGER PRIMARY KEY AUTOINCREMENT, account INTEGER NOT NULL, window TEXT NOT NULL,
  kind TEXT NOT NULL, at_ms INTEGER NOT NULL, obs_id INTEGER NOT NULL,
  prev_pct REAL, next_pct REAL, prev_reset INTEGER, next_reset INTEGER,
  prev_cards INTEGER, next_cards INTEGER, card_source TEXT, cycle_id INTEGER,
  UNIQUE(account, window, obs_id));
CREATE INDEX quota_reset_events_acct ON quota_reset_events(account, at_ms);
CREATE TABLE quota_cycle_estimates (
  id INTEGER PRIMARY KEY AUTOINCREMENT, account INTEGER NOT NULL, window TEXT NOT NULL,
  started_ms INTEGER NOT NULL, ended_ms INTEGER NOT NULL, ended_obs_id INTEGER NOT NULL,
  cycle_reset_at INTEGER, close_kind TEXT NOT NULL,
  capacity_credits REAL, capacity_lo REAL, capacity_hi REAL, delta_pct REAL,
  credits_used REAL, api_cost_usd REAL, requests INTEGER, snapshots INTEGER, -- api_cost_usd: 额度 only (v20)
  coverage_gap INTEGER NOT NULL DEFAULT 0, confidence TEXT NOT NULL, card_source TEXT,
  over_credits REAL, over_api_usd REAL,           -- v19, 点数 spent after the window was full
  UNIQUE(account, window, ended_obs_id));
CREATE INDEX quota_cycle_estimates_acct ON quota_cycle_estimates(account, ended_ms);
-- v19: manual estimate resets (soft; undo = undone_ms), grp shared by an "all windows" reset
CREATE TABLE quota_est_epochs(id INTEGER PRIMARY KEY AUTOINCREMENT, grp INTEGER NOT NULL,
  account INTEGER NOT NULL, window TEXT NOT NULL, from_id INTEGER NOT NULL,
  created_ms INTEGER NOT NULL, by_key TEXT, undone_ms INTEGER);
-- failed requests, plus retried / switched successes; id = requests.id
CREATE TABLE error_detail(id INTEGER PRIMARY KEY, message TEXT, body TEXT,
  body_len INTEGER NOT NULL, truncated INTEGER NOT NULL, headers TEXT NOT NULL,
  up_req_id TEXT, attempts TEXT);                             -- v9
-- v10: requests refused by a local limit, one row per minute and group (label columns: labels.id or 0)
CREATE TABLE refusals(minute INTEGER NOT NULL, reason INTEGER NOT NULL, transport INTEGER NOT NULL,
  key INTEGER NOT NULL, route INTEGER NOT NULL, ua INTEGER NOT NULL, model INTEGER NOT NULL,
  account INTEGER NOT NULL, instance INTEGER NOT NULL, lim INTEGER NOT NULL,
  count INTEGER NOT NULL, first_ms INTEGER NOT NULL, last_ms INTEGER NOT NULL,
  max_inflight INTEGER NOT NULL, max_ws INTEGER NOT NULL, max_buffered INTEGER NOT NULL,
  max_bytes INTEGER, sum_bytes INTEGER,
  PRIMARY KEY(minute, reason, transport, key, route, ua, model, account, instance, lim));
-- v11: process occupancy, one row per minute and instance (labels.id or 0)
CREATE TABLE occupancy(minute INTEGER NOT NULL, instance INTEGER NOT NULL, samples INTEGER NOT NULL,
  inflight_sum INTEGER NOT NULL, inflight_peak INTEGER NOT NULL, ws_sum INTEGER NOT NULL,
  ws_peak INTEGER NOT NULL, buffered_sum INTEGER NOT NULL, buffered_peak INTEGER NOT NULL,
  lim_inflight INTEGER NOT NULL, lim_ws INTEGER NOT NULL, lim_buffered INTEGER NOT NULL,
  PRIMARY KEY(minute, instance));
```
- Schema is at `user_version = 24`. Opening an older file upgrades it in place. v24 adds
  nullable `attempt_at_ms` to `requests` and `quota_obs` for HTTP, Images and WS attempts,
  WS upgrade observations and manual or automatic `/wham/usage` syncs. For legacy NULL
  rows, cycle-share replay estimates send time from the id's start time plus the recorded
  send offset or preparation time when available. Standalone legacy observations use the
  time in their id.
- Request-linked `quota_obs` rows are written when quota changes (for example, used %, window
  length or plan changes, or a reset time moves by more than 120 s). WS upgrade observations
  and `/wham/usage` snapshots have their own rows. Within an attempt, partial quota updates
  for the same plan preserve live windows from earlier observations. On an account switch,
  including a WS redial or an HTTP SSE prelude switch, the tracker clears the old quota
  snapshot and provisional model/tier so they cannot be written under the replacement account.
  Purge keeps each account's latest row.
- `requests_thread(thread) WHERE thread IS NOT NULL` serves session views; the
  `requests_account(account)` index keeps quota/cycle scans proportional to one account,
  including request-id ranges and ordering through the implicit rowid.
  Time ranges and retention still use the ordered request id. Other strings live in `labels`;
  sessions live in `threads`. Retention removes orphan dictionary entries after the final chunk.
  The writer caches at most 10,000 labels and does not cache session names.
- Usage reads share four reusable read-only connections. Each call uses one transaction;
  records/counts and current/previous summaries with refusals each share one snapshot.
  Excess queries wait for a read permit. Reset writes and synchronous startup/shutdown KV calls
  use separate non-migrating write connections; async KV reads can use the read pool.

## Refusals (local limits)
Capacity refusals at admission are counted in memory and merged into `refusals`, one
row per minute and group.

- `reason`: `inflight` (`max_inflight_requests`, 503 `gateway_busy`; over `ws` a refused turn, not a handshake), `ws` (WebSocket connection
  cap), `body` (buffered request body budget), `ws_msg` (buffered WebSocket message budget).
- Group: reason, transport (`http`/`ws`), client key, route (client path without query, ids
  collapsed), User-Agent, instance, limit in effect, and model/account (known only for WebSocket turns: `ws_msg`, and `inflight` over `ws`).
- Per row: `count`, `first_ms`/`last_ms`, and the highest occupancy seen at a refusal
  (`max_inflight`, `max_ws`, `max_buffered`), plus `max_bytes`/`sum_bytes` for body kinds. This is
  the context needed to tune a limit: a refusal at `64 / 64` means 64 HTTP requests and running
  WS turns at once (idle WebSockets hold no inflight slot; they count only in `max_ws`).
- The usage writer flushes the counters every 5 s, at shutdown and on an explicit flush; a
  failed write keeps the counters for the next flush. Rows follow `retention_days` like requests.
  With `[usage] enabled = false` nothing is stored; the process-lifetime counters in
  `GET /admin/v1/config` → `runtime.rejected_by` still work.
- Refusals while draining (shutdown) are not counted: the client is told to retry elsewhere.
- Exempt from the inflight cap (GET only): `/v1/models`, `/backend-api/codex/models`,
  `/backend-api/wham/usage`, `/api/codex/usage`. They are cheap and Codex polls them; refusing
  them made the client look broken while the cap was full.
- Logs: at most one WARN per reason per minute, carrying `refused=<n>` (refusals since the
  previous line). Counting log lines (`grep -c`) therefore undercounts; sum `refused` or use the API.

## Occupancy history
How full the local limits were over time, so a limit can be tuned from history rather than
from the moment of a refusal:
- About once a second the process samples the counters behind `max_inflight_requests` (HTTP
  requests plus running WebSocket turns), `ws_max_connections` and `max_buffered_body_mb`, plus
  the **exact peak since the previous sample** (tracked on every increment, so a burst that
  starts and ends between two samples still shows), and the limits in effect.
- Samples are summed in memory per minute (atomic reads plus a short mutex; no I/O on the
  proxy path). The usage writer stores each minute once it is complete, so about one write
  per minute and instance; shutdown and an explicit flush also store the current minute
  (later samples merge into the same row). Memory holds at most a day of unstored minutes.
- Per row: `samples` (≈ seconds the process ran in that minute), sums for averages
  (`*_sum / samples`), exact peaks, and the latest limits (`0` = unlimited). Several
  instances sharing one database each write their own rows.
- Rows follow `retention_days`. With `[usage] enabled = false` nothing is sampled.

## Retention
- `retention_days` (default 90; `0` = keep forever, no purge at all). Error details follow the
  same cutoff. The writer purges at startup and then hourly, in
  chunks of 20 000 rows per transaction (~20 ms each) so a large backlog never stalls inserts.
- Freed pages are reused; the file does not shrink (no VACUUM). Steady-state size ≈
  rows-per-retention-window × 51 B.
- **No hourly rollup** (decision from the benchmark): a 30-day summary over 1M rows takes
  ~0.4 s, 24 h over 10M rows ~0.13 s. Revisit (hourly rollup with histogram buckets) only if
  real data exceeds ~5M rows per retention window.

## Failure modes
| failure | effect |
|---|---|
| queue full (writer slow / disk stall / DB locked) | records dropped, `dropped` counter, warn log at powers of two; no request latency change (measured) |
| DB locked > 5 s (external writer) | that batch fails, `write_errors += rows`, writer continues |
| DB cannot be opened at startup | warning, usage log disabled, proxy runs normally |
| kill -9 / crash | committed rows survive; WAL replayed on next open; `integrity_check` ok (20/20 runs) |
| client disconnects mid-stream | dropping the downstream Body cancels its producer, including while the upstream is silent; before a terminal event it records `client_closed` (source `client`), after it the completed result is retained |

## API (behind the same client key)
Scope filters: `account=`, `model=`, `key=<label>`, `instance=`. `account` remains an exact,
case-sensitive account match: a live account id or its `acct_…` alias. `model`, key **label**
(not the secret key), and `instance` match literal substrings after Unicode lowercase
conversion, like the dashboard suggestions (`toLowerCase().includes()`). All supplied conditions are ANDed. Selecting a complete name
still means contains: `model=gpt-5.6-terra` also matches `gpt-5.6-terra-plus`.

Account ids in usage answers (records, record metadata and detail attempts, summary groups,
quota and quota history) are revealed to admin keys only: an admin key gets the live account
id, any other key gets the stored `acct_…` alias (no email), and may pass that alias back as
`account=`.

The same scope applies to records/counts, summary totals/groups/trend buckets, and key/instance
refusal totals/rows/buckets. Occupancy history uses the same instance matching; account/model
filters do not apply to refusals or occupancy. Thread-id resolution and exact internal label
lookups are unchanged.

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
  summary's `count` and `failures`. The dashboard sends `1` unless 「含预热」 is ticked.
  `GET /admin/v1/accounts` excludes prewarm rows from `usage_24h` by default.
  Pass `?include_prewarm=1` to include their tokens and cost.
- `GET /usage/v1/scope-values` → `{"model":[…],"key":[…],"instance":[…],"rows_scanned_max":200000,"cache_secs":60}`;
  each entry is `{"value","count","last_ms"}`, most used first, then most recent, at most 50 per
  field. Computed from the newest 200 000 rows (within retention) and cached 60 s; configured key
  labels and this `instance_id` without traffic are appended with `"configured":true`. Feeds the
  筛选范围 suggestions; free text is still accepted.
- `GET /usage/v1/records?limit=100&before=<ms>&since=<ms>&errors=1&<filters>`
  → `{"records":[…],"total":…, "next_before_id":…}` newest first (limit ≤ 1000).
  Use `before_id=<16-hex-id>` for exclusive ID pagination; it takes precedence over legacy offset.
  `before`/`since` remain time filters. Rows default to all records including prewarm;
  `exclude_prewarm=1` limits both rows and total to business requests, matching `summary.count`
  within the same scope. Other request filters still intersect. Rows include
  `key`, `instance`, `plan`, `primary_used_pct`, `primary_reset_at`, `secondary_*`,
  `cache_write_tokens`, `service_tier`, `requested_service_tier`, `response_model`, `response_effort`, `incomplete`,
  `model_mismatch` (null = no response model; false = same ignoring case and a `-YYYY-MM-DD` snapshot
  suffix; true = different), `thread_id`, `turn_id`, `cost_usd`, `price_status`
  (`ok` | `unknown_price` | `no_tokens`), `has_detail`, `failure_class` (null unless the row is a
  failure). `failure_class=<class>` keeps only failures of that class (implies `outcome=failed`;
  another `outcome` matches nothing; an unknown class → 400). Each row also has `problem`
  (`error` | `unfinished` | null), `cause`, `upstream_fault`, `rescued` and `next` (see
  *Request problems*). `problem=all|error|upstream|unfinished` with an optional
  `cause=<cause>` filters by those buckets (`problem=refused`, an unknown value or a cause
  without a problem → 400; refusals are in `/usage/v1/refusals?reason=`).
  `thread=<id>` keeps one Codex session (thread id): the full id, or a fragment of at least 8
  chars of `[A-Za-z0-9-]` found anywhere in the id (ASCII case-insensitive; a leading `…` is
  ignored). It composes with the time range and every other filter. The reply then carries
  `"thread"`: the resolved full id (the input itself when no session has it, which matches
  nothing). A fragment shared by several sessions → 400; UUIDv7 ids of one minute share their
  leading chars, so prefer the tail.
- `GET /usage/v1/records/counts?<same filters>` → `{all, error, upstream, unfinished, refused,
  causes:{error:{quota, rate_limit, request, upstream, network, gateway, stream}, upstream:{unrescued,
  rescued}, unfinished:{client_closed, reconnect, truncated, content_filter, unconfirmed}, refused:{inflight, ws, body,
  ws_msg}}}`. `problem`, `cause` and paging are ignored. `refused` (and `causes.refused`)
  covers the same range, key and instance from the refusals table, and is null when an
  account, model, `thread` or another request-only filter is set.
- `GET /usage/v1/records/{request_id}` → `{record: …}` for a preserved success, failure or prewarm.
  It does not require captured error detail. Returns 404 if the record is absent and 400 for an invalid ID.
- `GET /usage/v1/records/{request_id}/detail` → `{request_id, ts_ms, message, body, body_len,
  truncated, headers:{…}}` (404 if none, 400 if the id is not 16 hex chars). See *Error details*.
- `GET /usage/v1/records/{request_id}/observation` → `{request_id, ts_ms, up_first_text_ms, …}`
  (404 if none, 400 for an invalid id). See *Gateway downstream observation*.
- `GET /usage/v1/summary?range=24h&group=key,instance&<filters>` (or `7d`, `30m`, …; or
  `from=<ms>&to=<ms>`). `group` = comma list of `account,model,key,instance,effort,transport,endpoint,tier,response_model,error,err_source`
  (default `account,model`; unknown → 400)
  → `{"summary":{"group_by":[…],"total":{…},"groups":[{group:{key:…,instance:…}, count, errors, error_rate,
  failures, failure_classes:{quota, rate_limit, …}, upstream_failures, upstream_failure_rate, retried, switched,
  downgraded, ttft_p50_ms, ttft_p90_ms, ttft_p99_ms, duration_p50_ms, duration_p90_ms, duration_p99_ms,
  stream_ttft_p50_ms, stream_ttft_p90_ms, stream_ttft_p99_ms, input_tokens, output_tokens,
  cached_tokens, reasoning_tokens, tps, cost_usd, unknown_price}]}, "unknown_price_models":[…]}, "recorder":{accepted, dropped, written,
  write_errors, purged}}`. Percentiles are exact (nearest rank). `retried` = requests that
  retried or switched accounts, `switched` = switched accounts, `downgraded` = asked for
  priority / flex and were served another tier (business requests only).
- `GET /usage/v1/summary?…&compare=1` also returns `"previous":{from, to, total, buckets,
  refusals}`: the same filters over the equal-length window ending 1 ms before `from` (total
  only, no groups; `buckets` with `bucket=`; `refusals` null under an account or model filter).
  Without `compare` it is `null`. One extra scan of the previous window.
- `GET /usage/v1/summary?…&bucket=day&tz=<minutes east of UTC>` (or `bucket=hour`) additionally returns
  `"buckets":[{day:"YYYY-MM-DD", start_ms, end_ms, count, errors, failures, failure_classes, upstream_failures,
  stream_ttft_p50_ms, stream_ttft_p90_ms, stream_ttft_p99_ms, duration_p50_ms, duration_p90_ms, duration_p99_ms,
  refused, refusals:{inflight, ws, body, ws_msg}, input_tokens, output_tokens,
  cached_tokens, reasoning_tokens, cost_usd, unknown_price}]` (ascending, empty days omitted;
  `refused` / `refusals` are local-limit refusals in the bucket, only without an account or model
  filter; a bucket may hold only refusals (`count` 0);
  `tz` −840..840, default 0; unsupported `bucket` values → 400). `end_ms` is exclusive;
  partial first/last buckets are clipped to the shared scope by the `/ui` trend chart.
- `GET /usage/v1/refusals?range=24h&reason=inflight&key=<label>&instance=&limit=50&offset=0`
  (or `from`/`to`; `to` is inclusive at minute granularity) → `{"totals":{count, rows, inflight, ws,
  body, ws_msg}, "rows":[{minute_ms, reason, transport, key, route, ua, model, account, instance,
  limit, count, first_ms, last_ms, max_inflight, max_ws, max_buffered_bytes, max_bytes,
  sum_bytes}]}` newest first. Unknown `reason` → 400. Account and model filters do not apply
  (refusals happen before an account is picked).
- `GET /usage/v1/occupancy?range=24h&instance=&step=1m&tz=<minutes east of UTC>` (or `from`/`to`;
  `tz` aligns hour / day buckets to local time like the summary) → `{from, to, step_min,
  "rows":[{minute_ms, instance, samples, inflight_avg, inflight_peak, ws_avg, ws_peak,
  buffered_avg_bytes, buffered_peak_bytes, max_inflight_requests, ws_max_connections,
  max_buffered_body_bytes, full_minutes}]}` oldest first, one row per bucket and instance. `step` is a whole
  number of minutes (`5m`, `1h`) and is widened so a range has at most 1440 buckets
  (`step_min` is the width used). In a bucket, averages are over all its samples, peaks are
  the highest and limits the highest seen. `full_minutes` counts the minutes in the bucket whose
  peak reached a configured limit (`inflight_peak ≥ max_inflight_requests > 0` or
  `ws_peak ≥ ws_max_connections > 0`). Bad `range` / `step` → 400.
- `GET /usage/v1/summary` also returns `"refusals"`: the totals for the same range, key and
  instance, or `null` when an `account` or `model` filter is set.
- `GET /usage/v1/quota` → `{"accounts":[{account, email, disabled, needs_relogin, quota:
  {plan, observed_at_ms, observed_by, primary:{used_pct, resets_at, window_minutes, estimate},
  secondary:{…}}}], "note": …}`. `estimate` includes the legacy weighted-token fields and
  `capacity_credits` / `remaining_credits` / `capacity_lo` / `capacity_hi` / `coverage_gap` /
  `capacity_api_usd` (capacity at the cycle's average API $/credit; `capacity_api_lo` for the lower bound alone) /
  `confidence` / `api_cost_usd` / `over_credits` / `over_api_usd` / `since_ms` (start after an
  estimate reset), and `quota.credits` is the 点数 state (see *Purchased credits*). Every configured account is listed (`quota: null` if never
  observed); accounts seen in the log but no longer configured carry `configured: false`.
- `GET /usage/v1/quota/history?days=30` (optional `account=<id>`, `from`/`to` ms; without
  `account`, every account with history) →
  `{from_ms, to_ms, accounts:[{account, events:[{kind, window, at_ms, prev_pct, next_pct,
  prev_reset, next_reset, card_source}], cycles:[{window, started_ms, ended_ms,
  cycle_reset_at, close_kind, capacity_credits, capacity_lo, capacity_hi, credits_used,
  api_cost_usd, over_credits, over_api_usd, coverage_gap, confidence, trend, open, archived}],
  epochs:[{id, window, from_ms, created_ms, undone_ms, undo_until_ms, active}]}]}`. See *Quota estimate*.
- `POST /admin/v1/accounts/{id}/quota-estimate/reset` — `{"window": "primary"|"secondary"|"all",
  "confirm": "<id>"}` (admin key, JSON, same-origin; `confirm` must equal the path id) →
  `{epoch_id, from_ms, windows, archived_cycles, undo_until_ms}`. Applied by the usage writer in
  order with the records queued before it, and answered after it is on disk. 400 bad body,
  404 unknown account / no snapshot for it yet / usage log disabled.
- `POST /admin/v1/accounts/{id}/quota-estimate/reset/{epoch_id}/undo` → `{epoch_id, undone}`;
  404 when not found, already undone, or older than 30 days.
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
  times are kept in memory only. Codex TUI polls usage while running with adaptive
  60/30/15/5 s by used% and no jitter; ciallopa's multi-account default when enabled (UI fills
  5–10 min) is intentionally coarser. The post-consume fetch after a successful reset
  card also hits `/wham/usage`.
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
**included-usage credits** using the official credit rate card. The estimate only sees
requests this DB recorded, so it is accurate only when this instance is (nearly) the only
user. When several instances share one DB path / account it under-counts their share unless
they write to the same file.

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
5. A consecutive step of at least 5 points whose rounding-adjusted upper bound falls
   below the span's raw lower bound suggests missing usage (`coverage_gap`). Exclude
   such steps from the slope and use the remaining cost divided by the remaining
   span. Report capacity as the larger of `100 × slope` and `U`, with no upper bound.
   If fewer than 5 points or no positive cost remain, show only a positive usage floor
   when available.
6. The older weighted-token fields (`capacity_tokens`, …) still use
   `[usage.quota_weights]` for compatibility. A past reset gives `window_reset`
   and an absent window gives `no_window`.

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
second time (with the new window's first requests counted in its used credits). The UI shows
one row per cycle start (the open cycle, else the first reset that closed it) and lists the
merged rows in its details; 「重置估算」 archives them, and they age out with the retention.

Each cycle row stores `capacity_credits` (and lo/hi), `credits_used`, `api_cost_usd` (sum of
nominal API list prices for the included requests in that cycle, the existing `cost_usd` formula;
requests paid from 点数 are priced separately in `over_api_usd`),
`coverage_gap`, `confidence`, and `card_source` (`manual` / `auto`) when a local card was
used. In-progress cycles are computed at read time. A request that finishes late within an
already closed cycle updates its stored totals and estimate in the writer transaction.
Schema v23 replays the credits and estimates of closed cycles with retained source data.
It checks the recorded start, closing observation/event and request/snapshot counts;
incomplete cycles keep their stored figures. Historical API dollar amounts keep the prices
recorded at close. Trends compare capacity with the median of earlier closed cycles
for the same window, plan and duration. Below 0.7× is `down` and above 1.4× is `up`.
Skip archived rows and old `limit_change` prefixes. Only the earliest close for each
window and start contributes. A cycle with no retained duration has no trend.
Rows older than the usage retention period (default 90 days) are purged with the
rest of the log.

`GET /usage/v1/quota/history?days=30` (optional `account=<id>`, or `from`/`to` ms; `days`
default 30, max 90) returns `{from_ms, to_ms, accounts:[{account, events, cycles}]}`. Account
ids in the result are the live ids for an admin key (also for history recorded under an older
alias); other keys get the `acct_…` alias, the same one `/usage/v1/quota` returns them. The
accounts page reads it once for all accounts (no `account`, at most once a minute, again after
a card is used) and draws each row's 30-day sparkline from it (the long window only, 周 on plus and
pro: step line and a hollow dot per reset). Expanding a row shows 「额度周期 · 30 天」 for one window
at a time: accounts with both windows (by `window_minutes`) get a 周 | 5h toggle (default 周, kept
for the browser session), weekly-only accounts just show 周. Each cycle is one row, newest first,
with every row on the same credits scale: the blue block is the estimated capacity (light-blue
hatching = low–high range; a fading end when only a lower bound is known) and the dark inset bar (light
in dark mode) inside it is included quota used (`credits_used`). The bar shows 额度 only. Right of
the bar: `used / capacity` and the 额度 API price. 点数 (purchased credits) spent after the window
was full is never drawn on the bar: a separate orange chip under it reads `点数 N · $x.xx`
(`over_credits`, `over_api_usd`). A cycle whose capacity is not known yet says 「估算中」 (dashed
outline at the median of earlier cycles, or across the whole track without one), never 0. Clicking a row (or Enter / Space) opens its
details in groups: 额度 (capacity and range, used, 额度 API price), 点数 (amount and its own API
price, only when used), then exact start/end, Δ% / snapshots / requests, confidence, how it ended (card use,
used % before/after) and the trend flag. Nothing is tooltip-only. 5h shows the newest 12 cycles
with 「再显示 N 个周期」. The scale's top ignores far-off capacities (Tukey upper fence on the
estimates, IQR floored at 20% of the median, ×1.5); longer bars are cut at the edge and the real
numbers stay on the right.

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
  The account list shows it under the quota bar (「点数 812.5」, 「点数 不限」, 「无点数」) and the
  details' 状态 section repeats it. These fields are stored in `quota_obs.cr_flags` /
  `cr_balance` (v19). A balance-only change is written at most once per 60 s per account and only
  when it moved by ≥ 1% (min 1); a change of the flags is written at once; responses without the
  headers keep the last known state.

**Estimate reset.** 「重置估算…」 next to the toggle (admin key; it only writes the usage log, so it works with the config read-only) opens a confirm dialog:
reset this window, or all windows of this account (only offered when the account has more than
one). Nothing is deleted. A row in `quota_est_epochs` marks the request id from which estimates
start again: the open cycle restarts from the latest snapshot, closed cycles that ended before
it are returned with `archived: true` (greyed, left out of trend flags), and `estimate.since_ms`
shows the new start. The panel then shows 「已重置 · <time> 起重新统计 · 撤销」 for 30 days; undo
just stamps `undone_ms`. Undone resets are purged 30 days later. Requests, costs, reset events
and cycle rows are untouched. There is no automatic recompute of old cycles.

`primary` / `secondary` are the upstream header slots, stored as sent; they are not "5h" and
"weekly". Upstream fills them by position: Plus sends 5h as primary and weekly as secondary, while a
plan with a single window (Pro: weekly only; free: 30 days) sends it as primary. The UI labels and
groups windows by `window_minutes` (300 → 5h, 10080 → 周), so a Pro account shows only a weekly
bar and chart (no 周 | 5h toggle), and the overview's pooled 5h bar leaves it out (each bar shows how
many accounts it covers; accounts with no quota yet stay in as dashed unknowns).

Weights for the legacy token estimate (defaults: input 1, cached 0.1, output 4) remain in
`[usage.quota_weights]`.

## Cost (notional)
**For subscription (ChatGPT plan) traffic the cost is notional**: what the same tokens would
cost on the OpenAI API at list price, not what is billed. Nothing is stored: rows keep exact
token counts and `cost_usd` is computed at query time from the price table, so a price fix
re-prices history.

Price table: `[usage] prices` (default `~/.ciallopa/prices.toml`; missing ⇒ all costs null).
A new install has none: prices are pulled on request (see "Price updates"). Entries are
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

### Price updates
Nothing is fetched in the background. An update downloads the dataset named by
`[usage] prices_source` through the configured egress (`proxy_url` when `proxy_enabled`; no
account data is sent), keeps the OpenAI text models (`gpt-*`, `codex*`, `o<n>*`, without
audio / realtime / image / search variants and dated snapshots) and diffs them against the local
table: `+` new, `~` changed, `!` the model has a dated/promo entry locally ⇒ never touched, `?`
local entry not in the dataset ⇒ kept. Applying writes the table only when something changes,
after copying the previous file to `prices.toml.bak` (comments are not preserved; per-model
multipliers the dataset does not give and `note`s are kept). New prices apply at once, history
included.

- Management page: settings → 「价格」 shows the number of priced models, the file time and the
  source. 「检查更新」 downloads and lists the changes; 「应用」 writes them (`POST
  /admin/v1/prices/check` → `POST /admin/v1/prices/apply {token}`; a check expires after 15
  minutes or when the file changes meanwhile). `GET /admin/v1/prices` also lists the models of
  the last 30 days without a price; the overview and settings pages show them as a hint.
  Summaries carry `price_models` (entries in the table; 0 = no table yet).
- Unpriced, ignored and hand-priced models: the same 「价格」 panel lists each unpriced model with
  「设置价格」 (input / cache / output, USD per 1M tokens; written as an undated standard entry
  with `custom = true`) and 「忽略」 (added to the table's top-level `ignore = [...]`). Ignored
  models cost exactly 0 (`price_status = "ignored"`): they are not counted in `unknown_price`,
  not listed as unpriced and do not turn totals into a lower bound; zero rather than excluded so
  request counts and token totals stay complete. 「取消忽略」 / 「删除」 undo either. Updates
  (`check` / `apply` / `prices sync`) never add, change or remove ignored or custom models
  (`skip_ignored` / `skip_custom`, shown with the promo skips). API: `POST
  /admin/v1/prices/models {model, action: ignore|unignore|set|unset, in, cache, out}` (model
  1–128 chars, no control characters, case-insensitive; prices 0–10000; unchanged ⇒ no write).
  Edits are written atomically at most once a second; the first edit of a hand-written file
  copies it to `prices.toml.bak` (an edit rewrites the file without its comments). Applied at
  once, history included; audited as `price <action>`.
- CLI: `ciallopa prices sync [--from litellm|models.dev|<url>|<file.json>] [--write]`, dry run
  without `--write`. On a `.deb` install run it as the service user
  (`sudo -u ciallopa HOME=/var/lib/ciallopa ciallopa -c /etc/ciallopa/config.toml prices sync
  --write`).

`prices_source` formats:
- LiteLLM `model_prices_and_context_window.json` (default,
  `https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json`,
  ~3 MB): standard, cache read / write, `*_above_272k_tokens` (long context) and
  `_priority` / `_flex` / `_ultrafast` prices. A tier whose input and output scale alike becomes
  a multiplier, otherwise an explicit tier entry.
- models.dev `api.json` (`https://models.dev/api.json`, ~6 MB): standard, cache, long context
  and the Fast mode price; no Flex / Ultrafast prices.

Manual export/import is intentionally not provided (the DB is a plain SQLite file).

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

The usage writer saves cycle baselines, reset markers, settled usage, pending increases
and interval weights under `cycle_share_state_v2` in `usage.db` (`kv`). Changed checkpoints
commit in the same transaction as each batch of requests or quota observations. Startup
rebuilds missing or partial per-key credit totals (`key_credits`) of checkpoints written by
older versions from retained requests, without changing settled shares. At startup, the
router merges quota observations per window through the checkpoint, so a newer same-plan
5h-only snapshot preserves a still-live long window. It restores the ledger and replays
the remaining quota observations and eligible completions in attempt-time order. At the
checkpoint millisecond, stored request IDs identify completions the ledger already includes.
If the v2 entry is absent, startup reads `cycle_share_baselines_v1` and reconstructs
attribution from the retained observations and completions since each baseline. For accounts
without a checkpoint, startup still restores live windows from `quota_obs`, including
accounts with only a 5h window. Observations from before a successful quota reset or from
a prior plan do not carry forward.

Both live attribution and replay exclude WS prewarm (`generate:false`) from key usage.
HTTP SSE and WS `response.incomplete` contribute only for `reason == "interrupted"` with
valid usage. The Images wrapper also requires confirmed image output. Model and tier use
the terminal response, then `response.created`, then the request as a fallback. With
`usage.enabled = false`, enforcement and the Accounts drawer still use the in-memory ledger.
After restart, the first live long-window observation anchors a new baseline.

Cycle attribution Credits include estimated weights for unknown models. Summary Credits
count only models with known rates (built-in or configured), so the totals can differ.
Live and replay attribution share `credits_or_weighted`. Unknown models use 50/5/200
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

## Config
```toml
[usage]
enabled = true                      # default true
path = "~/.ciallopa/usage.db"       # + -wal / -shm siblings
retention_days = 90                 # 0 = keep forever
queue_size = 8192                   # in-memory records between proxy and writer
batch_size = 256                    # rows per transaction (≈97% of max throughput)
flush_ms = 50                       # max wait before committing a partial batch

[usage.quota_weights]
input = 1.0                         # uncached input
cached = 0.1
output = 4.0                        # output incl. reasoning
min_delta_pct = 5.0                 # below → "insufficient_data"
```
`[usage] prices = "~/.ciallopa/prices.toml"` — price table; `prices_source = "<url>"` — dataset
for price updates (empty = updates off). Both apply without a restart (see "Cost").

## Web UI (`/ui`)
`[ui] enabled = true` (default). Static pages (`/ui`, `/ui/settings`, `/ui/accounts`), no data
without the key; every call goes to the endpoints above (and `/admin/v1/*`, see
[SETTINGS.md](SETTINGS.md)) with the key from `sessionStorage`. Read-only, except the opt-in reset-credit
consume action below (off unless `[ui] allow_reset_consume = true`) and settings / account changes
(off unless `[ui] allow_config_write = true`).
Headers: CSP `default-src 'none'; script-src 'sha256-…'; style-src 'sha256-…'; connect-src
'self'; img-src 'self' data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'`,
`X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`,
`Cache-Control: no-store`. Hashes are computed per page from the embedded files at startup, so
editing `crates/server/src/{ui,settings,accounts}.html` needs no manual CSP update.
`GET /favicon.ico` serves the tab icon (SVG).

Page behavior:
- Theme follows the system (`prefers-color-scheme`); the ◐ / ☀ / ☾ header button switches
  between system, light and dark and is remembered in `localStorage` (`ciallopa_theme`).
- `/ui` keeps the request filters and the time range / grouping / trend mode in the URL query
  (shareable, survives reload; `清除筛选` resets the request filters). Time range, grouping and
  trend mode are also remembered in `localStorage` as the defaults for a URL without them.
- Results of actions (refresh, enable / disable, save, copy) appear as toasts; load and save
  errors stay in a banner at the top of the page.
- Below 720 px the request and account tables switch to one card per row.
- Settings layout: a left nav groups the pages, each with its own hash link —
  转发 (`#routing` 账号调度, `#network` 网络, `#forward` 限流与容错, `#images` 图片接口),
  数据与账号 (`#usage` 用量与价格, `#prices` 模型价格, `#accounts` 账号与重置卡) and
  系统 (`#general` 常规, `#keys` 客户端密钥, `#audit` 变更记录). Old single-page anchors
  (`#g-base`, `#g-routing`, `#g-upstream_opts`, `#g-images`, `#g-log`, `#g-usage`, `#g-ui`,
  `#keysec`) still open the page that now holds that group. Below 760 px the nav becomes a list
  with a one-line summary per page that drills down (‹ 设置 goes back).
- Each page ends with a collapsed 「高级」 section; it opens by itself when it holds an unsaved
  change or a search hit. The search box searches every page (name, key, description, help);
  「只看已修改」 lists the settings that differ from their defaults.
- A setting whose value differs from the default has a blue left bar and 「默认 X · 恢复」.
  Settings that only apply when another one is on are indented under it and greyed with the
  reason while it is off; their values are kept. Numbers where 0 means off are a switch plus the
  value (turning the switch off keeps the number for next time). The 出错时冷却 table lists each
  upstream error with when it cools the account and for how long.
- Unsaved edits: the row is tinted and marked 未保存, a changed switch shows diagonal stripes in
  its new value's color (the saved value is in its tooltip), the nav marks the page 未保存, and
  a floating bar shows the count per page with 放弃并载入最新 / 检查并保存. Leaving the page
  with unsaved edits asks first. Irreversible confirmations carry a 不可逆 tag.
- 变更记录 refreshes when its page is opened, every 15 s while it is visible, and after price
  actions, so account changes and file reloads appear without reloading the page.
- Settings → 网络 → 允许 IPv6 出口: a switch that writes `ipv6` at once, like the proxy switch below.
- Settings → 网络 → 启用出口代理: the switch writes `proxy_enabled` at once (no review dialog); the
  address row shows the current egress and a 测试连接 button (`POST /admin/v1/proxy/test`) that
  probes the address as typed, saved or not, and shows exit IP, location, Cloudflare colo and
  latency, or the failure.
- The 请求 tile shows 「已拒绝 N」 for the current range, key and instance (orange when N > 0;
  hidden under an account or model filter). Hover or tap opens the per-reason breakdown with
  「查看记录 ›」, which sets 结果 = 已拒绝: the request list then shows the per-minute refusal rows
  (time, reason, key, route, UA, ×count, limit / occupancy). The 实时 row shows the current
  转发 / WS occupancy and, for the selected range, 「峰值 转发 a/b · WS c/d · 满载 n 分钟」 from
  `/usage/v1/occupancy` (满载 is `full_minutes` summed over instances); clicking it switches the
  trend to 占用与拒绝.
- Failures are broken down in place, no separate panel. The 失败率 tile shows the failure rate
  (all failures / business requests; refusals, cancellations, incomplete and unknown outcomes are
  not counted), 「上游 x%」 (the upstream failure rate above), a thin bar by failure class and the
  top three classes as links that open the matching records. Class colours are the same in the
  bar, the trend and the 分布 table, in both themes.
- 对比上一周期 (switch next to the trend metric, on by default, `localStorage`
  `ciallopa_compare`) requests `compare=1`: KPI tiles show the change against the equal-length
  previous window (green / red by direction for 失败率, 首输出 and 生成速度; neutral for volume,
  Token and cost) and the trend draws the previous period as a dashed line. For a rolling range
  the previous period is cached for 60 s, so auto-refresh does not rescan it every tick.
- Trend metrics: 请求, Token, 费用, 失败原因 (bars stacked by class; the tooltip has the failure
  and upstream rates and the bucket's refusals, marked as not counted), 延迟分位 (首输出 p50 / p90
  / p99, tooltip adds 耗时 percentiles) and 占用与拒绝 (转发 / WS peaks against their limits, each limit a dashed
  line in its series' colour on the left axis, refusals as bars on the right axis; the tooltip adds
  the per-minute averages, summed over instances).
- 分布 groups: 账号, 模型, 密钥, 实例, 接口, 推理, 传输, 档位, 错误码, 错误来源. Columns add
  上游 (upstream failure rate), 重试 and 降级. 错误码 rows show the Chinese label, with the raw
  code on hover. Clicking an error code, source or tier row filters the request list to it.
- Request problems: the list opens with chips 全部 / 报错 / 上游出错 / 未完成 / 本地拒绝, each
  with its count (`fproblem` in the URL), and a cause row under the chosen one (`fcause`):
  - 报错 = the client got an error (counts in 失败率). Causes 额度, 限流, 请求内容 (`request`), 上游, 网络代理, 网关
    (local and other), 流中断.
  - 上游出错 = the upstream side (upstream / stream / network source) failed at least once,
    including requests a retry or account switch rescued. Causes 未救回 and 已救回; the hint
    shows both counts. 上游失败率 on the dashboard keeps its definition and no new rate is added.
  - 未完成 = 客户端断开 (`client_closed`), 需重连 (`reconnect`: WS lifecycle codes), 上游截断 (`response.incomplete` other than `interrupted` / `content_filter`), 内容过滤 (`content_filter`) and 未确认结束
    (the former 结果未知); not counted as failures.
  - 本地拒绝 = refusals by a local limit (503 before a row exists), by reason; disabled while an
    account, model or request-only filter is set.
  There is no 慢 bucket. 全部 excludes prewarm unless 含预热 is ticked under 更多.
  Classification lives in `crates/usage/src/problem.rs`; the page only shows the row fields.
  Rescued rows are tagged 已救回 with “重试 N 次后成功” or “换号 A → B 后成功”. `retries`
  counts transport retries only, so a same-account overload wait+retry keeps its attempt chain
  but is not marked 已救回.
- Next steps: each problem row has up to two 下一步 buttons (one on a phone) and the detail
  panel repeats them under its 结论. They only navigate: 刷新额度 scrolls to the quota card's
  normal 刷新 button (or opens the account page), 看账号 / 账号状态 open the 账号 page,
  看冷却 opens the account, 检查出口 and the 本地拒绝 hint open 设置 (网络 / 限流与容错),
  尝试链 opens the detail at the attempt timeline, 新开会话 opens the detail whose 结论 explains why
  (encrypted reasoning from another account; switching cannot fix it).
  Nothing consumes a reset card.
- Request filters under 更多: 结果 (完成 / 失败 / 客户端断开 / 上游截断 · incomplete / 未确认结束 /
  预热 / 本地拒绝), 失败原因 (`fclass`, `failure_class=`), 错误来源, 档位, 错误码, 重试 and
  含预热. They and the old `outcome`, `failure_class`, `source`, `error`, `retried` and `errors`
  params keep working, so old links open; picking one clears the problem chip. They show as
  chips and are kept in the URL.
- 会话 ID (`fthread`, `thread=`) under 更多 takes a full Codex thread id or a unique 8+ char
  fragment; the UI swaps in the full id the API returns. Unlike the other 更多 filters it
  combines with the problem chips and drops the time range (whole retention, shown as
  「不限时间」) unless a chart period is picked. The detail shows the id tail with 复制 and
  只看这个会话, which also clears the shared account / model / key / instance
  scope so a session that switched accounts shows in full; a pasted id keeps the scope.
- Quota cards show **remaining** percent (bar width = remaining). Color follows remaining:
  green when ≥ 50%, yellow when < 50%, red when < 20%. The card top strip is yellow when
  the account's max used percent is over 50%, and red when over 80%.

## Reset credits (重置卡)
Manual, plus an opt-in per-account automatic use. Nothing else consumes a credit. Integration
tests verify that card-list and quota refreshes never spend a card, including when manual
consumption is enabled. The shared consume path is reached from the admin handler and the
opt-in automatic use.

**快到期时自动使用** (账号 page, per account, default off; needs `allow_config_write`): when on,
the account's earliest-expiring available card is used once it is within
`[ui] reset_credits_auto_lead_mins` (default 10, 5–1440) of its expiry, so a card is not wasted.
`allow_reset_consume` does not gate it. One background sweep (sleeps ≤ 60 s, first run 20 s after
start) does this: under the same per-account lock as the button it re-lists the account's cards
upstream, re-checks the switch, the account (gone / disabled / needs re-login are skipped) and the
lead time, then calls the same consume path with key label `(auto)`. `nothing_to_reset` gives up on
that card silently; other failures are retried at most 5 times per card, ≥ 60 s apart, never after
the card expires; an unresolved attempt is retried with the same `redeem_request_id` (also after a
restart, from the consume log). Switches are stored in the usage DB (debounced 2 s, flushed on
shutdown); the row shows 「下次自动使用 HH:MM」. Several instances sharing one account are not
coordinated. Recovery and race tests: `crates/server/tests/it/auto_reset.rs`.

Recovery reads each account's recent history using its persisted account alias, independently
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
  error_ms, usage_available_count, allowed, limit_reached, usage_observed_ms} | null, auto, auto_next_ms, quota_auto}], attempts: [last 20
  consume attempts]}`. The `usage_*` fields, `allowed` and `limit_reached` come from the last 刷新额度
  (`/wham/usage`) answer; the listing fields stay authoritative for consuming. The 账号 page shows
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
  restore. Fallback: `codex_cli_rs/0.177.3` + `codex_cli_rs`.
- `GET /usage/v1/client-fingerprint` → `{user_agent, originator, source: learned|default,
  learned_at_ms, key}` (key = client key label). Shown in the `/ui` header.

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
  polling, login, `prices sync`, the proxy test) and connections to the proxy host use IPv4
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
| Usage SQLite (`[usage]`) | Writer thread: batch up to `batch_size` rows or `flush_ms`, then one transaction. Refusal counters every 5 s; occupancy once per completed minute. |
| Learned client fingerprint | One background writer; coalesces to the latest UA/originator; saves on change, at most once per 60 s, and at most hourly for an unchanged pair. Request path never blocks on I/O. Flushed on graceful shutdown. |
| Auth files (`auth_dir`) | Only on login / import / token refresh / admin account edits — never per forward. |
| Config write-back + `.bak` | Only on an explicit admin save. |
| `.audit.jsonl` | Append-only on admin actions (rare). |

Anything that would thrash the disk per request is a bug; prefer in-memory + a single coalescing
writer (see `ciallopa_core::fingerprint`).

## Gateway downstream observation (schema v14)

One optional `request_obs` row per tracked request or WS turn (`id` = `requests.id`),
aggregated in memory and written in the same transaction as its `requests` row (no per-chunk
writes); purged with it. Exports and `/records` are unchanged. Every column is nullable:
NULL means not observed / not applicable / older row. Event times are ms since the record
start (same zero as `ttft_ms`); `*_us` are microseconds. For the v22 preparation, header and
first-content delivery fields, see [request phase timings](METRICS.md#请求阶段耗时).

These are **gateway** observations only. Nothing here is a client receive, parse or render
time, a socket flush or a TCP acknowledgement; only the client can measure those.

| field | meaning |
|---|---|
| `up_first_text_ms` / `up_first_reasoning_ms` / `up_first_tool_ms` | first `response.output_text.delta`·`refusal.delta` / `response.reasoning*.delta` / `response.*_call*.delta` parsed from the final upstream attempt |
| `up_last_event_ms`, `up_terminal_ms`, `up_events` | last complete event (any type, also a tail after the terminal one while the record is open), terminal event, event count |
| `up_bytes` | upstream payload bytes of the final attempt (SSE: body bytes after HTTP content decoding; WS: text/binary payload after inflate) |
| `response_id`, `upstream_request_id` | `response.id`; upstream `x-request-id`/`x-oai-request-id`/`cf-ray` (≤128 chars of `[A-Za-z0-9._:-]`, else NULL) |
| `sse_first_queue_ms` / `sse_last_queue_ms`, `sse_queue_chunks`, `sse_queue_bytes` | chunk accepted into the 16-slot body queue |
| `sse_queue_blocked_us` / `_max_us` | total / longest time a send waited on a full queue |
| `sse_first_yield_ms` / `sse_last_yield_ms`, `sse_yield_chunks`, `sse_yield_bytes` | chunk handed from the queue to hyper's body poll (not a socket write) |
| `ws_first_send_ms` / `ws_last_send_ms`, `ws_send_msgs`, `ws_send_bytes` | a turn message's `sink.send` completed: frame written and tungstenite's flush returned (bytes accepted by the OS send buffer); bytes are payload before deflate |
| `ws_sink_blocked_us` / `_max_us` | total / longest time a `sink.send` stayed Pending |
| `down_incomplete` | SSE body dropped before its end (client gone, including a normal close right after the terminal event), or a WS send error |
| `ws_deflate_down` / `ws_ext_down`, `ws_deflate_up` / `ws_ext_up` | permessage-deflate **negotiation** per leg (client↔ciallopa, ciallopa↔upstream) and the normalised answer (`unrecognized` if not a plain RFC 7692 answer). Whether each frame was compressed is not recorded |

An SSE row is written when the body ends. Its `duration_ms` ends at producer completion. A WS
turn fixes `duration_ms` when its terminal frame arrives, before the frame's observed send. On a WS replay (switch /
wait+retry) the upstream fields restart for the final attempt; times stay relative to the turn
start. Frames after a WS turn's terminal frame belong to no turn. Non-stream HTTP rows can carry
preparation and header timings. No bodies, tokens or headers other than the two ids above are stored.
