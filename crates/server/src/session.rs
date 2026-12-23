//! Management sessions of UI users: first-run setup, login, logout, own password change, the
//! dual login limiter and the `require_session` gate of every management and usage route.
//!
//! Only token digests and `(user_id, session_epoch)` live in memory. They are hygiene: every
//! request re-checks the user's live row (see `users.rs`), which is the security boundary.
// Guards return the ready-made HTTP error; it is built once per refused request.
#![allow(clippy::result_large_err)]
use crate::http::{csrf, err};
use crate::users::{self, Live, Role, UserDb, UserStore, POLICY};
use axum::{
    body::{to_bytes, Body},
    extract::{Request, State},
    http::{header, HeaderMap, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::{get, post},
    Extension, Json, Router,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use ciallopa_core::settings::SharedConfig;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    net::IpAddr,
    sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        Arc, Mutex, RwLock,
    },
};
use tokio::time::Instant;

const COOKIE: &str = "ciallopa_session";
pub(crate) const MAX_SESSIONS_PER_USER: usize = 16;
const WINDOW_MS: u64 = 300_000;
const MAX_FAILURES: usize = 10;
const MAX_BUCKETS: usize = 1024;
const USER_KEY_BYTES: usize = 64;
const AUTH_BODY: usize = 8192;
type Digest32 = [u8; 32];

fn hash(s: &str) -> Digest32 {
    Sha256::digest(s).into()
}

/// The caller of a management request, as re-read from `users.db` for this request.
#[derive(Clone, Debug)]
pub struct AuthUser {
    pub id: i64,
    pub username: String,
    pub role: Role,
    pub session_epoch: i64,
    pub token_digest: Digest32,
}

struct Session {
    user_id: i64,
    session_epoch: i64,
    created_at: u64,
    last_active_at: AtomicU64,
}

#[derive(Clone, Copy)]
struct Limits {
    idle: u64,
    max: u64,
}

impl Session {
    fn expired(&self, now: u64, ttl: Limits) -> bool {
        now >= self.created_at + ttl.max || now >= self.last_active_at.load(Relaxed) + ttl.idle
    }
}

/// A charge in the limiter: unique, so a success refunds exactly its own attempt.
type Stamp = (u64, u64);

/// Failed logins per source address and per username, in a sliding window.
#[derive(Default)]
struct LoginLimiter {
    by_ip: HashMap<Option<IpAddr>, VecDeque<Stamp>>,
    by_user: HashMap<String, VecDeque<Stamp>>,
    seq: u64,
}

/// Wait until a full bucket has a free slot again (ms).
fn wait_of(times: Option<&VecDeque<Stamp>>, now: u64) -> u64 {
    match times {
        Some(t) if t.len() >= MAX_FAILURES => (t[0].0 + WINDOW_MS).saturating_sub(now),
        _ => 0,
    }
}

/// Makes room for a new bucket by dropping expired ones only (F-6). A full map of live
/// buckets fails closed: returns the wait until the first of them expires.
fn room<K: Eq + std::hash::Hash>(
    map: &mut HashMap<K, VecDeque<Stamp>>,
    key: &K,
    now: u64,
) -> Result<(), u64> {
    if map.contains_key(key) || map.len() < MAX_BUCKETS {
        return Ok(());
    }
    map.retain(|_, t| t.back().is_some_and(|s| s.0 + WINDOW_MS > now));
    if map.len() < MAX_BUCKETS {
        return Ok(());
    }
    Err(map
        .values()
        .filter_map(|t| t.back())
        .map(|s| (s.0 + WINDOW_MS).saturating_sub(now))
        .min()
        .unwrap_or(WINDOW_MS))
}

impl LoginLimiter {
    /// Charges one attempt to both buckets, or returns the `Retry-After` seconds.
    fn charge(&mut self, ip: Option<IpAddr>, user: &str, now: u64) -> Result<Stamp, u64> {
        let fresh = |t: &mut VecDeque<Stamp>| t.retain(|s| s.0 + WINDOW_MS > now);
        if let Some(t) = self.by_ip.get_mut(&ip) {
            fresh(t);
        }
        if let Some(t) = self.by_user.get_mut(user) {
            fresh(t);
        }
        let wait = wait_of(self.by_ip.get(&ip), now).max(wait_of(self.by_user.get(user), now));
        if wait > 0 {
            return Err(wait.div_ceil(1000).max(1));
        }
        let user = user.to_string();
        room(&mut self.by_ip, &ip, now)
            .and_then(|()| room(&mut self.by_user, &user, now))
            .map_err(|w| w.div_ceil(1000).max(1))?;
        self.seq += 1;
        let stamp = (now, self.seq);
        self.by_ip.entry(ip).or_default().push_back(stamp);
        self.by_user.entry(user).or_default().push_back(stamp);
        Ok(stamp)
    }

