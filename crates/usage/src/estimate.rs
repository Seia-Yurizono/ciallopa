//! Weighted Theil–Sen capacity with quantization bounds and a whole-span fallback.
use serde::Serialize;

/// Minimum |Δ%| between a pair before it votes in Theil–Sen (same default as `min_delta_pct`).
pub const MIN_PAIR_DELTA_PCT: f64 = 5.0;

/// Assumed rounding half-width of an integer `used_percent` (Codex client uses `.round()`).
const HALF_BIN: f64 = 0.5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    Ok,
    Fallback,
    LowerOnly,
    Insufficient,
}
impl Confidence {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Fallback => "fallback",
            Self::LowerOnly => "lower_only",
            Self::Insufficient => "insufficient",
        }
    }
}

/// One aligned observation: `used_percent` at this snapshot and credits accumulated since
/// the first snapshot of the cycle (`credits == 0` at the first point).
#[derive(Debug, Clone, Copy)]
pub struct Point {
    pub pct: f64,
    pub credits: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Capacity {
    /// Point estimate of full-window capacity in credits. `None` when we should show nothing
    /// (or only a lower bound).
    pub capacity: Option<f64>,
    pub lo: Option<f64>,
    pub hi: Option<f64>,
    pub credits_used: f64,
    pub coverage_gap: bool,
    pub confidence: Confidence,
}

impl Capacity {
    fn insufficient(credits_used: f64) -> Self {
        Self {
            capacity: None,
            lo: None,
            hi: None,
            credits_used,
            coverage_gap: false,
            confidence: Confidence::Insufficient,
        }
    }
}

/// Δ%-weighted Theil–Sen of credits vs percent, plus intersecting quantization bounds.
pub fn estimate(points: &[Point], credits_used: f64) -> Capacity {
    if points.len() < 2 {
        return Capacity::insufficient(credits_used);
    }
    // Included credits after the last usable snapshot also belong to this cycle.
    let mut lo = credits_used;
    let mut hi = f64::INFINITY;
    let mut slopes = Vec::new();
    for (i, a) in points.iter().enumerate() {
        for b in &points[i + 1..] {
            let dp = b.pct - a.pct;
            if dp < MIN_PAIR_DELTA_PCT {
                continue;
            }
            let dc = b.credits - a.credits;
            let (lower, upper) = quant_bound(dc, dp);
            lo = lo.max(lower);
            hi = hi.min(upper);
            if lo > hi {
                return fallback(points, credits_used);
            }
            if dc > 0.0 {
                slopes.push((dc / dp * 100.0, dp));
            }
        }
    }
    if slopes.is_empty() {
        return Capacity::insufficient(credits_used);
    }
    Capacity {
        capacity: Some(weighted_median(&mut slopes).clamp(lo, hi)),
        lo: Some(lo),
        hi: Some(hi),
        credits_used,
        coverage_gap: false,
        confidence: Confidence::Ok,
    }
}

/// Local slopes can disagree simply because the credit cost per percent drifts.
/// Use the aligned span for extrapolation. A single large advance with too few
/// recorded credits even allowing for rounding is evidence of possible missing
/// usage; exclude that interval from the extrapolation, but still count its credits.
fn fallback(points: &[Point], credits_used: f64) -> Capacity {
    let first = points[0];
    let last = points[points.len() - 1];
    let dp = last.pct - first.pct;
    let dc = last.credits - first.credits;
    let mut covered_pct = dp;
    let mut covered_credits = dc;
    let mut gap = false;
    if dp >= MIN_PAIR_DELTA_PCT {
        let (span_lo, _) = quant_bound(dc, dp);
        let mut prev = first;
        for &next in &points[1..] {
            let step = next.pct - prev.pct;
            if step == 0.0 {
                continue; // keep the first snapshot of each plateau
            }
            let cost = next.credits - prev.credits;
            if step >= MIN_PAIR_DELTA_PCT && quant_bound(cost, step).1 < span_lo {
                gap = true;
                covered_pct -= step;
                covered_credits -= cost;
            }
            prev = next;
        }
    }
    let capacity = (covered_pct >= MIN_PAIR_DELTA_PCT && covered_credits > 0.0)
        .then(|| (covered_credits * 100.0 / covered_pct).max(credits_used));
    Capacity {
        capacity,
        lo: (credits_used > 0.0).then_some(credits_used),
        hi: None,
        credits_used,
        coverage_gap: gap,
        confidence: if capacity.is_some() {
            Confidence::Fallback
        } else if credits_used > 0.0 {
            Confidence::LowerOnly
        } else {
            Confidence::Insufficient
        },
    }
}

/// Capacity bounds implied by one pair, assuming each percent was rounded to nearest integer.
/// `dp` is the observed (already-rounded) percent difference.
/// capacity = credits / (true_Δp / 100) = credits * 100 / true_Δp
/// true_Δp ∈ [dp − 1, dp + 1].
fn quant_bound(credits: f64, dp: f64) -> (f64, f64) {
    debug_assert!(dp >= MIN_PAIR_DELTA_PCT);
    (
        credits * 100.0 / (dp + 2.0 * HALF_BIN),
        credits * 100.0 / (dp - 2.0 * HALF_BIN),
    )
}

/// Weighted median of `(value, weight)` pairs. `pairs` is sorted in place by value.
fn weighted_median(pairs: &mut [(f64, f64)]) -> f64 {
    pairs.sort_by(|a, b| a.0.total_cmp(&b.0));
    let total: f64 = pairs.iter().map(|(_, w)| *w).sum();
    let mut acc = 0.0;
    for (v, w) in pairs.iter() {
        acc += *w;
        if acc * 2.0 >= total {
            return *v;
        }
    }
    pairs.last().map(|(v, _)| *v).unwrap_or(0.0)
}

/// Snapshots at or above this percent are censored: the window may be full while purchased
/// credits keep serving, so the true used share is only known to be ≥ this value.
pub const FULL_PCT: f64 = 99.5;

/// Build aligned `(percent, cumulative credits)` points.
/// `obs` is `(id, used_percent)` in id order; `reqs` is `(id, credits)` of requests whose
/// tokens landed after the snapshot they share an id with (so credits at snapshot `I` sum
/// requests with `first_id ≤ req.id < I`). The first snapshot is the origin (credits = 0).
pub fn points_from(obs: &[(i64, f64)], reqs: &[(i64, f64)]) -> Vec<Point> {
    if obs.is_empty() {
        return Vec::new();
    }
    let first_id = obs[0].0;
    let mut pts = Vec::with_capacity(obs.len());
    let mut ri = 0;
    let mut cum = 0.0;
    // Requests at/after the first snapshot and before the current one.
    for &(id, pct) in obs {
        while ri < reqs.len() && reqs[ri].0 < id {
            if reqs[ri].0 >= first_id {
                cum += reqs[ri].1;
            }
            ri += 1;
        }
        pts.push(Point { pct, credits: cum });
    }
    pts
}

/// Historical-median band used to flag a capacity change (no smoothing).
pub(crate) fn trend_flag(capacity: f64, historical_median: f64) -> Option<&'static str> {
    if historical_median <= 0.0 || !capacity.is_finite() {
        return None;
    }
    let r = capacity / historical_median;
    if r < 0.7 {
        Some("down")
    } else if r > 1.4 {
        Some("up")
    } else {
        Some("ok")
    }
}

