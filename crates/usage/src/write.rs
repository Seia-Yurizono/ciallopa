use crate::{QuotaObs, Record, UsageError, SEQ_BITS};
use rusqlite::{params, Connection, Transaction};
use std::{collections::HashMap, path::Path};

/// Writer-side caches: `labels` (name → id) and the last quota snapshot per account.
pub(crate) struct WriterState {
    labels: HashMap<String, i64>,
    /// Last written snapshot per account and its id.
    last_quota: Option<HashMap<i64, (i64, QuotaObs)>>,
    data_version: Option<i64>,
    pub(crate) instance: String,
}
impl WriterState {
    pub fn new(instance: String) -> Self {
        Self {
            labels: HashMap::new(),
            last_quota: None,
            data_version: None,
            instance,
        }
    }
    /// Drop caches (after a failed transaction they may reference rolled-back rows).
    pub fn reset(&mut self) {
        self.labels.clear();
        self.last_quota = None;
        self.data_version = None;
    }
    pub(crate) fn label(
        &mut self,
        c: &Connection,
        name: Option<&str>,
    ) -> rusqlite::Result<Option<i64>> {
        let Some(name) = name else { return Ok(None) };
        if let Some(id) = self.labels.get(name) {
            return Ok(Some(*id));
        }
        c.prepare_cached("INSERT OR IGNORE INTO labels(name) VALUES (?1)")?
            .execute([name])?;
        let id: i64 = c
            .prepare_cached("SELECT id FROM labels WHERE name = ?1")?
            .query_row([name], |r| r.get(0))?;
        if self.labels.len() >= 10_000 {
            self.labels.clear();
        }
        self.labels.insert(name.to_string(), id);
        Ok(Some(id))
    }
    pub(crate) fn refresh(&mut self, c: &Connection) -> rusqlite::Result<()> {
        let version: i64 = c.pragma_query_value(None, "data_version", |r| r.get(0))?;
        if self.data_version != Some(version) {
            // Maintenance on another connection can delete dictionary ids we cached.
            self.reset();
            self.data_version = Some(version);
        }
        Ok(())
    }
    fn load_quota(&mut self, c: &Connection) -> rusqlite::Result<()> {
        if self.last_quota.is_some() {
            return Ok(());
        }
        let mut st = c.prepare(
            "SELECT q.account, (SELECT name FROM labels WHERE id=q.plan), q.p_pct, q.p_reset, q.p_win, \
             q.s_pct, q.s_reset, q.s_win, q.cards, q.id, q.cr_flags, q.cr_balance FROM quota_obs q \
             WHERE q.id IN (SELECT (SELECT max(id) FROM quota_obs WHERE account = t.account) FROM (SELECT DISTINCT account FROM quota_obs) t)",
        )?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                (
                    r.get::<_, i64>(9)?,
                    QuotaObs {
                        plan: r.get(1)?,
                        p_pct: r.get(2)?,
                        p_reset: r.get(3)?,
                        p_window_min: r.get(4)?,
                        s_pct: r.get(5)?,
                        s_reset: r.get(6)?,
                        s_window_min: r.get(7)?,
                        cards: r.get(8)?,
                        cr_flags: r.get(10)?,
                        cr_balance: r.get(11)?,
                    },
                ),
            ))
        })?;
        self.last_quota = Some(rows.collect::<rusqlite::Result<_>>()?);
        Ok(())
    }
}

use crate::WindowKind;
use ciallopa_core::{same_reset, RESET_TOLERANCE_SECS};

const INSERT_QUOTA_OBS: &str =
    "INSERT OR IGNORE INTO quota_obs(id,account,instance,plan,p_pct,p_reset,p_win,s_pct,s_reset,s_win,cards,cr_flags,cr_balance,attempt_at_ms)
     VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)";

/// A credit balance change is written at most this often (per account)…
const CREDIT_WRITE_MS: i64 = 60_000;
/// …and only when it moved by at least max(1 credit, 1%).
const CREDIT_MIN_DELTA: f64 = 1.0;
const CREDIT_MIN_SHARE: f64 = 0.01;

