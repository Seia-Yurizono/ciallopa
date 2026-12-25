#!/usr/bin/env python3
"""Real-browser user flows against the synthetic ui_demo without contacting a provider.

    uv run --no-project --with playwright==1.65.2 python scripts/ui-browser-check.py \
        [--demo target/debug/examples/ui_demo | --url http://127.0.0.1:8787] \
        [--self-test] [--check NAME] [--evidence DIR]

Each check drives the admin pages the way a user does in Chromium and states its expected result
independently of the page code (from the demo's fixed data or from the API). The demo seeds the
management users `demo-root`, `demo-admin` and `demo-viewer` with fixed synthetic passwords (see
USERS); the setup check starts a second demo with `UI_DEMO_UNCLAIMED=1` (no users).

Sign-in: the setup form (password-manager attributes, live rules, a second window that loses the
race), the login form (refused in place, password sent untrimmed), 修改密码 (hidden username, other
browsers signed out), generated passwords shown once as text, the user list per role, a demoted
admin whose page turns read-only after a 403, a sign-in as another user in a second tab that closes a
generated password shown in the first, and a viewer for whom every write control is disabled.
Pages: no console / page / CSP errors for each role, old paths redirect (the API Key tab of 订阅 →
/ui/keys), names containing markup stay text, the overview drills into requests with exact filters
(API Key `dev` lists no `dev-test` rows), a `?range=24h` link survives a remembered 7-day range and
a reload, request search / problem tabs / filter chips / request conditions / detail, the 请求内容
failure class and an overview total that matches the list it opens, a failed distribution refresh
shows no stale chart, subscription and API Key maintenance, the allowlist editor and its tags,
reset-card refresh and consume results, the share editor's live preview, quick shares and hints,
settings search / `@modified` grouped by section, save, the leave guard (links and Back) and
restart-only field names, runtime counters, a full-sidebar icon hover that the icon rail and reduced
motion skip, phone figure grids without holes, chevrons that stay in their row and grouped request
details, no sideways scrolling from 390 to 1920 px, two fuzzy-picked models whose link, reload and
chip removals keep list / counts / distribution totals equal, 筛选 and search candidates limited to
the active time range, no main-column shift from overlays under classic scrollbars, a desktop
request drawer that overlays the list, switches rows and returns focus, an overview regrouping that
keeps the scroll position, a 5h / 7d card that opens its subscription, an image-only cooldown that
leaves the subscription normal but offers 清除冷却, and native image rows (built-in image prices,
partly unpriced model groups, the image token split and its unknown state in request details).

`--self-test` also runs a check against a fault injected at a boundary the page does not control (an
HTTP reply, a DOM API, a style) and requires that run to fail with the expected message, so a check
that can no longer fail is reported. Exit 0 passed, 1 failed, 77 browser tooling unavailable.
"""
import argparse
import asyncio
import http.cookiejar
import json
import os
import re
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

try:
    from playwright.async_api import Error as PlaywrightError
    from playwright.async_api import TimeoutError as PlaywrightTimeout
    from playwright.async_api import async_playwright
except ImportError:
    print("playwright is not installed; run through `uv run --with playwright==1.65.2`", file=sys.stderr)
    sys.exit(77)

# crates/server/examples/ui_demo.rs: synthetic management users and their fixed passwords.
USERS = {"demo-root": "Demo-root-pass-1", "demo-admin": "Demo-admin-pass-1", "demo-viewer": "Demo-viewer-pass-1"}
EVIL = '<img src=x onerror="window.__xss=1">'  # the demo's account email, key label and model name
PAGES = ["/ui", "/ui/requests", "/ui/accounts", "/ui/keys", "/ui/users", "/ui/settings", "/ui/system"]
WAIT_MS = 15_000  # watchdog for one user-visible result, not a speed requirement
DEMO_BINARY = None  # --demo: the setup check starts its own unclaimed demo


class CheckFailed(Exception):
    pass


class Run:
    """One check in a fresh browser context; failures name the step and keep a screenshot."""

    def __init__(self, browser, base, evidence, name):
        self.browser, self.base, self.evidence, self.name = browser, base, evidence, name
        self.step_name = "start"
        self.page_errors, self.server_errors, self.console_errors = [], [], []
        self.expect_5xx = None  # a path whose 5xx replies the check injects itself

    async def open(self, viewport=(1280, 900), init_script=None, scrollbars=False):
        browser = self.browser
        if scrollbars:  # headless Chromium hides scrollbars by default; this run gets classic ones
            browser = self.own_browser = await self.browser.browser_type.launch(ignore_default_args=["--hide-scrollbars"])
        self.ctx = await browser.new_context(
            viewport={"width": viewport[0], "height": viewport[1]}, locale="zh-CN", has_touch=viewport[0] < 600)
        for script in [CSP_WATCH] + ([init_script] if init_script else []):
            await self.ctx.add_init_script(script)
        self.page = await self.ctx.new_page()
        self.page.set_default_timeout(WAIT_MS)
        self.page.on("pageerror", lambda e: self.page_errors.append(f"{self.step_name}: {e}"))
        self.page.on("console", self._console)
        self.page.on("response", self._response)
        return self.page

    def _console(self, msg):
        # Failed fetches are logged by the browser itself; the checks assert on their replies instead.
        if msg.type == "error" and not msg.text.startswith("Failed to load resource"):
            self.console_errors.append(f"{self.step_name}: {msg.text}")

    def _response(self, r):
        if r.url.startswith(self.base) and r.status >= 500 and not (self.expect_5xx and self.expect_5xx in r.url):
            self.server_errors.append(f"{self.step_name}: {r.status} {r.url}")

    def step(self, name):
        self.step_name = name

    def check(self, ok, what):
        if not ok:
            raise CheckFailed(f"{self.step_name}: {what}")

    async def close(self, failed):
        if getattr(self, "page", None) and not self.page.is_closed():
            if failed:
                try:
                    await self.page.screenshot(path=str(self.evidence / f"{self.name}.png"), full_page=True)
                except PlaywrightError:
                    pass
            await self.page.unroute_all(behavior="ignoreErrors")
        if getattr(self, "ctx", None):
            await self.ctx.close()
        if getattr(self, "own_browser", None):
            await self.own_browser.close()

    async def assert_clean(self):
        csp = await self.page.evaluate("() => window.__csp || []")
        self.check(not csp, f"CSP violations: {csp}")
        self.check(not self.page_errors, f"uncaught page errors: {self.page_errors}")
        self.check(not self.console_errors, f"console errors: {self.console_errors}")
        self.check(not self.server_errors, f"server errors: {self.server_errors}")


CSP_WATCH = """document.addEventListener('securitypolicyviolation', e =>
  (window.__csp ||= []).push(e.violatedDirective + ' ' + (e.blockedURI || e.sample || '')));"""


async def login(run, path="/ui", user="demo-root", password=None, page=None):
    """Signs in through the login form; a password other than the user's own expects a refusal."""
    page = page or run.page
    if path is not None:
        await page.goto(run.base + path)
    form = page.locator("form.login-card")
    await form.get_by_label("用户名", exact=True).fill(user)
    await form.get_by_label("密码", exact=True).fill(USERS[user] if password is None else password)
    await form.get_by_role("button", name="登录", exact=True).click()
    if password is None:
        try:
            await nav(page).wait_for()
        except PlaywrightTimeout:
            raise CheckFailed(f"{run.step_name}: main navigation never appeared after login as {user}")


def login_form(page):
    return page.locator("form.login-card").filter(has=page.get_by_role("heading", name="登录", exact=True))


def nav(page):
    return page.get_by_role("navigation", name="主导航").first


def query(page):
    return {k: v[0] for k, v in query_all(page).items()}


def query_all(page):
    return parse_qs(urlsplit(page.url).query)


def results(page):
    return page.get_by_role("region", name="筛选结果", exact=True)


async def record_rows(page):
    rows = results(page).locator("table tbody tr[data-key]")
    await rows.first.wait_for()
    return rows


async def column_texts(page, table, header):
    heads = [h.strip() for h in await table.locator("thead th").all_text_contents()]
    if header not in heads:
        raise CheckFailed(f"no {header!r} column in {heads}")
    i = heads.index(header) + 1
    return [t.strip() for t in await table.locator(f"tbody tr[data-key] td:nth-child({i})").all_text_contents()]


def is_list_reply(r, **want):
    """The first page of the filtered request list for exactly these query fields."""
    u = urlsplit(r.url)
    q = {k: v[0] for k, v in parse_qs(u.query).items()}
    return (r.request.method == "GET" and u.path == "/usage/v1/records" and "before_id" not in q
            and all(q.get(k) == v for k, v in want.items()))


async def rows_of(page, records):
    """Waits until the list shows exactly the rows of one reply (never an older table); returns its API Key column."""
    table = results(page).get_by_role("table", name="请求列表")
    ids = [r["request_id"] for r in records]
    await page.wait_for_function("""(ids) => { const rows = [...document.querySelectorAll(
        '[aria-label="筛选结果"] table tbody tr[data-key]')].map(r => r.dataset.key);
        return rows.length === ids.length && rows.every((k, i) => k === ids[i]); }""", arg=ids)
    return await column_texts(page, table, "API Key")


def answering(body):
    return lambda route: route.fulfill(json=body)


async def settled(page):
    await page.evaluate("() => new Promise(r => requestAnimationFrame(() => setTimeout(r, 0)))")


_SESSIONS = {}  # (base, user) → urllib opener holding that user's session cookie


def _opener(base, user, fresh=False):
    key = (base, user)
    if fresh or key not in _SESSIONS:
        opener = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(http.cookiejar.CookieJar()))
        req = urllib.request.Request(base + "/admin/v1/session/login", method="POST",
                                     data=json.dumps({"username": user, "password": USERS[user]}).encode(),
                                     headers={"Content-Type": "application/json"})
        with opener.open(req, timeout=30) as r:
            r.read()
        _SESSIONS[key] = opener
    return _SESSIONS[key]


def api(base, path, method="GET", body=None, headers=None, user="demo-root"):
    """The management API with a cookie session of `user` (signed in again when the session ended)."""
    for fresh in (False, True):
        req = urllib.request.Request(base + path, method=method, data=None if body is None else json.dumps(body).encode(),
                                     headers={"Content-Type": "application/json", **(headers or {})})
        try:
            with _opener(base, user, fresh).open(req, timeout=10) as r:
                return json.loads(r.read() or b"null")
        except urllib.error.HTTPError as e:
            if e.code != 401 or fresh:
                raise


# ---- checks -------------------------------------------------------------------------------------


async def check_login(run, fault=None):
    """A wrong password is refused in place (same form, values kept); the password is sent untrimmed;
    rate limits and gateway pages have their own message; the right password opens the overview."""
    page = await run.open(init_script=FORM_REMOUNT if fault == "form-remount" else None)
    if fault == "api-401":
        await page.route("**/admin/v1/session/login", lambda r: r.fulfill(status=401, json={"error": {"message": "x"}}))
    run.step("wrong password")
    await page.goto(run.base + "/ui")
    form = login_form(page)
    handle = await form.element_handle()
    await login(run, path=None, password="Wrong-password-1")
    await page.get_by_role("alert").filter(has_text="用户名或密码错误").wait_for()
    run.check(await handle.evaluate("e => e.isConnected"), "login form was remounted after a failed login")
    run.check(await form.get_by_label("用户名", exact=True).input_value() == "demo-root"
              and await form.get_by_label("密码", exact=True).input_value() == "Wrong-password-1",
              "a failed login cleared the fields")
    if not fault:
        run.step("password is sent as typed")
        sent = []

        async def capture(route):
            sent.append(route.request.post_data_json)
            await route.fulfill(status=401, json={"error": {"message": "invalid username or password"}})
        await page.route("**/admin/v1/session/login", capture, times=1)
        await form.get_by_label("用户名", exact=True).fill("  demo-root ")
        await form.get_by_label("密码", exact=True).fill("  spaced pass 1A  ")
        await form.get_by_role("button", name="登录", exact=True).click()
        await page.wait_for_function("() => document.querySelector('.login-err')?.textContent.includes('用户名或密码错误')")
        run.check(sent == [{"username": "demo-root", "password": "  spaced pass 1A  "}], f"login body {sent}")
        for status, mime, message in [(429, "application/json", "登录尝试过多"), (200, "text/html", "网关要求重新登录")]:
            run.step(f"authentication {status} {mime}")
            await page.route("**/admin/v1/session/login", lambda r: r.fulfill(status=status, content_type=mime, body="{}"), times=1)
            await form.get_by_role("button", name="登录", exact=True).click()
            await page.get_by_role("alert").filter(has_text=message).wait_for()
    run.step("right password")
    await login(run, path=None)
    run.check(not await handle.evaluate("e => e.isConnected"), "login form still mounted")
    await page.get_by_role("button", name=re.compile("^请求量")).wait_for()
    await run.assert_clean()


# A login form that is rebuilt after an error loses the browser's link between the typed values and
# the password manager's prompt.
FORM_REMOUNT = """new MutationObserver(() => { const err = document.querySelector('.login-err');
  if (err && err.textContent && !window.__remounted) { window.__remounted = 1;
    const f = err.closest('form'); f.replaceWith(f.cloneNode(true)); } })
  .observe(document, {subtree: true, childList: true, characterData: true});"""


async def check_session(run, fault=None):
    """Observe the real polling callback and the Cookie shared between two tabs."""
    page = await run.open(init_script="""const interval = window.setInterval;
        window.setInterval = (fn, ms, ...args) => {
          if (ms === 30000) window.firePoll = fn;
          if (ms === 5000) window.fireRuntimePoll = fn;
          return interval(fn, ms, ...args);
        };""")
    requests = []
    page.on("request", lambda r: requests.append(r) if "/v1/" in r.url else None)
    other = await run.ctx.new_page()
    other.set_default_timeout(WAIT_MS)
    run.step("anonymous tab")
    await other.goto(run.base + "/ui")
    await login_form(other).wait_for()
    run.step("shared login")
    await login(run, "/ui/requests")
    await nav(other).wait_for()
    await page.wait_for_load_state("networkidle")
    run.check([urlsplit(r.url).path for r in requests[:2]] == ["/admin/v1/session", "/admin/v1/session/login"],
              "initial requests must probe then log in")
    cookies = [c for c in await run.ctx.cookies() if c["name"] == "ciallopa_session"]
    run.check(len(cookies) == 1 and cookies[0]["httpOnly"] and cookies[0]["sameSite"] == "Lax",
              "missing HttpOnly Lax session cookie")
    run.check(not await page.evaluate("pw => JSON.stringify([localStorage, sessionStorage]).includes(pw)", USERS["demo-root"]),
              "password in browser storage")
    run.step("automatic refresh")
    start = len(requests)
    async with page.expect_response(lambda r: urlsplit(r.url).path == "/usage/v1/records"):
        await page.evaluate("window.firePoll()")
    await page.wait_for_load_state("networkidle")
    polls = requests[start:]
    run.check(polls and all(r.headers.get("x-ciallopa-background") == "1" for r in polls),
              "automatic refresh counted as activity")
    run.step("filter change after automatic refresh")
    async with page.expect_response(lambda r: urlsplit(r.url).path == "/usage/v1/records"):
        await page.get_by_role("radiogroup", name="时间范围", exact=True).get_by_role("radio", name="7 天", exact=True).click()
    run.step("runtime poll")
    system = nav(page).get_by_role("link", name="系统", exact=True)
    run.check(await system.is_visible(), "missing 系统 navigation link")
    await system.click()
    await page.get_by_role("region", name="实时指标", exact=True).wait_for()
    await page.wait_for_function("typeof window.fireRuntimePoll === 'function'")
    async with page.expect_request("**/admin/v1/runtime") as runtime:
        await page.evaluate("window.fireRuntimePoll()")
    poll = await runtime.value
    run.check(poll.headers.get("x-ciallopa-background") == "1", "runtime poll counted as activity")
    polls.append(poll)
    run.step("manual refresh and logout")
    async with page.expect_response(lambda r: urlsplit(r.url).path == "/admin/v1/runtime"):
        await page.get_by_role("button", name="刷新", exact=True).click()
    await page.get_by_title("退出登录", exact=True).click()
    await page.get_by_role("button", name="退出登录", exact=True).last.click()
    for tab in (page, other):
        await login_form(tab).wait_for()
    run.check(not any(c["name"] == "ciallopa_session" for c in await run.ctx.cookies()), "cookie survived logout")
    run.check(all("authorization" not in r.headers for r in requests), "UI sent Authorization")
    run.check(all("x-ciallopa-background" not in r.headers for r in requests if r not in polls),
              "interactive request marked as background")
    await run.assert_clean()


async def check_clean_and_redirects(run, fault=None):
    """Every page loads without console / CSP errors; the old API Key tab of 订阅 opens /ui/keys."""
    page = await run.open(init_script=INLINE_STYLE if fault == "inline-style" else None)
    for user in ["demo-viewer", "demo-admin", "demo-root"]:
        await run.ctx.clear_cookies()
        await login(run, user=user)
        for width in [1280, 390]:
            await page.set_viewport_size({"width": width, "height": 844})
            for path in PAGES:
                run.step(f"{user} {path} at {width}px")
                await page.goto(run.base + path)
                await page.locator("main .card, main table, main .sec-list").first.wait_for()
                await page.wait_for_load_state("networkidle")
                wide = await page.evaluate("() => document.documentElement.scrollWidth - innerWidth")
                run.check(wide <= 0, f"the page scrolls sideways by {wide}px")
    await page.set_viewport_size({"width": 1280, "height": 900})
    page = run.page = await run.ctx.new_page()  # a fresh history: Chromium caps history.length at 50
    page.set_default_timeout(WAIT_MS)
    page.on("pageerror", lambda e: run.page_errors.append(f"{run.step_name}: {e}"))
    page.on("console", run._console)
    for old, want in [("/ui/accounts?tab=keys", "/ui/keys"), ("/ui/accounts?tab=keys&user=dev", "/ui/keys?key=dev"),
                      ("/ui/keys?user=dev", "/ui/keys?key=dev")]:
        run.step(old)
        await page.goto(run.base + "/ui")
        await nav(page).wait_for()
        before = await page.evaluate("history.length")
        await page.evaluate("url => { history.pushState(null, '', url); dispatchEvent(new PopStateEvent('popstate')); }", old)
        tab = nav(page).get_by_role("link", name="API Key", exact=True)
        await tab.wait_for()
        await page.get_by_role("table", name="API Key 列表", exact=True).wait_for()
        run.check(page.url == run.base + want, f"{old} landed on {page.url}, want {want}")
        run.check(await page.evaluate("history.length") == before + 1, f"{old}: the rewrite added a history entry")
        await page.goto(run.base + old)
        await page.get_by_role("table", name="API Key 列表", exact=True).wait_for()
        run.check(page.url == run.base + want, f"{old} loaded at {page.url}, want {want}")
        run.check(await tab.get_attribute("aria-current") == "page", "the API Key page is not selected")
        if "key=dev" in want:
            await page.get_by_role("dialog", name="dev", exact=True).wait_for()
    await run.assert_clean()


