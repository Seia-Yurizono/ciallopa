"use strict";
// Core: Preact + HTM bindings, formatting, the API client, the URL router, the shared time/entity
// scope, small global stores (meta, toasts, dialogs) and data hooks. Every script shares one scope;
// load-time code only defines things. The page holds no domain logic: labels for error codes and
// every setting come from GET /admin/v1/meta, account / key state from the admin views.

const {h, render, Fragment} = preact;
const {useState, useEffect, useMemo, useRef, useCallback, useReducer, useLayoutEffect} = preactHooks;
const html = htm.bind(h);

// ---------- browser storage (each access may throw in private mode or with blocked storage) ----------
const Store = (() => {
  const get = k => {
    try {
      return localStorage.getItem(k);
    } catch (_) {
      return null;
    }
  };
  const set = (k, v) => {
    try {
      if (v === null || v === undefined) localStorage.removeItem(k);
      else localStorage.setItem(k, v);
    } catch (_) {
      // storage unavailable: the value just is not remembered
    }
  };
  return {get, set};
})();

// ---------- formatting ----------
const Fmt = (() => {
  const NONE = "—";
  const isNum = v => v !== null && v !== undefined && v !== "" && Number.isFinite(Number(v));
  const nf = new Intl.NumberFormat("zh-CN");
  const decimal = new Intl.NumberFormat("en-US", {maximumFractionDigits: 1, useGrouping: false});
  const fixed2 = new Intl.NumberFormat("zh-CN", {minimumFractionDigits: 2, maximumFractionDigits: 2});
  const p2 = v => String(v).padStart(2, "0");
  const exact = v => (isNum(v) ? nf.format(Number(v)) : NONE);
  const credits = v => isNum(v) ? fixed2.format(v) : NONE;
  // Accept numbers copied from the drawer, including thousands separators.
  function creditAmount(value) {
    const s = value.trim();
    if (!/^(?:\d+|\d{1,3}(?:,\d{3})+)(?:\.\d+)?(?:[eE][+-]?\d+)?$/.test(s)) return null;
    const n = Number(s.replaceAll(",", ""));
    return Number.isFinite(n) ? n : null;
  }
  // fixed: always two decimals below 1000 ("115.50"), so a column of points lines up
  function n(v, fixed) {
    if (!isNum(v)) return NONE;
    if (Math.abs(v) < 1000) return fixed ? fixed2.format(v) : nf.format(Math.round(v * 100) / 100);
    // Promote at the rounding boundary so 999.95K renders as 1M.
    const [scale, suffix] = Math.abs(v) >= 999.95e6 ? [1e9, "B"] : Math.abs(v) >= 999.95e3 ? [1e6, "M"] : [1e3, "K"];
    return decimal.format(v / scale) + suffix;
  }
  const tps = v => isNum(v) ? decimal.format(v) + " Token/s" : NONE;
  // ratio 0..1 → "12%" / "4.5%"; fixed `digits` keep a column aligned ("12.0%", "<0.1%", "0.0%")
  function pct(v, digits) {
    if (!isNum(v)) return NONE;
    v = Number(v);
    const d = digits === undefined ? (Math.abs(v) < 0.1 && v !== 0 ? 1 : 0) : digits;
    if (d === 1 && v > 0 && v < 0.0005) return "<0.1%";
    return (v * 100).toFixed(d) + "%";
  }
  // percentage points (0..100) → "42%"
  const pts = (v, digits) => (isNum(v) ? pct(Number(v) / 100, digits) : NONE);
  function usd(v) {
    if (!isNum(v)) return NONE;
    v = Number(v);
    if (v > 0 && v < 0.01) return "<$0.01";
    return "$" + (v >= 1000 ? nf.format(Math.round(v)) : v.toFixed(2));
  }
  // milliseconds → "<1 ms" / "850 ms" / "12.3 s" / "1m 05s" / "2h 10m" / "3d 4h". Whole seconds are
  // rounded first, so 3599.6 s reads "1h 00m", never "60m 00s".
  function ms(v) {
    if (!isNum(v)) return NONE;
    v = Number(v);
    if (v < 999.5) return (v > 0 && v < 1 ? "<1" : Math.round(v)) + " ms";
    if (v < 59950) return (v / 1000).toFixed(v < 9995 ? 2 : 1) + " s";
    const s = Math.round(v / 1000);
    if (s < 3600) return Math.floor(s / 60) + "m " + p2(s % 60) + "s";
    if (s < 86400) return Math.floor(s / 3600) + "h " + p2(Math.floor((s % 3600) / 60)) + "m";
    return Math.floor(s / 86400) + "d " + Math.floor((s % 86400) / 3600) + "h";
  }
  // seconds → "3 天 2 小时" / "2 小时 5 分" / "4 分 10 秒"
  function dur(s) {
    if (!isNum(s)) return NONE;
    s = Math.max(0, Math.round(Number(s)));
    const d = Math.floor(s / 86400), hh = Math.floor((s % 86400) / 3600), m = Math.floor((s % 3600) / 60);
    if (d) return d + " 天" + (hh ? " " + hh + " 小时" : "");
    if (hh) return hh + " 小时" + (m ? " " + m + " 分" : "");
    if (m) return m + " 分" + (s % 60 && m < 10 ? " " + (s % 60) + " 秒" : "");
    return s + " 秒";
  }
  function bytes(v) {
    if (!isNum(v)) return NONE;
    v = Number(v);
    const u = ["B", "KiB", "MiB", "GiB", "TiB"];
    let i = 0;
    while (v >= 1024 && i < u.length - 1) {
      v /= 1024;
      i++;
    }
    return (i ? v.toFixed(v < 10 ? 1 : 0) : v) + " " + u[i];
  }
  const date = ms => new Date(Number(ms));
  const day = ms => (isNum(ms) ? p2(date(ms).getMonth() + 1) + "-" + p2(date(ms).getDate()) : NONE);
  const hm = ms => (isNum(ms) ? p2(date(ms).getHours()) + ":" + p2(date(ms).getMinutes()) : NONE);
  function time(ms, sec) {
    if (!isNum(ms)) return NONE;
    const d = date(ms);
    return day(ms) + " " + hm(ms) + (sec ? ":" + p2(d.getSeconds()) : "");
  }
  function full(ms) {
    if (!isNum(ms)) return NONE;
    return date(ms).getFullYear() + "-" + time(ms, true);
  }
  // relative to now: "3 分钟前" / "2 小时后"
  function rel(ms) {
    if (!isNum(ms)) return NONE;
    const s = (Number(ms) - Date.now()) / 1000;
    if (Math.abs(s) < 45) return "刚刚";
    return s < 0 ? dur(-s) + "前" : dur(s) + "后";
  }
  return {NONE, isNum, exact, credits, creditAmount, n, tps, pct, pts, usd, ms, dur, bytes, day, hm, time, full, rel};
})();

