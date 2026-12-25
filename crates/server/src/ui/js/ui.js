"use strict";
// Shared Preact components: icons, controls, grouped lists, stat grids, meters, tables, overlays
// (modal and drawer with focus return), toasts and the confirm dialog, plus the <TrendChart> wrapper
// of Charts.timeSeries. Dynamic sizes go through CSS variables set with CSSOM (`style` objects), never
// a style attribute string.

function Icon({name, cls}) {
  return html`<svg class=${cx("icon", cls)} aria-hidden="true"><use href=${"#i-" + name} /></svg>`;
}

function Btn({kind, size, icon, children, busy, cls, disabled, ...rest}) {
  return html`<button type="button" class=${cx("btn", kind && "btn-" + kind, size && "btn-" + size, busy && "busy", cls,
    !children && "btn-icon")} aria-busy=${busy ? "true" : null} disabled=${!!(disabled || busy)} ...${rest}>${icon && html`<${Icon} name=${icon} />`}${children}</button>`;
}

// Segmented single choice (radiogroup). options: [{value, label, title?, ariaLabel?}]
function Seg({label, value, options, onChange, cls}) {
  const move = (e, i) => {
    const d = e.key === "ArrowRight" || e.key === "ArrowDown" ? 1 : e.key === "ArrowLeft" || e.key === "ArrowUp" ? -1 : 0;
    if (!d) return;
    e.preventDefault();
    const next = options[(i + d + options.length) % options.length];
    onChange(next.value);
    const group = e.currentTarget.parentNode;
    requestAnimationFrame(() => group.querySelector("[aria-checked='true']")?.focus());
  };
  return html`<div class=${cx("seg", cls)} role="radiogroup" aria-label=${label}>
    ${options.map((o, i) => html`<button type="button" role="radio" aria-checked=${o.value === value ? "true" : "false"}
      aria-label=${o.ariaLabel || null} tabindex=${o.value === value || (!value && i === 0) ? 0 : -1} title=${o.title || null} onClick=${() => onChange(o.value)}
      onKeyDown=${e => move(e, i)}>${o.label}${o.count !== undefined && html` <span class="num muted">${o.count}</span>`}</button>`)}
  </div>`;
}

// Tab list with roving focus (arrows / Home / End select, like Seg). options: [{value, label, count?, tone?}];
// tone "danger" colours the count.
function Tabs({label, value, options, onChange}) {
  const move = (e, i) => {
    const n = options.length, k = e.key;
    const j = k === "ArrowRight" ? i + 1 : k === "ArrowLeft" ? i - 1 : k === "Home" ? 0 : k === "End" ? n - 1 : null;
    if (j === null) return;
    e.preventDefault();
    onChange(options[(j + n) % n].value);
    const list = e.currentTarget.parentNode;
    requestAnimationFrame(() => list.querySelector("[aria-selected='true']")?.focus());
  };
  const known = options.some(o => o.value === value);
  return html`<div class="tabs" role="tablist" aria-label=${label}>
    ${options.map((o, i) => html`<button type="button" role="tab" aria-selected=${o.value === value ? "true" : "false"}
      tabindex=${o.value === value || (!known && i === 0) ? 0 : -1} onClick=${() => onChange(o.value)} onKeyDown=${e => move(e, i)}>
      ${o.label}${o.count !== undefined && o.count !== null && html`<span class=${cx("tab-n num", o.tone)}>${Fmt.n(o.count)}</span>`}</button>`)}
  </div>`;
}

// ---------- grouped lists: what every drawer and every settings-like page is made of ----------
// A titled block: heading and actions, one grouped surface, an optional footnote. `plain` leaves the
// surface to the children (several groups, a hero).
function Section({title, label, extra, info, foot, children, cls, plain}) {
  return html`<section class=${cx("sect", cls)} aria-label=${label || title}>
    ${(title || extra) && html`<header class="sect-h">${title && html`<h3>${title}</h3>`}${info}
      ${extra && html`<div class="sect-x">${extra}</div>`}</header>`}
    ${plain ? children : html`<div class="group">${children}</div>`}
    ${foot && html`<p class="sect-f">${foot}</p>`}</section>`;
}