async def check_navigation(run, fault=None):
    page = await run.open()
    requested = []
    page.on("request", lambda r: requested.append(urlsplit(r.url).path))
    await login(run)
    await page.get_by_role("table", name="分组明细").wait_for()
    await page.wait_for_load_state("networkidle")
    labels = ["概览", "请求", "订阅", "API Key", "用户", "设置", "系统"]
    links = nav(page).get_by_role("link")
    desktop = await links.evaluate_all("es => es.map(e => e.ariaLabel || e.innerText.trim())")
    top = await page.locator(".topbar").text_content()
    load = await page.get_by_text("实时负载", exact=True).count()
    runtime = requested.count("/admin/v1/runtime")
    await page.set_viewport_size({"width": 390, "height": 844})
    await nav(page).get_by_role("link", name="更多", exact=True).click()
    more = page.locator("main").get_by_role("link")
    await more.first.wait_for()
    mobile = [s.strip() for s in await more.all_inner_texts()]
    run.check(desktop == labels and mobile == labels[3:] and "出口：" not in top and not load and not runtime,
              f"navigation {desktop}, 更多 {mobile}, topbar {top!r}, 实时负载 {load}, runtime requests {runtime}")
    run.check(await more.last.get_attribute("href") == "/ui/system", "更多 → 系统 has the wrong target")
    run.step("更多 page: user, password, appearance, logout")
    main = page.locator("main")
    me = main.locator(".me-row")
    run.check(await me.get_by_text("demo-root", exact=True).is_visible() and await me.get_by_text("root", exact=True).is_visible(),
              "更多 does not show the signed-in user and role")
    for name in ["修改密码", "退出登录"]:
        run.check(await main.get_by_role("button", name=name, exact=True).is_visible(), f"更多 has no {name}")
    run.check(await main.get_by_text("外观与刷新", exact=True).is_visible(), "更多 has no 外观与刷新")
    run.step("phone tab bar")
    tabbar = page.locator("nav.tabbar")
    tabs = [t.strip() for t in await tabbar.get_by_role("link").evaluate_all("es => es.map(e => e.ariaLabel)")]
    run.check(tabs == ["概览", "请求", "订阅", "更多"], f"tab bar {tabs}")
    for path in ["/ui/keys", "/ui/users", "/ui/settings", "/ui/system"]:
        await page.goto(run.base + path)
        current = tabbar.get_by_role("link", name="更多", exact=True)
        await current.wait_for()
        run.check(await current.get_attribute("aria-current") == "page", f"更多 is not highlighted on {path}")
    run.step("desktop groups")
    await page.set_viewport_size({"width": 1280, "height": 900})
    groups = [g.strip() for g in await page.locator(".side-nav .nav-g").all_inner_texts()]
    run.check(groups == ["监控", "资源", "配置"], f"sidebar groups {groups}")
    await run.assert_clean()


async def check_system_redirects(run, fault=None):
    page = await run.open(viewport=(1280, 480))
    await login(run)
    errors = []
    for old, target in [("runtime", "/ui/system"), ("prices", "/ui/system#prices")]:
        run.step(f"legacy #{old}")
        before = await page.evaluate("history.length")
        await page.goto(run.base + "/ui/settings#" + old)
        await nav(page).wait_for()
        if page.url != run.base + target:
            errors.append(f"#{old} landed on {page.url}, want {target}")
            continue
        run.check(await page.evaluate("history.length") == before + 1, "redirect added a history entry")
        if old == "prices":
            prices = page.get_by_role("region", name="本地价格表", exact=True)
            await prices.get_by_text("未定价模型", exact=True).wait_for()
            await page.wait_for_function("""e => {
                const r = e.getBoundingClientRect();
                return r.top < innerHeight && r.bottom > 0;
            }""", arg=await prices.element_handle())
    run.check(not errors, "; ".join(errors))
    await run.assert_clean()


async def check_system(run, fault=None):
    page = await run.open()
    await login(run, "/ui/system")
    await page.wait_for_load_state("networkidle")
    run.step("system status")
    names = ["实时指标", "配置状态", "出口与客户端标识", "用量记录", "拒绝次数", "本地价格表"]
    cards = {name: page.get_by_role("region", name=name, exact=True) for name in names}
    missing = [name for name, card in cards.items() if not await card.is_visible()]
    run.check(page.url == run.base + "/ui/system" and not missing, f"landed on {page.url}, missing regions {missing}")
    system = nav(page).get_by_role("link", name="系统", exact=True)
    run.check(await system.get_attribute("aria-current") == "page" and await system.get_attribute("href") == "/ui/system",
              "系统 is not the current navigation link")
    for value in ["2 / 64", "1 / 24"]:
        run.check(await cards["实时指标"].get_by_text(value, exact=True).is_visible(), f"missing runtime capacity {value}")
    refused = await cards["拒绝次数"].locator(".kv-row").filter(has_text="并发上限").locator("dd").text_content()
    run.check(refused.strip() == "1", f"inflight refusals show {refused!r}, the demo made 1")
    fp = api(run.base, "/usage/v1/client-fingerprint")
    identity = await cards["出口与客户端标识"].inner_text()
    run.check("直连" in identity and fp["user_agent"] in identity, f"missing egress or client identity: {identity}")
    directory = api(run.base, "/admin/v1/accounts")["auth_files"]["dir"]
    run.check(directory in await page.locator("main").inner_text(), "missing subscription directory")
    run.step("reload settings")
    async with page.expect_response(lambda r: r.request.method == "POST" and r.url.endswith("/config/reload")) as reload:
        await cards["配置状态"].get_by_role("button", name="重新加载配置", exact=True).click()
    run.check((await reload.value).ok, "config reload failed")
    await run.assert_clean()


async def check_reload_failure(run, fault=None):
    page = await run.open()
    await login(run, "/ui/system")
    await page.wait_for_load_state("networkidle")
    run.step("failed reload still refreshes system data")
    button = page.get_by_role("region", name="配置状态", exact=True).get_by_role("button", name="重新加载配置")
    run.check(await button.is_visible(), "system has no reload button in 配置状态")
    run.expect_5xx = "/admin/v1/config/reload"
    message = "demo reload rejected"
    await page.route("**" + run.expect_5xx, lambda r: r.fulfill(status=500, json={"error": {"message": message}}))
    reads = []
    page.on("request", lambda r: reads.append(urlsplit(r.url).path) if r.method == "GET" else None)
    async with page.expect_response(lambda r: r.request.method == "POST" and r.url.endswith("/config/reload")) as reply:
        await button.click()
    run.check((await reply.value).status == 500, "reload failure was not injected")
    await page.get_by_text(message, exact=False).first.wait_for()
    await page.wait_for_load_state("networkidle")
    missing = {"/admin/v1/" + key for key in ("config", "prices", "accounts")} - set(reads)
    run.check(not missing, f"missing GET after reload failed: {sorted(missing)}")
    await run.assert_clean()


# Through the DOM: the CSP has no 'unsafe-inline', so a style attribute is a violation.
INLINE_STYLE = "document.addEventListener('DOMContentLoaded', () => document.body.setAttribute('style', 'color: red'));"


async def check_names_as_text(run, fault=None):
    """Names stay text, including the unpriced model on the system page."""
    page = await run.open(init_script={"names-as-html": NAMES_AS_HTML, "uncaught": UNCAUGHT}.get(fault))
    await login(run)
    for path in ["/ui", "/ui/requests?range=7d&model=" + EVIL, "/ui/accounts", "/ui/keys", "/ui/users", "/ui/system"]:
        run.step(path.split("&")[0])
        await page.goto(run.base + path)
        if path == "/ui":
            await page.get_by_role("radiogroup", name="分组", exact=True).get_by_role("radio", name="API Key", exact=True).click()
        if path == "/ui/users":  # no name there carries markup; the page still renders without building any
            await page.get_by_role("table", name="用户列表", exact=True).wait_for()
            run.check(await page.evaluate("() => document.querySelectorAll('img[src=\"x\"], [onerror]').length") == 0,
                      "the users page built markup")
            continue
        if path == "/ui/system":
            await page.wait_for_load_state("networkidle")
            prices = page.get_by_role("region", name="本地价格表", exact=True)
            run.check(await prices.is_visible(), "missing system price table")
        # Rendered either way: as visible text, or as an element built from the name's markup.
        await page.wait_for_function(NAME_RENDERED, arg=EVIL)
        made = await page.evaluate("() => document.querySelectorAll('img[src=\"x\"], [onerror]').length")
        run.check(made == 0, f"{made} element(s) were built from a name's markup")
        run.check(await page.evaluate("() => window.__xss") is None, "a rendered name executed markup")
        if path == "/ui/system":
            run.check(EVIL in await prices.inner_text(), "unpriced model missing from system prices")
    await run.assert_clean()


NAME_RENDERED = """(name) => !!document.querySelector('[onerror]') || [...document.querySelectorAll('main *')]
  .some(e => e.children.length === 0 && e.offsetParent && e.textContent.includes(name))"""
# An escaping regression anywhere: text given to createTextNode or textContent is parsed as HTML.
NAMES_AS_HTML = """(() => { const parse = v => { const t = document.createElement('template');
    t.innerHTML = String(v); return t.content; };
  Document.prototype.createTextNode = function (v) { return parse(v); };
  const d = Object.getOwnPropertyDescriptor(Node.prototype, 'textContent');
  Object.defineProperty(Node.prototype, 'textContent', { configurable: true, get: d.get,
    set(v) { if (this instanceof Element) { this.replaceChildren(parse(v)); } else d.set.call(this, v); } });
  const data = Object.getOwnPropertyDescriptor(CharacterData.prototype, 'data');
  Object.defineProperty(CharacterData.prototype, 'data', { configurable: true, get: data.get,
    set(v) { if (this.parentNode && /</.test(v)) { this.parentNode.replaceChild(parse(v), this); } else data.set.call(this, v); } });
})();"""
UNCAUGHT = "window.addEventListener('load', () => setTimeout(() => { throw new Error('injected'); }, 0));"


async def check_overview_drilldown(run, fault=None):
    """KPIs show; the API Key group row for `dev` opens requests of exactly `dev` (never `dev-test`)."""
    page = await run.open()
    if fault == "exact-dropped":  # the server forgets exact matching
        await page.route("**/usage/v1/records?*", lambda r: r.continue_(url=r.request.url.replace("exact_key=1", "exact_key=0")))
    await login(run, "/ui?range=7d")
    run.step("KPIs")
    for label in ["请求量", "失败率", "TTFT p50", "耗时 p50", "Token", "参考费用"]:
        await page.locator(".kpi").filter(has=page.get_by_text(label, exact=True)).first.wait_for()
    await page.get_by_text("可用订阅", exact=True).wait_for()
    await page.get_by_text("性能明细", exact=True).wait_for()
    want = api(run.base, "/usage/v1/summary?group=&from=0&to=%d&exclude_prewarm=1" % (time.time() * 1000 + 6e4))
    run.check(want["summary"]["total"]["count"] > 0, "the demo has no requests")
    run.step("failure classes")
    await page.get_by_role("button", name="失败率与分类", exact=True).click()
    classes = page.get_by_role("region", name="失败分类", exact=True)
    request = classes.get_by_role("button", name=re.compile("^请求内容"))
    await request.wait_for()
    run.check(await request.is_enabled(), "the 请求内容 failure class shows no failures")
    await request.click()
    await page.wait_for_url(re.compile(r"/ui/requests\?"))
    q = query(page)
    run.check(q.get("failure_class") == "request" and "include_prewarm" not in q, f"drill-down URL {page.url}")
    run.step("KPI total reconciles with the request list")
    await page.go_back()
    kpi = page.get_by_role("button", name=re.compile("^请求量"))
    value = kpi.filter(has_text=re.compile(r"\d"))
    count = re.sub(r"\D", "", await value.text_content())
    async with page.expect_response(lambda r: is_list_reply(r, exclude_prewarm="1", limit="50")) as reply:
        await kpi.click()
    total = (await (await reply.value).json())["total"]
    run.check(str(total) == count, f"the overview counts {count} requests, the list it opens has {total}")
    await results(page).get_by_text(re.compile("共 [\\d,]+ 条")).wait_for()
    await page.go_back()
    run.step("group by API Key")
    await page.get_by_role("radiogroup", name="分组", exact=True).get_by_role("radio", name="API Key", exact=True).click()
    groups = page.get_by_role("table", name="分组明细", exact=True)
    row = groups.locator('tbody tr[data-key="dev"]')
    caps = await row.locator("td").last.text_content()
    run.check(caps.strip() == "3", f"超额拦截 for dev shows {caps!r}, the demo has 3")
    await row.click()
    run.step("requests of dev")
    await page.wait_for_url(re.compile(r"/ui/requests\?"))
    q = query(page)
    run.check(q.get("key") == "dev" and q.get("exact_key") == "1" and q.get("range") == "7d", f"drill-down URL {page.url}")
    chips = results(page).get_by_role("group", name="筛选条件", exact=True)
    await chips.get_by_role("button", name="移除筛选 API Key dev", exact=True).wait_for()
    await record_rows(page)
    users = await column_texts(page, results(page).get_by_role("table", name="请求列表"), "API Key")
    run.check(users and set(users) == {"dev"}, f"rows other than dev: {sorted(set(users) - {'dev'})}")
    run.step("a 5h / 7d card opens its subscription")
    await page.goto(run.base + "/ui?range=7d")
    card = page.locator(".quota-acct").nth(1)
    account = parse_qs(urlsplit(await card.get_attribute("href")).query)["account"][0]
    await card.click()
    await page.get_by_role("dialog", name=re.compile("^" + re.escape(account))).wait_for()
    run.check(urlsplit(page.url).path == "/ui/accounts", f"the card opened {page.url}")
    await run.assert_clean()


async def check_range_survives(run, fault=None):
    """D1: an explicit ?range=24h is kept over a remembered 7-day range, after a reload too."""
    page = await run.open(init_script=REMEMBER_7D + (DROP_RANGE if fault == "range-dropped" else ""))
    await login(run, "/ui/requests?range=24h")
    seg = page.get_by_role("radiogroup", name="时间范围", exact=True)
    for step in ["after login", "after reload"]:
        run.step(step)
        await record_rows(page)
        run.check(query(page).get("range") == "24h", f"range=24h did not survive: {page.url}")
        checked = await seg.get_by_role("radio", checked=True).text_content()
        run.check(checked.strip() == "24h", f"the range control shows {checked!r}")
        await page.reload()
    run.step("no range in the link")
    await page.goto(run.base + "/ui/requests")
    await record_rows(page)
    run.check(query(page).get("range") == "7d", f"a link without a range did not use the remembered 7d: {page.url}")
    await run.assert_clean()


REMEMBER_7D = "localStorage.setItem('ciallopa_range', '7d');"
# A link whose range is lost before the page sees it.
DROP_RANGE = """(() => { const u = new URL(location.href); if (u.searchParams.has('range')) {
  u.searchParams.delete('range'); history.replaceState(null, '', u); } })();"""


async def check_request_layout(run, fault=None):
    page = await run.open()
    await login(run, "/ui/requests?range=7d")
    await record_rows(page)
    top = page.locator(".topbar")
    time_range = await top.get_by_role("radiogroup", name="时间范围", exact=True).is_visible()
    filters = await top.get_by_role("button", name="筛选", exact=True).is_visible()
    dist = page.get_by_role("region", name="请求分布", exact=True)
    svg = dist.locator(".chart-box svg").first
    await svg.wait_for()
    tabs = page.get_by_role("tablist", name="问题分组", exact=True)
    nested = await results(page).get_by_role("region", name="请求分布", exact=True).count()
    height = (await svg.bounding_box())["height"]
    gap = (await tabs.bounding_box())["y"] - await dist.evaluate("e => e.getBoundingClientRect().bottom")
    run.check(time_range and filters and not nested and height <= 80 and gap >= 0,
              f"topbar range={time_range}, filter={filters}, distribution inside results={nested}, "
              f"SVG {height}px, gap before tabs {gap}px")
    await run.assert_clean()


async def check_request_columns(run, fault=None):
    page = await run.open()
    await login(run, "/ui/requests?range=7d&key=dev-test&exact_key=1")
    rows = await record_rows(page)
    table = results(page).get_by_role("table", name="请求列表")
    want = ["时间", "状态", "模型", "API Key", "订阅", "耗时"]
    errors = []
    for width in [768, 1024, 1280, 1440]:
        run.step(f"request columns at {width}px")
        await page.set_viewport_size({"width": width, "height": 900})
        await settled(page)
        heads = [s.strip() for s in await table.get_by_role("columnheader").all_inner_texts()]
        if width >= 1280 and heads != want:
            errors.append(f"{width}px headers {heads}, want {want}")
        sub = table.get_by_role("columnheader", name="订阅", exact=True)
        stamp = table.get_by_role("columnheader", name="时间", exact=True)
        run.check(await sub.is_visible() and await stamp.is_visible(), f"missing 订阅 or 时间 in {heads}")
        if fault == "narrow-subscription" and width == 768:
            await sub.evaluate(NARROW_SUBSCRIPTION)
        w = await sub.evaluate("e => e.getBoundingClientRect().width")
        if w < 96:
            errors.append(f"{width}px subscription column too narrow: {w}px < 96px")
        i = await stamp.evaluate("e => e.cellIndex + 1")
        cells = rows.locator(f"td:nth-child({i})")
        stamps = [t.strip() for t in await cells.all_inner_texts()]
        run.check(len(stamps) == await rows.count() and all(re.fullmatch(r"\d\d-\d\d \d\d:\d\d:\d\d", s) for s in stamps),
                  f"missing multi-day timestamps: {stamps[:3]}")
        clipped = await cells.evaluate_all("""cells => cells.filter(c => {
            const r = document.createRange(); r.selectNodeContents(c);
            const text = r.getBoundingClientRect(), box = c.getBoundingClientRect();
            return !c.clientWidth || c.scrollWidth > c.clientWidth || text.right > box.right || text.left < box.left ||
              [...c.querySelectorAll('*')].some(e => e.clientWidth && e.scrollWidth > e.clientWidth);
        }).map(c => c.innerText)""")
        if clipped:
            errors.append(f"{width}px clipped timestamps: {clipped[:3]}")
    run.check(not errors, "; ".join(errors))
    await run.assert_clean()


# Let the other columns absorb the freed space even in a fixed-layout table.
NARROW_SUBSCRIPTION = """th => {
    const sheet = document.styleSheets[0], row = 'main table[aria-label="请求列表"] tr > ';
    const column = ':nth-child(' + (th.cellIndex + 1) + ')';
    sheet.insertRule(row + ':not(' + column + ') { width: auto !important }', sheet.cssRules.length);
    sheet.insertRule(row + column + ' { width: 26px !important; min-width: 0 !important; ' +
        'max-width: 26px !important; padding-inline: 0 !important }', sheet.cssRules.length);
}"""