/// A late report of the previous reset must not roll back the current
/// window. The other window and account-wide fields can still be fresh.
/// Returns whether any window was held back.
fn normalize_bounce(old: Option<&QuotaObs>, new: &QuotaObs) -> (QuotaObs, bool) {
    let mut q = new.clone();
    let mut bounced = false;
    let Some(old) = old else { return (q, bounced) };
    if matches!((&old.plan, &q.plan), (Some(a), Some(b)) if a != b) {
        return (q, bounced);
    }
    for which in WindowKind::ALL {
        let prev = which.side(Some(old));
        let next = which.side(Some(new));
        if matches!((prev.window_min, next.window_min), (Some(a), Some(b)) if a != b) {
            continue;
        }
        if matches!((prev.reset, next.reset), (Some(pr), Some(nr)) if nr < pr - RESET_TOLERANCE_SECS)
        {
            bounced = true;
            let fields = (prev.pct, prev.reset, prev.window_min);
            match which {
                WindowKind::Primary => (q.p_pct, q.p_reset, q.p_window_min) = fields,
                WindowKind::Secondary => (q.s_pct, q.s_reset, q.s_window_min) = fields,
            }
        }
    }
    (q, bounced)
}

/// Both the live cache and readers after restart use the latest quota_obs row.
/// Responses that carry no credit fields keep the last known credit state.
/// `None` means a bounced refresh that only repeats the latest row.
fn snapshot(old: Option<&(i64, QuotaObs)>, stale: bool, new: &QuotaObs) -> Option<QuotaObs> {
    // Older request ids really belong to history and must keep their original reset.
    let previous = old.filter(|_| !stale).map(|(_, o)| o);
    let (mut q, bounced) = normalize_bounce(previous, new);
    if q.cr_flags.is_none() && q.cr_balance.is_none() {
        if let Some((_, o)) = old {
            q.cr_flags = o.cr_flags;
            q.cr_balance = o.cr_balance;
        }
    }
    // A stale-only refresh must not advance freshness or trigger classification.
    match previous {
        Some(o) if bounced && q == *o => None,
        _ => Some(q),
    }
}

/// `new` already carries the inherited credit state (see [`snapshot`]).
fn quota_changed(old: Option<&(i64, QuotaObs)>, id: i64, new: &QuotaObs) -> bool {
    let Some((old_id, o)) = old else { return true };
    o.plan != new.plan
        || o.p_pct != new.p_pct
        || o.s_pct != new.s_pct
        || o.p_window_min != new.p_window_min
        || o.s_window_min != new.s_window_min
        || !same_reset(o.p_reset, new.p_reset)
        || !same_reset(o.s_reset, new.s_reset)
        || o.cr_flags != new.cr_flags
        || match (o.cr_balance, new.cr_balance) {
            (None, Some(_)) => true,
            (Some(a), Some(b)) => {
                (a - b).abs() >= CREDIT_MIN_DELTA.max(a.abs() * CREDIT_MIN_SHARE)
                    && (id - old_id) >> SEQ_BITS >= CREDIT_WRITE_MS
            }
            _ => false,
        }
}

