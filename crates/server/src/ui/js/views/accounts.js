"use strict";
// Subscriptions and users (/ui/accounts; /ui/keys redirects to ?tab=keys).
// Subscriptions read GET /admin/v1/accounts (quota slots, 24 h usage, status, cooldowns computed by
// the server) and GET /usage/v1/reset-credits, and the cycle history only while a drawer is open;
// users read GET /admin/v1/keys/status (pool share computed by the server — the page never re-derives
// WRR weights or reset tolerances) plus one summary for the per-user cap counts. The open drawer and
// the status filter are in the URL (account, user, status), so Back closes what a tap opened.

const STATUS = {normal: ["正常", "ok"], cooling: ["冷却中", "warn"], disabled: ["已停用", ""], token_invalid: ["需重新登录", "err"]};
const CLOSE_KIND = {natural: "自然重置", early_reset: "提前重置", manual_card: "手动用卡", auto_card: "自动用卡", external_card: "外部用卡",
  limit_change: "额度调整"};
// POST …/reset-credits/consume answers 200 with one of these codes; only `reset` used a card.
const CONSUME = {reset: ["已用卡重置", "ok"], nothing_to_reset: ["无需重置，未用卡", "info"],
  no_credit: ["没有可用的重置卡", "err"], already_redeemed: ["该重置卡已被使用", "err"]};
// Window length in the compact 5h / 7d notation.
function winLabel(m) {
  if (!m) return "额度";
  if (m % 1440 === 0) return m / 1440 + "d";
  return m % 60 === 0 ? m / 60 + "h" : m + "m";
}
const enc = encodeURIComponent;

// Shared by the row menu and the drawer; the caller reloads.
async function quotaRefresh(id) {
  const r = await Api.send("POST", `/admin/v1/accounts/${enc(id)}/quota-refresh`);
  if (r.ok) toast("额度已刷新");
  else toast("刷新额度失败：" + ((r.error && r.error.message) || "未知错误"), "err");
}
async function clearCooldown(id) {
  const r = await Api.send("POST", `/admin/v1/accounts/${enc(id)}/clear-cooldown`);
  toast(r.cleared ? "已清除冷却" : "该订阅没有冷却");
}
// Account-wide, per-model or image-endpoint cooldowns; 清除冷却 clears all of them.
const cooling = a => a.status === "cooling" || a.model_cooldowns?.length > 0 || !!a.image_cooling_until_ms;

function Subscriptions({route, acc, accounts, config}) {
  const phone = useMedia("(max-width: 767px)");
  const [q, search] = useState("");
  const [menu, showMenu] = useState(null);
  const [adding, setAdding] = useState(null); // {} adds; {target} replaces that subscription's credentials
  const quota = useFetch(opts => Api.get("/usage/v1/quota", opts), []);
  useTick(30000);
  const rc = useFetch(opts => Api.get("/usage/v1/reset-credits", opts).catch(e => ({error: e.message, accounts: []})), []);
  const reload = () => {
    acc.reload();
    rc.reload();
    quota.reload();
  };
  const [refreshAll, busyAll] = useAction(async () => {
    const r = await Api.send("POST", "/admin/v1/accounts/quota-refresh");
    toast(`已刷新 ${r.ok} 个订阅` + (r.skipped ? `，${r.skipped} 个刚刷新过` : "") + (r.failed ? `，${r.failed} 个失败` : ""), r.failed ? "err" : "ok");
    reload();
  }, "刷新额度");
  const [rescan, busyScan] = useAction(async () => {
    const r = await Api.send("POST", "/admin/v1/accounts/reload");
    toast(`目录已重新扫描：新增 ${r.added.length}，移除 ${r.removed.length}`);
    reload();
  }, "重新扫描");
  const [refreshCards, busyCards] = useAction(async account => {
    rc.replace(await Api.send("POST", "/usage/v1/reset-credits/refresh", {account}));
    toast("重置卡已刷新");
  }, "刷新重置卡");
  if (acc.error && !acc.data) return html`<${Failed} error=${acc.error} onRetry=${reload} />`;
  if (!acc.data) return html`<div class="card"><${Skeleton} variant="table" rows=${6} /></div>`;
  const d = acc.data;
  const cards = new Map((rc.data ? rc.data.accounts : []).map(a => [a.account, a]));
  const skipped = (d.auth_files && d.auth_files.skipped) || [];
  const counts = Object.keys(STATUS).map(k => ({k, n: accounts.filter(a => a.status === k).length}));
  const shown = counts.filter(c => c.n > 0);
  const selected = accounts.find(a => a.id === route.query.get("account"));
  const open = id => Router.setQuery({account: id}, {replace: !!selected && !!id});
  // A status nobody has any more (its legend entry is gone) no longer filters.
  const status = route.query.get("status");
  const only = shown.some(c => c.k === status) ? status : "";
  const setStatus = k => Router.setQuery({status: k}, {replace: true});
  const rows = accounts.filter(a => (!only || a.status === only) &&
    ([a.id, a.email, a.plan, STATUS[a.status]?.[0]].some(v => v && score(v, q.trim())) || !q.trim()));
  const clear = () => {
    search("");
    setStatus(null);
  };
  const pick = fn => {
    showMenu(null);
    fn();
  };
  return html`<div class="page">
    ${skipped.length > 0 && html`<div class="banner err"><${Icon} name="alert" /><div>${skipped.length} 个文件未加载：
      ${skipped.map(s => html`<code>${s.name || s.file}</code> `)}（目录 <code>${d.auth_files.dir}</code>）</div></div>`}
    ${rc.data?.error && html`<div class="banner err"><${Icon} name="alert" /><span>重置卡状态不可用：${rc.data.error}</span></div>`}
    ${acc.error && html`<${Failed} error=${acc.error} onRetry=${reload} />`}
    <section class="card flush directory">
      <div class="dir-h" role="region" aria-label="订阅概况">
        <span class="dir-n"><b class="num">${counts[0].n}</b> / <span class="num">${accounts.length}</span> 可用</span>
        <div class="legend-filter" role="group" aria-label="按状态筛选">${shown.map(({k, n}) => {
          const [label, tone] = STATUS[k];
          return html`<button type="button" key=${k} aria-pressed=${String(only === k)}
            title=${only === k ? "显示全部" : "只看" + label} onClick=${() => setStatus(only === k ? null : k)}>
            <i class=${cx("dot", tone)} />${label} <span class="num">${n}</span></button>`;
        })}</div>
        <${FilterInput} label="搜索订阅" value=${q} onChange=${search} />
        <div class="dir-x">
          ${!d.write_enabled && html`<${Tag} tone="outline">只读</${Tag}>`}
          <${Btn} icon="refresh" busy=${busyAll} title="刷新全部额度" aria-label="刷新全部额度" onClick=${refreshAll}>${!phone && "刷新额度"}</${Btn}>
          <${Btn} icon="dots" aria-label="订阅维护" title="订阅维护" busy=${busyScan || busyCards} onClick=${e => showMenu(e.currentTarget)} />
          <${Btn} kind="primary" icon="plus" disabled=${!d.write_enabled} onClick=${() => setAdding({})}>添加订阅</${Btn}>
        </div>
      </div>
      ${rows.length > 0 && html`<div class="acct headings muted small"><span>订阅</span><span>5h 剩余</span><span>长窗口剩余</span>
        <span>近 24 小时</span><span>重置卡</span></div>`}
      ${rows.map(a => html`<${AccountRow} key=${a.id} a=${a} rc=${cards.get(a.id)} active=${a === selected} phone=${phone} write=${d.write_enabled}
        onOpen=${() => open(a.id)} onLogin=${() => setAdding({target: a})} reload=${reload} />`)}
      ${!rows.length && (accounts.length ? html`<${Empty} title="没有匹配的订阅" action=${{label: "清除筛选", onClick: clear}} />` :
        html`<${Empty} title="还没有订阅" action=${d.write_enabled ? {label: "添加订阅", primary: true, onClick: () => setAdding({})} : null} />`)}
    </section>
    ${menu && html`<${Layer} title="订阅维护" cls="menu" kind="popup" anchor=${menu} onClose=${() => showMenu(null)}>
      <button type="button" class="menu-item" onClick=${() => pick(rescan)}><${Icon} name="file" />重新扫描目录</button>
      ${rc.data?.is_admin && html`<button type="button" class="menu-item" onClick=${() => pick(() => refreshCards())}><${Icon} name="refresh" />刷新重置卡</button>`}
    </${Layer}>`}
    ${selected && html`<${AccountDetail} key=${selected.id} a=${selected} rc=${cards.get(selected.id)}
      q=${quota.data?.accounts.find(x => x.account === selected.id)?.quota} write=${d.write_enabled} meta=${rc.data}
      labels=${config.data?.running?.api_keys?.map(k => k.label)} usageEnabled=${d.usage_enabled}
      onClose=${() => open(null)} onLogin=${() => setAdding({target: selected})}
      reload=${reload} refreshCards=${refreshCards} busyCards=${busyCards} />`}
    ${adding && html`<${AddAccount} target=${adding.target} onClose=${() => setAdding(null)} reload=${reload} />`}
  </div>`;
}

