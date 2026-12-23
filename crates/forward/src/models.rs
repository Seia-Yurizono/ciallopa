//! Pool-wide Codex model catalog with local validators and a bounded cache.
use crate::headers::upstream_headers;
use crate::limits::{read_body, BodyFailure, MODELS_BODY_LIMIT};
use crate::{errors, map_path, pq, response_body, timing, AppState};
use axum::body::Body;
use axum::extract::{OriginalUri, State};
use axum::response::Response;
use axum::Extension;
use bytes::Bytes;
use ciallopa_core::catalog::ErrorCode;
use ciallopa_core::AccountId;
use futures::{stream, StreamExt};
use http::header::{ACCEPT_ENCODING, CONTENT_TYPE, COOKIE, ETAG, IF_MODIFIED_SINCE, IF_NONE_MATCH};
use http::{HeaderMap, HeaderValue, StatusCode};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::cmp::{Ordering, Reverse};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

const TTL: Duration = Duration::from_secs(300);
const PARTIAL_TTL: Duration = Duration::from_secs(15);
const MAX_ENTRIES: usize = 64;
const MAX_CACHE_BYTES: usize = 16 * 1024 * 1024;
const MAX_CONCURRENT_MODEL_FETCHES: usize = 8;
const MODEL_FETCH_TIMEOUT: Duration = Duration::from_secs(3);
const OVERALL_MODELS_TIMEOUT: Duration = Duration::from_secs(4);
const CATALOG_LIMIT: usize = 1024 * 1024;

#[derive(Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    path: String,
    originator: String,
    accounts_generation: u64,
    plan_generation: u64,
    /// Canonical allowlist of the client key: restricted keys never share a catalog with
    /// keys that may see other subscriptions.
    allowed_accounts: Option<Arc<[AccountId]>>,
}

struct Entry {
    stored: Instant,
    ttl: Duration,
    headers: HeaderMap,
    body: Bytes,
}

impl Entry {
    fn fresh(&self) -> bool {
        self.stored.elapsed() < self.ttl
    }
}

#[derive(Clone, Default)]
pub(crate) struct ModelsCache(Arc<Mutex<HashMap<CacheKey, Entry>>>);

fn cache_response(
    cache: &mut HashMap<CacheKey, Entry>,
    key: CacheKey,
    headers: HeaderMap,
    body: Bytes,
    ttl: Duration,
) {
    cache.retain(|k, entry| {
        entry.fresh()
            && k.accounts_generation == key.accounts_generation
            && k.plan_generation == key.plan_generation
    });
    // Replacing one variant should not evict an unrelated entry unnecessarily.
    cache.remove(&key);
    let mut bytes: usize = cache.values().map(|entry| entry.body.len()).sum();
    while cache.len() >= MAX_ENTRIES || bytes + body.len() > MAX_CACHE_BYTES {
        let Some(oldest) = cache
            .iter()
            .min_by_key(|(_, entry)| entry.stored)
            .map(|(k, _)| k.clone())
        else {
            return;
        };
        if let Some(old) = cache.remove(&oldest) {
            bytes -= old.body.len();
        }
    }
    cache.insert(
        key,
        Entry {
            stored: Instant::now(),
            ttl,
            headers,
            body,
        },
    );
}

fn etag(body: &[u8]) -> HeaderValue {
    let digest = format!("{:x}", Sha256::digest(body));
    HeaderValue::from_str(&format!("W/\"{}\"", &digest[..32])).expect("hex ETag is a header value")
}

fn matches_etag(request: &HeaderMap, etag: &HeaderValue) -> bool {
    let tag = etag
        .as_bytes()
        .strip_prefix(b"W/")
        .unwrap_or(etag.as_bytes());
    request.get_all(IF_NONE_MATCH).iter().any(|value| {
        let bytes = value.as_bytes().trim_ascii();
        if bytes == b"*" {
            return true;
        }
        // RFC 9110 entity-tags are quoted and can contain a comma.
        let mut quoted = false;
        bytes
            .split(|&b| {
                if b == b'"' {
                    quoted = !quoted;
                }
                b == b',' && !quoted
            })
            .map(<[u8]>::trim_ascii)
            .any(|candidate| candidate.strip_prefix(b"W/").unwrap_or(candidate) == tag)
    })
}

