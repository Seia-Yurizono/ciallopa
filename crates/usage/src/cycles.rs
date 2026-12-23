//! Open cycles are pinned to the SQLite snapshot and both rate tables.
//! Only successful reads publish staged entries, after the pool retires its interrupt handle.
use crate::{
    credits::CreditSnapshot,
    estimate::{self, Capacity, Confidence, Point},
    filter::LabelNames,
    images::Bill,
    prices::{PriceTable, QueryPrices, Usage},
    Charge, ImageUsage, Recorder, WindowKind, SEQ_BITS,
};
use ciallopa_core::{is_long_window, AccountId, ExternalCredits, ExternalFit, Router};
use rusqlite::{Connection, OptionalExtension, Result};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

const LIMIT: usize = 16 * 1024 * 1024;
#[derive(Default)]
pub(crate) struct Cache {
    entries: HashMap<i64, Arc<Entry>>,
    bytes: usize,
}
type Resets = [Option<Option<i64>>; 2]; // absent window vs window without a reset
#[derive(Clone)]
struct Entry {
    prices: Arc<PriceTable>,
    credits: Arc<crate::credits::CreditTable>,
    generation: i64,
    last_id: i64,
    resets: Resets,
    data: [CycleData; 2],
}
impl Entry {
    fn size(&self) -> usize {
        std::mem::size_of::<Self>()
            + 128
            + self
                .data
                .iter()
                .map(|d| {
                    d.obs.capacity() * 16
                        + (d.ledger.points.capacity()
                            + d.tail.as_ref().map_or(0, |t| t.included.points.capacity()))
                            * std::mem::size_of::<Point>()
                })
                .sum::<usize>()
    }
}
pub(crate) struct Read {
    router: Option<Arc<dyn Router>>,
    cache: Arc<Mutex<Cache>>,
    prices: Arc<PriceTable>,
    rates: CreditSnapshot,
    pending: Vec<(i64, Arc<Entry>)>,
    bytes: usize,
}
impl Read {
    #[cfg(test)]
    pub fn test(prices: &PriceTable) -> Self {
        Self::new(Default::default(), Arc::new(prices.clone()))
    }
    pub fn new(cache: Arc<Mutex<Cache>>, prices: Arc<PriceTable>) -> Self {
        Self {
            router: None,
            cache,
            prices,
            rates: CreditSnapshot::new(),
            pending: Vec::new(),
            bytes: 0,
        }
    }
    pub fn for_recorder(rec: &Recorder) -> Self {
        Self {
            router: rec.cycle_share.get().map(|source| source.router.clone()),
            ..Self::new(rec.cycles.clone(), rec.prices())
        }
    }

    /// The cached SQLite scan never owns a manual adjustment. Read it from
    /// the same live cycle that enforces the key limits, even on a cache hit.
    pub fn external(
        &self,
        account: Option<&AccountId>,
        minutes: Option<i64>,
        reset: Option<i64>,
    ) -> Option<ExternalCredits> {
        if !is_long_window(minutes) {
            return None;
        }
        let reset_ms = reset?.saturating_mul(1000);
        if reset_ms <= crate::now_ms() {
            return None;
        }
        self.router.as_ref()?.external_credits(account?, reset_ms)
    }
    pub fn publish(self) {
        if self.pending.is_empty() {
            return;
        }
        let mut cache = self.cache.lock().expect("cycle cache");
        for (id, entry) in self.pending {
            if let Some(old) = cache.entries.remove(&id) {
                cache.bytes -= old.size()
            }
            let bytes = entry.size();
            if cache.bytes + bytes > LIMIT {
                cache.entries.clear();
                cache.bytes = 0;
            }
            cache.entries.insert(id, entry);
            cache.bytes += bytes;
        }
    }
    pub fn load(&mut self, c: &Connection, id: i64, resets: Resets) -> Result<View> {
        let revision = c
            .prepare_cached("SELECT last_id,generation FROM cycle_revision WHERE account=?")?
            .query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let (last_id, generation) = revision.unwrap_or((i64::MAX, 0));
        let cached = self
            .cache
            .lock()
            .expect("cycle cache")
            .entries
            .get(&id)
            .cloned()
            .filter(|e| {
                e.generation == generation
                    && e.last_id <= last_id
                    && e.resets == resets
                    // A later observation can extend the scan past a nominal reset.
                    && (e.last_id==last_id || resets.iter().flatten().flatten().all(|s| *s>(e.last_id>>SEQ_BITS)/1000))
                    && Arc::ptr_eq(&e.prices, &self.prices)
                    && Arc::ptr_eq(&e.credits, &self.rates.table)
            });
        if let Some(e) = &cached {
            if e.last_id == last_id {
                return Ok(View(e.clone()));
            }
        }
        let mut data = cached.as_ref().map(|e| e.data.clone()).unwrap_or_default();
        let from = cached.map_or(0, |e| e.last_id.saturating_add(1));
        scan(
            c,
            &self.prices,
            &mut self.rates,
            id,
            resets,
            from,
            None,
            &mut data,
        )?;
        let entry = Arc::new(Entry {
            prices: self.prices.clone(),
            credits: self.rates.table.clone(),
            generation,
            last_id,
            resets,
            data,
        });
        let bytes = entry.size();
        if revision.is_some() && self.bytes + bytes <= LIMIT {
            self.bytes += bytes;
            self.pending.push((id, entry.clone()));
        }
        Ok(View(entry))
    }
}
pub(crate) struct View(Arc<Entry>);
impl std::ops::Deref for View {
    type Target = [CycleData; 2];
    fn deref(&self) -> &Self::Target {
        &self.0.data
    }
}

