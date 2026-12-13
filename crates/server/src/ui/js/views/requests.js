"use strict";
// Requests (/ui/requests). Two clearly separated parts: the distribution of *all* requests in the
// scope (chart, brush to fix a time span) and the *filtered* result (problem tabs, cause chips,
// table, paging by before_id, new rows held behind a notice). Filters live in the URL and change
// through one reducer (rqPatch). The search box has three interactions:
//   - entity selection: model / user / subscription / instance candidates match loosely, the
//     chosen one filters exactly (exact_* = 1);
//   - text conditions: a session id fragment or an error code;
//   - a local filter over the rows already loaded (no query).
// Candidates rank as: a 16-hex request id → exact hits in any field → score (no fixed group order).

const PROBLEMS = [["all", "全部"], ["error", "报错"], ["upstream", "上游出错"], ["unfinished", "未完成"]];
const OUTCOME = {completed: ["成功", "ok"], failed: ["失败", "err"], cancelled: ["取消", ""], incomplete: ["未完成", "warn"],
  unknown: ["未知", ""], prewarm: ["预热", ""]};
const RQ_KEYS = ["problem", "cause", "failure_class", "error", "source", "thread", "tier", "retried", "downgraded", "exclude_prewarm"];
const TIERS = [["", "全部"], ["priority", "Fast"], ["flex", "Flex"], ["standard", "标准"]];
const PAGE = 50;
const isId = t => /^[0-9a-f]{16}$/i.test(t);

// The single reducer for request filters: action → URL patch.
function rqPatch(a) {
  switch (a.type) {
    case "problem":
      return {problem: a.value === "all" ? null : a.value, cause: null, id: null};
    case "cause":
      return {cause: a.value || null, id: null};
    case "entity":
      return Object.assign({id: null}, Scope.pick(a.field, a.value));
    case "text":
      return {[a.field]: a.value, id: null};
    case "chip":
      return Object.assign({id: null}, a.chip.clear);
    case "reset":
      return Object.assign({id: null, from: null, to: null}, ...RQ_KEYS.map(k => ({[k]: null})), ...Scope.ENTITY.map(Scope.clear));
    default:
      return {};
  }
}
const dispatch = a => Router.setQuery(rqPatch(a));

function rqParams(q) {
  const o = {};
  for (const k of RQ_KEYS) if (q.get(k)) o[k] = q.get(k);
  if (o.problem === "all") delete o.problem;
  return o;
}

// ---------- search ----------
function score(value, text) {
  const v = value.toLowerCase(), t = text.toLowerCase();
  if (!t) return 0;
  if (v === t) return 1000;
  if (v.startsWith(t)) return 600 - Math.min(100, v.length - t.length);
  const i = v.indexOf(t);
  if (i >= 0) return 400 - Math.min(100, i);
  let j = 0;
  for (const c of v) if (c === t[j]) j++;
  return j === t.length ? 100 : 0;
}

function useCandidates(open, accounts) {
  const [src, set] = useState(null);
  useEffect(() => {
    if (!open || src) return;
    const ac = new AbortController();
    Api.get("/usage/v1/scope-values", {signal: ac.signal}).then(set, e => fail(e, "读取候选项"));
    return () => ac.abort();
  }, [open]);
  return useMemo(() => {
    const out = accounts.map(a => ({field: "account", value: a.id, alt: a.email}));
    for (const field of ["model", "key", "instance"]) {
      for (const v of src?.[field] || []) out.push({field, value: v.value, count: v.count || 0});
    }
    return out;
  }, [src, accounts]);
}

