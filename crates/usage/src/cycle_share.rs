//! Restart checkpoints for key quota shares, using the existing usage tables.
use crate::{credits::CreditSnapshot, prices::Usage, QuotaObs, Recorder, Tier, UsageError};
use ciallopa_core::{
    AccountId, CycleShareCheckpoint, CycleShareEvent, CycleShareHydration, QuotaSnapshot,
    QuotaWindow, Router,
};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const CHECKPOINTS_KEY: &str = "cycle_share_state_v2";
const LEGACY_BASELINES_KEY: &str = "cycle_share_baselines_v1";
type Checkpoints = BTreeMap<AccountId, CycleShareCheckpoint>;

pub(crate) struct Source {
    pub(crate) router: Arc<dyn Router>,
}

impl Source {
    pub(crate) fn persist(
        &self,
        conn: &Connection,
        saved: Option<&(u64, Checkpoints)>,
    ) -> Result<Option<(u64, Checkpoints)>, UsageError> {
        // Zero is the Router default for implementations without change tracking.
        let generation = self.router.cycle_share_generation();
        if generation != 0 && saved.is_some_and(|s| s.0 == generation) {
            return Ok(None);
        }
        let checkpoints = self.router.cycle_share_baselines();
        if saved.is_some_and(|s| s.1 == checkpoints) {
            return Ok(Some((generation, checkpoints)));
        }
        crate::reset::write_kv(conn, CHECKPOINTS_KEY, &serde_json::to_string(&checkpoints)?)?;
        Ok(Some((generation, checkpoints)))
    }

    pub(crate) fn flush(
        &self,
        conn: &Connection,
        saved: &mut Option<(u64, Checkpoints)>,
    ) -> Result<(), UsageError> {
        let changed = self.persist(conn, saved.as_ref()).inspect_err(|error| {
            tracing::warn!(%error, "cycle share checkpoint write failed");
        })?;
        if let Some(checkpoints) = changed {
            *saved = Some(checkpoints);
        }
        Ok(())
    }
}

// A v25 process may already have written the raw ID. Preserve the shared label
// dictionary for other dimensions, but consolidate every account reference.
fn merge_account(c: &Connection, old: i64, raw: i64) -> rusqlite::Result<()> {
    for table in [
        "requests",
        "quota_obs",
        "quota_reset_events",
        "quota_cycle_estimates",
    ] {
        c.execute(
            &format!("UPDATE {table} SET account=?1 WHERE account=?2"),
            [raw, old],
        )?;
    }
    c.execute(
        "UPDATE requests SET first_account=?1 WHERE first_account=?2",
        [raw, old],
    )?;
    c.execute("INSERT INTO cycle_revision SELECT ?1,last_id,generation FROM cycle_revision WHERE account=?2
                ON CONFLICT(account) DO UPDATE SET last_id=max(last_id,excluded.last_id),generation=generation+1",
        [raw, old])?;
    c.execute("DELETE FROM cycle_revision WHERE account=?", [old])?;
    Ok(())
}

impl Recorder {
    /// Startup only, before hydration or traffic. This separate connection changes
    /// data_version, so WriterState::refresh drops cached labels and quota on its next batch.
    pub fn unalias_legacy_accounts(&self, aliases: &[(String, &str)]) -> Result<(), UsageError> {
        let mut conn = crate::schema::open_write(self.path())?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut merged = false;
        for (alias, raw) in aliases {
            if let Some(old) = crate::filter::label_id(&tx, alias)? {
                if let Some(id) = crate::filter::label_id(&tx, raw)? {
                    merge_account(&tx, old, id)?;
                    merged = true;
                } else {
                    tx.execute("UPDATE labels SET name=?1 WHERE id=?2", params![raw, old])?;
                }
            }
            tx.execute(
                "UPDATE reset_consume SET account=?1 WHERE account=?2",
                params![raw, alias],
            )?;
        }
        if merged {
            // Two accounts can now share an hourly primary key. Recompute once from raw rows.
            tx.execute_batch(
                "DELETE FROM hourly_rollup; DELETE FROM hourly_scope; DELETE FROM hourly_send;",
            )?;
            crate::rollup::rebuild(&tx, 0, i64::MAX, false)?;
        }
        for key in [CHECKPOINTS_KEY, LEGACY_BASELINES_KEY] {
            let Some(json) = tx
                .query_row("SELECT v FROM kv WHERE k=?", [key], |r| {
                    r.get::<_, String>(0)
                })
                .optional()?
            else {
                continue;
            };
            let mut map: BTreeMap<String, serde_json::Value> = serde_json::from_str(&json)?;
            for (alias, raw) in aliases {
                if let Some(entry) = map.remove(alias) {
                    // An existing raw checkpoint was written by a newer server.
                    map.entry((*raw).to_owned()).or_insert(entry);
                }
            }
            crate::reset::write_kv(&tx, key, &serde_json::to_string(&map)?)?;
        }
        tx.execute("DELETE FROM kv WHERE k='alias_key'", [])?;
        tx.commit()?;
        Ok(())
    }

