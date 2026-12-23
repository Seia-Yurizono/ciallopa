# Development checks

Choose checks by the behavior being changed. Keep the edit/run loop small, then run the
shared checks once when the change is ready. A passing check only needs repeating after a
relevant edit, failure or new concern. Automated tests use synthetic data and local mocks.

## While editing

```sh
# A changed crate; substitute ciallopa-routing, ciallopa-forward, etc.
cargo test --locked -p ciallopa-usage

# A forwarding behavior; omit the final filter to run the integration file.
cargo test --locked -p ciallopa --test it forward::sse::sse_observation_on_client_disconnect

# `ciallopa doctor`: unit tests plus the binary against a temp data dir and a local mock upstream
# (asserts no file changes, no credentials upstream, no secrets in the output).
cargo test --locked -p ciallopa --lib doctor::
cargo test --locked -p ciallopa --test it doctor::

# Embedded assets and content security policy
cargo test --locked -p ciallopa --lib ui

# UI user flows in headless Chromium against the synthetic demo.
cargo build --locked -p ciallopa --example ui_demo
uv run --no-project --with playwright==1.65.2 python scripts/ui-browser-check.py

# Edit the UI against the demo backend without rebuilding Rust (see crates/server/src/ui/README.md):
# start the demo, then serve the page from disk with the same CSP and proxy the APIs to it.
cargo run --locked -p ciallopa --example ui_demo -- 127.0.0.1:8399
node scripts/ui-dev.cjs 8398 http://127.0.0.1:8399
```

Check the Chinese UI in both themes at desktop and phone widths. Watch for console
errors, CSP violations and horizontal scrolling. The demo uses its own data directory.

For a public `core` contract, include its consumers. For a fix, start with a regression
that exercises the failing behavior, then run the affected crate or integration target.
Documentation-only edits need link/content review, not a local Rust rebuild.

Reset-card recovery and request-frequency checks:

```sh
cargo test --locked -p ciallopa --test it auto_reset::
cargo test --locked -p ciallopa --test it reset_credits::
cargo test --locked -p ciallopa --lib auto_reset::tests
cargo test --locked -p ciallopa --lib refresh_sched::tests
cargo test --locked -p ciallopa-usage reset::tests
```

The reset fixtures use the same account IDs in the router and database. The loopback upstream records
request ids and actual reset side effects separately, can lose a response after committing
a reset, and can produce real disconnects/timeouts. Unix process tests launch the compiled
server, exercise SIGTERM flush, then restart it against the same database and upstream
receipt store. The longest successful restart scenario takes about 80 seconds because it
keeps the production startup delay and the persisted 60-second retry interval. Frequency
assertions cover fresh-cache reads, retry spacing and limits across restarts, protected live pending requests, quota-refresh
throttling after failure, and configured refresh intervals without catch-up bursts. These
checks use synthetic credentials and never need a provider account.
Run `cargo test --locked -p ciallopa --test it v24_alias_upgrade` for the v24 → v25
upgrade. The fixtures cover pending receipts, quota history, summaries, checkpoint rollback,
and the live router's share across two server processes.

`history::tests::*attributed_once_per_window_across_reopen` exercises real SQLite writes and
the history classifier for manual/automatic consumption, simultaneous or staged reset-time
and percent updates, and independent primary/secondary attribution across reopen. Later drops
must not reuse the latest receipt or fall back to an older success; a new consumption can
explain a new reset. All four cases fail on the pre-fix implementation with four card events
instead of two card events and two limit changes. Additional history tests inject a cycle-write
failure to check atomic rollback and purge history to check that receipts stay used.

### Faults we can reproduce locally

The forwarding tests start a loopback upstream with synthetic credentials.

