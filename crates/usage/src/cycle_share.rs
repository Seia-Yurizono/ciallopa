//! Restart checkpoints for key quota shares, using the existing usage tables.
use crate::{
    credits::credits_or_weighted, prices::Usage, problem, QuotaObs, Recorder, Tier, UsageError,
};
use ciallopa_core::{
    AccountId, CycleShareBaseline, CycleShareHydration, QuotaSnapshot, QuotaWindow, Router,
};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const BASELINES_KEY: &str = "cycle_share_baselines_v1";
type Baselines = BTreeMap<AccountId, CycleShareBaseline>;
type Aliaser = Arc<OnceLock<Arc<ciallopa_core::Aliaser>>>;

pub(crate) struct Source {
    router: Arc<dyn Router>,
    aliaser: Aliaser,
}

impl Source {
    pub(crate) fn persist(&self, conn: &Connection, saved: &mut Option<Baselines>) {
        let mut baselines = self.router.cycle_share_baselines();
        if let Some(aliaser) = self.aliaser.get() {
            baselines = baselines
                .into_iter()
                .map(|(id, b)| (aliaser.alias(&id), b))
                .collect();
        }
        if saved.as_ref() == Some(&baselines) {
            return;
        }
        let result = serde_json::to_string(&baselines)
            .map_err(UsageError::from)
            .and_then(|value| crate::reset::write_kv(conn, BASELINES_KEY, &value));
        match result {
            Ok(()) => *saved = Some(baselines),
            Err(error) => tracing::warn!(%error, "cycle share checkpoint write failed"),
        }
    }
}

impl Recorder {
    /// Read a restart checkpoint for the configured accounts. With no checkpoint the
    /// router starts empty and anchors each baseline on its first live observation.
    pub async fn load_cycle_shares(
        &self,
        accounts: impl IntoIterator<Item = AccountId>,
    ) -> Result<Vec<(AccountId, CycleShareHydration)>, UsageError> {
        let accounts: Vec<_> = accounts
            .into_iter()
            .map(|id| (self.alias_account(&id), id))
            .collect();
        self.read(move |c| {
            let Some(raw) = c
                .query_row("SELECT v FROM kv WHERE k=?1", [BASELINES_KEY], |r| {
                    r.get::<_, String>(0)
                })
                .optional()?
            else {
                tracing::debug!("cycle share checkpoint missing; awaiting live quota");
                return Ok(vec![]);
            };
            let mut baselines: Baselines = serde_json::from_str(&raw)?;
            let preds = problem::Preds::new(c)?;
            let now = crate::now_ms();
            let mut result = Vec::new();
            for (alias, id) in accounts {
                let Some(baseline) = baselines.remove(&alias) else {
                    continue;
                };
                if baseline.baseline_started_ms <= 0
                    || baseline.baseline_started_ms > now
                    || !(0.0..=100.0).contains(&baseline.baseline_used_pct)
                    || (!baseline.fresh_reset && baseline.window_minutes <= 1440)
                {
                    tracing::warn!(account = %alias, "invalid cycle share baseline; awaiting live quota");
                    continue;
                }
                let (quota, key_weights) = match crate::filter::label_id(c, &alias)? {
                    Some(account) => {
                        // A checkpoint awaiting refresh records the reset itself, so a
                        // snapshot from the previous cycle cannot revive it on restart.
                        let quota = if baseline.fresh_reset {
                            None
                        } else {
                            latest_quota(c, account, baseline.baseline_started_ms, now)?
                        };
                        let key_weights = if baseline.fresh_reset || baseline.resets_at_ms > now {
                            request_weights(c, &preds, account, baseline.baseline_started_ms)?
                        } else {
                            BTreeMap::new()
                        };
                        (quota, key_weights)
                    }
                    None => (None, BTreeMap::new()),
                };
                result.push((
                    id,
                    CycleShareHydration {
                        baseline,
                        quota,
                        key_weights,
                    },
                ));
            }
            Ok(result)
        })
        .await
    }

    /// Let the usage writer checkpoint the router at its periodic tick, explicit flush
    /// and shutdown. The only connection writing this checkpoint is the usage writer.
    pub fn track_cycle_share_baselines(&self, router: Arc<dyn Router>) {
        let _ = self.cycle_share.set(Source {
            router,
            aliaser: self.aliaser.clone(),
        });
    }
}

fn unix_time(value: i64, unit: fn(u64) -> Duration) -> Option<SystemTime> {
    UNIX_EPOCH.checked_add(unit(value.try_into().ok()?))
}

impl QuotaObs {
    /// Convert a persisted or manually queried observation into the router's quota type.
    pub fn routing_snapshot(&self) -> QuotaSnapshot {
        let window = |pct: Option<f64>, reset: Option<i64>, minutes: Option<i64>| {
            pct.map(|used_percent| QuotaWindow {
                used_percent,
                window_minutes: minutes.and_then(|m| m.try_into().ok()),
                resets_at: reset.and_then(|s| unix_time(s, Duration::from_secs)),
            })
        };
        QuotaSnapshot {
            plan: self.plan.clone(),
            primary: window(self.p_pct, self.p_reset, self.p_window_min),
            secondary: window(self.s_pct, self.s_reset, self.s_window_min),
        }
    }
}

