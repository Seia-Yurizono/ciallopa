"use strict";
// Overview (/ui) and the scope bar shared with Requests. Six headline KPIs, the trend chart with a
// metric switch, failure classes, a grouped table whose rows drill into Requests with exact
// filters, performance detail and the latest errors. Every number comes from the backend.

// ---------- vocabulary shared by Overview and Requests (backend enums, not error codes) ----------
const FAILURE_CLASSES = [
  ["quota", "额度"], ["rate_limit", "限流"], ["request", "请求内容"], ["upstream", "上游"],
  ["network", "网络"], ["stream", "流中断"], ["local", "本地"], ["other", "其他"]];
const FAILURE_LABEL = Object.fromEntries(FAILURE_CLASSES);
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

function ScopeBar({route, accounts}) {
  const s = Scope.read(route.query);
  const [open, setOpen] = useState(null);
  const fields = Scope.ENTITY;
  const options = Object.keys(Scope.RANGES).map(value => ({value, label: Scope.RANGE_LABEL[value]}));
  const choose = field => e => setOpen({field, anchor: e.currentTarget});
  const active = fields.filter(k => s[k]).length;
  const phone = useMedia("(max-width: 767px)");
  const fixed = s.from !== null;
  return html`
    ${phone ? html`<${Btn} icon="clock" onClick=${choose("time")}>${fixed ? "固定时间" : s.range}</${Btn}>` :
      html`<${Seg} label="时间范围" value=${fixed ? "" : s.range} onChange=${Scope.setRange} options=${options} />`}
    <div class="row scope-wide">${fields.map(k => html`<${Btn} size="sm" cls=${cx("scope-btn", s[k] && "set")}
      title=${s[k] || Scope.ENTITY_LABEL[k]} onClick=${choose(k)}>
      <span class="trunc">${Scope.ENTITY_LABEL[k]} ${s[k] || "全部"}</span><${Icon} name="chevron-down" /></${Btn}>`)}</div>
    <${Btn} cls=${cx("scope-compact scope-btn", active && "set")} size="sm" icon="filter" onClick=${choose("account")}>
      筛选${active || ""}</${Btn}>
    ${open && html`<${ScopePicker} ...${open} options=${options} s=${s} accounts=${accounts} onClose=${() => setOpen(null)} />`}`;
}

function ScopePicker({field, anchor, options, s, accounts, onClose}) {
  const [k, set] = useState(field);
  const [q, search] = useState("");
  const time = field === "time";
  const src = useCandidates(!time, accounts);
  const label = Scope.ENTITY_LABEL[k];
  const pick = v => {
    if (time) Scope.setRange(v);
    else dispatch({type: "entity", field: k, value: v});
    onClose();
  };
  const choices = time ? options : [{value: "", label: "全部" + label}, ...src.filter(c => c.field === k &&
    (!q || score(c.value, q) || (c.alt && score(c.alt, q))))];
  return html`<${Layer} kind="popup" title=${time ? "时间范围" : "范围筛选"} anchor=${anchor} onClose=${onClose}>
    <div class="stack">
      ${!time && html`<${Seg} label="筛选维度" options=${Scope.ENTITY.map(value => ({value, label: Scope.ENTITY_LABEL[value]}))}
        value=${k} onChange=${v => { set(v); search(""); }} />
        <${FilterInput} label=${"搜索" + label} value=${q} onChange=${search} />`}
      <div class="scope-options">${choices.map(c => html`<button class="row" aria-pressed=${String((time ? s.range : s[k]) === c.value)}
        onClick=${() => pick(c.value)}><span class="grow stack-s"><b class="trunc">${c.label || c.value}</b>
        ${c.alt && html`<span class="muted small trunc">${c.alt}</span>`}</span>
        ${c.count > 0 && html`<span class="num muted small">${Fmt.exact(c.count)}</span>`}</button>`)}</div>
    </div></${Layer}>`;
}

const tzOffset = () => -new Date().getTimezoneOffset();
const tokens = t => t.input_tokens + t.output_tokens;
const rate = b => b.count ? b.failures / b.count : null;
const unfinished = b => b.cancelled + b.incomplete + b.unknown;

