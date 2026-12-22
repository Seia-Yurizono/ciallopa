//! Official ChatGPT Standard credit rates and model-specific Fast / Ultrafast multipliers.
//!
//! Standard rates are credits per 1M tokens. Included usage and purchased credits use
//! separate multipliers. GPT-6.2 Astra and Sol have a promotional purchased Ultrafast
//! multiplier through February 2027 (Pacific time). Unknown models and unpublished speeds
//! return `None`. Cache-write tokens are treated as uncached input (they are part of `input`).
//!
//! An optional `credits.toml` next to `usage.prices` (e.g. `~/.ciallopa/credits.toml`) can
//! override or add model rates and aliases without rebuilding and reloads live on edit.
use crate::prices::{ResolvedPrice, Tier, Usage};
use crate::{images::Bill, Charge, ImageUsage};
use arc_swap::ArcSwap;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// 2027-03-01 00:00 Pacific (08:00 UTC).
const GPT_6_2_ULTRA_PROMO_END_MS: i64 = 1_803_888_000_000;
const MAX_RATE: f64 = 1_000_000.0;
const MAX_MULTIPLIER: f64 = 100.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeedRates {
    Legacy,
    Gpt62,
    #[default]
    StandardFast,
    StandardOnly,
}

use SpeedRates::{Gpt62, Legacy, StandardFast, StandardOnly};

/// Per-1M-token Standard credit rates and optional explicit multiplier overrides.
#[derive(Clone, Copy, Debug, PartialEq)]
struct CreditRates {
    input: f64,
    cached: f64,
    output: f64,
    speed: SpeedRates,
    standard_included: Option<f64>,
    fast_included: Option<f64>,
    fast_purchased: Option<f64>,
    ultrafast_included: Option<f64>,
    ultrafast_purchased: Option<f64>,
}

impl CreditRates {
    const fn new(input: f64, cached: f64, output: f64, speed: SpeedRates) -> Self {
        Self {
            input,
            cached,
            output,
            speed,
            standard_included: None,
            fast_included: None,
            fast_purchased: None,
            ultrafast_included: None,
            ultrafast_purchased: None,
        }
    }

    fn at(&self, x: f64, u: Usage) -> f64 {
        let cached = u.cached.max(0) as f64;
        let fresh = u.input.saturating_sub(u.cached).max(0) as f64;
        let out = u.output.max(0) as f64;
        (fresh * self.input + cached * self.cached + out * self.output) * x / 1e6
    }

    fn included_multiplier(&self, tier: Tier) -> Option<f64> {
        let standard = self.standard_included.unwrap_or(1.0);
        match tier {
            Tier::Standard | Tier::Flex => Some(standard),
            Tier::PriorityFast => self.fast_included.or(match self.speed {
                Legacy => Some(2.5 * standard),
                Gpt62 | StandardFast => Some(2.0 * standard),
                StandardOnly => None,
            }),
            Tier::Ultrafast => self.ultrafast_included.or(match self.speed {
                Legacy => Some(8.0 * standard),
                Gpt62 => Some(6.0 * standard),
                StandardFast | StandardOnly => None,
            }),
        }
    }

    fn purchased_multiplier(&self, tier: Tier, at_ms: i64) -> Option<f64> {
        match tier {
            Tier::Standard | Tier::Flex => Some(1.0),
            Tier::PriorityFast => self.fast_purchased.or(match self.speed {
                Legacy | Gpt62 | StandardFast => Some(2.0),
                StandardOnly => None,
            }),
            Tier::Ultrafast => self.ultrafast_purchased.or(match self.speed {
                Gpt62 if at_ms < GPT_6_2_ULTRA_PROMO_END_MS => Some(3.0),
                Legacy | Gpt62 => Some(6.0),
                StandardFast | StandardOnly => None,
            }),
        }
    }
}

