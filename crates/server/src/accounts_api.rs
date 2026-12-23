//! Account management API (`/admin/v1/accounts*`): list with status and recent usage (never
//! tokens), enable / disable, weight / priority, remove, import an auth file, device-code
//! login and manual token refresh. Every change needs `[ui] allow_config_write = true` and the
//! same CSRF rules as the reset-credit action; auth files are written under the same locks as
//! token refresh.
use crate::http::err;
use crate::session::AuthUser;
use crate::settings::{actor, Settings};
use axum::{
    extract::{rejection::JsonRejection, Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post, put},
    Json, Router,
};
use ciallopa_auth::file::valid_account_id;
use ciallopa_core::config::ApiKey;
use ciallopa_core::{
    same_reset_ms, share_at_least, AccountPatch, AuthError, CycleShareSnapshot,
    ExternalCreditsError, ExternalCreditsUpdate, ImportOutcome,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

type S = Arc<Settings>;

pub fn routes(s: S) -> Router {
    Router::new()
        .route("/admin/v1/accounts", get(list))
        .route("/admin/v1/keys/status", get(keys_status))
        .route("/admin/v1/accounts/reload", post(reload))
        .route("/admin/v1/accounts/import", post(import))
        .route("/admin/v1/accounts/import-files", post(import_files))
        .route("/admin/v1/accounts/login/device", post(device_start))
        .route("/admin/v1/accounts/login/{lid}", get(device_status))
        .route(
            "/admin/v1/accounts/{id}",
            axum::routing::patch(update).delete(remove),
        )
        .route("/admin/v1/accounts/{id}/refresh", post(refresh))
        .route(
            "/admin/v1/accounts/{id}/external-credits",
            put(external_credits),
        )
        .route(
            "/admin/v1/accounts/{id}/clear-cooldown",
            post(clear_cooldown),
        )
        .with_state(s)
}

fn ms(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn bad_id(id: &str) -> Option<Response> {
    (!valid_account_id(id)).then(|| err(StatusCode::BAD_REQUEST, "invalid account id"))
}

fn auth_err(e: AuthError) -> Response {
    let st = match e {
        AuthError::NotFound(_) => StatusCode::NOT_FOUND,
        AuthError::Invalid(_) => StatusCode::BAD_REQUEST,
        AuthError::ReloginRequired => StatusCode::CONFLICT,
        AuthError::Unimplemented => StatusCode::NOT_IMPLEMENTED,
        AuthError::Refresh(_) => StatusCode::BAD_GATEWAY,
        AuthError::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    err(st, &e.to_string())
}

#[derive(Deserialize, Default)]
struct ListQ {
    /// `1` ⇒ count prewarm tokens and cost in `usage_24h` (default: business requests only,
    /// like the overview page).
    include_prewarm: Option<String>,
}

async fn list(State(s): State<S>, Query(lq): Query<ListQ>) -> Response {
    let st = &s.st;
    let include_prewarm = matches!(lq.include_prewarm.as_deref().map(str::trim), Some(v) if !v.is_empty() && v != "0");
    let relogin = st.accounts.relogin_required().await;
    let now = ciallopa_usage::now_ms();
    let usage = match &st.usage {
        Some(rec) => rec
            .account_usage_24h(now - 86_400_000, now, !include_prewarm)
            .await
            .unwrap_or_default(),
        None => HashMap::new(),
    };
    let quota = quotas(st).await;
    let mut out = vec![];
    for a in st.accounts.list().await {
        let cool = st.router.cooling_until(&a.id);
        let status = if relogin.contains(&a.id) {
            "token_invalid"
        } else if a.disabled {
            "disabled"
        } else if cool.is_some() {
            "cooling"
        } else {
            "normal"
        };
        out.push(json!({
            "id": a.id,
            "email": a.email,
            "plan": st.router.observed_plan(&a.id).or_else(|| a.plan_type.clone()),
            "status": status,
            "disabled": a.disabled,
            "cooling_until_ms": cool.map(ms),
            "cooling_reason": cool.and_then(|_| st.router.cooling_reason(&a.id)),
            "model_cooldowns": st.router.model_cooldowns(&a.id),
            // Image endpoints only: the account stays usable for text and in the users' pools.
            "image_cooling_until_ms": st.router.image_cooling_until(&a.id).map(ms),
            "quota_slots": quota_slots(quota.get(&a.id), now),
            "quota_full": st.router.has_full_window(&a.id),
            "cycle_share": st.router.cycle_share_snapshot(&a.id),
            "weight": a.weight,
            "priority": a.priority,
            "usage_24h": usage.get(&a.id),
            "overload_24h": overload_json(st.router.overload_stats(&a.id)),
        }));
    }
    let cfg = st.config.load();
    Json(json!({
        "strategy": cfg.routing.strategy,
        "usage_enabled": st.usage.is_some(),
        "accounts": out,
        "auth_files": auth_files(&s).await,
    }))
    .into_response()
}

async fn quotas(st: &ciallopa_forward::AppState) -> HashMap<String, ciallopa_usage::AccountQuota> {
    let Some(rec) = &st.usage else {
        return HashMap::new();
    };
    rec.quota()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|q| (q.account.clone(), q))
        .collect()
}

fn quota_slots(quota: Option<&ciallopa_usage::AccountQuota>, now: i64) -> Value {
    let mut slots = [Value::Null, Value::Null];
    if let Some(q) = quota {
        for (fallback, w) in [&q.primary, &q.secondary].into_iter().enumerate() {
            let Some(used) = w.used_pct else { continue };
            let mut index = w.window_minutes.filter(|m| *m > 0).map_or(fallback, |_| {
                usize::from(ciallopa_core::is_long_window(w.window_minutes))
            });
            if !slots[index].is_null() {
                index = 1 - index;
            }
            let reset = w.resets_at.map(|t| t.saturating_mul(1000));
            let expired = reset.is_some_and(|t| t <= now);
            slots[index] = json!({"window_minutes":w.window_minutes, "resets_at_ms":reset,
                "used_pct":used, "expired":expired, "remaining_pct":if expired {100.0} else {(100.0-used).clamp(0.0,100.0)},
                "estimate":w.estimate});
        }
    }
    let [short, long] = slots;
    json!({"short":short,"long":long})
}

/// Effective subscription allowlist of a key (`None` = unrestricted).
type Allow = Option<Vec<String>>;

fn allows(allow: &Allow, id: &str) -> bool {
    allow.as_ref().is_none_or(|ids| ids.iter().any(|a| a == id))
}

/// A preview of one key: its share and, optionally, its allowlist.
struct Preview {
    label: String,
    share: Option<u8>,
    allow: Option<Allow>,
}

/// `?label=<L>&share=<1..100|none>[&allowed_mode=all|only][&account=<id>...]`.
#[allow(clippy::result_large_err)] // the ready-made 400 of the request
fn preview_of(pairs: Vec<(String, String)>) -> Result<Option<Preview>, Response> {
    let (mut label, mut share, mut mode, mut accounts) = (None, None, None, Vec::new());
    for (k, v) in pairs {
        match k.as_str() {
            "label" => label = Some(v),
            "share" => share = Some(v),
            "allowed_mode" => mode = Some(v),
            "account" => accounts.push(v),
            _ => {}
        }
    }
    let (label, share) = match (label, share) {
        (None, None) if mode.is_none() && accounts.is_empty() => return Ok(None),
        (Some(label), Some(share)) => (label, share),
        _ => return Err(err(StatusCode::BAD_REQUEST, "label and share go together")),
    };
    let share = match share.as_str() {
        "none" => None,
        n if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => match n.parse::<u8>() {
            Ok(n @ 1..=100) => Some(n),
            _ => return Err(err(StatusCode::BAD_REQUEST, "share must be 1-100 or none")),
        },
        _ => return Err(err(StatusCode::BAD_REQUEST, "share must be 1-100 or none")),
    };
    let allow = match mode.as_deref() {
        None if accounts.is_empty() => None,
        Some("all") if accounts.is_empty() => Some(None),
        Some("only") => {
            let ids = ciallopa_core::config::canonical_accounts(&accounts);
            if ids.is_empty() || !ids.iter().all(|id| valid_account_id(id)) {
                return Err(err(
                    StatusCode::BAD_REQUEST,
                    "allowed_mode=only needs at least one valid account",
                ));
            }
            Some(Some(ids))
        }
        _ => {
            return Err(err(
                StatusCode::BAD_REQUEST,
                "allowed_mode must be all, or only with account=<id> values",
            ))
        }
    };
    Ok(Some(Preview {
        label,
        share,
        allow,
    }))
}

/// A routable subscription as every user sees it.
struct PoolAccount {
    id: String,
    cycle: Option<CycleShareSnapshot>,
    capacity: Option<f64>,
    full: bool,
    cooling: bool,
}

async fn keys_status(State(s): State<S>, Query(pairs): Query<Vec<(String, String)>>) -> Response {
    use ciallopa_core::config::Strategy;
    let preview = match preview_of(pairs) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let st = &s.st;
    // `config_version` belongs to exactly this snapshot: key writes send it as `If-Match`,
    // so an edit based on these rows can never overwrite a newer allowlist.
    let (cfg, config_version) = s.running_versioned();
    let all = cfg.keys();
    if let Some(p) = &preview {
        if !all.iter().any(|k| k.label == p.label) {
            return err(StatusCode::NOT_FOUND, "no such key");
        }
    }
    let quotas = quotas(st).await;
    let relogin = st.accounts.relogin_required().await;
    let now = ciallopa_usage::now_ms();
    let listed = st.accounts.list().await;
    let known: std::collections::HashSet<String> = listed.iter().map(|a| a.id.clone()).collect();
    let pool: Vec<_> = listed
        .into_iter()
        .filter(|a| {
            !a.disabled
                && !relogin.contains(&a.id)
                && (cfg.routing.strategy != Strategy::WeightedRoundRobin || a.weight > 0)
        })
        .map(|a| {
            let cycle = st
                .router
                .cycle_share_snapshot(&a.id)
                .filter(|c| c.resets_at_ms > now);
            let capacity = cycle.as_ref().and_then(|c| {
                let q = quotas.get(&a.id)?;
                [&q.primary, &q.secondary]
                    .into_iter()
                    .filter(|w| {
                        ciallopa_core::is_long_window(w.window_minutes)
                            && w.resets_at.is_some_and(|t| {
                                let reset = t.saturating_mul(1000);
                                reset > now && same_reset_ms(reset, c.resets_at_ms)
                            })
                    })
                    .max_by_key(|w| w.window_minutes == Some(i64::from(c.window_minutes)))?
                    .estimate
                    .capacity_credits
                    .filter(|n| *n > 0.0)
            });
            PoolAccount {
                full: st.router.has_full_window(&a.id),
                cooling: st.router.cooling_until(&a.id).is_some(),
                id: a.id,
                cycle,
                capacity,
            }
        })
        .collect();
    // A preview swaps the one user's share and allowlist everywhere it counts: its own rows
    // and the per-subscription totals.
    let mine = |k: &ApiKey| preview.as_ref().filter(|p| p.label == k.label);
    let share_of = |k: &ApiKey| mine(k).map_or(k.quota_share_percent, |p| p.share);
    let allow_of = |k: &ApiKey| -> Allow {
        match mine(k).and_then(|p| p.allow.clone()) {
            Some(allow) => allow,
            None => k.allowed_accounts.as_ref().map(|ids| ids.to_vec()),
        }
    };
    let keys: Vec<_> = all
        .iter()
        .filter(|k| preview.as_ref().is_none_or(|p| p.label == k.label))
        .map(|k| {
            let allow = allow_of(k);
            let scoped: Vec<&PoolAccount> = pool.iter().filter(|a| allows(&allow, &a.id)).collect();
            let mut v = key_status(k, share_of(k), &scoped);
            v["allowed"] = allowed_states(&allow, &known, &pool);
            v
        })
        .collect();
    let commitments: Vec<_> = all.iter().map(|k| (share_of(k), allow_of(k))).collect();
    Json(
        json!({"strategy":cfg.routing.strategy, "config_version": config_version,
        "pool":pool_summary(&pool, &commitments), "keys":keys}),
    )
    .into_response()
}

/// Remaining long-window percentage points of a live cycle.
fn remaining(c: &CycleShareSnapshot) -> f64 {
    (100.0 - c.current_used_pct).clamp(0.0, 100.0)
}

fn key_used(c: &CycleShareSnapshot, label: &str) -> f64 {
    c.keys
        .iter()
        .find(|k| k.label == label)
        .map_or(0.0, |k| k.used_pct)
}

/// `null` for an unrestricted key, else every listed id as `ok` (routable), `disabled` (exists,
/// not routable) or `missing` (no such subscription).
fn allowed_states(
    allow: &Allow,
    known: &std::collections::HashSet<String>,
    pool: &[PoolAccount],
) -> Value {
    let Some(ids) = allow else {
        return Value::Null;
    };
    ids.iter()
        .map(|id| {
            let state = if pool.iter().any(|a| a.id == *id) {
                "ok"
            } else if known.contains(id) {
                "disabled"
            } else {
                "missing"
            };
            json!({"account": id, "state": state})
        })
        .collect()
}

/// Subscription headroom shown above the keys table, plus the committed quota shares: per
/// routable subscription the sum of the shares of the keys allowed on it; `share_total` is the
/// highest of them and every subscription above 100 is listed as oversold.
fn pool_summary<P: std::borrow::Borrow<PoolAccount>>(
    pool: &[P],
    keys: &[(Option<u8>, Allow)],
) -> Value {
    let committed: Vec<(&str, u32)> = pool
        .iter()
        .map(|a| {
            let id = a.borrow().id.as_str();
            let total = keys
                .iter()
                .filter(|(_, allow)| allows(allow, id))
                .filter_map(|(share, _)| *share)
                .map(u32::from)
                .sum();
            (id, total)
        })
        .collect();
    let share_total = committed.iter().map(|c| c.1).max().unwrap_or(0);
    let oversold_accounts: Vec<_> = committed
        .iter()
        .filter(|c| c.1 > 100)
        .map(|(id, total)| json!({"account": id, "share_total": total}))
        .collect();
    let pool: Vec<&PoolAccount> = pool.iter().map(|a| a.borrow()).collect();
    let live: Vec<_> = pool
        .iter()
        .filter_map(|a| Some((a.id.as_str(), a.cycle.as_ref()?)))
        .collect();
    let range = live.iter().map(|(_, c)| remaining(c)).fold(None, |r, v| {
        Some(r.map_or([v, v], |[lo, hi]: [f64; 2]| [lo.min(v), hi.max(v)]))
    });
    let accounts: Vec<_> = live
        .iter()
        .map(|(id, c)| json!({"account":id, "remaining_pct":remaining(c), "resets_at_ms":c.resets_at_ms}))
        .collect();
    json!({"n":pool.len(), "live":live.len(), "remaining_pct":range,
        "resets_at_ms":live.iter().map(|(_, c)| c.resets_at_ms).min(), "accounts":accounts,
        "share_total":share_total, "oversold":share_total > 100,
        "oversold_accounts":oversold_accounts})
}

/// One user's rows and pool share at `share`; the anchors always follow the saved share.
fn key_status<P: std::borrow::Borrow<PoolAccount>>(
    key: &ApiKey,
    share: Option<u8>,
    pool: &[P],
) -> Value {
    let pool: Vec<&PoolAccount> = pool.iter().map(|a| a.borrow()).collect();
    let rows: Vec<_> = pool
        .iter()
        .map(|a| {
            let cycle = a.cycle.as_ref();
            let used = cycle.map(|c| key_used(c, &key.label));
            let budget = cycle
                .zip(share)
                .map(|(c, n)| c.distributable_pct * f64::from(n) / 100.0);
            let current = cycle.map(|c| c.current_used_pct);
            let remaining_pct = cycle.map(remaining);
            let long_full = current.is_some_and(|v| v >= 100.0);
            let full = share.is_some() && (a.full || long_full);
            let spent = budget
                .zip(used)
                .is_some_and(|(b, u)| share_at_least(u, b) && (b > 0.0 || !full));
            let fractions = limit_fractions(budget, used, current);
            KeyRow {
                account: &a.id,
                used,
                budget,
                current,
                ratio: fractions.map(|f| f.0),
                reachable: fractions.map(|f| f.1),
                remaining_pct,
                headroom_pct: budget.zip(used).zip(remaining_pct).map(|((b, u), r)| {
                    if spent {
                        0.0
                    } else {
                        (b - u).min(r).max(0.0)
                    }
                }),
                baseline_used_pct: cycle.map(|c| c.baseline_used_pct),
                spent,
                full,
                temp: a.cooling || (full && !long_full),
                available: !a.cooling && !spent && !full,
                capacity: a.capacity,
                resets_at_ms: cycle.map(|c| c.resets_at_ms),
            }
        })
        .collect();
    json!({"label":key.label, "quota_share_percent":share,
        "share_anchors":share_anchors(&key.label, key.quota_share_percent, &pool),
        "accounts":rows, "pool_share":pool_share(&rows, share.is_some())})
}

/// Quick shares for the editor, by the router's own limit test (`used >= budget` stops):
/// `unlock` reopens at least one subscription, `keepN` leaves every subscription N points for
/// others without locking this user out, `fill` can use up every subscription's remaining
/// quota. Only live cycles with distributable quota and a long window that is not full count.
fn share_anchors(label: &str, saved: Option<u8>, pool: &[&PoolAccount]) -> Value {
    let subs: Vec<_> = pool
        .iter()
        .filter_map(|a| a.cycle.as_ref())
        .filter(|c| c.distributable_pct > 0.0 && c.current_used_pct < 100.0)
        .map(|c| (c.distributable_pct, key_used(c, label), remaining(c)))
        .collect();
    let budget = |d: f64, s: u8| d * f64::from(s) / 100.0;
    let shares = || 1u8..=100;
    let unlock = subs
        .iter()
        .filter_map(|&(d, u, _)| shares().find(|&s| !share_at_least(u, budget(d, s))))
        .min();
    let every = |pick: &dyn Fn(f64, f64, f64) -> Option<u8>| {
        (!subs.is_empty())
            .then(|| {
                subs.iter()
                    .map(|&(d, u, r)| pick(d, u, r))
                    .collect::<Option<Vec<_>>>()
            })
            .flatten()
    };
    let fill = every(&|d, u, r| shares().find(|&s| share_at_least(budget(d, s), u + r)))
        .and_then(|v| v.into_iter().max());
    let keep = |n: f64| {
        every(&|d, u, r| {
            shares().rev().find(|&s| {
                let b = budget(d, s);
                r > n && !share_at_least(u, b) && share_at_least(r - (b - u), n)
            })
        })
        .and_then(|v| v.into_iter().min())
        .filter(|&k| unlock.is_none_or(|x| k >= x) && fill.is_none_or(|f| k < f))
    };
    let keep10 = keep(10.0);
    let keep5 = keep(5.0).filter(|&k| Some(k) != keep10);
    let unlock = unlock.filter(|&x| saved.is_some_and(|cur| cur < x));
    json!({"unlock":unlock, "keep10":keep10, "keep5":keep5, "fill":fill})
}

#[derive(serde::Serialize)]
struct KeyRow<'a> {
    account: &'a str,
    used: Option<f64>,
    budget: Option<f64>,
    current: Option<f64>,
    /// Own use / own limit, capped at 1.
    ratio: Option<f64>,
    /// The most of the own limit this cycle can still reach, given the subscription's remaining headroom.
    reachable: Option<f64>,
    remaining_pct: Option<f64>,
    /// What this user may still use now: own limit left, capped by the subscription's remaining.
    headroom_pct: Option<f64>,
    baseline_used_pct: Option<f64>,
    spent: bool,
    full: bool,
    temp: bool,
    available: bool,
    resets_at_ms: Option<i64>,
    #[serde(skip)]
    capacity: Option<f64>,
}

/// `(used, reachable)` as fractions of a positive limit, both in `[0, 1]`.
fn limit_fractions(
    budget: Option<f64>,
    used: Option<f64>,
    current: Option<f64>,
) -> Option<(f64, f64)> {
    let (b, u, current) = (budget.filter(|b| *b > 0.0)?, used?, current?);
    let own = u.min(b);
    let reachable = own + (b - own).min((100.0 - current).max(0.0));
    Some((own / b, reachable / b))
}

// Percentages describe each individual window. Only comparable credit capacities
// can weight different utilization ratios across the pool.
fn pool_share(rows: &[KeyRow<'_>], capped: bool) -> Value {
    let n = rows.len();
    let count = |f: fn(&KeyRow) -> bool| rows.iter().filter(|r| f(r)).count();
    let out = count(|r| r.spent || r.current.is_some_and(|u| u >= 100.0));
    let temp = count(|r| r.temp);
    let open = count(|r| r.current.is_none());
    let mut pool = json!({"n":n,"available":count(|r|r.available),"temp":temp,
        "out":if capped {out} else {0},"open":open,"ratio":null,"reachable":null,
        "range":null,"reach":null,"exact":false,"weighted":false,"credits":null});
    let mut ratios = vec![];
    let mut totals = Some([0.0; 3]);
    for r in rows {
        let (Some(ratio), Some(reachable), Some(b)) = (r.ratio, r.reachable, r.budget) else {
            continue;
        };
        ratios.push([ratio, reachable]);
        totals = totals.zip(r.capacity).map(|([d, a, h], c)| {
            [
                d + c * b / 100.0,
                a + c * ratio * b / 100.0,
                h + c * reachable * b / 100.0,
            ]
        });
    }
    let kind = if !capped {
        "unlimited"
    } else if n == 0 {
        "none"
    } else if open > 0 {
        "open"
    } else if ratios.is_empty() {
        "zero_budget"
    } else {
        let span = |i: usize| {
            ratios.iter().fold([1.0_f64, 0.0_f64], |[lo, hi], r| {
                [lo.min(r[i]), hi.max(r[i])]
            })
        };
        let same = |[lo, hi]: [f64; 2]| hi - lo <= 1e-6;
        let exact = same(span(0));
        pool["exact"] = json!(exact);
        if exact && same(span(1)) {
            pool["ratio"] = json!(ratios[0][0]);
            pool["reachable"] = json!(ratios[0][1]);
            "ok"
        } else if let Some([d, a, h]) = totals {
            pool["weighted"] = json!(true);
            pool["credits"] = json!({"budget":d,"used":a});
            pool["ratio"] = json!(a / d);
            pool["reachable"] = json!(h / d);
            "ok"
        } else {
            pool["reach"] = json!(span(1));
            if exact {
                pool["ratio"] = json!(ratios[0][0]);
                "ok"
            } else {
                pool["range"] = json!(span(0));
                "unknown"
            }
        }
    };
    // Close ratios may compare equal. Only display 100% if every budget is actually spent.
    let exhausted = !ratios.is_empty()
        && rows
            .iter()
            .all(|r| !r.budget.is_some_and(|b| b > 0.0) || r.spent);
    if let Some(ratio) = pool["ratio"].as_f64() {
        let ratio = if exhausted {
            1.0
        } else {
            ratio.clamp(0.0, 1.0 - f64::EPSILON)
        };
        pool["ratio"] = json!(ratio);
        if let Some(t) = pool["reachable"].as_f64() {
            pool["reachable"] = json!(t.clamp(ratio, 1.0));
        }
    }
    let low = pool["reachable"]
        .as_f64()
        .or_else(|| pool["reach"][0].as_f64())
        .unwrap_or(1.0);
    let icon = if !capped || n == 0 {
        None
    } else if out == n || kind == "zero_budget" {
        Some("lock")
    } else if out > 0 || low < 1.0 - 1e-6 {
        Some("alert")
    } else if temp > 0 {
        Some("clock")
    } else {
        None
    };
    pool["self_exhausted"] = json!(exhausted);
    pool["icon"] = json!(icon);
    pool["kind"] = json!(kind);
    pool
}

async fn external_credits(
    State(s): State<S>,
    key: Option<axum::Extension<AuthUser>>,
    Path(id): Path<String>,
    body: Result<Json<ExternalCreditsUpdate>, JsonRejection>,
) -> Response {
    if let Some(r) = bad_id(&id) {
        return r;
    }
    if let Err(r) = crate::http::require_account(&s.st, &id).await {
        return r;
    }
    let Ok(Json(update)) = body else {
        return err(StatusCode::BAD_REQUEST, "invalid external credits");
    };
    let invalid = || {
        err(
            StatusCode::BAD_REQUEST,
            "expected finite non-negative credits",
        )
    };
    let Ok(total) = update.checked_total() else {
        return invalid();
    };
    let keys = s.st.config.keys();
    if update
        .by_key
        .keys()
        .any(|label| !keys.iter().any(|k| k.label == *label))
    {
        return err(StatusCode::BAD_REQUEST, "unknown key label");
    }
    let Some(rec) = &s.st.usage else {
        return err(StatusCode::SERVICE_UNAVAILABLE, "usage log disabled");
    };
    let conflict = || {
        err(
            StatusCode::CONFLICT,
            "no matching live cycle; refresh the account",
        )
    };
    let Some(cycle) = s.st.router.cycle_share_snapshot(&id) else {
        return conflict();
    };
    if cycle.baseline_started_ms != update.baseline_started_ms
        || !same_reset_ms(cycle.resets_at_ms, update.resets_at_ms)
    {
        return conflict();
    }
    let fit = if total > 0. {
        // Include completions still queued in the single writer before sampling.
        if rec.flush().await.is_err() {
            return err(StatusCode::SERVICE_UNAVAILABLE, "usage log unavailable");
        }
        match rec
            .open_cycle_fit_snapshot(&id, cycle.baseline_started_ms, cycle.resets_at_ms)
            .await
        {
            Ok(fit) => fit,
            Err(_) => return err(StatusCode::SERVICE_UNAVAILABLE, "cannot read usage cycle"),
        }
    } else {
        None
    };
    let detail = json!({"other": update.other, "by_key": update.by_key});
    let saved = match s
        .st
        .router
        .set_external_credits(&id, update, fit, ciallopa_usage::now_ms())
    {
        Ok(saved) => saved,
        Err(ExternalCreditsError::InvalidAmount) => return invalid(),
        Err(ExternalCreditsError::NoLiveCycle | ExternalCreditsError::StaleCycle) => {
            return conflict()
        }
    };
    s.audit_account(actor(&key).as_deref(), "external-credits", &id, detail);
    // Even an identical replacement may be retrying a failed checkpoint.
    if rec.flush().await.is_err() {
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "cycle checkpoint failed; retry the same amounts",
        );
    }
    Json(json!({"ok": true, "cycle_share": saved})).into_response()
}

async fn update(
    State(s): State<S>,
    key: Option<axum::Extension<AuthUser>>,
    Path(id): Path<String>,
    body: Option<Json<AccountPatch>>,
) -> Response {
    if let Some(r) = bad_id(&id) {
        return r;
    }
    let Some(Json(p)) = body else {
        return err(
            StatusCode::BAD_REQUEST,
            "body must be JSON {\"disabled\"?, \"weight\"?, \"priority\"?}",
        );
    };
    if p == AccountPatch::default() {
        return err(StatusCode::BAD_REQUEST, "no changes");
    }
    match s.st.accounts.update_account(&id, &p).await {
        Ok(a) => {
            s.audit_account(actor(&key).as_deref(), "account-update", &id, json!(p));
            Json(json!({"ok": true, "account": {"id": a.id, "disabled": a.disabled, "weight": a.weight, "priority": a.priority}}))
                .into_response()
        }
        Err(e) => auth_err(e),
    }
}

#[derive(Deserialize)]
struct ConfirmReq {
    #[serde(default)]
    confirm: String,
}

async fn remove(
    State(s): State<S>,
    key: Option<axum::Extension<AuthUser>>,
    Path(id): Path<String>,
    body: Option<Json<ConfirmReq>>,
) -> Response {
    if let Some(r) = bad_id(&id) {
        return r;
    }
    if body.map(|b| b.0.confirm) != Some(id.clone()) {
        return err(StatusCode::BAD_REQUEST, "confirm must equal the account id");
    }
    match s.st.accounts.remove_account(&id).await {
        Ok(()) => {
            s.cleanup_account(&id);
            s.audit_account(actor(&key).as_deref(), "account-remove", &id, Value::Null);
            Json(json!({"ok": true})).into_response()
        }
        Err(e) => auth_err(e),
    }
}

#[derive(Deserialize)]
struct ImportReq {
    auth_json: Value,
    /// Only report where the document would go (`{account, exists}`); writes nothing. The
    /// page asks before replacing the tokens of an account that is already there.
    #[serde(default)]
    dry_run: bool,
}

async fn import(
    State(s): State<S>,
    key: Option<axum::Extension<AuthUser>>,
    body: Option<Json<ImportReq>>,
) -> Response {
    let Some(Json(req)) = body else {
        return err(
            StatusCode::BAD_REQUEST,
            "body must be JSON {\"auth_json\": {...}}",
        );
    };
    if !req.auth_json.is_object() {
        return err(StatusCode::BAD_REQUEST, "auth_json must be an object");
    }
    if req.dry_run {
        let dir = s.st.config.load().auth_dir.clone();
        let doc = req.auth_json;
        let r =
            tokio::task::spawn_blocking(move || ciallopa_auth::login::import_target(&doc, &dir))
                .await;
        return match r {
            Ok(Ok((id, exists))) => {
                Json(json!({"ok": true, "dry_run": true, "account": id, "exists": exists}))
                    .into_response()
            }
            Ok(Err(e)) => auth_err(e),
            Err(_) => err(StatusCode::INTERNAL_SERVER_ERROR, "import check failed"),
        };
    }
    match s.st.accounts.import_account(&req.auth_json).await {
        Ok(id) => {
            let _ = s.sync_accounts().await;
            s.audit_account(actor(&key).as_deref(), "account-import", &id, Value::Null);
            Json(json!({"ok": true, "account": id})).into_response()
        }
        Err(e) => auth_err(e),
    }
}

/// 「更新令牌」: spends the refresh token at once (the old one stops working, so a Codex CLI
/// sharing the same auth.json is logged out). Like delete, the body must name the account.
async fn refresh(
    State(s): State<S>,
    key: Option<axum::Extension<AuthUser>>,
    Path(id): Path<String>,
    body: Option<Json<ConfirmReq>>,
) -> Response {
    if let Some(r) = bad_id(&id) {
        return r;
    }
    if body.map(|b| b.0.confirm) != Some(id.clone()) {
        return err(StatusCode::BAD_REQUEST, "confirm must equal the account id");
    }
    match s.st.accounts.manual_refresh(&id).await {
        Ok(_) => {
            s.audit_account(actor(&key).as_deref(), "account-refresh", &id, Value::Null);
            Json(json!({"ok": true})).into_response()
        }
        Err(e) => auth_err(e),
    }
}

/// Manual "clear cooldown": a runtime action (nothing is written to the config), so it needs
/// an admin key and the CSRF header but not `allow_config_write`.
async fn clear_cooldown(
    State(s): State<S>,
    key: Option<axum::Extension<AuthUser>>,
    Path(id): Path<String>,
) -> Response {
    if let Some(r) = bad_id(&id) {
        return r;
    }
    if !s.st.accounts.accounts().iter().any(|a| a.id == id) {
        return err(StatusCode::NOT_FOUND, "no such account");
    }
    let cleared = s.st.router.clear_cooldown(&id);
    if cleared {
        s.audit_account(
            actor(&key).as_deref(),
            "account-clear-cooldown",
            &id,
            Value::Null,
        );
    }
    Json(json!({"ok": true, "cleared": cleared})).into_response()
}

async fn reload(State(s): State<S>) -> Response {
    match s.sync_accounts_diff().await {
        Ok((added, gone)) => Json(json!({
            "ok": true,
            "added": added,
            "removed": gone,
            "accounts": s.st.accounts.len(),
            "auth_files": auth_files(&s).await,
        }))
        .into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

/// Files of the auth directory that are not loaded (names, reasons and ownership only), with
/// what the page needs to explain a fix: the server's uid:gid, the directory and, inside a
/// container started from the example compose file, its host side.
async fn auth_files(s: &Settings) -> Value {
    let dir = s.st.config.load().auth_dir.clone();
    json!({
        "skipped": s.st.accounts.skipped().await,
        "dir": dir.display().to_string(),
        "host_dir": crate::host::compose_host_path(&dir),
        "server_uid": crate::host::euid(),
        "server_gid": crate::host::egid(),
    })
}

/// Per-file size limit of [`import_files`].
const IMPORT_FILE_MAX: usize = 1024 * 1024;
/// Files and total bytes per [`import_files`] request.
const IMPORT_FILES_MAX: usize = 100;
const IMPORT_TOTAL_MAX: usize = 8 * 1024 * 1024;

#[derive(Deserialize)]
struct ImportFile {
    name: String,
    content: String,
}
#[derive(Deserialize)]
struct ImportFilesReq {
    files: Vec<ImportFile>,
}

/// One uploaded file → `{name, status: added|exists|skipped, account?, reason?, detail?}`.
/// Never echoes file contents.
async fn import_one(s: &Settings, f: &ImportFile) -> Value {
    let name: String = f.name.chars().take(200).collect();
    let skip = |reason: &str, detail: Option<String>| json!({"name": name, "status": "skipped", "reason": reason, "detail": detail});
    if f.content.len() > IMPORT_FILE_MAX {
        return skip("too_large", None);
    }
    let v: Value = match serde_json::from_str(&f.content) {
        Ok(v @ Value::Object(_)) => v,
        _ => return skip("invalid_json", None),
    };
    if let Some(t) = v.get("type").and_then(Value::as_str) {
        if !t.eq_ignore_ascii_case("codex") {
            let t: String = t
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
                .take(32)
                .collect();
            return skip("unsupported_type", Some(t));
        }
    }
    if ciallopa_auth::login::imported_record(&v).is_err() {
        return skip("missing_tokens", None);
    }
    match s.st.accounts.import_new_account(&v).await {
        Ok(ImportOutcome::Added(id)) => json!({"name": name, "status": "added", "account": id}),
        Ok(ImportOutcome::Exists(id)) => json!({"name": name, "status": "exists", "account": id}),
        Err(AuthError::Io(e)) => skip("write_failed", Some(e.kind().to_string())),
        Err(e) => {
            tracing::warn!(file = %name, error = %e, "account import failed");
            skip("write_failed", None)
        }
    }
}

/// Upload of one or more auth files (CPA codex files, Codex CLI `auth.json`): each is checked
/// and written by the server itself (0600, hashed CPA name). Accounts that are already present
/// are left as they are. New accounts take requests at once.
async fn import_files(
    State(s): State<S>,
    key: Option<axum::Extension<AuthUser>>,
    body: Option<Json<ImportFilesReq>>,
) -> Response {
    let Some(Json(req)) = body else {
        return err(
            StatusCode::BAD_REQUEST,
            "body must be JSON {\"files\": [{\"name\": ..., \"content\": ...}]}",
        );
    };
    if req.files.is_empty() || req.files.len() > IMPORT_FILES_MAX {
        return err(
            StatusCode::BAD_REQUEST,
            &format!("send 1 to {IMPORT_FILES_MAX} files per request"),
        );
    }
    if req.files.iter().map(|f| f.content.len()).sum::<usize>() > IMPORT_TOTAL_MAX {
        return err(
            StatusCode::PAYLOAD_TOO_LARGE,
            "files exceed 8 MiB per request; import them in smaller batches",
        );
    }
    let mut results = Vec::with_capacity(req.files.len());
    for f in &req.files {
        results.push(import_one(&s, f).await);
    }
    let _ = s.sync_accounts().await;
    let actor = actor(&key);
    for r in &results {
        if r["status"] == "added" {
            if let Some(id) = r["account"].as_str() {
                s.audit_account(actor.as_deref(), "account-import", id, Value::Null);
            }
        }
    }
    let n = |st: &str| results.iter().filter(|r| r["status"] == st).count();
    Json(json!({
        "ok": true,
        "added": n("added"),
        "exists": n("exists"),
        "skipped": n("skipped"),
        "results": results,
    }))
    .into_response()
}

// ---------------- device-code login ----------------

#[derive(Clone, serde::Serialize)]
#[serde(tag = "status", rename_all = "lowercase")]
enum Login {
    Starting,
    Pending { url: String, code: String },
    Done { account: String },
    Error { message: String },
}
impl Login {
    fn active(&self) -> bool {
        matches!(self, Self::Starting | Self::Pending { .. })
    }
}
#[derive(Default)]
struct LoginStates {
    active: Option<(String, Login)>,
    finished: VecDeque<(String, Login)>,
}
#[derive(Default)]
pub(crate) struct Logins(Mutex<LoginStates>);
impl Logins {
    fn start(&self, id: String) -> bool {
        let mut states = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if states.active.is_some() {
            return false;
        }
        states.active = Some((id, Login::Starting));
        true
    }
    /// Completion may race with the handler receiving the code; final states never regress.
    fn transition(&self, id: &str, next: Login) {
        let mut states = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let Some((current_id, current)) = &states.active else {
            return;
        };
        if current_id != id || (matches!(current, Login::Pending { .. }) && next.active()) {
            return;
        }
        if next.active() {
            if matches!(next, Login::Pending { .. }) {
                states.active = Some((id.to_string(), next));
            }
        } else {
            states.active = None;
            states.finished.push_back((id.to_string(), next));
            while states.finished.len() > 16 {
                states.finished.pop_front();
            }
        }
    }
    fn get(&self, id: &str) -> Option<Login> {
        let states = self.0.lock().unwrap_or_else(|e| e.into_inner());
        states
            .active
            .iter()
            .chain(states.finished.iter())
            .find(|(i, _)| i == id)
            .map(|(_, s)| s.clone())
    }
}

/// Start the existing device-code flow (`ciallopa login`): returns the verification URL and
/// one-time code; the server polls in the background and saves the account when approved.
async fn device_start(State(s): State<S>, key: Option<axum::Extension<AuthUser>>) -> Response {
    let cfg = s.st.config.load();
    let oauth = match crate::oauth_client(&cfg) {
        Ok(o) => o,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    let lid = format!("{:016x}", rand::random::<u64>());
    let (tx, rx) = tokio::sync::oneshot::channel::<(String, String)>();
    let dir = cfg.auth_dir.clone();
    let (s2, lid2, who) = (s.clone(), lid.clone(), actor(&key));
    if !s.logins.start(lid.clone()) {
        return err(
            StatusCode::CONFLICT,
            "a device login is already in progress",
        );
    }
    let task = tokio::spawn(async move {
        let mut tx = Some(tx);
        let r = ciallopa_auth::login::device_code_with(
            &oauth,
            &dir,
            ciallopa_auth::login::DEVICE_CODE_MAX_WAIT,
            |url, code| {
                if let Some(t) = tx.take() {
                    let _ = t.send((url.to_string(), code.to_string()));
                }
            },
        )
        .await;
        let v = match r {
            Ok(id) => {
                let _ = s2.sync_accounts().await;
                s2.audit_account(who.as_deref(), "account-login", &id, Value::Null);
                Login::Done { account: id }
            }
            Err(e) => Login::Error {
                message: e.to_string(),
            },
        };
        s2.logins.transition(&lid2, v);
    });
    match tokio::time::timeout(Duration::from_secs(30), rx).await {
        Ok(Ok((url, code))) => {
            s.logins.transition(&lid, Login::Pending { url, code });
            let mut out = serde_json::to_value(s.logins.get(&lid).expect("current login retained"))
                .expect("login serializes");
            out["login_id"] = json!(lid);
            Json(out).into_response()
        }
        _ => {
            task.abort();
            let msg = match s.logins.get(&lid) {
                Some(Login::Error { message }) => message,
                _ => "device code request failed".into(),
            };
            s.logins.transition(
                &lid,
                Login::Error {
                    message: msg.clone(),
                },
            );
            err(StatusCode::BAD_GATEWAY, &msg)
        }
    }
}

async fn device_status(State(s): State<S>, Path(lid): Path<String>) -> Response {
    match s.logins.get(&lid) {
        Some(v) => Json(v).into_response(),
        None => err(StatusCode::NOT_FOUND, "unknown login"),
    }
}

fn overload_json((attempts, overloaded): (u64, u64)) -> serde_json::Value {
    json!({"attempts": attempts, "overloaded": overloaded})
}

#[cfg(test)]
mod login_tests {
    use super::*;
    #[test]
    fn completion_before_code_delivery_never_regresses_or_blocks_next_login() {
        let logins = Logins::default();
        assert!(logins.start("first".into()));
        assert!(
            !logins.start("second".into()),
            "starting also occupies the active slot"
        );
        logins.transition(
            "first",
            Login::Error {
                message: "immediate failure".into(),
            },
        );
        logins.transition(
            "first",
            Login::Pending {
                url: "url".into(),
                code: "code".into(),
            },
        );
        assert!(matches!(logins.get("first"), Some(Login::Error { .. })));
        assert!(logins.start("second".into()));
        logins.transition(
            "first",
            Login::Done {
                account: "late".into(),
            },
        );
        assert!(matches!(logins.get("second"), Some(Login::Starting)));
        logins.transition(
            "second",
            Login::Pending {
                url: "url".into(),
                code: "code".into(),
            },
        );
        logins.transition(
            "second",
            Login::Done {
                account: "a".into(),
            },
        );
        for n in 0..20 {
            let id = n.to_string();
            assert!(logins.start(id.clone()));
            logins.transition(
                &id,
                Login::Done {
                    account: "a".into(),
                },
            );
        }
        assert!(logins.get("first").is_none());
    }
}

#[test]
fn limit_fractions_cap_squeeze_and_skip_open_limits() {
    let close = |got: Option<(f64, f64)>, want: (f64, f64)| {
        let (r, t) = got.unwrap();
        assert!(
            (r - want.0).abs() < 1e-12 && (t - want.1).abs() < 1e-12,
            "{got:?}"
        );
    };
    // The subscription has 20 points left, so 10 + 20 of a 50-point limit is reachable.
    close(
        limit_fractions(Some(50.0), Some(10.0), Some(80.0)),
        (0.2, 0.6),
    );
    // A lowered share leaves use above the limit.
    close(
        limit_fractions(Some(20.0), Some(30.0), Some(40.0)),
        (1.0, 1.0),
    );
    close(
        limit_fractions(Some(50.0), Some(0.0), Some(10.0)),
        (0.0, 1.0),
    );
    assert_eq!(limit_fractions(Some(0.0), Some(0.0), Some(10.0)), None);
    assert_eq!(limit_fractions(None, Some(5.0), Some(10.0)), None);
    assert_eq!(limit_fractions(Some(50.0), Some(5.0), None), None);
}

#[test]
fn pool_requires_capacity_for_unequal_shares() {
    let row = |used, capacity| KeyRow {
        account: "example",
        used: Some(used),
        budget: Some(50.0),
        current: Some(60.0),
        ratio: limit_fractions(Some(50.0), Some(used), Some(60.0)).map(|f| f.0),
        reachable: limit_fractions(Some(50.0), Some(used), Some(60.0)).map(|f| f.1),
        remaining_pct: Some(40.0),
        headroom_pct: None,
        baseline_used_pct: Some(0.0),
        spent: used >= 50.0,
        full: false,
        temp: false,
        available: used < 50.0,
        resets_at_ms: None,
        capacity,
    };
    let mut rows = [row(50.0, Some(100.0)), row(0.0, None)];
    let unknown = pool_share(&rows, true);
    assert_eq!(unknown["kind"], "unknown");
    assert_eq!(unknown["range"], json!([0.0, 1.0]));
    assert!(unknown["ratio"].is_null());
    rows[1].capacity = Some(300.0);
    let weighted = pool_share(&rows, true);
    assert_eq!(weighted["weighted"], true);
    assert_eq!(weighted["ratio"], 0.25);
    assert_eq!(weighted["reachable"], 0.85);
    rows[1] = row(49.99999, None);
    let near = pool_share(&rows, true);
    assert_eq!(near["self_exhausted"], false);
    assert!(near["ratio"].as_f64().is_some_and(|r| r < 1.0));
}

#[cfg(test)]
mod share_tests {
    use super::*;
    use ciallopa_core::CycleShareKeyUsage;

    /// A live cycle that started at `baseline` used, now at `current`, with per-user use.
    fn sub(baseline: f64, current: f64, used: &[(&str, f64)]) -> PoolAccount {
        PoolAccount {
            id: format!("acct-{baseline}-{current}"),
            cycle: Some(CycleShareSnapshot {
                window_minutes: 10080,
                resets_at_ms: 1_000,
                baseline_used_pct: baseline,
                current_used_pct: current,
                distributable_pct: (100.0 - baseline).max(0.0),
                unattributed_pct: 0.0,
                baseline_started_ms: 0,
                external: None,
                keys: used
                    .iter()
                    .map(|&(label, used_pct)| CycleShareKeyUsage {
                        label: label.into(),
                        weight_share: 0.0,
                        used_pct,
                        credits: 0.0,
                        external_credits: None,
                    })
                    .collect(),
            }),
            capacity: None,
            full: false,
            cooling: false,
        }
    }

    fn open() -> PoolAccount {
        PoolAccount {
            id: "open".into(),
            cycle: None,
            capacity: None,
            full: false,
            cooling: false,
        }
    }

    fn anchors(label: &str, saved: Option<u8>, pool: &[PoolAccount]) -> [Option<u64>; 4] {
        let v = share_anchors(label, saved, &pool.iter().collect::<Vec<_>>());
        ["unlock", "keep10", "keep5", "fill"].map(|k| v[k].as_u64())
    }

    #[test]
    fn single_subscription_anchors() {
        // Cycle started at 4% used (96 points distributable), 27% remaining now.
        let pool = [sub(
            4.0,
            73.0,
            &[("illya", 52.92), ("b", 16.0), ("admin", 0.0)],
        )];
        assert_eq!(
            anchors("illya", Some(50), &pool),
            [Some(56), Some(72), Some(78), Some(84)]
        );
        // Already at or above the unlock point.
        assert_eq!(
            anchors("b", Some(20), &pool),
            [None, Some(34), Some(39), Some(45)]
        );
        assert_eq!(
            anchors("admin", None, &pool),
            [None, Some(17), Some(22), Some(29)]
        );
        // The anchors stay unchanged while the saved share is exactly the unlock point.
        assert_eq!(anchors("illya", Some(56), &pool)[0], None);
        assert_eq!(anchors("illya", Some(55), &pool)[0], Some(56));
    }

    #[test]
    fn unlock_follows_the_router_limit_test() {
        // used == budget at 30% is exhausted (`used >= budget`), so 31 is the first open share.
        let pool = [sub(0.0, 50.0, &[("k", 30.0)])];
        assert_eq!(anchors("k", Some(30), &pool)[0], Some(31));
        assert_eq!(anchors("k", Some(31), &pool)[0], None);
    }

    #[test]
    fn keep_never_locks_the_user_out_and_needs_room() {
        // 10.5 points left: keeping 10 for others would need a limit at or below own use.
        let locked = [sub(0.0, 89.5, &[("k", 50.0)])];
        assert_eq!(anchors("k", Some(10), &locked)[1], None);
        // Remaining at or below N leaves nothing to keep.
        let thin = [sub(0.0, 95.0, &[])];
        assert_eq!(anchors("k", Some(1), &thin), [None, None, None, Some(5)]);
        let room = [sub(0.0, 88.0, &[])];
        assert_eq!(
            anchors("k", Some(1), &room),
            [None, Some(2), Some(7), Some(12)]
        );
    }

    #[test]
    fn equal_keeps_and_unreachable_fill_are_dropped() {
        // Own use above the whole subscription remaining: every share up to 100 keeps both
        // margins and none fills it.
        let pool = [sub(0.0, 50.0, &[("k", 60.0)])];
        assert_eq!(
            anchors("k", Some(50), &pool),
            [Some(61), Some(100), None, None]
        );
    }

    #[test]
    fn pool_anchors_combine_countable_subscriptions() {
        let mut short_full = sub(0.0, 20.0, &[("k", 5.0)]);
        short_full.full = true;
        short_full.cooling = true;
        let pool = [
            sub(0.0, 50.0, &[("k", 30.0)]),
            sub(0.0, 40.0, &[("k", 10.0)]),
            // A full long window and a subscription without a cycle are ignored.
            sub(0.0, 100.0, &[("k", 40.0)]),
            open(),
            // A full short window or a cooldown still counts.
            short_full,
        ];
        assert_eq!(
            anchors("k", Some(5), &pool),
            [Some(6), Some(60), Some(65), Some(85)]
        );
    }

    #[test]
    fn no_distributable_quota_has_no_anchors() {
        let pool = [sub(100.0, 90.0, &[]), open()];
        assert_eq!(anchors("k", Some(10), &pool), [None; 4]);
        assert_eq!(anchors("k", Some(10), &[]), [None; 4]);
    }

    #[test]
    fn headroom_is_own_limit_left_capped_by_the_subscription() {
        let pool = [sub(0.0, 90.0, &[("k", 30.0)]), open()];
        let key = |share| ApiKey {
            label: "k".into(),
            key: String::new(),
            key_digest: [0; 32],
            quota_share_percent: share,
            allowed_accounts: None,
        };
        let headroom = |share| {
            let v = key_status(&key(share), share, &pool);
            [0, 1].map(|i| v["accounts"][i]["headroom_pct"].as_f64())
        };
        // 20 points of limit left, but only 10 in the subscription.
        assert_eq!(headroom(Some(50)), [Some(10.0), None]);
        assert_eq!(headroom(Some(35)), [Some(5.0), None]);
        // Use above the limit floors at zero; unlimited has no limit to measure.
        assert_eq!(headroom(Some(20)), [Some(0.0), None]);
        assert_eq!(headroom(None), [None, None]);
        // A preview share changes the rows but not the anchors.
        let v = key_status(&key(Some(20)), Some(50), &pool);
        assert_eq!(v["quota_share_percent"], 50);
        assert_eq!(v["share_anchors"]["unlock"], 31);
    }

    #[test]
    fn pool_summary_ranges_and_share_total() {
        let pool = [sub(0.0, 73.0, &[]), open(), sub(10.0, 40.0, &[])];
        let all = |shares: &[Option<u8>]| -> Vec<(Option<u8>, Allow)> {
            shares.iter().map(|s| (*s, None)).collect()
        };
        let p = pool_summary(&pool, &all(&[Some(60), None, Some(40)]));
        assert_eq!(p["n"], 3);
        assert_eq!(p["live"], 2);
        assert_eq!(p["remaining_pct"], json!([27.0, 60.0]));
        assert_eq!(p["resets_at_ms"], 1_000);
        assert_eq!(p["accounts"].as_array().unwrap().len(), 2);
        assert_eq!(p["accounts"][1]["remaining_pct"], 60.0);
        // Unrestricted keys commit their shares on every subscription.
        assert_eq!(p["share_total"], 100);
        assert_eq!(p["oversold"], false);
        assert_eq!(p["oversold_accounts"], json!([]));
        let over = pool_summary(&pool, &all(&[Some(60), None, Some(41)]));
        assert_eq!(over["share_total"], 101);
        assert_eq!(over["oversold"], true);
        assert_eq!(over["oversold_accounts"].as_array().unwrap().len(), 3);
        let none = pool_summary(&[open()], &all(&[None]));
        assert_eq!(none["live"], 0);
        assert!(none["remaining_pct"].is_null() && none["resets_at_ms"].is_null());
        assert_eq!(none["share_total"], 0);
        // An empty pool commits nothing, whatever the shares.
        let empty: [PoolAccount; 0] = [];
        assert_eq!(
            pool_summary(&empty, &all(&[Some(90), Some(90)]))["share_total"],
            0
        );
    }

    #[test]
    fn oversold_is_per_subscription_and_follows_allowlists() {
        let pool = [open(), sub(0.0, 50.0, &[])];
        let (a, b) = (pool[0].id.clone(), pool[1].id.clone());
        let keys = [
            (Some(60), Some(vec![a.clone()])),
            (Some(60), Some(vec![b.clone()])),
            (None, None),
            (Some(30), Some(vec!["ghost".to_string()])),
        ];
        let p = pool_summary(&pool, &keys);
        assert_eq!(p["share_total"], 60);
        assert_eq!(p["oversold"], false);
        let keys = [
            (Some(60), Some(vec![a.clone()])),
            (Some(50), None),
            (Some(10), Some(vec![b.clone()])),
        ];
        let p = pool_summary(&pool, &keys);
        assert_eq!(p["share_total"], 110);
        assert_eq!(p["oversold"], true);
        assert_eq!(
            p["oversold_accounts"],
            json!([{"account": a, "share_total": 110}])
        );
    }
}
