//! Heartbeat manager for long-running activities.

use crabdance_core::TransportError;
use crabdance_proto::workflow_service::*;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::oneshot;

/// Heartbeat manager for activities
pub struct HeartbeatManager {
    service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync>,
    identity: String,
}

impl HeartbeatManager {
    pub fn new(
        service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync>,
        identity: String,
    ) -> Self {
        Self { service, identity }
    }

    /// Start a heartbeat task for an activity
    ///
    /// The heartbeat will be sent at the specified interval until either:
    /// - The cancel channel is signaled (activity completes)
    /// - The server requests cancellation
    pub fn start_heartbeat(
        &self,
        task_token: Vec<u8>,
        heartbeat_interval: Duration,
        cancel_rx: oneshot::Receiver<()>,
        on_server_cancel: Option<tokio::sync::broadcast::Sender<()>>,
        details: Arc<Mutex<Option<Vec<u8>>>>,
    ) -> tokio::task::JoinHandle<()> {
        let service = Arc::clone(&self.service);
        let identity = self.identity.clone();

        // Calculate heartbeat interval (typically 80% of heartbeat timeout)
        let interval = heartbeat_interval.mul_f32(0.8);

        tokio::spawn(async move {
            let mut interval_timer = tokio::time::interval(interval);
            let mut cancel_rx = cancel_rx;

            loop {
                tokio::select! {
                    _ = interval_timer.tick() => {
                        // Get latest details
                        let current_details = {
                            let guard = details.lock().unwrap();
                            guard.clone()
                        };

                        // Send heartbeat
                        let request = RecordActivityTaskHeartbeatRequest {
                            task_token: task_token.clone(),
                            details: current_details,
                            identity: identity.clone(),
                        };

                        match service.record_activity_task_heartbeat(request).await {
                            Ok(response) => {
                                if response.cancel_requested {
                                    tracing::info!("Activity cancellation requested by server");
                                    // Cancellation requested - signal activity to stop
                                    if let Some(tx) = &on_server_cancel {
                                        let _ = tx.send(());
                                    }
                                    break;
                                }
                            }
                            Err(e) => {
                                tracing::warn!("Heartbeat failed: {}", e);
                                // Continue sending heartbeats even if one fails
                            }
                        }
                    }
                    _ = &mut cancel_rx => {
                        // Activity completed or cancelled
                        tracing::debug!("Heartbeat task cancelled - activity completed");
                        break;
                    }
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crabdance_core::TransportError;

    use crate::test_support::{Stubbed, WorkflowServiceStub};

    use super::*;

    /// Returns `cancel_requested: true` on the `cancel_on`-th heartbeat (1-based)
    /// and counts every heartbeat RPC it receives.
    #[derive(Default)]
    struct CancelOnNth {
        cancel_on: usize,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl WorkflowServiceStub for CancelOnNth {
        async fn record_activity_task_heartbeat(
            &self,
            _request: RecordActivityTaskHeartbeatRequest,
        ) -> Result<RecordActivityTaskHeartbeatResponse, TransportError> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(RecordActivityTaskHeartbeatResponse {
                cancel_requested: n >= self.cancel_on,
            })
        }
    }

    /// Errors on the first heartbeat, then cancels on the `cancel_on`-th so the
    /// loop terminates — used to prove a transient RPC error is tolerated.
    #[derive(Default)]
    struct ErrThenCancel {
        cancel_on: usize,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl WorkflowServiceStub for ErrThenCancel {
        async fn record_activity_task_heartbeat(
            &self,
            _request: RecordActivityTaskHeartbeatRequest,
        ) -> Result<RecordActivityTaskHeartbeatResponse, TransportError> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 {
                return Err(TransportError::InvalidEndpoint("transient".to_string()));
            }
            Ok(RecordActivityTaskHeartbeatResponse {
                cancel_requested: n >= self.cancel_on,
            })
        }
    }

    /// Records the (virtual) tokio time of every heartbeat so a test can assert
    /// the derived interval; never requests cancellation.
    #[derive(Default)]
    struct TimestampRecorder {
        ticks: Arc<Mutex<Vec<tokio::time::Instant>>>,
    }

    #[async_trait::async_trait]
    impl WorkflowServiceStub for TimestampRecorder {
        async fn record_activity_task_heartbeat(
            &self,
            _request: RecordActivityTaskHeartbeatRequest,
        ) -> Result<RecordActivityTaskHeartbeatResponse, TransportError> {
            self.ticks.lock().unwrap().push(tokio::time::Instant::now());
            Ok(RecordActivityTaskHeartbeatResponse {
                cancel_requested: false,
            })
        }
    }

    fn manager<S: WorkflowServiceStub + 'static>(stub: S) -> HeartbeatManager {
        HeartbeatManager::new(Arc::new(Stubbed(stub)), "test-identity".to_string())
    }

    #[tokio::test(start_paused = true)]
    async fn test_server_requested_cancel_fires_once_and_exits() {
        let calls = Arc::new(AtomicUsize::new(0));
        // Cancel on the third heartbeat (the first tick is immediate, so this is
        // reached quickly under virtual time).
        let manager = manager(CancelOnNth {
            cancel_on: 3,
            calls: calls.clone(),
        });

        let (cancel_tx, cancel_rx) = oneshot::channel();
        let (server_cancel_tx, mut server_cancel_rx) = tokio::sync::broadcast::channel(4);
        let details = Arc::new(Mutex::new(None));

        let handle = manager.start_heartbeat(
            vec![1, 2, 3],
            Duration::from_secs(10),
            cancel_rx,
            Some(server_cancel_tx),
            details,
        );

        // The loop must exit itself on the server-requested cancel (not because
        // the completion channel was signalled).
        handle.await.expect("heartbeat task joins cleanly");

        // on_server_cancel fired exactly once.
        assert!(
            server_cancel_rx.try_recv().is_ok(),
            "cancel must be broadcast"
        );
        assert!(
            server_cancel_rx.try_recv().is_err(),
            "cancel must be broadcast exactly once"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 3, "loop ran until the cancel");

        // Signalling completion after the loop already exited is harmless.
        let _ = cancel_tx.send(());
    }

    #[tokio::test(start_paused = true)]
    async fn test_transient_heartbeat_error_does_not_stop_the_loop() {
        let calls = Arc::new(AtomicUsize::new(0));
        // First RPC errors; the loop must survive and keep beating until the
        // third heartbeat requests cancellation.
        let manager = manager(ErrThenCancel {
            cancel_on: 3,
            calls: calls.clone(),
        });

        let (_cancel_tx, cancel_rx) = oneshot::channel();
        let (server_cancel_tx, mut server_cancel_rx) = tokio::sync::broadcast::channel(4);

        let handle = manager.start_heartbeat(
            vec![1],
            Duration::from_secs(10),
            cancel_rx,
            Some(server_cancel_tx),
            Arc::new(Mutex::new(None)),
        );
        handle.await.expect("heartbeat task joins cleanly");

        assert!(
            calls.load(Ordering::SeqCst) >= 3,
            "loop survived the first-RPC error and kept beating (calls={})",
            calls.load(Ordering::SeqCst)
        );
        assert!(
            server_cancel_rx.try_recv().is_ok(),
            "the eventual cancel still fires after a tolerated error"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_heartbeat_interval_is_eighty_percent_of_timeout() {
        // Heartbeat timeout 10s -> interval 8s (Go's 0.8 * heartbeat timeout).
        let ticks = Arc::new(Mutex::new(Vec::new()));
        let manager = manager(TimestampRecorder {
            ticks: ticks.clone(),
        });

        let (cancel_tx, cancel_rx) = oneshot::channel();
        let handle = manager.start_heartbeat(
            vec![1],
            Duration::from_secs(10),
            cancel_rx,
            None,
            Arc::new(Mutex::new(None)),
        );

        // Let virtual time advance far enough for several ticks, then stop.
        tokio::time::sleep(Duration::from_secs(25)).await;
        let _ = cancel_tx.send(());
        handle.await.expect("heartbeat task joins cleanly");

        let ticks = ticks.lock().unwrap();
        assert!(
            ticks.len() >= 3,
            "expected several heartbeats in 25s at an 8s interval, got {}",
            ticks.len()
        );
        // The first tick is immediate; subsequent ticks are one interval apart.
        let gap = ticks[2].duration_since(ticks[1]);
        assert_eq!(
            gap,
            Duration::from_secs(8),
            "heartbeat interval must be 80% of the 10s heartbeat timeout"
        );
    }
}