function suggestions(text, cands) {
  const t = text.trim();
  if (!t) return [];
  const out = [];
  if (isId(t)) out.push({kind: "id", value: t.toLowerCase(), label: "打开记录", score: 1e9});
  for (const c of cands) {
    const sc = Math.max(score(c.value, t), c.alt ? score(c.alt, t) : 0);
    if (sc) out.push({kind: "entity", field: c.field, value: c.value, alt: c.alt, label: Scope.ENTITY_LABEL[c.field], score: sc + Math.min(50, Math.log2(1 + (c.count || 0)))});
  }
  for (const e of Meta.state.get().errors.values()) {
    const sc = Math.max(score(e.code, t), score(e.zh_label, t));
    if (sc) out.push({kind: "error", value: e.code, alt: e.zh_label, label: "错误", score: sc});
  }
  out.sort((a, b) => b.score - a.score);
  const top = out.slice(0, 8);
  if (t.length >= 8 && !isId(t)) top.push({kind: "thread", value: t, label: "会话"});
  top.push({kind: "local", value: t, label: "在已加载结果中查找"});
  return top;
}

function SearchBox({onLocal, accounts}) {
  const [text, setText] = useState("");
  const [open, setOpen] = useState(false);
  const [act, setAct] = useState(0);
  const cands = useCandidates(open, accounts);
  const list = useMemo(() => suggestions(text, cands), [text, cands]);
  const choose = c => {
    if (!c) return;
    if (c.kind === "id") Router.setQuery({id: c.value});
    else if (c.kind === "entity") dispatch({type: "entity", field: c.field, value: c.value});
    else if (c.kind === "error") dispatch({type: "text", field: "error", value: c.value});
    else if (c.kind === "thread") dispatch({type: "text", field: "thread", value: c.value});
    else onLocal(c.value);
    setText("");
    setOpen(false);
  };
  const key = e => {
    if (e.isComposing) return;
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      setOpen(true);
      setAct(i => (i + (e.key === "ArrowDown" ? 1 : -1) + list.length) % Math.max(1, list.length));
    } else if (e.key === "Enter") {
      e.preventDefault();
      choose(list[act]);
    } else if (e.key === "Escape") {
      e.stopPropagation();
      if (open && list.length) setOpen(false);
      else setText("");
    }
  };
  const show = open && list.length > 0;
  return html`<div class="search" onFocusOut=${e => !e.currentTarget.contains(e.relatedTarget) && setOpen(false)}>
    <${Icon} name="search" />
    <input class="input" type="search" role="combobox" aria-label="搜索请求" aria-expanded=${show ? "true" : "false"}
      aria-controls="rq-sugg" aria-autocomplete="list" placeholder="记录 ID、模型、用户、订阅、错误码、会话…" value=${text}
      aria-activedescendant=${show ? "rq-s-" + act : null}
      onInput=${e => {
        setText(e.currentTarget.value);
        setOpen(true);
        setAct(0);
      }} onFocus=${() => setOpen(true)} onKeyDown=${key} spellcheck="false" autocomplete="off" />
    ${show && html`<ul class="sugg" id="rq-sugg" role="listbox" aria-label="搜索建议">${list.map((c, i) => html`<li key=${c.kind + c.field + c.value}
      id=${"rq-s-" + i} role="option" aria-selected=${i === act ? "true" : "false"} class=${i === act ? "on" : ""}
      onMouseDown=${e => e.preventDefault()} onClick=${() => choose(c)} onMouseEnter=${() => setAct(i)}>
      <span class="sugg-k">${c.label}</span><span class="trunc strong">${c.kind === "local" ? "“" + c.value + "”" : c.value}</span>
      ${c.alt && html`<span class="trunc muted">${c.alt}</span>`}</li>`)}</ul>`}
  </div>`;
}

