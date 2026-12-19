//! Notional API-equivalent costs for subscription traffic; reasoning is already in output tokens.
use crate::ImageModalityState;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "kebab-case")]
pub enum Tier {
    #[default]
    Standard,
    Flex,
    /// "Fast mode" (formerly priority processing).
    #[serde(alias = "priority", alias = "fast")]
    PriorityFast,
    /// Ultrafast mode (select models).
    Ultrafast,
}
impl Tier {
    /// From a request / response `service_tier` value.
    pub fn from_service_tier(s: Option<&str>) -> Tier {
        let value = s.unwrap_or("").trim();
        if value.eq_ignore_ascii_case("flex") {
            Self::Flex
        } else if ["priority", "fast", "priority-fast"]
            .iter()
            .any(|name| value.eq_ignore_ascii_case(name))
        {
            Self::PriorityFast
        } else if value.eq_ignore_ascii_case("ultrafast") {
            Self::Ultrafast
        } else {
            Self::Standard
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Tier::Standard => "standard",
            Tier::Flex => "flex",
            Tier::PriorityFast => "priority-fast",
            Tier::Ultrafast => "ultrafast",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Long {
    /// Total input tokens (incl. cached) above which long-context prices apply.
    pub threshold: i64,
    pub in_x: f64,
    pub out_x: f64,
}

/// One `[[model]]` entry. Prices in USD per 1M tokens.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub model: String,
    #[serde(default, skip_serializing_if = "is_std")]
    pub tier: Tier,
    #[serde(rename = "in")]
    pub input: f64,
    /// Cached input (cache read). Missing ⇒ input price.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<f64>,
    /// Cache write. Missing ⇒ input price.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write: Option<f64>,
    pub out: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long: Option<Long>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flex_x: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fast_x: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ultra_x: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Set by hand (management page): price syncs never change or report it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub custom: bool,
}
fn is_false(b: &bool) -> bool {
    !*b
}
fn is_std(t: &Tier) -> bool {
    *t == Tier::Standard
}
/// Tier multipliers for entries without their own. `None` ⇒ that tier is unpriced.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Defaults {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flex_x: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fast_x: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ultra_x: Option<f64>,
}
/// Flex ×0.5, Fast ×2, Ultrafast ×6 (official API list prices as of 2026-11:
/// GPT-6 Astra and GPT-6.1 Sol Ultrafast = 6× Standard; Fast is 2× on current
/// flagship models, with a per-model `fast_x` where it differs, e.g. GPT-5.5).
impl Default for Defaults {
    fn default() -> Self {
        Self {
            flex_x: Some(0.5),
            fast_x: Some(2.0),
            ultra_x: Some(6.0),
        }
    }
}
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PriceTable {
    /// Models never priced: cost 0, never reported as unpriced (lowercase).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ignore: Vec<String>,
    pub defaults: Defaults,
    #[serde(rename = "model")]
    pub models: Vec<Entry>,
}

/// Tokens of one request.
#[derive(Debug, Clone, Copy, Default)]
pub struct Usage {
    pub input: i64,
    pub cached: i64,
    pub cache_write: i64,
    pub output: i64,
}

#[derive(Debug, thiserror::Error)]
pub enum PriceError {
    #[error("prices: {0}")]
    Io(#[from] std::io::Error),
    #[error("prices: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("prices: {0}")]
    Invalid(String),
}

impl PriceTable {
    pub fn is_empty(&self) -> bool {
        self.models.is_empty()
    }
    pub fn parse(s: &str) -> Result<Self, PriceError> {
        let t: PriceTable = toml::from_str(s)?;
        for m in &t.ignore {
            check_model(m).map_err(PriceError::Invalid)?;
        }
        for e in &t.models {
            let ps = [
                Some(e.input),
                e.cache,
                e.write,
                Some(e.out),
                e.flex_x,
                e.fast_x,
                e.ultra_x,
                t.defaults.flex_x,
                t.defaults.fast_x,
                t.defaults.ultra_x,
            ];
            if ps.iter().flatten().any(|p| !p.is_finite() || *p < 0.0) {
                return Err(PriceError::Invalid(format!(
                    "{}: negative/invalid price",
                    e.model
                )));
            }
        }
        Ok(t)
    }
    /// Missing file ⇒ empty table (all costs null).
    pub fn load(p: &Path) -> Result<Self, PriceError> {
        match std::fs::read_to_string(p) {
            Ok(s) => Self::parse(&s),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }
    pub fn to_toml(&self) -> String {
        toml::to_string(self).unwrap_or_default()
    }

    /// On the `ignore` list (case-insensitive).
    pub fn is_ignored(&self, model: &str) -> bool {
        let m = model.trim();
        self.ignore.iter().any(|x| x.eq_ignore_ascii_case(m))
    }

    fn find(&self, model: &str, tier: Tier) -> Option<&Entry> {
        self.models
            .iter()
            .find(|e| e.model.eq_ignore_ascii_case(model.trim()) && e.tier == tier)
    }

    /// USD for one request; `None` = unknown model/tier (caller flags `unknown_price`).
    /// Ignored models: `Some(0.0)`.
    pub fn cost(&self, model: Option<&str>, tier: Tier, u: Usage) -> Option<f64> {
        self.resolve(model, tier).cost(u)
    }
    pub(crate) fn resolve_usage(
        &self,
        model: Option<&str>,
        tier: Tier,
        state: ImageModalityState,
    ) -> ResolvedPrice<'_> {
        if state == ImageModalityState::None {
            return self.resolve(model, tier);
        }
        let Some(model) =
            model.filter(|_| !self.is_empty() && state != ImageModalityState::Conflict)
        else {
            return ResolvedPrice::Unknown;
        };
        match self.resolve(Some(model), Tier::Standard) {
            ResolvedPrice::Ignored => return ResolvedPrice::Ignored,
            price @ ResolvedPrice::Priced(e, _) if e.custom => return price,
            _ => {}
        }
        if state == ImageModalityState::Known && self.has_builtin_image_price(model) {
            ResolvedPrice::Image
        } else {
            ResolvedPrice::Unknown
        }
    }
    /// A built-in native image price applies to this model (snapshots included). Like every
    /// price, it needs a non-empty table; requests still need a known image token split.
    pub fn has_builtin_image_price(&self, model: &str) -> bool {
        let model = crate::strip_snapshot(model.trim());
        !self.is_empty()
            && BUILTIN_IMAGE_MODELS
                .iter()
                .any(|m| model.eq_ignore_ascii_case(m))
    }
    fn resolve(&self, model: Option<&str>, tier: Tier) -> ResolvedPrice<'_> {
        let Some(model) = model else {
            return ResolvedPrice::Unknown;
        };
        if self.is_ignored(model) {
            return ResolvedPrice::Ignored;
        }
        let (e, mult) = match self.find(model, tier) {
            Some(e) => (e, 1.0),
            None => {
                let Some(e) = self.find(model, Tier::Standard) else {
                    return ResolvedPrice::Unknown;
                };
                let x = match tier {
                    Tier::Standard => Some(1.0),
                    Tier::Flex => e.flex_x.or(self.defaults.flex_x),
                    Tier::PriorityFast => e.fast_x.or(self.defaults.fast_x),
                    Tier::Ultrafast => e.ultra_x.or(self.defaults.ultra_x),
                };
                let Some(x) = x else {
                    return ResolvedPrice::Unknown;
                };
                (e, x)
            }
        };
        ResolvedPrice::Priced(e, mult)
    }
}

/// Built-in native image USD per 1M tokens: image input / cached input / output.
pub const BUILTIN_IMAGE_USD: [f64; 3] = [8.0, 2.0, 30.0];
/// Built-in text input / cached input USD per 1M tokens of native image requests
/// (no published text output price).
pub const BUILTIN_IMAGE_TEXT_USD: [f64; 2] = [5.0, 1.25];
/// Models priced by the built-in native image rates.
pub const BUILTIN_IMAGE_MODELS: &[&str] = &[
    "gpt-image-2",
    "gpt-image-2.5-flare",
    "gpt-image-2.5-sunburst",
    "gpt-image-2.6-flare",
    "gpt-image-2.6-sunburst",
];

#[derive(Clone, Copy)]
pub(crate) enum ResolvedPrice<'a> {
    Image,
    Unknown,
    Ignored,
    Priced(&'a Entry, f64),
}
impl ResolvedPrice<'_> {
    pub fn needs_rows(self, max_input: i64) -> bool {
        matches!(self, Self::Priced(e,_) if e.long.is_some_and(|l|max_input>l.threshold))
    }
    pub fn cost(self, u: Usage) -> Option<f64> {
        self.cost_at(u, u.input)
    }
    // For a rollup the threshold applies to individual requests, never their sum.
    pub fn cost_at(self, u: Usage, max_input: i64) -> Option<f64> {
        let (e, mult) = match self {
            Self::Unknown | Self::Image => return None,
            Self::Ignored => return Some(0.0),
            Self::Priced(e, mult) => (e, mult),
        };
        let (mut pi, mut pc, mut pw, mut po) = (
            e.input,
            e.cache.unwrap_or(e.input),
            e.write.unwrap_or(e.input),
            e.out,
        );
        if let Some(l) = e.long.filter(|l| max_input > l.threshold) {
            pi *= l.in_x;
            pc *= l.in_x;
            pw *= l.in_x;
            po *= l.out_x;
        }
        let cached = u.cached.max(0);
        let write = u.cache_write.max(0);
        let fresh = (u.input - cached - write).max(0) as f64;
        let usd = fresh * pi + cached as f64 * pc + write as f64 * pw + u.output.max(0) as f64 * po;
        Some(usd * mult / 1e6)
    }
}

