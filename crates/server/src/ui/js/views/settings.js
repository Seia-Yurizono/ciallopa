"use strict";
// Settings (/ui/settings#section). Every field is rendered from meta.settings_schema (label, help,
// unit, bounds, "0 = off", effect, choices, advanced); the page only knows how to draw each kind.
// Saving sends the changed keys with PUT /admin/v1/config and If-Match; a version conflict loads the
// new file and keeps the draft. Unsaved changes are guarded on in-page navigation and on unload.
// What the file and the process are doing (reload, pending restarts) is on 系统.

const SECTIONS = [
  ["routing", "订阅调度", "新会话如何选择订阅，以及同一会话如何固定使用同一订阅。"],
  ["network", "网络与出口", "配置出口代理、连接超时和网络传输。"],
  ["forward", "限流与容错", "限制资源占用，控制重试次数和冷却时间。"],
  ["images", "图片接口", "控制原生图片请求转发开关与默认请求头。"],
  ["usage", "用量", "管理本地用量明细与写入队列。"],
  ["ui", "管理页与重置卡", "管理页登录、额度刷新和重置卡。"],
  ["general", "常规", "监听地址、实例名、订阅目录与日志。"],
];
const EFFECT = {hot: ["立即生效", "ok"], restart: ["重启后生效", "warn"], new_connection: ["新连接生效", "info"],
  ws_after_turn: ["WS 本轮结束后生效", "info"]};
const UNIT = {s: "秒", ms: "毫秒", min: "分钟", days: "天", count: "个", times: "次"};
const NUMERIC = ["int", "float"];
const same = (a, b) => JSON.stringify(a) === JSON.stringify(b);
// The address belongs under its switch, wherever the schema lists it.
function ordered(fields) {
  const child = fields.find(f => f.key === "proxy_url");
  if (!child || !fields.some(f => f.key === "proxy_enabled")) return fields;
  return fields.filter(f => f !== child).flatMap(f => f.key === "proxy_enabled" ? [f, child] : [f]);
}

// The setting that switches this one on, if any.
const parentOf = f => f.key === "proxy_url" ? "proxy_enabled" : f.key.startsWith("routing.session_affinity_") ?
  "routing.session_affinity" : f.section === "images" && f.key !== "images.enabled" ? "images.enabled" : null;
// Paths, URLs and names are set in the code face; an empty one is a word.
const isCode = (f, v) => ["string", "path"].includes(f?.kind) && !!v;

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

