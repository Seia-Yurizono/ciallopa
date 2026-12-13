"use strict";
// Overview (/ui) and the filter chips shared with Requests. Six headline KPIs (failure classes sit
// in the 失败率 ⓘ), the trend chart with a metric switch, the most pressed subscriptions with their
// 5h / long windows and live load, performance signals that the KPIs do not show, and a grouped
// table whose rows drill into Requests with exact filters. Every number comes from the backend.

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
function filterChips(q, accounts) {
  const s = Scope.read(q);
  const out = [];
  if (s.from !== null) out.push({id: "time", label: "固定时间", value: Fmt.time(s.from) + " – " + Fmt.time(s.to), clear: {from: null, to: null}});
  out.push(...Scope.chips(s, accounts));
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
  const time = s.from !== null ? {from: s.from, to: s.to} : {range: s.range};
  return "/ui/requests" + Api.qs({...time, exclude_prewarm: 1, ...Scope.filters(s), ...patch});
}

const tzOffset = () => -new Date().getTimezoneOffset();
const tokens = t => t.input_tokens + t.output_tokens;
const rate = b => b.count ? b.failures / b.count : null;
const unfinished = b => b.cancelled + b.incomplete + b.unknown;

// Failure-rate colours ignore small samples; the 失败率 ⓘ states the same rule.
const FAIL_MIN = 20, FAIL_BAD = 0.1, FAIL_STEP = 0.02;
const failBad = b => b.count >= FAIL_MIN && rate(b) >= FAIL_BAD;
function failTrend(t, p) {
  if (!p || t.count < FAIL_MIN || p.count < FAIL_MIN) return "";
  const d = rate(t) - rate(p);
  return d >= FAIL_STEP - 1e-9 ? "bad" : d <= -FAIL_STEP + 1e-9 ? "good" : "";
}
const FAIL_RULE = "样本 ≥ 20 条且失败率 ≥ 10% 标红；当期与上期均 ≥ 20 条时，上升 ≥ 2 个百分点标红，下降 ≥ 2 个百分点标绿。";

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

// The 失败率 ⓘ: definition, colour rule and the failure classes, each a drill-down into Requests.
function FailInfo({t, go}) {
  const classes = FAILURE_CLASSES.map(([k, label]) => [k, label, t.failure_classes?.[k] || 0]).filter(x => x[2]);
  const peak = Math.max(1, ...classes.map(x => x[2]));
  return html`<${Info} title="失败率" label="失败率说明与失败分类">
    <p>失败占请求的比例，客户端取消不计入。</p>
    <p class="small">${FAIL_RULE}</p>
    ${classes.length > 0 && html`<section aria-label="失败分类" class="fail-classes">
      ${classes.map(([k, label, n]) => html`<button type="button" class="failure" onClick=${() => go({failure_class: k})}>
        <span>${label}</span><i style=${{width: n / peak * 100 + "%"}} /><span class="num">${Fmt.exact(n)}</span></button>`)}
    </section>`}
    <p class="small">未完成 ${Fmt.exact(t.incomplete)} · 客户端取消 ${Fmt.exact(t.cancelled)}</p>
  </${Info}>`;
}

