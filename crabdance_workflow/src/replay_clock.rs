//! Deterministic workflow clock and replay flag.
//!
//! The worker re-executes workflow code from the start on every decision task,
//! resolving awaits from caches folded out of history. [`ReplayClock`] tracks
//! *where in history* that re-execution currently is: as the code consumes a
//! cached result or signal, the clock advances to the `DecisionTaskStarted`
//! boundary at which the workflow originally observed that item, and the replay
//! flag flips to live once execution crosses `previous_started_event_id` — the
//! same boundary the Go client derives per event (`IsReplayEvent` /
//! `SetCurrentReplayTime` in `internal_task_handlers.go` /
//! `internal_event_handlers.go`).

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

/// Shared deterministic clock + replay flag for one workflow execution.
///
/// One instance is built per decision task (from the history's
/// `DecisionTaskStarted` boundaries) and shared between the worker's replay
/// engine and the `WorkflowContext`, so both observe the same time and replay
/// state as execution progresses.
pub struct ReplayClock {
    /// `(event_id, timestamp_nanos)` of every `DecisionTaskStarted` event, in
    /// history order. Workflow code awakened by an item recorded at history
    /// position `p` runs "inside" the first boundary after `p`.
    boundaries: Vec<(i64, i64)>,
    /// The `DecisionTaskStarted` event id of the previous decision task, from
    /// the poll response. Boundaries at or before it are replay; later ones are
    /// the live segment.
    previous_started_event_id: i64,
    time_nanos: AtomicI64,
    is_replay: AtomicBool,
}

impl ReplayClock {
    /// A clock with no recorded history: live execution starting at
    /// `time_nanos` (in-memory driver / test environments).
    pub fn live(time_nanos: i64) -> Self {
        Self {
            boundaries: Vec::new(),
            previous_started_event_id: 0,
            time_nanos: AtomicI64::new(time_nanos),
            is_replay: AtomicBool::new(false),
        }
    }

    /// A clock positioned at the start of a re-execution over recorded history.
    ///
    /// Initial time is the first `DecisionTaskStarted` boundary (workflow code
    /// never runs before the first decision task); initial replay state is
    /// whether that boundary is at or before `previous_started_event_id`.
    /// `fallback_time_nanos` seeds the clock when the history contains no
    /// boundary at all.
    pub fn from_history(
        boundaries: Vec<(i64, i64)>,
        previous_started_event_id: i64,
        fallback_time_nanos: i64,
    ) -> Self {
        let (initial_time, initial_replay) = match boundaries.first() {
            Some(&(id, ts)) => (ts, id <= previous_started_event_id),
            None => (fallback_time_nanos, false),
        };
        Self {
            boundaries,
            previous_started_event_id,
            time_nanos: AtomicI64::new(initial_time),
            is_replay: AtomicBool::new(initial_replay),
        }
    }

    /// Current deterministic time in unix-epoch nanoseconds.
    pub fn now_nanos(&self) -> i64 {
        self.time_nanos.load(Ordering::SeqCst)
    }

    /// Whether execution is currently replaying recorded history.
    pub fn is_replay(&self) -> bool {
        self.is_replay.load(Ordering::SeqCst)
    }

    /// Overwrite the clock (test/driver seam — production time only moves via
    /// [`advance_past`](Self::advance_past) / [`advance_time`](Self::advance_time)).
    pub fn set_time(&self, time_nanos: i64) {
        self.time_nanos.store(time_nanos, Ordering::SeqCst);
    }

    /// Overwrite the replay flag (test/driver seam).
    pub fn set_replay(&self, is_replay: bool) {
        self.is_replay.store(is_replay, Ordering::SeqCst);
    }

    /// Advance the clock monotonically (never moves backwards), matching Go's
    /// `SetCurrentReplayTime`.
    pub fn advance_time(&self, time_nanos: i64) {
        self.time_nanos.fetch_max(time_nanos, Ordering::SeqCst);
    }