function Settings({route, config}) {
  const can = useSession().can;
  const meta = useObservable(Meta.state);
  const cfg = useFetch(opts => Api.get("/admin/v1/config", opts), [], {noAuto: true});
  // The shell's copy (navigation badge, 系统) follows every version this page shows.
  useEffect(() => { if (cfg.data) config.replace(cfg.data); }, [cfg.data]);
  const [draft, setDraft] = useState({});
  const [query, setQuery] = useState("");
  // Pill filters are their own state; typing @modified / @unsaved in the search box still works.
  const [pill, setPill] = useState({modified: false, unsaved: false});
  const phone = useMedia("(max-width: 767px)");
  const [review, setReview] = useState(null);
  const section = SECTIONS.find(([k]) => k === route.hash) || SECTIONS[0];
  const [sec, label, about] = section;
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
  // Writes need a role that may change the configuration and a file to write to.
  const write = can.config && !!c?.has_file;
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
    if (!searching && f.section !== sec) return false;
    if (onlyUnsaved && !(f.key in draft)) return false;
    if (onlyModified && (cur(f).error || same(cur(f).value, c.defaults[f.key]))) return false;
    const hay = [f.key, f.desc, f.help, ...(f.choices || []).map(x => x.label)].join(" ").toLowerCase();
    return words.every(w => hay.includes(w));
  };
  const invalid = meta.schema.filter(f => f.key in draft && parseField(f, draft[f.key]).error);
  // The file changed under this page: load it, keep the draft, and let the user look before saving again.
  const conflict = async () => {
    try {
      const fresh = await Api.get("/admin/v1/config");
      cfg.replace(fresh);
      config.replace(fresh);
    } catch (e) {
      throw new Error("配置文件已在外部更新，重新载入时出错（" + e.message + "），请刷新页面后再保存");
    }
    toast("配置文件已在外部更新，已载入最新内容，请核对后再保存", "err");
  };
  const [check, checking] = useAction(async () => {
    const changes = {};
    const sent = {...draft};
    for (const f of meta.schema) if (f.key in sent) changes[f.key] = parseField(f, sent[f.key]).value;
    setErrors(null);
    const r = await Api.send("POST", "/admin/v1/config/validate", {changes});
    if (r.version !== c.version) return conflict();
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
      // Refresh both copies with one read so leaving 设置 before it resolves still updates Shell / 系统.
      Api.get("/admin/v1/config").then(d => {
        config.replace(d);
        cfg.replace(d);
      }, () => {
        config.reload();
        cfg.reload();
      });
    } catch (e) {
      if (e.status === 412 || e.status === 428) return await conflict();
      if (e.body?.errors?.length) setErrors(e.body.errors);
      throw e;
    } finally {
      setReview(null);
    }
  }, "保存");
  if (cfg.error && !c) return html`<${Failed} error=${cfg.error} onRetry=${cfg.reload} />`;
  if (meta.error) return html`<${Failed} error=${{message: meta.error}} onRetry=${Meta.load} />`;
  if (!c || !meta.loaded) return html`<div class="card"><${Skeleton} variant="table" rows=${8} /></div>`;
  const shown = ordered(meta.schema.filter(visible));
  const advanced = shown.filter(f => f.advanced);
  const index = phone && !route.hash && !searching;
  const discard = async () => {
    if (!(await ask({title: "放弃未保存的修改？", body: `将丢弃 ${dirty} 项未保存的修改。`, ok: "放弃修改", danger: true}))) return;
    setDraft({});
    setErrors(null);
    cfg.reload();
  };
  // A child joins its parent only right below it; alone (高级设置, search results) it is an ordinary row.
  const rows = fields => {
    let head;
    return fields.map(f => {
      const child = parentOf(f) === head;
      if (!child) head = f.key;
      return html`<${SettingRow} key=${f.key} f=${f} c=${c} write=${write} child=${child} raw=${f.key in draft ? draft[f.key] : null}
        state=${cur(f)} onChange=${raw => setField(f, raw)} />`;
    });
  };
  const block = (title, fields) => fields.length > 0 && html`<div class="sect" key=${title}>
    ${title && html`<h3>${title}</h3>`}<section class="card flush fields">${rows(fields)}</section></div>`;
  const basic = shown.filter(f => !f.advanced), affinity = f => f.key.startsWith("routing.session_affinity");
  return html`<div class="page settings">
    ${!write && (!phone || !route.hash) && html`<div class="banner warn" role="status"><${Icon} name="lock" />
      <span>${!can.config ? "只读：当前角色无权修改配置" : "只读：未指定配置文件"}</span></div>`}
    ${c.file_error && html`<${FileError} e=${c.file_error} />`}
    ${c.pending_restart?.length > 0 && html`<a class="banner warn" href="/ui/system"><${Icon} name="refresh" />
      <span class="grow">${c.pending_restart.length} 项修改待重启</span><${Chev} /></a>`}
    ${errors && html`<div class="banner err" role="alert"><${Icon} name="alert" /><ul class="grow">${errors.map(e => html`<li>${e.key} ${e.message || String(e)}</li>`)}</ul></div>`}
    <div class="settings-body">
      ${(!phone || !route.hash || searching) && html`<nav class="sec-nav" aria-label="设置分区">
        <${FilterInput} label="搜索设置" value=${query} onChange=${setQuery} />
        <div class="chips"><button type="button" class=${cx("pill", pill.modified && "on")} aria-pressed=${String(pill.modified)}
          title="只看与默认值不同的设置" onClick=${() => setPill(p => ({...p, modified: !p.modified}))}>非默认值</button>
          ${dirty > 0 && html`<button type="button" class=${cx("pill", pill.unsaved && "on")} aria-pressed=${String(pill.unsaved)}
            title="只看未保存的设置" onClick=${() => setPill(p => ({...p, unsaved: !p.unsaved}))}>未保存 <span class="num">${dirty}</span></button>`}</div>
        ${(!phone || index) && [[0, 4, "转发"], [4, 6, "数据与订阅"], [6, 7, "实例"]].map(([start, end, title]) =>
          html`<div key=${title}><div class="nav-g">${title}</div><div class="sec-list">
            ${SECTIONS.slice(start, end).map(([k, l, desc]) => html`<button type="button" aria-current=${!searching && !index && k === sec ? "page" : null}
              onClick=${() => jump(k)}><span class="grow">${l}<span class="phone-only cell-sub">${desc}</span></span>
              ${meta.schema.some(f => f.section === k && f.key in draft) && html`<i class="dot dirty" title="未保存" />`}
              <span class="phone-only"><${Chev} /></span></button>`)}
          </div></div>`)}
      </nav>`}
      ${!index && html`<div class="page" key=${sec}>
        ${!searching && html`<header class="sec-h">
          <${Btn} cls="phone-only" kind="ghost" icon="back" onClick=${() => jump("")}>全部设置</${Btn}>
          <h2>${label}</h2><p class="muted">${about}</p></header>`}
        ${!shown.length ? html`<section class="card"><${Empty} title="没有匹配的设置" action=${searching ? {label: "清除筛选", onClick: clearFilters} : null} /></section>` :
          searching ? SECTIONS.map(([k, title]) => block(title, shown.filter(f => f.section === k))) : html`
          ${sec === "routing" ? [block("订阅选择", basic.filter(f => !affinity(f))), block("会话亲和", basic.filter(affinity))] : block(null, basic)}
          ${advanced.length > 0 && html`<details class="advanced fold card flush" open=${advanced.some(f => f.key in draft)}>
            <summary class="cell"><span class="grow">高级设置</span><span class="cell-v">${advanced.length} 项</span><${Chev} /></summary>
            <section class="fields">${rows(advanced)}</section></details>`}`}
      </div>`}
    </div>
    ${dirty > 0 && html`<div class="savebar" role="region" aria-label="未保存的修改">
      <i class=${cx("dot", invalid.length ? "err" : "dirty")} /><span class="grow num">${dirty} 项未保存${invalid.length ? "，" + invalid.length + " 项有误" : ""}</span>
      <${Btn} kind="ghost" onClick=${discard}>放弃</${Btn}>
      <${Btn} kind="primary" busy=${checking || saving} disabled=${invalid.length > 0 || !write} onClick=${check}>检查并保存</${Btn}></div>`}
    ${review && html`<${Layer} cls="review" title="确认配置变更" onClose=${() => !saving && setReview(null)}
      foot=${html`<${Btn} disabled=${saving} onClick=${() => setReview(null)}>取消</${Btn}>
        <${Btn} kind="primary" busy=${saving} onClick=${save}>保存并应用</${Btn}>`}>
      <p class="muted">共 ${review.diff.length} 项变更，确认后写入配置文件并应用。</p>
      <ul class="changes">${review.diff.map(item => {
        const f = meta.schema.find(x => x.key === item.key);
        const unit = f?.unit && typeof item.new === "number" ? " " + (UNIT[f.unit] || f.unit) : "";
        const [effect, tone] = EFFECT[item.effect] || [item.effect, ""];
        return html`<li key=${item.key}><div class="row wrap"><b>${f?.desc || item.key}</b><${Tag} tone=${tone === "warn" ? tone : null}>${effect}</${Tag}></div>
          <code class="muted small">${item.key}</code>
          <div class="change num"><span class=${cx("muted", isCode(f, item.old) && "mono")}>${displayValue(item.old, f)}${unit}</span><span class="muted">→</span>
            <b class=${isCode(f, item.new) ? "mono" : null}>${displayValue(item.new, f)}${unit}</b></div></li>`;
      })}</ul></${Layer}>`}
  </div>`;
}