// ---------- tiny observable ----------
function observable(initial) {
  let value = initial;
  const subs = new Set();
  return {
    get: () => value,
    set(next) {
      value = typeof next === "function" ? next(value) : next;
      subs.forEach(f => f(value));
    },
    sub(f) {
      subs.add(f);
      return () => subs.delete(f);
    },
  };
}

function useObservable(o) {
  const [, tick] = useState(0);
  useEffect(() => o.sub(() => tick(x => x + 1)), [o]);
  return o.get();
}

// ---------- API ----------
// Api.auth: null while the first probe runs, then GET /admin/v1/session as is:
// {state: "setup" | "login" | "ready", user: {username, role} | null, can: {config, accounts, keys, users},
// password_policy: {min_length, max_length, min_classes}}. The server decides every capability.
const Api = (() => {
  const auth = observable(null);
  const notice = observable("");
  const eventKey = "ciallopa_auth_event";
  const NONE = {config: false, accounts: false, keys: false, users: false};
  const POLICY = {min_length: 12, max_length: 256, min_classes: 3};
  let revision = 0;

  // Who the page acts as: "<username>:<role>" while signed in, else "". The shell is keyed by it, so
  // another principal or role (a sign-in in another tab, a demotion) never inherits page state.
  const principal = s => s?.state === "ready" && s.user ? s.user.username + ":" + s.user.role : "";

  function setAuth(session, message = "", notify = false) {
    revision++;
    notice.set(message);
    // An open confirmation belongs to the principal that opened it: dismissed on sign-out and on
    // any identity switch (ready → ready included), before the new session renders.
    if (session?.state !== "ready" || principal(session) !== principal(auth.get())) Dialogs.get()?.resolve(false);
    auth.set(session);
    if (notify) Store.set(eventKey, String(Date.now()));
  }
  // The signed-out state without asking the server (logout, or a probe that could not be answered).
  const signedOut = () => ({state: "login", user: null, can: NONE, password_policy: auth.get()?.password_policy || POLICY});

  // keep: a background re-check (after a 403) leaves the current state alone when it fails.
  async function probe(message = "", keep = false) {
    const id = ++revision;
    try {
      const session = await get("/admin/v1/session");
      if (id === revision) setAuth(session, message);
    } catch (e) {
      if (id === revision && !keep) setAuth(signedOut(), e.message);
    }
  }
  addEventListener("storage", e => {
    if (e.key === eventKey) probe();
  });

  function failure(message, props) {
    return Object.assign(new Error(message), props || {});
  }

  // req(method, path, body?, {signal, ifMatch, background}) → parsed JSON. Errors carry .status / .body;
  // aborted calls reject with .aborted. Ignore stale 401s from an earlier session.
  async function req(method, path, body, opts) {
    opts = opts || {};
    const id = revision;
    const headers = {};
    if (method !== "GET") headers["Content-Type"] = "application/json";
    else if (opts.background) headers["X-Ciallopa-Background"] = "1";
    if (opts.ifMatch) headers["If-Match"] = '"' + opts.ifMatch + '"';
    let r;
    try {
      r = await fetch(path, {method, headers, cache: "no-store", credentials: "same-origin", redirect: "manual",
        referrerPolicy: "no-referrer", signal: opts.signal,
        body: method === "GET" ? undefined : JSON.stringify(body === undefined ? {} : body)});
    } catch (e) {
      if (e && e.name === "AbortError") throw failure("aborted", {aborted: true});
      throw failure("网络错误（" + e.message + "）", {network: true});
    }
    // Behind an access gateway an expired login answers with a redirect or an HTML page.
    if (r.type === "opaqueredirect" || r.status === 0 || (r.headers.get("content-type") || "").includes("text/html")) {
      throw failure("访问网关要求重新登录，请刷新页面", {gate: true});
    }
    let j = null;
    try {
      j = await r.json();
    } catch (_) {
      // not JSON: the status decides
    }
    const ready = auth.get()?.state === "ready";
    // A session that ended (expired, logged out elsewhere, password changed) shows the login again.
    if (r.status === 401 && id === revision && ready) {
      Store.set(eventKey, String(Date.now()));
      probe("登录已失效，请重新登录");
    }
    const role = r.status === 403 && j?.error?.code === "insufficient_role";
    // The role changed under this tab (demoted): read the capabilities again so controls follow.
    if (role && ready) probe("", true);
    if (!r.ok) {
      const msg = role ? "当前角色无权执行此操作" : (j && j.error && j.error.message) || "请求失败（HTTP " + r.status + "）";
      throw failure(msg, {status: r.status, code: j?.error?.code, body: j});
    }
    return j;
  }

  const get = (path, opts) => req("GET", path, undefined, opts);
  const send = (method, path, body, opts) => req(method, path, body, opts);
  function append(q, k, value) {
    for (const v of Array.isArray(value) ? value : [value]) {
      if (v !== "" && v != null && v !== false) q.append(k, v === true ? "1" : v);
    }
  }
  function qs(o) {
    const u = new URLSearchParams();
    for (const k in o) append(u, k, o[k]);
    const s = u.toString();
    return s ? "?" + s : "";
  }
  return {auth, notice, principal, setAuth, signedOut, probe, req, get, send, append, qs, NONE};
})();

