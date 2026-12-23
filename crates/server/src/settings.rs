//! Live settings: one apply pipeline for every change source (config file watch, SIGHUP,
//! `POST /admin/v1/config/reload`, `PUT /admin/v1/config`, key management) and the admin
//! config API.
//!
//! `config.toml` is the only source of truth. A change is applied as
//! read → parse + validate → semantic checks → diff → build → atomic swap; any failure leaves
//! the running process unchanged. Keys that only take effect at startup keep their running
//! value and are reported as `pending_restart`.
pub(crate) mod egress;
use crate::http::err;
use crate::reset_credits::ResetCredits;
use crate::session::AuthUser;
use crate::users::Role;
use axum::{
    extract::{rejection::JsonRejection, Path as AxPath, State},
    http::{HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use ciallopa_core::settings::{self as cs, Change, Effect};
use ciallopa_core::Config;
use ciallopa_forward::AppState;
use ciallopa_usage::now_ms;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Debounce for file-change events (editors write in several steps).
pub const DEBOUNCE: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct LastReload {
    pub at_ms: i64,
    pub source: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub applied: Vec<Change>,
    #[serde(skip)]
    version: String,
}

#[derive(Default)]
struct Status {
    config: Option<String>,
    tables: [String; 2],
    pending: Vec<Change>,
    last: Option<LastReload>,
}

#[derive(Debug)]
pub struct ApplyError {
    pub status: StatusCode,
    pub errors: Vec<Value>,
}
impl ApplyError {
    fn new(status: StatusCode, msg: impl Into<String>) -> Self {
        Self {
            status,
            errors: vec![json!({"message": msg.into()})],
        }
    }
    fn invalid(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, msg)
    }
    fn message(&self) -> String {
        self.errors
            .iter()
            .filter_map(|e| e.get("message").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("; ")
    }
}
impl IntoResponse for ApplyError {
    fn into_response(self) -> Response {
        let msg = self.message();
        (
            self.status,
            Json(json!({"error": {"message": msg}, "errors": self.errors})),
        )
            .into_response()
    }
}

/// Live settings handle shared by the watcher, the signal handler and the admin API.
pub struct Settings {
    path: Option<PathBuf>,
    pub(crate) st: AppState,
    /// Startup config: running values of restart-only keys.
    boot: Arc<Config>,
    pub(crate) rc: ResetCredits,
    oauth_pools: Option<Arc<ciallopa_upstream::ClientPool>>,
    apply: Arc<tokio::sync::Mutex<()>>,
    status: Mutex<Status>,
    known_accounts: Mutex<HashSet<String>>,
    pub(crate) logins: crate::accounts_api::Logins,
    /// Management users (`ui.users_path`, restart-only), opened on first use.
    pub users: Arc<crate::users::UserDb>,
}

pub fn hash(b: &[u8]) -> String {
    Sha256::digest(b)
        .iter()
        .take(8)
        .map(|x| format!("{x:02x}"))
        .collect()
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn text_hash(raw: &str) -> String {
    hash(raw.as_bytes())
}

fn file_hash(path: &Path) -> String {
    hash(&std::fs::read(path).unwrap_or_default())
}

fn table_hashes(cfg: &Config) -> [String; 2] {
    let prices = &cfg.usage.prices;
    [
        file_hash(prices),
        file_hash(&ciallopa_usage::credits::override_path(prices)),
    ]
}

type Checked = (
    Config,
    Option<ciallopa_usage::PriceTable>,
    ciallopa_usage::credits::CreditTable,
);

impl Settings {
    /// `path`: the config file (`None` = built-in defaults only; reload / write unavailable).
    /// `oauth_pools`: per-account token-refresh clients (follow `proxy_url`).
    pub fn new(
        st: AppState,
        path: Option<PathBuf>,
        oauth_pools: Option<Arc<ciallopa_upstream::ClientPool>>,
    ) -> Arc<Self> {
        let config_hash = path.as_deref().map(file_hash);
        Self::new_with_config_hash(st, path, config_hash, oauth_pools)
    }

    /// Like [`Settings::new`], binding the initial ETag hash directly to the bytes that produced
    /// `st.config` so an intervening edit between startup parse and server setup cannot pair a
    /// stale boot snapshot with a newer ETag.
    pub fn new_with_config_hash(
        st: AppState,
        path: Option<PathBuf>,
        config: Option<String>,
        oauth_pools: Option<Arc<ciallopa_upstream::ClientPool>>,
    ) -> Arc<Self> {
        let boot = st.config.load();
        let tables = table_hashes(&boot);
        let rc = ResetCredits::default();
        let users = Arc::new(crate::users::UserDb::new(boot.ui.users_path.clone()));
        if let Some(rec) = &st.usage {
            rc.load(rec);
        }
        Arc::new(Self {
            path,
            st,
            boot,
            rc,
            oauth_pools,
            apply: Default::default(),
            status: Mutex::new(Status {
                config,
                tables,
                ..Default::default()
            }),
            known_accounts: Default::default(),
            logins: Default::default(),
            users,
        })
    }

    /// The running configuration snapshot.
    pub fn running(&self) -> Arc<Config> {
        self.st.config.load()
    }

    /// The running snapshot with the version (`If-Match` value) of the file text it was
    /// loaded from; `None` without a config file. Both are read under the lock the reload
    /// swaps them under, so a write sent with this version applies to exactly this snapshot.
    pub(crate) fn running_versioned(&self) -> (Arc<Config>, Option<String>) {
        let status = lock(&self.status);
        (self.st.config.load(), status.config.clone())
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    fn read_file(&self) -> Result<String, ApplyError> {
        let Some(p) = &self.path else {
            return Ok(String::new());
        };
        match std::fs::read_to_string(p) {
            Ok(s) => Ok(s),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
            Err(e) => Err(ApplyError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("read {}: {e}", p.display()),
            )),
        }
    }

    /// Current file content and its version (ETag).
    pub fn file_version(&self) -> Result<(String, String), ApplyError> {
        let s = self.read_file()?;
        let v = hash(s.as_bytes());
        Ok((s, v))
    }

    /// Parse + validate + semantic checks (client buildable, price and credit tables parse).
    fn check(&self, text: &str) -> Result<Checked, ApplyError> {
        let c = Config::parse(text)
            .map_err(|e| ApplyError::invalid(ciallopa_core::config::config_error_view(&e)))?;
        ciallopa_upstream::build_reqwest(&ciallopa_upstream::ClientOptions::from(&c))
            .map_err(|e| ApplyError::invalid(format!("proxy_url: {e}")))?;
        let prices = if self.st.usage.is_some() {
            Some(
                ciallopa_usage::PriceTable::load(&c.usage.prices)
                    .map_err(|e| ApplyError::invalid(format!("usage.prices: {e}")))?,
            )
        } else {
            None
        };
        let credits_path = ciallopa_usage::credits::override_path(&c.usage.prices);
        let credits = ciallopa_usage::credits::CreditTable::load(&credits_path)
            .map_err(|e| ApplyError::invalid(format!("credits.toml: {e}")))?;
        Ok((c, prices, credits))
    }

    /// Keep the apply lock inside the blocking job, including if its caller is cancelled.
    async fn blocking<T: Send + 'static>(
        self: &Arc<Self>,
        f: impl FnOnce(&Self) -> T + Send + 'static,
    ) -> Result<T, ApplyError> {
        let guard = self.apply.clone().lock_owned().await;
        let s = self.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            f(&s)
        })
        .await
        .map_err(|e| ApplyError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
    }

    pub async fn reload(
        self: &Arc<Self>,
        source: &str,
        actor: Option<&str>,
    ) -> Result<LastReload, ApplyError> {
        let (source, actor) = (source.to_string(), actor.map(str::to_string));
        self.blocking(move |s| s.reload_blocking(&source, actor.as_deref()))
            .await?
    }

    fn reload_blocking(&self, source: &str, actor: Option<&str>) -> Result<LastReload, ApplyError> {
        let r = self.reload_locked(source, actor, None);
        if let Err(e) = &r {
            tracing::warn!(source, error = %e.message(), "config reload rejected; running config unchanged");
            lock(&self.status).last = Some(LastReload {
                at_ms: now_ms(),
                source: source.into(),
                ok: false,
                error: Some(e.message()),
                applied: vec![],
                version: String::new(),
            });
        }
        r
    }

    fn reload_locked(
        &self,
        source: &str,
        actor: Option<&str>,
        checked: Option<(String, Checked)>,
    ) -> Result<LastReload, ApplyError> {
        if self.path.is_none() {
            return Err(ApplyError::new(
                StatusCode::CONFLICT,
                "no config file (started with built-in defaults)",
            ));
        }
        let (text, (new, prices, credits)) = match checked {
            Some(checked) => checked,
            None => {
                let text = self.read_file()?;
                let checked = self.check(&text)?;
                (text, checked)
            }
        };
        let cur = self.st.config.load();
        // From the parsed file: the effective copy is a serde round-trip that drops the
        // retired / deprecated settings the advisories name.
        let advisories = new.advisories();
        let eff = cs::effective(&self.boot, &new);
        let applied = cs::diff(&cur, &eff);

        // Build first (the only step that can fail), then swap everything.
        self.st
            .upstream
            .reconfigure(&eff)
            .map_err(|e| ApplyError::invalid(format!("proxy_url: {e}")))?;
        if let Some(p) = &self.oauth_pools {
            if let Err(e) = p.reconfigure_egress(&eff) {
                tracing::warn!(error = %e, "OAuth egress not applied");
            }
        }
        self.st.router.update_config(&eff.routing);
        if let Err(e) = ciallopa_core::logging::set_level(&eff.log.level) {
            tracing::warn!(error = %e, "log level not applied");
        }
        ciallopa_core::logging::set_redact_emails(eff.log.redact_emails);
        let tables = table_hashes(&eff);
        if tables[1] != lock(&self.status).tables[1] {
            ciallopa_usage::credits::set_override(credits);
            tracing::info!(source, "credit rate overrides reloaded");
        }
        if let (Some(u), Some(p)) = (&self.st.usage, prices) {
            u.set_retention_days(eff.usage.retention_days);
            u.set_prices(p);
        }

        let pending: Vec<Change> = cs::diff(&self.boot, &new)
            .into_iter()
            .filter(|c| c.effect == Effect::Restart)
            .collect();
        let rep = LastReload {
            at_ms: now_ms(),
            source: source.into(),
            ok: true,
            error: None,
            applied: applied.clone(),
            version: hash(text.as_bytes()),
        };
        {
            // Swapped under the status lock with its version: `running_versioned` never pairs
            // a snapshot with another snapshot's version.
            let mut s = lock(&self.status);
            self.st.config.store(eff);
            s.config = Some(rep.version.clone());
            s.tables = tables;
            s.pending = pending;
            s.last = Some(rep.clone());
        }
        // Every successful reload restates them: a retired flag alone changes no effective value.
        for a in &advisories {
            tracing::warn!(source, "{a}");
        }
        if !applied.is_empty() {
            tracing::info!(source, changed = applied.len(), "config reloaded");
            let action = if source == "admin:key-limit" {
                source
            } else {
                "reload"
            };
            self.audit(actor, action, source, &applied);
        }
        self.rc.wake();
        Ok(rep)
    }

    /// Whether the file (or price / credit table) differs from what is applied (watcher filter).
    fn changed_on_disk(&self) -> bool {
        let config = self.path().map(file_hash);
        let tables = table_hashes(&self.running());
        let status = lock(&self.status);
        status.config != config || status.tables != tables
    }

    pub fn pending(&self) -> Vec<Change> {
        lock(&self.status).pending.clone()
    }

    fn audit(&self, actor: Option<&str>, action: &str, source: &str, changes: &[Change]) {
        tracing::info!(target: "ciallopa::audit", actor, action, source, changes = %serde_json::to_string(changes).unwrap_or_default(), "settings change");
    }

    /// Account-level audit entry (`changes` already secret-free).
    pub(crate) fn audit_account(
        &self,
        actor: Option<&str>,
        action: &str,
        account: &str,
        detail: Value,
    ) {
        let c = Change {
            key: format!("account:{}", ciallopa_core::a(account)),
            old: Value::Null,
            new: detail,
            effect: Effect::Hot,
        };
        self.audit(actor, action, "admin", &[c]);
    }

    /// Reset-credit state shared with the routes (tests drive the automatic sweep with it).
    pub fn reset_credits(&self) -> ResetCredits {
        self.rc.clone()
    }

    // ---------------- accounts ----------------

    /// Forget runtime state of an account that no longer exists.
    pub fn cleanup_account(&self, id: &str) {
        let id = id.to_string();
        self.st.router.forget_account(&id);
        self.st.upstream.pools.remove(&id);
        if let Some(p) = &self.oauth_pools {
            p.remove(&id);
        }
        ciallopa_forward::forget_turn_state(&id);
        self.rc.forget(&id);
        lock(&self.known_accounts).remove(&id);
    }

    /// Re-scan the auth directory; clean up accounts that disappeared. Returns removed ids.
    pub async fn sync_accounts(&self) -> Result<Vec<String>, String> {
        Ok(self.sync_accounts_diff().await?.1)
    }

    /// [`Self::sync_accounts`], returning `(added, removed)` account ids.
    pub async fn sync_accounts_diff(&self) -> Result<(Vec<String>, Vec<String>), String> {
        self.st.accounts.reload().await.map_err(|e| e.to_string())?;
        let now: HashSet<String> = self
            .st
            .accounts
            .list()
            .await
            .into_iter()
            .map(|a| a.id)
            .collect();
        let (gone, mut added): (Vec<String>, Vec<String>) = {
            let k = lock(&self.known_accounts);
            (
                k.difference(&now).cloned().collect(),
                now.difference(&k).cloned().collect(),
            )
        };
        added.sort();
        for id in &gone {
            tracing::info!(account = %ciallopa_core::a(id), "account removed; runtime state dropped");
            self.cleanup_account(id);
        }
        *lock(&self.known_accounts) = now;
        Ok((added, gone))
    }

    pub async fn init_known_accounts(&self) {
        let ids: Vec<String> = self
            .st
            .accounts
            .list()
            .await
            .into_iter()
            .map(|a| a.id)
            .collect();
        *lock(&self.known_accounts) = ids.into_iter().collect();
    }

    // ---------------- write path ----------------

    /// Write `text` atomically (tmp + fsync + rename, permissions kept, previous content in
    /// `<file>.bak`), then reload. A rejected reload restores the previous content.
    async fn write_and_apply(
        self: &Arc<Self>,
        request: Edit,
        action: &'static str,
        edit: impl FnOnce(&str) -> Result<String, ApplyError> + Send + 'static,
    ) -> Result<LastReload, ApplyError> {
        self.blocking(move |s| {
            let path = s.path.clone().ok_or_else(|| ApplyError::new(StatusCode::CONFLICT, "no config file"))?;
            let (old, ver) = s.file_version()?;
            if ver != request.version {
                return Err(ApplyError::new(StatusCode::PRECONDITION_FAILED,
                    "config file changed since it was read; reload and try again"));
            }
            let text = edit(&old)?;
            let checked = s.check(&text)?;
            let existed = path.exists();
            atomic_write(&path, text.as_bytes(), existed.then_some(old.as_bytes()))
                .map_err(|e| ApplyError::new(StatusCode::INTERNAL_SERVER_ERROR, write_error(&e)))?;
            match s.reload_locked(action, request.actor.as_deref(), Some((text, checked))) {
                Ok(r) => Ok(r),
                Err(e) => {
                    let restore = if existed { atomic_write(&path, old.as_bytes(), None) } else { std::fs::remove_file(&path) };
                    if let Err(re) = restore { tracing::error!(error = %re, "could not restore config after rejected write"); }
                    Err(e)
                }
            }
        }).await?
    }
}

/// Message for a failed config write. A rename that cannot replace the file (busy mount point,
/// read-only or foreign file system) almost always means the file itself is bind-mounted.
pub fn write_error(e: &std::io::Error) -> String {
    const EBUSY: i32 = 16;
    const EXDEV: i32 = 18;
    const EROFS: i32 = 30;
    match e.raw_os_error() {
        Some(EBUSY | EXDEV | EROFS) => format!(
            "write: {e}; the config is saved by renaming a new file over it in its directory: mount the config directory (writable), not the file"
        ),
        _ => format!("write: {e}"),
    }
}

/// Atomic file replace keeping the original mode; `backup` is written to `<path>.bak` first.
pub fn atomic_write(path: &Path, data: &[u8], backup: Option<&[u8]>) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mode = std::fs::metadata(path)
        .map(|m| m.permissions().mode() & 0o777)
        .unwrap_or(0o600);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config.toml".into());
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    if let Some(b) = backup {
        let bak = dir.join(format!("{name}.bak"));
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(mode)
            .open(&bak)?;
        f.write_all(b)?;
        f.sync_all()?;
    }
    let tmp = dir.join(format!(".{name}.tmp-{}", std::process::id()));
    let replace = || -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(mode)
            .open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))?;
        std::fs::rename(&tmp, path)
    };
    if let Err(e) = replace() {
        // e.g. EBUSY when the file itself is a bind mount: don't leave the temp file behind.
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

// ---------------- toml_edit patching ----------------

fn document(text: &str) -> Result<toml_edit::DocumentMut, ApplyError> {
    text.parse()
        .map_err(|e: toml_edit::TomlError| ApplyError::invalid(format!("config file: {e}")))
}

/// Apply flat `{ "routing.strategy": "fill-first", ... }` changes to the document, keeping
/// comments and layout. `null` removes the key (built-in default). Only editable keys.
pub fn patch_document(text: &str, changes: &Map<String, Value>) -> Result<String, ApplyError> {
    let mut doc = document(text)?;
    let mut errors = vec![];
    for (k, v) in changes {
        let Some(f) = cs::field(k) else {
            errors.push(json!({"key": k, "message": "unknown key"}));
            continue;
        };
        if !f.editable {
            errors.push(json!({"key": k, "message": "not editable from the management page"}));
            continue;
        }
        let parts: Vec<&str> = k.split('.').collect();
        if v.is_null() {
            set_path(doc.as_table_mut(), &parts, None);
            continue;
        }
        let nv: toml_edit::Value = match (f.kind, v) {
            ("bool", Value::Bool(b)) => (*b).into(),
            ("int", Value::Number(n)) if n.as_i64().is_some_and(|x| x >= 0) => {
                n.as_i64().unwrap_or_default().into()
            }
            ("float", Value::Number(n)) if n.as_f64().is_some() => {
                n.as_f64().unwrap_or_default().into()
            }
            ("string" | "duration", Value::String(s)) => s.as_str().into(),
            ("enum", Value::String(s)) if f.options.contains(&s.as_str()) => s.as_str().into(),
            _ => {
                errors.push(json!({"key": k, "message": format!("expected {}", f.kind)}));
                continue;
            }
        };
        set_path(doc.as_table_mut(), &parts, Some(nv));
    }
    if !errors.is_empty() {
        return Err(ApplyError {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            errors,
        });
    }
    Ok(doc.to_string())
}

fn set_path(t: &mut toml_edit::Table, parts: &[&str], value: Option<toml_edit::Value>) {
    let (last, head) = match parts.split_last() {
        Some(x) => x,
        None => return,
    };
    let mut cur: &mut dyn toml_edit::TableLike = t;
    for p in head {
        if value.is_some() && cur.get(p).is_none() {
            let mut nt = toml_edit::Table::new();
            nt.set_implicit(true);
            cur.insert(p, toml_edit::Item::Table(nt));
        }
        match cur.get_mut(p).and_then(|i| i.as_table_like_mut()) {
            Some(n) => cur = n,
            None => return,
        }
    }
    let Some(mut v) = value else {
        cur.remove(last);
        return;
    };
    // Keep the value's own decoration (e.g. a trailing `# comment`).
    match cur.get_mut(last) {
        // In place: keeps the key's leading comments and the value's trailing comment.
        Some(item) => {
            if let Some(old) = item.as_value() {
                *v.decor_mut() = old.decor().clone();
            }
            *item = toml_edit::Item::Value(v);
        }
        None => {
            cur.insert(last, toml_edit::Item::Value(v));
        }
    }
}

const KEY_SHARE_FIELD: &str = "quota_share_percent";
const KEY_ALLOWED_FIELD: &str = "allowed_accounts";

fn key_table(label: &str, key: &str) -> toml_edit::InlineTable {
    let mut t = toml_edit::InlineTable::new();
    t.insert("label", label.into());
    t.insert("key", key.into());
    t
}

/// Append a labeled key to `api_keys` (array or array of tables).
fn add_key(text: &str, label: &str, key: &str, limits: &KeyLimits) -> Result<String, ApplyError> {
    let mut doc = document(text)?;
    let mut t = key_table(label, key);
    set_key_limits(&mut t, limits);
    match doc.get_mut("api_keys") {
        Some(toml_edit::Item::ArrayOfTables(a)) => a.push(t.into_table()),
        Some(toml_edit::Item::Value(toml_edit::Value::Array(a))) => a.push(t),
        Some(_) => return Err(ApplyError::invalid("api_keys has an unexpected type")),
        None => {
            let mut a = toml_edit::Array::new();
            a.push(t);
            doc.as_table_mut().insert("api_keys", toml_edit::value(a));
        }
    }
    Ok(doc.to_string())
}

/// Quota share and subscription allowlist of a key (`None` = field absent).
struct KeyLimits {
    share: Option<u8>,
    allowed: Option<Vec<String>>,
}

/// Writes both fields (a `None` removes it); any other field, e.g. a legacy `admin`, stays.
fn set_key_limits(table: &mut dyn toml_edit::TableLike, limits: &KeyLimits) {
    if let Some(share) = limits.share {
        table.insert(KEY_SHARE_FIELD, toml_edit::value(i64::from(share)));
    } else {
        table.remove(KEY_SHARE_FIELD);
    }
    if let Some(ids) = &limits.allowed {
        let a: toml_edit::Array = ids.iter().map(String::as_str).collect();
        table.insert(KEY_ALLOWED_FIELD, toml_edit::value(a));
    } else {
        table.remove(KEY_ALLOWED_FIELD);
    }
}

enum KeyChange {
    Remove,
    Limits(KeyLimits),
}

// Config resolves explicit and implicit labels in the same order as the TOML entries.
fn change_key(text: &str, label: &str, change: KeyChange) -> Result<String, ApplyError> {
    let cfg = Config::parse(text)
        .map_err(|e| ApplyError::invalid(ciallopa_core::config::config_error_view(&e)))?;
    let i = cfg
        .keys()
        .iter()
        .position(|k| k.label == label)
        .ok_or_else(|| ApplyError::new(StatusCode::NOT_FOUND, "unknown key label"))?;
    let mut doc = document(text)?;
    match (doc.get_mut("api_keys"), change) {
        (Some(toml_edit::Item::ArrayOfTables(a)), KeyChange::Remove) => {
            a.remove(i);
        }
        (Some(toml_edit::Item::ArrayOfTables(a)), KeyChange::Limits(limits)) => set_key_limits(
            a.get_mut(i)
                .ok_or_else(|| ApplyError::invalid("invalid api_keys entry"))?,
            &limits,
        ),
        (Some(toml_edit::Item::Value(toml_edit::Value::Array(a))), change) => match change {
            KeyChange::Remove => {
                a.remove(i);
            }
            KeyChange::Limits(limits) => match a.get_mut(i) {
                Some(toml_edit::Value::InlineTable(t)) => set_key_limits(t, &limits),
                Some(toml_edit::Value::String(key)) => {
                    let mut t = key_table(label, key.value());
                    set_key_limits(&mut t, &limits);
                    a.replace(i, t);
                }
                _ => return Err(ApplyError::invalid("invalid api_keys entry")),
            },
        },
        _ => return Err(ApplyError::invalid("api_keys has an unexpected type")),
    }
    Ok(doc.to_string())
}

// ---------------- watcher / signals ----------------

/// Watch the config file, the price table and the auth directory (debounced). Config / price
/// changes go through [`Settings::reload`] unless the content equals what is applied (own
/// writes, touch); auth directory changes re-scan accounts.
pub fn spawn_watcher(s: Arc<Settings>) -> Option<notify::RecommendedWatcher> {
    use notify::{RecursiveMode, Watcher};
    let cfg = s.st.config.load();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<PathBuf>>();
    let mut w = match notify::recommended_watcher(move |r: notify::Result<notify::Event>| {
        if let Ok(e) = r {
            if !matches!(e.kind, notify::EventKind::Access(_)) {
                let _ = tx.send(e.paths);
            }
        }
    }) {
        Ok(w) => w,
        Err(e) => {
            tracing::warn!(error = %e, "file watcher unavailable; use SIGHUP or the reload API");
            return None;
        }
    };
    let auth_dir = cfg.auth_dir.clone();
    let prices = &cfg.usage.prices;
    let names: Vec<_> = s
        .path
        .clone()
        .into_iter()
        .chain([
            prices.clone(),
            ciallopa_usage::credits::override_path(prices),
        ])
        .collect();
    let dirs = names
        .iter()
        .map(|p| {
            p.parent()
                .filter(|d| !d.as_os_str().is_empty())
                .unwrap_or(Path::new("."))
        })
        .chain([auth_dir.as_path()])
        .collect::<HashSet<_>>();
    for dir in dirs {
        if let Err(e) = w.watch(dir, RecursiveMode::NonRecursive) {
            tracing::debug!(dir = %dir.display(), error = %e, "not watching");
        }
    }
    tokio::spawn(async move {
        while let Some(first) = rx.recv().await {
            let mut paths = first;
            let deadline = tokio::time::sleep(DEBOUNCE);
            tokio::pin!(deadline);
            loop {
                tokio::select! {
                    _ = &mut deadline => break,
                    m = rx.recv() => match m { Some(p) => paths.extend(p), None => return },
                }
            }
            let cfg_hit = paths
                .iter()
                .any(|p| names.iter().any(|n| p.file_name() == n.file_name()));
            let auth_hit = paths.iter().any(|p| {
                p.parent() == Some(auth_dir.as_path())
                    && p.extension().and_then(|x| x.to_str()) == Some("json")
                    && !p
                        .file_name()
                        .is_some_and(|n| n.to_string_lossy().starts_with('.'))
            });
            if cfg_hit {
                let _ = s
                    .blocking(|s| {
                        if s.changed_on_disk() {
                            s.reload_blocking("file", None).map(Some)
                        } else {
                            Ok(None)
                        }
                    })
                    .await;
            }
            if auth_hit {
                if let Err(e) = s.sync_accounts().await {
                    tracing::warn!(error = %e, "auth dir rescan failed");
                }
            }
        }
    });
    Some(w)
}

/// `SIGHUP` → reload.
pub fn spawn_sighup(s: Arc<Settings>) {
    #[cfg(unix)]
    tokio::spawn(async move {
        use tokio::signal::unix::{signal, SignalKind};
        let Ok(mut sig) = signal(SignalKind::hangup()) else {
            return;
        };
        while sig.recv().await.is_some() {
            let _ = s.reload("sighup", None).await;
            let _ = s.sync_accounts().await;
        }
    });
}

// ---------------- HTTP API ----------------

/// Audit actor: the signed-in user (server log only, never in a response).
pub(crate) fn actor(u: &Option<axum::Extension<AuthUser>>) -> Option<String> {
    u.as_ref().map(|u| u.0.username.clone())
}

/// `last_reload.source` as shown to `caller`: page-originated sources (`admin`, `admin:*`,
/// `user:*`) collapse to `admin` for everyone but root, so no username can ever leak.
fn shown_source(source: &str, caller: Option<Role>) -> String {
    let page = source == "admin" || source.starts_with("admin:") || source.starts_with("user:");
    if page && caller != Some(Role::Root) {
        "admin".to_string()
    } else {
        source.to_string()
    }
}

/// Shared preconditions for every write (session, CSRF and role are checked by the router
/// gate). The version is compared under the apply lock.
struct Edit {
    version: String,
    actor: Option<String>,
}

impl axum::extract::FromRequestParts<S> for Edit {
    type Rejection = Response;
    async fn from_request_parts(parts: &mut http::request::Parts, _: &S) -> Result<Self, Response> {
        let version = parts
            .headers
            .get(http::header::IF_MATCH)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| {
                err(
                    StatusCode::PRECONDITION_REQUIRED,
                    "If-Match: \"<version>\" is required",
                )
            })?
            .trim()
            .trim_start_matches("W/")
            .trim_matches('"')
            .to_string();
        let actor = parts
            .extensions
            .get::<AuthUser>()
            .map(|u| u.username.clone());
        Ok(Self { version, actor })
    }
}