fn respond(request: &HeaderMap, headers: &HeaderMap, body: Bytes) -> Response {
    if let Some(tag) = headers.get(ETAG).filter(|tag| matches_etag(request, tag)) {
        let mut r = Response::new(Body::empty());
        *r.status_mut() = StatusCode::NOT_MODIFIED;
        r.headers_mut().insert(ETAG, tag.clone());
        return r;
    }
    let mut r = Response::new(Body::from(body));
    *r.headers_mut() = headers.clone();
    r
}

#[derive(serde::Deserialize)]
struct Catalog {
    models: Vec<Value>,
}

enum FetchFailure {
    /// The client key was deleted while this fetch waited on a credential refresh.
    KeyRevoked,
    Other(&'static str),
    Status(StatusCode),
    Body(BodyFailure, Box<HeaderMap>),
}

async fn fetch_headers(
    st: &AppState,
    key_digest: Option<[u8; 32]>,
    id: &AccountId,
    url: &str,
    headers: &HeaderMap,
) -> Result<reqwest::Response, FetchFailure> {
    let mut creds = st
        .accounts
        .credentials(id)
        .await
        .map_err(|_| FetchFailure::Other("credentials"))?;
    let mut refreshed = false;
    loop {
        let (client, via_proxy) = st
            .upstream
            .http_for_attempt(id)
            .map_err(|_| FetchFailure::Other(ErrorCode::Transport.as_str()))?;
        let mut h = upstream_headers(headers, &creds);
        if let Some(cookie) = st.upstream.cookie_header(id, url) {
            h.insert(COOKIE, cookie);
        }
        let resp = client
            .get(url)
            .headers(h)
            .send()
            .await
            .map_err(|e| FetchFailure::Other(errors::net_code(&e, via_proxy)))?;
        st.upstream.store_cookies(id, url, resp.headers());
        if resp.status() != StatusCode::UNAUTHORIZED || refreshed {
            return Ok(resp);
        }
        drop(resp);
        creds = st
            .accounts
            .force_refresh(id)
            .await
            .map_err(|_| FetchFailure::Other("refresh"))?;
        refreshed = true;
        // The 401 retry is a new dial: the key may have been deleted or this account
        // dropped from its allowlist during the refresh.
        let mut live = ciallopa_core::RouteRequest {
            key_digest,
            ..Default::default()
        };
        if !crate::refresh_live_key(&st.config, &mut live) {
            return Err(FetchFailure::KeyRevoked);
        }
        if !live.allows(id) {
            return Err(FetchFailure::Other("key_allowlist"));
        }
    }
}

async fn fetch(
    st: &AppState,
    key_digest: Option<[u8; 32]>,
    id: &AccountId,
    url: &str,
    headers: &HeaderMap,
    timeout: Duration,
) -> Result<(Option<String>, Catalog), FetchFailure> {
    let deadline = tokio::time::Instant::now() + timeout;
    let resp = tokio::time::timeout_at(deadline, fetch_headers(st, key_digest, id, url, headers))
        .await
        .map_err(|_| FetchFailure::Other(ErrorCode::HeaderTimeout.as_str()))??;
    if resp.status() != StatusCode::OK {
        return Err(FetchFailure::Status(resp.status()));
    }
    let h = resp.headers().clone();
    let plan = ciallopa_routing::parse_plan(&h);
    let resp = response_body::prepare(resp)
        .map_err(|_| FetchFailure::Other(ErrorCode::ResponseDecodeError.as_str()))?;
    let body = read_body(
        resp,
        MODELS_BODY_LIMIT,
        deadline.saturating_duration_since(tokio::time::Instant::now()),
    )
    .await
    .map_err(|e| FetchFailure::Body(e, Box::new(h)))?;
    let catalog =
        serde_json::from_slice(&body).map_err(|_| FetchFailure::Other("invalid_catalog"))?;
    Ok((plan, catalog))
}

fn plan_rank(plan: Option<&str>) -> u8 {
    match plan.map(|p| p.trim().to_ascii_lowercase()).as_deref() {
        Some("pro") => 5,
        Some("team" | "enterprise" | "business" | "hc_consumption" | "law" | "finserv") => 4,
        Some("plus") => 3,
        Some("go") => 2,
        Some("free") => 1,
        _ => 0,
    }
}

fn slug(model: &Value) -> Option<&str> {
    model
        .get("slug")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

struct RankedCatalog<'a> {
    rank: u8,
    id: &'a str,
    catalog: Catalog,
}

const UNION_FIELDS: [(&str, Option<&str>); 3] = [
    ("service_tiers", Some("id")),
    ("additional_speed_tiers", None),
    ("supported_reasoning_levels", Some("effort")),
];

fn union_array(items: &mut Vec<Value>, incoming: Vec<Value>, key: Option<&str>) {
    let mut seen = HashSet::new();
    for item in std::mem::take(items).into_iter().chain(incoming) {
        let identity = key.and_then(|k| item.get(k)).and_then(Value::as_str);
        if match identity {
            Some(id) => seen.insert(id.to_owned()),
            None => !items.contains(&item),
        } {
            items.push(item);
        }
    }
}

fn priority(model: &Map<String, Value>) -> f64 {
    model
        .get("priority")
        .and_then(Value::as_f64)
        .unwrap_or(f64::INFINITY)
}

fn merge_model(primary: &mut Map<String, Value>, mut secondary: Map<String, Value>) {
    for (field, key) in UNION_FIELDS {
        if let Some(Value::Array(incoming)) = secondary.remove(field) {
            let value = primary.entry(field).or_insert(Value::Null);
            if !value.is_array() {
                *value = Value::Array(Vec::new());
            }
            if let Value::Array(items) = value {
                union_array(items, incoming, key);
            }
        }
    }
    if secondary.get("visibility").and_then(Value::as_str) == Some("list") {
        primary.insert("visibility".into(), Value::String("list".into()));
    }
    if priority(&secondary) < priority(primary) {
        if let Some(p) = secondary.remove("priority") {
            primary.insert("priority".into(), p);
        }
    }
}

fn merge_catalogs(mut results: Vec<RankedCatalog<'_>>) -> Vec<Map<String, Value>> {
    results.sort_unstable_by_key(|r| (Reverse(r.rank), r.id));
    let mut models: Vec<Map<String, Value>> = Vec::new();
    let mut positions = HashMap::new();
    for result in results {
        for item in result.catalog.models {
            let Some(slug) = slug(&item).map(str::to_owned) else {
                continue;
            };
            let Value::Object(mut model) = item else {
                continue;
            };
            let next = models.len();
            let pos = *positions.entry(slug).or_insert(next);
            if pos == next {
                for (field, key) in UNION_FIELDS {
                    if let Some(Value::Array(items)) = model.get_mut(field) {
                        union_array(items, Vec::new(), key);
                    }
                }
                models.push(model);
            } else {
                merge_model(&mut models[pos], model);
            }
        }
    }
    models.sort_by(|a, b| {
        priority(a)
            .partial_cmp(&priority(b))
            .unwrap_or(Ordering::Equal)
    });
    models
}

fn encode_catalog(models: &[Map<String, Value>]) -> serde_json::Result<Bytes> {
    let mut body = b"{\"models\":[".to_vec();
    for (i, model) in models.iter().enumerate() {
        let len = body.len();
        if i > 0 {
            body.push(b',');
        }
        serde_json::to_writer(&mut body, model)?;
        // Reserve the final ]}. Once a model doesn't fit, drop the entire lower-priority tail.
        if body.len() + 2 >= CATALOG_LIMIT {
            tracing::warn!(
                dropped = models.len() - i,
                "model catalog exceeds response limit"
            );
            body.truncate(len);
            break;
        }
    }
    body.extend_from_slice(b"]}");
    // Don't retain the discarded tail's allocation in the cache.
    Ok(body.into_boxed_slice().into())
}

pub(crate) async fn handler(
    State(st): State<AppState>,
    Extension(cache): Extension<ModelsCache>,
    client: crate::Key,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
) -> Response {
    let Some(path) = map_path(pq(&uri)) else {
        return errors::json_error(StatusCode::NOT_FOUND, "not_found", "unknown path");
    };
    // The live key, not the admission snapshot: a narrowed allowlist applies at once.
    let allowed = match &client {
        None => None,
        Some(k) => match st
            .config
            .keys()
            .iter()
            .find(|l| l.key_digest == k.key_digest)
        {
            Some(live) => live.allowed_accounts.clone(),
            None => return errors::invalid_api_key(),
        },
    };
    // Read the generation before taking the snapshot so a concurrent publication cannot
    // make an older snapshot cacheable under its new generation.
    let acct_gen = st.accounts.generation();
    let accounts = st.accounts.accounts();
    let key = CacheKey {
        path: with_client_version(path),
        originator: headers
            .get("originator")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .trim()
            .to_owned(),
        accounts_generation: acct_gen,
        plan_generation: st.router.plan_generation(),
        allowed_accounts: allowed.clone(),
    };
    let relogin: HashSet<_> = st.accounts.relogin_required().await.into_iter().collect();
    let candidates: Vec<_> = accounts
        .iter()
        .filter(|a| allowed.as_ref().is_none_or(|list| list.contains(&a.id)))
        .filter(|a| !a.disabled && !relogin.contains(&a.id) && !st.router.is_hard_cooling(&a.id))
        .collect();
    if candidates.is_empty() {
        let code = if allowed.is_some() {
            ErrorCode::KeySubscriptionsUnavailable.as_str()
        } else if accounts.is_empty() {
            ErrorCode::NoAccount.as_str()
        } else {
            ErrorCode::NoUsableAccount.as_str()
        };
        errors::warn_unroutable(code, accounts.len());
        return errors::local(
            StatusCode::SERVICE_UNAVAILABLE,
            errors::SRC_LOCAL,
            code,
            None,
        );
    }
    if let Ok(m) = cache.0.lock() {
        if let Some(entry) = m.get(&key).filter(|entry| entry.fresh()) {
            return respond(&headers, &entry.headers, entry.body.clone());
        }
    }

    let mut upstream = headers.clone();
    upstream.remove(IF_NONE_MATCH);
    upstream.remove(IF_MODIFIED_SINCE);
    let encoding = if st.config.load().upstream_opts.gzip_responses {
        "gzip"
    } else {
        "identity"
    };
    upstream.insert(ACCEPT_ENCODING, HeaderValue::from_static(encoding));

    let url = st.upstream.url(&key.path);
    let digest = client.as_ref().map(|k| k.key_digest);
    let timeout = timing::scale(&st, MODEL_FETCH_TIMEOUT);
    let requests: Vec<_> = candidates
        .into_iter()
        .map(|account| {
            let (st, url, h) = (&st, &url, &upstream);
            async move {
                (
                    account,
                    fetch(st, digest, &account.id, url, h, timeout).await,
                )
            }
        })
        .collect();
    let candidates = requests.len();
    let mut replies = stream::iter(requests).buffer_unordered(MAX_CONCURRENT_MODEL_FETCHES);
    let mut results = Vec::new();
    let mut body_failure: Option<(BodyFailure, Box<HeaderMap>)> = None;
    let overall_deadline = tokio::time::Instant::now() + timing::scale(&st, OVERALL_MODELS_TIMEOUT);
    loop {
        let (a, result) = match tokio::time::timeout_at(overall_deadline, replies.next()).await {
            Ok(Some(reply)) => reply,
            Ok(None) => break,
            Err(_) => {
                tracing::warn!(
                    successful = results.len(),
                    candidates,
                    "model catalog refresh timed out"
                );
                if results.is_empty() {
                    return errors::local(
                        StatusCode::GATEWAY_TIMEOUT,
                        errors::SRC_LOCAL,
                        ErrorCode::ModelsTimeout.as_str(),
                        None,
                    );
                }
                break;
            }
        };
        match result {
            Err(FetchFailure::KeyRevoked) => return errors::invalid_api_key(),
            Ok((plan, catalog)) => {
                if st.accounts.generation() == acct_gen {
                    if let Some(plan) = &plan {
                        st.router.observe_plan(&a.id, plan);
                    }
                    let slugs = catalog
                        .models
                        .iter()
                        .filter_map(slug)
                        .map(str::to_owned)
                        .collect();
                    st.router.observe_models(&a.id, slugs);
                }
                let plan = plan.or_else(|| st.router.observed_plan(&a.id));
                results.push(RankedCatalog {
                    rank: plan_rank(plan.as_deref().or(a.plan_type.as_deref())),
                    id: &a.id,
                    catalog,
                });
            }
            Err(FetchFailure::Other(code)) => {
                tracing::warn!(account = %a.id, code, "skipping unavailable model catalog");
            }
            Err(FetchFailure::Status(status)) => {
                tracing::warn!(account = %a.id, %status, "skipping unavailable model catalog");
            }
            Err(FetchFailure::Body(failure, h)) => {
                let code = failure.code(true);
                tracing::warn!(account = %a.id, code, "skipping incomplete model catalog");
                if body_failure.is_none() || code == ErrorCode::ModelsBodyTooLarge.as_str() {
                    body_failure = Some((failure, h));
                }
            }
        }
    }
    drop(replies);
    if results.is_empty() {
        return match body_failure {
            Some((failure, h)) => failure.response(200, &h, true),
            None => errors::local(
                StatusCode::BAD_GATEWAY,
                errors::SRC_LOCAL,
                ErrorCode::ModelsUnavailable.as_str(),
                None,
            ),
        };
    }

    let successful = results.len();
    let ttl = if successful < candidates {
        PARTIAL_TTL
    } else {
        TTL
    };
    tracing::info!(successful, candidates, "merging model catalogs");
    let body = match encode_catalog(&merge_catalogs(results)) {
        Ok(body) => body,
        Err(e) => {
            tracing::warn!(error = %e, "cannot encode merged model catalog");
            return errors::local(
                StatusCode::BAD_GATEWAY,
                errors::SRC_LOCAL,
                ErrorCode::ModelsEncodeError.as_str(),
                None,
            );
        }
    };
    let mut h = HeaderMap::new();
    h.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    h.insert(ETAG, etag(&body));
    if let Ok(mut m) = cache.0.lock() {
        if st.accounts.generation() == acct_gen {
            let key = CacheKey {
                plan_generation: st.router.plan_generation(),
                ..key
            };
            cache_response(&mut m, key, h.clone(), body.clone(), ttl);
        }
    }
    respond(&headers, &h, body)
}

/// Upstream `/codex/models` requires `client_version`; plain OpenAI clients don't send it.
const DEFAULT_CLIENT_VERSION: &str = ciallopa_core::config::PINNED_CODEX_VERSION;

fn with_client_version(path: String) -> String {
    let q = path.split_once('?').map(|(_, q)| q).unwrap_or("");
    if q.split('&').any(|kv| kv.starts_with("client_version=")) {
        return path;
    }
    let sep = if path.contains('?') { '&' } else { '?' };
    format!("{path}{sep}client_version={DEFAULT_CLIENT_VERSION}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn key(path: &str) -> CacheKey {
        CacheKey {
            path: path.into(),
            originator: "codex".into(),
            accounts_generation: 1,
            plan_generation: 2,
            allowed_accounts: None,
        }
    }

    fn ranked(id: &str, rank: u8, models: Value) -> RankedCatalog<'_> {
        RankedCatalog {
            id,
            rank,
            catalog: serde_json::from_value(json!({ "models": models })).unwrap(),
        }
    }

