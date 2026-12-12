"use strict";
// KeysModel: the Users view's logic (one user = one configured API Key), no DOM (scripts/keys-check.cjs
// drives it in a vm). Share rule (server: routing cycle_share): only a subscription's long cycle counts
// (window > 1 day, not yet reset). A user with quota_share_percent = s may use s% of what was left when the
// cycle was first seen (distributable = 100 - baseline); it is out on that subscription once its own use
// reaches the budget, or the subscription is used up. No long cycle = no limit there (fail-open).
// Independently, a user with a share never uses a subscription while any of its quota windows (5h
// included) is full (accounts[].quota_full): that would spend purchased credits. Unlimited users still may.
const KeysModel = (() => {
  const isNum = Core.isNum;
  const CAP = "key_account_cap";
  const WRR = "weighted-round-robin";

  // Share input: "" → unlimited (null); otherwise an integer 1..100.
  // → {ok: true, value} | {ok: false, error: "int" | "range"}
  function parseShare(text) {
    const s = String(text === null || text === undefined ? "" : text).trim();
    if (s === "") return {ok: true, value: null};
    if (!/^\d+$/.test(s)) return {ok: false, error: "int"};
    const n = Number(s);
    return n >= 1 && n <= 100 ? {ok: true, value: n} : {ok: false, error: "range"};
  }

  const shareOf = k => (k && isNum(k.quota_share_percent) ? Number(k.quota_share_percent) : null);
  const usable = a => a.status !== "disabled" && a.status !== "token_invalid";
  // Weighted round-robin never routes to an account with weight <= 0 (routing eff_weight).
  const routable = (a, strategy) => usable(a) && !(strategy === WRR && isNum(a.weight) && Number(a.weight) <= 0);

  // The key on one account's current long cycle (cs = the account's cycle_share, or null; quotaFull =
  // the account's quota_full). state: "open" (no live long cycle: not limited) | "unlimited" | "ok" |
  // "out". full: out because a quota window is full (the long one included), not because this key used
  // its share up (used >= budget; a zero budget counts only while no window is full). Percent points of the
  // account's whole quota: used (this key, this cycle), budget, dist (left at baseline).
  function accountShare(cs, label, share, quotaFull) {
    const full = share !== null && quotaFull === true;
    if (!cs) return full ? {state: "out", full, used: null, budget: null} : {state: "open", used: null, budget: null};
    const k = (cs.keys || []).find(x => x.label === label);
    const baseline = Number(cs.baseline_used_pct) || 0, current = Number(cs.current_used_pct) || 0;
    const dist = Math.max(0, isNum(cs.distributable_pct) ? Number(cs.distributable_pct) : 100 - baseline);
    const used = k && isNum(k.used_pct) ? Number(k.used_pct) : 0;
    const o = {used, dist, baseline, current, resetsAt: cs.resets_at_ms, weight: k ? Number(k.weight_share) || 0 : 0,
      credits: k && isNum(k.credits) ? Number(k.credits) : 0};
    if (share === null) return Object.assign(o, {state: "unlimited", budget: null});
    const budget = (dist * share) / 100; // same order as the router: exact at whole percents
    const windowFull = full || current >= 100;
    const spent = used >= budget && (budget > 0 || !windowFull);
    return Object.assign(o, {state: spent || windowFull ? "out" : "ok", full: windowFull && !spent, budget});
  }

  // Accounts the router may pick for this key (strategy = accounts response strategy). Account-wide
  // cooldowns take precedence in the pool. Model-specific ones leave other models available.
  function pool(accounts, label, share, strategy) {
    const now = Date.now();
    const rows = (accounts || []).filter(a => routable(a, strategy)).map(a => ({a,
      s: accountShare(a.cycle_share, label, share, a.quota_full), cooling: a.status === "cooling" || a.cooling_until_ms > now}));
    const cooling = rows.filter(r => r.cooling).length;
    const out = rows.filter(r => !r.cooling && r.s.state === "out").length;
    return {n: rows.length, ok: rows.length - out - cooling, out, cooling, rows};
  }

  // ---------- one bar for the whole pool (M1 + T) ----------
  const EPS = 1e-6;

  // /usage/v1/quota answer → Map(subscription id → its quota snapshot).
  function quotaMap(q) {
    const m = new Map();
    for (const x of (q && q.accounts) || []) if (x && x.account) m.set(x.account, x.quota || null);
    return m;
  }

  // Reset time of a window in ms: quota snapshots give seconds (resets_at), cycle_share gives ms.
  const resetMs = w => (isNum(w.resets_at_ms) ? Number(w.resets_at_ms) : isNum(w.resets_at) ? Number(w.resets_at) * 1000 : null);

  // Only borrow capacity from a live long window matching the router cycle's reset (routing quota.rs).
  // The estimate's status only says whether a token rate is known (usage quota.rs).
  function capacityOf(q, cs, now) {
    if (!q || !cs || !isNum(cs.resets_at_ms) || cs.resets_at_ms <= now) return null;
    const matching = [q.primary, q.secondary].filter(w => {
      if (!(w && Number(w.window_minutes) > 1440)) return false;
      const reset = resetMs(w);
      return reset !== null && reset > now && Math.abs(reset - cs.resets_at_ms) <= 120_000;
    });
    const w = matching.find(w => Number(w.window_minutes) === Number(cs.window_minutes)) || matching[0];
    const c = w && w.estimate && isNum(w.estimate.capacity_credits) ? Number(w.estimate.capacity_credits) : 0;
    return c > 0 ? c : null;
  }

  // The user's share of the pool on one bar. Per routable subscription i with a live long cycle (fractions
  // of its quota): B = budget, U = own use, p = whole use; own = min(U, B) and reachable rest
  // R = min(B - U, 1 - p) (≥ 0). With capacity C (credits): D = Σ C·B, A = Σ C·own, H = Σ C·R,
  // ratio = A / D, reachable = (A + H) / D (the tick T). Cooldowns and a full short window only (5h) are
  // temporary and never move T; they show as the clock icon. Honest fallbacks:
  //   unlimited (no share) · none (no routable subscription) · open (one has no live long cycle: no complete
  //   pool) · zero_budget (no budget anywhere) · ok, exact when every subscription has the same own and
  //   reachable ratios (capacity cancels out) · ok ≈ capacity-weighted · unknown (capacity missing and the
  //   ratios differ: only [min, max] is certain, never an unweighted mean).
  // icon (one slot): lock = every subscription out (own share spent or long cycle full) or zero budget;
  // alert = some out or T < 1; clock = cooling or short window full.
  function aggregateShare(p, quota, share, now) {
    now = now === undefined ? Date.now() : now;
    const rows = (p && p.rows) || [];
    const o = {kind: null, n: rows.length, ratio: null, reachable: null, exact: false, range: null, reach: null, weighted: false,
      credits: null, selfExhausted: false, out: 0, temp: 0, open: 0, icon: null};
    if (share === null) return Object.assign(o, {kind: "unlimited"});
    if (!rows.length) return Object.assign(o, {kind: "none"});
    const subs = rows.map(x => {
      const s = x.s, cs = x.a.cycle_share;
      const longFull = !!cs && s.current >= 100;
      return {s, cs, longFull, spent: !!cs && s.state === "out" && !s.full, open: !cs,
        temp: x.cooling || (x.a.quota_full === true && !longFull), C: capacityOf(quota?.get(x.a.id), cs, now)};
    });
    o.out = subs.filter(u => u.spent || u.longFull).length;
    o.temp = subs.filter(u => u.temp).length;
    o.open = subs.filter(u => u.open).length;
    const b = subs.filter(u => u.cs && u.s.budget > 0).map(u => {
      const B = u.s.budget / 100, U = u.s.used / 100, cur = u.longFull ? 1 : u.s.current / 100;
      const own = Math.min(U, B), R = Math.min(Math.max(0, B - U), Math.max(0, 1 - cur));
      return {C: u.C, B, own, R, r: own / B, t: (own + R) / B, spent: u.spent};
    });
    o.selfExhausted = b.length > 0 && b.every(x => x.spent);
    const span = k => [Math.min(...b.map(x => x[k])), Math.max(...b.map(x => x[k]))];
    const same = k => {
      const [lo, hi] = span(k);
      return hi - lo <= EPS;
    };
    if (o.open) o.kind = "open";
    else if (!b.length) o.kind = "zero_budget";
    else if (same("r") && same("t")) Object.assign(o, {kind: "ok", ratio: b[0].r, reachable: b[0].t, exact: true});
    else if (b.every(x => x.C !== null)) {
      const sum = f => b.reduce((n, x) => n + f(x), 0);
      const D = sum(x => x.C * x.B), A = sum(x => x.C * x.own), H = sum(x => x.C * x.R);
      Object.assign(o, {kind: "ok", ratio: A / D, reachable: (A + H) / D, exact: same("r"), weighted: true, credits: {used: A, budget: D}});
    } else if (same("r")) Object.assign(o, {kind: "ok", ratio: b[0].r, exact: true, reach: span("t")});
    else Object.assign(o, {kind: "unknown", range: span("r"), reach: span("t")});
    // The tolerance for equal ratios can collapse a nearly spent subscription into a spent one.
    if (o.ratio !== null) o.ratio = o.selfExhausted ? 1 : Core.clamp(o.ratio, 0, 1 - Number.EPSILON);
    if (o.reachable !== null) o.reachable = Core.clamp(o.reachable, o.ratio, 1);
    const low = o.reachable !== null ? o.reachable : o.reach ? o.reach[0] : 1;
    o.icon = o.out === subs.length || o.kind === "zero_budget" ? "lock" : o.out || low < 1 - EPS ? "alert" : o.temp ? "clock" : null;
    return o;
  }

  // Compact percent of a ratio for the bar: exact 0 / 100 at the edges, never rounded onto them.
  const sharePct = r => (!isNum(r) ? Core.fmt.NONE : r <= EPS ? "0%" : r >= 1 ? "100%" : r < 0.01 ? "<1%" :
    Math.min(99, Math.max(1, Math.round(r * 100))) + "%");

  // Masked form of a key, as the server shows it (first 3 + "…" + last 4 characters).
  function hintOf(key) {
    const c = Array.from(String(key || ""));
    return c.length ? c.slice(0, 3).join("") + "…" + c.slice(-4).join("") : "";
  }
  // The key this page is signed in with (the server refuses to delete it).
  const isCurrent = (k, myKey, label) => !!k && (label != null ? k.label === label : !!myKey && k.hint === hintOf(myKey));
  // Why a key cannot be deleted here, or null: "ro" (config read-only) | "current" (this session's key).
  const deleteBlock = (current, writable) => (!writable ? "ro" : current ? "current" : null);

  const groupsByKey = s => {
    const m = new Map();
    for (const g of (s && s.groups) || []) m.set(g.group && g.group.key, g);
    return m;
  };

  // One row per configured key (config order). usage / blocked: the window's summaries grouped by key
  // (blocked = key_account_cap rows only, WS prewarm included), or null when the usage log is off.
  // agg: aggregateShare over the pool, with capacities from st.quota (/usage/v1/quota; null = not read).
  function rows(st, myKey) {
    const keys = (st.cfg && st.cfg.running && st.cfg.running.api_keys) || [];
    const u = groupsByKey(st.usage), b = groupsByKey(st.blocked), q = quotaMap(st.quota);
    const total = st.usage && st.usage.total ? Number(st.usage.total.count) || 0 : 0;
    return keys.map(k => {
      const share = shareOf(k), g = u.get(k.label), bg = b.get(k.label), p = pool(st.accounts, k.label, share, st.strategy);
      return {key: k, label: k.label, share, current: isCurrent(k, myKey, st.cfg.current_key_label), pool: p,
        agg: aggregateShare(p, q, share), usage: st.usage ? usageOf(g, total) : null,
        blocked: st.blocked ? (bg ? Number(bg.count) || 0 : 0) : null};
    });
  }

  // credits: null when the server does not report them; unknownCredits / unknownPrice: requests whose
  // credits / price are not known (the figures cover the rest only).
  function usageOf(g, total) {
    if (!g) return {count: 0, siteShare: total ? 0 : null, input: 0, output: 0, cached: 0, cost: 0, credits: 0, unknownCredits: 0,
      unknownPrice: 0, failRate: null, failures: 0};
    const count = Number(g.count) || 0;
    return {count, siteShare: total ? count / total : null, input: g.input_tokens, output: g.output_tokens,
      cached: g.cached_tokens, cost: g.cost_usd, credits: isNum(g.credits) ? Number(g.credits) : null,
      unknownCredits: Number(g.unknown_credits) || 0, unknownPrice: Number(g.unknown_price) || 0,
      failRate: g.failure_rate, failures: g.failures || 0};
  }

  // Request-list filter for a key ("" = all keys; optionally one stored error code): params of
  // Shell.href("requests", …). Blocked counts include WS prewarm, so their list does too (fprewarm, request-local).
  const drill = (label, code) => ({fkey: label || "", fcode: code || "", fprewarm: code === CAP ? "1" : ""});

  // createStore({req(method, path, body?, headers?) → {j, r}, onChange()}) — config (+ ETag), subscriptions,
  // their quota snapshots (capacities) and the usage of the scope range. A failed part keeps its last
  // answer; a usage 404 means the usage log is off (usage columns hide, cycle shares still work); the quota
  // read fails alone (no capacity: the bar falls back, no error); admin_required ends in needAdmin.
  function createStore(deps) {
    const state = {cfg: null, etag: "", accounts: null, strategy: null, usage: null, blocked: null, quota: null, usageOff: false,
      needAdmin: false, error: null, readAt: 0};
    let seq = 0;
    const takeEtag = r => {
      const v = r && r.headers && r.headers.get ? r.headers.get("etag") : null;
      if (v) state.etag = v;
      return v;
    };
    const get = p => deps.req("GET", p);

    async function loadConfig() {
      const res = await get("/admin/v1/config");
      state.cfg = res.j;
      takeEtag(res.r);
    }

    // load(params) — params: the window ({from, to, exclude_prewarm}). → false when superseded.
    // Blocked counts always include WS prewarm: a prewarm refused by the share is a real block.
    async function load(params) {
      const my = ++seq;
      const q = Api.qs(Object.assign({}, params, {group: "key"}));
      const qb = Api.qs(Object.assign({}, params, {group: "key", error: CAP, exclude_prewarm: "false"}));
      const [c, a, u, b, qt] = await Promise.allSettled([get("/admin/v1/config"), get("/admin/v1/accounts"),
        get("/usage/v1/summary?" + q), get("/usage/v1/summary?" + qb), get("/usage/v1/quota")]);
      if (my !== seq) return false;
      const quiet = [c, a, u, b, qt].find(x => x.status === "rejected" && Api.isQuiet(x.reason));
      if (quiet) return false;
      if ([c, a].some(x => x.status === "rejected" && Api.isAdminError(x.reason))) {
        state.needAdmin = true;
        deps.onChange();
        return true;
      }
      state.needAdmin = false;
      state.error = c.status === "rejected" ? c.reason : a.status === "rejected" ? a.reason : null;
      if (c.status === "fulfilled") {
        state.cfg = c.value.j;
        takeEtag(c.value.r);
      }
      if (a.status === "fulfilled") {
        state.accounts = a.value.j.accounts || [];
        state.strategy = a.value.j.strategy || null;
      }
      if (qt.status === "fulfilled") state.quota = qt.value.j || null;
      else if (qt.reason && qt.reason.status === 404) state.quota = null;
      const off = [u, b].some(x => x.status === "rejected" && x.reason && x.reason.status === 404);
      state.usageOff = off;
      if (off) state.usage = state.blocked = null;
      else {
        if (u.status === "fulfilled") state.usage = u.value.j.summary || null;
        if (b.status === "fulfilled") state.blocked = b.value.j.summary || null;
        if (!state.error) state.error = [u, b].map(x => (x.status === "rejected" ? x.reason : null)).find(Boolean) || null;
      }
      if (state.cfg) state.readAt = Date.now();
      deps.onChange();
      return true;
    }

    // A config write against the version this page read. 412 (the file changed since): the config is
    // read again and the answer is {conflict: true}; other failures throw. Success includes the ETag of this write for Undo.
    async function write(method, path, body, expectedVersion = state.etag) {
      try {
        const res = await deps.req(method, path, body, {"If-Match": expectedVersion});
        return {ok: true, j: res.j, etag: takeEtag(res.r)};
      } catch (e) {
        if (!e || e.status !== 412) throw e;
        try {
          await loadConfig();
        } catch (error) {
          if (Api.isQuiet(error)) throw error;
          throw new Error(I18n.t("apikeys.reloadFailed"));
        }
        deps.onChange();
        return {conflict: true};
      }
    }

    const keyPath = label => "/admin/v1/config/keys/" + encodeURIComponent(label);
    // Share (null = unlimited). Update the row after the config write succeeds.
    async function setShare(label, value, expectedVersion) {
      const k = ((state.cfg && state.cfg.running && state.cfg.running.api_keys) || []).find(x => x.label === label);
      const r = await write("PUT", keyPath(label), {quota_share_percent: value}, expectedVersion);
      if (r.ok && k) k.quota_share_percent = value;
      return r;
    }
    const create = (label, share) => write("POST", "/admin/v1/config/keys", share === null ? {label} : {label, quota_share_percent: share});
    const remove = label => write("DELETE", keyPath(label), {});

    return {state, load, loadConfig, write, setShare, create, remove};
  }

  return {CAP, WRR, EPS, parseShare, shareOf, usable, routable, accountShare, pool, quotaMap, capacityOf, aggregateShare,
    sharePct, hintOf, isCurrent, deleteBlock, rows, usageOf, drill, createStore};
})();
