//! Map /v1 to /codex and backend-client paths to /wham; other backend paths pass through.
mod admission;
mod attempt;
mod budget;
mod classify;
pub(crate) mod downstream;
mod egress;
mod encrypted;
mod errors;
mod headers;
mod http;
mod image_events;
mod images;
mod limits;
mod models;
mod pool;
mod reqbody;
mod response_body;
mod sse;
mod timing;
mod turn_state;
mod usage;
mod ws;
mod ws_upgrade;

pub use ciallopa_routing::parse_quota;
pub use egress::{EgressStatus, Seen as EgressBlockSeen};
pub use headers::{downstream_headers, upstream_headers};
pub use reqbody::read_limited as read_body_limited;
pub use turn_state::forget_account as forget_turn_state;

use axum::{
    body::Bytes,
    extract::{FromRequest, OriginalUri, Request, State},
    http::{HeaderMap, Method},
    response::Response,
    routing::{any, get, post},
    Router,
};
use ciallopa_core::settings::SharedConfig;
use ciallopa_core::{AccountStore, RouteRequest, Router as AccountRouter};
use ciallopa_upstream::UpstreamClient;
use std::sync::Arc;

/// The client key that authenticated the request (inserted by the server's key middleware as
/// a request extension): label, secret digest and limits. Never the key itself.
#[derive(Clone, Debug)]
pub struct ClientKey {
    pub label: Arc<str>,
    /// SHA-256 of the secret; finds the live key again after a hot reload.
    pub key_digest: [u8; 32],
    pub quota_share_percent: Option<u8>,
    pub allowed_accounts: Option<Arc<[ciallopa_core::AccountId]>>,
}

/// Re-reads the key's limits from the live config, matched by secret digest (never by label).
/// `false` when the key was deleted or rotated out: the caller answers `invalid_api_key`.
/// Exempt routes (no `client_key_label`) keep `quota_share_percent = None`.
pub(crate) fn refresh_live_key(config: &SharedConfig, route: &mut RouteRequest) -> bool {
    let Some(digest) = route.key_digest else {
        return true; // synthetic RouteRequest without a ClientKey
    };
    let keys = config.keys();
    let Some(live) = keys.iter().find(|k| k.key_digest == digest) else {
        return false;
    };
    route.allowed_accounts = live.allowed_accounts.clone();
    if route.client_key_label.is_some() {
        route.quota_share_percent = live.quota_share_percent;
    }
    true
}

#[derive(Clone)]
pub struct AppState {
    /// Live configuration. Retain request-scoped options across awaits; routing/error
    /// policies can read a newer snapshot at their documented decision boundaries.
    pub config: Arc<SharedConfig>,
    pub accounts: Arc<dyn AccountStore>,
    pub router: Arc<dyn AccountRouter>,
    pub upstream: Arc<UpstreamClient>,
    pub usage: Option<Arc<ciallopa_usage::Recorder>>,
    pub egress: Arc<EgressStatus>,
}

pub fn routes(state: AppState) -> Router {
    let cache = models::ModelsCache::default();
    let v1_image = post(images::handler).fallback(|State(st): State<AppState>| async move {
        images::v1_fallback(&st, ::http::StatusCode::METHOD_NOT_ALLOWED)
    });
    let unknown_image = any(|State(st): State<AppState>| async move {
        images::v1_fallback(&st, ::http::StatusCode::NOT_FOUND)
    });
    Router::new()
        .route(
            "/backend-api/codex/responses",
            post(responses).get(ws::handler),
        )
        .route("/v1/responses", post(responses).get(ws::handler))
        .route("/backend-api/codex/responses/compact", post(responses))
        .route("/v1/responses/compact", post(responses))
        .route("/backend-api/codex/models", get(models::handler))
        .route("/v1/models", get(models::handler))
        .route(
            "/backend-api/codex/images/generations",
            any(passthrough).post(images::handler),
        )
        .route(
            "/backend-api/codex/images/edits",
            any(passthrough).post(images::handler),
        )
        .route("/v1/images/generations", v1_image.clone())
        .route("/v1/images/edits", v1_image)
        .route("/v1/images", unknown_image.clone())
        .route("/v1/images/", unknown_image.clone())
        .route("/v1/images/{*rest}", unknown_image)
        .route("/backend-api/{*rest}", any(passthrough))
        .route("/api/codex/{*rest}", any(passthrough))
        .layer(axum::Extension(cache))
        .layer(axum::middleware::map_response_with_state(
            state.config.clone(),
            |State(config): State<Arc<SharedConfig>>, response: Response| async move {
                errors::clamp_retry_after(
                    response,
                    config.load().upstream_opts.overload_cooldown_max_secs,
                )
            },
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            admission::admit,
        ))
        .with_state(state)
}