function Summary({d, go}) {
  const t = d.summary.total, prev = d.previous?.total;
  const rel = (v, old) => (old ? (v - old) / old : null);
  const metrics = [
    {label: "请求量", read: x => x.count, fmt: Fmt.exact, sub: Fmt.n(t.count * 60000 / (d.w.to - d.w.from + 1)) + " RPM",
      help: "范围内请求数，不含预热；RPM 为整段平均每分钟请求数。"},
    {label: "失败率", read: rate, fmt: v => Fmt.pct(v, 1), sub: "上游 " + Fmt.pct(t.upstream_failure_rate, 1), drill: {problem: "error"},
      bad: failBad(t), trend: failTrend(t, prev)},
    {label: "TTFT p50", read: x => x.stream_ttft_p50_ms, fmt: Fmt.ms, sub: "p90 " + Fmt.ms(t.stream_ttft_p90_ms), slow: true,
      help: "流式请求首个 Token 延迟的中位数。"},
    {label: "耗时 p50", read: x => x.duration_p50_ms, fmt: Fmt.ms, sub: "p90 " + Fmt.ms(t.duration_p90_ms), slow: true,
      help: "请求总耗时的中位数。"},
    {label: "Token", read: tokens, fmt: Fmt.n, sub: "入 " + Fmt.n(t.input_tokens) + " · 出 " + Fmt.n(t.output_tokens),
      help: "输入（含缓存）与输出 Token 合计。", exact: Fmt.exact(tokens(t))},
    {label: "参考费用", read: x => x.cost_usd, fmt: Fmt.usd, sub: t.unknown_price ? Fmt.exact(t.unknown_price) + " 条未定价" : "",
      help: "按本地价格表估算，未定价的请求不计入。"},
  ];
  return html`<section class="card tint kpis" aria-label="请求汇总">${metrics.map(m => {
    const v = m.read(t), old = prev && m.read(prev);
    const isRate = m.read === rate;
    const diff = Fmt.isNum(old) && Fmt.isNum(v) && (old || isRate) ? v - old : null;
    const r = isRate ? null : rel(v, old);
    const change = diff === null ? "" : diff === 0 ? "持平" : (diff > 0 ? "+" : "−") +
      (isRate ? (Math.abs(diff) * 100).toFixed(1) + "pt" : Fmt.pct(Math.abs(r), 0));
    const tone = isRate ? m.trend : m.slow && Fmt.isNum(r) && Math.abs(r) >= 0.1 ? (r > 0 ? "bad" : "good") : "";
    const [number, unit] = m.fmt(v).split(/\s*(ms|s|K|M|B)$/);
    return html`<div class=${cx("kpi", m.bad && "bad")}>
      <div class="row"><span class="kpi-l">${m.label}</span>${isRate ? html`<${FailInfo} t=${t} go=${go} />` : html`<${Info} title=${m.label} text=${m.help} />`}
        <${Spark} points=${d.summary.buckets.map(m.read)} /></div>
      <button class="kpi-v num" aria-label=${m.label + " " + m.fmt(v)} title=${m.exact || null} data-exact=${m.exact || null}
        onClick=${() => go(m.drill || {})}>${number}${unit && html`<small>${unit}</small>`}</button>
      <div class="kpi-s num">${change && html`<span class=${cx("delta", tone)} title="较上一时段">${change}</span>`}
        ${m.sub && html`<span>${m.sub}</span>`}</div>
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
  ...[["stream_ttft", "TTFT"], ["duration", "耗时"]].map(([k, label]) => [k, label, b =>
    [50, 90].map((p, i) => ({label: label + " p" + p, color: i ? "other" : "s1", values: b.map(x => x[k + "_p" + p + "_ms"])})), Fmt.ms]),
];

// The group table keeps its height while another grouping loads, and afterwards gives up only the
// height the page can lose without moving the reader (no jump to the top, no clamped scroll).
function useSteadyHeight(settled) {
  const box = useRef(null);
  const hold = () => box.current?.style.setProperty("min-height", box.current.offsetHeight + "px");
  useLayoutEffect(() => {
    const el = box.current;
    if (!settled || !el || !el.style.getPropertyValue("min-height")) return;
    const natural = el.firstElementChild ? el.firstElementChild.offsetHeight : 0;
    const spare = document.documentElement.scrollHeight - (scrollY + innerHeight);
    const keep = el.offsetHeight - natural > spare ? natural + (el.offsetHeight - natural - spare) : 0;
    if (keep > natural) el.style.setProperty("min-height", Math.ceil(keep) + "px");
    else el.style.removeProperty("min-height");
  });
  return [box, hold];
}

