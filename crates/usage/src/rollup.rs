//! Write-time aggregation and the identical accounting path for partial hours and upgrades.
use crate::{
    filter::LabelNames,
    problem::{self, Facts, Outcome},
    ImageUsage, SEQ_BITS,
};
use rusqlite::{params_from_iter, types::Value, Connection, OptionalExtension, Result, Row};
use std::collections::HashMap;

pub const HOUR: i64 = 3_600_000;
pub fn hour(id: i64) -> i64 {
    (id >> SEQ_BITS).div_euclid(HOUR) * HOUR
}

pub type Key = [i64; 9];
pub const KEYS: &str = "hour_ms,account,model,key,instance,tier,prewarm,price_model,img_state";
pub const HIST: &str = "ttft_hist,stream_ttft_hist,dur_hist";

// 256 log-linear buckets. Retain two bits of position inside each bucket: one
// representative per bucket alone cannot bound relative error to 1% over an hour.
// Exact up to 127 ms, then 56 subdivisions per octave. Saturate above one hour.
fn bin(ms: u32) -> u16 {
    if ms < 128 {
        return ms as u16;
    }
    let ms = ms.min(HOUR as u32);
    let e = ms.ilog2();
    (128 + (e - 7) * 56 + (((ms - (1 << e)) * 56) >> e)) as u16
}
fn representative(i: usize) -> u32 {
    if i < 128 {
        return i as u32;
    }
    let i = i as u32 - 128;
    let base = 1 << (7 + i / 56);
    let edge = |n: u32| base + (base * n).div_ceil(56);
    let lo = edge(i % 56);
    let hi = (edge(i % 56 + 1) - 1).min(HOUR as u32);
    let mid = (lo + hi) / 2;
    // Prefer a round value when it is still inside the error bound at both ends.
    for step in [1000, 100, 10] {
        let x = (mid + step / 2) / step * step;
        if x >= lo && x <= hi && (x - lo) * 100 < lo && (hi - x) * 100 < hi {
            return x;
        }
    }
    mid
}

#[derive(Default, Clone)]
pub struct Histogram {
    counts: Vec<[u32; 4]>,
    pub len: u64,
}
impl Histogram {
    fn add(&mut self, i: u16, n: u32) {
        let b = usize::from(i / 4);
        if b >= self.counts.len() {
            self.counts.resize(b + 1, [0; 4]);
        }
        self.counts[b][usize::from(i % 4)] += n;
        self.len += u64::from(n);
    }
    pub fn merge(&mut self, other: &Self) {
        if self.counts.len() < other.counts.len() {
            self.counts.resize(other.counts.len(), [0; 4])
        }
        for (a, b) in self.counts.iter_mut().zip(&other.counts) {
            for i in 0..4 {
                a[i] += b[i]
            }
        }
        self.len += other.len;
    }
    pub fn percentiles(&self) -> [Option<u32>; 3] {
        let mut out = [None; 3];
        if self.len == 0 {
            return out;
        }
        let ranks = [50, 90, 99].map(|p| (self.len * p).div_ceil(100));
        let mut rank = 0;
        let mut sum = 0;
        for (i, &n) in self.counts.iter().flatten().enumerate() {
            sum += u64::from(n);
            while sum >= ranks[rank] {
                out[rank] = Some(representative(i));
                rank += 1;
                if rank == 3 {
                    return out;
                }
            }
        }
        out
    }
    pub fn sample(&mut self, ms: u32) {
        self.add(bin(ms), 1)
    }
    pub fn decode(&mut self, bytes: &[u8]) -> Result<()> {
        decode(bytes, |i, n| self.add(i, n))
    }
}

