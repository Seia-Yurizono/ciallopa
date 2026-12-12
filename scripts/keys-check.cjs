// Users view (/ui/keys, one user = one API Key) regression checks (TC-23). Run from any directory: node scripts/keys-check.cjs
// Loads the real ui/js sources (ui.rs manifest order) into a Node vm on the shared DOM stubs and covers
// keys/model.js (share input, the per-account share rule for fresh / mid-cycle / 100% / unlimited /
// no-cycle accounts, merging usage and key_account_cap counts, the usage-log-off 404, current-key
// delete protection, the 412 conflict re-read, drill-down URLs), keys/text.js (zh / en parity), the
// view rendering on fixtures, and the Accounts drawer's read-only per-key split. TC-FIX-11: exact
// whole-percent budgets, weighted-round-robin weight <= 0 exclusion, quota_full (5h window) blocking
// capped keys, and blocked counts that include WS prewarm key_account_cap rejections. M1 + T: the one-bar
// pool share (aggregateShare: capacity weighting, exact cases, honest fallbacks, temporary states that never
// move the tick, the icon slot), the /usage/v1/quota capacity read, the spend unit toggle and the edit preview.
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
    keys: [{label: 'rin', weight_share: 0.75, used_pct: 45, credits: 450}, {label: 'illya', weight_share: 0.25, used_pct: 15, credits: 150}]}},
  {id: 'a2', email: 'a2@x', status: 'normal', cycle_share: {window_minutes: 10080, resets_at_ms: NOW + 864e5, baseline_started_ms: 1,
    baseline_used_pct: 20, current_used_pct: 70, distributable_pct: 80,
    keys: [{label: 'rin', weight_share: 0.8, used_pct: 40}, {label: 'illya', weight_share: 0.2, used_pct: 10}]}},
  {id: 'a3', email: 'a3@x', status: 'normal', cycle_share: null},
  {id: 'off', email: 'off@x', status: 'disabled', cycle_share: null}]};
const group = (key, count, extra) => Object.assign({group: {key}, count, input_tokens: count * 100, output_tokens: count * 10,
  cached_tokens: 0, cost_usd: count / 100, credits: count * 2, unknown_credits: 0, unknown_price: 0, failure_rate: 0.1,
  failures: count / 10}, extra || {});
const USAGE = {summary: {from_ms: 1, to_ms: 2, group_by: ['key'], total: {count: 200}, groups: [group('rin', 150), group('illya', 50)]}};
const BLOCKED = {summary: {from_ms: 1, to_ms: 2, group_by: ['key'], total: {count: 7}, groups: [group('rin', 7)]}};
// /usage/v1/quota: a1 / a2 long windows with capacities (resets_at in seconds; a2's estimate is not "ok"
// yet its capacity_credits is real), a1 also has a 5h window.
const SEC = Math.floor(NOW / 1000);
const QUOTA = {accounts: [
  {account: 'a1', quota: {primary: {used_pct: 20, window_minutes: 300, resets_at: SEC + 3600},
    secondary: {used_pct: 60, window_minutes: 10080, resets_at: SEC + 86400, estimate: {status: 'ok', capacity_credits: 1000}}}},
  {account: 'a2', quota: {secondary: {used_pct: 70, window_minutes: 10080, resets_at: SEC + 86400,
    estimate: {status: 'insufficient_data', capacity_credits: 3000}}}},
  {account: 'a3', quota: {primary: {used_pct: 10, window_minutes: 300, resets_at: SEC + 3600}}}]};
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
  ['GET', /^\/usage\/v1\/quota$/, () => ({j: plain(QUOTA), r: hdrs(null)})],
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
  assert.deepEqual(plain(rows[2].usage), {count: 0, siteShare: 0, input: 0, output: 0, cached: 0, cost: 0, credits: 0, unknownCredits: 0,
    unknownPrice: 0, failRate: null, failures: 0});
  assert.deepEqual([rows[0].usage.credits, rows[0].usage.unknownCredits], [300, 0]);
  assert.equal(M.usageOf({count: 3, credits: null, unknown_credits: 3, unknown_price: 2}, 3).credits, null, 'credits not reported');
  assert.deepEqual([rows[0].agg.kind, rows[1].agg.kind], ['open', 'unlimited'], 'a3 has no long cycle: no whole-pool figure');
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
  assert.match(texts(root.querySelector('.ky-summary')), /10 capped in this range \(prewarm included\)/);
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
  assert.equal(t('apikeys.sum.keys', {n: 1}), 'user');
  assert.equal(t('apikeys.sum.keys', {n: 3}), 'users');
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

