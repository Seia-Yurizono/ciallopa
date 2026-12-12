//! Read-only usage API (behind the client key): records, record metadata/detail,
//! summary, quota, local-limit refusals, occupancy history and scope-filter suggestions under `/usage/v1`.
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
    Router::new()
        .route("/usage/v1/records", get(records))
        .route("/usage/v1/records/counts", get(record_counts))
        .route("/usage/v1/records/{id}", get(record))
        .route("/usage/v1/records/{id}/detail", get(detail))
        .route("/usage/v1/records/{id}/observation", get(observation))
        .route("/usage/v1/summary", get(summary))
        .route("/admin/v1/usage/summary", get(summary))
        .route("/usage/v1/quota", get(quota))
        .route("/usage/v1/quota/history", get(quota_history))
        .route("/usage/v1/refusals", get(refusals))
        .route("/usage/v1/occupancy", get(occupancy))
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
    account: Option<String>,
    model: Option<String>,
    /// Client key **label**.
    key: Option<String>,
    instance: Option<String>,
}
impl From<FiltersQ> for Filters {
    fn from(q: FiltersQ) -> Self {
        Filters {
            account: q.account,
            model: q.model,
            key: q.key,
            instance: q.instance,
        }
    }
}

/// Presentation only. Never use a masked id as a storage or routing key.
pub(crate) fn mask_account(id: &str) -> String {
    use sha2::{Digest, Sha256};
    let [a, b, c, d, ..]: [u8; 32] = Sha256::digest(id).into();
    format!("acct_{a:02x}{b:02x}{c:02x}{d:02x}")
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
fn resolve_account(filter: &mut Option<String>, accounts: &dyn AccountStore, admin: bool) -> bool {
    if admin {
        return true;
    }
    let Some(id) = filter else { return true };
    let known = accounts.accounts();
    let Some(a) = known.iter().find(|a| mask_account(&a.id) == *id) else {
        return false;
    };
    *id = a.id.clone();
    true
}

fn err(status: StatusCode, msg: &str) -> Response {
    (status, Json(serde_json::json!({"error": {"message": msg}}))).into_response()
}

/// Query flags retain the legacy summary spelling: any nonempty value except `0` is on.
fn flag<'de, D: serde::Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    let value = String::deserialize(d)?;
    let value = value.trim();
    Ok(!value.is_empty() && value != "0")
}

#[derive(Deserialize)]
struct RecordsQ {
    limit: Option<usize>,
    before: Option<i64>,
    since: Option<i64>,
    /// Inclusive time window (ms); aliases of `since` / `before` (= `to` + 1).
    from: Option<i64>,
    to: Option<i64>,
    /// `24h`, `7d`, … ending now (ignored when `from`/`since` is given).
    range: Option<String>,
    offset: Option<usize>,
    /// Exclusive record-id cursor (16 hex chars); takes precedence over offset.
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
    #[serde(default, deserialize_with = "flag")]
    errors: bool,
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
    /// `unfinished` (没答完). `refused` lives in `/usage/v1/refusals`.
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
    offset: usize,
    before_id: Option<i64>,
}

