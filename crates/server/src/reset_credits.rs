//! Reset-card listing and opt-in consumption share an account lock.
//! Only the manual handler and the automatic sweep can enter the private consume path.
//! Read-only card/quota polling uses bounded fan-out and live randomized schedules.
mod wham;
use crate::http::{csrf, err, require_account};
use crate::refresh_sched::Switches;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use ciallopa_forward::{AppState, ClientKey};
use ciallopa_usage::reset::{ConsumeOutcome, CreditRef};
use ciallopa_usage::{now_ms, QuotaObs, Recorder};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;
use wham::{quota_json, upstream_msg, usage_extras, usage_to_quota};

const LIST_PATH: &str = "/wham/rate-limit-reset-credits";
const CONSUME_PATH: &str = "/wham/rate-limit-reset-credits/consume";
const USAGE_PATH: &str = "/wham/usage";
const LIST_TIMEOUT: Duration = Duration::from_secs(5);
const CONSUME_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Credit {
    pub id: String,
    pub reset_type: Option<String>,
    pub status: Option<String>,
    pub granted_at: Option<String>,
    pub expires_at: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct ListResp {
    #[serde(default)]
    credits: Vec<Credit>,
    available_count: i64,
}

/// Cached listing of one account.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Entry {
    pub fetched_ms: Option<i64>,
    pub available_count: Option<i64>,
    pub credits: Vec<Credit>,
    /// Earliest `expires_at` among `status == "available"` credits (RFC 3339 as sent upstream).
    pub nearest_expires_at: Option<String>,
    /// Last fetch error (previous data is kept).
    pub error: Option<String>,
    pub error_ms: Option<i64>,
    /// From the last `GET /wham/usage` (刷新额度): `rate_limit_reset_credits.available_count`.
    /// Display only; the listing above stays authoritative for the cards themselves.
    pub usage_available_count: Option<i64>,
    /// From the same answer: `rate_limit.allowed`.
    pub allowed: Option<bool>,
    /// From the same answer: `rate_limit.limit_reached`.
    pub limit_reached: Option<bool>,
    pub usage_observed_ms: Option<i64>,
    /// Health of /wham/usage, independent of the reset-card listing above.
    pub usage_error: Option<String>,
    pub usage_error_ms: Option<i64>,
    pub usage_consecutive_failures: u32,
}

#[path = "auto_reset.rs"]
pub mod auto_reset;

const QUOTA_AUTO_KV: &str = "quota_refresh_auto_accounts";
#[derive(Clone)]
pub struct ResetCredits {
    pub(crate) cache: Arc<Mutex<HashMap<String, Entry>>>,
    locks: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    /// Per-account automatic-use switches (see [`crate::auto_reset`]).
    pub(crate) auto: Switches,
    /// Per-account 「自动刷新额度」 switches (see [`Switches`]).
    pub(crate) quota_auto: Switches,
    quota_last: Arc<Mutex<HashMap<String, std::time::Instant>>>,
    pub(crate) poll_wake: Arc<Notify>,
}

impl Default for ResetCredits {
    fn default() -> Self {
        Self {
            cache: Default::default(),
            locks: Default::default(),
            auto: Switches::new("reset_credits_auto_accounts"),
            quota_auto: Switches::new(QUOTA_AUTO_KV),
            quota_last: Default::default(),
            poll_wake: Default::default(),
        }
    }
}

impl ResetCredits {
    pub(crate) fn load(&self, rec: &Recorder) {
        self.auto.load(rec);
        self.quota_auto.load(rec);
    }
    pub fn flush(&self, rec: &Recorder) {
        self.auto.flush(rec);
        self.quota_auto.flush(rec);
    }
    pub(crate) fn wake(&self) {
        self.poll_wake.notify_one();
        self.quota_auto.wake().notify_one();
        self.auto.wake().notify_one();
    }