#[derive(Default, Clone, Debug, PartialEq)]
struct Ledger {
    credits: f64,
    fitting_credits: Option<f64>,
    unpriced: f64,
    paired_usd: f64,
    paired_credits: f64,
    api: Option<f64>,
    over: Option<f64>,
    over_api: Option<f64>,
    included: i64,
    sampled: i64,
    points: Vec<Point>,
}
impl Ledger {
    fn charge(&mut self, r: Charge, over: bool) {
        let add = |total: &mut Option<f64>, value: Option<f64>| {
            if let Some(v) = value {
                *total.get_or_insert(0.) += v
            }
        };
        if over {
            add(&mut self.over, r.purchased);
            add(&mut self.over_api, r.usd);
            return;
        }
        self.included += 1;
        add(&mut self.api, r.usd);
        self.credits += r.included.unwrap_or(0.);
        // A censored prefix precedes the origin of the fitted observations.
        if let Some(total) = &mut self.fitting_credits {
            *total += r.included.unwrap_or(0.);
        }
        if r.included.is_none() {
            self.unpriced += r.weight;
        }
        if let (Some(c), Some(p)) = (r.included, r.usd) {
            self.paired_usd += p;
            self.paired_credits += c
        }
    }
    fn observe(&mut self, pct: f64) {
        self.sampled = self.included;
        if pct < estimate::FULL_PCT {
            self.points.push(Point {
                pct,
                credits: *self.fitting_credits.get_or_insert(0.),
            })
        }
    }
}

// Until the other-full run moves by one point, both answers are possible.
// Keep a second ledger only for the unresolved suffix. The very first row
// outside the run still votes before we finalize the preceding rows.
#[derive(Clone, Debug, PartialEq)]
struct Tail {
    first: Option<f64>,
    start: usize,
    included: Ledger,
}
#[derive(Default, Clone, Debug, PartialEq)]
pub(crate) struct CycleData {
    pub obs: Vec<(i64, f64)>,
    pub requests: i64,
    ledger: Ledger,
    tail: Option<Tail>,
    moved: bool,
    cap: Option<Capacity>,
}
impl CycleData {
    fn observe(&mut self, pct: f64) {
        self.ledger.observe(pct);
        if let Some(t) = &mut self.tail {
            t.included.observe(pct)
        }
    }
    fn charge(&mut self, pct: Option<f64>, own: bool, other: bool, r: Charge) {
        let run = !own && other;
        if run && !self.moved && self.tail.is_none() {
            let start = self.ledger.points.len();
            let included = Ledger {
                points: Vec::new(),
                ..self.ledger
            };
            self.tail = Some(Tail {
                first: pct,
                start,
                included,
            });
        }
        if let Some(t) = &mut self.tail {
            if t.first.zip(pct).is_some_and(|(first, p)| p - first >= 1.) {
                let mut tail = self.tail.take().expect("pending run");
                self.ledger.points.truncate(tail.start);
                self.ledger.points.append(&mut tail.included.points);
                tail.included.points = std::mem::take(&mut self.ledger.points);
                self.ledger = tail.included;
                self.moved = true;
            } else if run {
                t.included.charge(r, false)
            }
        }
        if !run {
            self.tail = None;
            self.moved = false
        }
        self.ledger.charge(r, own || (run && !self.moved));
    }
    fn fit(&self) -> Capacity {
        let l = &self.ledger;
        if l.unpriced > 0. && l.unpriced / (l.credits + l.unpriced) >= 0.1 {
            return Capacity {
                capacity: None,
                remaining: None,
                lo: (l.credits > 0.).then_some(l.credits),
                hi: None,
                credits_used: l.credits,
                coverage_gap: false,
                confidence: Confidence::Unpriced,
            };
        }
        let full = self.obs.last().is_some_and(|x| x.1 >= estimate::FULL_PCT);
        if l.unpriced == 0.0 {
            estimate::estimate(&l.points, l.credits, full)
        } else {
            // Unpriced requests can look like runs of cheap or zero-cost steps.
            estimate::estimate_with_dense_gap(&l.points, l.credits, full, false)
        }
    }
    pub fn capacity(&self) -> &Capacity {
        self.cap.as_ref().expect("fit after scan")
    }