// The signed-in user and what the role may change, for code outside components (views use useSession).
const Session = {
  user: () => Api.auth.get()?.user || null,
  can: k => !!Api.auth.get()?.can?.[k],
};
function useSession() {
  return useObservable(Api.auth) || {state: "login", user: null, can: Api.NONE};
}

// ---------- meta: error catalog and settings schema (GET /admin/v1/meta) ----------
const Meta = (() => {
  const state = observable({errors: new Map(), schema: [], loaded: false});
  async function load() {
    try {
      const m = await Api.get("/admin/v1/meta");
      state.set({errors: new Map((m.errors || []).map(e => [e.code, e])), schema: m.settings_schema || [], loaded: true});
    } catch (e) {
      state.set({errors: new Map(), schema: [], loaded: true, error: e.message});
    }
  }
  // An unknown code is shown verbatim.
  function err(code) {
    const e = code ? state.get().errors.get(code) : null;
    return {code, label: e ? e.zh_label : code || "", tip: e ? e.zh_tip : null, desc: e ? e.en_desc : null, spec: e};
  }
  return {state, load, err};
})();

// ---------- toasts and dialogs ----------
const Toasts = observable([]);
let toastSeq = 0;
function readableError(text) {
  const s = String(text);
  const i = s.indexOf("{");
  if (i < 0) return s;
  try {
    const body = JSON.parse(s.slice(i));
    return s.slice(0, i) + (body.error?.message || body.message || "服务响应异常");
  } catch {
    return s;
  }
}

