//! Transient-error retry layer for unary RPCs.
//!
//! Mirrors the Go client's `internal/internal_retry.go`: every unary service
//! call is wrapped in an exponential backoff that retries transient failures
//! (service-busy, internal-service, transport failures) until the call's time
//! budget is exhausted, while failing non-transient errors immediately.
//!
//! The backoff parameters match Go's `createDynamicServiceRetryPolicy`:
//! a 20ms initial interval, a 1.2 backoff coefficient, a maximum interval of
//! `max(budget / 10, 20ms)`, and an expiration equal to the call's deadline
//! budget. Service-busy retries additionally wait at least one second before
//! the next attempt (Go's `ErrRetryableAfter`).

use std::time::{Duration, Instant};

use tonic::{Response, Status};

use crabdance_core::TransportError;

use crate::server_error::transport_error_from_status;

/// Initial retry interval. Matches Go's `retryServiceOperationInitialInterval`.
const INITIAL_INTERVAL: Duration = Duration::from_millis(20);

/// Exponential backoff coefficient. Matches Go's `retryServiceOperationBackoff`.
const BACKOFF_COEFFICIENT: f64 = 1.2;

/// Fallback expiration when no deadline budget is supplied. Matches Go's
/// `retryServiceOperationExpirationInterval`.
const DEFAULT_EXPIRATION_INTERVAL: Duration = Duration::from_secs(60);

/// Minimum delay added before retrying a service-busy error. Matches the
/// one-second floor in Go's `backoff.ErrRetryableAfter`.
const SERVICE_BUSY_RETRY_AFTER: Duration = Duration::from_secs(1);

/// Exponential retry policy derived from a call's deadline budget.
///
/// Equivalent to the `ExponentialRetryPolicy` produced by Go's
/// `createDynamicServiceRetryPolicy`.
struct ServiceRetryPolicy {
    initial_interval: Duration,
    backoff_coefficient: f64,
    maximum_interval: Duration,
    expiration_interval: Duration,
}

impl ServiceRetryPolicy {
    /// Build the dynamic policy for a call whose remaining time budget is
    /// `budget`. A zero budget falls back to the 60s default expiration.
    fn dynamic(budget: Duration) -> Self {
        let expiration = if budget.is_zero() {
            DEFAULT_EXPIRATION_INTERVAL
        } else {
            budget
        };
        let maximum_interval = std::cmp::max(expiration / 10, INITIAL_INTERVAL);
        Self {
            initial_interval: INITIAL_INTERVAL,
            backoff_coefficient: BACKOFF_COEFFICIENT,
            maximum_interval,
            expiration_interval: expiration,
        }
    }

    /// Compute the delay before the attempt following `num_attempts` failures.
    ///
    /// Returns `None` when retries are exhausted — either the expiration
    /// interval has elapsed or the computed interval collapses below the
    /// initial interval (Go's `done` sentinel). Includes the same jitter as the
    /// Go policy: 80% of the base interval plus up to 20% of random slack.
    fn compute_next_delay(&self, elapsed: Duration, num_attempts: u32) -> Option<Duration> {
        let expiration = self.expiration_interval.as_secs_f64();
        let elapsed_s = elapsed.as_secs_f64();
        if expiration > 0.0 && elapsed_s > expiration {
            return None;
        }

        let initial = self.initial_interval.as_secs_f64();
        let mut next = initial * self.backoff_coefficient.powi(num_attempts as i32);
        if next <= 0.0 {
            return None;
        }

        let max_interval = self.maximum_interval.as_secs_f64();
        if max_interval > 0.0 {
            next = next.min(max_interval);
        }
        if expiration > 0.0 {
            let remaining = (expiration - elapsed_s).max(0.0);
            next = next.min(remaining);
        }

        // Bail out if the next interval is smaller than the initial interval.
        if next < initial {
            return None;
        }

        // Jitter to avoid global synchronization: 80% base + [0, 20%) slack.
        let jitter_portion = 0.2 * next;
        let jittered = next * 0.8 + rand::random::<f64>() * jitter_portion;
        Some(Duration::from_secs_f64(jittered))
    }
}

