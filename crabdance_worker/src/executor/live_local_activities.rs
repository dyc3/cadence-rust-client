//! Eviction-bounded store for in-flight local-activity result receivers carried
//! across heartbeated decision tasks.
//!
//! Companion to the sticky [`WorkflowCache`](crate::executor::cache::WorkflowCache):
//! when a decision task force-completes to heartbeat while local activities are
//! still running, their result receivers are stashed here keyed by execution, and
//! the follow-up decision task re-attaches them instead of resubmitting the
//! activities (Go's `laResultCh` continuation via the worker-global `laTunnel`).
//!
//! Unlike the sticky cache this map has no LRU capacity bound, so without an idle
//! TTL a permanently-abandoned heartbeat — the server drops the follow-up decision
//! task, or the workflow is terminated elsewhere so no follow-up ever arrives —
//! would leak the entry and the local-activity tokio tasks its receivers keep
//! alive. Go bounds the equivalent state by tying it to the workflow execution
//! context in the LRU cache, clearing it when the context is evicted
//! (`onEviction`/`clearState`). This map mirrors the sticky cache's idle-TTL
//! discipline to the same end:
//!
//! * an entry untouched for longer than the idle TTL
//!   is dropped on the next store/take, dropping its receivers — the sender side of
//!   each orphaned local activity then observes a closed channel on its next send and
//!   winds down cleanly (all sends are `let _ = tx.send(..)`, so a dropped receiver
//!   never panics the executor);
//! * a live heartbeating execution refreshes its entry on every heartbeat (each
//!   `store` restamps `last_touch`), so it is never evicted mid-heartbeat — the idle
//!   window between a heartbeat and the follow-up decision task that reclaims it is
//!   just one force-complete round trip, orders of magnitude below the TTL.
//!
//! Eviction is lazy, running on each `store`/`take`, exactly as the sticky cache
//! expires idle entries on each operation.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::oneshot;

use crate::executor::cache::WorkflowExecutionKey;
use crate::local_activity_queue::LocalActivityResult;

/// Default idle TTL for a carried heartbeat entry. Comfortably larger than any
/// realistic gap between a heartbeat and the follow-up decision task that reclaims
/// it (a single force-complete round trip, typically sub-second), so a genuinely
/// heartbeating execution — refreshed on every heartbeat — is never evicted, while
/// an abandoned entry is reclaimed within bounded time.
pub(crate) const DEFAULT_LIVE_LOCAL_ACTIVITY_IDLE_TTL: Duration = Duration::from_secs(600);

/// The set of local-activity result receivers carried across one heartbeat for a
/// single execution, keyed by activity id.
pub(crate) type CarriedReceivers = HashMap<String, oneshot::Receiver<LocalActivityResult>>;

/// Monotonic clock seam so idle eviction can be tested deterministically, mirroring
/// [`crate::executor::cache`].
trait Clock: Send + Sync {
    fn now(&self) -> Instant;
}

struct SystemClock;
impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

struct Entry {
    receivers: CarriedReceivers,
    last_touch: Instant,
}

/// Worker-global, idle-TTL-bounded store of carried local-activity receivers.
pub(crate) struct LiveLocalActivities {
    inner: Mutex<HashMap<WorkflowExecutionKey, Entry>>,
    /// Entries untouched for longer than this are evicted lazily on the next op.
    idle_ttl: Duration,
    clock: Arc<dyn Clock>,
}