pub(crate) fn insert_batch(
    tx: &Transaction<'_>,
    ws: &mut WriterState,
    rows: &[Record],
    quotas: &[crate::QuotaSnapshot],
    prices: &crate::prices::PriceTable,
) -> rusqlite::Result<()> {
    let mut rates = crate::credits::CreditSnapshot::new();
    ws.load_quota(tx)?;
    let mut rollup = crate::rollup::Batch::default();
    let mut changes = HashMap::<i64, (i64, i64)>::new();
    let mut touch = |a: i64, id: i64| {
        let bounds = changes.entry(a).or_insert((id, id));
        bounds.0 = bounds.0.min(id);
        bounds.1 = bounds.1.max(id);
    };
    let mut pending = Vec::new();
    let mut affected = std::collections::BTreeSet::new();
    {
        let mut st = tx.prepare_cached(
            "INSERT OR IGNORE INTO requests(id,account,first_account,model,effort,transport,endpoint,\
             status,error,retries,switches,ttft_ms,duration_ms,in_tok,out_tok,cached_tok,reasoning_tok,\
             key,instance,plan,p_pct,p_reset,s_pct,s_reset,tier,cw_tok,thread,turn,req_tier,resp_model,resp_effort,incomplete,err_source,up_status,attempt_at_ms,outcome,cause,img_in,img_cached,img_out,img_state) \
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28,?29,?30,?31,?32,?33,?34,?35,?36,?37,?38,?39,?40,?41)",
        )?;

        let mut dst = tx.prepare_cached(
            "INSERT OR IGNORE INTO error_detail(id,message,body,body_len,truncated,headers,up_req_id,attempts) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
        )?;
        let instance_name = ws.instance.clone();
        let instance = ws.label(tx, Some(&instance_name))?;
        for r in rows {
            let account = ws.label(tx, r.account.as_deref())?;
            let first = ws.label(tx, r.first_account.as_deref())?;
            let model = ws.label(tx, r.model.as_deref())?;
            let effort = ws.label(tx, r.effort.as_deref())?;
            let endpoint = ws.label(tx, Some(r.endpoint))?;
            let error = ws.label(tx, r.error.as_deref())?;
            let key = ws.label(tx, r.key.as_deref())?;
            let q = r.quota.as_ref();
            let plan = ws.label(tx, q.and_then(|q| q.plan.as_deref()))?;
            let tier = ws.label(tx, r.service_tier.as_deref())?;
            let thread = thread_id(tx, r.thread_id.as_deref())?;
            let req_tier = ws.label(tx, r.req_tier.as_deref())?;
            let resp_model = ws.label(tx, r.resp_model.as_deref())?;
            let resp_effort = ws.label(tx, r.resp_effort.as_deref())?;
            let incomplete = ws.label(tx, r.incomplete.as_deref())?;
            let err_source = ws.label(tx, r.err_source)?;
            let facts = crate::problem::Facts {
                status: r.status,
                error: r.error.as_deref(),
                source: r.err_source,
                upstream_status: r.upstream_status,
                endpoint: Some(r.endpoint),
                incomplete: r.incomplete.as_deref(),
                retries: r.retries,
                switches: r.switches,
            };
            let class = crate::problem::classify(&facts);
            let image = r
                .image_usage
                .unwrap_or_default()
                .normalized(crate::prices::Usage {
                    input: r.input_tokens.unwrap_or_default(),
                    cached: r.cached_tokens.unwrap_or_default(),
                    output: r.output_tokens.unwrap_or_default(),
                    cache_write: r.cache_write_tokens.unwrap_or_default(),
                });
            let n = st.execute(params![
                r.id,
                account,
                first,
                model,
                effort,
                r.transport as i64,
                endpoint,
                r.status,
                error,
                r.retries,
                r.switches,
                r.ttft_ms,
                r.duration_ms,
                r.input_tokens,
                r.output_tokens,
                r.cached_tokens,
                r.reasoning_tokens,
                key,
                instance,
                plan,
                q.and_then(|q| q.p_pct),
                q.and_then(|q| q.p_reset),
                q.and_then(|q| q.s_pct),
                q.and_then(|q| q.s_reset),
                tier,
                r.cache_write_tokens,
                thread,
                r.turn_id,
                req_tier,
                resp_model,
                resp_effort,
                incomplete,
                err_source,
                r.upstream_status,
                r.attempt_at_ms,
                class.outcome as i64,
                class.cause.and_then(crate::problem::cause_id),
                image.tokens.img_in,
                image.tokens.img_cached,
                image.tokens.img_out,
                image.state as i64,
            ])?;
            if n == 0 {
                continue;
            }
            rollup.add(
                crate::rollup::Sample::new(
                    r.id,
                    [account, model, key, instance, tier],
                    resp_model,
                    &facts,
                    class.outcome,
                    class.cause,
                    matches!(r.req_tier.as_deref(), Some("priority" | "flex")) && req_tier != tier,
                    r.transport != crate::Transport::Http,
                    r.ttft_ms,
                    r.duration_ms,
                    [
                        r.input_tokens,
                        r.output_tokens,
                        r.cached_tokens,
                        r.reasoning_tokens,
                        r.cache_write_tokens,
                    ],
                    image,
                    false,
                ),
                crate::cycle_share::request_sent_ms(r),
            );
            if let Some(d) = r.detail.as_deref() {
                if r.status >= 400 || r.error.is_some() || d.attempts.is_some() {
                    let s = d.finish();
                    dst.execute(params![
                        r.id,
                        s.message,
                        s.body,
                        s.body_len,
                        s.truncated,
                        s.headers,
                        s.upstream_request_id,
                        s.attempts
                    ])?;
                }
            }
            if let Some(o) = r.obs.as_deref() {
                if !o.is_empty() {
                    crate::observation::insert(tx, r.id, o)?;
                }
            }
            if let (Some(a), Some(name)) = (account, r.account.as_deref()) {
                touch(a, r.id);
                if ws
                    .last_quota
                    .as_ref()
                    .and_then(|q| q.get(&a))
                    .is_some_and(|(last, _)| r.id < *last)
                {
                    crate::history::affected_cycles(tx, a, r.id, &mut affected)?;
                }
                if let Some(q) = q {
                    pending.push((r.id, a, name, instance, r.attempt_at_ms, q, false));
                }
            }
        }
    }
    rollup.flush(tx)?;
    for row in quotas {
        let a = ws.label(tx, Some(&row.account))?.expect("account");
        pending.push((
            row.id,
            a,
            &row.account,
            ws.label(tx, Some(&row.observer))?,
            row.attempt_at_ms,
            &row.obs,
            true,
        ));
    }
    let mut qst = tx.prepare_cached(INSERT_QUOTA_OBS)?;
    let mut events = Vec::new();
    for (id, a, name, by, attempt, obs, refresh) in pending {
        let old = ws.last_quota.as_ref().expect("loaded").get(&a);
        let stale = old.is_some_and(|(oid, _)| id < *oid);
        let Some(q) = snapshot(old, stale, obs) else {
            continue;
        };
        if !refresh && !quota_changed(old, id, &q) {
            continue;
        }
        let plan = ws.label(tx, q.plan.as_deref())?;
        if qst.execute(params![
            id,
            a,
            by,
            plan,
            q.p_pct,
            q.p_reset,
            q.p_window_min,
            q.s_pct,
            q.s_reset,
            q.s_window_min,
            q.cards,
            q.cr_flags,
            q.cr_balance,
            attempt
        ])? == 0
        {
            continue;
        }
        touch(a, id);
        if stale {
            crate::history::affected_cycles(tx, a, id, &mut affected)?;
            continue;
        }
        let prev = ws
            .last_quota
            .as_mut()
            .expect("loaded")
            .insert(a, (id, q.clone()));
        events.push((a, name, id, prev, q));
    }
    // A lower id arriving in a later commit changes the already cached prefix.
    let mut revise = tx.prepare_cached(
        "INSERT INTO cycle_revision VALUES(?1,?2,0) ON CONFLICT(account)
        DO UPDATE SET generation=generation+(?3<=last_id), last_id=max(last_id,excluded.last_id)",
    )?;
    for (a, (lo, hi)) in changes {
        revise.execute([a, hi, lo])?;
    }
    crate::history::replay_cycles(tx, prices, &mut rates, affected)?;
    for (a, name, id, prev, q) in events {
        crate::history::on_new_obs(
            tx,
            prices,
            &mut rates,
            a,
            name,
            id,
            prev.as_ref().map(|x| &x.1),
            &q,
        )?;
    }
    Ok(())
}

