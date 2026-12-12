//! Official ChatGPT Standard credit rates and model-specific Fast / Ultrafast multipliers.
//!
//! Standard rates are credits per 1M tokens. Included usage and purchased credits use
//! separate multipliers. GPT-6.2 Astra and Sol have a promotional purchased Ultrafast
//! multiplier through February 2027 (Pacific time). Unknown models and unpublished speeds
//! return `None`. Cache-write tokens are treated as uncached input (they are part of `input`).
use crate::prices::{Tier, Usage};

/// 2027-03-01 00:00 Pacific (08:00 UTC).
const GPT_6_2_ULTRA_PROMO_END_MS: i64 = 1_803_888_000_000;

#[derive(Clone, Copy)]
enum SpeedRates {
    Legacy,
    Gpt62,
    StandardOnly,
}

use SpeedRates::{Gpt62, Legacy, StandardOnly};

/// Per-1M-token Standard credit rates.
struct CreditRates {
    input: f64,
    cached: f64,
    output: f64,
    speed: SpeedRates,
}

impl CreditRates {
    const fn new(input: f64, cached: f64, output: f64, speed: SpeedRates) -> Self {
        Self {
            input,
            cached,
            output,
            speed,
        }
    }

    fn at(&self, x: f64, u: Usage) -> f64 {
        let cached = u.cached.max(0) as f64;
        let fresh = (u.input - u.cached).max(0) as f64;
        let out = u.output.max(0) as f64;
        (fresh * self.input + cached * self.cached + out * self.output) * x / 1e6
    }
}

/// Official Standard rates from ChatGPT pricing (learn.chatgpt.com / docs/pricing).
/// Names are stored lowercase; dated snapshot suffixes are stripped before lookup.
const RATES: &[(&str, CreditRates)] = &[
    (
        "gpt-6.2-astra",
        CreditRates::new(200.0, 10.0, 1000.0, Gpt62),
    ),
    (
        "gpt-6.2-astra-law",
        CreditRates::new(200.0, 10.0, 1000.0, StandardOnly),
    ),
    ("gpt-6.2-sol", CreditRates::new(50.0, 2.5, 250.0, Gpt62)),
    ("gpt-6-astra", CreditRates::new(250.0, 25.0, 1250.0, Legacy)),
    (
        "gpt-6-astra-law",
        CreditRates::new(250.0, 25.0, 1250.0, Legacy),
    ),
    ("gpt-6.1-sol", CreditRates::new(50.0, 2.5, 250.0, Legacy)),
    ("gpt-6.1-terra", CreditRates::new(25.0, 1.25, 125.0, Legacy)),
    ("gpt-6-sol", CreditRates::new(50.0, 5.0, 250.0, Legacy)),
    ("gpt-6-luna", CreditRates::new(2.5, 0.25, 12.5, Legacy)),
    ("gpt-5.6-sol", CreditRates::new(100.0, 10.0, 500.0, Legacy)),
    ("gpt-5.6-terra", CreditRates::new(50.0, 5.0, 300.0, Legacy)),
    ("gpt-5.6-luna", CreditRates::new(5.0, 0.5, 30.0, Legacy)),
    (
        "daybreak-blue",
        CreditRates::new(100.0, 10.0, 500.0, Legacy),
    ),
    (
        "daybreak-red",
        CreditRates::new(312.5, 31.25, 1875.0, Legacy),
    ),
    (
        "gpt-rosalind-research",
        CreditRates::new(125.0, 12.5, 625.0, Legacy),
    ),
    ("gpt-image-2", CreditRates::new(125.0, 31.25, 250.0, Legacy)),
];

/// Extra lowercase aliases → canonical table key.
const ALIASES: &[(&str, &str)] = &[
    ("gpt-6.1-sol-codex", "gpt-6.1-sol"),
    ("gpt-5.6-sol-codex", "gpt-5.6-sol"),
];

fn rates(model: &str) -> Option<&'static CreditRates> {
    let key = crate::strip_snapshot(model.trim()).to_ascii_lowercase();
    if key.is_empty() {
        return None;
    }
    let key = ALIASES
        .iter()
        .find(|(a, _)| *a == key)
        .map(|(_, k)| *k)
        .unwrap_or(key.as_str());
    RATES.iter().find(|(n, _)| *n == key).map(|(_, r)| r)
}