impl LiveLocalActivities {
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            idle_ttl: DEFAULT_LIVE_LOCAL_ACTIVITY_IDLE_TTL,
            clock: Arc::new(SystemClock),
        }
    }

    /// Stash the receivers for a heartbeating execution, replacing any prior entry
    /// and restamping its idle deadline (a "touch"). Runs idle eviction first, so a
    /// heartbeat also reclaims other executions' abandoned entries.
    pub(crate) fn store(&self, key: WorkflowExecutionKey, receivers: CarriedReceivers) {
        let mut inner = self.inner.lock().unwrap();
        let now = self.clock.now();
        Self::expire_idle(&mut inner, self.idle_ttl, now);
        inner.insert(
            key,
            Entry {
                receivers,
                last_touch: now,
            },
        );
    }

    /// Remove and return the receivers carried for `key` (empty when none), as a
    /// follow-up decision task re-attaches them. Runs idle eviction first.
    pub(crate) fn take(&self, key: &WorkflowExecutionKey) -> CarriedReceivers {
        let mut inner = self.inner.lock().unwrap();
        let now = self.clock.now();
        Self::expire_idle(&mut inner, self.idle_ttl, now);
        inner.remove(key).map(|e| e.receivers).unwrap_or_default()
    }

    /// Drop the entry for `key`, dropping its receivers. Called when the companion
    /// sticky-cache entry is evicted (terminal decision, deadlock, non-determinism)
    /// so the two structures share one lifecycle.
    pub(crate) fn remove(&self, key: &WorkflowExecutionKey) {
        self.inner.lock().unwrap().remove(key);
    }

    /// Number of executions currently carrying receivers (no implicit eviction).
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.inner.lock().unwrap().len()
    }

    /// Drop every entry whose idle interval has exceeded the TTL, dropping the
    /// receivers it holds.
    fn expire_idle(inner: &mut HashMap<WorkflowExecutionKey, Entry>, ttl: Duration, now: Instant) {
        inner.retain(|_, e| now.duration_since(e.last_touch) < ttl);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test clock whose `now()` is driven by the test, mirroring `cache`'s.
    struct TestClock(Mutex<Instant>);
    impl TestClock {
        fn new(base: Instant) -> Arc<Self> {
            Arc::new(Self(Mutex::new(base)))
        }
        fn advance(&self, by: Duration) {
            *self.0.lock().unwrap() += by;
        }
    }
    impl Clock for TestClock {
        fn now(&self) -> Instant {
            *self.0.lock().unwrap()
        }
    }

    fn with_clock(ttl: Duration, clock: Arc<dyn Clock>) -> LiveLocalActivities {
        LiveLocalActivities {
            inner: Mutex::new(HashMap::new()),
            idle_ttl: ttl,
            clock,
        }
    }

    fn key(id: &str) -> WorkflowExecutionKey {
        WorkflowExecutionKey {
            workflow_id: id.to_string(),
            run_id: "run".to_string(),
        }
    }

    /// Build a one-activity carry, returning the carry plus the held sender so the
    /// test can observe whether the receiver was dropped by eviction.
    fn carry_with_sender(
        activity_id: &str,
    ) -> (CarriedReceivers, oneshot::Sender<LocalActivityResult>) {
        let (tx, rx) = oneshot::channel();
        let mut carry = CarriedReceivers::new();
        carry.insert(activity_id.to_string(), rx);
        (carry, tx)
    }

    #[test]
    fn test_abandoned_entry_evicted_and_receivers_dropped() {
        let base = Instant::now();
        let clock = TestClock::new(base);
        let store = with_clock(Duration::from_secs(60), clock.clone());

        // A heartbeating execution stashes its still-running local activity.
        let (carry, sender) = carry_with_sender("act-1");
        store.store(key("abandoned"), carry);
        assert_eq!(store.len(), 1);

        // Its follow-up decision task never arrives; the entry sits idle past the TTL.
        clock.advance(Duration::from_secs(61));

        // Any later heartbeat (a different execution) triggers lazy eviction.
        let (other, _other_sender) = carry_with_sender("act-2");
        store.store(key("other"), other);

        // The abandoned entry is gone (only the live one remains)...
        assert!(
            store.take(&key("abandoned")).is_empty(),
            "abandoned entry evicted"
        );
        // ...and dropping its receiver means the orphaned local-activity task now
        // observes a closed channel: the sender's next send errors instead of
        // lingering.
        assert!(
            sender
                .send(LocalActivityResult {
                    result: Ok(Vec::new()),
                    attempt: 0,
                    backoff: None,
                })
                .is_err(),
            "receiver dropped, sender observes closed channel"
        );
    }

    #[test]
    fn test_live_heartbeat_not_evicted_mid_heartbeat() {
        let base = Instant::now();
        let clock = TestClock::new(base);
        let store = with_clock(Duration::from_secs(60), clock.clone());

        let (carry, sender) = carry_with_sender("act-1");
        store.store(key("live"), carry);

        // Most of the TTL elapses, then the execution heartbeats again, restamping
        // its deadline (a store replaces + touches the entry).
        clock.advance(Duration::from_secs(40));
        let (carry2, sender2) = carry_with_sender("act-1");
        store.store(key("live"), carry2);

        // Another 40s: 80s since the first store, but only 40s since the refresh.
        clock.advance(Duration::from_secs(40));
        let reclaimed = store.take(&key("live"));
        assert!(
            reclaimed.contains_key("act-1"),
            "refreshed heartbeat entry survived and was reclaimed"
        );

        // The refreshed receiver is the live one: the superseded first receiver was
        // dropped by the second store, the current one is still open.
        assert!(
            sender
                .send(LocalActivityResult {
                    result: Ok(Vec::new()),
                    attempt: 0,
                    backoff: None,
                })
                .is_err(),
            "superseded receiver was dropped"
        );
        drop(sender2);
    }

    #[test]
    fn test_remove_drops_entry_and_receivers() {
        let store = LiveLocalActivities::new();
        let (carry, sender) = carry_with_sender("act-1");
        store.store(key("k"), carry);
        assert_eq!(store.len(), 1);

        store.remove(&key("k"));
        assert_eq!(store.len(), 0);
        assert!(
            sender
                .send(LocalActivityResult {
                    result: Ok(Vec::new()),
                    attempt: 0,
                    backoff: None,
                })
                .is_err(),
            "remove dropped the receiver"
        );
    }

    #[test]
    fn test_take_absent_key_is_empty() {
        let store = LiveLocalActivities::new();
        assert!(store.take(&key("missing")).is_empty());
    }
}
