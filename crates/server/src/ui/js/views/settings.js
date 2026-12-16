"use strict";
// Settings and runtime (/ui/settings; /ui/system redirects to #runtime). Every field is rendered
// from meta.settings_schema (label, help, unit, bounds, "0 = off", effect, choices, advanced); the
// page only knows how to draw each kind. Saving sends the changed keys with PUT /admin/v1/config
// and If-Match. Unsaved changes are guarded on in-page navigation and on unload.

const SECTIONS = [
  ["routing", "订阅调度", "新会话如何选择订阅，以及同一会话如何固定使用同一订阅。"],
  ["network", "网络与出口", "配置出口代理、连接超时和网络传输。"],
  ["forward", "限流与容错", "限制资源占用，控制重试次数和冷却时间。"],
  ["images", "图片接口", "控制原生图片请求转发开关与默认请求头。"],
  ["usage", "用量", "管理本地用量明细与写入队列。"],
  ["prices", "模型价格", "本地价格表与近 30 天的未定价模型。"],
  ["ui", "管理页与重置卡", "管理页权限、额度刷新和重置卡。"],
  ["general", "常规", "监听地址、实例名、订阅目录与日志。"],
];
const EFFECT = {hot: ["立即生效", "ok"], restart: ["重启后生效", "warn"], new_connection: ["新连接生效", "info"],
  ws_after_turn: ["WS 本轮结束后生效", "info"]};