function MoreFilters({q}) {
  const [anchor, open] = useState(null);
  const v = k => q.get(k) || "";
  const set = (field, value) => dispatch({type: "text", field, value: value || null});
  const src = v("source") ? v("source").split(",") : [];
  const n = ["tier", "downgraded", "retried", "source", "exclude_prewarm"].filter(v).length;
  const flag = (k, label) => html`<${Switch} label=${label} checked=${v(k) === "1"} onChange=${on => set(k, on)} />`;
  const done = () => open(null);
  return html`<${Btn} cls=${cx("scope-btn", n && "set")} icon="filter" onClick=${e => open(e.currentTarget)}>
      更多筛选${n ? " " + n : ""}</${Btn}>
    ${anchor && html`<${Layer} kind="popup" anchor=${anchor} cls="filters" title="更多筛选" onClose=${done}
      foot=${html`<${Btn} kind="primary" onClick=${done}>完成</${Btn}>`}>
      <div class="stack">
        <span class="muted small">服务档位</span>
        <${Seg} label="服务档位" value=${v("tier")} options=${TIERS.map(([value, label]) => ({value, label}))} onChange=${k => set("tier", k)} />
        <div class="split">
          <div class="stack"><span class="muted small">请求条件</span>
            ${flag("downgraded", "档位降级")}${flag("retried", "重试或换号")}${flag("exclude_prewarm", "不含预热")}</div>
          <div class="stack" role="group" aria-label="错误来源"><span class="muted small">错误来源</span>
            ${Object.entries(SOURCE_LABEL).map(([k, l]) => html`<button class="row check" role="checkbox" aria-checked=${String(src.includes(k))}
              onClick=${() => set("source", (src.includes(k) ? src.filter(x => x !== k) : src.concat(k)).join(","))}>
              <${Icon} name="check" />${l}</button>`)}</div>
        </div>
      </div></${Layer}>`}`;
}