    /// Restore live quota even when the account never opened a long cycle.
    pub async fn load_cycle_shares(
        &self,
        accounts: impl IntoIterator<Item = AccountId>,
    ) -> Result<Vec<(AccountId, CycleShareHydration)>, UsageError> {
        let accounts: Vec<_> = accounts.into_iter().collect();
        self.read(move |c| {
            let raw = c
                .query_row(
                    "SELECT v FROM kv WHERE k IN (?1, ?2) ORDER BY (k=?1) DESC LIMIT 1",
                    [CHECKPOINTS_KEY, LEGACY_BASELINES_KEY],
                    |r| r.get::<_, String>(0),
                )
                .optional()?;
            let mut checkpoints: Checkpoints = raw.as_deref().map(serde_json::from_str).transpose()?.unwrap_or_default();
            let mut rates=CreditSnapshot::new();
            let now = crate::now_ms();
            let mut result = Vec::new();
            for id in accounts {
                let account = crate::filter::label_id(c, &id)?;
                let Some(mut baseline) = checkpoints.remove(&id) else {
                    let Some(account) = account else { continue };
                    let start = c.query_row(
                        "SELECT coalesce(max(finished_ms), 0) FROM reset_consume
                         WHERE account=?1 AND status='done' AND code='reset'",
                        [&id], |r| r.get(0),
                    )?;
                    if let Some((quota, at)) = latest_quota(c, account, start, now, now)? {
                        if quota.primary.is_some() || quota.secondary.is_some() {
                            result.push((id, CycleShareHydration {
                                quota: Some((quota, at)),
                                ..Default::default()
                            }));
                        }
                    }
                    continue;
                };
                if baseline.baseline_started_ms <= 0
                    || baseline.baseline_started_ms > now
                    || !(0.0..=100.0).contains(&baseline.baseline_used_pct)
                    || (!baseline.fresh_reset && !ciallopa_core::is_long_window(Some(baseline.window_minutes.into())))
                {
                    tracing::warn!(account = %ciallopa_core::a(&id), "invalid cycle share baseline; awaiting live quota");
                    continue;
                }
                baseline.discard_unbound_pending();
                let cursor = baseline.checkpoint_at_ms.or(baseline.settled_at_ms);
                let start = baseline.baseline_started_ms;
                if !baseline.key_credits_complete {
                    baseline.key_credits.clear();
                }
                let mut quota = None;
                let mut events = Vec::new();
                if let Some(account) = account {
                    if let Some(cursor) = cursor {
                        quota = latest_quota(c, account, start, cursor, now)?;
                    }
                    events.extend(
                        quota_rows(c, account, cursor.unwrap_or(start - 1), i64::MAX)?
                            .into_iter()
                            .map(|(quota, at, attempt_id)| CycleShareEvent::Quota { quota, at, attempt_id }),
                    );
                    events.extend(usage_events(c, &mut rates, account, cursor, &mut baseline)?);
                    // Stable ordering keeps quota before usage within the same millisecond,
                    // and preserves each query's row-id order for equal timestamps.
                    events.sort_by_key(|event| match event {
                        CycleShareEvent::Quota { at, .. } => *at,
                        CycleShareEvent::Usage { sent_at, .. } => *sent_at,
                    });
                }
                baseline.key_credits_complete = true;
                result.push((
                    id,
                    CycleShareHydration {
                        baseline,
                        quota,
                        events,
                        ..Default::default()
                    },
                ));
            }
            Ok(result)
        })
        .await
    }