function Overview({route, acc, accounts}) {
  const s = Scope.read(route.query);
  const f = Scope.filters(s);
  const scope = JSON.stringify(s);
  const [group, setGroup] = useState(() => (GROUPS.some(g => g[0] === Store.get("ciallopa_ov_group")) ? Store.get("ciallopa_ov_group") : "model"));
  const [metric, setMetric] = useState("requests");
  const sum = useFetch(async signal => {
    const w = Scope.span(s);
    const j = await Api.get("/usage/v1/summary" + Api.qs(Object.assign({from: w.from, to: w.to, group, bucket: Scope.bucket(w),
      tz: tzOffset(), compare: 1, exclude_prewarm: 1}, f)), {signal});
    return Object.assign(j, {w, group, scope});
  }, [s, group], {clearOnError: true});
  const rt = useFetch(signal => Api.get("/admin/v1/runtime", {signal}), []);
  // Another grouping of the same scope keeps the page; only the table waits for its rows.
  const d = sum.data?.scope === scope ? sum.data : null;
  const [box, hold] = useSteadyHeight(d?.group === group);
  const pickGroup = g => {
    if (g === group) return;
    hold();
    setGroup(g);
    Store.set("ciallopa_ov_group", g);
  };
  const go = patch => Router.go(rqHref(s, patch));
  const chips = filterChips(route.query, accounts);
  return html`<div class="page overview">
    <${FilterChips} chips=${chips} />
    ${sum.error ? html`<${Failed} error=${sum.error} onRetry=${sum.reload} />` : !d ? html`<${Skeleton} rows=${10} />` : html`
    <${Summary} d=${d} go=${go} />
    <${Trend} data=${d} metric=${metric} setMetric=${setMetric} s=${s} />
    <div class="split">
      <${Load} acc=${acc} accounts=${accounts} rt=${rt} />
      <${Card} title="性能明细"><${Perf} t=${d.summary.total} /></${Card}>
    </div>
    <${Card} title="分布" cls="flush" extra=${html`<${Seg} label="分组" value=${group} onChange=${pickGroup}
      options=${GROUPS.map(([value, label]) => ({value, label}))} />`}>
      <div class=${cx("group-box", d.group !== group && "is-stale")} ref=${box} aria-busy=${d.group !== group ? "true" : null}>
        <${GroupTable} d=${d} group=${d.group} onPick=${v => go(Scope.pick(d.group, [v]))} />
      </div>
    </${Card}>`}
  </div>`;
}

function Trend({data, metric, setMetric, s}) {
  const [compare, setCompare] = useState(true);
  const [, label, series, fmt] = METRICS.find(x => x[0] === metric);
  const b = data.summary.buckets, p = data.previous?.buckets || [];
  const previous = metric === "requests" && compare && p.length === b.length;
  const fixRange = (i, j) => Router.setQuery({...Scope.bounds(data, i, j), range: null});
  const tip = fmt === Fmt.n || !fmt ? Fmt.exact : fmt;
  return html`<section class="card trend" aria-label="趋势">
    <header class="card-h"><h2 class="card-t">趋势<span class="card-hint">${Scope.bucket(data.w) === "day" ? "按天" : "按小时"}</span></h2>
      ${metric === "requests" && html`<${Switch} label="对比上一时段" checked=${compare} onChange=${setCompare} />`}</header>
    <div class="stack">
      <div class="trend-metrics"><${Seg} label="趋势指标" value=${metric} onChange=${setMetric}
        options=${METRICS.map(([value, label]) => ({value, label}))} /></div>
      <${TrendChart} x=${b.map(x => x.start_ms)} series=${series(b)} kind=${fmt === Fmt.ms ? "line" : "bar"}
        lines=${previous ? [{label: "上一时段", color: "other", dashed: true, values: p.map(x => x.count)}] : []}
        height=${useMedia("(max-width: 767px)") ? 176 : 220} yFormat=${fmt} label=${"趋势：" + label}
        tipValue=${(_, v) => tip(v)} hint="拖动选择时间段，点击或轻点两次查看请求" onBrush=${fixRange}
        onClick=${i => Router.go(rqHref(Scope.bounds(data, i), Scope.filters(s)))} />
    </div></section>`;
}

