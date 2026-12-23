//! TOML config (see README "Config example (v3)").
use crate::types::AccountId;
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("read {0}: {1}")]
    Read(PathBuf, std::io::Error),
    /// Source line is dropped so secrets in the broken TOML never reach logs or the admin API.
    #[error("{}", format_parse(.0))]
    Parse(#[from] toml::de::Error),
    #[error("invalid: {0}")]
    Invalid(String),
}

fn format_parse(e: &toml::de::Error) -> String {
    let head = e.to_string();
    let loc = head.lines().next().unwrap_or("TOML parse error");
    format!("{loc}: {}", e.message())
}

/// Operator-facing form of a config error: no raw config line (and thus no secrets).
pub fn config_error_view(e: &ConfigError) -> String {
    e.to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Strategy {
    #[default]
    RoundRobin,
    WeightedRoundRobin,
    FillFirst,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum RebindOn {
    Any,
    #[default]
    Quota,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct RoutingConfig {
    pub strategy: Strategy,
    pub session_affinity: bool,
    /// e.g. "1h", "30m", "90s".
    pub session_affinity_ttl: String,
    pub session_affinity_subagents: bool,
    pub session_affinity_rebind_on: RebindOn,
    /// Used fraction (0..=1) at/over which an account gets no *new* sessions.
    /// 0 (default) disables proactive avoidance: accounts are switched only on
    /// upstream errors (429 / usage_limit cooldown + transparent failover).
    pub quota_avoid_threshold: f64,
    /// When every candidate account is cooling down and the first one recovers within this
    /// many seconds, the request is held and routed once it recovers. 0 = answer at once.
    pub cooldown_wait_secs: u64,
}
pub const MAX_COOLDOWN_WAIT_SECS: u64 = 120;
impl Default for RoutingConfig {
    fn default() -> Self {
        Self {
            strategy: Strategy::RoundRobin,
            session_affinity: true,
            session_affinity_ttl: "24h".into(),
            session_affinity_subagents: true,
            session_affinity_rebind_on: RebindOn::Quota,
            quota_avoid_threshold: 0.0,
            cooldown_wait_secs: 20,
        }
    }
}
impl RoutingConfig {
    pub fn ttl(&self) -> Result<Duration, ConfigError> {
        parse_duration(&self.session_affinity_ttl)
    }
}

/// Codex's default `stream_idle_timeout_ms` (300 000 ms) for SSE and WebSocket streams.
pub const CODEX_STREAM_IDLE_SECS: u64 = 300;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct UpstreamOpts {
    /// Internal clock scale for socket-based tests; never accepted or emitted by serde.
    #[serde(skip, default = "default_time_unit")]
    pub time_unit: Duration,
    pub stream_idle_timeout_secs: u64,
    /// Per HTTP attempt: sending the request and waiting for response headers. Successful
    /// streaming bodies keep their separate idle timeout, without an absolute generation limit.
    pub response_header_timeout_secs: u64,
    /// Cumulative credentials, headers, error-read and retry budget; successful streams are excluded.
    pub preparation_timeout_secs: u64,
    /// Transport/408/5xx failover budget; quota, overload and WS use separate rules.
    pub max_attempts: u32,
    pub connect_timeout_secs: u64,
    /// Compress plaintext POST /responses like Codex; preserve pre-encoded bodies.
    pub compress_requests: bool,
    /// Direct Responses negotiate gzip and decode before inspection; retries retain this policy.
    pub gzip_responses: bool,
    /// Replay per-account ChatGPT infrastructure cookies; client cookies remain isolated.
    pub cloudflare_cookies: bool,
    /// Cooldown (seconds) after 3 consecutive upstream 5xx on one account; `Retry-After`
    /// overrides it, capped at 60. 0 = never cool on 5xx. The last usable account is never cooled.
    pub transient_cooldown_secs: u64,
    /// Consecutive overloaded answers (`server_is_overloaded` / `slow_down` / "at capacity")
    /// on one account and model before cooling that pair. 0 = never cool on overload.
    pub overload_streak: u32,
    /// First overload cooldown (seconds); doubles until the model delivers content.
    pub overload_cooldown_secs: u64,
    pub overload_cooldown_max_secs: u64,
    /// One jittered pre-output retry when all usable accounts overload; 0 disables it.
    pub overload_retry_wait_secs: u64,
    /// Account cooldown (seconds) after an upstream 402 `deactivated_workspace` (the ChatGPT
    /// workspace was deactivated); the request moves to another account. 0 = never cool.
    pub deactivated_cooldown_secs: u64,
    /// Account cooldown (seconds) after any other upstream 402 (payment / billing problem);
    /// the request moves to another account. 0 = never cool.
    pub payment_required_cooldown_secs: u64,
    /// Cooldown (seconds) of one model on one account after an upstream 404 that does not say
    /// the model is unsupported (`Retry-After` wins); the request moves to another account.
    /// A 404 that explicitly names the model as unsupported always cools it for 12 h.
    /// 0 = never cool on such a 404.
    pub not_found_cooldown_secs: u64,
}
fn default_time_unit() -> Duration {
    Duration::from_secs(1)
}

impl Default for UpstreamOpts {
    fn default() -> Self {
        Self {
            time_unit: default_time_unit(),
            stream_idle_timeout_secs: 300,
            response_header_timeout_secs: 300,
            preparation_timeout_secs: 600,
            max_attempts: 1,
            connect_timeout_secs: 30,
            compress_requests: true,
            gzip_responses: true,
            cloudflare_cookies: false,
            transient_cooldown_secs: 15,
            overload_streak: 2,
            overload_cooldown_secs: 120,
            overload_cooldown_max_secs: 600,
            overload_retry_wait_secs: 3,
            deactivated_cooldown_secs: 86_400,
            payment_required_cooldown_secs: 1_800,
            not_found_cooldown_secs: 600,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ImagesConfig {
    pub enabled: bool,
    /// Retired. Accepted only when reading older configuration files.
    #[serde(default, skip_serializing)]
    pub main_model: String,
    /// `originator` sent for Images API requests from non-Codex clients (absent header only).
    pub default_originator: String,
    /// `User-Agent` for non-Codex clients (used when the client UA does not start with "codex").
    pub default_user_agent: String,
}
/// Codex CLI version the gateway presents (default `User-Agent`, models `client_version`) and
/// whose error handling it mirrors. The TLS / h2 fingerprint is checked separately
/// (Cargo.toml, scripts/fp-check.sh, which records the last compared release).
pub const PINNED_CODEX_VERSION: &str = "0.179.0";
impl Default for ImagesConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            main_model: String::new(),
            default_originator: "codex_exec".into(),
            default_user_agent: format!("codex_exec/{PINNED_CODEX_VERSION}"),
        }
    }
}

/// Built-in management page at `/ui` plus the management (`/admin/v1/*`) and usage
/// (`/usage/v1/*`) APIs, authenticated by UI users (`users_path`), never by API keys.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct UiConfig {
    pub enabled: bool,
    /// SQLite database of management users and roles (`-wal` / `-shm` siblings live next to
    /// it). Restart-only; never editable from the page.
    pub users_path: PathBuf,
    pub session_idle_ttl: String,
    pub session_max_ttl: String,
    /// Background refresh of the reset-credit lists (read-only GET): shortest gap between two
    /// rounds, minutes. `0` = only on demand; when on, `1..=60`. Each next round is drawn at
    /// random between this and [`Self::reset_credits_refresh_max_mins`].
    pub reset_credits_refresh_mins: u64,
    /// Longest gap for the reset-credit refresh, minutes. `0` = same as the shortest (a fixed
    /// interval; what a config from before the range loads as); otherwise `min..=60`.
    pub reset_credits_refresh_max_mins: u64,
    /// Background 刷新额度 (`GET /wham/usage`) for accounts with the per-account switch on:
    /// shortest gap between two refreshes of one account, minutes. `0` = only on demand; when
    /// on, `1..=60`. Every account draws its own next time at random in the range, so accounts
    /// do not refresh in lockstep. Codex TUI polls one account adaptively (60/30/15/5 s,
    /// no jitter); the page fills 5–10 min when switched on.
    pub quota_refresh_mins: u64,
    /// Longest gap for 刷新额度, minutes. `0` = same as the shortest (fixed interval);
    /// otherwise `min..=60`.
    pub quota_refresh_max_mins: u64,
    /// Automatic use (accounts with the per-account switch on): use a card this many minutes
    /// before it expires. `5..=1440`.
    pub reset_credits_auto_lead_mins: u64,
}
/// A background refresh range in minutes: `None` = off (`min == 0`), else `(min, max)` with
/// `max == 0` read as `min` (fixed interval).
pub fn refresh_range(min: u64, max: u64) -> Option<(u64, u64)> {
    (min > 0).then_some((min, if max == 0 { min } else { max }))
}

impl UiConfig {
    /// Management session limits, shared by validation and live authorization.
    pub fn session_ttls(&self) -> Result<(Duration, Duration), ConfigError> {
        let idle = parse_duration(&self.session_idle_ttl)?;
        let max = parse_duration(&self.session_max_ttl)?;
        if idle.as_secs() < 300 || idle > max || max.as_secs() > 720 * 3600 {
            return Err(ConfigError::Invalid(
                "expected 5m <= ui.session_idle_ttl <= ui.session_max_ttl <= 720h".into(),
            ));
        }
        Ok((idle, max))
    }

    /// Reset-credit listing refresh range (minutes), `None` = only on demand.
    pub fn reset_credits_refresh_range(&self) -> Option<(u64, u64)> {
        refresh_range(
            self.reset_credits_refresh_mins,
            self.reset_credits_refresh_max_mins,
        )
    }
    /// 刷新额度 background range (minutes), `None` = off.
    pub fn quota_refresh_range(&self) -> Option<(u64, u64)> {
        refresh_range(self.quota_refresh_mins, self.quota_refresh_max_mins)
    }
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            users_path: PathBuf::from("~/.ciallopa/users.db"),
            session_idle_ttl: "12h".into(),
            session_max_ttl: "168h".into(),
            reset_credits_refresh_mins: 0,
            reset_credits_refresh_max_mins: 0,
            quota_refresh_mins: 0,
            quota_refresh_max_mins: 0,
            reset_credits_auto_lead_mins: 10,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct LogConfig {
    pub level: String,
    /// Replace email addresses with `[email]` in stderr (docker logs). Default on.
    pub redact_emails: bool,
}
impl Default for LogConfig {
    fn default() -> Self {
        Self {
            level: "info".into(),
            redact_emails: true,
        }
    }
}

/// Table form of a client key: `{ label = "laptop", key = "sk-...", quota_share_percent = 30,
/// allowed_accounts = ["alice@example.com-plus"] }`. Unknown fields are rejected, so a typo
/// such as `allowed_acount` fails closed instead of leaving the key unrestricted.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LabeledKey {
    pub label: String,
    pub key: String,
    /// Deprecated and ignored at runtime; kept deserialize-only so legacy configs load cleanly.
    #[serde(default, skip_serializing)]
    pub admin: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_share_percent: Option<u8>,
    /// Accounts this key may be routed to; `None` = every account. Never empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_accounts: Option<Vec<String>>,
}

/// One client key. Config accepts a plain string (label = `key-<sha256(key)[:8]>`) or a
/// [`LabeledKey`] table. API keys only authenticate the forwarding routes (`/v1/*`,
/// `/backend-api/*`, `/api/codex/*`); the management page uses UI users.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum ApiKeyEntry {
    Plain(String),
    Labeled(LabeledKey),
}

/// Strings are plain keys and maps go straight to [`LabeledKey`], so its exact
/// `unknown field` error reaches the operator (an `untagged` derive would hide it).
impl<'de> Deserialize<'de> for ApiKeyEntry {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Entry;
        impl<'de> serde::de::Visitor<'de> for Entry {
            type Value = ApiKeyEntry;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a key string or a { label, key } table")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<ApiKeyEntry, E> {
                Ok(ApiKeyEntry::Plain(v.to_string()))
            }
            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<ApiKeyEntry, E> {
                Ok(ApiKeyEntry::Plain(v))
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                m: M,
            ) -> Result<ApiKeyEntry, M::Error> {
                LabeledKey::deserialize(serde::de::value::MapAccessDeserializer::new(m))
                    .map(ApiKeyEntry::Labeled)
            }
        }
        d.deserialize_any(Entry)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct ApiKey {
    pub label: String,
    pub key: String,
    /// SHA-256 of `key`: identifies the secret across reloads even when a label is reused.
    pub key_digest: [u8; 32],
    pub quota_share_percent: Option<u8>,
    /// Sorted, deduplicated list of allowed account IDs; `None` = unrestricted.
    pub allowed_accounts: Option<Arc<[AccountId]>>,
}
impl std::fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiKey")
            .field("label", &self.label)
            .field("key", &"<redacted>")
            .field("quota_share_percent", &self.quota_share_percent)
            .field(
                "allowed_accounts_count",
                &self.allowed_accounts.as_ref().map(|a| a.len()),
            )
            .finish()
    }
}
impl ApiKey {
    /// Whether this key may be routed to `account_id`.
    pub fn allows(&self, account_id: &str) -> bool {
        self.allowed_accounts
            .as_ref()
            .is_none_or(|list| list.iter().any(|a| a == account_id))
    }
}