function estimateText(c) {
  if (Fmt.isNum(c.capacity_hi) && Fmt.isNum(c.capacity_lo)) {
    const lo = Fmt.n(c.capacity_lo), hi = Fmt.n(c.capacity_hi);
    return (lo === hi ? "≈ " + lo : lo + "–" + hi) + " 点";
  }
  if (Fmt.isNum(c.capacity_credits)) return "≈ " + Fmt.n(c.capacity_credits) + " 点";
  return Fmt.isNum(c.capacity_lo) ? "至少 " + Fmt.n(c.capacity_lo) + " 点" : "估算中";
}

function AccountRow({a, rc, onOpen, onLogin, active, reload, phone, write}) {
  const [menu, show] = useState(null);
  const [act, busy] = useAction(async fn => {
    show(null);
    await fn(a.id);
    reload();
  });
  const pick = fn => {
    show(null);
    fn();
  };
  const [label, tone] = STATUS[a.status] || [a.status, ""];
  const u = a.usage_24h;
  const credits = rc?.reset_credits;
  // What narrows this subscription right now, beside its name.
  const notes = [a.status !== "normal" && [label, tone, a.cooling_until_ms && Fmt.rel(a.cooling_until_ms) + "恢复"],
    a.model_cooldowns?.length > 0 && a.status !== "cooling" && ["部分模型冷却中", "warn"],
    a.image_cooling_until_ms && a.status !== "cooling" && ["图片冷却中", "warn"]].filter(Boolean);
  const click = e => {
    if (e.target.closest("button,dialog")) return;
    e.currentTarget.focus({preventScroll: true});
    onOpen();
  };
  const seen = a.quota_slots.short || a.quota_slots.long;
  return html`<article class=${cx("acct", active && "active")} aria-label=${"订阅 " + a.id} data-account=${a.id} tabindex="0"
    onClick=${click} onKeyDown=${e => e.target === e.currentTarget && e.key === "Enter" && click(e)}>
    <div class="identity"><i class=${cx("dot", tone)} title=${label} />
      <div class="grow"><b class="trunc" title=${a.email || a.id}>${a.email || a.id}</b>
        <span class="muted small trunc">${a.id}${a.plan && " · " + a.plan}</span></div>
      ${notes.length > 0 && html`<div class="acct-notes">${notes.map(([text, t, title]) => html`<${Tag} key=${text} tone=${t} title=${title}>${text}</${Tag}>`)}</div>`}
    </div>
    ${seen ? [["short", "5h"], ["long", "长窗口"]].map(([k, fallback]) => {
      const slot = a.quota_slots[k];
      return html`<div class="slot-cell" key=${k}><${QuotaMeter} slot=${slot} label=${slot ? winLabel(slot.window_minutes) : fallback} compact=${!phone} /></div>`;
    }) : html`<span class="no-slot muted small">尚无额度观测</span>`}
    <div class="small num daily">${u ? html`<span>${Fmt.exact(u.requests)} 次${u.errors > 0 &&
      html` · <span class="t-err">${Fmt.exact(u.errors)} 失败</span>`}</span>
      <span class="muted">${Fmt.n(tokens(u))} Token</span>` : html`<span class="muted"><span class="phone-only">近 24 小时</span>无请求</span>`}</div>
    <div class=${cx("card-count", soon(credits?.nearest_expires_at) && "t-warn")} title=${"可用重置卡" + (credits?.nearest_expires_at ?
      "，最早 " + Fmt.time(Date.parse(credits.nearest_expires_at)) + " 到期" : "")}>
      ${soon(credits?.nearest_expires_at) && html`<${Icon} name="clock" />`}<span class="phone-only muted">重置卡</span>
      <b class="num">${Fmt.exact(credits?.available_count)}</b></div>
    <${Btn} kind="ghost" cls="actions" icon="dots" aria-label=${"操作 " + a.id} busy=${busy} onClick=${e => show(e.currentTarget)} />
    ${menu && html`<${Layer} title=${a.email || a.id} label="订阅操作" cls="menu" kind="popup" anchor=${menu} onClose=${() => show(null)}>
      <button type="button" class="menu-item" onClick=${() => act(quotaRefresh)}><${Icon} name="refresh" />刷新额度</button>
      ${cooling(a) && html`<button type="button" class="menu-item" onClick=${() => act(clearCooldown)}><${Icon} name="clock" />清除冷却</button>`}
      <button type="button" class="menu-item" disabled=${!write} onClick=${() => pick(onLogin)}><${Icon} name="key" />更新凭据</button>
      <button type="button" class="menu-item" onClick=${() => pick(onOpen)}><${Icon} name="info" />查看详情</button>
    </${Layer}>`}
  </article>`;
}

const soon = time => time && Date.parse(time) - Date.now() < 864e5;
const capacity = c => c.capacity_credits ?? c.capacity_lo;

function History({hist, q, history}) {
  const [selected, select] = useState("");
  const [expanded, expand] = useState(null);
  const cycles = hist?.cycles || [];
  const windows = ["primary", "secondary"].filter(w => cycles.some(c => c.window === w));
  windows.sort((a, b) => (q?.[b]?.window_minutes || 0) - (q?.[a]?.window_minutes || 0));
  const title = "30 天额度周期";
  if (history.error) return html`<${Section} title=${title} plain><${Failed} error=${history.error} onRetry=${history.reload} /></${Section}>`;
  if (!history.data) return html`<${Section} title=${title}><${Skeleton} variant="chart" size="sm" /></${Section}>`;
  if (!windows.length) return html`<${Section} title=${title}><div class="cell muted">没有周期记录</div></${Section}>`;
  const w = windows.includes(selected) ? selected : windows[0];
  const list = cycles.filter(c => c.window === w).sort((a, b) => b.started_ms - a.started_ms);
  const max = Math.max(1, ...list.flatMap(c => [c.capacity_hi, capacity(c), c.total_credits ?? c.credits_used]));
  const step = 10 ** Math.floor(Math.log10(max / 3));
  const top = Math.ceil(max / (step * 3)) * step * 3;
  const pct = v => Fmt.pct(v / top, 2);
  const size = v => ({width: pct(v)});
  return html`<${Section} title=${title} cls="history" extra=${html`<${Seg} label="周期窗口" value=${w} onChange=${select}
      options=${windows.map(value => ({value,
        label: q?.[value]?.window_minutes ? winLabel(q[value].window_minutes) + " 窗口" : value === "primary" ? "短窗口" : "长窗口"}))} />`}>
    <div role="group" aria-label="周期历史">
      ${list.map(c => {
        const id = w + c.started_ms;
        const end = c.open ? c.cycle_reset_at && c.cycle_reset_at * 1000 : c.ended_ms;
        const lower = capacity(c);
        const used = c.total_credits ?? c.credits_used;
        return html`<div class="cycle" key=${id}>
          <button type="button" aria-expanded=${String(id === expanded)} onClick=${() => expand(expanded === id ? null : id)}>
            <span class="cyc-when"><span class="num">${Fmt.day(c.started_ms)} → ${Fmt.day(end)}</span>
              <span class=${cx("small", c.open ? "t-ok" : "muted")}>${c.open ? (c.external_credits ? "进行中 · 含补录" : "进行中") : CLOSE_KIND[c.close_kind] || c.close_kind}</span></span>
            <span class="bullet" aria-hidden="true">
              ${Fmt.isNum(lower) ? html`<i class=${cx("cap", c.capacity_credits == null && "lower")} style=${size(lower)} />` :
                html`<i class="unknown hatched" />`}
              ${Fmt.isNum(c.capacity_hi) && Fmt.isNum(c.capacity_lo) && html`<i class="interval" style=${{left: pct(c.capacity_lo),
                width: pct(c.capacity_hi - c.capacity_lo)}} />`}
              ${Fmt.isNum(used) && html`<i class="used" style=${size(used)} />`}
            </span>
            <span class="cyc-n num"><span><b>${Fmt.n(used)}</b><span class="muted"> / ${c.capacity_credits == null && lower != null ? "≥" : ""}${Fmt.n(lower)}</span></span>
              <span class="small muted">${Fmt.usd(c.api_cost_usd)}</span></span><${Chev} />
          </button>
          ${id === expanded && html`<div class="cyc-more"><${KV} rows=${[
            ["周期", Fmt.time(c.started_ms) + " – " + Fmt.time(end)], ["请求", Fmt.exact(c.requests)],
            ["已用点数", "本机 " + Fmt.credits(c.credits_used)],
            c.external_credits > 0 && ["补录点数", Fmt.credits(c.external_credits)],
            c.external_credits > 0 && ["合计点数", Fmt.credits(c.total_credits)],
            ["估计容量", estimateText(c)], ["API 价值", Fmt.usd(c.api_cost_usd)],
            ["快照", Fmt.exact(c.snapshots) + (c.coverage_gap ? "（采样有缺口）" : "")],
            Fmt.isNum(c.over_credits) && ["加购点数", Fmt.n(c.over_credits)],
          ]} /></div>`}</div>`;
      })}
    </div>
    <div class="cyc-axis"><div class="axis-ticks muted num" aria-hidden="true">${[0, 1, 2, 3].map(i => html`<span>${Fmt.n(i * top / 3)}</span>`)}</div>
      <div class="chart-legend"><span class="legend-item"><i class="legend-key used" />已用点数</span>
        <span class="legend-item"><i class="legend-key cap" />估计容量（≥ 为下限）</span>
        <span class="legend-item"><i class="legend-key interval" />估计范围</span></div></div>
  </${Section}>`;
}

