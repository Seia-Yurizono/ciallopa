// API Keys view regression checks (TC-23). Run from any directory: node scripts/keys-check.cjs
// Loads the real ui/js sources (ui.rs manifest order) into a Node vm on the shared DOM stubs and covers
// keys/model.js (share input, the per-account share rule for fresh / mid-cycle / 100% / unlimited /
// no-cycle accounts, merging usage and key_account_cap counts, the usage-log-off 404, current-key
// delete protection, the 412 conflict re-read, drill-down URLs), keys/text.js (zh / en parity), the
// view rendering on fixtures, and the Accounts drawer's read-only per-key split. TC-FIX-11: exact
// whole-percent budgets, weighted-round-robin weight <= 0 exclusion, quota_full (5h window) blocking
// capped keys, and blocked counts that include WS prewarm key_account_cap rejections.
const assert = require('node:assert/strict');
const {manifest, read, vm} = require('./lib/page.cjs');
const {makeDom, storage, makeNav, MutationObserverStub} = require('./lib/dom.cjs');

const tests = [];
const test = (name, fn) => tests.push({name, fn});
const tick = async n => {
  for (let i = 0; i < (n || 6); i++) await new Promise(r => setImmediate(r));
};

function sandbox(o) {
  o = o || {};
  const document = makeDom({visible: true});
  const nav = makeNav('http://local' + (o.url || '/ui/keys'));
  const env = {document, localStorage: storage(), sessionStorage: storage(), navigator: {language: 'zh-CN', clipboard: {writeText: async () => {}}},
    Intl, CSS: {escape: s => String(s)}, innerWidth: 1440, innerHeight: 900, scrollY: 0, location: nav.location, history: nav.history,
    addEventListener: nav.addEventListener, removeEventListener: nav.removeEventListener,
    matchMedia: () => ({matches: false, addEventListener() {}, removeEventListener() {}}),
    getComputedStyle: () => ({overflowY: 'visible', position: 'static'}), getSelection: () => ({toString: () => ''}),
    MutationObserver: MutationObserverStub, setInterval: () => 0, clearInterval() {}, scrollBy() {}, scrollTo() {},
    requestAnimationFrame: f => f(), fetch: async () => { throw new Error('no fetch in keys checks'); }};
  const list = manifest().js.filter(f => !f.endsWith('/main.js'));
  const c = vm.createContext(Object.assign({console, URLSearchParams, URL, AbortController, setTimeout, clearTimeout, Promise}, env));
  const names = ['Views', 'Core', 'I18n', 'Api', 'UI', 'Charts', 'Shell', 'KeysModel', 'KeysText', 'AccDetail'];
  vm.runInContext(list.map(read).join('\n') + '\n;' + names.map(n => `globalThis.${n} = ${n};`).join(''), c, {filename: 'ui-bundle.js'});
  c.window = c;
  c.doc = document;
  for (const id of ['view', 'layers', 'toasts', 'progress']) {
    const el = document.createElement('div');
    el.setAttribute('id', id);
    document.body.appendChild(el);
  }
  c.I18n.setLang(o.lang || 'zh', {persist: false});
  c.toasts = [];
  c.UI.toast = (text, opts) => c.toasts.push({text, opts});
  return c;
}

const plain = x => JSON.parse(JSON.stringify(x));
const NOW = Date.now();
// Fixture: rin 50% (fresh cycle on a1, mid-cycle on a2), illya unlimited, ops 100%; a3 has no long cycle.
const CFG = {version: 'v1', write_enabled: true, running: {api_keys: [
  {label: 'rin', hint: 'sk-…rinn', admin: false, quota_share_percent: 50},
  {label: 'illya', hint: 'sk-…self', admin: true, quota_share_percent: null},
  {label: 'ops', hint: 'sk-…opsx', admin: false, quota_share_percent: 100}]}};
const ACCOUNTS = {usage_enabled: true, write_enabled: true, accounts: [
  {id: 'a1', email: 'a1@x', status: 'normal', cycle_share: {window_minutes: 10080, resets_at_ms: NOW + 864e5, baseline_started_ms: 1,
    baseline_used_pct: 0, current_used_pct: 60, distributable_pct: 100,
    keys: [{label: 'rin', weight_share: 0.75, used_pct: 45}, {label: 'illya', weight_share: 0.25, used_pct: 15}]}},
  {id: 'a2', email: 'a2@x', status: 'normal', cycle_share: {window_minutes: 10080, resets_at_ms: NOW + 864e5, baseline_started_ms: 1,
    baseline_used_pct: 20, current_used_pct: 70, distributable_pct: 80,
    keys: [{label: 'rin', weight_share: 0.8, used_pct: 40}, {label: 'illya', weight_share: 0.2, used_pct: 10}]}},
  {id: 'a3', email: 'a3@x', status: 'normal', cycle_share: null},
  {id: 'off', email: 'off@x', status: 'disabled', cycle_share: null}]};
const group = (key, count, extra) => Object.assign({group: {key}, count, input_tokens: count * 100, output_tokens: count * 10,
  cached_tokens: 0, cost_usd: count / 100, failure_rate: 0.1, failures: count / 10}, extra || {});
const USAGE = {summary: {from_ms: 1, to_ms: 2, group_by: ['key'], total: {count: 200}, groups: [group('rin', 150), group('illya', 50)]}};
const BLOCKED = {summary: {from_ms: 1, to_ms: 2, group_by: ['key'], total: {count: 7}, groups: [group('rin', 7)]}};
const httpErr = (status, body) => Object.assign(new Error('HTTP ' + status), {status, body: body || {}});
const hdrs = etag => ({headers: {get: k => (k.toLowerCase() === 'etag' ? etag : null)}});