/// Client path → upstream path (relative to `upstream`, default `https://chatgpt.com/backend-api`).
pub fn map_path(path_and_query: &str) -> Option<String> {
    if let Some(r) = path_and_query.strip_prefix("/backend-api") {
        return r.starts_with('/').then(|| r.to_string());
    }
    if let Some(r) = path_and_query.strip_prefix("/api/codex/") {
        return Some(format!("/wham/{r}"));
    }
    if let Some(r) = path_and_query.strip_prefix("/v1/") {
        if r.starts_with("responses") || r.starts_with("models") {
            return Some(format!("/codex/{r}"));
        }
    }
    None
}

fn pq(uri: &::http::Uri) -> &str {
    uri.path_and_query().map(|p| p.as_str()).unwrap_or("/")
}

pub(crate) fn session_route(
    headers: &HeaderMap,
    body: Option<&serde_json::Value>,
    key: &Key,
) -> RouteRequest {
    RouteRequest {
        model: body
            .and_then(|b| b.get("model"))
            .and_then(|m| m.as_str())
            .unwrap_or_default()
            .to_string(),
        session: ciallopa_routing::extract_session(headers, body),
        client_key_label: key.as_ref().map(|k| k.label.clone()),
        key_digest: key.as_ref().map(|k| k.key_digest),
        quota_share_percent: key.as_ref().and_then(|k| k.quota_share_percent),
        allowed_accounts: key.as_ref().and_then(|k| k.allowed_accounts.clone()),
        ..Default::default()
    }
}

pub(crate) type Key = Option<axum::Extension<ClientKey>>;

pub(crate) fn key_label(k: &Key) -> Option<&str> {
    k.as_ref().map(|e| &*e.0.label)
}

async fn responses(
    State(st): State<AppState>,
    key: Key,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    body: reqbody::ReqBody,
) -> Response {
    forward(st, key, Method::POST, &uri, headers, body, true).await
}

async fn passthrough(
    State(st): State<AppState>,
    key: Key,
    method: Method,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    request: Request,
) -> Response {
    if !st.config.load().images.enabled
        && ["/backend-api/codex/images", "/api/codex/images"]
            .iter()
            .any(|base| {
                uri.path()
                    .strip_prefix(base)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            })
    {
        return images::disabled();
    }
    let body = match reqbody::ReqBody::from_request(request, &st).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    forward(st, key, method, &uri, headers, body, false).await
}