/// Account id syntax (the auth file stem): printable ASCII without `/`, `\`, `%` or a leading
/// dot, at most 200 bytes.
pub fn valid_account_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 200
        && !id.starts_with('.')
        && !id.contains('/')
        && !id.contains('\\')
        && id != ".."
        && id.bytes().all(|b| b.is_ascii_graphic() && b != b'%')
}

/// Trimmed, sorted and deduplicated allowlist.
pub fn canonical_accounts<S: AsRef<str>>(ids: &[S]) -> Vec<AccountId> {
    let mut out: Vec<AccountId> = ids.iter().map(|s| s.as_ref().trim().to_string()).collect();
    out.sort();
    out.dedup();
    out
}

/// Default label for an unlabeled key: never the key itself.
pub fn default_key_label(key: &str) -> String {
    use sha2::Digest;
    let d = sha2::Sha256::digest(key.as_bytes());
    let hex: String = d.iter().take(4).map(|b| format!("{b:02x}")).collect();
    format!("key-{hex}")
}

fn key_digest(key: &str) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(key.as_bytes()).into()
}

impl ApiKeyEntry {
    pub fn resolve(&self) -> ApiKey {
        match self {
            ApiKeyEntry::Plain(k) => ApiKey {
                label: default_key_label(k),
                key: k.clone(),
                key_digest: key_digest(k),
                quota_share_percent: None,
                allowed_accounts: None,
            },
            ApiKeyEntry::Labeled(k) => ApiKey {
                label: k.label.trim().to_string(),
                key: k.key.clone(),
                key_digest: key_digest(&k.key),
                quota_share_percent: k.quota_share_percent,
                allowed_accounts: k
                    .allowed_accounts
                    .as_deref()
                    .map(|a| canonical_accounts(a).into()),
            },
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct UsageConfig {
    pub enabled: bool,
    /// SQLite file (WAL mode; `-wal`/`-shm` siblings are created next to it).
    pub path: PathBuf,
    /// Raw rows older than this are purged (hourly). 0 = keep forever.
    pub retention_days: u32,
    /// Bounded in-memory queue between the proxy and the writer thread; full = drop + count.
    pub queue_size: usize,
    /// Max rows per write transaction.
    pub batch_size: usize,
    /// Max time a record waits in the writer before its batch is committed.
    pub flush_ms: u64,
    /// Local price table for notional cost. Missing file ⇒ every cost is null (unpriced).
    pub prices: PathBuf,
}

impl Default for UsageConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            path: PathBuf::from("~/.ciallopa/usage.db"),
            retention_days: 90,
            queue_size: 8192,
            batch_size: 256,
            flush_ms: 50,
            prices: PathBuf::from("~/.ciallopa/prices.toml"),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub listen: SocketAddr,
    /// Static client keys (Bearer or x-api-key). Empty = reject everything but /healthz.
    /// Plain strings or `[[api_keys]] label = "..." key = "..."`; see [`Config::keys`].
    pub api_keys: Vec<ApiKeyEntry>,
    /// Name of this proxy instance in usage records. Default: hostname.
    pub instance_id: String,
    pub upstream: String,
    pub auth_dir: PathBuf,
    /// Global egress proxy: http://, https://, socks5://, socks5h://. Empty = direct.
    /// `socks5://` is used as `socks5h://` (host names are resolved by the proxy).
    pub proxy_url: String,
    /// Use `proxy_url`. Off keeps the address but connects directly. Missing key = on.
    pub proxy_enabled: bool,
    /// Allow IPv6 for direct upstream connections and for reaching the proxy host (Happy
    /// Eyeballs). `false` (default): IPv4 only. Target DNS behind a proxy is the proxy's.
    pub ipv6: bool,
    /// Incoming HTTP request body limit in MiB (default 64, the WebSocket message limit).
    pub max_body_mb: u64,
    /// Total MiB of HTTP request bodies buffered at once across all forwarding requests
    /// (default 256; 0 = unlimited). A body reserves its declared length before it is read,
    /// waits up to 1 s for room, then gets 503 `gateway_busy`. Must be 0 or ≥ `max_body_mb`.
    pub max_buffered_body_mb: u64,
    /// Simultaneous forwarded HTTP requests and WebSocket connections. Zero disables
    /// rejection, but existing requests are still counted for reload and shutdown.
    pub max_inflight_requests: usize,
    /// Accept a client's `permessage-deflate` offer on the Responses WebSocket (RFC 7692;
    /// Codex always offers it). Read at each handshake; open connections keep what they
    /// negotiated. Off, or without an offer, the client leg is uncompressed.
    pub ws_compression: bool,
    /// Client WebSocket connections open at once, including idle ones (default 24; 0 =
    /// unlimited). Each one can hold several copies of its largest message (receive,
    /// inflate and send buffers) before the message can be counted in
    /// `max_buffered_body_mb`, so this and `ws_max_message_mb` bound WebSocket memory. A
    /// handshake over the cap gets 503 `gateway_busy` (`Retry-After: 3`); Codex retries,
    /// then uses HTTP for that session. Read at each handshake.
    pub ws_max_connections: usize,
    /// Largest client WebSocket message in MiB after decompression (default 16, 1..=4096).
    /// A larger message closes the connection with 1009; Codex retries, then uses HTTP,
    /// where `max_body_mb` applies. Read at each handshake.
    pub ws_max_message_mb: u64,
    /// Seconds running HTTP/SSE responses and WebSocket turns may still finish after
    /// SIGTERM (default 5, 0..=60; read when the signal arrives). Idle WebSockets and
    /// keep-alive connections close at once. A Responses stream or WS turn still running at
    /// the deadline gets what upstream already sent, then a retryable `response.failed`
    /// (`gateway_restarting`, `retry-after: 2`) so Codex replays it on the restarted gateway.
    /// The listener is closed meanwhile, so a restart is unavailable for up to this long.
    pub shutdown_drain_secs: u64,
    pub routing: RoutingConfig,
    pub upstream_opts: UpstreamOpts,
    pub images: ImagesConfig,
    pub log: LogConfig,
    pub usage: UsageConfig,
    pub ui: UiConfig,
    /// Deprecation notes for retired keys stripped by [`Config::parse`].
    #[serde(skip)]
    retired_advisories: Vec<String>,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            listen: SocketAddr::from(([127, 0, 0, 1], 8317)),
            api_keys: vec![],
            instance_id: String::new(),
            upstream: "https://chatgpt.com/backend-api".into(),
            auth_dir: PathBuf::from("~/.ciallopa/auths"),
            proxy_url: String::new(),
            proxy_enabled: true,
            ipv6: false,
            max_body_mb: 64,
            max_buffered_body_mb: 256,
            max_inflight_requests: 64,
            ws_compression: true,
            ws_max_connections: 24,
            ws_max_message_mb: 16,
            shutdown_drain_secs: 5,
            routing: RoutingConfig::default(),
            upstream_opts: UpstreamOpts::default(),
            images: ImagesConfig::default(),
            log: LogConfig::default(),
            usage: UsageConfig::default(),
            ui: UiConfig::default(),
            retired_advisories: Vec::new(),
        }
    }
}