// A scripted req(method, path, body, headers): routes → reply fn; records every call.
function fakeReq(routes) {
  const calls = [];
  const req = async (method, path, body, headers) => {
    calls.push({method, path, body, headers});
    for (const [m, re, fn] of routes) if (m === method && re.test(path)) return fn(path, body, headers);
    throw new Error('unexpected ' + method + ' ' + path);
  };
  return {req, calls};
}
const okRoutes = extra => (extra || []).concat([
  ['GET', /^\/admin\/v1\/config$/, () => ({j: plain(CFG), r: hdrs('"v1"')})],
  ['GET', /^\/admin\/v1\/accounts$/, () => ({j: plain(ACCOUNTS), r: hdrs(null)})],
  ['GET', /error=key_account_cap/, () => ({j: plain(BLOCKED), r: hdrs(null)})],
  ['GET', /^\/usage\/v1\/summary\?/, () => ({j: plain(USAGE), r: hdrs(null)})],
]);

// ---------- pure model ----------
test('parseShare: empty = unlimited, integers 1..100 only', () => {
  const {KeysModel: M} = sandbox();
  const p = x => plain(M.parseShare(x));
  assert.deepEqual(p(''), {ok: true, value: null});
  assert.deepEqual(p('   '), {ok: true, value: null});
  assert.deepEqual(p(null), {ok: true, value: null});
  assert.deepEqual(p('1'), {ok: true, value: 1});
  assert.deepEqual(p(' 50 '), {ok: true, value: 50});
  assert.deepEqual(p('100'), {ok: true, value: 100});
  assert.deepEqual(p('0'), {ok: false, error: 'range'});
  assert.deepEqual(p('101'), {ok: false, error: 'range'});
  assert.deepEqual(p('50.5'), {ok: false, error: 'int'});
  assert.deepEqual(p('abc'), {ok: false, error: 'int'});
  assert.deepEqual(p('-5'), {ok: false, error: 'int'});
  assert.deepEqual(p('1e2'), {ok: false, error: 'int'});
});

test('share rule: fresh cycle, mid-cycle baseline, 100% boundary, unlimited, no long cycle (fail-open)', () => {
  const {KeysModel: M} = sandbox();
  const cs = (baseline, current, used, extra) => Object.assign({baseline_used_pct: baseline, current_used_pct: current,
    distributable_pct: Math.max(0, 100 - baseline), resets_at_ms: NOW + 1000, keys: [{label: 'rin', weight_share: 1, used_pct: used}]},
  extra || {});
  // fresh cycle: 50% of 100 = 50
  let s = M.accountShare(cs(0, 30, 30), 'rin', 50);
  assert.equal(s.state, 'ok');
  assert.equal(s.budget, 50);
  assert.equal(s.used, 30);
  assert.equal(M.accountShare(cs(0, 50, 50), 'rin', 50).state, 'out', 'used reaches the budget');
  assert.equal(M.accountShare(cs(0, 7, 7), 'rin', 7).budget, 7, '(100 × 7) / 100, the router order, is exactly 7');
  assert.equal(M.accountShare(cs(0, 7, 7), 'rin', 7).state, 'out', 'used 7 reaches the exact 7 budget');
  assert.equal(M.accountShare(cs(0, 6.99, 6.99), 'rin', 7).state, 'ok');
  for (let share = 1; share <= 100; share++) {
    assert.equal(M.accountShare(cs(0, share, share), 'rin', share).state, 'out', share + '% budget is exact');
  }
  // mid-cycle: enabled at 20% used → 80 distributable, 50% share = 40 this cycle
  s = M.accountShare(cs(20, 48, 28), 'rin', 50);
  assert.equal(s.state, 'ok');
  assert.equal(s.dist, 80);
  assert.equal(s.budget, 40);
  assert.equal(s.baseline, 20);
  assert.equal(M.accountShare(cs(20, 60, 40), 'rin', 50).state, 'out');
  // distributable falls back to 100 - baseline when the server leaves it out
  assert.equal(M.accountShare(cs(20, 48, 28, {distributable_pct: undefined}), 'rin', 50).budget, 40);
  // 100%: up to the whole included quota, never beyond (the account itself is used up at 100)
  assert.equal(M.accountShare(cs(0, 99, 99), 'rin', 100).state, 'ok');
  assert.equal(M.accountShare(cs(0, 100, 60), 'rin', 100).state, 'out');
  assert.equal(M.accountShare(cs(100, 100, 0), 'rin', 100).state, 'out', 'nothing left to share');
  // a full long window is not the key's share used up: 0% used of a 50% budget (P2 #2)
  for (const qf of [true, undefined]) {
    s = M.accountShare(cs(0, 100, 0), 'rin', 50, qf);
    assert.deepEqual([s.state, s.full, s.used, s.budget], ['out', true, 0, 50], 'quota_full ' + qf + ': window full, share left');
  }
  assert.deepEqual(['state', 'full'].map(k => M.accountShare(cs(0, 100, 50), 'rin', 50, true)[k]), ['out', false],
    'used reaches the budget: share used up, even with the window full');
  assert.equal(M.accountShare(cs(100, 100, 0), 'rin', 50, true).full, true, 'no share to give because the window is full');
  // unlimited never blocks, whatever the account's use
  s = M.accountShare(cs(0, 100, 100), 'rin', null);
  assert.equal(s.state, 'unlimited');
  assert.equal(s.budget, null);
  // a key with no use yet this cycle
  assert.equal(M.accountShare(cs(0, 30, 30), 'other', 10).used, 0);
  assert.equal(M.accountShare(cs(0, 30, 30), 'other', 10).state, 'ok');
  // no live long cycle: never limited
  assert.equal(M.accountShare(null, 'rin', 1).state, 'open');
  // the pool: disabled / token_invalid accounts are not counted
  const p = M.pool(ACCOUNTS.accounts, 'rin', 50);
  assert.equal(p.n, 3);
  assert.equal(p.ok, 2, 'a1 (45 < 50) and a3 (no cycle) still allow rin; a2 (40 ≥ 40) does not');
  assert.equal(p.out, 1);
  assert.deepEqual(p.rows.map(r => r.s.state), ['ok', 'out', 'open']);
  assert.equal(M.pool(ACCOUNTS.accounts, 'rin', null).out, 0);
  assert.equal(M.pool(null, 'rin', 50).n, 0);
});