// One varint per occupied sub-bucket: delta in the high bits and a short count.
// Large counts use a second varint. No per-bin overhead for empty buckets.
fn put(bytes: &mut Vec<u8>, mut n: u32) {
    while n >= 128 {
        bytes.push(n as u8 | 128);
        n >>= 7;
    }
    bytes.push(n as u8)
}
fn get(bytes: &mut &[u8]) -> Result<u32> {
    let mut n = 0;
    for shift in (0..32).step_by(7) {
        let Some((&b, rest)) = bytes.split_first() else {
            break;
        };
        *bytes = rest;
        n |= u32::from(b & 127) << shift;
        if b < 128 {
            return Ok(n);
        }
    }
    Err(rusqlite::Error::InvalidQuery)
}
fn decode(mut bytes: &[u8], mut add: impl FnMut(u16, u32)) -> Result<()> {
    let mut index = 0;
    while !bytes.is_empty() {
        let x = get(&mut bytes)?;
        index += x >> 2;
        if index >= 1024 {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let n = if x & 3 == 3 {
            get(&mut bytes)?
        } else {
            (x & 3) + 1
        };
        add(index as u16, n);
    }
    Ok(())
}
#[derive(Default)]
struct Sparse(Vec<(u16, u32)>);
impl Sparse {
    fn merge(&mut self, bytes: &[u8]) -> Result<()> {
        decode(bytes, |i, n| self.0.push((i, n)))
    }
    fn encode(&mut self) -> Vec<u8> {
        self.0.sort_unstable_by_key(|x| x.0);
        let mut bytes = Vec::with_capacity(self.0.len() + 1);
        let mut prev = 0;
        for group in self.0.chunk_by(|a, b| a.0 == b.0) {
            let i = group[0].0;
            let n: u32 = group.iter().map(|x| x.1).sum();
            put(&mut bytes, u32::from(i - prev) * 4 + (n - 1).min(3));
            if n >= 4 {
                put(&mut bytes, n)
            }
            prev = i;
        }
        bytes
    }
}

// The prefix feeds summaries. The suffix only feeds problem_counts, so a
// dashboard refresh need not deserialize those columns for every key.
macro_rules! counters {
    ($($field:ident),+ ; $($problem:ident),+) => {
        #[derive(Default, Clone, Copy)]
        pub struct Counts {
            $(pub $field: i64,)+
            $(pub $problem: i64,)+
        }
        impl Counts {
            pub const SUMMARY: &'static [&'static str] = &[$(stringify!($field)),+];
            const COLUMNS: &'static [&'static str] = &[$(stringify!($field),)+ $(stringify!($problem),)+];
            pub fn merge(&mut self, other: &Self) {
                $(self.$field += other.$field;)+
                $(self.$problem += other.$problem;)+
            }
            pub fn read_summary(r: &Row<'_>, offset: usize) -> Result<Self> {
                let mut indices = offset..;
                Ok(Self {
                    $($field: r.get(indices.next().expect("column"))?,)+
                    ..Self::default()
                })
            }
            fn bind(&self, ps: &mut Vec<Value>) {
                $(ps.push(self.$field.into());)+
                $(ps.push(self.$problem.into());)+
            }
        }
    }
}
counters!(
    req_count,
    err_count,
    fail_count,
    cancel_count,
    incomplete_count,
    unknown_count,
    upstream_fail_count,
    retried_count,
    switched_count,
    downgraded_count,
    no_usage_count,
    usage_samples,
    cache_samples,
    tps_samples,
    key_cap_count,
    fc_quota,
    fc_rate_limit,
    fc_request,
    fc_upstream,
    fc_network,
    fc_stream,
    fc_local,
    fc_other,
    in_tok,
    out_tok,
    cached_tok,
    reasoning_tok,
    cw_tok,
    cache_input_tok,
    gen_ms,
    gen_out,
    stream_gen_ms,
    stream_gen_out,
    cache_read,
    fresh,
    credit_fresh,
    prewarm_count,
    raw_pricing,
    img_in,
    img_cached,
    img_out;
    rescued_count,
    unrescued_count,
    reconnect_count,
    content_filter_count
);