/// Retired `(section, key, advisory)`: removed before strict deserialization so older files
/// keep loading; every other unknown key still fails.
const RETIRED: &[(&str, &str, Option<&str>)] = &[
    ("usage", "quota_weights", None),
    (
        "ui",
        "allow_config_write",
        Some("ui.allow_config_write is retired and ignored; write permissions are now controlled by user roles (root / admin / viewer)"),
    ),
    (
        "ui",
        "allow_reset_consume",
        Some("ui.allow_reset_consume is retired and ignored; manual reset-credit consume is now controlled by user roles (root / admin)"),
    ),
];

/// The placeholder key in `config.example.toml`. A config that still contains it is rejected
/// (it is an admin key everyone can read in the repository).
pub const EXAMPLE_API_KEY: &str = "sk-cpa-change-me-0123456789";

impl Config {
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let s = std::fs::read_to_string(path).map_err(|e| ConfigError::Read(path.into(), e))?;
        Self::parse(&s)
    }
    pub fn parse(s: &str) -> Result<Self, ConfigError> {
        // Ignore only the retired keys. Keep strict unknown-key checks everywhere else.
        let mut retired = Vec::new();
        let mut c: Config = if RETIRED.iter().any(|(_, key, _)| s.contains(key)) {
            let mut doc: toml::Table = toml::from_str(s)?;
            for (section, key, note) in RETIRED {
                let removed = doc
                    .get_mut(*section)
                    .and_then(toml::Value::as_table_mut)
                    .and_then(|t| t.remove(*key));
                if let (Some(_), Some(note)) = (removed, note) {
                    retired.push((*note).to_string());
                }
            }
            doc.try_into()?
        } else {
            toml::from_str(s)?
        };
        c.retired_advisories = retired;
        c.auth_dir = expand_tilde(&c.auth_dir);
        c.usage.path = expand_tilde(&c.usage.path);
        c.usage.prices = expand_tilde(&c.usage.prices);
        c.ui.users_path = expand_tilde(&c.ui.users_path);
        for entry in &mut c.api_keys {
            if let ApiKeyEntry::Labeled(k) = entry {
                if let Some(list) = &mut k.allowed_accounts {
                    if !list.is_empty() {
                        *list = canonical_accounts(list);
                    }
                }
            }
        }
        if c.instance_id.trim().is_empty() {
            c.instance_id = hostname();
        }
        c.validate()?;
        Ok(c)
    }
    /// Valid but likely unintended settings, logged as warnings at startup and on reload.
    pub fn advisories(&self) -> Vec<String> {
        let mut out = Vec::new();
        let idle = self.upstream_opts.stream_idle_timeout_secs;
        if idle > CODEX_STREAM_IDLE_SECS {
            out.push(format!(
                "upstream_opts.stream_idle_timeout_secs ({idle}s) is above the Codex client's \
                 stream idle timeout ({CODEX_STREAM_IDLE_SECS}s): a silent upstream makes Codex \
                 disconnect first, so the turn is recorded as client_closed (Codex retries) \
                 instead of idle_timeout"
            ));
        }
        out.extend(self.retired_advisories.iter().cloned());
        for entry in &self.api_keys {
            if let ApiKeyEntry::Labeled(k) = entry {
                if k.admin.is_some() {
                    out.push(format!(
                        "api_keys {:?}: `admin` is deprecated and ignored; API keys only access /v1 forwarding routes (manage UI users at /ui/users)",
                        k.label.trim()
                    ));
                }
            }
        }
        out
    }
    pub fn validate(&self) -> Result<(), ConfigError> {
        if !(1..=4096).contains(&self.max_body_mb) {
            return Err(ConfigError::Invalid(
                "max_body_mb must be in 1..=4096".into(),
            ));
        }
        let budget = self.max_buffered_body_mb;
        if budget != 0 && !(self.max_body_mb..=65536).contains(&budget) {
            return Err(ConfigError::Invalid(
                "max_buffered_body_mb must be 0 or in max_body_mb..=65536".into(),
            ));
        }
        if self.shutdown_drain_secs > 60 {
            return Err(ConfigError::Invalid(
                "shutdown_drain_secs must be in 0..=60".into(),
            ));
        }
        if !(1..=4096).contains(&self.ws_max_message_mb) {
            return Err(ConfigError::Invalid(
                "ws_max_message_mb must be in 1..=4096".into(),
            ));
        }
        self.routing.ttl()?;
        self.ui.session_ttls()?;
        if self.ui.users_path.as_os_str().is_empty() {
            return Err(ConfigError::Invalid(
                "ui.users_path must not be empty".into(),
            ));
        }
        if !(5..=1440).contains(&self.ui.reset_credits_auto_lead_mins) {
            return Err(ConfigError::Invalid(
                "ui.reset_credits_auto_lead_mins must be in 5..=1440".into(),
            ));
        }
        for (name, min, max) in [
            (
                "ui.reset_credits_refresh",
                self.ui.reset_credits_refresh_mins,
                self.ui.reset_credits_refresh_max_mins,
            ),
            (
                "ui.quota_refresh",
                self.ui.quota_refresh_mins,
                self.ui.quota_refresh_max_mins,
            ),
        ] {
            if min != 0 && !(1..=60).contains(&min) {
                return Err(ConfigError::Invalid(format!(
                    "{name}_mins must be 0 (off) or in 1..=60, got {min}"
                )));
            }
            if max != 0 && !(1..=60).contains(&max) {
                return Err(ConfigError::Invalid(format!(
                    "{name}_max_mins must be 0 (= {name}_mins) or in 1..=60, got {max}"
                )));
            }
            if min != 0 && max != 0 && max < min {
                return Err(ConfigError::Invalid(format!(
                    "{name}_max_mins ({max}) must not be less than {name}_mins ({min})"
                )));
            }
        }
        if !(0.0..=1.0).contains(&self.routing.quota_avoid_threshold) {
            return Err(ConfigError::Invalid(
                "routing.quota_avoid_threshold must be in 0..=1".into(),
            ));
        }
        if self.routing.cooldown_wait_secs > MAX_COOLDOWN_WAIT_SECS {
            return Err(ConfigError::Invalid(format!(
                "routing.cooldown_wait_secs must be in 0..={MAX_COOLDOWN_WAIT_SECS}"
            )));
        }
        if !self.proxy_url.is_empty() {
            let ok = ["http://", "https://", "socks5://", "socks5h://"]
                .iter()
                .any(|p| self.proxy_url.starts_with(p));
            if !ok {
                return Err(ConfigError::Invalid(
                    "proxy_url scheme must be http/https/socks5/socks5h".into(),
                ));
            }
        }
        for entry in &self.api_keys {
            let ApiKeyEntry::Labeled(k) = entry else {
                continue;
            };
            let Some(raw) = &k.allowed_accounts else {
                continue;
            };
            if raw.is_empty() {
                return Err(ConfigError::Invalid(format!(
                    "api_keys {:?} allowed_accounts must not be empty; omit allowed_accounts for unrestricted access",
                    k.label.trim()
                )));
            }
            if let Some(bad) = raw.iter().find(|id| !valid_account_id(id.trim())) {
                return Err(ConfigError::Invalid(format!(
                    "api_keys {:?} allowed_accounts has an invalid account id {bad:?}",
                    k.label.trim()
                )));
            }
        }
        let keys = self.keys();
        if keys.iter().any(|k| k.key.len() < 16) {
            return Err(ConfigError::Invalid(
                "api_keys entries must be >= 16 chars".into(),
            ));
        }
        let mut seen = std::collections::HashSet::new();
        for k in &keys {
            if matches!(k.quota_share_percent, Some(0 | 101..)) {
                return Err(ConfigError::Invalid(
                    "api_keys quota_share_percent must be 1..=100".into(),
                ));
            }
            if k.label.is_empty() || k.label.len() > 64 {
                return Err(ConfigError::Invalid(
                    "api_keys label must be 1..=64 chars".into(),
                ));
            }
            if !seen.insert(k.label.as_str()) {
                return Err(ConfigError::Invalid(format!(
                    "duplicate api_keys label {:?}",
                    k.label
                )));
            }
        }
        if keys.iter().any(|k| k.key == EXAMPLE_API_KEY) {
            return Err(ConfigError::Invalid(format!(
                "api_keys contains the example key {EXAMPLE_API_KEY}; replace it with a key of your own (`ciallopa init` writes a config with a random one)"
            )));
        }
        let mut uniq = std::collections::HashSet::new();
        if !keys.iter().all(|k| uniq.insert(k.key.as_str())) {
            return Err(ConfigError::Invalid("duplicate api_keys key".into()));
        }
        if self.usage.enabled && (self.usage.queue_size == 0 || self.usage.batch_size == 0) {
            return Err(ConfigError::Invalid(
                "usage.queue_size and usage.batch_size must be >= 1".into(),
            ));
        }
        crate::logging::validate_level(&self.log.level).map_err(ConfigError::Invalid)?;
        if self.upstream_opts.max_attempts == 0 {
            return Err(ConfigError::Invalid(
                "upstream_opts.max_attempts must be >= 1".into(),
            ));
        }
        for (key, value) in [
            (
                "response_header_timeout_secs",
                self.upstream_opts.response_header_timeout_secs,
            ),
            (
                "preparation_timeout_secs",
                self.upstream_opts.preparation_timeout_secs,
            ),
        ] {
            if !(1..=86_400).contains(&value) {
                return Err(ConfigError::Invalid(format!(
                    "upstream_opts.{key} must be in 1..=86400"
                )));
            }
        }
        Ok(())
    }
}