test('rows: config order, usage and key_account_cap counts merged, site share', () => {
  const {KeysModel: M} = sandbox();
  const st = {cfg: CFG, accounts: ACCOUNTS.accounts, usage: USAGE.summary, blocked: BLOCKED.summary};
  const rows = M.rows(st, '');
  assert.deepEqual(rows.map(r => r.label), ['rin', 'illya', 'ops']);
  assert.deepEqual(rows.map(r => r.share), [50, null, 100]);
  assert.equal(rows[0].usage.count, 150);
  assert.equal(rows[0].usage.siteShare, 0.75);
  assert.equal(rows[0].usage.input, 15000);
  assert.equal(rows[0].usage.cost, 1.5);
  assert.equal(rows[0].usage.failRate, 0.1);
  assert.equal(rows[0].blocked, 7);
  assert.equal(rows[1].blocked, 0, 'no blocked rows = 0, not unknown');
  assert.deepEqual(plain(rows[2].usage), {count: 0, siteShare: 0, input: 0, output: 0, cached: 0, cost: 0, failRate: null, failures: 0});
  assert.equal(rows[0].pool.ok, 2);
  assert.equal(rows[2].pool.ok, 3, 'ops at 100% fits on every account');
});

test('usage log off (summary 404): usage and blocked hide, cycle shares keep working', async () => {
  const {KeysModel: M} = sandbox();
  const f = fakeReq([['GET', /^\/usage\/v1\/summary/, () => {
    throw httpErr(404, {error: {message: 'usage log disabled'}});
  }]].concat(okRoutes()));
  let changes = 0;
  const store = M.createStore({req: f.req, onChange: () => changes++});
  assert.equal(await store.load({from: 1, to: 2, exclude_prewarm: 1}), true);
  assert.equal(store.state.usageOff, true);
  assert.equal(store.state.error, null, 'a 404 is a state, not an error');
  assert.equal(changes, 1);
  const rows = M.rows(store.state, '');
  assert.equal(rows[0].usage, null);
  assert.equal(rows[0].blocked, null);
  assert.equal(rows[0].pool.ok, 2, 'live cycle_share still drives the pool');
  const sums = f.calls.filter(c => c.path.startsWith('/usage/v1/summary')).map(c => c.path);
  assert.deepEqual(sums, ['/usage/v1/summary?from=1&to=2&exclude_prewarm=1&group=key',
    '/usage/v1/summary?from=1&to=2&exclude_prewarm=false&group=key&error=key_account_cap']);
});

test('TC-FIX-11 weighted-round-robin: weight <= 0 accounts leave the pool; other strategies keep them', async () => {
  const {KeysModel: M} = sandbox();
  const accs = plain(ACCOUNTS.accounts);
  accs[0].weight = 0; // a1: rin still has room there, but WRR never routes to it
  accs[1].weight = 1;
  accs[2].weight = -3;
  assert.equal(M.WRR, 'weighted-round-robin', 'routing.strategy as accounts_api serializes it (kebab-case)');
  let p = M.pool(accs, 'rin', 50, 'weighted-round-robin');
  assert.deepEqual(p.rows.map(r => r.a.id), ['a2']);
  assert.deepEqual([p.n, p.ok, p.out], [1, 0, 1]);
  assert.equal(M.pool(accs, 'illya', null, 'weighted-round-robin').n, 1, 'unlimited keys cannot use them either');
  for (const strategy of ['round-robin', 'fill-first', null, undefined]) {
    p = M.pool(accs, 'rin', 50, strategy);
    assert.deepEqual(p.rows.map(r => r.a.id), ['a1', 'a2', 'a3'], String(strategy));
    assert.equal(p.ok, 2);
  }
  // no weight in the answer = the default weight 1
  assert.equal(M.pool(ACCOUNTS.accounts, 'rin', 50, 'weighted-round-robin').n, 3);
  // wiring: the store keeps the accounts response strategy, rows use it
  const answer = Object.assign(plain(ACCOUNTS), {strategy: 'weighted-round-robin', accounts: accs});
  const f = fakeReq(okRoutes([['GET', /^\/admin\/v1\/accounts$/, () => ({j: plain(answer), r: hdrs(null)})]]));
  const store = M.createStore({req: f.req, onChange() {}});
  await store.load({});
  assert.equal(store.state.strategy, 'weighted-round-robin');
  assert.deepEqual(M.rows(store.state, '').map(r => r.pool.n), [1, 1, 1]);
});