    /// Drop the cached listing and the automatic-use switch of a removed account.
    ///
    /// The consume lock is only dropped when nobody holds or waits for it: a consume still in
    /// flight keeps it, so a re-added account with the same id still waits for that consume.
    pub fn forget(&self, account: &str) {
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(account);
        let mut locks = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        if locks
            .get(account)
            .is_some_and(|l| Arc::strong_count(l) == 1)
        {
            locks.remove(account);
        }
        drop(locks);
        self.quota_last
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(account);
        self.auto.set(account, false);
        self.quota_auto.set(account, false);
    }
    /// Per-account automatic-use switches.
    pub fn auto(&self) -> &Switches {
        &self.auto
    }
    /// Per-account 「自动刷新额度」 switches.
    pub fn quota_auto(&self) -> &Switches {
        &self.quota_auto
    }
    /// Keep the display-only `/wham/usage` fields of one account.
    pub fn note_usage(&self, account: &str, v: &Value) {
        let (count, allowed, reached) = usage_extras(v);
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let e = cache.entry(account.to_string()).or_default();
        e.usage_available_count = count;
        e.allowed = allowed;
        e.limit_reached = reached;
        e.usage_observed_ms = Some(now_ms());
        e.usage_error = None;
        e.usage_error_ms = None;
        e.usage_consecutive_failures = 0;
    }
    fn note_usage_failure(&self, account: &str, kind: &str, status: Option<u16>) {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let e = cache.entry(account.to_string()).or_default();
        // Public health contains only the fixed error kind and optional HTTP status.
        e.usage_error = Some(status.map_or_else(|| kind.to_owned(), |s| format!("{kind} {s}")));
        e.usage_error_ms = Some(now_ms());
        e.usage_consecutive_failures = e.usage_consecutive_failures.saturating_add(1);
    }
    pub(crate) fn snapshot(&self) -> HashMap<String, Entry> {
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
    /// The per-account consume lock (manual button and automatic use alike).
    pub(crate) fn lock_for(&self, account: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.locks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(account.to_string())
            .or_default()
            .clone()
    }
}

fn nearest(credits: &[Credit]) -> Option<String> {
    credits
        .iter()
        .filter(|c| c.status.as_deref().is_none_or(|s| s == "available"))
        .filter_map(|c| c.expires_at.clone())
        // RFC 3339 in one zone (upstream uses UTC) sorts lexicographically.
        .min()
}

#[derive(Debug)]
enum UpstreamErr {
    Credentials(String),
    Timeout(u64),
    Send(String),
    Body(String),
}
impl UpstreamErr {
    fn kind(&self) -> &'static str {
        match self {
            Self::Credentials(_) => "credentials",
            Self::Timeout(_) => "timeout",
            Self::Send(_) | Self::Body(_) => "network",
        }
    }
}
impl fmt::Display for UpstreamErr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Credentials(e) => write!(f, "credentials: {e}"),
            Self::Timeout(s) => write!(f, "send: no answer within {s} s"),
            Self::Send(e) => write!(f, "send: {e}"),
            Self::Body(e) => write!(f, "read body: {e}"),
        }
    }
}

async fn upstream_req(
    st: &AppState,
    account: &str,
    path: &str,
    body: Option<Value>,
) -> Result<(u16, String), UpstreamErr> {
    let (method, timeout) = if body.is_some() {
        (reqwest::Method::POST, CONSUME_TIMEOUT)
    } else {
        (reqwest::Method::GET, LIST_TIMEOUT)
    };
    let creds = st
        .accounts
        .credentials(&account.to_string())
        .await
        .map_err(|e| UpstreamErr::Credentials(e.to_string()))?;
    // Latest learned Codex client fingerprint (built-in default until one is seen).
    let (ua, originator) = ciallopa_core::fingerprint::headers();
    let url = st.upstream.url(path);
    let (http, _) = st
        .upstream
        .http_for_attempt(account)
        .map_err(|e| UpstreamErr::Send(format!("http client: {e}")))?;
    let mut req = http
        .request(method, &url)
        .timeout(timeout)
        .header(reqwest::header::USER_AGENT, ua)
        .header("originator", originator)
        .bearer_auth(creds.access_token);
    if let Some(a) = &creds.chatgpt_account_id {
        req = req.header("ChatGPT-Account-Id", a);
    }
    if let Some(b) = body {
        req = req.json(&b);
    }
    // Optional per-account infrastructure cookies; reqwest would append its jar's Cookie last.
    if let Some(c) = st.upstream.cookie_header(account, &url) {
        req = req.header(reqwest::header::COOKIE, c);
    }
    let r = req.send().await.map_err(|e| {
        if e.is_timeout() {
            UpstreamErr::Timeout(timeout.as_secs())
        } else {
            UpstreamErr::Send(e.to_string())
        }
    })?;
    st.upstream.store_cookies(account, &url, r.headers());
    let s = r.status().as_u16();
    let t = r
        .text()
        .await
        .map_err(|e| UpstreamErr::Body(e.to_string()))?;
    Ok((s, t))
}

fn short(s: &str) -> String {
    let s: String = s.chars().take(300).collect();
    s.replace(|c: char| c.is_control(), " ")
}

