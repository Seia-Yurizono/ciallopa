//! Reset-event and per-cycle capacity persistence (schema v15).
//!
//! A cycle-closing classification writes the event and the estimate in the same transaction
//! as the triggering `quota_obs` row. In-progress cycles are computed at read time.
use crate::classify::{self, CardSource, Class, Side, Transition, WindowKind};
use crate::credits;
use crate::estimate::{self, Capacity, Confidence};
use crate::prices::{PriceTable, QueryPrices, Usage};
use crate::{QuotaObs, UsageError, SEQ_BITS};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};

const CARD_LOOKBACK_MS: i64 = 5 * 60_000;
const UNPRICED_SHARE_LIMIT: f64 = 0.10;

pub(crate) fn purge(c: &Connection, cutoff_ms: i64) -> rusqlite::Result<()> {
    c.execute(
        "DELETE FROM quota_reset_events WHERE at_ms < ?1",
        [cutoff_ms],
    )?;
    c.execute(
        "DELETE FROM quota_cycle_estimates WHERE ended_ms < ?1",
        [cutoff_ms],
    )?;
    Ok(())
}

struct RecentCard {
    id: i64,
    source: CardSource,
    attributed: [bool; 2],
}

fn recent_card(
    tx: &Transaction,
    account: &str,
    now_ms: i64,
) -> rusqlite::Result<Option<RecentCard>> {
    // Choose the latest success first, including already-attributed receipts. Filtering
    // them out in SQL would let a later dip fall back to an older, unused receipt.
    tx.query_row(
        "SELECT id,key,p_reset_obs_id IS NOT NULL,s_reset_obs_id IS NOT NULL \
             FROM reset_consume WHERE account=?1 AND status='done' \
             AND code='reset' AND finished_ms IS NOT NULL \
             AND finished_ms>=?2 AND finished_ms<=?3 ORDER BY id DESC LIMIT 1",
        params![account, now_ms - CARD_LOOKBACK_MS, now_ms + 30_000],
        |r| {
            Ok(RecentCard {
                id: r.get(0)?,
                source: CardSource::from_key(r.get::<_, Option<String>>(1)?.as_deref()),
                attributed: [r.get(2)?, r.get(3)?],
            })
        },
    )
    .optional()
}