function toast(text, kind) {
  if (kind === "err") text = readableError(text);
  const id = ++toastSeq;
  Toasts.set(list => list.concat({id, text, kind: kind || "ok"}).slice(-4));
  setTimeout(() => dismissToast(id), kind === "err" ? 7000 : 3500);
}
const dismissToast = id => Toasts.set(list => list.filter(t => t.id !== id));
const fail = (e, what) => {
  if (e && !e.aborted) toast((what ? what + "失败：" : "") + e.message, "err");
};

// Dialog stack: ask({title, body, ok, danger, cancel}) → Promise<boolean>.
const Dialogs = observable(null);
let askSeq = 0;
function ask(o) {
  return new Promise(resolve => Dialogs.set(Object.assign({}, o, {id: ++askSeq, resolve: v => {
    Dialogs.set(null);
    resolve(v);
  }})));
}

// ---------- router (History API) ----------
const Router = (() => {
  const loc = observable(0);
  let guard = null; // () => Promise<boolean>: false keeps the page (unsaved changes)
  let dirtyLayers = 0; // open Layer(s) with unsaved draft: block Back / link navigation until confirmed
  const confirmDraft = () => ask({title: "放弃未保存的内容？", body: "已填写的内容不会保留。", ok: "放弃", cancel: "继续编辑", danger: true});
  let fix = () => {}; // URL fixups (replaceState) before views see a new location
  const cur = () => ({path: location.pathname.replace(/\/+$/, "") || "/ui", query: new URLSearchParams(location.search),
    hash: decodeURIComponent(location.hash.slice(1))});
  // Old addresses keep working: a URL or location → the address it stands for. Pure, so the rewrite
  // (normalize) and the unsaved-changes guard (leaves) always agree on which page a link opens.
  // The API Key list was a tab of 订阅 (?tab=keys&user=<label>); it is /ui/keys?key=<label> now.
  function canonical({pathname, search, hash}) {
    const path = pathname.replace(/\/+$/, "") || "/ui";
    const q = new URLSearchParams(search);
    const key = q.get("key") || q.get("user");
    if (path === "/ui/accounts" && q.get("tab") === "keys") {
      return {pathname: "/ui/keys", search: key ? "?" + new URLSearchParams({key}) : "", hash: ""};
    }
    if (path === "/ui/keys" && q.has("user")) {
      q.delete("user");
      if (key) q.set("key", key);
      const s = q.toString();
      return {pathname: path, search: s ? "?" + s : "", hash};
    }
    if (path === "/ui/settings" && hash === "#runtime") return {pathname: "/ui/system", search: "", hash: ""};
    if (path === "/ui/settings" && hash === "#prices") return {pathname: "/ui/system", search: "", hash};
    return {pathname: path, search, hash};
  }
  // Whether going from one location to the other changes the page.
  function leaves(from, to) {
    const a = canonical(from), b = canonical(to);
    return a.pathname !== b.pathname || (a.pathname === "/ui" && a.hash !== b.hash);
  }
  // The location on screen: Back / Forward to another page asks the guard first and, when it says
  // stay, puts that location back.
  let shown = location.href;
  addEventListener("popstate", async () => {
    const from = new URL(shown), to = new URL(location.href);
    if (guard && leaves(from, to)) {
      const back = shown;
      if (!(await guard())) return history.pushState(null, "", back);
    } else if (dirtyLayers > 0 && from.href !== to.href) {
      const back = shown;
      if (!(await confirmDraft())) return history.pushState(null, "", back);
    }
    fix();
    shown = location.href;
    loc.set(x => x + 1);
  });
  // Rewrites an old address in place, before views see it.
  function normalize() {
    const to = canonical(location);
    const next = to.pathname + to.search + to.hash;
    if (next !== location.pathname + location.search + location.hash && (to.pathname !== cur().path || to.search !== location.search)) {
      history.replaceState(null, "", next);
    }
    shown = location.href;
  }
  async function go(url, opts) {
    opts = opts || {};
    const target = new URL(url, location.href);
    const moved = leaves(target, new URL(location.href));
    if (!opts.force && guard && moved && !(await guard())) return false;
    if (!opts.force && dirtyLayers > 0 && target.href !== location.href && !(await confirmDraft())) return false;
    history[opts.replace ? "replaceState" : "pushState"](null, "", target.pathname + target.search + target.hash);
    fix();
    shown = location.href;
    loc.set(x => x + 1);
    if (moved) scrollTo(0, 0);
    return true;
  }
  const queryAll = k => cur().query.getAll(k);
  // Each patch replaces the whole list for its key. Empty values remove it.
  function setQuery(patch, opts) {
    const c = cur();
    const q = new URLSearchParams(c.query);
    for (const k in patch) {
      q.delete(k);
      Api.append(q, k, patch[k]);
    }
    for (const k of ["model", "key", "instance"]) if (!q.has(k)) q.delete("exact_" + k);
    const s = q.toString();
    return go(c.path + (s ? "?" + s : "") + (c.hash ? "#" + c.hash : ""), Object.assign({force: true}, opts));
  }
  function useRoute() {
    useObservable(loc);
    return cur();
  }
  function holdDirty() {
    dirtyLayers += 1;
    let released = false;
    return () => {
      if (released) return;
      released = true;
      dirtyLayers = Math.max(0, dirtyLayers - 1);
    };
  }
  return {guard: () => guard, cur, normalize, go, queryAll, setQuery, useRoute, setGuard: g => (guard = g), holdDirty, onChange: f => (fix = f)};
})();