// ---------- M1 + T: one bar for the pool ----------
// One subscription u-account: long weekly cycle; the user 'u' used `used` points of it.
const sub = (id, baseline, current, used, o) => Object.assign({id, email: id + '@x', status: 'normal',
  cycle_share: {window_minutes: 10080, resets_at_ms: NOW + 864e5, baseline_used_pct: baseline, current_used_pct: current,
    distributable_pct: Math.max(0, 100 - baseline), keys: [{label: 'u', weight_share: 1, used_pct: used, credits: used * 10}]}}, o || {});
// Its quota snapshot: a live long window with capacity cap (undefined = no estimate) and a 5h window.
const snap = (cap, o) => ({primary: {used_pct: 10, window_minutes: 300, resets_at: SEC + 3600},
  secondary: Object.assign({used_pct: 0, window_minutes: 10080, resets_at: SEC + 86400},
    cap === undefined ? {} : {estimate: {status: 'insufficient_data', capacity_credits: cap}}, o || {})});
const near = (a, b, msg) => assert.ok(Math.abs(a - b) < 1e-9, (msg || '') + ': ' + a + ' ≠ ' + b);
function agg(M, accs, share, caps, strategy) {
  const q = new Map(Object.entries(caps || {}).map(([k, v]) => [k, typeof v === 'number' || v === undefined ? snap(v) : v]));
  return M.aggregateShare(M.pool(accs, 'u', share, strategy), q, share, NOW);
}

test('M1 + T: capacity-weighted share and reachable tick (never an unweighted mean)', () => {
  const {KeysModel: M} = sandbox();
  // a: B .5, own .2, R min(.3, .6) = .3 → r .4, t 1 · b: B .5, own .1, R min(.4, .1) = .1 → r .2, t .4
  const accs = [sub('a', 0, 40, 20), sub('b', 0, 90, 10)];
  const g = agg(M, accs, 50, {a: 1000, b: 3000});
  assert.equal(g.kind, 'ok');
  near(g.ratio, 500 / 2000, 'A / D');
  near(g.reachable, (500 + 600) / 2000, '(A + H) / D');
  assert.deepEqual([g.exact, g.weighted, g.icon], [false, true, 'alert'], 'T < 1: the share is squeezed');
  near(g.credits.used, 500);
  near(g.credits.budget, 2000);
  assert.notEqual(Math.round(g.ratio * 100), 30, 'the unweighted mean (30%) is never shown');
  assert.equal(M.sharePct(g.ratio), '25%');
  // swapping capacities moves the weighted figure: capacity really matters here
  near(agg(M, accs, 50, {a: 3000, b: 1000}).ratio, (600 + 100) / 2000);
});

test('M1 + T exact: one budgeted subscription, or equal ratios everywhere (capacity cancels out)', () => {
  const {KeysModel: M} = sandbox();
  let g = agg(M, [sub('a', 0, 40, 20)], 50, {});
  assert.deepEqual([g.kind, g.exact, g.weighted, g.icon], ['ok', true, false, null]);
  near(g.ratio, 0.4);
  near(g.reachable, 1);
  // a: r .4 t 1 · c: own .2 of .5, R min(.3, .7) → r .4, t 1 — no capacity needed
  g = agg(M, [sub('a', 0, 40, 20), sub('c', 0, 30, 20)], 50, {a: 1000});
  assert.deepEqual([g.kind, g.exact], ['ok', true]);
  near(g.ratio, 0.4);
  // mid-cycle baseline: dist 80, 50% → B .4; own .2 → r .5 on both
  g = agg(M, [sub('m', 20, 40, 20), sub('n', 20, 50, 20)], 50, {});
  assert.deepEqual([g.kind, g.exact], ['ok', true]);
  near(g.ratio, 0.5);
  near(g.reachable, 1);
  // budgets come from (dist × share) / 100 exactly as the router: 7% of 100 is 7 points
  g = agg(M, [sub('a', 0, 7, 7)], 7, {});
  assert.deepEqual([g.ratio, g.icon], [1, 'lock'], 'used 7 of an exact 7 budget');
});

test('M1 + T unknown: capacity missing and ratios differ → only the certain [min, max] range', () => {
  const {KeysModel: M} = sandbox();
  const accs = [sub('a', 0, 40, 20), sub('b', 0, 90, 10)];
  const unpriced = snap(null, {estimate: {capacity_credits: null, capacity_lo: 2.3, confidence: 'unpriced'}});
  assert.equal(M.capacityOf(unpriced, accs[1].cycle_share, NOW), null);
  for (const caps of [{a: 1000, b: unpriced}, {}, {a: 1000}, {a: 1000, b: 0}, {a: 1000, b: -5}, {a: 1000, b: snap(Infinity)}]) {
    const g = agg(M, accs, 50, caps);
    assert.equal(g.kind, 'unknown', JSON.stringify(caps));
    assert.equal(g.ratio, null, 'no unweighted fallback');
    assert.equal(g.reachable, null);
    near(g.range[0], 0.2);
    near(g.range[1], 0.4);
    near(g.reach[0], 0.4);
    near(g.reach[1], 1);
    assert.equal(g.icon, 'alert');
  }
  // equal own ratios but different reachable ratios: the value is exact, the tick is only a range
  const g = agg(M, [sub('a', 0, 40, 20), sub('d', 0, 80, 20)], 50, {});
  assert.deepEqual([g.kind, g.exact, g.reachable], ['ok', true, null]);
  near(g.ratio, 0.4);
  near(g.reach[0], 0.8);
  assert.equal(g.icon, 'alert');
});

