"use strict";
// Subscriptions and users (/ui/accounts; /ui/keys redirects to ?tab=keys).
// Subscriptions read GET /admin/v1/accounts (quota slots, 24 h usage, status, cooldowns computed by
// the server) and GET /usage/v1/reset-credits; users read GET /admin/v1/keys/status (pool share
// computed by the server — the page never re-derives WRR weights or reset tolerances) plus one
// summary for the per-user cap counts.

const STATUS = {normal: ["正常", "ok"], cooling: ["冷却中", "warn"], disabled: ["已停用", ""], token_invalid: ["需重新登录", "err"]};
const CLOSE_KIND = {natural: "自然重置", early_reset: "提前重置", manual_card: "手动用卡", auto_card: "自动用卡", external_card: "外部用卡",
  limit_change: "额度调整"};
// POST …/reset-credits/consume answers 200 with one of these codes; only `reset` used a card.
const CONSUME = {reset: ["已使用重置卡，额度窗口已重置", "ok"], nothing_to_reset: ["当前没有需要重置的额度窗口，未使用重置卡", "info"],
  no_credit: ["没有可用的重置卡", "err"], already_redeemed: ["该重置卡已被使用", "err"]};
function winLabel(m) {
  if (m === 300) return "5 小时";
  if (m === 10080) return "每周";
  if (!m) return "额度";
  if (m % 1440 === 0) return m / 1440 + " 天";
  return m % 60 === 0 ? m / 60 + " 小时" : m + " 分钟";
}
const enc = encodeURIComponent;

