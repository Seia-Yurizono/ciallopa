# Management UI (`crates/server/src/ui`)

One static page served by `ui.rs` at `/ui`, `/ui/requests`, `/ui/accounts`, `/ui/keys`, `/ui/users`,
`/ui/settings` and `/ui/system`. Old addresses are rewritten in place by `canonical` in `core.js`, which the
leave guard also uses: `/ui/accounts?tab=keys[&user=L]` → `/ui/keys[?key=L]`, `/ui/keys?user=L` →
`/ui/keys?key=L`, `/ui/settings#runtime` → `/ui/system`, `/ui/settings#prices` → `/ui/system#prices`. Chinese only. Preact + HTM are vendored; there is no bundler, npm or external
resource, and the page is assembled at compile time.

## Files and load order

```
index.html                 icon sprite, <div id="root">, <style>/*@css*/</style>, <script>/*@js*/</script>
favicon.ico                tab icon served at /favicon.ico
logo.png                   64×64 sidebar and login image served at /ui/logo.png
css/tokens.css             colour / type / space / radius tokens; each colour is one light-dark() pair
css/base.css               reset, layout utilities, controls (button, input, switch, segments, tabs, chips, tags)
css/kit.css                the design kit: cards, grouped lists, stat grids, meters, tables, charts, layers, toasts
css/app.css                sign-in forms, shell (sidebar ≥ 1024 px, icon rail 768–1023 px, tab bar below), directory heads, menus
css/usage.css              overview, request distribution, list, filters and detail
css/manage.css             subscriptions, cycle bars, API keys, management users, settings and system
js/vendor/preact-htm.js    Preact 10.26.9 + preact/hooks + HTM 3.1.1 (official UMD builds, MIT; globals preact, preactHooks, htm)
js/core.js                 Store, Fmt, observables, Api (session state), Session, Meta, toasts / ask(), Router, Scope, refresh, hooks
js/charts.js               Charts.timeSeries (SVG; hover, click, brush, keyboard)
js/ui.js                   shared components (Btn, Seg, Tabs, Table, Layer, Section, KV, Stats, LinkRow, Parts, SecretReveal, TrendChart …)
js/views/overview.js       概览 (KPIs, trend, 订阅额度, group table) + filter chips shared with 请求
js/views/requests.js       请求 (distribution, problem tabs, search, 请求条件, chips reducer, record list, detail drawer)
js/views/accounts.js       订阅 (status filter, quota slots, subscription drawer, cycle history, external credits)
js/views/keys.js           API Key (pool summary, share bars, allowlist tags, key drawer, share and allowlist editor)
js/views/users.js          用户 (management users and roles, add / role / reset password / delete)
js/views/settings.js       设置 (schema-driven fields, save and conflict handling)
js/views/system.js         系统 (live metrics, config state and reload, egress, recorder, refusals, prices)
js/main.js                 NAV metadata, setup / login / change-password forms, shell, URL fixups, render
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
  through one reducer (`rqPatch`). 订阅 keeps its status filter (`status`) and open drawer (`account`) there,
  API Key its open drawer (`key`), so the phone's back gesture closes a drawer.
- **Navigation is metadata**: each `NAV` item in `main.js` names its sidebar `group`, whether it is a phone
  `tab` or listed on 更多 (`more`); the sidebar, tab bar and 更多 page are derived from it.
- **Sessions**: `Api.auth` holds the reply of `GET /admin/v1/session` (`state` setup / login / ready, `user`,
  `can`, `password_policy`); `App` shows Setup, Login or the shell from it, and views read `can.*` through
  `useSession()` to disable what the role may not change. Passwords go only to `/admin/v1/session/{setup,
  login,password}`. All API calls use same-origin credentials and an HttpOnly cookie. Login, logout and
  expiry signal other tabs through a timestamp in local storage; each tab checks the server again. A 401
  for the current session shows the login with a notice; a 403 `insufficient_role` re-reads the session in
  the background so a demoted tab turns read-only. Never put a password or the cookie in JS state or web
  storage.
- **Sign-in forms** are real `<form>`s with standard `autocomplete` tokens (`username`, `current-password`,
  `new-password`), `passwordrules` and a hidden read-only username on 修改密码, so password managers save
  and update the right login. A form stays mounted while it shows an error. Passwords are never trimmed.
  Generated secrets (new API keys, generated passwords) are shown once by `SecretReveal` as `<code>`,
  never in a password field, and only 我已保存 closes it.
- **Polling** passes `{signal, background}` from `useFetch` to `Api.get`. Only silent GETs
  (30-second refresh and the 5-second runtime poll of 系统) send `X-Ciallopa-Background: 1`. Manual
  refresh, navigation, filter changes and writes count as activity. `Shell` owns the one shared
  `/admin/v1/config` read (nav badge, 系统); 设置 reads its own copy without auto refresh, so a draft is
  never replaced under the user, and hands the result back to `Shell`.
- **Writes** send JSON (the server's CSRF check needs `Content-Type: application/json`, DELETE included) and
  config and key edits send `If-Match` with the config version. After 412 / 428 设置 reloads the config once,
  keeps the draft and asks for another review; it never retries the write. Settings review uses the server diff from
  `POST /admin/v1/config/validate`. Subscriptions read the current window from `GET /usage/v1/quota`.
- The seven views share one shell. Request details open in a right-hand drawer that overlays the list
  and never narrows it; from 768 px it is not modal, so another row switches the record, and Esc returns
  focus to that row. Below 768 px it is a full-screen dialog. Container queries adapt list columns;
  the request table has six fixed columns (`table-layout: fixed`) and drops API Key first.
  Phone layouts reuse the same rows. Settings use a directory on phones and a section rail on larger screens.
- **Little text on screen**: show the value people scan for. Definitions, thresholds, defaults, raw
  config keys and file paths go in an `Info` (ⓘ) popover, which never moves the layout. Numbers use
  `Fmt.n` (decimal K / M / B, never 万 / 亿) with exact values in `title` / `data-exact`; speeds use
  `Fmt.tps`. Neighbouring controls get distinct names (筛选 for entities, 请求条件 for request flags).
- **Failure colours** ignore small samples: a failure rate is red at ≥ 20 requests and ≥ 10 %; a change
  is red / green when both periods have ≥ 20 requests and it moves ≥ 2 percentage points.
- **No jumps**: another 概览 grouping refreshes only the table and keeps the scroll position.
- **No lost drafts**: a `Layer` with a form passes `dirty`; Esc, ✕ and the backdrop then ask first.

## Design

A quiet instrument panel: neutral surfaces, one hairline weight, numbers as the loudest thing on the page.

- **Surface ladder**: page (grey) → card (`--surface`, with a 1 px ring in `--shadow-card`, no border) → well
  (`--well`, for tracks, code and nested facts) → raised layers. Cards never nest. A drawer repeats the ladder: its
  body is the page grey and its content is cards.
- **A detail reads top down**: verdict first (`.hero`: status colour, name, who and when), then the figures
  (`Stats`, `QuotaTile`, `Parts` bars), then grouped facts (`Section` + `KV`). Labels share the left edge, values the
  right edge; an ID or a code has a copy button beside it. Leave out empty facts (`sparse`).
- **Figures** use `Stats`: label above value, hairlines between cells. Its grid never ends in a hole: three or four
  columns only when the count divides, and an odd last cell takes the row. Do not lay figures out by hand.
- **Rows that lead somewhere** are `LinkRow` (in a list) or `MoreLink` (in a heading). Their chevron is a fixed flex
  item at the right end. Never type `›` in a text: it wraps onto its own line.
- **Colour carries meaning, not decoration**: blue is data, selection and links; green / amber / red are states, always
  with a word or an icon. A quota bar is green from 25 % left, amber below, red below 10 %; hatching marks an estimate
  or a missing reading. Neutral grey is "other" or "unfinished". A zero counter is never coloured (`alarm`). The primary button
  is ink, one per surface.
- **Type**: 12 / 13 / 14 / 16 / 18 / 25 px on desktop, one step larger on phones (inputs 16 px, so iOS does not zoom).
  Chinese is never below 12 px. Numbers are tabular; units are smaller and grey. Sizes come from the `--fs-*` tokens only.
  Weights are 400 / 500 / 600 (`b` too); the page title alone is 650, so `API Key` stands level with 订阅. Line height is `--lh` for text, `--lh-head` for headings, `--lh-num` for one-line figures;
  a box that clips its overflow keeps at least `--lh-head`, or descenders are cut. Only figures of 18 px and more are
  tracked tighter, never a heading that can be Chinese. Section intros and empty states stop at `--measure`.
  Headings and other one-idea lines use `text-wrap: balance`, running text `pretty`: balance would narrow it for nothing.
  A label that may hold an address or a name can break anywhere, or it runs into its value. `code` / `.mono` is for identifiers, paths and keys, matched in x-height
  to the text around it; status codes and other numbers use `.num`.
- **Proximity before lines**: space inside a group is smaller than space between groups, and a heading sits nearer its own
  card than the one above. A hairline separates label / value rows; it is left out where the grouping already says it (a
  child setting under its switch).
- **Phones** (below 768 px) follow the platform: tab bar, 44 px targets, inset grouped lists, full-screen details with a
  paging bar at the thumb, and bottom sheets for popups. Rows are laid out again, not squeezed.
- `light-dark()`, `:has()` and container queries are used without fallbacks (Chrome 123, Safari 17.5, Firefox 121).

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
detail, accounts, settings, system, layout from 390 px to 1920 px). `phone-details` guards the Design rules on
stat grids, chevrons and grouped details. Subscription writes that would contact
a provider or change subscription files are intercepted in the browser. The document check compares
`node scripts/ui-dev.cjs --print` byte for byte with the built demo, so rebuild after UI edits.
`--self-test` also verifies that each injected fault fails for the expected reason.
