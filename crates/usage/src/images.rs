//! Native image token breakdown. Request totals stay on `Record`.

use crate::credits::CreditSnapshot;
use crate::prices::{
    PriceTable, ResolvedPrice, Tier, Usage, BUILTIN_IMAGE_TEXT_USD, BUILTIN_IMAGE_USD,
};
use ImageModalityState::{Conflict, Known, UnknownModality};

/// Stored as `img_state` on requests and hourly rollups.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(i64)]
pub enum ImageModalityState {
    #[default]
    None = 0,
    Known = 1,
    UnknownModality = 2,
    /// Conflicting cumulative snapshots retain weight but cannot be priced exactly.
    Conflict = 3,
}

/// Pricing uses the same persisted discriminants as the observed modality.
pub type ImagePricingKind = ImageModalityState;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ImageTokens {
    pub img_in: Option<i64>,
    pub img_cached: Option<i64>,
    pub img_out: Option<i64>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ImageUsage {
    pub tokens: ImageTokens,
    pub state: ImageModalityState,
}

impl rusqlite::types::FromSql for ImageModalityState {
    fn column_result(value: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
        Ok(Self::from_id(value.as_i64()?))
    }
}

impl ImageModalityState {
    pub(crate) fn from_id(id: i64) -> Self {
        match id {
            0 => Self::None,
            1 => Known,
            2 => UnknownModality,
            _ => Conflict,
        }
    }
}

impl ImageUsage {
    pub(crate) fn read(row: &rusqlite::Row<'_>, start: usize) -> rusqlite::Result<Self> {
        Ok(Self {
            tokens: ImageTokens {
                img_in: row.get(start)?,
                img_cached: row.get(start + 1)?,
                img_out: row.get(start + 2)?,
            },
            state: row.get(start + 3)?,
        })
    }

    /// Missing counts can be filled only when the totals force a unique split.
    pub(crate) fn normalized(mut self, u: Usage) -> Self {
        if self.state == ImageModalityState::None {
            return Self::default();
        }
        let t = &mut self.tokens;
        if !(0..=u.input).contains(&u.cached)
            || !(0..=u.input - u.cached).contains(&u.cache_write)
            || u.output < 0
            || t.img_in.is_some_and(|n| !(0..=u.input).contains(&n))
            || t.img_cached.is_some_and(|n| !(0..=u.cached).contains(&n))
            || t.img_out.is_some_and(|n| !(0..=u.output).contains(&n))
        {
            return Self {
                state: Conflict,
                ..Default::default()
            };
        }
        if u.input == 0 {
            t.img_in = Some(0);
        }
        if u.output == 0 {
            t.img_out = Some(0);
        }
        if let Some(input) = t.img_in {
            let lo = (input - (u.input - u.cached)).max(0);
            let hi = input.min(u.cached);
            if t.img_cached.is_some_and(|n| !(lo..=hi).contains(&n)) {
                return Self {
                    state: Conflict,
                    ..Default::default()
                };
            }
            if lo == hi {
                t.img_cached = Some(lo);
            }
        }
        if self.state == Known
            && (t.img_in.is_none() || t.img_cached.is_none() || t.img_out.is_none())
        {
            self.state = UnknownModality;
        }
        self
    }

    // Text API prices use the requested model. Native image prices and subscription
    // credits use the actual served model, including when a request used an alias.
    pub(crate) fn usd_model<T>(self, requested: T, served: T) -> T {
        if self.state == ImageModalityState::None {
            requested
        } else {
            served
        }
    }

    fn credits(
        self,
        rates: &CreditSnapshot,
        model: Option<&str>,
        u: Usage,
        at_ms: i64,
    ) -> Option<(f64, f64)> {
        if self.state == Conflict {
            return None;
        }
        let model = rates.table.image_model(model?);
        if let Some(exact) = rates.table.image_override(&model, u, at_ms) {
            return Some(exact);
        }
        if !model.eq_ignore_ascii_case("gpt-image-2") {
            return None;
        }
        let exact = self.split(u, [125., 31.25, 250.], [200., 50., 750.])?;
        Some((exact, exact))
    }

    fn split(self, u: Usage, text: [f64; 3], image: [f64; 3]) -> Option<f64> {
        if self.state != Known {
            return None;
        }
        let input = self.tokens.img_in?;
        let cached = self.tokens.img_cached?;
        let output = self.tokens.img_out?;
        let text_cached = u.cached - cached;
        Some(
            ((input - cached) as f64 * image[0]
                + cached as f64 * image[1]
                + output as f64 * image[2]
                + (u.input - input - text_cached) as f64 * text[0]
                + text_cached as f64 * text[1]
                + (u.output - output) as f64 * text[2])
                / 1e6,
        )
    }
}

/// Exact amounts remain absent when rates or observations are missing.
/// Only weight may use the fallback token rates.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Charge {
    pub usd: Option<f64>,
    pub included: Option<f64>,
    pub purchased: Option<f64>,
    pub weight: f64,
}

#[derive(Clone, Copy)]
pub(crate) struct Bill {
    pub usage: Usage,
    pub image: ImageUsage,
    // Rollups retain per-request fresh-input clamps and the largest single input.
    pub usd_input: i64,
    pub max_input: i64,
}

impl Bill {
    pub fn new(usage: Usage, image: ImageUsage) -> Self {
        Self {
            usage,
            image: image.normalized(usage),
            usd_input: usage.input,
            max_input: usage.input,
        }
    }

    pub fn usd(self, price: ResolvedPrice<'_>) -> Option<f64> {
        if self.image.state == Conflict {
            return None;
        }
        if matches!(price, ResolvedPrice::Image) {
            // No published USD price for text output.
            if self.image.tokens.img_out != Some(self.usage.output) {
                return None;
            }
            let [text_in, text_cached] = BUILTIN_IMAGE_TEXT_USD;
            return self
                .image
                .split(self.usage, [text_in, text_cached, 0.], BUILTIN_IMAGE_USD);
        }
        price.cost_at(
            Usage {
                input: self.usd_input,
                ..self.usage
            },
            self.max_input,
        )
    }

    pub fn charge(
        self,
        rates: &mut CreditSnapshot,
        model: Option<&str>,
        tier: Tier,
        at_ms: i64,
        price: ResolvedPrice<'_>,
    ) -> Charge {
        let u = self.usage;
        let usd = self.usd(price);
        if self.image.state == ImageModalityState::None {
            return rates.text_charge(model, tier, at_ms, u, usd);
        }
        let (included, purchased) = self.image.credits(rates, model, u, at_ms).unzip();
        Charge {
            usd,
            included,
            purchased,
            weight: included.unwrap_or_else(|| crate::credits::fallback_weight(u)),
        }
    }
}

/// Bill a single request using its served model and the current credit overrides.
pub fn charge(
    prices: &PriceTable,
    model: Option<&str>,
    tier: Tier,
    at_ms: i64,
    usage: Usage,
    image: Option<ImageUsage>,
) -> Charge {
    let bill = Bill::new(usage, image.unwrap_or_default());
    let price = prices.resolve_usage(model, tier, bill.image.state);
    bill.charge(&mut CreditSnapshot::new(), model, tier, at_ms, price)
}