async def check_request_search(run, fault=None):
    """Search picks an API Key exactly, a 16-hex id opens its record, problem tabs and chips change one filter."""
    page = await run.open()
    await login(run, "/ui/requests?range=7d")
    rows = await record_rows(page)
    box = page.get_by_role("combobox", name="搜索请求", exact=True)
    run.step("inspect an upstream response")
    async with page.expect_response(lambda r: r.url.endswith("/detail")) as detail:
        await rows.first.click()
    run.check((await detail.value).ok, "request detail was not fetched")
    await page.get_by_text(re.compile("^响应体")).first.click()
    await page.get_by_role("dialog").get_by_role("button", name="关闭", exact=True).click()
    run.step("search an API Key")
    await box.fill("dev-t")
    async with page.expect_response(lambda r: is_list_reply(r, key="dev-test", exact_key="1")) as reply:
        await page.get_by_role("listbox", name="搜索建议").get_by_role("option").filter(has_text="dev-test").first.click()
    run.check(query(page).get("exact_key") == "1", f"choosing an API Key did not filter exactly: {page.url}")
    records = (await (await reply.value).json())["records"]
    users = await rows_of(page, records)
    run.check(set(users) == {"dev-test"}, f"rows other than dev-test: {sorted(set(users))}")
    run.step("multi-day request timestamps")
    run.check(min(r["ts_ms"] for r in records) < (time.time() - 86400) * 1000,
              "the demo did not supply a record from an earlier day")
    stamps = await column_texts(page, results(page).get_by_role("table", name="请求列表"), "时间")
    run.check(len(stamps) == len(records) and all(re.fullmatch(r"\d{2}-\d{2} \d{2}:\d{2}:\d{2}", s) for s in stamps),
              f"expected MM-DD HH:MM:SS throughout the timestamp column, got {stamps}")
    run.step("remove the chip")
    await page.get_by_role("button", name="移除筛选 API Key dev-test", exact=True).click()
    await page.wait_for_function("() => !new URLSearchParams(location.search).has('key')")
    run.check("exact_key" not in query(page), f"the chip left exact_key behind: {page.url}")
    run.step("open a record by id")
    rid = await (await record_rows(page)).nth(3).get_attribute("data-key")
    await box.fill(rid)
    await box.press("Enter")
    aside = page.get_by_role("dialog", name="请求 " + rid, exact=True)
    await aside.get_by_text("HTTP 状态").wait_for()
    run.check(query(page).get("id") == rid, f"the record id is not in the URL: {page.url}")
    await aside.get_by_role("button", name="关闭", exact=True).click()
    await aside.wait_for(state="detached")
    run.step("problem tabs and causes")
    tabs = page.get_by_role("tablist", name="问题分组", exact=True)
    await tabs.get_by_role("tab", name=re.compile("^失败")).click()
    causes = results(page).get_by_role("group", name="原因", exact=True)
    pill = causes.locator("button:not([disabled])").nth(1)
    await pill.click()
    await page.wait_for_function("() => new URLSearchParams(location.search).has('cause')")
    run.check(query(page).get("problem") == "error", f"problem tab not in the URL: {page.url}")
    async with page.expect_response(lambda r: is_list_reply(r) and "problem" not in parse_qs(urlsplit(r.url).query)) as reply:
        await tabs.get_by_role("tab", name=re.compile("^全部")).click()
    await page.wait_for_function("() => !new URLSearchParams(location.search).has('problem')")
    run.check("cause" not in query(page), f"switching to 全部 kept the cause: {page.url}")
    await rows_of(page, (await (await reply.value).json())["records"])
    run.step("request conditions draft")
    trigger = results(page).get_by_role("button", name="请求条件", exact=True)
    more = page.get_by_role("dialog", name="请求条件", exact=True)
    requests = []

    def track_list(request):
        if urlsplit(request.url).path == "/usage/v1/records":
            requests.append(request.url)

    page.on("request", track_list)
    before = page.url
    await trigger.click()
    await more.get_by_role("radio", name="Flex", exact=True).click()
    await page.locator("main").click(position={"x": 4, "y": 4})
    await more.wait_for(state="hidden")
    await settled(page)
    run.check(page.url == before and await trigger.is_visible() and not requests,
              f"canceling request conditions changed the URL or fetched records: {page.url}, {requests}")
    await trigger.click()
    flex_option = more.get_by_role("radio", name="Flex", exact=True)
    run.check(not await flex_option.is_checked(), "the canceled Flex draft was kept")
    await flex_option.click()
    await settled(page)
    run.check(page.url == before and not requests, f"editing request conditions fetched records: {requests}")
    page.remove_listener("request", track_list)
    run.step("apply request conditions")
    async with page.expect_response(lambda r: is_list_reply(r, tier="flex")) as reply:
        await more.get_by_role("button", name="应用", exact=True).click()
    flex = await (await reply.value).json()
    await rows_of(page, flex["records"])
    await more.wait_for(state="hidden")
    await results(page).get_by_role("button", name=re.compile("^请求条件")).click()
    await more.locator("label.switch", has_text="重试 / 换订阅").click()
    await more.get_by_role("checkbox", name="上游", exact=True).click()
    async with page.expect_response(lambda r: is_list_reply(r, tier="flex", retried="1", source="upstream")) as reply:
        await more.get_by_role("button", name="应用", exact=True).click()
    both = await (await reply.value).json()
    await rows_of(page, both["records"])
    run.check(both["total"] < flex["total"], f"retried + upstream source did not narrow {flex['total']} Flex rows")
    await more.wait_for(state="hidden")
    chips = results(page).get_by_role("group", name="筛选条件", exact=True)
    for chip in ["服务档位 Flex", "重试 / 换订阅 是", "错误来源 上游"]:
        run.check(await chips.get_by_role("button", name="移除筛选 " + chip, exact=True).count() == 1, f"no chip for {chip}")
    run.step("include_prewarm toggle")
    await page.goto(run.base + "/ui/requests?range=30d")
    await record_rows(page)
    biz_total = api(run.base, "/usage/v1/records?from=0&limit=1&exclude_prewarm=1")["total"]
    all_total = api(run.base, "/usage/v1/records?from=0&limit=1")["total"]
    run.check(all_total > biz_total, f"demo should have prewarm rows: all={all_total}, biz={biz_total}")
    await results(page).get_by_text("共 %s 条" % format(biz_total, ","), exact=True).wait_for()
    await results(page).get_by_role("button", name="请求条件", exact=True).click()
    await more.locator("label.switch", has_text="含预热").click()
    async with page.expect_response(lambda r: is_list_reply(r, limit="50") and "exclude_prewarm" not in parse_qs(urlsplit(r.url).query)) as reply:
        await more.get_by_role("button", name="应用", exact=True).click()
    with_prewarm = await (await reply.value).json()
    run.check(with_prewarm["total"] == all_total and query(page).get("include_prewarm") == "1",
              f"include_prewarm did not include prewarm rows: got {with_prewarm.get("total")}, want {all_total}, url={page.url}")
    prewarm_chip = results(page).get_by_role("group", name="筛选条件", exact=True).get_by_role("button", name="移除筛选 预热 含", exact=True)
    run.check(await prewarm_chip.count() == 1, "no chip for 预热 含")
    async with page.expect_response(lambda r: is_list_reply(r, exclude_prewarm="1", limit="50")) as reply:
        await prewarm_chip.click()
    back_to_biz = await (await reply.value).json()
    run.check(back_to_biz["total"] == biz_total and "include_prewarm" not in query(page),
              f"removing 预热 含 chip did not restore default: got {back_to_biz.get("total")}, want {biz_total}, url={page.url}")
    run.step("D4: one removal clears one filter")
    await page.goto(run.base + "/ui/requests?range=7d&failure_class=quota&model=gpt-5.5")
    await nav(page).wait_for()  # session and metadata load after document navigation
    chip = page.get_by_role("button", name="移除筛选 失败 额度", exact=True)
    run.check(await chip.count() == 1, f"the failure-class chip is shown {await chip.count()} times")
    await chip.click()
    await page.wait_for_function("() => !new URLSearchParams(location.search).has('failure_class')")
    run.check(query(page).get("model") == "gpt-5.5", f"removing one chip touched another filter: {page.url}")
    await run.assert_clean()


async def check_observation(run, card, observation):
    fields = ["prep_ms", "cred_ms", "hold_ms", "headers_at_ms", "send_to_headers_ms",
              "response_id", "upstream_request_id", "down_incomplete"]
    expected = [k for k in fields if observation.get(k) not in (None, "")]
    n = await card.locator("dt:visible").count()
    run.check(n == len(expected), f"诊断耗时 lists {n} rows for {expected}")
    run.check(not await card.get_by_text("—", exact=True).count(), "empty observation value shown")


async def check_sparse_detail(run, fault=None):
    """The demo timings are complete. Supply a sparse observation, including a zero and a false."""
    page = await run.open()
    await login(run, "/ui/requests?range=7d&thread=demo-obs-thread")
    rows = await record_rows(page)
    rid = await rows.first.get_attribute("data-key")
    path = f"/usage/v1/records/{rid}/observation"
    data = api(run.base, path)
    data.update(prep_ms=0, cred_ms=None, response_id="", down_incomplete=False)
    await page.route("**" + path, answering(data))
    await rows.first.click()
    dialog = page.get_by_role("dialog", name="请求 " + rid, exact=True)
    obs = dialog.get_by_role("region", name="诊断耗时", exact=True)
    await obs.wait_for()
    await check_observation(run, obs, data)
    await run.assert_clean()


async def check_next_steps(run, fault=None):
    """Use the demo's connect timeout and its real attempt chain, varying just the action and account."""
    page = await run.open()
    record = api(run.base, "/usage/v1/records?from=0&error=timeout_connect&limit=1")["records"][0]
    rid = record["request_id"]
    path = "/usage/v1/records/" + rid
    reply = api(run.base, path)
    await page.route("**" + path, answering(reply))
    await login(run, "/ui/requests?range=7d&error=timeout_connect")
    row = results(page).locator(f'tr[data-key="{rid}"]')
    dialog = page.get_by_role("dialog", name="请求 " + rid, exact=True)
    cases = [("egress", "alice", "/ui/settings#network"), ("/ui/keys", None, "/ui/keys")]
    for action in ["refresh_quota", "account", "cooldown"]:
        cases.extend([(action, "alice", "/ui/accounts?account=alice"), (action, None, "/ui/accounts")])
    missing = []
    for action, account, href in cases:
        run.step(f"next step {action}, account {account}")
        reply["record"].update(next=[action], account=account)
        await row.click()
        await dialog.get_by_text("HTTP 状态", exact=True).wait_for()
        link = dialog.locator(f'a[href="{href}"]')
        if not await link.is_visible():
            missing.append(f"{action}/{account} → {href}")
        await page.keyboard.press("Escape")
        await dialog.wait_for(state="detached")
    run.check(not missing, f"missing next steps: {missing}")
    await run.assert_clean()


async def check_flat_detail(run, fault=None):
    page = await run.open()
    await login(run, "/ui/requests?range=7d&error=timeout_connect")
    await (await record_rows(page)).first.click()
    dialog = page.get_by_role("dialog")
    await dialog.get_by_text("HTTP 状态", exact=True).wait_for()
    # Each section has visible content before any expand/click. Raw bodies may still be collapsible.
    parts = [dialog.locator('a[href="/ui/settings#network"]'), dialog.get_by_text("总耗时", exact=True),
             dialog.get_by_role("list", name="尝试链"), dialog.get_by_text("请求详情", exact=True)]
    positions = [(await part.bounding_box())["y"] if await part.is_visible() else None for part in parts]
    details = dialog.locator("section[aria-label='请求详情']")
    run.check(await details.locator("dd:visible").count(), "request details have no key/value rows")
    empty = await details.locator("dd").evaluate_all("""values => values.filter(dd => {
        const label = dd.previousElementSibling.textContent.trim();
        return dd.innerText.trim() === '—' && !(label === '参考费用' &&
            (dd.title.trim() || dd.querySelector('[title]')?.title.trim()));
    }).map(dd => dd.previousElementSibling.textContent.trim())""")
    run.check(None not in positions and positions == sorted(positions) and not empty,
              f"drawer section positions {positions}, empty detail rows {empty}")
    await run.assert_clean()


async def check_detail(run, fault=None):
    """Narrow screens: detail is a drawer that takes focus, Esc returns it to the row; observation timings show."""
    page = await run.open(viewport=(1100, 900), init_script=FOCUS_LOST if fault == "focus-lost" else None)
    await login(run, "/ui/requests?range=7d&thread=demo-obs-thread")
    rows = await record_rows(page)
    rid = await rows.first.get_attribute("data-key")
    run.step("open the first record")
    async with page.expect_response("**/records/" + rid + "/observation") as response:
        await rows.first.click()
    observation = await (await response.value).json()
    dialog = page.get_by_role("dialog", name="请求 " + rid, exact=True)
    obs = dialog.get_by_role("region", name="诊断耗时", exact=True)
    await obs.wait_for()
    await check_observation(run, obs, observation)
    run.check(await page.evaluate("() => !!document.activeElement?.closest('dialog[open],[role=dialog]')"), "focus is not inside the drawer")
    await dialog.dispatch_event("keydown", {"key": "Escape", "isComposing": True})
    await settled(page)
    run.check(await dialog.is_visible(), "an IME Escape dismissed the drawer")
    run.step("close with Escape")
    await page.keyboard.press("Escape")
    await dialog.wait_for(state="detached")
    await settled(page)
    focused = await page.evaluate("() => document.activeElement?.getAttribute('data-key')")
    run.check(focused == rid, f"focus went to {focused!r}, not the opener {rid!r}")
    run.check("id" not in query(page), f"closing kept the id in the URL: {page.url}")
    await run.assert_clean()


FOCUS_LOST = """document.addEventListener('keydown', e => { if (e.key === 'Escape')
  setTimeout(() => document.activeElement && document.activeElement.blur(), 0); }, true);"""


async def check_images(run, fault=None):
    """Native image rows: built-in image prices are not unpriced, partly unpriced groups say how many,
    the detail splits image tokens (with unknown splits marked), hides 输出速度 and explains an empty cost."""
    page = await run.open()
    run.step("image error labels")
    labels = {e["code"]: e["zh_label"] for e in api(run.base, "/admin/v1/meta")["errors"]}
    for code in ["content_policy_violation", "misalignment_policy_violation", "moderation_blocked",
                 "image_generation_user_error", "image_output_missing"]:
        run.check(labels.get(code, "").strip(), f"{code} has no Chinese label")
    await login(run, "/ui?range=24h")
    run.step("overview groups by model")
    groups = page.get_by_role("table", name="分组明细", exact=True)
    image = groups.locator('tbody tr[data-key="gpt-image-2"]')
    tag = image.locator(".tag")
    await tag.wait_for()
    run.check((await tag.text_content()).strip() == "1 条未定价", f"gpt-image-2 is tagged {await tag.text_content()!r}")
    run.check(await tag.get_attribute("title") == "1 条请求无法计价", f"tag title {await tag.get_attribute('title')!r}")
    luna = (await groups.locator('tbody tr[data-key="gpt-6-luna"] .tag').text_content()).strip()
    run.check(luna == "模型未定价", f"gpt-6-luna is tagged {luna!r}")
    run.step("参考费用 help")
    cost = page.locator(".kpi").filter(has=page.get_by_text("参考费用", exact=True))
    await cost.locator(".info-tip").click()
    tip = page.get_by_role("dialog", name="参考费用", exact=True)
    await tip.wait_for()
    help_text = await tip.text_content()
    run.check("gpt-image-2" in help_text and "无法拆分图片 Token" in help_text, f"参考费用 help reads {help_text!r}")
    await page.keyboard.press("Escape")
    rows = api(run.base, "/usage/v1/records?from=0&limit=10&exact_model=1&model=gpt-image-2")["records"]
    known = next(r for r in rows if (r.get("image_usage") or {}).get("state") == 1)
    unknown = next(r for r in rows if (r.get("image_usage") or {}).get("state") == 2)
    missing = next(r for r in rows if r["error"] == "image_output_missing")
    run.check(known["price_status"] == "ok" and unknown["price_status"] == "unknown_price", "demo image rows are priced wrongly")

    async def detail(rid):
        await page.goto(run.base + f"/ui/requests?range=24h&exact_model=1&model=gpt-image-2&id={rid}")
        dialog = page.get_by_role("dialog", name="请求 " + rid, exact=True)
        await dialog.get_by_text("请求详情", exact=True).wait_for()
        return dialog

    def kv(dialog, label):
        return dialog.locator(".kv-row").filter(has=page.locator("dt", has_text=re.compile("^" + label + "$")))

    run.step("known image split")
    dialog = await detail(known["request_id"])
    split = (await kv(dialog, "图片 Token").locator("dd").text_content()).strip()
    run.check(split == "入 1,000（缓存 200）→ 出 4,160", f"图片 Token reads {split!r}")
    run.check(await kv(dialog, "输出速度").count() == 0, "an image request shows 输出速度")
    cost = dialog.get_by_text("参考费用", exact=True).locator("..")
    shown = (await cost.locator("b, dd").first.text_content()).strip()
    run.check(shown == "$0.13", f"the priced image request costs {shown!r}")
    run.step("unknown image split")
    dialog = await detail(unknown["request_id"])
    split = (await kv(dialog, "图片 Token").locator("dd").text_content()).strip()
    run.check(split == "入 1,000（缓存 —）→ 出 4,160 拆分未知", f"图片 Token reads {split!r}")
    dash = dialog.get_by_text("参考费用", exact=True).locator("..").get_by_text("—", exact=True)
    run.check((await dash.text_content()).strip() == "—" and await dash.get_attribute("title") == "无价格或无法拆分图片 Token",
              "an unpriced image request has no cost tooltip")
    run.step("missing image output")
    dialog = await detail(missing["request_id"])
    await dialog.get_by_text("未返回图片").first.wait_for()
    run.check(await kv(dialog, "图片 Token").count() == 0, "a request without image usage shows 图片 Token")
    run.step("system prices")
    await page.goto(run.base + "/ui/system#prices")
    card = page.get_by_role("region", name="本地价格表", exact=True)
    await page.wait_for_load_state("networkidle")
    run.check(await card.is_visible(), "missing 本地价格表 on 系统")
    builtin = (await kv(card, "内置图片价").locator("dd").text_content()).strip()
    run.check(builtin.startswith("gpt-image-2、") and "$8 / $2 / $30" in builtin and "$5 / $1.25" in builtin and "已启用" in builtin,
              f"内置图片价 reads {builtin!r}")
    unpriced = await kv(card, "未定价模型").locator("dd").text_content()
    run.check("gpt-6-luna" in unpriced and "gpt-image-2" not in unpriced, f"未定价模型 reads {unpriced!r}")
    await run.assert_clean()


async def check_failed_distribution(run, fault=None):
    """D6: when the distribution for a new range fails, the old chart is gone and nothing can be brushed."""
    page = await run.open()
    await login(run, "/ui/requests?range=24h")
    dist = page.get_by_role("region", name="请求分布", exact=True)
    await dist.locator(".chart-box svg").first.wait_for()
    run.step("switch to 7 days while the summary fails")
    run.expect_5xx = "/usage/v1/summary"
    await page.route("**/usage/v1/summary?*", lambda r: r.fulfill(status=500, json={"error": {"message": "injected"}}))
    await page.get_by_role("radiogroup", name="时间范围", exact=True).get_by_role("radio", name="7 天", exact=True).click()
    try:
        await dist.get_by_role("alert").filter(has_text="加载失败").wait_for(timeout=5000)
    except PlaywrightTimeout:
        raise CheckFailed(f"{run.step_name}: no failure shown for the distribution")
    run.check(await dist.locator(".chart-box").count() == 0, "the previous range's chart is still shown")
    await run.assert_clean()



async def subscription_action(page, label):
    """Global maintenance actions may be direct buttons or inside 订阅维护."""
    action = page.get_by_role("button", name=label, exact=True).or_(page.get_by_role("menuitem", name=label, exact=True))
    menu = page.get_by_role("button", name="订阅维护", exact=True)
    await action.or_(menu).first.wait_for()
    if not await action.is_visible():
        await menu.click()
    await action.click()
    if await page.get_by_role("dialog", name="订阅维护", exact=True).is_visible():
        await page.keyboard.press("Escape")


async def check_cycle_share(run, fault=None):
    """The account drawer shows unattributed points even with no local keys."""
    page = await run.open((390, 844))
    data = api(run.base, "/admin/v1/accounts")
    cases = [
        ("alice", 8., [], "占订阅 8.0%"),
        ("frank", 0.05, [{"label": "dev", "used_pct": 2., "credits": 10.}], "占订阅 0.1%"),
        ("dave", 0.049, [], None),
    ]
    for name, pct, keys, _ in cases:
        account = next(a for a in data["accounts"] if a["id"] == name)
        account["cycle_share"] = {"keys": keys, "unattributed_pct": pct}
        if name == "frank":
            # A short-only quota response must not hide the live router's saved amounts.
            account["quota_slots"]["long"] = None
            account["cycle_share"]["external"] = {"as_of_ms": 1700000000000, "other": 20, "by_key": {"dev": 5}}
    await page.route("**/admin/v1/accounts", answering(data))
    await login(run, "/ui/accounts")
    for name, pct, keys, expected in cases:
        run.step(f"{name} with {pct} unattributed points")
        await page.get_by_role("article", name="订阅 " + name, exact=True).click()
        drawer = page.get_by_role("dialog", name=re.compile("^" + name))
        await drawer.get_by_text("各 API Key 用量", exact=True).wait_for()
        other = drawer.get_by_text("其他 / 外部", exact=True)
        run.check(await other.count() == int(expected is not None), "unexpected external usage row count")
        if expected:
            run.check(await other.locator("..").get_by_text(expected, exact=True).is_visible(), "external share is wrong")
        if keys:
            run.check(await drawer.get_by_text("占订阅 2.0%", exact=True).is_visible(), "missing local share")
            totals = drawer.get_by_role("region", name="各 API Key 用量")
            run.check(await totals.get_by_text("25.00", exact=True).is_visible(),
                      "missing external total without a long slot")
        await page.keyboard.press("Escape")
        await drawer.wait_for(state="detached")
    await run.assert_clean()


