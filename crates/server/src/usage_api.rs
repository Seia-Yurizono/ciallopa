//! Read-only usage API (behind the client key): records, record metadata/detail,
//! summary, quota, and scope-filter suggestions under `/usage/v1`.
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use ciallopa_core::settings::SharedConfig;
use ciallopa_core::AccountStore;
use ciallopa_forward::{ClientKey, EgressStatus};
use ciallopa_usage::{
    now_ms, Dim, Filters, Outcome, Problem, RecentQuery, Recorder, SummaryQuery, ThreadMatch,
};
use serde::Deserialize;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

type Rec = Option<Arc<Recorder>>;
#[derive(Clone)]
struct St {
    rec: Rec,
    accounts: Arc<dyn AccountStore>,
    egress: Arc<EgressStatus>,
    config: Option<Arc<SharedConfig>>,
    /// Last scope-values scan and when it ran (`SCOPE_TTL`).
    scope_cache: Arc<Mutex<Option<(Instant, ScopeLists)>>>,
}

/// Suggested model / key / instance names, in that order.
type ScopeLists = Arc<[Vec<ciallopa_usage::ScopeValue>; 3]>;

/// Scope suggestions are reused this long; new names show up after at most this delay.
const SCOPE_TTL: Duration = Duration::from_secs(60);
/// Newest rows scanned for suggestions (one bounded primary-key read).
const SCOPE_ROWS: u32 = 200_000;
/// Suggestions returned per field.
const SCOPE_MAX: usize = 50;

pub fn routes(
    rec: Rec,
    accounts: Arc<dyn AccountStore>,
    egress: Arc<EgressStatus>,
    config: Option<Arc<SharedConfig>>,
) -> Router {
    mask_key();
    Router::new()
        .route("/usage/v1/records", get(records))
        .route("/usage/v1/records/counts", get(record_counts))
        .route("/usage/v1/records/{id}", get(record))
        .route("/usage/v1/records/{id}/detail", get(detail))
        .route("/usage/v1/records/{id}/observation", get(observation))
        .route("/usage/v1/summary", get(summary))
        .route("/usage/v1/quota", get(quota))
        .route("/usage/v1/quota/history", get(quota_history))
        .route("/usage/v1/scope-values", get(scope_values))
        .with_state(St {
            rec,
            accounts,
            egress,
            config,
            scope_cache: Default::default(),
        })
}

#[derive(Deserialize, Default)]
struct FiltersQ {
    #[serde(default, deserialize_with = "flag")]
    exact_key: bool,
    #[serde(default, deserialize_with = "flag")]
    exact_model: bool,
    #[serde(default, deserialize_with = "flag")]
    exact_instance: bool,
}

// Query<Vec<(String, String)>> preserves repeated keys and form-decodes each
// value. The typed query still validates all scalar fields, including exact_*.
type Pairs = Vec<(String, String)>;

impl FiltersQ {
    fn resolve(
        self,
        pairs: Pairs,
        accounts: &dyn AccountStore,
        key: &ClientKey,
    ) -> Result<Filters, &'static str> {
        let mut filters = Filters {
            exact_model: self.exact_model,
            exact_key: self.exact_key,
            exact_instance: self.exact_instance,
            ..Default::default()
        };
        for (name, value) in pairs {
            match name.as_str() {
                "account" => filters.account.push(value),
                "model" => filters.model.push(value),
                "key" => filters.key.push(value),
                "instance" => filters.instance.push(value),
                _ => {}
            }
        }
        if !resolve_accounts(&mut filters.account, accounts, key.admin) {
            return Err("invalid account filter");
        }
        // Preserve existing single-value links. Multi-select queries from
        // non-admins are scoped to their own label, even without a key filter.
        let multi = [
            &filters.account,
            &filters.model,
            &filters.key,
            &filters.instance,
        ]
        .iter()
        .any(|values| values.len() > 1);
        if multi && !key.admin {
            filters.key_scope = Some(key.label.to_string());
        }
        Ok(filters)
    }
}

// HMAC-SHA256 for 32-byte keys. The v24 and public IDs use independent keys.
fn account_alias(key: &[u8; 32], id: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut inner = [0x36; 64];
    let mut outer = [0x5c; 64];
    for (i, byte) in key.iter().enumerate() {
        inner[i] ^= byte;
        outer[i] ^= byte;
    }
    let digest = Sha256::new()
        .chain_update(inner)
        .chain_update(id.as_bytes())
        .finalize();
    let [a, b, c, d, ..]: [u8; 32] = Sha256::new()
        .chain_update(outer)
        .chain_update(digest)
        .finalize()
        .into();
    format!("acct_{a:02x}{b:02x}{c:02x}{d:02x}")
}

fn mask_key() -> &'static [u8; 32] {
    use rand::Rng;
    static KEY: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    KEY.get_or_init(|| rand::rng().random())
}

/// Presentation only. Never use a masked id as a storage or routing key.
pub(crate) fn mask_account(id: &str) -> String {
    account_alias(mask_key(), id)
}

/// Resolve v24 aliases in the same sorted account order used by startup hydration.
pub fn migrate_legacy_accounts<'a>(
    rec: &Recorder,
    ids: impl IntoIterator<Item = &'a str>,
) -> Result<(), Box<dyn std::error::Error>> {
    use base64::Engine;
    let Some(encoded) = rec.kv_get("alias_key")? else {
        return Ok(());
    };
    let key: [u8; 32] = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())?
        .try_into()
        .map_err(|_| "invalid usage alias_key length")?;
    let mut counts = std::collections::HashMap::new();
    let mut aliases = Vec::new();
    for id in ids {
        // The old aliaser passed already-aliased IDs through unchanged.
        if id.strip_prefix("acct_").is_some_and(|tail| {
            let (hex, suffix) = tail
                .split_once('-')
                .map_or((tail, None), |(h, n)| (h, Some(n)));
            hex.len() == 8
                && hex.bytes().all(|b| b.is_ascii_hexdigit())
                && suffix.is_none_or(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        }) {
            continue;
        }
        let base = account_alias(&key, id);
        let count = counts.entry(base.clone()).or_insert(0);
        *count += 1;
        let alias = if *count == 1 {
            base
        } else {
            format!("{base}-{count}")
        };
        aliases.push((alias, id));
    }
    rec.unalias_legacy_accounts(&aliases)?;
    Ok(())
}

fn mask(id: &mut Option<String>) {
    if let Some(id) = id {
        *id = mask_account(id);
    }
}

