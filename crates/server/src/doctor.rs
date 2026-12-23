//! `ciallopa doctor`: a read-only self-check of config, storage, egress and accounts.
//!
//! It loads the config with the loader `serve` uses, opens the usage database read-only, makes
//! credential-free requests to the upstream through the effective egress, and decodes the
//! account tokens locally. It never refreshes a token, calls a model, writes a file or runs
//! `checkpoint` / `VACUUM`. Each check is a plain function returning [`Check`]s; `id` and
//! `status` are the stable contract of `--json`.
use ciallopa_core::{settings::mask_proxy, Config};
use ciallopa_upstream::UpstreamClient;
use serde::Serialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Whole-probe bound of each network request (TLS probe, WebSocket Upgrade).
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// A token that expires within this window is reported (a running service renews it earlier).
const TOKEN_WARN_SECS: i64 = 24 * 3600;

const META: &[(&str, &str, &str)] = &[
    ("config.parse", "config", "Configuration"),
    ("paths.auth_dir", "storage", "Account directory"),
    ("db.open", "storage", "SQLite and schema"),
    ("users.db", "storage", "Management users"),
    ("egress.connect", "network", "Proxy and upstream TLS"),
    ("upstream.ws", "network", "WebSocket upgrade"),
    ("accounts.expiry", "accounts", "Account expiry"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Pass,
    Skip,
    Warn,
    Fail,
    Error,
}

/// One finding: one element of the `--json` `checks` array.
#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub id: &'static str,
    pub layer: &'static str,
    pub status: Status,
    pub title: &'static str,
    /// What was observed (the "problem" when the status is not `pass`).
    pub detail: String,
    pub next: Option<String>,
    pub evidence: Value,
    /// Wall time of the probe that produced it (checks derived from one request share it).
    pub duration_ms: u64,
}

fn pass(id: &'static str, detail: impl Into<String>) -> Check {
    mk(id, Status::Pass, detail)
}
fn warn(id: &'static str, detail: impl Into<String>) -> Check {
    mk(id, Status::Warn, detail)
}
fn fail(id: &'static str, detail: impl Into<String>) -> Check {
    mk(id, Status::Fail, detail)
}
fn skip(id: &'static str, detail: impl Into<String>) -> Check {
    mk(id, Status::Skip, detail)
}

fn mk(id: &'static str, status: Status, detail: impl Into<String>) -> Check {
    let (layer, title) = META
        .iter()
        .find(|m| m.0 == id)
        .map_or(("other", id), |m| (m.1, m.2));
    Check {
        id,
        layer,
        status,
        title,
        detail: detail.into(),
        next: None,
        evidence: Value::Null,
        duration_ms: 0,
    }
}
impl Check {
    fn next(mut self, text: impl Into<String>) -> Self {
        self.next = Some(text.into());
        self
    }
    fn ev(mut self, v: Value) -> Self {
        self.evidence = v;
        self
    }
}

/// 0: no `fail`; 1: at least one `fail`; 2: a check could not run (`error`) and nothing failed.
pub fn exit_code(checks: &[Check]) -> i32 {
    if checks.iter().any(|c| c.status == Status::Fail) {
        1
    } else if checks.iter().any(|c| c.status == Status::Error) {
        2
    } else {
        0
    }
}

/// Run every check and print the report; returns the process exit code.
pub async fn run(config_path: &Path, json: bool, verbose: bool, full: bool) -> i32 {
    let (checks, secrets) = collect(config_path, full).await;
    let text = if json {
        render_json(&checks)
    } else {
        render_human(&checks, config_path, verbose)
    };
    println!("{}", scrub(text, &secrets));
    exit_code(&checks)
}