    /// Checkpoint the router with usage batches and on periodic, flush and shutdown ticks.
    pub fn track_cycle_share_baselines(&self, router: Arc<dyn Router>) {
        let _ = self.cycle_share.set(Source { router });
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

/// Legacy request-linked rows estimate send time from ingress and request_obs.
/// Standalone quota rows have no request_obs and fall back to the time in their id.
pub(crate) fn sent_ms(row: &str) -> String {
    format!(
        "coalesce({row}.attempt_at_ms, ({row}.id >> {}) +
         coalesce(max(0, o.headers_at_ms - o.send_to_headers_ms), o.prep_ms, 0))",
        crate::SEQ_BITS
    )
}

/// Writer equivalent of sent_ms("r"), before request_obs has been inserted.
pub(crate) fn request_sent_ms(row: &crate::Record) -> i64 {
    row.attempt_at_ms.unwrap_or_else(|| {
        let delay = row.obs.as_deref().and_then(|o| {
            o.headers_at_ms
                .zip(o.send_to_headers_ms)
                .map(|(headers, elapsed)| headers.saturating_sub(elapsed))
                .or(o.prep_ms)
        });
        row.ts_ms() + i64::from(delay.unwrap_or_default())
    })
}

type QuotaRow = (QuotaSnapshot, SystemTime, Option<i64>);

fn quota_rows(
    c: &Connection,
    account: i64,
    after_ms: i64,
    through_ms: i64,
) -> rusqlite::Result<Vec<QuotaRow>> {
    let sql = format!(
        "SELECT plan.name, q.p_pct, q.p_reset, q.p_win, q.s_pct, q.s_reset, q.s_win, {} AS sent_ms,
                CASE WHEN ep.name=?4 THEN NULL ELSE r.id END
         FROM quota_obs q
         LEFT JOIN labels plan ON plan.id=q.plan
         LEFT JOIN request_obs o ON o.id=q.id
         LEFT JOIN requests r ON r.id=q.id AND r.outcome=0
         LEFT JOIN labels ep ON ep.id=r.endpoint
         WHERE q.account=?1 AND sent_ms>?2 AND sent_ms<=?3
         ORDER BY sent_ms, q.id",
        sent_ms("q")
    );
    let mut stmt = c.prepare_cached(&sql)?;
    let mut rows = stmt.query(params![
        account,
        after_ms,
        through_ms,
        crate::PREWARM_ENDPOINT
    ])?;
    let mut observations = Vec::new();
    while let Some(r) = rows.next()? {
        let Some(at) = unix_time(r.get(7)?, Duration::from_millis) else {
            continue;
        };
        let quota = QuotaObs {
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
        observations.push((quota, at, r.get(8)?));
    }
    Ok(observations)
}

fn latest_quota(
    c: &Connection,
    account: i64,
    since_ms: i64,
    through_ms: i64,
    now_ms: i64,
) -> rusqlite::Result<Option<(QuotaSnapshot, SystemTime)>> {
    let mut quota = QuotaSnapshot::default();
    let mut last = None;
    for (mut newer, at, _) in quota_rows(c, account, since_ms - 1, through_ms)? {
        newer.plan = newer.plan.filter(|p| !p.trim().is_empty());
        if quota
            .plan
            .as_ref()
            .zip(newer.plan.as_ref())
            .is_some_and(|(a, b)| !a.trim().eq_ignore_ascii_case(b.trim()))
        {
            quota = QuotaSnapshot::default();
        }
        // Merge at observation time so that a superseded window cannot come back
        // after its replacement expires. Drop expired windows from the result at startup.
        quota.merge_same_plan(newer, at);
        last = Some(at);
    }
    let now = unix_time(now_ms, Duration::from_millis).unwrap_or(UNIX_EPOCH);
    quota.merge_same_plan(QuotaSnapshot::default(), now);
    Ok(last.map(|at| (quota, at)))
}

fn usage_sql() -> String {
    format!(
        "SELECT key.name, coalesce(nullif(resp.name,''), model.name),
                coalesce(nullif(tier.name COLLATE NOCASE,'auto'), req_tier.name),
                coalesce(r.in_tok,0), coalesce(r.cached_tok,0),
                coalesce(r.cw_tok,0), coalesce(r.out_tok,0), {} AS sent_ms, r.id, r.img_in,r.img_cached,r.img_out,r.img_state
         FROM requests r
         LEFT JOIN request_obs o ON o.id=r.id
         JOIN labels key ON key.id=r.key
         LEFT JOIN labels resp ON resp.id=r.resp_model
         LEFT JOIN labels model ON model.id=r.model
         LEFT JOIN labels tier ON tier.id=r.tier
         LEFT JOIN labels req_tier ON req_tier.id=r.req_tier
         WHERE r.account=?1 AND r.id>=?3 AND sent_ms>=?2 AND r.outcome=0
           AND (r.in_tok IS NOT NULL OR r.out_tok IS NOT NULL)
         ORDER BY sent_ms, r.id",
        sent_ms("r"),
    )
}

fn usage_events(
    c: &Connection,
    rates: &mut CreditSnapshot,
    account: i64,
    cursor: Option<i64>,
    baseline: &mut CycleShareCheckpoint,
) -> rusqlite::Result<Vec<CycleShareEvent>> {
    // Scan the prefix only on upgrade. Use the same completed rows and rates as replay.
    let since_ms = if baseline.key_credits_complete {
        cursor.unwrap_or(baseline.baseline_started_ms)
    } else {
        baseline.baseline_started_ms
    };
    let mut legacy = baseline
        .checkpoint_usage_count
        .saturating_sub(baseline.checkpoint_usage_ids.len());
    // Ingress can precede the send by hours (preparation, redial and retries).
    // Only skip whole ingress hours whose latest send is before the cursor.
    let earliest: Option<i64> = c
        .prepare_cached(
            "SELECT min(hour_ms) FROM hourly_send WHERE account=?1 AND max_sent_ms>=?2",
        )?
        .query_row(params![account, since_ms], |r| r.get(0))?;
    let Some(hour) = earliest else {
        return Ok(Vec::new());
    };
    let mut st = c.prepare_cached(&usage_sql())?;
    let mut rows = st.query(params![account, since_ms, hour << crate::SEQ_BITS])?;
    let mut events = Vec::new();
    while let Some(r) = rows.next()? {
        let sent_ms = r.get(7)?;
        let id = r.get(8)?;
        let model: Option<String> = r.get(1)?;
        let tier: Option<String> = r.get(2)?;
        let usage = Usage {
            input: r.get(3)?,
            cached: r.get(4)?,
            cache_write: r.get(5)?,
            output: r.get(6)?,
        };
        let (weight, priced) = rates.attribution(
            model.as_deref(),
            Tier::from_service_tier(tier.as_deref()),
            usage,
            Some(crate::ImageUsage::read(r, 9)?),
        );
        if weight <= 0.0 || !weight.is_finite() {
            continue;
        }
        let Some(sent_at) = unix_time(sent_ms, Duration::from_millis) else {
            continue;
        };
        let at_cursor = cursor == Some(sent_ms);
        let skip = cursor.is_some_and(|at| sent_ms < at)
            || (at_cursor && baseline.checkpoint_usage_ids.contains(&id));
        if !baseline.key_credits_complete && (skip || (at_cursor && legacy > 0)) {
            *baseline.key_credits.entry(r.get(0)?).or_default() += weight;
            // The router still needs the count-only rows to skip them during replay.
            if !skip {
                legacy -= 1;
            }
        }
        if !skip {
            events.push(CycleShareEvent::Usage {
                request_id: Some(id),
                label: r.get(0)?,
                weight,
                priced,
                sent_at,
            });
        }
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::{Observation, Record, Transport, SEQ_BITS};
    use ciallopa_core::{Account, Outcome, RouteError, RouteRequest, Selection};

    const ACCOUNT: &str = "quota-account";

    async fn load(r: &Recorder) -> CycleShareHydration {
        r.load_cycle_shares([ACCOUNT.into()])
            .await
            .unwrap()
            .pop()
            .unwrap()
            .1
    }

    fn time(ms: i64) -> SystemTime {
        unix_time(ms, Duration::from_millis).unwrap()
    }

    fn week(pct: f64, start: i64) -> QuotaObs {
        QuotaObs {
            plan: Some("pro".into()),
            p_pct: Some(pct),
            p_reset: Some(start / 1000 + 604_800),
            p_window_min: Some(10080),
            ..Default::default()
        }
    }

    fn completion(id: i64, label: &str, at: i64) -> Record {
        let mut row = Record::new(id, Transport::Sse, "responses");
        row.attempt_at_ms = Some(at);
        row.account = Some(ACCOUNT.into());
        row.key = Some(label.into());
        row.model = Some("gpt-6.2-sol".into());
        row.input_tokens = Some(1_000_000);
        row.status = 200;
        row
    }

    fn assert_usage(event: &CycleShareEvent, key: &str, expected_weight: f64, ms: i64) {
        assert!(
            matches!(
                event,
                CycleShareEvent::Usage { label, weight, sent_at, .. }
                    if label == key && *weight == expected_weight && *sent_at == time(ms)
            ),
            "{event:?}"
        );
    }

    fn assert_quota(event: &CycleShareEvent, pct: f64, ms: i64) {
        assert!(
            matches!(
                event,
                CycleShareEvent::Quota { quota, at, .. }
                    if quota.primary.as_ref().is_some_and(|w| w.used_percent == pct) && *at == time(ms)
            ),
            "{event:?}"
        );
    }

    #[tokio::test]
    async fn replay_binds_only_request_quota_and_preserves_credit_pricing() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::tests::cfg(dir.path());
        let r = Recorder::open(&config).unwrap();
        let at = crate::now_ms() - 5000;
        let checkpoint = serde_json::json!({ ACCOUNT: {
            "window_minutes": 10080, "resets_at_ms": at + 604_800_000,
            "baseline_started_ms": at, "baseline_used_pct": 0., "fresh_reset": false,
            "high_water_pct": 3., "pending_pct": 2., "settled_pct": {"old": 1.},
            "checkpoint_at_ms": at, "key_credits_complete": true
        }});
        r.kv_set(CHECKPOINTS_KEY, &checkpoint.to_string()).unwrap();
        assert!(r.observe_quota_with_id_at(
            r.ids.next_at(at + 1),
            ACCOUNT,
            "manual",
            week(4., at),
            Some(at + 1)
        ));
        let mut warm = completion(r.ids.next_at(at + 2), "warm", at + 2);
        warm.transport = Transport::Ws;
        warm.endpoint = crate::PREWARM_ENDPOINT;
        warm.quota = Some(week(5., at));
        assert!(r.record(warm));
        let id = r.ids.next_at(at + 3);
        let mut billable = completion(id, "key", at + 3);
        billable.quota = Some(week(6., at));
        assert!(r.record(billable));
        let mut unknown = completion(r.ids.next_at(at + 4), "unknown", at + 4);
        unknown.model = Some("no-credits".into());
        assert!(r.record(unknown));
        let mut refused = completion(r.ids.next_at(at + 5), "refused", at + 5);
        refused.status = 401;
        refused.input_tokens = None;
        refused.quota = Some(week(7., at));
        assert!(r.record(refused));
        r.shutdown();
        let r = Recorder::open(&config).unwrap();
        let data = load(&r).await;
        assert!(
            matches!(data.events.as_slice(), [
                CycleShareEvent::Quota { attempt_id: None, .. },
                CycleShareEvent::Quota { attempt_id: None, .. },
                CycleShareEvent::Quota { attempt_id: Some(q), .. },
                CycleShareEvent::Usage { request_id: Some(u), priced: true, .. },
                CycleShareEvent::Usage { priced: false, .. },
                CycleShareEvent::Quota { attempt_id: None, .. },
            ] if *q == id && *u == id),
            "{:?}",
            data.events
        );
        assert_eq!(data.baseline.pending_pct, 0.);
        assert_eq!(data.baseline.settled_pct["old"], 1.);
        assert_eq!(data.baseline.checkpoint_at_ms, Some(at));
        assert!(data.baseline.iw_all_priced);
        r.shutdown();
    }

    #[test]
    fn usage_replay_seeks_the_account_and_ingress_rowid() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(crate::schema::LATEST).unwrap();
        let mut plan = c
            .prepare(&format!("EXPLAIN QUERY PLAN {}", usage_sql()))
            .unwrap();
        let rows = plan
            .query_map([1, 0, 0], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(
            rows.iter()
                .any(|r| r.contains("requests_account (account=? AND rowid>?)")),
            "{rows:?}"
        );
    }

    #[test]
    fn latest_quota_keeps_the_live_long_window() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(crate::schema::LATEST).unwrap();
        c.execute_batch("INSERT INTO labels VALUES (1, 'account'), (2, 'pro');")
            .unwrap();
        for (sent, pct, reset, minutes) in [(1000, 60.0, 100, 10080), (1001, 100.0, 10, 300)] {
            c.execute(
                "INSERT INTO quota_obs(id, account, plan, p_pct, p_reset, p_win)
                 VALUES (?1, 1, 2, ?2, ?3, ?4)",
                params![sent << crate::SEQ_BITS, pct, reset, minutes],
            )
            .unwrap();
        }

        let latest = |now| latest_quota(&c, 1, 1000, 2000, now).unwrap().unwrap().0;
        let quota = latest(2000);
        assert_eq!(quota.primary.unwrap().used_percent, 100.0);
        assert_eq!(quota.secondary.unwrap().used_percent, 60.0);
        let quota = latest(10_000);
        assert!(quota.primary.is_none());
        assert_eq!(quota.secondary.unwrap().used_percent, 60.0);

        // Even a plan-only change and subsequent return create a boundary.
        c.execute("INSERT INTO labels VALUES (3, 'free')", [])
            .unwrap();
        for (sent, plan) in [(1002, 3), (1003, 2)] {
            c.execute(
                "INSERT INTO quota_obs (id, account, plan) VALUES (?1, 1, ?2)",
                params![sent << SEQ_BITS, plan],
            )
            .unwrap();
        }
        assert_eq!(
            latest(2000),
            QuotaSnapshot {
                plan: Some("pro".into()),
                ..Default::default()
            }
        );
    }

    #[tokio::test]
    async fn checkpoint_replays_legacy_and_exact_milliseconds_from_v1_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::tests::cfg(dir.path());
        let start = crate::now_ms() - 5000;
        let legacy_id = (start - 12) << SEQ_BITS;
        let legacy_quota_id = (start + 2) << SEQ_BITS;
        let exact_id = (start - 50) << SEQ_BITS;
        let exact_quota_id = (start - 49) << SEQ_BITS;
        let reset = week(0.0, start).p_reset.unwrap();
        {
            let c = crate::schema::open_and_migrate(&config.path).unwrap();
            c.execute_batch(
                "INSERT INTO labels VALUES (1, 'quota-account'), (2, 'legacy'),
                                           (3, 'interrupted'), (4, 'pro');",
            )
            .unwrap();
            c.execute(
                "INSERT INTO requests (id, account, key, status, transport, retries, switches,
                                       duration_ms, in_tok, incomplete)
                 VALUES (?1, 1, 2, 200, 1, 0, 0, 30, 1000000, 3)",
                [legacy_id],
            )
            .unwrap();
            c.execute(
                "INSERT INTO request_obs (id, headers_at_ms, send_to_headers_ms, prep_ms)
                 VALUES (?1, 15, 3, 2)",
                [legacy_id],
            )
            .unwrap();
            for (id, pct) in [(legacy_id, 0.0), (legacy_quota_id, 30.0)] {
                c.execute(
                    "INSERT INTO quota_obs (id, account, plan, p_pct, p_reset, p_win)
                     VALUES (?1, 1, 4, ?2, ?3, 10080)",
                    params![id, pct, reset],
                )
                .unwrap();
            }
        }
        let recorder = Recorder::open(&config).unwrap();
        // A v0.8.0 checkpoint has no ledger or replay cursor.
        recorder
            .kv_set(
                LEGACY_BASELINES_KEY,
                &serde_json::json!({ ACCOUNT: {
                "window_minutes": 10080,
                "resets_at_ms": reset * 1000,
                "baseline_used_pct": 0.0,
                "baseline_started_ms": start,
                "fresh_reset": false
            } })
                .to_string(),
            )
            .unwrap();
        let mut exact = completion(exact_id, "exact", start + 1);
        exact.quota = Some(week(20.0, start));
        exact.obs = Some(Box::new(Observation {
            prep_ms: Some(3),
            ..Default::default()
        }));
        assert!(recorder.record(exact));
        assert!(recorder.observe_quota_with_id_at(
            exact_quota_id,
            ACCOUNT,
            "manual",
            week(40.0, start),
            Some(start + 3),
        ));
        recorder.shutdown();

