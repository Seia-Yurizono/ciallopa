//! Per-router management sessions. Only token digests and key bindings live in memory.
use crate::http::{csrf, err};
use axum::{
    body::to_bytes,
    extract::{Request, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use ciallopa_core::{config::ApiKey, settings::SharedConfig};
use serde::Deserialize;
use serde_json::json;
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
const CAPACITY: usize = 256;
const WINDOW_MS: u64 = 60_000;
const MAX_FAILURES: usize = 10;
const MAX_SOURCES: usize = 1024;
type Digest32 = [u8; 32];

fn hash(s: &str) -> Digest32 {
    Sha256::digest(s).into()
}

struct Session {
    key_label: String,
    key_hash: Digest32,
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

pub(super) struct Sessions {
    pub config: Arc<SharedConfig>,
    // Use elapsed time for expiry even if the system clock changes. Anchor it once for the UI.
    start: Instant,
    epoch_ms: u64,
    active: RwLock<HashMap<Digest32, Session>>,
    failures: Mutex<HashMap<Option<IpAddr>, VecDeque<u64>>>,
}

impl Sessions {
    pub fn new(config: Arc<SharedConfig>) -> Self {
        Self {
            config,
            start: Instant::now(),
            epoch_ms: ciallopa_usage::now_ms() as u64,
            active: RwLock::default(),
            failures: Mutex::default(),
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

    fn create(&self, key: &ApiKey, ttl: Limits, old: Option<Digest32>) -> String {
        let token = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
        let mut active = self.active.write().expect("session lock");
        let now = self.now();
        if let Some(id) = old {
            active.remove(&id);
        }
        active.retain(|_, s| !s.expired(now, ttl));
        if active.len() >= CAPACITY {
            if let Some((&id, _)) = active
                .iter()
                .min_by_key(|(_, s)| s.last_active_at.load(Relaxed))
            {
                active.remove(&id);
            }
        }
        active.insert(
            hash(&token),
            Session {
                key_label: key.label.clone(),
                key_hash: hash(&key.key),
                created_at: now,
                last_active_at: AtomicU64::new(now),
            },
        );
        token
    }

    fn remove(&self, id: Digest32) {
        self.active.write().expect("session lock").remove(&id);
    }

    // Return the current key index and both deadlines. Polls and probes never move either.
    fn validate(
        &self,
        id: Digest32,
        keys: &[ApiKey],
        ttl: Limits,
        background: bool,
    ) -> Option<(usize, u64, u64)> {
        let active = self.active.read().expect("session lock");
        let s = active.get(&id)?;
        let now = self.now();
        let index = keys
            .iter()
            .position(|k| k.admin && k.label == s.key_label && hash(&k.key) == s.key_hash);
        if s.expired(now, ttl) || index.is_none() {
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
            index?,
            end,
            end.min(s.last_active_at.load(Relaxed) + ttl.idle),
        ))
    }

    pub fn authenticate(&self, headers: &HeaderMap, keys: &[ApiKey]) -> Option<usize> {
        let background = headers
            .get("x-ciallopa-background")
            .is_some_and(|v| v == "1");
        self.validate(cookie_id(headers)?, keys, self.limits(), background)
            .map(|v| v.0)
    }

    // Serialize the check and the failure charge, including concurrent attempts from one IP.
    fn try_login(&self, headers: &HeaderMap, key: &str) -> Response {
        let ip = source(headers);
        let mut failures = self.failures.lock().expect("login limit lock");
        let now = self.now();
        if let Some(times) = failures.get_mut(&ip) {
            times.retain(|&t| t + WINDOW_MS > now);
            if times.len() >= MAX_FAILURES {
                let wait = (times[0] + WINDOW_MS - now).div_ceil(1000);
                return (
                    StatusCode::TOO_MANY_REQUESTS,
                    [(header::RETRY_AFTER, wait.to_string())],
                    Json(json!({"error":{"message":"too many login attempts"}})),
                )
                    .into_response();
            }
        }
        let keys = self.config.keys();
        let index = crate::key_index(&keys, key);
        if let Some(i) = index.filter(|&i| keys[i].admin) {
            drop(failures);
            let ttl = self.limits();
            let token = self.create(&keys[i], ttl, cookie_id(headers));
            return (
                [(header::SET_COOKIE, cookie(headers, &token, ttl.max / 1000))],
                Json(json!({"ok":true})),
            )
                .into_response();
        }
        if failures.len() >= MAX_SOURCES && !failures.contains_key(&ip) {
            if let Some((&old, _)) = failures.iter().min_by_key(|(_, times)| times.back()) {
                failures.remove(&old);
            }
        }
        failures.entry(ip).or_default().push_back(now);
        if index.is_some() {
            crate::admin_required()
        } else {
            err(StatusCode::UNAUTHORIZED, "invalid api key")
        }
    }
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

type StateRef = Arc<Sessions>;

async fn status(State(s): State<StateRef>, headers: HeaderMap) -> Response {
    let keys = s.config.keys();
    let ttl = s.limits();
    let info = cookie_id(&headers).and_then(|id| s.validate(id, &keys, ttl, true));
    match info {
        None => Json(json!({"authenticated":false})).into_response(),
        Some((i, end, idle)) => Json(json!({
            "authenticated":true, "label":keys[i].label,
            "idle_ttl_secs":ttl.idle / 1000, "max_ttl_secs":ttl.max / 1000,
            "expires_at_ms":end, "idle_expires_at_ms":idle,
        }))
        .into_response(),
    }
}

#[derive(Deserialize)]
struct Login {
    key: String,
}

async fn login(State(s): State<StateRef>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let headers = &parts.headers;
    if let Some(r) = csrf(headers) {
        return r;
    }
    let Ok(body) = to_bytes(body, 8192).await else {
        return err(StatusCode::PAYLOAD_TOO_LARGE, "login body exceeds 8 KiB");
    };
    let Ok(login) = serde_json::from_slice::<Login>(&body) else {
        return err(StatusCode::BAD_REQUEST, "expected a JSON object with a key");
    };
    s.try_login(headers, login.key.trim())
}

async fn logout(State(s): State<StateRef>, headers: HeaderMap) -> Response {
    if let Some(r) = csrf(&headers) {
        return r;
    }
    if let Some(id) = cookie_id(&headers) {
        s.remove(id);
    }
    (
        [(header::SET_COOKIE, cookie(&headers, "", 0))],
        Json(json!({"ok":true})),
    )
        .into_response()
}

pub(super) fn routes(s: StateRef) -> Router {
    Router::new()
        .route("/admin/v1/session", get(status))
        .route("/admin/v1/session/login", post(login))
        .route("/admin/v1/session/logout", post(logout))
        .layer(axum::middleware::map_response(|r: Response| async {
            ([(header::CACHE_CONTROL, "no-store")], r)
        }))
        .with_state(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ciallopa_core::{config::ApiKeyEntry, Config};
    use std::time::Duration;
    use tokio::time::advance;

    const ADMIN: &str = "sk-admin-0123456789abcdef";

    fn setup() -> Sessions {
        let config = Config::parse(&format!(
            "api_keys = [{{label='ops', key='{ADMIN}', admin=true}}, 'sk-user-0123456789']\n\
             [ui]\nsession_idle_ttl='5m'\nsession_max_ttl='10m'"
        ))
        .unwrap();
        Sessions::new(Arc::new(config.into()))
    }

    fn issue(s: &Sessions) -> HeaderMap {
        let token = s.create(&s.config.keys()[0], s.limits(), None);
        assert_eq!(URL_SAFE_NO_PAD.decode(&token).unwrap().len(), 32);
        let mut h = HeaderMap::new();
        h.insert(
            header::COOKIE,
            format!("other=a; {COOKIE}={token}; tail=b")
                .parse()
                .unwrap(),
        );
        h
    }

    #[tokio::test(start_paused = true)]
    async fn polls_and_probes_do_not_extend_idle() {
        let s = Arc::new(setup());
        let mut h = issue(&s);
        h.insert("x-ciallopa-background", "1".parse().unwrap());
        advance(Duration::from_millis(299_999)).await;
        assert_eq!(s.authenticate(&h, &s.config.keys()), Some(0));
        assert_eq!(status(State(s.clone()), h.clone()).await.status(), 200);
        advance(Duration::from_millis(1)).await;
        assert_eq!(s.authenticate(&h, &s.config.keys()), None);
        assert!(s.active.read().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn throttled_activity_slides_only_until_absolute_deadline() {
        let s = setup();
        let id = cookie_id(&issue(&s)).unwrap();
        let check = || s.validate(id, &s.config.keys(), s.limits(), false);
        let end = s.epoch_ms + 600_000;
        advance(Duration::from_secs(74)).await;
        assert_eq!(check(), Some((0, end, s.epoch_ms + 300_000)));
        advance(Duration::from_secs(1)).await;
        assert_eq!(check(), Some((0, end, s.epoch_ms + 375_000)));
        advance(Duration::from_secs(290)).await;
        assert_eq!(check(), Some((0, end, end)));
        advance(Duration::from_secs(234)).await;
        assert_eq!(check(), Some((0, end, end)));
        advance(Duration::from_secs(1)).await;
        assert!(check().is_none());
        assert!(s.active.read().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn hot_changes_apply_to_existing_sessions() {
        for absolute in [false, true] {
            let s = setup();
            let mut cfg = (*s.config.load()).clone();
            cfg.ui.session_idle_ttl = "10m".into();
            s.config.store(cfg.clone());
            let h = issue(&s);
            advance(Duration::from_secs(301)).await;
            if absolute {
                assert_eq!(s.authenticate(&h, &s.config.keys()), Some(0));
                cfg.ui.session_max_ttl = "5m".into();
            }
            cfg.ui.session_idle_ttl = "5m".into();
            s.config.store(cfg);
            assert_eq!(s.authenticate(&h, &s.config.keys()), None);
        }
    }

    #[test]
    fn revocation_is_final_even_if_key_is_restored() {
        let s = setup();
        let original = s.config.load();
        for change in ["remove", "rename", "rotate", "demote"] {
            let h = issue(&s);
            let mut cfg = (*original).clone();
            let ApiKeyEntry::Labeled {
                key, label, admin, ..
            } = &mut cfg.api_keys[0]
            else {
                unreachable!()
            };
            match change {
                "remove" => {
                    cfg.api_keys.remove(0);
                }
                "rename" => label.push('2'),
                "rotate" => key.push('2'),
                _ => *admin = false,
            }
            s.config.store(cfg);
            assert_eq!(s.authenticate(&h, &s.config.keys()), None, "{change}");
            s.config.store((*original).clone());
            assert_eq!(s.authenticate(&h, &s.config.keys()), None, "{change}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn capacity_evicts_least_active_and_logout_invalidates_immediately() {
        let s = Arc::new(setup());
        let recent = issue(&s);
        advance(Duration::from_secs(1)).await;
        let oldest = issue(&s);
        advance(Duration::from_secs(75)).await;
        assert_eq!(s.authenticate(&recent, &s.config.keys()), Some(0));
        for _ in 1..CAPACITY {
            issue(&s);
        }
        assert_eq!(s.active.read().unwrap().len(), CAPACITY);
        assert_eq!(s.authenticate(&oldest, &s.config.keys()), None);
        assert_eq!(s.authenticate(&recent, &s.config.keys()), Some(0));
        let mut headers = recent.clone();
        headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
        assert_eq!(logout(State(s.clone()), headers).await.status(), 200);
        assert_eq!(s.authenticate(&recent, &s.config.keys()), None);
        advance(Duration::from_secs(300)).await;
        issue(&s);
        assert_eq!(s.active.read().unwrap().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn login_limits_only_failures_per_source_in_sliding_window() {
        let s = setup();
        let keys = s.config.keys();
        let attempt = |key| s.try_login(&HeaderMap::new(), key);
        for _ in 0..12 {
            assert_eq!(attempt(ADMIN).status(), 200);
        }
        assert_eq!(attempt(&keys[1].key).status(), 403);
        advance(Duration::from_secs(10)).await;
        for _ in 0..9 {
            assert_eq!(attempt("wrong").status(), 401);
        }
        let r = attempt("wrong");
        assert_eq!(r.status(), 429);
        assert_eq!(r.headers()[header::RETRY_AFTER], "50");
        let mut h = HeaderMap::new();
        assert_eq!(source(&h), None);
        h.insert("x-forwarded-for", "192.0.2.1, 192.0.2.2".parse().unwrap());
        assert_eq!(source(&h), Some("192.0.2.1".parse().unwrap()));
        h.insert("cf-connecting-ip", "2001:db8::1".parse().unwrap());
        assert_eq!(source(&h), Some("2001:db8::1".parse().unwrap()));
        assert_eq!(s.try_login(&h, ADMIN).status(), 200);
        advance(Duration::from_secs(50)).await;
        assert_eq!(attempt("wrong").status(), 401);
        assert_eq!(attempt("wrong").headers()[header::RETRY_AFTER], "10");
    }

    #[test]
    fn secure_only_over_https_including_logout() {
        let mut h = HeaderMap::new();
        let plain = "ciallopa_session=t; Path=/; HttpOnly; SameSite=Lax; Max-Age=600";
        assert_eq!(cookie(&h, "t", 600), plain);
        h.insert("x-forwarded-proto", "https".parse().unwrap());
        assert_eq!(cookie(&h, "t", 600), format!("{plain}; Secure"));
        h.clear();
        h.insert("cf-visitor", r#"{"scheme":"https"}"#.parse().unwrap());
        assert!(cookie(&h, "", 0).ends_with("Max-Age=0; Secure"));
    }
}