async fn collect(path: &Path, full: bool) -> (Vec<Check>, Vec<String>) {
    let start = Instant::now();
    let cfg = match std::fs::File::open(path)
        .map_err(|e| e.to_string())
        .and_then(|_| Config::load(path).map_err(|e| ciallopa_core::config::config_error_view(&e)))
    {
        Ok(cfg) => cfg,
        Err(e) => {
            let mut checks =
                vec![fail("config.parse", e).next("check the configuration path and TOML syntax")];
            checks.extend(
                META[1..]
                    .iter()
                    .map(|m| skip(m.0, "configuration unavailable")),
            );
            return (checks, vec![]);
        }
    };
    let keys = cfg.keys();
    // Retired / deprecated settings are only visible on the freshly parsed file.
    let advisories = cfg.advisories();
    let mut config = match (keys.is_empty(), advisories.is_empty()) {
        (true, true) => warn("config.parse", "no API keys configured"),
        (true, false) => warn(
            "config.parse",
            format!("no API keys configured; {}", advisories.join("; ")),
        )
        .next("remove or update the settings named above"),
        (false, false) => warn(
            "config.parse",
            format!("{} API keys; {}", keys.len(), advisories.join("; ")),
        )
        .next("remove or update the settings named above"),
        (false, true) => pass("config.parse", format!("{} API keys", keys.len())),
    };
    if !advisories.is_empty() {
        config = config.ev(json!({ "advisories": advisories }));
    }
    config.duration_ms = start.elapsed().as_millis() as u64;
    let secrets = keys.into_iter().map(|k| k.key).collect();
    let cfg = std::sync::Arc::new(cfg);
    let local = cfg.clone();
    let (files, http, ws) = tokio::join!(
        tokio::task::spawn_blocking(move || {
            let start = Instant::now();
            let mut accounts = account_files(&local);
            for check in &mut accounts {
                check.duration_ms = start.elapsed().as_millis() as u64;
            }
            let start = Instant::now();
            let mut db = database(&local, full);
            db.duration_ms = start.elapsed().as_millis() as u64;
            let start = Instant::now();
            let mut users = users_db(&local, full);
            users.duration_ms = start.elapsed().as_millis() as u64;
            (accounts, db, users)
        }),
        timed(probe_upstream(&cfg)),
        timed(probe_ws(&cfg))
    );
    let ([dir, expiry], db, users) = files.unwrap_or_else(|_| {
        let failed = |id| mk(id, Status::Error, "local check interrupted");
        (
            [failed("paths.auth_dir"), failed("accounts.expiry")],
            failed("db.open"),
            failed("users.db"),
        )
    });
    (vec![config, dir, db, users, http, ws, expiry], secrets)
}

async fn timed(probe: impl std::future::Future<Output = Check>) -> Check {
    let start = Instant::now();
    let mut check = probe.await;
    check.duration_ms = start.elapsed().as_millis() as u64;
    check
}

fn scrub(mut text: String, secrets: &[String]) -> String {
    for s in secrets.iter().filter(|s| s.len() >= 8) {
        text = text.replace(s.as_str(), "***");
    }
    text
}

// ---- rendering -------------------------------------------------------------------------

fn summary(checks: &[Check]) -> Value {
    let n = |s| checks.iter().filter(|c| c.status == s).count();
    json!({
        "pass": n(Status::Pass), "warn": n(Status::Warn), "fail": n(Status::Fail),
        "skip": n(Status::Skip), "error": n(Status::Error),
    })
}

pub fn render_json(checks: &[Check]) -> String {
    let report = json!({
        "schema_version": 1,
        "ciallopa_version": env!("CARGO_PKG_VERSION"),
        "generated_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        "summary": summary(checks),
        "checks": checks,
    });
    serde_json::to_string_pretty(&report).unwrap_or_else(|e| format!("{{\"error\":\"{e}\"}}"))
}

fn render_human(checks: &[Check], path: &Path, verbose: bool) -> String {
    use std::fmt::Write;
    let mut out = format!("ciallopa doctor {}\n", path.display());
    for c in checks {
        let _ = writeln!(out, "{:?}  {}  {}", c.status, c.title, c.detail);
        if let Some(next) = &c.next {
            let _ = writeln!(out, "  {next}");
        }
        if verbose && !c.evidence.is_null() {
            let _ = writeln!(out, "  {}", c.evidence);
        }
    }
    out
}