type PriceKey = (Option<i64>, Option<i64>, ImageModalityState);

/// One query's label-id lookups, including unknown / ignored models.
pub(crate) struct QueryPrices<'a> {
    prices: &'a PriceTable,
    tiers: std::collections::HashMap<Option<i64>, Tier>,
    entries: std::collections::HashMap<PriceKey, (ResolvedPrice<'a>, Tier)>,
}
impl<'a> QueryPrices<'a> {
    pub fn new(prices: &'a PriceTable) -> Self {
        Self {
            prices,
            tiers: Default::default(),
            entries: Default::default(),
        }
    }
    pub fn tier(&mut self, id: Option<i64>, name: Option<&str>) -> Tier {
        *self
            .tiers
            .entry(id)
            .or_insert_with(|| Tier::from_service_tier(name))
    }
    pub fn resolve(
        &mut self,
        ids: (Option<i64>, Option<i64>),
        model: Option<&str>,
        tier: Option<&str>,
        state: ImageModalityState,
    ) -> (ResolvedPrice<'a>, Tier) {
        let key = (ids.0, ids.1, state);
        if let Some(entry) = self.entries.get(&key) {
            return *entry;
        }
        let parsed = self.tier(ids.1, tier);
        let entry = (self.prices.resolve_usage(model, parsed, state), parsed);
        self.entries.insert(key, entry);
        entry
    }
}

