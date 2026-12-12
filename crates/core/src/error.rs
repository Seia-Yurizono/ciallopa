use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("account not found: {0}")]
    NotFound(String),
    #[error("refresh token invalid or revoked; re-login required")]
    ReloginRequired,
    #[error("token refresh failed: {0}")]
    Refresh(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid auth file: {0}")]
    Invalid(String),
    #[error("not implemented")]
    Unimplemented,
}

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum RouteError {
    #[error("no accounts configured")]
    NoAccounts,
    #[error("API key quota share exhausted")]
    KeyQuotaShareExhausted,
    /// First recovery and its limiting failure. `quota` covers all candidates
    /// that could serve the model, excluding confirmed incompatibilities.
    #[error("all accounts cooling down")]
    AllCoolingDown {
        retry_after: Duration,
        quota: bool,
        reason: crate::CooldownReason,
    },
}