async def check_external_credits(run, fault=None):
    """Copy local amounts, edit mixed buckets, retry and clear through the real demo API."""
    page = await run.open((390, 844))
    path = "/admin/v1/accounts/alice/external-credits"
    account = next(a for a in api(run.base, "/admin/v1/accounts")["accounts"] if a["id"] == "alice")
    share = account["cycle_share"]
    run.check(not share.get("external"), "expected a clean demo cycle")
    identity = {k: share[k] for k in ("baseline_started_ms", "resets_at_ms")}
    local = account["quota_slots"]["long"]["estimate"]["credits_used"]
    dev = next(k["credits"] for k in share["keys"] if k["label"] == "dev")
    await login(run, "/ui/accounts?account=alice")
    drawer = page.get_by_role("dialog", name="alice@example.com", exact=True)
    region = drawer.get_by_role("region", name="各 API Key 用量")
    history = drawer.get_by_role("group", name="周期历史")
    editor = page.get_by_role("dialog", name="补录外部点数", exact=True)
    launch = region.get_by_role("button", name="补录外部点数")
    other = editor.get_by_label("其他 / 外部", exact=True)
    user = editor.get_by_label("API Key dev", exact=True)
    save = editor.get_by_role("button", name="保存", exact=True)

    async def submit(status):
        async with page.expect_response(lambda r: urlsplit(r.url).path == path and r.request.method == "PUT") as response:
            await save.click()
        result = await response.value
        run.check(result.status == status, f"expected {status}, got {result.status}")
        return result.request.post_data_json

    run.step("copy exact local credits from the open cycle")
    await history.get_by_role("button").first.click()
    await history.get_by_text(f"本机 {local:,.2f}", exact=True).wait_for()
    await region.get_by_text(f"本机 {dev:,.2f} 点", exact=True).wait_for()
    await launch.click()
    await editor.get_by_text(re.compile(r"周期起点 .+已用 \d+\.\d%")).wait_for()
    run.check(await editor.get_by_label("API Key " + EVIL, exact=True).is_visible(), "missing a configured idle API Key")
    run.check(not await editor.locator("img").count(), "a label ran as markup")
    run.check(await editor.evaluate("e => e.scrollWidth <= e.clientWidth"), "credit editor overflows the phone")
    await other.fill("-1")
    run.check(await save.is_disabled(), "negative external amount can be saved")
    await other.fill("6,000.75")
    await user.fill("100")
    await editor.get_by_text(f"{local + 6100.75:,.2f}", exact=True).wait_for()
    run.step("failed checkpoint keeps the draft for retry")
    run.expect_5xx = path
    await page.route("**" + path, lambda r: r.fulfill(status=503, json={}), times=1)
    request = await submit(503)
    await editor.get_by_role("alert").filter(has_text="重试").wait_for()
    run.check(request == {**identity, "other": 6000.75, "by_key": {"dev": 100}}, f"wrong replacement {request}")
    run.expect_5xx = None
    run.step("save mixed credits and keep local totals separate")
    if fault == "lost-credit-bucket":
        await page.route("**" + path, lambda r: r.continue_(post_data=json.dumps({**request, "by_key": {}})), times=1)
    try:
        await submit(200)
        await editor.wait_for(state="hidden")
        saved = next(a for a in api(run.base, "/admin/v1/accounts")["accounts"] if a["id"] == "alice")
        run.check(saved["cycle_share"]["external"].get("by_key") == {"dev": 100}, "saved API Key bucket is missing")
        await region.get_by_text(re.compile("补录于 ")).wait_for()
        await region.get_by_text(f"补录 100.00 · 合计 {dev + 100:,.2f} 点", exact=True).wait_for()
        await history.get_by_text("6,100.75", exact=True).wait_for()
        await history.get_by_text(f"{local + 6100.75:,.2f}", exact=True).wait_for()
        run.check(await history.get_by_text(f"本机 {local:,.2f}", exact=True).is_visible(), "local credits changed")
        run.step("reopen on desktop and undo the overlay")
        await page.set_viewport_size({"width": 1280, "height": 900})
        await launch.click()
        left, right = await editor.evaluate("e => { const r = e.getBoundingClientRect(); return [r.left, innerWidth - r.right]; }")
        run.check(abs(left - right) <= 20, f"the credit editor is off centre: {left} px left, {right} px right")
        run.check(await other.input_value() == "6000.75" and await user.input_value() == "100", "draft reused the total")
        await editor.get_by_role("button", name="全部归零").click()
        run.check(await submit(200) == {**identity, "other": 0, "by_key": {}}, "clear left a bucket behind")
        await editor.wait_for(state="hidden")
        await region.get_by_text(re.compile("补录于 ")).wait_for(state="hidden")
        await history.get_by_text("合计点数", exact=True).wait_for(state="hidden")
        restored = next(a for a in api(run.base, "/admin/v1/accounts")["accounts"] if a["id"] == "alice")
        run.check(restored["cycle_share"] == share, "clear did not restore the local ledger")
    finally:
        if fault:
            api(run.base, path, "PUT", {**identity, "other": 0, "by_key": {}})
    run.step("stale editor refuses to target a different cycle")
    await launch.click()
    await other.fill("45")
    await page.route("**" + path, lambda r: r.fulfill(status=409, json={}), times=1)
    await submit(409)
    await editor.get_by_role("alert").filter(has_text="周期已变化").wait_for()
    run.check(await save.is_disabled(), "a stale cycle draft can still be saved")
    await page.keyboard.press("Escape")
    await editor.wait_for(state="hidden")
    run.check(await launch.evaluate("e => document.activeElement === e"), "editor did not return focus")
    await run.assert_clean()


async def check_accounts(run, fault=None):
    """Subscriptions show cards and a cycle history; API Keys list shares and caps; a key is added and deleted."""
    page = await run.open()
    await login(run, "/ui/accounts")
    run.step("model-only cooldown")
    frank = page.get_by_role("article", name="订阅 frank", exact=True)
    await frank.click()
    frank = page.get_by_role("dialog", name=re.compile("^frank"))
    await frank.get_by_text("正常", exact=True).wait_for()
    await frank.get_by_text(re.compile(r"^gpt-5\.6-sol 冷却")).wait_for()
    run.check(await frank.get_by_role("button", name="清除冷却", exact=True).is_visible(),
              "a normal account with a model cooldown must show the clear button")
    await page.keyboard.press("Escape")
    run.step("image-only cooldown")
    dave = page.get_by_role("article", name="订阅 dave", exact=True)
    await dave.get_by_text("图片冷却中", exact=True).wait_for()
    run.check(await dave.get_by_text("冷却中", exact=True).count() == 0, "an image cooldown marks the whole account as cooling")
    await dave.click()
    dave = page.get_by_role("dialog", name=re.compile("^dave"))
    await dave.get_by_text("正常", exact=True).wait_for()
    await dave.get_by_text(re.compile(r"^图片接口 冷却 · .+后恢复$")).wait_for()
    run.check(await dave.get_by_role("button", name="清除冷却", exact=True).is_enabled(),
              "an account with only an image cooldown must offer 清除冷却")
    await page.keyboard.press("Escape")
    run.step("subscription history")
    alice = page.get_by_role("article", name="订阅 alice", exact=True)
    await alice.wait_for()
    await alice.click()
    drawer = page.get_by_role("dialog", name=re.compile("^alice"))
    history = drawer.get_by_role("group", name="周期历史")
    await history.get_by_role("button").first.click()
    await history.get_by_text("已用点数", exact=True).wait_for()
    await page.keyboard.press("Escape")
    await drawer.wait_for(state="detached")
    run.step("refresh reset cards")
    async with page.expect_response(lambda r: urlsplit(r.url).path == "/usage/v1/reset-credits/refresh") as refreshed:
        await subscription_action(page, "刷新重置卡")
    run.check((await refreshed.value).ok, f"reset-card refresh answered {(await refreshed.value).status}")
    await alice.click()
    await drawer.get_by_text(re.compile(r"\d+ 张可用")).wait_for()
    for code, text, kind in [
        ("no_credit", "没有可用的重置卡", "err"),
        ("already_redeemed", "该重置卡已被使用", "err"),
        ("nothing_to_reset", "无需重置，未用卡", "info"),
        ("reset", "已用卡重置", "ok"),
    ]:
        run.step(f"consume answered {code}")
        # 200 like the real route; no card is used
        await page.route("**/reset-credits/consume", answering({"code": code, "windows_reset": 0}))
        await drawer.get_by_role("button", name="使用重置卡", exact=True).click()
        await page.get_by_role("dialog", name="使用重置卡？", exact=True).get_by_role("button", name="使用", exact=True).click()
        shown = page.locator(".toast").filter(has_text=re.compile("^" + re.escape(text) + "$"))
        said = (await shown.text_content()).strip()
        run.check(said == text, f"{code} was reported as {said!r}")
        run.check(kind in (await shown.get_attribute("class")).split(), f"{code} is not shown as {kind}")
        await page.unroute("**/reset-credits/consume")
    run.step("API Key page")
    await page.keyboard.press("Escape")
    await nav(page).get_by_role("link", name="API Key", exact=True).click()
    table = page.get_by_role("table", name="API Key 列表", exact=True)
    dev = table.locator('tbody tr[data-key="dev"]')
    cap = dev.get_by_role("link", name="3", exact=True)
    href = await cap.get_attribute("href")
    run.check("error=key_account_cap" in href and "exact_key=1" in href, f"超额拦截 link {href}")
    run.check(urlsplit(page.url).path == "/ui/keys", f"the API Key page is not at /ui/keys: {page.url}")
    run.step("an API Key's subscriptions")
    await dev.locator("b", has_text="dev").click()
    detail = page.get_by_role("dialog", name="dev", exact=True)
    await detail.get_by_text("订阅剩", exact=False).first.wait_for()
    run.check("订阅已用" not in await detail.inner_text(), "the API Key drawer still reads 订阅已用")
    await page.keyboard.press("Escape")
    await detail.wait_for(state="hidden")
    run.step("add a key")
    await page.get_by_role("button", name="添加 API Key", exact=True).click()
    dialog = page.get_by_role("dialog", name="添加 API Key", exact=True)
    await dialog.get_by_label("名称").fill("ci-check")
    await dialog.get_by_label("配额（%）").fill("10")
    await dialog.get_by_role("button", name="添加", exact=True).click()
    made = page.get_by_role("dialog", name="已添加 API Key「ci-check」", exact=True)
    run.check((await made.locator("code").text_content()).startswith("sk-"), "the new key is not shown once")
    run.check(await made.locator("input[type=password]").count() == 0, "the new key is shown in a password field")
    await page.keyboard.press("Escape")
    await settled(page)
    run.check(await made.is_visible(), "Escape dismissed the one-time key")
    await page.mouse.click(5, 5)
    await settled(page)
    run.check(await made.is_visible(), "clicking the backdrop dismissed the one-time key")
    await made.get_by_role("button", name="我已保存", exact=True).click()
    await made.wait_for(state="hidden")
    await table.locator('tbody tr[data-key="ci-check"]').wait_for()
    run.step("change the new key's share")
    await table.get_by_role("button", name="编辑配额 ci-check", exact=True).click()
    edit = page.get_by_role("dialog", name="编辑 API Key：ci-check")
    await edit.get_by_label("配额（%）").wait_for()
    run.check(await edit.locator(".share-track").count() == 0, "the share editor still draws a stale meter")
    await edit.get_by_label("配额（%）").fill("15")
    async with page.expect_response(lambda r: r.request.method == "PUT" and r.url.endswith("/keys/ci-check")) as put:
        await edit.get_by_role("button", name="保存", exact=True).click()
    response = await put.value
    run.check(response.ok and response.request.headers.get("if-match"), "share update failed or missing If-Match")
    await table.locator('tr[data-key="ci-check"]').get_by_text("15%", exact=True).wait_for()
    run.step("delete the key")
    await table.get_by_role("button", name="删除 ci-check", exact=True).click()
    confirm = page.get_by_role("dialog", name="删除 API Key？", exact=True)
    await confirm.get_by_role("textbox").fill("ci-check")
    await confirm.get_by_role("button", name="删除", exact=True).click()
    await table.locator('tbody tr[data-key="ci-check"]').wait_for(state="detached")
    labels = [k["label"] for k in api(run.base, "/admin/v1/keys/status")["keys"]]
    run.check("ci-check" not in labels, f"the key is still configured: {labels}")
    await run.assert_clean()


async def check_share_edit(run, fault=None):
    """The share editor previews a typed share from the API, quick shares only fill the input, the hints
    follow the value, an oversold total is flagged above the table, and the editor fits 390 px."""
    page = await run.open()
    status = api(run.base, "/admin/v1/keys/status")
    status["pool"].update(share_total=130, oversold=True)
    await page.route("**/admin/v1/keys/status", answering(status))  # the full list only, not previews
    await login(run, "/ui/keys")
    run.step("oversold total")
    summary = page.get_by_role("region", name="API Key 概况")
    await summary.get_by_text("超配", exact=True).wait_for()
    run.check("130%" in await summary.inner_text(), "the summary does not show the share total")
    await page.unroute("**/admin/v1/keys/status")
    run.step("preview a typed share")
    table = page.get_by_role("table", name="API Key 列表", exact=True)
    await table.get_by_role("button", name="编辑配额 dev", exact=True).click()
    edit = page.get_by_role("dialog", name="编辑 API Key：dev")
    share = edit.get_by_label("配额（%）")
    await share.wait_for()
    run.check(await edit.locator(".share-track").count() == 0, "the share editor still draws a stale meter")
    puts = []
    page.on("request", lambda r: r.method == "PUT" and puts.append(r.url))
    async with page.expect_response(lambda r: urlsplit(r.url).path == "/admin/v1/keys/status"
                                    and parse_qs(urlsplit(r.url).query) == {"label": ["dev"], "share": ["30"]}) as previewed:
        await share.fill("30")
    run.check((await previewed.value).ok, f"preview answered {(await previewed.value).status}")
    preview = edit.locator(".share-preview")
    await preview.get_by_text("→").first.wait_for()
    run.step("quick shares only fill the input")
    anchors = api(run.base, "/admin/v1/keys/status")["keys"]
    anchors = next(k for k in anchors if k["label"] == "dev")["share_anchors"]
    quick = edit.locator(".share-anchors button")
    run.check(await quick.count() == sum(v is not None for v in anchors.values()), f"quick shares do not match {anchors}")
    first = next(anchors[k] for k in ("unlock", "keep10", "keep5", "fill") if anchors[k] is not None)
    await quick.first.click()
    run.check(await share.input_value() == str(first), f"a quick share filled {await share.input_value()!r}, not {first}")
    run.check(await quick.first.get_attribute("aria-pressed") == "true", "the picked quick share is not pressed")
    await settled(page)
    run.check(not puts, f"a quick share saved the share: {puts}")
    run.step("hints follow the value")
    await share.fill("")
    await edit.get_by_text(re.compile("加购点数")).first.wait_for()
    await share.fill("100")
    await edit.get_by_text(re.compile("用满即停")).first.wait_for()
    await page.keyboard.press("Escape")
    await edit.wait_for(state="hidden")
    run.check(not puts, f"closing the editor saved the share: {puts}")
    run.step("share editor at 390 px")
    await page.set_viewport_size({"width": 390, "height": 844})
    await table.get_by_role("button", name="编辑配额 dev", exact=True).click()
    await share.fill("40")
    await preview.get_by_text("→").first.wait_for()
    page_w, view_w, outside = await page.evaluate(OUTSIDE_VIEWPORT)
    run.check(page_w <= view_w and not outside, f"the editor overflows a {view_w} px viewport: {page_w} px, {outside}")
    box = await edit.evaluate("d => [d.scrollWidth, d.clientWidth]")
    run.check(box[0] <= box[1], f"the editor scrolls sideways: {box}")
    await edit.evaluate("d => Promise.all(d.getAnimations({subtree: true}).map(a => a.finished))")
    save = edit.get_by_role("button", name="保存", exact=True)
    rect = await save.evaluate("b => { const r = b.getBoundingClientRect(); return [r.bottom, r.right, innerHeight, innerWidth]; }")
    run.check(await save.is_visible() and rect[0] <= rect[2] and rect[1] <= rect[3],
              f"the save button is not visible at 390 px: {rect}")
    await page.keyboard.press("Escape")
    run.check(not puts, f"the editor saved without 保存: {puts}")
    run.step("saving an API Key share refreshes 系统 config status")
    await page.set_viewport_size({"width": 1280, "height": 800})
    orig_share = next(k["quota_share_percent"] for k in api(run.base, "/admin/v1/keys/status")["keys"] if k["label"] == "dev")
    await page.get_by_role("button", name="自动刷新", exact=True).click()
    for target in [30, orig_share]:
        await table.get_by_role("button", name="编辑配额 dev", exact=True).click()
        await share.wait_for()
        await share.fill("" if target is None else str(target))
        async with page.expect_response(lambda r: r.request.method == "PUT" and "/admin/v1/config/keys/" in r.url) as put_res:
            await edit.get_by_role("button", name="保存", exact=True).click()
        run.check((await put_res.value).ok, f"saving dev share={target} failed")
        await edit.wait_for(state="hidden")
        if target == 30:
            await page.wait_for_load_state("networkidle")
            await nav(page).get_by_role("link", name="系统", exact=True).click()
            cfg_card = page.get_by_role("region", name="配置状态", exact=True)
            new_ver = api(run.base, "/admin/v1/config")["version"]
            await cfg_card.get_by_text(new_ver, exact=True).wait_for()
            await cfg_card.get_by_text("管理页写入", exact=False).wait_for()
            await nav(page).get_by_role("link", name="API Key", exact=True).click()
            await table.wait_for()
    await page.get_by_role("button", name="已暂停", exact=True).click()
    await run.assert_clean()


