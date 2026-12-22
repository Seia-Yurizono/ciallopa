## v1.2.1

### Improvements

- Expose `unattributed_pct` on `GET /admin/v1/accounts` (`cycle_share`) and display a separate `其他 / 外部` row in the subscription drawer's per-user usage section when external or unattributed consumption occurs within a cycle.

### Bug fixes

- API key quota shares now bind pre-completion quota observations to their specific forwarding attempt and isolate external consumption into unattributed usage, so independent quota refreshes, WebSocket handshakes and prewarms, failed or retried attempts, and post-reset non-zero observations no longer charge the next unrelated key.
- API key quota shares now cap per-step local attribution using a conservative current-cycle reference rate with rounding carry once a steady fully priced segment is established, preventing concurrent external usage from inflating local keys' settled shares while preserving zero under-counting on pure local traffic.
- Quota capacity estimation now detects sustained low-credit and zero-credit external bursts across consecutive 1%–4% steps (while skipping unpriced cycles), surfacing `coverage_gap` and preventing external consumption from halving estimated cycle capacity and remaining credits.
