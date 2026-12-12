// Interaction state-machine checks (B1–B9 of the 0.174 UI ergonomics round). Run from any directory:
//   node scripts/flow-check.cjs
// Loads the real ui/js sources (ui.rs manifest order) into a Node vm on the shared DOM / History
// stubs (scripts/lib/dom.cjs). Shell is started for real (routing, keyboard, leave guard); views that
// are not under test are replaced by stubs, the views under test run on a scripted ctx.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const {loadScripts, read, SRC} = require('./lib/page.cjs');
const {makeDom, storage, makeNav, MutationObserverStub} = require('./lib/dom.cjs');

const tests = [];
const test = (name, fn) => tests.push({name, fn});
const tick = async n => {
  for (let i = 0; i < (n || 4); i++) await new Promise(r => setImmediate(r));
};
const deferred = () => {
  let resolve;
  const promise = new Promise(r => {
    resolve = r;
  });
  return {promise, resolve};
};

// ---------- sandbox ----------
// Every element Shell looks up by id, as the real index.html lays them out (visible, empty).
const CHROME = ['app', 'login', 'login-err', 'login-key', 'login-form', 'login-submit', 'view', 'page-title', 'progress', 'banners',
  'scope', 'scope-chips', 'scope-time-phone', 'auto-btn', 'refresh-btn', 'tab-more', 'topbar', 'layers', 'toasts', 'egress'];

function sandbox(o) {
  o = o || {};
  const document = makeDom({visible: true});
  const nav = makeNav('http://local' + (o.url || '/ui'));
  const json = body => ({status: 200, ok: true, type: 'basic', headers: {get: () => 'application/json', keys: () => []},
    json: async () => body});
  const env = {
    document, localStorage: storage(), sessionStorage: storage(), navigator: {language: o.lang === 'en' ? 'en-US' : 'zh-CN',
      clipboard: {writeText: async () => {}}},
    Intl, CSS: {escape: s => String(s)}, innerWidth: o.width || 1440, innerHeight: 900, scrollY: 0,
    location: nav.location, history: nav.history, addEventListener: nav.addEventListener, removeEventListener: nav.removeEventListener,
    matchMedia: q => ({matches: !!(o.media && o.media[q]), addEventListener() {}, removeEventListener() {}}),
    getComputedStyle: () => ({overflowY: 'visible', position: 'static'}),
    getSelection: () => ({toString: () => ''}),
    MutationObserver: MutationObserverStub, setInterval: () => 0, clearInterval() {},
    scrollBy() {}, scrollTo() {}, requestAnimationFrame: f => f(),
    fetch: async url => json(o.respond ? o.respond(String(url)) : {}),
  };
  const c = loadScripts(env);
  c.window = c;
  c.nav = nav;
  c.doc = document;
  c.I18n.setLang(o.lang || 'zh', {persist: false});
  c.toasts = [];
  c.UI.toast = (text, opts) => c.toasts.push({text, opts});
  return c;
}

// The page chrome Shell.start() expects, plus the nav links.
function chrome(c) {
  const d = c.doc, mk = (tag, id, cls) => {
    const el = d.createElement(tag);
    if (id) el.setAttribute('id', id);
    if (cls) el.setAttribute('class', cls);
    return el;
  };
  for (const id of CHROME) {
    const el = mk(id === 'login-key' ? 'input' : id === 'login-form' ? 'form' : id.endsWith('btn') || id.startsWith('tab') ? 'button' : 'div', id);
    if (id === 'login') el.classList.add('hide');
    if (id === 'scope-time-phone' || id === 'auto-btn') el.appendChild(mk('span', null, 'v'));
    if (id === 'auto-btn') el.appendChild(mk('span', null, 'dot'));
    d.body.appendChild(el);
  }
  const links = {};
  for (const [name, href] of [['overview', '/ui'], ['requests', '/ui/requests'], ['accounts', '/ui/accounts'], ['settings', '/ui/settings']]) {
    const a = mk('a');
    a.setAttribute('href', href);
    a.setAttribute('data-nav', name);
    d.body.appendChild(a);
    links[name] = a;
  }
  c.links = links;
  return c;
}

// Views not under test: they only record their mounts.
function stubViews(c, names) {
  c.mounts = [];
  for (const n of names) {
    c.Views[n] = {title: () => n, scope: [], mount(root, ctx) {
      c.mounts.push(n);
      if (c.onMount && c.onMount[n]) c.onMount[n](root, ctx);
    }, unmount() {
      if (c.onUnmount && c.onUnmount[n]) c.onUnmount[n]();
    }};
  }
}

function started(o) {
  const c = chrome(sandbox(o));
  stubViews(c, (o && o.stub) || ['overview', 'requests', 'accounts', 'settings', 'system']);
  c.Api.setKey('k');
  return c;
}

const press = (c, key, target, extra) => {
  const ev = Object.assign({type: 'keydown', key, target: target || c.doc.body, ctrlKey: false, metaKey: false, altKey: false,
    defaultPrevented: false, preventDefault() { this.defaultPrevented = true; }}, extra || {});
  for (const f of (c.doc.listeners.keydown || []).slice()) f(ev);
  return ev;
};
const clickLink = (c, a, extra) => {
  const ev = Object.assign({type: 'click', target: a, button: 0, defaultPrevented: false, metaKey: false, ctrlKey: false, shiftKey: false,
    altKey: false, preventDefault() { this.defaultPrevented = true; }}, extra || {});
  for (const f of (c.doc.listeners.click || []).slice()) f(ev);
  return ev;
};
const path_ = c => c.nav.location.pathname + c.nav.location.search + c.nav.location.hash;