    fn refund(&mut self, ip: Option<IpAddr>, user: &str, stamp: Stamp) {
        for t in [self.by_ip.get_mut(&ip), self.by_user.get_mut(user)]
            .into_iter()
            .flatten()
        {
            t.retain(|s| *s != stamp);
        }
    }
}

/// Limiter key of a typed username: lowercased, at most 64 bytes, unknown names included.
fn user_key(name: &str) -> String {
    let mut s = name.trim().to_lowercase();
    if s.len() > USER_KEY_BYTES {
        let mut end = USER_KEY_BYTES;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
    s
}

pub(crate) struct Sessions {
    pub config: Arc<SharedConfig>,
    pub users: Arc<UserDb>,
    // Use elapsed time for expiry even if the system clock changes. Anchor it once for the UI.
    start: Instant,
    epoch_ms: u64,
    active: RwLock<HashMap<Digest32, Session>>,
    limiter: Mutex<LoginLimiter>,
}

impl Sessions {
    pub fn new(config: Arc<SharedConfig>, users: Arc<UserDb>) -> Self {
        Self {
            config,
            users,
            start: Instant::now(),
            epoch_ms: ciallopa_usage::now_ms() as u64,
            active: RwLock::default(),
            limiter: Mutex::default(),
        }
    }

    fn now(&self) -> u64 {
        self.epoch_ms + self.start.elapsed().as_millis() as u64
    }

    fn limits(&self) -> Limits {
        let (idle, max) = self
            .config
            .load()
            .ui
            .session_ttls()
            .expect("validated config");
        Limits {
            idle: idle.as_millis() as u64,
            max: max.as_millis() as u64,
        }
    }

    fn store(&self) -> Result<Arc<UserStore>, Response> {
        self.users.get().map_err(|e| {
            tracing::error!(error = %e, "users database unavailable");
            err(
                StatusCode::SERVICE_UNAVAILABLE,
                "users database unavailable",
            )
        })
    }

    /// New session of `user_id`; at most 16 per user, evicting only that user's least recently
    /// active one.
    fn create(
        &self,
        user_id: i64,
        session_epoch: i64,
        ttl: Limits,
        old: Option<Digest32>,
    ) -> String {
        let token = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
        let mut active = self.active.write().expect("session lock");
        let now = self.now();
        if let Some(id) = old {
            active.remove(&id);
        }
        active.retain(|_, s| !s.expired(now, ttl));
        loop {
            let mine = active.iter().filter(|(_, s)| s.user_id == user_id);
            if mine.clone().count() < MAX_SESSIONS_PER_USER {
                break;
            }
            let Some((&id, _)) = mine.min_by_key(|(_, s)| s.last_active_at.load(Relaxed)) else {
                break;
            };
            active.remove(&id);
        }
        active.insert(
            hash(&token),
            Session {
                user_id,
                session_epoch,
                created_at: now,
                last_active_at: AtomicU64::new(now),
            },
        );
        token
    }

    fn remove(&self, id: Digest32) {
        self.active.write().expect("session lock").remove(&id);
    }

    /// Drops every session of `user_id` whose epoch is not `keep` (`None`: all of them).
    pub fn evict_user(&self, user_id: i64, keep: Option<i64>) {
        self.active
            .write()
            .expect("session lock")
            .retain(|_, s| s.user_id != user_id || Some(s.session_epoch) == keep);
    }

    /// `(user_id, epoch, absolute end, idle end)` of a live in-memory session. Polls and probes
    /// never move either deadline.
    fn validate(
        &self,
        id: Digest32,
        ttl: Limits,
        background: bool,
    ) -> Option<(i64, i64, u64, u64)> {
        let active = self.active.read().expect("session lock");
        let s = active.get(&id)?;
        let now = self.now();
        if s.expired(now, ttl) {
            drop(active);
            self.remove(id);
            return None;
        }
        let last = s.last_active_at.load(Relaxed);
        if !background && now >= last + (ttl.idle / 4).min(300_000) {
            s.last_active_at.fetch_max(now, Relaxed);
        }
        let end = s.created_at + ttl.max;
        Some((
            s.user_id,
            s.session_epoch,
            end,
            end.min(s.last_active_at.load(Relaxed) + ttl.idle),
        ))
    }

    /// The session's user, checked against the live row (F-1). A missing user or a moved epoch
    /// ends the session.
    fn authenticate(
        &self,
        headers: &HeaderMap,
        background: bool,
    ) -> Result<Option<(AuthUser, u64, u64)>, Response> {
        let Some(id) = cookie_id(headers) else {
            return Ok(None);
        };
        let Some((user_id, epoch, end, idle)) = self.validate(id, self.limits(), background) else {
            return Ok(None);
        };
        let live = self.store()?.lookup(user_id).map_err(|e| {
            tracing::error!(error = %e, "users database read failed");
            err(
                StatusCode::SERVICE_UNAVAILABLE,
                "users database unavailable",
            )
        })?;
        match live {
            Some(Live {
                username,
                role,
                session_epoch,
            }) if session_epoch == epoch => Ok(Some((
                AuthUser {
                    id: user_id,
                    username,
                    role,
                    session_epoch,
                    token_digest: id,
                },
                end,
                idle,
            ))),
            _ => {
                self.remove(id);
                Ok(None)
            }
        }
    }

    fn charge(&self, ip: Option<IpAddr>, user: &str) -> Result<Stamp, Response> {
        let now = self.now();
        self.limiter
            .lock()
            .expect("login limit lock")
            .charge(ip, user, now)
            .map_err(|secs| {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    [(header::RETRY_AFTER, secs.to_string())],
                    Json(json!({"error": {"code": "rate_limited", "message": "too many authentication attempts"}})),
                )
                    .into_response()
            })
    }

    fn refund(&self, ip: Option<IpAddr>, user: &str, stamp: Stamp) {
        self.limiter
            .lock()
            .expect("login limit lock")
            .refund(ip, user, stamp);
    }

    /// Session cookie and `ready` body for a freshly authenticated user.
    fn issue(
        &self,
        headers: &HeaderMap,
        user_id: i64,
        epoch: i64,
        username: &str,
        role: Role,
    ) -> Response {
        let ttl = self.limits();
        let token = self.create(user_id, epoch, ttl, cookie_id(headers));
        let now = self.now();
        let body = ready(username, role, ttl, now + ttl.max, now + ttl.idle);
        (
            [(header::SET_COOKIE, cookie(headers, &token, ttl.max / 1000))],
            Json(body),
        )
            .into_response()
    }
}