impl Config {
    /// The egress proxy actually used: `proxy_url` when `proxy_enabled` and non-empty
    /// (`socks5://` normalized to `socks5h://`), else `""` (direct).
    pub fn effective_proxy(&self) -> String {
        if self.proxy_enabled {
            normalize_proxy_url(&self.proxy_url)
        } else {
            String::new()
        }
    }
}

/// `socks5://…` → `socks5h://…` (DNS through the proxy on every path); others unchanged.
pub fn normalize_proxy_url(u: &str) -> String {
    let u = u.trim();
    match u.strip_prefix("socks5://") {
        Some(rest) => format!("socks5h://{rest}"),
        None => u.to_string(),
    }
}

impl Config {
    /// Resolved client keys with labels (labels default to `key-<sha256 prefix>`).
    pub fn keys(&self) -> Vec<ApiKey> {
        self.api_keys.iter().map(ApiKeyEntry::resolve).collect()
    }
}

/// `/proc/sys/kernel/hostname`, `$HOSTNAME`, else "ciallopa".
pub fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .or_else(|| std::env::var("HOSTNAME").ok())
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .map(|h| h.trim().to_string())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "ciallopa".into())
}

pub fn parse_duration(s: &str) -> Result<Duration, ConfigError> {
    let s = s.trim();
    let bad = || ConfigError::Invalid(format!("bad duration {s:?} (use 90s/30m/1h)"));
    let (num, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).ok_or_else(bad)?);
    let n: u64 = num.parse().map_err(|_| bad())?;
    let secs = match unit {
        "s" => n,
        "m" => n.checked_mul(60).ok_or_else(bad)?,
        "h" => n.checked_mul(3600).ok_or_else(bad)?,
        _ => return Err(bad()),
    };
    Ok(Duration::from_secs(secs))
}