/// After a new `quota_obs` row: classify each window and persist a close when needed.
pub(crate) fn on_new_obs(
    tx: &Transaction,
    prices: &PriceTable,
    account_id: i64,
    account_name: &str,
    obs_id: i64,
    old: Option<&QuotaObs>,
    new: &QuotaObs,
) -> rusqlite::Result<()> {
    let now_ms = obs_id >> SEQ_BITS;
    let now_s = now_ms.div_euclid(1000);
    let local = recent_card(tx, account_name, now_ms)?;
    for which in WindowKind::ALL {
        let available = local
            .as_ref()
            .filter(|card| !card.attributed[which.index()]);
        let prev = which.side(old);
        let next = which.side(Some(new));
        let class = classify::classify(&Transition {
            prev,
            next,
            now_s,
            local_card: available.map(|card| card.source),
        });
        if class.records_event() {
            close_one(
                tx,
                prices,
                account_id,
                obs_id,
                now_ms,
                which,
                &prev,
                &next,
                class,
                available.map(|card| card.id),
            )?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn close_one(
    tx: &Transaction,
    prices: &PriceTable,
    account_id: i64,
    obs_id: i64,
    now_ms: i64,
    which: WindowKind,
    prev: &Side,
    next: &Side,
    class: Class,
    consume_id: Option<i64>,
) -> rusqlite::Result<()> {
    let window = which.as_str();
    let src = class.card_source().map(CardSource::as_str);
    let n = tx.execute(
        "INSERT OR IGNORE INTO quota_reset_events(\
         account,window,kind,at_ms,obs_id,prev_pct,next_pct,prev_reset,next_reset,\
         prev_cards,next_cards,card_source) \
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
        params![
            account_id,
            window,
            class.as_str(),
            now_ms,
            obs_id,
            prev.pct,
            next.pct,
            prev.reset,
            next.reset,
            prev.cards,
            next.cards,
            src,
        ],
    )?;
    if n == 0 || !class.closes_cycle() {
        return Ok(());
    }
    let event_id = tx.last_insert_rowid();
    if let Some(id) = consume_id.filter(|_| src.is_some()) {
        let column = match which {
            WindowKind::Primary => "p_reset_obs_id",
            WindowKind::Secondary => "s_reset_obs_id",
        };
        // The receipt claim, event, estimate and observation commit or roll back together.
        // Keep the claim on the receipt even if retention later removes the event/observation.
        tx.execute(
            &format!("UPDATE reset_consume SET {column}=?2 WHERE id=?1"),
            params![id, obs_id],
        )?;
    }
    let data = load_cycle(tx, prices, account_id, which, prev.reset, Some(obs_id))?;
    let cap = data.capacity();
    let started_ms = data
        .obs
        .first()
        .map(|(id, _)| *id >> SEQ_BITS)
        .unwrap_or(now_ms);
    tx.execute(
        "INSERT OR IGNORE INTO quota_cycle_estimates(\
         account,window,started_ms,ended_ms,ended_obs_id,cycle_reset_at,close_kind,\
         capacity_credits,capacity_lo,capacity_hi,delta_pct,credits_used,api_cost_usd,\
         requests,snapshots,coverage_gap,confidence,card_source,over_credits,over_api_usd) \
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20)",
        params![
            account_id,
            window,
            started_ms,
            now_ms,
            obs_id,
            prev.reset,
            class.as_str(),
            cap.capacity,
            cap.lo,
            cap.hi,
            data.delta_pct(),
            data.credits_used,
            data.api_cost,
            data.requests,
            data.obs.len() as i64,
            cap.coverage_gap as i64,
            cap.confidence.as_str(),
            src,
            data.over_credits,
            data.over_api_cost,
        ],
    )?;
    let cycle_id = tx.last_insert_rowid();
    tx.execute(
        "UPDATE quota_reset_events SET cycle_id=?2 WHERE id=?1",
        params![event_id, cycle_id],
    )?;
    Ok(())
}

/// A request may finish in a later writer transaction than the reset. Coalesce
/// late inserts for the same closed cycle before replaying it.
pub(crate) fn affected_cycles(
    tx: &Transaction,
    account: i64,
    id: i64,
    cycles: &mut std::collections::BTreeSet<i64>,
) -> rusqlite::Result<()> {
    let mut st = tx.prepare_cached(
        "SELECT id FROM quota_cycle_estimates WHERE account=?1 AND ended_ms>=?2
         AND started_ms<=?2 AND ended_obs_id>?3",
    )?;
    for row in st.query_map(params![account, id >> SEQ_BITS, id], |r| r.get::<_, i64>(0))? {
        cycles.insert(row?);
    }
    Ok(())
}

pub(crate) fn migrate_v23(tx: &Transaction) -> rusqlite::Result<()> {
    let ids = tx
        .prepare("SELECT id FROM quota_cycle_estimates")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<i64>>>()?;
    // No historical API price table is available during schema migration.
    replay_cycles(tx, &PriceTable::default(), ids)
}

pub(crate) fn replay_cycles(
    tx: &Transaction,
    prices: &PriceTable,
    ids: impl IntoIterator<Item = i64>,
) -> rusqlite::Result<()> {
    for id in ids {
        let cycle = tx.prepare_cached(
            "SELECT c.account,c.window,c.started_ms,c.ended_obs_id,c.cycle_reset_at,c.requests,c.snapshots
             FROM quota_cycle_estimates c
             JOIN quota_reset_events e ON e.account=c.account AND e.window=c.window
                 AND e.obs_id=c.ended_obs_id AND e.cycle_id=c.id
             JOIN quota_obs q ON q.id=e.obs_id AND q.account=c.account
             WHERE c.id=?1 AND c.requests IS NOT NULL AND c.snapshots>0",
        )?
            .query_row([id], |r| {
                Ok((
                    r.get(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, i64>(6)?,
                ))
            })
            .optional()?;
        let Some((account, window, start, end, reset, requests, snapshots)) = cycle else {
            continue;
        };
        let Some(which) = WindowKind::ALL.into_iter().find(|w| w.as_str() == window) else {
            continue;
        };
        // The original start includes any manual estimate reset effective at close;
        // today's active epoch may be much later (including after an undo).
        let data = load_cycle_since(
            tx,
            prices,
            account,
            which,
            reset,
            start << SEQ_BITS,
            Some(end),
        )?;
        if data.obs.first().map(|o| o.0 >> SEQ_BITS) != Some(start)
            || (data.obs.len() as i64) < snapshots
            || data.requests < requests
        {
            continue;
        }
        let cap = data.capacity();
        tx.execute(
            "UPDATE quota_cycle_estimates SET capacity_credits=?2,capacity_lo=?3,capacity_hi=?4,
             delta_pct=?5,credits_used=?6,over_credits=?7,coverage_gap=?8,confidence=?9,
             requests=?10,snapshots=?11,
             api_cost_usd=CASE WHEN ?12 THEN ?13 ELSE api_cost_usd END,
             over_api_usd=CASE WHEN ?12 THEN ?14 ELSE over_api_usd END WHERE id=?1",
            params![
                id,
                cap.capacity,
                cap.lo,
                cap.hi,
                data.delta_pct(),
                data.credits_used,
                data.over_credits,
                cap.coverage_gap,
                cap.confidence.as_str(),
                data.requests,
                data.obs.len() as i64,
                !prices.is_empty(),
                data.api_cost,
                data.over_api_cost
            ],
        )?;
    }
    Ok(())
}

pub(crate) struct CycleData {
    pub obs: Vec<(i64, f64)>,
    req_credits: Vec<(i64, f64)>,
    /// Included usage (额度) only; requests served after the window was full are excluded.
    credits_used: f64,
    unpriced_weight: f64,
    /// USD and credits of the included requests that have both; their ratio is the cycle's
    /// average $/credit, so requests missing either side never skew it.
    paired_usd: f64,
    paired_credits: f64,
    /// API list price of the included (额度) requests only; credit-funded ones are in over_api_cost.
    api_cost: Option<f64>,
    /// Purchased credits (点数) of requests served while the window was full.
    pub over_credits: Option<f64>,
    pub over_api_cost: Option<f64>,
    pub over_requests: i64,
    pub requests: i64,
    pub token_requests: i64,
    pub tokens: [f64; 3],
}

/// One request of a cycle, before the included / credit-funded split.
struct CycleReq {
    id: i64,
    is_prewarm: bool,
    unpriced_weight: f64,
    credits: Option<f64>,
    bought: Option<f64>,
    usd: Option<f64>,
    tokens: [f64; 3],
    own_pct: Option<f64>,
    own_full: bool,
    other_full: bool,
}

/// A window whose own snapshot on the request says it is full (and not yet reset).
fn full(pct: Option<f64>, reset: Option<i64>, at_s: i64) -> bool {
    pct.is_some_and(|p| p >= estimate::FULL_PCT) && reset.is_none_or(|r| r > at_s)
}

/// Requests served while this window, or the other one, was full: the upstream keeps
/// answering from purchased credits, so they are not included usage of this window.
/// When only the other window is full (Plus 5h at 100%), a run counts as included if this
/// window's percent still moved across it.
fn credit_funded(reqs: &[CycleReq]) -> Vec<bool> {
    let n = reqs.len();
    let mut over = vec![false; n];
    let mut i = 0;
    while i < n {
        if reqs[i].own_full {
            over[i] = true;
            i += 1;
            continue;
        }
        if !reqs[i].other_full {
            i += 1;
            continue;
        }
        let start = i;
        while i < n && !reqs[i].own_full && reqs[i].other_full {
            i += 1;
        }
        let end = if i < n { i + 1 } else { i };
        let moved = reqs[start].own_pct.is_some_and(|first| {
            reqs[start..end]
                .iter()
                .filter_map(|r| r.own_pct)
                .any(|p| p - first >= 1.0)
        });
        if !moved {
            over[start..i].iter_mut().for_each(|o| *o = true);
        }
    }
    over
}

pub(crate) fn load_cycle(
    c: &Connection,
    prices: &PriceTable,
    account_id: i64,
    which: WindowKind,
    reset: Option<i64>,
    end_exclusive: Option<i64>,
) -> rusqlite::Result<CycleData> {
    let since = crate::epoch::since(c, account_id, which)?.unwrap_or(i64::MIN);
    load_cycle_since(c, prices, account_id, which, reset, since, end_exclusive)
}

fn load_cycle_since(
    c: &Connection,
    prices: &PriceTable,
    account_id: i64,
    which: WindowKind,
    reset: Option<i64>,
    since: i64,
    end_exclusive: Option<i64>,
) -> rusqlite::Result<CycleData> {
    let (pc, rc) = which.cols();
    let (lo, hi) = match reset {
        Some(r) => (
            r - classify::RESET_TOLERANCE_S,
            r + classify::RESET_TOLERANCE_S,
        ),
        None => (i64::MIN / 4, i64::MAX / 4),
    };
    let sql = format!(
        "SELECT id, {pc} FROM quota_obs WHERE account=?1 AND {pc} IS NOT NULL AND id >= ?6 \
         AND id < ?2 AND ({rc} BETWEEN ?3 AND ?4 OR (?5 AND {rc} IS NULL)) ORDER BY id"
    );
    let mut st = c.prepare(&sql)?;
    let obs: Vec<(i64, f64)> = st
        .query_map(
            params![
                account_id,
                end_exclusive.unwrap_or(i64::MAX),
                lo,
                hi,
                reset.is_none(),
                since
            ],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?
        .collect::<rusqlite::Result<_>>()?;
    let last = obs.last().map(|(id, _)| *id).unwrap_or(0);
    // A repeated percent is not persisted as a snapshot. Include later requests
    // in the open cycle total, while fitting only costs aligned to observations.
    let end_exclusive = end_exclusive.unwrap_or_else(|| {
        reset.map_or(i64::MAX, |s| {
            s.saturating_mul(1000 << SEQ_BITS)
                .max(last.saturating_add(1))
        })
    });
    let first = obs.first().map(|(id, _)| *id).unwrap_or(end_exclusive);
    let mut names = crate::filter::LabelNames::new(c);
    let mut pricing = QueryPrices::new(prices);
    let mut rst = c.prepare(
        "SELECT r.id, coalesce(r.in_tok,0), coalesce(r.cached_tok,0), coalesce(r.cw_tok,0), \
         coalesce(r.out_tok,0), r.tier, coalesce(r.resp_model, r.model), \
         r.p_pct, r.p_reset, r.s_pct, r.s_reset, r.endpoint \
         FROM requests r \
         WHERE r.account=?1 AND r.id>=?2 AND r.id<?3 ORDER BY r.id",
    )?;
    type Row = (
        i64,
        [i64; 4],
        Option<i64>,
        Option<i64>,
        [Option<f64>; 2],
        [Option<i64>; 2],
        Option<i64>,
    );
    let rows = rst.query_map(params![account_id, first, end_exclusive], |r| {
        Ok::<Row, _>((
            r.get(0)?,
            [r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?],
            r.get(5)?,
            r.get(6)?,
            [r.get(7)?, r.get(9)?],
            [r.get(8)?, r.get(10)?],
            r.get(11)?,
        ))
    })?;
    let (own, other) = (which.index(), 1 - which.index());
    let mut reqs = Vec::new();
    for row in rows {
        let (id, [inp, cached, cw, out], tier, model, pct, rst, endpoint) = row?;
        let u = Usage {
            input: inp,
            cached,
            cache_write: cw,
            output: out,
        };
        names.load([model, tier, endpoint])?;
        let endpoint_name = endpoint.and_then(|id| names.get(&id)).map(String::as_str);
        let model_name = model.and_then(|id| names.get(&id)).map(String::as_str);
        let tier_name = tier.and_then(|id| names.get(&id)).map(String::as_str);
        let at_ms = id >> SEQ_BITS;
        let price = pricing.resolve((model, tier), at_ms, model_name, tier_name);
        let tier = pricing.tier(tier, tier_name);
        let at_s = at_ms.div_euclid(1000);
        let credits = credits::credits(model_name, tier, u);
        let unpriced_weight = if credits.is_none() && (inp > 0 || out > 0) {
            credits::credits_or_weighted(model_name, tier, u)
        } else {
            0.0
        };
        reqs.push(CycleReq {
            id,
            is_prewarm: endpoint_name == Some(crate::PREWARM_ENDPOINT),
            credits,
            unpriced_weight,
            bought: credits::purchased(model_name, tier, at_ms, u),
            usd: price.cost(u),
            tokens: [(inp - cached).max(0) as f64, cached as f64, out as f64],
            own_pct: pct[own],
            // A bounced header from the previous reset says nothing about this cycle.
            own_full: full(pct[own], rst[own], at_s)
                && (reset.is_none() || rst[own].is_none() || classify::same_reset(rst[own], reset)),
            other_full: full(pct[other], rst[other], at_s),
        });
    }
    // Replay checks the physical row count. Exclude prewarms from both
    // the funding runs and the totals only after recording that count.
    let requests = reqs.len() as i64;
    reqs.retain(|r| !r.is_prewarm);
    let over = credit_funded(&reqs);
    let mut d = CycleData {
        obs,
        req_credits: Vec::new(),
        credits_used: 0.0,
        unpriced_weight: 0.0,
        paired_usd: 0.0,
        paired_credits: 0.0,
        api_cost: None,
        over_credits: None,
        over_api_cost: None,
        over_requests: 0,
        requests,
        token_requests: 0,
        tokens: [0.0; 3],
    };
    let add = |acc: &mut Option<f64>, v: f64| *acc = Some(acc.unwrap_or(0.0) + v);
    for (r, over) in reqs.iter().zip(over) {
        if over {
            d.over_requests += 1;
            if let Some(c) = r.bought {
                add(&mut d.over_credits, c);
            }
            if let Some(usd) = r.usd {
                add(&mut d.over_api_cost, usd);
            }
            continue;
        }
        // Legacy weighted-token estimates exclude the request observing the last snapshot.
        if r.id < last {
            d.token_requests += 1;
            for (t, v) in d.tokens.iter_mut().zip(r.tokens) {
                *t += v;
            }
        }
        if let Some(usd) = r.usd {
            add(&mut d.api_cost, usd);
        }
        if let Some(c) = r.credits {
            d.req_credits.push((r.id, c));
            d.credits_used += c;
        } else {
            d.unpriced_weight += r.unpriced_weight;
        }
        if let (Some(usd), Some(c)) = (r.usd, r.credits) {
            d.paired_usd += usd;
            d.paired_credits += c;
        }
    }
    Ok(d)
}

impl CycleData {
    pub fn capacity(&self) -> Capacity {
        if self.unpriced_weight > 0.0
            && (self.credits_used <= 0.0
                || self.unpriced_weight / (self.credits_used + self.unpriced_weight)
                    >= UNPRICED_SHARE_LIMIT)
        {
            return Capacity {
                capacity: None,
                remaining: None,
                lo: (self.credits_used > 0.0).then_some(self.credits_used),
                hi: None,
                credits_used: self.credits_used,
                coverage_gap: false,
                confidence: Confidence::Unpriced,
            };
        }
        let full = self
            .obs
            .last()
            .is_some_and(|(_, p)| *p >= estimate::FULL_PCT);
        // Censored snapshots (window full) carry no percent information for the slope.
        let obs: Vec<(i64, f64)> = self
            .obs
            .iter()
            .copied()
            .filter(|(_, p)| *p < estimate::FULL_PCT)
            .collect();
        estimate::estimate(
            &estimate::points_from(&obs, &self.req_credits),
            self.credits_used,
            full,
        )
    }

    fn delta_pct(&self) -> Option<f64> {
        self.obs
            .first()
            .zip(self.obs.last())
            .map(|(a, b)| b.1 - a.1)
    }

    pub fn api_cost(&self) -> Option<f64> {
        self.api_cost
    }
    /// Average API list price per included credit of this cycle.
    pub fn usd_per_credit(&self) -> Option<f64> {
        (self.paired_credits > 0.0).then(|| self.paired_usd / self.paired_credits)
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ResetEvent {
    pub id: i64,
    pub window: String,
    pub kind: String,
    pub at_ms: i64,
    pub prev_pct: Option<f64>,
    pub next_pct: Option<f64>,
    pub prev_reset: Option<i64>,
    pub next_reset: Option<i64>,
    pub card_source: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct CycleRow {
    pub id: Option<i64>,
    pub window: String,
    pub started_ms: i64,
    pub ended_ms: i64,
    pub cycle_reset_at: Option<i64>,
    pub close_kind: String,
    pub capacity_credits: Option<f64>,
    pub capacity_lo: Option<f64>,
    pub capacity_hi: Option<f64>,
    pub delta_pct: Option<f64>,
    pub credits_used: Option<f64>,
    /// API list price of the included (额度) requests; 点数-funded ones are in over_api_usd.
    /// Cycles closed before v19 have no split and may include them.
    pub api_cost_usd: Option<f64>,
    pub requests: Option<i64>,
    pub snapshots: Option<i64>,
    pub coverage_gap: bool,
    pub confidence: String,
    pub card_source: Option<String>,
    /// `ok` / `up` / `down` vs the median of earlier closed cycles; null if not enough history.
    pub trend: Option<&'static str>,
    pub open: bool,
    /// Purchased credits (点数) used while the window was full; None before v19.
    pub over_credits: Option<f64>,
    pub over_api_usd: Option<f64>,
    /// Ended before the active manual reset of this window: kept, not used for trends.
    pub archived: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct AccountHistory {
    pub account: String,
    pub from_ms: i64,
    pub to_ms: i64,
    pub events: Vec<ResetEvent>,
    pub cycles: Vec<CycleRow>,
    /// Manual estimate resets: active ones and those still undoable.
    pub epochs: Vec<crate::epoch::EpochRow>,
}

/// Persisted events + cycles in `[from_ms, to_ms]`, plus the in-progress cycle when present.
pub(crate) fn history(
    c: &Connection,
    prices: &PriceTable,
    account: Option<&str>,
    from_ms: i64,
    to_ms: i64,
) -> Result<Vec<AccountHistory>, UsageError> {
    let mut names = crate::filter::LabelNames::new(c);
    let acct_id = match account {
        Some(n) => match crate::filter::label_id(c, n)? {
            Some(id) => Some(id),
            None => {
                return Ok(vec![AccountHistory {
                    account: n.to_string(),
                    from_ms,
                    to_ms,
                    events: vec![],
                    cycles: vec![],
                    epochs: vec![],
                }]);
            }
        },
        None => None,
    };
    let mut ev_st = c.prepare(
        "SELECT id,account,window,kind,at_ms,prev_pct,next_pct,prev_reset,next_reset,card_source \
         FROM quota_reset_events WHERE at_ms>=?1 AND at_ms<=?2 AND (?3 IS NULL OR account=?3) \
         AND kind != 'idle_slide' ORDER BY at_ms, id",
    )?;
    let ev_rows: Vec<(i64, ResetEvent)> = ev_st
        .query_map(params![from_ms, to_ms, acct_id], |r| {
            Ok((
                r.get::<_, i64>(1)?,
                ResetEvent {
                    id: r.get(0)?,
                    window: r.get(2)?,
                    kind: r.get(3)?,
                    at_ms: r.get(4)?,
                    prev_pct: r.get(5)?,
                    next_pct: r.get(6)?,
                    prev_reset: r.get(7)?,
                    next_reset: r.get(8)?,
                    card_source: r.get(9)?,
                },
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut cy_st = c.prepare(
        "SELECT id,account,window,started_ms,ended_ms,cycle_reset_at,close_kind,\
         capacity_credits,capacity_lo,capacity_hi,delta_pct,credits_used,api_cost_usd,\
         requests,snapshots,coverage_gap,confidence,card_source,over_credits,over_api_usd,ended_obs_id \
         FROM quota_cycle_estimates WHERE ended_ms>=?1 AND ended_ms<=?2 \
         AND (?3 IS NULL OR account=?3) ORDER BY ended_ms, id",
    )?;
    let cy_rows: Vec<(i64, CycleRow, i64)> = cy_st
        .query_map(params![from_ms, to_ms, acct_id], |r| {
            Ok((
                r.get::<_, i64>(1)?,
                CycleRow {
                    id: Some(r.get(0)?),
                    window: r.get(2)?,
                    started_ms: r.get(3)?,
                    ended_ms: r.get(4)?,
                    cycle_reset_at: r.get(5)?,
                    close_kind: r.get(6)?,
                    capacity_credits: r.get(7)?,
                    capacity_lo: r.get(8)?,
                    capacity_hi: r.get(9)?,
                    delta_pct: r.get(10)?,
                    credits_used: r.get(11)?,
                    api_cost_usd: r.get(12)?,
                    requests: r.get(13)?,
                    snapshots: r.get(14)?,
                    coverage_gap: r.get::<_, i64>(15)? != 0,
                    confidence: r.get(16)?,
                    card_source: r.get(17)?,
                    trend: None,
                    open: false,
                    over_credits: r.get(18)?,
                    over_api_usd: r.get(19)?,
                    archived: false,
                },
                r.get(20)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;

    names.load(
        ev_rows
            .iter()
            .map(|(id, _)| Some(*id))
            .chain(cy_rows.iter().map(|(id, ..)| Some(*id))),
    )?;
    let mut accounts = c.prepare_cached(
        "SELECT DISTINCT account FROM quota_obs WHERE (?1 IS NULL OR account=?1)",
    )?;
    let targets = accounts
        .query_map([acct_id], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    names.load(targets.iter().copied().map(Some))?;
    let mut by = BTreeMap::new();
    let blank = |id: i64| AccountHistory {
        account: names.get(&id).cloned().unwrap_or_default(),
        from_ms,
        to_ms,
        events: vec![],
        cycles: vec![],
        epochs: vec![],
    };
    for (id, e) in ev_rows {
        by.entry(id).or_insert_with(|| blank(id)).events.push(e);
    }
    let mut cycles = BTreeMap::<i64, Vec<(CycleRow, Regime)>>::new();
    for (id, row, end) in cy_rows {
        let regime = closed_regime(c, id, &row, end)?;
        cycles.entry(id).or_default().push((row, regime));
    }
    let now = crate::now_ms();
    // In-progress cycle for each (requested) account that has a latest snapshot.
    for id in targets {
        // Keep an account with a recent estimate reset listed so the reset can be undone.
        if !crate::epoch::rows(c, id, now)?.is_empty() {
            by.entry(id).or_insert_with(|| blank(id));
        }
        for which in WindowKind::ALL {
            if let Some((open, regime)) = open_cycle(c, prices, id, which)? {
                if open.ended_ms >= from_ms && open.started_ms <= to_ms {
                    cycles.entry(id).or_default().push((open, regime));
                }
            }
        }
    }
    for (id, mut rows) in cycles {
        for which in WindowKind::ALL {
            if let Some(from) = crate::epoch::since(c, id, which)? {
                let from_ms = from >> SEQ_BITS;
                for (cy, _) in &mut rows {
                    if cy.window == which.as_str() {
                        cy.archived = !cy.open && cy.ended_ms < from_ms;
                    }
                }
            }
        }
        apply_trend(&mut rows);
        by.entry(id).or_insert_with(|| blank(id)).cycles =
            rows.into_iter().map(|(c, _)| c).collect();
    }
    for (id, h) in &mut by {
        h.epochs = crate::epoch::rows(c, *id, now)?;
    }
    Ok(by.into_values().collect())
}

// Plan and duration are private comparison keys, not part of CycleRow.
type Regime = (Option<String>, Option<i64>);

fn win_col(which: WindowKind) -> &'static str {
    match which {
        WindowKind::Primary => "p_win",
        WindowKind::Secondary => "s_win",
    }
}

fn closed_regime(
    c: &Connection,
    account: i64,
    row: &CycleRow,
    end: i64,
) -> rusqlite::Result<Regime> {
    // The closing observation already belongs to the next plan/window.
    let Some(which) = WindowKind::ALL
        .into_iter()
        .find(|w| w.as_str() == row.window)
    else {
        return Ok(Regime::default());
    };
    let (pc, rc) = which.cols();
    let win = win_col(which);
    let mut st = c.prepare_cached(&format!(
        "SELECT (SELECT name FROM labels WHERE id=q.plan), {win} FROM quota_obs q
         WHERE account=?1 AND id>=?2 AND id<?3 AND {pc} IS NOT NULL
         AND (?4 IS NULL OR {rc} BETWEEN ?4-?5 AND ?4+?5) ORDER BY id DESC LIMIT 1"
    ))?;
    Ok(st
        .query_row(
            params![
                account,
                row.started_ms << SEQ_BITS,
                end,
                row.cycle_reset_at,
                classify::RESET_TOLERANCE_S
            ],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .unwrap_or_default())
}

fn open_cycle(
    c: &Connection,
    prices: &PriceTable,
    account_id: i64,
    which: WindowKind,
) -> Result<Option<(CycleRow, Regime)>, UsageError> {
    let (pc, rc) = which.cols();
    let win = win_col(which);
    let latest: Option<(i64, Option<i64>, Regime)> = c
        .query_row(
            &format!(
                "SELECT id, {rc}, (SELECT name FROM labels WHERE id=q.plan), {win}
                 FROM quota_obs q WHERE account=?1 AND {pc} IS NOT NULL ORDER BY id DESC LIMIT 1"
            ),
            [account_id],
            |r| Ok((r.get(0)?, r.get(1)?, (r.get(2)?, r.get(3)?))),
        )
        .optional()?;
    let Some((last_id, reset, regime)) = latest else {
        return Ok(None);
    };
    // Already closed at this snapshot.
    let window = which.as_str();
    let closed: bool = c
        .query_row(
            "SELECT 1 FROM quota_cycle_estimates WHERE account=?1 AND window=?2 AND ended_obs_id=?3",
            params![account_id, window, last_id],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    if closed {
        return Ok(None);
    }
    let data = load_cycle(c, prices, account_id, which, reset, None)?;
    let cap = data.capacity();
    let since = crate::epoch::since(c, account_id, which)?.unwrap_or(i64::MIN);
    let Some(&(start_id, _)) = data.obs.first() else {
        return Ok(None);
    };
    // Right after an estimate reset the cycle has one snapshot and no usage yet; still list it
    // (as 估算中) so the reset is visible.
    if start_id == last_id && cap.credits_used <= 0.0 && since == i64::MIN {
        return Ok(None);
    }
    let row = CycleRow {
        id: None,
        window: window.to_string(),
        started_ms: start_id >> SEQ_BITS,
        ended_ms: last_id >> SEQ_BITS,
        cycle_reset_at: reset,
        close_kind: "open".into(),
        capacity_credits: cap.capacity,
        capacity_lo: cap.lo,
        capacity_hi: cap.hi,
        delta_pct: data.delta_pct(),
        credits_used: Some(cap.credits_used),
        api_cost_usd: data.api_cost(),
        requests: Some(data.requests),
        snapshots: None,
        coverage_gap: cap.coverage_gap,
        confidence: cap.confidence.as_str().into(),
        card_source: None,
        trend: None,
        open: true,
        over_credits: data.over_credits,
        over_api_usd: data.over_api_cost,
        archived: false,
    };
    Ok(Some((row, regime)))
}

fn apply_trend(cycles: &mut [(CycleRow, Regime)]) {
    let mut seen = HashSet::new();
    let mut hist = HashMap::new();
    for (row, (plan, minutes)) in cycles {
        if row.archived || row.close_kind == "limit_change" {
            continue;
        }
        // Closed rows arrive in end order. Later closes for the same start
        // may already include requests from the next cycle.
        let window = row.window.as_str();
        if !row.open && !seen.insert((window, row.started_ms)) {
            continue;
        }
        let (Some(cap), Some(minutes)) = (row.capacity_credits, *minutes) else {
            continue;
        };
        let previous = hist
            .entry((window, plan.as_deref(), minutes))
            .or_insert_with(Vec::new);
        row.trend = estimate::median(previous).and_then(|m| estimate::trend_flag(cap, m));
        if !row.open {
            previous.push(cap);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::tests::cfg;
    use crate::{Record, Recorder, Transport};

    fn card_receipt(c: &Connection, ms: i64, key: &str) {
        c.execute(
            "INSERT INTO reset_consume(account,redeem_request_id,key,started_ms,finished_ms,status,code) \
             VALUES ('a',?1,?2,?1,?1,'done','reset')",
            params![ms, key],
        )
        .unwrap();
    }

    fn card_obs(c: &mut Connection, ms: i64, primary: f64, secondary: f64, reset: i64) {
        // Read the previous snapshot from disk, including after reopening the database.
        let old = c
            .query_row(
                "SELECT p_pct,s_pct,p_reset,s_reset FROM quota_obs WHERE account=1 ORDER BY id DESC LIMIT 1",
                [],
                |r| Ok(QuotaObs {
                    p_pct: r.get(0)?, s_pct: r.get(1)?, p_reset: r.get(2)?, s_reset: r.get(3)?,
                    p_window_min: Some(300), s_window_min: Some(10080), ..Default::default()
                }),
            )
            .optional()
            .unwrap();
        let obs = QuotaObs {
            p_pct: Some(primary),
            s_pct: Some(secondary),
            p_reset: Some(reset),
            s_reset: Some(reset),
            p_window_min: Some(300),
            s_window_min: Some(10080),
            ..Default::default()
        };
        let id = ms << SEQ_BITS;
        let tx = c.transaction().unwrap();
        tx.execute(
            "INSERT INTO quota_obs(id,account,p_pct,p_reset,p_win,s_pct,s_reset,s_win) \
             VALUES (?1,1,?2,?3,300,?4,?3,10080)",
            params![id, primary, reset, secondary],
        )
        .unwrap();
        on_new_obs(&tx, &PriceTable::default(), 1, "a", id, old.as_ref(), &obs).unwrap();
        tx.commit().unwrap();
    }

    fn successful_card_once_per_window(key: &str, kind: &str, staged: bool) {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("history.db");
        let mut c = crate::schema::open_rw(&path).unwrap();
        c.execute("INSERT INTO labels(id,name) VALUES (1,'a')", [])
            .unwrap();
        let base = 1_800_000_000_000;
        let reset = base / 1000 + 18_000;
        // Give the older receipt a different source to verify that the latest wins;
        // the older success must not become a fallback once the latest is used.
        let older_key = if key == "(auto)" { "manual" } else { "(auto)" };
        card_receipt(&c, base - 10_000, older_key);
        card_receipt(&c, base, key);
        for (i, (p, s, r)) in [
            (65.2, 70.0, reset),
            (65.2, 70.0, if staged { reset + 600 } else { reset }),
            (0.0, 70.0, reset + 600),
            (10.0, 0.0, reset + 600),
            (5.0, 10.0, reset + 600),
            (5.0, 5.0, reset + 600),
        ]
        .into_iter()
        .enumerate()
        {
            if i == 3 {
                drop(c);
                c = crate::schema::open_rw(&path).unwrap();
            }
            card_obs(&mut c, base + i as i64 * 10_000, p, s, r);
        }
        let events = |c: &Connection| -> Vec<(String, String)> {
            c.prepare("SELECT window,kind FROM quota_reset_events ORDER BY obs_id,window")
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        let mut expected = vec![
            ("primary".into(), kind.into()),
            ("secondary".into(), kind.into()),
            ("primary".into(), "limit_change".into()),
            ("secondary".into(), "limit_change".into()),
        ];
        assert_eq!(
            events(&c),
            expected,
            "one receipt per window, no fallback to older receipts"
        );
        let cycles = |c: &Connection| {
            c.query_row("SELECT count(*) FROM quota_cycle_estimates", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap()
        };
        assert_eq!(cycles(&c), 2);

        // A genuinely new consumption can explain another reset in both windows.
        card_obs(&mut c, base + 60_000, 30.0, 40.0, reset + 600);
        card_receipt(&c, base + 70_000, key);
        card_obs(&mut c, base + 80_000, 0.0, 0.0, reset + 1200);
        expected.extend([
            ("primary".into(), kind.into()),
            ("secondary".into(), kind.into()),
        ]);
        assert_eq!(events(&c), expected);
        assert_eq!(cycles(&c), 4);
    }

    #[test]
    fn manual_card_is_attributed_once_per_window_across_reopen() {
        successful_card_once_per_window("manual", "manual_card", false);
    }

    #[test]
    fn auto_card_is_attributed_once_per_window_across_reopen() {
        successful_card_once_per_window("(auto)", "auto_card", false);
    }

    #[test]
    fn staged_manual_card_is_attributed_once_per_window_across_reopen() {
        successful_card_once_per_window("manual", "manual_card", true);
    }

    #[test]
    fn staged_auto_card_is_attributed_once_per_window_across_reopen() {
        successful_card_once_per_window("(auto)", "auto_card", true);
    }

    #[test]
    fn failed_cycle_write_rolls_back_receipt_claim_with_observation() {
        let d = tempfile::tempdir().unwrap();
        let mut c = crate::schema::open_rw(&d.path().join("history.db")).unwrap();
        let base = 1_800_000_000_000;
        let reset = base / 1000 + 18_000;
        card_receipt(&c, base, "manual");
        card_obs(&mut c, base, 65.2, 70.0, reset);
        // Fail after the primary close succeeds, so both the first claim and the
        // second window's in-progress writes must roll back with the observation.
        c.execute_batch(
            "CREATE TEMP TRIGGER fail_cycle BEFORE INSERT ON quota_cycle_estimates
            WHEN NEW.window='secondary' BEGIN SELECT RAISE(ABORT,'injected cycle failure'); END;",
        )
        .unwrap();
        let old = QuotaObs {
            p_pct: Some(65.2),
            s_pct: Some(70.0),
            p_reset: Some(reset),
            s_reset: Some(reset),
            ..Default::default()
        };
        let new = QuotaObs {
            p_pct: Some(0.0),
            s_pct: Some(0.0),
            p_reset: Some(reset + 600),
            s_reset: Some(reset + 600),
            ..Default::default()
        };
        let id = (base + 10_000) << SEQ_BITS;
        let tx = c.transaction().unwrap();
        tx.execute(
            "INSERT INTO quota_obs(id,account,p_pct,s_pct,p_reset,s_reset) VALUES(?1,1,0,0,?2,?2)",
            params![id, reset + 600],
        )
        .unwrap();
        let error =
            on_new_obs(&tx, &PriceTable::default(), 1, "a", id, Some(&old), &new).unwrap_err();
        assert!(error.to_string().contains("injected cycle failure"));
        tx.rollback().unwrap();
        for sql in [
            "SELECT count(*) FROM quota_reset_events",
            "SELECT count(*) FROM quota_cycle_estimates",
            "SELECT count(*) FROM reset_consume WHERE p_reset_obs_id IS NOT NULL OR s_reset_obs_id IS NOT NULL",
        ] {
            assert_eq!(c.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap(), 0);
        }
        assert_eq!(
            c.query_row("SELECT count(*) FROM quota_obs", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        c.execute_batch("DROP TRIGGER fail_cycle").unwrap();
        card_obs(&mut c, base + 10_000, 0.0, 0.0, reset + 600);
        assert_eq!(
            c.query_row(
                "SELECT count(*) FROM quota_cycle_estimates WHERE close_kind='manual_card'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            2
        );
    }

    #[test]
    fn purging_history_does_not_make_a_receipt_available_again() {
        let d = tempfile::tempdir().unwrap();
        let mut c = crate::schema::open_rw(&d.path().join("history.db")).unwrap();
        let base = 1_800_000_000_000;
        let reset = base / 1000 + 18_000;
        card_receipt(&c, base, "manual");
        card_obs(&mut c, base, 65.2, 70.0, reset);
        card_obs(&mut c, base + 10_000, 0.0, 0.0, reset + 600);
        card_obs(&mut c, base + 20_000, 10.0, 10.0, reset + 600);
        crate::write::purge_step(&mut c, base + 20_000, 100).unwrap();
        assert_eq!(
            c.query_row("SELECT count(*) FROM quota_reset_events", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        card_obs(&mut c, base + 30_000, 5.0, 5.0, reset + 600);
        assert_eq!(
            c.query_row(
                "SELECT count(*) FROM quota_reset_events WHERE kind='limit_change'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            2
        );
        assert_eq!(
            c.query_row("SELECT count(*) FROM quota_cycle_estimates", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    fn snap(r: &Recorder, ms: i64, acct: &str, model: &str, out: i64, p: f64, reset: i64) {
        let mut x = Record::new(r.ids.next_at(ms), Transport::Sse, "responses");
        x.account = Some(acct.into());
        x.model = Some(model.into());
        x.status = 200;
        x.input_tokens = Some(100_000);
        x.cached_tokens = Some(0);
        x.output_tokens = Some(out);
        x.quota = Some(QuotaObs {
            plan: Some("plus".into()),
            p_pct: Some(p),
            p_reset: Some(reset),
            p_window_min: Some(300),
            ..Default::default()
        });
        assert!(r.record(x));
    }

    #[test]
    fn reset_bounce_does_not_reopen_a_closed_cycle() {
        use crate::write::{insert_batch, insert_quota, WriterState};
        let base = 1_800_000_000_000_i64;
        let prices = PriceTable::default();
        for old in [base / 1000 - 600, base / 1000 + 600] {
            let new = base / 1000 + 18_000;
            for mode in ["batch", "separate", "management"] {
                let d = tempfile::tempdir().unwrap();
                let path = d.path().join("history.db");
                let mut c = crate::schema::open_rw(&path).unwrap();
                let mut ws = WriterState::new("test".into());
                let row = |i: i64, pct, reset, secondary| {
                    let mut r =
                        Record::new((base + i * 1000) << SEQ_BITS, Transport::Ws, "responses");
                    r.account = Some("a".into());
                    r.model = Some("gpt-6.1-sol".into());
                    r.output_tokens = Some(40_000);
                    r.status = 200;
                    r.quota = Some(QuotaObs {
                        plan: Some("plus".into()),
                        p_pct: Some(pct),
                        p_reset: Some(reset),
                        p_window_min: Some(300),
                        s_pct: Some(secondary),
                        s_reset: Some(new + 604800),
                        s_window_min: Some(10080),
                        ..Default::default()
                    });
                    r
                };
                let rows = [
                    row(0, 61.0, old, 10.0),
                    row(1, 0.0, new, 10.0),
                    row(2, 61.0, old, 12.0),
                    row(3, 1.0, new, 12.0),
                ];
                for chunk in rows.chunks(if mode == "batch" { 4 } else { 1 }) {
                    let tx = c.transaction().unwrap();
                    let r = &chunk[0];
                    if mode == "management" && r.id != rows[0].id {
                        let snap = crate::QuotaSnapshot {
                            id: r.id,
                            account: "a".into(),
                            observer: "manual".into(),
                            attempt_at_ms: None,
                            obs: r.quota.clone().unwrap(),
                        };
                        insert_quota(&tx, &mut ws, &[snap], &prices).unwrap();
                    } else {
                        insert_batch(&tx, &mut ws, chunk, &prices).unwrap();
                    }
                    tx.commit().unwrap();
                }
                drop(c);
                let mut c = crate::schema::open_rw(&path).unwrap();
                let h = history(&c, &prices, Some("a"), 0, i64::MAX).unwrap();
                assert_eq!(h[0].events.len(), 1, "{mode} old={old}: {:?}", h[0].events);
                let closed: Vec<_> = h[0].cycles.iter().filter(|c| !c.open).collect();
                assert_eq!(closed.len(), 1);
                assert_eq!(closed[0].credits_used, Some(10.0));
                let q = crate::quota::quota(&c, &Default::default(), &prices, base + 4000).unwrap();
                assert_eq!(q[0].primary.resets_at, Some(new));
                assert_eq!(q[0].primary.used_pct, Some(1.0));
                let bounced: (i64, f64, f64) = c
                    .query_row(
                        "SELECT p_reset,p_pct,s_pct FROM quota_obs WHERE id=?1",
                        [rows[2].id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .unwrap();
                assert_eq!(bounced, (new, 0.0, 12.0));

                let tx = c.transaction().unwrap();
                insert_batch(
                    &tx,
                    &mut WriterState::new("test".into()),
                    &[row(4, 0.0, new + 18000, 12.0)],
                    &prices,
                )
                .unwrap();
                tx.commit().unwrap();
                let h = history(&c, &prices, Some("a"), 0, i64::MAX).unwrap();
                assert_eq!(h[0].cycles.iter().filter(|c| !c.open).count(), 2);
            }
        }
    }

    #[test]
    fn apply_trend_dedupes_earliest_close_and_isolates_regimes() {
        let d = tempfile::tempdir().unwrap();
        let c = crate::schema::open_rw(&d.path().join("history.db")).unwrap();
        c.execute(
            "INSERT INTO labels(id,name) VALUES
             (1,'a'),(2,'plus'),(3,'free'),(4,'pro'),(5,'gpt-6.1-sol')",
            [],
        )
        .unwrap();
        // A boundary snapshot belongs to the next cycle. Both cycles
        // starting at 80 and 85 lack observations. The cycle at 90 is open.
        for (start, plan, minutes) in [
            (10, 2, 10080),
            (20, 2, 10080),
            (30, 2, 10080),
            (40, 3, 43200),
            (50, 2, 10080),
            (60, 4, 10080),
            (70, 4, 43200),
            (90, 3, 43200),
        ] {
            c.execute(
                "INSERT INTO quota_obs(id,account,plan,p_pct,p_reset,p_win)
                       VALUES (?1,1,?2,0,?3,?4)",
                params![(start as i64) << SEQ_BITS, plan, start * 1000, minutes],
            )
            .unwrap();
        }
        for (start, end, cap, kind) in [
            (10, 20, 100, "natural"),
            (20, 22, 900, "limit_change"),
            (20, 30, 300, "natural"),
            (20, 31, 500, "natural"),
            (20, 32, 600, "natural"),
            (30, 40, 160, "natural"),
            (40, 50, 10, "natural"),
            (50, 60, 160, "natural"),
            (60, 70, 20, "natural"),
            (70, 80, 50, "natural"),
            (80, 85, 900, "natural"),
            (85, 90, 900, "natural"),
        ] {
            c.execute(
                "INSERT INTO quota_cycle_estimates(account,window,started_ms,ended_ms,
                       ended_obs_id,cycle_reset_at,close_kind,capacity_credits,confidence)
                       VALUES (1,'primary',?1,?2,?3,?4,?5,?6,'ok')",
                params![
                    start,
                    end,
                    (end as i64) << SEQ_BITS,
                    start * 1000,
                    kind,
                    cap
                ],
            )
            .unwrap();
        }
        // Open Free cycle with 1 credit over 10% matches the earlier Free cycle.
        c.execute(
            "INSERT INTO requests(id,account,model,transport,status,retries,switches,duration_ms,out_tok)
             VALUES (?1,1,5,2,200,0,0,1,4000)",
            [90_i64 << SEQ_BITS],
        )
        .unwrap();
        c.execute(
            "INSERT INTO quota_obs(id,account,plan,p_pct,p_reset,p_win)
                   VALUES (?1,1,3,10,90000,43200)",
            [91_i64 << SEQ_BITS],
        )
        .unwrap();
        let h = history(&c, &PriceTable::default(), Some("a"), 0, 100).unwrap();
        let cycles = &h[0].cycles;
        let trend = |end| cycles.iter().find(|c| c.ended_ms == end).unwrap().trend;
        assert_eq!(trend(40), Some("ok"), "160 vs median(100, 300)");
        assert_eq!(trend(30), Some("up"));
        for end in [22, 31, 32, 50, 70, 80, 85, 90] {
            assert_eq!(trend(end), None, "end {end}");
        }
        assert_eq!(trend(60), Some("ok"));
        assert_eq!(trend(91), Some("ok"));
    }

    #[tokio::test]
    async fn one_write_per_cycle_close() {
        let d = tempfile::tempdir().unwrap();
        let r = Recorder::open_as(&cfg(d.path()), "host-a").unwrap();
        // A scheduled reset in the past so the next snapshot is "due".
        let old_reset = crate::now_ms() / 1000 - 60;
        let t0 = crate::now_ms() - 120_000;
        let new_reset = crate::now_ms() / 1000 + 300 * 60;
        snap(&r, t0, "a", "gpt-6.1-sol", 1_000, 10.0, old_reset);
        snap(&r, t0 + 20_000, "a", "gpt-6.1-sol", 1_000, 25.0, old_reset);
        snap(&r, t0 + 40_000, "a", "gpt-6.1-sol", 1_000, 50.0, old_reset);
        snap(&r, t0 + 60_000, "a", "gpt-6.1-sol", 1_000, 2.0, new_reset);
        r.flush_blocking().unwrap();

        let c = crate::schema::open_ro(&d.path().join("u.db")).unwrap();
        let events: i64 = c
            .query_row("SELECT count(*) FROM quota_reset_events", [], |x| x.get(0))
            .unwrap();
        let cycles: i64 = c
            .query_row("SELECT count(*) FROM quota_cycle_estimates", [], |x| {
                x.get(0)
            })
            .unwrap();
        assert_eq!(events, 1, "one event for the primary reset");
        assert_eq!(cycles, 1, "one estimate row written with the event");
        let kind: String = c
            .query_row("SELECT kind FROM quota_reset_events", [], |x| x.get(0))
            .unwrap();
        assert_eq!(kind, "natural");

        // Unchanged refresh must not write another close.
        assert!(r.observe_quota(
            "a",
            "manual",
            QuotaObs {
                plan: Some("plus".into()),
                p_pct: Some(2.0),
                p_reset: Some(new_reset),
                p_window_min: Some(300),
                ..Default::default()
            },
        ));
        r.flush_blocking().unwrap();
        let events2: i64 = c
            .query_row("SELECT count(*) FROM quota_reset_events", [], |x| x.get(0))
            .unwrap();
        assert_eq!(events2, 1);

        let hist = r
            .quota_history(Some("a"), t0 - 1_000, crate::now_ms() + 1_000)
            .await
            .unwrap();
        assert_eq!(hist.len(), 1);
        assert_eq!(hist[0].events.len(), 1);
        assert!(hist[0]
            .cycles
            .iter()
            .any(|c| !c.open && c.close_kind == "natural"));
        r.shutdown();
    }

    #[tokio::test]
    async fn idle_slide_and_limit_change() {
        let d = tempfile::tempdir().unwrap();
        let r = Recorder::open_as(&cfg(d.path()), "host-a").unwrap();
        let reset = crate::now_ms() / 1000 + 10_000;
        let t0 = crate::now_ms() - 60_000;
        // only resets_at moved
        snap(&r, t0, "a", "gpt-6.1-sol", 100, 40.0, reset);
        snap(&r, t0 + 10, "a", "gpt-6.1-sol", 100, 40.0, reset + 400);
        r.flush_blocking().unwrap();
        let c = crate::schema::open_ro(&d.path().join("u.db")).unwrap();
        let n: i64 = c
            .query_row("SELECT count(*) FROM quota_reset_events", [], |x| x.get(0))
            .unwrap();
        assert_eq!(n, 0, "idle slide is not persisted as a reset");

        // percent halved, same resets_at → limit change
        snap(&r, t0 + 20, "a", "gpt-6.1-sol", 100, 20.0, reset + 410);
        r.flush_blocking().unwrap();
        let c = crate::schema::open_ro(&d.path().join("u.db")).unwrap();
        let kind: String = c
            .query_row("SELECT kind FROM quota_reset_events", [], |x| x.get(0))
            .unwrap();
        assert_eq!(kind, "limit_change");
        let cycles: i64 = c
            .query_row("SELECT count(*) FROM quota_cycle_estimates", [], |x| {
                x.get(0)
            })
            .unwrap();
        assert_eq!(
            cycles, 0,
            "a limit change is an event inside the cycle, not a close"
        );
        r.shutdown();
    }

    #[tokio::test]
    async fn card_expiry_does_not_write_reset_event() {
        let d = tempfile::tempdir().unwrap();
        let r = Recorder::open_as(&cfg(d.path()), "host-a").unwrap();
        let reset = crate::now_ms() / 1000 + 10_000;
        let snap = |cards: i64| QuotaObs {
            plan: Some("plus".into()),
            p_pct: Some(55.0),
            p_reset: Some(reset),
            p_window_min: Some(300),
            cards: Some(cards),
            ..Default::default()
        };
        r.observe_quota("a", "manual", snap(2));
        r.observe_quota("a", "manual", snap(1));
        r.flush_blocking().unwrap();
        let c = crate::schema::open_ro(&d.path().join("u.db")).unwrap();
        let n: i64 = c
            .query_row("SELECT count(*) FROM quota_reset_events", [], |x| x.get(0))
            .unwrap();
        assert_eq!(n, 0, "card expiry without a quota restore is not a reset");
        r.shutdown();
    }
}