// Internal links: <a href="/ui/..."> navigate without a reload.
function onLink(e) {
  const a = e.target.closest && e.target.closest("a[href^='/ui']");
  if (!a || e.defaultPrevented || e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || a.target) return;
  e.preventDefault();
  Router.go(a.getAttribute("href"));
}

// ---------- shared scope: time range and entity filters, kept in the URL ----------
// URL fields: range (24h | 7d | 30d) or fixed from/to (ms); account, model, key, instance with
// exact_model / exact_key / exact_instance. The URL is the only source of truth: a range that is in
// the URL always wins over the one remembered in this browser (which only fills a URL without one).
const Scope = (() => {
  const RANGES = {"24h": 864e5, "7d": 7 * 864e5, "30d": 30 * 864e5};
  const RANGE_LABEL = {"24h": "24h", "7d": "7d", "30d": "30d"};
  const ENTITY = ["account", "model", "key", "instance"];
  const ENTITY_LABEL = {account: "订阅", model: "模型", key: "API Key", instance: "实例"};
  const STORE = "ciallopa_range";
  const int = v => (v && /^\d+$/.test(v) ? Number(v) : null);

  function read(q) {
    const from = int(q.get("from")), to = int(q.get("to"));
    const fixed = from !== null && to !== null && from <= to;
    const s = {range: RANGES[q.get("range")] ? q.get("range") : "24h", from: fixed ? from : null, to: fixed ? to : null};
    for (const k of ENTITY) {
      s[k] = [...new Set(q.getAll(k).filter(Boolean))];
      if (k !== "account") s["exact_" + k] = !!s[k].length && q.get("exact_" + k) === "1";
    }
    return s;
  }
  function setRange(r) {
    Store.set(STORE, r);
    Router.setQuery({range: r, from: null, to: null});
  }
  // {from, to}: fixed bounds, or the rolling range ending now.
  function span(s, now) {
    if (s.from !== null) return {from: s.from, to: s.to, fixed: true};
    const to = now || Date.now();
    return {from: to - RANGES[s.range], to, fixed: false};
  }
  // Keep the original substring semantics of legacy links until that dimension is edited.
  function filters(s) {
    const o = {};
    for (const k of ENTITY) {
      if (!s[k]?.length) continue;
      o[k] = s[k];
      if (k !== "account" && s["exact_" + k] !== false) o["exact_" + k] = 1;
    }
    return o;
  }
  const pick = (k, value) => k === "account" ? {account: value} : {[k]: value, ["exact_" + k]: value?.length ? 1 : null};
  const clear = k => pick(k, null);
  const count = s => ENTITY.reduce((n, k) => n + (s[k]?.length || 0), 0);
  const without = (s, k, value) => pick(k, s[k].filter(v => v !== value));
  const removeOne = (s, k, value) => Router.setQuery({id: null, ...without(s, k, value)});
  function chips(s, accounts = []) {
    const names = new Map(accounts.map(a => [a.id, a.email || a.id]));
    return ENTITY.flatMap(k => s[k].map(raw => ({
      id: k + ":" + raw, dim: k, raw, label: ENTITY_LABEL[k] + (s["exact_" + k] === false ? "（包含）" : ""),
      value: k === "account" ? names.get(raw) || raw : raw, title: raw, clear: without(s, k, raw),
    })));
  }
  function applyDraft(draft) {
    const current = read(Router.cur().query);
    const patch = {};
    for (const k of ENTITY) {
      const values = draft[k] || [];
      if (values.length !== current[k].length || values.some((v, i) => v !== current[k][i])) Object.assign(patch, pick(k, values));
    }
    if (Object.keys(patch).length) return Router.setQuery({id: null, ...patch});
  }
  const clearAll = () => Router.setQuery(Object.assign({id: null}, ...ENTITY.map(clear)));
  const bucket = w => (w.to - w.from > 8 * 864e5 ? "day" : "hour");
  // Buckets are aligned to the clock and end exclusively. URL bounds are inclusive.
  function bounds(data, first, last = first) {
    const b = data.summary.buckets, w = data.w;
    const end = b[last].end_ms ?? b[last].start_ms + (bucket(w) === "day" ? 864e5 : 36e5);
    return {from: Math.max(w.from, b[first].start_ms), to: Math.min(w.to, end - 1)};
  }
  return {bounds, RANGES, RANGE_LABEL, ENTITY, ENTITY_LABEL, read, setRange, span, filters, pick, clear, bucket,
    count, chips, removeOne, applyDraft, clearAll};
})();

