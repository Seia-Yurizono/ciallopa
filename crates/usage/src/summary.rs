use crate::credits::CreditSnapshot;
use crate::filter::{label_id, Filters, LabelNames};
use crate::prices::{QueryPrices, ResolvedPrice, Usage};
use crate::rollup::{self, Counts, Histogram, HOUR};
use crate::{
    images::Bill, ImageModalityState, ImageTokens, ImageUsage, Transport, UsageError, SEQ_BITS,
};
use rusqlite::{params_from_iter, types::Value, Connection};
use serde::Serialize;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Dim {
    Account,
    Model,
    Key,
    Instance,
    Effort,
    Transport,
    Endpoint,
    Tier,
    RespModel,
    /// Error code (`usage_limit_reached`, `all_cooling`, …; null = no error).
    Error,
    /// Error source (`upstream`, `network`, `stream`, `local`, `client`; null = no error).
    ErrSource,
}
impl Dim {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.trim() {
            "account" => Dim::Account,
            "model" => Dim::Model,
            "key" => Dim::Key,
            "instance" => Dim::Instance,
            "effort" | "reasoning_effort" => Dim::Effort,
            "transport" => Dim::Transport,
            "endpoint" => Dim::Endpoint,
            "tier" | "service_tier" => Dim::Tier,
            "response_model" | "resp_model" => Dim::RespModel,
            "error" | "error_code" => Dim::Error,
            "err_source" | "error_source" => Dim::ErrSource,
            _ => return None,
        })
    }
    fn col(self) -> &'static str {
        match self {
            Dim::Account => "account",
            Dim::Model => "model",
            Dim::Key => "key",
            Dim::Instance => "instance",
            Dim::Effort => "effort",
            Dim::Transport => "transport",
            Dim::Endpoint => "endpoint",
            Dim::Tier => "tier",
            Dim::RespModel => "resp_model",
            Dim::Error => "error",
            Dim::ErrSource => "err_source",
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Dim::Effort => "reasoning_effort",
            Dim::Tier => "service_tier",
            Dim::RespModel => "response_model",
            d => d.col(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SummaryQuery {
    pub from_ms: i64,
    pub to_ms: i64,
    /// Default: account, model.
    pub group_by: Vec<Dim>,
    pub filters: Filters,
    /// Exact stored error code. A `key_account_cap` query counts prewarm rejections
    /// in `count` and `failures` unless `exclude_prewarm` is set.
    pub error: Option<String>,
    /// `Some(tz_offset_minutes)` ⇒ also return per-day buckets (local day = UTC + offset).
    pub bucket_day: Option<i32>,
    /// With `bucket_day`: hourly instead of daily buckets (`day` = `YYYY-MM-DD HH`).
    pub bucket_hour: bool,
    /// Leave out `endpoint=prewarm` rows entirely: their tokens, cost and `prewarm_count`
    /// (ordinary request counts and latency already exclude them). Same rows as the records filter.
    pub exclude_prewarm: bool,
    /// Only the total: no groups (cheaper; used for the previous-period comparison).
    pub total_only: bool,
}
impl Default for SummaryQuery {
    fn default() -> Self {
        Self {
            from_ms: 0,
            to_ms: i64::MAX >> SEQ_BITS,
            group_by: vec![Dim::Account, Dim::Model],
            filters: Filters::default(),
            error: None,
            bucket_day: None,
            bucket_hour: false,
            exclude_prewarm: false,
            total_only: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Default)]
pub struct SummaryGroup {
    /// Group key: dimension name → value (only the requested dimensions).
    pub group: std::collections::BTreeMap<&'static str, Option<String>>,
    pub count: u64,
    pub key_cap_count: u64,
    pub errors: u64,
    pub error_rate: f64,
    /// Failures exclude cancellations. Prewarm rejections count in `key_account_cap` summaries.
    pub failures: u64,
    /// `failures` by failure class (classes with no failure are omitted).
    pub failure_classes: std::collections::BTreeMap<&'static str, u64>,
    /// Failures whose error came from the upstream HTTP response (`err_source = upstream`,
    /// including upstream quota and rate-limit 429s); local, network and stream errors excluded.
    pub upstream_failures: u64,
    /// `upstream_failures / count`.
    pub upstream_failure_rate: Option<f64>,
    /// Business requests that retried or switched accounts at least once.
    pub retried: u64,
    /// Business requests that switched accounts at least once.
    pub switched: u64,
    /// Business requests that asked for priority / flex and were served another tier.
    pub downgraded: u64,
    pub cancelled: u64,
    pub incomplete: u64,
    /// The gateway could not observe enough of the response to determine its outcome.
    pub unknown: u64,
    pub prewarm_count: u64,
    pub failure_rate: Option<f64>,
    pub cancel_rate: Option<f64>,
    pub ttft_p50_ms: Option<u32>,
    pub ttft_p90_ms: Option<u32>,
    pub ttft_p99_ms: Option<u32>,
    pub duration_p50_ms: Option<u32>,
    pub duration_p90_ms: Option<u32>,
    pub duration_p99_ms: Option<u32>,
    pub duration_samples: u64,
    /// First model output of streaming rows, including rows that later fail or are cancelled.
    pub stream_ttft_p50_ms: Option<u32>,
    pub stream_ttft_p90_ms: Option<u32>,
    pub stream_ttft_p99_ms: Option<u32>,
    pub stream_ttft_samples: u64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cached_tokens: i64,
    pub reasoning_tokens: i64,
    /// Σ output_tokens / Σ generation seconds over rows that have both.
    pub tps: Option<f64>,
    /// Estimated output speed of complete, successful streaming samples with known timing.
    pub generation_tps: Option<f64>,
    pub tps_samples: u64,
    /// Rows with input or output usage (includes prewarm, as do the token totals).
    pub usage_samples: u64,
    /// Business requests (never prewarm) that ended without failure, cancellation or an
    /// unknown outcome, yet carry no input or output usage: the upstream did not report it.
    pub no_usage: u64,
    /// Token-weighted cache-read fraction over rows with both input and cached counts.
    pub cache_ratio: Option<f64>,
    pub cache_samples: u64,
    pub cache_input_tokens: i64,
    /// Σ notional cost of the priced rows; null when no row is priced (never a fake 0).
    pub cost_usd: Option<f64>,
    /// Rows with tokens but no price (model/tier missing from the table). > 0 ⇒
    /// `cost_usd` is a lower bound.
    pub unknown_price: u64,
    /// Included-usage credits for rows with known rates; null when none have a rate.
    pub credits: Option<f64>,
    /// Rows reporting input or output usage whose served model or tier has no credit rate.
    pub unknown_credits: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Default)]
pub struct Summary {
    pub from_ms: i64,
    pub to_ms: i64,
    pub group_by: Vec<&'static str>,
    pub total: SummaryGroup,
    pub groups: Vec<SummaryGroup>,
    /// Models (with tiers) that had rows without a price.
    pub unknown_price_models: Vec<String>,
    /// Entries in the price table (0 = no prices yet: every cost is unpriced).
    pub price_models: usize,
    /// Per-day totals (only with `bucket=day`), ascending; days without rows are omitted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub buckets: Option<Vec<DayBucket>>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Default)]
pub struct DayBucket {
    /// Local date `YYYY-MM-DD` (per `tz` offset).
    pub day: String,
    /// Start of that local day, unix ms.
    pub start_ms: i64,
    /// Exclusive end of the aligned bucket. Clip to the query window when drilling down.
    pub end_ms: i64,
    pub count: u64,
    pub errors: u64,
    pub failures: u64,
    /// `failures` by failure class.
    pub failure_classes: std::collections::BTreeMap<&'static str, u64>,
    /// Failures with `err_source = upstream` (see [`SummaryGroup::upstream_failures`]).
    pub upstream_failures: u64,
    pub cancelled: u64,
    pub incomplete: u64,
    pub unknown: u64,
    pub prewarm_count: u64,
    /// Nearest-rank percentiles of the bucket's business rows: stream first output and
    /// duration (null without samples).
    pub stream_ttft_p50_ms: Option<u32>,
    pub stream_ttft_p90_ms: Option<u32>,
    pub stream_ttft_p99_ms: Option<u32>,
    pub duration_p50_ms: Option<u32>,
    pub duration_p90_ms: Option<u32>,
    pub duration_p99_ms: Option<u32>,
    /// Rows reporting input or output usage, including prewarm and explicit zero usage.
    pub usage_samples: u64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cached_tokens: i64,
    pub reasoning_tokens: i64,
    pub cost_usd: Option<f64>,
    pub unknown_price: u64,
}

#[derive(Clone)]
struct BucketAcc {
    view: DayBucket,
    acc: Acc,
}
impl BucketAcc {
    fn finish(mut self) -> DayBucket {
        let figures = self.acc.finish(Default::default());
        self.view.count = figures.count;
        self.view.errors = figures.errors;
        self.view.failures = figures.failures;
        self.view.failure_classes = figures.failure_classes;
        self.view.upstream_failures = figures.upstream_failures;
        self.view.cancelled = figures.cancelled;
        self.view.unknown = figures.unknown;
        self.view.prewarm_count = figures.prewarm_count;
        self.view.stream_ttft_p50_ms = figures.stream_ttft_p50_ms;
        self.view.stream_ttft_p90_ms = figures.stream_ttft_p90_ms;
        self.view.stream_ttft_p99_ms = figures.stream_ttft_p99_ms;
        self.view.duration_p50_ms = figures.duration_p50_ms;
        self.view.duration_p90_ms = figures.duration_p90_ms;
        self.view.duration_p99_ms = figures.duration_p99_ms;
        self.view.usage_samples = figures.usage_samples;
        self.view.input_tokens = figures.input_tokens;
        self.view.output_tokens = figures.output_tokens;
        self.view.cached_tokens = figures.cached_tokens;
        self.view.reasoning_tokens = figures.reasoning_tokens;
        self.view.cost_usd = figures.cost_usd;
        self.view.unknown_price = figures.unknown_price;
        self.view.incomplete = figures.incomplete;
        self.view
    }
}

/// days since epoch → `YYYY-MM-DD` (civil_from_days).
fn civil(z: i64) -> String {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

#[derive(Default, Clone)]
struct Acc {
    n: Counts,
    hist: [Histogram; 3],
    cost: Option<f64>,
    cost_error: Option<f64>,
    unknown: u64,
    credits: Option<f64>,
    unknown_credits: u64,
}

fn add(dest: &mut Option<f64>, value: Option<f64>) {
    if let Some(v) = value {
        *dest.get_or_insert(0.) += v
    }
}
impl Acc {
    fn add_usd(&mut self, usd: Option<f64>, samples: i64) {
        let Some(usd) = usd else {
            self.unknown += samples as u64;
            return;
        };
        let sum = self.cost.get_or_insert(0.);
        if let Some(error) = &mut self.cost_error {
            let increment = usd - *error;
            let next = *sum + increment;
            *error = (next - *sum) - increment;
            *sum = next;
        } else {
            *sum += usd;
        }
    }
    fn add_credits(&mut self, credits: Option<f64>, samples: i64) {
        add(&mut self.credits, credits);
        if credits.is_none() {
            self.unknown_credits += samples as u64;
        }
    }
    fn merge(&mut self, other: &Self) {
        self.n.merge(&other.n);
        for (a, b) in self.hist.iter_mut().zip(&other.hist) {
            a.merge(b)
        }
        add(&mut self.cost, other.cost);
        add(&mut self.credits, other.credits);
        self.unknown += other.unknown;
        self.unknown_credits += other.unknown_credits;
    }
    fn finish(
        self,
        group: std::collections::BTreeMap<&'static str, Option<String>>,
    ) -> SummaryGroup {
        let n = self.n;
        let [ttft, stream, duration] = self.hist.each_ref().map(Histogram::percentiles);
        let classes = [
            n.fc_quota,
            n.fc_rate_limit,
            n.fc_request,
            n.fc_upstream,
            n.fc_network,
            n.fc_stream,
            n.fc_local,
            n.fc_other,
        ];
        SummaryGroup {
            group,
            key_cap_count: n.key_cap_count as u64,
            count: n.req_count as u64,
            errors: n.err_count as u64,
            failures: n.fail_count as u64,
            failure_classes: crate::FAILURE_CLASSES
                .iter()
                .copied()
                .zip(classes)
                .filter(|(_, n)| *n > 0)
                .map(|(k, n)| (k, n as u64))
                .collect(),
            upstream_failures: n.upstream_fail_count as u64,
            upstream_failure_rate: (n.req_count > 0)
                .then(|| n.upstream_fail_count as f64 / n.req_count as f64),
            retried: n.retried_count as u64,
            switched: n.switched_count as u64,
            downgraded: n.downgraded_count as u64,
            cancelled: n.cancel_count as u64,
            incomplete: n.incomplete_count as u64,
            unknown: n.unknown_count as u64,
            prewarm_count: n.prewarm_count as u64,
            failure_rate: (n.req_count > 0).then(|| n.fail_count as f64 / n.req_count as f64),
            cancel_rate: (n.req_count > 0).then(|| n.cancel_count as f64 / n.req_count as f64),
            error_rate: if n.req_count == 0 {
                0.0
            } else {
                n.err_count as f64 / n.req_count as f64
            },
            ttft_p50_ms: ttft[0],
            ttft_p90_ms: ttft[1],
            ttft_p99_ms: ttft[2],
            duration_p50_ms: duration[0],
            duration_p90_ms: duration[1],
            duration_p99_ms: duration[2],
            duration_samples: self.hist[2].len,
            stream_ttft_p50_ms: stream[0],
            stream_ttft_p90_ms: stream[1],
            stream_ttft_p99_ms: stream[2],
            stream_ttft_samples: self.hist[1].len,
            input_tokens: n.in_tok,
            output_tokens: n.out_tok,
            cached_tokens: n.cached_tok,
            reasoning_tokens: n.reasoning_tok,
            tps: (n.gen_ms > 0).then(|| n.gen_out as f64 * 1000.0 / n.gen_ms as f64),
            generation_tps: (n.stream_gen_ms > 0)
                .then(|| n.stream_gen_out as f64 * 1000.0 / n.stream_gen_ms as f64),
            tps_samples: n.tps_samples as u64,
            usage_samples: n.usage_samples as u64,
            no_usage: n.no_usage_count as u64,
            cache_ratio: (n.cache_input_tok > 0)
                .then(|| n.cache_read as f64 / n.cache_input_tok as f64),
            cache_samples: n.cache_samples as u64,
            cache_input_tokens: n.cache_input_tok,
            cost_usd: self.cost,
            unknown_price: self.unknown,
            credits: self.credits,
            unknown_credits: self.unknown_credits,
        }
    }
}

// Intervals are inclusive. A partial hour must never be counted twice.
pub(crate) fn ranges(from: i64, to: i64, aggregate: bool) -> Vec<(bool, i64, i64)> {
    let mut ranges = Vec::new();
    let to = to.min(i64::MAX >> SEQ_BITS);
    if from > to {
        return ranges;
    }
    let first = from.div_euclid(HOUR) * HOUR + if from.rem_euclid(HOUR) == 0 { 0 } else { HOUR };
    let end = to.saturating_add(1).div_euclid(HOUR) * HOUR;
    if aggregate && first < end {
        ranges.push((true, first, end - 1));
        if from < first {
            ranges.push((false, from, first - 1))
        }

        if end <= to {
            ranges.push((false, end, to))
        }
    } else if from <= to {
        ranges.push((false, from, to))
    }
    ranges
}
pub(crate) fn bounds(agg: bool, lo: i64, hi: i64) -> [i64; 2] {
    if agg {
        [lo, hi]
    } else {
        [
            lo << SEQ_BITS,
            if hi >= i64::MAX >> SEQ_BITS {
                i64::MAX
            } else {
                ((hi + 1) << SEQ_BITS) - 1
            },
        ]
    }
}

// One label lookup path for summary and account bills. Text USD follows the
// requested model, while native image prices and credits follow the served one.
fn resolve<'p>(
    pricing: &mut QueryPrices<'p>,
    names: &mut LabelNames<'_>,
    model: i64,
    tier: i64,
    served: i64,
    image: ImageUsage,
) -> rusqlite::Result<(ResolvedPrice<'p>, crate::Tier)> {
    let usd_model = image.usd_model(model, served);
    names.load([
        Some(usd_model),
        Some(tier),
        (served != usd_model).then_some(served),
    ])?;
    Ok(pricing.resolve(
        (Some(usd_model), Some(tier)),
        names.get(&usd_model).map(String::as_str),
        names.get(&tier).map(String::as_str),
        image.state,
    ))
}

struct Deferred<'p> {
    hour: i64,
    dims: [i64; 8],
    price: ResolvedPrice<'p>,
    raw_credits: bool,
}

impl<'p> Deferred<'p> {
    // Only signed or stray tokens can invalidate the linear credit total.
    // Long contexts and mixed priced/unpriced image outputs affect USD alone.
    fn collect(
        pending: &mut Vec<Self>,
        row: &rusqlite::Row<'_>,
        bill: Bill,
        price: ResolvedPrice<'p>,
        samples: i64,
        raw: bool,
    ) -> rusqlite::Result<bool> {
        // A single valid sample already has its own threshold and image split.
        let mixed = matches!(price, ResolvedPrice::Image)
            && bill.image.tokens.img_out != Some(bill.usage.output);
        if !raw && (samples == 1 || (!price.needs_rows(bill.max_input) && !mixed)) {
            return Ok(false);
        }
        pending.push(Self {
            hour: row.get("hour_ms")?,
            dims: [
                row.get("account")?,
                row.get("model")?,
                row.get("key")?,
                row.get("instance")?,
                row.get("tier")?,
                row.get("prewarm")?,
                row.get("price_model")?,
                row.get("img_state")?,
            ],
            price,
            raw_credits: raw,
        });
        Ok(true)
    }

    fn visit(
        pending: &mut [Self],
        c: &Connection,
        mut apply: impl FnMut(&Self, Bill),
    ) -> rusqlite::Result<()> {
        if pending.is_empty() {
            return Ok(());
        }
        // Merge consecutive hours of the same exact rollup key. Retain each
        // hour's credit flag and bucket even when one SQL range covers both.
        pending.sort_unstable_by_key(|p| (p.dims, p.hour));
        let mut st = c.prepare_cached(
            "SELECT id,coalesce(in_tok,0),coalesce(cached_tok,0),coalesce(cw_tok,0),
                    coalesce(out_tok,0),img_in,img_cached,img_out,img_state
             FROM requests WHERE id BETWEEN ? AND ? AND account IS nullif(?,0)
               AND model IS nullif(?,0) AND key IS nullif(?,0) AND instance IS nullif(?,0)
               AND tier IS nullif(?,0) AND (outcome=5)=?
               AND coalesce(resp_model,model,0)=coalesce(nullif(?,0),model,0)
               AND img_state=? AND (in_tok IS NOT NULL OR out_tok IS NOT NULL)",
        )?;
        for run in pending.chunk_by(|a, b| a.dims == b.dims && a.hour + HOUR == b.hour) {
            let start = run[0].hour;
            let ids = bounds(false, start, run[run.len() - 1].hour + HOUR - 1);
            let mut rows = st.query(params_from_iter(ids.iter().chain(&run[0].dims)))?;
            while let Some(r) = rows.next()? {
                let hour = rollup::hour(r.get(0)?);
                let usage = Usage {
                    input: r.get(1)?,
                    cached: r.get(2)?,
                    cache_write: r.get(3)?,
                    output: r.get(4)?,
                };
                let bill = Bill::new(usage, ImageUsage::read(r, 5)?);
                apply(&run[((hour - start) / HOUR) as usize], bill);
            }
        }
        Ok(())
    }
}

// Retain bounded, mergeable interiors. A live dashboard can move both ends
// and receive new requests without invalidating the completed hours. Counts
// only increase between purges, including for late inserts.
#[derive(Clone, Default)]
struct Interior {
    unknown: std::collections::BTreeSet<(i64, i64)>,
    total: Acc,
    groups: HashMap<[i64; 11], Acc>,
    days: std::collections::BTreeMap<i64, BucketAcc>,
}
pub(crate) struct Cached {
    query: SummaryQuery,
    revision: (i64, i64),
    prices: Arc<crate::PriceTable>,
    rates: Arc<crate::credits::CreditTable>,
    data: Arc<Interior>,
    edge_rows: i64,
    result: Summary,
}
pub(crate) type Cache = Mutex<[Option<Arc<Cached>>; 2]>;

// Share the old single-entry budget, including each slot's total accumulator.
const MAX_GROUPS: usize = 512;

impl Cached {
    fn same_inputs(
        &self,
        prices: &Arc<crate::PriceTable>,
        rates: &Arc<crate::credits::CreditTable>,
        purge: i64,
    ) -> bool {
        self.revision.1 == purge
            && Arc::ptr_eq(&self.prices, prices)
            && Arc::ptr_eq(&self.rates, rates)
    }

    fn fits_with(&self, other: &Self) -> bool {
        let groups = |d: &Interior| d.groups.len() + d.days.len();
        let views = |s: &Summary| s.groups.len() + s.buckets.as_ref().map_or(0, Vec::len);
        groups(&self.data) + groups(&other.data) < MAX_GROUPS
            && views(&self.result) + views(&other.result) < MAX_GROUPS
            && self.data.unknown.len() + other.data.unknown.len() <= MAX_GROUPS
            && self.result.unknown_price_models.len() + other.result.unknown_price_models.len()
                <= MAX_GROUPS
    }
}

#[cfg(test)]
pub(crate) fn summary(
    c: &Connection,
    q: &SummaryQuery,
    prices: &crate::PriceTable,
) -> Result<Summary, UsageError> {
    let mut rates = CreditSnapshot::new();
    query(c, q, &Arc::new(prices.clone()), &mut rates, None, true)
}

pub(crate) fn query(
    c: &Connection,
    q: &SummaryQuery,
    prices: &Arc<crate::PriceTable>,
    rates: &mut CreditSnapshot,
    cache: Option<&Cache>,
    use_rollup: bool,
) -> Result<Summary, UsageError> {
    let mut dims = Vec::new();
    if !q.total_only {
        for &d in &q.group_by {
            if !dims.contains(&d) {
                dims.push(d);
            }
        }
        if dims.is_empty() {
            dims.extend([Dim::Account, Dim::Model])
        }
    }
    let mut result = Summary {
        from_ms: q.from_ms,
        to_ms: q.to_ms,
        group_by: dims.iter().map(|d| d.name()).collect(),
        buckets: q.bucket_day.map(|_| Vec::new()),
        price_models: prices.models.len(),
        ..Default::default()
    };
    let Some((mut filter, mut args)) = q.filters.sql(c)? else {
        return Ok(result);
    };
    if let Some(error) = &q.error {
        filter.push_str(" AND error=?");
        args.push(label_id(c, error)?.unwrap_or(-1).into());
    }
    let cap = q.error.as_deref() == Some("key_account_cap");
    let offset = i64::from(q.bucket_day.unwrap_or(0)) * 60_000;
    let width = if q.bucket_hour { HOUR } else { 24 * HOUR };
    // Positions within Deferred::dims, excluding the timestamp.
    let rollup_dims: Vec<_> = dims
        .iter()
        .filter_map(|d| match d {
            Dim::Account => Some(0),
            Dim::Model => Some(1),
            Dim::Key => Some(2),
            Dim::Instance => Some(3),
            Dim::Tier => Some(4),
            _ => None,
        })
        .collect();
    let aggregate =
        use_rollup && q.error.is_none() && offset % HOUR == 0 && rollup_dims.len() == dims.len();
    let mut names = LabelNames::new(c);
    let mut pricing = QueryPrices::new(prices);
    let mut data = Interior::default();
    let mut candidate = None;
    let slot = usize::from(q.total_only);
    let parts = ranges(q.from_ms, q.to_ms, aggregate);
    let dim_sql: String = dims.iter().map(|d| format!(",{}", d.col())).collect();
    for (agg, lo, hi) in parts {
        let mut stamp = None;
        if let (true, Some(cache)) = (agg, cache) {
            let (revision, edge_rows): ((i64, i64), i64) = c
                .prepare_cached(
                    "SELECT coalesce(sum(rows) FILTER (WHERE hour_ms BETWEEN ?1 AND ?2),0),
                        coalesce((SELECT CAST(v AS INTEGER) FROM kv WHERE k='usage_purge'),0),
                        coalesce(sum(rows) FILTER (WHERE hour_ms NOT BETWEEN ?1 AND ?2),0)
                 FROM hourly_scope WHERE hour_ms BETWEEN ?3 AND ?4",
                )?
                .query_row([lo, hi, lo - HOUR, hi + HOUR], |r| {
                    Ok(((r.get(0)?, r.get(1)?), r.get(2)?))
                })?;
            let key = SummaryQuery {
                from_ms: lo,
                to_ms: hi,
                ..q.clone()
            };
            let saved = cache.lock().expect("summary cache")[slot].clone();
            if let Some(saved) = saved.filter(|v| {
                v.query == key
                    && v.revision.0 == revision.0
                    && v.same_inputs(prices, &rates.table, revision.1)
            }) {
                // Reuse the finished view only when the precise bounds and both
                // boundary-hour row counts still match this transaction.
                if saved.edge_rows == edge_rows
                    && (q.from_ms, q.to_ms) == (saved.result.from_ms, saved.result.to_ms)
                {
                    return Ok(saved.result.clone());
                }
                data = (*saved.data).clone();
                candidate = Some((key, revision, edge_rows, saved.data.clone(), cache));
                continue;
            }
            stamp = Some((key, revision, edge_rows, cache));
        }
        let Interior {
            unknown,
            total,
            groups,
            days,
        } = &mut data;
        let (cols, table, ts, prewarm) = if agg {
            (
                format!(
                    "{},{},max_input,{}",
                    rollup::KEYS,
                    Counts::SUMMARY.join(","),
                    rollup::HIST
                ),
                "hourly_rollup",
                "hour_ms",
                " AND prewarm=0",
            )
        } else {
            (
                format!("{}{dim_sql}", rollup::RAW),
                "requests",
                "id",
                " AND outcome!=5",
            )
        };
        let exclusion = if q.exclude_prewarm { prewarm } else { "" };
        let mut st = c.prepare_cached(&format!(
            "SELECT {cols} FROM {table} WHERE {ts} BETWEEN ? AND ?{filter}{exclusion}"
        ))?;
        let end = st.column_count();
        let params = bounds(agg, lo, hi).map(Value::from);
        let mut rows = st.query(params_from_iter(params.iter().chain(&args)))?;
        let mut pending = Vec::new();
        while let Some(r) = rows.next()? {
            let (at, model, tier, price_model, state, n, latency) = if agg {
                let n = Counts::read_summary(r, 9)?;
                (
                    r.get(0)?,
                    r.get(2)?,
                    r.get(5)?,
                    r.get(7)?,
                    r.get(8)?,
                    n,
                    [None; 3],
                )
            } else {
                let row = rollup::raw(r, &mut names, cap, None)?;
                (
                    row.id >> SEQ_BITS,
                    row.key[2],
                    row.key[5],
                    row.key[7],
                    ImageModalityState::from_id(row.key[8]),
                    row.counts,
                    row.latency,
                )
            };
            let mut key = [0; 11];
            for (i, k) in key[..dims.len()].iter_mut().enumerate() {
                let pos = if agg {
                    1 + rollup_dims[i]
                } else {
                    end - dims.len() + i
                };
                *k = r.get::<_, Option<i64>>(pos)?.unwrap_or(0)
            }
            let mut charge = crate::Charge::default();
            let mut deferred = false;
            let raw = agg && n.raw_pricing > 0;
            if n.usage_samples > 0 {
                let served = if price_model == 0 { model } else { price_model };
                let image = ImageUsage {
                    state,
                    tokens: ImageTokens {
                        img_in: Some(n.img_in),
                        img_cached: Some(n.img_cached),
                        img_out: Some(n.img_out),
                    },
                };
                let (price, speed) = resolve(&mut pricing, &mut names, model, tier, served, image)?;
                let max_input = if agg { r.get(end - 4)? } else { n.in_tok };
                let bill = Bill {
                    usage: Usage {
                        input: if agg {
                            n.credit_fresh + n.cached_tok
                        } else {
                            n.in_tok
                        },
                        cached: n.cached_tok,
                        cache_write: n.cw_tok,
                        output: n.out_tok,
                    },
                    usd_input: if agg {
                        n.fresh + n.cached_tok + n.cw_tok
                    } else {
                        n.in_tok
                    },
                    image,
                    max_input,
                };
                deferred =
                    agg && Deferred::collect(&mut pending, r, bill, price, n.usage_samples, raw)?;
                if !raw {
                    charge = bill.charge(
                        rates,
                        names.get(&served).map(String::as_str),
                        speed,
                        at,
                        price,
                    );
                }
                if !deferred && charge.usd.is_none() {
                    unknown.insert((model, tier));
                }
            }
            let apply = |acc: &mut Acc| -> rusqlite::Result<()> {
                acc.n.merge(&n);
                if !deferred {
                    acc.add_usd(charge.usd, n.usage_samples);
                }
                if !raw {
                    acc.add_credits(charge.included, n.usage_samples);
                }
                for (i, h) in acc.hist.iter_mut().enumerate() {
                    if agg {
                        h.decode(r.get_ref(end - 3 + i)?.as_blob()?)?
                    } else if let Some(ms) = latency[i] {
                        h.sample(ms)
                    }
                }
                Ok(())
            };
            if q.total_only {
                apply(total)?
            } else {
                apply(groups.entry(key).or_default())?
            }
            if q.bucket_day.is_some() {
                let k = (at + offset).div_euclid(width);
                let b = days.entry(k).or_insert_with(|| {
                    let local = k * width;
                    let day = if q.bucket_hour {
                        format!(
                            "{} {:02}",
                            civil(local.div_euclid(24 * HOUR)),
                            local.rem_euclid(24 * HOUR) / HOUR
                        )
                    } else {
                        civil(k)
                    };
                    BucketAcc {
                        view: DayBucket {
                            day,
                            start_ms: local - offset,
                            end_ms: local - offset + width,
                            ..Default::default()
                        },
                        acc: Acc::default(),
                    }
                });
                apply(&mut b.acc)?;
            }
        }
        Deferred::visit(&mut pending, c, |p, bill| {
            let [_, model, _, _, tier, _, price_model, _] = p.dims;
            let (usd, credits) = if p.raw_credits {
                let served = if price_model == 0 { model } else { price_model };
                let speed = pricing.tier(Some(tier), names.get(&tier).map(String::as_str));
                let charge = bill.charge(
                    rates,
                    names.get(&served).map(String::as_str),
                    speed,
                    p.hour,
                    p.price,
                );
                (charge.usd, charge.included)
            } else {
                (bill.usd(p.price), None)
            };
            if usd.is_none() {
                unknown.insert((model, tier));
            }
            let apply = |acc: &mut Acc| {
                // Only deferred charges change summation order. Compensate for
                // rounding here and on subsequent partial-hour additions.
                acc.cost_error.get_or_insert(0.);
                acc.add_usd(usd, 1);
                if p.raw_credits {
                    acc.add_credits(credits, 1);
                }
            };
            if q.total_only {
                apply(total);
            } else {
                let mut key = [0; 11];
                for (id, &pos) in key.iter_mut().zip(&rollup_dims) {
                    *id = p.dims[pos];
                }
                apply(groups.get_mut(&key).expect("deferred group"));
            }
            if q.bucket_day.is_some() {
                let k = (p.hour + offset).div_euclid(width);
                apply(&mut days.get_mut(&k).expect("deferred bucket").acc);
            }
        })?;
        if let Some((key, revision, edge_rows, cache)) = stamp {
            // At most 513 accumulators with three 4 KiB histograms each.
            if groups.len() + days.len() <= MAX_GROUPS && unknown.len() <= MAX_GROUPS {
                candidate = Some((key, revision, edge_rows, Arc::new(data.clone()), cache));
            }
        }
    }
    let Interior {
        unknown,
        mut total,
        groups,
        days,
    } = data;
    for (key, acc) in groups {
        total.merge(&acc);
        names.load(
            dims.iter()
                .zip(key)
                .filter_map(|(d, id)| (*d != Dim::Transport && id != 0).then_some(Some(id))),
        )?;
        let group = dims
            .iter()
            .zip(key)
            .map(|(d, id)| {
                let value = match d {
                    Dim::Transport => Some(Transport::from_i64(id).into()),
                    _ => names.get(&id).cloned(),
                };
                (d.name(), value)
            })
            .collect();
        result.groups.push(acc.finish(group));
    }
    result
        .groups
        .sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.group.cmp(&b.group)));
    result.total = total.finish(Default::default());
    let mut models = std::collections::BTreeSet::new();
    for (m, t) in unknown {
        names.load([Some(m), Some(t)])?;
        let model = names.get(&m).map_or("?", String::as_str);
        let tier = pricing.tier(Some(t), names.get(&t).map(String::as_str));
        models.insert(if tier == crate::Tier::Standard {
            model.to_owned()
        } else {
            format!("{model} ({})", tier.name())
        });
    }
    result.unknown_price_models = models.into_iter().collect();
    result.buckets = q
        .bucket_day
        .map(|_| days.into_values().map(BucketAcc::finish).collect());
    if let Some((query, revision, edge_rows, data, cache)) = candidate {
        if result.groups.len() + result.buckets.as_ref().map_or(0, Vec::len) <= MAX_GROUPS
            && result.unknown_price_models.len() <= MAX_GROUPS
        {
            let entry = Cached {
                query,
                revision,
                edge_rows,
                data,
                prices: prices.clone(),
                rates: rates.table.clone(),
                result: result.clone(),
            };
            let mut slots = cache.lock().expect("summary cache");
            if let Some(other) = &slots[1 - slot] {
                // Do not retain two generations of price/credit tables. Prefer
                // the dashboard only while it belongs to the current generation.
                let current = other.same_inputs(prices, &rates.table, revision.1);
                if !current || !entry.fits_with(other) {
                    if current && q.total_only {
                        return Ok(result);
                    }
                    slots[1 - slot] = None;
                }
            }
            slots[slot] = Some(Arc::new(entry));
        }
    }
    Ok(result)
}