/// Official Standard rates from ChatGPT pricing (learn.chatgpt.com / docs/pricing).
/// Names are stored lowercase; dated snapshot suffixes are stripped before lookup.
const RATES: &[(&str, CreditRates)] = &[
    (
        "gpt-6.3-astra",
        CreditRates {
            standard_included: Some(1.0 / 3.0),
            ..CreditRates::new(200.0, 10.0, 1000.0, StandardFast)
        },
    ),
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
    ("gpt-5.6-sol", CreditRates::new(125.0, 12.5, 750.0, Legacy)),
    ("gpt-5.6-terra", CreditRates::new(50.0, 5.0, 300.0, Legacy)),
    ("gpt-5.6-luna", CreditRates::new(5.0, 0.5, 30.0, Legacy)),
    (
        "daybreak-blue",
        CreditRates::new(125.0, 12.5, 750.0, Legacy),
    ),
    (
        "daybreak-red",
        CreditRates::new(312.5, 31.25, 1875.0, Legacy),
    ),
    (
        "gpt-6-rosalind-research",
        CreditRates::new(250.0, 25.0, 1250.0, Legacy),
    ),
    (
        "gpt-rosalind-research",
        CreditRates::new(125.0, 12.5, 625.0, Legacy),
    ),
    (
        "gpt-5.5-rosalind-research",
        CreditRates::new(125.0, 12.5, 625.0, Legacy),
    ),
    (
        "gpt-5.5-rosalind-discovery",
        CreditRates::new(125.0, 12.5, 625.0, Legacy),
    ),
    ("gpt-image-2", CreditRates::new(125.0, 31.25, 250.0, Legacy)),
];

/// Extra lowercase aliases → canonical table key.
const ALIASES: &[(&str, &str)] = &[
    ("gpt-6.1-sol-codex", "gpt-6.1-sol"),
    ("gpt-5.6-sol-codex", "gpt-5.6-sol"),
];

/// Optional external credit-rate overrides (`credits.toml` next to `usage.prices`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CreditTable {
    models: BTreeMap<String, CreditRates>,
    aliases: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCreditTable {
    #[serde(default)]
    models: BTreeMap<String, RawModelRates>,
    #[serde(default)]
    aliases: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawModelRates {
    input: f64,
    cached: f64,
    output: f64,
    #[serde(default)]
    speed: SpeedRates,
    #[serde(default)]
    standard_included: Option<f64>,
    #[serde(default)]
    fast_included: Option<f64>,
    #[serde(default)]
    fast_purchased: Option<f64>,
    #[serde(default)]
    ultrafast_included: Option<f64>,
    #[serde(default)]
    ultrafast_purchased: Option<f64>,
}

impl CreditTable {
    pub(crate) fn image_model<'a>(&'a self, model: &'a str) -> std::borrow::Cow<'a, str> {
        let model = crate::strip_snapshot(model.trim());
        if self.is_empty() {
            return model.into();
        }
        let key = model.to_ascii_lowercase();
        match self.aliases.get(&key) {
            Some(target) => target.as_str().into(),
            None => key.into(),
        }
    }

    // An ordinary built-in text rate is never an image override.
    pub(crate) fn image_override(&self, key: &str, u: Usage, at_ms: i64) -> Option<(f64, f64)> {
        let rate = self.models.get(key)?;
        Some((
            rate.at(rate.included_multiplier(Tier::Standard)?, u),
            rate.at(rate.purchased_multiplier(Tier::Standard, at_ms)?, u),
        ))
    }

    pub fn is_empty(&self) -> bool {
        self.models.is_empty() && self.aliases.is_empty()
    }

    pub fn model_count(&self) -> usize {
        self.models.len()
    }

    pub fn alias_count(&self) -> usize {
        self.aliases.len()
    }

    /// Load `credits.toml`. A missing file is valid and yields an empty override table.
    pub fn load(path: &Path) -> Result<Self, String> {
        match std::fs::read_to_string(path) {
            Ok(s) => Self::parse(&s),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("read {}: {e}", path.display())),
        }
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let raw: RawCreditTable = toml::from_str(text).map_err(|e| e.to_string())?;
        let mut models = BTreeMap::new();
        for (name, r) in raw.models {
            let key = name.trim().to_ascii_lowercase();
            if key.is_empty() {
                return Err("model name must not be empty".into());
            }
            for (field, val) in [
                ("input", r.input),
                ("cached", r.cached),
                ("output", r.output),
            ] {
                if !val.is_finite() || !(0.0..=MAX_RATE).contains(&val) {
                    return Err(format!(
                        "models.{key}.{field} must be a number from 0 to {MAX_RATE}"
                    ));
                }
            }
            for (field, val) in [
                ("standard_included", r.standard_included),
                ("fast_included", r.fast_included),
                ("fast_purchased", r.fast_purchased),
                ("ultrafast_included", r.ultrafast_included),
                ("ultrafast_purchased", r.ultrafast_purchased),
            ] {
                if let Some(m) = val {
                    if !m.is_finite() || m <= 0.0 || m > MAX_MULTIPLIER {
                        return Err(format!(
                            "models.{key}.{field} must be a number > 0 and <= {MAX_MULTIPLIER}"
                        ));
                    }
                }
            }
            if models
                .insert(
                    key.clone(),
                    CreditRates {
                        input: r.input,
                        cached: r.cached,
                        output: r.output,
                        speed: r.speed,
                        standard_included: r.standard_included,
                        fast_included: r.fast_included,
                        fast_purchased: r.fast_purchased,
                        ultrafast_included: r.ultrafast_included,
                        ultrafast_purchased: r.ultrafast_purchased,
                    },
                )
                .is_some()
            {
                return Err(format!("duplicate model entry {key}"));
            }
        }
        let mut aliases = BTreeMap::new();
        for (alias, target) in raw.aliases {
            let alias = alias.trim().to_ascii_lowercase();
            let target = target.trim().to_ascii_lowercase();
            if alias.is_empty() || target.is_empty() {
                return Err("alias name and target must not be empty".into());
            }
            if aliases.insert(alias.clone(), target).is_some() {
                return Err(format!("duplicate alias entry {alias}"));
            }
        }
        Ok(Self { models, aliases })
    }
}