const Chev = () => html`<${Icon} name="chevron-right" cls="chev" />`;
// A row that leads somewhere. The chevron is a flex item with a fixed size: it stays at the right edge
// and can never wrap on its own.
function LinkRow({icon, title, sub, value, href, onClick, tone, cls}) {
  const inner = html`${icon && html`<${Icon} name=${icon} />`}
    <span class=${cx("grow", tone && "t-" + tone)}>${title}${sub && html`<span class="cell-sub">${sub}</span>`}</span>
    ${value !== undefined && value !== null && html`<span class="cell-v">${value}</span>`}<${Chev} />`;
  return href ? html`<a class=${cx("cell cell-link", cls)} href=${href}>${inner}</a>` :
    html`<button type="button" class=${cx("cell cell-link", cls)} onClick=${onClick}>${inner}</button>`;
}
// The same inside a heading or a sentence.
const MoreLink = ({href, children}) => html`<a class="more-link" href=${href}>${children}<${Chev} /></a>`;

// A row that unfolds in place.
function Fold({title, value, children, open}) {
  return html`<details class="fold" open=${open || null}><summary class="cell"><span class="grow">${title}</span>
    ${value && html`<span class="cell-v">${value}</span>`}<${Chev} /></summary><div class="fold-b">${children}</div></details>`;
}

// A figure with its unit set smaller. One trailing unit only: compound durations ("1m 05s", "2h 10m") stay whole.
function figure(text) {
  const split = /^([<\d.,]+)\s*(ms|s|K|M|B)$/.exec(text);
  return split ? html`${split[1]}<small>${split[2]}</small>` : text;
}

// Parts of one whole: label and headline value, one stacked bar, a legend with every part's number.
// parts: [{label, value, text, cls}]; a bar needs a known total.
function Parts({label, value, title, parts, note}) {
  const known = parts.filter(p => p.value > 0), sum = known.reduce((n, p) => n + p.value, 0);
  return html`<div class="parts">
    <div class="parts-h"><span class="muted">${label}</span><b class="num" title=${title || null}>${figure(value)}</b></div>
    ${sum > 0 && html`<div class="parts-bar" aria-hidden="true">
      ${known.map(p => html`<i key=${p.label} class=${p.cls} style=${{"--w": p.value / sum * 100 + "%"}} />`)}</div>`}
    ${(known.length > 0 || note) && html`<div class="parts-l num">${known.map(p => html`<span key=${p.label} class=${p.cls}>
      <i aria-hidden="true" /><span class="muted">${p.label}</span>${p.text}</span>`)}${note && html`<span class="muted">${note}</span>`}</div>`}
  </div>`;
}

// Long ids read as head…tail; the whole value is in the title and behind the copy button.
const midId = v => v && v.length > 20 ? v.slice(0, 8) + "…" + v.slice(-6) : v;
const IdValue = ({id, label}) => html`<span class="row"><code title=${id}>${midId(id)}</code><${CopyBtn} text=${id} what=${label} /></span>`;

function Tag({tone, children, title}) {
  return html`<span class=${cx("tag", tone)} title=${title || null}>${children}</span>`;
}

// Removable filter chip.
function Chip({label, value, onRemove, title}) {
  return html`<span class="chip" title=${title || null}><span class="chip-k">${label}：</span><span class="chip-v">${value}</span>
    ${onRemove && html`<button type="button" class="chip-x" aria-label=${"移除筛选 " + label + " " + value} onClick=${onRemove}>
      <${Icon} name="x" /></button>`}</span>`;
}

// value and hi in 0..1: solid fill up to value, hatched range up to hi.
function Meter({value, hi, tone, label, text, title}) {
  const v = Fmt.isNum(value) ? Math.min(1, Math.max(0, value)) : null;
  const top = Fmt.isNum(hi) ? Math.min(1, Math.max(v || 0, hi)) : null;
  return html`<div class=${cx("meter", tone)} title=${title || null}>
    ${label && html`<span class="meter-label">${label}</span>`}
    <span class="meter-track" role="meter" aria-label=${label || title || ""} aria-valuemin="0" aria-valuemax="100"
      aria-valuenow=${v === null ? null : Math.round(v * 100)}>
      ${top !== null && html`<span class="meter-range" style=${{"--a": (v || 0) * 100 + "%", "--b": (top - (v || 0)) * 100 + "%"}} />`}
      <span class="meter-fill" style=${{"--w": (v || 0) * 100 + "%"}} />
    </span>
    ${text !== "" && html`<span class="meter-value num">${text !== undefined ? text : v === null ? Fmt.NONE : Fmt.pct(v, 0)}</span>`}
  </div>`;
}

