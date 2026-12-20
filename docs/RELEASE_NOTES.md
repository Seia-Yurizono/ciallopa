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