/// Companion override file beside `usage.prices` (default `~/.ciallopa/credits.toml`).
pub fn override_path(prices: &Path) -> PathBuf {
    prices.with_file_name("credits.toml")
}

fn override_slot() -> &'static ArcSwap<CreditTable> {
    static OVERRIDE: OnceLock<ArcSwap<CreditTable>> = OnceLock::new();
    OVERRIDE.get_or_init(|| ArcSwap::from_pointee(CreditTable::default()))
}

/// Replace the active runtime override table (hot-reload safe).
pub fn set_override(table: CreditTable) {
    override_slot().store(Arc::new(table));
}

/// Current active runtime override table.
pub fn current_override() -> Arc<CreditTable> {
    override_slot().load_full()
}

/// One immutable override table for an entire query or writer transaction.
pub(crate) struct CreditSnapshot {
    pub table: Arc<CreditTable>,
    rates: std::collections::HashMap<String, Option<CreditRates>>,
}

impl CreditSnapshot {
    pub fn new() -> Self {
        Self {
            table: current_override(),
            rates: Default::default(),
        }
    }
    fn get(&mut self, model: Option<&str>) -> Option<CreditRates> {
        let model = model?;
        if let Some(&rate) = self.rates.get(model) {
            return rate;
        }
        let rate = rates_in(&self.table, model);
        self.rates.insert(model.to_owned(), rate);
        rate
    }
    pub(crate) fn text_charge(
        &mut self,
        model: Option<&str>,
        tier: Tier,
        at_ms: i64,
        u: Usage,
        usd: Option<f64>,
    ) -> Charge {
        let rate = self.get(model);
        let included = rate.and_then(|r| Some(r.at(r.included_multiplier(tier)?, u)));
        let purchased = rate.and_then(|r| Some(r.at(r.purchased_multiplier(tier, at_ms)?, u)));
        Charge {
            usd,
            included,
            purchased,
            weight: included.unwrap_or_else(|| weight(rate, tier, u)),
        }
    }

    pub fn weight(
        &mut self,
        model: Option<&str>,
        tier: Tier,
        u: Usage,
        image: Option<ImageUsage>,
    ) -> f64 {
        self.attribution(model, tier, u, image).0
    }

    pub fn attribution(
        &mut self,
        model: Option<&str>,
        tier: Tier,
        u: Usage,
        image: Option<ImageUsage>,
    ) -> (f64, bool) {
        let charge = Bill::new(u, image.unwrap_or_default()).charge(
            self,
            model,
            tier,
            0,
            ResolvedPrice::Unknown,
        );
        (charge.weight, charge.included.is_some())
    }
}

