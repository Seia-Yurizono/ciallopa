//! HTTP server wiring: /healthz (no auth), API-key forwarding routes, and the session-gated
//! management plane when the UI is enabled.
//! **Owner: lead.**
use axum::{
    body::Body,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, Request, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use ciallopa_forward::AppState;
use std::sync::Arc;
use subtle::ConstantTimeEq;

pub mod accounts_api;
pub mod affinity_store;
pub use reset_credits::auto_reset;
pub mod client_fp;
pub mod doctor;
pub mod host;
mod http;
pub mod init;
pub mod prices;
pub mod refresh_sched;
pub mod reset_credits;
mod runtime_api;
mod session;
pub mod settings;
pub mod ui;
pub mod usage_api;
pub mod users;
mod users_api;

fn presented_key(h: &HeaderMap) -> Option<&str> {
    if let Some(v) = h.get("x-api-key").and_then(|v| v.to_str().ok()) {
        return Some(v.trim());
    }
    let v = h.get(::http::header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, rest) = v.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| rest.trim())
}

/// Index of the matching key; compares against every key (no early exit).
pub fn key_index(keys: &[ciallopa_core::config::ApiKey], got: &str) -> Option<usize> {
    let mut found = None;
    for (i, k) in keys.iter().enumerate() {
        if bool::from(k.key.as_bytes().ct_eq(got.as_bytes())) {
            found = Some(i);
        }
    }
    found
}

/// Body limit for the management and usage APIs, read from live config so a hot
/// `max_body_mb` change applies to the next request. Forwarding routes enforce the same
/// limit (and the buffered-body budget) in their own extractor.
async fn live_body_limit(
    State(cfg): State<Arc<ciallopa_core::settings::SharedConfig>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let limit = cfg.load().max_body_mb.saturating_mul(1024 * 1024);
    let (parts, body) = req.into_parts();
    match ciallopa_forward::read_body_limited(&parts.headers, body, limit).await {
        Ok(b) => next.run(Request::from_parts(parts, Body::from(b))).await,
        Err(r) => r,
    }
}