// action: {label, onClick, primary?} → a button under the message.
function Empty({title, children, icon, action}) {
  return html`<div class="empty"><${Icon} name=${icon || "inbox"} /><div class="empty-t">${title}</div>
    ${children && html`<div class="empty-s">${children}</div>`}
    ${action && html`<${Btn} size="sm" kind=${action.primary ? "primary" : null} onClick=${action.onClick}>${action.label}</${Btn}>`}</div>`;
}

// Network and gateway errors already name themselves; only a server reply gets the 加载失败 prefix.
function Failed({error, onRetry}) {
  return html`<div class="banner err" role="alert"><${Icon} name="alert" />
    <span class="grow">${error.network || error.gate ? "" : "加载失败："}${error.message}</span>
    ${onRetry && html`<${Btn} size="sm" onClick=${onRetry}>重试</${Btn}>`}</div>`;
}

// Placeholder shaped like what loads in its place: variant "kpis" (the KPI strip card), "chart" (heading,
// plot and legend of the trend, size "sm" for a 72 px plot; goes inside the chart's card), "table" (`rows` row bars), "group"
// (`rows` grouped lists of a drawer), or `rows` text lines by default.
function Skeleton({rows, variant, size}) {
  const blocks = k => Array.from({length: k}, (_, i) => html`<span key=${i} class="skel-block" />`);
  const cls = variant === "kpis" ? "card skel skel-kpis" : variant === "chart" ? cx("skel skel-chart", size) :
    variant ? "skel skel-" + variant : "skel";
  return html`<div class=${cls} role="status" aria-busy="true" aria-label="加载中">${
    variant === "kpis" ? blocks(6) : variant === "chart" ? [html`<span key="t" class="skel-line w40" />`, ...blocks(1)] :
    variant ? blocks(rows || 6) : Array.from({length: rows || 3}, (_, i) => html`<span key=${i} class="skel-line" />`)}</div>`;
}

// Remaining quota of one subscription window, shared by Overview and Subscriptions. It reads like a
// battery: red < 10 %, amber < 25 %, else green; 无观测 without a reading, 待刷新 once the window has reset; hatched while estimated.
// compact: no visible label (a table column names it), reset time under the bar.
const quotaTone = left => !Fmt.isNum(left) ? "none" : left < 10 ? "err" : left < 25 ? "warn" : "ok";
const quotaWhen = s => !s ? "" : s.expired || (s.resets_at_ms && s.resets_at_ms <= Date.now()) ? "待刷新" :
  s.resets_at_ms ? Fmt.rel(s.resets_at_ms) + "重置" : "";
// Quota in running text: only a low reading is coloured.
const quotaInk = left => ["err", "warn"].includes(quotaTone(left)) ? "t-" + quotaTone(left) : null;
function QuotaMeter({slot, label, compact}) {
  const left = slot?.remaining_pct, known = Fmt.isNum(left);
  const est = slot?.expired || (slot?.estimate?.status === "ok" && slot.estimate.coverage_gap);
  const title = label + " 剩余额度" + (slot?.resets_at_ms ? " · " + Fmt.full(slot.resets_at_ms) + " 重置" : "");
  return html`<div class=${cx("qm", compact && "compact")}>
    <${Meter} label=${compact ? null : label} title=${title} value=${known ? left / 100 : null} tone=${cx(quotaTone(left), est && "est")}
      text=${known ? Fmt.pts(left, 0) : "无观测"} />
    <span class="qm-when small muted num" title=${slot?.resets_at_ms ? Fmt.full(slot.resets_at_ms) : null}>${quotaWhen(slot)}</span>
  </div>`;
}