#[derive(Default, Debug, Clone, Serialize, PartialEq)]
pub struct AccountUsage {
    pub requests: u64,
    pub errors: u64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cost_usd: Option<f64>,
}

pub fn account_usage(
    c: &Connection,
    prices: &crate::PriceTable,
    from: i64,
    to: i64,
    exclude: bool,
) -> Result<HashMap<String, AccountUsage>, UsageError> {
    let mut names = LabelNames::new(c);
    let mut pricing = QueryPrices::new(prices);
    let mut accounts = HashMap::<i64, AccountUsage>::new();
    for (agg, lo, hi) in ranges(from, to, true) {
        let mut pending = Vec::new();
        let (sql, exclude_clause) = if agg {
            (
                "SELECT account,model,tier,req_count,err_count,in_tok,out_tok,
                        fresh+cached_tok+cw_tok,cached_tok,cw_tok,usage_samples,
                        img_in,img_cached,img_out,img_state,coalesce(nullif(price_model,0),model),max_input,raw_pricing,
                        hour_ms,key,instance,prewarm,price_model
                 FROM hourly_rollup WHERE hour_ms BETWEEN ? AND ? AND account!=0",
                " AND prewarm=0",
            )
        } else {
            (
                "SELECT account,model,tier,outcome!=5,outcome!=5 AND (status>=400 OR error IS NOT NULL),
                        coalesce(in_tok,0),coalesce(out_tok,0),coalesce(in_tok,0),coalesce(cached_tok,0),
                        coalesce(cw_tok,0),in_tok IS NOT NULL OR out_tok IS NOT NULL,
                        img_in,img_cached,img_out,img_state,coalesce(resp_model,model)
                 FROM requests WHERE id BETWEEN ? AND ? AND account IS NOT NULL",
                " AND outcome!=5",
            )
        };
        let mut st = c.prepare_cached(&format!(
            "{sql}{}",
            if exclude { exclude_clause } else { "" }
        ))?;
        let mut rows = st.query(bounds(agg, lo, hi))?;
        while let Some(r) = rows.next()? {
            let id = r.get(0)?;
            let a = accounts.entry(id).or_default();
            a.requests += r.get::<_, i64>(3)? as u64;
            a.errors += r.get::<_, i64>(4)? as u64;
            a.input_tokens += r.get::<_, i64>(5)?;
            let output = r.get(6)?;
            a.output_tokens += output;
            let samples: i64 = r.get(10)?;
            if samples > 0 {
                let m = r.get::<_, Option<i64>>(1)?.unwrap_or(0);
                let t = r.get::<_, Option<i64>>(2)?.unwrap_or(0);
                let image = ImageUsage::read(r, 11)?;
                let served = r.get::<_, Option<i64>>(15)?.unwrap_or_default();
                let (price, _) = resolve(&mut pricing, &mut names, m, t, served, image)?;
                let max_input = if agg { r.get(16)? } else { r.get(7)? };
                let usage = Usage {
                    input: r.get(7)?,
                    cached: r.get(8)?,
                    cache_write: r.get(9)?,
                    output,
                };
                let bill = Bill {
                    usage,
                    usd_input: usage.input,
                    image,
                    max_input,
                };
                let raw = agg && r.get::<_, i64>(17)? > 0;
                if !agg || !Deferred::collect(&mut pending, r, bill, price, samples, raw)? {
                    add(&mut a.cost_usd, bill.usd(price));
                }
            }
        }
        Deferred::visit(&mut pending, c, |p, bill| {
            let a = accounts.get_mut(&p.dims[0]).expect("deferred account");
            add(&mut a.cost_usd, bill.usd(p.price));
        })?;
    }
    names.load(accounts.keys().copied().map(Some))?;
    Ok(accounts
        .into_iter()
        .filter_map(|(id, a)| Some((names.get(&id)?.clone(), a)))
        .collect())
}