// ---------- B2: "/" ----------
test('B2 "/" goes to the first visible search box, else a visible scope control; pin and hidden controls are skipped', () => {
  const c = started({url: '/ui/requests'});
  c.Shell.start();
  const root = c.doc.getElementById('view'), scope = c.doc.getElementById('scope');
  const mk = (parent, tag, attrs) => {
    const el = c.doc.createElement(tag);
    for (const k in attrs) el.setAttribute(k, attrs[k]);
    parent.appendChild(el);
    return el;
  };
  const pin = mk(scope, 'button', {'data-fk': 'scope-pin'});
  const account = mk(scope, 'button', {'data-fk': 'scope-account'});
  const all = mk(scope, 'button', {'data-fk': 'scope-all'});
  const clicks = [];
  for (const el of [pin, account, all]) el.addEventListener('click', () => clicks.push(el.dataset.fk));
  // phone width: the per-field buttons are laid out nowhere, "Filters" is shown
  account.props.visible = false;
  let ev = press(c, '/');
  assert.equal(c.doc.activeElement, all, 'falls back to the visible Filters button');
  assert.deepEqual(clicks, ['scope-all'], 'a button target is opened');
  assert.equal(ev.defaultPrevented, true);
  // desktop: the first per-field button, never the time pin
  account.props.visible = true;
  clicks.length = 0;
  press(c, '/');
  assert.equal(c.doc.activeElement, account);
  assert.deepEqual(clicks, ['scope-account']);
  // a search box beats scope controls; one that is hidden, disabled or aria-hidden is passed over
  const hidden = mk(root, 'input', {'data-search': ''});
  hidden.props.visible = false;
  const disabled = mk(root, 'input', {'data-search': ''});
  disabled.disabled = true;
  const aria = mk(root, 'input', {'data-search': '', 'aria-hidden': 'true'});
  const real = mk(root, 'input', {'data-search': ''});
  clicks.length = 0;
  press(c, '/');
  assert.equal(c.doc.activeElement, real);
  assert.deepEqual(clicks, [], 'an input is only focused');
  assert.ok(![hidden, disabled, aria].includes(c.doc.activeElement));
  // nothing visible at all: no focus change, the key is left alone
  real.props.visible = false;
  account.props.visible = false;
  all.props.visible = false;
  c.doc.activeElement = c.doc.body;
  ev = press(c, '/');
  assert.equal(c.doc.activeElement, c.doc.body);
  assert.equal(ev.defaultPrevented, false);
  // typing in a field never triggers it
  real.props.visible = true;
  press(c, '/', real);
  assert.equal(c.doc.activeElement, c.doc.body);
});

// ---------- B3: leave guard ----------
// A settings stub with the real guard contract: fn(url) → null | Promise<boolean>.
function guarded(c) {
  const g = {dirty: 1, asked: [], pending: []};
  c.onMount = {settings: () => c.Shell.setLeaveGuard(url => {
    if (!g.dirty) return null;
    const d = deferred();
    g.asked.push(url.pathname + url.search + url.hash);
    g.pending.push(d);
    return d.promise;
  })};
  c.onUnmount = {settings: () => c.Shell.setLeaveGuard(null)};
  return g;
}

test('B3 go() asks only when the path changes; answering no stays, yes leaves and drops the guard', async () => {
  const c = started({url: '/ui/settings'});
  const g = guarded(c);
  c.Shell.start();
  assert.deepEqual(c.mounts, ['settings']);
  c.Shell.go('/ui/requests');
  assert.deepEqual(g.asked, ['/ui/requests']);
  assert.equal(path_(c), '/ui/settings', 'nothing moved while the question is open');
  g.pending[0].resolve(false);
  await tick();
  assert.equal(path_(c), '/ui/settings');
  assert.deepEqual(c.mounts, ['settings']);
  c.Shell.go('/ui/accounts');
  g.pending[1].resolve(true);
  await tick();
  assert.equal(path_(c), '/ui/accounts');
  assert.deepEqual(c.mounts, ['settings', 'accounts']);
  assert.equal(g.asked.length, 2, 'the confirmed leave does not ask again');
  c.Shell.go('/ui/requests');
  assert.equal(path_(c), '/ui/requests', 'the guard left with the view');
});

test('B3 same-page #hash and ?query moves inside settings never ask', async () => {
  const c = started({url: '/ui/settings'});
  const g = guarded(c);
  c.Shell.start();
  c.Shell.go('/ui/settings#network');
  c.Shell.go('/ui/settings?x=1#audit');
  c.Shell.go('/ui/settings/#prices');
  assert.deepEqual(g.asked, []);
  assert.equal(path_(c), '/ui/settings/#prices');
});

test('B3 link click and g + key go through the same guard', async () => {
  const c = started({url: '/ui/settings'});
  const g = guarded(c);
  c.Shell.start();
  const ev = clickLink(c, c.links.requests);
  assert.equal(ev.defaultPrevented, true);
  assert.deepEqual(g.asked, ['/ui/requests']);
  g.pending[0].resolve(false);
  await tick();
  // g then a: the shortcut is asked too
  press(c, 'g');
  press(c, 'a');
  assert.deepEqual(g.asked, ['/ui/requests', '/ui/accounts']);
  assert.equal(path_(c), '/ui/settings');
  g.pending[1].resolve(true);
  await tick();
  assert.equal(path_(c), '/ui/accounts');
  // a hash link of the same page (a settings section) is free
  const c2 = started({url: '/ui/settings'});
  const g2 = guarded(c2);
  c2.Shell.start();
  c2.links.settings.setAttribute('href', '/ui/settings#audit');
  clickLink(c2, c2.links.settings);
  assert.deepEqual(g2.asked, []);
  assert.equal(path_(c2), '/ui/settings#audit');
  // a modified click is the browser's (new tab), not ours
  const c3 = started({url: '/ui/settings'});
  const g3 = guarded(c3);
  c3.Shell.start();
  assert.equal(clickLink(c3, c3.links.requests, {ctrlKey: true}).defaultPrevented, false);
  assert.deepEqual(g3.asked, []);
});

test('B3 Back: the address is restored at once, one question, cancel stays, confirm leaves, no loop', async () => {
  const c = started({url: '/ui'});
  const g = guarded(c);
  c.Shell.start();
  c.Shell.go('/ui/settings');
  assert.deepEqual(c.mounts, ['overview', 'settings']);
  const before = c.nav.entries().length;
  c.nav.history.back();
  assert.equal(path_(c), '/ui/settings', 'the address bar is put back before the answer');
  assert.deepEqual(g.asked, ['/ui']);
  assert.equal(c.nav.entries().length, before, 'the restore replaces the popped entry; history does not pile up');
  // a second Back while the question is open: same question, address restored again
  c.nav.history.back();
  assert.equal(path_(c), '/ui/settings');
  assert.equal(g.asked.length, 1, 'only one question at a time');
  g.pending[0].resolve(false);
  await tick();
  assert.equal(path_(c), '/ui/settings');
  assert.deepEqual(c.mounts, ['overview', 'settings'], 'cancel: the view stays mounted, nothing remounted');
  assert.equal(g.asked.length, 1, 'cancel does not trigger the guard again');
  // Back again after cancelling asks again, and yes leaves
  c.nav.history.back();
  assert.equal(g.asked.length, 2);
  g.pending[1].resolve(true);
  await tick();
  assert.equal(path_(c), '/ui');
  assert.deepEqual(c.mounts, ['overview', 'settings', 'overview']);
  assert.equal(g.asked.length, 2);
});