/// Included-usage credits for one request. Flex uses the Standard rate.
pub fn credits(model: Option<&str>, tier: Tier, u: Usage) -> Option<f64> {
    let rates = rates(model?)?;
    Some(rates.at(included_multiplier(rates.speed, tier)?, u))
}

fn included_multiplier(speed: SpeedRates, tier: Tier) -> Option<f64> {
    Some(match (speed, tier) {
        (_, Tier::Standard | Tier::Flex) => 1.0,
        (Legacy, Tier::PriorityFast) => 2.5,
        (Legacy, Tier::Ultrafast) => 8.0,
        (Gpt62, Tier::PriorityFast) => 2.0,
        (Gpt62, Tier::Ultrafast) => 6.0,
        (StandardOnly, Tier::PriorityFast | Tier::Ultrafast) => return None,
    })
}

/// Cycle-share attribution, shared by live forwarding and startup request replay.
pub fn credits_or_weighted(model: Option<&str>, tier: Tier, u: Usage) -> f64 {
    const FALLBACK: CreditRates = CreditRates::new(50.0, 5.0, 200.0, Gpt62);
    let rates = model.and_then(rates).unwrap_or(&FALLBACK);
    rates.at(included_multiplier(rates.speed, tier).unwrap_or(1.0), u)
}

