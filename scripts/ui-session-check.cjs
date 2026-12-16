#!/usr/bin/env node
// Exercise the shipped API client with blocked storage and out-of-order responses.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const requests = [];
const context = {
  preact: {}, preactHooks: {}, htm: {bind() {}},
  location: {href: "http://localhost/ui"}, setInterval() {},
  get localStorage() { throw Error("storage disabled"); },
  addEventListener() {},
  fetch(url, options) {
    return new Promise(resolve => requests.push({url, options, reply: (status, body) =>
      resolve(Response.json(body, {status}))}));
  },
};
const source = fs.readFileSync(path.join(__dirname, "../crates/server/src/ui/js/core.js"), "utf8");
const api = vm.runInNewContext(source + "\nApi", context);

async function check() {
  const probe = api.probe();
  assert.equal(requests[0].url, "/admin/v1/session");
  requests[0].reply(200, {authenticated: false});
  await probe;
  assert.equal(api.auth.get(), false);

  api.setAuth(true, "", true);
  const old = api.get("/usage/v1/summary", {background: true});
  assert.equal(requests[1].options.headers["X-Ciallopa-Background"], "1");
  api.setAuth(false, "", true);
  api.setAuth(true, "", true);
  requests[1].reply(401, {});
  await assert.rejects(old, {status: 401});
  assert.equal(api.auth.get(), true, "a late 401 signed out a new session");

  const write = api.send("POST", "/admin/v1/config/validate", {}, {background: true});
  assert.equal(requests[2].options.headers["Content-Type"], "application/json");
  assert.equal(requests[2].options.headers["X-Ciallopa-Background"], undefined);
  requests[2].reply(200, {ok: true});
  await write;

  const current = api.get("/admin/v1/meta");
  assert.equal(requests[3].options.headers["X-Ciallopa-Background"], undefined);
  requests[3].reply(401, {});
  await assert.rejects(current, {status: 401});
  assert.equal(api.auth.get(), false);
  for (const {options} of requests) {
    assert.equal(options.credentials, "same-origin");
    assert.equal(new Headers(options.headers).has("Authorization"), false);
  }
  console.log("UI session checks passed");
}
check().catch(e => { console.error(e); process.exitCode = 1; });