// ---------- data hooks ----------
// Bumped by the top bar refresh button (manual) and every 30 s by auto refresh.
const Refresh = observable({n: 0, manual: false});
let scopeCache;
Api.auth.sub(() => { scopeCache = null; });
function refreshNow(manual) {
  if (manual) scopeCache = null;
  Refresh.set(r => ({n: r.n + 1, manual}));
}
const AutoRefresh = observable(Store.get("ciallopa_auto") !== "0");
setInterval(() => {
  if (AutoRefresh.get() && document.visibilityState === "visible" && !Dialogs.get() && !document.body.classList.contains("has-layer")) {
    refreshNow(false);
  }
}, 30000);

// useFetch(loader({signal, background}) → Promise, deps) → {data, error, loading, reload, key}
// Keeps the previous data while a reload runs; a late reply of an older call is dropped. `key`
// names the deps of the data on screen, so a view can tell data of an older query apart.
function useFetch(loader, deps, opts) {
  opts = opts || {};
  const [st, set] = useState({data: null, error: null, loading: true, key: null});
  const seq = useRef(0);
  const refresh = useObservable(Refresh);
  const depKey = JSON.stringify(deps);
  const run = useCallback((quiet, background = false) => {
    const id = ++seq.current;
    const ac = new AbortController();
    set(s => Object.assign({}, s, {loading: !quiet || s.loading, error: quiet ? s.error : null}));
    loader({signal: ac.signal, background}).then(
      data => id === seq.current && set({data, error: null, loading: false, key: depKey}),
      error => {
        if (id !== seq.current || error.aborted) return;
        set(s => Object.assign({}, s, {loading: false, error, data: opts.clearOnError ? null : s.data,
          key: opts.clearOnError ? null : s.key}));
      });
    return ac;
  }, [depKey]);
  useEffect(() => {
    const ac = run(false);
    return () => ac.abort();
  }, [depKey]);
  const first = useRef(true);
  useEffect(() => {
    if (first.current) {
      first.current = false;
      return undefined;
    }
    if (opts.noAuto) return undefined;
    const ac = run(true, !refresh.manual);
    return () => ac.abort();
  }, [refresh]);
  // Installing a write response also supersedes an older in-flight read.
  const replace = data => {
    ++seq.current;
    set({data, error: null, loading: false, key: depKey});
  };
  return Object.assign({}, st, {reload: () => run(true), poll: () => run(true, true), replace, depKey});
}