function Spark({points}) {
  const values = points.filter(Fmt.isNum);
  if (!values.length) return null;
  const min = Math.min(...values), span = Math.max(...values) - min;
  let last, y, x, path = "";
  points.forEach((v, i) => {
    if (!Fmt.isNum(v)) return;
    x = 2 + 52 * i / Math.max(1, points.length - 1);
    y = span ? 16 - (v - min) / span * 13 : 10;
    path += (last === i - 1 ? "L" : "M") + x.toFixed(1) + " " + y.toFixed(1);
    last = i;
  });
  return html`<svg class="spark" viewBox="0 0 58 20" aria-hidden="true">
    <path d=${path} stroke="currentColor" stroke-width="1.5" fill="none" /><circle cx=${x} cy=${y} r="3" fill="currentColor" /></svg>`;
}

function Summary({d, go}) {
  const t = d.summary.total, prev = d.previous?.total;
  const metrics = [
    ["请求量", x => x.count, Fmt.exact, Fmt.n(t.count * 60000 / (d.w.to - d.w.from + 1)) + " RPM", "不含预热，点击查看请求"],
    ["失败率", rate, v => Fmt.pct(v, 1), "上游 " + Fmt.pct(t.upstream_failure_rate, 1), "失败占请求总量的比例，客户端取消不计入失败"],
    ["TTFT p50", x => x.stream_ttft_p50_ms, Fmt.ms, "p90 " + Fmt.ms(t.stream_ttft_p90_ms), "流式请求首字延迟中位数"],
    ["耗时 p50", x => x.duration_p50_ms, Fmt.ms, "p90 " + Fmt.ms(t.duration_p90_ms), "请求总耗时中位数"],
    ["Token", tokens, Fmt.n, "入 " + Fmt.n(t.input_tokens) + " · 出 " + Fmt.n(t.output_tokens), "输入与输出 Token 合计"],
    ["参考费用", x => x.cost_usd, Fmt.usd, Fmt.n(t.unknown_price) + " 条未定价", "按本地价格表估算，未定价请求不计入"],
  ];
  return html`<section class="card tint kpis" aria-label="请求汇总">${metrics.map(([label, read, fmt, sub, help], i) => {
    const v = read(t), old = prev && read(prev), bad = i === 1 && v > .05;
    const diff = Fmt.isNum(old) && Fmt.isNum(v) && (old || i === 1) ? v - old : null;
    const change = diff === null ? "" : diff === 0 ? "持平" : (diff > 0 ? "+" : "−") +
      (i === 1 ? (Math.abs(diff) * 100).toFixed(1) + "pt" : Fmt.pct(Math.abs(diff / old), 0));
    const [number, unit] = fmt(v).split(/\s*(ms|s|万|亿|万亿)$/);
    return html`<div class=${cx("kpi", bad && "bad")}>
      <div class="row"><span class="kpi-l">${label}</span><${Info} text=${help} /><${Spark} points=${d.summary.buckets.map(read)} /></div>
      <button class="kpi-v num" aria-label=${label + " " + fmt(v)} onClick=${() => go(i === 1 ? {problem: "error"} : {})}>
        ${number}${unit && html`<small>${unit}</small>`}</button>
      <div class="kpi-s num">${change && html`<span class=${cx("delta", diff && i >= 1 && i <= 3 && (diff > 0 ? "bad" : "good"))}>
        较上期 ${change}</span> `}<span>${sub}</span></div>
      ${i === 4 && html`<span class="muted small">缓存 ${Fmt.pct(t.cache_ratio, 1)}</span>`}
    </div>`;
  })}</section>`;
}

function requestSeries(b) {
  return [
    {id: "fail", label: "失败", color: "err", values: b.map(x => x.failures)},
    {id: "unfinished", label: "未完成", color: "neutral", values: b.map(unfinished)},
    {id: "ok", label: "成功", color: "s1", values: b.map(x => x.count - x.failures - unfinished(x))},
  ];
}
const METRICS = [
  ["requests", "请求", requestSeries],
  ["tokens", "Token", b => [{label: "输入", color: "s1", values: b.map(x => x.input_tokens)},
    {label: "输出", color: "other", values: b.map(x => x.output_tokens)}], Fmt.n],
  ["cost", "费用", b => [{label: "参考费用", color: "s1", values: b.map(x => x.cost_usd)}], Fmt.usd],
  ["fail", "失败", b => [{label: "失败", color: "err", values: b.map(x => x.failures)}]],
  ...[["stream_ttft", "首字"], ["duration", "耗时"]].map(([k, label]) => [k, label, b =>
    [50, 90].map((p, i) => ({label: label + " p" + p, color: i ? "other" : "s1", values: b.map(x => x[k + "_p" + p + "_ms"])})), Fmt.ms]),
];