fn ready(username: &str, role: Role, ttl: Limits, end: u64, idle: u64) -> Value {
    json!({
        "state": "ready",
        "user": {"username": username, "role": role},
        "can": role.can(),
        "password_policy": POLICY,
        "idle_ttl_secs": ttl.idle / 1000,
        "max_ttl_secs": ttl.max / 1000,
        "expires_at_ms": end,
        "idle_expires_at_ms": idle,
    })
}

fn cookie_id(headers: &HeaderMap) -> Option<Digest32> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|pair| {
            let (name, value) = pair.trim().split_once('=')?;
            (name == COOKIE).then(|| hash(value))
        })
}

fn source(headers: &HeaderMap) -> Option<IpAddr> {
    ["cf-connecting-ip", "x-forwarded-for"]
        .iter()
        .find_map(|name| {
            headers
                .get(*name)?
                .to_str()
                .ok()?
                .split(',')
                .next()?
                .trim()
                .parse()
                .ok()
        })
}

fn cookie(headers: &HeaderMap, token: &str, age: u64) -> String {
    let https = headers
        .get("x-forwarded-proto")
        .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"https"))
        || headers
            .get("cf-visitor")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("\"https\""));
    let secure = if https { "; Secure" } else { "" };
    format!("{COOKIE}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={age}{secure}")
}

fn background(headers: &HeaderMap) -> bool {
    headers
        .get("x-ciallopa-background")
        .is_some_and(|v| v == "1")
}

/// Strict JSON body (`deny_unknown_fields` on `T`): anything else is a 400.
pub(crate) fn parse<T: DeserializeOwned>(body: &[u8]) -> Result<T, Response> {
    serde_json::from_slice(body).map_err(|e| {
        err(
            StatusCode::BAD_REQUEST,
            &format!("invalid request body: {e}"),
        )
    })
}