    /// Like the native estimator, only the first arrival on a plateau counts.
    /// Charges after that observation are still part of local usage.
    fn last_point(&self) -> Option<&Point> {
        let points = &self.ledger.points;
        let pct = points.last()?.pct;
        points.iter().rev().take_while(|p| p.pct == pct).last()
    }

    pub fn external_fit(&self) -> Option<ExternalFit> {
        if self.capacity().confidence == Confidence::Unpriced
            || self.obs.last()?.1 >= estimate::FULL_PCT
        {
            return None;
        }
        let first = self.ledger.points.first()?;
        let last = self.last_point()?;
        let delta_pct = last.pct - first.pct;
        (delta_pct >= estimate::MIN_PAIR_DELTA_PCT).then_some(ExternalFit {
            local_credits: last.credits - first.credits,
            delta_pct,
        })
    }

    pub fn open_capacity(&self, external: Option<&ExternalCredits>) -> Capacity {
        let mut cap = self.capacity().clone();
        let Some(external) = external else { return cap };
        let extra = external.total();
        let total = cap.credits_used + extra;
        // A local-only fit may contradict known spend. Keep a lower bound
        // unless the saved external fit below can replace it.
        if cap.capacity.is_some_and(|c| c < total) {
            cap.capacity = None;
            cap.remaining = None;
            cap.hi = None;
            if cap.confidence != Confidence::Unpriced {
                cap.confidence = Confidence::LowerOnly;
            }
        }
        if cap.capacity.is_none() {
            cap.lo = Some(total);
        }
        let Some(fit) = external.fit else { return cap };
        if cap.confidence == Confidence::Unpriced || fit.delta_pct < estimate::MIN_PAIR_DELTA_PCT {
            return cap;
        }
        let slope = (fit.local_credits + extra) / fit.delta_pct;
        let capacity = (100. * slope).max(total);
        if !capacity.is_finite() {
            return cap;
        }
        let used = self.obs.last().expect("open cycle").1;
        let tail = self
            .last_point()
            .map_or(0., |p| (cap.credits_used - p.credits).max(0.));
        let remaining = if used >= estimate::FULL_PCT {
            0.
        } else {
            ((100. - used).max(0.) * slope - tail)
                .max(0.)
                .min((capacity - total).max(0.))
        };
        cap.capacity = Some(capacity);
        cap.lo = Some(total);
        cap.hi = None;
        cap.remaining = Some(remaining);
        cap.confidence = Confidence::Fallback;
        cap
    }
    pub fn delta_pct(&self) -> Option<f64> {
        self.obs
            .first()
            .zip(self.obs.last())
            .map(|(a, b)| b.1 - a.1)
    }
    pub fn api_cost(&self) -> Option<f64> {
        self.ledger.api
    }
    pub fn over_credits(&self) -> Option<f64> {
        self.ledger.over
    }
    pub fn over_api_cost(&self) -> Option<f64> {
        self.ledger.over_api
    }
    pub fn sampled(&self) -> i64 {
        self.ledger.sampled
    }
    pub fn usd_per_credit(&self) -> Option<f64> {
        (self.ledger.paired_credits > 0.)
            .then(|| self.ledger.paired_usd / self.ledger.paired_credits)
    }
}

pub(crate) fn load_cycle(
    c: &Connection,
    prices: &PriceTable,
    rates: &mut CreditSnapshot,
    account: i64,
    which: WindowKind,
    reset: Option<i64>,
    range: std::ops::Range<i64>,
) -> Result<CycleData> {
    let mut data = Default::default();
    let mut resets = [None; 2];
    resets[which.index()] = Some(reset);
    scan(
        c,
        prices,
        rates,
        account,
        resets,
        range.start,
        Some(range.end),
        &mut data,
    )?;
    Ok(std::mem::take(&mut data[which.index()]))
}