/// GET the listing for one account and update the cache (read-only upstream call).
pub async fn refresh_account(st: &AppState, rc: &ResetCredits, account: &str) -> Entry {
    let res = upstream_req(st, account, LIST_PATH, None).await;
    let listing = match res {
        Ok((200..=299, body)) => {
            serde_json::from_str::<ListResp>(&body).map_err(|err| format!("decode: {err}"))
        }
        Ok((s, body)) => Err(format!("upstream {s}: {}", short(&body))),
        Err(err) => Err(err.to_string()),
    };
    let mut cache = rc.cache.lock().unwrap_or_else(|e| e.into_inner());
    let e = cache.entry(account.to_string()).or_default();
    match listing {
        Ok(l) => {
            e.fetched_ms = Some(now_ms());
            e.available_count = Some(l.available_count);
            e.nearest_expires_at = nearest(&l.credits);
            e.credits = l.credits;
            e.error = None;
            e.error_ms = None;
        }
        Err(message) => {
            e.error = Some(message);
            e.error_ms = Some(now_ms());
        }
    }
    e.clone()
}

/// Keep at most `limit` futures in flight, without spawning waiting tasks per account.
async fn for_each_bounded<I, F, Fut, T>(items: I, limit: usize, f: F) -> Vec<T>
where
    I: IntoIterator,
    F: Fn(I::Item) -> Fut,
    Fut: Future<Output = T>,
{
    use futures::StreamExt;
    futures::stream::iter(items)
        .map(f)
        .buffer_unordered(limit)
        .collect()
        .await
}

/// Lists cards for every account with a usable token, including disabled accounts.
async fn refresh_all(st: &AppState, rc: &ResetCredits) {
    let relogin = st.accounts.relogin_required().await;
    let ids = st
        .accounts
        .list()
        .await
        .into_iter()
        .filter(|a| !relogin.contains(&a.id))
        .map(|a| a.id);
    for_each_bounded(ids, QUOTA_REFRESH_PARALLEL, |id| async move {
        refresh_account(st, rc, &id).await;
    })
    .await;
}

pub(crate) fn spawn_poller(st: AppState, rc: ResetCredits) -> tokio::task::JoinHandle<()> {
    let config = st.config.clone();
    crate::refresh_sched::spawn_scheduled(
        rc.poll_wake.clone(),
        move || config.load().ui.reset_credits_refresh_range(),
        || vec!["*".to_string()],
        move |_| {
            let (st, rc) = (st.clone(), rc.clone());
            async move { refresh_all(&st, &rc).await }
        },
    )
}

pub(crate) fn spawn_quota_poller(st: AppState, rc: ResetCredits) -> tokio::task::JoinHandle<()> {
    let config = st.config.clone();
    let (key_st, key_rc) = (st.clone(), rc.clone());
    crate::refresh_sched::spawn_scheduled(
        rc.quota_auto.wake(),
        move || config.load().ui.quota_refresh_range(),
        move || quota_opted_in_ids(&key_st, &key_rc),
        move |ids| {
            let (st, rc) = (st.clone(), rc.clone());
            async move {
                quota_refresh_ids(&st, &rc, ids).await;
            }
        },
    )
}

/// Opted-in accounts that still exist (disabled included).
fn quota_opted_in_ids(st: &AppState, rc: &ResetCredits) -> Vec<String> {
    st.accounts
        .accounts()
        .iter()
        .filter(|a| rc.quota_auto.is_on(&a.id))
        .map(|a| a.id.clone())
        .collect()
}

/// Refresh every opted-in account that still exists (disabled included; re-login skipped).
/// Integration tests call this directly; the poller refreshes the due subset the same way.
pub async fn quota_refresh_opted_in(st: &AppState, rc: &ResetCredits) {
    quota_refresh_ids(st, rc, quota_opted_in_ids(st, rc)).await;
}

/// Four at a time; re-login skipped; the 30 s per-account throttle still applies.
async fn quota_refresh_ids(st: &AppState, rc: &ResetCredits, ids: Vec<String>) -> Vec<Value> {
    let relogin = st.accounts.relogin_required().await;
    for_each_bounded(ids, QUOTA_REFRESH_PARALLEL, |id| {
        let invalid = relogin.contains(&id);
        async move { quota_refresh_account(st, rc, &id, invalid).await }
    })
    .await
}

#[derive(Clone)]
struct S {
    st: AppState,
    rc: ResetCredits,
}