/// CSRF check and a bounded body for the public auth endpoints.
async fn public_body<T: DeserializeOwned>(req: Request) -> Result<(HeaderMap, T), Response> {
    let (parts, body) = req.into_parts();
    if let Some(r) = csrf(&parts.headers) {
        return Err(r);
    }
    let Ok(body) = to_bytes(body, AUTH_BODY).await else {
        return Err(err(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request body exceeds 8 KiB",
        ));
    };
    Ok((parts.headers, parse(&body)?))
}

type StateRef = Arc<Sessions>;

fn insufficient_role() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({"error": {"code": "insufficient_role", "message": "insufficient role for this action"}})),
    )
        .into_response()
}

fn unauthenticated() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({"error": {"code": "unauthenticated", "message": "sign in to the management page"}})),
    )
        .into_response()
}

/// Gate of every management and usage route, in order: session + live user row, CSRF for
/// writes, then the role. API keys never pass it.
pub(crate) async fn require_session(
    State(s): State<StateRef>,
    mut req: Request<Body>,
    next: Next,
) -> Response {
    let headers = req.headers();
    let user = match s.authenticate(headers, background(headers)) {
        Ok(Some((user, ..))) => user,
        Ok(None) => return unauthenticated(),
        Err(r) => return r,
    };
    let method = req.method().clone();
    if !matches!(method, http::Method::GET | http::Method::HEAD) {
        if let Some(r) = csrf(req.headers()) {
            return r;
        }
    }
    if !user.role.allows(&method, req.uri().path()) {
        return insufficient_role();
    }
    req.extensions_mut().insert(user);
    next.run(req).await
}