    #[test]
    fn plan_precedence_normalizes_labels() {
        for (plan, rank) in [
            (Some(" PrO\t"), 5),
            (Some("Team"), 4),
            (Some("enterprise"), 4),
            (Some("business"), 4),
            (Some("hc_consumption"), 4),
            (Some("LAW"), 4),
            (Some("finserv"), 4),
            (Some("PLUS"), 3),
            (Some("Go"), 2),
            (Some("free"), 1),
            (Some("unknown"), 0),
            (Some(" "), 0),
            (None, 0),
        ] {
            assert_eq!(plan_rank(plan), rank, "{plan:?}");
        }
    }

    #[test]
    fn merges_and_deduplicates_fields_without_overwriting_primary_metadata() {
        let models = merge_catalogs(vec![
            ranked(
                "plus",
                3,
                json!([
                    {"slug":"shared","name":"Plus","priority":-1.5,"visibility":"list","supported_in_api":true,
                     "service_tiers":[{"id":"fast","name":"Plus fast"},{"local":true},{"id":"slow"}],
                     "additional_speed_tiers":["fast","faster","faster"],
                     "supported_reasoning_levels":[{"effort":"high","name":"Plus high"},{"local":true},{"effort":"low"}]},
                    {"slug":"no-priority","priority":2},
                    {"slug":"missing-supported","supported_in_api":true},
                    {"slug":"plus-tie","priority":2},
                    false, {"slug":null}, {"slug":""}, {"slug":" \t"}
                ]),
            ),
            ranked(
                "pro",
                5,
                json!([
                    {"slug":"shared","name":"Pro","custom":{"kept":1},"priority":3,"visibility":"hidden","supported_in_api":false,
                     "service_tiers":[{"id":"fast","name":"Pro fast"},{"id":"fast"},{"local":true}],
                     "additional_speed_tiers":["fast","fast"],
                     "supported_reasoning_levels":[{"effort":"high","name":"Pro high"},{"local":true}]},
                    {"slug":"shared"},
                    {"slug":"pro-tie","priority":2},
                    {"slug":"no-priority"},
                    {"slug":"missing-supported"}
                ]),
            ),
        ]);
        assert_eq!(
            json!(models),
            json!([
                {"slug":"shared","name":"Pro","custom":{"kept":1},"priority":-1.5,"visibility":"list","supported_in_api":false,
                 "service_tiers":[{"id":"fast","name":"Pro fast"},{"local":true},{"id":"slow"}],
                 "additional_speed_tiers":["fast","faster"],
                 "supported_reasoning_levels":[{"effort":"high","name":"Pro high"},{"local":true},{"effort":"low"}]},
                {"slug":"pro-tie","priority":2},
                {"slug":"no-priority","priority":2},
                {"slug":"plus-tie","priority":2},
                {"slug":"missing-supported"}
            ])
        );
    }