test('capacity: only from a matching live long window, with 120 seconds of reset tolerance', () => {
  const {KeysModel: M} = sandbox();
  const cycle = {window_minutes: 10080, resets_at_ms: (SEC + 86400) * 1000};
  const capacity = (q, cs = cycle) => M.capacityOf(q, cs, NOW);
  assert.equal(capacity(snap(1234)), 1234, 'status insufficient_data keeps a real capacity_credits');
  for (const bad of [undefined, 0, -1, 'x', null, Infinity]) assert.equal(capacity(snap(bad)), null, String(bad));
  assert.equal(capacity(snap(500), null), null, 'no router cycle');
  assert.equal(capacity(snap(500, {resets_at: SEC + 86400 - 120})), 500, 'resets_at is seconds, boundary included');
  assert.equal(capacity(snap(500, {resets_at: SEC + 86400 + 121})), null);
  assert.equal(capacity(snap(500, {resets_at: undefined, resets_at_ms: cycle.resets_at_ms + 120000})), 500);
  assert.equal(capacity(snap(500, {resets_at: undefined})), null, 'no reset time to match');
  assert.equal(capacity(snap(500, {resets_at: SEC - 60}), {...cycle, resets_at_ms: NOW + 60000}), null,
    'a reset window is no longer live');
  assert.equal(capacity(snap(500, {window_minutes: 300})), null, 'a 5h window is never the long cycle');
  // a pro / free plan's only (long) window arrives as primary; the cycle's own length wins over another live one
  const two = {primary: {window_minutes: 43200, resets_at: SEC + 86400, estimate: {capacity_credits: 7}},
    secondary: {window_minutes: 10080, resets_at: SEC + 86400, estimate: {capacity_credits: 8}}};
  assert.equal(capacity({primary: two.primary}, {...cycle, window_minutes: 43200}), 7);
  assert.equal(capacity(two), 8);
  // quotaMap keys by item.account
  const m = M.quotaMap(QUOTA);
  assert.equal(capacity(m.get('a2')), 3000);
  assert.equal(M.quotaMap(null).size, 0);
});

test('M1 + T fallbacks: unlimited, none, open, zero budget', () => {
  const {KeysModel: M} = sandbox();
  assert.equal(agg(M, [sub('a', 0, 40, 20)], null, {}).kind, 'unlimited');
  assert.equal(agg(M, [sub('a', 0, 40, 20)], null, {}).icon, null);
  assert.equal(agg(M, [sub('a', 0, 40, 20, {status: 'disabled'})], 50, {}).kind, 'none');
  assert.equal(agg(M, [sub('a', 0, 40, 20, {weight: 0})], 50, {}, M.WRR).kind, 'none', 'WRR weight 0 is not routable');
  assert.equal(agg(M, [], 50, {}).kind, 'none');
  // one subscription without a live long cycle: never a made-up pool percentage
  let g = agg(M, [sub('a', 0, 40, 20), {id: 'o', status: 'normal', cycle_share: null}], 50, {a: 1000});
  assert.deepEqual([g.kind, g.ratio, g.open, g.icon], ['open', null, 1, null]);
  g = agg(M, [sub('a', 0, 60, 50), {id: 'o', status: 'normal', cycle_share: null, quota_full: true}], 50, {});
  assert.deepEqual([g.kind, g.icon], ['open', 'alert'], 'open with a 5h-full spare and a used-up one');
  g = agg(M, [{id: 'o', status: 'normal', cycle_share: null, quota_full: true}], 50, {});
  assert.deepEqual([g.kind, g.icon], ['open', 'clock'], 'no long cycle + short window full is temporary');
  // The cached long window cannot explain the router's full flag without a live cycle.
  g = agg(M, [{id: 'o', status: 'normal', cycle_share: null, quota_full: true}], 50, {o: snap(100, {used_pct: 100})});
  assert.deepEqual([g.kind, g.icon], ['open', 'clock']);
  // nothing left to share anywhere (baseline 100): — with a lock, never a fake 100%
  g = agg(M, [sub('z', 100, 100, 0), sub('y', 100, 100, 0)], 50, {z: 1000});
  assert.deepEqual([g.kind, g.ratio, g.icon], ['zero_budget', null, 'lock']);
  // a zero budget next to a real one is just left out
  g = agg(M, [sub('z', 100, 100, 0), sub('a', 0, 40, 20)], 50, {});
  assert.equal(g.kind, 'ok');
  near(g.ratio, 0.4);
  assert.equal(g.icon, 'alert', 'z is out (full)');
});