/// Read routes (`/usage/v1/reset-credits*`) and the admin consume route; all mounted behind
/// the client-key middleware.
pub fn routes(st: AppState, rc: ResetCredits) -> Router {
    Router::new()
        .route("/usage/v1/reset-credits", get(list))
        .route("/usage/v1/reset-credits/refresh", post(refresh))
        .route(
            "/admin/v1/accounts/{id}/reset-credits/consume",
            post(consume),
        )
        .route(
            "/admin/v1/accounts/{id}/reset-credits/auto",
            post(set_switch::<false>),
        )
        .route(
            "/admin/v1/accounts/{id}/quota-refresh/auto",
            post(set_switch::<true>),
        )
        .route("/admin/v1/accounts/{id}/quota-refresh", post(quota_one))
        .route("/admin/v1/accounts/quota-refresh", post(quota_all))
        .with_state(S { st, rc })
}

/// Non-admin callers get counts and the earliest expiry only — not the card list.
fn credits_public(e: &Entry, admin: bool) -> Value {
    if admin {
        return json!(e);
    }
    json!({
        "fetched_ms": e.fetched_ms,
        "available_count": e.available_count,
        "nearest_expires_at": e.nearest_expires_at,
        "error": e.error,
        "error_ms": e.error_ms,
        "usage_available_count": e.usage_available_count,
        "allowed": e.allowed,
        "limit_reached": e.limit_reached,
        "usage_observed_ms": e.usage_observed_ms,
        "usage_error": e.usage_error,
        "usage_error_ms": e.usage_error_ms,
        "usage_consecutive_failures": e.usage_consecutive_failures,
    })
}

async fn list_body(s: &S, admin: bool) -> Value {
    let cfg = s.st.config.load();
    let snap = s.rc.snapshot();
    let accounts = s.st.accounts.list().await;
    let attempts = match &s.st.usage {
        Some(r) if admin => r.reset_attempts(20).await.unwrap_or_default(),
        _ => vec![],
    };
    let histories = match &s.st.usage {
        Some(rec) => rec.reset_histories(&s.rc.auto.ids()).await.ok(),
        None => None,
    };
    let lead_ms = crate::auto_reset::lead_ms(&cfg);
    let now = now_ms();
    let mut out = vec![];
    for a in accounts {
        let auto = s.rc.auto.is_on(&a.id);
        let next = histories.as_ref().filter(|_| auto).and_then(|histories| {
            let e = snap.get(&a.id)?;
            let rows = histories.get(&a.id).map_or(&[][..], Vec::as_slice);
            let hist = crate::auto_reset::history(rows, &a.id);
            let pending = rows.iter().find(|r| r.status == ConsumeStatus::Pending);
            crate::auto_reset::next_account_due(&e.credits, &hist, pending, lead_ms, now)
        });
        let mut row = json!({
            "account": if admin { a.id.clone() } else { crate::usage_api::mask_account(&a.id) },
            "disabled": a.disabled,
            "reset_credits": snap.get(&a.id).map(|e| credits_public(e, admin)),
            "auto": auto,
            "auto_next_ms": next,
            "quota_auto": s.rc.quota_auto.is_on(&a.id),
        });
        if admin {
            row["email"] = json!(a.email);
        }
        out.push(row);
    }
    let consume_enabled = cfg.ui.allow_reset_consume && s.st.usage.is_some();
    json!({
        "consume_enabled": consume_enabled,
        // UI: only show the consume button when this key is actually allowed to call it.
        "can_consume": consume_enabled && admin,
        "is_admin": admin,
        "refresh_mins": cfg.ui.reset_credits_refresh_mins,
        "refresh_max_mins": cfg.ui.reset_credits_refresh_range().map_or(0, |r| r.1),
        "quota_refresh_mins": cfg.ui.quota_refresh_mins,
        "quota_refresh_max_mins": cfg.ui.quota_refresh_range().map_or(0, |r| r.1),
        "auto_lead_mins": cfg.ui.reset_credits_auto_lead_mins,
        // Automatic use / quota auto-refresh keep switches in the usage DB.
        "auto_available": s.st.usage.is_some(),
        "accounts": out,
        "attempts": attempts,
    })
}

async fn list(State(s): State<S>, key: Option<axum::Extension<ClientKey>>) -> Response {
    let admin = key.as_ref().is_some_and(|k| k.0.admin);
    Json(list_body(&s, admin).await).into_response()
}

#[derive(Deserialize, Default)]
struct RefreshQ {
    account: Option<String>,
}

