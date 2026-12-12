//! Cumulative time spent preparing attempts, separate from successful stream reads.
use axum::response::Response;
use std::time::Duration;

pub(crate) struct PreparationBudget {
    remaining: Duration,
}

impl PreparationBudget {
    pub(crate) fn new(limit: Duration) -> Self {
        Self { remaining: limit }
    }

    pub(crate) async fn run<T>(
        &mut self,
        future: impl std::future::Future<Output = T>,
    ) -> Result<T, Response> {
        // Do not poll a new attempt after the shared budget has been spent.
        if self.remaining.is_zero() {
            return Err(crate::errors::preparation_timeout());
        }
        let start = tokio::time::Instant::now();
        let result = tokio::time::timeout(self.remaining, future).await;
        self.remaining = self.remaining.saturating_sub(start.elapsed());
        result.map_err(|_| {
            self.remaining = Duration::ZERO;
            crate::errors::preparation_timeout()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use ciallopa_core::catalog::ErrorCode;
    use tokio::time::{sleep, Instant};

    #[tokio::test(start_paused = true)]
    async fn preparation_budget_charges_each_attempt_and_stops_at_the_remaining_deadline() {
        let start = Instant::now();
        let mut budget = PreparationBudget::new(Duration::from_secs(10));
        budget.run(sleep(Duration::from_secs(3))).await.unwrap();
        budget.run(sleep(Duration::from_secs(4))).await.unwrap();

        let timeout = budget.run(sleep(Duration::from_secs(5))).await.unwrap_err();
        assert_eq!(start.elapsed(), Duration::from_secs(10));
        assert_eq!(timeout.status(), StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(
            timeout
                .extensions()
                .get::<crate::errors::ErrMeta>()
                .unwrap()
                .code,
            ErrorCode::PreparationTimeout.as_str()
        );

        let timeout = budget
            .run(async { panic!("exhausted budget polled a new attempt") })
            .await
            .unwrap_err();
        assert_eq!(timeout.status(), StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(start.elapsed(), Duration::from_secs(10));
    }
}