#[allow(clippy::too_many_arguments)]
fn scan(
    c: &Connection,
    prices: &PriceTable,
    rates: &mut CreditSnapshot,
    account: i64,
    resets: Resets,
    from: i64,
    end: Option<i64>,
    data: &mut [CycleData; 2],
) -> Result<()> {
    let mut pos = [data[0].obs.len(), data[1].obs.len()];
    let mut st = c.prepare_cached(
        "SELECT id,p_pct,p_reset,s_pct,s_reset FROM quota_obs
         WHERE account=? AND id>=? AND id<? ORDER BY id",
    )?;
    let mut obs = st.query([account, from, end.unwrap_or(i64::MAX)])?;
    while let Some(r) = obs.next()? {
        for (i, d) in data.iter_mut().enumerate() {
            let Some(reset) = resets[i] else { continue };
            if let Some(pct) = r.get(1 + 2 * i)? {
                if reset.is_none() || ciallopa_core::same_reset(reset, r.get(2 + 2 * i)?) {
                    d.obs.push((r.get(0)?, pct))
                }
            }
        }
    }
    let bounds: [_; 2] = std::array::from_fn(|i| {
        let lo = data[i].obs.first().map_or(i64::MAX, |x| x.0).max(from);
        if lo == i64::MAX {
            return lo..lo;
        }
        let hi = end.unwrap_or_else(|| {
            resets[i].flatten().map_or(i64::MAX, |s| {
                s.saturating_mul(1000 << SEQ_BITS)
                    .max(data[i].obs.last().map_or(0, |x| x.0.saturating_add(1)))
            })
        });
        lo..hi
    });
    let mut names = LabelNames::new(c);
    let mut pricing = QueryPrices::new(prices);
    let mut st = c.prepare_cached(
        "SELECT id,coalesce(in_tok,0),coalesce(cached_tok,0),coalesce(cw_tok,0),coalesce(out_tok,0),
                tier,coalesce(resp_model,model),p_pct,p_reset,s_pct,s_reset,outcome,img_in,img_cached,img_out,img_state
         FROM requests WHERE account=? AND id>=? AND id<? ORDER BY id"
    )?;
    let mut rows = st.query([
        account,
        bounds[0].start.min(bounds[1].start),
        bounds
            .iter()
            .filter(|b| !b.is_empty())
            .map(|b| b.end)
            .max()
            .unwrap_or(0),
    ])?;
    while let Some(r) = rows.next()? {
        let id: i64 = r.get(0)?;
        let u = Usage {
            input: r.get(1)?,
            cached: r.get(2)?,
            cache_write: r.get(3)?,
            output: r.get(4)?,
        };
        let tier = r.get(5)?;
        let model = r.get(6)?;
        names.load([tier, model])?;
        let name = |x: Option<i64>| x.and_then(|x| names.get(&x)).map(String::as_str);
        let bill = Bill::new(u, ImageUsage::read(r, 12)?);
        let (price, tier) =
            pricing.resolve((model, tier), name(model), name(tier), bill.image.state);
        let model = name(model);
        let at = id >> SEQ_BITS;
        let pct: [Option<f64>; 2] = [r.get(7)?, r.get(9)?];
        let rst: [Option<i64>; 2] = [r.get(8)?, r.get(10)?];
        let full = |i: usize| {
            pct[i].is_some_and(|p| p >= estimate::FULL_PCT) && rst[i].is_none_or(|s| s > at / 1000)
        };
        let charge = bill.charge(rates, model, tier, at, price);
        for (i, d) in data.iter_mut().enumerate() {
            if !bounds[i].contains(&id) {
                continue;
            }
            while pos[i] < d.obs.len() && d.obs[pos[i]].0 <= id {
                d.observe(d.obs[pos[i]].1);
                pos[i] += 1;
            }
            d.requests += 1;
            if r.get::<_, i64>(11)? == crate::Outcome::Prewarm as i64 {
                continue;
            }
            let reset = resets[i].flatten();
            let own = full(i)
                && (reset.is_none()
                    || rst[i].is_none()
                    || ciallopa_core::same_reset(rst[i], reset));
            d.charge(pct[i], own, full(1 - i), charge);
        }
    }
    for (i, d) in data.iter_mut().enumerate() {
        while pos[i] < d.obs.len() {
            d.observe(d.obs[pos[i]].1);
            pos[i] += 1
        }
        d.cap = Some(d.fit());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::{
        write::{insert_batch, WriterState},
        QuotaObs, Record, Transport,
    };

    #[test]
    fn external_without_fit_cannot_leave_capacity_below_total() {
        let data = CycleData {
            cap: Some(estimate::estimate(
                &[
                    Point {
                        pct: 0.,
                        credits: 0.,
                    },
                    Point {
                        pct: 50.,
                        credits: 550.,
                    },
                ],
                550.,
                false,
            )),
            ..Default::default()
        };
        assert_eq!(data.capacity().confidence, Confidence::Ok);
        let cap = data.open_capacity(Some(&ExternalCredits {
            other: 6000.,
            by_key: Default::default(),
            as_of_ms: 1,
            adjustment_pct: Default::default(),
            fit: None,
        }));
        assert_eq!(cap.capacity, None);
        assert_eq!(cap.remaining, None);
        assert_eq!(cap.hi, None);
        assert_eq!(cap.lo, Some(6550.));
        assert_eq!(cap.confidence, Confidence::LowerOnly);
    }

    #[test]
    fn incremental_windows_equal_fresh_scan_including_unresolved_tail() {
        let mut c = Connection::open_in_memory().unwrap();
        crate::schema::migrate(&mut c).unwrap();
        let mut writer = WriterState::new("host".into());
        let cache = Arc::new(Mutex::new(Cache::default()));
        let prices = Arc::new(
            PriceTable::parse("[[model]]\nmodel='gpt-6.1-sol'\nin=5.0\nout=25.0").unwrap(),
        );
        let reset = 1_900_000_000;
        let row = |i: i64, p, s, endpoint| {
            let mut row = Record::new(i << SEQ_BITS, Transport::Sse, endpoint);
            row.account = Some("a".into());
            row.model = Some("gpt-6.1-sol".into());
            row.output_tokens = Some(40_000);
            row.status = 200;
            row.quota = Some(QuotaObs {
                p_pct: Some(p),
                s_pct: Some(s),
                p_reset: Some(reset),
                s_reset: Some(reset + 1),
                ..Default::default()
            });
            row
        };
        let check = |c: &Connection, expected: (f64, Option<f64>)| {
            let account = crate::filter::label_id(c, "a").unwrap().unwrap();
            let mut query = Read::new(cache.clone(), prices.clone());
            let windows = query
                .load(c, account, [Some(Some(reset)), Some(Some(reset + 1))])
                .unwrap();
            for which in WindowKind::ALL {
                let i = which.index();
                let full = load_cycle(
                    c,
                    &prices,
                    &mut CreditSnapshot::new(),
                    account,
                    which,
                    Some(reset + i as i64),
                    0..i64::MAX,
                )
                .unwrap();
                assert_eq!(windows[i], full, "{which:?}");
            }
            assert_eq!(
                (
                    windows[1].capacity().credits_used,
                    windows[1].over_credits()
                ),
                expected
            );
            query.publish();
        };
        for (id, p, s, endpoint, want) in [
            (10, 90., 1., "responses", (10., None)),
            (20, 100., 2., "responses", (10., Some(10.))),
            (30, 100., 2., "responses", (10., Some(20.))),
            (40, 99., 2., crate::PREWARM_ENDPOINT, (10., Some(20.))),
            // The first outside request makes the whole run included.
            (50, 99., 3., "responses", (40., None)),
            (60, 100., 4., "responses", (40., Some(10.))),
            (70, 100., 5., "responses", (60., None)),
            (80, 100., 5., "responses", (70., None)),
            (90, 99., 5., "responses", (80., None)),
            // An insert before the high-water mark invalidates the prefix.
            (55, 99., 3., "responses", (90., None)),
        ] {
            let tx = c.transaction().unwrap();
            insert_batch(&tx, &mut writer, &[row(id, p, s, endpoint)], &[], &prices).unwrap();
            tx.commit().unwrap();
            check(&c, want);
        }
        let tx = c.transaction().unwrap();
        insert_batch(
            &tx,
            &mut writer,
            &[row(100, 99., 6., "responses")],
            &[],
            &prices,
        )
        .unwrap();
        tx.rollback().unwrap();
        check(&c, (90., None));
        let mut abandoned = Read::new(cache.clone(), Arc::new(PriceTable::default()));
        let id = crate::filter::label_id(&c, "a").unwrap().unwrap();
        abandoned.load(&c, id, [Some(Some(reset)), None]).unwrap();
        drop(abandoned);
        assert!(Arc::ptr_eq(
            &cache.lock().unwrap().entries[&id].prices,
            &prices
        ));
    }
}
