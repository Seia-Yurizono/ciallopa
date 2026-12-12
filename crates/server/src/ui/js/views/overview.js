"use strict";
// Overview (/ui) and the scope bar shared with Requests. Four headline KPIs, the trend chart with a
// metric switch, failure classes, a grouped table whose rows drill into Requests with exact
// filters, performance detail and the latest errors. Every number comes from the backend.

// ---------- vocabulary shared by Overview and Requests (backend enums, not error codes) ----------
const FAILURE_CLASSES = [
  ["quota", "额度", "warn"], ["rate_limit", "限流", "s4"], ["request", "请求内容", "s3"], ["upstream", "上游", "err"],
  ["network", "网络", "s2"], ["stream", "流中断", "s1"], ["local", "本地", "other"], ["other", "其他", "neutral"]];
const FAILURE_LABEL = Object.fromEntries(FAILURE_CLASSES.map(([k, l]) => [k, l]));
const SOURCE_LABEL = {client: "客户端", local: "本地", network: "网络", upstream: "上游", stream: "流"};
const TIER_LABEL = {priority: "Fast", fast: "Fast", flex: "Flex", standard: "标准", default: "标准"};
const CAUSE_LABEL = {
  "error.quota": "额度", "error.rate_limit": "限流", "error.request": "请求内容", "error.upstream": "上游",
  "error.network": "网络 / 出口代理", "error.gateway": "ciallopa", "error.stream": "流中断",
  "upstream.unrescued": "未救回", "upstream.rescued": "已救回",
  "unfinished.client_closed": "客户端断开", "unfinished.reconnect": "需重连", "unfinished.truncated": "上游截断",
  "unfinished.content_filter": "内容过滤", "unfinished.unconfirmed": "未确认结束"};
const GROUPS = [["model", "模型"], ["key", "用户"], ["account", "订阅"], ["instance", "实例"]];

// Every active filter of a URL as a removable chip; every removal goes through the request-filter
// reducer (rqPatch, requests.js), which clears every field the chip stands for.
function filterChips(q) {
  const s = Scope.read(q);
  const out = [];
  if (s.from !== null) out.push({id: "time", label: "固定时间", value: Fmt.time(s.from) + " – " + Fmt.time(s.to), clear: {from: null, to: null}});
  for (const k of Scope.ENTITY) {
    if (!s[k]) continue;
    const exact = k === "account" || s["exact_" + k];
    out.push({id: k, label: Scope.ENTITY_LABEL[k] + (exact ? "" : "（包含）"), value: s[k], clear: Scope.clear(k)});
  }
  const v = k => q.get(k) || "";
  if (v("failure_class")) out.push({id: "failure_class", label: "失败", value: FAILURE_LABEL[v("failure_class")] || v("failure_class"),
    clear: {failure_class: null}});
  if (v("error")) out.push({id: "error", label: "错误", value: Meta.err(v("error")).label + " · " + v("error"), clear: {error: null}});
  if (v("source")) out.push({id: "source", label: "错误来源", value: v("source").split(",").map(x => SOURCE_LABEL[x] || x).join("、"),
    clear: {source: null}});
  if (v("thread")) out.push({id: "thread", label: "会话", value: v("thread"), clear: {thread: null}});
  if (v("tier")) out.push({id: "tier", label: "服务档位", value: TIER_LABEL[v("tier")] || v("tier"), clear: {tier: null}});
  if (v("retried") === "1") out.push({id: "retried", label: "重试或换号", value: "是", clear: {retried: null}});
  if (v("downgraded") === "1") out.push({id: "downgraded", label: "档位降级", value: "是", clear: {downgraded: null}});
  if (v("exclude_prewarm") === "1") out.push({id: "exclude_prewarm", label: "预热", value: "不含", clear: {exclude_prewarm: null}});
  return out;
}
// Overview numbers exclude prewarm, so every drill-down into Requests does too (totals reconcile).
function rqHref(s, patch) {
  const q = new URLSearchParams();
  if (s.from !== null) {
    q.set("from", s.from);
    q.set("to", s.to);
  } else q.set("range", s.range);
  const base = Object.assign({exclude_prewarm: 1}, Scope.filters(s), patch);
  for (const k in base) if (base[k] !== null && base[k] !== undefined && base[k] !== "") q.set(k, base[k]);
  return "/ui/requests?" + q.toString();
}