// ---------- page ----------
function Requests({route, accounts}) {
  const q = route.query;
  const s = Scope.read(q);
  const f = Object.assign(Scope.filters(s), rqParams(q));
  const problem = q.get("problem") || "all";
  const id = q.get("id") || "";
  const wide = useMedia("(min-width: 1280px)");
  const [local, setLocal] = useState("");
  const listKey = JSON.stringify([s.range, s.from, s.to, f]);
  const list = useRecordList(s, f, listKey);
  const scopeOnly = Scope.filters(s);
  const dist = useFetch(async signal => {
    const w = Scope.span(s);
    const j = await Api.get("/usage/v1/summary" + Api.qs(Object.assign({from: w.from, to: w.to, group: "", bucket: Scope.bucket(w),
      tz: -new Date().getTimezoneOffset()}, scopeOnly)), {signal});
    return Object.assign(j, {w});
  }, [s.range, s.from, s.to, scopeOnly], {clearOnError: true});
  const countsQ = Object.assign({}, f);
  delete countsQ.problem;
  delete countsQ.cause;
  const counts = useFetch(signal => {
    const w = Scope.span(s);
    return Api.get("/usage/v1/records/counts" + Api.qs(Object.assign({from: w.from, to: w.fixed ? w.to : null}, countsQ)), {signal});
  }, [s.range, s.from, s.to, countsQ]);
  const c = counts.key === counts.depKey ? counts.data : null;
  const causes = c && c.causes && c.causes[problem] ? Object.entries(c.causes[problem]) : [];
  const chips = filterChips(q, accounts);
  const rows = local ? list.rows.filter(r => [r.request_id, r.model, r.key, r.account, r.instance, r.error, Meta.err(r.error).label, r.thread_id]
    .some(v => v && String(v).toLowerCase().includes(local.toLowerCase()))) : list.rows;
  const copyFixed = () => {
    const w = Scope.span(s);
    const u = new URL(location.href);
    u.searchParams.delete("range");
    u.searchParams.set("from", w.from);
    u.searchParams.set("to", w.to);
    copyText(u.toString());
  };
  const detail = id && html`<${Detail} id=${id} rows=${rows} onClose=${() => Router.setQuery({id: null})} inline=${wide} />`;
  return html`<section class="page rq" aria-label="筛选结果">
    <div class="stack">
      <div class="toolbar">
        <${Tabs} label="问题分组" value=${problem} onChange=${v => dispatch({type: "problem", value: v})}
          options=${PROBLEMS.map(([v, l]) => ({value: v, label: l, count: c ? c[v] : null}))} />
        <div class="row rq-tools">
          <${SearchBox} accounts=${accounts} onLocal=${setLocal} />
          <${MoreFilters} q=${q} />
        </div>
      </div>
      <div class="row small muted">
        <span>${c ? Fmt.exact(c.error) + " 条报错 · " + Fmt.exact(c.unfinished) + " 条未完成" : "正在统计…"}</span>
        <button class="link" onClick=${() => dispatch({type: "problem", value: problem === "error" ? "all" : "error"})}>
          ${problem === "error" ? "全部请求" : "只看报错"} ›</button>
        <${Btn} size="sm" kind="ghost" icon="link" title="复制固定时间链接" onClick=${copyFixed} />
      </div>
        ${problem !== "all" && causes.length > 0 && html`<div class="causes" role="group" aria-label="原因">
          <button type="button" class=${cx("pill", !q.get("cause") && "on")} aria-pressed=${!q.get("cause") ? "true" : "false"}
            onClick=${() => dispatch({type: "cause", value: null})}>全部原因</button>
          ${causes.map(([k, n]) => html`<button type="button" key=${k} class=${cx("pill", q.get("cause") === k && "on")}
            aria-pressed=${q.get("cause") === k ? "true" : "false"} disabled=${!n && q.get("cause") !== k}
            onClick=${() => dispatch({type: "cause", value: q.get("cause") === k ? null : k})}>${CAUSE_LABEL[problem + "." + k] || k}
            <span class="num muted">${Fmt.exact(n)}</span></button>`)}</div>`}
        ${(chips.length > 0 || local) && html`<div class="chips" role="group" aria-label="筛选条件">
          ${chips.map(ch => html`<${Chip} key=${ch.id} label=${ch.label} value=${ch.value} onRemove=${() => dispatch({type: "chip", chip: ch})} />`)}
          ${local && html`<${Chip} label="本地过滤" value=${local} onRemove=${() => setLocal("")} />`}
          <button type="button" class="link small" onClick=${() => {
            setLocal("");
            dispatch({type: "reset"});
          }}>清除全部</button></div>`}
    </div>
    <div class=${cx("page", wide && id && "with-aside")}>
      <div class="page">
        <section class="card dist" aria-label="范围内全部请求"><${Distribution} f=${dist} /></section>
        <section class="card flush">
          <header class="card-h"><h2 class="card-t">${list.total !== null ? "共 " + Fmt.exact(list.total) + " 条" : "请求列表"}</h2>
            <${Info} text="选择一条请求查看结论、响应和诊断信息" /></header>
        ${list.pending > 0 && html`<button type="button" class="banner info newrows" onClick=${list.showNew}>
          <${Icon} name="arrow-up" />有 ${list.pending >= PAGE ? PAGE + "+" : list.pending} 条新请求，点击显示</button>`}
        ${list.error && html`<${Failed} error=${list.error} onRetry=${list.reload} />`}
        ${list.loading && !list.rows.length ? html`<${Skeleton} rows=${8} />` : (!list.error || list.rows.length > 0) &&
          html`<${RecordTable} rows=${rows} active=${id}
          onRow=${r => Router.setQuery({id: r.request_id})}
          empty=${html`<${Empty} title=${local ? "已加载结果中没有匹配“" + local + "”的请求" : "没有符合条件的请求"} />`} />`}
        ${list.next && html`<div class="more"><${Btn} busy=${list.loading} onClick=${list.more}>加载更多</${Btn}>
          <span class="muted small">已显示 ${Fmt.exact(list.rows.length)} 条</span></div>`}
      </section>
      </div>
      ${detail}
    </div>
  </section>`;
}