// The state of one subscription: verdict, quota left, what cools down, and whether it takes requests.
const STATUS_ICON = {normal: "check", cooling: "clock", disabled: "x", token_invalid: "alert"};
function AccountHero({a, write, busy, onClear, onEnable, onLogin}) {
  const [label, tone] = STATUS[a.status] || [a.status, ""];
  const slots = [["short", "5h"], ["long", "长窗口"]].map(([k, fallback]) => [k, a.quota_slots[k], fallback]);
  const cooldowns = [a.status === "cooling" && ["account", "整个订阅", a.cooling_until_ms],
    ...a.model_cooldowns.filter(m => m.model).map(m => [m.model, m.model, m.until_ms]),
    a.image_cooling_until_ms && ["image", "图片接口", a.image_cooling_until_ms]].filter(Boolean);
  return html`<${Section} label="状态与额度" cls="verdict">
    <div class=${cx("hero", tone)}><span class="hero-i"><${Icon} name=${STATUS_ICON[a.status] || "info"} /></span>
      <div class="grow"><b class="hero-t">${label}</b><span class="hero-s">${[a.id, a.plan, a.cooling_reason].filter(Boolean).join(" · ")}</span></div>
      ${a.status === "token_invalid" && html`<${Btn} size="sm" kind="primary" icon="key" disabled=${!write} onClick=${onLogin}>更新凭据</${Btn}>`}</div>
    ${slots.some(x => x[1]) ? html`<div class="tiles">${slots.map(([k, slot, fallback]) =>
        html`<${QuotaTile} key=${k} slot=${slot} label=${slot ? winLabel(slot.window_minutes) : fallback} />`)}</div>` :
      null}
    ${cooling(a) && html`<div class="cell"><div class="stack-s grow">${cooldowns.map(([k, name, until]) =>
        html`<div class="t-warn" key=${k}>${name} 冷却${until ? " · " + Fmt.rel(until) + "恢复" : ""}</div>`)}</div>
      <${Btn} size="sm" busy=${busy === "cooldown"} disabled=${!!busy} onClick=${onClear}>清除冷却</${Btn}></div>`}
    <div class="cell"><${Switch} row label="启用订阅" checked=${!a.disabled} disabled=${!write} busy=${!!busy} onChange=${onEnable} /></div>
  </${Section}>`;
}