// The time range and (unless the page lists them itself) the active filters.
function ScopeBar({route, children, chips: own}) {
  const s = Scope.read(route.query);
  const chips = own === false ? [] : filterChips(route.query);
  return html`<div class="scopebar">
    <${Seg} label="时间范围" value=${s.from === null ? s.range : ""} onChange=${Scope.setRange}
      options=${Object.keys(Scope.RANGES).map(r => ({value: r, label: Scope.RANGE_LABEL[r]}))} />
    ${children}
    ${chips.length > 0 && html`<div class="chips" role="group" aria-label="当前筛选">
      ${chips.map(c => html`<${Chip} key=${c.id} label=${c.label} value=${c.value} onRemove=${() => dispatch({type: "chip", chip: c})} />`)}</div>`}
  </div>`;
}

// ---------- overview ----------
const tzOffset = () => -new Date().getTimezoneOffset();

function delta(cur, prev, opts) {
  if (!Fmt.isNum(cur) || !Fmt.isNum(prev)) return null;
  if (opts && opts.points) {
    const d = (cur - prev) * 100;
    if (Math.abs(d) < 0.05) return {text: "持平", tone: ""};
    return {text: (d > 0 ? "+" : "") + d.toFixed(1) + " 个百分点", tone: d > 0 ? "bad" : "good"};
  }
  if (!prev) return null;
  const d = (cur - prev) / prev;
  return {text: (d >= 0 ? "↑ " : "↓ ") + Fmt.pct(Math.abs(d), 0), tone: ""};
}

const METRICS = [
  {value: "requests", label: "请求", kind: "bar", series: b => [
    {id: "fail", label: "失败", color: "err", values: b.map(x => x.failures)},
    {id: "ok", label: "其他请求", color: "s1", values: b.map(x => x.count - x.failures)}],
  prev: p => ({id: "prev", label: "上一周期", color: "neutral", dashed: true, values: p.map(x => x.count)})},
  {value: "tokens", label: "Token", kind: "bar", series: b => [
    {id: "in", label: "输入", color: "s1", values: b.map(x => x.input_tokens)},
    {id: "out", label: "输出", color: "s2", values: b.map(x => x.output_tokens)}], fmt: Fmt.n},
  {value: "cost", label: "费用", kind: "bar", series: b => [{id: "cost", label: "参考费用", color: "s3", values: b.map(x => x.cost_usd)}],
    fmt: Fmt.usd},
  {value: "ttft", label: "首字", kind: "line", series: b => [
    {id: "p50", label: "首字 p50", color: "s1", values: b.map(x => x.stream_ttft_p50_ms)},
    {id: "p90", label: "首字 p90", color: "s4", values: b.map(x => x.stream_ttft_p90_ms)}], fmt: Fmt.ms},
  {value: "duration", label: "耗时", kind: "line", series: b => [
    {id: "p50", label: "耗时 p50", color: "s1", values: b.map(x => x.duration_p50_ms)},
    {id: "p90", label: "耗时 p90", color: "s4", values: b.map(x => x.duration_p90_ms)}], fmt: Fmt.ms},
];