pub(crate) struct PurgeProgress {
    pub removed: u64,
    pub more: bool,
}

/// One retention transaction, shared by maintenance and the writer.
pub(crate) fn purge_step(
    c: &mut Connection,
    cutoff_ms: i64,
    chunk: u64,
) -> rusqlite::Result<PurgeProgress> {
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let cut = cutoff_ms << SEQ_BITS;
    let end: Option<i64> = tx.query_row(
        "SELECT max(id) FROM (SELECT id FROM requests WHERE id<? ORDER BY id LIMIT ?)",
        params![cut, chunk as i64],
        |r| r.get(0),
    )?;
    let mut n = 0;
    if let Some(end) = end {
        tx.execute("UPDATE cycle_revision SET generation=generation+1 WHERE account IN (SELECT account FROM requests WHERE id<=?)",[end])?;
        n = tx.execute("DELETE FROM requests WHERE id<=?", [end])? as u64;
        let hour = crate::rollup::hour(end);
        for table in ["hourly_rollup", "hourly_scope", "hourly_send"] {
            tx.execute(&format!("DELETE FROM {table} WHERE hour_ms <= ?"), [hour])?;
        }
        tx.execute(
            "INSERT INTO kv(k,v) VALUES('usage_purge',1) ON CONFLICT DO UPDATE SET v=v+1",
            [],
        )?;
        // Only the last deleted hour can still contain retained requests.
        crate::rollup::rebuild(
            &tx,
            end + 1,
            ((hour + crate::rollup::HOUR) << SEQ_BITS).wrapping_sub(1),
            false,
        )?;
    }
    for table in ["error_detail", "request_obs"] {
        tx.execute(
            &format!("DELETE FROM {table} WHERE id<=?"),
            [end.unwrap_or(cut - 1)],
        )?;
    }
    let more = n >= chunk;
    if !more {
        tx.execute("UPDATE cycle_revision SET generation=generation+1 WHERE account IN (SELECT account FROM quota_obs WHERE id<?1 AND id < (SELECT max(id) FROM quota_obs q WHERE q.account=quota_obs.account))",[cut])?;
        tx.execute("DELETE FROM quota_obs WHERE id < ?1 AND id < (SELECT max(id) FROM quota_obs q WHERE q.account=quota_obs.account)", [cut])?;
        crate::history::purge(&tx, cutoff_ms)?;
        tx.execute(
            "DELETE FROM threads WHERE NOT EXISTS (SELECT 1 FROM requests WHERE thread=threads.id)",
            [],
        )?;
    }
    tx.commit()?;
    Ok(PurgeProgress { removed: n, more })
}