test('B3 Back / Forward inside settings (hash entries) apply without a question', async () => {
  const c = started({url: '/ui/settings'});
  const g = guarded(c);
  c.Shell.start();
  c.Shell.go('/ui/settings#network');
  c.Shell.go('/ui/settings#prices');
  c.nav.history.back();
  assert.equal(path_(c), '/ui/settings#network');
  c.nav.history.back();
  assert.equal(path_(c), '/ui/settings');
  c.nav.history.forward();
  assert.equal(path_(c), '/ui/settings#network');
  assert.deepEqual(g.asked, []);
});

test('B3 without a guard (or a clean form) navigation is immediate and synchronous', () => {
  const c = started({url: '/ui/settings'});
  const g = guarded(c);
  g.dirty = 0;
  c.Shell.start();
  c.Shell.go('/ui/requests');
  assert.equal(path_(c), '/ui/requests');
  assert.deepEqual(g.asked, []);
});

test('B3 the real settings view: edits make Shell ask (shared wording), clean or unmounted does not', async () => {
  const c = started({url: '/ui/settings', stub: ['overview', 'requests', 'accounts', 'system']});
  const asked = [];
  let answer = deferred();
  c.UI.confirm = o => {
    asked.push(o);
    return answer.promise;
  };
  c.Shell.start();
  await tick();
  const S = c.Views.settings._state();
  assert.ok(S, 'settings mounted');
  c.Shell.go('/ui/requests');
  assert.equal(path_(c), '/ui/requests', 'no edits: leaves freely');
  assert.equal(asked.length, 0);
  c.Shell.go('/ui/settings');
  await tick();
  const S2 = c.Views.settings._state();
  S2.draft.edit('routing.strategy', 'a', 'b');
  c.Shell.go('/ui/accounts');
  assert.equal(asked.length, 1);
  assert.equal(path_(c), '/ui/settings');
  assert.equal(asked[0].title, c.I18n.t('settings.leaveTitle'));
  assert.equal(asked[0].ok, c.I18n.t('settings.leaveGo'));
  assert.equal(asked[0].cancel, c.I18n.t('settings.stay'));
  assert.equal(asked[0].danger, true);
  assert.equal(asked[0].body, c.I18n.t('settings.leaveBody', {n: 1}));
  c.Shell.go('/ui/settings#network');
  assert.equal(asked.length, 1, 'a section hash is no leave');
  answer.resolve(true);
  await tick();
  assert.equal(path_(c), '/ui/accounts');
  assert.equal(c.Views.settings._state(), null, 'unmounted');
  c.Shell.go('/ui/requests');
  assert.equal(asked.length, 1, 'the guard is gone with the view');
  // the capture-phase click listener of the old guard no longer exists
  const src = read('ui/js/views/settings.js');
  assert.ok(!src.includes('guardLeave, true'), 'settings.js has no capture-phase leave listener');
});

// ---------- view ctx: every request is answered by the test ----------
function viewCtx(c, name, o) {
  o = o || {};
  const calls = [];
  const root = c.doc.createElement('main');
  c.doc.body.appendChild(root);
  const subs = {refresh: [], scope: [], lang: [], cleanup: [], status: []};
  let alive = true;
  const ctx = {
    root, name, route: {view: name, query: new URLSearchParams(o.query || ''), hash: o.hash || ''}, alive: () => alive,
    get(url, opts) {
      return new Promise((resolve, reject) => {
        const call = {path: url, url: new URL(url, 'http://local'), done: false,
          ok(data) {
            call.done = true;
            resolve(data);
          },
          fail(status, message) {
            call.done = true;
            reject(Object.assign(new Error(message || 'HTTP ' + status), {status}));
          },
          stale() {
            call.done = true;
            reject(Object.assign(new Error('stale'), {kind: 'stale'}));
          },
          network() {
            call.done = true;
            reject(Object.assign(new Error('network'), {kind: 'network'}));
          }};
        calls.push(call);
        if (o.auto) o.auto(call);
      });
    },
    post: (url, body) => ctx.get(url, body),
    req: (m, url) => ctx.get(url),
    onRefresh: f => subs.refresh.push(f),
    onScope: f => subs.scope.push(c.Shell.scope.onChange(f)),
    onLang: f => subs.lang.push(f),
    onStatus: f => subs.status.push(f),
    onCleanup: f => subs.cleanup.push(f),
    listen() {},
    interval: () => 0,
    timeout: () => 0,
    busy: p => p,
    setParams(patch) {
      const q = new URLSearchParams(c.nav.location.search);
      for (const k in patch) {
        const v = patch[k];
        if (v === '' || v === null || v === undefined || v === false) q.delete(k);
        else q.set(k, v === true ? '1' : String(v));
      }
      c.nav.history.replaceState(c.nav.history.state, '', c.nav.location.pathname + (q.toString() ? '?' + q : '') + c.nav.location.hash);
    },
    setHash() {},
    fails: [],
    fail(e, name) {
      ctx.fails.push({e, name});
    },
  };
  ctx.calls = calls;
  ctx.subs = subs;
  ctx.kill = () => {
    alive = false;
  };
  ctx.open = prefix => calls.filter(x => !x.done && x.path.startsWith(prefix));
  ctx.refresh = () => Promise.all(subs.refresh.map(f => f({auto: false})));
  return ctx;
}
const find = (root, sel) => root.querySelector(sel);
const text = el => el.textContent;

// ---------- B4: overview, first load fails ----------
const SUMMARY = {summary: {from_ms: 0, to_ms: 864e5, total: {count: 10, failures: 1, failure_rate: 0.1, cancelled: 0, incomplete: 0, unknown: 0,
  prewarm_count: 0, usage_samples: 10, input_tokens: 100, output_tokens: 50, cached_tokens: 0, cost_usd: 1, unknown_price: 0}, buckets: []},
  refusals: null, recorder: null};

