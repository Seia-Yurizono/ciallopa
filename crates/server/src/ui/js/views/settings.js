"use strict";
// Settings and runtime (/ui/settings; /ui/system redirects to #runtime). Every field is rendered
// from meta.settings_schema (label, help, unit, bounds, "0 = off", effect, choices, advanced); the
// page only knows how to draw each kind. Saving sends the changed keys with PUT /admin/v1/config
// and If-Match. Unsaved changes are guarded on in-page navigation and on unload.

const SECTIONS = [["general", "常规"], ["network", "网络与出口"], ["forward", "转发与限流"], ["routing", "订阅路由"], ["images", "图片接口"],
  ["usage", "用量日志"], ["ui", "管理页"]];
const EFFECT = {hot: ["立即生效", "ok"], restart: ["重启后生效", "warn"], new_connection: ["新连接生效", "info"],
  ws_after_turn: ["WS 本轮结束后生效", "info"]};
const UNIT = {s: "秒", ms: "毫秒", min: "分钟", days: "天", count: "个", times: "次"};
const NUMERIC = ["int", "float"];
const same = (a, b) => JSON.stringify(a) === JSON.stringify(b);

// Draft text → typed value, or {error}.
function parseField(f, raw) {
  if (f.kind === "bool") return {value: !!raw};
  if (!NUMERIC.includes(f.kind)) return {value: raw};
  const t = String(raw).trim();
  if (t === "") return {error: "请输入数值"};
  const n = Number(t);
  if (!Number.isFinite(n) || (f.kind === "int" && !Number.isInteger(n))) return {error: f.kind === "int" ? "请输入整数" : "请输入数值"};
  if (Fmt.isNum(f.min) && n < f.min) return {error: "不能小于 " + f.min};
  if (Fmt.isNum(f.max) && n > f.max) return {error: "不能大于 " + f.max};
  return {value: n};
}