/// Purchased credits (点数) for one request served after the window was full.
pub fn purchased(model: Option<&str>, tier: Tier, at_ms: i64, u: Usage) -> Option<f64> {
    let r = rates(model?)?;
    let x = match (r.speed, tier) {
        (_, Tier::Standard | Tier::Flex) => 1.0,
        (Legacy | Gpt62, Tier::PriorityFast) => 2.0,
        (Gpt62, Tier::Ultrafast) if at_ms < GPT_6_2_ULTRA_PROMO_END_MS => 3.0,
        (Legacy | Gpt62, Tier::Ultrafast) => 6.0,
        (StandardOnly, _) => return None,
    };
    Some(r.at(x, u))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(input: i64, cached: i64, output: i64) -> Usage {
        Usage {
            input,
            cached,
            cache_write: 0,
            output,
        }
    }

    #[test]
    fn cycle_weight_uses_included_rates_then_default_token_weights() {
        assert_eq!(
            credits_or_weighted(Some("gpt-6.2-sol"), Tier::PriorityFast, u(1_000_000, 0, 0)),
            100.
        );
        assert_eq!(
            credits_or_weighted(Some("unknown"), Tier::Standard, u(50, 20, 2)),
            0.002
        );
    }

    #[test]
    fn cycle_weight_fallback_matches_sol_input_credit_scale() {
        for model in ["gpt-6.2-sol", "gpt-6.3-astra"] {
            assert_eq!(
                credits_or_weighted(Some(model), Tier::Standard, u(1_000_000, 0, 0)),
                50.0,
                "{model}"
            );
        }
    }

    #[test]
    fn cycle_weight_calibrates_unpublished_speeds() {
        let usage = u(2_000_000, 1_000_000, 1_000_000);
        for model in [None, Some("unknown"), Some("gpt-6.3-astra")] {
            for (tier, expected) in [
                (Tier::Standard, 255.0),
                (Tier::Flex, 255.0),
                (Tier::PriorityFast, 510.0),
                (Tier::Ultrafast, 1530.0),
            ] {
                assert_eq!(credits_or_weighted(model, tier, usage), expected);
            }
        }
    }

    #[test]
    fn known_and_unknown() {
        assert!(rates("gpt-6.1-sol").is_some());
        assert!(rates("GPT-6.1-Sol-2026-10-01").is_some());
        assert!(rates("gpt-6.1-sol-codex").is_some());
        assert!(rates("mystery-model").is_none());
        assert!(rates("gpt-6.2-sol-codex").is_none());
        assert!(credits(None, Tier::Standard, u(1000, 0, 10)).is_none());
        assert!(credits(Some("nope"), Tier::Standard, u(1000, 0, 10)).is_none());
        let auto_review = Some("codex-auto-review");
        assert_eq!(credits(auto_review, Tier::Standard, u(1000, 0, 10)), None);
        assert_eq!(
            purchased(auto_review, Tier::Standard, 0, u(1000, 0, 10)),
            None
        );
    }

    #[test]
    fn standard_matches_published_per_million() {
        for (model, expected) in [
            ("gpt-6.1-sol", [50.0, 2.5, 250.0]),
            ("gpt-6-astra", [250.0, 25.0, 1250.0]),
            ("gpt-6-astra-law", [250.0, 25.0, 1250.0]),
            ("gpt-6.2-astra", [200.0, 10.0, 1000.0]),
            ("gpt-6.2-astra-law", [200.0, 10.0, 1000.0]),
            ("gpt-6.2-sol", [50.0, 2.5, 250.0]),
        ] {
            let million = 1_000_000;
            let usage = [u(million, 0, 0), u(million, million, 0), u(0, 0, million)];
            for (usage, expected) in usage.into_iter().zip(expected) {
                assert_eq!(
                    credits(Some(model), Tier::Standard, usage),
                    Some(expected),
                    "{model}"
                );
            }
        }
    }

    #[test]
    fn fast_and_ultrafast_are_included_multipliers() {
        let std = credits(
            Some("gpt-6.1-sol"),
            Tier::Standard,
            u(100_000, 20_000, 10_000),
        )
        .unwrap();
        let fast = credits(
            Some("gpt-6.1-sol"),
            Tier::PriorityFast,
            u(100_000, 20_000, 10_000),
        )
        .unwrap();
        let ultra = credits(
            Some("gpt-6.1-sol"),
            Tier::Ultrafast,
            u(100_000, 20_000, 10_000),
        )
        .unwrap();
        assert!((fast - std * 2.5).abs() < 1e-9);
        assert!((ultra - std * 8.0).abs() < 1e-9);
        let flex = credits(Some("gpt-6.1-sol"), Tier::Flex, u(100_000, 20_000, 10_000)).unwrap();
        assert!((flex - std).abs() < 1e-9);
        let usage = u(100_000, 20_000, 10_000);
        let bought = |t| purchased(Some("gpt-6.1-sol"), t, 0, usage).unwrap();
        assert!((bought(Tier::Standard) - std).abs() < 1e-9);
        assert!((bought(Tier::PriorityFast) - std * 2.0).abs() < 1e-9);
        assert!((bought(Tier::Ultrafast) - std * 6.0).abs() < 1e-9);
    }

    #[test]
    fn gpt_6_2_speed_multipliers() {
        let usage = u(1_000_000, 0, 0);
        for (model, standard) in [(Some("gpt-6.2-astra"), 200.0), (Some("gpt-6.2-sol"), 50.0)] {
            assert_eq!(
                credits(model, Tier::PriorityFast, usage),
                Some(standard * 2.0)
            );
            assert_eq!(credits(model, Tier::Ultrafast, usage), Some(standard * 6.0));
            // 2027-03-01 00:00 Pacific, in Unix milliseconds.
            let cutoff = 1_803_888_000_000;
            assert_eq!(
                purchased(model, Tier::PriorityFast, cutoff - 1, usage),
                Some(standard * 2.0)
            );
            assert_eq!(
                purchased(model, Tier::Ultrafast, cutoff - 1, usage),
                Some(standard * 3.0)
            );
            for ms in [cutoff, cutoff + 1] {
                assert_eq!(
                    purchased(model, Tier::Ultrafast, ms, usage),
                    Some(standard * 6.0)
                );
            }
        }
    }

    #[test]
    fn gpt_6_2_astra_law_has_no_speed_rates() {
        let model = Some("gpt-6.2-astra-law");
        let usage = u(1_000_000, 0, 0);
        assert_eq!(purchased(model, Tier::Standard, 0, usage), Some(200.0));
        for tier in [Tier::PriorityFast, Tier::Ultrafast] {
            assert_eq!(credits(model, tier, usage), None);
            assert_eq!(purchased(model, tier, 0, usage), None);
            assert_eq!(
                credits_or_weighted(model, tier, u(2_000_000, 1_000_000, 1_000_000)),
                1210.0
            );
        }
    }
}