function Overview({route}) {
  const s = Scope.read(route.query);
  const f = Scope.filters(s);
  const [group, setGroup] = useState(() => (GROUPS.some(g => g[0] === Store.get("ciallopa_ov_group")) ? Store.get("ciallopa_ov_group") : "model"));
  const [metric, setMetric] = useState("requests");
  const sum = useFetch(async signal => {
    const w = Scope.span(s);
    const j = await Api.get("/usage/v1/summary" + Api.qs(Object.assign({from: w.from, to: w.to, group, bucket: Scope.bucket(w),
      tz: tzOffset(), compare: 1, exclude_prewarm: 1}, f)), {signal});
    return Object.assign(j, {w});
  }, [s, group], {clearOnError: true});
  const acc = useFetch(signal => Api.get("/admin/v1/accounts", {signal}), []);
  const recent = useFetch(signal => {
    const w = Scope.span(s);
    return Api.get("/usage/v1/records" + Api.qs(Object.assign({from: w.from, to: w.to, problem: "error", limit: 6, exclude_prewarm: 1}, f)),
      {signal});
  }, [s], {clearOnError: true});
  const pickGroup = g => {
    setGroup(g);
    Store.set("ciallopa_ov_group", g);
  };
  const d = sum.data;
  const t = d && d.summary.total;
  const prev = d && d.previous && d.previous.total;
  const accounts = acc.data ? acc.data.accounts : null;
  const count = st => (accounts || []).filter(a => a.status === st).length;
  const go = patch => Router.go(rqHref(s, patch));
  return html`<div class="page">
    <${ScopeBar} route=${route} />
    ${sum.error && html`<${Failed} error=${sum.error} onRetry=${sum.reload} />`}
    <div class="kpis">
      <${Kpi} label="请求量" value=${t ? Fmt.exact(t.count) : Fmt.NONE} delta=${t && prev && delta(t.count, prev.count)}
        sub=${t ? " 不含预热" : ""} onClick=${() => go()} />
      <${Kpi} label="失败率" tone=${t && t.failure_rate > 0.05 ? "bad" : ""} value=${t ? Fmt.pct(t.failure_rate, 1) : Fmt.NONE}
        delta=${t && prev && delta(t.failure_rate, prev.failure_rate, {points: true})}
        sub=${t ? " 失败 " + Fmt.exact(t.failures) + " · 报错 " + Fmt.exact(t.errors) : ""} onClick=${() => go({problem: "error"})} />
      <${Kpi} label="可用容量" value=${accounts ? count("normal") + " / " + accounts.length : Fmt.NONE}
        tone=${accounts && !count("normal") ? "bad" : ""}
        sub=${accounts ? "冷却 " + count("cooling") + " · 停用 " + count("disabled") + " · 需重登 " + count("token_invalid") : ""}
        onClick=${() => Router.go("/ui/accounts")} />
      <${Kpi} label="费用与用量" value=${t ? Fmt.usd(t.cost_usd) : Fmt.NONE}
        sub=${t ? "Token " + Fmt.n(t.input_tokens) + " 入 / " + Fmt.n(t.output_tokens) + " 出 · 点数 " + Fmt.n(t.credits) : ""} />
    </div>
    <div class="grid-2">
      <${Trend} data=${d} loading=${sum.loading} metric=${metric} setMetric=${setMetric} s=${s} />
      <${Card} title="失败分类" cls="span-1">
        ${t ? html`<${SegBar} label="失败分类" parts=${FAILURE_CLASSES.map(([k, l, c]) => ({key: k, label: l, color: c,
          value: (t.failure_classes || {})[k] || 0}))} onPick=${p => go({failure_class: p.key})} />
          <p class="muted small">失败 ${Fmt.exact(t.failures)} 次；未完成 ${Fmt.exact(t.incomplete)}、客户端取消 ${Fmt.exact(t.cancelled)} 不计入失败率。</p>`
          : !sum.error && html`<${Skeleton} />`}
      </${Card}>
    </div>
    <${Card} title="分组" extra=${html`<${Seg} label="分组" value=${group} onChange=${pickGroup}
      options=${GROUPS.map(([v, l]) => ({value: v, label: l}))} />`}>
      ${d ? html`<${GroupTable} d=${d} group=${group} onPick=${v => go(Scope.pick(group, v))} />` : !sum.error && html`<${Skeleton} rows=${5} />`}
    </${Card}>
    <div class="grid-2">
      <${Card} title="性能明细">${t ? html`<${Perf} t=${t} />` : !sum.error && html`<${Skeleton} />`}</${Card}>
      <${Card} title="近期报错" extra=${html`<a class="link" href=${rqHref(s, {problem: "error"})}>全部报错</a>`}>
        ${recent.data ? html`<${RecentErrors} rows=${recent.data.records} s=${s} />` : recent.error ? html`<${Failed} error=${recent.error} />` :
          html`<${Skeleton} />`}
      </${Card}>
    </div>
  </div>`;
}