test('TC-FIX-11 quota_full (e.g. 5h window full) marks capped keys out, never unlimited keys', () => {
  const {KeysModel: M} = sandbox();
  // long 7d cycle only 30% used: the share alone would allow both capped keys
  const cs = {baseline_used_pct: 0, current_used_pct: 30, distributable_pct: 100, resets_at_ms: NOW + 1000,
    keys: [{label: 'rin', weight_share: 1, used_pct: 10}]};
  for (const share of [50, 100]) {
    const s = M.accountShare(cs, 'rin', share, true);
    assert.equal(s.state, 'out', share + '%: purchased credits are never spent');
    assert.equal(s.full, true);
    assert.equal(s.budget, share);
    assert.equal(M.accountShare(cs, 'rin', share, false).state, 'ok');
    assert.equal(M.accountShare(cs, 'rin', share).state, 'ok', 'missing quota_full = not full');
  }
  assert.equal(M.accountShare(cs, 'rin', null, true).state, 'unlimited', 'unlimited keys still route there');
  // share used up and full: reported as the share
  const spent = Object.assign({}, cs, {keys: [{label: 'rin', weight_share: 1, used_pct: 60}]});
  assert.deepEqual([M.accountShare(spent, 'rin', 50, true).state, M.accountShare(spent, 'rin', 50, true).full], ['out', false]);
  // no long cycle on the account: open for the share, still out while a window is full
  assert.deepEqual(plain(M.accountShare(null, 'rin', 50, true)), {state: 'out', full: true, used: null, budget: null});
  assert.equal(M.accountShare(null, 'rin', null, true).state, 'open');
  assert.equal(M.accountShare(null, 'rin', 50, false).state, 'open');
  // the pool reads accounts[].quota_full
  const accs = plain(ACCOUNTS.accounts);
  accs[0].quota_full = true;
  accs[2].quota_full = true;
  for (const share of [50, 100]) {
    const p = M.pool(accs, 'rin', share);
    assert.deepEqual(p.rows.map(r => r.s.state).filter((x, i) => i !== 1), ['out', 'out'], share + '%');
  }
  assert.deepEqual(M.pool(accs, 'rin', 50).ok, 0);
  const u = M.pool(accs, 'illya', null);
  assert.deepEqual([u.ok, u.out], [3, 0]);
});

test('TC-FIX-11 blocked counts include WS prewarm key_account_cap rejections, usage stays business-only', async () => {
  const {KeysModel: M} = sandbox();
  // server: prewarm rows are dropped only when exclude_prewarm is truthy (usage_api summary)
  const prewarmOn = path => !/[?&]exclude_prewarm=(1|true)(&|$)/.test(path);
  const blocked = path => {
    const b = plain(BLOCKED);
    if (prewarmOn(path)) {
      b.summary.total.count = 10;
      b.summary.groups = [group('rin', 9), group('ops', 1)];
    }
    return {j: b, r: hdrs(null)};
  };
  const usage = path => {
    const u = plain(USAGE);
    // server (usage summary.rs): ordinary counts never include prewarm; only prewarm_count and tokens change
    if (prewarmOn(path)) Object.assign(u.summary.total, {prewarm_count: 40, input_tokens: 99999});
    return {j: u, r: hdrs(null)};
  };
  const routes = () => okRoutes([['GET', /error=key_account_cap/, blocked], ['GET', /^\/usage\/v1\/summary\?/, usage]]);
  for (const params of [{from: 1, to: 2, exclude_prewarm: 1}, {from: 1, to: 2}]) {
    const f = fakeReq(routes());
    const store = M.createStore({req: f.req, onChange() {}});
    await store.load(params);
    const sums = f.calls.filter(c => c.path.startsWith('/usage/v1/summary')).map(c => new URLSearchParams(c.path.split('?')[1]));
    assert.equal(sums[0].get('exclude_prewarm'), params.exclude_prewarm ? '1' : null, 'business usage follows the scope');
    assert.equal(sums[1].get('exclude_prewarm'), 'false', 'blocked counts always include prewarm');
    assert.equal(sums[1].get('error'), 'key_account_cap');
    assert.equal(sums[1].get('group'), 'key');
    const rows = M.rows(store.state, '');
    assert.deepEqual(rows.map(r => r.blocked), [9, 0, 1]);
    assert.equal(store.state.blocked.total.count, 10);
    assert.equal(rows[0].usage.count, 150, 'business count is the same in both modes');
    assert.equal(rows[0].usage.siteShare, 0.75, 'business share is the same in both modes');
  }
  // the view: header and row show the prewarm-inclusive figures
  const c = sandbox({lang: 'en'});
  const {root} = mountKeys(c, routes());
  await tick();
  assert.match(texts(root.querySelector('.ky-summary')), /10 blocked by shares in this window \(prewarm included\)/);
  assert.equal(root.querySelector('.ky-summary a').getAttribute('href'), '/ui/requests?fcode=key_account_cap&fprewarm=1');
  assert.equal(texts(root.querySelector('.c-blk a')), '9');
});

test('reads: admin_required ends in needAdmin; a failed refresh keeps the last snapshot', async () => {
  const {KeysModel: M} = sandbox();
  let fail = null;
  const f = fakeReq([['GET', /^\/admin\/v1\/config$/, () => {
    if (fail) throw fail;
    return {j: plain(CFG), r: hdrs('"v1"')};
  }]].concat(okRoutes()));
  const store = M.createStore({req: f.req, onChange() {}});
  await store.load({});
  assert.equal(store.state.etag, '"v1"');
  fail = httpErr(500);
  await store.load({});
  assert.equal(store.state.cfg.version, 'v1', 'snapshot kept');
  assert.equal(store.state.error.status, 500);
  fail = httpErr(403, {error: {type: 'admin_required'}});
  await store.load({});
  assert.equal(store.state.needAdmin, true);
});

test('current key: masked hint match, cannot be deleted; read-only config blocks every delete', () => {
  const {KeysModel: M} = sandbox();
  assert.equal(M.hintOf('sk-cpa-0123456789self'), 'sk-…self');
  assert.equal(M.hintOf(''), '');
  const me = 'sk-cpa-0123456789self';
  const [rin, illya] = CFG.running.api_keys;
  assert.equal(M.isCurrent(illya, me), true);
  assert.equal(M.isCurrent(illya, me, null), true);
  assert.equal(M.isCurrent(rin, me), false);
  assert.equal(M.isCurrent(illya, ''), false);
  assert.equal(M.deleteBlock(M.isCurrent(illya, me), true), 'current');
  assert.equal(M.deleteBlock(M.isCurrent(rin, me), true), null);
  assert.equal(M.deleteBlock(M.isCurrent(rin, me), false), 'ro');
  assert.deepEqual(M.rows({cfg: CFG}, me).map(r => r.current), [false, true, false]);
});

