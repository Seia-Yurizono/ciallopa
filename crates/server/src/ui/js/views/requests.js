"use strict";
// Requests (/ui/requests). Two clearly separated parts: the distribution of *all* requests in the
// scope (chart, brush to fix a time span) and below it the *filtered* result (problem tabs, search,
// request conditions, cause chips, a six-column table, paging by before_id, new rows held behind a
// notice). The top bar's time range and 筛选 apply to both. Filters live in the URL and change through
// one reducer (rqPatch). Entity filters are multi-valued (the 筛选 panel, one chip per value). The
// search box has three interactions:
//   - entity selection: model / user / subscription / instance candidates match loosely, the
//     chosen one is added to that dimension and filters exactly (exact_* = 1);
//   - text conditions: a session id fragment or an error code;
//   - a local filter over the rows already loaded (no query).
// Candidates rank as: a 16-hex request id → exact hits in any field → score (no fixed group order).

const PROBLEMS = [["all", "全部"], ["error", "失败"], ["upstream", "上游出错"], ["unfinished", "未完成"]];
const OUTCOME = {completed: ["成功", "ok"], failed: ["失败", "err"], cancelled: ["取消", ""], incomplete: ["未完成", "warn"],
  unknown: ["未知", ""], prewarm: ["预热", ""]};
const RQ_KEYS = ["problem", "cause", "failure_class", "error", "source", "thread", "tier", "retried", "downgraded", "include_prewarm"];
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
    case "entity": {
      const now = Scope.read(Router.cur().query)[a.field];
      return Object.assign({id: null}, Scope.pick(a.field, [...new Set(now.concat(a.value))]));
    }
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
  for (const k of RQ_KEYS) if (k !== "include_prewarm" && q.get(k)) o[k] = q.get(k);
  if (o.problem === "all") delete o.problem;
  if (q.get("include_prewarm") !== "1") o.exclude_prewarm = "1";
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

// Labels seen in the active time window, loaded on open and again for another window or a refresh.
function useCandidates(open, s, accounts) {
  const [src, set] = useState(null);
  const refresh = useObservable(Refresh);
  const win = [s.range, s.from, s.to].join(":");
  const lastRefresh = useRef(refresh.n);
  useEffect(() => {
    const background = refresh.n !== lastRefresh.current && !refresh.manual;
    lastRefresh.current = refresh.n;
    if (!open) return;
    let live = true;
    loadScopeValues(s, 0, background).then(v => live && set({win, v}), e => live && fail(e, "读取候选项"));
    return () => { live = false; };
  }, [open, win, refresh.n]);
  return useMemo(() => {
    const data = src?.win === win ? src.v : null;
    const email = new Map(accounts.map(a => [a.id, a.email]));
    const out = [];
    for (const field of Scope.ENTITY) {
      for (const v of data?.[field] || []) {
        out.push({field, value: v.value, alt: field === "account" ? email.get(v.value) : undefined, count: v.count || 0});
      }
    }
    return out;
  }, [src, win, accounts]);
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
  top.push({kind: "local", value: t, label: "在已加载记录中查找"});
  return top;
}

function SearchBox({s, onLocal, accounts}) {
  const [text, setText] = useState("");
  const [open, setOpen] = useState(false);
  const [act, setAct] = useState(0);
  const cands = useCandidates(open, s, accounts);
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
  useEffect(() => {
    if (show) document.getElementById("rq-s-" + act)?.scrollIntoView({block: "nearest"});
  }, [show, act]);
  return html`<div class="search rq-search" onFocusOut=${e => !e.currentTarget.contains(e.relatedTarget) && setOpen(false)}>
    <${Icon} name="search" />
    <input class="input" type="search" role="combobox" aria-label="搜索请求" aria-expanded=${show ? "true" : "false"}
      aria-controls="rq-sugg" aria-autocomplete="list" aria-describedby="rq-search-hint" placeholder="搜索请求" value=${text}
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
    <div class=${cx("sugg sugg-hint small muted", !(open && !text.trim()) && "hide")} id="rq-search-hint">
      可搜记录 ID、模型、API Key、订阅、实例、错误码、会话；其他词只查已加载记录</div>
  </div>`;
}