// The filtered list: first page, before_id paging, and new rows held back until asked for.
function useRecordList(s, f, listKey) {
  const [st, set] = useState({rows: [], next: null, total: null, loading: true, error: null, pending: 0});
  const seq = useRef(0);
  const refresh = useObservable(Refresh);
  const query = before => {
    const w = Scope.span(s);
    return Api.qs(Object.assign({from: w.from, to: w.fixed ? w.to : null, limit: PAGE, before_id: before || null}, f));
  };
  const load = () => {
    const id = ++seq.current;
    set(x => Object.assign({}, x, {loading: true, error: null}));
    Api.get("/usage/v1/records" + query()).then(
      j => id === seq.current && set({rows: j.records, next: j.next_before_id, total: j.total, loading: false, error: null, pending: 0}),
      // A failed query shows no rows of the previous one (D6): no stale total or next page.
      e => id === seq.current && !e.aborted && set({rows: [], next: null, total: null, loading: false, error: e, pending: 0}));
  };
  useEffect(load, [listKey]);
  // Auto refresh never moves rows under the reader: it only counts what is newer.
  const first = useRef(true);
  useEffect(() => {
    if (first.current) {
      first.current = false;
      return;
    }
    const id = seq.current;
    if (refresh.manual || !st.rows.length) return load();
    if (Scope.span(s).fixed) return;
    const top = st.rows[0].request_id;
    Api.get("/usage/v1/records" + query()).then(j => {
      if (id !== seq.current) return;
      const n = j.records.filter(r => r.request_id > top).length;
      set(x => Object.assign({}, x, {pending: n, total: n ? x.total : j.total}));
    }, () => {});
  }, [refresh]);
  // One page at a time: a second click before the reply would append the same page twice.
  const paging = useRef(false);
  const more = () => {
    if (paging.current || st.loading || !st.next) return;
    paging.current = true;
    const id = seq.current;
    set(x => Object.assign({}, x, {loading: true}));
    Api.get("/usage/v1/records" + query(st.next)).then(
      j => id === seq.current && set(x => Object.assign({}, x, {rows: x.rows.concat(j.records), next: j.next_before_id, loading: false})),
      e => id === seq.current && set(x => Object.assign({}, x, {loading: false, error: e})))
      .finally(() => (paging.current = false));
  };
  return Object.assign({}, st, {more, reload: load, showNew: load});
}

// D6: the chart remembers which query its data belongs to; while a new range loads it is dimmed
// and cannot be brushed, and when that load fails the old chart is not shown.
function Distribution({f}) {
  if (f.error && !f.data) return html`<${Failed} error=${f.error} onRetry=${f.reload} />`;
  if (!f.data) return html`<${Skeleton} rows=${4} />`;
  const b = f.data.summary.buckets;
  const stale = f.key !== f.depKey;
  const t = f.data.summary.total;
  const fix = (i, j) => Router.setQuery({...Scope.bounds(f.data, i, j), range: null, id: null});
  return html`<div class="dist-body stack">
    <div class="row"><b>请求分布</b><span class="muted small grow">${Scope.bucket(f.data.w) === "day" ? "每天" : "每小时"}</span>
      <b class="num">${Fmt.exact(t.count + t.prewarm_count)}</b><${Info} text="范围内全部请求，不受问题分组和更多筛选影响。拖动可固定时间段。" /></div>
    <${TrendChart} x=${b.map(x => x.start_ms)} kind="bar" height=${110} loading=${stale || f.loading} disabled=${stale}
      label="范围内全部请求分布"
      series=${[{id: "fail", label: "失败", color: "err", values: b.map(x => x.failures)},
        {id: "ok", label: "其他请求", color: "neutral", values: b.map(x => x.count + x.prewarm_count - x.failures)}]}
      hint="拖动固定时间段，点击只看该时段"
      onBrush=${fix} onClick=${fix} />
  </div>`;
}

const NEXT = {egress: "检查出口", attempts: "排查详情", detail: "查看详情", "/ui/keys": "查看用户", account: "检查订阅",
  accounts: "检查订阅", cooldown: "查看冷却", new_session: "新建会话", refresh_quota: "检查额度"};

function Status({r}) {
  const [label, tone] = OUTCOME[r.outcome] || [r.outcome || "—", ""];
  const e = r.error ? Meta.err(r.error) : null;
  return html`<span class=${cx("row status", tone && "t-" + tone)} title=${e ? e.code + (e.tip ? " · " + e.tip : "") : label}>
    <i class=${cx("dot", tone)} /><span class="mono">${r.status || "—"}</span>
    <span class="trunc">${r.rescued ? "已救回" : e?.label || label}</span></span>`;
}