fn mask_row(r: &mut ciallopa_usage::RecordRow) {
    mask(&mut r.account);
    mask(&mut r.first_account);
}

/// Only accept a public id from the configured accounts. Never fall back to a raw lookup.
fn resolve_accounts(filters: &mut [String], accounts: &dyn AccountStore, admin: bool) -> bool {
    if admin || filters.is_empty() {
        return true;
    }
    let known = accounts.accounts();
    let aliases: std::collections::HashMap<_, _> =
        known.iter().map(|a| (mask_account(&a.id), &a.id)).collect();
    for id in filters {
        let Some(raw) = aliases.get(id) else {
            return false;
        };
        id.clone_from(raw);
    }
    true
}

fn err(status: StatusCode, msg: &str) -> Response {
    (status, Json(serde_json::json!({"error": {"message": msg}}))).into_response()
}

fn flag<'de, D: serde::Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    let value = String::deserialize(d)?;
    let value = value.trim();
    Ok(!value.is_empty() && value != "0" && !value.eq_ignore_ascii_case("false"))
}

#[derive(Deserialize)]
struct RecordsQ {
    limit: Option<usize>,
    from: Option<i64>,
    to: Option<i64>,
    before_id: Option<String>,
    /// completed / failed / cancelled / incomplete / unknown / prewarm.
    outcome: Option<String>,
    /// `1` ⇒ business requests only, matching summary.count.
    #[serde(default, deserialize_with = "flag")]
    exclude_prewarm: bool,
    /// Served tier: `priority`/`fast`, `flex`, `standard`.
    tier: Option<String>,
    /// `1` ⇒ only requested Fast/Flex that was not served.
    #[serde(default, deserialize_with = "flag")]
    downgraded: bool,
    /// Comma-separated error sources (`client,local,network,upstream,stream`).
    source: Option<String>,
    /// Exact error code.
    error: Option<String>,
    /// `1` ⇒ only requests that retried or switched accounts.
    #[serde(default, deserialize_with = "flag")]
    retried: bool,
    /// Failure class (`quota,rate_limit,upstream,network,stream,local,other`); implies failed.
    failure_class: Option<String>,
    /// Problem chip: `all`, `error` (报错), `upstream` (上游出错, rescued included) or
    /// `unfinished` (没答完).
    problem: Option<String>,
    /// Cause within `problem` (`quota`, `rescued`, `client_closed`, …).
    cause: Option<String>,
    /// Codex session (thread) id, or a unique fragment of at least 8 chars.
    thread: Option<String>,
    #[serde(flatten)]
    f: FiltersQ,
}

/// A parsed request-list query, shared by the list and its counts.
struct RecordsReq {
    rq: RecentQuery,
    limit: usize,
}

fn records_query(
    q: RecordsQ,
    pairs: Pairs,
    accounts: &dyn AccountStore,
    key: &ClientKey,
) -> Result<RecordsReq, String> {
    let filters = q.f.resolve(pairs, accounts, key)?;
    if q.from.zip(q.to).is_some_and(|(from, to)| from > to) {
        return Err("from > to".into());
    }
    let before_id = match q.before_id.as_deref().map(parse_id) {
        Some(Some(id)) => Some(id),
        Some(None) => return Err("invalid before_id".to_string()),
        None => None,
    };
    let outcome = match q
        .outcome
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(Outcome::parse)
    {
        Some(Some(outcome)) => Some(outcome),
        Some(None) => {
            return Err(
                "bad outcome (completed, failed, cancelled, incomplete, unknown, prewarm)"
                    .to_string(),
            )
        }
        None => None,
    };
    let failure_class = match q.failure_class.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(c) if ciallopa_usage::FAILURE_CLASSES.contains(&c) => Some(c.to_string()),
        Some(_) => {
            return Err(
                "bad failure_class (quota,rate_limit,upstream,network,stream,local,other)"
                    .to_string(),
            )
        }
    };
    let problem = match q.problem.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(p) => match Problem::parse(p) {
            Some(p) => Some(p),
            None => return Err("bad problem (all, error, upstream, unfinished)".to_string()),
        },
    };
    let cause = match (problem, q.cause.as_deref().map(str::trim)) {
        (_, None | Some("")) => None,
        (None, Some(_)) => return Err("cause needs a problem".to_string()),
        (Some(p), Some(c)) if p.causes().contains(&c) => Some(c.to_string()),
        (Some(p), Some(_)) => {
            let msg = format!("bad cause for {} ({})", p.name(), p.causes().join(", "));
            return Err(msg);
        }
    };
    let limit = q.limit.unwrap_or(100).clamp(1, 1000);
    let rq = RecentQuery {
        limit: limit + 1,
        before_ms: q.to.map(|t| t.saturating_add(1)),
        before_id,
        since_ms: q.from,
        filters,
        tier: q.tier,
        downgraded: q.downgraded,
        sources: q
            .source
            .as_deref()
            .unwrap_or("")
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        error: q.error.filter(|e| !e.trim().is_empty()),
        retried: q.retried,
        outcome,
        exclude_prewarm: q.exclude_prewarm,
        failure_class,
        problem,
        cause,
        thread: q
            .thread
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty()),
        ..Default::default()
    };
    Ok(RecordsReq { rq, limit })
}

/// Replace a pasted session id or fragment with the full id. An unknown one is kept as is
/// (it matches nothing); a fragment shared by several sessions is a 400.
async fn resolve_thread(rec: &Recorder, rq: &mut RecentQuery) -> Result<(), Response> {
    let Some(t) = rq.thread.clone() else {
        return Ok(());
    };
    match rec.resolve_thread(t).await {
        Ok(ThreadMatch::Exact(id)) => rq.thread = Some(id),
        Ok(ThreadMatch::None) => {}
        Ok(ThreadMatch::Ambiguous) => {
            return Err(err(
                StatusCode::BAD_REQUEST,
                "thread fragment matches several sessions; paste more of the id",
            ))
        }
        Err(e) => return Err(err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string())),
    }
    Ok(())
}

/// Live account ids are admin-only, like [`quota`]; other keys see (and may filter by) the alias.
fn is_admin(key: &Option<axum::Extension<ClientKey>>) -> bool {
    key.as_ref().is_some_and(|k| k.0.admin)
}

