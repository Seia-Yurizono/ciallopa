#!/usr/bin/env node
// Exercise the shipped API client with blocked storage and out-of-order responses: session states,
// stale and current 401s, the background re-check after a 403, and old addresses of the API Key list.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const requests = [];
const replaced = [];
const context = {
  preact: {}, preactHooks: {}, htm: {bind() {}}, URL, URLSearchParams,
  location: {href: "http://localhost/ui", pathname: "/ui", search: "", hash: ""},
  history: {replaceState(_, __, url) { replaced.push(url); }},
  setInterval() {},
  get localStorage() { throw Error("storage disabled"); },
  addEventListener() {},
  fetch(url, options) {
    return new Promise(resolve => requests.push({url, options, reply: (status, body) =>
      resolve(Response.json(body, {status}))}));
  },
};
const source = fs.readFileSync(path.join(__dirname, "../crates/server/src/ui/js/core.js"), "utf8");
const {Api: api, Fmt, Router, Session, Scope, ask, Dialogs} =
  vm.runInNewContext(source + "\n({Api, Fmt, Router, Session, Scope, ask, Dialogs})", context);

const NONE = {config: false, accounts: false, keys: false, users: false};
const POLICY = {min_length: 12, max_length: 256, min_classes: 3};
const ready = (role, can) => ({state: "ready", user: {username: "demo-" + role, role}, can, password_policy: POLICY});
const ADMIN = ready("admin", {config: true, accounts: true, keys: false, users: false});
const ROOT = ready("root", {config: true, accounts: true, keys: true, users: true});
const VIEWER = ready("viewer", NONE);
const settle = () => new Promise(r => setTimeout(r, 0));
const next = () => requests[requests.length - 1];

function rewrite(url) {
  const u = new URL(url, "http://localhost");
  Object.assign(context.location, {href: u.href, pathname: u.pathname, search: u.search, hash: u.hash});
  replaced.length = 0;
  Router.normalize();
  return replaced[0] ?? null;
}

