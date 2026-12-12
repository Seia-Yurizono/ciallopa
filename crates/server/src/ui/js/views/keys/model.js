"use strict";
// KeysModel: the API Keys view's logic, no DOM (scripts/keys-check.cjs drives it in a vm).
// Share rule (server: routing cycle_share): only an account's long cycle counts (window > 1 day, not
// yet reset). A key with quota_share_percent = s may use s% of what was left when the cycle was first
// seen (distributable = 100 - baseline); it is out on that account once its own use reaches the
// budget, or the account is used up. No long cycle on an account = no limit there (fail-open).
// Independently, a key with a share never uses an account while any of its quota windows (5h included)
// is full (accounts[].quota_full): that would spend purchased credits. Unlimited keys still may.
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
    const o = {used, dist, baseline, current, resetsAt: cs.resets_at_ms, weight: k ? Number(k.weight_share) || 0 : 0};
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
  function rows(st, myKey) {
    const keys = (st.cfg && st.cfg.running && st.cfg.running.api_keys) || [];
    const u = groupsByKey(st.usage), b = groupsByKey(st.blocked);
    const total = st.usage && st.usage.total ? Number(st.usage.total.count) || 0 : 0;
    return keys.map(k => {
      const share = shareOf(k), g = u.get(k.label), bg = b.get(k.label);
      return {key: k, label: k.label, share, current: isCurrent(k, myKey, st.cfg.current_key_label),
        pool: pool(st.accounts, k.label, share, st.strategy),
        usage: st.usage ? usageOf(g, total) : null, blocked: st.blocked ? (bg ? Number(bg.count) || 0 : 0) : null};
    });
  }

  function usageOf(g, total) {
    if (!g) return {count: 0, siteShare: total ? 0 : null, input: 0, output: 0, cached: 0, cost: 0, failRate: null, failures: 0};
    const count = Number(g.count) || 0;
    return {count, siteShare: total ? count / total : null, input: g.input_tokens, output: g.output_tokens,
      cached: g.cached_tokens, cost: g.cost_usd, failRate: g.failure_rate, failures: g.failures || 0};
  }

  // Request-list filter for a key ("" = all keys; optionally one stored error code): params of
  // Shell.href("requests", …). Blocked counts include WS prewarm, so their list does too (fprewarm, request-local).
  const drill = (label, code) => ({fkey: label || "", fcode: code || "", fprewarm: code === CAP ? "1" : ""});

  // createStore({req(method, path, body?, headers?) → {j, r}, onChange()}) — config (+ ETag), accounts
  // and the usage of the scope window. A failed part keeps its last answer; a usage 404 means the
  // usage log is off (usage columns hide, cycle shares still work); admin_required ends in needAdmin.
  function createStore(deps) {
    const state = {cfg: null, etag: "", accounts: null, strategy: null, usage: null, blocked: null, usageOff: false, needAdmin: false,
      error: null, readAt: 0};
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
      const [c, a, u, b] = await Promise.allSettled([get("/admin/v1/config"), get("/admin/v1/accounts"),
        get("/usage/v1/summary?" + q), get("/usage/v1/summary?" + qb)]);
      if (my !== seq) return false;
      const quiet = [c, a, u, b].find(x => x.status === "rejected" && Api.isQuiet(x.reason));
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

  return {CAP, WRR, parseShare, shareOf, usable, accountShare, pool, hintOf, isCurrent, deleteBlock, rows, usageOf, drill, createStore};
})();