function Settings({route}) {
  const meta = useObservable(Meta.state);
  const cfg = useFetch(signal => Api.get("/admin/v1/config", {signal}), [], {noAuto: true});
  const [draft, setDraft] = useState({});
  const [query, setQuery] = useState("");
  const [adv, setAdv] = useState(false);
  const [errors, setErrors] = useState(null);
  const dirty = Object.keys(draft).length;
  const dirtyRef = useRef(0);
  dirtyRef.current = dirty;
  useEffect(() => {
    Router.setGuard(async () => !dirtyRef.current || ask({title: "放弃未保存的修改？", body: `有 ${dirtyRef.current} 项修改还没有保存。`,
      ok: "放弃并离开", danger: true}));
    const unload = e => {
      if (dirtyRef.current) {
        e.preventDefault();
        e.returnValue = "";
      }
    };
    addEventListener("beforeunload", unload);
    return () => {
      Router.setGuard(null);
      removeEventListener("beforeunload", unload);
    };
  }, []);
  useEffect(() => {
    if (route.hash && cfg.data && meta.loaded) document.getElementById(route.hash)?.scrollIntoView({block: "start"});
  }, [route.hash, !!cfg.data, meta.loaded]);
  const c = cfg.data;
  const values = c ? c.values || c.running : {};
  const write = !!(c && c.write_enabled);
  const cur = f => (f.key in draft ? parseField(f, draft[f.key]) : {value: values[f.key]});
  const setField = (f, raw) => setDraft(d => {
    const next = Object.assign({}, d);
    const p = parseField(f, raw);
    if (!p.error && same(p.value, values[f.key])) delete next[f.key];
    else next[f.key] = raw;
    return next;
  });
  // "@modified": differs from the default, recomputed from the draft on every change.
  const tokens = query.trim().toLowerCase().split(/\s+/).filter(Boolean);
  const onlyModified = tokens.includes("@modified");
  const onlyUnsaved = tokens.includes("@unsaved");
  const words = tokens.filter(t => t !== "@modified" && t !== "@unsaved");
  const visible = f => {
    if (!adv && f.advanced && !(f.key in draft) && !words.length && !onlyModified) return false;
    if (onlyUnsaved && !(f.key in draft)) return false;
    if (onlyModified && (cur(f).error || same(cur(f).value, c.defaults[f.key]))) return false;
    const hay = [f.key, f.desc, f.help, ...(f.choices || []).map(x => x.label)].join(" ").toLowerCase();
    return words.every(w => hay.includes(w));
  };
  const invalid = meta.schema.filter(f => f.key in draft && parseField(f, draft[f.key]).error);
  const [save, saving] = useAction(async () => {
    const changes = {};
    const sent = Object.assign({}, draft);
    for (const f of meta.schema) if (f.key in sent) changes[f.key] = parseField(f, sent[f.key]).value;
    setErrors(null);
    try {
      const r = await Api.send("PUT", "/admin/v1/config", {changes}, {ifMatch: c.version});
      // Only the saved edits leave the draft: a field edited again while saving stays unsaved.
      setDraft(d => {
        const next = Object.assign({}, d);
        for (const k in sent) if (same(next[k], sent[k])) delete next[k];
        return next;
      });
      toast("已保存" + (r.pending_restart && r.pending_restart.length ? "，部分修改需重启后生效" : ""));
      cfg.reload();
    } catch (e) {
      if (e.status === 412) throw new Error("配置文件已被其他人修改，请放弃修改后重新加载");
      if (e.body && e.body.errors && e.body.errors.length) setErrors(e.body.errors);
      throw e;
    }
  }, "保存");
  const discard = () => {
    setDraft({});
    setErrors(null);
  };
  if (cfg.error && !c) return html`<div class="page"><${Failed} error=${cfg.error} onRetry=${cfg.reload} /><${Runtime} /></div>`;
  if (!c || !meta.loaded) return html`<div class="page"><${Skeleton} rows=${10} /></div>`;
  const shown = meta.schema.filter(visible);
  return html`<div class="page settings">
    <div class="toolbar sticky-tools">
      <div class="search"><${Icon} name="search" /><input class="input" type="search" aria-label="搜索设置" value=${query}
        placeholder="搜索设置；@modified 只看非默认值，@unsaved 只看未保存" onInput=${e => setQuery(e.currentTarget.value)} /></div>
      <${Seg} label="快速筛选" value=${onlyModified ? "@modified" : onlyUnsaved ? "@unsaved" : ""}
        onChange=${v => setQuery(v)} options=${[{value: "", label: "全部"}, {value: "@modified", label: "非默认"},
          {value: "@unsaved", label: "未保存", count: dirty || undefined}]} />
      <${Switch} label="显示高级" checked=${adv} onChange=${setAdv} />
    </div>
    <nav class="sec-nav" aria-label="设置分区">${SECTIONS.map(([k, l]) => html`<a key=${k} href=${"#" + k} class="pill">${l}</a>`)}
      <a href="#runtime" class="pill">运行状态</a></nav>
    ${!write && html`<div class="banner warn">管理页只读：配置文件中 [ui] allow_config_write = false${!c.path ? "，或没有配置文件" : ""}。</div>`}
    ${c.file_error && html`<div class="banner err">配置文件有错误，显示的是运行中的值：${JSON.stringify(c.file_error)}</div>`}
    ${c.pending_restart && c.pending_restart.length > 0 && html`<div class="banner warn">以下修改需重启后生效：
      ${c.pending_restart.map(ch => html`<code key=${ch.key}>${ch.key}</code> `)}</div>`}
    ${errors && html`<div class="banner err" role="alert"><ul>${errors.map((e, i) => html`<li key=${i}>${typeof e === "object" ?
      (e.key ? e.key + "：" : "") + (e.message || JSON.stringify(e)) : String(e)}</li>`)}</ul></div>`}
    ${!shown.length && html`<${Empty} title="没有匹配的设置">${onlyModified ? "所有设置都是默认值。" : "换个关键词试试。"}</${Empty}>`}
    ${SECTIONS.map(([sec, label]) => {
      const fields = shown.filter(f => f.section === sec);
      if (!fields.length) return null;
      return html`<${Card} key=${sec} id=${sec} title=${label}>
        <div class="fields">${fields.map(f => html`<${SettingRow} key=${f.key} f=${f} c=${c} write=${write} raw=${f.key in draft ? draft[f.key] : null}
          state=${cur(f)} onChange=${raw => setField(f, raw)} />`)}</div></${Card}>`;
    })}
    <${Runtime} onReloaded=${() => !dirty && cfg.reload()} />
    ${dirty > 0 && html`<div class="savebar" role="region" aria-label="未保存的修改">
      <span class="grow"><b class="num">${dirty}</b> 项修改未保存${invalid.length ? html`，<span class="t-err">${invalid.length} 项有误</span>` : ""}</span>
      <${Btn} onClick=${discard}>放弃</${Btn}>
      <${Btn} kind="primary" busy=${saving} disabled=${invalid.length > 0 || !write} onClick=${save}>保存</${Btn}></div>`}
  </div>`;
}