// The same reading as a headline tile, for the one subscription a drawer is about.
function QuotaTile({slot, label}) {
  const left = slot?.remaining_pct, known = Fmt.isNum(left);
  const est = slot?.expired || (slot?.estimate?.status === "ok" && slot.estimate.coverage_gap);
  return html`<div class="qt"><span class="qt-l">${label} 剩余</span>
    <span class=${cx("qt-v num", !known && "none")}>${known ? html`${Fmt.pts(left, 0).slice(0, -1)}<small>%</small>` : "无观测"}</span>
    <${Meter} title=${label + " 剩余额度"} value=${known ? left / 100 : null} tone=${cx(quotaTone(left), est && "est")} text="" />
    <span class="small muted num" title=${slot?.resets_at_ms ? Fmt.full(slot.resets_at_ms) : null}>${quotaWhen(slot)}</span></div>`;
}

function Card({title, extra, children, cls, id}) {
  return html`<section class=${cx("card", cls)} id=${id || null} aria-label=${typeof title === "string" ? title : null}>
    ${(title || extra) && html`<header class="card-h">${title && html`<h2 class="card-t">${title}</h2>`}
      ${extra && html`<div class="card-x">${extra}</div>`}</header>`}
    ${children}</section>`;
}

// Charts.timeSeries as a component. Options change → update(); `disabled` drops brushing and clicks.
function TrendChart(props) {
  const box = useRef(null), chart = useRef(null);
  const opts = Object.assign({}, props, props.disabled ? {onBrush: null, onClick: null} : {});
  useEffect(() => {
    chart.current = Charts.timeSeries(box.current, opts);
    return () => chart.current.destroy();
  }, []);
  useEffect(() => {
    if (chart.current) {
      chart.current.update(opts);
      chart.current.setLoading(!!props.loading);
    }
  });
  return html`<div class=${cx("chart-box", props.disabled && "is-disabled")} ref=${box} />`;
}

// row: the label takes the row and the switch sits at its right edge, as in system settings.
function Switch({checked, onChange, label, disabled, busy, id, row, cls}) {
  return html`<label class=${cx("switch", cls, row && "switch-row", disabled && "is-disabled")}>
    <input type="checkbox" id=${id} role="switch" checked=${!!checked} disabled=${disabled || busy}
      onChange=${e => onChange(e.currentTarget.checked)} /><span class="switch-ui" aria-hidden="true" />
    ${label && html`<span class="switch-l">${label}</span>`}</label>`;
}

// label: visible text; what: names the value in the accessible name of an icon-only button.
function CopyBtn({text, label, what}) {
  const name = label || "复制" + (what ? " " + what : "");
  return html`<${Btn} size="sm" kind="ghost" icon="copy" title=${name} aria-label=${name}
    onClick=${() => copyText(text)}>${label}</${Btn}>`;
}

// Responsive compact table: one DOM for every width. Columns carry a priority; the table's own
// container width hides pri 2 / 3 columns (container queries), and it scrolls sideways otherwise.
// cols: [{key, label, pri, num, cls, render(row)}]
function Table({cols, rows, rowKey, onRow, active, label, empty, total}) {
  const open = (e, r) => {
    if (e.isComposing || e.target.closest("a,button,input")) return;
    if (e.type === "keydown" && e.key !== "Enter" && e.key !== " ") return;
    if (e.type === "keydown") e.preventDefault();
    e.currentTarget.focus({preventScroll: true});
    onRow(r, e.currentTarget);
  };
  return html`<div class="tbl-wrap"><table class="tbl" aria-label=${label}>
    <thead><tr>${cols.map(c => html`<th scope="col" class=${cx(c.pri && "p" + c.pri, c.num && "num", c.cls)}>${c.label}</th>`)}</tr></thead>
    <tbody>${rows.map(r => {
      const k = rowKey(r);
      return html`<tr key=${k} data-key=${k} class=${cx(onRow && "clickable", active === k && "active")}
        tabindex=${onRow ? 0 : null} onClick=${onRow ? e => open(e, r) : null} onKeyDown=${onRow ? e => open(e, r) : null}>
        ${cols.map(c => html`<td class=${cx(c.pri && "p" + c.pri, c.num && "num", c.cls)}>${c.render ? c.render(r) : r[c.key]}</td>`)}</tr>`;
    })}</tbody>
    ${total && rows.length > 0 && html`<tfoot><tr>${cols.map(c => html`<td class=${cx(c.pri && "p" + c.pri, c.num && "num", c.cls)}>
      ${c.render ? c.render(total) : total[c.key]}</td>`)}</tr></tfoot>`}</table>
    ${!rows.length && empty}</div>`;
}