async fn forward(
    st: AppState,
    key: Key,
    method: Method,
    uri: &::http::Uri,
    headers: HeaderMap,
    req: reqbody::ReqBody,
    inspect: bool,
) -> Response {
    let Some(path) = map_path(pq(uri)) else {
        return errors::json_error(::http::StatusCode::NOT_FOUND, "not_found", "unknown path");
    };
    let parsed = if inspect {
        let limit = st.config.load().max_body_mb.saturating_mul(1024 * 1024);
        reqbody::inspect_json(&headers, &req.bytes, limit)
    } else {
        None
    };
    let mut route = session_route(&headers, parsed.as_ref(), &key);
    if admission::exempt(&method, uri.path()) {
        // Share accounting is off, but the allowlist and the key digest still apply.
        route.quota_share_percent = None;
        route.client_key_label = None;
    }
    let tier = usage::request_tier(parsed.as_ref());
    let trk = if inspect {
        usage::endpoint_of(&path).and_then(|ep| {
            let mut t = usage::Tracker::start_at(
                &st,
                ciallopa_usage::Transport::Sse,
                ep,
                key_label(&key),
                req.started?,
            )?;
            t.headers(&headers);
            t.meta(parsed.as_ref());
            Some(t)
        })
    } else {
        None
    };
    let expect_sse = inspect && client_wants_sse(&path, &headers, parsed.as_ref());
    // The parsed request is as large as the body; free it before making another copy.
    drop(parsed);
    let (compress_requests, gzip_responses) = {
        let config = st.config.load();
        (
            config.upstream_opts.compress_requests,
            config.upstream_opts.gzip_responses,
        )
    };
    let decode_response = usage_query(&method, &path)
        || inspect && method == Method::POST && path.split('?').next() == Some("/codex/responses");
    let (mut headers, body) = if inspect {
        prepare_responses_body(
            &path,
            &method,
            headers,
            req.bytes.clone(),
            compress_requests,
            |z| req.wrap(z),
        )
    } else {
        (headers, req.bytes.clone())
    };
    if decode_response {
        // This hop has its own encoding contract, independent of the downstream client.
        // Retries and pre-output replays keep the same choice in Outbound.
        headers.insert(
            ::http::header::ACCEPT_ENCODING,
            ::http::HeaderValue::from_static(if gzip_responses { "gzip" } else { "identity" }),
        );
    }
    if usage_query(&method, &path) {
        // The answer depends on the pool: a 304 of one account would revive an outdated one.
        headers.remove(::http::header::IF_NONE_MATCH);
        headers.remove(::http::header::IF_MODIFIED_SINCE);
    }
    drop(req);
    let ob = crate::attempt::Outbound {
        method,
        path,
        headers,
        body,
        route,
        expect_sse,
        decode_response,
        tier,
    };
    crate::http::exchange::send_streaming(&st, ob, trk).await
}

/// The client's own usage query, whose answer is read to show the pool's windows.
pub(crate) fn usage_query(method: &Method, upstream_path: &str) -> bool {
    method == Method::GET && upstream_path.split('?').next() == Some("/wham/usage")
}