test('a cleared cycle remains open when the stored quota still shows 100%', () => {
  const {KeysModel: M} = sandbox();
  const cleared = sub('a', 0, 0, 0, {cycle_share: null, quota_full: false});
  const g = agg(M, [cleared], 25, {a: snap(1000, {used_pct: 100})});
  assert.deepEqual([g.kind, g.ratio, g.open, g.out, g.icon], ['open', null, 1, 0, null]);
});

test('a fresh cycle at 2% ignores the old cycle’s usage and capacity', () => {
  const {KeysModel: M} = sandbox();
  const fresh = sub('a', 0, 2, 2, {quota_full: false});
  const stale = snap(1000, {used_pct: 100, resets_at: SEC + 3600});
  let g = agg(M, [fresh], 25, {a: stale});
  assert.deepEqual([g.out, g.icon, g.reachable], [0, null, 1]);
  near(g.ratio, 0.08);
  g = agg(M, [fresh, sub('b', 0, 12.5, 12.5)], 25, {a: stale, b: 3000});
  assert.equal(g.kind, 'unknown', 'the previous cycle’s estimate cannot weight the fresh cycle');
});

test('M1 + T boundaries: exact 0% shared-exhausted and 100% self-exhausted', () => {
  const {KeysModel: M} = sandbox();
  // long cycle used up by others, the user used nothing: 0 fill, tick at 0, lock
  let g = agg(M, [sub('a', 0, 100, 0, {quota_full: true})], 50, {a: 1000});
  assert.deepEqual([g.kind, g.ratio, g.reachable, g.exact, g.icon], ['ok', 0, 0, true, 'lock']);
  assert.equal(M.sharePct(g.ratio), '0%');
  g = agg(M, [sub('a', 0, 100, 0), sub('b', 0, 100, 0)], 50, {a: 1000, b: 9});
  assert.deepEqual([g.ratio, g.reachable, g.exact, g.icon], [0, 0, true, 'lock']);
  // own share used up on every subscription: 100%, lock
  g = agg(M, [sub('a', 0, 60, 50), sub('b', 0, 70, 55)], 50, {});
  assert.deepEqual([g.kind, g.ratio, g.exact, g.icon, g.selfExhausted], ['ok', 1, true, 'lock', true]);
  assert.equal(M.sharePct(g.ratio), '100%');
  g = agg(M, [sub('a', 0, 30, 25), sub('b', 0, 30, 24.99999)], 25, {});
  assert.equal(g.selfExhausted, false, 'one budgeted subscription can still serve the user');
  assert.equal(M.sharePct(g.ratio), '99%', 'equal-ratio tolerance cannot round an available share to 100%');
  // all zero own use but different reachable ratios with capacities: 0% exact, tick weighted
  g = agg(M, [sub('a', 0, 40, 0), sub('b', 0, 90, 0)], 50, {a: 1000, b: 1000});
  assert.deepEqual([g.ratio, g.exact], [0, true]);
  near(g.reachable, (0.5 + 0.1) / 1);
  // the value never rounds onto an edge
  assert.deepEqual([0, 0.004, 0.01, 0.5, 0.994, 0.996, 1 - 1e-7, 1].map(M.sharePct), ['0%', '<1%', '1%', '50%', '99%', '99%', '99%', '100%']);
  assert.equal(M.sharePct(null), '—');
});