// ---------- subscriptions under pressure ----------
const winShort = (m, k) => !m ? (k === "short" ? "5h" : "7d") : m % 1440 === 0 ? m / 1440 + "d" : m % 60 === 0 ? m / 60 + "h" : m + "m";
const slotLeft = a => Math.min(...["short", "long"].map(k => a.quota_slots[k]?.remaining_pct).filter(Fmt.isNum));
// Not-normal accounts first, then the least remaining quota; accounts without observations last.
const pressure = a => (a.status === "normal" ? 0 : -1e3) + (Number.isFinite(slotLeft(a)) ? slotLeft(a) : 1e3);

function QuotaWindow({slot, k}) {
  const left = slot?.remaining_pct;
  const label = winShort(slot?.window_minutes, k);
  const when = slot?.expired ? "待刷新" : slot?.resets_at_ms ? Fmt.rel(slot.resets_at_ms) : "";
  const tone = !Fmt.isNum(left) ? "" : left < 10 ? "err" : left < 25 ? "warn" : "";
  return html`<div class="qw" title=${slot?.resets_at_ms ? label + " 窗口 · " + Fmt.full(slot.resets_at_ms) + " 重置" : label + " 窗口"}>
    <span class="qw-l num">${label}</span>
    <span class=${cx("qw-bar", !Fmt.isNum(left) && "hatched", tone)} role="meter" aria-label=${label + " 剩余额度"}
      aria-valuemin="0" aria-valuemax="100" aria-valuenow=${Fmt.isNum(left) ? Math.round(left) : null}>
      ${Fmt.isNum(left) && html`<i style=${{width: left + "%"}} />`}</span>
    <b class=${cx("num", !Fmt.isNum(left) && "none")}>${Fmt.isNum(left) ? Fmt.pts(left, 0) : "无观测"}</b>
    <span class="qw-t small muted num">${when}</span>
  </div>`;
}

function Load({acc, accounts, rt}) {
  const top = accounts.filter(a => !a.disabled).sort((a, b) => pressure(a) - pressure(b)).slice(0, 3);
  const ok = accounts.filter(a => a.status === "normal").length;
  return html`<${Card} title="负载与额度" extra=${html`<a class="link small" href="/ui/accounts">全部订阅 ›</a>`}>
    ${acc.error && html`<${Failed} error=${acc.error} onRetry=${acc.reload} />`}
    <div class="stack">
      <div class="row"><span class="muted">可用订阅</span><b class="num">${acc.data ? ok + " / " + accounts.length : Fmt.NONE}</b>
        <${Info} title="负载与额度" text="额度与实时负载均为全局快照，不随时间范围和筛选变化。下方列出最紧迫的订阅：异常状态优先，其次剩余额度最少；条形为剩余比例，斜纹表示缺少观测。" /></div>
      <div class="quota-list">${top.map(a => {
        const [label, tone] = STATUS[a.status] || [a.status, ""];
        return html`<a class="quota-acct" key=${a.id} href=${"/ui/accounts?account=" + encodeURIComponent(a.id)}
          aria-label=${"订阅 " + (a.email || a.id) + " · " + label}>
          <span class="row"><i class=${cx("dot", tone)} /><b class="trunc grow">${a.email || a.id}</b>
            ${a.status !== "normal" && html`<span class=${cx("small", "t-" + tone)}>${label}</span>`}</span>
          <${QuotaWindow} slot=${a.quota_slots.short} k="short" /><${QuotaWindow} slot=${a.quota_slots.long} k="long" />
        </a>`;
      })}</div>
      ${rt.error ? html`<${Failed} error=${rt.error} />` : rt.data && html`<div class="stack-s live-load">
        <span class="muted small">实时负载</span><${Capacity} r=${rt.data} /></div>`}
    </div>
  </${Card}>`;
}

