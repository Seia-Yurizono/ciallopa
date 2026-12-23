## v1.2.3

### Bug fixes

- Live cycle capacity estimation now switches to a lower-bound-only (`lower_only`) floor at combined local plus external credits when manual external credits have no usable fit and native capacity falls below the combined total, preventing contradictory capacity displays below recorded usage.
- Re-saving the same manual external-credit totals now backfills a newly available observation fit once the cycle reaches a valid span, while preserving existing share adjustments and timestamps.
- Interrupted or cancelled HTTP, SSE, Images, and WebSocket attempts now immediately release any unconsumed pre-completion quota reservation into unattributed usage, preventing subsequent external-credit recordings from under-counting settled local keys.
- Startup cycle-share restoration now preserves the last observed usage percentage and avoids re-running reset detection against older pre-checkpoint database snapshots, preventing false cycle resets across cumulative small downward adjustments or retried overload headers.
