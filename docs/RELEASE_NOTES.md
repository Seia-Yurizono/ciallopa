## v1.0.5

### Improvements

- Unify the Users page and per-subscription breakdown cards onto one personal-quota scale (`配额` / `配额已用`), keeping subscription remaining percentages (`订阅剩`) aligned with the Overview and Subscriptions pages and moving per-subscription usage and baseline-adjusted caps into secondary captions.
- Display weighted estimated credit totals in the user quota drawer when available, explain baseline-adjusted caps in tooltips, and remove the static preview bar from the quota edit dialog.
- Add per-account `ratio`, `reachable`, `remaining_pct`, and `baseline_used_pct` fields to `GET /admin/v1/keys/status` without changing existing fields.

### Bug fixes

- Per-subscription status tags in the user drawer now distinguish a full long window (`订阅已满`) from a full short window or cooldown (`暂不可用`), instead of contradicting the remaining long-window percentage.
