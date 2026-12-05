// Minimal browser stubs shared by the node checks: a DOM (elements, text, classList, dataset, a
// selector subset, events), Storage and a History / Location pair that fires popstate.
// Not a browser: only what the ui/js sources call. Tests drive it through dispatch() / fire().
function makeDom(opts) {
  const shown = !!(opts && opts.visible); // elements count as laid out (offsetParent / getClientRects) unless `props.visible` says otherwise
  const doc = {activeElement: null, listeners: {}};
  const camel = s => s.replace(/-([a-z])/g, (_, c) => c.toUpperCase());
  const kebab = s => s.replace(/[A-Z]/g, c => '-' + c.toLowerCase());
  class Text {
    constructor(s) {
      this.nodeType = 3;
      this.data = String(s);
      this.parentNode = null;
    }
    get textContent() { return this.data; }
    set textContent(v) { this.data = String(v); }
    remove() { if (this.parentNode) this.parentNode.removeChild(this); }
  }
  // selector: comma list of descendant chains of compounds tag#id.cls[attr="v"][attr^='v'][attr]
  function parseCompound(s) {
    const c = {tag: null, id: null, cls: [], attrs: []};
    const re = /([a-zA-Z][\w-]*)|\.([\w-]+)|#([\w-]+)|\[([\w-]+)(?:(\^?)=(?:"([^"]*)"|'([^']*)'))?\]/g;
    let m;
    while ((m = re.exec(s))) {
      if (m[1]) c.tag = m[1].toUpperCase();
      else if (m[2]) c.cls.push(m[2]);
      else if (m[3]) c.id = m[3];
      else c.attrs.push([m[4], m[6] ?? m[7], m[5]]);
    }
    return c;
  }
  const parseSel = sel => sel.split(',').map(s => s.trim().match(/(?:[^\s"'\[]|\[[^\]]*\])+/g).map(parseCompound));
  const matchCompound = (el, c) => (!c.tag || el.tagName === c.tag) && (!c.id || el.getAttribute('id') === c.id) && c.cls.every(x => el.classList.contains(x)) &&
    c.attrs.every(([k, v, pre]) => el.hasAttribute(k) &&
      (v === undefined || (pre ? el.getAttribute(k).startsWith(v) : el.getAttribute(k) === v)));
  function matchOne(el, chain) {
    if (!matchCompound(el, chain[chain.length - 1])) return false;
    let i = chain.length - 2;
    for (let n = el.parentNode; n && n.nodeType === 1 && i >= 0; n = n.parentNode) if (matchCompound(n, chain[i])) i--;
    return i < 0;
  }
  class El {
    constructor(tag) {
      this.nodeType = 1;
      this.tagName = tag.toUpperCase();
      this.childNodes = [];
      this.parentNode = null;
      this.attrs = new Map();
      this.listeners = {};
      this.props = {};
      const self = this;
      this.style = {setProperty(k, v) { this[k] = v; }, removeProperty(k) { delete this[k]; }};
      this.dataset = new Proxy({}, {
        get: (_, k) => self.getAttribute('data-' + kebab(String(k))) ?? undefined,
        set: (_, k, v) => { self.setAttribute('data-' + kebab(String(k)), v); return true; },
        has: (_, k) => self.hasAttribute('data-' + kebab(String(k))),
        deleteProperty: (_, k) => { self.removeAttribute('data-' + kebab(String(k))); return true; },
      });
      this.classList = {
        list: () => (self.getAttribute('class') || '').split(/\s+/).filter(Boolean),
        contains: c => self.classList.list().includes(c),
        add: (...cs) => self.setAttribute('class', [...new Set(self.classList.list().concat(cs))].join(' ')),
        remove: (...cs) => self.setAttribute('class', self.classList.list().filter(x => !cs.includes(x)).join(' ')),
        toggle: (c, force) => {
          const on = force === undefined ? !self.classList.contains(c) : !!force;
          if (on) self.classList.add(c); else self.classList.remove(c);
          return on;
        },
      };
    }
    get children() { return this.childNodes.filter(n => n.nodeType === 1); }
    get firstChild() { return this.childNodes[0] || null; }
    get firstElementChild() { return this.children[0] || null; }
    get parentElement() { return this.parentNode && this.parentNode.nodeType === 1 ? this.parentNode : null; }
    get nextElementSibling() {
      if (!this.parentNode) return null;
      const sib = this.parentNode.children;
      return sib[sib.indexOf(this) + 1] || null;
    }
    get isConnected() { let n = this; while (n.parentNode) n = n.parentNode; return n === doc.body || n === doc.documentElement; }
    get textContent() { return this.childNodes.map(n => n.textContent).join(''); }
    set textContent(v) { for (const n of this.childNodes) n.parentNode = null; this.childNodes = []; if (v !== '') this.appendChild(new Text(v)); }
    get className() { return this.getAttribute('class') || ''; }
    set className(v) { this.setAttribute('class', v); }
    get id() { return this.getAttribute('id') || ''; }
    set id(v) { this.setAttribute('id', v); }
    get title() { return this.getAttribute('title') || ''; }
    set title(v) { this.setAttribute('title', v); }
    get disabled() { return this.hasAttribute('disabled'); }
    set disabled(v) { if (v) this.setAttribute('disabled', ''); else this.removeAttribute('disabled'); }
    get tabIndex() { return Number(this.getAttribute('tabindex') ?? -1); }
    set tabIndex(v) { this.setAttribute('tabindex', String(v)); }
    get value() { return this.props.value ?? this.getAttribute('value') ?? ''; }
    set value(v) { this.props.value = String(v); }
    get checked() { return !!this.props.checked; }
    set checked(v) { this.props.checked = !!v; }
    get type() { return this.getAttribute('type') || ''; }
    get href() { return this.getAttribute('href') || ''; }
    get target() { return this.getAttribute('target') || ''; }
    get offsetParent() { return this.isShown() ? this.parentNode : null; }
    isShown() { return this.props.visible === undefined ? shown : !!this.props.visible; }
    getClientRects() { return this.isShown() ? [this.getBoundingClientRect()] : []; }
    get hidden() { return this.hasAttribute('hidden'); }
    set hidden(v) { if (v) this.setAttribute('hidden', ''); else this.removeAttribute('hidden'); }
    setAttribute(k, v) { this.attrs.set(k, String(v)); }
    getAttribute(k) { return this.attrs.has(k) ? this.attrs.get(k) : null; }
    hasAttribute(k) { return this.attrs.has(k); }
    removeAttribute(k) { this.attrs.delete(k); }
    appendChild(n) {
      if (n.parentNode) n.parentNode.removeChild(n);
      n.parentNode = this;
      this.childNodes.push(n);
      return n;
    }
    append(...ns) { for (const n of ns) this.appendChild(typeof n === 'object' ? n : new Text(n)); }
    insertBefore(n, ref) {
      if (!ref) return this.appendChild(n);
      if (n.parentNode) n.parentNode.removeChild(n);
      n.parentNode = this;
      this.childNodes.splice(this.childNodes.indexOf(ref), 0, n);
      return n;
    }
    removeChild(n) {
      const i = this.childNodes.indexOf(n);
      if (i >= 0) this.childNodes.splice(i, 1);
      n.parentNode = null;
      if (doc.activeElement && (doc.activeElement === n || (n.contains && n.contains(doc.activeElement)))) doc.activeElement = null;
      return n;
    }
    remove() { if (this.parentNode) this.parentNode.removeChild(this); }
    replaceWith(n) {
      const p = this.parentNode;
      if (!p) return;
      p.insertBefore(n, this);
      p.removeChild(this);
    }
    contains(n) { for (; n; n = n.parentNode) if (n === this) return true; return false; }
    all() { const out = []; const walk = e => { for (const c of e.children) { out.push(c); walk(c); } }; walk(this); return out; }
    matches(sel) { return parseSel(sel).some(c => matchOne(this, c)); }
    closest(sel) { for (let n = this; n && n.nodeType === 1; n = n.parentNode) if (n.matches(sel)) return n; return null; }
    querySelectorAll(sel) { const cs = parseSel(sel); return this.all().filter(e => cs.some(c => matchOne(e, c))); }
    querySelector(sel) { return this.querySelectorAll(sel)[0] || null; }
    addEventListener(t, f) { (this.listeners[t] = this.listeners[t] || []).push(f); }
    removeEventListener(t, f) { this.listeners[t] = (this.listeners[t] || []).filter(x => x !== f); }
    dispatch(type, extra) {
      const ev = Object.assign({type, target: this, defaultPrevented: false, preventDefault() { this.defaultPrevented = true; },
        stopPropagation() { this.stopped = true; }}, extra || {});
      for (let n = this; n && !ev.stopped; n = n.parentNode) for (const f of (n.listeners && n.listeners[type]) || []) f(ev);
      return ev;
    }
    click() { if (!this.disabled) this.dispatch('click'); }
    focus() { doc.activeElement = this; }
    blur() { if (doc.activeElement === this) doc.activeElement = doc.body; }
    getBoundingClientRect() { return {top: 0, bottom: 0, left: 0, right: 0, width: 0, height: 0}; }
    scrollIntoView() {}
  }
  doc.createElement = t => new El(t);
  doc.createElementNS = (_, t) => new El(t);
  doc.createTextNode = s => new Text(s);
  doc.documentElement = new El('html');
  doc.body = new El('body');
  doc.documentElement.appendChild(doc.body);
  doc.activeElement = doc.body;
  doc.scrollingElement = {scrollTop: 0};
  doc.getElementById = id => doc.body.querySelector('[id="' + id + '"]');
  doc.querySelector = s => doc.body.querySelector(s);
  doc.querySelectorAll = s => doc.body.querySelectorAll(s);
  doc.addEventListener = (t, f) => { (doc.listeners[t] = doc.listeners[t] || []).push(f); };
  doc.removeEventListener = (t, f) => { doc.listeners[t] = (doc.listeners[t] || []).filter(x => x !== f); };
  doc.elementFromPoint = () => null;
  doc.contains = n => doc.documentElement.contains(n);
  doc.hidden = false;
  return doc;
}

function storage() {
  const m = new Map();
  return {getItem: k => (m.has(k) ? m.get(k) : null), setItem: (k, v) => m.set(k, String(v)), removeItem: k => m.delete(k)};
}

// Location + History over one URL, in the shape Shell uses. back() / forward() move through the
// entries and fire "popstate" like a browser does after the navigation settles (here: synchronously).
function makeNav(href) {
  const origin = new URL(href).origin;
  const entries = [{url: href, state: null}];
  let at = 0;
  const handlers = {};
  const cur = () => new URL(entries[at].url);
  const location = {
    get href() { return cur().href; }, get pathname() { return cur().pathname; }, get search() { return cur().search; },
    get hash() { return cur().hash; }, origin,
  };
  const entry = (state, u) => ({url: u === undefined || u === null ? entries[at].url : new URL(u, cur()).href,
    state: state === undefined ? null : state});
  const history = {
    get state() { return entries[at].state; },
    get length() { return entries.length; },
    pushState(state, _, u) {
      entries.splice(at + 1);
      entries.push(entry(state, u));
      at++;
    },
    replaceState(state, _, u) {
      entries[at] = entry(state, u);
    },
    scrollRestoration: 'auto',
  };
  const fire = (type, ev) => { for (const f of (handlers[type] || []).slice()) f(Object.assign({type}, ev || {})); };
  const go = n => {
    const to = at + n;
    if (to < 0 || to >= entries.length) return;
    at = to;
    fire('popstate', {state: entries[at].state});
  };
  history.back = () => go(-1);
  history.forward = () => go(1);
  return {location, history, entries: () => entries.map(e => e.url.slice(origin.length)), fire,
    addEventListener: (t, f) => { (handlers[t] = handlers[t] || []).push(f); },
    removeEventListener: (t, f) => { handlers[t] = (handlers[t] || []).filter(x => x !== f); }};
}

class MutationObserverStub {
  observe() {}
  disconnect() {}
}

module.exports = {makeDom, storage, makeNav, MutationObserverStub};