fn with_etag(mut r: Response, v: &str) -> Response {
    if let Ok(h) = HeaderValue::from_str(&format!("\"{v}\"")) {
        r.headers_mut().insert(http::header::ETAG, h);
    }
    r
}

type S = Arc<Settings>;

pub fn routes(s: S) -> Router {
    Router::new()
        .route("/admin/v1/config", get(get_config).put(put_config))
        .route("/admin/v1/config/validate", post(validate))
        .route("/admin/v1/config/reload", post(reload_api))
        .route("/admin/v1/config/keys", post(new_key))
        .route(
            "/admin/v1/config/keys/{label}",
            delete(delete_key).put(put_key_limit),
        )
        .route("/admin/v1/proxy/test", post(egress::proxy_test))
        .route("/admin/v1/prices", get(crate::prices::status))
        .with_state(s)
}

async fn get_config(State(s): State<S>, user: Option<axum::Extension<AuthUser>>) -> Response {
    let (text, version) = match s.file_version() {
        Ok(x) => x,
        Err(e) => return e.into_response(),
    };
    let running = s.st.config.load();
    let (file_cfg, file_error) = match Config::parse(&text) {
        Ok(c) => (Some(c), None),
        Err(e) => (None, Some(ciallopa_core::config::config_error_view(&e))),
    };
    let mut last = lock(&s.status).last.clone();
    if let Some(l) = &mut last {
        l.source = shown_source(&l.source, user.as_ref().map(|u| u.role));
    }
    let body = json!({
        "version": version,
        "path": s.path().map(|p| p.display().to_string()),
        "has_file": s.path().is_some(),
        "values": file_cfg.as_ref().map(cs::masked_values),
        "running": cs::masked_values(&running),
        "file_error": file_error,
        "defaults": cs::masked_values(&Config::default()),
        "pending_restart": s.pending(),
        "last_reload": last,
        "overrides": {"log.level": std::env::var_os("RUST_LOG").is_some().then_some("RUST_LOG")},
        "egress": {"proxy": cs::mask_proxy(&running.effective_proxy()), "direct": running.effective_proxy().is_empty()},
    });
    with_etag(Json(body).into_response(), &version)
}