test('M1 + T temporary states never move T: cooling, short-window quota_full vs long-window full', () => {
  const {KeysModel: M} = sandbox();
  const base = agg(M, [sub('a', 0, 40, 20), sub('b', 0, 90, 10)], 50, {a: 1000, b: 3000});
  const variants = [
    [[sub('a', 0, 40, 20, {quota_full: true}), sub('b', 0, 90, 10)], 'clock', '5h window full (long cycle at 40%)'],
    [[sub('a', 0, 40, 20, {status: 'cooling'}), sub('b', 0, 90, 10)], 'clock', 'account cooldown'],
    [[sub('a', 0, 40, 20, {cooling_until_ms: NOW + 6e4}), sub('b', 0, 90, 10)], 'clock', 'cooling_until_ms'],
  ];
  for (const [accs, , why] of variants) {
    const g = agg(M, accs, 50, {a: 1000, b: 3000});
    near(g.ratio, base.ratio, why);
    near(g.reachable, base.reachable, why);
    assert.equal(g.icon, 'alert', why + ': the squeeze (T < 1) outranks the clock');
  }
  // without a squeeze the clock shows
  let g = agg(M, [sub('a', 0, 40, 20, {quota_full: true})], 50, {});
  assert.deepEqual([g.ratio, g.reachable, g.icon, g.temp, g.out], [0.4, 1, 'clock', 1, 0]);
  g = agg(M, [sub('a', 0, 40, 20, {status: 'cooling'})], 50, {});
  assert.deepEqual([g.reachable, g.icon], [1, 'clock']);
  // long window full (v0.8.1 quota_full with current 100): R = 0, T moves, lock
  g = agg(M, [sub('a', 0, 100, 20, {quota_full: true})], 50, {});
  assert.deepEqual([g.reachable, g.icon], [0.4, 'lock']);
  // Even a matching snapshot supplies capacity only. Router state decides whether the long window is full.
  g = agg(M, [sub('a', 0, 95, 20, {quota_full: true})], 50, {a: snap(1000, {used_pct: 100})});
  near(g.reachable, 0.5);
  assert.deepEqual([g.icon, g.out, g.temp], ['alert', 0, 1]);
  // cooling everywhere but nothing out: clock, not lock
  g = agg(M, [sub('a', 0, 40, 20, {status: 'cooling'}), sub('c', 0, 30, 20, {status: 'cooling'})], 50, {});
  assert.equal(g.icon, 'clock');
  // out everywhere and cooling: lock first
  g = agg(M, [sub('a', 0, 60, 50, {status: 'cooling'}), sub('b', 0, 100, 0)], 50, {});
  assert.equal(g.icon, 'lock');
  // one of two out: alert
  g = agg(M, [sub('a', 0, 60, 50), sub('c', 0, 30, 20)], 50, {a: 100, c: 100});
  assert.equal(g.icon, 'alert');
});

test('store: /usage/v1/quota is read with the rest and degrades on its own', async () => {
  const {KeysModel: M} = sandbox();
  let fail = null;
  const f = fakeReq(okRoutes([['GET', /^\/usage\/v1\/quota$/, () => {
    if (fail) throw fail;
    return {j: plain(QUOTA), r: hdrs(null)};
  }]]));
  const store = M.createStore({req: f.req, onChange() {}});
  await store.load({from: 1, to: 2});
  assert.equal(f.calls.filter(c => c.path === '/usage/v1/quota').length, 1);
  assert.equal(store.state.quota.accounts.length, 3);
  fail = httpErr(500);
  await store.load({});
  assert.equal(store.state.quota.accounts.length, 3, 'a failed quota read keeps the last answer');
  assert.equal(store.state.error, null, 'and is not an error of the page');
  fail = httpErr(404);
  await store.load({});
  assert.equal(store.state.quota, null, 'usage log off: no capacities');
  assert.equal(store.state.usageOff, false, 'the summaries decide usageOff');
  assert.deepEqual(M.rows(store.state, '').map(r => r.label), ['rin', 'illya', 'ops']);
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

test('a subscription just under its budget stays available without a full bar or red cap', async () => {
  const cfg = plain(CFG);
  cfg.running.api_keys[0].quota_share_percent = 25;
  const accounts = plain(ACCOUNTS);
  accounts.accounts = [accounts.accounts[0]];
  for (const used of [24.9999, 24.99999]) {
    const c = sandbox();
    accounts.accounts[0].cycle_share.keys[0].used_pct = used;
    const {root} = mountKeys(c, okRoutes([
      ['GET', /config$/, () => ({j: cfg, r: hdrs('"v1"')})],
      ['GET', /accounts$/, () => ({j: accounts})],
    ]));
    await tick();
    const bar = root.querySelector('.ky-bar');
    assert.equal(bar.querySelector('.ky-bar-v').textContent, '99%', `${used} of 25`);
    assert.equal(bar.querySelector('.ky-track.is-spent'), null);
    assert.ok(parseFloat(bar.querySelector('.ky-fill').style.width) < 100);
    assert.doesNotMatch(bar.getAttribute('data-tip'), /本人份额已用尽/);
    root.querySelector('.ky-name').click();
    assert.match(texts(c.doc.getElementById('layers').querySelector('[data-sec="accounts"]')), /1 \/ 1 可用/);
  }
});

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
  assert.match(texts(root.querySelector('.ky-summary')), /12 capped in this range/);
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
  assert.ok(row.querySelector('.ky-ico.is-alert'), 'a2 out (share used up) outranks the cooldowns');
  row.querySelector('.ky-name').click();
  const layers = c.doc.getElementById('layers');
  assert.match(texts(layers.querySelector('[data-sec="accounts"]')), /1 \/ 4 available/);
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
  assert.match(texts(rows[0]), /^rin50%✎—300150157$/, 'one line: user, share, bar (— : a3 open), credits, requests, failed, capped');
  assert.equal(rows[0].querySelector('.ky-bar').dataset.kind, 'open');
  assert.ok(rows[0].querySelector('.ky-track.is-empty'), 'open: dashed empty track');
  assert.match(rows[0].querySelector('.ky-bar').getAttribute('data-tip'), /1 subscriptions have no live long-cycle data/);
  assert.equal(rows[0].querySelector('.ky-name').getAttribute('data-tip'), 'sk-…rinn', 'masked key in the tooltip');
  assert.match(rows[0].querySelector('.c-spend span').getAttribute('data-tip'), /Est\. cost \$1\.50\nTokens 16\.5k \(input 15\.0k · cached 0 · output 1.5k\)/);
  assert.equal(rows[0].querySelector('.c-req span').getAttribute('data-tip'), '75% of all');
  assert.equal(rows[0].querySelector('.c-fail span').getAttribute('data-tip'), 'error rate 10%');
  assert.equal(texts(rows[2].querySelector('.c-fail')), '', 'zero failures stay blank');
  assert.equal(texts(rows[2].querySelector('.c-blk')), '', 'zero capped stays blank');
  assert.ok(rows[1].querySelector('[data-mark="admin"]') && rows[1].querySelector('[data-mark="current"]'));
  assert.equal(rows[1].querySelector('.ky-inf').textContent, '∞');
  assert.equal(rows[1].querySelector('.ky-bar').dataset.kind, 'unlimited');
  assert.equal(rows[1].querySelector('.ky-track'), null, 'unlimited: no bar, no second ∞');
  assert.equal(texts(rows[1].querySelector('.ky-bar-v')), '—');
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
  assert.match(texts(accs[0]), /450 credits/, 'cycle credits attributed to the user');
  const use = texts(layer.querySelector('[data-sec="usage"]'));
  assert.match(use, /Credits300.*Est\. cost\$1\.50.*Requests150.*75% of all.*Tokens16\.5k.*input 15\.0k · cached 0 · output 1\.5k.*Failed15.*error rate 10%.*Capped7/);
  assert.match(texts(layer.querySelector('.ky-d-sub')), /sk-…rinn/);
  const links = layer.querySelectorAll('.ky-links a').map(a => a.getAttribute('href'));
  assert.deepEqual(links, ['/ui/requests?fkey=rin', '/ui/requests?fkey=rin&fcode=key_account_cap&fprewarm=1']);
  assert.equal(layer.querySelector('[data-fk="rin|del"]').disabled, false);
});