function AccountDetail({a, rc, q, write, labels, usageEnabled, meta, reload, onClose, onLogin, refreshCards, busyCards}) {
  const history = useFetch(opts => Api.get("/usage/v1/quota/history", opts), []);
  const [edit, setEdit] = useState(null);
  const [dirty, setDirty] = useState(false);
  const u = a.usage_24h;
  const credits = rc && rc.reset_credits;
  // null until the first listing succeeds (cache is empty after a restart), unlike a real 0.
  const available = credits && Fmt.isNum(credits.available_count) ? credits.available_count : null;
  // One lock for every write in the drawer, so switches never race each other; `busy` names the write.
  const [busy, setBusy] = useState("");
  const [act] = useAction(async (name, fn) => {
    setBusy(name);
    try {
      await fn();
    } finally {
      setBusy("");
    }
    reload();
    history.reload();
  });
  const consume = async () => {
    if (!(await ask({title: "使用重置卡？", body: `将为 ${a.email || a.id} 使用最早到期的一张重置卡，立即重置额度窗口。`, ok: "使用", danger: true}))) return;
    act("consume", async () => {
      const r = await Api.send("POST", `/admin/v1/accounts/${enc(a.id)}/reset-credits/consume`, {confirm: a.id});
      const [text, kind] = Object.hasOwn(CONSUME, r?.code) ? CONSUME[r.code] : ["未能确认用卡结果，请手动核对额度", "err"];
      toast(text, kind);
    });
  };
  const toggle = (path, on, what) => act(path, async () => {
    await Api.send("POST", `/admin/v1/accounts/${enc(a.id)}/${path}`, {enabled: on});
    toast(what + (on ? "已开启" : "已关闭"));
  });
  const enable = on => act("enable", async () => {
    await Api.send("PATCH", "/admin/v1/accounts/" + enc(a.id), {disabled: !on});
    toast(on ? "已启用订阅" : "已停用订阅");
  });
  const remove = async () => {
    if (!(await ask({title: "删除订阅？", body: "会删除订阅文件，正在使用该订阅的会话将换到其他订阅。", ok: "删除", danger: true, confirmText: a.id}))) return;
    act("remove", async () => {
      await Api.send("DELETE", "/admin/v1/accounts/" + enc(a.id), {confirm: a.id});
      toast("已删除 " + a.id);
      onClose();
    });
  };
  const purchased = q?.credits;
  const bought = purchased?.unlimited ? "不限" : !purchased ? null : purchased.has_credits ? Fmt.n(purchased.balance) : "无";
  const estimates = ["short", "long"].map(k => a.quota_slots[k]).filter(s => s?.estimate).map(({window_minutes, estimate: est}) =>
    [winLabel(window_minutes) + " 估计容量", estimateText(est) + (Fmt.isNum(est.remaining_credits) ? "，约剩 " + Fmt.n(est.remaining_credits) : "")]);
  const facts = kvRows([...estimates, ["加购点数", bought],
    ["上次读取", q && Fmt.rel(q.observed_at_ms) + (q.observed_by ? " · " + q.observed_by : "")]], true);
  const cycle = a.cycle_share, extra = cycle?.external, estimate = a.quota_slots.long?.estimate;
  const entered = extra && Object.values(extra.by_key || {}).reduce((sum, v) => sum + v, extra.other);
  const cards = (credits?.credits || []).filter(c => c.status === "available").sort((a, b) =>
    (Date.parse(a.expires_at) || Infinity) - (Date.parse(b.expires_at) || Infinity));
  return html`<${Layer} kind="drawer" cls="account-detail" title=${a.email || a.id} dirty=${dirty} onClose=${onClose}>
    <${AccountHero} a=${a} write=${write} busy=${busy} onLogin=${onLogin} onEnable=${enable}
      onClear=${() => act("cooldown", () => clearCooldown(a.id))} />
    <${Section} title="近 24 小时" extra=${u && html`<${MoreLink} href=${rqHref({range: "24h", from: null}, {account: a.id})}>查看请求</${MoreLink}>`}>
      ${u ? html`<${Stats} wide rows=${[["请求", Fmt.exact(u.requests)], ["失败", alarm(u.errors, "t-err")],
        ["Token", Fmt.n(tokens(u)), {title: Fmt.exact(tokens(u))}], ["参考费用", Fmt.usd(u.cost_usd)]]} />` : html`<div class="cell muted">无请求</div>`}
      ${a.overload_24h?.overloaded > 0 && html`<${KV} rows=${[["上游过载", `${a.overload_24h.overloaded} / ${a.overload_24h.attempts} 次尝试`]]} />`}
    </${Section}>
    <${Section} title="额度" extra=${html`<${Btn} size="sm" icon="refresh" busy=${busy === "quota"} disabled=${!!busy}
      onClick=${() => act("quota", () => quotaRefresh(a.id))}>刷新额度</${Btn}>`}>
      ${facts.length > 0 ? html`<${KV} rows=${facts} />` : html`<div class="cell muted">还没有额度观测</div>`}
      ${rc && meta?.auto_available && html`<div class="cell"><${Switch} row label="自动查额度" disabled=${!write} checked=${rc.quota_auto} busy=${!!busy}
        onChange=${on => toggle("quota-refresh/auto", on, "自动查额度")} /></div>`}
    </${Section}>
    ${cycle && html`<${Section} title="各用户用量" extra=${html`<${Btn} size="sm" disabled=${!!busy || !write || !usageEnabled || !labels} aria-haspopup="dialog"
          title=${!write ? "当前为只读" : !usageEnabled ? "需启用用量记录" : null}
          onClick=${e => setEdit({anchor: e.currentTarget, cycle, labels, local: estimate?.credits_used})}>补录外部点数</${Btn}>`}
        foot=${extra ? `补录于 ${Fmt.full(extra.as_of_ms)} · 跨实例只抄本机点数` : null}>
      ${extra && html`<${CreditTotals} local=${estimate?.credits_used} extra=${entered} />`}
      ${cycle.keys.map(k => html`<div class="key-share" key=${k.label}><b class="trunc" title=${k.label}>${k.label}</b>
        <span class="num">本机 ${Fmt.credits(k.credits)} 点</span><span class="num muted">占订阅 ${Fmt.pts(k.used_pct, 1)}</span>
        <${Share} pct=${k.used_pct} />
        ${k.external_credits > 0 && html`<span class="num small muted">补录 ${Fmt.credits(k.external_credits)} · 合计 ${Fmt.credits(k.credits + k.external_credits)} 点</span>`}
      </div>`)}
      ${(cycle.unattributed_pct >= 0.05 || extra?.other > 0) && html`<div class="key-share"><span class="muted">其他 / 外部</span>
        <span class="num">${extra?.other > 0 && "补录 " + Fmt.credits(extra.other) + " 点"}</span>
        <span class="num muted">占订阅 ${Fmt.pts(cycle.unattributed_pct, 1)}</span><${Share} pct=${cycle.unattributed_pct} other /></div>`}
      <${LinkRow} title="全部用户" href="/ui/accounts?tab=keys" />
    </${Section}>`}
    ${edit && html`<${ExternalCreditsEditor} ...${edit} account=${a.id} onClose=${() => setEdit(null)}
      reload=${() => { reload(); history.reload(); }} />`}
    <${History} hist=${history.data?.accounts.find(x => x.account === a.id)} q=${q} history=${history} />
    <${Section} title="重置卡" extra=${meta?.is_admin && html`<${Btn} size="sm" icon="refresh" busy=${busyCards} onClick=${() => refreshCards(a.id)}>刷新重置卡</${Btn}>`}
      foot=${rc?.auto && rc.auto_next_ms ? "下次自动使用 " + Fmt.rel(rc.auto_next_ms) : null}>
      <div class="cell"><span class="grow num">${available === null ? "未获取" : available + " 张可用"}</span>
        ${meta?.can_consume && available > 0 && html`<${Btn} size="sm" busy=${busy === "consume"} disabled=${!!busy} onClick=${consume}>使用重置卡</${Btn}>`}</div>
      ${credits?.error && html`<div class="cell t-err">${readableError(credits.error)}</div>`}
      ${cards.length > 0 && html`<${KV} rows=${cards.map(c => [c.title || "重置卡", html`<span class=${soon(c.expires_at) ? "t-warn" : null}>${
        c.expires_at ? Fmt.time(Date.parse(c.expires_at)) + " 到期" : "无到期时间"}</span>`])} />`}
      ${rc && meta?.auto_available && html`<div class="cell"><${Switch} row label="快到期时自动使用" disabled=${!write} checked=${rc.auto} busy=${!!busy}
        onChange=${on => toggle("reset-credits/auto", on, "自动使用重置卡")} /></div>`}
    </${Section}>
    <${Schedule} key=${a.id + ":" + a.weight + ":" + a.priority} a=${a} write=${write} reload=${reload} onDirty=${setDirty} />
    <div class="group">
      <button type="button" class="cell cell-link" disabled=${!write} onClick=${onLogin}><${Icon} name="key" /><span class="grow">更新凭据</span><${Chev} /></button>
      <button type="button" class="cell cell-link t-err" disabled=${!write || !!busy} onClick=${remove}><${Icon} name="trash" /><span class="grow">删除订阅</span></button>
    </div>
  </${Layer}>`;
}

// One user's part of the subscription's long window; 100 % is the whole window.
const Share = ({pct, other}) => html`<span class="mini wide" aria-hidden="true"><i class=${other ? "other" : null}
  style=${{width: Math.min(100, Math.max(0, pct || 0)) + "%"}} /></span>`;

function CreditTotals({local, extra}) {
  const total = Fmt.isNum(local) && Fmt.isNum(extra) ? local + extra : null;
  return html`<div class="credit-totals" aria-live="polite">
    ${[["本机", local], ["补录", extra], ["合计", total]].map(([name, value]) => html`<div key=${name}>
      <span class="small muted">${name}</span><b class="num">${Fmt.credits(value)}</b></div>`)}
  </div>`;
}