function Trend({data, loading, metric, setMetric, s}) {
  const m = METRICS.find(x => x.value === metric);
  const b = data ? data.summary.buckets : [];
  const p = data && data.previous ? data.previous.buckets : [];
  const fmt = m.fmt || Fmt.exact;
  const bucketMs = data && Scope.bucket(data.w) === "day" ? 864e5 : 36e5;
  const fixRange = (i0, i1) => Router.setQuery({from: b[i0].start_ms, to: (b[i1].end_ms || b[i1].start_ms + bucketMs) - 1, range: null});
  return html`<${Card} title="趋势" cls="span-2" extra=${html`<${Seg} label="趋势指标" value=${metric} onChange=${setMetric}
      options=${METRICS.map(x => ({value: x.value, label: x.label}))} />`}>
    <${TrendChart} x=${b.map(x => x.start_ms)} series=${m.series(b)} kind=${m.kind}
      lines=${m.prev && p.length === b.length ? [m.prev(p)] : []} height=${220} yFormat=${m.fmt} loading=${loading}
      tipValue=${(sr, v) => (v === null || v === undefined ? Fmt.NONE : fmt(v))} label=${"趋势：" + m.label}
      hint="拖动选择时间段，点击查看该时段请求" onBrush=${fixRange}
      onClick=${i => Router.go(rqHref({from: b[i].start_ms, to: (b[i].end_ms || b[i].start_ms + bucketMs) - 1}, Scope.filters(s)))} />
  </${Card}>`;
}

function GroupTable({d, group, onPick}) {
  const rows = (d.summary.groups || []).slice().sort((a, b) => b.count - a.count);
  const name = r => r.group[group];
  const cols = [
    {key: "name", label: GROUPS.find(g => g[0] === group)[1], render: r => html`<span class="trunc strong">${name(r) || "（无）"}</span>`},
    {key: "count", label: "请求", num: true, render: r => Fmt.exact(r.count)},
    {key: "fr", label: "失败率", num: true, render: r => html`<span class=${r.failure_rate > 0.05 ? "t-err" : ""}>${Fmt.pct(r.failure_rate, 1)}</span>`},
    {key: "tok", label: "Token 入 / 出", num: true, pri: 3, render: r => Fmt.n(r.input_tokens) + " / " + Fmt.n(r.output_tokens)},
    {key: "cost", label: "费用", num: true, pri: 2, render: r => Fmt.usd(r.cost_usd)},
    {key: "ttft", label: "首字 p50", num: true, pri: 3, render: r => Fmt.ms(r.stream_ttft_p50_ms)},
  ];
  if (group === "key") cols.push({key: "cap", label: "超额拦截", num: true, pri: 2, render: r => Fmt.exact(r.key_cap_count)});
  return html`<${Table} label="分组统计" cols=${cols} rows=${rows} rowKey=${r => name(r) || "∅"}
    onRow=${r => name(r) && onPick(name(r))} empty=${html`<${Empty} title="该范围内没有请求" />`} />`;
}

function Perf({t}) {
  const trio = (a, b, c) => Fmt.ms(a) + " / " + Fmt.ms(b) + " / " + Fmt.ms(c);
  return html`<${KV} rows=${[
    ["首字 p50 / p90 / p99", trio(t.stream_ttft_p50_ms, t.stream_ttft_p90_ms, t.stream_ttft_p99_ms)],
    ["耗时 p50 / p90 / p99", trio(t.duration_p50_ms, t.duration_p90_ms, t.duration_p99_ms)],
    ["输出速度", Fmt.isNum(t.tps) ? Fmt.n(t.tps) + " tok/s（生成 " + Fmt.n(t.generation_tps) + "）" : Fmt.NONE],
    ["缓存命中", Fmt.pct(t.cache_ratio, 0)],
    ["重试 / 换号", Fmt.exact(t.retried) + " / " + Fmt.exact(t.switched)],
    ["档位降级", Fmt.exact(t.downgraded)],
    ["超额拦截", Fmt.exact(t.key_cap_count)],
    ["未定价请求", Fmt.exact(t.unknown_price)],
  ]} />`;
}

function RecentErrors({rows, s}) {
  if (!rows.length) return html`<${Empty} icon="check" title="该范围内没有报错" />`;
  return html`<ul class="list">${rows.map(r => {
    const e = Meta.err(r.error);
    return html`<li key=${r.request_id}><a class="list-row" href=${rqHref(s, {problem: "error", id: r.request_id})}>
      <span class="num muted">${Fmt.time(r.ts_ms)}</span><span class="tag err">${e.label || "失败"}</span>
      <span class="trunc grow">${r.model || Fmt.NONE}</span><span class="trunc muted p2">${r.account || ""}</span></a></li>`;
  })}</ul>`;
}
