"use strict";
// System (/ui/system): read-only state of this process and its files. Live counters (polled every
// 5 s), the configuration file with 重新加载配置, egress and client identity, the usage recorder,
// refusals since start, the local price table and the subscription directory. The configuration comes
// from the shell's shared request, subscriptions' files from its accounts.

const RELOAD_SOURCE = {api: "手动重新加载", sighup: "SIGHUP 信号", file: "文件变化"}; // else a write from this page
// A block of one request: its error, its content once loaded, or a placeholder.
function Loaded({f, rows, pad, children}) {
  const wait = f.error ? html`<${Failed} error=${f.error} onRetry=${f.reload} />` : !f.data && html`<${Skeleton} rows=${rows} />`;
  return html`${wait && (pad ? html`<div class="card-pad">${wait}</div>` : wait)}${f.data && children}`;
}

function System({route, acc, config}) {
  const can = useSession().can;
  const rt = useFetch(opts => Api.get("/admin/v1/runtime", opts), []);
  const usage = useFetch(opts => Api.get("/usage/v1/summary?group=&from=" + (Date.now() - 864e5), opts), []);
  const client = useFetch(opts => Api.get("/usage/v1/client-fingerprint", opts), []);
  const prices = useFetch(opts => Api.get("/admin/v1/prices", opts), []);
  useEffect(() => {
    const t = setInterval(() => document.visibilityState === "visible" && rt.poll(), 5000);
    return () => clearInterval(t);
  }, []);
  // #prices scrolls once every card has its height; earlier, the ones above would push it away again.
  const ready = [rt, usage, client, prices, config, acc].every(f => f.data || f.error);
  useEffect(() => {
    if (ready && route.hash === "prices") document.getElementById("prices")?.scrollIntoView();
  }, [ready, route.hash]);
  // A rejected reload also changes what these show (last_reload, file_error), so both outcomes read them again.
  const [reload, busy] = useAction(async () => {
    try {
      const r = await Api.send("POST", "/admin/v1/config/reload");
      toast("配置已重新加载" + (r.pending_restart?.length ? "，部分修改需重启后生效" : ""));
    } finally {
      for (const f of [config, prices, acc]) f.reload();
    }
  }, "重新加载配置");
  const r = rt.data, recorder = usage.data?.recorder;
  return html`<div class="page system">
    <${Card} title="实时指标" cls="flush wide" extra=${r && html`<span class="card-hint">每 5 秒更新</span>
      <${Tag} tone=${r.draining ? "warn" : "ok"}><i class=${cx("dot", r.draining ? "warn" : "ok")} />${r.draining ? "排空中" : "运行中"}</${Tag}>`}>
      <${Loaded} f=${rt} pad>${r && html`<div class="stats four">
        <${Gauge} label="内存占用" value=${r.rss_bytes} fmt=${Fmt.bytes} />
        <${Gauge} label="请求体缓冲" value=${r.buffered_bytes} max=${r.buffered_limit} fmt=${Fmt.bytes} />
        <${Gauge} label="WebSocket 连接" value=${r.ws_connections} max=${r.ws_limit} />
        <${Gauge} label="并发请求" value=${r.inflight} max=${r.limit} />
      </div>`}</${Loaded}>
    </${Card}>
    <${Card} title="配置状态" extra=${html`<${Btn} size="sm" icon="refresh" busy=${busy} onClick=${reload}
      disabled=${!can.config} title=${!can.config ? "当前角色无权修改配置" : null}>重新加载配置</${Btn}>`}>
      <${Loaded} f=${config} rows=${6}>${config.data && html`<${ConfigState} c=${config.data} />`}</${Loaded}>
    </${Card}>
    <${Card} title="出口与客户端标识" extra=${html`<${MoreLink} href="/ui/settings#network">网络与出口设置</${MoreLink}>`}>
      <${Loaded} f=${config} rows=${1}>${config.data && html`<${KV} rows=${[["出口", config.data.egress.direct ? "直连" :
        html`代理 <code>${config.data.egress.proxy}</code>`]]} />`}</${Loaded}>
      <${Loaded} f=${client}>${client.data && html`<${KV} rows=${[
        ["User-Agent", html`<code>${client.data.user_agent}</code>`, {wide: true}],
        ["originator", html`<code>${client.data.originator}</code>`],
        ["来源", client.data.source === "learned" ? "从客户端请求学习" : "内置默认"],
        client.data.learned_at_ms && ["学习时间", html`<span title=${Fmt.rel(client.data.learned_at_ms)}>${Fmt.full(client.data.learned_at_ms)}</span>`],
      ]} />`}</${Loaded}>
    </${Card}>
    <${Card} title="用量记录" extra=${html`<span class="card-hint">启动以来</span>`}>
      <${Loaded} f=${usage}>${recorder ? html`<${KV} rows=${[
        ["已接收", Fmt.exact(recorder.accepted)], ["已写入", Fmt.exact(recorder.written)], ["已清理", Fmt.exact(recorder.purged)],
        ["丢弃", alarm(recorder.dropped, "t-err")], ["写入失败", alarm(recorder.write_errors, "t-err")]]} />` :
        html`<span class="muted">不可用</span>`}</${Loaded}>
    </${Card}>
    <${Card} title="拒绝次数" extra=${html`<span class="card-hint">启动以来</span>`}>
      <${Loaded} f=${rt}>${r && html`<${KV} rows=${[["并发上限", "inflight"], ["WebSocket 连接上限", "ws"],
        ["请求体缓冲", "body"], ["WebSocket 消息缓冲", "ws_msg"]].map(([label, k]) => [label, alarm(r.refused_by_reason[k], "t-warn")])} />`}</${Loaded}>
    </${Card}>
    <${Card} title="本地价格表" id="prices">
      <${Loaded} f=${prices} rows=${5}>${prices.data && html`<${Prices} p=${prices.data} />`}</${Loaded}>
    </${Card}>
    <${Card} title="订阅目录">
      <${Loaded} f=${acc}>${acc.data && html`<${AuthFiles} d=${acc.data.auth_files} />`}</${Loaded}>
    </${Card}>
  </div>`;
}