// Keep the cycle identity and the configured labels from when the drawer action
// opened. A background refresh must never retarget a draft to a new cycle.
function ExternalCreditsEditor({account, cycle, labels, local, anchor, onClose, reload}) {
  const ext = cycle.external, saved = ext?.by_key || {};
  const [draft, set] = useState(() => new Map([[null, String(ext?.other ?? 0)],
    ...labels.map(label => [label, String(Object.hasOwn(saved, label) ? saved[label] : 0)])]));
  const [error, setError] = useState(null);
  const [initial] = useState(draft);
  const values = Array.from(draft, ([label, v]) => [label, Fmt.creditAmount(v)]);
  const changed = Array.from(draft).some(([label, v]) => v !== initial.get(label));
  const sum = values.reduce((s, [, v]) => s + v, 0);
  const invalid = !Number.isFinite(sum) || values.some(([, v]) => v === null);
  const stale = error === 409;
  const [save, busy] = useAction(async () => {
    if (invalid || stale) return;
    setError(null);
    try {
      await Api.send("PUT", "/admin/v1/accounts/" + enc(account) + "/external-credits", {
        baseline_started_ms: cycle.baseline_started_ms, resets_at_ms: cycle.resets_at_ms,
        other: values[0][1], by_key: Object.fromEntries(values.slice(1).filter(([, v]) => v > 0)),
      });
    } catch (e) {
      if (![409, 503].includes(e.status)) throw e;
      setError(e.status);
      reload();
      return;
    }
    toast(sum ? "已保存外部点数" : "已清除外部点数");
    onClose();
    reload();
  }, "补录外部点数");
  const byKey = new Map(cycle.keys.map(k => [k.label, k.credits]));
  return html`<${Layer} kind="popup" modal cls="credit-popup" anchor=${anchor} title="补录外部点数"
    dismissible=${!busy} dirty=${changed && !stale} onClose=${onClose}
    foot=${html`<${Btn} kind="ghost" disabled=${busy || stale} onClick=${() => set(new Map(values.map(([k]) => [k, "0"])))}>全部归零</${Btn}>
      <span class="grow" /><${Btn} disabled=${busy} onClick=${onClose}>取消</${Btn}>
      <${Btn} kind="primary" type="submit" form="external-credits" busy=${busy} disabled=${invalid || stale}>保存</${Btn}>`}>
    <form id="external-credits" class="stack" onSubmit=${e => { e.preventDefault(); save(); }}>
      <div class="stack-s">
        <span class="num small">周期起点 ${Fmt.full(cycle.baseline_started_ms)} · 已用 ${Fmt.pts(cycle.baseline_used_pct, 1)}</span>
        <${CreditTotals} local=${local} extra=${invalid ? null : sum} />
        ${ext && html`<span class="small muted">上次补录 ${Fmt.full(ext.as_of_ms)}</span>`}
      </div>
      <p class="small muted">只抄另一实例本周期的本机点数。每笔只填一次，无法对应用户的填入「其他 / 外部」。保存将替换本周期补录，全部填 0 可撤销。</p>
      ${Object.keys(saved).some(k => !labels.includes(k)) && html`<p class="small t-warn">保存将清除已删除用户的补录，请先核对。</p>`}
      ${values.map(([key, amount]) => html`<label class="credit-input" key=${key}>
        <span>${key ?? "其他 / 外部"}${key !== null && html`<small class="small muted num">本机 ${Fmt.credits(byKey.get(key) ?? 0)}</small>`}</span>
        <input class="input num" inputmode="decimal" required disabled=${busy || stale} data-autofocus=${key === null ? "" : null}
          aria-label=${key === null ? "其他 / 外部" : "用户 " + key} aria-invalid=${String(amount === null)}
          value=${draft.get(key)} onFocus=${e => e.currentTarget.select()}
          onInput=${e => set(new Map(draft).set(key, e.currentTarget.value))} />
      </label>`)}
      ${invalid && html`<span class="field-e" role="alert">请填写大于或等于 0 的有效点数</span>`}
      ${error && html`<span class="field-e" role="alert">${stale ? "周期已变化，请关闭后核对新周期。" : "未能确认写入，请保留当前数值重试。"}</span>`}
    </form>
  </${Layer}>`;
}

// Weight and priority are a draft saved together; remounted (key) only when the server values change.
function Schedule({a, write, reload, onDirty}) {
  const [v, set] = useState({weight: a.weight, priority: a.priority});
  const num = k => e => set({...v, [k]: e.currentTarget.value});
  const patch = {};
  for (const k of Object.keys(v)) if (Number(v[k]) !== a[k]) patch[k] = Number(v[k]);
  const changed = Object.keys(patch).length > 0;
  useEffect(() => {
    onDirty(changed);
    return () => onDirty(false);
  }, [changed]);
  const [save, busy] = useAction(async () => {
    await Api.send("PATCH", "/admin/v1/accounts/" + enc(a.id), patch);
    toast("调度已保存");
    reload();
  }, "保存");
  return html`<form onSubmit=${e => { e.preventDefault(); save(); }}>
    <${Section} title="调度" extra=${html`<${Btn} type="submit" size="sm" kind=${changed ? "primary" : null} busy=${busy}
      disabled=${!write || !changed}>保存调度</${Btn}>`}>
      ${[["weight", "权重", "0 不参与加权轮询"], ["priority", "优先级", "数值大的订阅优先"]].map(([k, label, help]) =>
        html`<label class="cell" key=${k}><span class="grow">${label}<span class="cell-sub">${help}</span></span>
          <input class="input num compact" type="number" required disabled=${!write} min=${k === "weight" ? 0 : null} step="1"
            value=${v[k]} onInput=${num(k)} /></label>`)}
    </${Section}>
  </form>`;
}

const AUTH_JSON_EXAMPLE = '{\n  "tokens": { … }\n}';

// With `target` it replaces the credentials of that one subscription and refuses any other login.
function AddAccount({target, onClose, reload}) {
  const [mode, choose] = useState(target ? "paste" : "");
  const [text, setText] = useState("");
  const [jsonErr, setJsonErr] = useState("");
  const [result, setResult] = useState(null);
  const alive = useRef(true);
  useEffect(() => () => {
    alive.current = false;
  }, []);
  const [paste, busy] = useAction(async () => {
    let doc;
    try {
      doc = JSON.parse(text);
    } catch (_) {
      setJsonErr("JSON 格式无效，请粘贴完整的 auth.json 内容");
      return;
    }
    const dry = await Api.send("POST", "/admin/v1/accounts/import", {auth_json: doc, dry_run: true});
    if (!alive.current) return;
    if (target && dry.account !== target.id) {
      setJsonErr(`这份凭据属于订阅 ${dry.account}，不是 ${target.id}`);
      return;
    }
    if (!target && dry.exists && !(await ask({title: "替换已有订阅的令牌？", body: `订阅 ${dry.account} 已存在，导入会替换它的令牌。`, ok: "替换", danger: true}))) return;
    if (!alive.current) return;
    const r = await Api.send("POST", "/admin/v1/accounts/import", {auth_json: doc});
    toast(target ? "已更新 " + r.account + " 的凭据" : "已导入 " + r.account);
    reload();
    if (alive.current) onClose();
  }, "导入");
  const [upload, busyUp] = useAction(async files => {
    const list = await Promise.all(Array.from(files).map(async f => ({name: f.name, content: await f.text()})));
    if (!list.length) return;
    const r = await Api.send("POST", "/admin/v1/accounts/import-files", {files: list});
    setResult(r);
    reload();
  }, "上传");
  if (!mode) return html`<${Layer} kind="add" title="添加订阅" onClose=${onClose}>
    <div class="group">${[["paste", "copy", "粘贴 auth.json", "检查订阅信息，确认后替换已有凭据"],
      ["upload", "file", "批量导入文件", "支持 Codex 与 CPA 文件，跳过已有订阅"]].map(([k, icon, title, sub]) =>
      html`<${LinkRow} key=${k} cls="method" icon=${icon} title=${html`<b>${title}</b>`} sub=${sub} onClick=${() => choose(k)} />`)}</div>
  </${Layer}>`;
  const working = busy || busyUp;
  const back = target ? html`<${Btn} disabled=${working} onClick=${onClose}>取消</${Btn}>` : html`<${Btn} disabled=${working} onClick=${() => choose("")}>上一步</${Btn}>`;
  return html`<${Layer} kind="add" title=${target ? "更新凭据" : "添加订阅"} dismissible=${!working} dirty=${!!text.trim()} onClose=${onClose} foot=${html`${back}
      ${mode === "paste" && html`<${Btn} kind="primary" busy=${busy} disabled=${!text.trim()} onClick=${paste}>${target ? "更新凭据" : "导入粘贴内容"}</${Btn}>`}`}>
    <div class="stack">
      ${target && html`<p class="muted">为 <b>${target.email || target.id}</b> 粘贴重新登录后的 auth.json，用量与调度设置保持不变。</p>`}
      ${mode === "upload" ? html`<${Field} label="上传订阅文件">
        <span class="btn file-picker"><${Icon} name="file" />${busyUp ? "正在导入…" : "选择一个或多个 JSON 文件"}
          <input type="file" aria-label="上传订阅文件" accept=".json,application/json" multiple disabled=${busyUp}
            onChange=${e => {
              upload(e.currentTarget.files);
              e.currentTarget.value = "";
            }} /></span></${Field}>
      ${result && html`<div class="banner ok num">新增 ${result.added} · 已存在 ${result.exists} · 跳过 ${result.skipped}
        ${result.results.filter(r => r.status === "skipped").map(r => html`<div class="small" key=${r.name}><code>${r.name}</code>：${r.reason}</div>`)}</div>`}
      ` : html`<${Field} label="粘贴 auth.json 内容"><textarea class="input mono" rows="6" spellcheck="false" value=${text}
        placeholder=${AUTH_JSON_EXAMPLE} aria-invalid=${jsonErr ? "true" : null} onInput=${e => {
          setText(e.currentTarget.value);
          setJsonErr("");
        }} />${jsonErr && html`<span class="field-e" role="alert">${jsonErr}</span>`}</${Field}>`}
    </div></${Layer}>`;
}