/// On-demand re-fetch (all accounts, or `{"account": "..."}`). Hits upstream; admin-only,
/// same CSRF rules as other management POSTs (JSON + same origin).
async fn refresh(
    State(s): State<S>,
    key: Option<axum::Extension<ClientKey>>,
    headers: HeaderMap,
    body: Option<Json<RefreshQ>>,
) -> Response {
    // Admin is also enforced by middleware for /admin/*, but this route is under /usage/v1 —
    // so check here and apply CSRF.
    if !key.as_ref().is_some_and(|k| k.0.admin) {
        return crate::admin_required();
    }
    if let Some(r) = csrf(&headers) {
        return r;
    }
    let q = body.map(|b| b.0).unwrap_or_default();
    match q.account {
        Some(a) => {
            if let Err(r) = require_account(&s.st, &a).await {
                return r;
            }
            refresh_account(&s.st, &s.rc, &a).await;
        }
        None => refresh_all(&s.st, &s.rc).await,
    }
    Json(list_body(&s, true).await).into_response()
}

#[derive(Deserialize)]
struct AutoReq {
    enabled: bool,
}

async fn set_switch<const QUOTA: bool>(
    State(s): State<S>,
    Path(account): Path<String>,
    headers: HeaderMap,
    body: Option<Json<AutoReq>>,
) -> Response {
    if let Some(r) = crate::http::write_guard(&s.st.config.load(), &headers) {
        return r;
    }
    let Some(Json(req)) = body else {
        return err(
            StatusCode::BAD_REQUEST,
            "body must be JSON {\"enabled\": true|false}",
        );
    };
    if s.st.usage.is_none() {
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "automatic actions need [usage] enabled to persist opt-ins and attempts",
        );
    }
    if let Err(r) = require_account(&s.st, &account).await {
        return r;
    }
    let (switches, field) = if QUOTA {
        (&s.rc.quota_auto, "quota_auto")
    } else {
        (&s.rc.auto, "auto")
    };
    let changed = switches.set(&account, req.enabled);
    if changed {
        tracing::info!(%account,field,enabled=req.enabled,"account switch changed");
    }
    let mut out = json!({"account": account, "changed": changed});
    out[field] = json!(req.enabled);
    Json(out).into_response()
}

#[derive(Deserialize)]
struct ConsumeReq {
    /// Must equal the account id in the path (explicit confirmation).
    #[serde(default)]
    confirm: String,
    credit_id: Option<String>,
    /// Retry a previous attempt with its id (otherwise reused from a pending row or fresh).
    redeem_request_id: Option<String>,
}

pub(crate) fn uuid_v4() -> String {
    let mut b: [u8; 16] = rand::random();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = format!("{:032x}", u128::from_be_bytes(b));
    format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    )
}

fn valid_rid(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Upstream consume. Only called from [`consume_locked`].
async fn consume_upstream(
    st: &AppState,
    account: &str,
    rid: &str,
    credit_id: Option<&str>,
) -> Result<(u16, String), UpstreamErr> {
    let mut body = json!({"redeem_request_id": rid});
    if let Some(c) = credit_id {
        body["credit_id"] = json!(c);
    }
    upstream_req(st, account, CONSUME_PATH, Some(body)).await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsumeCode {
    Reset,
    NothingToReset,
    NoCredit,
    AlreadyRedeemed,
}
impl ConsumeCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reset => "reset",
            Self::NothingToReset => "nothing_to_reset",
            Self::NoCredit => "no_credit",
            Self::AlreadyRedeemed => "already_redeemed",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "reset" => Self::Reset,
            "nothing_to_reset" => Self::NothingToReset,
            "no_credit" => Self::NoCredit,
            "already_redeemed" => Self::AlreadyRedeemed,
            _ => return None,
        })
    }
}
pub use ciallopa_usage::reset::ConsumeStatus;

struct Classified {
    code: Option<ConsumeCode>,
    outcome: ConsumeOutcome,
    http: StatusCode,
    body: Value,
}

/// One interpretation of an upstream answer, shared by persistence and both callers.
fn classify(res: Result<(u16, String), UpstreamErr>) -> Classified {
    let mut outcome = ConsumeOutcome::default();
    let message = match res {
        Ok((http @ 200..=299, body)) => {
            let v: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            outcome.http_status = Some(http);
            if let Some(code) = v["code"].as_str().and_then(ConsumeCode::parse) {
                let windows = v["windows_reset"].as_i64().unwrap_or(0);
                outcome.status = ConsumeStatus::Done;
                outcome.windows_reset = Some(windows);
                outcome.code = Some(code.as_str().into());
                return Classified {
                    code: Some(code),
                    outcome,
                    http: StatusCode::OK,
                    body: json!({"code":code.as_str(),"windows_reset":windows}),
                };
            }
            outcome.error = Some(format!("unexpected body: {}", short(&body)));
            "unexpected upstream body; retry reuses the same redeem_request_id".to_string()
        }
        Ok((http, body)) => {
            outcome.http_status = Some(http);
            outcome.error = Some(short(&body));
            if (400..500).contains(&http) && !matches!(http, 408 | 429) {
                outcome.status = ConsumeStatus::Failed;
                format!("upstream {http}: {}", short(&body))
            } else {
                format!("upstream {http}; outcome unknown, retry reuses the same redeem_request_id")
            }
        }
        Err(error) => {
            outcome.error = Some(error.to_string());
            format!("{error}; outcome unknown, retry reuses the same redeem_request_id")
        }
    };
    Classified {
        code: None,
        outcome,
        http: StatusCode::BAD_GATEWAY,
        body: json!({"error":{"message":message}}),
    }
}