// One live value, with a bar against its limit (0 = unlimited).
function Gauge({label, value, max, fmt = Fmt.exact}) {
  const ratio = max > 0 && Fmt.isNum(value) ? value / max : null;
  const [figure, unit] = Fmt.isNum(value) ? fmt(value).split(" ") : [];
  return html`<div class="stat gauge"><span class="gauge-l">${label}</span>
    ${Fmt.isNum(value) ? html`<div class="num"><b>${figure}</b>${unit && html`<small>${unit}</small>`}
      ${max != null && html`<small> / ${max === 0 ? "不限" : fmt(max)}</small>`}</div>` : html`<span class="muted">不可用</span>`}
    ${ratio !== null && html`<${Meter} value=${ratio} tone=${ratio >= .9 ? "err" : ratio >= .7 ? "warn" : ""} title=${label} text="" />`}
  </div>`;
}

function ConfigState({c}) {
  const last = c.last_reload, pending = c.pending_restart || [];
  return html`${c.file_error && html`<${FileError} e=${c.file_error} />`}
    <${KV} rows=${[
      ["文件", c.path ? html`<code>${c.path}</code>` : "没有配置文件", {wide: !!c.path}],
      ["版本", html`<code>${c.version}</code>`],
      ["上次加载", last ? html`<span title=${Fmt.full(last.at_ms)}>${Fmt.time(last.at_ms, true)}</span> · ${
        RELOAD_SOURCE[last.source] || "管理页写入"} · <span class=${last.ok ? "t-ok" : "t-err"}>${last.ok ? "成功" : "失败"}</span>` : "启动后未重新加载"],
      last?.error && ["失败原因", html`<span class="t-err">${last.error}</span>`, {wide: true}],
      ["日志级别", c.overrides?.["log.level"] ? html`<span class="t-warn">由环境变量 <code>RUST_LOG</code> 覆盖</span>` : "按配置文件"],
      ["待重启", pending.length ? html`<ul class="pending">${pending.map(ch => html`<li key=${ch.key}><code>${ch.key}</code>
        <span class="t-warn num">${displayValue(ch.old)} → ${displayValue(ch.new)}</span></li>`)}</ul>` : "无", {wide: pending.length > 0}],
    ]} />`;
}

// Shown on 系统 and 设置: the values on both pages are then those of the running process.
const FileError = ({e}) => html`<div class="banner err"><${Icon} name="alert" />
  <span class="grow">配置文件有错误，显示运行中的值。${e.message || String(e)}</span></div>`;

// A list of model names: a line breaks between two names, not inside one.
const Models = ({names}) => names.map((n, i) => html`<span class="model-id">${n}${i < names.length - 1 && "、"}</span>`);

function Prices({p}) {
  return html`<${KV} rows=${[
    ["文件", p.path && html`<code>${p.path}</code>`, {wide: !!p.path}],
    ["更新于", p.updated_ms ? Fmt.full(p.updated_ms) : null],
    ["已定价模型", Fmt.exact(p.models)],
    ["未定价模型", p.unpriced?.length ? html`<${Models} names=${p.unpriced} />` : "无", {wide: p.unpriced?.length > 1}],
    p.ignored?.length > 0 && ["已忽略", html`<${Models} names=${p.ignored} />`, {wide: p.ignored.length > 1}],
    p.builtin_image && ["内置图片价", html`<${BuiltinImage} b=${p.builtin_image} />`, {wide: true}],
  ]} />`;
}

// Read-only: native image models are priced without a table entry once the table has any model.
function BuiltinImage({b}) {
  const usd = v => "$" + v;
  return html`<span class="stack-s"><span><${Models} names=${b.models} /></span>
    <span class="small muted">图片 入 / 缓存 / 出 ${[b.image.in, b.image.cache, b.image.out].map(usd).join(" / ")}，文本 入 / 缓存
      ${" "}${usd(b.text.in)} / ${usd(b.text.cache)}，每百万 Token 估算；${b.active ? "已启用" : "价格表为空，未启用"}</span></span>`;
}

function AuthFiles({d}) {
  const skipped = d.skipped?.length || 0;
  return html`<${KV} rows=${[
    ["服务内路径", html`<code>${d.dir}</code>`, {wide: true}],
    d.host_dir && ["宿主机路径", html`<code>${d.host_dir}</code>`, {wide: true}],
    ["服务 uid:gid", html`<code>${d.server_uid}:${d.server_gid}</code>`],
    ["未加载文件", skipped ? html`<${MoreLink} href="/ui/accounts">${skipped} 个，在「订阅」查看</${MoreLink}>` : "0 个"],
  ]} />`;
}