// ---------- users (API keys) ----------
const POOL_ICON = {lock: ["lock", "err", "已达配额"], alert: ["alert", "warn", "部分订阅受限"], clock: ["clock", "", "有订阅暂不可用"]};
function poolText(p) {
  switch (p.kind) {
    case "unlimited":
      return "不限配额";
    case "none":
      return "没有可用订阅";
    case "zero_budget":
      return "配额为 0";
    case "open":
      return p.open + " 个订阅尚无当前周期";
    case "unknown":
      return p.range ? "已用 " + Fmt.pct(p.range[0], 0) + "–" + Fmt.pct(p.range[1], 0) : "未知";
    default:
      return "已用 " + Fmt.pct(p.ratio, 0) + (Fmt.isNum(p.reachable) ? " · 最多可达 " + Fmt.pct(p.reachable, 0) : p.reach ?
        " · 可达 " + Fmt.pct(p.reach[0], 0) + "–" + Fmt.pct(p.reach[1], 0) : "") + (p.weighted ? "（按点数加权）" : "");
  }
}

// 管理员 and the session's own user, beside the name in the table and the drawer header.
function KeyTags({k, current}) {
  return html`${k.admin && html`<${Tag} tone="info">管理员</${Tag}>`}${current === k.label &&
    html`<${Tag} tone="outline" title="当前登录使用的 Key">当前</${Tag}>`}`;
}

function Users({route, accounts, config}) {
  const st = useFetch(opts => Api.get("/admin/v1/keys/status", opts), []);
  const cfg = config;
  const sum = useFetch(opts => {
    const to = Date.now();
    return Api.get("/usage/v1/summary" + Api.qs({from: to - 864e5, to, group: "key", exclude_prewarm: 1}), opts);
  }, []);
  const [filter, search] = useState("");
  const [share, setShare] = useState(null);
  const [adding, setAdding] = useState(false);
  const [made, setMade] = useState(null);
  const reload = () => {
    st.reload();
    cfg.reload();
  };
  if (st.error && !st.data) return html`<${Failed} error=${st.error} onRetry=${reload} />`;
  if (!st.data) return html`<div class="card"><${Skeleton} variant="table" rows=${5} /></div>`;
  const c = cfg.data;
  const write = !!(c && c.write_enabled);
  const current = c?.current_key_label;
  const usage = new Map((sum.data ? sum.data.summary.groups : []).map(g => [g.group.key, g]));
  const remove = async k => {
    if (!(await ask({title: "删除用户？", body: `使用「${k.label}」的客户端将立即无法访问。`, ok: "删除", danger: true, confirmText: k.label}))) return;
    try {
      await Api.send("DELETE", "/admin/v1/config/keys/" + enc(k.label), {}, {ifMatch: c.version});
      toast("已删除 " + k.label);
      if (open === k.label) setOpen(null);
    } catch (e) {
      fail(e, "删除");
    }
    reload();
  };
  const keys = st.data.keys;
  const open = route.query.get("user");
  const setOpen = label => Router.setQuery({user: label}, {replace: !!label && keys.some(k => k.label === open)});
  const capped = keys.filter(k => k.quota_share_percent != null).length;
  const filtered = keys.filter(k => [k.label, k.admin ? "管理员" : "", current === k.label ? "当前 当前登录" : "",
    k.quota_share_percent ?? "不限"].join(" ").includes(filter.trim()));
  const detail = keys.find(k => k.label === open);
  const pool = st.data.pool;
  const value = (k, field) => sum.data ? usage.get(k.label)?.[field] ?? 0 : null;
  const requests = (k, cap) => rqHref({range: "24h", from: null}, {...Scope.pick("key", k.label), error: cap ? "key_account_cap" : null});
  const count = (k, cap) => {
    const n = value(k, cap ? "key_cap_count" : "count");
    return n ? html`<a class=${cx("link", cap && "t-err")} href=${requests(k, cap)}>${Fmt.exact(n)}</a>` : Fmt.exact(n);
  };
  const edit = (k, text) => html`<${Btn} cls=${text ? null : "share-edit num"} size="sm" kind=${text ? null : "ghost"} disabled=${!write}
    aria-label=${"编辑配额 " + k.label} onClick=${e => setShare({k, anchor: e.currentTarget, version: c.version})}>
    ${text ? html`<${Icon} name="edit" />${text}` : html`${k.quota_share_percent == null ? "不限" : k.quota_share_percent + "%"}<${Icon} name="edit" />`}</${Btn}>`;
  const removable = k => write && current !== k.label;
  const cols = [
    {label: "用户", cls: "key-name", render: k => html`<div class="row"><b class="trunc" title=${k.label}>${k.label}</b>
      <${KeyTags} k=${k} current=${current} /></div>`},
    {label: "配额", cls: "key-budget", render: edit},
    {label: html`<span class="row"><span>配额已用</span><${PoolLegend} /></span>`, cls: "key-pool", render: k => html`<${ShareMeter} p=${k.pool_share} />`},
    {label: "点数", num: true, cls: "key-points", render: k => Fmt.n(usage.get(k.label)?.credits, 2)},
    {label: "请求", num: true, cls: "key-total", render: k => html`<span class="phone-only muted">24 小时请求</span>${count(k)}`},
    {label: "失败", num: true, cls: "key-fail", render: k => Fmt.exact(value(k, "failures"))},
    {label: "超额拦截", num: true, cls: "key-cap", render: k => html`<span class="phone-only muted">超额拦截</span>${count(k, true)}`},
    {label: "", cls: "key-remove", render: k => html`<${Btn} size="sm" kind="ghost" icon="trash" aria-label=${"删除 " + k.label}
      title=${current === k.label ? "不能删除当前登录用户" : "删除"}
      disabled=${!removable(k)} onClick=${() => remove(k)} />`},
  ];
  return html`<div class="page users">
    ${[cfg, st, sum].map(f => f.error && html`<${Failed} error=${f.error} onRetry=${f.reload} />`)}
    <section class="card flush directory">
      <div class="dir-h" role="region" aria-label="用户概况">
        <span class="row nowrap"><span class="dir-n"><b class="num">${keys.length}</b> 个用户</span>
          <${Info} title="用户" label="用户配额与拦截口径">
            <${KV} rows=${[["设有配额", capped + " 个"], ["不限配额", keys.length - capped + " 个"],
              ["近 24 小时超额拦截", Fmt.exact(sum.data?.summary.total.key_cap_count) + " 次"]]} />
            <p class="small">按各订阅当前长窗口计算；近 24 小时统计不含预热</p>
          </${Info}></span>
        <${PoolSummary} pool=${pool} accounts=${accounts} />
        ${capped > 0 && html`<span class="row nowrap"><span class="muted">配额合计 <b class="num">${pool.share_total}%</b></span>
          ${pool.oversold && html`<${Tag} tone="warn" title="各用户配额之和超过 100%，余量先用先得">超配</${Tag}>`}</span>`}
        <${FilterInput} label="搜索用户" value=${filter} onChange=${search} />
        <div class="dir-x">${!write && html`<${Tag} tone="outline">只读</${Tag}>`}
          <${Btn} kind="primary" icon="plus" disabled=${!write} onClick=${() => setAdding(true)}>添加用户</${Btn}></div>
      </div>
      <${Table} label="用户配额" cols=${cols} rows=${filtered} rowKey=${k => k.label} active=${open} onRow=${k => setOpen(k.label)}
        empty=${keys.length ? html`<${Empty} title="没有匹配的用户" action=${{label: "清除筛选", onClick: () => search("")}} />` :
          html`<${Empty} title="还没有用户" action=${write ? {label: "添加用户", primary: true, onClick: () => setAdding(true)} : null} />`} />
      ${filtered.length > 0 && html`<p class="card-f">配额已用按订阅本周期计；点数、请求、失败与超额拦截为近 24 小时，不含预热。</p>`}
    </section>
    ${detail && html`<${Layer} kind="drawer" cls="key-detail" label=${detail.label} onClose=${() => setOpen(null)}
      title=${html`<span class="row key-title"><span class="trunc">${detail.label}</span><${KeyTags} k=${detail} current=${current} /></span>`}>
      <${KeyQuota} k=${detail} edit=${edit(detail, "编辑")} />
      <${KeyAccounts} k=${detail} accounts=${accounts} />
      <${Section} title="近 24 小时" foot="不含预热">
        <${Stats} wide rows=${[["请求", count(detail)], ["失败", alarm(value(detail, "failures"), "t-err")],
          ["点数", Fmt.n(usage.get(detail.label)?.credits)], ["超额拦截", count(detail, true)]]} />
        <${LinkRow} title="查看请求" href=${requests(detail)} />
      </${Section}>
      <div class="group"><button type="button" class="cell cell-link t-err" disabled=${!removable(detail)} onClick=${() => remove(detail)}>
        <${Icon} name="trash" /><span class="grow">删除用户</span>${current === detail.label && html`<span class="cell-v small">当前登录用户</span>`}</button></div>
    </${Layer}>`}
    ${share && html`<${ShareEdit} ...${share} pool=${pool} accounts=${accounts} onClose=${() => setShare(null)} reload=${reload} />`}
    ${adding && html`<${NewKey} version=${c?.version} onClose=${() => setAdding(false)} onMade=${r => {
      setMade(r);
      reload();
    }} />`}
    ${made && html`<${KeyReveal} made=${made} onDone=${() => setMade(null)} />`}
  </div>`;
}