/// Minimum delay to add before retrying `err`. Non-zero only for service-busy
/// errors, matching Go's `ErrRetryableAfter`.
fn retry_after(err: &TransportError) -> Duration {
    if err.is_service_busy() {
        SERVICE_BUSY_RETRY_AFTER
    } else {
        Duration::ZERO
    }
}

/// Execute a unary RPC with transient-error retry.
///
/// `op` is invoked once per attempt and must produce a fresh future each time
/// (it captures its own client/request clones). Transient failures are retried
/// with exponential backoff until `budget` is exhausted; non-transient failures
/// return immediately. gRPC statuses are decoded into typed
/// [`TransportError`]s via [`transport_error_from_status`].
pub(crate) async fn retry_unary<T, F, Fut>(budget: Duration, mut op: F) -> Result<T, TransportError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Response<T>, Status>>,
{
    let policy = ServiceRetryPolicy::dynamic(budget);
    let start = Instant::now();
    let mut attempt: u32 = 0;

    loop {
        match op().await {
            Ok(response) => return Ok(response.into_inner()),
            Err(status) => {
                let err = transport_error_from_status(status);

                // Compute the backoff first (Go computes NextBackOff before the
                // retryability check); `None` means the budget is spent.
                let base_delay = match policy.compute_next_delay(start.elapsed(), attempt) {
                    Some(delay) => delay,
                    None => return Err(err),
                };

                if !err.is_retryable() {
                    return Err(err);
                }

                let delay = base_delay + retry_after(&err);
                attempt = attempt.saturating_add(1);
                tokio::time::sleep(delay).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use tonic::Code;

    use super::*;

    #[test]
    fn test_first_delay_is_jittered_initial_interval() {
        let policy = ServiceRetryPolicy::dynamic(Duration::from_secs(10));
        let delay = policy
            .compute_next_delay(Duration::ZERO, 0)
            .expect("first attempt should be retryable");
        // 80% of 20ms .. 100% of 20ms.
        assert!(
            delay >= Duration::from_micros(16_000) && delay < Duration::from_micros(20_000),
            "delay {delay:?} outside expected jitter window"
        );
    }

    #[test]
    fn test_backoff_grows_with_attempts() {
        let policy = ServiceRetryPolicy::dynamic(Duration::from_secs(60));
        // Base interval at attempt N is 20ms * 1.2^N (pre-jitter). Compare the
        // lower jitter bounds so growth is monotonic despite randomness.
        let d5 = policy.compute_next_delay(Duration::ZERO, 5).unwrap();
        let d0 = policy.compute_next_delay(Duration::ZERO, 0).unwrap();
        assert!(d5 > d0, "expected later attempts to back off further");
    }

    #[test]
    fn test_exhausted_when_elapsed_exceeds_budget() {
        let policy = ServiceRetryPolicy::dynamic(Duration::from_secs(1));
        assert!(policy
            .compute_next_delay(Duration::from_secs(2), 0)
            .is_none());
    }

    #[test]
    fn test_retry_after_only_for_service_busy() {
        let busy = transport_error_from_status(Status::new(Code::ResourceExhausted, "busy"));
        assert_eq!(retry_after(&busy), SERVICE_BUSY_RETRY_AFTER);

        let other = transport_error_from_status(Status::new(Code::Unavailable, "down"));
        assert_eq!(retry_after(&other), Duration::ZERO);
    }

    #[tokio::test]
    async fn test_transient_error_is_retried_until_success() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let result: Result<(), TransportError> = retry_unary(Duration::from_secs(5), || {
            let counter = counter.clone();
            async move {
                let n = counter.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    Err(Status::new(Code::Unavailable, "down"))
                } else {
                    Ok(Response::new(()))
                }
            }
        })
        .await;

        assert!(result.is_ok());
        assert_eq!(calls.load(Ordering::SeqCst), 2, "should retry exactly once");
    }

    #[tokio::test]
    async fn test_non_transient_error_fails_immediately() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let result: Result<(), TransportError> = retry_unary(Duration::from_secs(5), || {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                Err(Status::new(Code::InvalidArgument, "bad request"))
            }
        })
        .await;

        assert!(matches!(
            result,
            Err(TransportError::Server(
                crabdance_core::ServerError::BadRequest { .. }
            ))
        ));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "non-transient errors must not be retried"
        );
    }

    #[test]
    fn test_high_attempt_delay_is_clamped_to_maximum_interval() {
        // Budget 60s -> maximum_interval = 6s. At a high attempt count the raw
        // exponential (20ms * 1.2^N) explodes past the cap, so the returned
        // delay must be clamped to `maximum_interval` (modulo the 80%-100%
        // jitter applied afterwards).
        let policy = ServiceRetryPolicy::dynamic(Duration::from_secs(60));
        let max_interval = policy.maximum_interval;
        assert_eq!(max_interval, Duration::from_secs(6));

        let delay = policy
            .compute_next_delay(Duration::ZERO, 100)
            .expect("plenty of budget remains");
        // Jitter is 80% base + up to 20% slack, so the delay never exceeds the
        // clamp and stays at least 80% of it.
        assert!(
            delay <= max_interval,
            "delay {delay:?} exceeded maximum interval {max_interval:?}"
        );
        assert!(
            delay >= max_interval.mul_f64(0.8),
            "delay {delay:?} fell below the clamped floor"
        );
    }

    #[test]
    fn test_zero_budget_falls_back_to_default_expiration() {
        let policy = ServiceRetryPolicy::dynamic(Duration::ZERO);
        assert_eq!(policy.expiration_interval, DEFAULT_EXPIRATION_INTERVAL);
        // maximum_interval is derived from the fallback expiration (60s / 10).
        assert_eq!(policy.maximum_interval, Duration::from_secs(6));
    }

    #[test]
    fn test_collapsed_remaining_budget_stops_retrying() {
        // Expiration 1s, but 990ms already elapsed: the remaining 10ms is below
        // the 20ms initial interval, so the next interval collapses under the
        // floor and the policy signals "stop" with `None`.
        let policy = ServiceRetryPolicy::dynamic(Duration::from_secs(1));
        assert!(policy
            .compute_next_delay(Duration::from_millis(990), 0)
            .is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn test_service_busy_waits_at_least_one_second_between_attempts() {
        // A ResourceExhausted (service-busy) failure must add the >=1s
        // retry-after floor before re-issuing. Virtual clock keeps this fast:
        // `sleep` advances tokio's paused time without wall-clock blocking.
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let start = tokio::time::Instant::now();

        let result: Result<(), TransportError> = retry_unary(Duration::from_secs(30), || {
            let counter = counter.clone();
            async move {
                let n = counter.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    Err(Status::new(Code::ResourceExhausted, "busy"))
                } else {
                    Ok(Response::new(()))
                }
            }
        })
        .await;

        let elapsed = start.elapsed();
        let floor = SERVICE_BUSY_RETRY_AFTER;
        assert!(result.is_ok());
        assert_eq!(calls.load(Ordering::SeqCst), 2, "should retry exactly once");
        assert!(
            elapsed >= floor,
            "service-busy retry advanced only {elapsed:?}, expected >= {floor:?}"
        );
    }

    #[tokio::test]
    async fn test_persistent_transient_error_gives_up_after_budget() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        // Tiny budget so the loop exhausts quickly.
        let result: Result<(), TransportError> = retry_unary(Duration::from_millis(80), || {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                Err(Status::new(Code::Unavailable, "down"))
            }
        })
        .await;

        assert!(matches!(result, Err(TransportError::GrpcStatus { .. })));
        // At least the initial attempt plus one retry before the budget lapses.
        assert!(
            calls.load(Ordering::SeqCst) >= 2,
            "expected multiple attempts, got {}",
            calls.load(Ordering::SeqCst)
        );
    }
}