| Fault or boundary | Reproduction | What it establishes |
| --- | --- | --- |
| 429/503 and exhausted retries | `cargo test --locked -p ciallopa --test it forward::retry` | Gateway retry and failover behavior against the local upstream. |
| SSE EOF, missing terminal event, silence, client cancellation | `crates/server/tests/it/forward.rs`; for example `cargo test --locked -p ciallopa --test it forward::sse::idle_timeout_aborts_stream` | Forwarded result, failure classification and released request slots. |
| WS abrupt upstream close, preparation cancellation and blocked writes | Forwarding integration tests and focused socket probes described in [PERFORMANCE.md](PERFORMANCE.md) | Close/error behavior and bounded cancellation at the tested boundary; not cancellation of every possible blocked operation. |
| Process drain and forced shutdown with active SSE/WS | `compose-smoke.py` | Owned container signals, client results, final SQLite records and restart visibility. |

[RECOVERY.md](RECOVERY.md) records past Codex and Caddy experiments. The current tests
cover gateway behavior. Client tool execution and proxy reloads need separate measurements.

## Before merging

The [checks workflow](../.github/workflows/checks.yml) runs on pushes to `main` (and pull
requests). The [release workflow](../.github/workflows/release.yml) calls it again for the tag,
in parallel with packaging; only publication waits for it. Two parallel Ubuntu jobs use the
pinned toolchain and Cargo cache:

```sh
# lint
cargo fmt --all --check
python3 scripts/release-version.py --check
python3 scripts/ghcr-cleanup-test.py
cargo clippy --workspace --all-targets --locked -- -D warnings
# Pull requests skip the slow real-restart case. Main and releases use --profile ci.
cargo nextest run --workspace --all-targets --locked --profile pr
```

All server integration tests are modules of one binary, `crates/server/tests/it/`, so they
link once; run one module with `cargo test -p ciallopa --test it forward::`. A push to `main`
also builds the musl release binaries once per architecture, so the next tag's packaging
restores a warm cache instead of compiling every dependency.

Forwarding tests live in `it/forward/` (admission, cookies, gzip, images, models, retry,
shutdown, SSE, usage, WS) with shared fixtures in `forward/scaffold.rs`; `it/support.rs`
holds the fixed account store, recording router and app factory. Decision variants
(attempt policy, prelude/body end, event classification, Tracker finalization, cooldowns)
are pure table tests next to the code; the e2e tests keep one case per behaviour family to
prove the wiring.

`UpstreamOpts::time_unit` (serde-skipped, exactly one second in production, not settable
from TOML or the API) scales preparation/header/idle limits, retry waits, body-budget waits,
cooldown holds and shutdown flush bounds. The test factory uses 100 ms per configured
second, so timeout tests do not wait out real seconds. A few waits stay physical on purpose:
silence diagnostics and the process-level signal test.

