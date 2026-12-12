//! Image billing uses only observed token counts. Never persist the upstream payload.
use crate::credits::{self, CreditTable};
use crate::prices::{PriceTable, Tier, Usage};
use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ValueRef};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageSource {
    Direct,
    Responses,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageUsage {
    #[serde(serialize_with = "model_id")]
    pub image_model: String,
    pub source: ImageSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<ImageTokens>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub driver: Option<DriverUsage>,
}

fn model_id<S: serde::Serializer>(s: &str, serializer: S) -> Result<S::Ok, S::Error> {
    let id =
        crate::observation::clean_id(s).filter(|id| !id.starts_with("file-") && !id.contains(':'));
    serializer.serialize_str(id.as_deref().unwrap_or_default())
}

impl FromSql for ImageUsage {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        serde_json::from_str(value.as_str()?).map_err(|e| FromSqlError::Other(Box::new(e)))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriverUsage {
    #[serde(serialize_with = "model_id")]
    pub model: String,
    pub tier: Tier,
    pub tokens: ImageTokens,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_write: i64,
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

/// Image counts are subsets of the corresponding totals. An absent input
/// breakdown is different from an explicitly text-only input.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageTokens {
    /// Conflicting request snapshots can supply a weight, but no exact charge.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub conflicting: bool,
    pub input: i64,
    pub output: i64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cached: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_input: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_cached: Option<i64>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub image_output: i64,
}

#[derive(Deserialize, Default)]
struct Split {
    text_tokens: Option<i64>,
    image_tokens: Option<i64>,
}

impl Split {
    fn image(&self, total: i64) -> Option<i64> {
        let image = self
            .image_tokens
            .or_else(|| total.checked_sub(self.text_tokens?))?;
        ((0..=total).contains(&image) && self.text_tokens.is_none_or(|n| n == total - image))
            .then_some(image)
    }

    fn missing(&self) -> bool {
        self.text_tokens.is_none() && self.image_tokens.is_none()
    }
}

#[derive(Deserialize, Default)]
struct Input {
    #[serde(flatten)]
    split: Split,
    cached_tokens: Option<i64>,
    cached_tokens_details: Option<Split>,
    #[serde(default)]
    cache_write_tokens: i64,
}

#[derive(Deserialize)]
struct Counts {
    input_tokens: i64,
    output_tokens: i64,
    total_tokens: Option<i64>,
    #[serde(default)]
    input_tokens_details: Input,
    #[serde(default)]
    output_tokens_details: Split,
    cached_tokens: Option<i64>,
    cached_tokens_details: Option<Split>,
}

impl Counts {
    fn tokens(self, raster: bool) -> Option<ImageTokens> {
        let (input, output) = (self.input_tokens, self.output_tokens);
        let total = input.checked_add(output)?;
        let details = self.input_tokens_details;
        let splits = [details.cached_tokens_details, self.cached_tokens_details];
        let cached = details
            .cached_tokens
            .or(self.cached_tokens)
            .or_else(|| {
                splits
                    .iter()
                    .flatten()
                    .find_map(|s| s.text_tokens?.checked_add(s.image_tokens?))
            })
            .unwrap_or(0);
        if output < 0
            || !(0..=input).contains(&cached)
            || self.total_tokens.is_some_and(|n| n != total)
            || self.cached_tokens.is_some_and(|n| n != cached)
            || !(0..=input - cached).contains(&details.cache_write_tokens)
        {
            return None;
        }
        let image_input = if details.split.missing() {
            (input == 0).then_some(0)
        } else {
            Some(details.split.image(input)?)
        };
        let image_output = if self.output_tokens_details.missing() {
            if raster {
                output
            } else {
                0
            }
        } else {
            self.output_tokens_details.image(output)?
        };
        // With only an aggregate cache count the split is known only when
        // both bounds coincide (one modality, no cache, or a full cache hit).
        let (lo, hi) = match image_input {
            Some(i) => ((cached - (input - i)).max(0), cached.min(i)),
            None => (0, cached),
        };
        let mut image_cached = (lo == hi).then_some(lo);
        for split in splits.into_iter().flatten() {
            if !split.missing() {
                let n = split.image(cached)?;
                if !(lo..=hi).contains(&n) || image_cached.is_some_and(|v| v != n) {
                    return None;
                }
                image_cached = Some(n);
            }
        }
        Some(ImageTokens {
            conflicting: false,
            input,
            output,
            cached,
            image_input,
            image_cached,
            image_output,
        })
    }
}

impl ImageTokens {
    /// Parse a raster Images usage object or Responses tool_usage.image_gen.
    pub fn from_usage(usage: &Value) -> Option<Self> {
        Counts::deserialize(usage).ok()?.tokens(true)
    }

    fn usage(self) -> Usage {
        Usage {
            input: self.input,
            cached: self.cached,
            output: self.output,
            cache_write: 0,
        }
    }

    fn charge(self, discount: bool, text: [f64; 3], image: [f64; 3]) -> Option<f64> {
        let i = self.image_input?;
        let (ic, tc) = if discount {
            let ic = self.image_cached?;
            (ic, self.cached - ic)
        } else {
            (0, 0)
        };
        Some(
            ((i - ic) as f64 * image[0]
                + ic as f64 * image[1]
                + self.image_output as f64 * image[2]
                + (self.input - i - tc) as f64 * text[0]
                + tc as f64 * text[1]
                + (self.output - self.image_output) as f64 * text[2])
                / 1e6,
        )
    }
}

impl DriverUsage {
    /// The main response.usage, independent of tool_usage.image_gen.
    pub fn from_usage(model: &str, tier: Tier, usage: &Value) -> Option<Self> {
        let counts = Counts::deserialize(usage).ok()?;
        let cache_write = counts.input_tokens_details.cache_write_tokens;
        Some(Self {
            model: model.into(),
            tier,
            tokens: counts.tokens(false)?,
            cache_write,
        })
    }

    fn usage(&self) -> Usage {
        Usage {
            cache_write: self.cache_write,
            ..self.tokens.usage()
        }
    }

    fn has_images(&self) -> bool {
        self.tokens.image_input.unwrap_or(0) > 0
            || self.tokens.image_cached.unwrap_or(0) > 0
            || self.tokens.image_output > 0
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ImageCredits {
    pub included: Option<f64>,
    pub purchased: Option<f64>,
    pub weight: f64,
}

impl ImageUsage {
    /// Project the same non-overlapping observations onto legacy token counters.
    pub fn totals(&self) -> Option<Usage> {
        let Some(driver) = &self.driver else {
            return self.image.map(ImageTokens::usage);
        };
        let Some(image) = self.image else {
            return Some(driver.usage());
        };
        if driver.has_images() {
            return Some(image.usage());
        }
        Some(Usage {
            input: image.input.checked_add(driver.tokens.input)?,
            output: image.output.checked_add(driver.tokens.output)?,
            cached: image.cached.checked_add(driver.tokens.cached)?,
            cache_write: driver.cache_write,
        })
    }

    /// Use one override snapshot for both models and both credit types.
    /// Without image counts, a reported driver still contributes weight,
    /// but its cost alone cannot give an exact total for the request.
    pub fn credits(&self, at_ms: i64) -> ImageCredits {
        self.credits_with(&credits::current_override(), at_ms)
    }

    pub(crate) fn credits_with(&self, table: &CreditTable, at_ms: i64) -> ImageCredits {
        let mut result = ImageCredits::default();
        if let Some(tokens) = self.image {
            if tokens.conflicting {
                result.weight =
                    credits::credits_or_weighted_with(table, None, Tier::Standard, tokens.usage());
                return result;
            }
            let exact = table
                .image_override(&self.image_model, tokens.usage())
                .or_else(
                    || match self.image_model.trim().to_ascii_lowercase().as_str() {
                        "gpt-image-2" | "gpt-image-2-2026-04-21" => {
                            tokens.charge(true, [125., 31.25, 250.], [200., 50., 750.])
                        }
                        _ => None,
                    },
                );
            result.included = exact;
            result.purchased = exact;
            result.weight = exact.unwrap_or_else(|| {
                credits::credits_or_weighted_with(table, None, Tier::Standard, tokens.usage())
            });
        }
        if let Some(driver) = &self.driver {
            // A main usage with image tokens may already include the tool.
            // Keep both observations, but only the tool contributes weight.
            if self.image.is_some() && driver.has_images() {
                return ImageCredits {
                    weight: result.weight,
                    ..Default::default()
                };
            }
            let (model, tier, u) = (Some(driver.model.as_str()), driver.tier, driver.usage());
            result.weight += credits::credits_or_weighted_with(table, model, tier, u);
            result.included = result
                .included
                .and_then(|i| Some(i + credits::credits_with(table, model, tier, u)?));
            result.purchased = result
                .purchased
                .and_then(|i| Some(i + credits::purchased_with(table, model, tier, at_ms, u)?));
        }
        result
    }

    /// Standard USD list prices are local to image observations. A missing
    /// catalog still means no API costs, even for published image models.
    pub fn cost(&self, prices: &PriceTable, at_ms: i64) -> Option<f64> {
        if prices.is_empty() {
            return None;
        }
        let tokens = self.image.filter(|t| !t.conflicting)?;
        let mut usd = if prices.is_ignored(&self.image_model) {
            0.
        } else if let Some(custom) = prices.custom_cost(&self.image_model, at_ms, tokens.usage()) {
            custom
        } else {
            let discount = match self.image_model.trim().to_ascii_lowercase().as_str() {
                "gpt-image-2"
                | "gpt-image-2-2026-04-21"
                | "gpt-image-2.5-flare"
                | "gpt-image-2.5-flare-2026-09-08"
                | "gpt-image-2.5-sunburst"
                | "gpt-image-2.5-sunburst-2026-09-08" => self.source == ImageSource::Responses,
                "gpt-image-2.6-flare" | "gpt-image-2.6-sunburst" => true,
                _ => return None,
            };
            // No published API text output price.
            if tokens.image_output != tokens.output {
                return None;
            }
            tokens.charge(discount, [5., 1.25, 0.], [8., 2., 30.])?
        };
        if let Some(driver) = &self.driver {
            if driver.has_images() {
                return None;
            }
            usd += prices.cost(Some(&driver.model), driver.tier, at_ms, driver.usage())?;
        }
        Some(usd)
    }

    pub(crate) fn row_cost(&self, prices: &PriceTable, at_ms: i64) -> (Option<f64>, &'static str) {
        if self.image.is_none() && self.driver.is_none() {
            return (None, "no_tokens");
        }
        let cost = self.cost(prices, at_ms);
        let status = if cost.is_none() {
            "unknown_price"
        } else if prices.is_ignored(&self.image_model)
            && self
                .driver
                .as_ref()
                .is_none_or(|d| prices.is_ignored(&d.model))
        {
            "ignored"
        } else {
            "ok"
        };
        (cost, status)
    }
}