fn database(cfg: &Config, full: bool) -> Check {
    const ID: &str = "db.open";
    if !cfg.usage.enabled {
        return skip(ID, "usage disabled");
    }
    let path = &cfg.usage.path;
    if matches!(path.try_exists(), Ok(false)) {
        return skip(ID, "database has not been created");
    }
    let conn = match open_db(path) {
        Ok(Some(c)) => c,
        Ok(None) => return warn(ID, "incomplete WAL sidecars, cannot read without recovery"),
        Err(e) => return fail(ID, e),
    };
    let version: i64 = match conn.query_row("PRAGMA user_version", [], |r| r.get(0)) {
        Ok(v) => v,
        Err(e) => return fail(ID, e.to_string()),
    };
    if full {
        match conn.query_row("PRAGMA quick_check", [], |r| r.get::<_, String>(0)) {
            Ok(result) if result == "ok" => {}
            Ok(_) => return fail(ID, "SQLite quick_check failed"),
            Err(e) => return fail(ID, e.to_string()),
        }
    }
    match version {
        ciallopa_usage::SCHEMA_VERSION => pass(ID, format!("schema v{version}")),
        0 | 24..=26 => warn(
            ID,
            format!("schema v{version} requires initialization or migration"),
        ),
        _ => fail(ID, format!("unsupported schema v{version}")),
    }
    .ev(json!({"schema":version,"quick_check":full}))
}

/// `ui.users_path`: permissions, schema and whether root is claimed. Never creates anything
/// and never shows a username.
fn users_db(cfg: &Config, full: bool) -> Check {
    use std::os::unix::fs::PermissionsExt;
    const ID: &str = "users.db";
    if !cfg.ui.enabled {
        return skip(ID, "ui disabled");
    }
    let path = &cfg.ui.users_path;
    let unclaimed = || {
        warn(ID, "users: unclaimed (no root user yet)")
            .next("open /ui or run ciallopa root-password to create root")
    };
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return warn(ID, "users: unclaimed (database not created yet)")
                .next("open /ui or run ciallopa root-password to create root")
        }
        Err(e) => return fail(ID, e.to_string()),
    };
    let mode = meta.permissions().mode() & 0o777;
    if mode != 0o600 {
        return fail(ID, format!("permissions {mode:04o}, expected 0600"))
            .next(format!("chmod 600 {}", crate::host::shown(path)));
    }
    let conn = match open_db(path) {
        Ok(Some(c)) => c,
        Ok(None) => return warn(ID, "incomplete WAL sidecars, cannot read without recovery"),
        Err(e) => return fail(ID, e),
    };
    let version: i64 = match conn.query_row("PRAGMA user_version", [], |r| r.get(0)) {
        Ok(v) => v,
        Err(e) => return fail(ID, e.to_string()),
    };
    match version {
        0 => return unclaimed(),
        crate::users::USER_SCHEMA_VERSION => {}
        v => return fail(ID, format!("unsupported users schema v{v}")),
    }
    if full {
        match conn.query_row("PRAGMA quick_check", [], |r| r.get::<_, String>(0)) {
            Ok(result) if result == "ok" => {}
            Ok(_) => return fail(ID, "SQLite quick_check failed"),
            Err(e) => return fail(ID, e.to_string()),
        }
    }
    let counts = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(CASE WHEN role = 'root' THEN 1 ELSE 0 END), 0) FROM users",
        [],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
    );
    match counts {
        Ok((_, 0)) => unclaimed(),
        Ok((total, _)) => pass(ID, format!("schema v1, root claimed ({total} users)")).ev(json!({
            "schema": version, "root_claimed": true, "users": total, "quick_check": full,
        })),
        Err(e) => fail(ID, e.to_string()),
    }
}

// Do not create WAL sidecars when opening an idle database.
fn open_db(db: &Path) -> Result<Option<rusqlite::Connection>, String> {
    use rusqlite::OpenFlags;
    let side = |ext: &str| {
        let mut p = db.as_os_str().to_owned();
        p.push(ext);
        std::fs::metadata(PathBuf::from(p)).ok()
    };
    let (wal, shm) = (side("-wal"), side("-shm"));
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI;
    let conn = match (wal.as_ref().map(|m| m.len()), shm.is_some()) {
        (Some(_), true) => rusqlite::Connection::open_with_flags(db, flags),
        (None | Some(0), false) => {
            let mut uri = String::from("file:");
            for b in db.as_os_str().as_encoded_bytes() {
                match b {
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'.' | b'_' | b'-' | b'~' => {
                        uri.push(*b as char)
                    }
                    _ => uri.push_str(&format!("%{b:02X}")),
                }
            }
            uri.push_str("?immutable=1");
            rusqlite::Connection::open_with_flags(uri, flags)
        }
        _ => return Ok(None),
    };
    conn.map(Some).map_err(|e| e.to_string())
}
async fn probe_upstream(cfg: &Config) -> Check {
    const ID: &str = "egress.connect";
    let Ok((client, url)) = crate::settings::egress::probe(cfg, PROBE_TIMEOUT) else {
        return fail(ID, "invalid upstream or proxy configuration");
    };
    let tls = url.scheme() == "https";
    match client.get(url).timeout(PROBE_TIMEOUT).send().await {
        Ok(response) => pass(
            ID,
            format!(
                "received HTTP {} via {}",
                response.status(),
                if tls { "TLS" } else { "plain HTTP" }
            ),
        ),
        Err(e) if e.is_timeout() => fail(ID, "connection timed out"),
        Err(_) => fail(ID, "upstream connection failed")
            .next("check proxy, DNS and TLS certificate trust"),
    }
    .ev(json!({"proxy":mask_proxy(&cfg.effective_proxy()),"tls":tls}))
}

