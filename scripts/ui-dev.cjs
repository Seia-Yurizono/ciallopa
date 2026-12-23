#!/usr/bin/env node
// UI dev server, no dependencies: node scripts/ui-dev.cjs [port=8398] [backend=http://127.0.0.1:8399]
// Serves the management page assembled from disk on every request (the include_str!("ui/…") lines of
// crates/server/src/ui.rs are the manifest; same CSP and security headers), and proxies /usage/*,
// /admin/*, /ui/logo.png, /favicon.ico and /healthz to a running ciallopa (e.g. `cargo run -p ciallopa --example
// ui_demo`). Editing ui/** needs no Rust build.
const fs = require('node:fs');
const http = require('node:http');
const path = require('node:path');
const crypto = require('node:crypto');

const SRC = path.join(__dirname, '../crates/server/src');
const port = Number(process.argv[2] || 8398);
const backend = new URL(process.argv[3] || 'http://127.0.0.1:8399');
const PAGES = new Set(['/ui', '/ui/requests', '/ui/accounts', '/ui/keys', '/ui/users', '/ui/settings', '/ui/system']);
const PROXIED = /^\/(usage|admin)\/|^\/(ui\/logo\.png|favicon\.ico|healthz)$/;

function assemble() {
  const manifest = fs.readFileSync(path.join(SRC, 'ui.rs'), 'utf8').split('#[cfg(test)]', 1)[0];
  const files = [...manifest.matchAll(/include_str!\("(ui\/[^"]+)"\)/g)].map(m => m[1]);
  const read = rel => fs.readFileSync(path.join(SRC, rel), 'utf8');
  const of = ext => files.filter(f => f.endsWith(ext)).map(read).join('');
  const css = of('.css'), js = of('.js');
  return read(files.find(f => f.endsWith('.html'))).replace('/*@css*/', () => css).replace('/*@js*/', () => js);
}

// Same policy as ui::csp_for: exactly the page's inline <script> and <style>, by SHA-256.
function cspFor(html) {
  const hash = tag => [...html.matchAll(new RegExp(`<${tag}>([\\s\\S]*?)</${tag}>`, 'g'))]
    .map(m => `'sha256-${crypto.createHash('sha256').update(m[1], 'utf8').digest('base64')}'`).join(' ');
  return `default-src 'none'; script-src ${hash('script')}; style-src ${hash('style')}; connect-src 'self'; ` +
    `img-src 'self' data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'`;
}

function servePage(res) {
  let html;
  try {
    html = assemble();
  } catch (e) {
    res.writeHead(500, {'content-type': 'text/plain; charset=utf-8'});
    res.end('assemble failed: ' + e.message);
    return;
  }
  res.writeHead(200, {
    'content-type': 'text/html; charset=utf-8',
    'content-security-policy': cspFor(html),
    'x-content-type-options': 'nosniff',
    'referrer-policy': 'no-referrer',
    'x-frame-options': 'DENY',
    'cache-control': 'no-store, no-transform',
  });
  res.end(html);
}

function proxy(req, res) {
  const headers = Object.assign({}, req.headers, {host: backend.host});
  const up = http.request({hostname: backend.hostname, port: backend.port || 80, path: req.url, method: req.method, headers}, r => {
    res.writeHead(r.statusCode || 502, r.headers);
    r.pipe(res);
  });
  up.on('error', e => {
    if (!res.headersSent) res.writeHead(502, {'content-type': 'application/json'});
    res.end(JSON.stringify({error: {type: 'dev_proxy', message: 'backend ' + backend.origin + ': ' + e.message}}));
  });
  req.pipe(up);
}

if (process.argv[2] === '--print') {
  process.stdout.write(assemble());
} else http.createServer((req, res) => {
  const p = new URL(req.url, 'http://x').pathname.replace(/\/+$/, '') || '/';
  if (p === '/') {
    res.writeHead(307, {location: '/ui'});
    res.end();
  } else if (PAGES.has(p) && (req.method === 'GET' || req.method === 'HEAD')) servePage(res);
  else if (PROXIED.test(p)) proxy(req, res);
  else {
    res.writeHead(404, {'content-type': 'text/plain'});
    res.end('not found');
  }
}).listen(port, '127.0.0.1', () => {
  console.log(`ui dev server on http://127.0.0.1:${port}/ui (backend ${backend.origin})`);
});