// How to read the 配额已用 bars (column header; the drawer's heading on phones, which have none).
function PoolLegend() {
  return html`<${Info} title="配额已用" label="配额已用图例"><div class="stack-s">
    <span class="row"><i class="legend-key solid-key" />已用</span>
    <span class="row"><i class="limit" />本周期最多可达</span>
    <span class="row"><i class="legend-key hatched" />本周期不可达</span></div></${Info}>`;
}

// Long-window headroom of the routable subscriptions (server values; the page only formats them).
function PoolSummary({pool, accounts}) {
  if (pool.n === 0) return html`<span class="muted">没有可用订阅</span>`;
  if (pool.live === 0) return html`<span class="muted">尚无当前周期</span>`;
  const [lo, hi] = pool.remaining_pct;
  const email = id => accounts.find(a => a.id === id)?.email || id;
  return html`<span class="row nowrap"><span class="muted">订阅剩 <b class=${cx("num", quotaInk(lo))}>${lo === hi ? Fmt.pts(lo, 0) :
      Fmt.pts(lo, 0).replace(/%$/, "") + "–" + Fmt.pts(hi, 0)}</b>${pool.resets_at_ms != null &&
      html` · <span title=${Fmt.full(pool.resets_at_ms)}>${Fmt.rel(pool.resets_at_ms)}重置</span>`}</span>
    <${Info} title="订阅余量" label="各订阅长窗口余量">
      <${KV} rows=${pool.accounts.map(r => [email(r.account), html`<span class="num">剩 ${Fmt.pts(r.remaining_pct, 0)} · ${Fmt.rel(r.resets_at_ms)}重置</span>`])} />
    </${Info}></span>`;
}

// The new Key is shown once: no ✕, and Escape or the backdrop do nothing; only 我已保存 closes it.
function KeyReveal({made, onDone}) {
  const [copied, setCopied] = useState(false);
  const copy = async () => {
    try {
      await navigator.clipboard.writeText(made.key);
      setCopied(true);
    } catch (_) {
      toast("无法写入剪贴板", "err");
    }
  };
  return html`<${Layer} title=${"已添加用户「" + made.label + "」"} dismissible=${false} onClose=${onDone}
    foot=${html`<${Btn} onClick=${onDone}>我已保存</${Btn}>
      <${Btn} kind="primary" icon=${copied ? "check" : "copy"} data-autofocus onClick=${copy}>${copied ? "已复制" : "复制 Key"}</${Btn}>`}>
    <div class="stack">
      <div class="banner warn"><${Icon} name="alert" /><span>API Key 仅显示一次，关闭后无法再次查看</span></div>
      <code class="key-reveal">${made.key}</code>
    </div>
  </${Layer}>`;
}

// One limit's server fractions: solid is used, the hatch runs from the reachable mark to 100%.
// One decimal keeps 0.996 from reading 100%; null draws the dashed empty track.
function ShareBar({ratio, reachable, label, text, title, children}) {
  const has = Fmt.isNum(ratio), bound = Fmt.isNum(reachable);
  const used = has && ratio < 1 && ratio >= .9995 ? "<100%" : Fmt.pct(ratio, 1);
  return html`<div class="row" title=${title || null}>
    <div class=${cx("share-track grow", !has && "missing")} role="img"
      aria-label=${label || "已用 " + used + (bound ? " · 最多可达 " + Fmt.pct(reachable, 1) : "")}>
      ${has && html`<i class="solid" style=${{width: ratio * 100 + "%"}} />`}
      ${bound && html`<i class="unreachable hatched" style=${{left: reachable * 100 + "%"}} />`}
    </div>
    ${text !== "" && html`<span class="num small share-n">${text || used}</span>`}${children}
  </div>`;
}

// Pool fractions are computed by the server. Unknown intervals are not point estimates.
function ShareMeter({p}) {
  const icon = POOL_ICON[p.icon];
  const info = poolText(p);
  const mark = icon && html`<span class=${cx("row", icon[1] && "t-" + icon[1])} title=${icon[2]}><${Icon} name=${icon[0]} /></span>`;
  // The 配额 column already reads 不限; without a ratio the reason is said in words.
  if (p.kind === "unlimited") return html`<div class="row none" title=${info}><span class="muted">${Fmt.NONE}</span>${mark}</div>`;
  if (!Fmt.isNum(p.ratio) && !p.range) return html`<div class="row"><span class="small muted">${info}</span>${mark}</div>`;
  return html`<${ShareBar} ratio=${p.ratio} reachable=${p.reachable} label=${info} title=${info}
    text=${p.kind === "unknown" && p.range ? info : null}>${mark}</${ShareBar}>`;
}

// The quota as a headline, how much of it is used, and the subscriptions behind it.
function KeyQuota({k, edit}) {
  const p = k.pool_share, capped = k.quota_share_percent != null, known = capped && Fmt.isNum(p.ratio);
  return html`<${Section} label="配额" cls="verdict">
    <div class="quota-head"><div><span class="qt-l">配额</span>
        <span class="qt-v num">${capped ? html`${k.quota_share_percent}<small>%</small>` : "不限"}</span></div>${edit}
      ${known && html`<${ShareBar} ratio=${p.ratio} reachable=${p.reachable} label=${poolText(p)} text="" />`}
      <span class="small muted quota-text row">${capped ? poolText(p) : "不受配额约束，订阅用满后可能消耗加购点数"}${known && html`<${PoolLegend} />`}</span></div>
    <${Stats} rows=${[["可用订阅", p.available + " / " + p.n], ["暂不可用", p.temp], ["已达配额", p.out],
      p.credits && ["估算点数", html`≈ ${Fmt.n(p.credits.used)}<small>/ ${Fmt.n(p.credits.budget)} 点</small>`]]} />
  </${Section}>`;
}

// Availability first; 订阅已满 only when the long window is really at 0%, so it never contradicts 订阅剩.
const accountState = r => r.available ? ["可用", "ok"] : r.spent ? ["配额用尽", "err"] :
  r.full && r.remaining_pct === 0 ? ["订阅已满", "err"] : r.temp ? ["暂不可用", "warn", "短窗口已满或冷却中"] : ["订阅已满", "err"];