        let recorder = Recorder::open(&config).unwrap();
        let hydration = load(&recorder).await;
        assert_eq!(hydration.baseline.checkpoint_at_ms, None);
        assert!(hydration.quota.is_none());
        assert!(hydration.key_weights.is_empty());
        let events = &hydration.events;
        assert_eq!(events.len(), 6);
        assert_quota(&events[0], 0.0, start);
        assert_usage(&events[1], "legacy", 50.0, start);
        assert_quota(&events[2], 20.0, start + 1);
        assert_usage(&events[3], "exact", 50.0, start + 1);
        assert_quota(&events[4], 30.0, start + 2);
        assert_quota(&events[5], 40.0, start + 3);
        let c = Connection::open(&config.path).unwrap();
        assert_eq!(
            c.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
                .unwrap(),
            crate::SCHEMA_VERSION
        );
        for (table, id, expected) in [
            ("requests", legacy_id, None),
            ("quota_obs", legacy_id, None),
            ("quota_obs", legacy_quota_id, None),
            ("requests", exact_id, Some(start + 1)),
            ("quota_obs", exact_id, Some(start + 1)),
            ("quota_obs", exact_quota_id, Some(start + 3)),
        ] {
            let stored: Option<i64> = c
                .query_row(
                    &format!("SELECT attempt_at_ms FROM {table} WHERE id=?1"),
                    [id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(stored, expected, "{table} id={id}");
        }
        recorder.shutdown();
    }

    struct CheckpointRouter(
        std::sync::Mutex<CycleShareCheckpoint>,
        std::sync::atomic::AtomicU64,
    );
    impl CheckpointRouter {
        fn new(checkpoint: CycleShareCheckpoint) -> Self {
            Self(checkpoint.into(), Default::default())
        }
    }

    impl Router for CheckpointRouter {
        fn cycle_share_generation(&self) -> u64 {
            self.1.load(std::sync::atomic::Ordering::Relaxed)
        }
        fn cycle_share_baselines(&self) -> Checkpoints {
            BTreeMap::from([(
                ACCOUNT.into(),
                self.0
                    .try_lock()
                    .expect("redundant checkpoint clone")
                    .clone(),
            )])
        }
        fn select(&self, _: &RouteRequest, _: &[Account]) -> Result<Selection, RouteError> {
            unreachable!()
        }
        fn report(&self, _: &RouteRequest, _: &AccountId, _: &Outcome) {
            unreachable!()
        }
        fn cooling_until(&self, _: &AccountId) -> Option<SystemTime> {
            unreachable!()
        }
        fn model_cooling_until(&self, _: &AccountId, _: &str) -> Option<SystemTime> {
            unreachable!()
        }
        fn note_attempt(&self, _: &AccountId) {
            unreachable!()
        }
        fn content_ok(&self, _: &AccountId, _: &str) {
            unreachable!()
        }
    }

    #[test]
    fn unchanged_generation_skips_pool_lock_and_checkpoint_write() {
        let mut c = Connection::open_in_memory().unwrap();
        crate::schema::migrate(&mut c).unwrap();
        let router = Arc::new(CheckpointRouter::new(Default::default()));
        router.1.store(1, std::sync::atomic::Ordering::Relaxed);
        let source = Source {
            router: router.clone(),
        };
        let saved = source.persist(&c, None).unwrap().unwrap();
        // The test router rejects a redundant clone while the pool lock is held.
        let _guard = router.0.lock().unwrap();
        let before = c.total_changes();
        assert!(source.persist(&c, Some(&saved)).unwrap().is_none());
        assert_eq!(before, c.total_changes());
    }

    #[test]
    fn failed_checkpoint_flush_reports_sql_error_and_retries_the_same_generation() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::open(&crate::tests::cfg(dir.path())).unwrap();
        let router = Arc::new(CheckpointRouter::new(Default::default()));
        router.1.store(1, std::sync::atomic::Ordering::Release);
        recorder.track_cycle_share_baselines(router.clone());
        recorder.flush_blocking().unwrap();
        let before = recorder.kv_get(CHECKPOINTS_KEY).unwrap();
        let c = Connection::open(recorder.path()).unwrap();
        c.execute_batch(
            "CREATE TRIGGER reject_share BEFORE INSERT ON kv
             WHEN NEW.k='cycle_share_state_v2'
             BEGIN SELECT RAISE(ABORT,'checkpoint rejected'); END;",
        )
        .unwrap();
        router.0.lock().unwrap().unsettled_weight = Some(20.);
        router.1.store(2, std::sync::atomic::Ordering::Release);
        for _ in 0..2 {
            let error = recorder.flush_blocking().unwrap_err();
            assert!(matches!(error, UsageError::Sql(_)), "{error}");
            assert!(error.to_string().contains("checkpoint rejected"));
            assert_eq!(recorder.kv_get(CHECKPOINTS_KEY).unwrap(), before);
        }
        c.execute_batch("DROP TRIGGER reject_share").unwrap();
        recorder.flush_blocking().unwrap();
        let saved: Checkpoints =
            serde_json::from_str(&recorder.kv_get(CHECKPOINTS_KEY).unwrap().unwrap()).unwrap();
        assert_eq!(saved, router.cycle_share_baselines());
        recorder.shutdown();
    }