The test job also installs Playwright and Chromium and runs the [browser checks](#browser-user-flows).
Capacity measurements and release packaging run separately.

### Responses gzip regressions

Use synthetic upstreams for gzip changes; no provider account is needed:

```sh
cargo test --locked -p ciallopa-forward response_body
cargo test --locked -p ciallopa --test it forward::gzip
```

The stream fixture must flush an output event while withholding the gzip trailer, and the
client must receive the event before the trailer is released. Include input/SSE/UTF-8
boundaries split across chunks, concatenated members, CRC/length failures, truncated trailers,
trailing garbage and original socket read errors. Keep decode faults distinct from network
faults, and cover both bootstrap and already-committed output. Completion followed by a late
trailer failure must retain the delivered business result rather than append another error.

Check gzip HTTP errors as well as successful SSE and JSON: decoding must precede quota,
overload and credential-error handling, while existing limits apply to decoded bytes.
Capture request headers to verify exact Responses scope, identity rollback, request-scoped
hot-reload behavior and preserved zstd upload bytes; compact, models, Images, passthrough,
OAuth and WS must retain their existing encoding behavior. Include cancellation, force,
idle timeouts and a high-expansion payload to check slot release and bounded buffering.

The existing transport checks below still apply when exposing the already-used gzip backend
as an explicit forwarding dependency. A local mock establishes these contracts, not that a
real upstream chooses gzip, flushes promptly or saves a particular amount of bandwidth.

## Checks triggered by the change

| Change | Additional evidence |
| --- | --- |
| UI queries, interactions or layout | Run `ui-browser-check.py` (below). Look at the affected flow in a browser at desktop and narrow widths, plus empty/error states when relevant; add a browser check when the flow is one users depend on. |
| Forwarding, retries or stream lifecycle | Local mock integration tests for the changed behavior. Use the real CLI against a local mock when client interpretation or compatibility is in question. |
| Usage queries, recording or admission | Run the relevant benchmark only if the change could affect cost or resource use; compare against the same workload and machine. |
| Upstream transport dependencies or client construction | Run lock comparison and wire fingerprint checks; see below. |
| Packaging or a release | Use the release workflow's manual dry run for deb/systemd and Docker smoke. A version tag also publishes the artifacts. |

For the shipped Compose configuration and recovery path, use an already built local image
on a local Linux Docker host (Python 3.12+, Compose v2, non-root user with Docker access):

```sh
python3 scripts/compose-smoke.py ciallopa:smoke
# Optional: both images must already be local; the runner does not pull or retag them.
python3 scripts/compose-smoke.py ciallopa:smoke --upgrade-from ghcr.io/seia-yurizono/ciallopa:0.8.4
```

The manual release dry run accepts the same optional check as a tag of this repository's
package: `gh workflow run release.yml --ref main -f upgrade_from=0.8.4`. The workflow pulls
that existing tag before invoking the runner. An empty input checks candidate recreation;
manual runs never publish an image or a release.

The runner copies the real Compose file, changing only its image, user and published port.
It checks missing bind directories, initialization, private ownership, a settings write and
one forwarded SSE request with a fake account. It then recreates the container, stops it for
an image/config/data archive, and restores into empty bind directories using `docker image
load` and the saved image ID, without pulling. Its local HTTP proxy serves only the fixture
and rejects other destinations. Periodic reset-credit reads are disabled. The runner removes
only its own Compose project and retains its private evidence directory. With `--upgrade-from`, init, settings and the fixture request run
on the old image before recreation switches to the candidate; the evidence records both exact
image IDs and version/revision labels, and recovery uses the candidate image ID. Check the
actual schema versions when testing a migration. The candidate then runs active SSE+WS normal drain and Force
scenarios through the real Compose stop path. The mock holds both streams behind a barrier;
the runner waits for the drain log before releasing completion or sending the second signal.
With a 60-second batch interval, it checks the stopped database before restarting and reading
the same rows through the API. It also checks close codes, upstream cancellation, bounded exit
and zero active requests. This is a deployment check, not a per-PR Rust test.
The existing Docker smoke still covers first-run errors and refusing to
overwrite a config; the two runners exercise different user flows.

### Transport compatibility

For transport changes:

```sh
CODEX_LOCK=/path/to/codex-rs/Cargo.lock scripts/lock-check.sh
scripts/fp-check.sh
```

`lock-check.sh` fails when a third-party crate version is missing from the codex-rs lock
(apart from the listed security pins), and when a git-patched crate (the tungstenite forks)
resolves to a different rev than codex-rs uses.

`fp-check.sh` needs its documented reference tools and permission to temporarily modify
`/etc/hosts`. It requires both HTTP and WS captures, starts one owned capture server, and
removes only its uniquely marked hosts entry on exit. Existing `chatgpt.com` mappings are
refused; use a prepared isolated environment. Unrelated hosts edits are retained, although
the file lock only coordinates writers that also use it. Evidence stays in the printed
private temporary directory. Do not run overlapping capture servers on ports 443/9998.

When changing the helper, `python3 scripts/fp-check-test.py` checks the actual capture
judgement, hosts edits on a temporary fixture, and cleanup of an owned fake server while
another process stays alive. It uses no sudo, live hosts file, network or Rust build.
This is an opt-in tool regression, not a replacement for a real wire capture.

The transport dependency reference remains fixed separately from the client probe version.
Check the actual enabled package/feature graph; do not widen an allowlist to conceal drift.
Unrelated application edits do not require repeating wire fingerprint checks.

## Useful regressions

Prefer a small fixture with independently chosen expected results. Exercise public
behavior through the actual implementation; do not reproduce its formula, query or
state machine in the test to calculate the answer.

- Forwarding: a silent upstream, a bounded failed response, retry budget exhaustion,
  legitimate long generation, and downstream cancellation. Assert whether another
  attempt starts and what the client receives, rather than every internal transition.
- Usage: a mixed fixture with success, HTTP 200 stream failure, cancellation, incomplete
  output, prewarm and missing measurements. Preserve the documented distinction between
  unknown values and zero; verify weighted totals rather than averages of row averages.
- Queries: compare selected IDs, totals and the requested time window. Include multiple
  records in one millisecond and a record arriving between pages. A fixed timestamp
  cutoff with offset paging alone does not freeze late-finishing requests.
- UI: exercise the actual query/loading functions with controlled deferred responses.
  Cover changed filters, pagination and stale replies; use the browser for interaction
  and rendering that a minimal DOM stub cannot establish.
- Rules with a large input space (classification thresholds, normalization, merging): add
  generated cases checked against the documented rule rather than a few hand-picked
  rows. `classify.rs` checks `invariants::*` this way with a fixed seed and no extra crate,
  whole-tenth percentages so the expected drop is exact, and the transition printed on failure.
  These characterize the pure classifier with supplied evidence; they do not establish that
  a local receipt was matched correctly or used only once. Those are database history behaviors.

A check is only evidence if it can fail. When adding one for a fix, revert the fix (or
reintroduce the defect) once and confirm the new check fails for the stated reason; when a
check passes immediately on a broken build, fix the check before relying on it. For
example, removing v0.5.4's same-window small-dip guard fails `small_dip_in_the_same_window_is_nothing`,
`one_card_makes_one_cycle_boundary` and the five-point invariant; changing its `>=` to `>` or
counting near-zero dips without a moved reset fails only the invariant.

For manual checks, start the synthetic UI example.

```sh
cargo run --locked -p ciallopa --example ui_demo -- 127.0.0.1:8399
```

The demo creates a unique temporary directory by default and prints its location. An optional
second argument selects a directory that must not already exist. It uses generated local data
and prints its synthetic management users and passwords (`demo-root`, `demo-admin`,
`demo-viewer`); `UI_DEMO_UNCLAIMED=1` seeds none, so `/ui` shows the setup form. Do not use
production credentials or accounts. Stop only the process you created.

### Browser user flows

`scripts/ui-browser-check.py` starts `ui_demo` on loopback with a fresh data directory.
It signs in as the demo's synthetic users (`demo-root`, `demo-admin`, `demo-viewer`, passwords in
the script) and checks the setup form (on a second demo started with `UI_DEMO_UNCLAIMED=1`),
login, change password, generated secrets, the user list per role, a demotion while a page is
open, a viewer's read-only pages, legacy redirects, CSP, names containing markup, overview
drill-down, time ranges, request search and details, multi-model filters, chart failures,
subscriptions, API key shares and allowlists, settings, the system page, and layout at phone and
desktop widths (including phone figure grids and grouped details, overlay shifts under classic
scrollbars and the scroll position when regrouping the overview). Checks that change users,
roles or passwords use throwaway users and restore what they change, because all checks share
one demo; failed sign-ins stay well below the login limit.

Install Chromium once with
`uv run --no-project --with playwright==1.65.2 playwright install --only-shell chromium`.
Use the command under [While editing](#while-editing), optionally with `--check request-search`
or `--evidence DIR` for logs, results and failure screenshots in a new directory.
After changing a check, run `--self-test` to confirm the injected faults fail for the expected
reasons. Coverage is limited to this browser and the demo data.

Use a channel or notification to establish that a mock has reached the intended phase.
Use a generous timeout as a watchdog, not a tight wall-clock speed assertion. Wait for
the result or use the recorder's flush barrier instead of a fixed sleep. Keep one deadline
around polling; nested retry loops can turn a simple regression into a long hang. Existing
tests need not be rewritten wholesale when only one helper or behavior changes.

## Performance observations

Use [PERFORMANCE.md](PERFORMANCE.md) for disposable SQLite fixtures and workload selection.
For a migration check, use a consistent copy of a synthetic v24 database. The release
`usage_bench open DB` command opens and migrates it, and `usage_bench check DB` reports
integrity and row count. The server startup tests above separately verify account resolution.
Record the build, workload, storage medium, peak memory, failures and repeat count.