// f: the schema field, to name an option by its label.
const displayValue = (v, f) => f?.choices?.find(o => o.value === v)?.label || (typeof v === "boolean" ? (v ? "开启" : "关闭") : v === "" ? "空" : String(v ?? "—"));

function SettingRow({f, c, write, child, raw, state, onChange}) {
  const def = c.defaults[f.key];
  const running = c.running[f.key];
  const value = raw !== null ? raw : state.value;
  const isDefault = !state.error && same(state.value, def);
  const editable = write && f.editable;
  const [eff, tone] = EFFECT[f.effect] || [f.effect, ""];
  const id = "set-" + f.key;
  const unit = f.unit && (UNIT[f.unit] || f.unit);
  // Numbers and durations share one compact, right-aligned width; paths, URLs and secrets stay wide.
  const compact = NUMERIC.includes(f.kind) || f.kind === "duration";
  let control;
  if (f.kind === "keys") {
    control = html`<${MoreLink} href="/ui/keys">${(value || []).length} 个，在「API Key」管理</${MoreLink}>`;
  } else if (!editable) {
    const none = value === null || value === undefined || value === "";
    control = html`<span class=${cx("ro num", isCode(f, value) && "mono")}>${none ? Fmt.NONE :
      displayValue(value, f)}${!none && unit && html` <span class="unit">${unit}</span>`}</span>`;
  } else if (f.kind === "bool") {
    control = html`<${Switch} id=${id} checked=${!!value} onChange=${onChange} />`;
  } else if (f.kind === "enum") {
    const opts = f.choices && f.choices.length ? f.choices : (f.options || []).map(o => ({value: o, label: o}));
    control = html`<div class="choices" role="radiogroup" aria-label=${f.desc}>
      ${opts.map(o => html`<button type="button" role="radio" aria-checked=${String(value === o.value)}
        onClick=${() => onChange(o.value)}><span class="choice-dot" /><span class="grow">
          <b>${o.label}</b>${o.help && html`<span class="small muted">${o.help}</span>`}</span></button>`)}
    </div>`;
  } else {
    control = html`<div class="input-unit"><input class=${cx("input", compact && "compact", state.error && "bad")} id=${id}
      inputmode=${NUMERIC.includes(f.kind) ? "decimal" : null} spellcheck="false" autocomplete="off"
      value=${value === null || value === undefined ? "" : String(value)} placeholder=${f.secret ? "已隐藏" : null}
      aria-invalid=${state.error ? "true" : null} onInput=${e => onChange(e.currentTarget.value)} />${unit && html`<span class="unit">${unit}</span>`}</div>`;
  }
  // Choices and long text take a line of their own; everything else shares the label's.
  const choice = f.kind === "enum" && editable;
  const long = editable && !choice && !compact && !["bool", "keys"].includes(f.kind);
  const lo = Fmt.isNum(f.min) && !(f.zero_off && f.min === 0) ? f.min : null, hi = Fmt.isNum(f.max) ? f.max : null;
  const bound = lo !== null && hi !== null ? lo + "–" + hi : lo !== null ? "≥ " + lo : hi !== null ? "≤ " + hi : "";
  const range = bound && bound + (unit ? " " + unit : "");
  const meta = [
    f.kind !== "keys" && !same(running, state.value) && raw === null && html`<span class="t-warn">运行中：${displayValue(running, f)}</span>`,
    editable && f.kind !== "keys" && !isDefault && html`<span>默认：${displayValue(def, f)} <button type="button" class="link"
      onClick=${() => onChange(def)}>恢复默认</button></span>`,
  ].filter(Boolean);
  return html`<div class=${cx("setting", raw !== null && "changed", child && "child", choice && "choice-row", long && "long-row",
    !editable && f.kind !== "keys" && "ro-row")} data-key=${f.key}>
    <div class="setting-l">
      <label for=${id}>${f.desc}</label>
      <${Info} title=${f.desc} label=${f.desc + "说明"}>
        ${f.help && html`<p>${f.help}</p>`}
        <${KV} rows=${[f.kind !== "keys" && ["默认", displayValue(def, f)], range && ["范围", range], ["配置键", html`<code>${f.key}</code>`, {wide: true}]]} />
      </${Info}>
      ${f.effect !== "hot" && html`<${Tag} tone=${tone}>${eff}</${Tag}>`}
      ${raw !== null && html`<span class="small unsaved">未保存</span>`}
    </div>
    <div class="setting-c">${control}</div>
    ${(state.error || meta.length > 0) && html`<div class="setting-meta small muted">
      ${state.error && html`<span class="field-e" role="alert">${state.error}</span>`}${meta}</div>`}
  </div>`;
}