    /// Whether execution has already reached the decision-task boundary at
    /// which an item recorded at history position `event_id` was observed —
    /// i.e. whether [`advance_past`](Self::advance_past)`(event_id)` would not
    /// move the clock forward. Used to gate *out-of-band* result observation
    /// (polling a retained future with a probe waker, as
    /// `SessionInfo::state()` does) so a re-execution cannot see a result
    /// earlier in virtual time than the original execution did.
    pub fn reached(&self, event_id: i64) -> bool {
        match self.boundaries.iter().find(|&&(id, _)| id > event_id) {
            Some(&(_, ts)) => self.now_nanos() >= ts,
            // Past the last recorded boundary: the live segment of the task.
            None => true,
        }
    }

    /// Record that execution just consumed an item recorded at history position
    /// `event_id`: move the clock to the decision-task boundary at which the
    /// workflow observed it, and flip to live if that boundary is past
    /// `previous_started_event_id`. Consuming an item beyond the last boundary
    /// (or one injected at runtime, `event_id = i64::MAX`) is always live.
    ///
    /// The replay flag only ever transitions replay → live here; out-of-order
    /// consumption of an older item never resurrects replay state.
    pub fn advance_past(&self, event_id: i64) {
        match self.boundaries.iter().find(|&&(id, _)| id > event_id) {
            Some(&(id, ts)) => {
                self.advance_time(ts);
                if id > self.previous_started_event_id {
                    self.is_replay.store(false, Ordering::SeqCst);
                }
            }
            None => {
                if let Some(&(_, ts)) = self.boundaries.last() {
                    self.advance_time(ts);
                }
                self.is_replay.store(false, Ordering::SeqCst);
            }
        }
    }
}

impl Default for ReplayClock {
    fn default() -> Self {
        Self::live(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_live_clock_starts_live() {
        let clock = ReplayClock::live(42);
        assert_eq!(clock.now_nanos(), 42);
        assert!(!clock.is_replay());
    }

    #[test]
    fn test_first_task_is_live() {
        // First-ever decision task: previous_started_event_id == 0.
        let clock = ReplayClock::from_history(vec![(3, 1_000)], 0, 0);
        assert_eq!(clock.now_nanos(), 1_000);
        assert!(!clock.is_replay());
    }

    #[test]
    fn test_replay_starts_at_first_boundary() {
        let clock = ReplayClock::from_history(vec![(3, 1_000), (9, 2_000)], 3, 0);
        assert_eq!(clock.now_nanos(), 1_000);
        assert!(clock.is_replay());
    }

    #[test]
    fn test_advance_past_moves_to_next_boundary() {
        let clock = ReplayClock::from_history(vec![(3, 1_000), (9, 2_000), (15, 3_000)], 9, 0);
        assert!(clock.is_replay());

        // Result recorded at event 7 was observed at boundary 9 — still replay.
        clock.advance_past(7);
        assert_eq!(clock.now_nanos(), 2_000);
        assert!(clock.is_replay());

        // Result recorded at event 13 was observed at boundary 15 — live segment.
        clock.advance_past(13);
        assert_eq!(clock.now_nanos(), 3_000);
        assert!(!clock.is_replay());
    }

    #[test]
    fn test_advance_past_end_of_history_is_live() {
        let clock = ReplayClock::from_history(vec![(3, 1_000)], 3, 0);
        assert!(clock.is_replay());
        clock.advance_past(i64::MAX);
        assert!(!clock.is_replay());
        assert_eq!(clock.now_nanos(), 1_000);
    }

    #[test]
    fn test_time_is_monotonic() {
        let clock = ReplayClock::from_history(vec![(3, 1_000), (9, 2_000)], 9, 0);
        clock.advance_past(7); // -> 2_000
        clock.advance_past(1); // boundary 3 @ 1_000, but time must not regress
        assert_eq!(clock.now_nanos(), 2_000);
    }

    #[test]
    fn test_replay_flag_never_resurrects() {
        let clock = ReplayClock::from_history(vec![(3, 1_000), (9, 2_000)], 3, 0);
        clock.advance_past(7); // boundary 9 > previous(3) -> live
        assert!(!clock.is_replay());
        clock.advance_past(1); // older item; flag must stay live
        assert!(!clock.is_replay());
    }

    #[test]
    fn test_no_boundaries_uses_fallback() {
        let clock = ReplayClock::from_history(Vec::new(), 0, 7_000);
        assert_eq!(clock.now_nanos(), 7_000);
        assert!(!clock.is_replay());
    }
}