// ---------- overlays ----------
// Native modal focus containment also works for nested confirmations. Escape is handled
// on keydown so an IME cancelling composition cannot dismiss the editor.
const layers = [];
addEventListener("keydown", e => {
  if (e.key !== "Escape" || e.defaultPrevented || !layers.length) return;
  e.preventDefault();
  if (!e.isComposing) layers.at(-1).current();
});

// Keep an inert portal for the exit animation. Close the native dialog and return focus
// synchronously, even when the owner unmounts directly (route changes, Save, Escape).
// `modal: false` keeps the page behind a drawer usable (request rows switch the detail).
// `dismissible: false` drops the ✕ and ignores Escape and outside clicks: only the layer's own
// buttons close it (e.g. a secret shown once that must be saved first). `dirty` protects a form that
// was edited: ✕ and Escape ask first, outside clicks do nothing.
function Layer({title, label, onClose: leave, onOutside, kind = "dialog", children, foot, tools, cls, anchor, onKeyDown,
  modal: wanted, dismissible = true, dirty = false}) {
  useEffect(() => (dirty ? Router.holdDirty() : undefined), [dirty]);
  const onClose = !dirty ? leave : async () => {
    if (await ask({title: "放弃未保存的内容？", body: "已填写的内容不会保留。", ok: "放弃", cancel: "继续编辑", danger: true})) leave();
  };
  const phone = useMedia("(max-width: 767px)");
  const modal = wanted ?? (kind !== "info" && (kind !== "popup" || phone));
  const host = useMemo(() => document.createElement("div"), [modal]);
  const close = useRef(onClose), outside = useRef(onOutside);
  const ignore = () => {};
  close.current = dismissible ? onClose : ignore;
  outside.current = !dismissible || dirty ? ignore : onOutside || onClose;
  const back = kind === "drawer" || kind === "add";
  useLayoutEffect(() => {
    render(html`<dialog class=${cx("layer-box", "layer-" + kind, cls)} aria-label=${label || title}
      onKeyDown=${onKeyDown} onCancel=${e => e.preventDefault()} onClick=${e => {
        onLink(e);
        if (e.target !== e.currentTarget) return;
        const r = e.currentTarget.getBoundingClientRect();
        if (e.clientX < r.left || e.clientX > r.right || e.clientY < r.top || e.clientY > r.bottom) outside.current();
      }}>
      ${title && html`<header class="layer-h">
        ${back && dismissible && html`<${Btn} cls="phone-only" kind="ghost" icon="back" aria-label="返回" onClick=${onClose} />`}
        <h2 class="layer-t">${title}</h2>${tools}
        ${dismissible && html`<${Btn} kind="ghost" cls=${back && "desktop"} icon="x" aria-label="关闭" onClick=${onClose} />`}
      </header>`}
      <div class="layer-b">${children}</div>
      ${foot && html`<footer class=${cx("layer-f", kind === "popup" && "pop-foot")}>${foot}</footer>`}
    </dialog>`, host);
  });
  useLayoutEffect(() => {
    const node = host.firstElementChild, before = anchor || document.activeElement;
    (anchor?.closest("dialog:modal") || document.body).append(host);
    layers.push(close);
    const position = () => {
      const r = anchor.getBoundingClientRect();
      const w = node.offsetWidth, h = node.offsetHeight;
      const right = document.documentElement.clientWidth - w - 8;
      const bottom = innerHeight - h - 8;
      const top = r.bottom + 6 > bottom && r.top > h + 14 ? r.top - h - 6 : r.bottom + 6;
      // open towards the middle of the page: right edges meet for an anchor in the right half
      const x = r.left + r.width / 2 > innerWidth / 2 ? r.right - w : r.left;
      node.style.setProperty("--x", Math.max(8, Math.min(right, x)) + "px");
      node.style.setProperty("--y", Math.max(8, Math.min(bottom, top)) + "px");
    };
    const dismiss = e => {
      if (layers.at(-1) === close && !node.contains(e.target) && !anchor.contains(e.target)) outside.current();
    };
    let observer;
    const initial = node.querySelector("[data-autofocus]") || node;
    initial.autofocus = true;
    if (modal) {
      node.showModal();
      document.body.classList.add("has-layer");
    } else if (!anchor) {
      node.show();
    } else {
      node.show();
      position();
      observer = new ResizeObserver(position);
      observer.observe(node);
      addEventListener("resize", position);
      addEventListener("scroll", position, true);
      addEventListener("pointerdown", dismiss, true);
    }
    initial.focus({preventScroll: true});
    return () => {
      observer?.disconnect();
      removeEventListener("resize", position);
      removeEventListener("scroll", position, true);
      removeEventListener("pointerdown", dismiss, true);
      layers.splice(layers.indexOf(close), 1);
      node.close();
      if (!document.querySelector("dialog:modal")) document.body.classList.remove("has-layer");
      if (before?.isConnected) before.focus({preventScroll: true});
      host.inert = true;
      host.setAttribute("aria-hidden", "true");
      host.className = modal ? "layer-exit dim" : "layer-exit";
      const remove = () => {
        render(null, host);
        host.remove();
      };
      const animation = node.getAnimations().find(a => a.animationName === "layer-out");
      if (animation) animation.finished.then(remove, remove);
      else remove();
    };
  }, [host]);
  return null;
}