fn rates_in(table: &CreditTable, model: &str) -> Option<CreditRates> {
    let key = crate::strip_snapshot(model.trim()).to_ascii_lowercase();
    if key.is_empty() {
        return None;
    }
    let key = table
        .aliases
        .get(&key)
        .map(String::as_str)
        .or_else(|| ALIASES.iter().find(|(a, _)| *a == key).map(|(_, k)| *k))
        .unwrap_or(key.as_str());
    if let Some(&r) = table.models.get(key) {
        return Some(r);
    }
    RATES.iter().find(|(n, _)| *n == key).map(|(_, r)| *r)
}

#[cfg(test)]
fn rates(model: &str) -> Option<CreditRates> {
    rates_in(&override_slot().load(), model)
}

fn credits_with(table: &CreditTable, model: Option<&str>, tier: Tier, u: Usage) -> Option<f64> {
    let r = rates_in(table, model?)?;
    Some(r.at(r.included_multiplier(tier)?, u))
}

fn weight(rate: Option<CreditRates>, tier: Tier, u: Usage) -> f64 {
    const FALLBACK: CreditRates = CreditRates::new(50.0, 5.0, 200.0, Gpt62);
    let r = rate.unwrap_or(FALLBACK);
    r.at(
        r.included_multiplier(tier)
            .or(r.standard_included)
            .unwrap_or(1.0),
        u,
    )
}

fn purchased_with(
    table: &CreditTable,
    model: Option<&str>,
    tier: Tier,
    at_ms: i64,
    u: Usage,
) -> Option<f64> {
    let r = rates_in(table, model?)?;
    Some(r.at(r.purchased_multiplier(tier, at_ms)?, u))
}

/// Included-usage credits for one request. Flex uses the Standard rate.
pub fn credits(model: Option<&str>, tier: Tier, u: Usage) -> Option<f64> {
    credits_with(&override_slot().load(), model, tier, u)
}

/// Text-only compatibility entry point. Use [`usage_weight`] with native image observations.
pub fn credits_or_weighted(model: Option<&str>, tier: Tier, u: Usage) -> f64 {
    usage_weight(model, tier, u, None)
}

/// Live key attribution. Pass the served model, total tokens and native image subsets.
pub fn usage_weight(model: Option<&str>, tier: Tier, u: Usage, image: Option<ImageUsage>) -> f64 {
    CreditSnapshot::new().weight(model, tier, u, image)
}

/// The attribution weight and whether it has an exact included-credit price.
/// Resolve both from one snapshot, including during a credit table reload.
pub fn attribution(
    model: Option<&str>,
    tier: Tier,
    u: Usage,
    image: Option<ImageUsage>,
) -> (f64, bool) {
    CreditSnapshot::new().attribution(model, tier, u, image)
}

pub(crate) fn fallback_weight(u: Usage) -> f64 {
    weight(None, Tier::Standard, u)
}