#[derive(Deserialize)]
struct ChangesReq {
    #[serde(default)]
    changes: Map<String, Value>,
}

/// Dry run: what a PUT with these changes would do. Never writes.
async fn validate(
    State(s): State<S>,
    body: Option<Json<ChangesReq>>,
) -> Result<Response, ApplyError> {
    let Some(Json(req)) = body else {
        return Ok(err(
            StatusCode::BAD_REQUEST,
            "body must be JSON {\"changes\": {...}}",
        ));
    };
    let (text, version) = s.file_version()?;
    let cur = Config::parse(&text)
        .map_err(|e| ApplyError::invalid(ciallopa_core::config::config_error_view(&e)))?;
    let out = patch_document(&text, &req.changes).and_then(|t| s.check(&t).map(|(c, ..)| c));
    let body = match out {
        Ok(new) => {
            json!({"ok": true, "version": version, "errors": [], "diff": cs::diff(&cur, &new)})
        }
        Err(e) => json!({"ok": false, "version": version, "errors": e.errors, "diff": []}),
    };
    Ok(Json(body).into_response())
}

async fn put_config(State(s): State<S>, edit: Edit, body: Option<Json<ChangesReq>>) -> Response {
    let Some(Json(req)) = body else {
        return err(
            StatusCode::BAD_REQUEST,
            "body must be JSON {\"changes\": {...}}",
        );
    };
    if req.changes.is_empty() {
        return err(StatusCode::BAD_REQUEST, "no changes");
    }
    let result = s
        .write_and_apply(edit, "admin", move |text| {
            patch_document(text, &req.changes)
        })
        .await;
    after_write(&s, result)
}

