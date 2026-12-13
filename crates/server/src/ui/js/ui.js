"use strict";
// Shared Preact components: icons, controls, tags, meters, tables, overlays (modal and
// drawer with focus return), toasts and the confirm dialog, plus the <TrendChart> wrapper of
// Charts.timeSeries. Dynamic sizes go through CSS variables set with CSSOM (`style` objects), never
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

function Tabs({label, value, options, onChange}) {
  return html`<div class="tabs" role="tablist" aria-label=${label}>
    ${options.map(o => html`<button type="button" role="tab" aria-selected=${o.value === value ? "true" : "false"}
      onClick=${() => onChange(o.value)}>${o.label}${o.count !== undefined && o.count !== null && html`<span class="tab-n num">${Fmt.n(o.count)}</span>`}</button>`)}
  </div>`;
}

function Tag({tone, children, title}) {
  return html`<span class=${cx("tag", tone)} title=${title || null}>${children}</span>`;
}

// Removable filter chip.
function Chip({label, value, onRemove, title}) {
  return html`<span class="chip" title=${title || null}><span class="chip-k">${label}</span><span class="chip-v">${value}</span>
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

function Empty({title, children, icon}) {
  return html`<div class="empty"><${Icon} name=${icon || "inbox"} /><div class="empty-t">${title}</div>
    ${children && html`<div class="empty-s">${children}</div>`}</div>`;
}

function Failed({error, onRetry}) {
  return html`<div class="banner err" role="alert"><${Icon} name="alert" /><span class="grow">加载失败：${error.message}</span>
    ${onRetry && html`<${Btn} size="sm" onClick=${onRetry}>重试</${Btn}>`}</div>`;
}

function Skeleton({rows}) {
  return html`<div class="skel" aria-busy="true" aria-label="加载中">${Array.from({length: rows || 3}, (_, i) =>
    html`<span key=${i} class="skel-line" />`)}</div>`;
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

function Switch({checked, onChange, label, disabled, busy, id}) {
  return html`<label class=${cx("switch", disabled && "is-disabled")}>
    <input type="checkbox" id=${id} role="switch" checked=${!!checked} disabled=${disabled || busy}
      onChange=${e => onChange(e.currentTarget.checked)} /><span class="switch-ui" aria-hidden="true" />
    ${label && html`<span class="switch-l">${label}</span>`}</label>`;
}

function CopyBtn({text, label}) {
  return html`<${Btn} size="sm" kind="ghost" icon="copy" title=${label || "复制"} aria-label=${label || "复制"}
    onClick=${() => copyText(text)}>${label && label}</${Btn}>`;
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
function Layer({title, label, onClose, onOutside = onClose, kind = "dialog", children, foot, tools, cls, anchor, onKeyDown, modal: wanted}) {
  const phone = useMedia("(max-width: 767px)");
  const modal = wanted ?? (kind !== "info" && (kind !== "popup" || phone));
  const host = useMemo(() => document.createElement("div"), [modal]);
  const close = useRef(onClose), outside = useRef(onOutside);
  close.current = onClose;
  outside.current = onOutside;
  const back = kind === "drawer" || kind === "add";
  useLayoutEffect(() => {
    render(html`<dialog class=${cx("layer-box", "layer-" + kind, cls)} aria-label=${label || title}
      onKeyDown=${onKeyDown} onCancel=${e => e.preventDefault()} onClick=${e => {
        onLink(e);
        if (e.target !== e.currentTarget) return;
        const r = e.currentTarget.getBoundingClientRect();
        if (e.clientX < r.left || e.clientX > r.right || e.clientY < r.top || e.clientY > r.bottom) onOutside();
      }}>
      ${title && html`<header class="layer-h">
        ${back && html`<${Btn} cls="phone-only" kind="ghost" icon="back" aria-label="返回" onClick=${onClose} />`}
        <h2 class="layer-t">${title}</h2>${tools}
        <${Btn} kind="ghost" cls=${back && "desktop"} icon="x" aria-label="关闭" onClick=${onClose} />
      </header>`}
      <div class="layer-b">${children}</div>
      ${foot && html`<footer class="layer-f">${foot}</footer>`}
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
      node.style.setProperty("--x", Math.max(8, Math.min(right, r.left)) + "px");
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

function Drawer(props) {
  return html`<${Layer} ...${props} kind="drawer" />`;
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

function FilterChips({s, accounts, chips = Scope.chips(s, accounts), label = "当前筛选", children}) {
  if (!chips.length && !children) return null;
  return html`<div class="chips" role="group" aria-label=${label}>
    ${chips.map(chip => html`<${Chip} key=${chip.id} ...${chip}
      onRemove=${() => Router.setQuery({id: null, ...chip.clear})} />`)}${children}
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
  const {options, loading, error, reload} = useScopeOptions(accounts, refreshTick);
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
  return html`<${Layer} kind="popup" cls="multi-filter" label="筛选" anchor=${anchor} onClose=${close}
    onOutside=${apply} onKeyDown=${key} foot=${html`
      <span class="muted small grow num" aria-live="polite">已选 ${total}</span>
      <${Btn} kind="ghost" size="sm" disabled=${!picked.size} onClick=${() => setDraft({...draft, [dim]: []})}>清空本维</${Btn}>
      <${Btn} kind="ghost" size="sm" disabled=${!total}
        onClick=${() => setDraft(Scope.read(new URLSearchParams()))}>全部清空</${Btn}>
      <${Btn} kind="primary" size="sm" onClick=${apply}>应用</${Btn}>`}>
    <div class="row">
      <div class="search grow"><${Icon} name="search" />
        <input type="search" class="input" aria-label="搜索筛选项" placeholder="搜索订阅、模型、用户或实例"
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
        !matches[dim].length ? html`<${Empty} title="无匹配项" />` :
        matches[dim].map(row => html`<label class="scope-option" key=${row.value} title=${row.value}>
          <input type="checkbox" checked=${picked.has(row.value)} onChange=${() => toggle(row.value)} />
          <span class="grow"><b class="trunc">${row.primary}</b>
            ${row.secondary && html`<span class="trunc small muted">${row.secondary}</span>`}</span>
          <span class="muted num small">${row.configured ? "已配置" : Fmt.n(row.count) + " 次"}</span>
        </label>`)}
    </div>
  </${Layer}>`;
}

function DialogHost() {
  const d = useObservable(Dialogs);
  return d && html`<${ConfirmDialog} key=${d.id} d=${d} />`;
}

// One instance per ask(): typed confirmation text never carries over or resets after a keystroke.
function ConfirmDialog({d}) {
  const [text, setText] = useState("");
  const blocked = d.confirmText && text !== d.confirmText;
  return html`<${Layer} title=${d.title} onClose=${() => d.resolve(false)} foot=${html`
      <${Btn} onClick=${() => d.resolve(false)}>${d.cancel || "取消"}</${Btn}>
      <${Btn} kind=${d.danger ? "danger" : "primary"} disabled=${blocked} data-autofocus=${d.confirmText ? null : true}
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
  return html`<div ref=${box} popover="manual" class="toasts" role="status" aria-live="polite">${list.map(t => html`<div key=${t.id} class=${cx("toast", t.kind)}>
    <${Icon} name=${t.kind === "ok" ? "check" : t.kind === "err" ? "alert" : "info"} /><span>${t.text}</span></div>`)}</div>`;
}

// Key/value grid (detail panes).
function KV({rows}) {
  return html`<dl class="kv">${rows.filter(Boolean).map(([k, v]) => html`<div class="kv-row" key=${k}><dt>${k}</dt><dd>${v === null ||
    v === undefined || v === "" ? Fmt.NONE : v}</dd></div>`)}</dl>`;
}

// A labelled form field.
function Field({label, help, children, error}) {
  return html`<label class="field"><span class="field-l">${label}</span>${children}
    ${help && html`<span class="field-h">${help}</span>`}${error && html`<span class="field-e">${error}</span>`}</label>`;
}