async fn status(State(s): State<StateRef>, headers: HeaderMap) -> Response {
    let ttl = s.limits();
    match s.authenticate(&headers, true) {
        Err(r) => r,
        Ok(Some((u, end, idle))) => {
            Json(ready(&u.username, u.role, ttl, end, idle)).into_response()
        }
        Ok(None) => {
            let store = match s.store() {
                Ok(store) => store,
                Err(r) => return r,
            };
            let state = match store.has_root() {
                Ok(true) => "login",
                Ok(false) => "setup",
                Err(e) => {
                    tracing::error!(error = %e, "users database read failed");
                    return err(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "users database unavailable",
                    );
                }
            };
            Json(json!({
                "state": state,
                "user": null,
                "can": Role::Viewer.can(),
                "password_policy": POLICY,
            }))
            .into_response()
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Creds {
    username: String,
    password: String,
}

async fn setup(State(s): State<StateRef>, req: Request) -> Response {
    let (headers, body) = match public_body::<Creds>(req).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let store = match s.store() {
        Ok(store) => store,
        Err(r) => return r,
    };
    let claimed = || {
        err(
            StatusCode::CONFLICT,
            "setup already completed; sign in instead",
        )
    };
    match store.has_root() {
        Ok(false) => {}
        Ok(true) => return claimed(),
        Err(e) => return err(StatusCode::SERVICE_UNAVAILABLE, &e.to_string()),
    }
    let Some(name) = users::normalize_username(&body.username) else {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid username: 1-32 characters of a-z, 0-9, '.', '_' or '-'",
        );
    };
    if !users::password_ok(&body.password) {
        return weak_password();
    }
    let hash = users::hash_password(body.password).await;
    match store.insert(&name, Role::Root, &hash) {
        Ok((id, epoch, _)) => {
            tracing::info!(target: "ciallopa::audit", action = "root-setup", "root user created from the management page");
            s.issue(&headers, id, epoch, &name, Role::Root)
        }
        Err(users::UserError::Conflict) => claimed(),
        Err(e) => err(StatusCode::SERVICE_UNAVAILABLE, &e.to_string()),
    }
}

pub(crate) fn weak_password() -> Response {
    err(
        StatusCode::UNPROCESSABLE_ENTITY,
        "password needs 12-256 characters and 3 of: lowercase, uppercase, digit, other",
    )
}

async fn login(State(s): State<StateRef>, req: Request) -> Response {
    let (headers, body) = match public_body::<Creds>(req).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let ip = source(&headers);
    let key = user_key(&body.username);
    // Charged before any lookup or Argon2 work; the guard is gone before the hash runs.
    let stamp = match s.charge(ip, &key) {
        Ok(stamp) => stamp,
        Err(r) => return r,
    };
    let store = match s.store() {
        Ok(store) => store,
        Err(r) => return r,
    };
    let cred = match users::normalize_username(&body.username).map(|n| store.credential(&n)) {
        Some(Ok(c)) => c,
        None => None,
        Some(Err(e)) => return err(StatusCode::SERVICE_UNAVAILABLE, &e.to_string()),
    };
    let ok = users::verify_password(
        body.password,
        cred.as_ref().map(|c| c.password_hash.clone()),
    )
    .await;
    let fail = || err(StatusCode::UNAUTHORIZED, "invalid username or password");
    let Some(c) = cred.filter(|_| ok) else {
        return fail();
    };
    // The row must still carry the epoch the password was checked against (reset race).
    match store.touch_login(c.id, c.session_epoch) {
        Ok(true) => {}
        Ok(false) => return fail(),
        Err(e) => return err(StatusCode::SERVICE_UNAVAILABLE, &e.to_string()),
    }
    s.refund(ip, &key, stamp);
    s.issue(&headers, c.id, c.session_epoch, &c.username, c.role)
}

async fn logout(
    State(s): State<StateRef>,
    Extension(user): Extension<AuthUser>,
    headers: HeaderMap,
) -> Response {
    s.remove(user.token_digest);
    (
        [(header::SET_COOKIE, cookie(&headers, "", 0))],
        Json(json!({"ok": true})),
    )
        .into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PasswordChange {
    current_password: String,
    new_password: String,
}

async fn change_password(
    State(s): State<StateRef>,
    Extension(user): Extension<AuthUser>,
    req: Request,
) -> Response {
    let (parts, body) = req.into_parts();
    let headers = parts.headers;
    let Ok(body) = to_bytes(body, AUTH_BODY).await else {
        return err(StatusCode::PAYLOAD_TOO_LARGE, "request body exceeds 8 KiB");
    };
    let body: PasswordChange = match parse(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    if !users::password_ok(&body.new_password) {
        return weak_password();
    }
    let ip = source(&headers);
    let key = user_key(&user.username);
    let stamp = match s.charge(ip, &key) {
        Ok(stamp) => stamp,
        Err(r) => return r,
    };
    let store = match s.store() {
        Ok(store) => store,
        Err(r) => return r,
    };
    let cred = match store.credential_by_id(user.id) {
        Ok(Some(c)) if c.session_epoch == user.session_epoch => c,
        Ok(_) => return unauthenticated(),
        Err(e) => return err(StatusCode::SERVICE_UNAVAILABLE, &e.to_string()),
    };
    if !users::verify_password(body.current_password, Some(cred.password_hash)).await {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {"code": "invalid_current_password", "message": "invalid current password"}})),
        )
            .into_response();
    }
    s.refund(ip, &key, stamp);
    let hash = users::hash_password(body.new_password).await;
    let epoch = match store.change_password(user.id, user.session_epoch, &hash) {
        Ok(Some(epoch)) => epoch,
        Ok(None) => return unauthenticated(),
        Err(e) => return err(StatusCode::SERVICE_UNAVAILABLE, &e.to_string()),
    };
    // F-4: keep sessions already on the new epoch (a login with the new password).
    s.evict_user(user.id, Some(epoch));
    tracing::info!(target: "ciallopa::audit", action = "password-change", actor = %user.username, "own password changed");
    let ttl = s.limits();
    let token = s.create(user.id, epoch, ttl, Some(user.token_digest));
    (
        [(header::SET_COOKIE, cookie(&headers, &token, ttl.max / 1000))],
        Json(json!({"ok": true})),
    )
        .into_response()
}

fn no_store(router: Router) -> Router {
    router.layer(axum::middleware::map_response(|r: Response| async {
        ([(header::CACHE_CONTROL, "no-store")], r)
    }))
}

/// Probe, first-run setup and login: reachable without a session.
pub(crate) fn public_routes(s: StateRef) -> Router {
    no_store(
        Router::new()
            .route("/admin/v1/session", get(status))
            .route("/admin/v1/session/setup", post(setup))
            .route("/admin/v1/session/login", post(login))
            .with_state(s),
    )
}

/// Logout and own password change: behind [`require_session`].
pub(crate) fn routes(s: StateRef) -> Router {
    no_store(
        Router::new()
            .route("/admin/v1/session/logout", post(logout))
            .route("/admin/v1/session/password", post(change_password))
            .with_state(s),
    )
}

#[cfg(test)]
mod tests;