function RecordTable({rows, onRow, active, empty}) {
  const peak = Math.max(1, ...rows.map(r => r.duration_ms || 0));
  const cols = [
    {label: "时间", cls: "stamp", render: r => html`<span class="num muted" title=${Fmt.full(r.ts_ms)}>${Fmt.full(r.ts_ms).slice(-8)}</span>`},
    {label: "状态", cls: "result", render: r => html`<${Status} r=${r} />`},
    {label: "模型", cls: "model", render: r => html`<div class="row"><span class="trunc" title=${r.model}>${r.model || Fmt.NONE}</span>
      <span class="muted small">${r.reasoning_effort}</span>${["priority", "fast", "flex"].includes(r.service_tier) &&
        html`<${Tag} tone="outline">${TIER_LABEL[r.service_tier]}</${Tag}>`}</div>`},
    {label: "耗时", num: true, cls: "elapsed", render: r => html`${Fmt.ms(r.duration_ms)} <span class="mini">
      <i style=${{width: Fmt.pct((r.duration_ms || 0) / peak, 1)}} /></span>`},
    {label: "订阅", cls: "subscription", render: r => html`<span class="trunc" title=${r.account}>${r.account || Fmt.NONE}</span>`},
    {label: "Token 入 / 出", cls: "volume", num: true, render: r => Fmt.isNum(r.input_tokens) || Fmt.isNum(r.output_tokens) ?
      Fmt.n(r.input_tokens) + " / " + Fmt.n(r.output_tokens) : "—"},
    {label: "重试", cls: "retry", num: true, render: r => r.retries || r.switches ?
      html`<span class="t-warn" title=${"换号 " + r.switches}>${r.retries}${r.switches > 0 && " ↻"}</span>` : "—"},
    {label: "用户", cls: "user", render: r => html`<span class="trunc" title=${r.key}>${r.key || Fmt.NONE}</span>`},
    {label: "TTFT", cls: "latency", num: true, render: r => Fmt.ms(r.ttft_ms)},
    {label: "参考费用", cls: "cost", num: true, render: r => Fmt.usd(r.cost_usd)},
    {label: "下一步", cls: "next", render: r => r.next?.length ? html`<span class="link">${NEXT[r.next[0]] || "查看详情"} ›</span>` : ""},
  ];
  return html`<${Table} label="请求列表" cols=${cols} rows=${rows} rowKey=${r => r.request_id} onRow=${onRow} active=${active} empty=${empty} />`;
}

function Detail({id, rows, onClose, inline}) {
  const idx = rows.findIndex(r => r.request_id === id);
  const move = i => Router.setQuery({id: rows[i].request_id}, {replace: true});
  const title = "请求 " + id;
  const r = rows[idx];
  const heading = r ? (OUTCOME[r.outcome]?.[0] || "请求") + " · " + r.model : title;
  const close = () => {
    onClose();
    if (inline && isId(id)) requestAnimationFrame(() => document.querySelector(`tr[data-key="${id}"]`)?.focus());
  };
  useEffect(() => {
    if (!inline) return;
    const escape = e => {
      if (e.key === "Escape" && !e.isComposing && !e.defaultPrevented && !layers.length) close();
    };
    addEventListener("keydown", escape);
    return () => removeEventListener("keydown", escape);
  }, [inline, id]);
  const tools = html`<div class="row detail-tools">
    <${Btn} kind="ghost" size="sm" icon="arrow-up" aria-label="上一条" disabled=${idx <= 0} onClick=${() => move(idx - 1)} />
    <${Btn} kind="ghost" size="sm" icon="arrow-down" aria-label="下一条" disabled=${idx < 0 || idx + 1 >= rows.length} onClick=${() => move(idx + 1)} />
    <span class="muted small num grow">${idx >= 0 ? idx + 1 + " / " + rows.length : "—"}</span>
    <${Btn} kind="ghost" size="sm" icon="link" title="复制链接" onClick=${() => copyText(location.href)} />
    <${CopyBtn} text=${id} />
  </div>`;
  const body = html`<${RecordDetail} key=${id} id=${id} />`;
  if (!inline) return html`<${Layer} kind="drawer" cls="detail" title=${heading} label=${title} tools=${tools} onClose=${close}>${body}</${Layer}>`;
  return html`<aside class="rq-aside detail card" aria-label=${title}>
    <header class="layer-h"><h2 class="layer-t">${heading}</h2>${tools}
      <${Btn} kind="ghost" icon="x" aria-label="关闭详情" onClick=${close} /></header>
    <div class="layer-b" key=${id}>${body}</div></aside>`;
}