fn after_write(s: &Settings, result: Result<LastReload, ApplyError>) -> Response {
    let r = match result {
        Ok(r) => r,
        Err(e) => return e.into_response(),
    };
    let version = r.version;
    with_etag(
        Json(json!({"ok": true, "version": version, "applied": r.applied, "pending_restart": s.pending()}))
            .into_response(),
        &version,
    )
}

async fn reload_api(State(s): State<S>, user: Option<axum::Extension<AuthUser>>) -> Response {
    let r = s.reload("api", actor(&user).as_deref()).await;
    let _ = s.sync_accounts().await;
    after_write(&s, r)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewKeyReq {
    label: String,
    #[serde(default)]
    quota_share_percent: Option<u8>,
    #[serde(default)]
    allowed_accounts: Option<Vec<String>>,
}

/// Full replace of a key's limits: both fields are required, an explicit null clears one.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyLimitReq {
    #[serde(deserialize_with = "Deserialize::deserialize")]
    quota_share_percent: Option<u8>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    allowed_accounts: Option<Vec<String>>,
}

/// Canonical allowlist (trimmed, sorted, deduplicated) of subscriptions that exist now.
async fn allowlist_check(
    s: &Settings,
    ids: Option<Vec<String>>,
) -> Result<Option<Vec<String>>, Response> {
    let Some(ids) = ids else {
        return Ok(None);
    };
    let ids = ciallopa_core::config::canonical_accounts(&ids);
    if ids.is_empty() {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "allowed_accounts must not be empty; send null for unrestricted access",
        ));
    }
    if let Some(bad) = ids.iter().find(|id| !ciallopa_core::valid_account_id(id)) {
        return Err(err(
            StatusCode::BAD_REQUEST,
            &format!("invalid account id {bad:?}"),
        ));
    }
    let known: HashSet<String> =
        s.st.accounts
            .list()
            .await
            .into_iter()
            .map(|a| a.id)
            .collect();
    if let Some(gone) = ids.iter().find(|id| !known.contains(*id)) {
        return Err(err(
            StatusCode::BAD_REQUEST,
            &format!("unknown account {gone:?}"),
        ));
    }
    Ok(Some(ids))
}