test('a full long window with the share untouched reads "Reset window full", not "Share used up"', async () => {
  const c = sandbox({lang: 'en'});
  const accounts = plain(ACCOUNTS);
  Object.assign(accounts.accounts[0], {quota_full: true});
  Object.assign(accounts.accounts[0].cycle_share, {current_used_pct: 100, keys: [{label: 'illya', weight_share: 1, used_pct: 100}]});
  const {root} = mountKeys(c, okRoutes([['GET', /accounts$/, () => ({j: accounts})]]));
  await tick();
  root.querySelectorAll('.ky-list .ky-row')[0].querySelector('.ky-name').click();
  const line = c.doc.getElementById('layers').querySelectorAll('.ky-acc')[0];
  assert.match(texts(line), /Reset window full.*Used 0% \/ 50%/);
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
  assert.equal(rows[0].querySelector('.ky-bar').dataset.kind, 'open', 'a3: no long cycle (only its 5h window is full)');
  assert.ok(rows[0].querySelector('.ky-ico.is-alert'), 'a2 share used up');
  rows[0].querySelector('.ky-name').click();
  const layers = c.doc.getElementById('layers');
  assert.match(texts(layers.querySelector('[data-sec="accounts"]')), /0 \/ 3 available/, 'rin: a1 full, a2 used up, a3 full; w0 not routable');
  rows[1].querySelector('.ky-name').click();
  assert.match(texts(layers.querySelector('[data-sec="accounts"]')), /3 \/ 3 available/, 'illya (unlimited) still uses full ones');
  rows[0].querySelector('.ky-name').click();
  const lines = layers.querySelectorAll('.ky-acc');
  assert.equal(lines.length, 3);
  assert.match(texts(lines[0]), /Reset window full.*Used 45% \/ 50%.*5h included/);
  assert.match(texts(lines[1]), /Share used up/);
  assert.doesNotMatch(texts(lines[1]), /Reset window full/);
  assert.match(texts(lines[2]), /Reset window full.*never spend purchased credits/);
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
  assert.ok(m.root.querySelectorAll('.ky-list .ky-row')[0].querySelector('.ky-bar'), 'the share bar stays without the usage log');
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
  assert.match(texts(pop), /Unlimited: this user may use/);
  type('0');
  assert.equal(input.getAttribute('aria-invalid'), 'true');
  assert.equal(pop.querySelector('.ky-edit-foot .btn-primary').disabled, true);
});

// Without a3 / off: rin and ops get whole-pool bars from a1 (cap 1000) and a2 (cap 3000).
const TWO = () => Object.assign(plain(ACCOUNTS), {accounts: plain(ACCOUNTS.accounts).slice(0, 2)});