function RecordDetail({id}) {
  const rec = useFetch(async signal => {
    const {record} = await Api.get("/usage/v1/records/" + id, {signal});
    const opt = p => Api.get(p, {signal}).catch(e => (e.status === 404 ? null : Promise.reject(e)));
    const [detail, obs] = await Promise.all([record.has_detail ? opt("/usage/v1/records/" + id + "/detail") : null,
      opt("/usage/v1/records/" + id + "/observation")]);
    return {record, detail, obs};
  }, [id], {noAuto: true});
  return rec.error ? html`<${Failed} error=${rec.error} />` : rec.data ? html`<${DetailBody} d=${rec.data} />` : html`<${Skeleton} rows=${6} />`;
}

function DetailBody({d}) {
  const r = d.record;
  const e = r.error ? Meta.err(r.error) : null;
  const o = d.obs;
  const tier = r.requested_service_tier && r.requested_service_tier !== r.service_tier ?
    (TIER_LABEL[r.requested_service_tier] || r.requested_service_tier) + " → " + (TIER_LABEL[r.service_tier] || r.service_tier || "标准") :
    TIER_LABEL[r.service_tier] || r.service_tier;
  const ttft = Fmt.isNum(r.ttft_ms);
  const part = ttft && r.duration_ms ? Math.min(1, r.ttft_ms / r.duration_ms) : 0;
  const result = OUTCOME[r.outcome] || ["未知", ""];
  return html`<div class="stack">
    <div class=${cx("banner conclusion", result[1] || "info")}>
      <div class="grow stack-s"><div class="row"><${Status} r=${r} />
        <span class="mono muted">${r.transport?.toUpperCase()}</span></div>
        ${e && html`<span>${e.tip || (r.failure_class ? "计入失败率 · " + FAILURE_LABEL[r.failure_class] : e.desc)}</span>`}
        ${r.incomplete && html`<span>未完成 · ${r.incomplete}</span>`}
        ${r.rescued && html`<span>上游中途出错，但客户端最终收到正常结果。</span>`}
        ${r.next?.includes("/ui/keys") && html`<a class="link" href="/ui/accounts?tab=keys">查看用户份额 ›</a>`}
        ${r.next?.includes("egress") && html`<a class="link" href="/ui/settings#network">检查网络与出口 ›</a>`}
      </div>
    </div>
    <div class="split timings">${[["TTFT", Fmt.ms(r.ttft_ms)], ["总耗时", Fmt.ms(r.duration_ms)],
      ["Token 输入 → 输出", Fmt.n(r.input_tokens) + " → " + Fmt.n(r.output_tokens)], ["参考费用", Fmt.usd(r.cost_usd)]]
      .map(([label, v]) => html`<div><div class="small muted">${label}</div><b class="num">${v}</b></div>`)}</div>
    <div class="stack-s small num">
      <div class="row muted"><span class="grow">0</span>${Fmt.ms(r.duration_ms)}</div>
      <span class=${cx("timeline", e && "failed")}><i style=${{width: Fmt.pct(part, 1)}} /></span>
      <div>总耗时 ${Fmt.ms(r.duration_ms)} · ${ttft ? "首字 " + Fmt.ms(r.ttft_ms) : "无 TTFT 记录"}</div>
    </div>
    ${(d.detail || e) && html`<${ErrorDetail} d=${d.detail || {}} e=${e} r=${r} />`}
    <h3>标识与元数据</h3>
    <${KV} rows=${[
      ["时间", Fmt.full(r.ts_ms)], ["记录 ID", html`<code>${r.request_id}</code> <${CopyBtn} text=${r.request_id} />`],
      ["模型", (r.model || Fmt.NONE) + (r.response_model && r.response_model !== r.model ? " → " + r.response_model : "")],
      ["推理强度", (r.reasoning_effort || "—") + (r.response_effort && r.response_effort !== r.reasoning_effort ? " → " + r.response_effort : "")],
      ["服务档位", tier],
      ["用户", r.key], ["订阅", r.first_account && r.first_account !== r.account ? r.first_account + " → " + r.account : r.account],
      ["实例", r.instance], ["传输 / 接口", r.transport + " · " + r.endpoint],
      ["HTTP 状态", r.status + (r.upstream_status ? "（上游 " + r.upstream_status + "）" : "")],
      ["重试 / 换号", r.retries + " / " + r.switches],
      ["Token", "输入 " + Fmt.exact(r.input_tokens) + "（缓存 " + Fmt.exact(r.cached_tokens) + "）· 输出 " + Fmt.exact(r.output_tokens) +
        "（推理 " + Fmt.exact(r.reasoning_tokens) + "）"],
      ["参考费用", Fmt.usd(r.cost_usd)],
      ["耗时 / 首字", Fmt.ms(r.duration_ms) + " / " + Fmt.ms(r.ttft_ms)],
      ["输出速度", Fmt.isNum(r.tps) ? Fmt.n(r.tps) + " tok/s" : null],
      ["会话", r.thread_id && html`<button type="button" class="link mono" onClick=${() => dispatch({type: "text", field: "thread",
        value: r.thread_id})}>${r.thread_id}</button>`],
      ["轮次", r.turn_id],
    ]} />
    ${o && html`<${Card} title="诊断耗时" cls="flat"><${KV} rows=${[
      ["准备", Fmt.ms(o.prep_ms)], ["获取凭据", Fmt.ms(o.cred_ms)], ["等待占用", Fmt.ms(o.hold_ms)],
      ["收到响应头（自开始）", Fmt.ms(o.headers_at_ms)], ["发送到响应头", Fmt.ms(o.send_to_headers_ms)],
      ["response_id", o.response_id && html`<code>${o.response_id}</code>`],
      ["上游请求 ID", o.upstream_request_id && html`<code>${o.upstream_request_id}</code>`],
      ["下游未完整收到", o.down_incomplete === null || o.down_incomplete === undefined ? null : o.down_incomplete ? "是" : "否"],
    ]} /></${Card}>`}
  </div>`;
}