/// Purchased credits (点数) for one request served after the window was full.
pub fn purchased(model: Option<&str>, tier: Tier, at_ms: i64, u: Usage) -> Option<f64> {
    purchased_with(&override_slot().load(), model, tier, at_ms, u)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_pins_even_models_first_seen_after_reload() {
        let mut snapshot = CreditSnapshot::new();
        let usage = u(1_000_000, 0, 0);
        let model = Some("snapshot-test");
        assert_eq!(
            snapshot
                .text_charge(model, Tier::Standard, 0, usage, None)
                .included,
            None
        );
        set_override(
            CreditTable::parse(
                "[models.snapshot-test]\ninput=22\ncached=1\noutput=3\nspeed='standard_fast'",
            )
            .unwrap(),
        );
        let mut new = CreditSnapshot::new();
        override_slot().store(snapshot.table.clone());
        assert_eq!(
            snapshot
                .text_charge(Some("SNAPSHOT-TEST"), Tier::Standard, 0, usage, None)
                .included,
            None
        );
        let charge = new.text_charge(model, Tier::Standard, 0, usage, None);
        assert_eq!((charge.included, charge.purchased), (Some(22.), Some(22.)));
    }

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
        for model in ["gpt-6.2-sol", "gpt-6.4-astra"] {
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
        for model in [None, Some("unknown"), Some("gpt-6.4-astra")] {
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
        assert!(rates("gpt-6.3-astra").is_some());
        assert!(rates("GPT-6.3-Astra-2026-12-10").is_some());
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
            ("gpt-5.6-sol", [125.0, 12.5, 750.0]),
            ("daybreak-blue", [125.0, 12.5, 750.0]),
            ("gpt-6-rosalind-research", [250.0, 25.0, 1250.0]),
            ("gpt-5.5-rosalind-research", [125.0, 12.5, 625.0]),
            ("gpt-5.5-rosalind-discovery", [125.0, 12.5, 625.0]),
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
    fn gpt_6_3_astra_included_and_purchased_rates() {
        let model = Some("gpt-6.3-astra");
        let usage = u(1_000_000, 0, 0);
        for (tokens, expected) in [
            (usage, 200.0),
            (u(1_000_000, 1_000_000, 0), 10.0),
            (u(0, 0, 1_000_000), 1000.0),
        ] {
            assert_eq!(purchased(model, Tier::Standard, 0, tokens), Some(expected));
        }
        assert_eq!(purchased(model, Tier::PriorityFast, 0, usage), Some(400.0));
        assert_eq!(purchased(model, Tier::Ultrafast, 0, usage), None);
        assert_eq!(credits(model, Tier::Ultrafast, usage), None);
        // Three million tokens of each kind cost one million's purchased rate.
        let mixed = u(6_000_000, 3_000_000, 3_000_000);
        for (tier, expected) in [
            (Tier::Standard, 1210.0),
            (Tier::Flex, 1210.0),
            (Tier::PriorityFast, 2420.0),
        ] {
            assert_eq!(credits(model, tier, mixed), Some(expected));
        }
        assert_eq!(credits_or_weighted(model, Tier::Ultrafast, mixed), 1210.0);
    }

    #[test]
    fn override_table_adds_overrides_and_validates() {
        let table = CreditTable::parse(
            r#"
            [models."GPT-6.4-Astra"]
            input = 300
            cached = 15
            output = 1500
            speed = "standard_fast"
            standard_included = 0.5
            fast_included = 2.5

            [models."gpt-6.2-sol"]
            input = 60
            cached = 3
            output = 300
            speed = "standard_only"

            [aliases]
            "gpt-6.4-preview" = "gpt-6.4-astra"
            "#,
        )
        .unwrap();
        let usage = u(1_000_000, 0, 0);
        // New model + alias + dated snapshot + custom fast_included override
        assert_eq!(
            credits_with(
                &table,
                Some("gpt-6.4-astra-2027-01-01"),
                Tier::Standard,
                usage
            ),
            Some(150.0)
        );
        assert_eq!(
            credits_with(&table, Some("gpt-6.4-preview"), Tier::PriorityFast, usage),
            Some(750.0)
        );
        assert_eq!(
            purchased_with(&table, Some("gpt-6.4-astra"), Tier::PriorityFast, 0, usage),
            Some(600.0)
        );
        assert_eq!(
            credits_with(&table, Some("gpt-6.4-astra"), Tier::Ultrafast, usage),
            None
        );
        // Built-in model overridden
        assert_eq!(
            credits_with(&table, Some("gpt-6.2-sol"), Tier::Standard, usage),
            Some(60.0)
        );
        assert_eq!(
            credits_with(&table, Some("gpt-6.2-sol"), Tier::PriorityFast, usage),
            None
        );
        // Unmentioned built-in model still resolves
        assert_eq!(
            credits_with(
                &table,
                Some("gpt-6.3-astra"),
                Tier::Standard,
                u(3_000_000, 0, 0)
            ),
            Some(200.0)
        );
        // Missing file loads as empty override
        let missing = tempfile::tempdir().unwrap().path().join("credits.toml");
        assert!(CreditTable::load(&missing).unwrap().is_empty());
        // Validation rejects unknown keys, negative rates, and invalid multipliers
        for bad in [
            "[models.x]\ninput = -1\ncached = 0\noutput = 0\n",
            "[models.x]\ninput = 1\ncached = 0\noutput = 0\nstandard_included = 0\n",
            "[models.x]\ninput = 1\ncached = 0\noutput = 0\nstandard_included = 101\n",
            "[models.x]\ninput = 1\ncached = 0\noutput = 0\nfast_included = 0\n",
            "[models.x]\ninput = 1\ncached = 0\noutput = 0\nunknown_field = 1\n",
            "[models.x]\ninput = 1\ncached = 0\noutput = 0\nspeed = \"warp\"\n",
            "[aliases]\n\"\" = \"gpt-6.3-astra\"\n",
        ] {
            assert!(CreditTable::parse(bad).is_err(), "{bad}");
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