function KeyAccounts({k, accounts}) {
  const capped = k.quota_share_percent != null;
  return html`<${Section} title="各订阅本周期" info=${html`<${Info} title="各订阅本周期"
      text="进度条以本人在该订阅的上限为 100%；竖线为订阅余量允许的最多可达；上限 = 配额 × 周期起点订阅剩余" />`}>
    ${!k.accounts.length && html`<div class="cell muted">没有可路由的订阅</div>`}
    ${k.accounts.map(r => {
      const state = accountState(r);
      const email = accounts.find(a => a.id === r.account)?.email || r.account;
      const limit = r.baseline_used_pct > 0 ?
        "周期起点订阅已用 " + Fmt.pts(r.baseline_used_pct, 0) + "，上限按剩余部分的 " + k.quota_share_percent + "% 计" : null;
      return html`<div class="key-acct" key=${r.account}>
        <div class="row"><b class="grow trunc" title=${email}>${email}</b><${Tag} tone=${state[1]} title=${state[2]}>${state[0]}</${Tag}></div>
        ${r.current == null ? html`<span class="small muted">尚无当前周期</span>` : html`
          ${capped && html`<${ShareBar} ratio=${r.ratio} reachable=${r.reachable} />`}
          <div class="key-facts small num"><span><span class="muted">占订阅</span> ${Fmt.pts(r.used, 1)}${capped && html`<span class="muted" title=${limit}> / 上限 ${Fmt.pts(r.budget, 1)}</span>`}</span>
            <span class=${quotaInk(r.remaining_pct)}>订阅剩 ${Fmt.pts(r.remaining_pct, 0)}</span>
            <span class="muted" title=${Fmt.full(r.resets_at_ms)}>${Fmt.rel(r.resets_at_ms)}重置</span></div>`}
      </div>`;
    })}
  </${Section}>`;
}

const ANCHORS = [["unlock", "解锁", "至少一个订阅恢复可用的最小配额"], ["keep10", "留10%", "各订阅至少给其他用户留 10% 余量"],
  ["keep5", "留5%", "各订阅至少给其他用户留 5% 余量"], ["fill", "用满", "可用完各订阅本周期余量的最小配额"]];
const SHARE_INFO = "上限 = 配额 × 周期起点订阅剩余；本周期已用量计入新配额；可再用量受订阅当前余量限制。" +
  "1–100：任一窗口用满即停，不消耗加购点数。留空：不受配额约束，订阅用满后可能消耗加购点数。";

// Quick shares and the preview both come from GET /admin/v1/keys/status; a quick share only fills the input.
function ShareEdit({k, pool, accounts, anchor, version, onClose, reload}) {
  const [v, set] = useState(k.quota_share_percent ? String(k.quota_share_percent) : "");
  const n = v.trim() === "" ? null : Number(v);
  const bad = n !== null && !(Number.isInteger(n) && n >= 1 && n <= 100);
  const changed = !bad && n !== k.quota_share_percent;
  const pv = useFetch(opts => changed ? Api.get(`/admin/v1/keys/status?label=${enc(k.label)}&share=${n === null ? "none" : n}`, opts) :
    Promise.resolve(null), [changed, n]);
  const [save, busy] = useAction(async () => {
    await Api.send("PUT", "/admin/v1/config/keys/" + enc(k.label), {quota_share_percent: n}, {ifMatch: version});
    toast("配额已保存");
    onClose();
    reload();
  }, "保存配额");
  const next = changed ? pv.data : null;
  const nk = next?.keys[0];
  const anchors = ANCHORS.filter(([f]) => k.share_anchors?.[f] != null);
  const room = (r, share) => r.headroom_pct != null ? Fmt.pts(r.headroom_pct, r.headroom_pct === 0 ? 0 : 1) :
    share == null ? "不限" : Fmt.NONE;
  const pair = (a, b) => b == null || a === b ? a : html`${a} → ${b}`;
  const curRows = k.accounts;
  const row = r => nk?.accounts.find(x => x.account === r.account);
  const value = r => pair(room(r, k.quota_share_percent), nk && room(row(r) || r, n));
  const state = r => {
    const s = accountState(row(r) || r);
    return html`<${Tag} tone=${s[1]} title=${s[2]}>${s[0]}</${Tag}>`;
  };
  const email = id => accounts.find(a => a.id === id)?.email || id;
  const total = next?.pool.share_total;
  const preview = curRows.every(r => r.current == null) ? html`<span class="small muted">尚无当前周期，保存后从下次额度观测起按新配额计</span>` :
    curRows.length === 1 ? html`<div class="share-row"><b class="num">${value(curRows[0])}</b>${state(curRows[0])}
      ${curRows[0].remaining_pct != null && html`<span class="small muted num">· 订阅剩 ${Fmt.pts(curRows[0].remaining_pct, 0)}</span>`}</div>` :
      html`${curRows.slice(0, 4).map(r => html`<div class="share-row" key=${r.account}>
          <span class="trunc" title=${email(r.account)}>${email(r.account)}</span><span class="num">${value(r)}</span>${state(r)}</div>`)}
        ${curRows.length > 4 && html`<span class="small muted">另 ${curRows.length - 4} 个订阅</span>`}
        <span class="small muted num">可用订阅 ${pair(k.pool_share.available, nk?.pool_share.available)} / ${k.pool_share.n}</span>`;
  return html`<${Layer} kind="popup" cls="share-popup" anchor=${anchor} title=${"编辑配额：" + k.label} onClose=${onClose}
    foot=${html`<${Btn} onClick=${onClose}>取消</${Btn}>
      <${Btn} kind="primary" busy=${busy} disabled=${bad || n === k.quota_share_percent} onClick=${save}>保存</${Btn}>`}>
    <div class="stack">
      <${Field} label="配额（%）" help="1–100 的整数，留空为不限" error=${bad ? "超出范围或不是整数" : null}>
        <input class="input num" inputmode="numeric" value=${v} onInput=${e => set(e.currentTarget.value)} data-autofocus /></${Field}>
      ${anchors.length > 0 && html`<div class="share-anchors" role="group" aria-label="快捷配额">${anchors.map(([f, label, title]) => {
        const val = k.share_anchors[f];
        return html`<${Btn} size="sm" key=${f} title=${title} aria-pressed=${String(n === val)} aria-label=${`设为 ${val}%：${label}`}
          onClick=${() => set(String(val))}><b class="num">${val}</b> ${label}</${Btn}>`;
      })}</div>`}
      <div class=${cx("share-preview", changed && pv.loading && next && "stale")} aria-live="polite">
        <div class="row"><span class="small muted">本周期可再用</span><${Info} title="本周期可再用" text=${SHARE_INFO} /></div>
        ${changed && pv.error ? html`<span class="small muted">预估失败</span>` : preview}
        ${(pool.share_total > 0 || (total != null && total !== pool.share_total)) && html`<span class="small muted num">配额合计
          ${" "}<span class=${(total ?? pool.share_total) > 100 ? "t-warn" : null}>${pair(pool.share_total + "%", total != null ? total + "%" : null)}</span></span>`}
      </div>
      ${n === 100 && html`<span class="small muted">100%：任一窗口用满即停，不消耗加购点数</span>`}
      ${n === null && html`<span class="small t-warn">不限：不受配额与满额停用约束，订阅用满后可能消耗加购点数</span>`}
      ${changed && html`<span class="small muted">新配额长期有效，周期重置后不会自动恢复</span>`}
    </div>
  </${Layer}>`;
}

function NewKey({version, onClose, onMade}) {
  const [label, setLabel] = useState("");
  const [share, setShare] = useState("");
  const dirty = !!(label || share);
  const n = share.trim() === "" ? null : Number(share);
  const badShare = n !== null && !(Number.isInteger(n) && n >= 1 && n <= 100);
  const badLabel = label && ([".", ".."].includes(label) || !/^[\p{L}\p{N}_.@-]{1,64}$/u.test(label));
  const [save, busy] = useAction(async () => {
    const r = await Api.send("POST", "/admin/v1/config/keys", {label: label.trim(), quota_share_percent: n}, {ifMatch: version});
    onMade(r);
    onClose();
  }, "添加用户");
  return html`<${Layer} kind="add" title="添加用户" dirty=${dirty} onClose=${onClose} foot=${html`<${Btn} onClick=${onClose}>取消</${Btn}>
      <${Btn} kind="primary" busy=${busy} disabled=${!label.trim() || badLabel || badShare} onClick=${save}>添加</${Btn}>`}>
    <div class="stack">
      <${Field} label="名称" help="1–64 位字母、数字或 - _ . @" error=${badLabel ? "含不支持的字符" : null}>
        <input class="input" value=${label} onInput=${e => setLabel(e.currentTarget.value)} data-autofocus spellcheck="false" /></${Field}>
      <${Field} label="配额（%）" help="1–100 的整数，留空为不限" error=${badShare ? "超出范围或不是整数" : null}>
        <input class="input num" inputmode="numeric" value=${share} onInput=${e => setShare(e.currentTarget.value)} /></${Field}>
    </div></${Layer}>`;
}
