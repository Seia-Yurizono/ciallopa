"use strict";
// API Keys (/ui/keys; the drawer is ?key=<label>). They read GET /admin/v1/keys/status (pool share and
// the allowlist state computed by the server — the page never re-derives WRR weights or reset
// tolerances) plus one summary for the per-key cap counts. Only root (can.keys) adds, edits and
// deletes keys; every write replaces the key's quota share and allowed subscriptions together.

const POOL_ICON = {lock: ["lock", "err", "已达配额"], alert: ["alert", "warn", "部分订阅受限"], clock: ["clock", "", "有订阅暂不可用"],
  missing: ["alert", "err", "指定订阅均不可用"]};
const ALLOWED = {ok: ["正常", "ok"], disabled: ["已停用", "warn"], missing: ["已不存在", "err"]};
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
// A restricted key none of whose subscriptions can take requests.
const allDown = k => k.allowed !== null && k.pool_share.n === 0;
const allowText = k => k.allowed === null ? "全部订阅" : k.allowed.length + " 个指定订阅";

// What is wrong with a key's allowlist, beside its name.
function AllowTags({k}) {
  if (k.allowed === null) return null;
  if (allDown(k)) return html`<${Tag} tone="err" title="指定的订阅都不能接收请求">全部不可用</${Tag}>`;
  const has = s => k.allowed.some(a => a.state === s);
  return html`${has("missing") && html`<${Tag} tone="warn" title="指定的订阅有的已删除">订阅缺失</${Tag}>`}${has("disabled") &&
    html`<${Tag} tone="warn" title="指定的订阅有的已停用或需重新登录">订阅已停用</${Tag}>`}`;
}