test('B4 overview: a failed first load is one error state with retry (no skeletons, no banner, no toast)', async () => {
  const c = started({url: '/ui', stub: ['requests', 'accounts', 'settings', 'system']});
  const ctx = viewCtx(c, 'overview');
  c.Shell.refresh = () => {
    ctx.refreshed = (ctx.refreshed || 0) + 1;
  };
  c.Views.overview.mount(ctx.root, ctx);
  await tick();
  for (const call of ctx.open('/usage/v1/summary')) call.fail(500, 'boom');
  for (const call of ctx.open('/usage/v1/occupancy')) call.fail(500, 'boom');
  for (const call of ctx.open('/usage/v1/records')) call.fail(500, 'boom');
  await tick(8);
  const hero = find(ctx.root, '.ov-hero');
  assert.ok(find(hero, '.empty.err'), 'one error state in place of the hero skeleton');
  assert.ok(!find(hero, '.skeleton'), 'no skeleton left in the hero');
  assert.ok(find(hero, 'button'), 'with a retry button');
  assert.equal(ctx.root.querySelectorAll('.empty.err').length, 1, 'exactly one error state on the page');
  const parts = find(ctx.root, '.ov').children;
  assert.equal(parts.length, 5, 'notice, hero, trend, grid, breakdown');
  for (const el of parts.slice(2)) assert.ok(el.classList.contains('hide'), 'the cards below the hero are hidden');
  assert.equal(find(ctx.root, '.banner'), null, 'no duplicate banner');
  assert.deepEqual(ctx.fails, [], 'no duplicate toast');
  find(hero, 'button').click();
  assert.equal(ctx.refreshed, 1, 'retry refreshes through Shell');
  // the next refresh starts from the loading state again
  const before = ctx.calls.length;
  ctx.refresh();
  await tick();
  assert.ok(ctx.calls.length > before);
  assert.ok(!find(hero, '.empty.err'), 'retrying shows the loading state, not the old error');
  assert.ok(find(ctx.root, '.ov').children.every(el => !el.classList.contains('hide')), 'the page shows again');
});

test('B4 overview: with a snapshot a failed refresh keeps the numbers and explains in a banner', async () => {
  const c = started({url: '/ui', stub: ['requests', 'accounts', 'settings', 'system']});
  const ctx = viewCtx(c, 'overview');
  c.Views.overview.mount(ctx.root, ctx);
  await tick();
  for (const call of ctx.open('/usage/v1/summary')) call.ok(SUMMARY);
  for (const call of ctx.open('/usage/v1/occupancy')) call.ok({});
  for (const call of ctx.open('/usage/v1/records')) call.ok({records: []});
  await tick(8);
  assert.ok(find(ctx.root, '.ov-tiles'), 'the tiles are drawn');
  ctx.refresh();
  await tick();
  for (const call of ctx.open('/usage/v1/summary')) call.fail(500, 'boom');
  for (const call of ctx.open('/usage/v1/occupancy')) call.ok({});
  for (const call of ctx.open('/usage/v1/records')) call.ok({records: []});
  await tick(8);
  assert.ok(find(ctx.root, '.ov-tiles'), 'the snapshot stays');
  assert.equal(ctx.root.querySelectorAll('.empty.err').length, 0, 'no replacing error state');
  const banner = find(ctx.root, '.banner');
  assert.ok(banner && text(banner).includes(c.I18n.t('overview.keepLast')), 'the banner says the last result is kept');
  assert.equal(ctx.fails.length, 1, 'the manual refresh also toasts');
});

// ---------- B9: system, recorder card ----------
async function mountSystem() {
  const c = started({url: '/ui/system', stub: ['overview', 'requests', 'accounts', 'settings']});
  const ctx = viewCtx(c, 'system');
  c.Views.system.mount(ctx.root, ctx);
  await tick();
  return {c, ctx, rec: () => find(ctx.root, '.sys-recorder')};
}
const answerMemory = ctx => {
  for (const call of ctx.open('/admin/v1/memory')) call.ok({now: {at_ms: 1e12}});
};

test('B9 system: 404 on the recorder source is a plain "usage log is off" state, not an error', async () => {
  const {c, ctx, rec} = await mountSystem();
  answerMemory(ctx);
  for (const call of ctx.open('/usage/v1/summary')) call.fail(404, 'not found');
  await tick(6);
  assert.ok(rec() && !rec().classList.contains('hide'), 'the card is shown');
  assert.equal(rec().querySelectorAll('.empty.err').length, 0, 'not an error state');
  assert.ok(text(rec()).includes(c.I18n.t('system.recorderOff')));
  assert.deepEqual(ctx.fails, [], 'no toast');
});

test('B9 system: a 5xx / network failure stays inside the recorder card with a retry; the rest of the page loads', async () => {
  const {ctx, rec} = await mountSystem();
  answerMemory(ctx);
  for (const call of ctx.open('/usage/v1/summary')) call.fail(503, 'unavailable');
  await tick(6);
  assert.equal(ctx.fails.length, 0, 'loadAll does not fail the page');
  assert.equal(ctx.root.querySelectorAll('.empty.err').length, 1, 'one local error state');
  assert.ok(find(rec(), '.empty.err'), 'inside the recorder card');
  assert.ok(text(rec()).includes('unavailable'));
  // retry: asks the recorder source again, and a good answer replaces the error state
  const retry = find(rec(), '.empty button');
  const before = ctx.calls.length;
  retry.click();
  await tick();
  const again = ctx.open('/usage/v1/summary');
  assert.ok(ctx.calls.length > before && again.length === 1, 'retry only re-reads the recorder');
  again[0].ok({summary: {}, recorder: {accepted: 5, written: 5, dropped: 0, write_errors: 0, purged: 0}});
  await tick(6);
  assert.equal(rec().querySelectorAll('.empty.err').length, 0);
  assert.ok(find(rec(), '.sys-rec'), 'counters are shown');
  // a network failure is the same
  ctx.refresh();
  await tick();
  answerMemory(ctx);
  for (const call of ctx.open('/usage/v1/summary')) call.network();
  await tick(6);
  assert.ok(find(rec(), '.empty.err'));
  assert.equal(ctx.fails.length, 0);
});