const UNIT = {s: "秒", ms: "毫秒", min: "分钟", days: "天", count: "个", times: "次"};
const NUMERIC = ["int", "float"];
const same = (a, b) => JSON.stringify(a) === JSON.stringify(b);
const STALE = "配置文件已在外部更新，请重新加载后再修改";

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
  const cfg = useFetch(opts => Api.get("/admin/v1/config", opts), [], {noAuto: true});
  const [draft, setDraft] = useState({});
  const [query, setQuery] = useState("");
  // Pill filters are their own state; typing @modified / @unsaved in the search box still works.
  const [pill, setPill] = useState({modified: false, unsaved: false});
  const phone = useMedia("(max-width: 767px)");
  const prices = useFetch(opts => Api.get("/admin/v1/prices", opts), []);
  const [review, setReview] = useState(null);
  const section = SECTIONS.find(([k]) => k === route.hash) || SECTIONS[0];
  const [sec, label] = section;
  const category = f => f.key === "usage.prices" ? "prices" : f.section;
  const clearFilters = () => {
    setQuery("");
    setPill({modified: false, unsaved: false});
  };
  const jump = k => {
    clearFilters();
    Router.go("/ui/settings" + (k ? "#" + k : ""));
    scrollTo(0, 0);
  };
  const [errors, setErrors] = useState(null);
  const dirty = Object.keys(draft).length;
  const dirtyRef = useRef(0);
  dirtyRef.current = dirty;
  useEffect(() => {
    Router.setGuard(async () => !dirtyRef.current || ask({title: "放弃未保存的修改？", body: `将丢弃 ${dirtyRef.current} 项未保存的修改。`,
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
  // The 未保存 pill disappears with the last draft; do not leave its filter on behind it.
  useEffect(() => {
    if (!dirty && pill.unsaved) setPill(p => ({...p, unsaved: false}));
  }, [dirty]);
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
  const onlyModified = pill.modified || tokens.includes("@modified");
  const onlyUnsaved = pill.unsaved || tokens.includes("@unsaved");
  const words = tokens.filter(t => t !== "@modified" && t !== "@unsaved");
  const searching = tokens.length > 0 || pill.modified || pill.unsaved;
  const visible = f => {
    if (!searching && category(f) !== sec) return false;
    if (onlyUnsaved && !(f.key in draft)) return false;
    if (onlyModified && (cur(f).error || same(cur(f).value, c.defaults[f.key]))) return false;
    const hay = [f.key, f.desc, f.help, ...(f.choices || []).map(x => x.label)].join(" ").toLowerCase();
    return words.every(w => hay.includes(w));
  };
  const invalid = meta.schema.filter(f => f.key in draft && parseField(f, draft[f.key]).error);
  const [check, checking] = useAction(async () => {
    const changes = {};
    const sent = {...draft};
    for (const f of meta.schema) if (f.key in sent) changes[f.key] = parseField(f, sent[f.key]).value;
    setErrors(null);
    const r = await Api.send("POST", "/admin/v1/config/validate", {changes});
    if (r.version !== c.version) throw new Error(STALE);
    if (!r.ok) return setErrors(r.errors);
    setReview({sent, changes, diff: r.diff, version: r.version});
  }, "检查配置");
  const [save, saving] = useAction(async () => {
    const {sent, changes, version} = review;
    try {
      const r = await Api.send("PUT", "/admin/v1/config", {changes}, {ifMatch: version});
      setDraft(d => {
        const next = {...d};
        for (const k in sent) if (same(next[k], sent[k])) delete next[k];
        return next;
      });
      toast("已保存" + (r.pending_restart?.length ? "，部分修改需重启后生效" : ""));
      cfg.reload();
    } catch (e) {
      if (e.status === 412 || e.status === 428) throw new Error(STALE);
      if (e.body?.errors?.length) setErrors(e.body.errors);
      throw e;
    } finally {
      setReview(null);
    }
  }, "保存");
  if (cfg.error && !c) return html`<${Failed} error=${cfg.error} onRetry=${cfg.reload} />`;
  if (meta.error) return html`<${Failed} error=${{message: meta.error}} onRetry=${Meta.load} />`;
  if (!c || !meta.loaded) return html`<${Skeleton} rows=${10} />`;
  const shown = meta.schema.filter(visible);
  const advanced = shown.filter(f => f.advanced);
  const index = phone && !route.hash && !searching;
  const count = prices.data?.unpriced?.length;
  const discard = async () => {
    if (!(await ask({title: "放弃未保存的修改？", body: `将丢弃 ${dirty} 项未保存的修改。`, ok: "放弃修改", danger: true}))) return;
    setDraft({});
    setErrors(null);
    cfg.reload();
  };
  const row = f => html`<${SettingRow} key=${f.key} f=${f} c=${c} write=${write} raw=${f.key in draft ? draft[f.key] : null}
    state=${cur(f)} onChange=${raw => setField(f, raw)} />`;
  return html`<div class="page settings">
    ${(!phone || !route.hash) && html`<div class="toolbar">
      <${Tag} tone=${write ? "ok" : "warn"}>${write ? "可编辑" : "只读"}</${Tag}>
      <${Info} title=${write ? "配置文件" : "开启写入"} label=${write ? "配置文件路径与版本" : "只读说明与开启写入方法"}>
        ${!write && html`<p>管理页不能写入配置。在配置文件中加入下面的设置，然后重新加载配置：</p>
          <pre class="code">${"[ui]\nallow_config_write = true"}</pre>`}
        <${KV} rows=${[["文件", c.path ? html`<code>${c.path}</code>` : "没有配置文件"], ["版本", html`<code>${c.version}</code>`]]} />
      </${Info}>
      <span class="grow" />
      <${Reload} disabled=${!!dirty} onReloaded=${cfg.reload} /></div>`}
    ${c.file_error && html`<div class="banner err">配置文件有错误，显示运行中的值。${c.file_error.message}</div>`}
    ${c.pending_restart?.length > 0 && html`<div class="banner warn">以下修改需重启后生效：
      ${c.pending_restart.map(ch => html`<code>${ch.key}</code> `)}</div>`}
    ${errors && html`<div class="banner err" role="alert"><ul>${errors.map(e => html`<li>${e.key} ${e.message || String(e)}</li>`)}</ul></div>`}
    <div class="settings-body">
      ${(!phone || !route.hash || searching) && html`<nav class="sec-nav stack" aria-label="设置分区">
        <${FilterInput} label="搜索设置" value=${query} onChange=${setQuery} />
        <div class="toolbar"><button type="button" class=${cx("pill", pill.modified && "on")} aria-pressed=${String(pill.modified)}
          title="只看与默认值不同的设置" onClick=${() => setPill(p => ({...p, modified: !p.modified}))}>非默认值</button>
          ${dirty > 0 && html`<button type="button" class=${cx("pill", pill.unsaved && "on")} aria-pressed=${String(pill.unsaved)}
            title="只看未保存的设置" onClick=${() => setPill(p => ({...p, unsaved: !p.unsaved}))}>未保存 <span class="num">${dirty}</span></button>`}</div>
        ${(!phone || index) && [[0, 4, "转发"], [4, 7, "数据与订阅"], [7, 8, "实例"]].map(([start, end, title]) =>
          html`<div><div class="small muted group-label">${title}</div><div class="sec-list">
            ${SECTIONS.slice(start, end).map(([k, l, desc]) => html`<button class="row" aria-current=${!searching && !index && k === sec ? "page" : null}
              onClick=${() => jump(k)}><span class="stack-s grow">${l}<span class="phone-only small muted">${desc}</span></span>
              ${meta.schema.some(f => category(f) === k && f.key in draft) && html`<i class="dot dirty" title="未保存" />`}
              ${k === "prices" && count > 0 && html`<${Tag} tone="warn">${count}</${Tag}>`}
              <${Icon} cls="phone-only" name="chevron-right" /></button>`)}
          </div></div>`)}
      </nav>`}
      ${!index && html`<div class="page" key=${sec}>
        ${!searching && html`<div>
          <${Btn} cls="phone-only" kind="ghost" icon="back" onClick=${() => jump("")}>设置</${Btn}>
          <h2>${label}</h2></div>`}
        ${!shown.length ? html`<${Empty} title="没有匹配的设置" action=${searching ? {label: "清除筛选", onClick: clearFilters} : null} />` : html`
          ${searching ? SECTIONS.filter(([k]) => shown.some(f => category(f) === k)).map(([k, title]) => html`<div class="stack" key=${k}>
            <h3>${title}</h3><section class="card flush fields">${shown.filter(f => category(f) === k).map(row)}</section></div>`) :
            sec === "routing" ? ["订阅选择", "会话亲和"].map((title, i) => html`<div class="stack">
            <h3>${title}</h3><section class="card flush fields">
              ${shown.filter(f => !f.advanced && f.key.startsWith("routing.session_affinity") === Boolean(i)).map(row)}
            </section></div>`) : html`<section class="card flush fields">${shown.filter(f => !f.advanced).map(row)}</section>`}
          ${!searching && advanced.length > 0 && html`<details class="advanced" open=${advanced.some(f => f.key in draft)}>
            <summary>高级设置（<span class="num">${advanced.length}</span>）</summary><section class="card flush fields">${advanced.map(row)}</section></details>`}
          ${!searching && sec === "prices" && html`<${Prices} prices=${prices} />`}`}
      </div>`}
    </div>
    ${dirty > 0 && html`<div class="savebar row" role="region" aria-label="未保存的修改">
      <span class="grow num">${dirty} 项未保存${invalid.length ? " · " + invalid.length + " 项有误" : ""}</span>
      <${Btn} kind="ghost" onClick=${discard}>放弃</${Btn}>
      <${Btn} busy=${checking || saving} disabled=${invalid.length > 0 || !write} onClick=${check}>检查并保存</${Btn}></div>`}
    ${review && html`<${Layer} cls="review" title="确认配置变更" onClose=${() => !saving && setReview(null)}
      foot=${html`<${Btn} disabled=${saving} onClick=${() => setReview(null)}>取消</${Btn}>
        <${Btn} kind="primary" busy=${saving} onClick=${save}>保存并应用</${Btn}>`}>
      <div class="stack"><div class="banner info"><${Icon} name="info" />共 ${review.diff.length} 项变更，确认后写入配置文件并应用</div>
        ${review.diff.map(item => html`<div class="change"><code>${item.key}</code>
          <span class="num">${displayValue(item.old)} → <b>${displayValue(item.new)}</b></span><span class="small muted">${EFFECT[item.effect]?.[0] || item.effect}</span></div>`)}
      </div></${Layer}>`}
  </div>`;
}

const displayValue = v => typeof v === "boolean" ? (v ? "开启" : "关闭") : v === "" ? "空" : String(v ?? "—");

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
    control = html`<span>${(value || []).length} 个 · <a class="link" href="/ui/accounts?tab=keys">在「用户」管理</a></span>`;
  } else if (!editable) {
    control = html`<span class="ro mono">${f.kind === "bool" ? (value ? "开启" : "关闭") : value === null || value === undefined || value === "" ?
      Fmt.NONE : String(value)}</span>`;
  } else if (f.kind === "bool") {
    control = html`<${Switch} id=${id} checked=${!!value} onChange=${onChange} label=${value ? "开启" : "关闭"} />`;
  } else if (f.kind === "enum") {
    const opts = f.choices && f.choices.length ? f.choices : (f.options || []).map(o => ({value: o, label: o}));
    control = html`<div class="choices" role="radiogroup" aria-label=${f.desc}>
      ${opts.map(o => html`<button type="button" role="radio" aria-checked=${String(value === o.value)}
        onClick=${() => onChange(o.value)}><span class="choice-dot" /><span class="stack-s">
          <b>${o.label}</b>${o.help && html`<span class="small muted">${o.help}</span>`}</span></button>`)}
    </div>`;
  } else {
    // Numbers and durations share one compact, right-aligned width; paths, URLs and secrets stay wide.
    const compact = NUMERIC.includes(f.kind) || f.kind === "duration";
    control = html`<div class="input-unit"><input class=${cx("input", compact && "compact", state.error && "bad")} id=${id}
      inputmode=${NUMERIC.includes(f.kind) ? "decimal" : null} spellcheck="false" autocomplete="off"
      value=${value === null || value === undefined ? "" : String(value)} placeholder=${f.secret ? "已隐藏" : null}
      aria-invalid=${state.error ? "true" : null} onInput=${e => onChange(e.currentTarget.value)} />${unit && html`<span class="unit">${unit}</span>`}</div>`;
  }
  const sub = f.key.startsWith("routing.session_affinity_") || f.key === "proxy_url" ||
    (f.section === "images" && f.key !== "images.enabled");
  const choice = f.kind === "enum" && editable;
  const lo = Fmt.isNum(f.min) && !(f.zero_off && f.min === 0) ? f.min : null, hi = Fmt.isNum(f.max) ? f.max : null;
  const bound = lo !== null && hi !== null ? lo + "–" + hi : lo !== null ? "≥ " + lo : hi !== null ? "≤ " + hi : "";
  const range = bound && bound + (unit ? " " + unit : "");
  const meta = [
    range && editable && f.kind !== "bool" && html`<span class="num">范围 ${range}</span>`,
    f.kind !== "keys" && !same(running, state.value) && raw === null && html`<span class="t-warn">运行中：${displayValue(running)}</span>`,
    editable && f.kind !== "keys" && !isDefault && html`<span>默认：${displayValue(def)} <button type="button" class="link"
      onClick=${() => onChange(def)}>恢复默认</button></span>`,
  ].filter(Boolean);
  return html`<div class=${cx("setting", raw !== null && "changed", sub && "child", choice && "choice-row")} data-key=${f.key}>
    <div class="setting-l row wrap">
      <label class="strong" for=${id}>${f.desc}</label>
      <${Info} title=${f.desc} label=${f.desc + "说明"}>
        ${f.help && html`<p>${f.help}</p>`}
        <${KV} rows=${[f.kind !== "keys" && ["默认", displayValue(def)], range && ["范围", range], ["配置键", html`<code>${f.key}</code>`]]} />
      </${Info}>
      ${f.effect !== "hot" && html`<${Tag} tone=${tone}>${eff}</${Tag}>`}
      ${raw !== null && html`<span class="small unsaved">未保存</span>`}
    </div>
    <div class="setting-c stack-s">${control}
      ${state.error && html`<span class="field-e" role="alert">${state.error}</span>`}
      ${meta.length > 0 && html`<div class="field-h setting-meta">${meta}</div>`}
    </div>
  </div>`;
}

function Prices({prices}) {
  const p = prices.data;
  return html`<${Card} title="本地价格表">
    ${prices.error ? html`<${Failed} error=${prices.error} />` : p ? html`<${KV} rows=${[
      ["文件", p.path && html`<code class="wrap-any">${p.path}</code>`], ["已定价模型", Fmt.exact(p.models)],
      ["更新于", p.updated_ms ? Fmt.full(p.updated_ms) : null],
      ["未定价模型", p.unpriced && p.unpriced.length ? html`<span class="wrap-any">${p.unpriced.join("、")}</span>` : "无"],
      p.ignored && p.ignored.length ? ["已忽略", p.ignored.join("、")] : null,
      p.builtin_image && ["内置图片价", html`<${BuiltinImage} b=${p.builtin_image} />`],
    ]} />` : html`<${Skeleton} />`}
  </${Card}>`;
}

// Read-only: native image models are priced without a table entry once the table has any model.
function BuiltinImage({b}) {
  const usd = v => "$" + v;
  return html`<span class="stack-s"><span class="wrap-any">${b.models.join("、")}</span>
    <span class="small muted">图片 入 / 缓存 / 出 ${[b.image.in, b.image.cache, b.image.out].map(usd).join(" / ")}，文本 入 / 缓存
      ${usd(b.text.in)} / ${usd(b.text.cache)}，每百万 Token 估算；${b.active ? "已启用" : "价格表为空，未启用"}</span></span>`;
}

function Reload({disabled, onReloaded}) {
  const [reload, busy] = useAction(async () => {
    const r = await Api.send("POST", "/admin/v1/config/reload");
    toast("配置已重新加载" + (r.pending_restart && r.pending_restart.length ? "，部分修改需重启后生效" : ""));
    if (onReloaded) onReloaded();
  }, "重新加载配置");
  return html`<${Btn} size="sm" icon="refresh" disabled=${disabled} busy=${busy} onClick=${reload}>重新加载配置</${Btn}>`;
}

function Capacity({r}) {
  return [["并发", r.inflight, r.limit], ["WS", r.ws_connections, r.ws_limit], ["缓冲", r.buffered_bytes, r.buffered_limit, Fmt.bytes]]
    .map(([label, v, max, fmt = Fmt.exact]) => html`<${Meter} label=${label} value=${max ? v / max : null}
      text=${fmt(v) + " / " + (max === 0 ? "不限" : fmt(max))} />`);
}

function Runtime() {
  const rt = useFetch(opts => Api.get("/admin/v1/runtime", opts), []);
  const usage = useFetch(opts => Api.get("/usage/v1/summary?group=&from=" + (Date.now() - 864e5), opts), []);
  useEffect(() => {
    const t = setInterval(() => document.visibilityState === "visible" && rt.poll(), 5000);
    return () => clearInterval(t);
  }, []);
  const r = rt.data;
  const recorder = usage.data?.recorder;
  const tile = (label, value, max, fmt = Fmt.exact) => {
    const ratio = max > 0 && Fmt.isNum(value) ? value / max : null;
    return html`<div class="card stack">
      <span class="muted">${label}</span>
      ${Fmt.isNum(value) ? html`<div class="num"><b class="kpi-v">${fmt(value)}</b>
        ${max != null && html`<span class="muted"> / ${max === 0 ? "不限" : fmt(max)}</span>`}</div>` : html`<span class="muted small">不可用</span>`}
      ${ratio !== null && html`<${Meter} value=${ratio} tone=${ratio >= .9 ? "err" : ratio >= .7 ? "warn" : ""} title=${label} />`}
    </div>`;
  };
  // The topbar already reads 运行状态: one status bar, no repeated heading.
  return html`<section class="page" id="runtime" aria-label="运行状态">
    ${rt.error && html`<${Failed} error=${rt.error} onRetry=${rt.reload} />`}
    ${r && html`<section class="stack-s" aria-label="实时指标">
      <div class="row rt-head"><${Tag} tone=${r.draining ? "warn" : "ok"}><i class=${cx("dot", r.draining ? "warn" : "ok")} />${
        r.draining ? "排空中" : "运行中"}</${Tag}><span class="grow" /><span class="small muted">每 5 秒更新</span></div>
      <div class="rt-grid">
        ${tile("内存占用", r.rss_bytes, null, Fmt.bytes)}
        ${tile("请求体缓冲", r.buffered_bytes, r.buffered_limit, Fmt.bytes)}
        ${tile("WebSocket 连接", r.ws_connections, r.ws_limit)}
        ${tile("并发请求", r.inflight, r.limit)}
      </div></section>`}
    <${Card} title="用量记录">
      ${usage.error ? html`<${Failed} error=${usage.error} onRetry=${usage.reload} />` : recorder ?
        html`<div class="counters">${[["已接收", "accepted"], ["已写入", "written"], ["丢弃", "dropped"], ["写入失败", "write_errors"], ["已清理", "purged"]]
          .map(([label, key]) => html`<div class="stack-s"><span class="muted">${label}</span><b class="num">${Fmt.exact(recorder[key])}</b></div>`)}</div>` :
        html`<span class="small muted">${usage.loading ? "读取中…" : "不可用"}</span>`}
    </${Card}>
    ${r && html`<${Card} title="拒绝次数" extra=${html`<span class="card-hint">启动以来</span>`}><${KV} cls="kv-grid" rows=${[
      ["并发上限", Fmt.exact(r.refused_by_reason.inflight)], ["WebSocket 连接上限", Fmt.exact(r.refused_by_reason.ws)],
      ["请求体缓冲", Fmt.exact(r.refused_by_reason.body)], ["WebSocket 消息缓冲", Fmt.exact(r.refused_by_reason.ws_msg)]]} /></${Card}>`}
  </section>`;
}