async def check_maintenance(run, fault=None):
    """Intercept provider and file operations. Check the UI's requests without contacting a provider."""
    page = await run.open()
    await login(run, "/ui/accounts")
    writes = []
    base = "/admin/v1/accounts/"
    replies = {
        "import": {"account": "alice", "exists": True},
        "import-files": {"added": 1, "exists": 0, "skipped": 0, "results": []},
        "reload": {"added": [], "removed": []},
        "quota-refresh": {"ok": 1},
        "alice/quota-refresh": {"ok": True},
        "frank/clear-cooldown": {"cleared": True},
    }

    async def intercept(route):
        req = route.request
        path = urlsplit(req.url).path.removeprefix(base)
        writes.append((req.method, path, req.post_data_json))
        await route.fulfill(json=replies.get(path, {}))

    await page.route("**" + base + "**", intercept)

    def button(label):
        return page.get_by_role("button", name=label, exact=True)

    async def write(label, path, method="POST", body=None):
        run.step(label)
        async with page.expect_response(lambda r: urlsplit(r.url).path == base + path):
            if label in ("刷新全部额度", "重新扫描目录"):
                await subscription_action(page, label)
            else:
                await button(label).click()
        run.check(writes[-1] == (method, path, body or {}), f"unexpected write for {path}")

    await write("刷新全部额度", "quota-refresh")
    await write("重新扫描目录", "reload")
    await page.get_by_role("article", name="订阅 frank", exact=True).click()
    await write("清除冷却", "frank/clear-cooldown")
    await page.keyboard.press("Escape")
    await page.get_by_role("article", name="订阅 alice", exact=True).click()
    await write("刷新额度", "alice/quota-refresh")
    for label, path in [("快到期时自动使用", "reset-credits"), ("自动查额度", "quota-refresh")]:
        run.step(label)
        switch = page.get_by_role("switch", name=label)
        enabled = not await switch.is_checked()
        endpoint = f"alice/{path}/auto"
        async with page.expect_response(lambda r: r.url.endswith(base + endpoint)):
            await page.get_by_text(label, exact=True).click()
        run.check(writes[-1] == ("POST", endpoint, {"enabled": enabled}), "auto switch sent the wrong value")
    await page.get_by_role("spinbutton", name=re.compile("^优先级")).fill("17")
    await write("保存调度", "alice", "PATCH", {"priority": 17})
    await button("删除订阅").click()
    await page.get_by_role("dialog", name="删除订阅？").get_by_role("textbox").fill("alice")
    await write("删除", "alice", "DELETE", {"confirm": "alice"})
    run.step("import with overwrite")
    await button("添加订阅").click()
    await page.get_by_text("粘贴 auth.json", exact=True).click()
    await page.get_by_label("粘贴 auth.json 内容").fill('{"demo":true}')
    error = {"error": {"message": json.dumps({"error": {"message": "文件格式错误"}})}}
    await page.route("**/accounts/import", lambda r: r.fulfill(status=400, json=error), times=1)
    await button("导入粘贴内容").click()
    await page.locator('[popover="manual"]:popover-open .toast.err').get_by_text("导入失败：文件格式错误", exact=True).wait_for()
    doc = {"auth_json": {"demo": True}}
    for choice in ["取消", "替换"]:
        count = len(writes)
        await write("导入粘贴内容", "import", body=dict(doc, dry_run=True))
        await page.get_by_role("dialog", name="替换已有订阅的令牌？").wait_for()
        if choice == "取消":
            await button(choice).click()
            run.check(len(writes) == count + 1, "import committed before confirmation")
        else:
            await write(choice, "import", body=doc)
    run.step("file import")
    await button("添加订阅").click()
    await page.get_by_text("批量导入文件", exact=True).click()
    await page.get_by_label("上传订阅文件").set_input_files(
        {"name": "demo.json", "mimeType": "application/json", "buffer": b"{}"})
    await page.get_by_text(re.compile("新增 1 .*已存在 0 .*跳过 0")).wait_for()
    run.check(writes[-1] == ("POST", "import-files", {"files": [{"name": "demo.json", "content": "{}"}]}),
              "file name or content lost")
    await run.assert_clean()


async def check_settings_sections(run, fault=None):
    page = await run.open()
    await login(run, "/ui/settings#usage")
    search = page.get_by_role("searchbox", name="搜索设置", exact=True)
    await search.wait_for()
    run.step("prices belong to 用量")
    sections = page.get_by_role("navigation", name="设置分区")
    prices = await sections.get_by_text("模型价格", exact=False).count()
    usage = await page.locator('.setting[data-key="usage.prices"]').is_visible()
    reload = await page.get_by_role("button", name="重新加载配置", exact=True).count()
    run.check(not prices and usage and not reload, f"模型价格 sections={prices}, usage.prices visible={usage}, reload={reload}")
    schema = api(run.base, "/admin/v1/meta")["settings_schema"]
    config = api(run.base, "/admin/v1/config")
    for text, keep in [("超时", lambda f: "超时" in " ".join([f["key"], f["desc"], f["help"]])),
                       ("@modified", lambda f: config["values"][f["key"]] != config["defaults"][f["key"]])]:
        run.step(f"{text} results grouped by section")
        await search.fill(text)
        hits = [f for f in schema if keep(f)]
        want = [[title, [f["key"] for f in hits if f["section"] == k]] for k, title in SETTING_SECTIONS]
        want = [g for g in want if g[1]]
        run.check(len(want) > 1, f"{text!r} should hit more than one section: {want}")
        try:
            await page.wait_for_function(f"want => JSON.stringify(({SETTING_GROUPS})()) === JSON.stringify(want)", arg=want)
        except PlaywrightTimeout:
            run.check(False, f"groups {await page.evaluate(SETTING_GROUPS)}, want {want}")
    await run.assert_clean()


async def save_config(run, status):
    page = run.page
    bar = page.get_by_role("region", name="未保存的修改", exact=True)
    await bar.get_by_role("button", name="检查并保存").click()
    review = page.get_by_role("dialog", name="确认配置变更")
    await review.get_by_text(re.compile("→")).first.wait_for()
    if status != 200:
        await page.route("**/admin/v1/config", lambda r: r.fulfill(status=status, json={}), times=1)
    async with page.expect_response(lambda r: r.request.method == "PUT" and r.url.endswith("/config")) as reply:
        await review.get_by_role("button", name="保存并应用").click()
    response = await reply.value
    run.check(response.status == status and response.request.headers.get("if-match"), f"expected {status} with If-Match")
    await review.wait_for(state="detached")


async def check_config_conflicts(run, fault=None):
    page = await run.open()
    await login(run, "/ui/settings")
    await page.get_by_role("searchbox", name="搜索设置", exact=True).fill("shutdown_drain_secs")
    box = page.locator("#set-shutdown_drain_secs")
    await box.fill("7")
    bar = page.get_by_role("region", name="未保存的修改", exact=True)
    reads, errors = [], []
    page.on("request", lambda r: reads.append(r) if r.method == "GET" and r.url.endswith("/config") else None)
    for status in [412, 428]:
        run.step(f"recover from {status}")
        reads.clear()
        await save_config(run, status)
        await page.wait_for_load_state("networkidle")
        run.check(await bar.is_visible() and await box.input_value() == "7", "conflict lost the draft")
        notice = page.get_by_text(re.compile("配置.*外部更新")).last
        message = await notice.inner_text() if await notice.is_visible() else ""
        if len(reads) != 1 or not re.search(r"已.*(?:载入|加载|刷新).*最新", message):
            errors.append(f"{status}: {len(reads)} config GETs, notice {message!r}")
        close = page.get_by_role("button", name="关闭提示", exact=True).last
        if await close.is_visible():
            await close.click()
    run.check(not errors, "; ".join(errors))
    await run.assert_clean()


async def check_settings(run, fault=None):
    """D5: @modified follows edits at once; saving writes the file; leaving with edits asks first."""
    page = await run.open()
    await login(run, "/ui")
    await nav(page).get_by_role("link", name="设置").click()
    field = "shutdown_drain_secs"
    row = page.locator(f'.setting[data-key="{field}"]')
    box = page.locator(f"#set-{field}")
    search = page.get_by_role("searchbox", name="搜索设置", exact=True)
    run.step("current section matches the sidebar")
    current = page.locator(".sec-list button[aria-current]")
    await current.wait_for()
    side_bg = await nav(page).locator(".side-link[aria-current]").evaluate("e => getComputedStyle(e).backgroundColor")
    sec_bg = await current.evaluate("e => getComputedStyle(e).backgroundColor")
    run.check(sec_bg == side_bg, f"current settings section is {sec_bg}, the sidebar's current link {side_bg}")
    run.step("@modified")
    await search.fill("@modified")
    await page.locator('.setting[data-key="usage.retention_days"]').wait_for()
    run.check(await row.count() == 0, f"{field} (default) is listed under @modified")
    run.step("edit to a non-default value")
    await search.fill(field)
    await box.fill("7")
    await search.fill("@modified")
    await row.wait_for()
    run.check(await row.get_by_text("未保存", exact=True).count() == 1, "the edited field is not marked unsaved")
    await box.fill("5")
    await row.wait_for(state="detached")
    run.step("leave guard")
    await search.fill(field)
    await box.fill("7")
    await nav(page).get_by_role("link", name="概览").click()
    guard = page.get_by_role("dialog", name="放弃未保存的修改？", exact=True)
    await guard.get_by_role("button", name="取消", exact=True).click()
    run.check(urlsplit(page.url).path == "/ui/settings", f"left the page with unsaved edits: {page.url}")
    run.step("leave guard on Back")
    await page.go_back()
    await guard.get_by_role("button", name="取消", exact=True).click()
    await guard.wait_for(state="detached")
    run.check(urlsplit(page.url).path == "/ui/settings", f"Back left the page with unsaved edits: {page.url}")
    run.check(await box.input_value() == "7", "Back lost the unsaved edit")

    run.step("leave guard on a legacy hash change")
    before_url = page.url
    await page.evaluate("location.hash = '#runtime'")
    await guard.get_by_role("button", name="取消", exact=True).click()
    await guard.wait_for(state="detached")
    await settled(page)
    run.check(page.url == before_url and await box.input_value() == "7", f"hash change lost the draft: {page.url}")

    async def save():
        await save_config(run, 200)
        await bar.wait_for(state="detached")

    run.step("save")
    bar = page.get_by_role("region", name="未保存的修改", exact=True)
    await save()
    run.check(api(run.base, "/admin/v1/config")["values"][field] == 7, "the saved value is not in the config")
    run.step("restore the default")
    await row.get_by_role("button", name=re.compile("^恢复默认")).click()
    await save()
    run.check(api(run.base, "/admin/v1/config")["values"][field] == 5, "the default was not saved back")
    run.step("pending restart names its fields")
    restart = "usage.flush_ms"  # takes effect after a restart
    before = api(run.base, "/admin/v1/config")["values"][restart]
    rbox = page.locator(f'.setting[data-key="{restart}"] input')
    await search.fill(restart)
    await rbox.fill(str(before + 1))
    await save()
    pending = page.get_by_role("link", name=re.compile(r"1\s*项修改待重启"))
    await page.wait_for_load_state("networkidle")
    run.check(await pending.count() == 1 and await pending.get_attribute("href") == "/ui/system",
              "settings must link a single 1 项修改待重启 notice to 系统")
    await search.fill("")
    run.check(restart not in await page.locator("main").inner_text(), "settings still shows restart details")
    await pending.click()
    status = page.get_by_role("region", name="配置状态", exact=True)
    await status.get_by_text(restart, exact=True).wait_for()
    text = await status.inner_text()
    run.check(re.search(rf"\b{before}\s*→\s*{before + 1}\b", text), f"missing old → new restart values: {text}")
    await nav(page).get_by_role("link", name="设置", exact=True).click()
    await pending.wait_for()
    await search.fill(restart)
    await rbox.fill(str(before))
    await save()
    await pending.wait_for(state="detached")
    run.step("leaving immediately after save still updates 系统")
    await page.get_by_role("button", name="自动刷新", exact=True).click()
    await rbox.fill(str(before + 1))
    hit = asyncio.Event()
    release = asyncio.Event()

    async def hold_next_get(route):
        if route.request.method == "GET" and not hit.is_set():
            hit.set()
            await release.wait()
        await route.continue_()

    await page.route("**/admin/v1/config", hold_next_get)
    try:
        await save_config(run, 200)
        await asyncio.wait_for(hit.wait(), timeout=5)
        async with page.expect_response(lambda r: r.request.method == "GET" and r.url.endswith("/admin/v1/config")) as got:
            await nav(page).get_by_role("link", name="系统", exact=True).click()
            release.set()
        run.check((await got.value).ok, "post-save config GET failed")
    finally:
        release.set()
        await page.unroute("**/admin/v1/config", hold_next_get)
    sys_link = nav(page).get_by_role("link", name="系统", exact=True)
    await sys_link.locator(".badge").filter(has_text="1").wait_for()
    status = page.get_by_role("region", name="配置状态", exact=True)
    await status.get_by_text(restart, exact=True).wait_for()
    await nav(page).get_by_role("link", name="设置", exact=True).click()
    await search.fill(restart)
    await rbox.fill(str(before))
    await save()
    await pending.wait_for(state="detached")
    await page.get_by_role("button", name="已暂停", exact=True).click()
    run.step("discard confirms and focuses cancel")
    await rbox.fill(str(before + 1))
    discard = bar.get_by_role("button", name="放弃", exact=True)
    await discard.click()
    cancel = guard.get_by_role("button", name="取消", exact=True)
    run.check(await cancel.evaluate("e => document.activeElement === e"), "the danger dialog did not focus 取消")
    await cancel.click()
    run.check(await rbox.input_value() == str(before + 1), "canceling the dialog lost the draft")
    await discard.click()
    await guard.get_by_role("button", name="放弃修改", exact=True).click()
    await bar.wait_for(state="detached")
    run.check(await rbox.input_value() == str(before), "discarding did not restore the saved value")
    await run.assert_clean()


# The settings directory in order; search results show one titled card per section that has hits.
SETTING_SECTIONS = [("routing", "订阅调度"), ("network", "网络与出口"), ("forward", "限流与容错"), ("images", "图片接口"),
                    ("usage", "用量"), ("ui", "管理页与重置卡"), ("general", "常规")]
SETTING_GROUPS = """() => [...document.querySelectorAll('.settings-body h3')].map(h => [h.textContent.trim(),
  [...h.parentElement.querySelectorAll('.fields .setting')].map(s => s.dataset.key)])"""


async def check_side_hover(run, fault=None):
    """The full desktop sidebar lifts a hovered icon 1 px; the icon rail and reduced motion keep it still."""
    page = await run.open()
    await login(run)
    link = nav(page).get_by_role("link", name="请求", exact=True)
    icon = link.locator(".icon")

    async def lift(want):
        await page.mouse.move(640, 450)
        await link.hover()
        try:
            await page.wait_for_function("([e, want]) => getComputedStyle(e).transform === want",
                                         arg=[await icon.element_handle(), want], timeout=2_000)
        except PlaywrightTimeout:
            run.check(False, f"icon transform {await icon.evaluate('e => getComputedStyle(e).transform')}, want {want}")

    run.step("full sidebar")
    await lift("matrix(1, 0, 0, 1, 0, -1)")
    run.step("reduced motion")
    await page.emulate_media(reduced_motion="reduce")
    await lift("none")
    await page.emulate_media(reduced_motion="no-preference")
    run.step("icon rail")
    await page.get_by_role("button", name="折叠侧栏", exact=True).click()
    await page.locator(".app.rail").wait_for()
    await lift("none")
    await run.assert_clean()


async def check_card_layers(run, fault=None):
    page = await run.open()
    await login(run)
    errors = []
    for theme in ["light", "dark"]:
        await page.evaluate("t => localStorage.setItem('ciallopa_theme', t)", theme)
        for path in PAGES:
            run.step(f"{theme} {path}")
            await page.goto(run.base + path)
            await page.locator("main .card").first.wait_for()
            await page.wait_for_load_state("networkidle")
            run.check(await page.locator("html").get_attribute("data-theme") == theme, f"{theme} theme not active")
            cards = await page.locator("main .card:visible").evaluate_all("""cards => {
                const bg = e => getComputedStyle(e).backgroundColor;
                const page = [bg(document.body), bg(document.querySelector('main')), 'rgba(0, 0, 0, 0)'];
                return cards.flatMap(c => {
                    const style = getComputedStyle(c);
                    const widths = ['Top','Right','Bottom','Left'].map(side => style['border'+side+'Width']);
                    return widths.some(w => w !== '0px') || page.includes(bg(c))
                        ? [c.className + ' border=' + style.borderWidth + ' bg=' + bg(c)] : [];
                });
            }""")
            if cards:
                errors.append(f"{theme} {path}: {cards[0]}")
    run.check(not errors, "; ".join(errors))
    await run.assert_clean()


async def check_info_alignment(run, fault=None):
    """Compare the button and adjacent label line boxes, preserving fractional CSS pixels."""
    page = await run.open()
    await login(run)
    errors = []
    for path in ["/ui", "/ui/settings", "/ui/keys"]:
        run.step(path)
        await page.goto(run.base + path)
        await page.wait_for_load_state("networkidle")
        deltas = await page.locator("main .info-tip:visible").evaluate_all("""tips => tips.map(tip => {
            const label = tip.previousElementSibling;
            const center = e => { const r = e.getBoundingClientRect(); return r.top + r.height / 2; };
            return [tip.ariaLabel || tip.title, label?.innerText?.trim() ? center(tip) - center(label) : null];
        })""")
        run.check(deltas, "no visible ⓘ controls")
        for label, dy in deltas:
            if dy is None or abs(dy) > 1:
                errors.append(f"{path} {label[:20]}: {dy}px")
    run.check(not errors, "ⓘ offset exceeds 1px or missing adjacent label: " + "; ".join(errors))
    await run.assert_clean()


# Figure grids: [grid name, problem] for a row with a hole or a value beside its label.
GRID_PROBLEMS = """() => [...document.querySelectorAll('.stats, .kpis, .tiles')].filter(g => g.offsetWidth).flatMap(grid => {
  const box = e => e.getBoundingClientRect(), g = box(grid), rows = new Map(), out = [];
  const name = grid.closest('[aria-label]')?.getAttribute('aria-label') + ' .' + grid.classList[0];
  for (const cell of grid.children) { const r = box(cell), k = Math.round(r.top);
    if (r.width) rows.set(k, (rows.get(k) || 0) + r.width);
    const label = cell.querySelector('dt'), value = cell.querySelector('dd');
    if (label && value && box(value).top < box(label).bottom - 1) out.push([name, 'value beside ' + label.innerText]); }
  for (const w of rows.values()) if (Math.abs(w - g.width) > 2) out.push([name, `row fills ${Math.round(w)} of ${Math.round(g.width)} px`]);
  return out; })"""
# A chevron belongs at the right end of its row, level with the text, never alone on a second line.
CHEVRON_PROBLEMS = """() => [...document.querySelectorAll('a .chev, button .chev, summary .chev')].flatMap(chev => {
  const row = chev.closest('a, button, summary'), c = chev.getBoundingClientRect(), r = row.getBoundingClientRect();
  if (!c.width || row.matches('.cycle button')) return [];
  const end = r.right - parseFloat(getComputedStyle(row).paddingRight), off = (c.top + c.bottom - r.top - r.bottom) / 2;
  return Math.abs(c.right - end) > 4 || Math.abs(off) > 3 || getComputedStyle(chev).flexShrink !== '0' ?
    [`${row.innerText.trim().slice(0, 20)}: ${Math.round(end - c.right)} px from the end, ${off.toFixed(1)} px off centre`] : []; })"""
# Table rows laid out again for a phone: the name stays readable and no cell's text runs into another's.
CELL_PROBLEMS = """() => [...document.querySelectorAll('main tbody tr')].flatMap(row => {
  const ink = cell => [...cell.querySelectorAll('*'), cell].filter(e => [...e.childNodes].some(n => n.nodeType === 3 && n.data.trim()))
    .map(e => { const r = document.createRange(), b = e.getBoundingClientRect(); r.selectNodeContents(e); const t = r.getBoundingClientRect();
      return {text: e.innerText.trim(), left: Math.max(t.left, b.left), right: getComputedStyle(e).overflowX === 'visible' ? t.right : Math.min(t.right, b.right), top: t.top, bottom: t.bottom}; })
    .filter(r => r.text && r.bottom > r.top);
  const out = [], cells = [...row.cells].map(ink), name = row.querySelector('b.trunc');
  if (name && name.clientWidth < Math.min(40, name.scrollWidth)) out.push(`name squeezed to ${name.clientWidth} px: ${name.innerText}`);
  cells.forEach((a, i) => cells.slice(i + 1).flat().forEach(b => a.forEach(t => {
    if (Math.min(t.right, b.right) - Math.max(t.left, b.left) > 1 && Math.min(t.bottom, b.bottom) - Math.max(t.top, b.top) > 4)
      out.push(`"${t.text}" runs into "${b.text}"`); })));
  return out; })"""
