#!/usr/bin/env bash
# Env: CODEX_LOCK = path to codex-rs Cargo.lock (required).
# Every third-party crate version in our Cargo.lock must also exist in codex-rs Cargo.lock.
set -euo pipefail
CODEX_LOCK=${CODEX_LOCK:?set to codex-rs Cargo.lock}
python3 - "$(dirname "$0")/../Cargo.lock" "$CODEX_LOCK" <<'PY'
import re, sys
def lock(p):
    d, git, cur, ver = {}, {}, None, None
    for l in open(p):
        m = re.match(r'name = "(.*)"', l)
        if m: cur, ver = m.group(1), None; continue
        m = re.match(r'version = "(.*)"', l)
        if m and cur: d.setdefault(cur, set()).add(m.group(1)); ver = m.group(1); continue
        m = re.match(r'source = "(git\+.*)"', l)
        if m and cur and ver: git[(cur, ver)] = m.group(1)
    return d, git
(a, ga), (b, gb) = lock(sys.argv[1]), lock(sys.argv[2])
# Usage-log storage stack (crates/usage): not on the network path, cannot affect TLS/h2/WS
# fingerprints. sqlite-wasm-rs and rsqlite-vfs are wasm32-only (never compiled on native
# targets; no longer in the lock since rusqlite 0.41).
ALLOW = {"rusqlite", "fallible-iterator", "fallible-streaming-iterator", "rsqlite-vfs", "sqlite-wasm-rs",
# Management password hashing (crates/server users.rs): pure Rust, no network code. Its
# other dependencies (blake2, base64ct, rand_core) already match codex-rs.
         "argon2", "password-hash"}
# Security updates ahead of codex-rs, pinned to the exact version so any other drift still fails.
# Drop an entry once codex-rs ships the same (or a newer) version.
SECURITY = {
    # rusqlite 0.41 (RUSTSEC-2026-0459 fix; codex-rs 0.169.0 ships the same libsqlite3-sys 0.39.1)
    # needs hashlink 0.12.
    "hashlink": "0.12.2",
    # RUSTSEC-2026-0391/0398/0403/0410 and the zstd-safe unsound notices (codex-rs 0.177.3
    # ships zstd-sys 2.2.0+zstd.1.6.0, while zstd/zstd-safe 0.13.4/7.4.0 stay ahead of 0.13.3/7.2.4).
    "zstd": "0.13.4", "zstd-safe": "7.4.0",
    # RUSTSEC-2026-0486; dev-dependency only (tempfile), not in the shipped binary.
    "rustix": "1.1.6",
}
def extra(k, v):
    return v - b.get(k, set()) - ({SECURITY[k]} if k in SECURITY else set())
bad = {k: extra(k, v) for k, v in a.items()
       if not k.startswith("ciallopa") and k not in ALLOW and extra(k, v)}
allowed = {k: sorted(a[k]) for k in sorted(ALLOW) if k in a}
print("allowed (non-network):", allowed)
ahead = {k: v for k, v in sorted(SECURITY.items()) if v in a.get(k, set()) and v not in b.get(k, set())}
print("security ahead of codex-rs:", ahead or "none")
for k in ["reqwest", "rustls", "hyper", "h2", "hyper-rustls", "aws-lc-rs", "tokio", "tokio-tungstenite", "tungstenite"]:
    print(f"{k:18} {sorted(a.get(k, []))}")
# Git-patched crates (the tungstenite forks) must come from the same rev: the version string
# alone does not change when the fork moves.
git_bad = {f"{k} {v}": (src, gb.get((k, v))) for (k, v), src in sorted(ga.items())
           if gb.get((k, v)) != src}
for (k, v), src in sorted(ga.items()):
    print(f"git {k} {v}: {src.rsplit('#', 1)[-1][:12]}")
print("drift:", bad or "none")
print("git source drift:", git_bad or "none")
sys.exit(1 if bad or git_bad else 0)
PY