test('B9 system: a stale / quiet answer is passed through, not shown as an error', async () => {
  const {ctx, rec} = await mountSystem();
  answerMemory(ctx);
  for (const call of ctx.open('/usage/v1/summary')) call.stale();
  await tick(6);
  assert.equal(ctx.fails.length, 0);
  assert.equal(rec().querySelectorAll('.empty.err').length, 0);
});

// ---------- accounts: B6 local filter + keyboard, B8 first-load failure ----------
const ACCOUNTS = {write_enabled: true, usage_enabled: true, strategy: 'round_robin', accounts: [
  {id: 'acc-1', email: 'Alice@Example.com', status: 'normal', plan: 'plus'},
  {id: 'acc-2', email: 'bob@example.com', status: 'normal', plan: 'pro'},
  {id: 'work-3', email: 'carol@corp.test', status: 'cooling', plan: 'plus'}]};

async function mountAccounts(first) {
  const c = started({url: '/ui/accounts', stub: ['overview', 'requests', 'settings', 'system']});
  const opened = [];
  c.UI.drawer = o => {
    opened.push(o.title);
    return {body: c.doc.createElement('div'), setTitle() {}, close() {}, opener: null};
  };
  const ctx = viewCtx(c, 'accounts');
  c.Views.accounts.mount(ctx.root, ctx);
  await tick();
  const answer = (path, fn) => ctx.open(path).forEach(fn);
  if (first === 'ok') {
    answer('/admin/v1/accounts', call => call.ok(ACCOUNTS));
    answer('/usage/v1/quota', call => call.ok({accounts: []}));
    answer('/usage/v1/reset-credits', call => call.ok({accounts: []}));
    await tick(8);
  }
  return {c, ctx, opened, answer, rows: () => ctx.root.querySelectorAll('.acc-row').filter(r => !r.classList.contains('acc-head')),
    list: () => find(ctx.root, '.acc-list')};
}

test('B8 accounts: a first load that failed shows one error state (no summary shell, no toast); a snapshot keeps the old behaviour', async () => {
  const {ctx, answer} = await mountAccounts();
  answer('/admin/v1/accounts', call => call.fail(500, 'server said no'));
  answer('/usage/v1/quota', call => call.fail(500, 'x'));
  answer('/usage/v1/reset-credits', call => call.fail(500, 'x'));
  await tick(8);
  assert.equal(ctx.root.querySelectorAll('.empty.err').length, 1, 'exactly one error state');
  assert.ok(text(ctx.root).includes('server said no'));
  const sum = find(ctx.root, '.acc-summary');
  assert.ok(sum.classList.contains('hide'), 'the empty summary card is hidden');
  assert.deepEqual(ctx.fails, [], 'no extra toast');
  // retry reads again, and the page appears
  find(ctx.root, '.empty button').click();
  await tick();
  answer('/admin/v1/accounts', call => call.ok(ACCOUNTS));
  answer('/usage/v1/quota', call => call.ok({accounts: []}));
  answer('/usage/v1/reset-credits', call => call.ok({accounts: []}));
  await tick(8);
  assert.equal(ctx.root.querySelectorAll('.empty.err').length, 0);
  assert.ok(!sum.classList.contains('hide'));
  assert.equal(ctx.root.querySelectorAll('.acc-row').length - 1, 3);
  // snapshot kept, refresh fails: banner with the kept time, and the toast as before
  ctx.refresh();
  await tick();
  answer('/admin/v1/accounts', call => call.fail(500, 'later failure'));
  answer('/usage/v1/quota', call => call.ok({accounts: []}));
  answer('/usage/v1/reset-credits', call => call.ok({accounts: []}));
  await tick(8);
  assert.equal(ctx.root.querySelectorAll('.acc-row').length - 1, 3, 'rows stay');
  assert.ok(find(ctx.root, '.banner'), 'the keep-snapshot banner');
  assert.equal(ctx.fails.length, 1, 'a refresh with a snapshot still toasts');
});

test('B6 accounts: local filter by name / email / id, case-insensitive, no request, no URL write', async () => {
  const {c, ctx, rows} = await mountAccounts('ok');
  assert.equal(rows().length, 3);
  const input = find(ctx.root, 'input[data-search]');
  assert.ok(input, 'a [data-search] input above the list (the "/" target)');
  assert.equal(input.getAttribute('type'), 'search');
  const calls = ctx.calls.length, url = path_(c);
  const type = v => {
    input.value = v;
    input.dispatch('input');
  };
  type('ALICE');
  assert.deepEqual(rows().map(r => r.dataset.key), ['acc-1'], 'email, upper case typed');
  type(' corp.test ');
  assert.deepEqual(rows().map(r => r.dataset.key), ['work-3'], 'substring of the email, trimmed');
  type('acc-');
  assert.deepEqual(rows().map(r => r.dataset.key), ['acc-1', 'acc-2'], 'by id');
  type('nobody');
  assert.equal(rows().length, 0);
  assert.ok(!find(ctx.root, '.acc-find-none').classList.contains('hide'), 'an empty result says so');
  type('');
  assert.equal(rows().length, 3);
  assert.ok(find(ctx.root, '.acc-find-none').classList.contains('hide'));
  assert.equal(ctx.calls.length, calls, 'filtering makes no request');
  assert.equal(path_(c), url, 'and writes nothing to the URL');
  // Esc clears the box
  type('bob');
  assert.equal(rows().length, 1);
  const esc = input.dispatch('keydown', {key: 'Escape'});
  assert.equal(input.value, '');
  assert.equal(rows().length, 3);
  assert.equal(esc.defaultPrevented, true);
});

