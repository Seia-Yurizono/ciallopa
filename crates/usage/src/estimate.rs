//! Weighted Theil–Sen capacity anchored to included credits, with whole-span bounds.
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
    Unpriced,
}
impl Confidence {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Fallback => "fallback",
            Self::LowerOnly => "lower_only",
            Self::Insufficient => "insufficient",
            Self::Unpriced => "unpriced",
        }
    }
}

/// One aligned observation: `used_percent` at this snapshot and credits accumulated since
/// the first snapshot of the cycle (`credits == 0` at the first point).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    pub pct: f64,
    pub credits: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Capacity {
    /// Point estimate of full-window capacity in credits. `None` when we should show nothing
    /// (or only a lower bound).
    pub capacity: Option<f64>,
    pub remaining: Option<f64>,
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
            remaining: None,
            lo: None,
            hi: None,
            credits_used,
            coverage_gap: false,
            confidence: Confidence::Insufficient,
        }
    }
}

/// Fit credits per percentage point. Repeated snapshots on a plateau
/// contribute to the ledger, but only the first arrival votes.
pub fn estimate(points: &[Point], credits_used: f64, full: bool) -> Capacity {
    estimate_with_dense_gap(points, credits_used, full, true)
}

pub(crate) fn estimate_with_dense_gap(
    points: &[Point],
    credits_used: f64,
    full: bool,
    detect_dense: bool,
) -> Capacity {
    let mut points = points.to_vec();
    points.dedup_by(|a, b| a.pct == b.pct);
    let [first, .., last] = points.as_slice() else {
        return Capacity::insufficient(credits_used);
    };
    let span_dp = last.pct - first.pct;
    if span_dp < MIN_PAIR_DELTA_PCT {
        return Capacity::insufficient(credits_used);
    }
    let span_dc = last.credits - first.credits;
    let (span_lo, span_hi) = quant_bound(span_dc, span_dp);
    let tail = (credits_used - last.credits).max(0.0);
    let remaining = |slope: f64| {
        if full {
            0.0
        } else {
            ((100.0 - last.pct).max(0.0) * slope - tail).max(0.0)
        }
    };

    // Only remove steps that are too cheap for the whole span even
    // allowing for rounding. Rate drift alone need not imply missing data.
    let (mut covered_pct, mut covered_credits) = (span_dp, span_dc);
    let mut gap = false;
    for pair in points.windows(2) {
        let step = pair[1].pct - pair[0].pct;
        let cost = pair[1].credits - pair[0].credits;
        if step >= MIN_PAIR_DELTA_PCT && quant_bound(cost, step).1 < span_lo {
            gap = true;
            covered_pct -= step;
            covered_credits -= cost;
        }
    }
    if detect_dense {
        if let Some((pct, credits)) = dense_gaps(&points, span_lo) {
            gap = true;
            covered_pct -= pct;
            covered_credits -= credits;
        }
    }
    if gap {
        let mut result = Capacity {
            coverage_gap: true,
            ..Capacity::insufficient(credits_used)
        };
        if covered_pct >= MIN_PAIR_DELTA_PCT && covered_credits > 0.0 {
            let slope = covered_credits / covered_pct;
            result.capacity = Some((slope * 100.0).max(credits_used));
            result.remaining = Some(remaining(slope));
            result.lo = Some(credits_used);
            result.confidence = Confidence::Fallback;
        } else if credits_used > 0.0 {
            result.lo = Some(credits_used);
            result.confidence = Confidence::LowerOnly;
        }
        return result;
    }

    let mut slopes = Vec::new();
    for (i, a) in points.iter().enumerate() {
        for b in &points[i + 1..] {
            let dp = b.pct - a.pct;
            let dc = b.credits - a.credits;
            if dp >= MIN_PAIR_DELTA_PCT && dc > 0.0 {
                slopes.push((dc / dp, dp));
            }
        }
    }
    if slopes.is_empty() {
        return Capacity::insufficient(credits_used);
    }
    let slope = weighted_median(&mut slopes);
    let rem = remaining(slope);
    // Only extrapolate the missing prefix and the unspent suffix.
    let cap = credits_used + first.pct * slope + rem;
    let lo = span_lo.max(credits_used);
    let bounded = lo <= cap && cap <= span_hi;
    Capacity {
        capacity: Some(cap),
        remaining: Some(rem),
        lo: if bounded {
            Some(lo)
        } else {
            (credits_used > 0.0).then_some(credits_used)
        },
        hi: bounded.then_some(span_hi),
        credits_used,
        coverage_gap: false,
        confidence: if bounded {
            Confidence::Ok
        } else {
            Confidence::Fallback
        },
    }
}