function Overview({route, acc, accounts}) {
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
  const rt = useFetch(signal => Api.get("/admin/v1/runtime", {signal}), []);
  const recent = useFetch(signal => {
    const w = Scope.span(s);
    return Api.get("/usage/v1/records" + Api.qs(Object.assign({from: w.from, to: w.to, problem: "error", limit: 6, exclude_prewarm: 1}, f)),
      {signal});
  }, [s], {clearOnError: true});
  const pickGroup = g => {
    setGroup(g);
    Store.set("ciallopa_ov_group", g);
  };
  const d = sum.key === sum.depKey ? sum.data : null;
  const t = d?.summary.total;
  const go = patch => Router.go(rqHref(s, patch));
  const chips = filterChips(route.query);
  const failures = FAILURE_CLASSES.map(([k, label]) => [k, label, t?.failure_classes[k] || 0]).filter(x => x[2]);
  const peak = Math.max(...failures.map(x => x[2]));
  return html`<div class="page overview">
    ${chips.length > 0 && html`<div class="chips" role="group" aria-label="当前筛选">
      ${chips.map(chip => html`<${Chip} ...${chip} onRemove=${() => dispatch({type: "chip", chip})} />`)}</div>`}
    ${sum.error ? html`<${Failed} error=${sum.error} onRetry=${sum.reload} />` : !d ? html`<${Skeleton} rows=${10} />` : html`
    <${Summary} d=${d} go=${go} />
    <${Trend} data=${d} metric=${metric} setMetric=${setMetric} s=${s} />
    <div class="split">
      <${Card} title="问题">
        <section aria-label="失败分类" class="stack">
          <div class="row"><b>失败</b><span class="grow muted small">计入失败率</span><b>${Fmt.exact(t.failures)}</b></div>
          ${failures.map(([k, label, n]) => html`<button class="failure" onClick=${() => go({failure_class: k})}>
            <span>${label}</span><i style=${{width: n / peak * 100 + "%"}} /><span class="num">${Fmt.exact(n)}</span></button>`)}
          <p class="small muted">未完成 ${Fmt.exact(t.incomplete)} · 客户端取消 ${Fmt.exact(t.cancelled)} · 未知 ${Fmt.exact(t.unknown)}</p>
        </section>
        <h3 class="row sub-t"><span class="grow">近期报错</span><a class="link small" href=${rqHref(s, {problem: "error"})}>全部报错 ›</a></h3>
        ${recent.data ? html`<${RecentErrors} rows=${recent.data.records} s=${s} />` : recent.error ? html`<${Failed} error=${recent.error} />` :
          html`<${Skeleton} />`}
      </${Card}>
      <${Card} title="负载与额度" extra=${html`<a class="link small" href="/ui/accounts">订阅 ›</a>`}>
        ${acc.error && html`<${Failed} error=${acc.error} onRetry=${acc.reload} />`}
        <div class="stack">
          <div class="row"><b>额度剩余</b><${Info} text="按订阅分别显示，斜纹为缺少观测。额度和实时负载均为全局快照。" /></div>
          ${["short", "long"].map((k, i) => html`<div class="row">
            <span class="quota-label">${i ? "长周期" : "短周期"}</span>
            <div class="grow row">${accounts.filter(a => !a.disabled).map(a => {
              const v = a.quota_slots[k]?.remaining_pct;
              return html`<span class=${cx("grow mini", !Fmt.isNum(v) && "hatched")} title=${a.id + " · " + Fmt.pts(v)}>
                ${Fmt.isNum(v) && html`<i style=${{width: v + "%"}} />`}</span>`;
            })}</div></div>`)}
          <a href="/ui/accounts" class="link">可用容量 ${acc.data ? accounts.filter(a => a.status === "normal").length + " / " + accounts.length : "—"}</a>
          ${rt.error ? html`<${Failed} error=${rt.error} />` : rt.data && html`<div class="section stack">
            <b>实时</b><${Capacity} r=${rt.data} /></div>`}
        </div>
        <h3 class="sub-t">性能明细</h3><${Perf} t=${t} />
      </${Card}>
    </div>
    <${Card} title="分布" cls="flush" extra=${html`<${Seg} label="分组" value=${group} onChange=${pickGroup}
      options=${GROUPS.map(([value, label]) => ({value, label}))} />`}>
      <${GroupTable} d=${d} group=${group} onPick=${v => go(Scope.pick(group, v))} />
    </${Card}>`}
  </div>`;
}