pub struct Sample {
    pub id: i64,
    pub key: Key,
    pub counts: Counts,
    pub latency: [Option<u32>; 3],
}
impl Sample {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: i64,
        labels: [Option<i64>; 5],
        served: Option<i64>,
        f: &Facts<'_>,
        outcome: Outcome,
        cause: Option<&str>,
        downgraded: bool,
        streaming: bool,
        ttft: Option<u32>,
        dur: u32,
        tokens: [Option<i64>; 5],
        image: ImageUsage,
        count_cap: bool,
    ) -> Self {
        let [account, model, key, instance, tier] = labels.map(Option::unwrap_or_default);
        let prewarm = outcome == Outcome::Prewarm;
        let key = [
            hour(id),
            account,
            model,
            key,
            instance,
            tier,
            prewarm as i64,
            served.filter(|&id| id != model).unwrap_or_default(),
            image.state as i64,
        ];
        let [input, output, cached, reasoning, write] = tokens;
        let has_usage = input.is_some() || output.is_some();
        let (rescued, unrescued) = problem::upstream(f, outcome, cause);
        let mut c = Counts {
            rescued_count: rescued as i64,
            unrescued_count: unrescued as i64,
            reconnect_count: (cause == Some("reconnect")) as i64,
            content_filter_count: (cause == Some("content_filter")) as i64,
            img_in: image.tokens.img_in.unwrap_or_default(),
            img_cached: image.tokens.img_cached.unwrap_or_default(),
            img_out: image.tokens.img_out.unwrap_or_default(),
            in_tok: input.unwrap_or(0),
            out_tok: output.unwrap_or(0),
            cached_tok: cached.unwrap_or(0),
            cw_tok: write.unwrap_or(0),
            reasoning_tok: reasoning.unwrap_or(0),
            usage_samples: has_usage as i64,
            prewarm_count: prewarm as i64,
            key_cap_count: (f.error == Some("key_account_cap")) as i64,
            ..Default::default()
        };
        c.raw_pricing = (image.state == crate::ImageModalityState::None
            && (c.cached_tok < 0
                || c.cw_tok < 0
                || c.out_tok < 0
                || (!has_usage && (c.cached_tok != 0 || c.cw_tok != 0))))
            as i64;
        c.credit_fresh = c.in_tok.saturating_sub(c.cached_tok).max(0);
        c.fresh = c.credit_fresh.saturating_sub(c.cw_tok).max(0);
        if let (Some(i), Some(k)) = (input, cached) {
            if k >= 0 && k <= i {
                c.cache_samples = 1;
                c.cache_input_tok = i;
                c.cache_read = k;
            }
        }
        let mut latency = [None; 3];
        if !prewarm || count_cap {
            c.req_count = 1;
            c.err_count = (f.error.is_some() || f.status >= 400) as i64;
            c.cancel_count = (outcome == Outcome::Cancelled) as i64;
            c.incomplete_count = (outcome == Outcome::Incomplete) as i64;
            c.unknown_count = (outcome == Outcome::Unknown) as i64;
            if outcome == Outcome::Failed || (count_cap && prewarm) {
                let class = problem::failure_class(f.status, f.error, f.source, f.upstream_status);
                c.fail_count = 1;
                c.upstream_fail_count = (f.source == Some("upstream") && class != "request") as i64;
                match class {
                    "quota" => c.fc_quota = 1,
                    "rate_limit" => c.fc_rate_limit = 1,
                    "request" => c.fc_request = 1,
                    "upstream" => c.fc_upstream = 1,
                    "network" => c.fc_network = 1,
                    "stream" => c.fc_stream = 1,
                    "local" => c.fc_local = 1,
                    _ => c.fc_other = 1,
                }
            }
            c.retried_count = (f.retries > 0 || f.switches > 0) as i64;
            c.switched_count = (f.switches > 0) as i64;
            c.downgraded_count = downgraded as i64;
            c.no_usage_count = (!has_usage && c.err_count == 0 && c.cancel_count == 0) as i64;
            latency = [ttft, ttft.filter(|_| streaming), Some(dur)];
            let g = i64::from(dur) - i64::from(ttft.unwrap_or(0));
            if c.out_tok > 0 && g > 0 {
                c.gen_ms = g;
                c.gen_out = c.out_tok;
                if streaming && outcome == Outcome::Completed && ttft.is_some() {
                    c.stream_gen_ms = g;
                    c.stream_gen_out = c.out_tok;
                    c.tps_samples = 1;
                }
            }
        }
        Self {
            id,
            key,
            counts: c,
            latency,
        }
    }
}