    #[tokio::test]
    async fn no_checkpoint_respects_plan_and_explicit_reset_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::open(&crate::tests::cfg(dir.path())).unwrap();
        let at = crate::now_ms() - 5000;
        let short = QuotaObs {
            plan: Some("pro".into()),
            p_pct: Some(100.),
            p_window_min: Some(300),
            p_reset: Some(at / 1000 + 18000),
            ..Default::default()
        };
        for id in ["live", "changed", "reset"] {
            assert!(recorder.observe_quota_with_id_at(
                recorder.ids.next_at(at),
                id,
                "manual",
                short.clone(),
                Some(at)
            ));
        }
        assert!(recorder.observe_quota_with_id_at(
            recorder.ids.next_at(at + 1),
            "changed",
            "manual",
            QuotaObs {
                plan: Some("free".into()),
                ..Default::default()
            },
            Some(at + 1)
        ));
        let row = recorder
            .reset_begin("reset", None, "rid", None, "test", at + 1)
            .await
            .unwrap();
        recorder
            .reset_finish(
                row,
                crate::reset::ConsumeOutcome {
                    status: crate::reset::ConsumeStatus::Done,
                    code: Some("reset".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        recorder.flush_blocking().unwrap();
        let data = recorder
            .load_cycle_shares(["live".into(), "changed".into(), "reset".into()])
            .await
            .unwrap();
        assert_eq!(data.len(), 1);
        assert_eq!(data[0].0, "live");
        assert_eq!(data[0].1.quota, Some((short.routing_snapshot(), time(at))));
        recorder.shutdown();
    }

    #[tokio::test]
    async fn image_checkpoint_backfill_and_replay_match_live_weights() {
        use crate::{
            credits::usage_weight,
            ImageModalityState::{Conflict, Known, UnknownModality},
            ImageTokens, ImageUsage,
        };
        let dir = tempfile::tempdir().unwrap();
        let config = crate::tests::cfg(dir.path());
        let r = Recorder::open(&config).unwrap();
        let at = crate::now_ms() - 1000;
        let mut live = vec![];
        for (key, model, state, weight) in [
            ("saved", "gpt-image-2", Known, 200.),
            ("live", "gpt-image-2", Known, 200.),
            ("unknown", "gpt-image-2", UnknownModality, 50.),
            ("conflict", "gpt-image-2", Conflict, 50.),
            ("unlisted", "gpt-image-2.6-flare", Known, 50.),
        ] {
            let mut row = completion(r.ids.next_at(at), key, at);
            row.resp_model = Some(model.into());
            row.image_usage = Some(ImageUsage {
                state,
                tokens: ImageTokens {
                    img_in: Some(1_000_000),
                    ..Default::default()
                },
            });
            let u = Usage {
                input: 1_000_000,
                ..Default::default()
            };
            let actual = usage_weight(Some(model), Tier::Standard, u, row.image_usage);
            assert_eq!(actual, weight);
            live.push((row.id, key, actual));
            assert!(r.record(row));
        }
        let mut failed = completion(r.ids.next_at(at), "failed", at);
        failed.image_usage = Some(ImageUsage {
            state: Conflict,
            ..Default::default()
        });
        failed.status = 500;
        assert!(r.record(failed));
        let checkpoint = serde_json::json!({ ACCOUNT: {
            "window_minutes":10080, "resets_at_ms":at+604_800_000,
            "baseline_started_ms":at, "baseline_used_pct":0., "fresh_reset":false,
            "checkpoint_at_ms":at,"checkpoint_usage_count":1,
            "checkpoint_usage_ids":[live[0].0],"interval_weights":{"saved":200.}
        }});
        r.flush_blocking().unwrap();
        r.kv_set(CHECKPOINTS_KEY, &checkpoint.to_string()).unwrap();
        r.shutdown();
        let reopened = Recorder::open(&config).unwrap();
        let data = load(&reopened).await;
        assert_eq!(data.baseline.key_credits, [("saved".into(), 200.)].into());
        assert_eq!(data.events.len(), live.len() - 1);
        for (event, &(_, key, weight)) in data.events.iter().zip(&live[1..]) {
            assert_usage(event, key, weight, at);
        }
        reopened.shutdown();
    }

    #[tokio::test]
    async fn checkpoint_uses_send_time_even_for_previous_hour_ingress_after_purge() {
        use crate::rollup::HOUR;
        let dir = tempfile::tempdir().unwrap();
        let config = crate::tests::cfg(dir.path());
        let r = Recorder::open(&config).unwrap();
        let cursor = (crate::now_ms() / HOUR - 1) * HOUR + 10;
        let start = cursor - 4 * HOUR;
        let ingress = cursor - 2 * HOUR;
        assert!(r.record(completion(r.ids.next_at(start), "old", start)));
        let mut ws = completion(r.ids.next_at(ingress), "redial", cursor + 1);
        ws.transport = Transport::Ws;
        ws.switches = 1;
        ws.first_account = Some("other".into());
        ws.quota = Some(week(20., start));
        let mut prep = completion(r.ids.next_at(ingress), "prep", cursor);
        prep.attempt_at_ms = None;
        prep.obs = Some(Box::new(Observation {
            prep_ms: Some((2 * HOUR) as u32),
            ..Default::default()
        }));
        let mut headers = completion(r.ids.next_at(ingress), "headers", cursor);
        headers.attempt_at_ms = None;
        headers.obs = Some(Box::new(Observation {
            prep_ms: Some(1),
            headers_at_ms: Some((2 * HOUR + 5) as u32),
            send_to_headers_ms: Some(5),
            ..Default::default()
        }));
        let saved = completion(r.ids.next_at(cursor), "saved", cursor);
        let tail = completion(r.ids.next_at(cursor), "tail", cursor);
        let saved_id = saved.id;
        let ids = [prep.id, headers.id, tail.id, ws.id];
        assert!(r.record(saved));
        r.flush_blocking().unwrap();
        let mut checkpoint = serde_json::json!({ ACCOUNT: {
            "window_minutes":10080, "resets_at_ms":start+604_800_000,
            "baseline_started_ms":start, "baseline_used_pct":0., "fresh_reset":false,
            "checkpoint_at_ms":cursor,"checkpoint_usage_count":1,
            "checkpoint_usage_ids":[saved_id], "key_credits_complete":false
        }});
        r.kv_set(CHECKPOINTS_KEY, &checkpoint.to_string()).unwrap();
        for row in [tail, headers, prep, ws] {
            assert!(r.record(row));
        }
        r.shutdown();

        // Upgrade backfills the prefix once. An incremental checkpoint then
        // preserves that balance even after retention removes the old request.
        for phase in ["upgrade", "incremental", "purged"] {
            if phase == "purged" {
                assert_eq!(crate::purge_db(&config.path, ingress, 1).unwrap(), 1);
            }
            let r = Recorder::open(&config).unwrap();
            let data = load(&r).await;
            assert!(data.baseline.key_credits_complete);
            assert_eq!(
                data.baseline.key_credits,
                [("old".into(), 50.), ("saved".into(), 50.)].into()
            );
            let events = &data.events;
            assert_eq!(events.len(), 5, "{phase}: {events:?}");
            assert_quota(&events[3], 20., cursor + 1);
            for ((index, key, at), id) in [
                (0, "prep", cursor),
                (1, "headers", cursor),
                (2, "tail", cursor),
                (4, "redial", cursor + 1),
            ]
            .into_iter()
            .zip(ids)
            {
                assert_usage(&events[index], key, 50., at);
                assert!(
                    matches!(events[index], CycleShareEvent::Usage { request_id:Some(got),.. } if got == id)
                );
            }
            if phase == "upgrade" {
                checkpoint[ACCOUNT]["key_credits_complete"] = true.into();
                checkpoint[ACCOUNT]["key_credits"] = serde_json::json!({"old":50.,"saved":50.});
                r.kv_set(CHECKPOINTS_KEY, &checkpoint.to_string()).unwrap();
            }
            r.shutdown();
        }
    }

    #[tokio::test]
    async fn reverse_completion_at_checkpoint_replays_only_the_earlier_request_id() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::tests::cfg(dir.path());
        let recorder = Recorder::open(&config).unwrap();
        let at = crate::now_ms() - 1000;
        let mut a = completion(recorder.ids.next_at(at), "a", at);
        a.input_tokens = Some(2_000_000);
        let b = completion(recorder.ids.next_at(at), "b", at);
        assert!(a.id < b.id);
        let checkpoint = serde_json::json!({ ACCOUNT: {
            "window_minutes": 10080, "resets_at_ms": at + 604_800_000,
            "baseline_started_ms": at, "baseline_used_pct": 0., "fresh_reset": false,
            "checkpoint_at_ms": at, "checkpoint_usage_count": 1,
            "checkpoint_usage_ids": [b.id], "interval_weights": {"b": 50.}
        }});
        assert!(recorder.record(b));
        recorder.flush_blocking().unwrap();
        recorder
            .kv_set(CHECKPOINTS_KEY, &checkpoint.to_string())
            .unwrap();
        // A commits after the last checkpoint, as in an unclean shutdown.
        assert!(recorder.record(a));
        recorder.shutdown();
        let reopened = Recorder::open(&config).unwrap();
        let data = load(&reopened).await;
        assert_eq!(data.baseline.interval_weights["b"], 50.);
        assert_eq!(data.baseline.key_credits, [("b".into(), 50.)].into());
        assert_eq!(data.events.len(), 1, "{:?}", data.events);
        assert_usage(&data.events[0], "a", 100., at);
        reopened.shutdown();
    }

    #[tokio::test]
    async fn backfill_missing_and_partial_key_credits_preserves_settlement() {
        let dir = tempfile::tempdir().unwrap();
        let r = Recorder::open(&crate::tests::cfg(dir.path())).unwrap();
        let start = crate::now_ms() - 5000;
        let cursor = start + 2;
        let row = |at| completion(r.ids.next_at(at), "key", at);
        assert!(r.record(row(start - 1)));
        assert!(r.record(row(start)));
        let included = row(cursor);
        let id = included.id;
        assert!(r.record(included));
        assert!(r.record(row(cursor + 1)));
        r.flush_blocking().unwrap();

        let mut checkpoint = serde_json::json!({ ACCOUNT: {
            "window_minutes": 10080, "resets_at_ms": start + 604_800_000,
            "baseline_started_ms": start, "baseline_used_pct": 0., "fresh_reset": false,
            "settled_pct": {"key": 12.}, "high_water_pct": 12.,
            "interval_weights": {"key": 50.}, "checkpoint_at_ms": cursor,
            "checkpoint_usage_count": 1
        }});
        let mut totals = Vec::new();
        for partial in [false, true] {
            // v0.8.1 lacks the field. v0.8.2 may only have counted the last request.
            if partial {
                checkpoint[ACCOUNT]["checkpoint_usage_ids"] = serde_json::json!([id]);
                checkpoint[ACCOUNT]["key_credits"] = serde_json::json!({"key": 50.});
            }
            r.kv_set(CHECKPOINTS_KEY, &checkpoint.to_string()).unwrap();
            let data = load(&r).await;
            let b = data.baseline;
            assert!(b.key_credits_complete);
            assert_eq!(b.settled_pct["key"], 12.);
            assert_eq!(b.interval_weights["key"], 50.);
            assert_eq!((b.high_water_pct, b.pending_pct), (12., 0.));
            totals.push(b.key_credits.get("key").copied());
            // The router skips the first cursor event for count-only checkpoints.
            assert_eq!(data.events.len(), if partial { 1 } else { 2 });
            assert_usage(data.events.last().unwrap(), "key", 50., cursor + 1);
        }
        // Without a cursor all three rows replay, even with residual credits.
        checkpoint[ACCOUNT]["checkpoint_at_ms"] = serde_json::Value::Null;
        checkpoint[ACCOUNT]["checkpoint_usage_count"] = serde_json::json!(0);
        checkpoint[ACCOUNT]["checkpoint_usage_ids"] = serde_json::json!([]);
        r.kv_set(CHECKPOINTS_KEY, &checkpoint.to_string()).unwrap();
        let data = load(&r).await;
        assert!(data.baseline.key_credits_complete);
        assert_eq!(data.events.len(), 3);
        totals.push(data.baseline.key_credits.get("key").copied());
        assert_eq!(totals, [Some(100.), Some(100.), None]);
        r.shutdown();
    }

    #[tokio::test]
    async fn late_completion_before_cursor_is_durable_with_its_batch() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::tests::cfg(dir.path());
        config.batch_size = 1;
        let r = Recorder::open(&config).unwrap();
        let start = crate::now_ms() - 30_000;
        let a = completion(r.ids.next_at(start + 10_000), "a", start + 10_000);
        let b = completion(r.ids.next_at(start + 20_000), "b", start + 20_000);
        let router = Arc::new(CheckpointRouter::new(CycleShareCheckpoint {
            window_minutes: 10080,
            resets_at_ms: start + 604_800_000,
            baseline_started_ms: start,
            checkpoint_at_ms: b.attempt_at_ms,
            checkpoint_usage_count: 1,
            checkpoint_usage_ids: vec![b.id],
            interval_weights: [("b".into(), 50.)].into(),
            key_credits: [("b".into(), 50.)].into(),
            key_credits_complete: true,
            ..Default::default()
        }));
        r.track_cycle_share_baselines(router.clone());
        assert!(r.record_blocking(b));
        r.flush_blocking().unwrap();
        {
            let mut ledger = router.0.lock().unwrap();
            ledger.interval_weights.insert("a".into(), 50.);
            ledger.key_credits.insert("a".into(), 50.);
        }
        assert!(r.record_blocking(a));
        tokio::time::timeout(Duration::from_secs(3), async {
            while r.stats().written < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        // Read before any flush or shutdown can repair a stale checkpoint.
        let saved: Checkpoints =
            serde_json::from_str(&r.kv_get(CHECKPOINTS_KEY).unwrap().unwrap()).unwrap();
        assert_eq!(saved[ACCOUNT].key_credits.get("a"), Some(&50.));
        r.shutdown();
        let reopened = Recorder::open(&config).unwrap();
        let data = load(&reopened).await;
        assert_eq!(data.baseline, saved[ACCOUNT]);
        assert!(data.events.is_empty());
        reopened.shutdown();
    }

    #[tokio::test]
    async fn v2_checkpoint_restores_windows_and_replays_only_the_ordered_tail() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::tests::cfg(dir.path());
        let start = crate::now_ms() - 5000;
        let cursor = start + 2;
        let recorder = Recorder::open(&config).unwrap();
        let checkpoint = CycleShareCheckpoint {
            window_minutes: 10080,
            resets_at_ms: week(0.0, start).p_reset.unwrap() * 1000,
            baseline_used_pct: 0.0,
            baseline_started_ms: start,
            fresh_reset: false,
            high_water_pct: 60.0,
            settled_pct: BTreeMap::from([("old".into(), 60.0), ("already-included".into(), 0.0)]),
            pending_pct: 0.0,
            interval_weights: BTreeMap::from([("already-included".into(), 50.0)]),
            key_credits_complete: true,
            key_credits: BTreeMap::from([("old".into(), 100.0), ("already-included".into(), 50.0)]),
            settled_at_ms: Some(start + 1),
            checkpoint_at_ms: Some(cursor),
            checkpoint_usage_count: 1,
            checkpoint_usage_ids: vec![],
            ..Default::default()
        };
        recorder.track_cycle_share_baselines(Arc::new(CheckpointRouter::new(checkpoint.clone())));
        assert!(recorder.observe_quota_with_id_at(
            recorder.ids.next_at(start),
            ACCOUNT,
            "manual",
            week(0.0, start),
            Some(start),
        ));
        assert!(recorder.observe_quota_with_id_at(
            recorder.ids.next_at(start),
            ACCOUNT,
            "manual",
            week(60.0, start),
            Some(start + 1),
        ));
        let short = QuotaObs {
            p_pct: Some(100.0),
            p_reset: Some(start / 1000 + 18_000),
            p_window_min: Some(300),
            ..Default::default()
        };
        assert!(recorder.observe_quota_with_id_at(
            recorder.ids.next_at(start),
            ACCOUNT,
            "manual",
            short,
            Some(cursor),
        ));
        let record = |label, at| completion(recorder.ids.next_at(start), label, at);
        assert!(recorder.record(record("old", start)));
        let mut prewarm = record("prewarm", cursor);
        prewarm.endpoint = crate::PREWARM_ENDPOINT;
        assert!(recorder.record(prewarm));
        let mut zero = record("zero", cursor);
        zero.input_tokens = Some(0);
        assert!(recorder.record(zero));
        assert!(recorder.record(record("already-included", cursor)));
        let mut interrupted = record("interrupted", cursor);
        interrupted.incomplete = Some("interrupted".into());
        interrupted.input_tokens = Some(3_000_000);
        interrupted.resp_model = Some("gpt-6.3-astra".into());
        interrupted.service_tier = Some("Auto".into());
        interrupted.req_tier = Some("priority".into());
        assert!(recorder.record(interrupted));
        for (label, reason) in [
            ("truncated", "max_output_tokens"),
            ("filtered", "content_filter"),
        ] {
            let mut incomplete = record(label, cursor + 1);
            incomplete.incomplete = Some(reason.into());
            assert!(recorder.record(incomplete));
        }
        let mut failed = record("failed", cursor + 1);
        failed.error = Some("broken_stream".into());
        assert!(recorder.record(failed));
        assert!(recorder.record(record("after-observation", cursor + 1)));
        assert!(recorder.record(record("before-next-observation", cursor + 2)));
        for (at, pct) in [(cursor + 1, 62.0), (cursor + 3, 64.0)] {
            assert!(recorder.observe_quota_with_id_at(
                recorder.ids.next_at(start),
                ACCOUNT,
                "manual",
                week(pct, start),
                Some(at),
            ));
        }
        recorder
            .kv_set(LEGACY_BASELINES_KEY, "invalid legacy checkpoint")
            .unwrap();
        recorder.flush_blocking().unwrap();
        let saved: Checkpoints =
            serde_json::from_str(&recorder.kv_get(CHECKPOINTS_KEY).unwrap().unwrap()).unwrap();
        assert_eq!(
            saved,
            BTreeMap::from([(ACCOUNT.into(), checkpoint.clone())])
        );
        recorder.shutdown();

        let reopened = Recorder::open(&config).unwrap();
        let hydration = load(&reopened).await;
        assert_eq!(hydration.baseline, checkpoint);
        let (quota, at) = hydration.quota.unwrap();
        assert_eq!(at, time(cursor));
        assert_eq!(quota.primary.unwrap().used_percent, 100.0);
        assert_eq!(quota.secondary.unwrap().used_percent, 60.0);
        // Routing skips the first positive completion at the boundary using the saved count.
        let events = &hydration.events;
        assert_eq!(events.len(), 6);
        assert_usage(&events[0], "already-included", 50.0, cursor);
        assert_usage(&events[1], "interrupted", 400.0, cursor);
        assert_quota(&events[2], 62.0, cursor + 1);
        assert_usage(&events[3], "after-observation", 50.0, cursor + 1);
        assert_usage(&events[4], "before-next-observation", 50.0, cursor + 2);
        assert_quota(&events[5], 64.0, cursor + 3);
        reopened.shutdown();
    }
}