function Subscriptions({route, acc, accounts}) {
  const [q, search] = useState("");
  // ?account=ID (from the overview) opens that subscription once.
  const [open, select] = useState(() => route.query.get("account"));
  useEffect(() => {
    if (route.query.has("account")) Router.setQuery({account: null}, {replace: true});
  }, []);
  const [loadedAt, setLoadedAt] = useState(null);
  useEffect(() => { if (acc.data) setLoadedAt(Date.now()); }, [acc.data]);
  const [menu, showMenu] = useState(null);
  const [adding, setAdding] = useState(false);
  const history = useFetch(signal => Api.get("/usage/v1/quota/history", {signal}), []);
  const quota = useFetch(signal => Api.get("/usage/v1/quota", {signal}), []);
  useTick(30000);
  const rc = useFetch(signal => Api.get("/usage/v1/reset-credits", {signal}).catch(e => ({error: e.message, accounts: []})), []);
  const reload = () => {
    acc.reload();
    rc.reload();
    history.reload();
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
  if (!acc.data) return html`<${Skeleton} rows=${6} />`;
  const d = acc.data;
  const cards = new Map((rc.data ? rc.data.accounts : []).map(a => [a.account, a]));
  const skipped = (d.auth_files && d.auth_files.skipped) || [];
  const counts = Object.keys(STATUS).map(k => ({k, n: accounts.filter(a => a.status === k).length}));
  const shown = counts.filter(c => c.n > 0);
  const info = a => ({
    a, rc: cards.get(a.id), q: quota.data?.accounts.find(x => x.account === a.id)?.quota,
    hist: history.data?.accounts.find(x => x.account === a.id),
  });
  const selected = accounts.find(a => a.id === open);
  const rows = accounts.filter(a => [a.id, a.email, a.plan, STATUS[a.status]?.[0]].some(v => v && score(v, q.trim())) || !q.trim());
  const menuActions = html`
    <${Btn} size="sm" kind="ghost" busy=${busyScan} onClick=${rescan}>重新扫描目录</${Btn}>
    ${rc.data?.is_admin && html`<${Btn} size="sm" kind="ghost" busy=${busyCards} onClick=${() => refreshCards()}>刷新重置卡</${Btn}>`}`;
  return html`<div class="page">
    ${counts[1].n > 0 && html`<div class="banner warn"><${Icon} name="alert" /><span><b>${counts[1].n} 个订阅冷却中</b>
      <span class="muted"> · 到时自动恢复，也可在详情里手动解除</span></span></div>`}
    ${skipped.length > 0 && html`<div class="banner warn"><${Icon} name="alert" /><div>${skipped.length} 个文件未加载：
      ${skipped.map(s => html`<code>${s.name || s.file}</code> `)}（目录 <code>${d.auth_files.dir}</code>）</div></div>`}
    ${rc.data?.error && html`<div class="banner warn">重置卡状态不可用：${rc.data.error}</div>`}
    ${acc.error && html`<${Failed} error=${acc.error} onRetry=${reload} />`}
    <section class="card tint summary" aria-label="订阅概况">
      <div class="row nowrap"><span class="muted"><b class="kpi-v num">${counts[0].n}</b> / ${accounts.length} 可用</span>
        <${Info} title="订阅" label="订阅选择策略与更新时间">
          <${KV} rows=${[["选择策略", html`<code>${d.strategy}</code>`], ["配置", d.write_enabled ? "可编辑" : "只读"],
            ["更新于", loadedAt && Fmt.time(loadedAt, true)]]} />
        </${Info}>
        ${!d.write_enabled && html`<${Tag} tone="outline">只读</${Tag}>`}</div>
      <div class="stack-s grow">
        <div class="segments">${shown.map(({k, n}) => html`<span class=${cx("dot", STATUS[k][1])} style=${{flex: n}} />`)}</div>
        <div class="toolbar small muted">${shown.map(({k, n}) => html`<span class="row"><i class=${cx("dot", STATUS[k][1])} />${STATUS[k][0]} ${n}</span>`)}</div>
      </div>
      <div class="row acct-actions">
        <${Btn} size="sm" icon="refresh" busy=${busyAll} onClick=${refreshAll}>刷新全部额度</${Btn}>
        <span class="row desktop maint" role="group" aria-label="订阅维护">${menuActions}</span>
        <${Btn} cls="phone-only" size="sm" icon="dots" aria-label="订阅维护" onClick=${e => showMenu(e.currentTarget)} />
        <${Btn} size="sm" kind="primary" icon="plus" disabled=${!d.write_enabled} onClick=${() => setAdding(true)}>添加订阅</${Btn}>
      </div>
    </section>
    ${menu && html`<${Layer} title="订阅维护" kind="popup" anchor=${menu} onClose=${() => showMenu(null)}>
      <div class="stack">${menuActions}</div></${Layer}>`}
    <section class="card flush directory">
      <div class="table-tools"><${FilterInput} label="搜索订阅" value=${q} onChange=${search} /></div>
      <div class="acct headings muted small"><span>订阅</span><span>5h</span><span>7d / 30d</span><span>30 天周期容量</span>
        <span>近 24h</span><span>重置卡</span></div>
      ${rows.map(a => html`<${AccountRow} key=${a.id} ...${info(a)} active=${a === selected} onOpen=${() => select(a.id)}
        historyError=${history.error} />`)}
      ${!rows.length && html`<${Empty} title=${accounts.length ? "没有匹配的订阅" : "还没有订阅"} />`}
    </section>
    ${selected && html`<${AccountDetail} ...${info(selected)} write=${d.write_enabled} meta=${rc.data} history=${history}
      onClose=${() => select(null)} reload=${reload} refreshCards=${refreshCards} busyCards=${busyCards} />`}
    ${adding && html`<${AddAccount} onClose=${() => setAdding(false)} reload=${reload} />`}
  </div>`;
}

function Slot({slot, label, full}) {
  const left = slot?.remaining_pct;
  const est = slot?.estimate;
  const when = slot?.expired ? "已重置，等待刷新" : slot?.resets_at_ms ? Fmt.rel(slot.resets_at_ms) + "重置" : "";
  const name = slot ? winLabel(slot.window_minutes) : label;
  return html`<div class=${cx("slot stack-s", full && "card")}>
    ${full && html`<div class="row"><b>${name}</b>${est && html`<${Info} title=${name + " 容量估算"}
      text=${estimateText(est) + (Fmt.isNum(est.remaining_credits) ? " · 约剩 " + Fmt.n(est.remaining_credits) + " 点" : "") +
        "。按已用点数与额度变化估算，斜纹表示估算值。"} />`}<span class="grow" /><span class="small muted">${when}</span></div>`}
    <div class="row">
      ${!full && html`<span class="phone-only muted small">${label}</span>`}
      <span class=${cx("mini grow", !Fmt.isNum(left) && "hatched")} title=${name}>
        ${Fmt.isNum(left) && html`<i class=${cx(left < 5 && "low", (slot.expired || (est?.status === "ok" && est.coverage_gap)) && "estimate")}
          style=${{width: left + "%"}} />`}</span>
      <b class="num">${Fmt.pts(left, 0)}</b>
    </div>
    ${!full && html`<span class="small muted">${when}</span>`}
  </div>`;
}

function estimateText(c) {
  const range = Fmt.isNum(c.capacity_hi) && Fmt.isNum(c.capacity_lo);
  if (range) return "估计容量 " + Fmt.n(c.capacity_lo) + "–" + Fmt.n(c.capacity_hi) + " 点";
  if (Fmt.isNum(c.capacity_credits)) return "估计容量 ≈ " + Fmt.n(c.capacity_credits) + " 点";
  return Fmt.isNum(c.capacity_lo) ? "容量至少 " + Fmt.n(c.capacity_lo) + " 点" : "容量估算中";
}

function AccountRow({a, hist, q, rc, onOpen, active, historyError}) {
  const [menu, show] = useState(null);
  const [label, tone] = STATUS[a.status];
  const u = a.usage_24h;
  const credits = rc?.reset_credits;
  const click = e => {
    if (e.target.closest("button,dialog")) return;
    e.currentTarget.focus({preventScroll: true});
    onOpen();
  };
  return html`<article class=${cx("acct", active && "active")} aria-label=${"订阅 " + a.id} data-account=${a.id} tabindex="0"
    onClick=${click} onKeyDown=${e => e.target === e.currentTarget && e.key === "Enter" && click(e)}>
    <div class="row identity"><i class=${cx("dot", tone)} title=${label} />
      <div class="stack-s grow"><b class="trunc" title=${a.email || a.id}>${a.email || a.id}</b>
        <span class="muted small trunc">${a.id}${a.plan && " · " + a.plan}
          ${a.status !== "normal" && html` <span class=${"t-" + tone}>${label} ${a.cooling_until_ms && Fmt.rel(a.cooling_until_ms)}</span>`}</span>
        ${a.model_cooldowns?.length > 0 && html`<span class="t-warn small trunc">部分模型冷却中</span>`}</div>
    </div>
    <${Slot} slot=${a.quota_slots.short} label="5h" /><${Slot} slot=${a.quota_slots.long} label="7d" />
    <div class="history-cell muted small">${historyError ? "历史不可用" : html`<${Steps} hist=${hist} />`}</div>
    <div class="small num daily">${u ? html`<span>${Fmt.exact(u.requests)} 次</span>
      <span class="muted">${Fmt.n(tokens(u))} Token</span>${u.errors > 0 && html`<span class="t-err">${u.errors} 错误</span>`}` : "无请求"}</div>
    <div class=${cx("row card-count", soon(credits?.nearest_expires_at) && "t-warn")} title="可用重置卡">
      ${credits?.nearest_expires_at && html`<${Icon} name="clock" />`}<b>${Fmt.exact(credits?.available_count)}</b></div>
    <${Btn} kind="ghost" cls="actions" icon="dots" aria-label=${"操作 " + a.id} onClick=${e => show(e.currentTarget)} />
    ${menu && html`<${Layer} title="订阅操作" cls="action-menu" kind="popup" anchor=${menu} onClose=${() => show(null)}>
      ${[["状态与额度", "status"], ["周期历史", "cycles"], ["重置卡", "credits"], ["调度与维护", "schedule"]].map(([name, id]) =>
        html`<button class="menu-item" onClick=${() => {
          show(null);
          onOpen();
          requestAnimationFrame(() => document.getElementById("acct-" + id)?.scrollIntoView());
        }}>${name}</button>`)}
    </${Layer}>`}
  </article>`;
}

const soon = time => time && Date.parse(time) - Date.now() < 864e5;
const capacity = c => c.capacity_credits ?? c.capacity_lo;

// One physical window per sparkline. Prefer the series with the most observed cycles.
function Steps({hist}) {
  const groups = ["primary", "secondary"].map(w => (hist?.cycles || []).filter(c => c.window === w && Fmt.isNum(capacity(c))));
  const list = groups.sort((a, b) => b.length - a.length)[0].sort((a, b) => a.started_ms - b.started_ms);
  if (!list.length) return "暂无记录";
  const time = t => Math.max(0, (t - hist.from_ms) / (hist.to_ms - hist.from_ms)) * 180;
  const max = Math.max(1, ...list.map(capacity));
  let d = "", bridge = "", dots = [], end, lastY;
  for (const c of list) {
    const x = time(c.started_ms), y = 26 - capacity(c) / max * 21;
    if (end != null && x - end >= 1) bridge += "M" + end + " " + lastY + "H" + x + "V" + y;
    lastY = y;
    d += (end != null && Math.abs(end - x) < 1 ? "L" : "M") + x + " " + y;
    end = time(c.open ? hist.to_ms : c.ended_ms);
    d += "H" + end;
    if (!c.open) dots.push(html`<circle cx=${end} cy=${y} r="2.5" />`);
  }
  return html`<svg class="steps" role="img" aria-label="30 天周期容量" viewBox="0 0 180 30">
    <path d=${bridge} stroke="var(--accent)" stroke-dasharray="3 2" fill="none" />
    <path d="M0 26H180" stroke="var(--line)" /><path d=${d} stroke="var(--accent-solid)" stroke-width="1.5" fill="none" />
    <g stroke="var(--fg-2)" fill="var(--surface)" stroke-width="1.5">${dots}</g></svg>`;
}

function History({hist, q, history}) {
  const [selected, select] = useState("");
  const [expanded, expand] = useState(null);
  if (history.error) return html`<${Failed} error=${history.error} onRetry=${history.reload} />`;
  if (!history.data) return html`<${Skeleton} />`;
  const cycles = hist?.cycles || [];
  const windows = ["primary", "secondary"].filter(w => cycles.some(c => c.window === w));
  windows.sort((a, b) => (q?.[b]?.window_minutes || 0) - (q?.[a]?.window_minutes || 0));
  if (!windows.length) return html`<${Empty} title="没有周期记录" />`;
  const w = windows.includes(selected) ? selected : windows[0];
  const list = cycles.filter(c => c.window === w).sort((a, b) => b.started_ms - a.started_ms);
  const max = Math.max(1, ...list.flatMap(c => [c.capacity_hi, capacity(c), c.credits_used]));
  const step = 10 ** Math.floor(Math.log10(max / 3));
  const top = Math.ceil(max / (step * 3)) * step * 3;
  const pct = v => Fmt.pct(v / top, 2);
  const size = v => ({width: pct(v)});
  return html`<div class="stack">
    <div class="row"><h3 class="grow">配额周期 · 30 天</h3>
      <${Seg} label="周期窗口" value=${w} onChange=${select} options=${windows.map(value => ({
        value, label: q?.[value]?.window_minutes ? winLabel(q[value].window_minutes) : value === "primary" ? "主窗口" : "副窗口",
      }))} /></div>
    <div role="group" aria-label="周期历史">
      ${list.map(c => {
        const id = w + c.started_ms;
        const end = c.open ? c.cycle_reset_at && c.cycle_reset_at * 1000 : c.ended_ms;
        const lower = capacity(c);
        return html`<div class="cycle">
          <button aria-expanded=${String(id === expanded)} onClick=${() => expand(expanded === id ? null : id)}>
            <span>${Fmt.day(c.started_ms)} → ${Fmt.day(end)}
              <span class="small muted">${c.open ? "进行中" : CLOSE_KIND[c.close_kind] || c.close_kind}</span></span>
            <span class="bullet">
              ${Fmt.isNum(lower) ? html`<i class=${cx("estimate-bar", c.capacity_credits == null && "lower")} style=${size(lower)} />` :
                html`<i class="unknown" />`}
              ${Fmt.isNum(c.capacity_hi) && Fmt.isNum(c.capacity_lo) && html`<i class="interval" style=${{left: pct(c.capacity_lo),
                width: pct(c.capacity_hi - c.capacity_lo)}} />`}
              ${Fmt.isNum(c.credits_used) && html`<i class="used" style=${size(c.credits_used)} />`}
            </span>
            <span class="num"><b>${Fmt.n(c.credits_used)}</b> / ${c.capacity_credits == null && lower != null ? "≥" : ""}${Fmt.n(lower)}
              <span class="small muted">${Fmt.usd(c.api_cost_usd)}</span></span>
          </button>
          ${id === expanded && html`<${KV} rows=${[
            ["周期", Fmt.time(c.started_ms) + " – " + Fmt.time(end)], ["请求", Fmt.exact(c.requests)],
            ["已用点数", Fmt.n(c.credits_used)], ["容量", estimateText(c)], ["API 价值", Fmt.usd(c.api_cost_usd)],
            ["快照", Fmt.exact(c.snapshots) + (c.coverage_gap ? " · 采样有缺口" : "")],
            Fmt.isNum(c.over_credits) && ["加购点数", Fmt.n(c.over_credits)],
          ]} />`}</div>`;
      })}
      <div class="axis muted small">${[0, 1, 2, 3].map(i => html`<span>${Fmt.n(i * top / 3)}</span>`)}</div>
    </div>
    <div class="toolbar muted small"><span class="legend-key sw-s1" />估计容量 <i class="legend-key interval" />估计范围
      <i class="legend-key used" />已用点数 · ≥ 仅有下限</div>
  </div>`;
}


function AccountDetail({a, rc, q, hist, write, meta, history, reload, onClose, refreshCards, busyCards}) {
  const [label, tone] = STATUS[a.status] || [a.status, ""];
  const u = a.usage_24h;
  const credits = rc && rc.reset_credits;
  // null until the first listing succeeds (cache is empty after a restart), unlike a real 0.
  const available = credits && Fmt.isNum(credits.available_count) ? credits.available_count : null;
  const [act, busy] = useAction(async fn => {
    await fn();
    reload();
  });
  const refresh = () => act(async () => {
    const r = await Api.send("POST", `/admin/v1/accounts/${enc(a.id)}/quota-refresh`);
    if (r.ok) toast("额度已刷新");
    else toast("刷新额度失败：" + ((r.error && r.error.message) || "未知错误"), "err");
  });
  const consume = () => act(async () => {
    if (!(await ask({title: "使用重置卡？", body: `将为 ${a.email || a.id} 使用最早到期的一张重置卡，立即重置额度窗口。`, ok: "使用"}))) return;
    const r = await Api.send("POST", `/admin/v1/accounts/${enc(a.id)}/reset-credits/consume`, {confirm: a.id});
    const [text, kind] = Object.hasOwn(CONSUME, r?.code) ? CONSUME[r.code] : ["未能确认用卡结果，请手动核对额度", "err"];
    toast(text, kind);
  });
  const toggle = (path, on, what) => act(async () => {
    await Api.send("POST", `/admin/v1/accounts/${enc(a.id)}/${path}`, {enabled: on});
    toast(what + (on ? "已开启" : "已关闭"));
  });
  const remove = () => act(async () => {
    if (!(await ask({title: "删除订阅？", body: "会删除订阅文件，正在使用该订阅的会话将换到其他订阅。", ok: "删除", danger: true, confirmText: a.id}))) return;
    await Api.send("DELETE", "/admin/v1/accounts/" + enc(a.id), {confirm: a.id});
    toast("已删除 " + a.id);
    onClose();
  });
  const clearCool = () => act(async () => {
    const r = await Api.send("POST", `/admin/v1/accounts/${enc(a.id)}/clear-cooldown`);
    toast(r.cleared ? "已清除冷却" : "该订阅没有冷却");
  });
  const purchased = q?.credits;
  const cost = purchased?.unlimited ? "不限" : !purchased ? "—" : purchased.has_credits ? Fmt.n(purchased.balance) : "没有";
  return html`<${Layer} kind="drawer" cls="account-detail" title=${a.email || a.id} onClose=${onClose}>
    <div class="section row mono muted">${a.id} ${a.plan && html`<${Tag} tone="outline">${a.plan}</${Tag}>`}</div>
    <section class="section stack" id="acct-status">
      <${KV} rows=${[
        ["状态", html`<${Tag} tone=${tone}><i class=${cx("dot", tone)} />${label}</${Tag}> ${a.cooling_reason}`],
        ["近 24h", u ? html`<a class="link" href=${rqHref({range: "24h", from: null}, {account: a.id})}>
          ${Fmt.exact(u.requests)} 次 · ${Fmt.n(tokens(u))} Token · ${Fmt.usd(u.cost_usd)} · ${u.errors} 错误 ›</a>` : "无请求"],
        a.overload_24h?.overloaded > 0 && ["过载", a.overload_24h.overloaded + " / " + a.overload_24h.attempts + " 次尝试"],
      ]} />
      ${a.model_cooldowns.filter(m => m.model).map(m => html`<div class="t-warn">${m.model} 冷却 · ${Fmt.rel(m.until_ms)}恢复</div>`)}
      ${(a.status === "cooling" || a.model_cooldowns.length > 0) && html`<div><${Btn} size="sm" busy=${busy} onClick=${clearCool}>清除冷却</${Btn}></div>`}
    </section>
    <section class="section stack">
      <div class="row"><h3 class="grow">订阅额度</h3><${Btn} size="sm" icon="refresh" busy=${busy} onClick=${refresh}>刷新额度</${Btn}></div>
      <div class="split">${[a.quota_slots.short, a.quota_slots.long].filter(Boolean).map(slot => html`<${Slot} slot=${slot} full />`)}</div>
      ${!q && !a.quota_slots.short && !a.quota_slots.long && html`<span class="muted">还没有额度观测</span>`}
      <${KV} rows=${[["加购点数", cost], ["读取", q && Fmt.rel(q.observed_at_ms) + " · " + (q.observed_by || "—")]]} />
    </section>
    ${a.cycle_share && html`<section class="section stack"><div class="row"><h3 class="grow">本周期按用户</h3>
        <a class="link small" href="/ui/accounts?tab=keys">全部用户 ›</a></div>
      ${a.cycle_share.keys.map(k => html`<div class="row"><span class="trunc grow">${k.label}</span>
        <span class="num">${Fmt.n(k.credits)} 点 · 占订阅额度 ${Fmt.pts(k.used_pct, 1)}</span></div>`)}
    </section>`}
    <section class="section" id="acct-cycles"><${History} hist=${hist} q=${q} history=${history} /></section>
    <section class="section stack" id="acct-credits">
      <div class="row"><h3 class="grow">重置卡</h3>${meta?.is_admin &&
        html`<${Btn} size="sm" busy=${busyCards} onClick=${() => refreshCards(a.id)}>刷新卡</${Btn}>`}</div>
      <div class="row"><span class="grow">${available === null ? "未获取" : available + " 张可用"}</span>
        ${meta?.can_consume && available > 0 && html`<${Btn} size="sm" busy=${busy} onClick=${consume}>使用重置卡</${Btn}>`}</div>
      ${credits?.error && html`<span class="t-err">${readableError(credits.error)}</span>`}
      ${(credits?.credits || []).filter(c => c.status === "available").sort((a, b) =>
        (Date.parse(a.expires_at) || Infinity) - (Date.parse(b.expires_at) || Infinity)).map(c => html`
        <div class=${cx("row banner", soon(c.expires_at) && "warn")}>
          <${Icon} name="clock" /><span class="grow">${c.title || "重置卡"}</span>
          <span>${c.expires_at ? Fmt.time(Date.parse(c.expires_at)) + " 到期" : "无到期时间"}</span></div>`)}
      ${rc && meta?.auto_available && html`<${Switch} label="快到期时自动使用" disabled=${!write} checked=${rc.auto} busy=${busy}
        onChange=${on => toggle("reset-credits/auto", on, "自动使用重置卡")} />
        <${Switch} label="自动刷新额度" disabled=${!write} checked=${rc.quota_auto} busy=${busy}
          onChange=${on => toggle("quota-refresh/auto", on, "自动刷新额度")} />`}
      ${rc?.auto && rc.auto_next_ms && html`<span class="muted">下次自动使用 ${Fmt.rel(rc.auto_next_ms)}</span>`}
    </section>
    <${Schedule} a=${a} write=${write} reload=${reload} />
    <section class="section stack"><h3>维护与危险操作</h3><div class="row">
      <span class="grow muted">删除后，使用该订阅的会话将切换到其他订阅。</span>
      <${Btn} cls="t-err" icon="trash" disabled=${!write || busy} onClick=${remove}>删除订阅</${Btn}>
    </div></section>
  </${Layer}>`;
}

function Schedule({a, write, reload}) {
  const [v, set] = useState({weight: a.weight, priority: a.priority, disabled: a.disabled});
  const num = k => e => set({...v, [k]: e.currentTarget.value});
  const patch = {};
  for (const k of Object.keys(v)) {
    const value = k === "disabled" ? v[k] : Number(v[k]);
    if (value !== a[k]) patch[k] = value;
  }
  const [save, busy] = useAction(async () => {
    await Api.send("PATCH", "/admin/v1/accounts/" + enc(a.id), patch);
    toast("调度已保存");
    reload();
  }, "保存");
  return html`<form class="section stack" id="acct-schedule" onSubmit=${e => { e.preventDefault(); save(); }}>
    <div class="row"><h3 class="grow">调度</h3>
      <${Switch} label="启用订阅" disabled=${!write} checked=${!v.disabled} onChange=${on => set({...v, disabled: !on})} /></div>
    <div class="split">${[["weight", "权重", "0 不参与加权轮询"], ["priority", "优先级", "数值大的订阅优先"]].map(([k, label, help]) =>
      html`<${Field} label=${label} help=${help}><input class="input" type="number" required disabled=${!write}
        min=${k === "weight" ? 0 : null} step="1" value=${v[k]} onInput=${num(k)} /></${Field}>`)}</div>
    <div><${Btn} type="submit" kind="primary" busy=${busy} disabled=${!write || !Object.keys(patch).length}>保存调度</${Btn}></div>
  </form>`;
}

function AddAccount({onClose, reload}) {
  const [mode, choose] = useState("");
  const [text, setText] = useState("");
  const [result, setResult] = useState(null);
  const [paste, busy] = useAction(async () => {
    let doc;
    try {
      doc = JSON.parse(text);
    } catch (_) {
      throw new Error("不是有效的 JSON");
    }
    const dry = await Api.send("POST", "/admin/v1/accounts/import", {auth_json: doc, dry_run: true});
    if (dry.exists && !(await ask({title: "替换已有订阅的令牌？", body: `订阅 ${dry.account} 已存在，导入会替换它的令牌。`, ok: "替换", danger: true}))) return;
    const r = await Api.send("POST", "/admin/v1/accounts/import", {auth_json: doc});
    toast("已导入 " + r.account);
    reload();
    onClose();
  }, "导入");
  const [upload, busyUp] = useAction(async files => {
    const list = await Promise.all(Array.from(files).map(async f => ({name: f.name, content: await f.text()})));
    if (!list.length) return;
    const r = await Api.send("POST", "/admin/v1/accounts/import-files", {files: list});
    setResult(r);
    reload();
  }, "上传");
  if (!mode) return html`<${Layer} kind="add" title="添加订阅" onClose=${onClose}>
    <div class="stack">${[["paste", "copy", "粘贴 auth.json", "检查订阅信息，确认后替换已有凭据"],
      ["upload", "file", "批量导入文件", "支持 Codex 与 CPA 文件，跳过已有订阅"]].map(([k, icon, title, sub]) =>
      html`<button class="row card method" onClick=${() => choose(k)}>
        <${Icon} name=${icon} /><span class="stack-s grow"><b>${title}</b><span class="muted small">${sub}</span></span>
        <${Icon} name="chevron-right" /></button>`)}</div>
  </${Layer}>`;
  return html`<${Layer} kind="add" title="添加订阅" onClose=${onClose} foot=${html`<${Btn} onClick=${() => choose("")}>上一步</${Btn}>
      ${mode === "paste" && html`<${Btn} kind="primary" busy=${busy} disabled=${!text.trim()} onClick=${paste}>导入粘贴内容</${Btn}>`}`}>
    <div class="stack">
      ${mode === "upload" ? html`<${Field} label="上传订阅文件" help="Codex 的 auth.json 或 CPA 订阅文件，可多选；已存在的订阅保持不变">
        <span class="btn file-picker"><${Icon} name="file" />${busyUp ? "正在导入…" : "选择一个或多个 JSON 文件"}
          <input type="file" aria-label="上传订阅文件" accept=".json,application/json" multiple disabled=${busyUp}
            onChange=${e => {
              upload(e.currentTarget.files);
              e.currentTarget.value = "";
            }} /></span></${Field}>
      ${result && html`<div class="banner ok">新增 ${result.added} · 已存在 ${result.exists} · 跳过 ${result.skipped}
        ${result.results.filter(r => r.status === "skipped").map(r => html`<div class="small" key=${r.name}><code>${r.name}</code>：${r.reason}</div>`)}</div>`}
      ` : html`<${Field} label="粘贴 auth.json 内容"><textarea class="input mono" rows="6" spellcheck="false" value=${text}
        onInput=${e => setText(e.currentTarget.value)} /></${Field}>`}
    </div></${Layer}>`;
}

// ---------- users (API keys) ----------
const POOL_ICON = {lock: ["lock", "err", "份额已封顶"], alert: ["alert", "warn", "部分订阅受限"], clock: ["clock", "", "有订阅暂不可用"]};
function poolText(p) {
  switch (p.kind) {
    case "unlimited":
      return "不限份额";
    case "none":
      return "没有可用订阅";
    case "zero_budget":
      return "预算为 0";
    case "open":
      return p.open + " 个订阅尚无当前周期";
    case "unknown":
      return p.range ? "已用 " + Fmt.pct(p.range[0], 0) + "–" + Fmt.pct(p.range[1], 0) : "未知";
    default:
      return "已用 " + Fmt.pct(p.ratio, 0) + (Fmt.isNum(p.reachable) ? " · 最多可达 " + Fmt.pct(p.reachable, 0) : p.reach ?
        " · 可达 " + Fmt.pct(p.reach[0], 0) + "–" + Fmt.pct(p.reach[1], 0) : "") + (p.weighted ? "（按点数加权）" : "");
  }
}

function Users({accounts}) {
  const st = useFetch(signal => Api.get("/admin/v1/keys/status", {signal}), []);
  const cfg = useFetch(signal => Api.get("/admin/v1/config", {signal}), []);
  const sum = useFetch(signal => {
    const to = Date.now();
    return Api.get("/usage/v1/summary" + Api.qs({from: to - 864e5, to, group: "key", exclude_prewarm: 1}), {signal});
  }, []);
  const [filter, search] = useState("");
  const [open, setOpen] = useState(null);
  const [share, setShare] = useState(null);
  const [adding, setAdding] = useState(false);
  const [made, setMade] = useState(null);
  const reload = () => {
    st.reload();
    cfg.reload();
  };
  if (st.error && !st.data) return html`<${Failed} error=${st.error} onRetry=${reload} />`;
  if (!st.data) return html`<${Skeleton} rows=${5} />`;
  const c = cfg.data;
  const write = !!(c && c.write_enabled);
  const usage = new Map((sum.data ? sum.data.summary.groups : []).map(g => [g.group.key, g]));
  const remove = async k => {
    if (!(await ask({title: "删除 API Key？", body: `使用「${k.label}」的客户端将立即无法访问。`, ok: "删除", danger: true, confirmText: k.label}))) return;
    try {
      await Api.send("DELETE", "/admin/v1/config/keys/" + enc(k.label), {}, {ifMatch: c.version});
      toast("已删除 " + k.label);
    } catch (e) {
      fail(e, "删除");
    }
    reload();
  };
  const keys = st.data.keys;
  const capped = keys.filter(k => k.quota_share_percent != null).length;
  const filtered = keys.filter(k => [k.label, k.admin ? "管理员" : "", k.quota_share_percent ?? "不限"].join(" ").includes(filter.trim()));
  const detail = keys.find(k => k.label === open);
  const value = (k, field) => sum.data ? usage.get(k.label)?.[field] ?? 0 : null;
  const requests = (k, cap) => rqHref({range: "24h", from: null}, {...Scope.pick("key", k.label), error: cap ? "key_account_cap" : null});
  const count = (k, cap) => {
    const n = value(k, cap ? "key_cap_count" : "count");
    return n ? html`<a class=${cx("link", cap && "t-err")} href=${requests(k, cap)}>${Fmt.exact(n)}</a>` : Fmt.exact(n);
  };
  const edit = k => html`<${Btn} cls="share-edit" size="sm" kind="ghost" disabled=${!write} aria-label=${"编辑份额 " + k.label}
    onClick=${e => setShare({k, anchor: e.currentTarget, version: c.version})}>
    ${k.quota_share_percent == null ? "∞" : k.quota_share_percent + "%"}<${Icon} name="edit" /></${Btn}>`;
  const cols = [
    {label: "用户", cls: "key-name", render: k => html`<div class="row"><b class="trunc" title=${k.label}>${k.label}</b>
      ${k.admin && html`<span class="dot admin" title="管理员" />`}
      ${c?.current_key_label === k.label && html`<span class="dot ok" title="当前登录" />`}</div>`},
    {label: "份额上限", cls: "key-budget", render: edit},
    {label: "本周期已用", cls: "key-pool", render: k => html`<${ShareMeter} p=${k.pool_share} />`},
    {label: "24h 点数", num: true, cls: "key-points day-first", render: k => Fmt.n(usage.get(k.label)?.credits)},
    {label: "24h 请求", num: true, cls: "key-total", render: k => count(k)},
    {label: "24h 失败", num: true, cls: "key-fail", render: k => Fmt.exact(value(k, "failures"))},
    {label: "24h 拦截", num: true, cls: "key-cap", render: k => count(k, true)},
    {label: "", cls: "key-remove", render: k => html`<${Btn} size="sm" kind="ghost" icon="trash" aria-label=${"删除 " + k.label}
      title=${c?.current_key_label === k.label ? "不能删除当前登录的 Key" : "删除"}
      disabled=${!write || c?.current_key_label === k.label} onClick=${() => remove(k)} />`},
  ];
  return html`<div class="page users">
    <section class="card tint summary" aria-label="用户概况">
      <span class="row nowrap"><span><b class="kpi-v num">${keys.length}</b> 个用户</span>
        <${Info} title="用户" label="用户份额与拦截口径">
          <${KV} rows=${[["设有份额", capped + " 个"], ["不限份额", keys.length - capped + " 个"],
            ["近 24h 超额拦截", Fmt.exact(sum.data?.summary.total.key_cap_count) + " 次"]]} />
          <p class="small">份额按各订阅当前长周期快照计算；24h 列不含预热。</p>
        </${Info}>
        ${!write && html`<${Tag} tone="outline">只读</${Tag}>`}</span>
      <span class="grow" />
      <${Btn} kind="primary" icon="plus" disabled=${!write} onClick=${() => setAdding(true)}>新增 API Key</${Btn}>
    </section>
    ${[cfg, st, sum].map(f => f.error && html`<${Failed} error=${f.error} onRetry=${f.reload} />`)}
    ${made && html`<div class="banner ok" role="alert"><div class="grow">已创建「${made.label}」，Key 只显示这一次：<code class="wrap-any">${made.key}</code></div>
      <${CopyBtn} text=${made.key} label="复制 Key" /><${Btn} size="sm" kind="ghost" icon="x" aria-label="关闭" onClick=${() => setMade(null)} /></div>`}
    <section class="card flush">
      <div class="table-tools row"><${FilterInput} label="搜索用户" value=${filter} onChange=${search} />
        <span class="grow" /><span class="toolbar small muted pool-legend">
          <i class="legend-key sw-s1" />本人已用 <i class="limit" />可达上限 <i class="legend-key hatched" />暂不可达</span></div>
      <${Table} label="用户份额" cols=${cols} rows=${filtered} rowKey=${k => k.label} active=${open} onRow=${k => setOpen(k.label)}
        empty=${html`<${Empty} title="没有匹配的用户" />`} />
    </section>
    ${detail && html`<${Layer} kind="drawer" cls="key-detail" title=${detail.label} onClose=${() => setOpen(null)}>
      <section class="section stack"><h3>份额</h3>
        <div class="row">上限 ${edit(detail)}${detail.admin && html`<${Tag}>管理员</${Tag}>`}</div>
        <${ShareMeter} p=${detail.pool_share} verbose />
      </section>
      <${KeyAccounts} k=${detail} accounts=${accounts} />
      <section class="section stack"><h3>近 24h · 不含预热</h3>
        <${KV} rows=${[["请求", count(detail)], ["失败", Fmt.exact(value(detail, "failures"))],
          ["点数", Fmt.n(usage.get(detail.label)?.credits)], ["超额拦截", count(detail, true)]]} />
      </section>
    </${Layer}>`}
    ${share && html`<${ShareEdit} ...${share} onClose=${() => setShare(null)} reload=${reload} />`}
    ${adding && html`<${NewKey} version=${c?.version} onClose=${() => setAdding(false)} onMade=${r => {
      setMade(r);
      reload();
    }} />`}
  </div>`;
}

// Pool fractions are computed by the server. Unknown intervals are not point estimates.
function ShareMeter({p, verbose}) {
  const icon = POOL_ICON[p.icon];
  const has = Fmt.isNum(p.ratio), bound = Fmt.isNum(p.reachable);
  const info = poolText(p);
  const used = p.ratio < 1 && p.ratio >= .9995 ? "<100%" : Fmt.pct(p.ratio, 1);
  return html`<div class="stack-s">
    <div class="row" title=${info}>
      ${p.kind !== "unlimited" && html`<div class=${cx("share-track grow", !has && "missing")} role="img" aria-label=${info}>
        ${has && html`<i class="solid" style=${{width: p.ratio * 100 + "%"}} />`}
        ${bound && html`<i class="unreachable hatched" style=${{left: p.reachable * 100 + "%"}} />`}
      </div>`}
      <span class="num small">${p.kind === "unknown" && p.range ? info : used}</span>
      ${icon && html`<span class=${"t-" + icon[1]} title=${icon[2]}><${Icon} name=${icon[0]} /></span>`}
    </div>
    ${verbose && html`<span class="muted small">${info} · 可用 ${p.available} / ${p.n} · 暂不可用 ${p.temp} · 封顶 ${p.out}</span>`}
  </div>`;
}

function KeyAccounts({k, accounts}) {
  return html`<section class="section stack"><h3>各订阅本周期</h3>
    ${!k.accounts.length && html`<${Empty} title="没有可路由的订阅" />`}
    ${k.accounts.map(r => {
      const state = r.available ? ["可用", "ok"] : r.spent ? ["份额用尽", "err"] : r.full ? ["窗口已满", "warn"] :
        r.temp ? ["暂不可用", "warn"] : ["不可用", ""];
      const email = accounts.find(a => a.id === r.account)?.email || r.account;
      return html`<div class="card stack-s">
        <div class="row"><b class="grow trunc" title=${email}>${email}</b><${Tag} tone=${state[1]}>${state[0]}</${Tag}></div>
        ${r.current == null ? html`<span class="muted">尚无当前周期</span>` : html`
          <div class="row"><div class="share-track grow"><i class="solid" style=${{width: r.used + "%"}} />
            ${Fmt.isNum(r.budget) && html`<i class="limit" style=${{left: r.budget + "%"}} />`}</div>${Fmt.pts(r.used, 1)}</div>
          <span class="small muted">预算 ${r.budget == null ? "不限" : Fmt.pts(r.budget, 1)} · 订阅已用 ${Fmt.pts(r.current)}
            · ${Fmt.time(r.resets_at_ms)} 重置</span>`}
      </div>`;
    })}
  </section>`;
}

function ShareEdit({k, anchor, version, onClose, reload}) {
  const [v, set] = useState(k.quota_share_percent ? String(k.quota_share_percent) : "");
  const n = v.trim() === "" ? null : Number(v);
  const bad = n !== null && !(Number.isInteger(n) && n >= 1 && n <= 100);
  const [save, busy] = useAction(async () => {
    await Api.send("PUT", "/admin/v1/config/keys/" + enc(k.label), {quota_share_percent: n}, {ifMatch: version});
    toast("份额已保存");
    onClose();
    reload();
  }, "保存份额");
  return html`<${Layer} kind="popup" anchor=${anchor} title=${"份额 · " + k.label} onClose=${onClose} foot=${html`<${Btn} onClick=${onClose}>取消</${Btn}>
      <${Btn} kind="primary" busy=${busy} disabled=${bad || n === k.quota_share_percent} onClick=${save}>保存</${Btn}>`}>
    <${Field} label="每个订阅可用的百分比" help="1–100，留空为不限。按各订阅长周期计算，修改后本周期已用量仍计入新上限。"
      error=${bad ? "请输入 1 到 100 的整数，或留空" : null}>
      <input class="input" inputmode="numeric" value=${v} onInput=${e => set(e.currentTarget.value)} data-autofocus /></${Field}>
    <div class="share-preview stack">
      <${ShareMeter} p=${k.pool_share} verbose />
    </div>
  </${Layer}>`;
}

function NewKey({version, onClose, onMade}) {
  const [label, setLabel] = useState("");
  const [share, setShare] = useState("");
  const n = share.trim() === "" ? null : Number(share);
  const badShare = n !== null && !(Number.isInteger(n) && n >= 1 && n <= 100);
  const badLabel = label && ([".", ".."].includes(label) || !/^[\p{L}\p{N}_.@-]{1,64}$/u.test(label));
  const [save, busy] = useAction(async () => {
    const r = await Api.send("POST", "/admin/v1/config/keys", {label: label.trim(), quota_share_percent: n}, {ifMatch: version});
    onMade(r);
    onClose();
  }, "新增 API Key");
  return html`<${Layer} kind="add" title="新增 API Key" onClose=${onClose} foot=${html`<${Btn} onClick=${onClose}>取消</${Btn}>
      <${Btn} kind="primary" busy=${busy} disabled=${!label.trim() || badLabel || badShare} onClick=${save}>生成</${Btn}>`}>
    <div class="stack">
      <${Field} label="名称" help="1–64 个字母、数字或 - _ . @" error=${badLabel ? "名称格式不对" : null}>
        <input class="input" value=${label} onInput=${e => setLabel(e.currentTarget.value)} data-autofocus spellcheck="false" /></${Field}>
      <${Field} label="份额（%）" help="1–100；留空 = 不限" error=${badShare ? "请输入 1 到 100 的整数，或留空" : null}>
        <input class="input" inputmode="numeric" value=${share} onInput=${e => setShare(e.currentTarget.value)} /></${Field}>
    </div></${Layer}>`;
}