pub const RAW: &str = "id,account,model,key,instance,tier,resp_model,endpoint,status,error,err_source,up_status,
    incomplete,retries,switches,req_tier,transport,ttft_ms,duration_ms,in_tok,out_tok,cached_tok,reasoning_tok,cw_tok,outcome,img_in,img_cached,img_out,img_state,cause";
pub fn raw(
    r: &Row<'_>,
    names: &mut LabelNames<'_>,
    count_cap: bool,
    backfill: Option<&mut rusqlite::Statement<'_>>,
) -> Result<Sample> {
    let id = r.get(0)?;
    let labels = [r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?];
    let endpoint = r.get(7)?;
    let error = r.get(9)?;
    let source = r.get(10)?;
    let incomplete = r.get(12)?;
    let req = r.get(15)?;
    names.load([endpoint, error, source, incomplete, req])?;
    let name = |id: Option<i64>| id.and_then(|i| names.get(&i)).map(String::as_str);
    let f = Facts {
        status: r.get(8)?,
        error: name(error),
        source: name(source),
        upstream_status: r.get(11)?,
        endpoint: name(endpoint),
        incomplete: name(incomplete),
        retries: r.get(13)?,
        switches: r.get(14)?,
    };
    let (outcome, cause) = if let Some(st) = backfill {
        let class = problem::classify(&f);
        if class.outcome != Outcome::Completed {
            st.execute(rusqlite::params![
                class.outcome as i64,
                class.cause.and_then(problem::cause_id),
                id
            ])?;
        }
        (class.outcome, class.cause)
    } else {
        (
            Outcome::from_id(r.get::<_, u8>(24)? as usize)?,
            r.get::<_, Option<u8>>(29)?
                .map(usize::from)
                .and_then(problem::cause_name),
        )
    };
    Ok(Sample::new(
        id,
        labels,
        r.get(6)?,
        &f,
        outcome,
        cause,
        matches!(name(req), Some("priority" | "flex")) && req != labels[4],
        matches!(r.get::<_, i64>(16)?, 1 | 2),
        r.get(17)?,
        r.get(18)?,
        [r.get(19)?, r.get(20)?, r.get(21)?, r.get(22)?, r.get(23)?],
        ImageUsage::read(r, 25)?,
        count_cap,
    ))
}

#[derive(Default)]
pub struct Batch {
    hours: HashMap<Key, (Counts, [Sparse; 3], i64, i64)>,
    sends: HashMap<[i64; 2], i64>,
}