fn share_error(share: Option<u8>) -> Option<Response> {
    matches!(share, Some(0 | 101..)).then(|| {
        err(
            StatusCode::BAD_REQUEST,
            "quota_share_percent must be an integer from 1 to 100 or null",
        )
    })
}

pub(crate) fn gen_key() -> String {
    let b: [u8; 24] = rand::random();
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("sk-cpa-{h}")
}

/// Server-generated key; the plaintext is returned exactly once.
async fn new_key(
    State(s): State<S>,
    edit: Edit,
    body: Result<Json<NewKeyReq>, JsonRejection>,
) -> Response {
    let Ok(Json(req)) = body else {
        return err(
            StatusCode::BAD_REQUEST,
            "body must be JSON with label and optional quota_share_percent / allowed_accounts",
        );
    };
    let share = req.quota_share_percent;
    if let Some(error) = share_error(share) {
        return error;
    }
    let allowed = match allowlist_check(&s, req.allowed_accounts).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    let label = req.label.trim().to_string();
    let ok = !matches!(label.as_str(), "" | "." | "..")
        && label.len() <= 64
        && label
            .chars()
            .all(|c| c.is_alphanumeric() || "-_.@".contains(c));
    if !ok {
        return err(
            StatusCode::BAD_REQUEST,
            "label: 1-64 letters, digits, - _ . @ (except . and ..)",
        );
    }
    if s.st.config.keys().iter().any(|k| k.label == label) {
        return err(StatusCode::CONFLICT, "label already exists");
    }
    let new = gen_key();
    let (write_label, write_key) = (label.clone(), new.clone());
    let limits = KeyLimits {
        share,
        allowed: allowed.clone(),
    };
    match s
        .write_and_apply(edit, "admin:key-add", move |text| {
            add_key(text, &write_label, &write_key, &limits)
        })
        .await
    {
        Ok(r) => {
            let version = r.version;
            with_etag(
                Json(json!({"ok": true, "label": label, "key": new, "version": version, "quota_share_percent": share, "allowed_accounts": allowed}))
                    .into_response(),
                &version,
            )
        }
        Err(e) => e.into_response(),
    }
}

async fn put_key_limit(
    State(s): State<S>,
    edit: Edit,
    AxPath(label): AxPath<String>,
    body: Result<Json<KeyLimitReq>, JsonRejection>,
) -> Response {
    let Ok(Json(req)) = body else {
        return err(
            StatusCode::BAD_REQUEST,
            "body must contain exactly quota_share_percent and allowed_accounts (null clears)",
        );
    };
    let share = req.quota_share_percent;
    if let Some(error) = share_error(share) {
        return error;
    }
    let allowed = match allowlist_check(&s, req.allowed_accounts).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    let result = s
        .write_and_apply(edit, "admin:key-limit", move |text| {
            change_key(
                text,
                &label,
                KeyChange::Limits(KeyLimits { share, allowed }),
            )
        })
        .await;
    after_write(&s, result)
}

async fn delete_key(State(s): State<S>, edit: Edit, AxPath(label): AxPath<String>) -> Response {
    let result = s
        .write_and_apply(edit, "admin:key-delete", move |text| {
            change_key(text, &label, KeyChange::Remove)
        })
        .await;
    after_write(&s, result)
}

#[cfg(test)]
mod tests;
