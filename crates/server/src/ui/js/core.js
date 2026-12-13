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
  const area = kind => (kind === "session" ? globalThis.sessionStorage : globalThis.localStorage);
  const get = (k, kind) => {
    try {
      return area(kind).getItem(k);
    } catch (_) {
      return null;
    }
  };
  const set = (k, v, kind) => {
    try {
      if (v === null || v === undefined) area(kind).removeItem(k);
      else area(kind).setItem(k, v);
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
  const compact = new Intl.NumberFormat("zh-CN", {notation: "compact", maximumFractionDigits: 1});
  const p2 = v => String(v).padStart(2, "0");
  const exact = v => (isNum(v) ? nf.format(Number(v)) : NONE);
  const n = v => (!isNum(v) ? NONE : Math.abs(Number(v)) < 1e4 ? nf.format(Math.round(Number(v) * 100) / 100) : compact.format(Number(v)));
  // ratio 0..1 → "12.3%"
  function pct(v, digits) {
    if (!isNum(v)) return NONE;
    const d = digits === undefined ? (Math.abs(v) < 0.1 && v !== 0 ? 1 : 0) : digits;
    return (Number(v) * 100).toFixed(d) + "%";
  }
  // percentage points (0..100) → "42%"
  const pts = (v, digits) => (isNum(v) ? pct(Number(v) / 100, digits) : NONE);
  function usd(v) {
    if (!isNum(v)) return NONE;
    v = Number(v);
    if (v > 0 && v < 0.01) return "<$0.01";
    return "$" + (v >= 1000 ? nf.format(Math.round(v)) : v.toFixed(2));
  }
  function ms(v) {
    if (!isNum(v)) return NONE;
    v = Number(v);
    if (v < 1000) return Math.round(v) + " ms";
    if (v < 60000) return (v / 1000).toFixed(v < 10000 ? 2 : 1) + " s";
    return Math.floor(v / 60000) + " 分 " + Math.round((v % 60000) / 1000) + " 秒";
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
  return {NONE, isNum, exact, n, pct, pts, usd, ms, dur, bytes, day, hm, time, full, rel};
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
const Api = (() => {
  const KEY = "ciallopa_key";
  const auth = observable(Store.get(KEY, "session") || "");
  const notice = observable("");

  function setKey(k) {
    Store.set(KEY, k || null, "session");
    auth.set(k || "");
  }

  function failure(message, props) {
    return Object.assign(new Error(message), props || {});
  }

  // req(method, path, body?, {signal, ifMatch, key}) → parsed JSON. Errors carry .status / .body;
  // aborted calls reject with .aborted. A 401 for the current key logs out.
  async function req(method, path, body, opts) {
    opts = opts || {};
    const key = opts.key !== undefined ? opts.key : auth.get();
    const headers = {Authorization: "Bearer " + key};
    if (method !== "GET") headers["Content-Type"] = "application/json";
    if (opts.ifMatch) headers["If-Match"] = '"' + opts.ifMatch + '"';
    let r;
    try {
      r = await fetch(path, {method, headers, cache: "no-store", credentials: "same-origin", redirect: "manual",
        referrerPolicy: "no-referrer", signal: opts.signal,
        body: method === "GET" ? undefined : JSON.stringify(body === undefined ? {} : body)});
    } catch (e) {
      if (e && e.name === "AbortError") throw failure("aborted", {aborted: true});
      throw failure("网络错误：" + e.message, {network: true});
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
    if (r.status === 401 && opts.key === undefined && key === auth.get()) {
      setKey("");
      notice.set("API Key 已失效，请重新登录");
    }
    if (!r.ok) {
      const admin = j && j.error && j.error.type === "admin_required";
      const msg = admin ? "需要管理员 API Key" : (j && j.error && j.error.message) || path.split("?")[0] + " → HTTP " + r.status;
      throw failure(msg, {status: r.status, body: j});
    }
    return j;
  }

  const get = (path, opts) => req("GET", path, undefined, opts);
  const send = (method, path, body, opts) => req(method, path, body, opts);
  function qs(o) {
    const u = new URLSearchParams();
    for (const k in o) if (o[k] !== "" && o[k] !== null && o[k] !== undefined && o[k] !== false) u.set(k, o[k] === true ? "1" : o[k]);
    const s = u.toString();
    return s ? "?" + s : "";
  }
  return {auth, notice, setKey, req, get, send, qs};
})();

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
    return s.slice(0, i) + (body.error?.message || body.message || "服务返回异常，请稍后再试");
  } catch {
    return s;
  }
}

function toast(text, kind) {
  if (kind === "err") text = readableError(text);
  const id = ++toastSeq;
  Toasts.set(list => list.concat({id, text, kind: kind || "ok"}).slice(-4));
  setTimeout(() => Toasts.set(list => list.filter(t => t.id !== id)), kind === "err" ? 7000 : 3500);
}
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
  let fix = () => {}; // URL fixups (replaceState) before views see a new location
  const cur = () => ({path: location.pathname.replace(/\/+$/, "") || "/ui", query: new URLSearchParams(location.search),
    hash: decodeURIComponent(location.hash.slice(1))});
  // The location on screen: Back / Forward to another page asks the guard first and, when it says
  // stay, puts that location back.
  const leaves = (a, b) => a.pathname !== b.pathname ||
    (a.pathname === "/ui/settings" && (a.hash === "#runtime") !== (b.hash === "#runtime")) ||
    (a.pathname === "/ui/accounts" && a.searchParams.get("tab") !== b.searchParams.get("tab")) ||
    (a.pathname === "/ui" && a.hash !== b.hash);
  let shown = location.href;
  addEventListener("popstate", async () => {
    if (guard && leaves(new URL(shown), new URL(location.href))) {
      const back = shown;
      if (!(await guard())) return history.pushState(null, "", back);
    }
    fix();
    shown = location.href;
    loc.set(x => x + 1);
  });
  // Old paths keep working: they are rewritten before the first render.
  function normalize() {
    const p = cur().path;
    if (p === "/ui/keys") history.replaceState(null, "", "/ui/accounts?tab=keys");
    else if (p === "/ui/system") history.replaceState(null, "", "/ui/settings#runtime");
    shown = location.href;
  }
  async function go(url, opts) {
    opts = opts || {};
    const target = new URL(url, location.href);
    const moved = leaves(target, new URL(location.href));
    if (!opts.force && guard && moved && !(await guard())) return false;
    history[opts.replace ? "replaceState" : "pushState"](null, "", target.pathname + target.search + target.hash);
    fix();
    shown = location.href;
    loc.set(x => x + 1);
    if (moved) scrollTo(0, 0);
    return true;
  }
  // setQuery({k: v}) — "" / null / false removes; keeps the path and hash.
  function setQuery(patch, opts) {
    const c = cur();
    const q = new URLSearchParams(c.query);
    for (const k in patch) {
      const v = patch[k];
      if (v === null || v === undefined || v === "" || v === false) q.delete(k);
      else q.set(k, v === true ? "1" : String(v));
    }
    const s = q.toString();
    return go(c.path + (s ? "?" + s : "") + (c.hash ? "#" + c.hash : ""), Object.assign({force: true}, opts));
  }
  function useRoute() {
    useObservable(loc);
    return cur();
  }
  return {guard: () => guard, cur, normalize, go, setQuery, useRoute, setGuard: g => (guard = g), onChange: f => (fix = f)};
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
  const RANGE_LABEL = {"24h": "24 小时", "7d": "7 天", "30d": "30 天"};
  const ENTITY = ["account", "model", "key", "instance"];
  const ENTITY_LABEL = {account: "订阅", model: "模型", key: "用户", instance: "实例"};
  const STORE = "ciallopa_range";
  const int = v => (v && /^\d+$/.test(v) ? Number(v) : null);

  function read(q) {
    const from = int(q.get("from")), to = int(q.get("to"));
    const fixed = from !== null && to !== null && from <= to;
    const s = {range: RANGES[q.get("range")] ? q.get("range") : "24h", from: fixed ? from : null, to: fixed ? to : null};
    for (const k of ENTITY) s[k] = q.get(k) || "";
    for (const k of ["model", "key", "instance"]) s["exact_" + k] = q.get("exact_" + k) === "1";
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
  // API filter params of the entity fields.
  function filters(s) {
    const o = {};
    for (const k of ENTITY) if (s[k]) o[k] = s[k];
    for (const k of ["model", "key", "instance"]) if (s[k] && s["exact_" + k]) o["exact_" + k] = 1;
    return o;
  }
  // Selecting an entity: account ids are always exact; the others become exact on request.
  const pick = (field, value) => (field === "account" ? {account: value} : {[field]: value, ["exact_" + field]: value ? 1 : null});
  const clear = field => (field === "account" ? {account: null} : {[field]: null, ["exact_" + field]: null});
  const bucket = w => (w.to - w.from > 8 * 864e5 ? "day" : "hour");
  // Buckets are aligned to the clock and end exclusively. URL bounds are inclusive.
  function bounds(data, first, last = first) {
    const b = data.summary.buckets, w = data.w;
    const end = b[last].end_ms ?? b[last].start_ms + (bucket(w) === "day" ? 864e5 : 36e5);
    return {from: Math.max(w.from, b[first].start_ms), to: Math.min(w.to, end - 1)};
  }
  return {bounds, RANGES, RANGE_LABEL, ENTITY, ENTITY_LABEL, read, setRange, span, filters, pick, clear, bucket};
})();

// ---------- data hooks ----------
// Bumped by the top bar refresh button (manual) and every 30 s by auto refresh.
const Refresh = observable({n: 0, manual: false});
const refreshNow = manual => Refresh.set(r => ({n: r.n + 1, manual}));
const AutoRefresh = observable(Store.get("ciallopa_auto") !== "0");
setInterval(() => {
  if (AutoRefresh.get() && document.visibilityState === "visible" && !Dialogs.get() && !document.body.classList.contains("has-layer")) {
    refreshNow(false);
  }
}, 30000);

// useFetch(loader(signal) → Promise, deps) → {data, error, loading, reload, key}
// Keeps the previous data while a reload runs; a late reply of an older call is dropped. `key`
// names the deps of the data on screen, so a view can tell data of an older query apart.
function useFetch(loader, deps, opts) {
  opts = opts || {};
  const [st, set] = useState({data: null, error: null, loading: true, key: null});
  const seq = useRef(0);
  const refresh = useObservable(Refresh);
  const depKey = JSON.stringify(deps);
  const run = useCallback(quiet => {
    const id = ++seq.current;
    const ac = new AbortController();
    set(s => Object.assign({}, s, {loading: !quiet || s.loading, error: quiet ? s.error : null}));
    loader(ac.signal).then(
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
    const ac = run(true);
    return () => ac.abort();
  }, [refresh]);
  // Installing a write response also supersedes an older in-flight read.
  const replace = data => {
    ++seq.current;
    set({data, error: null, loading: false, key: depKey});
  };
  return Object.assign({}, st, {reload: () => run(true), replace, depKey});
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