test('B6 accounts: j / k move the current row (roving tabindex, aria-current), Enter opens, typing is left alone', async () => {
  const {c, ctx, opened, rows} = await mountAccounts('ok');
  const cur = () => rows().filter(r => r.getAttribute('aria-current') === 'true').map(r => r.dataset.key);
  const tabbable = () => rows().filter(r => r.getAttribute('tabindex') === '0').map(r => r.dataset.key);
  assert.deepEqual(cur(), ['acc-1']);
  assert.deepEqual(tabbable(), ['acc-1'], 'one tab stop in the list');
  assert.ok(rows().every(r => r.hasAttribute('tabindex')));
  const [r1, r2, r3] = rows();
  r1.focus();
  let ev = r1.dispatch('keydown', {key: 'j'});
  assert.equal(c.doc.activeElement, r2, 'j moves down and focuses');
  assert.deepEqual(cur(), ['acc-2']);
  assert.deepEqual(tabbable(), ['acc-2']);
  assert.equal(ev.defaultPrevented, true);
  r2.dispatch('keydown', {key: 'j'});
  r3.dispatch('keydown', {key: 'j'});
  assert.equal(c.doc.activeElement, r3, 'the end of the list stays put');
  r3.dispatch('keydown', {key: 'k'});
  assert.equal(c.doc.activeElement, r2, 'k moves up');
  r1.dispatch('keydown', {key: 'k'});
  assert.equal(c.doc.activeElement, r2, 'k on the first row is no-op after focus moved');
  // Enter on the row opens its details; Enter on an inner button is that button's own business
  r2.dispatch('keydown', {key: 'Enter'});
  assert.deepEqual(opened, ['bob@example.com']);
  const name = find(r3, '.acc-name');
  name.dispatch('keydown', {key: 'Enter'});
  assert.equal(opened.length, 1, 'Enter on the name button is left to the button');
  // typing in the filter box never moves rows
  const input = find(ctx.root, 'input[data-search]');
  c.doc.activeElement = input;
  for (const k of ['j', 'k']) input.dispatch('keydown', {key: k});
  assert.deepEqual(cur(), ['acc-2']);
  // ArrowDown / Enter from the box goes to the current row
  input.dispatch('keydown', {key: 'ArrowDown'});
  assert.equal(c.doc.activeElement, r2);
  // the current row survives a filter that still lists it, else the first one takes over
  input.value = 'carol';
  input.dispatch('input');
  assert.deepEqual(cur(), ['work-3']);
  assert.deepEqual(tabbable(), ['work-3']);
});

test('B6 accounts: the "?" help lists the accounts shortcuts in both languages (replacing the generic j k / Enter rows)', () => {
  const c = started({url: '/ui/accounts', stub: ['overview', 'requests', 'settings', 'system']});
  const modals = [];
  c.UI.modal = o => modals.push(o);
  c.Shell.start();
  assert.equal(c.Shell.current(), 'accounts');
  const rowsOf = () => {
    press(c, '?');
    const body = modals.at(-1).body;
    const out = [];
    for (let i = 0; i < body.children.length; i += 2) out.push([body.children[i].textContent, body.children[i + 1].textContent]);
    return out;
  };
  for (const lang of ['zh', 'en']) {
    c.I18n.setLang(lang, {persist: false});
    const rows = rowsOf(), by = k => rows.filter(r => r[0] === k);
    assert.equal(by('/').length, 1, 'one "/" row');
    assert.equal(by('jk').length, 1, 'one "j k" row (no generic duplicate)');
    assert.equal(by('Enter').length, 1);
    assert.equal(by('/')[0][1], c.I18n.t('accounts.keys.find'));
    assert.equal(by('jk')[0][1], c.I18n.t('accounts.keys.move'));
    assert.equal(by('Enter')[0][1], c.I18n.t('accounts.keys.open'));
    assert.ok(rows.some(r => r[0] === 'go'), 'the general rows stay');
  }
});

// ---------- requests: B5 "more filters" commit, B7 next step ----------
const rec = (id, extra) => Object.assign({request_id: id, ts_ms: 1794832351275, model: 'gpt-5', status: 200, outcome: 'completed',
  transport: 'sse', duration_ms: 1000, ttft_ms: 200, input_tokens: 10, output_tokens: 5, account: 'alice', next: [], has_detail: false}, extra);

async function mountRequests(o) {
  o = o || {};
  const phone = '(max-width: 767px), (pointer: coarse) and (max-height: 500px)';
  const c = started({url: '/ui/requests' + (o.search || ''), media: o.phone ? {[phone]: true} : {'(min-width: 1280px)': !!o.split},
    stub: ['overview', 'accounts', 'settings', 'system']});
  const ctx = viewCtx(c, 'requests', {query: (o.search || '').replace(/^\?/, '')});
  c.Shell.scope.set(c.Shell.scopeFromQuery(ctx.route.query), {silent: true});
  c.visits = [];
  c.Shell.go = url => c.visits.push(url);
  c.layers = [];
  c.UI.popover = (anchor, content, opts) => {
    const l = {anchor, content, opts, close: () => opts.onClose && opts.onClose()};
    c.layers.push(l);
    return l;
  };
  c.UI.sheet = opts => {
    const l = {content: opts.body, opts, close: () => opts.onClose && opts.onClose()};
    c.layers.push(l);
    return l;
  };
  c.Views.requests.mount(ctx.root, ctx);
  await tick();
  const rows = o.rows || [];
  for (const call of ctx.open('/usage/v1/records?')) call.ok({records: rows, total: rows.length, next_before_id: null});
  for (const call of ctx.open('/usage/v1/records/counts')) call.ok({all: rows.length, error: 0, upstream: 0, unfinished: 0, refused: 0, causes: {}});
  for (const call of ctx.open('/usage/v1/summary')) call.ok({summary: {buckets: []}});
  await tick(6);
  return {c, ctx, S: () => c.Views.requests._state()};
}
const lists = ctx => ctx.open('/usage/v1/records?');