function FilterInput({value, onChange, label}) {
  return html`<div class="search"><${Icon} name="search" />
    <input type="search" class="input" aria-label=${label} placeholder=${label} value=${value}
      onInput=${e => onChange(e.currentTarget.value)} /></div>`;
}

function Info({text, title = "说明", code, children, label}) {
  const [anchor, show] = useState(null);
  return html`<button type="button" class="info-tip" aria-label=${label || text || title} aria-expanded=${String(!!anchor)}
    aria-haspopup="dialog" onClick=${e => show(anchor ? null : e.currentTarget)}><${Icon} name="info" /></button>
    ${anchor && html`<${Layer} kind="info" title=${title} anchor=${anchor} onClose=${() => show(null)}>
      ${text && html`<p>${text}</p>`}${children}${code && html`<pre class="code">${code}</pre>`}
    </${Layer}>`}`;
}

// onClearAll: a trailing 清除筛选 link while any chip is shown.
function FilterChips({s, accounts, chips = Scope.chips(s, accounts), label = "当前筛选", children, onClearAll}) {
  if (!chips.length && !children) return null;
  return html`<div class="chips" role="group" aria-label=${label}>
    ${chips.map(chip => html`<${Chip} key=${chip.id} ...${chip}
      onRemove=${() => Router.setQuery({id: null, ...chip.clear})} />`)}${children}
    ${onClearAll && chips.length > 0 && html`<button type="button" class="link small" onClick=${onClearAll}>清除筛选</button>`}
  </div>`;
}

function MultiFilter({s, accounts, refreshTick}) {
  const [anchor, open] = useState(null);
  const n = Scope.count(s);
  return html`<${Btn} cls=${cx("scope-btn", n && "set")} size="sm" icon="filter" aria-haspopup="dialog"
    aria-expanded=${String(!!anchor)} onClick=${e => open(anchor ? null : e.currentTarget)}>
    筛选${n > 0 && html`<span class="filter-count num">${n}</span>`}</${Btn}>
    ${anchor && html`<${FilterPanel} s=${s} accounts=${accounts} refreshTick=${refreshTick} anchor=${anchor} close=${() => open(null)} />`}`;
}

