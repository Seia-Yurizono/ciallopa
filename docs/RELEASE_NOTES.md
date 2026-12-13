## v1.0.1

### New features

- Add support for repeated `account`, `model`, `key`, and `instance` query parameters on `/usage/v1/summary`, `/usage/v1/records`, and `/usage/v1/records/counts`. Values are combined with OR within each filter and AND across filters. Existing single-value links still work. Use `GET /usage/v1/scope-values?all=1` to list all filter values available from retained usage.
- Refresh the responsive admin console across Overview, Requests, Accounts, Users, Settings, and System. Select multiple filters from a single fuzzy-search menu and see per-account load and quota for the `5h` and `7d` windows on Overview. Request details slide out without shrinking the list. Metrics use decimal `K`, `M`, and `B` abbreviations and `tok/s` for throughput. Inline ⓘ popovers include a guide to read-only configuration in Settings.

### Improvements

- Use the Requests page's unified search and multi-select filter bar independently of the topbar filter.
- Change Overview trend granularity independently of period comparison. Failure-rate highlighting requires a sufficient sample size and a meaningful change.
- Keep overlays positioned and preserve layout and scroll position when switching distribution groups on desktop and mobile.

### Bug fixes

- Overview and Requests distribution drill-downs now stay within the active fixed time window. Exact-user over-limit drill-downs always use 24 hours regardless of the remembered range.
- Automatic reset-card and quota-refresh switches now respect read-only configuration. Reset-card refreshes display the snapshot returned by the refresh without overwriting it with a follow-up fetch.

See the [deployment guide](https://github.com/Seia-Yurizono/ciallopa/blob/v1.0.1/docs/DEPLOYMENT.md#image-tags-and-upgrades) for installation, backup, and upgrade instructions.