test('share save: If-Match of the read version; 412 re-reads the config and reports a conflict', async () => {
  const {KeysModel: M} = sandbox();
  let version = 'v1', conflict = false;
  const f = fakeReq([
    ['PUT', /^\/admin\/v1\/config\/keys\/rin$/, (p, body, headers) => {
      if (conflict) throw httpErr(412, {error: {message: 'config file changed'}});
      assert.equal(headers['If-Match'], '"' + version + '"');
      version = 'v2';
      return {j: {ok: true, version}, r: hdrs('"v2"')};
    }],
    ['GET', /^\/admin\/v1\/config$/, () => ({j: Object.assign(plain(CFG), {version}), r: hdrs('"' + version + '"')})],
  ].concat(okRoutes()));
  const store = M.createStore({req: f.req, onChange() {}});
  await store.load({});
  let r = await store.setShare('rin', 30);
  assert.deepEqual(plain(r), {ok: true, j: {ok: true, version: 'v2'}, etag: '"v2"'});
  assert.deepEqual(plain(f.calls.find(c => c.method === 'PUT').body), {quota_share_percent: 30});
  assert.equal(store.state.etag, '"v2"', 'the next write (undo) uses the new version');
  assert.equal(M.rows(store.state, '')[0].share, 30, 'shown at once');
  // undo to unlimited sends an explicit null
  r = await store.setShare('rin', null);
  assert.equal(r.ok, true);
  assert.equal(f.calls.filter(c => c.method === 'PUT')[1].body.quota_share_percent, null);
  // someone else changed the file
  conflict = true;
  version = 'v9';
  const gets = f.calls.filter(c => c.path === '/admin/v1/config').length;
  r = await store.setShare('rin', 20);
  assert.deepEqual(plain(r), {conflict: true});
  assert.equal(f.calls.filter(c => c.path === '/admin/v1/config').length, gets + 1, 'config read again');
  assert.equal(store.state.etag, '"v9"');
  assert.equal(store.state.cfg.version, 'v9');
  assert.equal(M.rows(store.state, '')[0].share, 50, 'the re-read value shows, not the rejected one');
  // other failures throw and put the old value back
  conflict = false;
  const bad = fakeReq([['PUT', /keys/, () => {
    throw httpErr(400);
  }]].concat(okRoutes()));
  const s2 = M.createStore({req: bad.req, onChange() {}});
  await s2.load({});
  await assert.rejects(s2.setShare('rin', 20), e => e.status === 400);
  assert.equal(M.rows(s2.state, '')[0].share, 50);
});

test('create and delete are config writes with If-Match; create omits the share when unlimited', async () => {
  const {KeysModel: M} = sandbox();
  const f = fakeReq([
    ['POST', /^\/admin\/v1\/config\/keys$/, (p, body) => ({j: {ok: true, label: body.label, key: 'sk-cpa-new'}, r: hdrs('"v2"')})],
    ['DELETE', /^\/admin\/v1\/config\/keys\/a%2Fb$/, () => ({j: {ok: true}, r: hdrs('"v3"')})],
  ].concat(okRoutes()));
  const store = M.createStore({req: f.req, onChange() {}});
  await store.load({});
  assert.equal((await store.create('x', null)).j.key, 'sk-cpa-new');
  await store.create('y', 25);
  const posts = f.calls.filter(c => c.method === 'POST');
  assert.deepEqual(plain(posts.map(c => c.body)), [{label: 'x'}, {label: 'y', quota_share_percent: 25}]);
  assert.equal(posts[0].headers['If-Match'], '"v1"');
  await store.remove('a/b');
  assert.equal(f.calls.find(c => c.method === 'DELETE').headers['If-Match'], '"v2"');
  assert.equal(store.state.etag, '"v3"');
});

test('drill-downs: the request list filtered by key, and by key + key_account_cap', () => {
  const c = sandbox();
  const {KeysModel: M, Shell} = c;
  assert.equal(Shell.href('requests', M.drill('rin')), '/ui/requests?fkey=rin');
  // blocked counts include WS prewarm, so their links ask the list for prewarm too (request-local fprewarm)
  assert.equal(Shell.href('requests', M.drill('rin', M.CAP)), '/ui/requests?fkey=rin&fcode=key_account_cap&fprewarm=1');
  assert.equal(Shell.href('requests', M.drill('a b&c', M.CAP)), '/ui/requests?fkey=a+b%26c&fcode=key_account_cap&fprewarm=1');
  assert.equal(Shell.href('requests', M.drill('', M.CAP)), '/ui/requests?fcode=key_account_cap&fprewarm=1');
  // the request list reads exactly these parameters
  assert.equal(Shell.scopeFromQuery(new URLSearchParams('fkey=rin'), null).key, 'rin');
  assert.match(read('ui/js/views/requests/model.js'), /error: f\.fcode/);
  // …and with the 含预热 switch off, the list still includes the prewarm rows the count included
  const R = vm.runInContext('RequestsModel', c);
  const st = R.parse(new URLSearchParams('fkey=rin&fcode=key_account_cap&fprewarm=1'), null);
  const q = R.recordQuery(st, {from: 1, to: 2, key: 'rin', exclude_prewarm: 1}, false);
  assert.deepEqual([q.error, q.exclude_prewarm], ['key_account_cap', '']);
  assert.equal(R.countQuery(st, {from: 1, to: 2}, false).exclude_prewarm, '');
});