function FilterPanel({s, accounts, refreshTick, anchor, close}) {
  const phone = useMedia("(max-width: 767px)");
  const [draft, setDraft] = useState(s);
  const [dim, select] = useState("account");
  const [query, search] = useState("");
  const {options, loading, error, reload} = useScopeOptions(s, accounts, refreshTick, draft);
  const matches = useMemo(() => Object.fromEntries(Scope.ENTITY.map(k => {
    const rows = options[k];
    if (!query.trim()) return [k, rows];
    return [k, rows.map(row => ({...row, score: fuzzyMatch(query, row.primary, row.secondary)}))
      .filter(row => row.score).sort((a, b) => b.score - a.score)];
  })), [query, options]);
  const picked = new Set(draft[dim]);
  const toggle = value => {
    if (picked.has(value)) picked.delete(value);
    else picked.add(value);
    setDraft({...draft, [dim]: [...picked]});
  };
  const apply = () => {
    Scope.applyDraft(draft);
    close();
  };
  const total = Scope.count(draft);
  const key = e => {
    if (e.key === "Enter" && !e.isComposing && !e.target.closest("button")) {
      e.preventDefault();
      apply();
    }
  };
  // Outside clicks, Esc and ✕ all discard the draft; only 应用 or Enter commits it.
  return html`<${Layer} kind="popup" cls="multi-filter" label="筛选" anchor=${anchor} onClose=${close}
    onKeyDown=${key} foot=${html`
      <span class="sr-only" aria-live="polite">已选 ${total}</span>
      <${Btn} kind="ghost" size="sm" disabled=${!picked.size} onClick=${() => setDraft({...draft, [dim]: []})}>清空当前</${Btn}>
      <${Btn} kind="ghost" size="sm" disabled=${!total}
        onClick=${() => setDraft(Scope.read(new URLSearchParams()))}>全部清空</${Btn}>
      <span class="grow" />
      <${Btn} kind="primary" size="sm" onClick=${apply}>应用</${Btn}>`}>
    <div class="row">
      <div class="search grow"><${Icon} name="search" />
        <input type="search" class="input" aria-label="搜索筛选项" placeholder="搜索订阅、模型、API Key 或实例"
          value=${query} onInput=${e => search(e.currentTarget.value)} spellcheck="false" autocomplete="off"
          data-autofocus=${!phone || null} />
      </div>
      <${Btn} kind="ghost" icon="x" aria-label="取消筛选更改" data-autofocus=${phone || null} onClick=${close} />
    </div>
    <div class="filter-dims" role="group" aria-label="筛选维度">
      ${Scope.ENTITY.map(k => html`<button type="button" aria-pressed=${String(dim === k)} onClick=${() => select(k)}>
        ${Scope.ENTITY_LABEL[k]}${draft[k].length > 0 && html`<span class="filter-count num" aria-label=${"已选 " + draft[k].length}>${draft[k].length}</span>`}
        <span class="muted num" aria-label=${"匹配 " + matches[k].length}>${Fmt.n(matches[k].length)}</span>
      </button>`)}
    </div>
    <div class="scope-options" key=${dim + query} role="group" aria-label=${Scope.ENTITY_LABEL[dim]}>
      ${error ? html`<${Failed} error=${error} onRetry=${reload} />` : loading ? html`<${Skeleton} />` :
        !matches[dim].length ? html`<${Empty} title=${query.trim() ? "无匹配项" : "当前时间范围无记录"} />` :
        matches[dim].map(row => html`<label class="scope-option" key=${row.value} title=${row.value}>
          <input type="checkbox" checked=${picked.has(row.value)} onChange=${() => toggle(row.value)} />
          <span class="grow"><b class="trunc">${row.primary}</b>
            ${row.secondary && html`<span class="trunc small muted">${row.secondary}</span>`}</span>
          <span class="muted num small">${row.missing ? "当前范围无记录" : row.configured ? "已配置" : Fmt.n(row.count) + " 次"}</span>
        </label>`)}
    </div>
  </${Layer}>`;
}

// A secret shown once (a new API Key, a generated password): no ✕, and Escape or the backdrop do
// nothing; only 我已保存 closes it. It is plain <code> text, never a password field, so a password
// manager never offers to save it over the signed-in user's own login.
function SecretReveal({title, warning, secret, copyLabel = "复制", onDone}) {
  const [copied, setCopied] = useState(false);
  const copy = async () => {
    try {
      await navigator.clipboard.writeText(secret);
      setCopied(true);
    } catch (_) {
      toast("无法写入剪贴板", "err");
    }
  };
  return html`<${Layer} title=${title} dismissible=${false} onClose=${onDone}
    foot=${html`<${Btn} onClick=${onDone}>我已保存</${Btn}>
      <${Btn} kind="primary" icon=${copied ? "check" : "copy"} data-autofocus onClick=${copy}>${copied ? "已复制" : copyLabel}</${Btn}>`}>
    <div class="stack">
      <div class="banner warn"><${Icon} name="alert" /><span>${warning}</span></div>
      <code class="key-reveal">${secret}</code>
    </div>
  </${Layer}>`;
}