/// Data dir of the old project name (`cpa-lite`), used as a fallback only.
pub const LEGACY_DIR: &str = ".cpa-lite";
/// Current data dir under `$HOME`.
pub const DATA_DIR: &str = ".ciallopa";

static LEGACY_USED: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// `Some(old dir)` when a `~/.ciallopa/…` path was redirected to the legacy `~/.cpa-lite`
/// (log a hint after logging is up).
pub fn legacy_dir_in_use() -> Option<&'static Path> {
    LEGACY_USED.get().map(PathBuf::as_path)
}

fn expand_tilde(p: &Path) -> PathBuf {
    match (p.strip_prefix("~"), std::env::var_os("HOME")) {
        (Ok(rest), Some(home)) => {
            let home = PathBuf::from(home);
            let (out, legacy) = resolve_home(&home, rest, |d| d.exists());
            if legacy {
                let _ = LEGACY_USED.set(home.join(LEGACY_DIR));
            }
            out
        }
        _ => p.to_path_buf(),
    }
}

/// `~/.ciallopa/x` → `$HOME/.cpa-lite/x` iff `~/.ciallopa` is missing and `~/.cpa-lite` exists.
fn resolve_home(home: &Path, rest: &Path, exists: impl Fn(&Path) -> bool) -> (PathBuf, bool) {
    if let Ok(sub) = rest.strip_prefix(DATA_DIR) {
        let (new, old) = (home.join(DATA_DIR), home.join(LEGACY_DIR));
        if !exists(&new) && exists(&old) {
            return (old.join(sub), true);
        }
    }
    (home.join(rest), false)
}

