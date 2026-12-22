# Management UI (`crates/server/src/ui`)

One static page served by `ui.rs` at `/ui`, `/ui/requests`, `/ui/accounts`, `/ui/settings` and
`/ui/system`. Old addresses are rewritten in place by `canonical` in `core.js`, which the leave guard also
uses: `/ui/keys` → `/ui/accounts?tab=keys`, `/ui/settings#runtime` → `/ui/system`, `/ui/settings#prices` →
`/ui/system#prices`. Chinese only. Preact + HTM are vendored; there is no bundler, npm or external
resource, and the page is assembled at compile time.

## Files and load order

```
index.html                 icon sprite, <div id="root">, <style>/*@css*/</style>, <script>/*@js*/</script>
favicon.ico                tab icon served at /favicon.ico
logo.png                   64×64 sidebar and login image served at /ui/logo.png
css/tokens.css             colour / type / space / radius tokens, light + dark
css/base.css               reset, layout utilities, controls, cards, tables, layers, toasts
css/app.css                shell (sidebar ≥ 1024 px, icon rail 768–1023 px, tab bar below) and login
css/usage.css              overview, chart controls, request filters, list and responsive detail
css/manage.css             subscriptions, cycle graphs, users, settings and system
js/vendor/preact-htm.js    Preact 10.26.9 + preact/hooks + HTM 3.1.1 (official UMD builds, MIT; globals preact, preactHooks, htm)
js/core.js                 Store, Fmt, observables, Api, Meta, toasts / ask(), Router, Scope, refresh, hooks
js/charts.js               Charts.timeSeries (SVG; hover, click, brush, keyboard)
js/ui.js                   shared components (Btn, Seg, Tabs, Chip, Meter, Table, Layer, KV, TrendChart …)
js/views/overview.js       概览 (KPIs, trend, 订阅额度, group table) + filter chips shared with 请求
js/views/requests.js       请求 (distribution, problem tabs, search, 请求条件, chips reducer, record list, detail drawer)
js/views/accounts.js       订阅与用户 (status filter, quota slots, cycle history in the drawer, pool shares)
js/views/settings.js       设置 (schema-driven fields, save and conflict handling)
js/views/system.js         系统 (live metrics, config state and reload, egress, recorder, refusals, prices)
js/main.js                 login, shell, URL fixups, render
```

The order is the `include_str!` list in `../ui.rs`, the only manifest; `scripts/ui-dev.cjs` reads it to serve
the same document from disk. A new file must be added there. All scripts share one scope.

## Rules

- **CSP**: only the hashed inline `<script>` and `<style>` run. No `style="…"`, `innerHTML`,
  `dangerouslySetInnerHTML`, `eval` or `new Function` in our code (the `ui.rs` test checks). Dynamic sizes are
  Preact style objects with CSS custom properties (`{"--w": "40%"}`), which Preact sets through CSSOM.
- **No domain computation**: numbers, labels and states come from the API (`/admin/v1/meta` error catalog
  and settings schema, `/usage/v1/summary`, `/admin/v1/accounts`, `/admin/v1/keys/status`, …). The UI only
  formats them. The share editor's quick shares and preview come from `/admin/v1/keys/status`
  (`share_anchors`, and `?label=&share=` for an unsaved value).
- **The URL is the state**: time scope `range` (24h / 7d / 30d) or fixed `from` / `to`; entities `account`,
  `model`, `key`, `instance` with `exact_model` / `exact_key` / `exact_instance=1`; request filters `problem`,
  `cause`, `failure_class`, `error`, `source`, `thread`, …; record `id`. A range in the URL always wins; the
  remembered range (`localStorage.ciallopa_range`) only fills a URL without one. Request filters change
  through one reducer (`rqPatch`).
- **Sessions** start with a read-only `GET /admin/v1/session`. Send the admin key only to
  `POST /admin/v1/session/login`. All API calls use same-origin credentials and an HttpOnly
  cookie. Login, logout and expiry signal other tabs through a timestamp in local storage.
  Each tab checks the server again. Never put the key or cookie in JS state or web storage.
- **Polling** passes `{signal, background}` from `useFetch` to `Api.get`. Only silent GETs
  (30-second refresh and the 5-second runtime poll of 系统) send `X-Ciallopa-Background: 1`. Manual
  refresh, navigation, filter changes and writes count as activity. `Shell` owns the one shared
  `/admin/v1/config` read (nav badge, 系统); 设置 reads its own copy without auto refresh, so a draft is
  never replaced under the user, and hands the result back to `Shell`.
- **Writes** send JSON (the server's CSRF check needs `Content-Type: application/json`, DELETE included) and
  config and key edits send `If-Match` with the config version. After 412 / 428 设置 reloads the config once,
  keeps the draft and asks for another review; it never retries the write. Settings review uses the server diff from
  `POST /admin/v1/config/validate`. Subscriptions read the current window from `GET /usage/v1/quota`.
- The six views share one shell. Request details open in a right-hand drawer that overlays the list
  and never narrows it; from 768 px it is not modal, so another row switches the record, and Esc returns
  focus to that row. Below 768 px it is a full-screen dialog. Container queries adapt list columns;
  the request table has six fixed columns (`table-layout: fixed`) and drops 用户 first.
  Phone layouts reuse the same rows. Settings use a directory on phones and a section rail on larger screens.
- **Little text on screen**: show the value people scan for. Definitions, thresholds, defaults, raw
  config keys and file paths go in an `Info` (ⓘ) popover, which never moves the layout. Numbers use
  `Fmt.n` (decimal K / M / B, never 万 / 亿) with exact values in `title` / `data-exact`; speeds use
  `Fmt.tps`. Neighbouring controls get distinct names (筛选 for entities, 请求条件 for request flags).
- **Failure colours** ignore small samples: a failure rate is red at ≥ 20 requests and ≥ 10 %; a change
  is red / green when both periods have ≥ 20 requests and it moves ≥ 2 percentage points.
- **Few lines, few colours**: cards separate from the page by colour, not borders, and never nest outlined
  cards. Lines stay on table rows, inputs, overlays and the scrolled top bar. Use the type and space tokens
  (12 / 13 / 15 / 18 / 24 px; 4 / 8 / 12 / 16 / 24 / 32 / 48 px). A zero counter is never coloured (`alarm`).
- **No jumps**: another 概览 grouping refreshes only the table and keeps the scroll position.

## Develop and test

```sh
cargo run -p ciallopa --example ui_demo -- 127.0.0.1:8399 /tmp/ui-demo   # key sk-demo-0123456789abcdef
node scripts/ui-dev.cjs 8398 http://127.0.0.1:8399                       # page from disk, same CSP, proxies the API
node scripts/ui-session-check.cjs
cargo test --locked -p ciallopa --lib ui
cargo build --locked -p ciallopa --example ui_demo
uv run --no-project --with playwright==1.65.2 python scripts/ui-browser-check.py [--port PORT] [--self-test]
```

The dev server re-reads the files on every request. `ui-browser-check.py` drives every page in headless
Chromium against a fresh demo (login, console / CSP errors, markup in names, drill-downs, search, chips,
detail, accounts, settings, system, layout from 390 px to 1920 px). Subscription writes that would contact
a provider or change subscription files are intercepted in the browser. The document check compares
`node scripts/ui-dev.cjs --print` byte for byte with the built demo, so rebuild after UI edits.
`--self-test` also verifies that each injected fault fails for the expected reason.