// Candidates are labels seen in the active time window. Rolling ranges leave `to` open, like the
// request list, so new requests are not clipped. Share in-flight reads across pickers for one
// window; another window, a refresh or 30 s fetch again. A rejected request is retryable immediately.
const scopeWindow = s => s.from !== null ? `fixed:${s.from}:${s.to}` : `range:${s.range}`;
function loadScopeValues(s, tick = 0, background = false) {
  const key = [scopeWindow(s), tick, Refresh.get().n].join("|");
  if (!scopeCache || scopeCache.key !== key || Date.now() >= scopeCache.expires) {
    const w = Scope.span(s);
    const request = Api.get("/usage/v1/scope-values" + Api.qs({all: 1, from: w.from, to: w.fixed ? w.to : null}), {background});
    scopeCache = {key, expires: Date.now() + 30000, request};
    request.catch(() => { if (scopeCache?.request === request) scopeCache = null; });
  }
  return scopeCache.request;
}

// `selected`: draft values per dimension. Those absent from the window stay listed (count 0,
// `missing`) so they can be unchecked; unselected values outside the window never show.
function useScopeOptions(s, accounts = [], refreshTick = 0, selected = null) {
  const {data, key, depKey, loading, error, reload} = useFetch(({background}) => loadScopeValues(s, refreshTick, background),
    [refreshTick, scopeWindow(s)]);
  const current = key === depKey ? data : null;
  const options = useMemo(() => {
    const byId = new Map(accounts.map(a => [a.id, a]));
    return Object.fromEntries(Scope.ENTITY.map(k => {
      const rows = current?.[k] || [];
      const seen = new Set(rows.map(r => r.value));
      const missing = current ? (selected?.[k] || []).filter(v => !seen.has(v)).map(value => ({value, count: 0, missing: true})) : [];
      return [k, rows.concat(missing).map(item => {
        const a = k === "account" && byId.get(item.value);
        const secondary = a ? [a.email && a.id, a.plan, STATUS[a.status]?.[0] || a.status].filter(Boolean).join(" · ") : "";
        return {...item, primary: a?.email || item.value, secondary};
      })];
    }));
  }, [accounts, current, selected]);
  return {options, loading: loading || !current && !error, error, reload};
}

// Numeric score, descending. Equal scores retain the server's frequency order.
function fuzzyMatch(query, primary, secondary = "") {
  const q = query.trim().toLowerCase();
  if (!q) return 1;
  const rank = text => {
    const v = text.toLowerCase();
    if (v === q) return 1000;
    if (v.startsWith(q)) return 600 - Math.min(100, v.length - q.length);
    const i = v.indexOf(q);
    if (i >= 0) return 400 - Math.min(100, i);
    let j = 0;
    for (const c of v) if (c === q[j] && ++j === q.length) return 100;
    return 0;
  };
  return Math.max(rank(primary), rank(secondary));
}

// Re-render every `ms` (relative times, countdowns).
function useTick(ms) {
  const [, set] = useState(0);
  useEffect(() => {
    const t = setInterval(() => set(x => x + 1), ms);
    return () => clearInterval(t);
  }, [ms]);
}

function useMedia(query) {
  const mq = useMemo(() => matchMedia(query), [query]);
  const [on, set] = useState(mq.matches);
  useEffect(() => {
    const f = () => set(mq.matches);
    mq.addEventListener("change", f);
    return () => mq.removeEventListener("change", f);
  }, [mq]);
  return on;
}

// Runs an action with a busy flag; failures become an error toast. → [run, busy]
function useAction(fn, what) {
  const [busy, setBusy] = useState(false);
  const run = async (...args) => {
    if (busy) return undefined;
    setBusy(true);
    try {
      return await fn(...args);
    } catch (e) {
      fail(e, what);
      return undefined;
    } finally {
      setBusy(false);
    }
  };
  return [run, busy];
}

async function copyText(text) {
  try {
    await navigator.clipboard.writeText(text);
    toast("已复制");
  } catch (_) {
    toast("无法写入剪贴板", "err");
  }
}

const cx = (...a) => a.filter(Boolean).join(" ");