fn records_query(q: RecordsQ) -> Result<RecordsReq, String> {
    let since = match (q.since.or(q.from), q.range.as_deref()) {
        (Some(s), _) => Some(s),
        (None, None) => None,
        (None, Some(r)) => match parse_range(r) {
            Some(d) => Some(q.to.unwrap_or_else(now_ms) - d),
            None => return Err("bad range (use e.g. 30m, 24h, 7d)".to_string()),
        },
    };
    let before = match (q.before, q.to) {
        (Some(b), Some(t)) => Some(b.min(t.saturating_add(1))),
        (b, t) => b.or(t.map(|t| t.saturating_add(1))),
    };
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
            None => {
                return Err("bad problem (all, error, upstream, unfinished, refused)".to_string())
            }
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
    let offset = if before_id.is_some() {
        0
    } else {
        q.offset.unwrap_or(0)
    };
    let rq = RecentQuery {
        limit: limit + 1,
        before_ms: before,
        before_id,
        since_ms: since,
        filters: q.f.into(),
        errors_only: q.errors,
        offset,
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
    };
    Ok(RecordsReq {
        rq,
        limit,
        offset,
        before_id,
    })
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
    key: Option<axum::Extension<ClientKey>>,
    Query(mut q): Query<RecordsQ>,
) -> Response {
    let Some(rec) = rec else {
        return err(StatusCode::NOT_FOUND, "usage log disabled");
    };
    if !resolve_account(&mut q.f.account, accounts.as_ref(), is_admin(&key)) {
        return err(StatusCode::BAD_REQUEST, "invalid account filter");
    }
    let RecordsReq {
        mut rq,
        limit,
        offset,
        before_id,
    } = match records_query(q) {
        Ok(r) => r,
        Err(m) => return err(StatusCode::BAD_REQUEST, &m),
    };
    if rq.problem == Some(Problem::Refused) {
        return err(
            StatusCode::BAD_REQUEST,
            "refused requests have no record rows; use /usage/v1/refusals",
        );
    }
    if let Err(r) = resolve_thread(&rec, &mut rq).await {
        return r;
    }
    let thread = rq.thread.clone();
    match rec.records_page(rq).await {
        Ok((total, mut rows)) => {
            if !is_admin(&key) {
                for r in &mut rows {
                    mask_row(r);
                }
            }
            let more = rows.len() > limit;
            rows.truncate(limit);
            let next = offset + rows.len();
            let next_before_id = if more {
                rows.last().map(|r| r.request_id.clone())
            } else {
                None
            };
            Json(serde_json::json!({
                "records": rows,
                "total": total,
                "offset": offset,
                "next_offset": if more && before_id.is_none() { Some(next) } else { None },
                "next_before_id": next_before_id,
                "thread": thread,
            }))
            .into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

/// Request counts per problem chip and cause, under the same filters as `/usage/v1/records`
/// (its `problem`, `cause` and paging ignored). `refused` and its reasons come from the
/// refusals table over the same range, key and instance; null when an account, model, session or
/// another request-only filter is set, because a refusal happens before any of those is known.
async fn record_counts(
    State(St { rec, accounts, .. }): State<St>,
    key: Option<axum::Extension<ClientKey>>,
    Query(mut q): Query<RecordsQ>,
) -> Response {
    let Some(rec) = rec else {
        return err(StatusCode::NOT_FOUND, "usage log disabled");
    };
    if !resolve_account(&mut q.f.account, accounts.as_ref(), is_admin(&key)) {
        return err(StatusCode::BAD_REQUEST, "invalid account filter");
    }
    let mut rq = match records_query(q) {
        Ok(r) => r.rq,
        Err(m) => return err(StatusCode::BAD_REQUEST, &m),
    };
    if let Err(r) = resolve_thread(&rec, &mut rq).await {
        return r;
    }
    let f = &rq.filters;
    let request_only = f.account.is_some()
        || f.model.is_some()
        || rq.errors_only
        || rq.tier.as_deref().is_some_and(|t| !t.trim().is_empty())
        || rq.downgraded
        || !rq.sources.is_empty()
        || rq.error.is_some()
        || rq.retried
        || rq.outcome.is_some()
        || rq.failure_class.is_some()
        || rq.thread.is_some();
    let refusals = (!request_only).then(|| ciallopa_usage::RefusalQuery {
        from_ms: rq.since_ms.unwrap_or(0),
        to_ms: rq.before_ms.map(|b| b - 1).unwrap_or_else(now_ms),
        key: f.key.clone(),
        instance: f.instance.clone(),
        ..Default::default()
    });
    let counts = match rec.problem_counts_with_refusals(rq, refusals).await {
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
    /// `24h`, `7d`, `30m`, … (ignored when `from` is given). Default 24h.
    range: Option<String>,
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
    /// `1` / `true` excludes prewarm rows. `0` / `false` includes them.
    exclude_prewarm: Option<String>,
    /// `1` ⇒ also return `previous`: the total (and buckets, with `bucket`) and refusal
    /// totals of the equal-length window right before `from`.
    #[serde(default, deserialize_with = "flag")]
    compare: bool,
    #[serde(flatten)]
    f: FiltersQ,
}

/// `90s` / `30m` / `24h` / `7d` → ms.
pub fn parse_range(s: &str) -> Option<i64> {
    let s = s.trim();
    let (n, u) = s.split_at(s.find(|c: char| !c.is_ascii_digit())?);
    let n: i64 = n.parse().ok()?;
    let mul = match u {
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => return None,
    };
    n.checked_mul(mul)
}

async fn summary(
    State(St { rec, accounts, .. }): State<St>,
    key: Option<axum::Extension<ClientKey>>,
    Query(mut q): Query<SummaryQ>,
) -> Response {
    let Some(rec) = rec else {
        return err(StatusCode::NOT_FOUND, "usage log disabled");
    };
    if !resolve_account(&mut q.f.account, accounts.as_ref(), is_admin(&key)) {
        return err(StatusCode::BAD_REQUEST, "invalid account filter");
    }
    let to = q.to.unwrap_or_else(now_ms);
    let from = match (q.from, q.range.as_deref()) {
        (Some(f), _) => f,
        (None, r) => match parse_range(r.unwrap_or("24h")) {
            Some(d) => to - d,
            None => return err(StatusCode::BAD_REQUEST, "bad range (use e.g. 30m, 24h, 7d)"),
        },
    };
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
        filters: q.f.into(),
        bucket_day,
        bucket_hour: q.bucket.as_deref() == Some("hour"),
        exclude_prewarm: q
            .exclude_prewarm
            .as_deref()
            .map(str::trim)
            .is_some_and(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false")),
        total_only: false,
        bucket_refusals: true,
    };
    // Previous period: same length, ending 1 ms before `from`; no groups.
    let prev = q.compare.then(|| SummaryQuery {
        from_ms: from - (to - from) - 1,
        to_ms: from - 1,
        group_by: vec![],
        total_only: true,
        ..sq.clone()
    });
    let periods = match rec.summary_with_refusals(sq, prev).await {
        Ok(p) => p,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    let mut s = periods.current.summary;
    if !is_admin(&key) {
        for group in &mut s.groups {
            if let Some(id) = group.group.get_mut("account") {
                mask(id);
            }
        }
    }
    let refusals = periods.current.refusals;
    let previous = periods.previous.map(|p| {
        serde_json::json!({
            "from": p.summary.from_ms, "to": p.summary.to_ms, "total": p.summary.total,
            "buckets": p.summary.buckets, "refusals": p.refusals,
        })
    });
    Json(serde_json::json!({
        "summary": s, "refusals": refusals, "previous": previous, "recorder": rec.stats(),
    }))
    .into_response()
}

#[derive(Deserialize)]
struct RefusalsQ {
    from: Option<i64>,
    to: Option<i64>,
    range: Option<String>,
    /// `inflight`, `ws`, `body` or `ws_msg`.
    reason: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
    key: Option<String>,
    instance: Option<String>,
}

/// Local-limit refusals aggregated per minute: `{totals, rows}`, newest minute first.
async fn refusals(
    State(St { rec, .. }): State<St>,
    key: Option<axum::Extension<ClientKey>>,
    Query(q): Query<RefusalsQ>,
) -> Response {
    let Some(rec) = rec else {
        return err(StatusCode::NOT_FOUND, "usage log disabled");
    };
    let to = q.to.unwrap_or_else(now_ms);
    let from = match (q.from, q.range.as_deref()) {
        (Some(f), _) => f,
        (None, r) => match parse_range(r.unwrap_or("24h")) {
            Some(d) => to - d,
            None => return err(StatusCode::BAD_REQUEST, "bad range (use e.g. 30m, 24h, 7d)"),
        },
    };
    if from > to {
        return err(StatusCode::BAD_REQUEST, "from > to");
    }
    let reason = match q.reason.as_deref().map(str::trim).filter(|r| !r.is_empty()) {
        None => None,
        Some(r) => match ciallopa_usage::RefusalReason::parse(r) {
            Some(r) => Some(r),
            None => {
                return err(
                    StatusCode::BAD_REQUEST,
                    "bad reason (inflight,ws,body,ws_msg)",
                )
            }
        },
    };
    let nonempty = |v: Option<String>| v.filter(|v| !v.trim().is_empty());
    let rq = ciallopa_usage::RefusalQuery {
        from_ms: from,
        to_ms: to,
        key: nonempty(q.key),
        instance: nonempty(q.instance),
        reason,
        limit: q.limit.unwrap_or(100),
        offset: q.offset.unwrap_or(0),
    };
    let totals = match rec.refusal_totals(rq.clone()).await {
        Ok(t) => t,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    match rec.refusal_rows(rq).await {
        Ok(mut rows) => {
            if !is_admin(&key) {
                for row in &mut rows {
                    mask(&mut row.account);
                }
            }
            Json(serde_json::json!({"totals": totals, "rows": rows})).into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

#[derive(Deserialize)]
struct OccupancyQ {
    from: Option<i64>,
    to: Option<i64>,
    range: Option<String>,
    /// Bucket width (`1m`, `5m`, `1h`); widened so a range has at most 1440 buckets.
    step: Option<String>,
    instance: Option<String>,
    /// Minutes east of UTC that buckets align to (like the summary's `tz`).
    tz: Option<i32>,
}

/// Process occupancy history (inflight, WebSocket connections, buffered body bytes and the
/// limits in effect): `{from, to, step_min, rows}`, oldest bucket first, one row per bucket
/// and instance.
async fn occupancy(State(St { rec, .. }): State<St>, Query(q): Query<OccupancyQ>) -> Response {
    let Some(rec) = rec else {
        return err(StatusCode::NOT_FOUND, "usage log disabled");
    };
    let to = q.to.unwrap_or_else(now_ms);
    let from = match (q.from, q.range.as_deref()) {
        (Some(f), _) => f,
        (None, r) => match parse_range(r.unwrap_or("24h")) {
            Some(d) => to - d,
            None => return err(StatusCode::BAD_REQUEST, "bad range (use e.g. 30m, 24h, 7d)"),
        },
    };
    if from > to {
        return err(StatusCode::BAD_REQUEST, "from > to");
    }
    let step_min = match q.step.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => 1,
        Some(s) => match parse_range(s) {
            Some(d) if d >= 60_000 && d % 60_000 == 0 => {
                u32::try_from(d / 60_000).unwrap_or(u32::MAX)
            }
            _ => {
                return err(
                    StatusCode::BAD_REQUEST,
                    "bad step (whole minutes, e.g. 1m, 5m, 1h)",
                )
            }
        },
    };
    let oq = ciallopa_usage::OccupancyQuery {
        from_ms: from,
        to_ms: to,
        instance: q.instance.filter(|v| !v.trim().is_empty()),
        step_min,
        tz_min: q.tz.unwrap_or(0).clamp(-840, 840),
    };
    let step = ciallopa_usage::occupancy_step(&oq);
    match rec.occupancy_rows(oq).await {
        Ok(rows) => {
            Json(serde_json::json!({"from": from, "to": to, "step_min": step, "rows": rows}))
                .into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

/// Suggestions for the model / key / instance scope inputs: distinct values of recent rows
/// (most used first, then most recent) plus configured key labels and this instance, which
/// may not have traffic yet. Cached for `SCOPE_TTL`; never writes.
async fn scope_values(State(st): State<St>) -> Response {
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
    let (keys, instance) = match &st.config {
        Some(c) => (
            c.keys().iter().map(|k| k.label.clone()).collect::<Vec<_>>(),
            Some(c.load().instance_id.clone()),
        ),
        None => (vec![], None),
    };
    let field = |used: &[ciallopa_usage::ScopeValue], configured: &[String]| {
        let mut out: Vec<serde_json::Value> = used
            .iter()
            .take(SCOPE_MAX)
            .map(|v| serde_json::json!({"value": v.value, "count": v.count, "last_ms": v.last_ms}))
            .collect();
        for c in configured {
            let c = c.trim();
            if !c.is_empty()
                && !used.iter().any(|v| v.value == c)
                && out.len() < SCOPE_MAX + configured.len()
            {
                out.push(serde_json::json!({"value": c, "count": 0, "last_ms": null, "configured": true}));
            }
        }
        out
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
    /// Default 30, max 90. Ignored when `from` is set.
    days: Option<u32>,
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
    if !resolve_account(&mut q.account, accounts.as_ref(), is_admin(&key)) {
        return err(StatusCode::BAD_REQUEST, "invalid account filter");
    }
    let to = q.to.unwrap_or_else(now_ms);
    let from = match q.from {
        Some(f) => f,
        None => {
            let days = q.days.unwrap_or(30).clamp(1, 90);
            to.saturating_sub(i64::from(days) * 86_400_000)
        }
    };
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
            ("range=7d&bucket=day&tz=480&group=account", 10),
            ("range=24h&bucket=hour&tz=0&group=account", 13),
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
            ("range=1h", 3),
            ("offset=3", 3),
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
            if args == "offset=3" {
                assert!(v["records"].as_array().unwrap().is_empty());
            }
        }
        let (_, counts) = query(&app, "/usage/v1/records/counts?range=1h").await;
        for (name, n) in [
            ("all", 3),
            ("error", 1),
            ("upstream", 2),
            ("unfinished", 0),
            ("refused", 0),
        ] {
            assert_eq!(counts[name], n, "{counts}");
        }
        assert_eq!(counts["causes"]["error"]["quota"], 1);
        assert_eq!(counts["causes"]["upstream"]["rescued"], 1);
        assert_eq!(counts["causes"]["upstream"]["unrescued"], 1);
        let (_, counts) = query(&app, "/usage/v1/records/counts?account=b&problem=error").await;
        assert_eq!(counts["all"], 1);
        assert!(counts["refused"].is_null());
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
        for reason in [
            ciallopa_usage::RefusalReason::Inflight,
            ciallopa_usage::RefusalReason::Inflight,
            ciallopa_usage::RefusalReason::Ws,
        ] {
            rec.refuse(ciallopa_usage::Refusal {
                ts_ms: now_ms(),
                reason: Some(reason),
                ..Default::default()
            });
        }
        rec.flush_blocking().unwrap();
        let (_, counts) = query(&app, "/usage/v1/records/counts?range=1h").await;
        assert_eq!(counts["refused"], 3);
        assert_eq!(
            counts["causes"]["refused"],
            serde_json::json!({"inflight":2,"ws":1,"body":0,"ws_msg":0})
        );
        // Retain summary's legacy nonempty/nonzero flags and extend records to accept them.
        for value in ["0", "1", "2", "255", "true", "false", "yes", ""] {
            for path in [
                "/usage/v1/records?errors=",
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
        // Counts follow the session; refusals carry no session, so refused is null.
        let (status, c) = query(&app, "/usage/v1/records/counts?thread=bbbb3333").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!((c["all"].clone(), c["error"].clone()), (1.into(), 0.into()));
        assert!(c["refused"].is_null());
        let (_, c) = query(&app, &format!("/usage/v1/records/counts?thread={a}")).await;
        assert_eq!((c["all"].clone(), c["error"].clone()), (2.into(), 1.into()));
        let (_, c) = query(&app, "/usage/v1/records/counts").await;
        assert_eq!(c["all"], 3);
        assert!(!c["refused"].is_null());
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
            r.refuse(ciallopa_usage::Refusal {
                ts_ms: base + i as i64,
                reason: Some(ciallopa_usage::RefusalReason::Inflight),
                key: Some((*name).into()),
                ..Default::default()
            });
            r.occupancy(ciallopa_usage::OccupancySample {
                ts_ms: base,
                inflight: 1,
                ..Default::default()
            });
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
                if field != "model" {
                    let (_, refusals) = query(&app, &format!("/usage/v1/refusals?{scope}")).await;
                    assert_eq!(
                        refusals["totals"]["count"], expected,
                        "{field}={needle}: refusals"
                    );
                    let row_n: u64 = refusals["rows"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|r| r["count"].as_u64().unwrap())
                        .sum();
                    assert_eq!(row_n, expected, "{field}={needle}: refusal rows");
                    assert_eq!(sums["refusals"]["count"], expected);
                    assert_eq!(counts["refused"], expected);
                    let bucket_n: u64 = sums["summary"]["buckets"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|b| b["refusals"]["inflight"].as_u64().unwrap_or(0))
                        .sum();
                    assert_eq!(bucket_n, expected, "{field}={needle}: refusal buckets");
                }
                if field == "instance" {
                    let (_, occ) = query(&app, &format!("/usage/v1/occupancy?{scope}")).await;
                    assert_eq!(
                        occ["rows"].as_array().unwrap().len() as u64,
                        expected,
                        "instance={needle}: occupancy"
                    );
                }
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
        let (_, refusals) = query(
            &app,
            &format!("/usage/v1/refusals?{range}&key=terra&instance=sol"),
        )
        .await;
        assert_eq!(
            refusals["totals"]["count"], 0,
            "refusal conditions AND together"
        );
        let (_, rows) = query(&app, &format!("/usage/v1/records?{range}&model=terra&thread=019abcdef-1234-1234-1234-000000000000")).await;
        assert_eq!(
            rows["total"], 1,
            "thread remains exact after fragment resolution"
        );
        rec.shutdown();
    }

    #[tokio::test]
    async fn metadata_and_keyset_share_scope_and_keep_offset_compatibility() {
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
        assert_eq!(first["next_offset"], 2);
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
            &format!("/usage/v1/records?{business}&limit=2&before_id={bid}&offset=999"),
        )
        .await;
        assert_eq!(
            next["total"], 4,
            "scope total may change as old requests finish"
        );
        assert_eq!(next["records"].as_array().unwrap().len(), 1);
        assert_eq!(next["records"][0]["request_id"], aid);
        assert!(next["next_before_id"].is_null());
        assert!(next["next_offset"].is_null());
        let (_, legacy) = query(
            &app,
            &format!("/usage/v1/records?{business}&limit=2&offset=2"),
        )
        .await;
        assert_eq!(legacy["records"][0]["request_id"], bid);
        assert_eq!(legacy["records"][1]["request_id"], aid);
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

    #[test]
    fn ranges() {
        assert_eq!(super::parse_range("24h"), Some(86_400_000));
        assert_eq!(super::parse_range("7d"), Some(7 * 86_400_000));
        assert_eq!(super::parse_range("x"), None);
    }
}