function SettingRow({f, c, write, raw, state, onChange}) {
  const def = c.defaults[f.key];
  const running = c.running[f.key];
  const value = raw !== null ? raw : state.value;
  const isDefault = !state.error && same(state.value, def);
  const editable = write && f.editable;
  const [eff, tone] = EFFECT[f.effect] || [f.effect, ""];
  const id = "set-" + f.key;
  const unit = f.unit && (UNIT[f.unit] || f.unit);
  let control;
  if (f.kind === "keys") {
    control = html`<span>${(value || []).length} 个 · <a class="link" href="/ui/accounts?tab=keys">在「用户份额」管理</a></span>`;
  } else if (!editable) {
    control = html`<span class="ro mono">${f.kind === "bool" ? (value ? "开启" : "关闭") : value === null || value === undefined || value === "" ?
      Fmt.NONE : String(value)}</span>`;
  } else if (f.kind === "bool") {
    control = html`<${Switch} checked=${!!value} onChange=${onChange} label=${value ? "开启" : "关闭"} />`;
  } else if (f.kind === "enum") {
    const opts = f.choices && f.choices.length ? f.choices : (f.options || []).map(o => ({value: o, label: o}));
    const ch = opts.find(o => o.value === value);
    control = html`<div class="stack-s"><select class="input" id=${id} value=${value} onChange=${e => onChange(e.currentTarget.value)}>
      ${opts.map(o => html`<option key=${o.value} value=${o.value}>${o.label}</option>`)}</select>
      ${ch && ch.help && html`<span class="field-h">${ch.help}</span>`}</div>`;
  } else {
    control = html`<div class="input-unit"><input class=${cx("input", state.error && "bad")} id=${id}
      inputmode=${NUMERIC.includes(f.kind) ? "decimal" : null} spellcheck="false" autocomplete="off"
      value=${value === null || value === undefined ? "" : String(value)} placeholder=${f.secret ? "已隐藏；输入新值以替换" : null}
      aria-invalid=${state.error ? "true" : null} onInput=${e => onChange(e.currentTarget.value)} />${unit && html`<span class="unit">${unit}</span>`}</div>`;
  }
  return html`<div class=${cx("setting", raw !== null && "changed")} data-key=${f.key}>
    <div class="setting-l">
      <label class="strong" for=${id}>${f.desc}</label>
      <div class="row wrap small"><code class="muted">${f.key}</code><${Tag} tone=${tone}>${eff}</${Tag}>
        ${f.advanced && html`<${Tag}>高级</${Tag}>`}${!isDefault && f.kind !== "keys" && html`<${Tag} tone="info">非默认</${Tag}>`}
        ${raw !== null && html`<${Tag} tone="warn">未保存</${Tag}>`}</div>
      <p class="field-h">${f.help}${f.zero_off && !String(f.help).includes("0 =") ? "（0 = 关闭 / 不限）" : ""}
        ${(Fmt.isNum(f.min) || Fmt.isNum(f.max)) && html` <span class="muted">范围 ${Fmt.isNum(f.min) ? f.min : "…"}–${Fmt.isNum(f.max) ? f.max : "…"}${unit ? " " + unit : ""}</span>`}</p>
    </div>
    <div class="setting-c">${control}
      ${state.error && html`<span class="field-e" role="alert">${state.error}</span>`}
      ${f.kind !== "keys" && !same(running, state.value) && raw === null && html`<span class="field-h t-warn">运行中的值：${String(running)}</span>`}
      ${editable && f.kind !== "keys" && !isDefault && html`<button type="button" class="link small" onClick=${() => onChange(def)}>恢复默认（${
        f.kind === "bool" ? (def ? "开启" : "关闭") : def === "" ? "空" : String(def)}）</button>`}
    </div>
  </div>`;
}