test('keys text: zh / en parity, every literal key exists, English figures read well', () => {
  const c = sandbox({lang: 'en'});
  const d = c.I18n.dicts();
  const zk = Object.keys(d.zh).filter(k => k.startsWith('apikeys.')).sort();
  const ek = Object.keys(d.en).filter(k => k.startsWith('apikeys.')).sort();
  assert.deepEqual(zk, ek);
  assert.ok(zk.length > 60);
  for (const f of ['ui/js/views/keys.js', 'ui/js/views/keys/model.js', 'ui/js/views/accounts/detail.js']) {
    for (const m of read(f).matchAll(/\bt\("((?:apikeys|accounts\.ks)\.[\w.]+)"/g)) {
      assert.ok(d.zh[m[1]] !== undefined && d.en[m[1]] !== undefined, f + ': ' + m[1]);
    }
  }
  const t = c.I18n.t;
  assert.equal(t('apikeys.acc.usedBase', {u: '28%', b: '40%', d: '80%'}), 'Used 28% / 40% · 80% left at baseline');
  assert.equal(t('apikeys.sum.keys', {n: 1}), 'API Key');
  assert.equal(t('apikeys.sum.keys', {n: 3}), 'API Keys');
  c.I18n.setLang('zh', {persist: false});
  assert.equal(t('apikeys.acc.usedBase', {u: '28%', b: '40%', d: '80%'}), '已用 28% / 40% · 起点剩 80%');
  assert.equal(t('apikeys.pool.of', {x: 2, y: 3}), '2 / 3 可用');
});

test('view sources: in the manifest, no style attributes or HTML strings', () => {
  const rs = read('ui.rs');
  for (const f of ['ui/js/views/keys.js', 'ui/js/views/keys/model.js', 'ui/js/views/keys/text.js', 'ui/css/keys.css']) {
    assert.ok(rs.includes('include_str!("' + f + '")'), f + ' missing from ui.rs');
    if (f.endsWith('.js')) assert.doesNotMatch(read(f), /innerHTML|outerHTML|insertAdjacentHTML|\bstyle\s*=|setAttribute\("style"/, f);
  }
  const m = manifest().js;
  assert.ok(m.indexOf('ui/js/views/keys/text.js') < m.indexOf('ui/js/views/keys/model.js'));
  assert.ok(m.indexOf('ui/js/views/keys/model.js') < m.indexOf('ui/js/views/keys.js'));
  assert.match(read('ui/css/components.css'), /\.meter-cap \{/);
});

// ---------- the view on fixtures ----------
function mountKeys(c, routes, myKey) {
  c.Api.setKey(myKey || 'sk-cpa-0123456789self');
  const f = fakeReq(routes || okRoutes());
  const root = c.doc.getElementById('view');
  const cleanups = [];
  const ctx = {req: f.req, busy: p => p, onCleanup: fn => cleanups.push(fn), onRefresh() {}, onScope() {}, onLang() {},
    fail: e => c.toasts.push({text: String(e), opts: {kind: 'err'}}), alive: () => true, setHash() {}};
  c.Views.keys.mount(root, ctx);
  return {root, f, cleanups};
}
const texts = el => el.textContent.replace(/\s+/g, ' ');

test('matching masked hints: only the authenticated label is current and delete-locked', async () => {
  const c = sandbox({lang: 'en'});
  const cfg = Object.assign(plain(CFG), {current_key_label: 'illya'});
  cfg.running.api_keys[0].hint = cfg.running.api_keys[1].hint;
  const {root} = mountKeys(c, okRoutes([['GET', /config$/, () => ({j: cfg, r: hdrs('"v1"')})]]));
  await tick();
  const [other, mine] = root.querySelectorAll('.ky-list .ky-row');
  assert.doesNotMatch(texts(other), /This session/);
  assert.match(texts(mine), /This session/);
  other.querySelector('.ky-name').click();
  assert.equal(c.doc.getElementById('layers').querySelector('[data-fk="rin|del"]').disabled, false);
  mine.querySelector('.ky-name').click();
  assert.equal(c.doc.getElementById('layers').querySelector('[data-fk="illya|del"]').disabled, true);
});

test('header includes historical share blocks from a deleted key', async () => {
  const c = sandbox({lang: 'en'});
  const blocked = plain(BLOCKED);
  blocked.summary.total.count = 12;
  blocked.summary.groups.push(group('deleted', 5));
  const {root} = mountKeys(c, okRoutes([['GET', /error=key_account_cap/, () => ({j: blocked})]]));
  await tick();
  assert.match(texts(root.querySelector('.ky-summary')), /12 blocked by shares/);
  assert.equal(texts(root.querySelector('.c-blk a')), '7');
});

test('account cooldowns reduce availability in the row, drawer and preview, model cooldowns do not', async () => {
  const c = sandbox({lang: 'en'});
  const accounts = plain(ACCOUNTS);
  accounts.accounts[0].status = 'cooling';
  accounts.accounts[2].cooling_until_ms = NOW + 60000;
  accounts.accounts.push({id: 'model', status: 'normal', model_cooldowns: [{model: 'm', until_ms: NOW + 60000}]});
  const {root} = mountKeys(c, okRoutes([['GET', /accounts$/, () => ({j: accounts})]]));
  await tick();
  const row = root.querySelector('.ky-list .ky-row');
  assert.match(texts(row), /1 \/ 4 available/);
  row.querySelector('.ky-name').click();
  const layers = c.doc.getElementById('layers');
  const lines = layers.querySelectorAll('.ky-acc');
  assert.match(texts(lines[0]), /Cooling/);
  assert.match(texts(lines[1]), /Share used up/);
  assert.match(texts(lines[2]), /Cooling/);
  const btn = layers.querySelector('.ky-share');
  Object.getPrototypeOf(btn).select = function () {};
  btn.click();
  const input = layers.querySelector('.ky-share-in');
  input.value = '60';
  input.dispatch('input');
  assert.match(texts(layers.querySelector('.ky-prev')), /2 \/ 4 available.*2 cooling down/);
  assert.doesNotMatch(texts(layers.querySelector('.ky-prev')), /used up:/);
});

test('an older Undo cannot overwrite a later share edit', async () => {
  const c = sandbox({lang: 'en'});
  const cfg = plain(CFG);
  let version = 1;
  const tag = () => '"v' + version + '"';
  const {root, f} = mountKeys(c, okRoutes([
    ['GET', /config$/, () => ({j: plain(cfg), r: hdrs(tag())})],
    ['PUT', /keys\/rin$/, (p, body, headers) => {
      if (headers['If-Match'] !== tag()) throw httpErr(412);
      cfg.running.api_keys[0].quota_share_percent = body.quota_share_percent;
      cfg.version = 'v' + ++version;
      return {j: {ok: true, version: cfg.version}, r: hdrs(tag())};
    }],
  ]));
  await tick();
  for (const value of ['30', '40']) {
    const btn = root.querySelector('[data-fk="rin|share"]');
    Object.getPrototypeOf(btn).select = function () {};
    btn.click();
    const layers = c.doc.getElementById('layers');
    const input = layers.querySelector('.ky-share-in');
    input.value = value;
    input.dispatch('input');
    layers.querySelector('.ky-edit-foot .btn-primary').click();
    await tick();
  }
  assert.equal(cfg.running.api_keys[0].quota_share_percent, 40);
  await assert.rejects(c.toasts[0].opts.undo(), /config file changed/);
  assert.equal(f.calls.filter(x => x.method === 'PUT').at(-1).headers['If-Match'], '"v2"');
  assert.equal(cfg.running.api_keys[0].quota_share_percent, 40);
  await c.toasts[1].opts.undo();
  assert.equal(cfg.running.api_keys[0].quota_share_percent, 30, 'the latest Undo still works');
});

test('412 followed by a failed reload reports failure and restores the displayed share', async () => {
  const c = sandbox({lang: 'en'});
  let reads = 0;
  const f = fakeReq(okRoutes([
    ['GET', /config$/, () => {
      if (reads++) throw httpErr(503);
      return {j: plain(CFG), r: hdrs('"v1"')};
    }],
    ['PUT', /keys/, () => { throw httpErr(412); }],
  ]));
  const store = c.KeysModel.createStore({req: f.req, onChange() {}});
  await store.load({});
  await assert.rejects(store.setShare('rin', 30), /reload failed/i);
  assert.equal(store.state.cfg.running.api_keys[0].quota_share_percent, 50);
});

test('view renders rows, pool status, blocked links and the drawer with share caps', async () => {
  const c = sandbox({lang: 'en'});
  const {root} = mountKeys(c);
  await tick();
  const rows = root.querySelectorAll('.ky-list .ky-row');
  assert.deepEqual(rows.map(r => r.dataset.key), ['rin', 'illya', 'ops']);
  assert.match(texts(rows[0]), /50%.*2 \/ 3 available.*150/);
  assert.match(texts(rows[1]), /Unlimited.*This session|This session.*Unlimited/);
  const blocked = rows[0].querySelector('.c-blk a');
  assert.equal(blocked.getAttribute('href'), '/ui/requests?fkey=rin&fcode=key_account_cap&fprewarm=1');
  assert.equal(rows[0].querySelectorAll('.ky-share').length, 1, 'share is editable when the config is writable');
  // drawer: per-account meters with the cap marker, mid-cycle note, account deep link, drill links
  rows[0].querySelector('.ky-name').click();
  const layer = c.doc.getElementById('layers');
  const accs = layer.querySelectorAll('.ky-acc');
  assert.equal(accs.length, 3);
  assert.equal(accs[0].querySelector('.meter-cap').style.left, '50%');
  assert.equal(accs[1].querySelector('.meter-cap').style.left, '40%');
  assert.match(texts(accs[1]), /Used 40% \/ 40% · 80% left at baseline/);
  assert.match(texts(accs[1]), /Share used up/);
  assert.match(texts(accs[2]), /No live long-cycle data/);
  assert.equal(accs[0].querySelector('a.ky-acc-name').getAttribute('href'), '/ui/accounts#acc=a1');
  const links = layer.querySelectorAll('.ky-links a').map(a => a.getAttribute('href'));
  assert.deepEqual(links, ['/ui/requests?fkey=rin', '/ui/requests?fkey=rin&fcode=key_account_cap&fprewarm=1']);
  assert.equal(layer.querySelector('[data-fk="rin|del"]').disabled, false);
});

test('a full long window with the share untouched reads "Quota window full", not "Share used up"', async () => {
  const c = sandbox({lang: 'en'});
  const accounts = plain(ACCOUNTS);
  Object.assign(accounts.accounts[0], {quota_full: true});
  Object.assign(accounts.accounts[0].cycle_share, {current_used_pct: 100, keys: [{label: 'illya', weight_share: 1, used_pct: 100}]});
  const {root} = mountKeys(c, okRoutes([['GET', /accounts$/, () => ({j: accounts})]]));
  await tick();
  root.querySelectorAll('.ky-list .ky-row')[0].querySelector('.ky-name').click();
  const line = c.doc.getElementById('layers').querySelectorAll('.ky-acc')[0];
  assert.match(texts(line), /Quota window full.*Used 0% \/ 50%/);
  assert.doesNotMatch(texts(line), /Share used up/);
});

test('TC-FIX-11 view: quota_full and WRR weight 0 show in the row, drawer and preview', async () => {
  const c = sandbox({lang: 'en'});
  const accounts = Object.assign(plain(ACCOUNTS), {strategy: 'weighted-round-robin'});
  accounts.accounts[0].quota_full = true; // a1: 5h window full, long cycle fine
  accounts.accounts[2].quota_full = true; // a3: no long cycle, 5h window full
  accounts.accounts.push({id: 'w0', email: 'w0@x', status: 'normal', weight: 0, cycle_share: null});
  const {root} = mountKeys(c, okRoutes([['GET', /accounts$/, () => ({j: accounts})]]));
  await tick();
  const rows = root.querySelectorAll('.ky-list .ky-row');
  assert.match(texts(rows[0]), /0 \/ 3 available/, 'rin: a1 full, a2 share used up, a3 full; w0 not routable');
  assert.match(texts(rows[1]), /3 \/ 3 available/, 'illya (unlimited) still uses full accounts');
  rows[0].querySelector('.ky-name').click();
  const layers = c.doc.getElementById('layers');
  const lines = layers.querySelectorAll('.ky-acc');
  assert.equal(lines.length, 3);
  assert.match(texts(lines[0]), /Quota window full.*Used 45% \/ 50%.*5h included/);
  assert.match(texts(lines[1]), /Share used up/);
  assert.doesNotMatch(texts(lines[1]), /Quota window full/);
  assert.match(texts(lines[2]), /Quota window full.*never spend purchased credits/);
  assert.doesNotMatch(texts(lines[2]), /No live long-cycle data/);
  assert.doesNotMatch(texts(layers), /w0@x/);
  const btn = layers.querySelector('.ky-share');
  Object.getPrototypeOf(btn).select = function () {};
  btn.click();
  const input = layers.querySelector('.ky-share-in');
  input.value = '';
  input.dispatch('input');
  assert.match(texts(layers.querySelector('.ky-prev')), /3 \/ 3 available/);
  input.value = '100';
  input.dispatch('input');
  assert.match(texts(layers.querySelector('.ky-prev')), /1 \/ 3 available.*share used up or quota full: a1@x, a3@x/);
});

test('view: current key cannot be deleted, read-only hides edits, usage off hides usage, non-admin', async () => {
  let c = sandbox();
  let m = mountKeys(c);
  await tick();
  const illya = m.root.querySelectorAll('.ky-list .ky-row')[1];
  illya.querySelector('.ky-name').click();
  const del = c.doc.getElementById('layers').querySelector('[data-fk="illya|del"]');
  assert.equal(del.disabled, true);
  assert.match(texts(c.doc.getElementById('layers')), /不能在这里删除/);
  // read-only config
  c = sandbox();
  const ro = Object.assign(plain(CFG), {write_enabled: false});
  m = mountKeys(c, [['GET', /^\/admin\/v1\/config$/, () => ({j: ro, r: hdrs('"v1"')})]].concat(okRoutes()));
  await tick();
  assert.equal(m.root.querySelectorAll('.ky-share').length, 0);
  assert.equal(m.root.querySelectorAll('[data-fk="ky|new"]').length, 0);
  assert.match(texts(m.root), /配置只读/);
  // usage log off
  c = sandbox();
  m = mountKeys(c, [['GET', /^\/usage\/v1\/summary/, () => {
    throw httpErr(404);
  }]].concat(okRoutes()));
  await tick();
  assert.ok(m.root.querySelector('.ky-card').classList.contains('no-usage'));
  assert.match(texts(m.root.querySelectorAll('.ky-list .ky-row')[0]), /2 \/ 3 可用/);
  // non-admin
  c = sandbox();
  m = mountKeys(c, [['GET', /^\/admin\//, () => {
    throw httpErr(403, {error: {type: 'admin_required'}});
  }]].concat(okRoutes()));
  await tick();
  assert.ok(m.root.querySelector('.need-admin'));
});

test('share popover previews the pool as you type; 100 and empty explain themselves', async () => {
  const c = sandbox({lang: 'en'});
  const {root} = mountKeys(c);
  await tick();
  const btn = root.querySelector('[data-fk="rin|share"]');
  Object.getPrototypeOf(btn).select = function () {}; // the stub has no text selection
  btn.click();
  const pop = c.doc.getElementById('layers').querySelector('.ky-pop');
  const input = pop.querySelector('.ky-share-in');
  const type = v => {
    input.value = v;
    input.dispatch('input');
  };
  assert.match(texts(pop.querySelector('.ky-prev')), /2 \/ 3 available.*share used up or quota full: a2@x/);
  type('60');
  assert.match(texts(pop.querySelector('.ky-prev')), /3 \/ 3 available/, 'a2: 40 < 48');
  type('100');
  assert.match(texts(pop), /never purchased credits/);
  type('');
  assert.match(texts(pop), /Unlimited: this key may use/);
  type('0');
  assert.equal(input.getAttribute('aria-invalid'), 'true');
  assert.equal(pop.querySelector('.ky-edit-foot .btn-primary').disabled, true);
});

test('Accounts drawer: read-only per-key split of the cycle with the mid-cycle note', () => {
  const c = sandbox({lang: 'en'});
  const sec = c.AccDetail.keyShareSection(ACCOUNTS.accounts[1]);
  const s = texts(sec);
  assert.match(s, /This cycle by API Key/);
  assert.match(s, /rin.*80%.*illya.*20%/);
  assert.match(s, /40% of the account's quota/);
  assert.match(s, /enabled mid-cycle: 20% used at baseline, 80% to share/);
  assert.ok(sec.querySelector('a[href="/ui/keys"]'));
  assert.ok(sec.querySelector('a[href="/ui/keys#key=rin"]'));
  assert.equal(c.AccDetail.keyShareSection(ACCOUNTS.accounts[2]), null, 'no long cycle, no section');
  assert.match(read('ui/js/views/accounts/detail.js'), /const partial = modelCooldownNote\(a\)/, 'model cooldown note kept');
});

(async () => {
  let failed = 0;
  const watchdog = setTimeout(() => {
    console.error('FAIL: keys checks did not settle within 10 seconds');
    process.exit(1);
  }, 10000);
  for (const {name, fn} of tests) {
    try {
      await fn();
      console.log('ok   ' + name);
    } catch (e) {
      failed++;
      console.log('FAIL ' + name + '\n     ' + String(e.stack || e).split('\n').slice(0, 6).join('\n     '));
    }
  }
  clearTimeout(watchdog);
  console.log('\n' + (tests.length - failed) + '/' + tests.length + ' passed');
  if (failed) process.exitCode = 1;
})();