// Edits a draft like 筛选: 应用 or Enter commits it as one URL change; ✕, Esc and outside clicks discard it.
const NO_CONDITIONS = {tier: "", downgraded: false, retried: false, include_prewarm: false, source: []};
function MoreFilters({q}) {
  const [anchor, open] = useState(null);
  const [d, setD] = useState(NO_CONDITIONS);
  const v = k => q.get(k) || "";
  const n = ["tier", "downgraded", "retried", "source", "include_prewarm"].filter(v).length;
  const toggle = e => {
    if (anchor) return open(null);
    setD({tier: v("tier"), downgraded: v("downgraded") === "1", retried: v("retried") === "1",
      include_prewarm: v("include_prewarm") === "1", source: v("source") ? v("source").split(",") : []});
    open(e.currentTarget);
  };
  const apply = () => {
    Router.setQuery({tier: d.tier || null, downgraded: d.downgraded || null, retried: d.retried || null,
      include_prewarm: d.include_prewarm || null, source: d.source.join(",") || null, id: null});
    open(null);
  };
  const key = e => {
    if (e.key === "Enter" && !e.isComposing && !e.target.closest("button")) {
      e.preventDefault();
      apply();
    }
  };
  const blank = !d.tier && !d.downgraded && !d.retried && !d.include_prewarm && !d.source.length;
  const flag = (k, label) => html`<${Switch} row label=${label} checked=${d[k]} onChange=${on => setD({...d, [k]: on})} />`;
  return html`<${Btn} cls=${cx("scope-btn", n && "set")} size="sm" icon="settings" aria-haspopup="dialog"
      aria-expanded=${String(!!anchor)} onClick=${toggle}>
      请求条件${n > 0 && html`<span class="filter-count num">${n}</span>`}</${Btn}>
    ${anchor && html`<${Layer} kind="popup" anchor=${anchor} cls="filters" title="请求条件" onClose=${() => open(null)} onKeyDown=${key}
      foot=${html`<${Btn} kind="ghost" size="sm" disabled=${blank} onClick=${() => setD(NO_CONDITIONS)}>清空</${Btn}>
        <span class="grow" /><${Btn} kind="primary" size="sm" onClick=${apply}>应用</${Btn}>`}>
      <div class="cond"><span class="muted small">服务档位</span>
        <${Seg} label="服务档位" value=${d.tier} options=${TIERS.map(([value, label]) => ({value, label}))} onChange=${k => setD({...d, tier: k})} /></div>
      <div class="cond" role="group" aria-label="错误来源"><span class="muted small">错误来源（可多选）</span>
        <div class="chips">${Object.entries(SOURCE_LABEL).map(([k, l]) => html`<button type="button" class=${cx("pill", d.source.includes(k) && "on")}
          role="checkbox" aria-checked=${String(d.source.includes(k))}
          onClick=${() => setD({...d, source: d.source.includes(k) ? d.source.filter(x => x !== k) : d.source.concat(k)})}>${l}</button>`)}</div></div>
      <div class="cond flags"><span class="muted small">附加条件</span>
        ${flag("downgraded", "档位降级")}${flag("retried", "重试 / 换订阅")}${flag("include_prewarm", "含预热")}</div>
    </${Layer}>`}`;
}

