//! Native image token breakdown. Request totals stay on `Record`.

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