fn empty_entry(model: &str, tier: Tier, input: f64, out: f64) -> Entry {
    Entry {
        model: model.to_string(),
        tier,
        input,
        cache: None,
        write: None,
        out,
        long: None,
        flex_x: None,
        fast_x: None,
        ultra_x: None,
        note: None,
        custom: false,
    }
}

/// Upper bound for a hand-set price (USD per 1M tokens): catches a per-token value typed
/// into a per-million field the other way round, and typos.
pub const MAX_PRICE: f64 = 10_000.0;

/// A model id for `ignore` / a hand-set price: 1–128 chars, no control characters.
pub fn check_model(m: &str) -> Result<(), String> {
    let t = m.trim();
    if t.is_empty() {
        return Err("model is empty".into());
    }
    if t.chars().count() > 128 {
        return Err("model is longer than 128 characters".into());
    }
    if t.chars().any(char::is_control) {
        return Err("model contains control characters".into());
    }
    Ok(())
}

/// One edit from the management page.
#[derive(Debug, Clone, PartialEq)]
pub enum Edit {
    /// Stop pricing (cost 0, no unpriced warning).
    Ignore,
    Unignore,
    /// Hand-set standard price (USD / 1M): replaces the model's standard entry and
    /// takes it off the ignore list. Tier entries stay.
    Set {
        input: f64,
        cache: Option<f64>,
        out: f64,
    },
    /// Remove a hand-set price (only `custom` entries).
    Unset,
}

impl PriceTable {
    /// Apply one edit; `Ok(false)` = nothing changed. The model is stored lowercase.
    pub fn edit(&mut self, model: &str, e: &Edit) -> Result<bool, String> {
        check_model(model)?;
        let m = model.trim().to_ascii_lowercase();
        let standard = |x: &Entry| x.model.eq_ignore_ascii_case(&m) && x.tier == Tier::Standard;
        match e {
            Edit::Ignore => {
                if self.is_ignored(&m) {
                    return Ok(false);
                }
                self.ignore.push(m);
                self.ignore.sort();
            }
            Edit::Unignore => {
                let n = self.ignore.len();
                self.ignore.retain(|x| !x.eq_ignore_ascii_case(&m));
                return Ok(self.ignore.len() != n);
            }
            Edit::Set { input, cache, out } => {
                let ok = |p: f64| p.is_finite() && (0.0..=MAX_PRICE).contains(&p);
                if !ok(*input) || !ok(*out) || cache.is_some_and(|c| !ok(c)) {
                    return Err(format!("prices must be numbers from 0 to {MAX_PRICE}"));
                }
                let mut n = empty_entry(&m, Tier::Standard, *input, *out);
                n.cache = *cache;
                n.custom = true;
                self.ignore.retain(|x| !x.eq_ignore_ascii_case(&m));
                match self.models.iter_mut().find(|x| standard(x)) {
                    Some(x) => {
                        n.note = x.note.take();
                        *x = n;
                    }
                    None => self.models.push(n),
                }
            }
            Edit::Unset => {
                let n = self.models.len();
                self.models.retain(|x| !(standard(x) && x.custom));
                if self.models.len() == n {
                    return Err(format!("{m} has no custom price"));
                }
            }
        }
        Ok(true)
    }
}

