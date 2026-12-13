"use strict";
// Subscriptions and users (/ui/accounts, tabs 订阅 | 用户份额; /ui/keys redirects to ?tab=keys).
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

function Accounts({route}) {
  const tab = route.query.get("tab") === "keys" ? "keys" : "accounts";
  return html`<div class="page">
    <${Tabs} label="订阅与用户" value=${tab} onChange=${v => Router.setQuery({tab: v === "keys" ? "keys" : null}, {replace: true})}
      options=${[{value: "accounts", label: "订阅"}, {value: "keys", label: "用户份额"}]} />
    ${tab === "keys" ? html`<${Users} />` : html`<${Subscriptions} />`}
  </div>`;
}

// ---------- subscriptions ----------
function Subscriptions() {
  const acc = useFetch(signal => Api.get("/admin/v1/accounts", {signal}), []);
  const rc = useFetch(signal => Api.get("/usage/v1/reset-credits", {signal}).catch(e => ({error: e.message, accounts: []})), []);
  const [hist, setHist] = useState(null);
  const [edit, setEdit] = useState(null);
  const [adding, setAdding] = useState(false);
  const reload = () => {
    acc.reload();
    rc.reload();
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
  const [refreshCards, busyCards] = useAction(async () => {
    rc.replace(await Api.send("POST", "/usage/v1/reset-credits/refresh", {}));
    toast("重置卡已刷新");
  }, "刷新重置卡");
  if (acc.error && !acc.data) return html`<${Failed} error=${acc.error} onRetry=${reload} />`;
  if (!acc.data) return html`<${Skeleton} rows=${6} />`;
  const d = acc.data;
  const cards = new Map((rc.data ? rc.data.accounts : []).map(a => [a.account, a]));
  const skipped = (d.auth_files && d.auth_files.skipped) || [];
  return html`<div class="stack">
    <div class="toolbar">
      <span class="muted small">策略 <code>${d.strategy}</code> · ${d.accounts.length} 个订阅${!d.write_enabled ? " · 只读（allow_config_write = false）" : ""}</span>
      <span class="grow" />
      <${Btn} size="sm" icon="refresh" busy=${busyAll} onClick=${refreshAll}>刷新全部额度</${Btn}>
      ${rc.data && rc.data.is_admin && html`<${Btn} size="sm" busy=${busyCards} onClick=${refreshCards}>刷新重置卡</${Btn}>`}
      <${Btn} size="sm" busy=${busyScan} onClick=${rescan}>重新扫描目录</${Btn}>
      <${Btn} size="sm" kind="primary" icon="plus" disabled=${!d.write_enabled} onClick=${() => setAdding(true)}>添加订阅</${Btn}>
    </div>
    ${skipped.length > 0 && html`<div class="banner warn"><${Icon} name="alert" /><div>${skipped.length} 个文件未加载：
      ${skipped.map(s => html`<code key=${s.name || s.file}>${s.name || s.file}</code> `)}（目录 <code>${d.auth_files.dir}</code>）</div></div>`}
    ${rc.data && rc.data.error && html`<div class="banner warn">重置卡状态不可用：${rc.data.error}</div>`}
    ${!d.accounts.length ? html`<${Empty} title="还没有订阅">添加 Codex 的 auth.json 或 CPA 订阅文件。</${Empty}>` :
      html`<div class="acct-grid">${d.accounts.map(a => html`<${AccountCard} key=${a.id} a=${a} rc=${cards.get(a.id)} meta=${rc.data}
        write=${d.write_enabled} reload=${reload} onHistory=${() => setHist(a)} onEdit=${() => setEdit(a)} />`)}</div>`}
    ${hist && html`<${History} a=${hist} onClose=${() => setHist(null)} />`}
    ${edit && html`<${EditAccount} a=${edit} onClose=${() => setEdit(null)} reload=${reload} />`}
    ${adding && html`<${AddAccount} onClose=${() => setAdding(false)} reload=${reload} />`}
  </div>`;
}

function Slot({slot, name}) {
  if (!slot) return null;
  const left = slot.remaining_pct / 100;
  const est = slot.estimate && slot.estimate.status === "ok" ? slot.estimate : null;
  return html`<div class="slot">
    <${Meter} label=${winLabel(slot.window_minutes) || name} value=${left} tone=${left < 0.05 ? "err" : left < 0.2 ? "warn" : ""}
      text=${"剩 " + Fmt.pct(left, 0)} />
    <div class="slot-s muted small">${slot.expired ? "已过重置时间，等待刷新" : slot.resets_at_ms ? Fmt.rel(slot.resets_at_ms) + "重置" : ""}
      ${est && Fmt.isNum(est.remaining_credits) && html` · 约剩 ${Fmt.n(est.remaining_credits)} / ${Fmt.n(est.capacity_credits)} 点`}</div>
  </div>`;
}

function AccountCard({a, rc, meta, write, reload, onHistory, onEdit}) {
  useTick(30000);
  const [label, tone] = STATUS[a.status] || [a.status, ""];
  const u = a.usage_24h;
  const credits = rc && rc.reset_credits;
  // null until the first listing succeeds (cache is empty after a restart), unlike a real 0.
  const available = credits && Fmt.isNum(credits.available_count) ? credits.available_count : null;
  const [act, busy] = useAction(async (what, fn) => {
    await fn();
    reload();
  });
  const refresh = () => act("刷新额度", async () => {
    const r = await Api.send("POST", `/admin/v1/accounts/${enc(a.id)}/quota-refresh`);
    if (r.ok) toast("额度已刷新");
    else toast("刷新额度失败：" + ((r.error && r.error.message) || "未知错误"), "err");
  });
  const consume = () => act("使用重置卡", async () => {
    if (!(await ask({title: "使用重置卡？", body: `将为 ${a.email || a.id} 使用最早到期的一张重置卡，立即重置额度窗口。`, ok: "使用"}))) return;
    const r = await Api.send("POST", `/admin/v1/accounts/${enc(a.id)}/reset-credits/consume`, {confirm: a.id});
    const [text, kind] = CONSUME[r && r.code] || ["使用结果未知：" + JSON.stringify(r), "err"];
    toast(text, kind);
  });
  const toggle = (path, on, what) => act(what, async () => {
    await Api.send("POST", `/admin/v1/accounts/${enc(a.id)}/${path}`, {enabled: on});
    toast(what + (on ? "已开启" : "已关闭"));
  });
  const remove = () => act("删除订阅", async () => {
    if (!(await ask({title: "删除订阅？", body: "会删除订阅文件，正在使用该订阅的会话将换到其他订阅。", ok: "删除", danger: true, confirmText: a.id}))) return;
    await Api.send("DELETE", "/admin/v1/accounts/" + enc(a.id), {confirm: a.id});
    toast("已删除 " + a.id);
  });
  const clearCool = () => act("清除冷却", async () => {
    const r = await Api.send("POST", `/admin/v1/accounts/${enc(a.id)}/clear-cooldown`);
    toast(r.cleared ? "已清除冷却" : "该订阅没有冷却");
  });
  return html`<article class="card acct" aria-label=${"订阅 " + a.id} data-account=${a.id}>
    <header class="acct-h">
      <div class="acct-name"><span class="strong trunc">${a.email || a.id}</span>
        <span class="muted small trunc">${a.id}${a.plan ? " · " + a.plan : ""} · 权重 ${a.weight} · 优先级 ${a.priority}</span></div>
      <${Tag} tone=${tone} title=${a.cooling_reason || null}>${label}${a.status === "cooling" && a.cooling_until_ms ? " · " +
        Fmt.rel(a.cooling_until_ms) + "恢复" : ""}</${Tag}>
    </header>
    <div class="slots"><${Slot} slot=${a.quota_slots.short} name="短窗口" /><${Slot} slot=${a.quota_slots.long} name="长窗口" />
      ${!a.quota_slots.short && !a.quota_slots.long && html`<p class="muted small">还没有额度观测，刷新额度或等它处理请求。</p>`}</div>
    <div class="acct-meta small">
      <span>24 小时：${u ? html`请求 <b class="num">${Fmt.exact(u.requests)}</b> · 失败 <b class="num">${Fmt.exact(u.errors)}</b> ·
        <b class="num">${Fmt.usd(u.cost_usd)}</b>` : "无请求"}</span>
      ${a.overload_24h && a.overload_24h.overloaded > 0 && html`<span class="t-warn">过载 ${a.overload_24h.overloaded} / ${a.overload_24h.attempts} 次尝试</span>`}
      ${(a.model_cooldowns || []).filter(m => m.model).map(m => html`<span key=${m.model} class="tag warn">${m.model} 冷却 · ${Fmt.rel(m.until_ms)}恢复</span>`)}
    </div>
    ${rc && html`<div class="acct-cards small">
      <span>重置卡 ${available === null ? html`<span class="muted" title="点「刷新重置卡」获取">未获取</span>` :
        html`<b class="num">${available}</b> 张`}${credits && credits.nearest_expires_at ? " · 最近 " +
        Fmt.rel(Date.parse(credits.nearest_expires_at)) + "到期" : ""}${credits && credits.error ? html` · <span class="t-err">${credits.error}</span>` : ""}</span>
      ${meta && meta.auto_available && html`<${Switch} label="快到期时自动使用" disabled=${!write} checked=${rc.auto} busy=${busy}
        onChange=${on => toggle("reset-credits/auto", on, "自动使用重置卡")} />
        <${Switch} label="自动刷新额度" disabled=${!write} checked=${rc.quota_auto} busy=${busy} onChange=${on => toggle("quota-refresh/auto", on, "自动刷新额度")} />`}
      ${rc.auto && rc.auto_next_ms && html`<span class="muted">下次自动使用 ${Fmt.rel(rc.auto_next_ms)}</span>`}
    </div>`}
    <footer class="acct-f">
      <${Btn} size="sm" icon="refresh" busy=${busy} onClick=${refresh}>刷新额度</${Btn}>
      ${meta && meta.can_consume && available > 0 && html`<${Btn} size="sm" busy=${busy} onClick=${consume}>使用重置卡</${Btn}>`}
      ${(a.status === "cooling" || (Array.isArray(a.model_cooldowns) && a.model_cooldowns.length > 0)) &&
        html`<${Btn} size="sm" onClick=${clearCool}>清除冷却</${Btn}>`}
      <${Btn} size="sm" kind="ghost" icon="clock" onClick=${onHistory}>周期历史</${Btn}>
      <span class="grow" />
      <${Btn} size="sm" kind="ghost" disabled=${!write} onClick=${onEdit}>编辑</${Btn}>
      <${Btn} size="sm" kind="ghost" icon="trash" disabled=${!write} aria-label=${"删除 " + a.id} title="删除" onClick=${remove} />
    </footer>
  </article>`;
}

function History({a, onClose}) {
  const h = useFetch(signal => Api.get("/usage/v1/quota/history" + Api.qs({account: a.id}), {signal}), [a.id], {noAuto: true});
  const acct = h.data && h.data.accounts[0];
  const cycles = acct ? acct.cycles.slice().sort((x, y) => y.started_ms - x.started_ms) : [];
  const cols = [
    {key: "t", label: "周期", render: c => html`<span class="num">${Fmt.time(c.started_ms)} – ${c.open ? "进行中" : Fmt.time(c.ended_ms)}</span>`},
    {key: "w", label: "窗口", pri: 2, render: c => c.window === "primary" ? "主窗口" : "副窗口"},
    {key: "k", label: "结束方式", render: c => c.open ? html`<${Tag} tone="ok">进行中</${Tag}>` : CLOSE_KIND[c.close_kind] || c.close_kind},
    {key: "u", label: "已用点数", num: true, render: c => Fmt.n(c.credits_used)},
    {key: "cap", label: "估计容量", num: true, pri: 2, render: c => Fmt.n(c.capacity_credits)},
    {key: "cost", label: "API 价值", num: true, pri: 3, render: c => Fmt.usd(c.api_cost_usd)},
    {key: "n", label: "请求", num: true, pri: 3, render: c => Fmt.exact(c.requests)},
  ];
  return html`<${Layer} kind="drawer" wide title=${"周期历史 · " + (a.email || a.id)} onClose=${onClose}>
    ${h.error ? html`<${Failed} error=${h.error} onRetry=${h.reload} />` : !h.data ? html`<${Skeleton} rows=${6} />` :
      html`<p class="muted small">近 30 天 · ${cycles.length} 个周期 · ${acct ? acct.events.length : 0} 次重置事件</p>
      <${Table} label="周期历史" cols=${cols} rows=${cycles} rowKey=${c => c.window + c.id} empty=${html`<${Empty} title="没有周期记录" />`} />`}
  </${Layer}>`;
}

function EditAccount({a, onClose, reload}) {
  const [v, set] = useState({weight: a.weight, priority: a.priority, disabled: a.disabled});
  const [save, busy] = useAction(async () => {
    const patch = {};
    for (const k of ["weight", "priority", "disabled"]) if (v[k] !== a[k]) patch[k] = v[k];
    if (Object.keys(patch).length) await Api.send("PATCH", "/admin/v1/accounts/" + enc(a.id), patch);
    toast("已保存");
    onClose();
    reload();
  }, "保存");
  const num = k => e => set(Object.assign({}, v, {[k]: Number(e.currentTarget.value)}));
  return html`<${Layer} title=${"编辑订阅 · " + a.id} onClose=${onClose} foot=${html`<${Btn} onClick=${onClose}>取消</${Btn}>
      <${Btn} kind="primary" busy=${busy} onClick=${save}>保存</${Btn}>`}>
    <div class="stack">
      <${Field} label="权重" help="加权轮询时按权重比例分配；0 = 不参与加权轮询"><input class="input" type="number" min="0" step="1"
        value=${v.weight} onInput=${num("weight")} data-autofocus /></${Field}>
      <${Field} label="优先级" help="数值大的订阅优先使用"><input class="input" type="number" step="1" value=${v.priority} onInput=${num("priority")} /></${Field}>
      <${Switch} label="停用该订阅" checked=${v.disabled} onChange=${on => set(Object.assign({}, v, {disabled: on}))} />
    </div></${Layer}>`;
}

function AddAccount({onClose, reload}) {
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
  return html`<${Layer} title="添加订阅" onClose=${onClose} foot=${html`<${Btn} onClick=${onClose}>关闭</${Btn}>
      <${Btn} kind="primary" busy=${busy} disabled=${!text.trim()} onClick=${paste}>导入粘贴内容</${Btn}>`}>
    <div class="stack">
      <${Field} label="上传订阅文件" help="Codex 的 auth.json 或 CPA 订阅文件，可多选；已存在的订阅保持不变">
        <input class="input" type="file" accept=".json,application/json" multiple disabled=${busyUp}
          onChange=${e => upload(e.currentTarget.files)} /></${Field}>
      ${result && html`<div class="banner ok">新增 ${result.added} · 已存在 ${result.exists} · 跳过 ${result.skipped}
        ${result.results.filter(r => r.status === "skipped").map(r => html`<div class="small" key=${r.name}><code>${r.name}</code>：${r.reason}</div>`)}</div>`}
      <${Field} label="或粘贴 auth.json 内容"><textarea class="input mono" rows="6" spellcheck="false" value=${text}
        onInput=${e => setText(e.currentTarget.value)} /></${Field}>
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

function Users() {
  const st = useFetch(signal => Api.get("/admin/v1/keys/status", {signal}), []);
  const cfg = useFetch(signal => Api.get("/admin/v1/config", {signal}), []);
  const sum = useFetch(signal => {
    const to = Date.now();
    return Api.get("/usage/v1/summary" + Api.qs({from: to - 864e5, to, group: "key", exclude_prewarm: 1}), {signal});
  }, []);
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
  const cols = [
    {key: "label", label: "用户", render: k => html`<a class="link strong trunc" href=${"/ui/requests?" + new URLSearchParams({key: k.label,
      exact_key: "1"})} title="查看该用户的请求">${k.label}</a>${k.admin && html` <${Tag} tone="info">管理员</${Tag}>`}
      ${c && c.current_key_label === k.label && html` <${Tag}>当前</${Tag}>`}`},
    {key: "share", label: "份额", num: true, render: k => (k.quota_share_percent ? k.quota_share_percent + "%" : "不限")},
    {key: "pool", label: "订阅池额度", render: k => {
      const p = k.pool_share;
      const ic = POOL_ICON[p.icon];
      return html`<div class="pool">${Fmt.isNum(p.ratio) && html`<${Meter} value=${p.ratio} hi=${p.reachable} text=""
        tone=${p.self_exhausted ? "err" : ""} title=${poolText(p)} />`}
        <span class="small">${ic && html`<span class=${"t-" + ic[1]} title=${ic[2]}><${Icon} name=${ic[0]} /></span> `}${poolText(p)}
        ${p.self_exhausted && html` <${Tag} tone="err">份额用尽</${Tag}>`}</span>
        <span class="muted small">可用 ${p.available} / ${p.n}${p.temp ? " · 暂不可用 " + p.temp : ""}${p.out ? " · 已封顶 " + p.out : ""}</span></div>`;
    }},
    {key: "req", label: "24 小时请求", num: true, pri: 2, render: k => Fmt.exact(usage.get(k.label) ? usage.get(k.label).count : 0)},
    {key: "cap", label: "超额拦截", num: true, pri: 2, render: k => {
      const n = usage.get(k.label) ? usage.get(k.label).key_cap_count : 0;
      return n ? html`<a class="link t-err" href=${"/ui/requests?" + new URLSearchParams({key: k.label, exact_key: "1", range: "24h", exclude_prewarm: "1", error: "key_account_cap"})}>${n}</a>` : "0";
    }},
    {key: "act", label: "操作", cls: "nowrap", render: k => html`<${Btn} size="sm" kind="ghost" onClick=${() => setOpen(open === k.label ? null : k.label)}
        aria-expanded=${open === k.label ? "true" : "false"}>各订阅</${Btn}>
      <${Btn} size="sm" kind="ghost" disabled=${!write} onClick=${() => setShare(k)}>份额</${Btn}>
      <${Btn} size="sm" kind="ghost" icon="trash" aria-label=${"删除 " + k.label} title=${c && c.current_key_label === k.label ? "不能删除当前登录的 Key" : "删除"}
        disabled=${!write || (c && c.current_key_label === k.label)} onClick=${() => remove(k)} />`},
  ];
  const detail = st.data.keys.find(k => k.label === open);
  return html`<div class="stack">
    <div class="toolbar"><span class="muted small">份额是该用户在每个订阅当前长周期里可用的比例；超过后请求被拦截（超额拦截）。</span>
      <span class="grow" /><${Btn} size="sm" kind="primary" icon="plus" disabled=${!write} onClick=${() => setAdding(true)}>新增 API Key</${Btn}></div>
    ${made && html`<div class="banner ok" role="alert"><div class="grow">已创建「${made.label}」，Key 只显示这一次：<code class="wrap-any">${made.key}</code></div>
      <${CopyBtn} text=${made.key} label="复制 Key" /><${Btn} size="sm" kind="ghost" icon="x" aria-label="关闭" onClick=${() => setMade(null)} /></div>`}
    <${Table} label="用户份额" cols=${cols} rows=${st.data.keys} rowKey=${k => k.label} empty=${html`<${Empty} title="没有 API Key" />`} />
    ${detail && html`<${Card} title=${"「" + detail.label + "」在各订阅的份额"}><${KeyAccounts} k=${detail} /></${Card}>`}
    ${share && html`<${ShareEdit} k=${share} version=${c && c.version} onClose=${() => setShare(null)} reload=${reload} />`}
    ${adding && html`<${NewKey} version=${c && c.version} onClose=${() => setAdding(false)} onMade=${r => {
      setMade(r);
      reload();
    }} />`}
  </div>`;
}

function KeyAccounts({k}) {
  const state = r => (r.available ? ["可用", "ok"] : r.spent ? ["份额用尽", "err"] : r.full ? ["窗口已满", "warn"] : r.temp ? ["暂不可用", "warn"] : ["不可用", ""]);
  const cols = [
    {key: "a", label: "订阅", render: r => html`<span class="trunc">${r.account}</span>`},
    {key: "s", label: "状态", render: r => html`<${Tag} tone=${state(r)[1]}>${state(r)[0]}</${Tag}>`},
    {key: "u", label: "该用户已用", num: true, render: r => Fmt.pts(r.used, 1)},
    {key: "b", label: "预算", num: true, render: r => (Fmt.isNum(r.budget) ? Fmt.pts(r.budget, 1) : "不限")},
    {key: "c", label: "订阅已用", num: true, pri: 2, render: r => Fmt.pts(r.current, 0)},
    {key: "r", label: "周期重置", pri: 3, render: r => (r.resets_at_ms ? Fmt.rel(r.resets_at_ms) : Fmt.NONE)},
  ];
  return html`<${Table} label="各订阅份额" cols=${cols} rows=${k.accounts} rowKey=${r => r.account} empty=${html`<${Empty} title="没有可路由的订阅" />`} />`;
}

function ShareEdit({k, version, onClose, reload}) {
  const [v, set] = useState(k.quota_share_percent ? String(k.quota_share_percent) : "");
  const n = v.trim() === "" ? null : Number(v);
  const bad = n !== null && !(Number.isInteger(n) && n >= 1 && n <= 100);
  const [save, busy] = useAction(async () => {
    await Api.send("PUT", "/admin/v1/config/keys/" + enc(k.label), {quota_share_percent: n}, {ifMatch: version});
    toast("份额已保存");
    onClose();
    reload();
  }, "保存份额");
  return html`<${Layer} title=${"份额 · " + k.label} onClose=${onClose} foot=${html`<${Btn} onClick=${onClose}>取消</${Btn}>
      <${Btn} kind="primary" busy=${busy} disabled=${bad} onClick=${save}>保存</${Btn}>`}>
    <${Field} label="每个订阅可用的百分比" help="1–100；留空 = 不限" error=${bad ? "请输入 1 到 100 的整数，或留空" : null}>
      <input class="input" inputmode="numeric" value=${v} onInput=${e => set(e.currentTarget.value)} data-autofocus /></${Field}>
  </${Layer}>`;
}

function NewKey({version, onClose, onMade}) {
  const [label, setLabel] = useState("");
  const [share, setShare] = useState("");
  const n = share.trim() === "" ? null : Number(share);
  const badShare = n !== null && !(Number.isInteger(n) && n >= 1 && n <= 100);
  const badLabel = label && !/^[\p{L}\p{N}_.@-]{1,64}$/u.test(label);
  const [save, busy] = useAction(async () => {
    const r = await Api.send("POST", "/admin/v1/config/keys", {label: label.trim(), quota_share_percent: n}, {ifMatch: version});
    onMade(r);
    onClose();
  }, "新增 API Key");
  return html`<${Layer} title="新增 API Key" onClose=${onClose} foot=${html`<${Btn} onClick=${onClose}>取消</${Btn}>
      <${Btn} kind="primary" busy=${busy} disabled=${!label.trim() || badLabel || badShare} onClick=${save}>生成</${Btn}>`}>
    <div class="stack">
      <${Field} label="名称" help="1–64 个字母、数字或 - _ . @" error=${badLabel ? "名称格式不对" : null}>
        <input class="input" value=${label} onInput=${e => setLabel(e.currentTarget.value)} data-autofocus spellcheck="false" /></${Field}>
      <${Field} label="份额（%）" help="1–100；留空 = 不限" error=${badShare ? "请输入 1 到 100 的整数，或留空" : null}>
        <input class="input" inputmode="numeric" value=${share} onInput=${e => setShare(e.currentTarget.value)} /></${Field}>
    </div></${Layer}>`;
}