    #[test]
    fn equal_plans_use_account_id_and_wire_etag_is_deterministic() {
        let aggregate = |reverse| {
            let mut results = vec![
                ranked("z", 5, json!([{"slug":"shared","name":"Z"},{"slug":"z"}])),
                ranked("a", 5, json!([{"slug":"shared","name":"A"},{"slug":"a"}])),
            ];
            if reverse {
                results.reverse();
            }
            encode_catalog(&merge_catalogs(results)).unwrap()
        };
        let first = aggregate(false);
        let second = aggregate(true);
        assert_eq!(
            first,
            r#"{"models":[{"name":"A","slug":"shared"},{"slug":"a"},{"slug":"z"}]}"#
        );
        assert_eq!(first, second);
        assert_eq!(etag(&first), etag(&second));
        assert_eq!(etag(b"abc"), r#"W/"ba7816bf8f01cfea414140de5dae2223""#);
        assert_ne!(etag(b"abc"), etag(b"abd"));
    }

    #[test]
    fn catalog_is_trimmed_from_tail_at_exactly_one_mib() {
        let models = |padding: usize| {
            merge_catalogs(vec![ranked(
                "a",
                5,
                json!([
                    {"slug":"drop-after-tail","priority":3},
                    {"slug":"tail","priority":2,"padding":"x".repeat(padding)},
                    {"slug":"keep","priority":1}
                ]),
            )])
        };
        let overhead = serde_json::to_vec(&json!({ "models": &models(0)[..2] }))
            .unwrap()
            .len();
        let fits = encode_catalog(&models(CATALOG_LIMIT - overhead - 1)).unwrap();
        assert_eq!(fits.len(), CATALOG_LIMIT - 1);
        assert_eq!(
            serde_json::from_slice::<Catalog>(&fits).unwrap().models[1]["slug"],
            "tail"
        );

        let trimmed = encode_catalog(&models(CATALOG_LIMIT - overhead)).unwrap();
        assert_eq!(trimmed, r#"{"models":[{"priority":1,"slug":"keep"}]}"#);
        let empty = encode_catalog(&merge_catalogs(vec![ranked(
            "a",
            5,
            json!([{"slug":"huge","padding":"x".repeat(CATALOG_LIMIT)}]),
        )]))
        .unwrap();
        assert_eq!(empty, r#"{"models":[]}"#);
    }

    #[test]
    fn if_none_match_supports_weak_comparison_wildcard_and_lists() {
        let tag = HeaderValue::from_static(r#"W/"catalog""#);
        for (value, matches) in [
            (r#"W/"catalog""#, true),
            (r#""catalog""#, true),
            (r#" "other,tag", W/"catalog" "#, true),
            (r#",, "catalog", "#, true),
            ("*", true),
            (r#""*", W/"Catalog""#, false),
            (r#""catalog,other""#, false),
            (r#"w/"catalog""#, false),
            ("catalog", false),
        ] {
            let mut request = HeaderMap::new();
            request.insert(IF_NONE_MATCH, value.parse().unwrap());
            assert_eq!(matches_etag(&request, &tag), matches, "{value:?}");
        }
        let mut request = HeaderMap::new();
        assert!(!matches_etag(&request, &tag));
        request.append(IF_NONE_MATCH, HeaderValue::from_static(r#""other""#));
        request.append(IF_NONE_MATCH, HeaderValue::from_static(r#""catalog""#));
        assert!(matches_etag(&request, &tag));
    }

    #[test]
    fn cache_evicts_oldest_to_keep_total_bytes_bounded() {
        let now = Instant::now();
        let large = Bytes::from(vec![b'x'; MODELS_BODY_LIMIT]);
        let entry = |age| Entry {
            stored: now - age,
            ttl: TTL,
            headers: HeaderMap::new(),
            body: large.clone(),
        };
        let mut cache = HashMap::from([
            (key("old"), entry(Duration::from_secs(2))),
            (key("recent"), entry(Duration::from_secs(1))),
        ]);
        cache_response(&mut cache, key("new"), HeaderMap::new(), large, TTL);
        assert!(!cache.contains_key(&key("old")));
        assert!(cache.contains_key(&key("recent")) && cache.contains_key(&key("new")));
        assert_eq!(
            cache.values().map(|entry| entry.body.len()).sum::<usize>(),
            MAX_CACHE_BYTES
        );
        cache_response(
            &mut cache,
            key("recent"),
            HeaderMap::new(),
            Bytes::from_static(b"small"),
            TTL,
        );
        assert_eq!(
            cache.len(),
            2,
            "replacing a variant preserves unrelated entries"
        );
    }

    #[test]
    fn cache_isolates_variants_and_evicts_expired_old_generation_and_excess_entries() {
        let now = Instant::now();
        let entry = |age| Entry {
            stored: now - age,
            ttl: TTL,
            headers: HeaderMap::new(),
            body: Bytes::new(),
        };
        let cli = key("p");
        let other_cli = CacheKey {
            originator: "other".into(),
            ..cli.clone()
        };
        let other_path = key("p?client_version=2");
        let old_accounts = CacheKey {
            accounts_generation: 0,
            ..cli.clone()
        };
        let old_plan = CacheKey {
            plan_generation: 1,
            ..cli.clone()
        };
        let expired = key("expired");
        let scoped = |ids: &[&str]| CacheKey {
            allowed_accounts: Some(ids.iter().map(|s| s.to_string()).collect::<Vec<_>>().into()),
            ..cli.clone()
        };
        assert!(cli != scoped(&["a"]) && scoped(&["a"]) != scoped(&["a", "b"]));
        assert!(scoped(&["a", "b"]) == scoped(&["a", "b"]));
        let mut cache = HashMap::from([
            (cli.clone(), entry(Duration::from_secs(1))),
            (other_cli.clone(), entry(Duration::ZERO)),
            (other_path.clone(), entry(Duration::ZERO)),
            (old_accounts, entry(Duration::ZERO)),
            (old_plan, entry(Duration::ZERO)),
            (expired, entry(TTL)),
        ]);
        cache_response(
            &mut cache,
            other_cli.clone(),
            HeaderMap::new(),
            Bytes::new(),
            TTL,
        );
        assert!(
            cache.contains_key(&cli)
                && cache.contains_key(&other_cli)
                && cache.contains_key(&other_path)
        );
        assert_eq!(cache.len(), 3);
        for i in 0..MAX_ENTRIES - 2 {
            cache_response(
                &mut cache,
                key(&i.to_string()),
                HeaderMap::new(),
                Bytes::new(),
                TTL,
            );
        }
        assert_eq!(cache.len(), MAX_ENTRIES);
        assert!(!cache.contains_key(&cli));
        assert!(cache.contains_key(&other_path));
    }

    #[test]
    fn client_version_default() {
        let w = |s: &str| with_client_version(s.into());
        assert_eq!(
            w("/codex/models"),
            format!("/codex/models?client_version={DEFAULT_CLIENT_VERSION}")
        );
        assert_eq!(
            w("/codex/models?a=1"),
            format!("/codex/models?a=1&client_version={DEFAULT_CLIENT_VERSION}")
        );
        assert_eq!(
            w("/codex/models?client_version=9"),
            "/codex/models?client_version=9"
        );
    }
}