function ApiKeys({route, accounts, config}) {
  const can = useSession().can;
  const st = useFetch(opts => Api.get("/admin/v1/keys/status", opts), []);
  const cfg = config;
  const sum = useFetch(opts => {
    const to = Date.now();
    return Api.get("/usage/v1/summary" + Api.qs({from: to - 864e5, to, group: "key", exclude_prewarm: 1}), opts);
  }, []);
  const [filter, search] = useState("");
  const [editing, setEditing] = useState(null);
  const [adding, setAdding] = useState(false);
  const [made, setMade] = useState(null);
  const reload = () => {
    st.reload();
    cfg.reload();
  };
  if (st.error && !st.data) return html`<${Failed} error=${st.error} onRetry=${reload} />`;
  if (!st.data) return html`<div class="card"><${Skeleton} variant="table" rows=${5} /></div>`;
  const c = cfg.data;
  // The If-Match of every key write: the config version of the exact snapshot these rows come
  // from (never /admin/v1/config's, which a concurrent change could make newer than the rows).
  const ver = st.data.config_version;
  const write = can.keys && !!c?.has_file && !!ver;
  const readonly = !can.keys ? "当前角色只能查看" : c && !c.has_file ? "未指定配置文件" : null;
  const usage = new Map((sum.data ? sum.data.summary.groups : []).map(g => [g.group.key, g]));
  const keys = st.data.keys;
  const open = route.query.get("key");
  const setOpen = label => Router.setQuery({key: label}, {replace: !!label && keys.some(k => k.label === open)});
  const remove = async k => {
    if (!(await ask({title: "删除 API Key？", body: `使用「${k.label}」的客户端将立即无法访问。`, ok: "删除", danger: true, confirmText: k.label}))) return;
    try {
      await Api.send("DELETE", "/admin/v1/config/keys/" + enc(k.label), {}, {ifMatch: ver});
      toast("已删除 " + k.label);
      if (open === k.label) setOpen(null);
    } catch (e) {
      fail(e, "删除");
    }
    reload();
  };
  const capped = keys.filter(k => k.quota_share_percent != null).length;
  const filtered = keys.filter(k => [k.label, k.quota_share_percent ?? "不限", allowText(k)].join(" ").includes(filter.trim()));
  const detail = keys.find(k => k.label === open);
  const pool = st.data.pool;
  const value = (k, field) => sum.data ? usage.get(k.label)?.[field] ?? 0 : null;
  const requests = (k, cap) => rqHref({range: "24h", from: null}, {...Scope.pick("key", k.label), error: cap ? "key_account_cap" : null});
  const count = (k, cap) => {
    const n = value(k, cap ? "key_cap_count" : "count");
    return n ? html`<a class=${cx("link", cap && "t-err")} href=${requests(k, cap)}>${Fmt.exact(n)}</a>` : Fmt.exact(n);
  };
  const edit = (k, text) => html`<${Btn} cls=${text ? null : "share-edit num"} size="sm" kind=${text ? null : "ghost"} disabled=${!write}
    aria-label=${"编辑配额 " + k.label} onClick=${e => setEditing({k, anchor: e.currentTarget, version: ver})}>
    ${text ? html`<${Icon} name="edit" />${text}` : html`${k.quota_share_percent == null ? "不限" : k.quota_share_percent + "%"}<${Icon} name="edit" />`}</${Btn}>`;
  const email = id => accounts.find(a => a.id === id)?.email || id;
  const cols = [
    {label: "API Key", cls: "key-name", render: k => html`<div class="row"><b class="trunc" title=${k.label}>${k.label}</b>
      <${AllowTags} k=${k} />${k.allowed !== null && html`<span class="phone-only small muted">${allowText(k)}</span>`}</div>`},
    {label: "可用订阅", cls: "key-allow", render: k => html`<span class=${k.allowed === null ? "muted" : null}>${allowText(k)}</span>`},
    {label: "配额", cls: "key-budget", render: edit},
    {label: html`<span class="row"><span>配额已用</span><${PoolLegend} /></span>`, cls: "key-pool",
      render: k => html`<${ShareMeter} p=${k.pool_share} down=${allDown(k)} />`},
    {label: "点数", num: true, cls: "key-points", render: k => Fmt.n(usage.get(k.label)?.credits, 2)},
    {label: "请求", num: true, cls: "key-total", render: k => html`<span class="phone-only muted">24 小时请求</span>${count(k)}`},
    {label: "失败", num: true, cls: "key-fail", render: k => Fmt.exact(value(k, "failures"))},
    {label: "超额拦截", num: true, cls: "key-cap", render: k => html`<span class="phone-only muted">超额拦截</span>${count(k, true)}`},
    {label: "", cls: "key-remove", render: k => html`<${Btn} size="sm" kind="ghost" icon="trash" aria-label=${"删除 " + k.label}
      title="删除" disabled=${!write} onClick=${() => remove(k)} />`},
  ];
  return html`<div class="page keys">
    ${[cfg, st, sum].map(f => f.error && html`<${Failed} error=${f.error} onRetry=${f.reload} />`)}
    <section class="card flush directory">
      <div class="dir-h" role="region" aria-label="API Key 概况">
        <span class="row nowrap"><span class="dir-n"><b class="num">${keys.length}</b> 个 API Key</span>
          <${Info} title="API Key" label="API Key 配额与拦截口径">
            <${KV} rows=${[["设有配额", capped + " 个"], ["不限配额", keys.length - capped + " 个"],
              ["指定订阅", keys.filter(k => k.allowed !== null).length + " 个"],
              ["近 24 小时超额拦截", Fmt.exact(sum.data?.summary.total.key_cap_count) + " 次"]]} />
            <p class="small">按各订阅当前长窗口计算；近 24 小时统计不含预热</p>
          </${Info}></span>
        <${PoolSummary} pool=${pool} accounts=${accounts} />
        ${capped > 0 && html`<span class="row nowrap"><span class="muted">配额合计 <b class="num">${pool.share_total}%</b></span>
          ${pool.oversold && html`<${Tag} tone="warn" title="有订阅上各 API Key 的配额之和超过 100%，余量先用先得">超配</${Tag}>
            <${Info} title="超配" label="超配的订阅">
              <${KV} rows=${pool.oversold_accounts.map(o => [email(o.account), html`<span class="num t-warn">${o.share_total}%</span>`])} />
              <p class="small">每个订阅上，可使用它的 API Key 配额之和</p>
            </${Info}>`}</span>`}
        <${FilterInput} label="搜索 API Key" value=${filter} onChange=${search} />
        <div class="dir-x">${readonly && html`<${Tag} tone="outline" title=${readonly}>只读</${Tag}>`}
          <${Btn} kind="primary" icon="plus" disabled=${!write} onClick=${() => setAdding(true)}>添加 API Key</${Btn}></div>
      </div>
      <${Table} label="API Key 列表" cols=${cols} rows=${filtered} rowKey=${k => k.label} active=${open} onRow=${k => setOpen(k.label)}
        empty=${keys.length ? html`<${Empty} title="没有匹配的 API Key" action=${{label: "清除筛选", onClick: () => search("")}} />` :
          html`<${Empty} title="还没有 API Key" action=${write ? {label: "添加 API Key", primary: true, onClick: () => setAdding(true)} : null} />`} />
      ${filtered.length > 0 && html`<p class="card-f">配额已用按订阅本周期计；点数、请求、失败与超额拦截为近 24 小时，不含预热。</p>`}
    </section>
    ${detail && html`<${Layer} kind="drawer" cls="key-detail" label=${detail.label} onClose=${() => setOpen(null)}
      title=${html`<span class="row key-title"><span class="trunc">${detail.label}</span><${AllowTags} k=${detail} /></span>`}>
      <${KeyQuota} k=${detail} edit=${edit(detail, "编辑")} />
      <${KeyAllowed} k=${detail} accounts=${accounts} />
      <${KeyAccounts} k=${detail} accounts=${accounts} />
      <${Section} title="近 24 小时" foot="不含预热">
        <${Stats} wide rows=${[["请求", count(detail)], ["失败", alarm(value(detail, "failures"), "t-err")],
          ["点数", Fmt.n(usage.get(detail.label)?.credits)], ["超额拦截", count(detail, true)]]} />
        <${LinkRow} title="查看请求" href=${requests(detail)} />
      </${Section}>
      <div class="group"><button type="button" class="cell cell-link t-err" disabled=${!write} onClick=${() => remove(detail)}>
        <${Icon} name="trash" /><span class="grow">删除 API Key</span></button></div>
    </${Layer}>`}
    ${editing && html`<${KeyEdit} ...${editing} pool=${pool} accounts=${accounts} onClose=${() => setEditing(null)} reload=${reload} />`}
    ${adding && html`<${NewKey} version=${ver} accounts=${accounts} onClose=${() => setAdding(false)} onMade=${r => {
      setMade(r);
      reload();
    }} />`}
    ${made && html`<${SecretReveal} title=${"已添加 API Key「" + made.label + "」"} secret=${made.key} copyLabel="复制 Key"
      warning="API Key 仅显示一次，关闭后无法再次查看" onDone=${() => setMade(null)} />`}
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
      <${KV} rows=${pool.accounts.map(r => [email(r.account), html`<span class="num">剩 ${Fmt.pts(r.remaining_pct, 0)} · <span class="nowrap">${Fmt.rel(r.resets_at_ms)}重置</span></span>`])} />
    </${Info}></span>`;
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

// Pool fractions are computed by the server. Unknown intervals are not point estimates. `down`: a
// restricted key none of whose subscriptions is routable.
function ShareMeter({p, down}) {
  const icon = POOL_ICON[down ? "missing" : p.icon];
  const info = down ? "指定订阅均不可用" : poolText(p);
  const mark = icon && html`<span class=${cx("row", icon[1] ? "t-" + icon[1] : "muted")} title=${icon[2]}><${Icon} name=${icon[0]} /></span>`;
  if (down) return html`<div class="row"><span class="small t-err">${info}</span>${mark}</div>`;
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
        <span class=${cx("qt-v num", !capped && "word")}>${capped ? html`${k.quota_share_percent}<small>%</small>` : "不限"}</span></div>${edit}
      ${known && html`<${ShareBar} ratio=${p.ratio} reachable=${p.reachable} label=${poolText(p)} text="" />`}
      <span class="small muted quota-text row">${capped ? poolText(p) : "不受配额约束，订阅用满后可能消耗加购点数"}${known && html`<${PoolLegend} />`}</span></div>
    <${Stats} rows=${[["可用订阅", p.available + " / " + p.n], ["暂不可用", p.temp], ["已达配额", p.out],
      p.credits && ["估算点数", html`≈ ${Fmt.n(p.credits.used)}<small>/ ${Fmt.n(p.credits.budget)} 点</small>`]]} />
  </${Section}>`;
}

// The subscriptions the key may use, as saved: all routable ones, or each listed one with its state.
function KeyAllowed({k, accounts}) {
  const email = id => accounts.find(a => a.id === id)?.email || id;
  return html`<${Section} title="可用订阅">
    ${k.allowed === null ? html`<div class="cell muted">全部可路由订阅</div>` : k.allowed.map(a => {
      const [label, tone] = ALLOWED[a.state] || [a.state, ""];
      return html`<div class="cell" key=${a.account}><span class="grow trunc" title=${a.account}>${email(a.account)}</span>
        <${Tag} tone=${tone}>${label}</${Tag}></div>`;
    })}
  </${Section}>`;
}

// Availability first; 订阅已满 only when the long window is really at 0%, so it never contradicts 订阅剩.
const accountState = r => r.available ? ["可用", "ok"] : r.spent ? ["配额用尽", "err"] :
  r.full && r.remaining_pct === 0 ? ["订阅已满", "err"] : r.temp ? ["暂不可用", "warn", "短窗口已满或冷却中"] : ["订阅已满", "err"];

function KeyAccounts({k, accounts}) {
  const capped = k.quota_share_percent != null;
  return html`<${Section} title="各订阅本周期" info=${html`<${Info} title="各订阅本周期"
      text="进度条以该 API Key 在该订阅的上限为 100%；竖线为订阅余量允许的最多可达；上限 = 配额 × 周期起点订阅剩余" />`}>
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

// The allowlist draft: "all" (no restriction) or "only" the checked subscriptions. `picked` may hold ids
// of subscriptions that no longer exist (from the saved key); they are listed so they can be unchecked.
const ACCOUNT_STATE = {disabled: ["已停用", ""], token_invalid: ["需重新登录", "err"]};
function allowProblem(mode, picked, accounts) {
  if (mode !== "only") return null;
  if (!picked.length) return "至少选择一个订阅，或切换为不限订阅";
  if (picked.some(id => !accounts.some(a => a.id === id))) return "请先移除已不存在的订阅";
  return null;
}

function AllowPicker({mode, picked, accounts, onMode, onPicked}) {
  const [q, search] = useState("");
  const known = new Set(accounts.map(a => a.id));
  const gone = picked.filter(id => !known.has(id)).map(id => ({id, gone: true}));
  const rows = gone.concat(accounts).filter(a => !q.trim() || [a.id, a.email, a.plan].some(v => v && score(v, q.trim())));
  const toggle = id => onPicked(picked.includes(id) ? picked.filter(x => x !== id) : picked.concat(id));
  const problem = allowProblem(mode, picked, accounts);
  return html`<div class="stack-s allow-picker">
    <div class="row"><span class="field-l grow">可用订阅</span>
      <${Seg} label="可用订阅" value=${mode} onChange=${onMode}
        options=${[{value: "all", label: "不限订阅"}, {value: "only", label: "指定订阅"}]} /></div>
    ${mode === "all" ? html`<span class="small muted">可使用全部可路由订阅，包括以后添加的</span>` : html`
      ${accounts.length + gone.length > 6 && html`<${FilterInput} label="搜索订阅" value=${q} onChange=${search} />`}
      <div class="allow-list" role="group" aria-label="指定订阅">
        ${rows.map(a => {
          const state = ACCOUNT_STATE[a.status];
          return html`<label class="scope-option" key=${a.id} title=${a.id}>
            <input type="checkbox" checked=${picked.includes(a.id)} onChange=${() => toggle(a.id)} />
            <span class="grow"><b class="trunc">${a.email || a.id}</b>
              <span class="trunc small muted">${[a.email && a.id, a.plan].filter(Boolean).join(" · ")}</span></span>
            ${a.gone ? html`<${Tag} tone="err">已不存在</${Tag}>` : state && html`<${Tag} tone=${state[1]}>${state[0]}</${Tag}>`}
          </label>`;
        })}
        ${!rows.length && html`<span class="small muted">${accounts.length ? "没有匹配的订阅" : "还没有订阅"}</span>`}
      </div>
      <span class="small muted num">已选 ${picked.length} 个</span>`}
    ${problem && html`<span class="field-e" role="alert">${problem}</span>`}
  </div>`;
}

const ANCHORS = [["unlock", "解锁", "至少一个订阅恢复可用的最小配额"], ["keep10", "留10%", "各订阅至少给其他 API Key 留 10% 余量"],
  ["keep5", "留5%", "各订阅至少给其他 API Key 留 5% 余量"], ["fill", "用满", "可用完各订阅本周期余量的最小配额"]];
const SHARE_INFO = "上限 = 配额 × 周期起点订阅剩余；本周期已用量计入新配额；可再用量受订阅当前余量限制。" +
  "1–100：任一窗口用满即停，不消耗加购点数。留空：不受配额约束，订阅用满后可能消耗加购点数。";
const sameIds = (a, b) => a.length === b.length && [...a].sort().every((v, i) => v === [...b].sort()[i]);
const parseShare = v => v.trim() === "" ? null : Number(v);
const badShare = n => n !== null && !(Number.isInteger(n) && n >= 1 && n <= 100);
// The allowlist as the API takes it: null for every subscription, else the sorted ids.
const allowBody = (mode, picked) => mode === "all" ? null : [...picked].sort();

// Quick shares and the preview both come from GET /admin/v1/keys/status; a quick share only fills the
// input. Saving replaces the quota share and the allowlist together (PUT, full replace).
function KeyEdit({k, pool, accounts, anchor, version, onClose, reload}) {
  const saved = k.allowed === null ? [] : k.allowed.map(a => a.account);
  const [v, set] = useState(k.quota_share_percent ? String(k.quota_share_percent) : "");
  const [mode, setMode] = useState(k.allowed === null ? "all" : "only");
  const [picked, setPicked] = useState(saved);
  const n = parseShare(v);
  const bad = badShare(n);
  const problem = allowProblem(mode, picked, accounts);
  const allowChanged = mode !== (k.allowed === null ? "all" : "only") || (mode === "only" && !sameIds(picked, saved));
  const changed = !bad && (n !== k.quota_share_percent || allowChanged);
  const previewable = changed && !(mode === "only" && !picked.length);
  const previewQuery = () => Api.qs({label: k.label, share: n === null ? "none" : n,
    ...(allowChanged ? {allowed_mode: mode, account: mode === "only" ? picked : null} : {})});
  const pv = useFetch(opts => previewable ? Api.get("/admin/v1/keys/status" + previewQuery(), opts) : Promise.resolve(null),
    [previewable, n, mode, [...picked].sort().join("\n")]);
  const [save, busy] = useAction(async () => {
    await Api.send("PUT", "/admin/v1/config/keys/" + enc(k.label),
      {quota_share_percent: n, allowed_accounts: allowBody(mode, picked)}, {ifMatch: version});
    toast("已保存");
    onClose();
    reload();
  }, "保存");
  const next = previewable ? pv.data : null;
  const nk = next?.keys[0];
  const anchors = ANCHORS.filter(([f]) => k.share_anchors?.[f] != null);
  const room = (r, share) => r.headroom_pct != null ? Fmt.pts(r.headroom_pct, r.headroom_pct === 0 ? 0 : 1) :
    share == null ? "不限" : Fmt.NONE;
  const pair = (a, b) => b == null || a === b ? a : html`${a} → ${b}`;
  // Rows of the new scope when the allowlist changes, else the current rows with their new values.
  const rows = allowChanged && nk ? nk.accounts : k.accounts;
  const row = r => nk?.accounts.find(x => x.account === r.account);
  const value = r => allowChanged ? room(r, n) : pair(room(r, k.quota_share_percent), nk && room(row(r) || r, n));
  const state = r => {
    const s = accountState(allowChanged ? r : row(r) || r);
    return html`<${Tag} tone=${s[1]} title=${s[2]}>${s[0]}</${Tag}>`;
  };
  const email = id => accounts.find(a => a.id === id)?.email || id;
  const total = next?.pool.share_total;
  const preview = !rows.length ? html`<span class="small muted">${allowChanged && !nk ? "保存后按新的订阅范围计" : "没有可路由的订阅"}</span>` :
    rows.every(r => r.current == null) ? html`<span class="small muted">尚无当前周期，保存后从下次额度观测起按新配额计</span>` :
    rows.length === 1 ? html`<div class="share-row"><b class="num">${value(rows[0])}</b>${state(rows[0])}
      ${rows[0].remaining_pct != null && html`<span class="small muted num">· 订阅剩 ${Fmt.pts(rows[0].remaining_pct, 0)}</span>`}</div>` :
      html`${rows.slice(0, 4).map(r => html`<div class="share-row" key=${r.account}>
          <span class="trunc" title=${email(r.account)}>${email(r.account)}</span><span class="num">${value(r)}</span>${state(r)}</div>`)}
        ${rows.length > 4 && html`<span class="small muted">另 ${rows.length - 4} 个订阅</span>`}
        <span class="small muted num">可用订阅 ${allowChanged ? (nk ? nk.pool_share.available + " / " + nk.pool_share.n : Fmt.NONE) :
          html`${pair(k.pool_share.available, nk?.pool_share.available)} / ${k.pool_share.n}`}</span>`;
  return html`<${Layer} kind="popup" cls="share-popup" anchor=${anchor} title=${"编辑 API Key：" + k.label} onClose=${onClose}
    foot=${html`<${Btn} onClick=${onClose}>取消</${Btn}>
      <${Btn} kind="primary" busy=${busy} disabled=${!changed || !!problem} onClick=${save}>保存</${Btn}>`}>
    <div class="stack">
      <${Field} label="配额（%）" help="1–100 的整数，留空为不限" error=${bad ? "超出范围或不是整数" : null}>
        <input class="input num" inputmode="numeric" value=${v} onInput=${e => set(e.currentTarget.value)} data-autofocus /></${Field}>
      ${anchors.length > 0 && html`<div class="share-anchors" role="group" aria-label="快捷配额">${anchors.map(([f, label, title]) => {
        const val = k.share_anchors[f];
        return html`<${Btn} size="sm" key=${f} title=${title} aria-pressed=${String(n === val)} aria-label=${`设为 ${val}%：${label}`}
          onClick=${() => set(String(val))}><b class="num">${val}</b> ${label}</${Btn}>`;
      })}</div>`}
      <${AllowPicker} mode=${mode} picked=${picked} accounts=${accounts} onMode=${setMode} onPicked=${setPicked} />
      <div class=${cx("share-preview", previewable && pv.loading && next && "stale")} aria-live="polite">
        <div class="row"><span class="small muted">本周期可再用</span><${Info} title="本周期可再用" text=${SHARE_INFO} /></div>
        ${previewable && pv.error ? html`<span class="small muted">预估失败</span>` : preview}
        ${(pool.share_total > 0 || (total != null && total !== pool.share_total)) && html`<span class="small muted num">配额合计
          ${" "}<span class=${(total ?? pool.share_total) > 100 ? "t-warn" : null}>${pair(pool.share_total + "%", total != null ? total + "%" : null)}</span></span>`}
      </div>
      ${n === 100 && html`<span class="small muted">100%：任一窗口用满即停，不消耗加购点数</span>`}
      ${n === null && html`<span class="small t-warn">不限：不受配额与满额停用约束，订阅用满后可能消耗加购点数</span>`}
      ${changed && n !== k.quota_share_percent && html`<span class="small muted">新配额长期有效，周期重置后不会自动恢复</span>`}
    </div>
  </${Layer}>`;
}

function NewKey({version, accounts, onClose, onMade}) {
  const [label, setLabel] = useState("");
  const [share, setShare] = useState("");
  const [mode, setMode] = useState("all");
  const [picked, setPicked] = useState([]);
  const dirty = !!(label || share || mode !== "all");
  const n = parseShare(share);
  const bad = badShare(n);
  const badLabel = label && ([".", ".."].includes(label) || !/^[\p{L}\p{N}_.@-]{1,64}$/u.test(label));
  const problem = allowProblem(mode, picked, accounts);
  const [save, busy] = useAction(async () => {
    const r = await Api.send("POST", "/admin/v1/config/keys",
      {label: label.trim(), quota_share_percent: n, allowed_accounts: allowBody(mode, picked)}, {ifMatch: version});
    onMade(r);
    onClose();
  }, "添加 API Key");
  return html`<${Layer} kind="add" title="添加 API Key" dirty=${dirty} onClose=${onClose} foot=${html`<${Btn} onClick=${onClose}>取消</${Btn}>
      <${Btn} kind="primary" busy=${busy} disabled=${!label.trim() || badLabel || bad || !!problem} onClick=${save}>添加</${Btn}>`}>
    <div class="stack">
      <${Field} label="名称" help="1–64 位字母、数字或 - _ . @" error=${badLabel ? "含不支持的字符" : null}>
        <input class="input" value=${label} onInput=${e => setLabel(e.currentTarget.value)} data-autofocus spellcheck=${false}
          autocomplete="off" /></${Field}>
      <${Field} label="配额（%）" help="1–100 的整数，留空为不限" error=${bad ? "超出范围或不是整数" : null}>
        <input class="input num" inputmode="numeric" value=${share} onInput=${e => setShare(e.currentTarget.value)} /></${Field}>
      <${AllowPicker} mode=${mode} picked=${picked} accounts=${accounts} onMode=${setMode} onPicked=${setPicked} />
    </div></${Layer}>`;
}
