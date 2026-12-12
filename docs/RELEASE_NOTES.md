### Breaking changes

- Remove `usage.prices_source` from `config.toml` before upgrading. Startup rejects the old setting. `ciallopa prices sync` and the admin pricing check, apply, and edit endpoints have been removed. Edit the local `prices.toml` selected by `usage.prices` to hot-reload prices.
- Switch from `/admin/v1/usage/summary` to `/usage/v1/summary`. The historical `/usage/v1/occupancy` and `/usage/v1/refusals` endpoints have been removed. Use `/admin/v1/runtime` for live concurrency and refusal counters and `/usage/v1/summary` for recorded usage.
- Use `/admin/v1/runtime` for current memory usage and service logs for configuration audit events. `/admin/v1/memory`, `/admin/v1/config/audit`, and the quota-estimate reset and undo endpoints have been removed.
- Non-admin usage filters by account require aliases from the current server process. Refresh cached aliases after each restart.

### Notable changes

- The usage database upgrades automatically from schema v24 to v25 and recovers legacy account aliases once at startup. **Before first starting v1.0.0, back up `usage.db` and `auth_dir` and ensure all active account files are present and readable in `auth_dir`.** Upgrade older databases through v0.8.4 first.
- The local SQLite database now stores raw account IDs, which admins can see. Non-admin API callers receive aliases that rotate with each server process.

### New features

- Rebuild the Chinese admin UI in Preact across `/ui`, `/ui/requests`, `/ui/accounts`, and `/ui/settings`. Share ranges and filters via the URL, drill down from metrics, manage subscriptions and API key shares, edit schema-driven settings, and view live runtime counters. `/ui/keys` redirects to `/ui/accounts?tab=keys` and `/ui/system` to `/ui/settings#runtime`.
- Add `/admin/v1/meta` for the shared error catalog and settings schema, and `/admin/v1/keys/status` for per-key subscription pools and cycle shares.

### Improvements

- Filter usage records by request outcome, problem, and cause. Browse records with cursor pagination and include or exclude WebSocket prewarm in drill-downs.
- Configuration changes now emit structured service logs in place of the persistent JSONL audit file.

### Performance improvements

- Speed up usage summaries and quota history on large databases by aggregating hourly usage as requests are recorded, updating open-cycle totals incrementally, and storing fewer redundant quota observations.

### Bug fixes

- Upstream `server_is_overloaded` backoff and cooldowns apply to the affected account and model. Account-wide backoff applies when the request has no known model.
- Each active WebSocket attempt counts at most once toward `overload_streak`. Duplicate overload frames and trailing frames after the turn ends no longer inflate the streak.
- Routing distinguishes known model support, confirmed lack of support, and unknown support. An account with unknown support cannot cause the sole known supporter to cool down. When another eligible supporter exists, a confirmed `model_not_found` immediately marks the rejected account unsupported for that model for 12 hours by default.
- When all eligible supporters are cooling, HTTP requests and WebSocket handshakes return `503 server_is_overloaded` with `Retry-After` reflecting the supporting accounts' cooldown. Active WebSocket turns receive the capacity error without a 1012 disconnect.

See the [deployment guide](https://github.com/Seia-Yurizono/ciallopa/blob/v1.0.0/docs/DEPLOYMENT.md#image-tags-and-upgrades) for installation, backup, and upgrade instructions.