test('B5 requests: "more filters" keeps a draft until Apply, and outside click discards it', async () => {
  const {c, ctx, S} = await mountRequests({search: '?fcode=old_code'});
  assert.equal(S().st.f.fcode, 'old_code');
  const open = () => {
    find(ctx.root, '.rq-more-btn').click();
    return c.layers.at(-1);
  };
  const box = (layer, k) => layer.content.querySelector('input[data-k="' + k + '"]');
  const applyBtn = layer => layer.content.querySelector('.rq-more-foot .btn-primary');
  // typing and clicking outside discards the draft
  let layer = open();
  box(layer, 'fcode').value = 'unsaved_code';
  box(layer, 'fcode').dispatch('input');
  let before = ctx.calls.length;
  layer.close();
  await tick();
  assert.equal(S().st.f.fcode, 'old_code', 'closing without Apply discards the draft');
  assert.equal(ctx.calls.length, before, 'no reload on discard');
  // clicking Apply commits all edited fields in one reload
  layer = open();
  box(layer, 'fcode').value = ' new_code ';
  box(layer, 'fcode').dispatch('input');
  box(layer, 'fthread').value = '0199aaaa-bbbb-cccc-dddd-eeeeffff0001';
  box(layer, 'fthread').dispatch('input');
  before = ctx.calls.length;
  applyBtn(layer).click();
  await tick();
  assert.equal(S().st.f.fcode, 'new_code', 'trimmed value applied');
  assert.equal(S().st.f.fthread, '0199aaaa-bbbb-cccc-dddd-eeeeffff0001');
  const q = new URLSearchParams(c.nav.location.search);
  assert.equal(q.get('fcode'), 'new_code');
  assert.ok(ctx.calls.length > before, 'the list reloads once on Apply');
  // applying with no changes triggers no reload
  layer = open();
  const n = ctx.calls.length;
  applyBtn(layer).click();
  await tick();
  assert.equal(ctx.calls.length, n, 'nothing changed: no reload');
});

test('B5 requests: Esc closes "more filters" without applying what was typed', async () => {
  const {c, ctx, S} = await mountRequests({search: '?fcode=old_code'});
  find(ctx.root, '.rq-more-btn').click();
  const layer = c.layers.at(-1);
  const input = layer.content.querySelector('input[data-k="fcode"]');
  input.value = 'typed_code';
  input.dispatch('input');
  const n = ctx.calls.length;
  input.dispatch('keydown', {key: 'Escape'});
  layer.close();
  await tick();
  assert.equal(S().st.f.fcode, 'old_code', 'Esc discards');
  assert.equal(ctx.calls.length, n, 'no reload');
});

test('B5 requests: phone sheet applies on Apply and discards on dismiss', async () => {
  const {c, ctx, S} = await mountRequests({phone: true});
  find(ctx.root, '.rq-more-btn').click();
  let layer = c.layers.at(-1);
  assert.ok(layer.opts.title, 'a sheet on phones');
  layer.content.querySelector('input[data-k="fcode"]').value = 'usage_limit';
  layer.content.querySelector('input[data-k="fcode"]').dispatch('input');
  layer.close();
  await tick();
  assert.equal(S().st.f.fcode, '', 'dismissing discards draft');
  find(ctx.root, '.rq-more-btn').click();
  layer = c.layers.at(-1);
  layer.content.querySelector('input[data-k="fcode"]').value = 'usage_limit';
  layer.content.querySelector('input[data-k="fcode"]').dispatch('input');
  const apply = layer.opts.foot.find(b => b.classList && b.classList.contains('btn-primary'));
  apply.click();
  await tick();
  assert.equal(S().st.f.fcode, 'usage_limit');
  assert.equal(new URLSearchParams(c.nav.location.search).get('fcode'), 'usage_limit');
});