# Grouped details: surfaces on a darker sheet, labels on one left edge, values on one right edge.
GROUP_PROBLEMS = """dialog => {
  const bg = e => getComputedStyle(e).backgroundColor, out = [], box = e => e.getBoundingClientRect();
  const groups = [...dialog.querySelectorAll('.group')], sheet = bg(dialog);
  if (groups.length < 4) out.push(groups.length + ' groups');
  for (const g of groups) if (['rgba(0, 0, 0, 0)', sheet].includes(bg(g))) out.push('group without a surface: ' + g.innerText.slice(0, 20));
  const rows = [...dialog.querySelectorAll('.kv-row:not(.wide, .stat)')].filter(r => r.offsetHeight);
  const edges = (list, side) => new Set(list.map(e => Math.round(box(e)[side])));
  const [left, right] = [edges(rows.map(r => r.children[0]), 'left'), edges(rows.map(r => r.children[1]), 'right')];
  if (left.size > 1 || right.size > 1) out.push(`uneven edges: labels ${[...left]}, values ${[...right]}`);
  for (const r of rows) if (box(r.children[1]).left < box(r.children[0]).right) out.push('label meets value: ' + r.innerText);
  return out; }"""


def _css_fault(rule):  # through CSSOM: the pages' CSP blocks an injected <style> element
    return ("document.addEventListener('DOMContentLoaded', () => { const s = document.styleSheets[0]; "
            f"s.insertRule({json.dumps(rule)}, s.cssRules.length); }});")


PHONE_FAULTS = {
    "grid-hole": _css_fault(".stats > :nth-child(4) { display: none !important }"),
    "loose-chevron": _css_fault(".more-link, .cell-link { display: inline-block !important; width: 60px !important }"),
    "bare-detail": _css_fault(".group { background: none !important }"),
    "unbroken-label": _css_fault(".kv-row dt { overflow-wrap: normal !important }"),
    "crushed-name": _css_fault(".users-page .user-name b { display: block !important; width: 0 !important }"),
}


async def check_phone_details(run, fault=None):
    """390 px: figure grids have no holes, a chevron never leaves its row, table text never collides,
    details are grouped surfaces."""
    page = await run.open(viewport=(390, 844), init_script=PHONE_FAULTS.get(fault))
    await login(run)

    async def tidy(what):
        await settled(page)
        grids, chevrons = await page.evaluate(GRID_PROBLEMS), await page.evaluate(CHEVRON_PROBLEMS)
        run.check(not grids, f"{what}: uneven figure grid {grids[:3]}")
        run.check(not chevrons, f"{what}: loose chevron {chevrons[:3]}")
        cells = await page.evaluate(CELL_PROBLEMS)
        run.check(not cells, f"{what}: table text collides {cells[:3]}")
        run.check("›" not in await page.locator("body").inner_text(), f"{what}: a chevron is typed as text")

    for path in PAGES:
        run.step(path)
        await page.goto(run.base + path)
        await page.locator("main .card, main table, main .sec-list").first.wait_for()
        await page.wait_for_load_state("networkidle")
        await tidy(path)
    for what, path, ready in [("subscription", "/ui/accounts?account=alice", "近 24 小时"),
                              ("API Key", "/ui/keys?key=dev", "近 24 小时")]:
        run.step(what + " drawer")
        await page.goto(run.base + path)
        dialog = page.get_by_role("dialog")
        await dialog.get_by_role("heading", name=ready, exact=True).wait_for()
        await page.wait_for_load_state("networkidle")
        await tidy(what)
    run.step("long label")  # an address without a break never runs into the value beside it

    async def long_email(route):
        reply = await route.fetch()
        body = await reply.json()
        for account in body["accounts"]:
            account["email"] = "firstname.lastname.department@subsidiary.example.com"
        await route.fulfill(response=reply, json=body)

    await page.route("**/admin/v1/accounts", long_email)
    await page.goto(run.base + "/ui/keys")
    await page.get_by_role("button", name="各订阅长窗口余量", exact=True).click()
    rows = page.locator(".layer-info .kv-row")
    await rows.filter(has_text="firstname.lastname").first.wait_for()
    meets = await rows.evaluate_all("""rows => rows.filter(row => { const r = document.createRange(); r.selectNodeContents(row.children[0]);
        return r.getBoundingClientRect().right > row.children[1].getBoundingClientRect().left; }).map(row => row.innerText)""")
    run.check(not meets, f"label runs into its value: {meets[:2]}")
    await page.unroute("**/admin/v1/accounts", long_email)
    run.step("request drawer")
    await page.goto(run.base + "/ui/requests?range=7d&error=timeout_connect")
    await (await record_rows(page)).first.click()
    dialog = page.get_by_role("dialog")
    await dialog.get_by_text("HTTP 状态", exact=True).wait_for()
    await tidy("request")
    problems = await dialog.evaluate(GROUP_PROBLEMS)
    run.check(not problems, f"request detail is not a grouped list: {problems[:3]}")
    await run.assert_clean()


async def check_widths(run, fault=None):
    """No page scrolls sideways; wide tables scroll inside their own container."""
    page = await run.open(viewport=(390, 844), init_script={"too-wide": TOO_WIDE, "tabs-overflow": TABS_OVERFLOW}.get(fault))
    await login(run)
    for width in [390, 768, 1024, 1280, 1440, 1920]:
        await page.set_viewport_size({"width": width, "height": 900})
        for path in PAGES:
            run.step(f"{path} at {width} px")
            await page.goto(run.base + path)
            await page.locator("main .card, main table, main .sec-list").first.wait_for()
            await page.wait_for_load_state("networkidle")
            page_w, view_w, outside = await page.evaluate(OUTSIDE_VIEWPORT)
            run.check(page_w <= view_w, f"page is {page_w} px wide in a {view_w} px viewport")
            run.check(not outside, f"cut off at the right edge (not in a horizontal scroller): {outside}")
            if width == 390 and path == "/ui/requests":
                tabs = page.get_by_role("tablist", name="问题分组", exact=True)
                run.check(await tabs.get_by_role("tab").count() == 4, "expected four request problem tabs")
                scroll_w, client_w = await tabs.evaluate("t => [t.scrollWidth, t.clientWidth]")
                run.check(scroll_w <= client_w, f"request tabs scroll {scroll_w} px inside {client_w} px")
    await run.assert_clean()


# Content clipped by an overflow:hidden ancestor does not widen the page but is still lost.
OUTSIDE_VIEWPORT = """() => { const w = document.documentElement.clientWidth, out = [];
  const scroller = e => { for (let p = e.parentElement; p && p !== document.body; p = p.parentElement) {
    const x = getComputedStyle(p).overflowX; if (x === 'auto' || x === 'scroll') return true; } return false; };
  for (const e of document.body.querySelectorAll('*')) { const r = e.getBoundingClientRect();
    if (!r.width || !r.height || r.right <= w + 1 || getComputedStyle(e).visibility === 'hidden' || scroller(e)) continue;
    out.push(e.tagName.toLowerCase() + (e.id ? '#' + e.id : '') + '.' + e.className + ' right=' + Math.round(r.right)); }
  return [document.documentElement.scrollWidth, w, out.slice(0, 5)]; }"""
# Through CSSOM: the pages' CSP blocks an injected <style> element.
TOO_WIDE = "document.addEventListener('DOMContentLoaded', () => document.getElementById('root').style.setProperty('min-width', '1400px'));"
TABS_OVERFLOW = """document.addEventListener('DOMContentLoaded', () =>
  document.styleSheets[0].insertRule('[role=tablist][aria-label="问题分组"] [role=tab] { min-width: 100px !important; }'));"""


async def check_bucket_bounds(run, fault=None):
    """A partial first/last bucket never expands a fixed window, even on the detail page."""
    page = await run.open()
    hour = 3600000
    base = int(time.time() * 1000) // hour * hour - 4 * hour
    start, end = base + 123456, base + 3 * hour - 123456
    await login(run, f"/ui?from={start}&to={end}")
    for name, key, bounds in [("趋势：请求", "ArrowRight", (start, base + hour - 1)),
                              ("请求分布图", "ArrowLeft", (base + 2 * hour, end))]:
        run.step(name)
        if key == "ArrowLeft":
            await page.goto(run.base + f"/ui/requests?from={start}&to={end}")
        chart = page.get_by_role("region", name=name, exact=True)
        await chart.locator("svg .mark-bar").first.wait_for()
        await chart.press(key)
        await chart.press("Enter")
        await settled(page)
        q = query(page)
        run.check(urlsplit(page.url).path == "/ui/requests" and (int(q["from"]), int(q["to"])) == bounds,
                  f"bucket outside window: {q}, want {bounds}")
    await run.assert_clean()


async def check_cap_window(run, fault=None):
    page = await run.open(init_script=REMEMBER_7D)
    await login(run, "/ui/keys")
    dev = page.get_by_role("table", name="API Key 列表").locator('[data-key="dev"]')
    await dev.get_by_role("link", name="3", exact=True).click()
    await record_rows(page)
    q = query(page)
    run.check(all(q.get(k) == v for k, v in dict(range="24h", key="dev", exact_key="1",
                                                  error="key_account_cap").items()) and "include_prewarm" not in q,
              f"wrong cap scope: {q}")
    run.check(await (await record_rows(page)).count() == 3, "cap count does not reconcile")
    await run.assert_clean()


async def check_viewer_readonly(run, fault=None):
    """A viewer sees every page; every control that would change something is disabled or absent."""
    page = await run.open()
    if fault == "viewer-can-write":  # the page trusts a capability the server does not grant
        async def all_can(route):
            r = await route.fetch()
            body = await r.json()
            if body.get("state") == "ready":
                body["can"] = {k: True for k in body["can"]}
            await route.fulfill(response=r, json=body)
        await page.route(re.compile(r"/admin/v1/session(/login)?$"), all_can)
    await login(run, "/ui/accounts", user="demo-viewer")
    run.step("subscriptions")
    for name in ["刷新全部额度", "订阅维护"]:
        run.check(await page.get_by_role("button", name=name, exact=True).is_disabled(), f"{name} enabled for a viewer")
    await page.get_by_role("article", name="订阅 alice", exact=True).click()
    for name in ["快到期时自动使用", "自动查额度"]:
        switch = page.get_by_role("switch", name=name, exact=True).first
        await switch.wait_for(state="attached")
        run.check(await switch.is_disabled(), f"{name} enabled for a viewer")
    await page.keyboard.press("Escape")
    run.step("settings")
    await nav(page).get_by_role("link", name="设置", exact=True).click()
    await page.get_by_role("status").filter(has_text="只读：当前角色无权修改配置").wait_for()
    await page.get_by_role("searchbox", name="搜索设置", exact=True).fill("shutdown_drain_secs")
    await page.locator('.setting[data-key="shutdown_drain_secs"]').wait_for()
    run.check(await page.locator('.setting[data-key="shutdown_drain_secs"] input').count() == 0, "a setting is editable for a viewer")
    run.step("API Key")
    await nav(page).get_by_role("link", name="API Key", exact=True).click()
    table = page.get_by_role("table", name="API Key 列表", exact=True)
    await table.wait_for()
    run.check(await page.get_by_role("button", name="添加 API Key", exact=True).is_disabled(), "添加 API Key enabled for a viewer")
    run.check(await table.get_by_role("button", name="编辑配额 dev", exact=True).is_disabled(), "编辑配额 enabled for a viewer")
    run.check(await page.get_by_role("region", name="API Key 概况").get_by_text("只读", exact=True).is_visible(), "no 只读 tag")
    run.step("system")
    await nav(page).get_by_role("link", name="系统", exact=True).click()
    reload = page.get_by_role("region", name="配置状态", exact=True).get_by_role("button", name="重新加载配置")
    await reload.wait_for()
    run.check(await reload.is_disabled(), "重新加载配置 enabled for a viewer")
    await run.assert_clean()


async def check_refresh_snapshot(run, fault=None):
    page = await run.open()
    await login(run, "/ui/accounts")
    await page.get_by_role("article", name="订阅 alice", exact=True).wait_for()
    snapshot = api(run.base, "/usage/v1/reset-credits")
    next(a for a in snapshot["accounts"] if a["account"] == "alice")["reset_credits"]["available_count"] = 17
    await page.route("**/reset-credits/refresh", answering(snapshot))
    extra = []
    page.on("request", lambda r: extra.append(r.url) if r.url.endswith("/reset-credits") else None)
    await subscription_action(page, "刷新重置卡")
    await page.get_by_text("重置卡已刷新", exact=True).wait_for()
    await settled(page)
    run.check(not extra, f"redundant GET after refresh: {extra}")
    await page.get_by_role("article", name="订阅 alice").get_by_text("17", exact=True).wait_for()
    await run.assert_clean()


async def check_multi_model(run, fault=None):
    """Two models picked from one fuzzy search filter exactly; the link, a reload and each chip removal
    keep the list, the problem counts and the distribution on the same total."""
    page = await run.open()
    picked = ["gpt-5.6-sol", "gpt-5.6-terra"]

    def want(models):  # from the API, one model at a time (UI excludes prewarm by default)
        one = lambda m: api(run.base, "/usage/v1/records?from=0&limit=1&exclude_prewarm=1&exact_model=1&model=" + m)["total"]
        return sum(map(one, models)) if models else api(run.base, "/usage/v1/records?from=0&limit=1&exclude_prewarm=1")["total"]

    def reply(path, models):
        def match(r):
            u = urlsplit(r.url)
            q = parse_qs(u.query)
            return (u.path == path and "before_id" not in q and sorted(q.get("model", [])) == sorted(models)
                    and (q.get("exact_model") == ["1"]) == bool(models))
        return page.expect_response(match)

    async def totals(action, models):
        async with reply("/usage/v1/records", models) as rec, reply("/usage/v1/records/counts", models) as cnt, \
                reply("/usage/v1/summary", models) as sm:
            await action()
        t = (await (await sm.value).json())["summary"]["total"]
        got = {"records": (await (await rec.value).json())["total"], "counts": (await (await cnt.value).json())["all"],
               "summary": t["count"] + t["prewarm_count"]}
        n = want(models)
        run.check(set(got.values()) == {n}, f"{models}: totals {got}, the API counts {n}")
        await results(page).get_by_text("共 %s 条" % format(n, ","), exact=True).wait_for()

    trigger = page.get_by_role("button", name="筛选", exact=True)
    panel = page.get_by_role("dialog", name="筛选", exact=True)

    async def draft(models):
        await trigger.click()
        await panel.get_by_role("searchbox", name="搜索筛选项").fill("5.6")
        await panel.get_by_role("group", name="筛选维度").get_by_role("button").filter(has_text="模型").click()
        for m in models:
            await panel.locator("label.scope-option").filter(has_text=m).click()

    async def pick():
        await draft(picked)
        await panel.get_by_role("button", name="应用", exact=True).click()

    await login(run, "/ui/requests?range=30d")
    await record_rows(page)
    run.step("outside click cancels the model draft")
    before = page.url
    await draft(picked[:1])
    await page.locator("main").click(position={"x": 4, "y": 4})
    await panel.wait_for(state="hidden")
    run.check(page.url == before and await trigger.is_visible(),
              f"canceling the draft changed the URL or filter count: {page.url}")
    run.step("pick two models")
    await totals(pick, picked)
    q = query_all(page)
    run.check(sorted(q.get("model", [])) == picked and q.get("exact_model") == ["1"], f"filter URL {page.url}")
    run.step("reload")
    await totals(page.reload, picked)
    run.check(sorted(query_all(page).get("model", [])) == picked, f"reload lost a model: {page.url}")
    chips = results(page).get_by_role("group", name="筛选条件", exact=True)
    for i, m in enumerate(picked):
        run.step(f"remove the {m} chip")
        left = picked[i + 1:]
        await totals(chips.get_by_role("button", name="移除筛选 模型 " + m, exact=True).click, left)
        q = query_all(page)
        run.check(q.get("model", []) == left and (q.get("exact_model") == ["1"]) == bool(left), f"after removing {m}: {page.url}")
    await run.assert_clean()


async def check_scoped_candidates(run, fault=None):
    """筛选 and request search offer only labels seen in the active time range: the demo's model seen
    only 10 days ago is listed under 30 天, not under 24 小时, where a carried-over pick stays checked
    (当前范围无记录) until it is unchecked."""
    page = await run.open()
    if fault == "unscoped-candidates":  # the page asks for every retained label
        await page.route("**/usage/v1/scope-values?*",
                         lambda r: r.continue_(url=re.sub(r"&(from|to)=\d+", "", r.request.url)))
    retired = "gpt-5.4-retired"  # crates/server/examples/ui_demo.rs
    now = int(time.time() * 1000)

    def seen(days, path="/usage/v1/scope-values?all=1&from=%d"):
        return [v["value"] for v in api(run.base, path % (now - days * 864e5))["model"]]

    run.step("the demo's fixed data")
    one = "/usage/v1/records?limit=1&exact_model=1&model=%s&from=%%d" % retired
    run.check(api(run.base, one % (now - 30 * 864e5))["total"] == 1 and api(run.base, one % (now - 864e5))["total"] == 0,
              f"{retired} should have one request 10 days ago")
    trigger = page.get_by_role("button", name=re.compile(r"^筛选\s*\d*$"))  # 筛选 1 once a model is picked
    panel = page.get_by_role("dialog", name="筛选", exact=True)

    async def models():
        async with page.expect_response(lambda r: urlsplit(r.url).path == "/usage/v1/scope-values"):
            await trigger.click()
        await panel.get_by_role("group", name="筛选维度").get_by_role("button").filter(has_text="模型").click()
        rows = panel.locator("label.scope-option")
        await rows.first.wait_for()
        out = {}
        for i in range(await rows.count()):
            row = rows.nth(i)
            out[await row.get_attribute("title")] = (await row.locator("input").is_checked(),
                                                     (await row.locator(".num").text_content()).strip())
        return out

    await login(run, "/ui/requests?range=30d")
    await record_rows(page)
    run.step("30 days")
    got = await models()
    want = seen(30)
    run.check(sorted(got) == sorted(want) and got.get(retired) == (False, "1 次"), f"30 天 lists {got}, the API {want}")
    await panel.locator("label.scope-option").filter(has_text=retired).click()
    await panel.get_by_role("button", name="应用", exact=True).click()
    await page.wait_for_function("m => new URLSearchParams(location.search).get('model') === m", arg=retired)
    run.step("24 hours")
    await page.get_by_role("radiogroup", name="时间范围", exact=True).get_by_role("radio", name="24 小时", exact=True).click()
    await page.wait_for_function("() => new URLSearchParams(location.search).get('range') === '24h'")
    got = await models()
    want = seen(1)
    run.check(retired not in want, f"the API lists {retired} under 24h")
    mark = got.get(retired)
    run.check(not mark or mark[1] == "当前范围无记录", f"{retired} listed outside the window: {mark}")
    run.check(mark == (True, "当前范围无记录"), f"the carried-over pick is not shown as such: {got}")
    others = sorted(k for k in got if k != retired)
    run.check(others == sorted(want), f"24 小时 lists {others}, the API {want}")
    run.step("uncheck the carried-over pick")
    await panel.locator("label.scope-option").filter(has_text=retired).click()
    await panel.locator("label.scope-option").filter(has_text=retired).wait_for(state="detached")
    await page.keyboard.press("Escape")
    await panel.wait_for(state="hidden")
    run.step("request search")
    box = page.get_by_role("combobox", name="搜索请求", exact=True)
    hint = page.get_by_role("listbox", name="搜索建议").get_by_role("option").filter(has=page.locator(".sugg-k", has_text="模型"))
    await box.fill("gpt-5")
    await hint.filter(has_text="gpt-5.5").first.wait_for()
    run.check(await hint.filter(has_text=retired).count() == 0, f"search suggests {retired} under 24h (listed outside the window)")
    await box.fill("")
    await page.get_by_role("radiogroup", name="时间范围", exact=True).get_by_role("radio", name="30 天", exact=True).click()
    await page.wait_for_function("() => new URLSearchParams(location.search).get('range') === '30d'")
    await box.fill("gpt-5")
    await hint.filter(has_text=retired).first.wait_for()
    await run.assert_clean()