/// Group cheap small steps before applying the same rounding test as a large
/// step. Require a flat stretch or evidence of normal spend on both sides,
/// so a change of rates at one end alone cannot trigger exclusion.
fn dense_gaps(points: &[Point], span_lo: f64) -> Option<(f64, f64)> {
    let lower = span_lo / 100.0; // credits per percentage point
    let dense = |d: f64| d > 0.0 && d < MIN_PAIR_DELTA_PCT;
    let cheap = |&(d, c): &(f64, f64)| dense(d) && c < 0.8 * lower * d;
    let mut steps = points
        .windows(2)
        .map(|p| (p[1].pct - p[0].pct, p[1].credits - p[0].credits))
        .peekable();
    let (mut gap_pct, mut gap_credits) = (0.0, 0.0);
    let mut clean = 0.0;
    let mut saw_clean = false;
    let mut gap_after_clean = false;
    let mut confirmed = false;
    while let Some(&(d, c)) = steps.peek() {
        if !cheap(&(d, c)) {
            steps.next();
            clean = if dense(d) && c >= lower * d {
                clean + d
            } else {
                0.0
            };
            if clean >= MIN_PAIR_DELTA_PCT {
                saw_clean = true;
                confirmed |= gap_after_clean;
            }
            continue;
        }
        clean = 0.0;
        let (mut pct, mut credits, mut flat) = (0.0, 0.0, 0.0);
        let mut has_flat_run = false;
        while let Some((d, c)) = steps.next_if(cheap) {
            pct += d;
            credits += c;
            flat = if c == 0.0 { flat + d } else { 0.0 };
            has_flat_run |= flat >= MIN_PAIR_DELTA_PCT;
        }
        if pct >= MIN_PAIR_DELTA_PCT && quant_bound(credits, pct).1 < span_lo {
            gap_pct += pct;
            gap_credits += credits;
            gap_after_clean |= saw_clean;
            confirmed |= has_flat_run;
        }
    }
    confirmed.then_some((gap_pct, gap_credits))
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
        let e = estimate(&p, p.last().unwrap().credits, false);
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
        let e = estimate(&p, p.last().unwrap().credits, false);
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
    fn concurrent_request_lag_stays_ok_and_bounded() {
        // 2.5 credits per request on a 1000-credit window. The reported
        // percent can lag the start-order ledger by up to three requests.
        for seed in 1..=20 {
            let mut state = seed as u32;
            let mut points = Vec::new();
            for i in 0..=320 {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                let lag = (state >> 30) as i32;
                points.push(Point {
                    pct: (f64::from((i - lag).max(0)) / 4.0).round(),
                    credits: f64::from(i) * 2.5,
                });
            }
            let e = estimate(&points, 800.0, false);
            assert_eq!(e.confidence, Confidence::Ok, "seed {seed}: {e:?}");
            let cap = e.capacity.unwrap();
            assert!((cap - 1000.0).abs() < 30.0, "seed {seed}: {e:?}");
            let bounds = e.lo.unwrap()..=e.hi.unwrap();
            assert!(
                bounds.contains(&cap) && bounds.contains(&1000.0),
                "seed {seed}: {e:?}"
            );
            assert!(!e.coverage_gap);
        }
    }

    #[test]
    fn drifting_partial_window_and_origin_tail_full_accounting() {
        let points: Vec<_> = (0..=80)
            .map(|p| Point {
                pct: f64::from(p),
                credits: f64::from(10 * p + 4 * (p - 65).max(0)),
            })
            .collect();
        let e = estimate(&points, 860.0, false);
        assert_eq!(e.remaining, Some(200.0));
        assert_eq!(e.capacity, Some(1060.0));
        assert_eq!(e.confidence, Confidence::Fallback);
        assert_eq!((e.lo, e.hi), (Some(860.0), None));
        assert!(!e.coverage_gap);

        let points: Vec<_> = (10..=99)
            .map(|p| Point {
                pct: f64::from(p),
                credits: f64::from((p - 10) * 10),
            })
            .collect();
        for (full, cap, rem) in [(false, 1000.0, 8.0), (true, 992.0, 0.0)] {
            let e = estimate(&points, 892.0, full);
            assert_eq!(e.capacity, Some(cap));
            assert_eq!(e.remaining, Some(rem));
            assert_eq!(e.confidence, Confidence::Ok);
            assert!(!e.coverage_gap);
        }
    }

    #[test]
    fn estimate_collapses_plateaus_before_voting() {
        let points = pts(&[
            (0.0, 0.0),
            (0.0, 9.0),
            (10.0, 10.0),
            (20.0, 20.0),
            (20.0, 23.0),
        ]);
        let e = estimate(&points, 23.0, false);
        assert_eq!(e.remaining, Some(77.0));
        assert_eq!(e.confidence, Confidence::Ok, "{e:?}");
        assert!((e.capacity.unwrap() - 100.0).abs() < 1e-9);
        assert!(e.lo.unwrap() < 100.0 && e.hi.unwrap() > 100.0);
        assert!(!e.coverage_gap);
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
        let e = estimate(&p, p.last().unwrap().credits, false);
        assert!(e.coverage_gap, "{e:?}");
        assert_eq!(e.confidence, Confidence::Fallback);
        assert!((e.capacity.unwrap() - 1000.0).abs() < 1e-9);
        assert_eq!(e.remaining, Some(300.0));
        assert_eq!((e.lo, e.hi), (Some(500.0), None));
    }

    #[test]
    fn dense_external_bursts_restore_capacity_and_remaining() {
        // 68 one-point steps, 6,314 local credits. Even the eight-point
        // stretch with no local spend is invisible to a single-step check.
        let mut p = pts(&[(0., 0.)]);
        let mut credits = 0.;
        for (count, cost) in [(30, 181.1), (10, 10.), (10, 28.1), (8, 0.), (10, 50.)] {
            for _ in 0..count {
                credits += cost;
                p.push(Point {
                    pct: p.len() as f64,
                    credits,
                });
            }
        }
        let e = estimate(&p, credits, false);
        assert!(e.coverage_gap, "{e:?}");
        assert_eq!(e.confidence, Confidence::Fallback);
        assert_eq!(e.lo, Some(credits));
        let capacity = e.capacity.unwrap();
        assert!(capacity > 14_000., "{e:?}");
        assert!(
            (e.remaining.unwrap() - 0.32 * capacity).abs() < 1e-6,
            "{e:?}"
        );
    }

    #[test]
    fn dense_alternating_rounding_is_not_a_coverage_gap() {
        for jitter in [-0.49, 0.49] {
            let p: Vec<_> = (0..=66)
                .map(|i| Point {
                    pct: f64::from(i),
                    credits: 180. * (f64::from(i) + if i % 2 == 1 { jitter } else { 0. }),
                })
                .collect();
            let e = estimate(&p, 11_880., false);
            assert!(!e.coverage_gap, "{e:?}");
            assert!((e.capacity.unwrap() - 18_000.).abs() < 1e-6, "{e:?}");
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
        let e = estimate(&p, 150.0, true);
        assert_eq!(e.capacity, Some(150.0));
        assert_eq!(e.remaining, Some(0.0));
        assert_eq!(e.lo, Some(150.0));
        assert!(!e.coverage_gap);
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
        let e = estimate(&p, 60.0, false);
        assert!(e.coverage_gap, "{e:?}");
        assert_eq!(e.confidence, Confidence::Fallback);
        let cap = e.capacity.unwrap();
        assert!(cap >= e.credits_used.max(e.lo.unwrap()), "{e:?}");
        // Omit the 15-point jump with only 3 credits. The expensive one-point
        // step stays in the covered span, which has 55 credits over 41 points.
        assert!((cap - 5500.0 / 41.0).abs() < 1e-9, "{e:?}");

        let e = estimate(&p, 140.0, false);
        assert!(e.coverage_gap, "{e:?}");
        assert_eq!(e.capacity, Some(140.0));
        assert_eq!(e.lo, Some(140.0));
    }

    #[test]
    fn too_small_delta_shows_nothing() {
        let p = pts(&[(10.0, 0.0), (12.0, 20.0), (14.0, 40.0)]);
        let e = estimate(&p, p.last().unwrap().credits, false);
        assert_eq!(e.confidence, Confidence::Insufficient);
        assert!(e.capacity.is_none());
    }

    #[test]
    fn show_nothing_rather_than_zero() {
        let p = pts(&[(10.0, 0.0), (30.0, 0.0)]);
        let e = estimate(&p, p.last().unwrap().credits, false);
        assert!(e.capacity.is_none());
        assert_eq!(e.confidence, Confidence::Insufficient);
        assert!(e.remaining.is_none());
    }

    #[test]
    fn dense_low_cost_run_requires_clean_steps_on_both_sides() {
        let p = pts(&[
            (0., 0.),
            (3., 30.),
            (5., 50.),
            (8., 53.),
            (10., 55.),
            (13., 85.),
            (15., 105.),
        ]);
        // A one-sided change in rates is not enough evidence of missing usage.
        assert!(!estimate(&p[1..], 105., false).coverage_gap);
        assert!(!estimate(&p[..6], 85., false).coverage_gap);
        for (full, remaining) in [(false, 845.), (true, 0.)] {
            let e = estimate(&p, 110., full);
            assert!(e.coverage_gap, "{e:?}");
            assert_eq!(e.capacity, Some(1000.));
            assert_eq!(e.remaining, Some(remaining));
            assert_eq!(e.lo, Some(110.));
        }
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