/// Runtime plane: `/v1` forwarding routes accept API keys only (never a session cookie).
async fn require_key(
    State(config): State<Arc<ciallopa_core::settings::SharedConfig>>,
    mut req: Request<Body>,
    next: Next,
) -> Response {
    // Current snapshot on every request: added / removed keys apply immediately.
    let keys = config.keys();
    match presented_key(req.headers()).and_then(|k| key_index(&keys, k)) {
        Some(i) => {
            let k = &keys[i];
            // Only the label travels with the request (usage log); never the key.
            let label: Arc<str> = Arc::from(k.label.as_str());
            // Learn the Codex client fingerprint (validated UA + originator pair; HTTP and WS).
            ciallopa_core::fingerprint::observe(req.headers(), Some(&label));
            req.extensions_mut().insert(ciallopa_forward::ClientKey {
                label,
                key_digest: k.key_digest,
                quota_share_percent: k.quota_share_percent,
                allowed_accounts: k.allowed_accounts.clone(),
            });
            next.run(req).await
        }
        None => (StatusCode::UNAUTHORIZED, r#"{"error":"invalid api key"}"#).into_response(),
    }
}

/// `ciallopa healthcheck`: GET /healthz on the configured listen address (an unspecified
/// address is probed on loopback); true on a 200 within `timeout`. Plain HTTP/1.1 over TCP, no
/// client dependencies.
pub async fn healthcheck(listen: std::net::SocketAddr, timeout: std::time::Duration) -> bool {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut addr = listen;
    if addr.ip().is_unspecified() {
        addr.set_ip(match addr {
            std::net::SocketAddr::V4(_) => std::net::Ipv4Addr::LOCALHOST.into(),
            std::net::SocketAddr::V6(_) => std::net::Ipv6Addr::LOCALHOST.into(),
        });
    }
    let probe = async {
        let mut s = tokio::net::TcpStream::connect(addr).await.ok()?;
        let req = format!("GET /healthz HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        s.write_all(req.as_bytes()).await.ok()?;
        let mut buf = [0u8; 64];
        let mut n = 0;
        while n < 12 {
            match s.read(&mut buf[n..]).await.ok()? {
                0 => break,
                m => n += m,
            }
        }
        let line = std::str::from_utf8(&buf[..n]).ok()?;
        Some(line.starts_with("HTTP/1.1 200") || line.starts_with("HTTP/1.0 200"))
    };
    matches!(tokio::time::timeout(timeout, probe).await, Ok(Some(true)))
}

async fn healthz() -> &'static str {
    "ok\n"
}

/// Production OAuth client for `proxy_url`; `CIALLOPA_OAUTH_ISSUER` (legacy
/// `CPA_LITE_OAUTH_ISSUER`) overrides the issuer (tests / mocks only).
/// OAuth client on the effective egress of `cfg`.
pub fn oauth_client(
    cfg: &ciallopa_core::Config,
) -> Result<ciallopa_auth::OAuthClient, ciallopa_core::AuthError> {
    let mut c = ciallopa_auth::OAuthClient::new(&cfg.effective_proxy(), cfg.ipv6)?;
    if let Some((i, _)) = ciallopa_core::config::env_var("OAUTH_ISSUER") {
        if !i.is_empty() {
            c.issuer = i.trim_end_matches('/').to_string();
        }
    }
    Ok(c)
}

/// App without a config file (built-in defaults; reload and writes unavailable).
pub fn build_app(state: AppState) -> Router {
    let s = settings::Settings::new(state, None, None);
    build_app_with(s)
}

/// App with live settings (config file, reload pipeline, admin config / account API).
pub fn build_app_with(s: Arc<settings::Settings>) -> Router {
    build_router(s)
}

/// Rebuild the live cycle-share state before serving traffic.
pub async fn hydrate_cycle_shares(state: &AppState) {
    let Some(rec) = &state.usage else {
        return;
    };
    let accounts = state
        .accounts
        .accounts()
        .iter()
        .map(|a| a.id.clone())
        .collect::<Vec<_>>();
    match rec.load_cycle_shares(accounts).await {
        Ok(shares) => {
            for (id, hydration) in shares {
                state.router.hydrate_cycle_share(&id, hydration);
            }
        }
        Err(error) => {
            tracing::warn!(%error, "cycle share checkpoint unavailable; awaiting live quota")
        }
    }
}

/// Construct routes without starting timers, writers or detached tasks.
///
/// Two planes that never share credentials: `/v1` forwarding behind API keys, and (only when
/// `ui.enabled`) the management page with its `/admin/v1` + `/usage/v1` APIs behind user
/// sessions. With the UI off nothing of the second plane is mounted and `users.db` is never
/// opened.
pub fn build_router(s: Arc<settings::Settings>) -> Router {
    let state = s.st.clone();
    if let Some(rec) = &state.usage {
        rec.track_cycle_share_baselines(state.router.clone());
    }
    let cfg = state.config.load();
    let runtime = ciallopa_forward::routes(state.clone()).layer(middleware::from_fn_with_state(
        state.config.clone(),
        require_key,
    ));
    let mut app = Router::new().route("/healthz", get(healthz)).merge(runtime);
    if cfg.ui.enabled {
        let sessions = Arc::new(session::Sessions::new(
            state.config.clone(),
            s.users.clone(),
        ));
        let usage = usage_api::routes(
            state.usage.clone(),
            state.accounts.clone(),
            state.egress.clone(),
            Some(state.config.clone()),
        );
        let resets = reset_credits::routes(state.clone(), s.rc.clone());
        let management = usage
            .merge(resets)
            .merge(runtime_api::routes(state.clone()))
            .merge(client_fp::routes())
            .merge(settings::routes(s.clone()))
            .merge(accounts_api::routes(s))
            .merge(users_api::routes(sessions.clone()))
            .merge(session::routes(sessions.clone()))
            .route_layer(middleware::from_fn_with_state(
                state.config.clone(),
                live_body_limit,
            ))
            .route_layer(DefaultBodyLimit::disable())
            .route_layer(middleware::from_fn_with_state(
                sessions.clone(),
                session::require_session,
            ));
        app = app
            .merge(ui::routes())
            .merge(session::public_routes(sessions))
            .merge(management);
    }
    app.fallback(|| async { StatusCode::NOT_FOUND })
}

/// Owned background work. Dropping it cancels every timer and persister.
pub struct Background {
    settings: Arc<settings::Settings>,
    handles: Vec<tokio::task::JoinHandle<()>>,
}
impl Background {
    /// Call before closing the usage recorder, after requests have drained.
    pub fn flush(&self) {
        if let Some(rec) = &self.settings.st.usage {
            self.settings.rc.flush(rec);
        }
    }
    pub fn stop(&self) {
        for handle in &self.handles {
            handle.abort();
        }
    }
}
impl Drop for Background {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Explicit runtime startup; initial account registration completes before any sweep.
pub async fn spawn_background(settings: Arc<settings::Settings>) -> Background {
    settings.init_known_accounts().await;
    let (st, rc) = (settings.st.clone(), settings.rc.clone());
    let mut handles = vec![reset_credits::spawn_poller(st.clone(), rc.clone())];
    if let Some(rec) = &st.usage {
        handles.extend([
            rc.auto.spawn_persist(rec.clone()),
            rc.quota_auto.spawn_persist(rec.clone()),
            reset_credits::spawn_quota_poller(st.clone(), rc.clone()),
            auto_reset::spawn(st, rc),
        ]);
    }
    Background { settings, handles }
}