struct ConsumeResult {
    status: Option<ConsumeStatus>,
    code: Option<ConsumeCode>,
    http: StatusCode,
    body: Value,
}
impl ConsumeResult {
    fn error(http: StatusCode, msg: String) -> Self {
        Self {
            status: None,
            code: None,
            http,
            body: json!({"error": {"message": msg}}),
        }
    }
}

async fn consume(
    State(s): State<S>,
    key: Option<axum::Extension<ClientKey>>,
    Path(account): Path<String>,
    headers: HeaderMap,
    body: Option<Json<ConsumeReq>>,
) -> Response {
    if !s.st.config.load().ui.allow_reset_consume {
        return err(
            StatusCode::FORBIDDEN,
            "reset-credit consume is disabled; set [ui] allow_reset_consume = true",
        );
    }
    // CSRF: key in a header (checked by the middleware), JSON body, same-origin when a browser
    // says where the call comes from. Same rules as every other write action.
    if let Some(r) = csrf(&headers) {
        return r;
    }
    let Some(Json(req)) = body else {
        return err(
            StatusCode::BAD_REQUEST,
            "body must be JSON {\"confirm\": \"<account>\"}",
        );
    };
    if req.confirm != account {
        return err(StatusCode::BAD_REQUEST, "confirm must equal the account id");
    }
    let Some(rec) = s.st.usage.clone() else {
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "consume needs [usage] enabled (idempotency key is persisted there)",
        );
    };
    if let Err(r) = require_account(&s.st, &account).await {
        return r;
    }
    if let Some(r) = &req.redeem_request_id {
        if !valid_rid(r) {
            return err(StatusCode::BAD_REQUEST, "invalid redeem_request_id");
        }
    }
    let credit = req.credit_id.as_deref().filter(|c| !c.is_empty());
    let lock = s.rc.lock_for(&account);
    let g = lock.lock().await;
    let label = key.as_ref().map(|k| k.0.label.to_string());
    let out = consume_locked(
        &s.st,
        &s.rc,
        &rec,
        &account,
        credit.map(|id| CreditRef {
            id,
            expires_ms: None,
        }),
        req.redeem_request_id.as_deref(),
        label.as_deref(),
        now_ms(),
        &g,
    )
    .await;
    (out.http, Json(out.body)).into_response()
}