function ErrorDetail({d, e, r}) {
  const attempts = Array.isArray(d.attempts) ? d.attempts : [];
  const headers = Object.entries(d.headers || {});
  return html`<div class="stack">
    <div class="card stack-s">
    ${e && html`<div class="row wrap small"><span class="t-err">${SOURCE_LABEL[r.err_source] || r.err_source}</span>
      <code>${e.code}</code>${FAILURE_LABEL[r.failure_class]} · ${e.label}</div>`}

    ${d.message && html`<p class="mono wrap-any">${d.message}</p>`}
    ${attempts.length > 0 && html`<ol class="attempts" aria-label="尝试链">${attempts.map((a, i) => html`<li key=${i}>
      <span class="num muted">+${Fmt.ms(a.t_ms)}</span><span class="strong">${a.account || Fmt.NONE}</span>
      <span>${a.kind}${a.status ? " " + a.status : ""}</span>${a.code && html`<span class="tag err" title=${a.code}>${Meta.err(a.code).label}</span>`}
      <span class="muted">${a.action === "switch" ? "换号" : a.action === "retry" ? "重试" : a.action === "ok" ? "成功" : a.action === "stop" ? "停止" : a.action}</span>
      ${a.body && html`<pre class="code">${a.body}</pre>`}</li>`)}</ol>`}
    ${d.upstream_request_id && html`<p class="small">上游请求 ID <code>${d.upstream_request_id}</code></p>`}
    </div>
    ${d.headers && html`<details><summary>响应头（${headers.length}）</summary>
      <pre class="code">${headers.map(([k, v]) => k + ": " + v).join("\n")}</pre></details>`}
    ${(d.body != null || d.body_len != null) && html`<details><summary>响应体${d.truncated ? "（已截断，共 " + Fmt.bytes(d.body_len) + "）" : ""}</summary>
      <pre class="code">${d.body || "无响应内容"}</pre></details>`}
  </div>`;
}
