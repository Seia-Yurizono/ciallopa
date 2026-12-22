## v1.2.2

### New features

- Add manual external-credit recording (`PUT /admin/v1/accounts/{id}/external-credits` and a `补录外部点数` editor in the subscription drawer) for the active long cycle, allowing administrators to set or clear cumulative external credits attributed to unattributed usage (`other`) or specific client keys (`by_key`) without altering raw local request logs or API cost totals.

### Improvements

- Show exact copyable local credit figures alongside compact labels in the subscription drawer's 30-day cycle history and per-user usage list, and display local, external, and combined totals with the last recording timestamp to make cross-instance entry accurate and prevent double counting.
- Incorporate recorded external credits into live cycle capacity and remaining-credit estimates on `GET /usage/v1/quota`, `GET /usage/v1/quota/history`, and `GET /admin/v1/keys/status` using the aligned observation span captured at save time, keeping estimates stable as new usage accrues and reverting cleanly when cleared or when the cycle resets.

### Bug fixes

- Confirm cycle-share checkpoint persistence when saving manual external credits and return `503` if SQLite persistence fails, so retries can persist cleanly without silently dropping updates.