/// `/responses`-family request that asked for a stream (`"stream": true` or
/// `Accept: text/event-stream`).
pub(crate) fn client_wants_sse(
    path: &str,
    headers: &HeaderMap,
    body: Option<&serde_json::Value>,
) -> bool {
    if !path.starts_with("/codex/responses") {
        return false;
    }
    accepts_sse(headers)
        || body
            .and_then(|b| b.get("stream"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
}

fn accepts_sse(headers: &HeaderMap) -> bool {
    headers
        .get_all(::http::header::ACCEPT)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| v.to_ascii_lowercase().contains("text/event-stream"))
}

/// Official Codex compression level (`codex-rs/http-client/src/request.rs`).
const ZSTD_LEVEL: i32 = 3;

/// `/responses` request shaping (after the plaintext was inspected): drop the client's
/// `Accept-Encoding` before applying this hop's response policy, and zstd-compress
/// plaintext `POST /codex/responses` bodies like official Codex. The returned bytes are reused
/// verbatim for every retry / failover attempt.
pub(crate) fn prepare_responses_body(
    path: &str,
    method: &Method,
    mut headers: HeaderMap,
    body: Bytes,
    compress: bool,
    wrap: impl FnOnce(Vec<u8>) -> Bytes,
) -> (HeaderMap, Bytes) {
    headers.remove(::http::header::ACCEPT_ENCODING);
    let route = path.split('?').next().unwrap_or(path);
    if !compress || method != Method::POST || route != "/codex/responses" || body.is_empty() {
        return (headers, body);
    }
    let encs: Vec<String> = headers
        .get_all(::http::header::CONTENT_ENCODING)
        .iter()
        .map(|v| v.to_str().unwrap_or("?").trim().to_ascii_lowercase())
        .collect();
    if encs.iter().any(|e| !e.is_empty() && e != "identity") {
        return (headers, body);
    }
    match zstd::stream::encode_all(&body[..], ZSTD_LEVEL) {
        Ok(z) => {
            headers.remove(::http::header::CONTENT_ENCODING);
            headers.remove(::http::header::CONTENT_LENGTH);
            headers.insert(
                ::http::header::CONTENT_ENCODING,
                ::http::HeaderValue::from_static("zstd"),
            );
            (headers, wrap(z))
        }
        Err(e) => {
            tracing::warn!(error = %e, "zstd request compression failed; forwarding plaintext");
            (headers, body)
        }
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes as B;
    fn prep(
        p: &str,
        m: &::http::Method,
        h: ::http::HeaderMap,
        b: B,
        c: bool,
    ) -> (::http::HeaderMap, B) {
        super::prepare_responses_body(p, m, h, b, c, B::from)
    }
    use ::http::{HeaderMap, HeaderValue, Method};
    use bytes::Bytes;

    fn hm(kv: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in kv {
            h.append(*k, HeaderValue::from_static(v));
        }
        h
    }

    #[test]
    fn compresses_plain_responses() {
        let raw = Bytes::from_static(br#"{"model":"m","input":[]}"#);
        let (h, b) = prep(
            "/codex/responses",
            &Method::POST,
            hm(&[
                ("accept-encoding", "gzip"),
                ("content-encoding", "identity"),
            ]),
            raw.clone(),
            true,
        );
        assert_eq!(h["content-encoding"], "zstd");
        assert!(h.get("accept-encoding").is_none());
        assert_eq!(zstd::decode_all(&b[..]).unwrap(), raw.to_vec());
    }

    #[test]
    fn leaves_other_bodies() {
        let raw = Bytes::from_static(b"{}");
        for (path, h, on) in [
            (
                "/codex/responses",
                hm(&[("content-encoding", "gzip")]),
                true,
            ),
            ("/codex/responses/compact", HeaderMap::new(), true),
            ("/codex/responses", HeaderMap::new(), false),
        ] {
            let (o, b) = prep(path, &Method::POST, h.clone(), raw.clone(), on);
            assert_eq!(b, raw, "{path}");
            assert_eq!(
                o.get("content-encoding"),
                h.get("content-encoding"),
                "{path}"
            );
        }
    }

    #[test]
    fn maps() {
        use super::map_path as m;
        assert_eq!(
            m("/backend-api/codex/responses").as_deref(),
            Some("/codex/responses")
        );
        assert_eq!(m("/backend-api/wham/usage").as_deref(), Some("/wham/usage"));
        assert_eq!(
            m("/api/codex/usage?x=1").as_deref(),
            Some("/wham/usage?x=1")
        );
        assert_eq!(
            m("/v1/models?client_version=1").as_deref(),
            Some("/codex/models?client_version=1")
        );
        assert_eq!(
            m("/v1/responses/compact").as_deref(),
            Some("/codex/responses/compact")
        );
        assert_eq!(m("/v1/chat/completions"), None);
        assert_eq!(m("/backend-apix"), None);
    }
}

#[cfg(test)]
mod live_key_tests {
    use super::*;

    #[test]
    fn refresh_live_key_matches_the_digest_and_keeps_exempt_shares_off() {
        let cfg = ciallopa_core::Config::parse(
            "api_keys = [{ label = 'k', key = 'sk-live-key-0123456789', quota_share_percent = 40, allowed_accounts = ['b'] }]",
        )
        .unwrap();
        let live = cfg.keys().remove(0);
        let shared = SharedConfig::new(cfg);
        assert!(refresh_live_key(&shared, &mut RouteRequest::default()));
        let mut route = RouteRequest {
            client_key_label: Some("k".into()),
            key_digest: Some(live.key_digest),
            ..Default::default()
        };
        assert!(refresh_live_key(&shared, &mut route));
        assert_eq!(route.quota_share_percent, Some(40));
        assert!(route.allows("b") && !route.allows("a"));
        let mut exempt = RouteRequest {
            key_digest: Some(live.key_digest),
            ..Default::default()
        };
        assert!(refresh_live_key(&shared, &mut exempt));
        assert_eq!(exempt.quota_share_percent, None);
        assert!(!exempt.allows("a"));
        let mut gone = RouteRequest {
            client_key_label: Some("k".into()),
            key_digest: Some([7; 32]),
            ..Default::default()
        };
        assert!(!refresh_live_key(&shared, &mut gone));
    }
}