test('B7 requests: the next-step column is P2 (tablet), not P3', async () => {
  const {ctx} = await mountRequests({split: false, rows: [rec('0000000000000001', {next: ['refresh_quota'], problem: 'error', cause: 'quota',
    outcome: 'failed', status: 429})]});
  const th = find(ctx.root, 'th.c-next'), td = find(ctx.root, 'td.c-next');
  assert.ok(th && td, 'the column exists');
  for (const el of [th, td]) {
    assert.ok(el.classList.contains('p2'), el.tagName + ' is p2');
    assert.ok(!el.classList.contains('p3'));
  }
  assert.ok(find(td, 'button[data-next="refresh_quota"]'));
  // the table hides p3 below 1280 px and p2 below 1024 px (components.css); the container query keeps the column down to 700 px lists
  const css = read('ui/css/components.css'), rq = read('ui/css/requests.css');
  assert.match(css, /@media \(max-width: 1279px\) \{\s*\.table \.p3 \{\s*display: none;/);
  assert.match(css, /@media \(max-width: 1023px\) \{\s*\.table \.p2 \{\s*display: none;/);
  const q959 = /@container \(max-width: 959px\) \{([\s\S]*?)\n\}/.exec(rq)[1];
  assert.ok(!q959.includes('.c-next'), 'next is not dropped at 959 px');
  assert.match(/@container \(max-width: 699px\) \{([\s\S]*?)\n\}/.exec(rq)[1], /\.c-next/);
});

test('B7 requests: phone cards get one compact next-step action, only for steps that leave the row', async () => {
  const rows = [
    rec('0000000000000005', {next: ['refresh_quota', 'detail'], problem: 'error', cause: 'quota', outcome: 'failed', status: 429, account: 'a1'}),
    rec('0000000000000004', {next: ['attempts'], problem: 'error', cause: 'network', outcome: 'failed', status: 502}),
    rec('0000000000000003', {next: ['detail']}),
    rec('0000000000000002', {next: ['new_session'], problem: 'error', cause: 'x', outcome: 'failed'}),
    rec('0000000000000001', {next: []}),
    rec('0000000000000000', {next: ['egress'], outcome: 'prewarm'}),
  ];
  const {c, ctx, S} = await mountRequests({phone: true, rows});
  const cards = ctx.root.querySelectorAll('.rq-card');
  assert.equal(cards.length, 6);
  const act = card => card.querySelector('.rq-card-act button');
  assert.equal(act(cards[0]).dataset.next, 'refresh_quota');
  assert.equal(act(cards[1]).dataset.next, 'attempts');
  assert.equal(act(cards[2]), null, 'a plain detail step is the card itself');
  assert.equal(act(cards[3]), null, 'new_session is explained in the detail, not a button');
  assert.equal(act(cards[4]), null);
  assert.equal(act(cards[5]), null, 'prewarm rows carry no action');
  assert.equal(ctx.root.querySelectorAll('.rq-card-next').length, 2);
  assert.ok(act(cards[0]).classList.contains('rq-card-next') && act(cards[0]).classList.contains('btn'));
  // a tap runs the step without opening the detail
  act(cards[0]).click();
  assert.equal(c.visits.length, 1);
  assert.match(c.visits[0], /^\/ui\/accounts/);
  assert.equal(S().detail.record(), null, 'the card did not open');
  // the table (desktop) does not render the card action
  const d = await mountRequests({rows});
  assert.equal(d.ctx.root.querySelectorAll('.rq-card-next').length, 0);
  assert.ok(d.ctx.root.querySelectorAll('td.c-next button').length >= 2);
});

test('B7 requests: the phone action is a ≥ 44 × 44 px target made with a CSS class, never an inline style', () => {
  const css = read('ui/css/requests.css');
  const rule = /\.rq-card-next \{([^}]*)\}/.exec(css);
  assert.ok(rule, '.rq-card-next rule');
  assert.match(rule[1], /min-height:\s*44px/);
  assert.match(rule[1], /min-width:\s*44px/);
  const js = read('ui/js/views/requests.js');
  assert.ok(!/rq-card-next[^\n]*style/.test(js));
});

// ---------- B1: settings search on a narrow screen ----------
test('B1 settings: a narrow-screen search keeps the main column visible (is-home alone hides it)', async () => {
  const css = read('ui/css/settings.css');
  const narrow = css.slice(css.indexOf('.st-view.is-home:not(.is-q) .st-main'));
  assert.match(css, /\.st-view\.is-home:not\(\.is-q\) \.st-main \{\s*display: none;/);
  assert.ok(!/\.st-view\.is-home \.st-main \{/.test(css), 'no unconditional hide of the main column');
  assert.ok(narrow.length > 0);
  // the view state that selects those rules: home (no section) + a query = is-home and is-q together
  const phone = '(max-width: 767px), (pointer: coarse) and (max-height: 500px)';
  const c = started({url: '/ui/settings', media: {[phone]: true}, stub: ['overview', 'requests', 'accounts', 'system']});
  c.Shell.start();
  await tick();
  const S = c.Views.settings._state();
  assert.ok(S.view.classList.contains('is-home'), 'phones start at the section directory');
  assert.ok(!S.view.classList.contains('is-q'));
  S.search.value = 'port';
  S.search.dispatch('input');
  assert.ok(S.view.classList.contains('is-home') && S.view.classList.contains('is-q'), 'search state on the home screen');
  S.search.value = '';
  S.search.dispatch('input');
  assert.ok(!S.view.classList.contains('is-q'));
});

test('Users local search filters by label without touching summary, site share or deep links', async () => {
  const c = started({url: '/ui/keys', lang: 'en'});
  const ctx = viewCtx(c, 'keys');
  c.Views.keys.mount(ctx.root, ctx);
  await tick();
  for (const call of ctx.open('/admin/v1/config')) {
    call.ok({j: {version: 'v1', write_enabled: true, running: {api_keys: [
      {label: 'codex-mac', hint: '…1111', admin: true, quota_share_percent: null},
      {label: 'phone-work', hint: '…2222', admin: false, quota_share_percent: 50},
    ]}, values: null}, r: {headers: {get: () => '"v1"'}}});
  }
  for (const call of ctx.open('/admin/v1/accounts')) call.ok({j: {strategy: 'round_robin', accounts: []}, r: {}});
  for (const call of ctx.open('/usage/v1/quota')) call.ok({j: {accounts: []}, r: {}});
  for (const call of ctx.open('/usage/v1/summary')) {
    const blocked = call.url.searchParams.has('error');
    const groups = [{group: {key: 'phone-work'}, count: blocked ? 1 : 5}];
    if (!blocked) groups.push({group: {key: 'codex-mac'}, count: 15});
    call.ok({j: {summary: {total: {count: blocked ? 1 : 20}, groups}}, r: {}});
  }
  await tick(8);
  const input = find(ctx.root, 'input[data-search]');
  assert.ok(input, 'Users exposes a [data-search] input for "/"');
  const rows = () => ctx.root.querySelectorAll('.ky-list .ky-row');
  assert.equal(rows().length, 2);
  const before = ctx.calls.length;
  input.value = 'phw';
  input.dispatch('input');
  assert.deepEqual(rows().map(r => r.dataset.key), ['phone-work'], 'fuzzy matches label');
  assert.ok(find(rows()[0], '.ky-name mark'));
  assert.equal(find(rows()[0], '.ky-name').dataset.tip, '…2222');
  assert.equal(find(rows()[0], '.c-req span').dataset.tip, '25% of all');
  assert.equal(find(rows()[0], '.c-blk a').href, '/ui/requests?fkey=phone-work&fcode=key_account_cap&fprewarm=1');
  assert.equal(text(find(ctx.root, '.ky-sum-big')), '2');
  assert.equal(find(ctx.root, '.ky-sum-meta a').href, '/ui/requests?fcode=key_account_cap&fprewarm=1');
  assert.equal(path_(c), '/ui/keys');
  assert.equal(ctx.calls.length, before);
  assert.ok(!find(ctx.root, '.ky-find-count').classList.contains('hide'), 'shows match count');
  input.value = 'nope';
  input.dispatch('input');
  assert.equal(rows().length, 0);
  assert.ok(!find(ctx.root, '.ky-find-none').classList.contains('hide'));
  c.nav.history.replaceState(null, '', '/ui/keys#key=codex-mac');
  c.Views.keys.onRoute();
  const drawer = c.doc.getElementById('layers');
  assert.match(text(drawer), /codex-mac/);
  assert.ok(find(drawer, 'a[href="/ui/requests?fkey=codex-mac&fcode=key_account_cap&fprewarm=1"]'));
  input.dispatch('keydown', {key: 'Escape'});
  assert.equal(rows().length, 2, 'Esc clears filter');
});

// ---------- runner ----------
let running = null;
process.on('exit', code => {
  // a promise nobody settles ends the event loop quietly: that is a failure, not a pass
  if (running) {
    console.log('FAIL ' + running + '\n     the test never finished (a promise was left unanswered)');
    process.exitCode = 1;
  }
});
(async () => {
  let failed = 0;
  for (const t of tests) {
    running = t.name;
    try {
      await t.fn();
      console.log('ok   ' + t.name);
    } catch (e) {
      failed++;
      console.log('FAIL ' + t.name + '\n     ' + String(e && e.stack || e).split('\n').slice(0, 8).join('\n     '));
    }
  }
  running = null;
  console.log('\n' + (tests.length - failed) + '/' + tests.length + ' passed');
  process.exit(failed ? 1 : 0);
})();