async def check_no_shift(run, fault=None):
    """With classic scrollbars, opening an ⓘ, the top-bar filter, a request drawer or a subscription
    drawer never moves or resizes the main column."""
    page = await run.open(viewport=(1280, 600), init_script=GUTTER_DROPPED if fault == "gutter-dropped" else None,
                          scrollbars=True)
    box = "() => { const r = document.querySelector('main').getBoundingClientRect(); return [r.left, r.width]; }"

    async def steady(what, opener):
        await opener.wait_for()
        await page.wait_for_load_state("networkidle")
        before = await page.evaluate(box)
        await opener.click()
        await page.locator("dialog[open]").first.wait_for()
        await settled(page)
        after = await page.evaluate(box)
        run.check(after == before, f"opening {what} moved main from {before} to {after}")
        await page.keyboard.press("Escape")
        await page.locator("dialog[open]").first.wait_for(state="detached")

    await login(run, "/ui")
    await page.locator(".kpi").first.wait_for()
    run.check(await page.evaluate("() => innerWidth - document.documentElement.clientWidth") > 0,
              "no classic scrollbar gutter; the check would prove nothing")
    run.step("ⓘ")
    await steady("an ⓘ", page.get_by_role("button", name="失败率与分类", exact=True))
    run.step("top-bar filter")
    await steady("the filter", page.get_by_role("button", name="筛选", exact=True))
    run.step("request drawer")
    await page.goto(run.base + "/ui/requests?range=7d")
    await steady("a request drawer", results(page).locator("table tbody tr[data-key]").first)
    run.step("subscription drawer")
    await page.goto(run.base + "/ui/accounts")
    await steady("a subscription drawer", page.get_by_role("article", name="订阅 alice", exact=True))
    await run.assert_clean()


# Through CSSOM: without the stable gutter a modal layer's overflow: hidden takes the scrollbar away.
GUTTER_DROPPED = ("document.addEventListener('DOMContentLoaded', () =>"
                  " document.documentElement.style.setProperty('scrollbar-gutter', 'auto'));")


async def check_desktop_drawer(run, fault=None):
    """At 1280 and 1440 px the request drawer overlays the list, another row switches it, Esc returns
    focus to the row, and a search focused after closing keeps its focus."""
    page = await run.open()
    await login(run, "/ui/requests?range=7d")
    for width in [1280, 1440]:
        await page.set_viewport_size({"width": width, "height": 900})
        run.step(f"{width} px: open")
        rows = await record_rows(page)
        listing = page.locator(".rq-list")
        before = await listing.evaluate("e => e.getBoundingClientRect().width")
        first, second = [await rows.nth(i).get_attribute("data-key") for i in (0, 1)]
        await rows.first.click()
        drawer = page.get_by_role("dialog", name="请求 " + first, exact=True)
        await drawer.get_by_text("HTTP 状态").wait_for()
        after = await listing.evaluate("e => e.getBoundingClientRect().width")
        run.check(after == before, f"the drawer narrowed the list from {before} to {after} px")
        run.step(f"{width} px: switch rows")
        await rows.nth(1).click()
        drawer = page.get_by_role("dialog", name="请求 " + second, exact=True)
        await drawer.get_by_text("HTTP 状态").wait_for()
        run.check(query(page).get("id") == second, f"another row did not switch the record: {page.url}")
        run.step(f"{width} px: Escape")
        await page.keyboard.press("Escape")
        await drawer.wait_for(state="detached")
        await settled(page)
        focused = await page.evaluate("() => document.activeElement?.getAttribute('data-key')")
        run.check(focused == second, f"focus went to {focused!r}, not the row {second!r}")
        run.step(f"{width} px: search after closing")
        await (await record_rows(page)).first.click()
        drawer = page.get_by_role("dialog", name="请求 " + first, exact=True)
        await drawer.get_by_text("HTTP 状态").wait_for()
        await drawer.get_by_role("button", name="关闭", exact=True).click()
        await page.get_by_role("combobox", name="搜索请求", exact=True).focus()
        await drawer.wait_for(state="detached")
        await settled(page)
        await settled(page)
        label = await page.evaluate("() => document.activeElement?.getAttribute('aria-label')")
        run.check(label == "搜索请求", f"closing took focus from the search to {label!r}")
        await page.keyboard.press("Escape")
    await run.assert_clean()


async def check_group_scroll(run, fault=None):
    """Switching the overview grouping at the bottom of the page keeps the reader where they were."""
    page = await run.open(viewport=(1280, 700))
    await login(run, "/ui?range=7d")
    groups = page.get_by_role("radiogroup", name="分组", exact=True)
    table = page.get_by_role("table", name="分组明细", exact=True)
    await table.wait_for()
    await page.evaluate("() => scrollTo(0, document.documentElement.scrollHeight)")
    await settled(page)
    y = await page.evaluate("() => scrollY")
    run.check(y > 0, "the overview does not scroll; the check would prove nothing")
    for name in ["API Key", "订阅", "实例", "模型"]:
        run.step(f"group by {name}")
        await groups.get_by_role("radio", name=name, exact=True).click()
        await table.locator("thead th").first.filter(has_text=name).wait_for()
        await page.wait_for_function("() => !document.querySelector('.group-box[aria-busy]')")
        await settled(page)
        now = await page.evaluate("() => scrollY")
        run.check(abs(now - y) <= 1, f"scrollY moved from {y} to {now}")
    await run.assert_clean()


async def check_dev_document(run, fault=None):
    script = Path(__file__).with_name("ui-dev.cjs").resolve()
    doc = subprocess.check_output(["node", str(script), "--print"])
    vendor = (script.parents[1] / "crates/server/src/ui/js/vendor/preact-htm.js").read_bytes()
    run.check(doc.count(vendor) == 1, f"dev document contains {doc.count(vendor)} vendor bundles")
    with urllib.request.urlopen(run.base + "/ui") as r:
        run.check(doc == r.read(), "dev and embedded documents differ")


# ---- management users and sign-in forms ---------------------------------------------------------


def temp_user(base, name, role):
    """A throwaway management user made by root through the API (its password goes into USERS)."""
    try:
        api(base, "/admin/v1/users/" + name, "DELETE", {"confirm": name})
    except urllib.error.HTTPError:
        pass
    made = api(base, "/admin/v1/users", "POST", {"username": name, "role": role})
    USERS[name] = made["generated_password"]
    _SESSIONS.pop((base, name), None)
    return made


def drop_user(base, name):
    try:
        api(base, "/admin/v1/users/" + name, "DELETE", {"confirm": name})
    except urllib.error.HTTPError:
        pass
    USERS.pop(name, None)


SETUP_RULES = "minlength: 12; maxlength: 256; required: lower; required: upper; required: digit; required: special;"
# Password managers need the standard tokens: without them they neither save nor update the login.
DROP_AUTOCOMPLETE = """new MutationObserver(() => document.querySelectorAll('[autocomplete]')
  .forEach(e => e.removeAttribute('autocomplete'))).observe(document, {subtree: true, childList: true});"""


async def check_setup(run, fault=None):
    """A fresh server opens the setup form with password-manager attributes and a live rule list;
    creating root signs in; a second window that submits later is sent to the login form."""
    if not DEMO_BINARY:
        raise CheckFailed("setup needs a fresh demo: run with --demo")
    try:
        proc, base = start_demo(DEMO_BINARY, run.evidence, 0, name=run.name + "-demo", env={"UI_DEMO_UNCLAIMED": "1"})
    except SystemExit as e:
        raise CheckFailed(str(e))
    try:
        run.base = base
        page = await run.open(init_script=DROP_AUTOCOMPLETE if fault == "autocomplete-dropped" else None)
        await page.goto(base + "/ui")
        form = page.locator("form.login-card")
        await form.get_by_role("heading", name="创建管理员", exact=True).wait_for()
        run.step("setup field attributes")
        user = form.locator('input[name="username"]')
        pw = form.locator('input[name="new-password"]')
        confirm = form.locator('input[name="confirm-password"]')
        attrs = lambda e, names: e.evaluate("(e, names) => Object.fromEntries(names.map(n => [n, e.getAttribute(n)]))", names)
        got = [await attrs(user, ["autocomplete", "autocapitalize", "spellcheck"]),
               await attrs(pw, ["type", "autocomplete", "minlength", "maxlength", "passwordrules"]),
               await attrs(confirm, ["type", "autocomplete"])]
        want = [{"autocomplete": "username", "autocapitalize": "off", "spellcheck": "false"},
                {"type": "password", "autocomplete": "new-password", "minlength": "12", "maxlength": "256", "passwordrules": SETUP_RULES},
                {"type": "password", "autocomplete": "new-password"}]
        run.check(got == want, f"setup field attributes {got}")
        run.step("rules follow the typed password")
        rules = form.get_by_role("list", name="密码要求", exact=True)
        met = lambda: rules.locator("li.t-ok").all_inner_texts()
        run.check(not await met(), f"rules met before typing: {await met()}")
        await pw.fill("Aa1!")
        texts = " ".join(await met())
        run.check(all(k in texts for k in ["小写字母", "大写字母", "数字", "符号", "至少包含"]) and "长度" not in texts,
                  f"rules after Aa1!: {texts}")
        submit = form.get_by_role("button", name="创建并登录", exact=True)
        await user.fill("ci-root")
        await pw.fill("Setup-check-pass-1")
        await confirm.fill("Setup-check-pass-2")
        run.check(await submit.is_disabled(), "a mismatched confirmation can be submitted")
        run.step("second window keeps its form")
        other_ctx = await run.browser.new_context(locale="zh-CN")
        try:
            other = await other_ctx.new_page()
            other.set_default_timeout(WAIT_MS)
            await other.goto(base + "/ui")
            await other.get_by_role("heading", name="创建管理员", exact=True).wait_for()
            run.step("create root")
            await confirm.fill("Setup-check-pass-1")
            handle = await form.element_handle()
            await submit.click()
            await nav(page).wait_for()
            run.check(not await handle.evaluate("e => e.isConnected"), "the setup form is still mounted")
            run.check(await page.locator(".side-user").get_by_text("ci-root", exact=True).count() == 1, "not signed in as ci-root")
            run.step("the other window submits later")
            f2 = other.locator("form.login-card")
            await f2.locator('input[name="username"]').fill("ci-root-2")
            await f2.locator('input[name="new-password"]').fill("Setup-check-pass-3")
            await f2.locator('input[name="confirm-password"]').fill("Setup-check-pass-3")
            async with other.expect_response(lambda r: urlsplit(r.url).path == "/admin/v1/session/setup") as reply:
                await f2.get_by_role("button", name="创建并登录", exact=True).click()
            run.check((await reply.value).status == 409, f"a second setup answered {(await reply.value).status}")
            await other.locator(".toast").filter(has_text="管理员已由其他窗口创建，请直接登录").wait_for()
            await login_form(other).wait_for()
        finally:
            await other_ctx.close()
        await run.assert_clean()
    finally:
        stop(proc)


# A change-password form without the signed-in user's name: managers update some other login.
DROP_USERNAME = """new MutationObserver(() => document.querySelectorAll('#change-password input[name=username]')
  .forEach(e => e.remove())).observe(document, {subtree: true, childList: true});"""


async def check_change_password(run, fault=None):
    """修改密码 from 更多 and from the sidebar: the form names its user for password managers, refuses a
    wrong current password in place, and signs out the user's other browsers."""
    name = "ci-password"
    temp_user(run.base, name, "viewer")
    try:
        page = await run.open(viewport=(390, 844), init_script=DROP_USERNAME if fault == "username-missing" else None)
        other_ctx = await run.browser.new_context(locale="zh-CN")
        await other_ctx.add_init_script(POLL_HOOK)
        other = await other_ctx.new_page()
        other.set_default_timeout(WAIT_MS)
        try:
            await login(run, user=name, page=other)
            await login(run, user=name)
            dialog = page.get_by_role("dialog", name="修改密码", exact=True)
            run.step("from 更多")
            await page.goto(run.base + "/ui#more")
            await page.locator("main").get_by_role("button", name="修改密码", exact=True).click()
            await dialog.wait_for()
            hidden = dialog.locator('input[name="username"][autocomplete="username"][readonly]')
            run.check(await hidden.count() == 1, "change-password form has no username for password managers")
            run.check(await hidden.input_value() == name, f"the hidden username is {await hidden.input_value()!r}")
            await page.keyboard.press("Escape")
            await dialog.wait_for(state="detached")
            run.step("from the sidebar")
            await page.set_viewport_size({"width": 1280, "height": 900})
            await nav(page).get_by_role("button", name="修改密码", exact=True).click()
            await dialog.wait_for()
            run.check(await hidden.input_value() == name, "the sidebar form names another user")
            new = dialog.locator('input[name="new-password"]')
            run.check(await new.get_attribute("passwordrules") == SETUP_RULES, "the new password has no passwordrules")
            run.step("a wrong current password")
            await dialog.get_by_label("当前密码", exact=True).fill("Not-the-password-1")
            await new.fill("Changed-pass-word-1")
            await dialog.locator('input[name="confirm-password"]').fill("Changed-pass-word-1")
            await dialog.get_by_role("button", name="修改密码", exact=True).click()
            await dialog.get_by_role("alert").filter(has_text="当前密码不正确").wait_for()
            run.check(await new.input_value() == "Changed-pass-word-1", "a wrong current password cleared the form")
            run.step("change it")
            await dialog.get_by_label("当前密码", exact=True).fill(USERS[name])
            await dialog.get_by_role("button", name="修改密码", exact=True).click()
            await page.locator(".toast").filter(has_text="密码已修改，其他设备的登录已失效").wait_for()
            await dialog.wait_for(state="detached")
            USERS[name] = "Changed-pass-word-1"
            await page.reload()
            await nav(page).wait_for()
            run.step("the other browser is signed out on its next poll")
            await other.wait_for_function("typeof window.firePoll === 'function'")
            await other.evaluate("window.firePoll()")
            await login_form(other).get_by_text("登录已失效，请重新登录", exact=True).wait_for()
        finally:
            await other_ctx.close()
        await run.assert_clean()
    finally:
        drop_user(run.base, name)


POLL_HOOK = """const interval = window.setInterval;
window.setInterval = (fn, ms, ...args) => { if (ms === 30000) window.firePoll = fn; return interval(fn, ms, ...args); };"""
COPY_HOOK = "navigator.clipboard.writeText = async text => { window.__copied = text; };"
# A secret shown in a password field is offered to password managers as the signed-in user's password.
SECRET_AS_PASSWORD = """new MutationObserver(() => document.querySelectorAll('code.key-reveal:not([data-x])').forEach(c => {
  c.dataset.x = 1; const i = document.createElement('input'); i.type = 'password'; i.value = c.textContent; c.after(i); }))
  .observe(document, {subtree: true, childList: true});"""


async def check_secret_reveal(run, fault=None):
    """Generated passwords are shown once as text (never a password field), only 我已保存 closes the
    dialog, and copying hands over the exact secret."""
    name = "ci-secret"
    drop_user(run.base, name)
    page = await run.open(init_script=COPY_HOOK + (SECRET_AS_PASSWORD if fault == "password-input" else ""))
    try:
        await login(run, "/ui/users")
        table = page.get_by_role("table", name="用户列表", exact=True)
        await table.wait_for()

        async def reveal(title):
            shown = page.get_by_role("dialog", name=title, exact=True)
            secret = (await shown.locator("code.key-reveal").text_content()).strip()
            run.check(len(secret) >= 12, f"no secret in {title}")
            run.check(await shown.locator("input[type=password]").count() == 0
                      and await page.locator("input[type=password]").count() == 0, "password field in the secret dialog")
            await page.keyboard.press("Escape")
            await settled(page)
            run.check(await shown.is_visible(), "Escape dismissed the secret")
            await page.mouse.click(5, 5)
            await settled(page)
            run.check(await shown.is_visible(), "clicking the backdrop dismissed the secret")
            await shown.get_by_role("button", name="复制密码", exact=True).click()
            run.check(await page.evaluate("() => window.__copied") == secret, "copy did not hand over the exact secret")
            await shown.get_by_role("button", name="我已保存", exact=True).click()
            await shown.wait_for(state="detached")
            return secret

        run.step("add a user")
        await page.get_by_role("button", name="添加用户", exact=True).click()
        add = page.get_by_role("dialog", name="添加用户", exact=True)
        await add.locator('input[name="new-user"]').fill(name)
        await add.get_by_role("button", name="添加", exact=True).click()
        first = await reveal(f"已创建用户「{name}」")
        USERS[name] = first
        api(run.base, "/admin/v1/session", user=name)  # the shown password signs in
        run.step("reset the password")
        await table.get_by_role("button", name="操作 " + name, exact=True).click()
        await page.get_by_role("button", name="重置密码", exact=True).click()
        await page.get_by_role("dialog", name="重置密码？", exact=True).get_by_role("button", name="重置密码", exact=True).click()
        second = await reveal(f"已重置「{name}」的密码")
        run.check(second != first, "the reset showed the old password")
        USERS[name] = second
        _SESSIONS.pop((run.base, name), None)
        api(run.base, "/admin/v1/session", user=name)
        run.step("delete the user")
        await table.get_by_role("button", name="操作 " + name, exact=True).click()
        await page.get_by_role("button", name="删除用户", exact=True).click()
        confirm = page.get_by_role("dialog", name="删除用户？", exact=True)
        await confirm.get_by_role("textbox").fill(name)
        await confirm.get_by_role("button", name="删除", exact=True).click()
        await table.locator(f'tbody tr[data-key="{name}"]').wait_for(state="detached")
        await run.assert_clean()
    finally:
        drop_user(run.base, name)


async def check_users_roles(run, fault=None):
    """Viewers and admins read the user list without root and without actions; root sees itself
    (no actions on its own row) and manages the others."""
    page = await run.open()
    if fault == "root-row-leak":  # the server answers non-root with the root row too
        full = api(run.base, "/admin/v1/users")
        await page.route("**/admin/v1/users", answering(full))
    for user in ["demo-viewer", "demo-admin"]:
        run.step(user)
        await run.ctx.clear_cookies()
        await login(run, "/ui/users", user=user)
        table = page.get_by_role("table", name="用户列表", exact=True)
        await table.locator(f'tbody tr[data-key="{user}"]').wait_for()
        text = await page.locator("body").inner_text()
        run.check("demo-root" not in text, f"root row visible to {user}")
        run.check(await page.get_by_role("region", name="用户概况").get_by_text("只读", exact=True).is_visible(), f"no 只读 for {user}")
        run.check(await page.get_by_role("button", name="添加用户", exact=True).count() == 0, f"添加用户 offered to {user}")
        run.check(await table.get_by_role("button").count() == 0, f"user actions offered to {user}")
        me = table.locator(f'tbody tr[data-key="{user}"]')
        run.check(await me.get_by_text("当前", exact=True).is_visible(), f"{user} row is not marked 当前")
        await page.get_by_role("button", name="用户与角色说明", exact=True).click()
        roles = page.get_by_role("dialog", name="用户与角色", exact=True)
        help_text = await roles.inner_text()
        run.check("管理员" in help_text and "root" not in help_text, f"role help names root to {user}: {help_text!r}")
        await page.keyboard.press("Escape")
        await roles.wait_for(state="detached")
    run.step("demo-root")
    await page.unroute_all()
    await run.ctx.clear_cookies()
    await login(run, "/ui/users")
    table = page.get_by_role("table", name="用户列表", exact=True)
    root = table.locator('tbody tr[data-key="demo-root"]')
    await root.wait_for()
    run.check(await root.get_by_text("root", exact=True).is_visible() and await root.get_by_text("当前", exact=True).is_visible(),
              "root row lacks root / 当前")
    run.check(await root.get_by_role("button", name=re.compile("^操作")).count() == 0, "root can act on its own row")
    run.check(await table.get_by_role("button", name="操作 demo-admin", exact=True).is_visible(), "root cannot act on demo-admin")
    run.step("添加用户 form")
    await page.get_by_role("button", name="添加用户", exact=True).click()
    add = page.get_by_role("dialog", name="添加用户", exact=True)
    name = add.locator('input[name="new-user"]')
    run.check(await name.get_attribute("autocomplete") == "off", "the new user's name invites autofill")
    role = add.get_by_role("radiogroup", name="角色", exact=True).get_by_role("radio", name="普通用户（只读）", exact=True)
    run.check(await role.get_attribute("aria-checked") == "true", "the new user's role is not 普通用户（只读） by default")
    await page.keyboard.press("Escape")
    await add.wait_for(state="detached")
    await run.assert_clean()