async fn probe_ws(cfg: &Config) -> Check {
    const ID: &str = "upstream.ws";
    let Ok(up) = UpstreamClient::new(cfg) else {
        return fail(ID, "invalid client configuration");
    };
    match tokio::time::timeout(
        PROBE_TIMEOUT,
        up.ws_connect("/codex/responses", Default::default()),
    )
    .await
    {
        Err(_) => fail(ID, "upgrade timed out"),
        Ok(Ok(_)) => pass(ID, "upgrade accepted"),
        Ok(Err(e)) => match ciallopa_upstream::ws::handshake_status(&e) {
            Some((s @ (401 | 403), ..)) => pass(ID, format!("HTTP {s} without credentials")),
            Some((429, ..)) => warn(ID, "upgrade rate limited"),
            Some((s, ..)) => fail(ID, format!("unexpected HTTP {s}")),
            None => fail(ID, "WebSocket connection failed"),
        },
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn fmt_secs(s: i64) -> String {
    let (d, h, m) = (s / 86_400, s % 86_400 / 3600, s % 3600 / 60);
    match (d, h) {
        (0, 0) => format!("{m}m"),
        (0, _) => format!("{h}h {m}m"),
        _ => format!("{d}d {h}h"),
    }
}

/// Token health of one account: `exp` is the access token's expiry, if known.
fn token_status(exp: Option<i64>, has_refresh: bool, now: i64) -> (Status, String) {
    match exp {
        None => (Status::Warn, "no readable expiry".into()),
        Some(e) if e <= now && has_refresh => (
            Status::Warn,
            format!(
                "access token expired {} ago (a refresh token is present)",
                fmt_secs(now - e)
            ),
        ),
        Some(e) if e <= now => (
            Status::Fail,
            format!(
                "access token expired {} ago and there is no refresh token",
                fmt_secs(now - e)
            ),
        ),
        Some(e) if e - now < TOKEN_WARN_SECS => (
            Status::Warn,
            format!("access token expires in {}", fmt_secs(e - now)),
        ),
        Some(e) => (
            Status::Pass,
            format!("access token valid {}", fmt_secs(e - now)),
        ),
    }
}

fn account_files(cfg: &Config) -> [Check; 2] {
    const DIR: &str = "paths.auth_dir";
    let scan = match ciallopa_auth::file::scan_dir(&cfg.auth_dir) {
        Ok(s) => s,
        Err(e) => {
            return [
                fail(DIR, e.to_string()),
                skip("accounts.expiry", "directory unavailable"),
            ]
        }
    };
    let dir = if !scan.skipped.is_empty() {
        let status = if scan.skipped.iter().any(|(s, ..)| {
            matches!(
                s.reason,
                ciallopa_core::SkipReason::PermissionDenied
                    | ciallopa_core::SkipReason::ReadError
                    | ciallopa_core::SkipReason::InvalidJson
            )
        }) {
            Status::Fail
        } else {
            Status::Warn
        };
        mk(DIR, status, format!("{} files skipped", scan.skipped.len()))
    } else if scan.files.is_empty() {
        warn(DIR, "no accounts")
    } else {
        pass(DIR, format!("{} account files", scan.files.len()))
    };
    let now = unix_now();
    let mut worst = Status::Pass;
    let mut lines = vec![];
    let mut accounts = vec![];
    for f in &scan.files {
        let exp = f
            .raw
            .get("access_token")
            .and_then(Value::as_str)
            .and_then(ciallopa_auth::oauth::parse_jwt)
            .and_then(|c| c.exp)
            .or_else(|| f.expires_at().map(|t| t.timestamp()));
        let has_refresh = f
            .raw
            .get("refresh_token")
            .and_then(Value::as_str)
            .is_some_and(|t| !t.is_empty());
        let relogin = f.raw.get("needs_relogin").and_then(Value::as_bool) == Some(true);
        let (status, note) = if relogin {
            (Status::Fail, "login required".to_string())
        } else {
            token_status(exp, has_refresh, now)
        };
        worst = worst.max(status);
        if status != Status::Pass {
            lines.push(format!("{}: {note}", f.id));
        }
        accounts.push(
            json!({"id": f.id, "status": status, "expires_in_secs": exp.map(|e| e - now),
            "has_refresh_token": has_refresh, "needs_relogin": relogin}),
        );
    }

    let expiry = if scan.files.is_empty() {
        skip("accounts.expiry", "no accounts")
    } else if worst == Status::Pass {
        pass("accounts.expiry", "all access tokens valid for over 24h")
    } else {
        mk("accounts.expiry", worst, lines.join("; ")).next("check login and refresh status")
    };
    [dir, expiry.ev(json!(accounts))]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(id: &'static str, s: Status) -> Check {
        mk(id, s, "x")
    }

    /// A JWT with only a payload; the signature is never read.
    fn jwt(exp: i64) -> String {
        use base64::Engine;
        let p =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(format!("{{\"exp\":{exp}}}"));
        format!("e30.{p}.sig")
    }

    #[test]
    fn token_exp_is_decoded_without_verifying() {
        let claims = ciallopa_auth::oauth::parse_jwt(&jwt(1_900_000_000)).unwrap();
        assert_eq!(claims.exp, Some(1_900_000_000));
        assert!(ciallopa_auth::oauth::parse_jwt("not-a-jwt").is_none());
    }

    #[test]
    fn token_status_levels() {
        let now = 1_000_000;
        assert_eq!(
            token_status(Some(now + 3 * 86_400), true, now).0,
            Status::Pass
        );
        assert_eq!(token_status(Some(now + 3600), true, now).0, Status::Warn);
        assert_eq!(
            token_status(Some(now - 60), true, now).0,
            Status::Warn,
            "expired but renewable"
        );
        assert_eq!(token_status(Some(now - 60), false, now).0, Status::Fail);
        assert_eq!(token_status(None, true, now).0, Status::Warn);
        assert!(token_status(Some(now + 3600), true, now).1.contains("1h"));
    }

    #[test]
    fn exit_code_follows_the_worst_status() {
        assert_eq!(
            exit_code(&[
                check("config.parse", Status::Pass),
                check("db.open", Status::Warn),
                check("db.schema", Status::Skip)
            ]),
            0
        );
        assert_eq!(
            exit_code(&[
                check("config.parse", Status::Warn),
                check("db.open", Status::Fail),
                check("db.schema", Status::Error)
            ]),
            1
        );
        assert_eq!(
            exit_code(&[
                check("config.parse", Status::Pass),
                check("db.open", Status::Error)
            ]),
            2
        );
        assert_eq!(exit_code(&[]), 0);
    }

    #[test]
    fn json_has_the_contract_fields() {
        let checks = vec![
            mk("config.parse", Status::Pass, "ok").ev(json!({"k": 1})),
            mk("db.open", Status::Warn, "big").next("close the reader"),
        ];
        let v: Value = serde_json::from_str(&render_json(&checks)).unwrap();
        assert_eq!(v["schema_version"], 1);
        assert_eq!(v["ciallopa_version"], env!("CARGO_PKG_VERSION"));
        assert!(v["generated_at"].as_str().unwrap().ends_with('Z'));
        assert_eq!(
            v["summary"],
            json!({"pass": 1, "warn": 1, "fail": 0, "skip": 0, "error": 0})
        );
        let c = &v["checks"][1];
        assert_eq!(c["id"], "db.open");
        assert_eq!(c["layer"], "storage");
        assert_eq!(c["status"], "warn");
        assert_eq!(c["next"], "close the reader");
        for k in ["title", "detail", "evidence", "duration_ms"] {
            assert!(c.get(k).is_some(), "{k}");
        }
        assert!(v["checks"][0]["next"].is_null());
    }
}