/// `model` or `model (tier)`.
pub fn label(e: &Entry) -> String {
    if e.tier == Tier::Standard {
        e.model.clone()
    } else {
        format!("{} ({})", e.model, e.tier.name())
    }
}

/// One-line price summary: `in 2 cache 0.2 write 2.5 out 10 long>272000: in×2 out×1.5 fast×2`.
pub fn fmt_entry(e: &Entry) -> String {
    let o = |x: Option<f64>| x.map_or("-".into(), |v| v.to_string());
    let mut s = format!(
        "in {} cache {} write {} out {}",
        e.input,
        o(e.cache),
        o(e.write),
        e.out
    );
    if let Some(l) = e.long {
        s += &format!(" long>{}: in×{} out×{}", l.threshold, l.in_x, l.out_x);
    }
    for (n, x) in [
        ("flex", e.flex_x),
        ("fast", e.fast_x),
        ("ultrafast", e.ultra_x),
    ] {
        if let Some(x) = x {
            s += &format!(" {n}×{x}");
        }
    }
    s
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    const T: &str = r#"
[defaults]
flex_x = 0.5
fast_x = 2.0

[[model]]
model = "m"
in = 2.0
cache = 0.2
write = 2.5
out = 12.0
long = { threshold = 272000, in_x = 2.0, out_x = 1.5 }

[[model]]
model = "fx"
in = 5.0
cache = 0.5
out = 30.0
fast_x = 2.5

[[model]]
model = "fx"
tier = "flex"
in = 1.0
out = 1.0
"#;

    fn close(a: Option<f64>, b: f64) {
        let a = a.unwrap();
        assert!((a - b).abs() < 1e-12, "{a} vs {b}");
    }

    #[test]
    fn formula_cached_write_reasoning_in_out() {
        let t = PriceTable::parse(T).unwrap();
        let u = Usage {
            input: 200_000,
            cached: 120_000,
            cache_write: 20_000,
            output: 100_000,
        };
        // 60k·2 + 120k·0.2 + 20k·2.5 + 100k·12 (reasoning already in out)
        close(
            t.cost(Some("m"), Tier::Standard, u),
            (60_000.0 * 2.0 + 120_000.0 * 0.2 + 20_000.0 * 2.5 + 100_000.0 * 12.0) / 1e6,
        );
        // missing write price ⇒ input price
        let u2 = Usage {
            input: 100_000,
            cached: 0,
            cache_write: 100_000,
            output: 0,
        };
        close(t.cost(Some("fx"), Tier::Standard, u2), 0.5);
        // case-insensitive model
        assert!(t.cost(Some("M"), Tier::Standard, u).is_some());
    }

    #[test]
    fn long_context_threshold() {
        let t = PriceTable::parse(T).unwrap();
        let at = Usage {
            input: 272_000,
            cached: 72_000,
            cache_write: 0,
            output: 1_000,
        };
        close(
            t.cost(Some("m"), Tier::Standard, at),
            (200_000.0 * 2.0 + 72_000.0 * 0.2 + 1_000.0 * 12.0) / 1e6,
        );
        let over = Usage {
            input: 272_001,
            ..at
        };
        close(
            t.cost(Some("m"), Tier::Standard, over),
            (200_001.0 * 4.0 + 72_000.0 * 0.4 + 1_000.0 * 18.0) / 1e6,
        );
    }

    #[test]
    fn tiers() {
        let t = PriceTable::parse(T).unwrap();
        let u = Usage {
            input: 100_000,
            cached: 0,
            cache_write: 0,
            output: 100_000,
        };
        close(t.cost(Some("m"), Tier::Flex, u), 1.4 * 0.5); // default flex ×0.5
        close(t.cost(Some("m"), Tier::PriorityFast, u), 1.4 * 2.0); // default fast ×2
        close(t.cost(Some("fx"), Tier::PriorityFast, u), 3.5 * 2.5); // per-model fast
        close(t.cost(Some("fx"), Tier::Flex, u), 0.2); // explicit tier entry wins
        assert_eq!(
            Tier::from_service_tier(Some("priority")),
            Tier::PriorityFast
        );
        assert_eq!(Tier::from_service_tier(Some("auto")), Tier::Standard);
        assert_eq!(Tier::from_service_tier(None), Tier::Standard);
    }

    #[test]
    fn unknown_is_none_not_zero() {
        let t = PriceTable::parse(T).unwrap();
        let u = Usage {
            input: 10,
            cached: 0,
            cache_write: 0,
            output: 10,
        };
        assert!(t.cost(Some("nope"), Tier::Standard, u).is_none());
        assert!(t.cost(None, Tier::Standard, u).is_none());
        assert!(PriceTable::default()
            .cost(Some("m"), Tier::Standard, u)
            .is_none());
    }

    #[test]
    fn builtin_image_price_needs_a_table() {
        let t = PriceTable::parse(T).unwrap();
        assert!(t.has_builtin_image_price("gpt-image-2"));
        assert!(t.has_builtin_image_price(" GPT-Image-2-2026-04-21 "));
        assert!(t.has_builtin_image_price("gpt-image-2.6-sunburst"));
        assert!(!t.has_builtin_image_price("gpt-image-1"));
        assert!(!t.has_builtin_image_price("m"));
        assert!(!PriceTable::default().has_builtin_image_price("gpt-image-2"));
    }

    #[test]
    fn ignore_and_custom_edits() {
        let mut t = PriceTable::parse(T).unwrap();
        let u = Usage {
            input: 1000,
            cached: 0,
            cache_write: 0,
            output: 1000,
        };
        assert!(t.cost(Some("auto"), Tier::Standard, u).is_none());
        assert_eq!(t.edit(" Auto ", &Edit::Ignore), Ok(true));
        assert_eq!(t.edit("AUTO", &Edit::Ignore), Ok(false), "idempotent");
        assert_eq!(t.ignore, ["auto"]);
        for tier in [
            Tier::Standard,
            Tier::Flex,
            Tier::PriorityFast,
            Tier::Ultrafast,
        ] {
            assert_eq!(
                t.cost(Some("auto"), tier, u),
                Some(0.0),
                "exact 0 on {tier:?}"
            );
        }
        // round trip: `ignore` written before the tables, read back
        let back = PriceTable::parse(&t.to_toml()).unwrap();
        assert_eq!(back, t);
        assert!(t.to_toml().starts_with("ignore = [\"auto\"]"));
        assert_eq!(t.edit("auto", &Edit::Unignore), Ok(true));
        assert_eq!(t.edit("auto", &Edit::Unignore), Ok(false));
        assert!(t.cost(Some("auto"), Tier::Standard, u).is_none());

        // custom price: new model, then replacing an standard entry
        let set = |i: f64, o: f64| Edit::Set {
            input: i,
            cache: None,
            out: o,
        };
        t.edit("auto", &Edit::Ignore).unwrap();
        assert_eq!(t.edit("auto", &set(1.0, 2.0)), Ok(true));
        assert!(
            t.ignore.is_empty(),
            "a price takes the model off the ignore list"
        );
        close(t.cost(Some("auto"), Tier::Standard, u), 0.003);
        let n = t.models.len();
        t.edit("m", &set(3.0, 4.0)).unwrap();
        assert_eq!(t.models.len(), n, "replaced, not added");
        let m = t.models.iter().find(|e| e.model == "m").unwrap();
        assert!(m.custom && m.long.is_none() && m.cache.is_none());
        let back = PriceTable::parse(&t.to_toml()).unwrap();
        assert_eq!(back, t);
        // unset: only custom entries
        assert_eq!(t.edit("auto", &Edit::Unset), Ok(true));
        assert!(t.edit("fx", &Edit::Unset).is_err(), "not custom");
        assert!(t.cost(Some("auto"), Tier::Standard, u).is_none());
        // validation
        for bad in ["", "  ", "a\nb", &"x".repeat(129)] {
            assert!(t.edit(bad, &Edit::Ignore).is_err(), "{bad:?}");
        }
        for (i, o) in [(-1.0, 1.0), (1.0, f64::NAN), (1.0, MAX_PRICE + 1.0)] {
            assert!(t.edit("q", &set(i, o)).is_err());
        }
        assert!(PriceTable::parse("ignore = [\"\"]").is_err());
    }
}