# A page that ignores the 403 never learns the role changed.
NO_REPROBE = """(() => { const f = window.fetch; let n = 0;
  window.fetch = (url, o) => String(url).endsWith('/admin/v1/session') && ++n > 1 ? new Promise(() => {}) : f(url, o); })();"""


async def check_role_reactivity(run, fault=None):
    """An admin demoted while 设置 is open: the next save answers 403, the page re-reads the session in
    the background and turns read-only."""
    name = "ci-demoted"
    temp_user(run.base, name, "admin")
    try:
        page = await run.open(init_script=NO_REPROBE if fault == "no-reprobe" else None)
        await login(run, "/ui/settings", user=name)
        box = page.locator("#set-shutdown_drain_secs")
        await page.get_by_role("searchbox", name="搜索设置", exact=True).fill("shutdown_drain_secs")
        run.check(await box.is_enabled(), "an admin cannot edit settings")
        await box.fill("9")
        run.step("demote while the page is open")
        api(run.base, "/admin/v1/users/" + name, "PATCH", {"role": "viewer"})
        bar = page.get_by_role("region", name="未保存的修改", exact=True)
        probes = []
        page.on("request", lambda r: urlsplit(r.url).path == "/admin/v1/session" and probes.append(r))
        async with page.expect_response(lambda r: r.request.method == "POST" and r.url.endswith("/config/validate")) as reply:
            await bar.get_by_role("button", name="检查并保存").click()
        run.check((await reply.value).status == 403, f"the demoted save answered {(await reply.value).status}")
        try:
            await page.get_by_role("status").filter(has_text="只读：当前角色无权修改配置").wait_for(timeout=5000)
        except PlaywrightTimeout:
            raise CheckFailed(f"{run.step_name}: 403 did not re-check the session ({len(probes)} session requests)")
        run.check(probes, "403 did not re-check the session")
        run.check(await box.count() == 0, "settings stay editable after the demotion")
        # The shell is keyed by username and role: the admin's draft goes with the admin's pages.
        run.check(await bar.count() == 0, "the admin's unsaved draft survived the demotion")
        await run.assert_clean()
    finally:
        drop_user(run.base, name)


async def check_identity_switch(run, fault=None):
    """Another tab signs in as a viewer while root has a generated password open: the first tab follows
    the new identity at once, the password dialog closes and no root-only data (root row, user actions,
    the secret) stays on the page."""
    name = "ci-switch"
    drop_user(run.base, name)
    page = await run.open()
    try:
        await login(run, "/ui/users")
        table = page.get_by_role("table", name="用户列表", exact=True)
        await table.locator('tbody tr[data-key="demo-root"]').wait_for()
        if fault == "same-principal":  # the new identity's session reply still names root
            root = api(run.base, "/admin/v1/session")
            await page.route("**/admin/v1/session", answering(root))
        run.step("generate a password and leave it open")
        await page.get_by_role("button", name="添加用户", exact=True).click()
        add = page.get_by_role("dialog", name="添加用户", exact=True)
        await add.locator('input[name="new-user"]').fill(name)
        await add.get_by_role("button", name="添加", exact=True).click()
        shown = page.get_by_role("dialog", name=f"已创建用户「{name}」", exact=True)
        secret = (await shown.locator("code.key-reveal").text_content()).strip()
        run.check(len(secret) >= 12, "no generated password shown")
        run.step("another tab signs in as demo-viewer")
        other = await run.ctx.new_page()
        await other.goto(run.base + "/ui")
        await nav(other).wait_for()
        # What the login form does: sign in, then tell the other tabs.
        await other.evaluate("""([username, password]) => Api.send("POST", "/admin/v1/session/login", {username, password})
            .then(session => Api.setAuth(session, "", true))""", ["demo-viewer", USERS["demo-viewer"]])
        await other.close()
        run.step("the first tab follows the new identity")
        try:  # the closed dialog leaves with its inert exit-animation portal
            await shown.wait_for(state="detached", timeout=5000)
            await page.locator("code.key-reveal").wait_for(state="detached", timeout=5000)
        except PlaywrightTimeout:
            raise CheckFailed(f"{run.step_name}: generated password survived the identity switch")
        await page.get_by_role("region", name="用户概况").get_by_text("只读", exact=True).wait_for()
        await table.locator('tbody tr[data-key="demo-viewer"]').get_by_text("当前", exact=True).wait_for()
        text = await page.locator("body").inner_text()
        run.check("demo-root" not in text, "root row survived the identity switch")
        run.check(secret not in text and await page.locator("code.key-reveal").count() == 0,
                  "generated password survived the identity switch")
        run.check(await table.get_by_role("button").count() == 0, "user actions survived the identity switch")
        await run.assert_clean()
    finally:
        drop_user(run.base, name)


# An editor that lets an invalid allowlist through (an empty "only" list, a deleted subscription).
SAVE_ALWAYS = """new MutationObserver(() => document.querySelectorAll('.share-popup button[disabled]')
  .forEach(b => b.removeAttribute('disabled'))).observe(document, {subtree: true, childList: true, attributes: true});"""


async def check_key_allowlist(run, fault=None):
    """The allowlist editor: nothing picked or a deleted subscription blocks 保存 with its reason; tags
    show missing / disabled / all-down subscriptions; saving replaces share and allowlist together."""
    page = await run.open(init_script=SAVE_ALWAYS if fault == "allow-empty-only" else None)
    await login(run, "/ui/keys")
    table = page.get_by_role("table", name="API Key 列表", exact=True)
    row = table.locator('tbody tr[data-key="dev-test"]')
    run.step("tags of the demo allowlist (alice, erin, gone-sub)")
    for tag in ["订阅缺失", "订阅已停用"]:
        run.check(await row.get_by_text(tag, exact=True).is_visible(), f"dev-test lacks {tag}")
    run.step("dangling subscription blocks saving")
    await table.get_by_role("button", name="编辑配额 dev-test", exact=True).click()
    edit = page.get_by_role("dialog", name="编辑 API Key：dev-test")
    picker = edit.get_by_role("group", name="指定订阅", exact=True)
    await picker.wait_for()
    gone = picker.locator("label").filter(has_text="gone-sub")
    run.check(await gone.get_by_text("已不存在", exact=True).is_visible(), "gone-sub is not marked 已不存在")
    save = edit.get_by_role("button", name="保存", exact=True)
    await edit.get_by_label("配额（%）").fill("20")
    await edit.get_by_role("alert").filter(has_text="请先移除已不存在的订阅").wait_for()
    run.check(await save.is_disabled(), "a deleted subscription can be saved")
    run.step("nothing picked blocks saving")
    checked = picker.locator("input[type=checkbox]:checked")
    while await checked.count():
        await checked.first.uncheck()
    await edit.get_by_role("alert").filter(has_text="至少选择一个订阅，或切换为不限订阅").wait_for()
    run.check(await save.is_disabled(), "an empty allowlist can be saved")
    await page.keyboard.press("Escape")
    await edit.wait_for(state="detached")
    run.step("save a new allowlist: only a disabled subscription")
    label = "ci-allow"
    version = api(run.base, "/admin/v1/config")["version"]
    api(run.base, "/admin/v1/config/keys", "POST", {"label": label, "allowed_accounts": ["alice"]},
        headers={"If-Match": f'"{version}"'})
    try:
        await page.reload()
        await table.get_by_role("button", name="编辑配额 " + label, exact=True).click()
        edit = page.get_by_role("dialog", name="编辑 API Key：" + label)
        picker = edit.get_by_role("group", name="指定订阅", exact=True)
        await picker.locator("label").filter(has_text="alice").get_by_role("checkbox").uncheck()
        await picker.locator("label").filter(has_text="erin").get_by_role("checkbox").check()
        await edit.get_by_label("配额（%）").fill("20")
        async with page.expect_response(lambda r: r.request.method == "PUT" and r.url.endswith("/keys/" + label)) as put:
            await edit.get_by_role("button", name="保存", exact=True).click()
        sent = (await put.value).request.post_data_json
        run.check((await put.value).ok and sent == {"quota_share_percent": 20, "allowed_accounts": ["erin"]},
                  f"saved {sent} ({(await put.value).status})")
        await table.locator(f'tbody tr[data-key="{label}"]').get_by_text("全部不可用", exact=True).wait_for()
        run.step("back to every subscription")
        await table.get_by_role("button", name="编辑配额 " + label, exact=True).click()
        await edit.get_by_role("radiogroup", name="可用订阅").get_by_role("radio", name="不限订阅", exact=True).click()
        async with page.expect_response(lambda r: r.request.method == "PUT" and r.url.endswith("/keys/" + label)) as put:
            await edit.get_by_role("button", name="保存", exact=True).click()
        sent = (await put.value).request.post_data_json
        run.check(sent == {"quota_share_percent": 20, "allowed_accounts": None}, f"unrestricting saved {sent}")
        await table.locator(f'tbody tr[data-key="{label}"]').get_by_text("全部不可用", exact=True).wait_for(state="detached")
    finally:
        version = api(run.base, "/admin/v1/config")["version"]
        api(run.base, "/admin/v1/config/keys/" + label, "DELETE", {}, headers={"If-Match": f'"{version}"'})
    await page.unroute_all()
    run.step("oversold accounts in the header")
    status = api(run.base, "/admin/v1/keys/status")
    status["pool"].update(share_total=130, oversold=True, oversold_accounts=[{"account": "alice", "share_total": 130}])
    await page.route("**/admin/v1/keys/status", answering(status))
    await page.reload()
    await table.wait_for()
    summary = page.get_by_role("region", name="API Key 概况")
    await summary.get_by_text("超配", exact=True).wait_for()
    await summary.get_by_role("button", name="超配的订阅").click()
    await page.get_by_text("alice@example.com", exact=True).last.wait_for()
    run.check(await page.get_by_text("130%", exact=True).last.is_visible(), "the oversold subscription lacks its total")
    await run.assert_clean()


CHECKS = {
    "bucket-bounds": (check_bucket_bounds, []),
    "cap-window": (check_cap_window, []),
    "viewer-readonly": (check_viewer_readonly, ["viewer-can-write"]),
    "refresh-snapshot": (check_refresh_snapshot, []),
    "dev-document": (check_dev_document, []),
    "login": (check_login, ["api-401", "form-remount"]),
    "setup": (check_setup, ["autocomplete-dropped"]),
    "change-password": (check_change_password, ["username-missing"]),
    "secret-reveal": (check_secret_reveal, ["password-input"]),
    "users-roles": (check_users_roles, ["root-row-leak"]),
    "role-reactivity": (check_role_reactivity, ["no-reprobe"]),
    "identity-switch": (check_identity_switch, ["same-principal"]),
    "key-allowlist": (check_key_allowlist, ["allow-empty-only"]),
    "session": (check_session, []),
    "navigation": (check_navigation, []),
    "system-redirects": (check_system_redirects, []),
    "system": (check_system, []),
    "reload-failure": (check_reload_failure, []),
    "clean-and-redirects": (check_clean_and_redirects, ["inline-style"]),
    "names-as-text": (check_names_as_text, ["names-as-html", "uncaught"]),
    "overview-drilldown": (check_overview_drilldown, ["exact-dropped"]),
    "range-survives": (check_range_survives, ["range-dropped"]),
    "request-search": (check_request_search, []),
    "request-layout": (check_request_layout, []),
    "request-columns": (check_request_columns, ["narrow-subscription"]),
    "next-steps": (check_next_steps, []),
    "sparse-detail": (check_sparse_detail, []),
    "flat-detail": (check_flat_detail, []),
    "detail": (check_detail, ["focus-lost"]),
    "images": (check_images, []),
    "failed-distribution": (check_failed_distribution, []),
    "accounts": (check_accounts, []),
    "cycle-share": (check_cycle_share, []),
    "external-credits": (check_external_credits, ["lost-credit-bucket"]),
    "share-edit": (check_share_edit, []),
    "maintenance": (check_maintenance, []),
    "settings-sections": (check_settings_sections, []),
    "config-conflicts": (check_config_conflicts, []),
    "settings": (check_settings, []),
    "side-hover": (check_side_hover, []),
    "card-layers": (check_card_layers, []),
    "info-alignment": (check_info_alignment, []),
    "phone-details": (check_phone_details, ["grid-hole", "loose-chevron", "bare-detail", "crushed-name", "unbroken-label"]),
    "widths": (check_widths, ["too-wide", "tabs-overflow"]),
    "multi-model": (check_multi_model, []),
    "scoped-candidates": (check_scoped_candidates, ["unscoped-candidates"]),
    "no-shift": (check_no_shift, ["gutter-dropped"]),
    "desktop-drawer": (check_desktop_drawer, []),
    "group-scroll": (check_group_scroll, []),
}
FAULT_FAILURES = {
    "api-401": "right password: main navigation never appeared after login",
    "form-remount": "login form was remounted after a failed login",
    "autocomplete-dropped": "setup field attributes",
    "username-missing": "change-password form has no username",
    "password-input": "password field in the secret dialog",
    "root-row-leak": "root row visible to",
    "no-reprobe": "403 did not re-check the session",
    "same-principal": "generated password survived the identity switch",
    "allow-empty-only": "can be saved",
    "viewer-can-write": "enabled for a viewer",
    "lost-credit-bucket": "saved API Key bucket is missing",
    "inline-style": "CSP violations:",
    "names-as-html": "element(s) were built from a name's markup",
    "uncaught": "uncaught page errors:",
    "exact-dropped": "rows other than dev:",
    "range-dropped": "range=24h did not survive",
    "unscoped-candidates": "listed outside the window",
    "focus-lost": "close with Escape: focus went to",
    "narrow-subscription": "subscription column too narrow:",
    "grid-hole": "uneven figure grid",
    "loose-chevron": "loose chevron",
    "bare-detail": "group without a surface",
    "crushed-name": "name squeezed to 0 px",
    "unbroken-label": "label runs into its value",
    "too-wide": "px wide in a 390 px viewport",
    "tabs-overflow": "request tabs scroll",
    "gutter-dropped": "subscription drawer: opening a subscription drawer moved main",
}


# ---- runner -------------------------------------------------------------------------------------


def start_demo(binary, evidence, port, name="demo", env=None):
    if not port:
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            port = s.getsockname()[1]
    log = open(evidence / f"{name}.log", "w")
    proc = subprocess.Popen([str(binary), f"127.0.0.1:{port}", str(evidence / f"{name}-data")],
                            stdout=subprocess.PIPE, stderr=log, text=True, env={**os.environ, **(env or {})})
    ready = threading.Event()

    def pump():
        for line in proc.stdout:
            log.write(line)
            log.flush()
            if line.startswith("ui demo on "):
                ready.set()

    threading.Thread(target=pump, daemon=True).start()
    deadline = time.monotonic() + 60
    while not ready.wait(0.1):
        if proc.poll() is not None or time.monotonic() > deadline:
            stop(proc)
            raise SystemExit(f"ui_demo did not start; see {evidence / (name + '.log')}")
    base = f"http://127.0.0.1:{port}"
    while True:
        try:
            with urllib.request.urlopen(base + "/ui", timeout=2) as r:
                if r.status == 200:
                    return proc, base
        except OSError:
            pass
        if proc.poll() is not None or time.monotonic() > deadline:
            stop(proc)
            raise SystemExit(f"ui_demo did not serve /ui; see {evidence / (name + '.log')}")
        time.sleep(0.1)


def stop(proc):
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()


async def run_one(browser, base, evidence, name, fault):
    fn = CHECKS[name][0]
    label = name + (f"+{fault}" if fault else "")
    run = Run(browser, base, evidence, label.replace("+", "--"))
    started = time.monotonic()
    failed = None
    try:
        await fn(run, fault)
    except CheckFailed as e:
        failed = str(e)
    except PlaywrightTimeout as e:
        failed = f"{run.step_name}: timed out: {str(e).splitlines()[0]}"
    finally:
        await run.close(failed is not None)
    return {"check": name, "fault": fault, "failed": failed, "seconds": round(time.monotonic() - started, 2)}


async def main_async(args, evidence, base):
    async with async_playwright() as pw:
        try:
            browser = await pw.chromium.launch()
        except PlaywrightError as e:
            print(f"cannot launch Chromium: {str(e).splitlines()[0]}\n"
                  "install it with: uv run --no-project --with playwright==1.65.2 playwright install chromium-headless-shell",
                  file=sys.stderr)
            return 77, []
        results = []
        for name in args.check or list(CHECKS):
            clean = await run_one(browser, base, evidence, name, None)
            results.append(clean)
            if args.self_test:
                for fault in CHECKS[name][1]:
                    if clean["failed"]:  # a failure would prove nothing about this fault
                        results.append({"check": name, "fault": fault, "failed": None, "seconds": 0, "skipped": True})
                    else:
                        results.append(await run_one(browser, base, evidence, name, fault))
        await browser.close()
    ok = True
    for r in results:
        if r.get("skipped"):
            good, verdict = False, "inconclusive"
        elif r["fault"] is None:
            good, verdict = r["failed"] is None, "pass" if r["failed"] is None else "FAIL"
        else:  # unrelated timeouts / locator failures do not establish fault detection
            good = FAULT_FAILURES[r["fault"]] in (r["failed"] or "")
            verdict = "detected" if good else ("WRONG FAILURE" if r["failed"] else "NOT DETECTED")
        ok &= good
        what = f"{r['check']}" + (f" with fault {r['fault']}" if r["fault"] else "")
        print(f"{verdict:>12}  {what}  ({r['seconds']} s)" + (f"\n{'':>14}{r['failed']}" if r["failed"] else ""))
    return (0 if ok else 1), results


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    source = ap.add_mutually_exclusive_group()
    source.add_argument("--demo", type=Path, default=Path(os.environ.get("CARGO_TARGET_DIR", "target")) / "debug/examples/ui_demo",
                        help="built ui_demo executable (cargo build --locked -p ciallopa --example ui_demo)")
    source.add_argument("--url", help="base URL of an already running synthetic ui_demo (use fresh demo data; "
                        "skips the setup check, which needs its own demo)")
    ap.add_argument("--check", action="append", choices=list(CHECKS), help="run only this check (repeatable)")
    ap.add_argument("--self-test", action="store_true", help="also require each injected fault to fail its check")
    ap.add_argument("--evidence", type=Path, help="new directory for the demo log, screenshots and results.json")
    ap.add_argument("--port", type=int, default=0, help="local demo port (default: choose a free port)")
    args = ap.parse_args()
    if args.url and args.port:
        ap.error("--port applies only when starting a local demo")
    if not args.url and (not args.demo.is_file() or not os.access(args.demo, os.X_OK)):
        ap.error(f"{args.demo} is not an executable; build it with cargo build --locked -p ciallopa --example ui_demo")
    if args.evidence:
        args.evidence.mkdir(parents=True, exist_ok=False)
        evidence = args.evidence
    else:
        evidence = Path(tempfile.mkdtemp(prefix="ciallopa-ui-browser-"))
    if args.url and not args.check:  # the setup check needs a server without users
        args.check = [name for name in CHECKS if name != "setup"]
    global DEMO_BINARY
    DEMO_BINARY = None if args.url else args.demo.resolve()
    proc, base = (None, args.url.rstrip("/")) if args.url else start_demo(DEMO_BINARY, evidence, args.port)
    try:
        code, results = asyncio.run(main_async(args, evidence, base))
    finally:
        if proc is not None:
            stop(proc)
    (evidence / "results.json").write_text(json.dumps(results, indent=2, ensure_ascii=False) + "\n")
    print(f"evidence: {evidence}")
    sys.exit(code)


if __name__ == "__main__":
    main()