test('view: the share bar — ≈ weighted value, tick + hatch, end cap, icon slot, dashed fallbacks', async () => {
  const c = sandbox({lang: 'en'});
  const {root} = mountKeys(c, okRoutes([['GET', /accounts$/, () => ({j: TWO()})]]));
  await tick();
  const [rin, illya, ops] = root.querySelectorAll('.ky-list .ky-row');
  // rin: a1 own .45 of .5 (r .9, t 1), a2 own .4 of .4 (r 1, t 1) → (450 + 1200) / (500 + 1200)
  let bar = rin.querySelector('.ky-bar');
  assert.equal(texts(bar.querySelector('.ky-bar-v')), '≈97%');
  assert.equal(bar.querySelector('.ky-fill').style.width, (1650 / 1700 * 100).toFixed(2) + '%');
  assert.equal(bar.querySelector('.ky-tick'), null, 'T = 100%: no tick');
  assert.ok(bar.querySelector('.ky-ico.is-alert use'), 'a2 used up');
  assert.match(bar.getAttribute('data-tip'), /Used by this user ≈97%\nWeighted by estimated capacity: about 1\.6k \/ 1\.7k credits/);
  // ops (100%): own 0 everywhere, T = (400 + 900) / 3400 → exact 0%, amber tick, hatch to its right
  bar = ops.querySelector('.ky-bar');
  assert.equal(texts(bar.querySelector('.ky-bar-v')), '0%');
  assert.equal(bar.querySelector('.ky-fill').style.width, '0%');
  const left = (1300 / 3400 * 100).toFixed(2) + '%';
  const tk = bar.querySelector('.ky-tick'), hatch = bar.querySelector('.ky-hatch');
  assert.equal(tk.style.left, left);
  assert.ok(tk.parentNode.classList.contains('ky-meter'), 'the tick sits outside the clipped track');
  assert.equal(hatch.style.left, left);
  assert.ok(hatch.parentNode.classList.contains('ky-track'));
  assert.equal(bar.querySelector('.ky-tick').classList.contains('is-err'), false);
  assert.match(bar.getAttribute('aria-label'), /^Share used 0% · /);
  // illya: unlimited — — and no track
  assert.equal(illya.querySelector('.ky-track'), null);
  // the user's own share used up everywhere: 100%, red end cap, lock, red tick-less bar
  const spent = TWO();
  spent.accounts[0].cycle_share.keys[0].used_pct = 50;
  const c2 = sandbox({lang: 'en'});
  const m2 = mountKeys(c2, okRoutes([['GET', /accounts$/, () => ({j: spent})]]));
  await tick();
  bar = m2.root.querySelector('.ky-list .ky-row .ky-bar');
  assert.equal(texts(bar.querySelector('.ky-bar-v')), '100%');
  assert.ok(bar.querySelector('.ky-track.is-spent'));
  assert.ok(bar.querySelector('.ky-ico.is-lock'));
  // shared-exhausted at 0%: both long cycles full, nothing used by ops → 0 fill, red tick at 0, full hatch, lock
  const full = TWO();
  for (const a of full.accounts) Object.assign(a.cycle_share, {current_used_pct: 100});
  const c3 = sandbox({lang: 'en'});
  const m3 = mountKeys(c3, okRoutes([['GET', /accounts$/, () => ({j: full})]]));
  await tick();
  bar = m3.root.querySelectorAll('.ky-list .ky-row')[2].querySelector('.ky-bar');
  assert.equal(texts(bar.querySelector('.ky-bar-v')), '0%');
  assert.equal(bar.querySelector('.ky-tick').style.left, '0%');
  assert.ok(bar.querySelector('.ky-tick.is-err'));
  assert.equal(bar.querySelector('.ky-hatch').style.left, '0%');
  assert.ok(bar.querySelector('.ky-ico.is-lock'));
  // capacity unknown (quota read failed) and ratios differ: dashed — with the certain range in the tip
  const c4 = sandbox({lang: 'en'});
  const m4 = mountKeys(c4, okRoutes([['GET', /accounts$/, () => ({j: TWO()})], ['GET', /quota$/, () => {
    throw httpErr(500);
  }]]));
  await tick();
  bar = m4.root.querySelector('.ky-list .ky-row .ky-bar');
  assert.equal(bar.dataset.kind, 'unknown');
  assert.ok(bar.querySelector('.ky-track.is-empty'));
  assert.equal(texts(bar.querySelector('.ky-bar-v')), '—');
  assert.match(bar.getAttribute('data-tip'), /Used by this user 90%–100% \(subscription capacity missing/);
});

test('view: header note + legend, Credits ⇄ est. cost toggle persisted, drawer bar with its explanation', async () => {
  const c = sandbox({lang: 'en'});
  const {root} = mountKeys(c, okRoutes([['GET', /accounts$/, () => ({j: TWO()})]]));
  await tick();
  assert.match(texts(root.querySelector('.ky-note-bar')), /snapshot of each subscription's current long reset window.*Used by this user.*Reachable limit.*Out of reach/);
  const head = texts(root.querySelector('.ky-head'));
  assert.match(head, /^UserShareShare used.*Credits⇄RequestsFailedCapped$/);
  const spendOf = () => root.querySelectorAll('.ky-list .ky-row').map(r => texts(r.querySelector('.c-spend')));
  assert.deepEqual(spendOf(), ['300', '100', '0']);
  const tog = root.querySelector('.ky-unit');
  assert.equal(tog.getAttribute('aria-label'), 'Spend: Credits (click for Est. cost)');
  tog.click();
  assert.equal(c.localStorage.getItem('ciallopa_key_spend'), 'cost');
  assert.deepEqual(spendOf(), ['$1.50', '$0.50', '$0.00']);
  assert.match(texts(root.querySelector('.ky-head')), /Est\. cost⇄/);
  assert.match(root.querySelector('.ky-list .ky-row .c-spend span').getAttribute('data-tip'), /^Credits 300\n/);
  // a fresh mount keeps the choice
  const c2 = sandbox({lang: 'en'});
  c2.localStorage.setItem('ciallopa_key_spend', 'cost');
  const m2 = mountKeys(c2, okRoutes([['GET', /accounts$/, () => ({j: TWO()})]]));
  await tick();
  assert.equal(texts(m2.root.querySelector('.ky-list .ky-row .c-spend')), '$1.50');
  // unknown credits / price notes
  const usage = plain(USAGE);
  Object.assign(usage.summary.groups[0], {unknown_credits: 4, unknown_price: 2});
  const c3 = sandbox({lang: 'en'});
  const m3 = mountKeys(c3, okRoutes([['GET', /accounts$/, () => ({j: TWO()})], ['GET', /^\/usage\/v1\/summary\?(?!.*error)/, () => ({j: usage})]]));
  await tick();
  const row = m3.root.querySelector('.ky-list .ky-row');
  assert.match(row.querySelector('.c-spend span').getAttribute('data-tip'), /4 requests with unknown credits.*\n2 requests are unpriced/);
  row.querySelector('.ky-name').click();
  const layer = c3.doc.getElementById('layers');
  assert.match(texts(layer.querySelector('[data-sec="usage"]')), /Credits300plus 4 requests with unknown credits.*\$1\.50plus 2 unpriced requests/);
  const sec = layer.querySelector('[data-sec="accounts"]');
  assert.ok(sec.querySelector('.ky-agg .ky-bar.big'));
  assert.match(texts(sec.querySelector('.ky-agg')), /Used by this user ≈97%.*Some subscriptions are out/, 'tooltip text is also in the drawer');
});

test('view: share edit previews the same one bar (M1 + T) as you type', async () => {
  const c = sandbox({lang: 'en'});
  const {root} = mountKeys(c, okRoutes([['GET', /accounts$/, () => ({j: TWO()})]]));
  await tick();
  const btn = root.querySelector('[data-fk="rin|share"]');
  Object.getPrototypeOf(btn).select = function () {};
  btn.click();
  const pop = c.doc.getElementById('layers').querySelector('.ky-pop');
  const input = pop.querySelector('.ky-share-in');
  const type = v => {
    input.value = v;
    input.dispatch('input');
  };
  const val = () => texts(pop.querySelector('.ky-prev .ky-bar-v'));
  assert.equal(val(), '≈97%');
  type('100');
  // a1: own .45 of 1, R min(.55, .4) → t .85 · a2: dist 80 → B .8, own .4, R min(.4, .3) → t .875
  assert.equal(val(), '≈' + Math.round((450 + 1200) / (1000 + 2400) * 100) + '%');
  assert.ok(pop.querySelector('.ky-prev .ky-tick'));
  assert.match(texts(pop.querySelector('.ky-prev')), /2 \/ 2 available/);
  type('');
  assert.equal(pop.querySelector('.ky-prev .ky-bar').dataset.kind, 'unlimited');
  assert.match(texts(pop.querySelector('.ky-prev')), /Unlimited: no share limit/);
  assert.doesNotMatch(read('ui/js/views/keys.js'), /poolSegments|Charts\.segments/, 'the old segment bar is gone');
});

test('Accounts drawer: read-only per-key split of the cycle with the mid-cycle note', () => {
  const c = sandbox({lang: 'en'});
  const sec = c.AccDetail.keyShareSection(ACCOUNTS.accounts[1]);
  const s = texts(sec);
  assert.match(s, /This cycle by user/);
  assert.match(s, /rin.*80%.*illya.*20%/);
  assert.match(s, /40% of the subscription's quota/);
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