/// Maintenance: delete rows started before `cutoff_ms`, `chunk` rows per transaction.
pub fn purge_db(path: &Path, cutoff_ms: i64, chunk: u64) -> Result<u64, UsageError> {
    let mut c = crate::schema::open_and_migrate(path)?;
    let mut removed = 0;
    loop {
        let progress = purge_step(&mut c, cutoff_ms, chunk.max(1))?;
        removed += progress.removed;
        if !progress.more {
            c.execute_batch("PRAGMA optimize")?;
            return Ok(removed);
        }
    }
}

/// `PRAGMA integrity_check` result ("ok" when healthy) and row count.
pub fn integrity_check(path: &Path) -> Result<(String, i64), UsageError> {
    let c = crate::schema::open_read(path)?;
    c.execute_batch("BEGIN DEFERRED")?;
    let s: String = c.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
    let n: i64 = c.query_row("SELECT count(*) FROM requests", [], |r| r.get(0))?;
    Ok((s, n))
}

fn thread_id(c: &Connection, name: Option<&str>) -> rusqlite::Result<Option<i64>> {
    let Some(name) = name else { return Ok(None) };
    c.prepare_cached("INSERT OR IGNORE INTO threads(name) VALUES (?1)")?
        .execute([name])?;
    Ok(Some(
        c.prepare_cached("SELECT id FROM threads WHERE name=?1")?
            .query_row([name], |r| r.get(0))?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_bounce_preserves_independent_window_and_regime_changes() {
        let now = crate::now_ms() / 1000;
        for reset in [now - 600, now + 600] {
            let old = QuotaObs {
                plan: Some("plus".into()),
                p_pct: Some(1.0),
                p_reset: Some(reset),
                p_window_min: Some(300),
                s_pct: Some(2.0),
                s_reset: Some(reset),
                s_window_min: Some(10080),
                ..Default::default()
            };
            let mut new = QuotaObs {
                p_pct: Some(61.0),
                p_reset: Some(reset - 121),
                s_pct: Some(3.0),
                cards: Some(2),
                cr_flags: Some(crate::CR_HAS),
                cr_balance: Some(50.0),
                ..old.clone()
            };
            let normalize = |q: &QuotaObs| normalize_bounce(Some(&old), q).0;
            assert_eq!(
                normalize(&new),
                QuotaObs {
                    p_pct: old.p_pct,
                    p_reset: old.p_reset,
                    ..new.clone()
                }
            );
            for offset in [-120, 120] {
                new.p_reset = Some(reset + offset);
                assert_eq!(normalize(&new), new);
            }
            new.s_reset = Some(reset - 600);
            new.s_window_min = None;
            assert_eq!(
                normalize(&new),
                QuotaObs {
                    s_pct: old.s_pct,
                    s_reset: old.s_reset,
                    s_window_min: old.s_window_min,
                    ..new.clone()
                }
            );
            new.s_window_min = Some(43200);
            assert_eq!(normalize(&new), new);
            new.s_window_min = old.s_window_min;
            new.plan = Some("free".into());
            assert_eq!(normalize(&new), new);
        }
    }
}
