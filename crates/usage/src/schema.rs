use crate::UsageError;
use rusqlite::{Connection, OpenFlags};
use std::path::Path;

/// Schema version this binary migrates to (`PRAGMA user_version`).
pub const SCHEMA_VERSION: i64 = 27;

pub(crate) const LATEST: &str = r#"
CREATE TABLE IF NOT EXISTS labels(
  id   INTEGER PRIMARY KEY,
  name TEXT NOT NULL UNIQUE
);
CREATE TABLE IF NOT EXISTS requests(
  id            INTEGER PRIMARY KEY,   -- request id = start_ms << 20 | seq (time-ordered)
  account       INTEGER,               -- labels.id
  first_account INTEGER,               -- labels.id, only when failover changed the account
  model         INTEGER,               -- labels.id
  effort        INTEGER,               -- labels.id
  transport     INTEGER NOT NULL,      -- 1 sse, 2 ws, 3 http
  endpoint      INTEGER,               -- labels.id
  status        INTEGER NOT NULL,
  error         INTEGER,               -- labels.id (NULL = ok)
  retries       INTEGER NOT NULL,
  switches      INTEGER NOT NULL,
  ttft_ms       INTEGER,
  duration_ms   INTEGER NOT NULL,
  in_tok        INTEGER,
  out_tok       INTEGER,
  cached_tok    INTEGER,
  reasoning_tok INTEGER,
  key           INTEGER,               -- labels.id of the client key *label* (never the key)
  instance      INTEGER,               -- labels.id of instance_id
  plan          INTEGER,               -- labels.id, x-codex-plan-type
  p_pct         REAL,                  -- x-codex-primary-used-percent seen on this response
  p_reset       INTEGER,               -- unix s
  s_pct         REAL,
  s_reset       INTEGER,
  tier          INTEGER,               -- labels.id, service_tier
  cw_tok        INTEGER,               -- cache_write_tokens (part of in_tok)
  thread        INTEGER,               -- threads.id, Codex thread id
  turn          TEXT,                  -- Codex turn id
  req_tier      INTEGER,               -- labels.id, requested service_tier
  resp_model    INTEGER,               -- labels.id, response.model
  resp_effort   INTEGER,               -- labels.id, response.reasoning.effort
  incomplete    INTEGER,               -- labels.id, response.incomplete reason (NULL = not incomplete)
  err_source    INTEGER,               -- labels.id: client | local | network | upstream | stream
  up_status     INTEGER,               -- last upstream HTTP status (may differ from status)
  attempt_at_ms INTEGER,
  outcome INTEGER NOT NULL DEFAULT 0, cause INTEGER,
  img_in INTEGER, img_cached INTEGER, img_out INTEGER,
  img_state INTEGER NOT NULL DEFAULT 0
);
-- v13: session view (`thread` filter); partial, so rows without a thread cost nothing.
CREATE INDEX IF NOT EXISTS requests_thread ON requests(thread) WHERE thread IS NOT NULL;
-- id is the rowid alias, already carried by this index (including NULL accounts).
CREATE INDEX IF NOT EXISTS requests_account ON requests(account);
-- Quota snapshots, one row only when an account's values change. id = observing request id.
CREATE TABLE IF NOT EXISTS quota_obs(
  id       INTEGER PRIMARY KEY,
  account  INTEGER NOT NULL,
  instance INTEGER,
  plan     INTEGER,
  p_pct    REAL, p_reset INTEGER, p_win INTEGER,
  s_pct    REAL, s_reset INTEGER, s_win INTEGER, cards INTEGER,
  -- v19: purchased credits (点数). cr_flags bits: 1 has_credits, 2 unlimited,
  -- 4 overage_limit_reached, 8 spend_control_reached. NULL = never reported.
  cr_flags INTEGER, cr_balance REAL,
  attempt_at_ms INTEGER                -- upstream request/turn or management query start (unix ms)
);
CREATE INDEX IF NOT EXISTS quota_obs_account ON quota_obs(account, id);
-- v4: failed requests only (id = requests.id); body redacted + capped at 16 KiB.
CREATE TABLE IF NOT EXISTS error_detail(
  id        INTEGER PRIMARY KEY,
  message   TEXT,
  body      TEXT,
  body_len  INTEGER NOT NULL,
  truncated INTEGER NOT NULL,
  headers   TEXT NOT NULL,           -- JSON object
  up_req_id TEXT,                    -- upstream x-request-id / cf-ray
  attempts  TEXT                     -- JSON attempt chain (failed or switched requests only)
);
-- v6: manual reset-credit (重置卡) consume attempts. status: pending | done | failed.
-- A `pending` row (timeout / 5xx: outcome unknown) is retried with the same redeem_request_id.
CREATE TABLE IF NOT EXISTS reset_consume(
  id                INTEGER PRIMARY KEY AUTOINCREMENT,
  account           TEXT NOT NULL,
  credit_id         TEXT,
  credit_expires_ms INTEGER,
  redeem_request_id TEXT NOT NULL,
  key               TEXT,               -- client key label (never the key)
  instance          TEXT,
  started_ms        INTEGER NOT NULL,
  finished_ms       INTEGER,
  status            TEXT NOT NULL,
  http_status       INTEGER,
  code              TEXT,               -- reset | nothing_to_reset | no_credit | already_redeemed
  windows_reset     INTEGER,
  error             TEXT,
  -- v21: first attributed observation per window. Kept with the receipt even after
  -- observation/event retention; NULL for old receipts (no guessed historical links).
  p_reset_obs_id    INTEGER,
  s_reset_obs_id    INTEGER
);
CREATE INDEX IF NOT EXISTS reset_consume_account ON reset_consume(account, id);
-- v8: small key/value state (e.g. learned client fingerprint).
CREATE TABLE IF NOT EXISTS kv(
  k TEXT PRIMARY KEY,
  v TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS request_obs(
  id INTEGER PRIMARY KEY,
  prep_ms INTEGER, cred_ms INTEGER, hold_ms INTEGER,
  headers_at_ms INTEGER, send_to_headers_ms INTEGER,
  response_id TEXT, up_req_id TEXT, down_incomplete INTEGER
);

CREATE TABLE IF NOT EXISTS hourly_rollup(
  hour_ms INTEGER NOT NULL, account INTEGER NOT NULL, model INTEGER NOT NULL,
  key INTEGER NOT NULL, instance INTEGER NOT NULL, tier INTEGER NOT NULL, prewarm INTEGER NOT NULL,
  req_count INTEGER NOT NULL, err_count INTEGER NOT NULL, fail_count INTEGER NOT NULL,
  cancel_count INTEGER NOT NULL, incomplete_count INTEGER NOT NULL, unknown_count INTEGER NOT NULL,
  upstream_fail_count INTEGER NOT NULL, retried_count INTEGER NOT NULL, switched_count INTEGER NOT NULL,
  downgraded_count INTEGER NOT NULL, no_usage_count INTEGER NOT NULL, usage_samples INTEGER NOT NULL,
  cache_samples INTEGER NOT NULL, tps_samples INTEGER NOT NULL, key_cap_count INTEGER NOT NULL,
  fc_quota INTEGER NOT NULL, fc_rate_limit INTEGER NOT NULL, fc_request INTEGER NOT NULL,
  fc_upstream INTEGER NOT NULL, fc_network INTEGER NOT NULL, fc_stream INTEGER NOT NULL,
  fc_local INTEGER NOT NULL, fc_other INTEGER NOT NULL,
  in_tok INTEGER NOT NULL, out_tok INTEGER NOT NULL, cached_tok INTEGER NOT NULL,
  reasoning_tok INTEGER NOT NULL, cw_tok INTEGER NOT NULL, cache_input_tok INTEGER NOT NULL,
  gen_ms INTEGER NOT NULL, gen_out INTEGER NOT NULL, stream_gen_ms INTEGER NOT NULL, stream_gen_out INTEGER NOT NULL,
  cache_read INTEGER NOT NULL, fresh INTEGER NOT NULL, credit_fresh INTEGER NOT NULL,
  prewarm_count INTEGER NOT NULL, raw_pricing INTEGER NOT NULL,
  max_input INTEGER NOT NULL, last_id INTEGER NOT NULL,
  ttft_hist BLOB NOT NULL, stream_ttft_hist BLOB NOT NULL, dur_hist BLOB NOT NULL,
  img_in INTEGER NOT NULL DEFAULT 0, img_cached INTEGER NOT NULL DEFAULT 0,
  img_out INTEGER NOT NULL DEFAULT 0,
  price_model INTEGER NOT NULL DEFAULT 0, -- labels.id, 0 uses the requested model
  img_state INTEGER NOT NULL DEFAULT 0,
  rescued_count INTEGER NOT NULL DEFAULT 0, unrescued_count INTEGER NOT NULL DEFAULT 0,
  reconnect_count INTEGER NOT NULL DEFAULT 0, content_filter_count INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY(hour_ms, account, model, key, instance, tier, prewarm, price_model, img_state)
) WITHOUT ROWID;

-- One send-time bound per ingress hour and account, independent of model/key cardinality.
CREATE TABLE IF NOT EXISTS hourly_send(
  hour_ms INTEGER NOT NULL, account INTEGER NOT NULL, max_sent_ms INTEGER NOT NULL,
  PRIMARY KEY(account,hour_ms)
) WITHOUT ROWID;
-- Seek the retained prefix for counts and purge without scanning every account.
CREATE INDEX IF NOT EXISTS hourly_send_hour ON hourly_send(hour_ms);

-- Small covering projection of hourly_rollup for the newest-N selector.
CREATE TABLE IF NOT EXISTS hourly_scope(
  hour_ms INTEGER NOT NULL, model INTEGER NOT NULL, key INTEGER NOT NULL, instance INTEGER NOT NULL,
  rows INTEGER NOT NULL, last_id INTEGER NOT NULL,
  PRIMARY KEY(hour_ms,model,key,instance)
) WITHOUT ROWID;

-- Readers see a revision and the corresponding rows in one SQLite snapshot.
CREATE TABLE IF NOT EXISTS cycle_revision(
  account INTEGER PRIMARY KEY, last_id INTEGER NOT NULL, generation INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS quota_reset_events (
  id          INTEGER PRIMARY KEY AUTOINCREMENT,
  account     INTEGER NOT NULL,
  window      TEXT NOT NULL,
  kind        TEXT NOT NULL,
  at_ms       INTEGER NOT NULL,
  obs_id      INTEGER NOT NULL,
  prev_pct    REAL,
  next_pct    REAL,
  prev_reset  INTEGER,
  next_reset  INTEGER,
  prev_cards  INTEGER,
  next_cards  INTEGER,
  card_source TEXT,
  cycle_id    INTEGER,
  UNIQUE(account, window, obs_id)
);
CREATE INDEX IF NOT EXISTS quota_reset_events_acct ON quota_reset_events(account, at_ms);
CREATE TABLE IF NOT EXISTS quota_cycle_estimates (
  id                INTEGER PRIMARY KEY AUTOINCREMENT,
  account           INTEGER NOT NULL,
  window            TEXT NOT NULL,
  started_ms        INTEGER NOT NULL,
  ended_ms          INTEGER NOT NULL,
  ended_obs_id      INTEGER NOT NULL,
  cycle_reset_at    INTEGER,
  close_kind        TEXT NOT NULL,
  capacity_credits  REAL,
  capacity_lo       REAL,
  capacity_hi       REAL,
  delta_pct         REAL,
  credits_used      REAL,
  api_cost_usd      REAL,
  requests          INTEGER,
  snapshots         INTEGER,
  coverage_gap      INTEGER NOT NULL DEFAULT 0,
  confidence        TEXT NOT NULL,
  card_source       TEXT,
  -- v19: purchased credits (点数) and API price of requests served while the window was full;
  -- NULL on cycles closed before v19 (their credits_used may include them). Since v20
  -- api_cost_usd is the price of the included requests only (v19 rows: minus over_api_usd).
  over_credits      REAL,
  over_api_usd      REAL,
  UNIQUE(account, window, ended_obs_id)
);
CREATE INDEX IF NOT EXISTS quota_cycle_estimates_acct ON quota_cycle_estimates(account, ended_ms);
CREATE TABLE IF NOT EXISTS threads(id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE);
"#;

fn pragmas(c: &Connection) -> rusqlite::Result<()> {
    c.busy_timeout(std::time::Duration::from_secs(5))?;
    c.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA temp_store=MEMORY;")
}

pub(crate) fn migrate(c: &mut Connection) -> Result<(), UsageError> {
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let version: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
    match version {
        SCHEMA_VERSION => return Ok(()),
        0 => {}
        24 => {
            tx.execute_batch(
                "DROP TABLE IF EXISTS quota_est_epochs;
                DROP TABLE IF EXISTS occupancy; DROP TABLE IF EXISTS refusals;
                ALTER TABLE request_obs RENAME TO old_obs;
                ALTER TABLE requests ADD COLUMN outcome INTEGER NOT NULL DEFAULT 0;
                ALTER TABLE requests ADD COLUMN cause INTEGER;",
            )?;
        }
        25 | 26 => tx.execute_batch("ALTER TABLE hourly_rollup RENAME TO old_rollup;")?,
        _ => return Err(UsageError::Schema(version)),
    }
    if matches!(version, 24 | 25) {
        tx.execute_batch(
            "ALTER TABLE requests ADD COLUMN img_in INTEGER;
             ALTER TABLE requests ADD COLUMN img_cached INTEGER;
             ALTER TABLE requests ADD COLUMN img_out INTEGER;
             ALTER TABLE requests ADD COLUMN img_state INTEGER NOT NULL DEFAULT 0;",
        )?;
    }
    tx.execute_batch(LATEST)?;
    if version == 24 {
        tx.execute_batch(
            "INSERT INTO request_obs
             SELECT id,prep_ms,cred_ms,hold_ms,headers_at_ms,send_to_headers_ms,
                    response_id,up_req_id,down_incomplete FROM old_obs;
             DROP TABLE old_obs;
             INSERT INTO cycle_revision
             SELECT account,max(id),0 FROM requests WHERE account IS NOT NULL GROUP BY account;
             INSERT INTO cycle_revision
             SELECT account,max(id),0 FROM quota_obs GROUP BY account
             ON CONFLICT(account) DO UPDATE SET last_id=max(last_id,excluded.last_id);",
        )?;
    } else if matches!(version, 25 | 26) {
        // Legacy retention may have kept an aggregate-only prefix. Preserve its
        // histograms and scope, then rebuild retained hours exactly once.
        let first: Option<i64> = tx.query_row("SELECT min(id) FROM requests", [], |r| r.get(0))?;
        let first = first.map(crate::rollup::hour).unwrap_or(i64::MAX);
        let images = if version == 25 { ",0,0,0,0,0" } else { "" };
        tx.execute(
            &format!("INSERT INTO hourly_rollup SELECT *{images},0,0,0,0 FROM old_rollup WHERE hour_ms<?"),
            [first],
        )?;
        tx.execute_batch("DROP TABLE old_rollup;")?;
        tx.execute("DELETE FROM hourly_scope WHERE hour_ms>=?", [first])?;
    }
    if version != 0 {
        crate::rollup::rebuild(&tx, 0, i64::MAX, version == 24)?;
    }
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    tx.commit()?;
    Ok(())
}

pub(crate) fn open_and_migrate(p: &Path) -> Result<Connection, UsageError> {
    let mut c = Connection::open(p)?;
    pragmas(&c)?;
    migrate(&mut c)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600));
    }
    Ok(c)
}

/// Open a reusable read-only connection; its caller owns the snapshot transaction.
pub(crate) fn open_read(p: &Path) -> Result<Connection, UsageError> {
    let c = Connection::open_with_flags(
        p,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    c.busy_timeout(std::time::Duration::from_secs(5))?;
    Ok(c)
}

#[cfg(test)]
pub(crate) use open_and_migrate as open_rw;

pub(crate) fn open_write(p: &Path) -> Result<Connection, UsageError> {
    let c = Connection::open(p)?;
    c.busy_timeout(std::time::Duration::from_secs(5))?;
    Ok(c)
}

#[cfg(test)]
pub(crate) fn open_ro(p: &Path) -> Result<Connection, UsageError> {
    let c = open_read(p)?;
    c.execute_batch("BEGIN DEFERRED")?;
    Ok(c)
}