/// `CIALLOPA_<name>`, falling back to the legacy `CPA_LITE_<name>`; the bool says the old
/// name was used.
pub fn env_var(name: &str) -> Option<(String, bool)> {
    if let Ok(v) = std::env::var(format!("CIALLOPA_{name}")) {
        return Some((v, false));
    }
    std::env::var(format!("CPA_LITE_{name}"))
        .ok()
        .map(|v| (v, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_compression_defaults_on_and_is_independent_of_upload_compression() {
        let defaults = Config::parse("").unwrap();
        assert!(defaults.upstream_opts.gzip_responses);
        let c = Config::parse("[upstream_opts]\ngzip_responses = false").unwrap();
        assert!(!c.upstream_opts.gzip_responses);
        assert!(c.upstream_opts.compress_requests);
        let c = Config::parse("[upstream_opts]\ncompress_requests = false").unwrap();
        assert!(c.upstream_opts.gzip_responses);
        assert!(!c.upstream_opts.compress_requests);
    }

    #[test]
    fn idle_above_codex_client_timeout_is_advised() {
        assert!(Config::default().advisories().is_empty());
        let c = Config::parse("[upstream_opts]\nstream_idle_timeout_secs = 300").unwrap();
        assert!(c.advisories().is_empty());
        let c = Config::parse("[upstream_opts]\nstream_idle_timeout_secs = 301").unwrap();
        let a = c.advisories();
        assert_eq!(a.len(), 1, "{a:?}");
        assert!(a[0].contains("stream_idle_timeout_secs (301s)"), "{a:?}");
        assert!(a[0].contains("300s"), "{a:?}");
        assert!(a[0].contains("client_closed"), "{a:?}");
    }

    #[test]
    fn shutdown_drain_defaults_to_five_seconds_and_is_bounded() {
        assert_eq!(Config::default().shutdown_drain_secs, 5);
        assert_eq!(Config::parse("").unwrap().shutdown_drain_secs, 5);
        for ok in [0, 60] {
            let c = Config::parse(&format!("shutdown_drain_secs = {ok}")).unwrap();
            assert_eq!(c.shutdown_drain_secs, ok);
        }
        let e = Config::parse("shutdown_drain_secs = 61").unwrap_err();
        assert!(e.to_string().contains("shutdown_drain_secs"), "{e}");
        let f = crate::settings::SCHEMA
            .iter()
            .find(|f| f.key == "shutdown_drain_secs")
            .expect("in the settings schema");
        assert!(f.editable && matches!(f.effect, crate::settings::Effect::Hot));
    }

    #[test]
    fn retired_quota_weights_do_not_relax_usage_validation() {
        let config =
            Config::parse("[usage]\nretention_days = 7\n[usage.quota_weights]\noutput = 3.5")
                .unwrap();
        assert_eq!(config.usage.retention_days, 7);
        assert!(serde_json::json!(config.usage)
            .get("quota_weights")
            .is_none());
        assert!(
            Config::parse("[usage]\nretenton_days = 7\n[usage.quota_weights]\noutput = 3.5")
                .is_err()
        );
    }

    #[test]
    fn ui_session_ttl_bounds() {
        let parse = |idle, max| {
            Config::parse(&format!(
                "[ui]\nsession_idle_ttl='{idle}'\nsession_max_ttl='{max}'"
            ))
        };
        assert!(parse("300s", "5m").is_ok());
        assert!(parse("720h", "720h").is_ok());
        for (idle, max) in [
            ("299s", "1h"),
            ("5m", "4m"),
            ("6m", "5m"),
            ("5m", "721h"),
            ("1d", "168h"),
            ("5m", "7d"),
            ("5m", "18446744073709551615h"),
        ] {
            assert!(parse(idle, max).is_err(), "{idle} {max}");
        }
    }

    #[test]
    fn example_key_is_rejected() {
        let e = Config::parse(&format!("api_keys = [\"{EXAMPLE_API_KEY}\"]")).unwrap_err();
        assert!(e.to_string().contains("example key"), "{e}");
        let e = Config::parse(&format!(
            "api_keys = [{{ label = \"a\", key = \"{EXAMPLE_API_KEY}\", admin = true }}]"
        ))
        .unwrap_err();
        assert!(e.to_string().contains("ciallopa init"), "{e}");
        assert!(Config::parse("api_keys = [\"sk-cpa-0123456789abcdef\"]").is_ok());
    }

    #[test]
    fn buffered_body_budget_must_fit_one_body() {
        assert_eq!(Config::default().max_buffered_body_mb, 256);
        assert_eq!(Config::default().ws_max_connections, 24);
        assert_eq!(Config::default().ws_max_message_mb, 16);
        assert!(Config::parse("ws_max_connections = 0\nws_max_message_mb = 4096").is_ok());
        for bad in ["ws_max_message_mb = 0", "ws_max_message_mb = 4097"] {
            let e = Config::parse(bad).unwrap_err();
            assert!(e.to_string().contains("ws_max_message_mb"), "{bad}: {e}");
        }
        assert!(Config::parse("max_buffered_body_mb = 0").is_ok());
        assert!(Config::parse("max_buffered_body_mb = 64").is_ok());
        assert!(Config::parse("max_body_mb = 8\nmax_buffered_body_mb = 8").is_ok());
        for bad in [
            "max_buffered_body_mb = 63",
            "max_body_mb = 512\nmax_buffered_body_mb = 256",
            "max_buffered_body_mb = 65537",
        ] {
            let e = Config::parse(bad).unwrap_err();
            assert!(e.to_string().contains("max_buffered_body_mb"), "{bad}: {e}");
        }
    }

    #[test]
    fn legacy_data_dir_fallback() {
        let h = Path::new("/h");
        let rest = Path::new(".ciallopa/usage.db");
        let has =
            |set: &'static [&'static str]| move |p: &Path| set.iter().any(|s| p == Path::new(s));
        // only the old dir exists → use it
        assert_eq!(
            resolve_home(h, rest, has(&["/h/.cpa-lite"])),
            (PathBuf::from("/h/.cpa-lite/usage.db"), true)
        );
        // new dir exists (or neither) → new dir
        assert_eq!(
            resolve_home(h, rest, has(&["/h/.ciallopa", "/h/.cpa-lite"])),
            (PathBuf::from("/h/.ciallopa/usage.db"), false)
        );
        assert_eq!(
            resolve_home(h, rest, has(&[])),
            (PathBuf::from("/h/.ciallopa/usage.db"), false)
        );
        // unrelated paths untouched
        assert!(!resolve_home(h, Path::new(".codex/auth.json"), has(&["/h/.cpa-lite"])).1);
    }

    #[test]
    fn defaults_bind_loopback() {
        let c = Config::parse("").unwrap();
        assert!(c.listen.ip().is_loopback());
        assert_eq!(c.routing.strategy, Strategy::RoundRobin);
        assert_eq!(c.routing.session_affinity_rebind_on, RebindOn::Quota);
        assert_eq!(c.routing.ttl().unwrap(), Duration::from_secs(24 * 3600));
        assert_eq!(c.ui.reset_credits_refresh_mins, 0);
        assert_eq!(c.ui.quota_refresh_mins, 0);
    }

    #[test]
    fn refresh_mins_zero_or_1_to_60() {
        assert!(
            Config::parse("[ui]\nreset_credits_refresh_mins = 0\nquota_refresh_mins = 0\n").is_ok()
        );
        assert!(
            Config::parse("[ui]\nreset_credits_refresh_mins = 5\nquota_refresh_mins = 60\n")
                .is_ok()
        );
        assert!(Config::parse("[ui]\nquota_refresh_mins = 61\n").is_err());
        assert!(Config::parse("[ui]\nreset_credits_refresh_mins = 61\n").is_err());
    }

    #[test]
    fn refresh_old_single_value_loads_as_fixed_interval() {
        // A config from v0.2.1 (one value per timer) loads unchanged: min == max.
        let c = Config::parse("[ui]\nreset_credits_refresh_mins = 15\nquota_refresh_mins = 5\n")
            .unwrap();
        assert_eq!(c.ui.reset_credits_refresh_max_mins, 0);
        assert_eq!(c.ui.quota_refresh_max_mins, 0);
        assert_eq!(c.ui.reset_credits_refresh_range(), Some((15, 15)));
        assert_eq!(c.ui.quota_refresh_range(), Some((5, 5)));
        // defaults: both off
        let d = Config::parse("").unwrap();
        assert_eq!(d.ui.quota_refresh_range(), None);
        assert_eq!(d.ui.reset_credits_refresh_range(), None);
        // a range
        let r =
            Config::parse("[ui]\nquota_refresh_mins = 5\nquota_refresh_max_mins = 10\n").unwrap();
        assert_eq!(r.ui.quota_refresh_range(), Some((5, 10)));
        // min == max is a fixed interval; off keeps a typed max without using it
        let f =
            Config::parse("[ui]\nquota_refresh_mins = 7\nquota_refresh_max_mins = 7\n").unwrap();
        assert_eq!(f.ui.quota_refresh_range(), Some((7, 7)));
        let o =
            Config::parse("[ui]\nquota_refresh_mins = 0\nquota_refresh_max_mins = 10\n").unwrap();
        assert_eq!(o.ui.quota_refresh_range(), None);
    }

    #[test]
    fn refresh_range_validation() {
        let e = |s: &str| match Config::parse(s) {
            Err(ConfigError::Invalid(m)) => m,
            other => panic!("{s}: {other:?}"),
        };
        let m = e("[ui]\nquota_refresh_mins = 10\nquota_refresh_max_mins = 5\n");
        assert!(
            m.contains("ui.quota_refresh_max_mins (5)") && m.contains("ui.quota_refresh_mins (10)"),
            "{m}"
        );
        let m = e("[ui]\nreset_credits_refresh_mins = 6\nreset_credits_refresh_max_mins = 3\n");
        assert!(m.contains("ui.reset_credits_refresh_max_mins (3)"), "{m}");
        let m = e("[ui]\nquota_refresh_mins = 5\nquota_refresh_max_mins = 61\n");
        assert!(
            m.contains("ui.quota_refresh_max_mins") && m.contains("61"),
            "{m}"
        );
        let m = e("[ui]\nreset_credits_refresh_max_mins = 90\n");
        assert!(m.contains("ui.reset_credits_refresh_max_mins"), "{m}");
        let m = e("[ui]\nquota_refresh_mins = 61\nquota_refresh_max_mins = 61\n");
        assert!(
            m.contains("ui.quota_refresh_mins must be 0 (off) or in 1..=60"),
            "{m}"
        );
    }

    #[test]
    fn parses_full() {
        let c = Config::parse(
            r#"listen = "127.0.0.1:9000"
api_keys = ["sk-cpa-0123456789abcdef"]
proxy_url = "socks5h://127.0.0.1:1080"
[routing]
strategy = "weighted-round-robin"
session_affinity_rebind_on = "any"
quota_avoid_threshold = 0.9
"#,
        )
        .unwrap();
        assert_eq!(c.routing.strategy, Strategy::WeightedRoundRobin);
        assert_eq!(c.api_keys.len(), 1);
    }

    #[test]
    fn quota_share_config_and_mask() {
        let key = "sk-test-quota-0123456789";
        let labeled = format!("[[api_keys]]\nlabel='rin'\nkey='{key}'");
        for share in [1, 50, 100] {
            for text in [
                format!("{labeled}\nquota_share_percent={share}"),
                format!("api_keys=[{{label='rin',key='{key}',quota_share_percent={share}}}]"),
            ] {
                let config = Config::parse(&text).unwrap();
                assert_eq!(config.keys()[0].quota_share_percent, Some(share));
                let masked = crate::settings::masked_values(&config);
                assert_eq!(masked["api_keys"][0]["quota_share_percent"], share);
                assert!(!serde_json::to_string(&masked).unwrap().contains(key));
            }
        }
        for value in ["0", "101", "-1", "50.5"] {
            let err =
                Config::parse(&format!("{labeled}\nquota_share_percent={value}")).unwrap_err();
            if matches!(value, "0" | "101") {
                assert!(err.to_string().contains("quota_share_percent"));
            }
        }
    }

    #[test]
    fn labeled_and_plain_keys() {
        let c = Config::parse(
            r#"instance_id = "nas"
api_keys = ["sk-plain-0123456789abcdef", { label = "laptop", key = "sk-laptop-0123456789" }]
"#,
        )
        .unwrap();
        let k = c.keys();
        assert!(k.iter().all(|k| k.quota_share_percent.is_none()));
        assert!(k.iter().all(|k| k.allowed_accounts.is_none()));
        assert_eq!(k[0].label, default_key_label("sk-plain-0123456789abcdef"));
        assert!(k[0].label.starts_with("key-") && k[0].label.len() == 12);
        assert!(!k[0].label.contains("sk-"));
        assert_eq!(k[1].label, "laptop");
        assert_eq!(c.instance_id, "nas");
        assert!(!format!("{:?}", k[1]).contains("sk-laptop"));
        let t = Config::parse("[[api_keys]]\nlabel = \"phone\"\nkey = \"sk-phone-0123456789ab\"\n")
            .unwrap();
        assert_eq!(t.keys()[0].label, "phone");
        assert!(!Config::parse("").unwrap().instance_id.is_empty());
        assert!(Config::parse(
            "api_keys = [{ label = \"a\", key = \"sk-0123456789abcdefg\" }, { label = \"a\", key = \"sk-0123456789abcdefh\" }]"
        )
        .is_err());
    }

    const KEY: &str = "sk-test-allow-0123456789";

    fn keyed(extra: &str) -> Result<Config, ConfigError> {
        Config::parse(&format!(
            "api_keys = [{{ label = \"k\", key = \"{KEY}\"{extra} }}]\n"
        ))
    }

    #[test]
    fn users_path_defaults_under_the_data_dir_and_must_not_be_empty() {
        let h = Path::new("/h");
        let rest = Path::new(".ciallopa/users.db");
        assert_eq!(
            resolve_home(h, rest, |_| false),
            (PathBuf::from("/h/.ciallopa/users.db"), false)
        );
        assert_eq!(
            resolve_home(h, rest, |p| p == Path::new("/h/.cpa-lite")),
            (PathBuf::from("/h/.cpa-lite/users.db"), true)
        );
        assert_eq!(
            UiConfig::default().users_path,
            PathBuf::from("~/.ciallopa/users.db")
        );
        assert!(!Config::parse("")
            .unwrap()
            .ui
            .users_path
            .as_os_str()
            .is_empty());
        let e = Config::parse("[ui]\nusers_path = \"\"").unwrap_err();
        assert!(e.to_string().contains("users_path"), "{e}");
        assert!(Config::parse("[ui]\nallow_config_writ = true").is_err());
    }

    #[test]
    fn retired_ui_flags_are_stripped_exactly_with_advisories() {
        let c =
            Config::parse("[ui]\nallow_config_write = true\nallow_reset_consume = false").unwrap();
        let a = c.advisories();
        assert_eq!(a.len(), 2, "{a:?}");
        assert!(
            a[0].starts_with("ui.allow_config_write is retired"),
            "{a:?}"
        );
        assert!(
            a[1].starts_with("ui.allow_reset_consume is retired"),
            "{a:?}"
        );
        let text = toml::to_string(&c).unwrap();
        assert!(!text.contains("allow_config_write") && !text.contains("allow_reset_consume"));
        // Only the exact (section, key) pairs are retired.
        assert!(Config::parse("allow_config_write = true").is_err());
        assert!(Config::parse("[usage]\nallow_reset_consume = true").is_err());
        let e = Config::parse("[ui]\nallow_config_write = true\nbogus = 1").unwrap_err();
        assert!(e.to_string().contains("bogus"), "{e}");
        // The substring check is only a hint: the table path keeps every other value.
        let c = Config::parse("instance_id = \"allow_config_write\"").unwrap();
        assert_eq!(c.instance_id, "allow_config_write");
        assert!(c.advisories().is_empty());
    }

    #[test]
    fn key_entries_fail_closed_on_unknown_fields_and_other_shapes() {
        for (typo, field) in [
            (", allowed_acount = [\"a\"]", "allowed_acount"),
            (", quota_share = 50", "quota_share"),
            (", enabled = false", "enabled"),
        ] {
            let e = keyed(typo).unwrap_err().to_string();
            assert!(e.contains(&format!("unknown field `{field}`")), "{e}");
            // Same through JSON (settings::effective / flatten round-trips).
            let json = serde_json::json!({"label": "k", "key": KEY, field: 1});
            let e = serde_json::from_value::<ApiKeyEntry>(json)
                .unwrap_err()
                .to_string();
            assert!(e.contains(&format!("unknown field `{field}`")), "{e}");
        }
        for bad in ["[1]", "[true]", "[[\"a\"]]"] {
            assert!(
                Config::parse(&format!("api_keys = {bad}")).is_err(),
                "{bad}"
            );
        }
        let plain: ApiKeyEntry = serde_json::from_value(serde_json::json!(KEY)).unwrap();
        assert!(matches!(plain, ApiKeyEntry::Plain(k) if k == KEY));
    }

    #[test]
    fn deprecated_admin_flag_parses_with_one_advisory_and_is_never_serialized() {
        for flag in ["true", "false"] {
            let c = keyed(&format!(", admin = {flag}")).unwrap();
            let a = c.advisories();
            assert_eq!(a.len(), 1, "{a:?}");
            assert!(
                a[0].starts_with("api_keys \"k\": `admin` is deprecated"),
                "{a:?}"
            );
            assert!(!toml::to_string(&c).unwrap().contains("admin"));
        }
        assert!(keyed("").unwrap().advisories().is_empty());
    }

    #[test]
    fn allowlists_are_validated_canonicalized_and_may_dangle() {
        let e = keyed(", allowed_accounts = []").unwrap_err().to_string();
        assert!(
            e.contains("api_keys \"k\" allowed_accounts must not be empty; omit allowed_accounts for unrestricted access"),
            "{e}"
        );
        for bad in [
            "", ".hidden", "..", "a/b", "a\\\\b", "a%2F", "a b", "é", "a\\tb",
        ] {
            assert!(
                keyed(&format!(", allowed_accounts = [\"{bad}\"]")).is_err(),
                "{bad:?}"
            );
        }
        let c = keyed(", allowed_accounts = [\" b\", \"a\", \"b\", \"ghost-id\"]").unwrap();
        let k = &c.keys()[0];
        let list: Vec<&str> = k
            .allowed_accounts
            .as_deref()
            .unwrap()
            .iter()
            .map(String::as_str)
            .collect();
        assert_eq!(list, ["a", "b", "ghost-id"]);
        assert!(k.allows("a") && k.allows("ghost-id") && !k.allows("c"));
        assert!(keyed("").unwrap().keys()[0].allows("anything"));
        let debug = format!("{k:?}");
        assert!(debug.contains("<redacted>") && debug.contains("allowed_accounts_count"));
        assert!(
            !debug.contains(KEY) && !debug.contains("ghost-id"),
            "{debug}"
        );
    }

    #[test]
    fn valid_account_id_corpus() {
        for ok in ["alice@example.com-plus", &"a".repeat(200), "a.b"] {
            assert!(valid_account_id(ok), "{ok}");
        }
        assert!(valid_account_id(" alice ".trim()));
        for bad in [
            "",
            ".hidden",
            "..",
            "a/b",
            "a\\b",
            "a%2F",
            "a b",
            "é",
            "a\tb",
            &"a".repeat(201),
        ] {
            assert!(!valid_account_id(bad), "{bad:?}");
        }
    }

    #[test]
    fn key_digest_is_the_sha256_of_the_secret() {
        use sha2::Digest;
        let a = keyed("").unwrap().keys().remove(0);
        assert_eq!(
            a.key_digest,
            <[u8; 32]>::from(sha2::Sha256::digest(KEY.as_bytes()))
        );
        let b = Config::parse("api_keys = [{ label = \"k\", key = \"sk-test-allow-other-0123\" }]")
            .unwrap()
            .keys()
            .remove(0);
        assert_eq!(a.label, b.label);
        assert_ne!(a.key_digest, b.key_digest);
    }

    #[test]
    fn example_config_parses_without_advisories() {
        let example = include_str!("../../../config.example.toml");
        for retired in ["admin = true", "allow_config_write", "allow_reset_consume"] {
            assert!(!example.contains(retired), "{retired}");
        }
        assert!(example.contains("users_path") && example.contains("allowed_accounts"));
        let c = Config::parse(&example.replace(EXAMPLE_API_KEY, "sk-cpa-example-replaced-0123"))
            .unwrap();
        assert!(c.advisories().is_empty(), "{:?}", c.advisories());
    }

    #[test]
    fn effective_proxy() {
        let c = Config::parse("").unwrap();
        assert!(c.proxy_enabled);
        assert_eq!(c.effective_proxy(), "");
        let c = Config::parse("proxy_url = \"socks5://u:p@h:1080\"").unwrap();
        assert_eq!(c.effective_proxy(), "socks5h://u:p@h:1080");
        let c = Config::parse("proxy_url = \"http://h:3128\"\nproxy_enabled = false").unwrap();
        assert_eq!(c.effective_proxy(), "");
        assert_eq!(c.proxy_url, "http://h:3128");
        assert_eq!(normalize_proxy_url("socks5h://h:1"), "socks5h://h:1");
        assert_eq!(normalize_proxy_url("https://h:1"), "https://h:1");
    }

    #[test]
    fn rejects_bad() {
        assert!(Config::parse("proxy_url = \"ftp://x\"").is_err());
        assert!(Config::parse("api_keys = [\"short\"]").is_err());
        assert!(Config::parse("[routing]\nsession_affinity_ttl = \"1d\"").is_err());
        assert!(Config::parse("admin_port = 1").is_err());
    }

    #[test]
    fn config_error_view_hides_source_line() {
        let secret = "sk-cpa-SECRETVALUE1234567890";
        let bad = format!("proxy_url = \"socks5h://user:{secret}@host:1080\n");
        let e = Config::parse(&bad).unwrap_err();
        let raw = match &e {
            ConfigError::Parse(pe) => pe.to_string(),
            other => panic!("expected parse error, got {other}"),
        };
        assert!(
            raw.contains(secret),
            "precondition: toml Display still embeds the source line: {raw}"
        );
        let view = config_error_view(&e);
        assert!(
            !view.contains(secret) && !view.contains("user:") && !view.contains("host:1080"),
            "view leaked config text: {view}"
        );
        assert!(
            view.contains("line") && view.contains("column"),
            "view should keep location: {view}"
        );
        // Invalid (non-parse) errors stay readable
        let e = Config::parse("proxy_url = \"ftp://x\"").unwrap_err();
        let v = config_error_view(&e);
        assert!(v.contains("proxy_url"), "{v}");
        assert!(!v.contains("ftp://x") || v.contains("proxy_url")); // value may or may not appear in Invalid
    }

    // ---------------- TDD red phase (P2-2): Codex 0.179.0 baseline ----------------

    #[test]
    fn default_images_user_agent_tracks_codex_0_179_0() {
        assert_eq!(
            ImagesConfig::default().default_user_agent,
            "codex_exec/0.179.0"
        );
        let example = include_str!("../../../config.example.toml");
        let line = example
            .lines()
            .find(|l| l.trim_start().starts_with("default_user_agent"))
            .expect("config.example.toml documents images.default_user_agent");
        assert!(line.contains("\"codex_exec/0.179.0\""), "{line}");
        // The documented example still parses to the same default.
        let c = Config::parse(&format!("[images]\n{line}")).unwrap();
        assert_eq!(c.images.default_user_agent, "codex_exec/0.179.0");
    }
}