/// One consume (or a retry of the pending one) of `account`, shared by the manual button and
/// the automatic use. The caller holds the account's [`ResetCredits::lock_for`] lock (`_held`)
/// for the whole call. Returns the HTTP status and body the manual handler answers with.
#[allow(clippy::too_many_arguments)]
async fn consume_locked(
    st: &AppState,
    rc: &ResetCredits,
    rec: &Recorder,
    account: &str,
    credit: Option<CreditRef<'_>>,
    req_rid: Option<&str>,
    label: Option<&str>,
    started_ms: i64,
    _held: &tokio::sync::MutexGuard<'_, ()>,
) -> ConsumeResult {
    let fail = ConsumeResult::error;
    let credit_id = credit.map(|c| c.id);
    let pending = match rec.reset_pending(account).await {
        Ok(p) => p,
        Err(e) => return fail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    // An earlier attempt on this account has an unknown outcome: the only allowed action is
    // retrying that exact attempt (same redeem id + credit), never a second spend.
    if let Some(p) = &pending {
        let same_credit = p.credit_id.as_deref() == credit_id;
        let same_rid = req_rid.is_none_or(|r| r == p.redeem_request_id);
        if !same_credit || !same_rid {
            return ConsumeResult {
                status: Some(ConsumeStatus::Pending),
                code: None,
                http: StatusCode::CONFLICT,
                body: json!({
                    "error": {"type": "pending_consume", "message": "an earlier consume on this account has an unknown outcome; retry it with the same redeem_request_id and credit_id"},
                    "status": "pending",
                    "pending": {
                        "redeem_request_id": p.redeem_request_id,
                        "credit_id": p.credit_id,
                        "attempt": p.id,
                        "started_ms": p.started_ms,
                    }
                }),
            };
        }
    }
    let (rid, reused) = match (req_rid, &pending) {
        (_, Some(p)) => (p.redeem_request_id.clone(), true),
        (Some(r), None) => (r.to_string(), true),
        (None, None) => (uuid_v4(), false),
    };
    // Manual retries may not have a fresh listing; retain the saved expiry in that case.
    let credit = credit.map(|c| CreditRef {
        expires_ms: c
            .expires_ms
            .or_else(|| pending.as_ref().and_then(|p| p.credit_expires_ms)),
        ..c
    });
    let row = match rec
        .reset_begin(
            account,
            credit,
            &rid,
            label,
            &st.config.load().instance_id,
            started_ms,
        )
        .await
    {
        Ok(r) => r,
        Err(e) => return fail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let auto = label == Some(crate::auto_reset::AUTO_LABEL);
    tracing::warn!(%account, redeem_request_id = %rid, reused, auto, "reset-credit consume");
    let res = consume_upstream(st, account, &rid, credit_id).await;
    let Classified {
        code,
        outcome,
        http,
        body: payload,
    } = classify(res);
    let status = outcome.status;
    let was_reset = code == Some(ConsumeCode::Reset);
    let was_redeemed = code == Some(ConsumeCode::AlreadyRedeemed);
    let mut out = payload;
    if was_reset {
        let cleared = st
            .router
            .reset_account_quota(&account.to_string(), SystemTime::now());
        tracing::info!(%account, cleared, "reset credit used: quota invalidated");
        out["cooldown_cleared"] = json!(cleared);
        flush_cycle_shares(st).await;
    }
    if let Err(e) = rec.reset_finish(row, outcome).await {
        tracing::warn!(error = %e, "reset consume log write failed");
    }
    // Refresh credits (and fetch the usage windows) after a definitive answer.
    if status == ConsumeStatus::Done {
        let entry = refresh_account(st, rc, account).await;
        out["reset_credits"] = json!(entry);
        if was_reset || was_redeemed {
            let source = UsageSource::Consumed { auto, was_redeemed };
            if let Ok((v, _, cleared)) = fetch_usage(st, rc, account, source).await {
                if let Some(cleared) = cleared {
                    out["cooldown_cleared"] = json!(cleared);
                }
                out["rate_limit"] = v["rate_limit"].clone();
            }
        }
    }
    out["account"] = json!(account);
    out["redeem_request_id"] = json!(rid);
    out["reused_redeem_request_id"] = json!(reused);
    out["attempt"] = json!(row);
    out["status"] = json!(status);
    ConsumeResult {
        status: Some(status),
        code,
        http,
        body: out,
    }
}

// ---------------- active quota query (刷新额度) ----------------

/// One account is asked at most this often; a refresh-all asks this many at a time.
pub const QUOTA_REFRESH_MIN: Duration = Duration::from_secs(30);
const QUOTA_REFRESH_PARALLEL: usize = 4;
/// Observer stored with snapshots read on request (`observed_by`).
pub const QUOTA_MANUAL: &str = "manual";

enum UsageSource {
    Refresh,
    Consumed { auto: bool, was_redeemed: bool },
}

async fn fetch_usage(
    st: &AppState,
    rc: &ResetCredits,
    account: &str,
    source: UsageSource,
) -> Result<(Value, Value, Option<bool>), Value> {
    let (by, clear) = match source {
        UsageSource::Refresh => (QUOTA_MANUAL, true),
        UsageSource::Consumed { auto, was_redeemed } => {
            (if auto { "auto" } else { QUOTA_MANUAL }, was_redeemed)
        }
    };
    let started_at = SystemTime::now();
    let record_id = st
        .usage
        .as_ref()
        .map(|rec| rec.ids.next_at_time(started_at));
    let fail = |kind: &str, status: Option<u16>, message: String| {
        rc.note_usage_failure(account, kind, status);
        tracing::warn!(%account, kind, ?status, %message, "quota refresh failed");
        json!({"account": account, "ok": false, "error": {"kind": kind, "status": status, "message": message}})
    };
    let (code, body) = upstream_req(st, account, USAGE_PATH, None)
        .await
        .map_err(|e| fail(e.kind(), None, e.to_string()))?;
    if !(200..=299).contains(&code) {
        return Err(fail("http", Some(code), upstream_msg(&body)));
    }
    let value: Value = serde_json::from_str(&body)
        .map_err(|_| fail("decode", None, "invalid usage response".into()))?;
    let v = &value;
    let decoded = usage_to_quota(v, now_ms() / 1000);
    if decoded.is_none() && matches!(source, UsageSource::Refresh) {
        return Err(fail(
            "decode",
            None,
            "no rate_limit windows in the answer".into(),
        ));
    }
    let plan_only = || {
        Some(QuotaObs {
            plan: Some(v.get("plan_type")?.as_str()?.to_string()),
            ..Default::default()
        })
    };
    let quota = decoded.as_ref().map_or(Value::Null, quota_json);
    rc.note_usage(account, v);
    if let Some(q) = decoded.or_else(plan_only) {
        st.router
            .observe_quota(&account.to_string(), &q.routing_snapshot(), started_at);
        if let (Some(rec), Some(id)) = (&st.usage, record_id) {
            let attempt_at_ms = started_at
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as i64;
            if !rec.observe_quota_with_id_at(id, account, by, q, Some(attempt_at_ms)) {
                tracing::warn!(%account, "quota snapshot dropped (usage queue full)");
            }
        }
        flush_cycle_shares(st).await;
    }
    let cleared = (clear && matches!(usage_extras(v), (_, Some(true), Some(false))))
        .then(|| st.router.clear_quota_cooldown(&account.to_string()));
    Ok((value, quota, cleared))
}

async fn flush_cycle_shares(st: &AppState) {
    if let Some(rec) = st.usage.clone() {
        match tokio::task::spawn_blocking(move || rec.flush_blocking()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(%error, "cycle share flush failed"),
            Err(error) => tracing::warn!(%error, "cycle share flush task failed"),
        }
    }
}

/// Ask upstream for one account's usage windows. Read-only and spends no tokens. Stores the
/// snapshot (batched with the usage writer). Returns the per-account result object.
async fn quota_refresh_account(
    st: &AppState,
    rc: &ResetCredits,
    account: &str,
    invalid: bool,
) -> Value {
    if invalid {
        return json!({"account": account, "ok": false, "error": {"kind": "token_invalid", "message": "refresh token rejected; log in again"}});
    }
    {
        let mut last = rc.quota_last.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = last.get(account) {
            let left = QUOTA_REFRESH_MIN.saturating_sub(t.elapsed());
            if !left.is_zero() {
                return json!({"account": account, "ok": false, "error": {
                    "kind": "rate_limited", "retry_after_s": left.as_secs().max(1),
                    "message": format!("asked {}s ago; wait {}s", t.elapsed().as_secs(), left.as_secs().max(1))}});
            }
        }
        last.insert(account.to_string(), std::time::Instant::now());
    }
    let (v, q, cleared) = match fetch_usage(st, rc, account, UsageSource::Refresh).await {
        Ok(result) => result,
        Err(error) => return error,
    };
    let (cards, allowed, reached) = usage_extras(&v);
    let mut out = json!({"account":account,"ok":true,"quota":q,"observed_at_ms":now_ms(),
        "usage_available_count":cards,"allowed":allowed,"limit_reached":reached});
    if let Some(cleared) = cleared {
        out["cooldown_cleared"] = json!(cleared);
    }
    out
}

async fn quota_one(State(s): State<S>, Path(id): Path<String>, headers: HeaderMap) -> Response {
    if let Some(r) = csrf(&headers) {
        return r;
    }
    if require_account(&s.st, &id).await.is_err() {
        return err(StatusCode::NOT_FOUND, "account not found");
    }
    let invalid = s.st.accounts.relogin_required().await.contains(&id);
    Json(quota_refresh_account(&s.st, &s.rc, &id, invalid).await).into_response()
}

/// Every account with a usable token, a few at a time. Accounts asked within the last 30 s
/// are reported as `rate_limited` and counted in `skipped`, not in `failed`.
async fn quota_all(State(s): State<S>, headers: HeaderMap) -> Response {
    if let Some(r) = csrf(&headers) {
        return r;
    }
    let ids =
        s.st.accounts
            .accounts()
            .iter()
            .map(|a| a.id.clone())
            .collect();
    let mut results = quota_refresh_ids(&s.st, &s.rc, ids).await;
    results.sort_by(|a, b| a["account"].as_str().cmp(&b["account"].as_str()));
    let ok = results.iter().filter(|r| r["ok"] == true).count();
    let skipped = results
        .iter()
        .filter(|r| r["error"]["kind"] == "rate_limited")
        .count();
    Json(json!({"ok": ok, "skipped": skipped, "failed": results.len() - ok - skipped, "results": results}))
        .into_response()
}

#[cfg(test)]
mod tests;