/// A quota_obs row from a request uses its ingress id. Use the observed final
/// upstream send when available, or the first send for turns without HTTP headers.
/// Management observations reserve a quota_obs id at the start of their query.
fn sent_ms(id: &str) -> String {
    format!(
        "(({id} >> {}) + coalesce(max(0, o.headers_at_ms - o.send_to_headers_ms), o.prep_ms, 0))",
        crate::SEQ_BITS
    )
}

fn latest_quota(
    c: &Connection,
    account: i64,
    since_ms: i64,
    now_ms: i64,
) -> rusqlite::Result<Option<(QuotaSnapshot, SystemTime)>> {
    let sql = format!(
        "SELECT plan.name, q.p_pct, q.p_reset, q.p_win, q.s_pct, q.s_reset, q.s_win, {} AS sent_ms
         FROM quota_obs q
         LEFT JOIN labels plan ON plan.id=q.plan
         LEFT JOIN request_obs o ON o.id=q.id
         WHERE q.account=?1 AND sent_ms>=?2
         ORDER BY sent_ms DESC, q.id DESC",
        sent_ms("q.id")
    );
    let mut stmt = c.prepare_cached(&sql)?;
    let mut rows = stmt.query(params![account, since_ms])?;
    let mut plan_only: Option<String> = None;
    while let Some(r) = rows.next()? {
        let mut quota = QuotaObs {
            plan: r.get(0)?,
            p_pct: r.get(1)?,
            p_reset: r.get(2)?,
            p_window_min: r.get(3)?,
            s_pct: r.get(4)?,
            s_reset: r.get(5)?,
            s_window_min: r.get(6)?,
            ..Default::default()
        }
        .routing_snapshot();
        // A plan-only observation preserves windows only within the same plan.
        // Stop at the first window row even if it has already expired.
        if let Some(plan) = &plan_only {
            if !quota
                .plan
                .as_ref()
                .is_some_and(|p| p.trim().eq_ignore_ascii_case(plan.trim()))
            {
                return Ok(None);
            }
        }
        if quota.primary.is_none() && quota.secondary.is_none() && quota.plan.is_some() {
            plan_only = quota.plan;
            continue;
        }
        let now = unix_time(now_ms, Duration::from_millis).unwrap_or(UNIX_EPOCH);
        let live = |w: &QuotaWindow| w.resets_at.is_some_and(|t| t > now);
        quota.primary = quota.primary.filter(live);
        quota.secondary = quota.secondary.filter(live);
        return Ok(unix_time(r.get(7)?, Duration::from_millis)
            .filter(|_| quota.primary.is_some() || quota.secondary.is_some())
            .map(|at| (quota, at)));
    }
    Ok(None)
}

fn request_weights(
    c: &Connection,
    preds: &problem::Preds,
    account: i64,
    since_ms: i64,
) -> rusqlite::Result<BTreeMap<String, f64>> {
    let sql = format!(
        "SELECT key.name, coalesce(nullif(resp.name,''), model.name),
                coalesce(nullif(tier.name,'auto'), req_tier.name),
                coalesce(r.in_tok,0), coalesce(r.cached_tok,0),
                coalesce(r.cw_tok,0), coalesce(r.out_tok,0)
         FROM requests r
         LEFT JOIN request_obs o ON o.id=r.id
         JOIN labels key ON key.id=r.key
         LEFT JOIN labels resp ON resp.id=r.resp_model
         LEFT JOIN labels model ON model.id=r.model
         LEFT JOIN labels tier ON tier.id=r.tier
         LEFT JOIN labels req_tier ON req_tier.id=r.req_tier
         WHERE r.account=?1 AND {}>=?2 AND {}
           AND (r.in_tok IS NOT NULL OR r.out_tok IS NOT NULL)",
        sent_ms("r.id"),
        preds.outcome(problem::Outcome::Completed),
    );
    let mut st = c.prepare_cached(&sql)?;
    let mut rows = st.query(params![account, since_ms])?;
    let mut weights = BTreeMap::new();
    while let Some(r) = rows.next()? {
        let model: Option<String> = r.get(1)?;
        let tier: Option<String> = r.get(2)?;
        let usage = Usage {
            input: r.get(3)?,
            cached: r.get(4)?,
            cache_write: r.get(5)?,
            output: r.get(6)?,
        };
        let weight = credits_or_weighted(
            model.as_deref(),
            Tier::from_service_tier(tier.as_deref()),
            usage,
        );
        *weights.entry(r.get(0)?).or_default() += weight;
    }
    Ok(weights)
}