function DialogHost() {
  const d = useObservable(Dialogs);
  return d && html`<${ConfirmDialog} key=${d.id} d=${d} />`;
}

// One instance per ask(): typed confirmation text never carries over or resets after a keystroke.
// Initial focus: the typed confirmation, else 取消 for a destructive action, else the confirm button.
function ConfirmDialog({d}) {
  const [text, setText] = useState("");
  const blocked = d.confirmText && text !== d.confirmText;
  return html`<${Layer} title=${d.title} onClose=${() => d.resolve(false)} foot=${html`
      <${Btn} data-autofocus=${d.danger && !d.confirmText ? true : null} onClick=${() => d.resolve(false)}>${d.cancel || "取消"}</${Btn}>
      <${Btn} kind=${d.danger ? "danger" : "primary"} disabled=${blocked} data-autofocus=${d.danger || d.confirmText ? null : true}
        onClick=${() => d.resolve(true)}>${d.ok || "确定"}</${Btn}>`}>
    ${d.body && html`<p class="muted">${d.body}</p>`}
    ${d.confirmText && html`<label class="field"><span class="field-l">输入 <code>${d.confirmText}</code> 确认</span>
      <input class="input" data-autofocus value=${text} onInput=${e => setText(e.currentTarget.value)} spellcheck="false" /></label>`}
  </${Layer}>`;
}

function ToastHost() {
  const list = useObservable(Toasts);
  const box = useRef(null);
  useLayoutEffect(() => {
    const node = box.current;
    node.hidePopover?.();
    if (list.length) node.showPopover?.();
  }, [list]);
  // Errors interrupt (role alert); the rest is polite. The ✕ holds no text, so a toast's text is its message.
  return html`<div ref=${box} popover="manual" class="toasts" aria-live="polite">${list.map(t => html`<div key=${t.id}
    class=${cx("toast", t.kind)} role=${t.kind === "err" ? "alert" : null}>
    <${Icon} name=${t.kind === "ok" ? "check" : t.kind === "err" ? "alert" : "info"} /><span class="grow">${t.text}</span>
    <button type="button" class="toast-x" aria-label="关闭提示" onClick=${() => dismissToast(t.id)}><${Icon} name="x" /></button></div>`)}</div>`;
}

// Label / value rows, label left and value right. rows: [label, value, {wide, info}]; `wide` puts a long
// value (a path, an agent string) under its label. A row without a value reads "—", or is left out
// with `sparse`.
const hasValue = v => v !== null && v !== undefined && v !== "" && v !== Fmt.NONE;
const kvRows = (rows, sparse) => rows.filter(r => r && (!sparse || hasValue(r[1])));
const dt = (k, o) => (o?.info ? html`<span>${k}</span>${o.info}` : k);
function KV({rows, cls, sparse}) {
  const shown = kvRows(rows, sparse);
  return shown.length > 0 && html`<dl class=${cx("kv", cls)}>${shown.map(([k, v, o]) =>
    html`<div class=${cx("kv-row", o?.wide && "wide")} key=${k}><dt>${dt(k, o)}</dt><dd>${hasValue(v) ? v : Fmt.NONE}</dd></div>`)}</dl>`;
}

// The same pairs as a grid of figures, two to a row. `wide` allows three or four columns on larger
// screens, only when that divides the count: a grid never ends in a hole.
function Stats({rows, wide, sparse}) {
  const shown = kvRows(rows, sparse), n = shown.length;
  return html`<dl class=${cx("stats", wide && (n % 4 === 0 ? "four" : n % 3 === 0 && "three"))}>${shown.map(([k, v, o]) =>
    html`<div class="kv-row stat" key=${k}><dt>${dt(k, o)}</dt><dd class="num" title=${o?.title || null}>${hasValue(v) ? figure(v) : Fmt.NONE}</dd></div>`)}</dl>`;
}

// Zero is the normal state of a loss counter; only a count above it is marked.
const alarm = (v, tone) => html`<span class=${v > 0 ? tone : null}>${Fmt.exact(v)}</span>`;

// A labelled form field.
function Field({label, help, children, error}) {
  return html`<label class="field"><span class="field-l">${label}</span>${children}
    ${help && html`<span class="field-h">${help}</span>`}${error && html`<span class="field-e">${error}</span>`}</label>`;
}
