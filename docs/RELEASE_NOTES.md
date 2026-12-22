## v1.2.0

### Improvements

- Add a dedicated 系统 (`/ui/system`) page collecting live process metrics, configuration status and reload controls, egress and client identity, usage recorder and refusal counters, and the local price table with subscription directory details; rewrite legacy `/ui/settings#runtime` and `/ui/settings#prices` links to `/ui/system` while keeping unsaved settings draft guards, and move the global egress chip and overview live-load section into 系统.
- Redesign the management UI for clearer visual hierarchy and less clutter across light and dark themes: increase page/card surface contrast to remove redundant card, KPI, and key-value borders, unify spacing and typography, align `ⓘ` buttons and grouped-table footers, filter subscriptions from the clickable status legend instead of stacked banners, load 30-day cycle history on demand inside the subscription drawer, and move the compact 72 px request distribution chart above problem tabs.
- Focus the Requests table on six fixed columns (`时间`, `状态`, `模型`, `用户`, `订阅`, `耗时`) so subscription and model names stay readable across 768–1920 px viewports, and flatten request details into four borderless sections with next-step links first and empty fields hidden.
- Reload the latest configuration while preserving unsaved drafts on `412`/`428` settings save conflicts, and synchronize shared navigation/system configuration state immediately across Settings, System, and Users writes.
