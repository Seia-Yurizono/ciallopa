"use strict";
// API Keys (/ui/keys): one row per configured key — its share of every account's long reset cycle
// (quota_share_percent), how many accounts that share still allows, and its traffic in the scope
// window; details in a right drawer (phone: full-screen page), share edit popover with a live
// preview, create (key shown once) and delete. Logic: keys/model.js; text: keys/text.js.
// Deep link: /ui/keys#key=<label>.
Views.keys = (() => {
  const {h} = Core;
  const t = (k, v) => I18n.t(k, v);
  const fmt = Core.fmt;
  const M = KeysModel;

  let env = null; // per mount: {ctx, root, store, els, drawer, cur}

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

  // ---------- layout ----------
  function build(root) {
    const els = {
      banners: h("div", "ky-banners"),
      summary: h("div", "ky-sum-main"),
      toolbar: h("div", "ky-toolbar"),
      head: h("div", {class: "ky-row ky-head", "aria-hidden": "true"}),
      list: h("div", {class: "ky-list", role: "list", "aria-label": t("nav.keys")}),
      body: h("div", "ky-body"),
    };
    const sf = UI.searchField({
      inputClass: "ky-search-input",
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
    els.search = sf.input;
    els.findCount = h("span", "ky-find-count small muted num hide");
    els.none = h("div", "ky-find-none muted hide", t("apikeys.find.none"));
    els.find = h("div", "ky-find", sf.el, els.findCount);
    els.card = h("div", "card card-flush ky-card", els.find, els.head, els.list, els.none);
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
    const blk = s.usageOff ? null : blocked ? h("a", {class: "c-err", href: Shell.href("requests", M.drill("", M.CAP))},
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

  // ---------- rows ----------
  function headRow() {
    Core.fill(env.els.head,
      h("div", "c-who", t("term.key")), h("div", "c-share", t("apikeys.col.share")), h("div", "c-pool", t("apikeys.col.pool")),
      h("div", "c-req", t("term.requests")), h("div", "c-tok", t("term.tokens")), h("div", "c-cost", t("term.cost")),
      h("div", "c-fail", t("term.errorRate")), h("div", "c-blk", t("apikeys.col.blocked")));
  }

  function tags(r) {
    return [r.key.admin ? h("span", {class: "tag accent", title: t("apikeys.adminTip")}, t("apikeys.admin")) : null,
      r.current ? h("span", {class: "tag ok", title: t("apikeys.currentTip")}, t("apikeys.current")) : null];
  }

  function shareControl(r, cls) {
    if (!W()) return h("span", "ky-share-v" + (r.share === null ? " muted" : ""), shareText(r.share));
    const b = h("button", {type: "button", class: "ky-share" + (cls ? " " + cls : ""), "aria-haspopup": "dialog", "aria-expanded": "false",
      "data-fk": r.label + "|share", title: t("apikeys.edit.tip", {l: r.label})},
    h("span", r.share === null ? "muted" : "num", shareText(r.share)), h("span", {class: "ky-pen", "aria-hidden": "true"}, "✎"));
    b.addEventListener("click", e => {
      e.stopPropagation();
      openEdit(r.label, b);
    });
    return b;
  }

  function poolSegments(p) {
    return Charts.segments([{label: t("apikeys.pool.ok"), value: p.ok, color: "ok"},
      {label: t("apikeys.pool.out"), value: p.out, color: "warn"},
      {label: t("apikeys.st.cooling"), value: p.cooling, color: "neutral"}], {legend: false, label: t("apikeys.col.pool")});
  }

  function poolBar(p) {
    if (!p.n) return h("span", "muted small", fmt.NONE);
    return [poolSegments(p), h("span", "c-sub num" + (p.out ? " c-warn" : ""), t("apikeys.pool.of", {x: p.ok, y: p.n}))];
  }

  function fillRow(row, r, hl) {
    const u = r.usage;
    const name = h("button", {type: "button", class: "ky-name trunc", "data-fk": r.label + "|open", "aria-haspopup": "dialog"},
      Core.highlight(r.label, hl && hl[0]));
    name.addEventListener("click", () => openDetail(r.label, name));
    const blk = r.blocked ? h("a", {class: "num c-err", href: Shell.href("requests", M.drill(r.label, M.CAP)),
      title: t("apikeys.blockedTip")}, fmt.exact(r.blocked)) : h("span", "num muted", r.blocked === null ? fmt.NONE : "0");
    Core.fill(row,
      h("div", "c-who", h("div", "ky-who", name, h("div", "c-sub ky-who-sub", h("span", "mono", r.key.hint), tags(r)))),
      h("div", "c-share", shareControl(r)),
      h("div", "c-pool", poolBar(r.pool)),
      h("div", "c-req", u ? [h("span", "num", fmt.n(u.count)), h("span", "c-sub num", u.siteShare === null ? fmt.NONE :
        t("apikeys.siteShare", {p: fmt.pct(u.siteShare)}))] : null),
      h("div", "c-tok num", u ? fmt.io(u.input, u.output) : null),
      h("div", "c-cost num", u ? fmt.usd(u.cost) : null),
      h("div", "c-fail num" + (u && u.failRate > 0.05 ? " c-err" : ""), u ? fmt.pct(u.failRate) : null),
      h("div", "c-blk", blk));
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
    Core.steady([env.els.banners, env.els.summary, env.els.list], () => {
      banners();
      summary(rows);
      env.els.searchField.setLabels(t("apikeys.find.ph"), t("apikeys.find.label"));
      env.els.none.textContent = t("apikeys.find.none");
      env.els.card.classList.toggle("no-usage", s.usageOff);
      if (!rows.length) {
        Core.fill(env.els.body, h("div", "card", UI.empty({icon: "key", title: t("apikeys.none"), body: t("apikeys.noneBody")})));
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
    Core.steady([body], () => Core.fill(body, h("div", "ky-d-sub", h("span", "mono small", r.key.hint), tags(r)),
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

  // A meter of the key's use of one account (0..100% of the account's quota) with its budget marked.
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
      h("div", "ky-acc-line small muted", h("span", "num", text), reset ? [" · ", reset] : null), full);
  }

  function accountsSection(r) {
    const st = env.store.state, p = r.pool;
    let body;
    if (!st.accounts) body = h("p", "small muted", t("apikeys.acc.noRead"));
    else if (!p.n) body = h("p", "small muted", t("apikeys.acc.none"));
    else body = h("div", "ky-accs", p.rows.map(x => accountLine(r, x)));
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
    return sec(t("apikeys.use.title"), {id: "usage", info: t("apikeys.use.info")}, h("div", "ky-kv",
      kvRow(t("term.requests"), h("span", "num", fmt.exact(u.count)), u.siteShare === null ? null :
        h("span", "small muted", t("apikeys.siteShare", {p: fmt.pct(u.siteShare)}))),
      kvRow(t("term.tokens"), h("span", "num", fmt.io(u.input, u.output)), u.cached ? h("span", "small muted num",
        t("apikeys.use.cached", {n: fmt.n(u.cached)})) : null),
      kvRow(t("term.cost"), h("span", "num", fmt.usd(u.cost))),
      kvRow(t("term.errorRate"), h("span", "num" + (u.failRate > 0.05 ? " c-err" : ""), fmt.pct(u.failRate)),
        u.failures ? h("span", "small muted num", t("apikeys.use.failures", {n: fmt.exact(u.failures)})) : null),
      kvRow(t("apikeys.col.blocked"), h("span", "num" + (r.blocked ? " c-err" : ""), fmt.exact(r.blocked || 0)),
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
      const pool = M.pool(env.store.state.accounts, label, p.value, env.store.state.strategy);
      const out = pool.rows.filter(x => !x.cooling && x.s.state === "out").map(x => nameOf(x.a));
      Core.fill(preview, pool.n ? [poolSegments(pool),
        h("div", "small", h("b", "num", t("apikeys.pool.of", {x: pool.ok, y: pool.n})),
          pool.cooling ? " · " + t("apikeys.edit.cooling", {n: pool.cooling}) : null, out.length ? h("span", "c-warn",
          " · " + t("apikeys.edit.outList", {names: out.slice(0, 3).join(t("apikeys.listSep")) + (out.length > 3 ? "…" : "")})) : null)] :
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