/// Median of a slice of capacities (skips non-finite).
pub(crate) fn median(xs: &[f64]) -> Option<f64> {
    let mut xs: Vec<f64> = xs
        .iter()
        .copied()
        .filter(|x| x.is_finite() && *x > 0.0)
        .collect();
    if xs.is_empty() {
        return None;
    }
    xs.sort_by(|a, b| a.total_cmp(b));
    let n = xs.len();
    if n % 2 == 1 {
        Some(xs[n / 2])
    } else {
        Some((xs[n / 2 - 1] + xs[n / 2]) / 2.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pts(pairs: &[(f64, f64)]) -> Vec<Point> {
        pairs
            .iter()
            .map(|&(pct, credits)| Point { pct, credits })
            .collect()
    }

    #[test]
    fn clean_linear_recovers_capacity() {
        // 10 credits per percent → capacity 1000.
        let p = pts(&[(10.0, 0.0), (20.0, 100.0), (40.0, 300.0), (70.0, 600.0)]);
        let e = estimate(&p, p.last().unwrap().credits);
        assert_eq!(e.confidence, Confidence::Ok);
        assert!(!e.coverage_gap);
        let cap = e.capacity.unwrap();
        assert!((cap - 1000.0).abs() < 1.0, "{cap}");
        assert!(e.lo.unwrap() < cap && e.hi.unwrap() > cap);
        assert!((e.credits_used - 600.0).abs() < 1e-9);
    }

    #[test]
    fn integer_quantization_still_bounded() {
        // True capacity 1000; percents rounded to integers.
        let raw = [0.4, 10.4, 25.6, 50.4];
        let creds = [0.0, 100.0, 252.0, 500.0];
        let p: Vec<Point> = raw
            .iter()
            .zip(creds)
            .map(|(&pct, credits)| Point {
                pct: f64::round(pct),
                credits,
            })
            .collect();
        let e = estimate(&p, p.last().unwrap().credits);
        assert_eq!(e.confidence, Confidence::Ok);
        let cap = e.capacity.unwrap();
        assert!(
            (cap - 1000.0).abs() / 1000.0 < 0.05,
            "cap={cap} lo={:?} hi={:?}",
            e.lo,
            e.hi
        );
        assert!(e.lo.unwrap() <= 1000.0 && e.hi.unwrap() >= 1000.0);
    }

    #[test]
    fn unseen_usage_empties_intersection_and_flags_gap() {
        // After 20% we "miss" 200 credits of other-client usage: next visible jump is too steep.
        let p = pts(&[
            (0.0, 0.0),
            (20.0, 200.0),
            // other client used 20% (=200 credits) unseen, then we add 100
            (50.0, 300.0),
            (70.0, 500.0),
        ]);
        let e = estimate(&p, p.last().unwrap().credits);
        assert!(e.coverage_gap, "{e:?}");
        assert!(
            e.confidence == Confidence::Fallback || e.confidence == Confidence::LowerOnly,
            "{:?}",
            e.confidence
        );
        if let Some(cap) = e.capacity {
            assert!(cap > 0.0);
        } else {
            assert!(e.lo.unwrap() > 0.0);
        }
    }

    #[test]
    fn isolated_expensive_step_does_not_define_the_window_lower_bound() {
        let p: Vec<Point> = (0..=100)
            .map(|i| Point {
                pct: f64::from(i),
                credits: f64::from(i) + if i >= 50 { 50.0 } else { 0.0 },
            })
            .collect();
        let e = estimate(&p, p.last().unwrap().credits);
        assert!(e.capacity.unwrap() >= e.lo.unwrap(), "{e:?}");
        assert_eq!(e.capacity, Some(150.0));
    }

    #[test]
    fn fallback_excludes_a_coverage_gap_and_respects_included_usage() {
        let p = pts(&[
            (0.0, 0.0),
            (10.0, 10.0),
            (25.0, 13.0),
            (35.0, 23.0),
            (45.0, 33.0),
            (55.0, 43.0),
            (56.0, 58.0),
        ]);
        let e = estimate(&p, 60.0);
        assert!(e.coverage_gap, "{e:?}");
        assert_eq!(e.confidence, Confidence::Fallback);
        let cap = e.capacity.unwrap();
        assert!(cap >= e.credits_used.max(e.lo.unwrap()), "{e:?}");
        // Omit the 15-point jump with only 3 credits. The expensive one-point
        // step stays in the covered span, which has 55 credits over 41 points.
        assert!((cap - 5500.0 / 41.0).abs() < 1e-9, "{e:?}");

        let e = estimate(&p, 140.0);
        assert!(e.coverage_gap, "{e:?}");
        assert_eq!(e.capacity, Some(140.0));
        assert_eq!(e.lo, Some(140.0));
    }

    #[test]
    fn fast_and_ultrafast_credits_scale() {
        // Same tokens, Ultrafast costs 8/2.5 = 3.2× Fast credits; capacity should scale.
        let fast = pts(&[(0.0, 0.0), (20.0, 50.0), (40.0, 100.0)]);
        let ultra = pts(&[(0.0, 0.0), (20.0, 160.0), (40.0, 320.0)]);
        let ef = estimate(&fast, 100.0);
        let eu = estimate(&ultra, 320.0);
        assert_eq!(ef.confidence, Confidence::Ok);
        assert_eq!(eu.confidence, Confidence::Ok);
        assert!((eu.capacity.unwrap() / ef.capacity.unwrap() - 3.2).abs() < 0.05);
    }

    #[test]
    fn too_small_delta_shows_nothing() {
        let p = pts(&[(10.0, 0.0), (12.0, 20.0), (14.0, 40.0)]);
        let e = estimate(&p, p.last().unwrap().credits);
        assert_eq!(e.confidence, Confidence::Insufficient);
        assert!(e.capacity.is_none());
    }

    #[test]
    fn show_nothing_rather_than_zero() {
        let p = pts(&[(10.0, 0.0), (30.0, 0.0)]);
        let e = estimate(&p, p.last().unwrap().credits);
        assert!(e.capacity.is_none());
        assert_ne!(e.capacity, Some(0.0));
    }

    #[test]
    fn points_align_to_snapshot_ids() {
        let obs = [(100, 10.0), (200, 20.0), (300, 40.0)];
        let reqs = [(100, 5.0), (150, 10.0), (200, 15.0), (250, 20.0)];
        let p = points_from(&obs, &reqs);
        assert_eq!(p.len(), 3);
        assert!((p[0].credits - 0.0).abs() < 1e-9);
        assert!((p[1].credits - 15.0).abs() < 1e-9); // reqs 100 and 150
        assert!((p[2].credits - 50.0).abs() < 1e-9); // +200 +250
    }

    #[test]
    fn fallback_merges_equal_percent_runs() {
        // 10 credits per percent. Dense snapshots of an unchanged percent (another window
        // moved) used to split each step into a tiny first segment and a long tail.
        let mut raw = vec![(0.0, 0.0)];
        for step in 1..=6 {
            let base = f64::from(step - 1) * 100.0;
            for k in 1..=9 {
                raw.push((f64::from(step - 1) * 10.0, base + f64::from(k) * 10.0));
            }
            raw.push((f64::from(step) * 10.0, base + 100.0));
        }
        let e = fallback(&pts(&raw), 600.0);
        assert_eq!(e.confidence, Confidence::Fallback);
        let cap = e.capacity.unwrap();
        assert!((cap - 1000.0).abs() / 1000.0 < 0.15, "{cap}");
    }

    #[test]
    fn trend_band() {
        assert_eq!(trend_flag(100.0, 100.0), Some("ok"));
        assert_eq!(trend_flag(200.0, 100.0), Some("up"));
        assert_eq!(trend_flag(50.0, 100.0), Some("down"));
        assert_eq!(trend_flag(70.0, 100.0), Some("ok"));
        assert_eq!(trend_flag(140.0, 100.0), Some("ok"));
        assert_eq!(median(&[10.0, 30.0, 20.0]), Some(20.0));
        assert_eq!(median(&[10.0, 30.0]), Some(20.0));
    }
}