function Runtime({onReloaded}) {
  const rt = useFetch(signal => Api.get("/admin/v1/runtime", {signal}), []);
  const prices = useFetch(signal => Api.get("/admin/v1/prices", {signal}), []);
  useEffect(() => {
    const t = setInterval(() => document.visibilityState === "visible" && rt.reload(), 5000);
    return () => clearInterval(t);
  }, []);
  const [reload, busy] = useAction(async () => {
    const r = await Api.send("POST", "/admin/v1/config/reload");
    toast("配置已重新加载" + (r.pending_restart && r.pending_restart.length ? "，部分修改需重启后生效" : ""));
    if (onReloaded) onReloaded();
  }, "重新加载配置");
  const r = rt.data;
  const ratio = (a, b) => (b ? a / b : null);
  const tone = v => (v === null ? "" : v >= 0.9 ? "err" : v >= 0.7 ? "warn" : "");
  const cap = (a, b, f) => (f || Fmt.exact)(a) + " / " + (b ? (f || Fmt.exact)(b) : "不限");
  const p = prices.data;
  return html`<${Card} id="runtime" title="运行状态" extra=${html`<${Btn} size="sm" icon="refresh" busy=${busy} onClick=${reload}>重新加载配置</${Btn}>`}>
    ${rt.error && html`<${Failed} error=${rt.error} onRetry=${rt.reload} />`}
    ${r ? html`<div class="rt">
      <div class="rt-tile"><span class="kpi-l">状态</span>${r.draining ? html`<${Tag} tone="err">正在停止（排空中）</${Tag}>` :
        html`<${Tag} tone="ok">运行中</${Tag}>`}<span class="muted small">内存 ${Fmt.bytes(r.rss_bytes)}</span></div>
      <div class="rt-tile"><span class="kpi-l">并发请求</span><${Meter} value=${ratio(r.inflight, r.limit)} tone=${tone(ratio(r.inflight, r.limit))}
        text=${cap(r.inflight, r.limit)} label="并发" /></div>
      <div class="rt-tile"><span class="kpi-l">WebSocket 连接</span><${Meter} value=${ratio(r.ws_connections, r.ws_limit)}
        tone=${tone(ratio(r.ws_connections, r.ws_limit))} text=${cap(r.ws_connections, r.ws_limit)} label="WS" /></div>
      <div class="rt-tile"><span class="kpi-l">请求体缓冲</span><${Meter} value=${ratio(r.buffered_bytes, r.buffered_limit)}
        tone=${tone(ratio(r.buffered_bytes, r.buffered_limit))} text=${cap(r.buffered_bytes, r.buffered_limit, Fmt.bytes)} label="缓冲" /></div>
    </div>
    <h3 class="sub-t">启动以来的拒绝次数</h3>
    <${KV} rows=${[["并发上限", Fmt.exact(r.refused_by_reason.inflight)], ["WebSocket 连接上限", Fmt.exact(r.refused_by_reason.ws)],
      ["请求体缓冲", Fmt.exact(r.refused_by_reason.body)], ["WebSocket 消息缓冲", Fmt.exact(r.refused_by_reason.ws_msg)]]} />` :
      !rt.error && html`<${Skeleton} />`}
    <h3 class="sub-t">本地价格表</h3>
    ${prices.error ? html`<${Failed} error=${prices.error} />` : p ? html`<${KV} rows=${[
      ["文件", p.path && html`<code class="wrap-any">${p.path}</code>`], ["已定价模型", Fmt.exact(p.models)],
      ["更新于", p.updated_ms ? Fmt.full(p.updated_ms) : null],
      ["未定价模型", p.unpriced && p.unpriced.length ? html`<span class="wrap-any">${p.unpriced.join("、")}</span>` : "无"],
      p.ignored && p.ignored.length ? ["已忽略", p.ignored.join("、")] : null,
    ]} />` : html`<${Skeleton} />`}
  </${Card}>`;
}