impl Batch {
    pub fn add(&mut self, row: Sample, sent_ms: i64) {
        let [hour, account, ..] = row.key;
        let last_sent = self.sends.entry([hour, account]).or_insert(sent_ms);
        *last_sent = (*last_sent).max(sent_ms);
        let (counts, hist, last, max_input) = self.hours.entry(row.key).or_default();
        *max_input = (*max_input).max(row.counts.in_tok);
        counts.merge(&row.counts);
        *last = (*last).max(row.id);
        for (h, s) in hist.iter_mut().zip(row.latency) {
            if let Some(ms) = s {
                h.0.push((bin(ms), 1))
            }
        }
    }
    pub fn flush(&mut self, c: &Connection) -> Result<()> {
        if self.hours.is_empty() {
            return Ok(());
        }
        let mut read = c.prepare_cached(
            "SELECT ttft_hist,stream_ttft_hist,dur_hist FROM hourly_rollup
            WHERE (hour_ms,account,model,key,instance,tier,prewarm,price_model,img_state)=(?,?,?,?,?,?,?,?,?)",
        )?;
        let cols = Counts::COLUMNS;
        static UPSERT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        let sql = UPSERT.get_or_init(|| {
            let update = cols
                .iter()
                .map(|k| format!("{k}={k}+excluded.{k}"))
                .collect::<Vec<_>>()
                .join(",");
            let fields = cols.join(",");
            let values = vec!["?"; cols.len() + 14].join(",");
            format!(
                "INSERT INTO hourly_rollup({KEYS},{fields},max_input,last_id,{HIST})
                 VALUES ({values}) ON CONFLICT DO UPDATE SET {update},
                 max_input=max(max_input,excluded.max_input),last_id=max(last_id,excluded.last_id),
                 ttft_hist=excluded.ttft_hist,stream_ttft_hist=excluded.stream_ttft_hist,
                 dur_hist=excluded.dur_hist"
            )
        });
        let mut put = c.prepare_cached(sql)?;
        let mut ps = Vec::with_capacity(cols.len() + 14);
        let mut scope = HashMap::<[i64; 4], (i64, i64)>::new();
        for (key, (counts, mut hist, last, max_input)) in self.hours.drain() {
            let (rows, latest) = scope.entry([key[0], key[2], key[3], key[4]]).or_default();
            *rows += counts.req_count + counts.prewarm_count;
            *latest = (*latest).max(last);
            read.query_row(key, |r| {
                for (i, h) in hist.iter_mut().enumerate() {
                    h.merge(r.get_ref(i)?.as_blob()?)?
                }
                Ok(())
            })
            .optional()?;
            ps.clear();
            ps.extend(key.map(Value::from));
            counts.bind(&mut ps);
            ps.push(max_input.into());
            ps.push(last.into());
            ps.extend(hist.iter_mut().map(|h| Value::Blob(h.encode())));
            put.execute(params_from_iter(&ps))?;
        }
        let mut st = c.prepare_cached(
            "INSERT INTO hourly_scope VALUES(?,?,?,?,?,?) ON CONFLICT DO UPDATE SET
             rows=rows+excluded.rows,last_id=max(last_id,excluded.last_id)",
        )?;
        for ([hour, model, key, instance], (rows, last)) in scope {
            st.execute([hour, model, key, instance, rows, last])?;
        }
        let mut sent = c.prepare_cached(
            "INSERT INTO hourly_send VALUES(?,?,?) ON CONFLICT DO UPDATE SET
             max_sent_ms=max(max_sent_ms,excluded.max_sent_ms)",
        )?;
        for ([hour, account], max_sent) in self.sends.drain() {
            sent.execute([hour, account, max_sent])?;
        }
        Ok(())
    }
}

pub fn rebuild(c: &Connection, lo: i64, hi: i64, migrate: bool) -> Result<()> {
    let mut batch = Batch::default();
    let mut names = LabelNames::new(c);
    let mut update = if migrate {
        Some(c.prepare("UPDATE requests SET outcome=?,cause=? WHERE id=?")?)
    } else {
        None
    };
    let mut st = c.prepare(&format!(
        "SELECT {RAW},{} AS sent_ms FROM requests r LEFT JOIN request_obs o USING(id)
         WHERE r.id BETWEEN ? AND ? ORDER BY r.id",
        crate::cycle_share::sent_ms("r")
    ))?;
    let mut rows = st.query([lo, hi])?;
    let mut n = 0;
    while let Some(r) = rows.next()? {
        batch.add(
            raw(r, &mut names, false, update.as_mut())?,
            r.get("sent_ms")?,
        );
        n += 1;
        if n % 4096 == 0 {
            batch.flush(c)?;
        }
    }
    batch.flush(c)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn every_millisecond_within_one_percent() {
        for ms in 0..=HOUR as u32 {
            let v = representative(bin(ms) as usize);
            assert!(v == ms || v.abs_diff(ms) * 100 < ms, "{v} vs {ms}");
        }
    }
}
