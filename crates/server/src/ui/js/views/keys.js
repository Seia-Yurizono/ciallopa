"use strict";
// Users (/ui/keys; one user = one configured API Key): one compact row per user — share, the share used on
// one bar over every subscription's long reset cycle (KeysModel.aggregateShare: own use, reachable tick,
// hatched rest, one status icon), spend (Credits ⇄ est. cost), requests, failures and capped requests in
// the scope range; details in a right drawer (phone: full-screen page), share edit popover previewing the
// same bar, create (API Key shown once) and delete. Logic: keys/model.js; text: keys/text.js.
// Deep link: /ui/keys#key=<label>. Spend unit: localStorage ciallopa_key_spend.
Views.keys = (() => {
  const {h} = Core;
  const t = (k, v) => I18n.t(k, v);
  const fmt = Core.fmt;
  const M = KeysModel;
  const SPEND = "ciallopa_key_spend";

  let env = null; // per mount: {ctx, root, store, els, drawer, cur, query}

  function parseHash(hash) {
    const m = /^#?key=(.+)$/.exec(hash || "");
    if (!m) return null;
    try {
      return decodeURIComponent(m[1]);
    } catch (_) {
      return null;
    }
  }

  const W = () => !!(env && env.store.state.cfg && env.store.state.cfg.write_enabled);
  const shareText = v => (v === null || v === undefined ? t("apikeys.unlimited") : v + "%");
  const rowsNow = () => M.rows(env.store.state, Api.key());
  const rowOf = label => rowsNow().find(r => r.label === label) || null;
  const nameOf = a => a.email || a.id;
  const accHref = a => "/ui/accounts#acc=" + encodeURIComponent(a.id);
  const pctCss = r => (Core.clamp(Number(r) || 0, 0, 1) * 100).toFixed(2).replace(/\.?0+$/, "") + "%";
  const listOf = names => names.slice(0, 3).join(t("apikeys.listSep")) + (names.length > 3 ? "…" : "");
  // Credits: 1.25 · 12.5 · 950 · 1.2k (— when not reported).
  const cr = v => (!Core.isNum(v) ? fmt.NONE : Number(v) >= 1000 ? fmt.n(v) : String(+Number(v).toFixed(Number(v) < 10 ? 2 : 1)));
  const spendUnit = () => (Core.local.get(SPEND) === "cost" ? "cost" : "credits");
  const unitName = u => t(u === "cost" ? "apikeys.col.cost" : "apikeys.col.credits");

  // ---------- layout ----------
  function build(root) {
    const els = {
      banners: h("div", "ky-banners"),
      summary: h("div", "ky-sum-main"),
      toolbar: h("div", "ky-toolbar"),
      note: h("div", "ky-note-bar small muted"),
      head: h("div", "ky-row ky-head"),
      list: h("div", {class: "ky-list", role: "list", "aria-label": t("nav.keys")}),
      body: h("div", "ky-body"),
    };
    const sf = UI.searchField({
      inputClass: "ky-search-input",
      value: env.query,
      ariaLabel: t("apikeys.find.label"),
      placeholder: t("apikeys.find.ph"),
      onInput: v => {
        env.query = v.trim();
        renderList(rowsNow());
      },
      onKeyDown: e => {
        if (e.key === "ArrowDown" || e.key === "Enter") {
          const row = els.list.querySelector('[tabindex="0"]') || els.list.firstElementChild;
          if (row) {
            e.preventDefault();
            env.cur = row.dataset.key;
            for (const r of els.list.children) markCurrent(r, r === row);
            row.focus({preventScroll: true});
            row.scrollIntoView({block: "nearest"});
          }
        }
      },
    });
    els.searchField = sf;
    els.findCount = h("span", "ky-find-count small muted num hide");
    els.none = h("div", "ky-find-none muted hide", t("apikeys.find.none"));
    els.find = h("div", "ky-find", sf.el, els.findCount);
    els.card = h("div", "card card-flush ky-card", els.find, els.note, els.head, els.list, els.none);
    els.list.addEventListener("keydown", onListKey);
    Core.fill(root, h("div", "ky-page", els.banners, h("div", "card ky-summary", els.summary, els.toolbar), els.body));
    return els;
  }

  function banners() {
    const s = env.store.state, out = [];
    if (s.error && s.cfg) {
      out.push(UI.banner({kind: "err", title: t("apikeys.err.read"), body: Api.why(s.error) + " · " + t("apikeys.err.kept",
        {time: fmt.hms(s.readAt)}), actions: [UI.button(t("ui.retry"), {size: "sm", onClick: () => reload().catch(() => {})})]}));
    }
    if (s.cfg && !s.cfg.write_enabled) {
      out.push(UI.banner({kind: "info", title: t("apikeys.ro.title"), body: [t("apikeys.ro.body"), " ", UI.info(t("apikeys.ro.how"))]}));
    }
    Core.fill(env.els.banners, out);
  }

  function summary(rows) {
    const s = env.store.state, limited = rows.filter(r => r.share !== null).length;
    const blocked = s.blocked?.total?.count ?? rows.reduce((n, r) => n + (r.blocked || 0), 0);
    const meta = [t("apikeys.sum.limited", {n: limited}), t("apikeys.sum.open", {n: rows.length - limited})];
    const blk = s.usageOff ? null : blocked ? h("a", {class: "c-warn", href: Shell.href("requests", M.drill("", M.CAP))},
      t("apikeys.sum.blocked", {n: fmt.exact(blocked)})) : h("span", null, t("apikeys.sum.blocked", {n: 0}));
    Core.fill(env.els.summary,
      h("div", "ky-sum-num", h("span", "ky-sum-big num", String(rows.length)),
        h("span", "ky-sum-label", t("apikeys.sum.keys", {n: rows.length}), UI.info(t("apikeys.sum.info")))),
      h("div", "ky-sum-meta small muted", meta.join(" · "), blk ? [" · ", blk] : null,
        s.usageOff ? " · " + t("apikeys.usageOff.short") : "",
        s.readAt ? " · " + t("apikeys.sum.updated", {time: fmt.hms(s.readAt)}) : ""));
    const kids = [];
    if (W()) {
      const add = UI.button(t("apikeys.new"), {kind: "primary", size: "sm", icon: "plus", attrs: {"aria-haspopup": "dialog",
        "data-fk": "ky|new"}});
      add.addEventListener("click", openCreate);
      kids.push(add);
    }
    Core.fill(env.els.toolbar, kids);
  }

  // ---------- the share bar ----------
  const ICON_TEXT = {lock: "apikeys.bar.lock", alert: "apikeys.bar.alert", clock: "apikeys.bar.clock"};
  // Explanation lines of a bar (tooltip, drawer): what the value, the tick and the icon mean.
  function barLines(a, p) {
    const out = [];
    if (a.kind === "unlimited") {
      out.push(t("apikeys.bar.unlimited"));
      const used = (p.rows || []).filter(x => x.s.used !== null && x.s.used !== undefined && x.a.cycle_share)
        .map(x => nameOf(x.a) + " " + fmt.pct100(x.s.used));
      if (used.length) out.push(t("apikeys.bar.attr", {list: listOf(used)}));
      return out;
    }
    if (a.kind === "none") return [t("apikeys.bar.none")];
    if (a.kind === "open") out.push(t("apikeys.bar.open", {n: a.open}));
    else if (a.kind === "zero_budget") out.push(t("apikeys.bar.zero"));
    else if (a.kind === "unknown") {
      out.push(t("apikeys.bar.ownRange", {lo: M.sharePct(a.range[0]), hi: M.sharePct(a.range[1])}));
    } else {
      out.push(t("apikeys.bar.own", {v: (a.exact ? "" : "≈") + M.sharePct(a.ratio)}));
      if (a.credits) out.push(t("apikeys.bar.weighted", {a: cr(a.credits.used), d: cr(a.credits.budget)}));
      if (a.selfExhausted) out.push(t("apikeys.bar.spent"));
      else if (a.reachable !== null && a.reachable < 1 - M.EPS) out.push(t("apikeys.bar.reach", {v: M.sharePct(a.reachable)}));
    }
    if (a.reach && a.reach[0] < 1 - M.EPS) out.push(t("apikeys.bar.reachRange", {lo: M.sharePct(a.reach[0]), hi: M.sharePct(a.reach[1])}));
    if (a.icon) out.push(t(ICON_TEXT[a.icon]));
    return out;
  }

  // One bar: 6px track, blue own fill (A / D), tick at the reachable limit T (outside the clipped track),
  // faint hatch right of T, red end cap when the own share is used up; value; 16px icon slot.
  // Dashed empty track + — when no whole-pool figure exists; unlimited / none: — only.
  function shareBar(a, p, big) {
    const val = h("span", "ky-bar-v num");
    const ico = h("span", "ky-ico" + (a.icon ? " is-" + a.icon : ""), a.icon ? UI.icon(a.icon) : null);
    let meter;
    if (a.kind === "ok") {
      const fill = h("span", "ky-fill");
      fill.style.setProperty("width", pctCss(a.selfExhausted ? 1 : Math.min(a.ratio, 0.9999)));
      const track = h("span", "ky-track" + (a.selfExhausted ? " is-spent" : ""), fill);
      meter = h("span", "ky-meter", track);
      if (a.reachable !== null && a.reachable < 1 - M.EPS) {
        const hatch = h("span", "ky-hatch"), tick = h("span", "ky-tick" + (a.icon === "lock" ? " is-err" : ""));
        hatch.style.setProperty("left", pctCss(a.reachable));
        tick.style.setProperty("left", pctCss(a.reachable));
        track.appendChild(hatch);
        meter.appendChild(tick);
      }
      val.textContent = (a.exact ? "" : "≈") + M.sharePct(a.ratio);
    } else {
      meter = h("span", "ky-meter" + (a.kind === "unlimited" || a.kind === "none" ? " is-none" : ""),
        a.kind === "unlimited" || a.kind === "none" ? null : h("span", "ky-track is-empty"));
      val.textContent = fmt.NONE;
    }
    const lines = barLines(a, p);
    return h("div", {class: "ky-bar" + (big ? " big" : ""), "data-kind": a.kind, role: "img",
      "aria-label": t("apikeys.bar.aria", {v: val.textContent}) + " · " + lines.join(" · "), "data-tip": lines.join("\n")},
    meter, val, ico);
  }

  // ---------- rows ----------
  function headRow() {
    const unit = spendUnit(), other = unit === "cost" ? "credits" : "cost";
    const tip = t("apikeys.col.spendTip", {now: unitName(unit), next: unitName(other)});
    const tog = h("button", {type: "button", class: "ky-unit", "data-fk": "ky|unit", "aria-label": tip, title: tip},
      h("span", null, unitName(unit)), h("span", {class: "ky-unit-swap", "aria-hidden": "true"}, "⇄"));
    tog.addEventListener("click", () => {
      Core.local.set(SPEND, other);
      render();
    });
    Core.fill(env.els.head,
      h("div", "c-who", t("apikeys.col.user")), h("div", "c-share", t("apikeys.col.share")),
      h("div", "c-used", t("apikeys.col.use"), UI.info(t("apikeys.col.useInfo"))),
      h("div", "c-spend", tog), h("div", "c-req", t("term.requests")),
      h("div", {class: "c-fail", title: t("apikeys.col.failTip")}, t("apikeys.col.fail")),
      h("div", {class: "c-blk", title: t("apikeys.blockedTip")}, t("apikeys.col.blocked")));
    Core.fill(env.els.note, h("span", "ky-note-text", t("apikeys.note")), h("span", {class: "ky-legend", "aria-hidden": "true"},
      h("span", "ky-lg", h("i", "ky-sw-own"), t("apikeys.lg.own")), h("span", "ky-lg", h("i", "ky-sw-tick"), t("apikeys.lg.tick")),
      h("span", "ky-lg", h("i", "ky-sw-hatch"), t("apikeys.lg.hatch"))));
  }

  // Full tags (drawer) and compact marks (row: a dot each, text for screen readers and the tooltip).
  function tags(r) {
    return [r.key.admin ? h("span", {class: "tag accent", title: t("apikeys.adminTip")}, t("apikeys.admin")) : null,
      r.current ? h("span", {class: "tag ok", title: t("apikeys.currentTip")}, t("apikeys.current")) : null];
  }
  function marks(r) {
    const m = (kind, label, tip) => h("span", {class: "ky-mark is-" + kind, "data-mark": kind, "data-tip": tip}, h("span", "vh", label));
    return [r.key.admin ? m("admin", t("apikeys.admin"), t("apikeys.adminTip")) : null,
      r.current ? m("current", t("apikeys.current"), t("apikeys.currentTip")) : null];
  }

  function shareValue(v) {
    return v === null ? [h("span", {class: "ky-inf", "aria-hidden": "true"}, "∞"), h("span", "vh", t("apikeys.unlimited"))] :
      h("span", "num", v + "%");
  }

  function shareControl(r, cls) {
    if (!W()) return h("span", "ky-share-v" + (r.share === null ? " muted" : ""), shareValue(r.share));
    const b = h("button", {type: "button", class: "ky-share" + (cls ? " " + cls : ""), "aria-haspopup": "dialog", "aria-expanded": "false",
      "data-fk": r.label + "|share", title: t("apikeys.edit.tip", {l: r.label})},
    shareValue(r.share), h("span", {class: "ky-pen", "aria-hidden": "true"}, "✎"));
    b.addEventListener("click", e => {
      e.stopPropagation();
      openEdit(r.label, b);
    });
    return b;
  }

  function spendTip(u, unit) {
    const lines = [unit === "cost" ? unitName("credits") + " " + cr(u.credits) :
      unitName("cost") + " " + fmt.usd(u.cost)];
    if (u.unknownCredits) lines.push(t("apikeys.sp.unknownCredits", {n: fmt.exact(u.unknownCredits)}));
    if (u.unknownPrice) lines.push(t("apikeys.sp.unknownPrice", {n: fmt.exact(u.unknownPrice)}));
    lines.push(t("apikeys.sp.tokens", {t: fmt.n((Number(u.input) || 0) + (Number(u.output) || 0)), i: fmt.n(u.input), c: fmt.n(u.cached),
      o: fmt.n(u.output)}));
    return lines.join("\n");
  }

  function fillRow(row, r, hl) {
    const u = r.usage, unit = spendUnit();
    const name = h("button", {type: "button", class: "ky-name trunc", "data-fk": r.label + "|open", "aria-haspopup": "dialog",
      "data-tip": r.key.hint || null}, Core.highlight(r.label, hl && hl[0]));
    name.addEventListener("click", () => openDetail(r.label, name));
    const blk = r.blocked ? h("a", {class: "num c-warn", href: Shell.href("requests", M.drill(r.label, M.CAP)),
      title: t("apikeys.blockedTip")}, fmt.exact(r.blocked)) : null;
    const spend = u ? unit === "cost" ? fmt.usd(u.cost) : cr(u.credits) : null;
    Core.fill(row,
      h("div", "c-who", h("div", "ky-who", name, marks(r))),
      h("div", "c-share", shareControl(r)),
      h("div", "c-used", shareBar(r.agg, r.pool)),
      h("div", {class: "c-spend", "data-label": unitName(unit)}, u ? h("span", {class: "num" + (u.count ? "" : " muted"),
        "data-tip": spendTip(u, unit)}, spend) : null),
      h("div", {class: "c-req", "data-label": t("term.requests")}, u ? h("span", {class: "num" + (u.count ? "" : " muted"),
        "data-tip": u.siteShare === null ? null : t("apikeys.siteShare", {p: fmt.pct(u.siteShare)})}, fmt.n(u.count)) : null),
      h("div", "c-fail", u && u.failures ? h("span", {class: "num c-err", "data-tip": t("apikeys.failRate", {p: fmt.pct(u.failRate)})},
        fmt.exact(u.failures)) : null),
      h("div", {class: "c-blk", "data-label": t("apikeys.col.blocked")}, blk));
    row.classList.toggle("is-selected", !!(env.drawer && env.drawer.label === r.label));
    markCurrent(row, env.cur === r.label);
  }

  function createRow() {
    const row = h("div", {class: "ky-row", role: "listitem"});
    row.addEventListener("click", e => {
      if (e.target.closest("button,a,input,label")) return;
      openDetail(row.dataset.key, row.querySelector(".ky-name"));
    });
    return row;
  }

  function markCurrent(row, on) {
    row.setAttribute("tabindex", on ? "0" : "-1");
    if (on) row.setAttribute("aria-current", "true");
    else row.removeAttribute("aria-current");
  }

  function onListKey(e) {
    if (e.ctrlKey || e.metaKey || e.altKey || e.shiftKey) return;
    const row = e.target.closest(".ky-row");
    if (!row) return;
    if (e.key === "j" || e.key === "k") {
      const rows = Array.from(env.els.list.children);
      const next = rows[rows.indexOf(row) + (e.key === "j" ? 1 : -1)];
      e.preventDefault();
      if (!next) return;
      env.cur = next.dataset.key;
      for (const r of rows) markCurrent(r, r === next);
      next.focus({preventScroll: true});
      next.scrollIntoView({block: "nearest"});
    } else if (e.key === "Enter" && e.target === row) {
      e.preventDefault();
      openDetail(row.dataset.key, row.querySelector(".ky-name"));
    }
  }

  function renderList(rows) {
    if (!env || !env.els) return;
    const q = env.query || "";
    const hits = [];
    for (let i = 0; i < rows.length; i++) {
      const r = rows[i];
      if (!q) {
        hits.push({r, hl: null, score: 0, idx: i});
        continue;
      }
      const m = Core.matchTokens(q, [
        {text: r.label, fuzzy: true},
        {text: r.key.admin ? t("apikeys.admin") + " admin" : "", fuzzy: false},
        {text: r.share === null ? t("apikeys.unlimited") + " unlimited" : String(r.share) + "%", fuzzy: false},
      ]);
      if (m) hits.push({r, hl: m.ranges, score: m.score, idx: i});
    }
    if (q) hits.sort((a, b) => a.score - b.score || a.idx - b.idx);
    const shown = hits.map(x => x.r);
    const hlBy = new Map(hits.map(x => [x.r.label, x.hl]));
    env.els.findCount.textContent = q ? t("ui.matchCount", {n: shown.length, total: rows.length}) : "";
    env.els.findCount.classList.toggle("hide", !q);
    env.els.none.classList.toggle("hide", !!shown.length);
    env.els.head.classList.toggle("hide", !shown.length);
    if (!shown.some(r => r.label === env.cur)) env.cur = shown.length ? shown[0].label : null;
    Core.keyed(env.els.list, shown, r => r.label, r => {
      const row = createRow();
      row.dataset.key = r.label;
      fillRow(row, r, hlBy.get(r.label));
      return row;
    }, (row, r) => fillRow(row, r, hlBy.get(r.label)));
  }

  // ---------- render ----------
  function render() {
    if (!env) return;
    const s = env.store.state;
    if (s.needAdmin) {
      Core.fill(env.root, UI.needAdmin());
      env.els = null;
      if (env.drawer) env.drawer.layer.close();
      return;
    }
    if (!s.cfg) {
      if (s.error) Core.fill(env.root, UI.errorState({error: s.error, retry: () => reload().catch(() => {})}));
      return;
    }
    if (!env.els || !env.els.banners.isConnected) env.els = build(env.root);
    const rows = rowsNow();
    Core.steady([env.els.banners, env.els.summary, env.els.head, env.els.list], () => {
      banners();
      summary(rows);
      env.els.searchField.setLabels(t("apikeys.find.ph"), t("apikeys.find.label"));
      env.els.none.textContent = t("apikeys.find.none");
      env.els.card.classList.toggle("no-usage", s.usageOff);
      if (!rows.length) {
        Core.fill(env.els.body, h("div", "card", UI.empty({icon: "users", title: t("apikeys.none"), body: t("apikeys.noneBody")})));
        return;
      }
      if (!env.els.card.isConnected) Core.fill(env.els.body, env.els.card);
      headRow();
      renderList(rows);
    });
    renderDrawer();
  }

  // ---------- drawer ----------
  function openDetail(label, opener) {
    if (!rowOf(label)) return;
    if (env.drawer) {
      env.drawer.label = label;
      renderDrawer();
      env.drawer.layer.body.scrollTop = 0;
    } else {
      const layer = UI.drawer({title: label, body: h("div"), className: "ky-drawer", onClose: () => {
        const was = env && env.drawer;
        if (env) env.drawer = null;
        if (env && env.els) for (const r of env.els.list.children) r.classList.remove("is-selected");
        if (was && parseHash(location.hash)) env.ctx.setHash("");
      }});
      if (opener && !UI.isPhone()) layer.opener = opener;
      env.drawer = {layer, label};
      renderDrawer();
    }
    if (env.els) for (const r of env.els.list.children) r.classList.toggle("is-selected", r.dataset.key === label);
  }

  function renderDrawer() {
    const d = env && env.drawer;
    if (!d) return;
    const r = rowOf(d.label);
    if (!r) {
      d.layer.close();
      return;
    }
    d.layer.setTitle(r.label);
    const body = d.layer.body, y = body.scrollTop;
    Core.steady([body], () => Core.fill(body, h("div", "ky-d-sub", UI.icon("key"), h("span", "mono small", r.key.hint), tags(r)),
      policySection(r), accountsSection(r), usageSection(r), maintSection(r)));
    body.scrollTop = y;
  }

  function sec(title, o, ...kids) {
    return h("section", {class: "ky-sec", "data-sec": o.id},
      h("div", "ky-sec-head", h("h3", "ky-sec-title", title, o.info ? UI.info(o.info) : null), o.tools || null), ...kids);
  }
  const kvRow = (label, ...v) => h("div", "ky-kv-row", h("span", "ky-kv-k", label), h("span", "ky-kv-v", ...v));

  function policySection(r) {
    const notes = [h("p", "small muted", r.share === null ? t("apikeys.pol.unlimited") : t("apikeys.pol.limited", {v: r.share}))];
    if (r.share === 100) notes.push(h("p", "small ky-note", t("apikeys.pol.full")));
    return sec(t("apikeys.pol.title"), {id: "policy", info: t("apikeys.pol.info")},
      h("div", "ky-kv", kvRow(t("apikeys.col.share"), shareControl(r, "big"))), ...notes);
  }

  // A meter of the user's use of one subscription (0..100% of its quota) with its budget marked.
  function useMeter(s) {
    const m = Charts.meter({value: s.used / 100, tone: s.state === "out" ? "warn" : "accent", text: fmt.pct100(s.used),
      ariaLabel: t("apikeys.acc.aria")});
    if (s.budget !== null) {
      const cap = h("span", {class: "meter-cap", title: t("apikeys.acc.cap", {b: fmt.pct100(s.budget)})});
      cap.style.setProperty("left", Core.clamp(s.budget, 0, 100) + "%");
      m.querySelector(".meter-track").appendChild(cap);
    }
    return m;
  }

  function accountLine(r, x) {
    const s = x.s, a = x.a;
    const state = x.cooling ? ["", "apikeys.st.cooling"] : {open: ["", "apikeys.st.open"],
      unlimited: ["ok", "apikeys.st.ok"], ok: ["ok", "apikeys.st.ok"],
      out: ["warn", s.full ? "apikeys.st.full" : "apikeys.st.out"]}[s.state];
    const head = h("div", "ky-acc-head", h("a", {class: "ky-acc-name trunc", href: accHref(a), title: a.id}, nameOf(a)),
      UI.tag(t(state[1]), state[0], {dot: true}));
    const full = s.full && !x.cooling ? h("p", "small muted", t("apikeys.acc.full")) : null;
    if (s.state === "open") return h("div", "ky-acc", head, h("span", "small muted", t("apikeys.acc.open")));
    if (s.used === null) return h("div", "ky-acc is-out", head, full);
    const u = fmt.pct100(s.used), b = s.budget === null ? null : fmt.pct100(s.budget), left = fmt.pct100(s.dist, 0);
    const text = b === null ? t("apikeys.acc.usedOnly", {u}) : s.baseline > 0 ? t("apikeys.acc.usedBase", {u, b, d: left}) :
      t("apikeys.acc.used", {u, b});
    const reset = s.resetsAt ? h("span", {class: "num", title: fmt.time(s.resetsAt)},
      t("apikeys.acc.reset", {time: fmt.time(s.resetsAt, true), d: fmt.dur((s.resetsAt - Date.now()) / 1000)})) : null;
    return h("div", "ky-acc" + (s.state === "out" ? " is-out" : ""), head, useMeter(s),
      h("div", "ky-acc-line small muted", h("span", "num", text), " · ", h("span", "num", t("apikeys.acc.credits", {n: cr(s.credits)})),
        reset ? [" · ", reset] : null), full);
  }

  function accountsSection(r) {
    const st = env.store.state, p = r.pool;
    let body;
    if (!st.accounts) body = h("p", "small muted", t("apikeys.acc.noRead"));
    else if (!p.n) body = h("p", "small muted", t("apikeys.acc.none"));
    else {
      body = [h("div", "ky-agg", shareBar(r.agg, p, true), barLines(r.agg, p).map(l => h("p", "small muted", l))),
        h("div", "ky-accs", p.rows.map(x => accountLine(r, x)))];
    }
    return sec(t("apikeys.acc.title"), {id: "accounts", info: t("apikeys.acc.info"), tools: p.n ? h("span", "small muted num",
      t("apikeys.pool.of", {x: p.ok, y: p.n})) : null}, body);
  }

  function usageSection(r) {
    if (env.store.state.usageOff) return sec(t("apikeys.use.title"), {id: "usage"}, h("p", "small muted", t("apikeys.usageOff.body")));
    const u = r.usage;
    if (!u) return null;
    const links = h("div", "ky-links",
      h("a", {class: "btn btn-sm", href: Shell.href("requests", M.drill(r.label))}, t("apikeys.use.all")),
      h("a", {class: "btn btn-sm", href: Shell.href("requests", M.drill(r.label, M.CAP))}, t("apikeys.use.blocked")));
    const note = (n, key) => (n ? h("span", "small muted", t(key, {n: fmt.exact(n)})) : null);
    return sec(t("apikeys.use.title"), {id: "usage", info: t("apikeys.use.info")}, h("div", "ky-kv",
      kvRow(t("apikeys.col.credits"), h("span", "num", cr(u.credits)), note(u.unknownCredits, "apikeys.use.unknownCredits")),
      kvRow(t("term.cost"), h("span", "num", fmt.usd(u.cost)), note(u.unknownPrice, "apikeys.use.unknownPrice")),
      kvRow(t("term.requests"), h("span", "num", fmt.exact(u.count)), u.siteShare === null ? null :
        h("span", "small muted", t("apikeys.siteShare", {p: fmt.pct(u.siteShare)}))),
      kvRow(t("term.tokens"), h("span", "num", fmt.n((Number(u.input) || 0) + (Number(u.output) || 0))), h("span", "small muted num",
        t("apikeys.use.tokens", {i: fmt.n(u.input), c: fmt.n(u.cached), o: fmt.n(u.output)}))),
      kvRow(t("apikeys.col.fail"), h("span", "num" + (u.failures ? " c-err" : ""), fmt.exact(u.failures || 0)),
        h("span", "small muted num", t("apikeys.failRate", {p: fmt.pct(u.failRate)}))),
      kvRow(t("apikeys.col.blocked"), h("span", "num" + (r.blocked ? " c-warn" : ""), fmt.exact(r.blocked || 0)),
        UI.info(t("apikeys.blockedTip")))), links);
  }

  function maintSection(r) {
    const why = M.deleteBlock(r.current, W());
    if (why === "ro") return null;
    const del = UI.button(t("apikeys.del"), {size: "sm", kind: "danger", icon: "trash", attrs: {"aria-haspopup": "dialog",
      "data-fk": r.label + "|del", title: why ? t("apikeys.del.currentTip") : null}});
    if (why) del.disabled = true;
    else del.addEventListener("click", () => deleteKey(r.label, del));
    return sec(t("apikeys.maint"), {id: "maint"}, h("div", "ky-links", del),
      why ? h("p", "small muted", t("apikeys.del.currentTip")) : null);
  }

  // ---------- share edit ----------
  function openEdit(label, anchor) {
    const r = rowOf(label);
    if (!r || !W()) return;
    const prev = r.share;
    const input = h("input", {class: "input num ky-share-in", type: "text", inputmode: "numeric", autocomplete: "off", maxlength: "3",
      value: prev === null ? "" : String(prev), placeholder: t("apikeys.unlimited"), "aria-label": t("apikeys.edit.label", {l: label})});
    const unl = UI.button(t("apikeys.unlimited"), {size: "sm", attrs: {"data-fk": "ky|unl"}});
    const err = h("div", {class: "field-error hide", role: "alert"});
    const preview = h("div", {class: "ky-prev", role: "status", "aria-live": "polite"});
    const note = h("p", "small muted ky-edit-note");
    const cancel = UI.button(t("ui.cancel"), {size: "sm"});
    const save = UI.button(t("ui.save"), {kind: "primary", size: "sm"});
    const body = h("div", "ky-edit", h("div", "ky-edit-title", t("apikeys.edit.title", {l: label})),
      h("div", "ky-edit-row", input, h("span", "ky-pct", "%"), unl), err, preview, note, h("div", "ky-edit-foot", cancel, save));
    let layer = null;
    const close = () => layer && layer.close();
    const update = () => {
      const p = M.parseShare(input.value);
      input.setAttribute("aria-invalid", String(!p.ok));
      err.textContent = p.ok ? "" : t("apikeys.edit.err");
      err.classList.toggle("hide", p.ok);
      save.disabled = !p.ok || p.value === prev;
      unl.setAttribute("aria-pressed", String(p.ok && p.value === null));
      if (!p.ok) return;
      const st = env.store.state, pool = M.pool(st.accounts, label, p.value, st.strategy);
      const agg = M.aggregateShare(pool, M.quotaMap(st.quota), p.value);
      const out = pool.rows.filter(x => !x.cooling && x.s.state === "out").map(x => nameOf(x.a));
      Core.fill(preview, pool.n ? [shareBar(agg, pool, true), barLines(agg, pool).map(l => h("div", "small muted", l)),
        h("div", "small", h("b", "num", t("apikeys.pool.of", {x: pool.ok, y: pool.n})),
          pool.cooling ? " · " + t("apikeys.edit.cooling", {n: pool.cooling}) : null, out.length ? h("span", "c-warn",
          " · " + t("apikeys.edit.outList", {names: listOf(out)})) : null)] :
        h("div", "small muted", t("apikeys.acc.none")));
      note.textContent = p.value === null ? t("apikeys.pol.unlimited") : p.value === 100 ? t("apikeys.pol.full") :
        t("apikeys.pol.limited", {v: p.value});
    };
    const submit = () => {
      const p = M.parseShare(input.value);
      if (!p.ok || p.value === prev || save.disabled) return;
      Api.busyRun(save, t("ui.save"), () => saveShare(label, p.value, prev, close), t("apikeys.saving"));
    };
    input.addEventListener("input", update);
    input.addEventListener("keydown", e => {
      if (e.key === "Enter") {
        e.preventDefault();
        submit();
      }
    });
    unl.addEventListener("click", () => {
      input.value = "";
      update();
      input.focus();
    });
    cancel.addEventListener("click", close);
    save.addEventListener("click", submit);
    update();
    if (UI.isPhone()) layer = UI.sheet({title: t("apikeys.edit.title", {l: label}), body});
    else {
      const pop = UI.popover(anchor, body, {className: "ky-pop", placement: "bottom-start"});
      if (!pop) return;
      layer = {close: pop.close};
    }
    input.focus();
    input.select();
  }

  async function saveShare(label, value, prev, close) {
    const store = env.store;
    const r = await store.setShare(label, value);
    if (r.conflict) {
      close();
      UI.toast(t("apikeys.conflict"), {kind: "err"});
      return;
    }
    close();
    render();
    UI.toast(t("apikeys.saved", {l: label, v: shareText(value)}), {kind: "ok", undo: r.etag && (async () => {
      const u = await store.setShare(label, prev, r.etag);
      if (u.conflict) throw new Error(t("apikeys.conflict"));
      UI.toast(t("apikeys.restored", {l: label, v: shareText(prev)}), {kind: "ok"});
      await reload();
    })});
    await reload();
  }

  // ---------- create / delete ----------
  function openCreate() {
    const input = h("input", {class: "input", maxlength: "64", required: true, autocomplete: "off", spellcheck: "false",
      placeholder: t("apikeys.labelPh")});
    const share = h("input", {class: "input num", type: "text", inputmode: "numeric", maxlength: "3", autocomplete: "off",
      placeholder: t("apikeys.unlimited")});
    const form = h("form", {class: "stack", id: "ky-new-form", novalidate: true},
      UI.field({label: t("apikeys.label"), control: input, hint: t("apikeys.labelHint")}),
      UI.field({label: t("apikeys.col.share") + " (%)", control: share, hint: t("apikeys.new.shareHint")}));
    const cancel = UI.button(t("ui.cancel"), {onClick: () => layer.close()});
    const go = UI.button(t("apikeys.create"), {kind: "primary", type: "submit", attrs: {form: "ky-new-form"}});
    const layer = UI.modal({title: t("apikeys.new"), body: form, foot: [cancel, go], focus: input, onClose: () => Core.clear(layer.body)});
    form.addEventListener("submit", e => {
      e.preventDefault();
      const label = input.value.trim(), p = M.parseShare(share.value);
      input.setAttribute("aria-invalid", String(!label));
      share.setAttribute("aria-invalid", String(!p.ok));
      if (!label || !p.ok) {
        (label ? share : input).focus();
        if (!p.ok) UI.toast(t("apikeys.edit.err"), {kind: "err"});
        return;
      }
      Api.busyRun(go, t("apikeys.create"), async () => {
        const res = await env.store.create(label, p.value);
        if (res.conflict) {
          UI.toast(t("apikeys.conflict"), {kind: "err"});
          return;
        }
        await reload().catch(() => {});
        if (!env || layer.closed) return;
        showSecret(layer, res.j.key);
      }, t("apikeys.creating"));
    });
  }

  function showSecret(layer, secret) {
    layer.setTitle(t("apikeys.createdTitle"));
    const code = h("div", {class: "code-block ky-secret", tabindex: "0"}, secret);
    const copy = UI.button(t("ui.copy"), {icon: "copy", onClick: () => Core.copy(secret).then(
      () => UI.toast(t("apikeys.copied"), {kind: "ok"}), () => UI.toast(t("apikeys.copyFail"), {kind: "err"}))});
    const done = UI.button(t("apikeys.savedIt"), {kind: "primary", onClick: () => layer.close()});
    Core.fill(layer.body, UI.banner({kind: "warn", title: t("apikeys.once")}), code, h("div", "row", copy));
    Core.fill(layer.foot, done);
    copy.focus();
  }

  async function deleteKey(label, btn) {
    const ok = await UI.confirm({title: t("apikeys.del.title", {l: label}), body: t("apikeys.del.body"), ok: t("apikeys.del"),
      danger: true});
    if (!ok || !env) return;
    await Api.busyRun(btn, t("apikeys.del"), async () => {
      const res = await env.store.remove(label);
      if (res.conflict) {
        UI.toast(t("apikeys.conflict"), {kind: "err"});
        return;
      }
      if (env.drawer && env.drawer.label === label) env.drawer.layer.close();
      UI.toast(t("apikeys.deleted", {l: label}), {kind: "ok"});
      await reload();
    });
  }

  // ---------- loading ----------
  function reload() {
    if (!env) return Promise.resolve(false);
    const p = Shell.scope.params();
    return env.ctx.busy(env.store.load({from: p.from, to: p.to, exclude_prewarm: p.exclude_prewarm}));
  }

  function anchor() {
    const label = parseHash(location.hash);
    if (!label || !env || !env.els || !rowOf(label)) return;
    const row = env.els.list.querySelector('[data-key="' + CSS.escape(label) + '"]');
    if (row) row.scrollIntoView({block: "center"});
    openDetail(label, row && row.querySelector(".ky-name"));
  }

  return {
    title: () => t("nav.keys"),
    scope: ["time"],
    shortcuts: () => [[["/"], t("apikeys.keys.find")], [["j", "k"], t("apikeys.keys.move")], [["Enter"], t("apikeys.keys.open")]],
    parseHash,
    mount(root, ctx) {
      root.appendChild(h("div", "ky-page", h("div", "card ky-summary", UI.skeleton.lines(2)), h("div", "card card-flush",
        UI.skeleton.rows(4, 6))));
      const me = {ctx, root, els: null, drawer: null, cur: null, query: ""};
      env = me;
      const alive = () => env === me && ctx.alive();
      me.store = M.createStore({req: (m, p, b, hd) => ctx.req(m, p, b, hd), onChange: () => alive() && render()});
      ctx.onCleanup(() => {
        if (me.drawer) me.drawer.layer.close();
      });
      const failRead = e => {
        if (me.store.state.cfg) ctx.fail(e, t("apikeys.err.read"));
        else render();
      };
      ctx.onRefresh(({auto}) => reload().catch(e => {
        if (!auto) failRead(e);
      }));
      ctx.onScope(() => reload().catch(failRead));
      ctx.onLang(render);
      reload().then(applied => {
        if (applied) anchor();
      }).catch(failRead);
    },
    onRoute() {
      anchor();
    },
    unmount() {
      env = null;
    },
  };
})();