async fn records(
    State(St { rec, accounts, .. }): State<St>,
    key: axum::Extension<ClientKey>,
    Query(q): Query<RecordsQ>,
    Query(pairs): Query<Pairs>,
) -> Response {
    let Some(rec) = rec else {
        return err(StatusCode::NOT_FOUND, "usage log disabled");
    };
    let RecordsReq { mut rq, limit } = match records_query(q, pairs, accounts.as_ref(), &key) {
        Ok(r) => r,
        Err(m) => return err(StatusCode::BAD_REQUEST, &m),
    };
    if let Err(r) = resolve_thread(&rec, &mut rq).await {
        return r;
    }
    let thread = rq.thread.clone();
    match rec.records_page(rq).await {
        Ok((total, mut rows)) => {
            if !key.admin {
                for r in &mut rows {
                    mask_row(r);
                }
            }
            let more = rows.len() > limit;
            rows.truncate(limit);
            let next_before_id = if more {
                rows.last().map(|r| r.request_id.clone())
            } else {
                None
            };
            Json(serde_json::json!({
                "records": rows,
                "total": total,
                "next_before_id": next_before_id,
                "thread": thread,
            }))
            .into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

/// Request counts per problem chip and cause, under the same filters as `/usage/v1/records`
async fn record_counts(
    State(St { rec, accounts, .. }): State<St>,
    key: axum::Extension<ClientKey>,
    Query(q): Query<RecordsQ>,
    Query(pairs): Query<Pairs>,
) -> Response {
    let Some(rec) = rec else {
        return err(StatusCode::NOT_FOUND, "usage log disabled");
    };
    let mut rq = match records_query(q, pairs, accounts.as_ref(), &key) {
        Ok(r) => r.rq,
        Err(m) => return err(StatusCode::BAD_REQUEST, &m),
    };
    if let Err(r) = resolve_thread(&rec, &mut rq).await {
        return r;
    }
    let counts = match rec.problem_counts(rq).await {
        Ok(counts) => counts,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    Json(counts).into_response()
}

fn parse_id(id: &str) -> Option<i64> {
    (id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| i64::from_str_radix(id, 16).ok())
        .flatten()
}

/// Metadata is available for successful requests too; a retained error body is optional.
async fn record(
    State(St { rec, .. }): State<St>,
    key: Option<axum::Extension<ClientKey>>,
    Path(id): Path<String>,
) -> Response {
    let Some(rec) = rec else {
        return err(StatusCode::NOT_FOUND, "usage log disabled");
    };
    let Some(id) = parse_id(&id) else {
        return err(StatusCode::BAD_REQUEST, "invalid request id");
    };
    match rec.record_by_id(id).await {
        Ok(Some(mut record)) => {
            if !is_admin(&key) {
                mask_row(&mut record);
            }
            Json(serde_json::json!({"record": record})).into_response()
        }
        Ok(None) => err(
            StatusCode::NOT_FOUND,
            "record not found or no longer retained",
        ),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

/// Redacted error detail of one failed request (`id` = `request_id`, 16 hex chars).
async fn detail(
    State(St { rec, .. }): State<St>,
    key: Option<axum::Extension<ClientKey>>,
    Path(id): Path<String>,
) -> Response {
    let Some(rec) = rec else {
        return err(StatusCode::NOT_FOUND, "usage log disabled");
    };
    let Some(id) = parse_id(&id) else {
        return err(StatusCode::BAD_REQUEST, "invalid request id");
    };
    match rec.detail(id).await {
        Ok(Some(mut d)) => {
            if !is_admin(&key) {
                for attempt in d.attempts.as_array_mut().into_iter().flatten() {
                    if let Some(serde_json::Value::String(id)) = attempt.get_mut("account") {
                        *id = mask_account(id);
                    }
                }
            }
            Json(d).into_response()
        }
        Ok(None) => err(StatusCode::NOT_FOUND, "no detail for this request"),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

async fn observation(State(St { rec, .. }): State<St>, Path(id): Path<String>) -> Response {
    let Some(rec) = rec else {
        return err(StatusCode::NOT_FOUND, "usage log disabled");
    };
    let Some(id) = parse_id(&id) else {
        return err(StatusCode::BAD_REQUEST, "invalid request id");
    };
    match rec.observation(id).await {
        Ok(Some(o)) => Json(o).into_response(),
        Ok(None) => err(StatusCode::NOT_FOUND, "no observation for this request"),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

#[derive(Deserialize)]
struct SummaryQ {
    from: Option<i64>,
    to: Option<i64>,
    /// Exact stored error code, e.g. key_account_cap.
    error: Option<String>,
    /// Comma list of account,model,key,instance,effort,transport,endpoint. Default `account,model`.
    group: Option<String>,
    /// `day` / `hour` ⇒ per-day / per-hour buckets (trend chart).
    bucket: Option<String>,
    /// Minutes east of UTC for day boundaries (e.g. 480). String: `flatten` breaks numbers.
    tz: Option<String>,
    #[serde(default, deserialize_with = "flag")]
    exclude_prewarm: bool,
    #[serde(default, deserialize_with = "flag")]
    compare: bool,
    #[serde(flatten)]
    f: FiltersQ,
}

async fn summary(
    State(St { rec, accounts, .. }): State<St>,
    key: axum::Extension<ClientKey>,
    Query(q): Query<SummaryQ>,
    Query(pairs): Query<Pairs>,
) -> Response {
    let Some(rec) = rec else {
        return err(StatusCode::NOT_FOUND, "usage log disabled");
    };
    let filters = match q.f.resolve(pairs, accounts.as_ref(), &key) {
        Ok(filters) => filters,
        Err(m) => return err(StatusCode::BAD_REQUEST, m),
    };
    let to = q.to.unwrap_or_else(now_ms);
    let from = q.from.unwrap_or_else(|| to.saturating_sub(86_400_000));
    if from > to {
        return err(StatusCode::BAD_REQUEST, "from > to");
    }
    let group_by = match q.group.as_deref() {
        None => SummaryQuery::default().group_by,
        Some(g) => {
            let mut v = vec![];
            for p in g.split(',').filter(|p| !p.trim().is_empty()) {
                match Dim::parse(p) {
                        Some(d) if !v.contains(&d) => v.push(d),
                        Some(_) => {}
                        None => return err(
                            StatusCode::BAD_REQUEST,
                            "bad group (account,model,key,instance,effort,transport,endpoint,tier,response_model,error,err_source)",
                        ),
                    }
            }
            v
        }
    };
    let bucket_day = match (q.bucket.as_deref(), q.tz.as_deref()) {
        (None, _) => None,
        (Some("day" | "hour"), tz) => match tz.map(|t| t.trim().parse::<i32>()) {
            None => Some(0),
            Some(Ok(t)) if (-840..=840).contains(&t) => Some(t),
            _ => {
                return err(
                    StatusCode::BAD_REQUEST,
                    "bad tz (minutes east of UTC, -840..840)",
                )
            }
        },
        (Some(_), _) => return err(StatusCode::BAD_REQUEST, "bad bucket (`day` or `hour`)"),
    };
    let sq = SummaryQuery {
        from_ms: from,
        to_ms: to,
        group_by,
        error: q
            .error
            .map(|e| e.trim().to_string())
            .filter(|e| !e.is_empty()),
        filters,
        bucket_day,
        bucket_hour: q.bucket.as_deref() == Some("hour"),
        exclude_prewarm: q.exclude_prewarm,
        total_only: false,
    };
    // Previous period: same length, ending 1 ms before `from`; no groups.
    let prev = q.compare.then(|| SummaryQuery {
        from_ms: from
            .saturating_sub(to.saturating_sub(from))
            .saturating_sub(1),
        to_ms: from.saturating_sub(1),
        group_by: vec![],
        total_only: true,
        ..sq.clone()
    });
    let mut s = match rec.summary(sq).await {
        Ok(p) => p,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    if !key.admin {
        for group in &mut s.groups {
            if let Some(id) = group.group.get_mut("account") {
                mask(id);
            }
        }
    }
    let previous = if let Some(prev) = prev {
        match rec.summary(prev).await {
            Ok(p) => Some(
                serde_json::json!({"from":p.from_ms,"to":p.to_ms,"total":p.total,"buckets":p.buckets}),
            ),
            Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
        }
    } else {
        None
    };
    Json(serde_json::json!({
        "summary": s, "previous": previous, "recorder": rec.stats(),
    }))
    .into_response()
}

#[derive(Deserialize)]
struct ScopeQ {
    all: Option<String>,
    from: Option<i64>,
    to: Option<i64>,
}

async fn scope_values(
    State(st): State<St>,
    key: axum::Extension<ClientKey>,
    Query(q): Query<ScopeQ>,
) -> Response {
    let all = q.all.as_deref() == Some("1");
    if q.from.zip(q.to).is_some_and(|(from, to)| from > to) {
        return err(StatusCode::BAD_REQUEST, "from > to");
    }
    // A full list for a time window holds only labels seen inside it, never idle
    // configured items. Recent suggestions ignore the window.
    let windowed = all && (q.from.is_some() || q.to.is_some());
    let (mut keys, instance) = match &st.config {
        Some(c) => (
            c.keys().iter().map(|k| k.label.clone()).collect::<Vec<_>>(),
            Some(c.load().instance_id.clone()),
        ),
        None => (vec![], None),
    };
    let field = |used: &[ciallopa_usage::ScopeValue], configured: &[String]| {
        let mut out: Vec<serde_json::Value> = used
            .iter()
            .take(if all { usize::MAX } else { SCOPE_MAX })
            .map(|v| serde_json::json!(v))
            .collect();
        if configured.is_empty() || windowed {
            return out;
        }
        let seen: std::collections::HashSet<_> = used.iter().map(|v| v.value.as_str()).collect();
        for c in configured {
            let c = if all { c.as_str() } else { c.trim() };
            if !c.trim().is_empty() && !seen.contains(c) {
                out.push(serde_json::json!({"value": c, "count": 0, "last_ms": null, "configured": true}));
            }
        }
        out
    };
    if all {
        // Full lists depend on the caller. Never use the shared recent-suggestions cache.
        let caller = (!key.admin).then(|| key.label.to_string());
        if let Some(label) = &caller {
            keys.retain(|k| k == label);
        }
        let [mut accounts, models, labels, instances] = match &st.rec {
            None => Default::default(),
            Some(rec) => match rec.scope_values_in_range(q.from, q.to, caller).await {
                Ok(v) => v,
                Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
            },
        };
        let mut configured: Vec<_> = st
            .accounts
            .accounts()
            .iter()
            .map(|a| a.id.clone())
            .collect();
        if !key.admin {
            // Only configured accounts have public ids accepted by resolve_accounts.
            let known: std::collections::HashSet<_> = configured.iter().collect();
            accounts.retain(|v| known.contains(&v.value));
            for id in configured
                .iter_mut()
                .chain(accounts.iter_mut().map(|v| &mut v.value))
            {
                *id = mask_account(id);
            }
        }
        return Json(serde_json::json!({
            "account": field(&accounts, &configured),
            "model": field(&models, &[]),
            "key": field(&labels, &keys),
            "instance": field(&instances, instance.as_slice()),
            "rows_scanned_max": null,
            "cache_secs": 0,
        }))
        .into_response();
    }
    let cached = {
        let g = st.scope_cache.lock().unwrap_or_else(|e| e.into_inner());
        g.as_ref()
            .filter(|(at, _)| at.elapsed() < SCOPE_TTL)
            .map(|(_, v)| v.clone())
    };
    let used = match (cached, &st.rec) {
        (Some(v), _) => v,
        (None, None) => Arc::new(Default::default()),
        (None, Some(rec)) => match rec.scope_values(SCOPE_ROWS).await {
            Ok(v) => {
                let v = Arc::new(v);
                *st.scope_cache.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some((Instant::now(), v.clone()));
                v
            }
            Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
        },
    };
    Json(serde_json::json!({
        "model": field(&used[0], &[]),
        "key": field(&used[1], &keys),
        "instance": field(&used[2], instance.as_slice()),
        "rows_scanned_max": SCOPE_ROWS,
        "cache_secs": SCOPE_TTL.as_secs(),
    }))
    .into_response()
}

/// Per account: latest upstream used %, reset times, capacity estimate, relogin flags.
/// Email is admin-only; non-admin callers see the account alias instead of the raw id.
async fn quota(
    State(St {
        rec,
        accounts,
        egress,
        ..
    }): State<St>,
    key: Option<axum::Extension<ClientKey>>,
) -> Response {
    let Some(rec) = rec else {
        return err(StatusCode::NOT_FOUND, "usage log disabled");
    };
    let admin = is_admin(&key);
    let obs = match rec.quota().await {
        Ok(o) => o,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    let relogin = accounts.relogin_required().await;
    let mut out: Vec<serde_json::Value> = vec![];
    let mut egress_block = egress.snapshot();
    if let (false, Some(block)) = (admin, &mut egress_block) {
        block.account = mask_account(&block.account);
    }
    let known = accounts.list().await;
    let mut quotas: std::collections::BTreeMap<_, _> =
        obs.into_iter().map(|q| (q.account.clone(), q)).collect();
    for a in &known {
        let mut q = quotas.remove(&a.id);
        let account = if admin {
            a.id.clone()
        } else {
            mask_account(&a.id)
        };
        if let Some(q) = &mut q {
            q.account.clone_from(&account);
        }
        let mut row = serde_json::json!({
            "account": account,
            "disabled": a.disabled,
            "needs_relogin": relogin.contains(&a.id),
            "quota": q,
        });
        if admin {
            row["email"] = serde_json::json!(a.email);
        }
        out.push(row);
    }
    // Observed in the log but no longer configured.
    for mut q in quotas.into_values() {
        if !admin {
            q.account = mask_account(&q.account);
        }
        out.push(serde_json::json!({
            "account": q.account,
            "configured": false,
            "quota": q,
        }));
    }
    Json(serde_json::json!({
        "accounts": out,
        // Last Cloudflare challenge / block page seen instead of the upstream (null if none).
        "egress_block": egress_block,
        "note": "used_percent comes from upstream and includes usage by other clients and other instances of the same account; capacity_credits is a Theil–Sen estimate from this instance's included-usage credits between snapshots",
    }))
    .into_response()
}

#[derive(Deserialize)]
struct HistoryQ {
    account: Option<String>,
    from: Option<i64>,
    to: Option<i64>,
}

/// Per-account reset timeline and cycle capacity / API-cost records.
/// Like [`quota`], live account ids are admin-only; other keys see (and may filter by) the alias.
async fn quota_history(
    State(St { rec, accounts, .. }): State<St>,
    key: Option<axum::Extension<ClientKey>>,
    Query(mut q): Query<HistoryQ>,
) -> Response {
    let Some(rec) = rec else {
        return err(StatusCode::NOT_FOUND, "usage log disabled");
    };
    if !resolve_accounts(q.account.as_mut_slice(), accounts.as_ref(), is_admin(&key)) {
        return err(StatusCode::BAD_REQUEST, "invalid account filter");
    }
    let to = q.to.unwrap_or_else(now_ms);
    let from = q.from.unwrap_or_else(|| to.saturating_sub(30 * 86_400_000));
    if from > to {
        return err(StatusCode::BAD_REQUEST, "from must be <= to");
    }
    match rec.quota_history(q.account.as_deref(), from, to).await {
        Ok(mut rows) => {
            if !is_admin(&key) {
                for row in &mut rows {
                    row.account = mask_account(&row.account);
                }
            }
            Json(serde_json::json!({"from_ms": from, "to_ms": to, "accounts": rows}))
                .into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use ciallopa_core::{Account, AccountId, AuthError, Credentials};
    use ciallopa_usage::{Record, Transport};
    use tower::ServiceExt;

    #[derive(Default)]
    struct RowSpec {
        account: &'static str,
        key: &'static str,
        tier: Option<&'static str>,
        error: Option<&'static str>,
        retries: u32,
    }
    fn seed(rec: &Recorder, specs: &[RowSpec]) -> Vec<i64> {
        let base = now_ms() - 1000;
        let ids = specs
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let id = rec.ids.next_at(base + i as i64);
                let mut row = Record::new(id, Transport::Sse, "responses");
                row.account = Some(s.account.into());
                row.key = Some(s.key.into());
                row.model = Some("gpt-5.5".into());
                row.status = 200;
                row.input_tokens = Some(120);
                row.output_tokens = Some(12);
                row.service_tier = s.tier.map(str::to_string);
                row.error = s.error.map(str::to_string);
                row.err_source = s.error.map(|_| "stream");
                row.retries = s.retries;
                assert!(rec.record(row));
                id
            })
            .collect::<Vec<_>>();
        rec.flush_blocking().unwrap();
        ids
    }
    fn test_app(dir: &std::path::Path) -> (Arc<Recorder>, Router) {
        let rec = Recorder::open_as(
            &ciallopa_core::config::UsageConfig {
                path: dir.join("usage.db"),
                retention_days: 0,
                ..Default::default()
            },
            "demo",
        )
        .unwrap();
        let app = routes(
            Some(rec.clone()),
            Arc::new(NoAccounts),
            Default::default(),
            None,
        );
        (rec, app)
    }

    #[tokio::test]
    async fn summary_bucket_range_and_group_parameters() {
        let dir = tempfile::tempdir().unwrap();
        let (rec, app) = test_app(dir.path());
        let ids = seed(
            &rec,
            &[RowSpec {
                account: "a",
                key: "alpha",
                tier: Some("priority"),
                ..Default::default()
            }],
        );
        for (args, length) in [
            ("bucket=day&tz=480&group=account", 10),
            ("bucket=hour&tz=0&group=account", 13),
        ] {
            let (status, v) = query(&app, &format!("/usage/v1/summary?{args}")).await;
            assert_eq!(status, StatusCode::OK, "{v}");
            let buckets = v["summary"]["buckets"].as_array().unwrap();
            assert_eq!(buckets.len(), 1);
            assert_eq!(buckets[0]["count"], 1);
            assert_eq!(buckets[0]["input_tokens"], 120);
            assert_eq!(buckets[0]["day"].as_str().unwrap().len(), length);
        }
        for bad in [
            "bucket=week",
            "bucket=day&tz=9999",
            "group=bogus",
            "from=2&to=1",
        ] {
            assert_eq!(
                query(&app, &format!("/usage/v1/summary?{bad}")).await.0,
                StatusCode::BAD_REQUEST,
                "{bad}"
            );
        }
        let ts = ids[0] >> ciallopa_usage::SEQ_BITS;
        let (_, v) = query(
            &app,
            &format!("/usage/v1/summary?from={ts}&to={ts}&group=key,instance"),
        )
        .await;
        assert_eq!(v["summary"]["total"]["count"], 1);
        assert!(v["summary"].get("buckets").is_none());
        assert_eq!(v["summary"]["groups"][0]["group"]["key"], "alpha");
        assert_eq!(v["summary"]["groups"][0]["group"]["instance"], "demo");
        let (_, v) = query(&app, "/usage/v1/summary?group=account,tier").await;
        assert_eq!(
            v["summary"]["groups"][0]["group"]["service_tier"],
            "priority"
        );
        rec.shutdown();
    }

    #[tokio::test]
    async fn record_parameter_problem_and_flag_matrices() {
        let dir = tempfile::tempdir().unwrap();
        let (rec, app) = test_app(dir.path());
        seed(
            &rec,
            &[
                RowSpec {
                    account: "a",
                    key: "alpha",
                    tier: Some("priority"),
                    ..Default::default()
                },
                RowSpec {
                    account: "b",
                    key: "beta",
                    retries: 1,
                    ..Default::default()
                },
                RowSpec {
                    account: "a",
                    key: "alpha",
                    error: Some("usage_limit"),
                    ..Default::default()
                },
            ],
        );
        for (args, expected) in [
            ("key=alpha", 2),
            ("key=other", 0),
            ("from=1", 3),
            ("from=1&to=2", 0),
            ("tier=fast", 1),
            ("tier=standard", 2),
            ("downgraded=1", 0),
            ("problem=error&cause=quota", 1),
            ("problem=upstream&cause=rescued", 1),
            ("problem=upstream", 2),
            ("problem=all", 3),
        ] {
            let (status, v) = query(&app, &format!("/usage/v1/records?{args}")).await;
            assert_eq!(status, StatusCode::OK, "{args}: {v}");
            assert_eq!(v["total"], expected, "{args}: {v}");
        }
        let (_, counts) = query(&app, "/usage/v1/records/counts?from=1").await;
        for (name, n) in [("all", 3), ("error", 1), ("upstream", 2), ("unfinished", 0)] {
            assert_eq!(counts[name], n, "{counts}");
        }
        assert_eq!(counts["causes"]["error"]["quota"], 1);
        assert_eq!(counts["causes"]["upstream"]["rescued"], 1);
        assert_eq!(counts["causes"]["upstream"]["unrescued"], 1);
        let (_, counts) = query(&app, "/usage/v1/records/counts?account=b&problem=error").await;
        assert_eq!(counts["all"], 1);
        for bad in [
            "?problem=slow",
            "?problem=error&cause=rescued",
            "?cause=quota",
            "?problem=refused",
            "/counts?problem=nope",
        ] {
            assert_eq!(
                query(&app, &format!("/usage/v1/records{bad}")).await.0,
                StatusCode::BAD_REQUEST,
                "{bad}"
            );
        }
        // Retain summary's legacy nonempty/nonzero flags and extend records to accept them.
        for value in ["0", "1", "2", "255", "true", "false", "yes", ""] {
            for path in [
                "/usage/v1/records?downgraded=",
                "/usage/v1/records?retried=",
                "/usage/v1/records?exclude_prewarm=",
                "/usage/v1/summary?exclude_prewarm=",
                "/usage/v1/summary?compare=",
            ] {
                assert_eq!(
                    query(&app, &format!("{path}{value}")).await.0,
                    StatusCode::OK,
                    "{path}{value}"
                );
            }
        }
        rec.shutdown();
    }

    struct NoAccounts;
    #[async_trait::async_trait]
    impl AccountStore for NoAccounts {
        fn accounts(&self) -> Arc<[Account]> {
            Arc::from([])
        }
        fn generation(&self) -> u64 {
            0
        }
        async fn credentials(&self, _: &AccountId) -> Result<Credentials, AuthError> {
            Err(AuthError::Unimplemented)
        }
        async fn force_refresh(&self, _: &AccountId) -> Result<Credentials, AuthError> {
            Err(AuthError::Unimplemented)
        }
        async fn manual_refresh(&self, _: &AccountId) -> Result<Credentials, AuthError> {
            Err(AuthError::Unimplemented)
        }
        async fn reload(&self) -> Result<(), AuthError> {
            Ok(())
        }
    }

    async fn query(app: &Router, url: &str) -> (StatusCode, serde_json::Value) {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(url)
                    .extension(ClientKey {
                        label: "admin".into(),
                        admin: true,
                        quota_share_percent: None,
                    })
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), 128 * 1024).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    #[tokio::test]
    async fn thread_param_filters_list_and_counts() {
        let temp = tempfile::tempdir().unwrap();
        let rec = Recorder::open_as(
            &ciallopa_core::config::UsageConfig {
                path: temp.path().join("usage.db"),
                retention_days: 0,
                ..Default::default()
            },
            "demo",
        )
        .unwrap();
        let app = routes(
            Some(rec.clone()),
            Arc::new(NoAccounts),
            Default::default(),
            None,
        );
        let a = "019a2b3c-4d5e-7f00-8a1b-aaaa11112222";
        let b = "019a2b3c-4d5e-7f00-8a1b-bbbb33334444";
        let base = now_ms() - 1000;
        for (i, (t, status)) in [(a, 200), (a, 502), (b, 200)].into_iter().enumerate() {
            let mut row = Record::new(
                rec.ids.next_at(base + i as i64),
                Transport::Sse,
                "responses",
            );
            row.status = status;
            row.account = Some("acc".into());
            row.thread_id = Some(t.into());
            assert!(rec.record(row));
        }
        rec.flush_blocking().unwrap();
        // Full id and unique fragment both resolve; the reply echoes the full id.
        for t in [a, "aaaa1111", "…11112222"] {
            let url = format!("/usage/v1/records?thread={}", urlencoding(t));
            let (status, v) = query(&app, &url).await;
            assert_eq!(status, StatusCode::OK, "{t}");
            assert_eq!(v["total"], 2, "{t}");
            assert_eq!(v["thread"], a);
            assert!(v["records"]
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["thread_id"] == a));
        }
        // Composes with a time range that excludes everything.
        let (_, v) = query(&app, &format!("/usage/v1/records?thread={a}&to=1")).await;
        assert_eq!(v["total"], 0);
        // A shared (UUIDv7 timestamp) prefix is ambiguous: neutral 400.
        let (status, v) = query(&app, "/usage/v1/records?thread=019a2b3c").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("several sessions"));
        let (status, _) = query(&app, "/usage/v1/records/counts?thread=019a2b3c").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        // Unknown session: empty, not an error.
        let (status, v) = query(&app, "/usage/v1/records?thread=nope").await;
        assert_eq!((status, v["total"].clone()), (StatusCode::OK, 0.into()));
        assert!(v["thread"].is_string());
        let (status, c) = query(&app, "/usage/v1/records/counts?thread=bbbb3333").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!((c["all"].clone(), c["error"].clone()), (1.into(), 0.into()));
        let (_, c) = query(&app, &format!("/usage/v1/records/counts?thread={a}")).await;
        assert_eq!((c["all"].clone(), c["error"].clone()), (2.into(), 1.into()));
        let (_, c) = query(&app, "/usage/v1/records/counts").await;
        assert_eq!(c["all"], 3);
    }

    fn urlencoding(s: &str) -> String {
        s.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' => (b as char).to_string(),
                _ => format!("%{b:02X}"),
            })
            .collect()
    }

    // Real router + temporary recorder/database: suggestions and every scope consumer
    // must agree on literal Unicode-lowercase substring matching.
    #[tokio::test]
    async fn scope_contains_is_literal_and_shared_by_all_consumers() {
        let temp = tempfile::tempdir().unwrap();
        let cfg = ciallopa_core::config::UsageConfig {
            path: temp.path().join("usage.db"),
            retention_days: 0,
            ..Default::default()
        };
        let base = now_ms() / 60_000 * 60_000;
        let labels = [
            "gpt-5.6-terra",
            "gpt-5.6-terra-plus",
            "gpt-5.6-sol",
            "ÜBER-İ-ΟΣ-Σ",
            r"literal%_\path",
            "literalXXYpath",
            "Straße-é",
            "café",
            "dev",
            "dev-test",
        ];
        for (i, name) in labels.iter().enumerate() {
            let r = Recorder::open_as(&cfg, name).unwrap();
            let mut row = Record::new(r.ids.next_at(base + i as i64), Transport::Sse, "responses");
            row.status = 200;
            row.account = Some("Account-A".into());
            row.model = Some((*name).into());
            row.key = Some((*name).into());
            row.thread_id = Some(format!("019abcdef-1234-1234-1234-{i:012}"));
            assert!(r.record(row));
            r.shutdown();
        }
        let rec = Recorder::open_as(&cfg, "reader").unwrap();
        let app = routes(
            Some(rec.clone()),
            Arc::new(NoAccounts),
            Default::default(),
            None,
        );
        let range = format!("from={base}&to={}", base + 59_999);
        for field in ["key", "model", "instance"] {
            for (exact, expected) in [(1, 1), (0, 2)] {
                let scope = format!("{range}&{field}=dev&exact_{field}={exact}");
                for (path, pointer) in [
                    ("records", "/total"),
                    ("summary", "/summary/total/count"),
                    ("records/counts", "/all"),
                ] {
                    let (status, body) = query(&app, &format!("/usage/v1/{path}?{scope}")).await;
                    assert_eq!(status, StatusCode::OK);
                    assert_eq!(body.pointer(pointer).unwrap(), expected, "{path} {scope}");
                }
            }
        }
        // Full values also use contains (terra matches terra-plus); punctuation is literal.
        for (needle, expected) in [
            ("terra", 2),
            ("5.6", 3),
            ("GPT-5.6-TERRA", 2),
            ("absent", 0),
            ("%", 1),
            ("_", 1),
            (r"\", 1),
            (r"%_\", 1),
            ("' OR 1=1 --", 0),
            ("über", 1),
            ("İ", 1),
            ("i", 3),
            ("ος", 1),
            ("σ", 1),
            ("STRASSE", 0),
            ("STRAẞE", 1),
            ("é", 2),
            ("e\u{301}", 0),
        ] {
            for field in ["model", "key", "instance"] {
                let scope = format!("{range}&{field}={}", urlencoding(needle));
                let (status, rows) = query(&app, &format!("/usage/v1/records?{scope}")).await;
                assert_eq!(status, StatusCode::OK);
                assert_eq!(rows["total"], expected, "{field}={needle}: records");
                let (_, sums) = query(
                    &app,
                    &format!("/usage/v1/summary?{scope}&bucket=hour&group=model,key,instance"),
                )
                .await;
                assert_eq!(
                    sums["summary"]["total"]["count"], expected,
                    "{field}={needle}: summary"
                );
                for part in ["groups", "buckets"] {
                    let n: u64 = sums["summary"][part]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|g| g["count"].as_u64().unwrap())
                        .sum();
                    assert_eq!(n, expected, "{field}={needle}: {part}");
                }
                let (_, counts) = query(&app, &format!("/usage/v1/records/counts?{scope}")).await;
                assert_eq!(counts["all"], expected);
            }
        }
        for (scope, expected) in [
            ("model=terra&key=TERRA&instance=Terra", 2),
            ("model=terra&key=sol", 0),
            ("model=terra&account=Account-A", 2),
            ("account=Account", 0),
            ("account=account-a", 0),
        ] {
            let (_, rows) = query(&app, &format!("/usage/v1/records?{range}&{scope}")).await;
            assert_eq!(rows["total"], expected, "AND / exact account: {scope}");
        }
        let (_, rows) = query(&app, &format!("/usage/v1/records?{range}&model=terra&thread=019abcdef-1234-1234-1234-000000000000")).await;
        assert_eq!(
            rows["total"], 1,
            "thread remains exact after fragment resolution"
        );
        rec.shutdown();
    }

    #[tokio::test]
    async fn metadata_and_keyset_share_scope_with_cursor() {
        let temp = tempfile::tempdir().unwrap();
        let rec = Recorder::open_as(
            &ciallopa_core::config::UsageConfig {
                path: temp.path().join("usage.db"),
                retention_days: 0,
                ..Default::default()
            },
            "demo",
        )
        .unwrap();
        let app = routes(
            Some(rec.clone()),
            Arc::new(NoAccounts),
            Default::default(),
            None,
        );
        let base = now_ms();
        let make = |ms| {
            let mut row = Record::new(rec.ids.next_at(ms), Transport::Sse, "responses");
            row.status = 200;
            row.account = Some("a".into());
            row.model = Some("m".into());
            row.key = Some("k".into());
            row
        };
        let a = make(base);
        let b = make(base);
        let late = make(base);
        let d = make(base);
        let aid = format!("{:016x}", a.id);
        let bid = format!("{:016x}", b.id);
        let did = format!("{:016x}", d.id);
        for row in [a, b, d] {
            assert!(rec.record(row));
        }
        let mut prewarm = make(base);
        prewarm.endpoint = "prewarm";
        assert!(rec.record(prewarm));
        // A different account must not enter the shared scope.
        let mut other = make(base);
        other.account = Some("other".into());
        assert!(rec.record(other));
        rec.flush_blocking().unwrap();
        let scope = format!("from={base}&to={base}&account=a&model=m&key=k&instance=demo");
        let (_, all) = query(&app, &format!("/usage/v1/records?{scope}&limit=2")).await;
        assert_eq!(all["total"], 4, "default browsing includes prewarm");
        assert_eq!(all["records"][0]["endpoint"], "prewarm");
        let business = format!("{scope}&exclude_prewarm=1");
        let (status, first) = query(&app, &format!("/usage/v1/records?{business}&limit=2")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(first["total"], 3);
        assert_eq!(first["records"][0]["request_id"], did);
        assert_eq!(first["next_before_id"], bid);
        let (_, summary) = query(&app, &format!("/usage/v1/summary?{scope}&bucket=hour")).await;
        assert_eq!(summary["summary"]["total"]["count"], first["total"]);
        let (status, metadata) = query(&app, &format!("/usage/v1/records/{did}")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(metadata["record"], first["records"][0]);
        assert_eq!(metadata["record"]["has_detail"], false);
        assert_eq!(
            query(&app, &format!("/usage/v1/records/{did}/detail"))
                .await
                .0,
            StatusCode::NOT_FOUND
        );
        assert!(rec.record(late));
        assert!(rec.record(make(base + 1)));
        rec.flush_blocking().unwrap();
        let (_, next) = query(
            &app,
            &format!("/usage/v1/records?{business}&limit=2&before_id={bid}"),
        )
        .await;
        assert_eq!(
            next["total"], 4,
            "scope total may change as old requests finish"
        );
        assert_eq!(next["records"].as_array().unwrap().len(), 1);
        assert_eq!(next["records"][0]["request_id"], aid);
        assert!(next["next_before_id"].is_null());
        assert_eq!(
            query(&app, "/usage/v1/records?before_id=broken").await.0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            query(&app, "/usage/v1/records?outcome=unknown").await.0,
            StatusCode::OK
        );
        assert_eq!(
            query(&app, "/usage/v1/records?outcome=invalid").await.0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            query(&app, "/usage/v1/records/not-an-id").await.0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            query(&app, "/usage/v1/records/0000000000000000").await.0,
            StatusCode::NOT_FOUND
        );
        rec.shutdown();
    }

    #[tokio::test]
    async fn summary_can_exclude_prewarm_and_scope_values_suggest_recent_names() {
        let temp = tempfile::tempdir().unwrap();
        let rec = Recorder::open_as(
            &ciallopa_core::config::UsageConfig {
                path: temp.path().join("usage.db"),
                retention_days: 0,
                ..Default::default()
            },
            "demo",
        )
        .unwrap();
        let cfg = ciallopa_core::Config {
            instance_id: "box-a".into(),
            api_keys: vec![
                ciallopa_core::config::ApiKeyEntry::Labeled {
                    label: "laptop".into(),
                    key: "sk-local-test-0000000000000000".into(),
                    admin: false,
                    quota_share_percent: None,
                },
                ciallopa_core::config::ApiKeyEntry::Labeled {
                    label: "unused".into(),
                    key: "sk-local-test-1111111111111111".into(),
                    admin: false,
                    quota_share_percent: None,
                },
            ],
            ..Default::default()
        };
        let shared = Arc::new(SharedConfig::new(cfg));
        let app = routes(
            Some(rec.clone()),
            Arc::new(NoAccounts),
            Default::default(),
            Some(shared),
        );
        let base = now_ms() - 10_000;
        let row = |ms: i64, model: &str, endpoint: &'static str, tokens: i64| {
            let mut r = Record::new(rec.ids.next_at(ms), Transport::Ws, endpoint);
            r.status = 200;
            r.account = Some("a".into());
            r.model = Some(model.into());
            r.key = Some("laptop".into());
            r.input_tokens = Some(tokens);
            r.output_tokens = Some(1);
            r
        };
        for r in [
            row(base, "gpt-5.5", "responses", 100),
            row(base + 1, "gpt-5.5", "prewarm", 1000),
            row(base + 2, "gpt-5.5", "responses", 100),
            row(base + 3, "gpt-6.1-sol", "responses", 10),
        ] {
            assert!(rec.record(r));
        }
        rec.flush_blocking().unwrap();
        let to = base + 5;
        let scope = format!("from={base}&to={to}&bucket=hour&group=account");
        let (_, all) = query(&app, &format!("/usage/v1/summary?{scope}")).await;
        let (status, biz) = query(
            &app,
            &format!("/usage/v1/summary?{scope}&exclude_prewarm=1"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (all, biz) = (&all["summary"], &biz["summary"]);
        assert_eq!(all["total"]["count"], 3);
        assert_eq!(
            biz["total"]["count"], 3,
            "request counts never include prewarm"
        );
        assert_eq!(all["total"]["prewarm_count"], 1);
        assert_eq!(biz["total"]["prewarm_count"], 0);
        assert_eq!(all["total"]["input_tokens"], 1210);
        assert_eq!(biz["total"]["input_tokens"], 210, "prewarm tokens left out");
        assert_eq!(
            biz["groups"][0]["input_tokens"], 210,
            "groups agree with the total"
        );
        assert_eq!(
            biz["buckets"][0]["input_tokens"], 210,
            "chart buckets agree too"
        );
        assert_eq!(biz["buckets"][0]["prewarm_count"], 0);
        if let (Some(a), Some(b)) = (
            all["total"]["cost_usd"].as_f64(),
            biz["total"]["cost_usd"].as_f64(),
        ) {
            assert!(b < a, "prewarm cost left out: {b} vs {a}");
        }
        let (_, zero) = query(
            &app,
            &format!("/usage/v1/summary?{scope}&exclude_prewarm=0"),
        )
        .await;
        assert_eq!(zero["summary"]["total"]["input_tokens"], 1210);
        // Records with the same flag hold exactly the rows behind those figures.
        let (_, recs) = query(
            &app,
            &format!("/usage/v1/records?from={base}&to={to}&exclude_prewarm=1"),
        )
        .await;
        assert_eq!(recs["total"], 3);

        let (status, v) = query(&app, "/usage/v1/scope-values").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(v["model"][0]["value"], "gpt-5.5", "most used first");
        assert_eq!(v["model"][0]["count"], 3);
        assert_eq!(v["model"][1]["value"], "gpt-6.1-sol");
        assert_eq!(v["model"][1]["last_ms"], base + 3);
        let keys: Vec<&str> = v["key"]
            .as_array()
            .unwrap()
            .iter()
            .map(|k| k["value"].as_str().unwrap())
            .collect();
        assert_eq!(
            keys,
            ["laptop", "unused"],
            "configured labels without traffic follow, once"
        );
        assert_eq!(v["key"][1]["configured"], true);
        let inst: Vec<&str> = v["instance"]
            .as_array()
            .unwrap()
            .iter()
            .map(|k| k["value"].as_str().unwrap())
            .collect();
        assert_eq!(inst, ["demo", "box-a"]);
        // Cached: a new name appears only after SCOPE_TTL, the scan is not repeated per keystroke.
        assert!(rec.record(row(base + 4, "brand-new", "responses", 1)));
        rec.flush_blocking().unwrap();
        let (_, again) = query(&app, "/usage/v1/scope-values").await;
        assert_eq!(again["model"].as_array().unwrap().len(), 2);
        rec.shutdown();
    }
}