function Trend({data, metric, setMetric, s}) {
  const [compare, setCompare] = useState(true);
  const [, label, series, fmt] = METRICS.find(x => x[0] === metric);
  const b = data.summary.buckets, p = data.previous?.buckets || [];
  const previous = metric === "requests" && compare && p.length === b.length;
  const fixRange = (i, j) => Router.setQuery({...Scope.bounds(data, i, j), range: null});
  return html`<${Card} title="趋势" extra=${html`<span class="muted small">${Scope.bucket(data.w) === "day" ? "按天" : "按小时"}</span>
    ${metric === "requests" && html`<${Switch} label="对比上一时段" checked=${compare} onChange=${setCompare} />`}`}>
    <div class="stack">
      <${Seg} label="趋势指标" value=${metric} onChange=${setMetric} options=${METRICS.map(([value, label]) => ({value, label}))} />
      <${TrendChart} x=${b.map(x => x.start_ms)} series=${series(b)} kind=${fmt === Fmt.ms ? "line" : "bar"}
        lines=${previous ? [{label: "上一时段", color: "other", dashed: true, values: p.map(x => x.count)}] : []}
        height=${useMedia("(max-width: 767px)") ? 176 : 220} yFormat=${fmt} label=${"趋势：" + label}
        tipValue=${(_, v) => (fmt || Fmt.exact)(v)} hint="拖动选择时间段，点击或轻点两次查看请求" onBrush=${fixRange}
        onClick=${i => Router.go(rqHref(Scope.bounds(data, i), Scope.filters(s)))} />
    </div></${Card}>`;
}

function GroupTable({d, group, onPick}) {
  const rows = (d.summary.groups || []).slice().sort((a, b) => b.count - a.count);
  const name = r => r === d.summary.total ? "合计" : r.group[group];
  const cols = [
    {key: "name", label: GROUPS.find(g => g[0] === group)[1], render: r => html`<span class="trunc strong">${name(r) || "（无）"}</span>`},
    {key: "count", label: "请求", num: true, render: r => Fmt.exact(r.count)},
    {key: "share", label: "占比", num: true, render: r => html`<div class="row"><span class="mini grow">
      <i style=${{width: Fmt.pct(r.count / d.summary.total.count, 2)}} /></span>${Fmt.pct(r.count / d.summary.total.count)}</div>`},
    {key: "fr", label: "失败率", num: true, render: r => html`<span class=${r.failure_rate > 0.05 ? "t-err" : ""}>${Fmt.pct(r.failure_rate, 1)}</span>`},
    {key: "tok", label: "Token 入 / 出", num: true, pri: 3, render: r => Fmt.n(r.input_tokens) + " / " + Fmt.n(r.output_tokens)},
    {key: "cost", label: "费用", num: true, pri: 2, render: r => Fmt.usd(r.cost_usd)},
    {key: "ttft", label: "首字 p50", num: true, pri: 3, render: r => Fmt.ms(r.stream_ttft_p50_ms)},
  ];
  if (group === "key") cols.push({key: "cap", label: "超额拦截", num: true, pri: 2, render: r => Fmt.exact(r.key_cap_count)});
  return html`<${Table} label="分组统计" total=${d.summary.total} cols=${cols} rows=${rows} rowKey=${r => name(r) || "∅"}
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
      <span class="num muted nowrap">${Fmt.hm(r.ts_ms)}</span><span class="trunc t-err">${e.label || "失败"}</span>
      <span class="trunc grow">${r.model || Fmt.NONE}</span><span class="trunc muted desktop">${r.account || ""}</span></a></li>`;
  })}</ul>`;
}