async function check() {
  assert.equal(Fmt.credits(6602.75), "6,602.75");
  assert.equal(Fmt.credits(0), "0.00");
  assert.equal(Fmt.credits(null), "—");
  assert.equal(Fmt.creditAmount(" 6,602.75 "), 6602.75);
  assert.equal(Fmt.creditAmount("0"), 0);
  for (const amount of [1e-7, 1e21]) {
    assert.equal(Fmt.creditAmount(String(amount)), amount, "reopened amounts must round-trip");
  }
  for (const value of ["", "-1", "1,2", "6.6K", "1e999", "NaN", "Infinity", "9".repeat(500)]) {
    assert.equal(Fmt.creditAmount(value), null, value);
  }
  assert.equal(Scope.ENTITY_LABEL.key, "API Key");

  // The old API Key tab of 订阅 opens /ui/keys; /ui/keys is never sent back to it.
  assert.equal(rewrite("/ui/accounts?tab=keys"), "/ui/keys");
  assert.equal(rewrite("/ui/accounts?tab=keys&user=dev"), "/ui/keys?key=dev");
  assert.equal(rewrite("/ui/accounts?tab=keys&key=dev"), "/ui/keys?key=dev");
  assert.equal(rewrite("/ui/keys?user=dev"), "/ui/keys?key=dev");
  assert.equal(rewrite("/ui/keys?user="), "/ui/keys");
  assert.equal(rewrite("/ui/keys"), null);
  assert.equal(rewrite("/ui/keys?key=dev"), null);
  assert.equal(rewrite("/ui/users"), null);
  assert.equal(rewrite("/ui/accounts"), null);
  assert.equal(rewrite("/ui/settings#runtime"), "/ui/system");

  // First run: the server answers setup; nothing is signed in.
  const first = api.probe();
  assert.equal(requests[0].url, "/admin/v1/session");
  requests[0].reply(200, {state: "setup", user: null, can: NONE, password_policy: POLICY});
  await first;
  assert.equal(api.auth.get().state, "setup");
  assert.equal(Session.user(), null);
  assert.equal(Session.can("config"), false);

  // A 401 from an earlier session does not sign out the current one.
  api.setAuth(ADMIN, "", true);
  const old = api.get("/usage/v1/summary", {background: true});
  assert.equal(next().options.headers["X-Ciallopa-Background"], "1");
  api.setAuth(api.signedOut(), "", true);
  api.setAuth(ADMIN, "", true);
  const before = requests.length;
  next().reply(401, {});
  await assert.rejects(old, {status: 401});
  await settle();
  assert.equal(requests.length, before, "a late 401 started a session check");
  assert.equal(api.auth.get(), ADMIN, "a late 401 signed out a new session");
  assert.equal(Session.can("config"), true);
  assert.equal(Session.user().username, "demo-admin");

  const write = api.send("POST", "/admin/v1/config/validate", {}, {background: true});
  assert.equal(next().options.headers["Content-Type"], "application/json");
  assert.equal(next().options.headers["X-Ciallopa-Background"], undefined);
  next().reply(200, {ok: true});
  await write;

  // A 403 for the role (demoted in another tab) re-reads the session in the background; the
  // capabilities follow without signing out.
  const denied = api.send("PUT", "/admin/v1/config", {});
  next().reply(403, {error: {code: "insufficient_role", message: "insufficient role"}});
  await assert.rejects(denied, {status: 403, code: "insufficient_role", message: "当前角色无权执行此操作"});
  await settle();
  assert.equal(next().url, "/admin/v1/session", "a 403 did not re-check the session");
  next().reply(200, VIEWER);
  await settle();
  await settle();
  assert.equal(api.auth.get().state, "ready");
  assert.equal(Session.can("config"), false, "capabilities did not follow the new role");
  assert.equal(api.notice.get(), "");

  // A failed background re-check keeps the current state.
  const denied2 = api.send("POST", "/admin/v1/config/keys", {});
  next().reply(403, {error: {code: "insufficient_role", message: "insufficient role"}});
  await assert.rejects(denied2, {status: 403});
  await settle();
  assert.equal(next().url, "/admin/v1/session");
  next().reply(500, {});
  await settle();
  await settle();
  assert.equal(api.auth.get().state, "ready", "a failed re-check signed out");

  // Any other 403 (CSRF, path) is an ordinary error.
  const other = requests.length;
  const csrf = api.send("POST", "/admin/v1/config/validate", {});
  next().reply(403, {error: {message: "cross-site request"}});
  await assert.rejects(csrf, {status: 403, message: "cross-site request"});
  await settle();
  assert.equal(requests.length, other + 1, "a non-role 403 re-checked the session");

  // A 401 for the current session asks the server again and shows the login with a notice.
  const current = api.get("/admin/v1/meta");
  assert.equal(next().options.headers["X-Ciallopa-Background"], undefined);
  next().reply(401, {});
  await assert.rejects(current, {status: 401});
  await settle();
  assert.equal(next().url, "/admin/v1/session");
  next().reply(200, {state: "login", user: null, can: NONE, password_policy: POLICY});
  await settle();
  await settle();
  assert.equal(api.auth.get().state, "login");
  assert.equal(api.notice.get(), "登录已失效，请重新登录");

  // An identity switch while signed in (root → viewer through another tab's sign-in) changes the
  // principal the shell is keyed by and dismisses an open confirmation; the same principal keeps it.
  assert.equal(api.principal(ROOT), "demo-root:root");
  assert.equal(api.principal(VIEWER), "demo-viewer:viewer");
  assert.equal(api.principal({...ADMIN, user: {username: "demo-admin", role: "viewer"}}), "demo-admin:viewer");
  for (const s of [null, api.signedOut(), {state: "setup", user: null, can: NONE, password_policy: POLICY}]) {
    assert.equal(api.principal(s), "");
  }
  api.setAuth(ROOT);
  const kept = ask({title: "keep"});
  api.setAuth({...ROOT, user: {...ROOT.user}});
  assert.equal(Dialogs.get()?.title, "keep", "a re-read of the same principal dismissed the dialog");
  api.setAuth(VIEWER);
  assert.equal(await kept, false, "an identity switch kept the previous principal's dialog");
  assert.equal(Dialogs.get(), null);
  const demoted = ask({title: "demoted"});
  api.setAuth({...VIEWER, user: {username: "demo-viewer", role: "admin"}});
  assert.equal(await demoted, false, "a role change kept the dialog");

  for (const {options} of requests) {
    assert.equal(options.credentials, "same-origin");
    assert.equal(new Headers(options.headers).has("Authorization"), false);
  }
  console.log("UI session checks passed");
}
check().catch(e => { console.error(e); process.exitCode = 1; });