// ---------- page ----------
function Requests({route, accounts}) {
  const q = route.query;
  const s = Scope.read(q);
  const f = Object.assign(Scope.filters(s), rqParams(q));
  const problem = q.get("problem") || "all";
  const id = q.get("id") || "";
  const [local, setLocal] = useState("");
  const listKey = JSON.stringify([s.range, s.from, s.to, f]);
  const list = useRecordList(s, f, listKey);
  const includePrewarm = q.get("include_prewarm") === "1";
  const scopeOnly = Scope.filters(s);
  const dist = useFetch(async opts => {
    const w = Scope.span(s);
    const j = await Api.get("/usage/v1/summary" + Api.qs(Object.assign({from: w.from, to: w.to, group: "", bucket: Scope.bucket(w),
      tz: -new Date().getTimezoneOffset(), exclude_prewarm: includePrewarm ? null : 1}, scopeOnly)), opts);
    return Object.assign(j, {w});
  }, [s.range, s.from, s.to, scopeOnly, includePrewarm], {clearOnError: true});
  const countsQ = Object.assign({}, f);
  delete countsQ.problem;
  delete countsQ.cause;
  const counts = useFetch(opts => {
    const w = Scope.span(s);
    return Api.get("/usage/v1/records/counts" + Api.qs(Object.assign({from: w.from, to: w.fixed ? w.to : null}, countsQ)), opts);
  }, [s.range, s.from, s.to, countsQ]);
  const c = counts.key === counts.depKey ? counts.data : null;
  const causes = c && c.causes && c.causes[problem] ? Object.entries(c.causes[problem]) : [];
  const chips = filterChips(q, accounts);
  const clearAll = () => {
    setLocal("");
    dispatch({type: "reset"});
  };
  const rows = local ? list.rows.filter(r => [r.request_id, r.model, r.key, r.account, r.instance, r.error, Meta.err(r.error).label, r.thread_id]
    .some(v => v && String(v).toLowerCase().includes(local.toLowerCase()))) : list.rows;
  const filtered = chips.length > 0 || !!local;
  return html`<div class="page rq">
    <section class="card dist" aria-label="请求分布"><${Distribution} f=${dist} includePrewarm=${includePrewarm} /></section>
    <section class="card flush rq-list" aria-label="筛选结果">
      <div class="rq-h">
        <${Tabs} label="问题分组" value=${problem} onChange=${v => dispatch({type: "problem", value: v})}
          options=${PROBLEMS.map(([v, l]) => ({value: v, label: l, count: c ? c[v] : null, tone: v === "error" && c?.error > 0 ? "danger" : null}))} />
        <div class="rq-tools">
          ${list.total !== null && html`<span class="rq-total small muted num">共 ${Fmt.exact(list.total)} 条</span>`}
          <${SearchBox} s=${s} accounts=${accounts} onLocal=${setLocal} />
          <${MoreFilters} q=${q} />
        </div>
        ${problem !== "all" && causes.length > 0 && html`<div class="causes" role="group" aria-label="原因">
          <button type="button" class=${cx("pill", !q.get("cause") && "on")} aria-pressed=${!q.get("cause") ? "true" : "false"}
            onClick=${() => dispatch({type: "cause", value: null})}>全部原因</button>
          ${causes.map(([k, n]) => html`<button type="button" key=${k} class=${cx("pill", q.get("cause") === k && "on")}
            aria-pressed=${q.get("cause") === k ? "true" : "false"} disabled=${!n && q.get("cause") !== k}
            onClick=${() => dispatch({type: "cause", value: q.get("cause") === k ? null : k})}>${CAUSE_LABEL[problem + "." + k] || k}
            <span class="num muted">${Fmt.exact(n)}</span></button>`)}</div>`}
        ${filtered && html`<div class="chips" role="group" aria-label="筛选条件">
          ${chips.map(ch => html`<${Chip} key=${ch.id} label=${ch.label} value=${ch.value} title=${ch.title}
            onRemove=${() => dispatch({type: "chip", chip: ch})} />`)}
          ${local && html`<${Chip} label="仅已加载" value=${local} onRemove=${() => setLocal("")} />`}
          <button type="button" class="link small" onClick=${clearAll}>清除筛选</button></div>`}
      </div>
      ${list.pending > 0 && html`<button type="button" class="newrows" onClick=${list.showNew}>
        <${Icon} name="arrow-up" />${list.pending >= PAGE ? PAGE + "+" : list.pending} 条新请求</button>`}
      ${list.error && html`<div class="card-pad"><${Failed} error=${list.error} onRetry=${list.reload} /></div>`}
      ${list.loading && !list.rows.length ? html`<${Skeleton} variant="table" rows=${8} />` : (!list.error || list.rows.length > 0) &&
        html`<${RecordTable} rows=${rows} active=${id}
        onRow=${r => Router.setQuery({id: r.request_id}, {replace: !!id})}
        empty=${html`<${Empty} title=${local ? "已加载记录中没有匹配“" + local + "”的请求" : "没有符合条件的请求"}
          action=${filtered ? {label: "清除筛选", onClick: clearAll} : null} />`} />`}
      ${list.next && html`<div class="more"><${Btn} busy=${list.loading} onClick=${list.more}>加载更多</${Btn}>
        <span class="muted small num">已显示 ${Fmt.exact(list.rows.length)} 条</span></div>`}
    </section>
    ${id && html`<${Detail} id=${id} rows=${rows} onClose=${() => Router.setQuery({id: null})} />`}
  </div>`;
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
  const load = (background = false) => {
    const id = ++seq.current;
    set(x => Object.assign({}, x, {loading: true, error: null}));
    Api.get("/usage/v1/records" + query(), {background}).then(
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
    if (refresh.manual || !st.rows.length) return load(!refresh.manual);
    if (Scope.span(s).fixed) return;
    const top = st.rows[0].request_id;
    Api.get("/usage/v1/records" + query(), {background: true}).then(j => {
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
  return Object.assign({}, st, {more, reload: () => load(), showNew: () => load()});
}

// D6: the chart remembers which query its data belongs to; while a new range loads it is dimmed
// and cannot be brushed, and when that load fails the old chart is not shown.
const DIST_SERIES = [{id: "fail", label: "失败", color: "err", read: x => x.failures},
  {id: "ok", label: "其他请求", color: "neutral", read: x => x.count + x.prewarm_count - x.failures}];
function Distribution({f, includePrewarm}) {
  if (f.error && !f.data) return html`<${Failed} error=${f.error} onRetry=${f.reload} />`;
  if (!f.data) return html`<${Skeleton} variant="chart" size="sm" />`;
  const b = f.data.summary.buckets;
  const stale = f.key !== f.depKey;
  const t = f.data.summary.total;
  const fix = (i, j) => Router.setQuery({...Scope.bounds(f.data, i, j), range: null, id: null});
  return html`<div class="dist-body">
    <div class="dist-h"><h2 class="card-t">请求分布<span class="card-hint">${Scope.bucket(f.data.w) === "day" ? "按天" : "按小时"}</span></h2>
      <${Info} title="请求分布" text=${includePrewarm
        ? "柱状图展示时间与实体筛选内的全部流量（含预热），不随下方问题分组变化。"
        : "柱状图展示时间与实体筛选内的业务流量（不含预热），不随下方问题分组变化。"} />
      <span class="chart-legend">${DIST_SERIES.map(x => html`<span class="legend-item" key=${x.id}>
        <i class=${"legend-key sw-" + x.color} />${x.label}</span>`)}</span>
      <span class="dist-n small muted num">${Fmt.exact(t.count)} 条请求${t.prewarm_count > 0 ? " · 另含 " + Fmt.exact(t.prewarm_count) + " 条预热" : ""}</span></div>
    <${TrendChart} x=${b.map(x => x.start_ms)} kind="bar" height=${72} ticks=${2} legend=${false} loading=${stale || f.loading} disabled=${stale}
      label="请求分布图"
      series=${DIST_SERIES.map(({read, ...x}) => ({...x, values: b.map(read)}))}
      onBrush=${fix} onClick=${fix} />
  </div>`;
}

// The server's suggested next steps (record.next, most useful first) → [label, link]. `attempts` and
// `detail` name what the drawer already shows, so they have no entry.
function nextSteps(r) {
  const account = "/ui/accounts" + (r.account ? "?account=" + encodeURIComponent(r.account) : "");
  const steps = {egress: ["检查网络与出口", "/ui/settings#network"], "/ui/keys": ["查看 API Key", "/ui/keys"],
    account: ["检查订阅", account], cooldown: ["查看冷却", account], refresh_quota: ["检查额度", account],
    accounts: ["查看全部订阅", "/ui/accounts"], new_session: ["新建会话后重试"]};
  return (r.next || []).map(k => steps[k]).filter(Boolean);
}

function Status({r}) {
  const [label, tone] = OUTCOME[r.outcome] || [r.outcome || "—", ""];
  const e = r.error ? Meta.err(r.error) : null;
  return html`<span class=${cx("row status", tone && "t-" + tone)} title=${e ? e.code + (e.tip ? " · " + e.tip : "") : label}>
    <i class=${cx("dot", tone)} /><span class="mono">${r.status || "—"}</span>
    <span class="trunc">${r.rescued ? "已救回" : e?.label || label}</span></span>`;
}

// "重试 1 次，换订阅 2 次", or "" for a request that needed neither.
const retryText = r => [r.retries > 0 && "重试 " + r.retries + " 次", r.switches > 0 && "换订阅 " + r.switches + " 次"]
  .filter(Boolean).join("，");

// 耗时 bar: length is the duration against the longest on the page (linear, at least 4 % so it
// stays visible); a known TTFT is the lighter lead-in, generation the solid rest. Failures are red.
function Elapsed({r, peak}) {
  const len = Math.max(4, Math.min(100, (r.duration_ms || 0) / peak * 100));
  const ttft = Fmt.isNum(r.ttft_ms) && r.duration_ms > 0 ? Math.min(100, r.ttft_ms / r.duration_ms * 100) : 0;
  return html`<span class=${cx("mini rq-bar", r.outcome === "failed" && "failed")}>
    <i style=${{width: len + "%", "--ttft": ttft + "%"}} /></span>`;
}

function RecordTable({rows, onRow, active, empty}) {
  const peak = Math.max(1, ...rows.map(r => r.duration_ms || 0));
  // One format for the whole column: dates appear as soon as any loaded row is not from today.
  const today = Fmt.day(Date.now());
  const multiDay = rows.some(r => Fmt.day(r.ts_ms) !== today);
  const cols = [
    {label: "时间", cls: cx("stamp", multiDay && "wide"), render: r => html`<span class="num muted" title=${Fmt.full(r.ts_ms)}>${
      multiDay ? Fmt.time(r.ts_ms, true) : Fmt.full(r.ts_ms).slice(-8)}</span>`},
    {label: "状态", cls: "result", render: r => html`<div class="row"><${Status} r=${r} />
      ${retryText(r) && html`<span class="t-warn small num" title=${retryText(r)}>↻${(r.retries || 0) + (r.switches || 0)}</span>`}</div>`},
    {label: "模型", cls: "model", render: r => {
      const effort = r.response_effort || r.reasoning_effort;
      return html`<div class="row"><span class="trunc" title=${r.model}>${r.model || Fmt.NONE}</span>
        ${effort && html`<span class="muted small">${effort}</span>`}${["priority", "fast", "flex"].includes(r.service_tier) &&
          html`<${Tag}>${TIER_LABEL[r.service_tier]}</${Tag}>`}</div>`;
    }},
    {label: "API Key", cls: "user", render: r => html`<span class="trunc" title=${r.key}>${r.key || Fmt.NONE}</span>`},
    {label: "订阅", cls: "subscription", render: r => html`<span class="trunc" title=${r.account}>${r.account || Fmt.NONE}</span>`},
    {label: "耗时", num: true, cls: "elapsed", render: r => html`<span class="row" title=${"TTFT " + Fmt.ms(r.ttft_ms) + " · 总耗时 " + Fmt.ms(r.duration_ms)}>
      <${Elapsed} r=${r} peak=${peak} /><span>${Fmt.ms(r.duration_ms)}</span></span>`},
  ];
  return html`<${Table} label="请求列表" cols=${cols} rows=${rows} rowKey=${r => r.request_id} onRow=${onRow} active=${active} empty=${empty} />`;
}

// One overlay drawer at every width: it never narrows the list. From 768 px it is not modal, so
// another row switches the record; below that it is a full-screen dialog. Closing returns focus to
// the row of the record on screen.
function Detail({id, rows, onClose}) {
  const phone = useMedia("(max-width: 767px)");
  const idx = rows.findIndex(r => r.request_id === id);
  const move = i => {
    const to = rows[i].request_id;
    Router.setQuery({id: to}, {replace: true});
    requestAnimationFrame(() => document.querySelector(`tr[data-key="${CSS.escape(to)}"]`)?.scrollIntoView({block: "nearest"}));
  };
  // The dialog is named by its id (stable for links and tests); the visible title is the model.
  const title = "请求 " + id;
  const r = rows[idx];
  const heading = r?.model || "请求";
  // The drawer returns focus to the row it was opened from; move it to the row on screen unless
  // the reader has already gone elsewhere (an input, another control).
  const close = () => {
    onClose();
    if (isId(id)) requestAnimationFrame(() => {
      const at = document.activeElement;
      if (!at || at === document.body || at.matches("tr[data-key]")) document.querySelector(`tr[data-key="${id}"]`)?.focus({preventScroll: true});
    });
  };
  // Stepping through the list: arrows in the header, on phones a bar in reach of the thumb.
  const step = (label, icon, to, off) => html`<${Btn} kind="ghost" size=${phone ? null : "sm"} icon=${icon} title=${label} aria-label=${label}
    disabled=${off} onClick=${() => move(to)}>${phone && label}</${Btn}>`;
  const prev = step("上一条", phone ? "back" : "arrow-up", idx - 1, idx <= 0);
  const next = step("下一条", phone ? "chevron-right" : "arrow-down", idx + 1, idx < 0 || idx + 1 >= rows.length);
  const at = html`<span class="muted small num nowrap">${idx >= 0 ? idx + 1 + " / " + rows.length : Fmt.NONE}</span>`;
  const link = html`<${Btn} kind="ghost" size="sm" icon="link" title="复制链接" aria-label="复制链接" onClick=${() => copyText(location.href)} />`;
  return html`<${Layer} kind="drawer" modal=${phone} cls="detail" title=${heading} label=${title} onClose=${close}
    tools=${html`<div class="detail-tools">${!phone && html`${at}${prev}${next}`}${link}</div>`}
    foot=${phone && html`${prev}${at}${next}`}>
    <${RecordDetail} key=${id} id=${id} /></${Layer}>`;
}

function RecordDetail({id}) {
  const rec = useFetch(async opts => {
    const {record} = await Api.get("/usage/v1/records/" + id, opts);
    const opt = p => Api.get(p, opts).catch(e => (e.status === 404 ? null : Promise.reject(e)));
    const [detail, obs] = await Promise.all([record.has_detail ? opt("/usage/v1/records/" + id + "/detail") : null,
      opt("/usage/v1/records/" + id + "/observation")]);
    return {record, detail, obs};
  }, [id], {noAuto: true});
  return rec.error ? html`<${Failed} error=${rec.error} />` : rec.data ? html`<${DetailBody} d=${rec.data} />` : html`<${Skeleton} variant="group" rows=${3} />`;
}

// What happened, to whom and when, what it means and where to go next.
const VERDICT_ICON = {ok: "check", err: "alert", warn: "alert"};
function Verdict({r, e}) {
  const [label, tone] = OUTCOME[r.outcome] || [r.outcome || Fmt.NONE, ""];
  const settled = !["failed", "cancelled", "incomplete", "unknown"].includes(r.outcome);
  const account = r.first_account && r.first_account !== r.account ? r.first_account + " → " + r.account : r.account;
  const notes = [e?.tip, r.incomplete && "未完成（" + r.incomplete + "）",
    r.rescued && (r.switches > 0 ? "上游曾出错，已换订阅救回" : "上游曾出错，已重试救回")].filter(Boolean);
  const next = nextSteps(r);
  return html`<${Section} label="结论" cls="verdict">
    <div class=${cx("hero", tone)}>
      <span class="hero-i"><${Icon} name=${VERDICT_ICON[tone] || "info"} /></span>
      <div class="grow"><b class="hero-t">${r.rescued ? "已救回" : e?.label || label}</b>
        <span class="hero-s">${[r.key, account].filter(Boolean).join(" · ")}<span class="nowrap">${" · "}${Fmt.rel(r.ts_ms)}</span></span></div>
      <span class="hero-c mono num">${r.status || Fmt.NONE}</span>
    </div>
    ${(notes.length > 0 || !settled) && html`<div class="hero-p">${notes.map(text => html`<p key=${text}>${text}</p>`)}
      ${!settled && html`<p class="small muted">${r.failure_class ?
        "计入失败率（" + (FAILURE_LABEL[r.failure_class] || r.failure_class) + "）" : "不计入失败率"}</p>`}</div>`}
    ${next.map(([text, href]) => href ? html`<${LinkRow} key=${text} title=${text} href=${href} />` :
      html`<div class="cell" key=${text}>${text}</div>`)}
  </${Section}>`;
}

// Where the time and the tokens went, then what it cost.
function Consumption({r}) {
  const ttft = Fmt.isNum(r.ttft_ms) ? Math.min(r.ttft_ms, r.duration_ms || 0) : null;
  const used = Fmt.isNum(r.input_tokens) || Fmt.isNum(r.output_tokens);
  const cached = Math.min(r.cached_tokens || 0, r.input_tokens || 0), fresh = (r.input_tokens || 0) - cached;
  const part = (label, value, fmt, cls) => ({label, value, text: fmt(value), cls});
  return html`<${Section} title="耗时与用量">
    <${Parts} label="总耗时" value=${Fmt.ms(r.duration_ms)} note=${ttft === null ? "无 TTFT 记录" : null}
      parts=${ttft === null ? [] : [part("TTFT", ttft, Fmt.ms, "p-lead"), part("生成", r.duration_ms - ttft, Fmt.ms, "p-main")]} />
    ${used && html`<${Parts} label="Token" value=${Fmt.n(tokens(r))} title=${Fmt.exact(tokens(r))}
      parts=${[part("缓存输入", cached, Fmt.n, "p-lead"), part(cached > 0 ? "新输入" : "输入", fresh, Fmt.n, "p-main"),
        part("输出", r.output_tokens, Fmt.n, "p-out")]} />`}
    <${KV} rows=${[
      ["参考费用", r.price_status === "unknown_price" ? html`<span title=${UNPRICED}>${Fmt.usd(r.cost_usd)}</span>` : Fmt.usd(r.cost_usd)],
      // Image requests return one final result; a generation speed would mean nothing.
      r.endpoint !== "images" && Fmt.isNum(r.tps) && ["输出速度", Fmt.tps(r.tps)],
    ]} />
  </${Section}>`;
}

function DetailBody({d}) {
  const r = d.record, o = d.obs;
  const e = r.error ? Meta.err(r.error) : null;
  const changed = (from, to) => from && to && from !== to ? from + " → " + to : to || from;
  const tierName = t => TIER_LABEL[t] || t || "标准";
  const id = (value, what) => value && html`<${IdValue} id=${value} label=${what} />`;
  const withPart = (total, part, label) => Fmt.isNum(total) ? Fmt.exact(total) + (part > 0 ? " · " + label + " " + Fmt.exact(part) : "") : null;
  const observed = o && [
    ["准备", Fmt.ms(o.prep_ms)], ["获取凭据", Fmt.ms(o.cred_ms)], ["等待占用", Fmt.ms(o.hold_ms)],
    ["响应头到达", Fmt.ms(o.headers_at_ms)], ["首包等待", Fmt.ms(o.send_to_headers_ms)],
    ["响应 ID", id(o.response_id, "响应 ID")], ["上游请求 ID", id(o.upstream_request_id, "上游请求 ID")],
    ["客户端未收全", o.down_incomplete == null ? null : o.down_incomplete ? "是" : "否"],
  ].filter(([, v]) => hasValue(v));
  // Grouped by question: which request, asked for what, on what path.
  const groups = [[
    ["时间", Fmt.full(r.ts_ms)], ["记录 ID", id(r.request_id, "记录 ID")],
    ["会话", r.thread_id && html`<button type="button" class="link mono" title=${"只看会话 " + r.thread_id} onClick=${() =>
      dispatch({type: "text", field: "thread", value: r.thread_id})}>${midId(r.thread_id)}</button>`],
    ["轮次", r.turn_id && html`<code title=${r.turn_id}>${midId(r.turn_id)}</code>`],
  ], [
    ["模型", changed(r.model, r.response_model)],
    ["推理强度", changed(r.reasoning_effort, r.response_effort)],
    ["服务档位", r.requested_service_tier && r.requested_service_tier !== r.service_tier ?
      tierName(r.requested_service_tier) + " → " + tierName(r.service_tier) : r.service_tier && tierName(r.service_tier)],
    ["输入 Token", withPart(r.input_tokens, r.cached_tokens, "缓存")],
    ["输出 Token", withPart(r.output_tokens, r.reasoning_tokens, "推理")],
    ["图片 Token", r.image_usage && html`<${ImageTokens} u=${r.image_usage} />`],
  ], [
    ["API Key", r.key], ["订阅", changed(r.first_account, r.account)], ["实例", r.instance],
    ["传输 / 接口", [r.transport, r.endpoint].filter(Boolean).join(" · ")],
    ["HTTP 状态", (r.status || Fmt.NONE) + (r.upstream_status ? " · 上游 " + r.upstream_status : "")],
    ["重试 / 换订阅", retryText(r)],
  ]];
  return html`<${Verdict} r=${r} e=${e} /><${Consumption} r=${r} />
    <${ErrorDetail} d=${d.detail || {}} e=${e} r=${r} o=${o} />
    <${Section} title="请求详情" plain><div class="groups">${groups.map((rows, i) => kvRows(rows, true).length > 0 &&
      html`<div class="group" key=${i}><${KV} sparse rows=${rows} /></div>`)}</div></${Section}>
    ${observed?.length > 0 && html`<${Section} title="诊断耗时"><${KV} rows=${observed} /></${Section}>`}`;
}

const UNPRICED = "无价格或无法拆分图片 Token";
// Image token split within the totals; 2 = split unknown, 3 = conflicting usage snapshots.
const IMAGE_STATE = {2: "拆分未知", 3: "快照冲突"};
function ImageTokens({u}) {
  const n = v => (Fmt.isNum(v) ? Fmt.exact(v) : Fmt.NONE);
  return html`<span class="num">入 ${n(u.input)}（缓存 ${n(u.cached)}）→ 出 ${n(u.output)}</span>${IMAGE_STATE[u.state] &&
    html` <span class="muted small">${IMAGE_STATE[u.state]}</span>`}`;
}

// What the conclusion above does not say: source and code, the upstream's own message (not the English
// restatement of the label), the attempt chain, and an upstream id only when 诊断耗时 has another one.
// Nothing at all for a request without any of them.
const ACTION = {switch: ["换订阅", "warn"], retry: ["重试", "warn"], ok: ["成功", "ok"], stop: ["停止", "err"]};
function ErrorDetail({d, e, r, o}) {
  const attempts = Array.isArray(d.attempts) ? d.attempts : [];
  const headers = Object.entries(d.headers || {});
  const message = d.message !== e?.desc && d.message;
  const upstreamId = d.upstream_request_id !== o?.upstream_request_id && d.upstream_request_id;
  const hasBody = d.body != null || d.body_len != null;
  if (!e && !message && !attempts.length && !upstreamId && !headers.length && !hasBody) return null;
  const raw = text => html`<${CopyBtn} text=${text} /><pre class="code">${text}</pre>`;
  const headerText = headers.map(([k, v]) => k + ": " + v).join("\n");
  return html`<${Section} title="错误与尝试">
    ${e && html`<div class="cell err-code"><${Tag} tone=${r.outcome === "failed" ? "err" : null}>${SOURCE_LABEL[r.err_source] || r.err_source}</${Tag}>
      <code class="grow">${e.code}</code><${CopyBtn} text=${e.code} what="错误码" /></div>`}
    ${message && html`<div class="err-msg"><p class="code">${message}</p></div>`}
    ${attempts.length > 0 && html`<ol class="attempts" aria-label="尝试链">${attempts.map((a, i) => {
      const [action, tone] = ACTION[a.action] || [a.action, ""];
      return html`<li key=${i}><i class=${cx("dot", a.action === "ok" ? "ok" : a.code || a.status >= 400 ? "err" : "")} />
        <div class="attempt-h"><b class="trunc grow">${a.account || Fmt.NONE}</b>${action && html`<${Tag} tone=${tone}>${action}</${Tag}>`}</div>
        <div class="attempt-s"><span class="num">+${Fmt.ms(a.t_ms)}</span><span>${a.kind}${a.status ? " " + a.status : ""}</span>
          ${a.code && html`<span class="t-err" title=${a.code}>${Meta.err(a.code).label}</span>`}</div>
        ${a.body && html`<pre class="code">${a.body}</pre>`}</li>`;
    })}</ol>`}
    ${upstreamId && html`<${KV} rows=${[["上游请求 ID", html`<${IdValue} id=${upstreamId} label="上游请求 ID" />`]]} />`}
    ${headers.length > 0 && html`<${Fold} title="响应头" value=${headers.length + " 项"}>${raw(headerText)}</${Fold}>`}
    ${hasBody && html`<${Fold} title="响应体" value=${d.truncated ? "已截断，共 " + Fmt.bytes(d.body_len) : null}>${
      d.body ? raw(d.body) : html`<pre class="code">无响应内容</pre>`}</${Fold}>`}
  </${Section}>`;
}