function GroupTable({d, group, onPick}) {
  const rows = (d.summary.groups || []).slice().sort((a, b) => b.count - a.count);
  const all = d.summary.total;
  const name = r => r === all ? "合计" : r.group[group];
  const unpriced = r => group === "model" && r !== all && r.unknown_price > 0;
  const cols = [
    {key: "name", label: GROUPS.find(g => g[0] === group)[1], render: r => html`<div class="row grp-name"><span class="trunc strong">${name(r) || "（无）"}</span>
      ${unpriced(r) && html`<${Tag} tone="warn" title=${Fmt.exact(r.unknown_price) + " 条请求没有本地价格"}>模型未定价</${Tag}>`}</div>`},
    {key: "count", label: "请求", num: true, render: r => Fmt.exact(r.count)},
    {key: "bar", label: "", cls: "share-bar", pri: 2, render: r => r !== all && html`<span class="mini" aria-hidden="true">
      <i style=${{width: Fmt.pct(r.count / all.count, 2)}} /></span>`},
    {key: "share", label: "占比", num: true, render: r => html`<span data-exact=${r.count / all.count}>${Fmt.pct(r.count / all.count)}</span>`},
    {key: "fr", label: "失败率", num: true, render: r => html`<span class=${failBad(r) ? "t-err" : ""}
      title=${Fmt.exact(r.failures) + " / " + Fmt.exact(r.count)}>${Fmt.pct(r.failure_rate, 1)}</span>`},
    {key: "tok", label: "Token 入 / 出", num: true, pri: 3, render: r => html`<span data-exact=${r.input_tokens + "/" + r.output_tokens}
      aria-label=${"输入 " + Fmt.exact(r.input_tokens) + " · 输出 " + Fmt.exact(r.output_tokens)}
      title=${Fmt.exact(r.input_tokens) + " / " + Fmt.exact(r.output_tokens)}>${Fmt.n(r.input_tokens) + " / " + Fmt.n(r.output_tokens)}</span>`},
    {key: "cost", label: "费用", num: true, pri: 2, render: r => html`<span data-exact=${r.cost_usd}>${Fmt.usd(r.cost_usd)}</span>`},
    {key: "ttft", label: "TTFT p50", num: true, pri: 3, render: r => Fmt.ms(r.stream_ttft_p50_ms)},
  ];
  if (group === "key") cols.push({key: "cap", label: "超额拦截", num: true, pri: 2, render: r => Fmt.exact(r.key_cap_count)});
  return html`<${Table} label="分组统计" total=${all} cols=${cols} rows=${rows} rowKey=${r => name(r) || "∅"}
    onRow=${r => name(r) && onPick(name(r))} empty=${html`<${Empty} title="该范围内没有请求" />`} />`;
}

// Only what the KPIs do not already show: tails, speed, cache and retries.
function Perf({t}) {
  return html`<${KV} rows=${[
    ["TTFT p99", Fmt.ms(t.stream_ttft_p99_ms)],
    ["耗时 p99", Fmt.ms(t.duration_p99_ms)],
    ["输出速度", html`<span class="row"><span title=${Fmt.isNum(t.tps) ? "全部请求 " + Fmt.tps(t.tps) : null}>${Fmt.tps(t.generation_tps)}</span>
      <${Info} title="输出速度" text="完整成功的流式请求：输出 Token 总数 ÷ 首个 Token 之后的生成时长（秒）。" /></span>`],
    ["缓存命中", Fmt.pct(t.cache_ratio, 0)],
    ["重试 / 换号", Fmt.exact(t.retried) + " / " + Fmt.exact(t.switched)],
    ["档位降级", Fmt.exact(t.downgraded)],
    ["超额拦截", Fmt.exact(t.key_cap_count)],
  ]} />`;
}
