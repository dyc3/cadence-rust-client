//! Offline replayer and live shadower for catching workflow non-determinism
//! before deploy.
//!
//! Both reuse the worker's real replay engine ([`WorkflowExecutor`] +
//! [`match_replay_with_history`]):
//!
//! * [`WorkflowReplayer`] replays one or many recorded histories against the
//!   currently-registered workflow code and reports whether each is deterministic.
//! * [`WorkflowShadower`] streams histories from a live domain (via a
//!   [`HistorySource`]) and replays each, so a code change can be vetted against
//!   real production executions without touching their state.
//!
//! These wire the previously-dead `ShadowOptions` / `ReplayOptions` structs into
//! runnable tools.

use std::sync::Arc;

use async_trait::async_trait;
use crabdance_core::{
    CadenceError, DataConverter, JsonDataConverter, NonDeterministicError, ReplayContext,
};
use crabdance_proto::shared::{
    EventAttributes, EventType, History, HistoryEvent, WorkflowExecution, WorkflowType,
};
use crabdance_proto::workflow_service::PollForDecisionTaskResponse;

use crate::executor::cache::WorkflowCache;
use crate::executor::workflow::WorkflowExecutor;
use crate::json_history::{extract_history_from_file, extract_history_from_json, JsonHistoryError};
use crate::local_activity_queue::LocalActivityQueue;
use crate::registry::Registry;
use crate::replay_verifier::match_replay_with_history;
use crate::worker::WorkerOptions;

/// The fixed domain name replay runs under, matching Go's
/// `replayDomainName` (`internal/workflow_replayer.go`). Workflow code that
/// branches on `workflow_info().domain` sees this value during offline replay,
/// so it must match Go's for parity.
pub const REPLAY_DOMAIN_NAME: &str = "ReplayDomain";

/// The fixed task list name replay runs under, matching Go's
/// `replayTaskListName` (`internal/workflow_replayer.go`). Workflow code that
/// branches on `workflow_info().task_list` sees this value during offline
/// replay, so it must match Go's for parity.
pub const REPLAY_TASK_LIST_NAME: &str = "ReplayTaskList";

/// Why a history failed to replay deterministically. Preserves the underlying
/// typed errors so callers can inspect the cause without parsing strings.
#[derive(Debug, thiserror::Error)]
pub enum ReplayError {
    /// The history has no `WorkflowExecutionStarted` event / workflow type.
    #[error("history has no WorkflowExecutionStarted event / workflow type")]
    NoWorkflowType,
    /// Replaying the history through the executor failed.
    #[error("replay failed: {0}")]
    ExecutionFailed(#[source] CadenceError),
    /// The replayed decisions diverged from the recorded history.
    #[error("non-deterministic: {0}")]
    NonDeterministic(#[source] Box<NonDeterministicError>),
    /// The shadower could not fetch the history.
    #[error("failed to fetch history: {0}")]
    FetchFailed(#[source] CadenceError),
}

/// The verdict of replaying one history.
#[derive(Debug)]
pub struct ReplayReport {
    pub workflow_id: String,
    pub run_id: String,
    pub workflow_type: String,
    /// `Ok(())` if replay was deterministic; `Err(ReplayError)` otherwise, with the
    /// original typed cause preserved.
    pub outcome: Result<(), ReplayError>,
}

impl ReplayReport {
    pub fn is_deterministic(&self) -> bool {
        self.outcome.is_ok()
    }
}

/// Replays recorded histories against the registered workflow code, offline.
pub struct WorkflowReplayer {
    registry: Arc<dyn Registry>,
    options: WorkerOptions,
    data_converter: Arc<dyn DataConverter>,
    task_list: String,
    domain: String,
    /// Strict replay matching (Go's `isDecisionMatchEvent` `strictMode` flag):
    /// when set, decision/event verification also compares payload-level
    /// fields (activity task list/input, timer duration, completion result,
    /// failure reason/details, cancellation details, child workflow
    /// domain/task list, upserted search attributes). Defaults to `false`,
    /// matching the live worker's non-strict verification.
    strict_mode: bool,
}

impl WorkflowReplayer {
    pub fn new(registry: Arc<dyn Registry>) -> Self {
        Self {
            registry,
            options: WorkerOptions::default(),
            data_converter: Arc::new(JsonDataConverter),
            task_list: REPLAY_TASK_LIST_NAME.to_string(),
            domain: REPLAY_DOMAIN_NAME.to_string(),
            strict_mode: false,
        }
    }

    /// Enable strict replay matching: also compare the payload-level
    /// decision/event fields Go's `isDecisionMatchEvent` only checks under its
    /// `strictMode` flag. Off by default (non-strict, like the live worker).
    pub fn with_strict_mode(mut self, strict: bool) -> Self {
        self.strict_mode = strict;
        self
    }

    pub fn with_options(mut self, options: WorkerOptions) -> Self {
        self.options = options;
        self
    }

    pub fn with_data_converter(mut self, converter: Arc<dyn DataConverter>) -> Self {
        self.data_converter = converter;
        self
    }

    pub fn with_domain(mut self, domain: impl Into<String>) -> Self {
        self.domain = domain.into();
        self
    }

    /// Replay one recorded history. Reports non-determinism if the replayed code
    /// produces a decision sequence that diverges from the history (or replay fails).
    pub async fn replay_history(
        &self,
        workflow_id: impl Into<String>,
        run_id: impl Into<String>,
        history: Vec<HistoryEvent>,
    ) -> ReplayReport {
        let workflow_id = workflow_id.into();
        let run_id = run_id.into();
        let workflow_type = workflow_type_of(&history).unwrap_or_default();

        let report = |outcome: Result<(), ReplayError>| ReplayReport {
            workflow_id: workflow_id.clone(),
            run_id: run_id.clone(),
            workflow_type: workflow_type.clone(),
            outcome,
        };

        if workflow_type.is_empty() {
            return report(Err(ReplayError::NoWorkflowType));
        }

        // Replay must not run around-execution interceptors (no live side effects
        // during offline replay), so strip them from the executor's options.
        let mut options = self.options.clone();
        options.interceptors.clear();

        let executor = WorkflowExecutor::new(
            self.registry.clone(),
            Arc::new(WorkflowCache::new(1)),
            options,
            self.task_list.clone(),
            LocalActivityQueue::new(),
            None,
        )
        .with_domain(self.domain.clone())
        .with_data_converter(self.data_converter.clone())
        .with_replay_strict_mode(self.strict_mode);

        let started_event_id = last_decision_started_event_id(&history);
        let task = PollForDecisionTaskResponse {
            task_token: Vec::new(),
            workflow_execution: Some(WorkflowExecution {
                workflow_id: workflow_id.clone(),
                run_id: run_id.clone(),
            }),
            workflow_type: Some(WorkflowType {
                name: workflow_type.clone(),
            }),
            history: Some(History {
                events: history.clone(),
            }),
            // Everything up to the last decision task is replay: recorded side
            // effects and versions are served from markers instead of
            // re-executing, matching a real post-eviction full replay.
            previous_started_event_id: started_event_id,
            started_event_id,
            attempt: 0,
            backlog_count_hint: 0,
            queries: None,
            next_page_token: Some(Vec::new()),
            query: None,
            workflow_execution_task_list: None,
            scheduled_timestamp: None,
            started_timestamp: None,
            // The server reports the id one past the last history event; derive it
            // so a replayed workflow sees the real `history_count` in its
            // WorkflowInfo. `total_history_bytes` stays deferred (see #103).
            next_event_id: history.last().map(|e| e.event_id + 1).unwrap_or(0),
            total_history_bytes: 0,
        };

        match executor.execute_decision_task(task).await {
            // The executor's own replay pass already verified every decision of
            // the *replayed* (intermediate) decision tasks against recorded
            // history using the engine's claim-based matcher (pre-initiated state
            // machines absorb replayed decisions; a divergence surfaces as a
            // `NonDeterministic` error). Preserve that verdict as-is rather than
            // burying it under `ExecutionFailed`.
            Err(CadenceError::NonDeterministic(e)) => report(Err(ReplayError::NonDeterministic(e))),
            Err(e) => report(Err(ReplayError::ExecutionFailed(e))),
            Ok((decisions, _, _)) => {
                let ctx = ReplayContext {
                    workflow_type: workflow_type.clone(),
                    workflow_id: workflow_id.clone(),
                    run_id: run_id.clone(),
                    task_list: self.task_list.clone(),
                    domain_name: self.domain.clone(),
                };
                // `decisions` are the pending decisions of the FINAL decision
                // task only: the executor pre-claims (and suppresses) the
                // decisions of every earlier task from their recorded scheduling
                // events, so they never re-surface here. Matching them against
                // the whole event stream would therefore compare, say, a lone
                // `CompleteWorkflowExecution` against every `ActivityTaskScheduled`
                // / `TimerStarted` / `MarkerRecorded` in history and spuriously
                // report nondeterminism (#128). The events these final decisions
                // must reproduce are exactly the decision-relevant events recorded
                // AFTER the last `DecisionTaskStarted` (the final task's own
                // output); earlier decisions were already verified by the engine.
                let final_task_events = events_after_last_decision_started(&history);
                match match_replay_with_history(
                    &decisions,
                    final_task_events,
                    &ctx,
                    self.strict_mode,
                ) {
                    Ok(()) => report(Ok(())),
                    Err(e) => report(Err(ReplayError::NonDeterministic(e))),
                }
            }
        }
    }

    /// Replay a history loaded from an in-memory CLI-format JSON string (the
    /// `cadence workflow show --output json` shape). Mirrors Go's
    /// [`ReplayWorkflowHistoryFromJSON`](https://pkg.go.dev/go.uber.org/cadence/internal#WorkflowReplayer.ReplayWorkflowHistoryFromJSON).
    ///
    /// A load failure (bad JSON, an unsupported event type, ...) returns
    /// `Err(JsonHistoryError)`; a successful load returns a [`ReplayReport`]
    /// whose `outcome` carries any nondeterminism.
    pub async fn replay_from_json_string(
        &self,
        workflow_id: impl Into<String>,
        run_id: impl Into<String>,
        json: &str,
    ) -> Result<ReplayReport, JsonHistoryError> {
        self.replay_partial_from_json_string(workflow_id, run_id, json, 0)
            .await
    }

    /// Replay a history loaded from a CLI-format JSON string up to and including
    /// `last_event_id` (a `<= 0` cutoff replays the whole history). Mirrors Go's
    /// `ReplayPartialWorkflowHistoryFromJSON`.
    pub async fn replay_partial_from_json_string(
        &self,
        workflow_id: impl Into<String>,
        run_id: impl Into<String>,
        json: &str,
        last_event_id: i64,
    ) -> Result<ReplayReport, JsonHistoryError> {
        let history = extract_history_from_json(json, last_event_id)?;
        Ok(self.replay_history(workflow_id, run_id, history).await)
    }

    /// Replay a history loaded from a CLI-format JSON file. Mirrors Go's
    /// `ReplayWorkflowHistoryFromJSONFile`.
    pub async fn replay_from_json_file(
        &self,
        workflow_id: impl Into<String>,
        run_id: impl Into<String>,
        path: &str,
    ) -> Result<ReplayReport, JsonHistoryError> {
        self.replay_partial_from_json_file(workflow_id, run_id, path, 0)
            .await
    }

    /// Replay a history loaded from a CLI-format JSON file up to and including
    /// `last_event_id` (a `<= 0` cutoff replays the whole history). Mirrors Go's
    /// `ReplayPartialWorkflowHistoryFromJSONFile`.
    pub async fn replay_partial_from_json_file(
        &self,
        workflow_id: impl Into<String>,
        run_id: impl Into<String>,
        path: &str,
        last_event_id: i64,
    ) -> Result<ReplayReport, JsonHistoryError> {
        let history = extract_history_from_file(path, last_event_id)?;
        Ok(self.replay_history(workflow_id, run_id, history).await)
    }

    /// Replay a batch of histories, returning a report per history in order.
    pub async fn replay_histories(
        &self,
        histories: Vec<(String, String, Vec<HistoryEvent>)>,
    ) -> Vec<ReplayReport> {
        let mut reports = Vec::with_capacity(histories.len());
        for (workflow_id, run_id, history) in histories {
            reports.push(self.replay_history(workflow_id, run_id, history).await);
        }
        reports
    }
}

/// A source of workflow executions and their histories — the seam the shadower uses
/// to stream from a live domain. The client implements this; tests provide a mock.
#[async_trait]
pub trait HistorySource: Send + Sync {
    /// List `(workflow_id, run_id)` executions matching the visibility `query`. When
    /// `limit` is `Some(n)`, return at most `n` executions and stop paging the
    /// visibility scan early once that many are gathered.
    async fn list_executions(
        &self,
        query: &str,
        limit: Option<usize>,
    ) -> Result<Vec<(String, String)>, CadenceError>;

    /// Fetch the full history of one execution.
    async fn fetch_history(
        &self,
        workflow_id: &str,
        run_id: &str,
    ) -> Result<Vec<HistoryEvent>, CadenceError>;
}

/// Whether the shadower runs a single sweep or loops continuously.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShadowMode {
    /// One sweep over the matching executions, then stop.
    Once,
    /// Loop, re-sweeping until `max_executions` (if set) have been shadowed.
    Continuous,
}

/// Streams histories from a live domain and replays each to detect non-determinism
/// against current workflow code (Go's `WorkflowShadower`).
pub struct WorkflowShadower {
    source: Arc<dyn HistorySource>,
    query: String,
    replayer: WorkflowReplayer,
    mode: ShadowMode,
    /// Stop after shadowing this many executions (a safety bound for `Continuous`).
    max_executions: Option<usize>,
}

impl WorkflowShadower {
    pub fn new(
        source: Arc<dyn HistorySource>,
        query: impl Into<String>,
        replayer: WorkflowReplayer,
    ) -> Self {
        Self {
            source,
            query: query.into(),
            replayer,
            mode: ShadowMode::Once,
            max_executions: None,
        }
    }

    pub fn with_mode(mut self, mode: ShadowMode) -> Self {
        self.mode = mode;
        self
    }

    pub fn with_max_executions(mut self, max: usize) -> Self {
        self.max_executions = Some(max);
        self
    }

    /// Run the shadower: list matching executions, fetch and replay each history, and
    /// return a report per execution. In [`ShadowMode::Continuous`] it re-sweeps,
    /// skipping executions already shadowed, until `max_executions` reports have been
    /// collected or a sweep finds nothing new.
    pub async fn run(&self) -> Result<Vec<ReplayReport>, CadenceError> {
        let mut reports = Vec::new();
        let mut seen: std::collections::HashSet<(String, String)> =
            std::collections::HashSet::new();

        loop {
            let executions = self
                .source
                .list_executions(&self.query, self.max_executions)
                .await?;

            // Skip executions already shadowed in a previous sweep.
            let fresh: Vec<(String, String)> = executions
                .into_iter()
                .filter(|exec| !seen.contains(exec))
                .collect();
            if fresh.is_empty() {
                break;
            }

            for (workflow_id, run_id) in fresh {
                seen.insert((workflow_id.clone(), run_id.clone()));
                match self.source.fetch_history(&workflow_id, &run_id).await {
                    Ok(history) => {
                        reports.push(
                            self.replayer
                                .replay_history(workflow_id, run_id, history)
                                .await,
                        );
                    }
                    Err(e) => reports.push(ReplayReport {
                        workflow_id,
                        run_id,
                        workflow_type: String::new(),
                        outcome: Err(ReplayError::FetchFailed(e)),
                    }),
                }

                if let Some(max) = self.max_executions {
                    if reports.len() >= max {
                        return Ok(reports);
                    }
                }
            }

            if self.mode == ShadowMode::Once {
                break;
            }
        }

        Ok(reports)
    }
}

/// The workflow type from the first `WorkflowExecutionStarted` event.
fn workflow_type_of(events: &[HistoryEvent]) -> Option<String> {
    events.iter().find_map(|e| match &e.attributes {
        Some(EventAttributes::WorkflowExecutionStartedEventAttributes(a)) => {
            a.workflow_type.as_ref().map(|w| w.name.clone())
        }
        _ => None,
    })
}

/// The id of the last `DecisionTaskStarted` event, used as `started_event_id`.
fn last_decision_started_event_id(events: &[HistoryEvent]) -> i64 {
    events
        .iter()
        .filter(|e| e.event_type == EventType::DecisionTaskStarted)
        .map(|e| e.event_id)
        .max()
        .unwrap_or(0)
}

/// The tail of `events` after the last `DecisionTaskStarted` — the events the
/// final decision task produced. These are the only events the executor's
/// returned (final-task) decisions are responsible for reproducing; everything
/// earlier was pre-claimed and verified by the engine's replay pass. History is
/// in ascending `eventId` order, so the last `DecisionTaskStarted` by position
/// is also the last by id. With no `DecisionTaskStarted` at all, the whole slice
/// is returned (there is no boundary to trim to).
fn events_after_last_decision_started(events: &[HistoryEvent]) -> &[HistoryEvent] {
    match events
        .iter()
        .rposition(|e| e.event_type == EventType::DecisionTaskStarted)
    {
        Some(idx) => &events[idx + 1..],
        None => events,
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;

    use std::time::Duration;

    use crabdance_proto::shared::{
        ActivityTaskCompletedEventAttributes, ActivityTaskScheduledEventAttributes, ActivityType,
        DecisionTaskCompletedEventAttributes, DecisionTaskScheduledEventAttributes,
        DecisionTaskStartedEventAttributes, MarkerRecordedEventAttributes, TaskList, TaskListKind,
        TimerFiredEventAttributes, TimerStartedEventAttributes,
        WorkflowExecutionCompletedEventAttributes, WorkflowExecutionStartedEventAttributes,
    };

    use crabdance_core::ActivityOptions;

    use crate::registry::{Workflow, WorkflowRegistry};

    use super::*;

    /// A workflow that returns its input unchanged and completes immediately.
    #[derive(Clone)]
    struct NoopWorkflow;
    impl Workflow for NoopWorkflow {
        fn execute(
            &self,
            _ctx: crabdance_workflow::context::WorkflowContext,
            input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
        {
            Box::pin(async move { Ok(input.unwrap_or_default()) })
        }
    }

    fn started_event(workflow_type: &str) -> HistoryEvent {
        HistoryEvent {
            event_id: 1,
            event_type: EventType::WorkflowExecutionStarted,
            attributes: Some(EventAttributes::WorkflowExecutionStartedEventAttributes(
                Box::new(WorkflowExecutionStartedEventAttributes {
                    workflow_type: Some(WorkflowType {
                        name: workflow_type.to_string(),
                    }),
                    task_list: Some(TaskList {
                        name: "test-list".to_string(),
                        kind: TaskListKind::Normal,
                    }),
                    execution_start_to_close_timeout_seconds: 10,
                    task_start_to_close_timeout_seconds: 10,
                    identity: "id".to_string(),
                    ..Default::default()
                }),
            )),
            timestamp: 0,
            version: 0,
            task_id: 0,
        }
    }

    fn minimal_history(workflow_type: &str) -> Vec<HistoryEvent> {
        vec![
            started_event(workflow_type),
            HistoryEvent {
                event_id: 2,
                event_type: EventType::DecisionTaskScheduled,
                attributes: Some(EventAttributes::DecisionTaskScheduledEventAttributes(
                    Box::new(DecisionTaskScheduledEventAttributes {
                        task_list: Some(TaskList {
                            name: "test-list".to_string(),
                            kind: TaskListKind::Normal,
                        }),
                        start_to_close_timeout_seconds: 10,
                        ..Default::default()
                    }),
                )),
                timestamp: 0,
                version: 0,
                task_id: 0,
            },
            HistoryEvent {
                event_id: 3,
                event_type: EventType::DecisionTaskStarted,
                attributes: Some(EventAttributes::DecisionTaskStartedEventAttributes(
                    Box::new(DecisionTaskStartedEventAttributes {
                        scheduled_event_id: 2,
                        ..Default::default()
                    }),
                )),
                timestamp: 0,
                version: 0,
                task_id: 0,
            },
            // The recorded completion the trivial workflow's replay must reproduce.
            HistoryEvent {
                event_id: 4,
                event_type: EventType::WorkflowExecutionCompleted,
                attributes: Some(EventAttributes::WorkflowExecutionCompletedEventAttributes(
                    Box::new(
                        crabdance_proto::shared::WorkflowExecutionCompletedEventAttributes {
                            result: Some(vec![]),
                            decision_task_completed_event_id: 3,
                        },
                    ),
                )),
                timestamp: 0,
                version: 0,
                task_id: 0,
            },
        ]
    }

    fn replayer_with(workflow_type: &str) -> WorkflowReplayer {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow(workflow_type, Box::new(NoopWorkflow));
        WorkflowReplayer::new(registry)
    }

    fn event(event_id: i64, event_type: EventType, attributes: EventAttributes) -> HistoryEvent {
        HistoryEvent {
            event_id,
            event_type,
            attributes: Some(attributes),
            timestamp: event_id * 1_000_000,
            version: 0,
            task_id: 0,
        }
    }

    fn decision_scheduled(event_id: i64) -> HistoryEvent {
        event(
            event_id,
            EventType::DecisionTaskScheduled,
            EventAttributes::DecisionTaskScheduledEventAttributes(Box::new(
                DecisionTaskScheduledEventAttributes {
                    task_list: Some(TaskList {
                        name: "test-list".to_string(),
                        kind: TaskListKind::Normal,
                    }),
                    start_to_close_timeout_seconds: 10,
                    ..Default::default()
                },
            )),
        )
    }

    fn decision_started(event_id: i64, scheduled_event_id: i64) -> HistoryEvent {
        event(
            event_id,
            EventType::DecisionTaskStarted,
            EventAttributes::DecisionTaskStartedEventAttributes(Box::new(
                DecisionTaskStartedEventAttributes {
                    scheduled_event_id,
                    ..Default::default()
                },
            )),
        )
    }

    fn decision_completed(
        event_id: i64,
        scheduled_event_id: i64,
        started_event_id: i64,
    ) -> HistoryEvent {
        event(
            event_id,
            EventType::DecisionTaskCompleted,
            EventAttributes::DecisionTaskCompletedEventAttributes(Box::new(
                DecisionTaskCompletedEventAttributes {
                    scheduled_event_id,
                    started_event_id,
                    ..Default::default()
                },
            )),
        )
    }

    fn activity_scheduled(
        event_id: i64,
        activity_id: &str,
        activity_type: &str,
        decision_task_completed_event_id: i64,
    ) -> HistoryEvent {
        event(
            event_id,
            EventType::ActivityTaskScheduled,
            EventAttributes::ActivityTaskScheduledEventAttributes(Box::new(
                ActivityTaskScheduledEventAttributes {
                    activity_id: activity_id.to_string(),
                    activity_type: Some(ActivityType {
                        name: activity_type.to_string(),
                    }),
                    decision_task_completed_event_id,
                    ..Default::default()
                },
            )),
        )
    }

    fn activity_completed(event_id: i64, scheduled_event_id: i64, result: Vec<u8>) -> HistoryEvent {
        event(
            event_id,
            EventType::ActivityTaskCompleted,
            EventAttributes::ActivityTaskCompletedEventAttributes(Box::new(
                ActivityTaskCompletedEventAttributes {
                    result: Some(result),
                    scheduled_event_id,
                    started_event_id: scheduled_event_id,
                    ..Default::default()
                },
            )),
        )
    }

    fn timer_started(
        event_id: i64,
        timer_id: &str,
        decision_task_completed_event_id: i64,
    ) -> HistoryEvent {
        event(
            event_id,
            EventType::TimerStarted,
            EventAttributes::TimerStartedEventAttributes(Box::new(TimerStartedEventAttributes {
                timer_id: timer_id.to_string(),
                start_to_fire_timeout_seconds: 1,
                decision_task_completed_event_id,
            })),
        )
    }

    fn timer_fired(event_id: i64, timer_id: &str, started_event_id: i64) -> HistoryEvent {
        event(
            event_id,
            EventType::TimerFired,
            EventAttributes::TimerFiredEventAttributes(Box::new(TimerFiredEventAttributes {
                timer_id: timer_id.to_string(),
                started_event_id,
            })),
        )
    }

    fn version_marker(event_id: i64, decision_task_completed_event_id: i64) -> HistoryEvent {
        event(
            event_id,
            EventType::MarkerRecorded,
            EventAttributes::MarkerRecordedEventAttributes(Box::new(
                MarkerRecordedEventAttributes {
                    marker_name: "Version".to_string(),
                    decision_task_completed_event_id,
                    ..Default::default()
                },
            )),
        )
    }

    fn workflow_completed(
        event_id: i64,
        result: Vec<u8>,
        decision_task_completed_event_id: i64,
    ) -> HistoryEvent {
        event(
            event_id,
            EventType::WorkflowExecutionCompleted,
            EventAttributes::WorkflowExecutionCompletedEventAttributes(Box::new(
                WorkflowExecutionCompletedEventAttributes {
                    result: Some(result),
                    decision_task_completed_event_id,
                },
            )),
        )
    }

    /// A three-decision-task history: task 1 records a Version marker and
    /// schedules activity `0`, task 2 starts timer `1` after the activity
    /// completes, and task 3 completes the workflow once the timer fires. This is
    /// the shape that previously tripped the false positive (#128): every
    /// intermediate task emits an activity/timer/marker decision, none of which
    /// re-surface in the final task's pending decisions.
    fn activity_timer_marker_history(activity_type: &str) -> Vec<HistoryEvent> {
        vec![
            started_event("ActivityTimerWorkflow"),
            decision_scheduled(2),
            decision_started(3, 2),
            decision_completed(4, 2, 3),
            version_marker(5, 4),
            activity_scheduled(6, "0", activity_type, 4),
            activity_completed(7, 6, vec![9, 9]),
            decision_scheduled(8),
            decision_started(9, 8),
            decision_completed(10, 8, 9),
            timer_started(11, "1", 10),
            timer_fired(12, "1", 11),
            decision_scheduled(13),
            decision_started(14, 13),
            decision_completed(15, 13, 14),
            workflow_completed(16, vec![9, 9], 15),
        ]
    }

    /// Schedules activity `DoThing`, sleeps on a timer, then returns the
    /// activity's result — reproducing [`activity_timer_marker_history`] when
    /// replayed against a matching history.
    #[derive(Clone)]
    struct ActivityTimerWorkflow;
    impl Workflow for ActivityTimerWorkflow {
        fn execute(
            &self,
            ctx: crabdance_workflow::context::WorkflowContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
        {
            Box::pin(async move {
                let result = ctx
                    .execute_activity("DoThing", None, ActivityOptions::default())
                    .await?;
                ctx.sleep(Duration::from_secs(1)).await;
                Ok(result)
            })
        }
    }

    fn activity_timer_replayer() -> WorkflowReplayer {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("ActivityTimerWorkflow", Box::new(ActivityTimerWorkflow));
        WorkflowReplayer::new(registry)
    }

    #[tokio::test]
    async fn multi_task_activity_timer_marker_history_replays_clean() {
        // A deterministic multi-decision-task history whose intermediate tasks
        // scheduled an activity, a timer, and a version marker must NOT be
        // reported as non-deterministic (#128). The final task's only decision is
        // CompleteWorkflowExecution, which is matched against the events after the
        // last DecisionTaskStarted rather than the whole event stream.
        let replayer = activity_timer_replayer();
        let report = replayer
            .replay_history("wf", "run", activity_timer_marker_history("DoThing"))
            .await;
        assert!(report.is_deterministic(), "outcome: {:?}", report.outcome);
    }

    #[tokio::test]
    async fn intermediate_task_activity_divergence_is_reported() {
        // The recorded history scheduled a *different* activity type under the
        // same deterministic id than the current code produces. The divergence is
        // in an intermediate (replayed) task, so the executor's own claim-based
        // replay pass catches the attribute mismatch and surfaces it as a
        // non-determinism verdict naming the recorded activity.
        let replayer = activity_timer_replayer();
        let report = replayer
            .replay_history("wf", "run", activity_timer_marker_history("SomethingElse"))
            .await;
        let err = report
            .outcome
            .as_ref()
            .expect_err("a changed activity type must be caught as non-determinism");
        let details = match err {
            ReplayError::NonDeterministic(inner) => inner,
            other => panic!("expected NonDeterministic, got {other:?}"),
        };
        let history_event_text = details
            .history_event_text
            .as_deref()
            .expect("mismatch names the history event");
        assert!(
            history_event_text.contains("SomethingElse"),
            "error should name the recorded activity type, got: {history_event_text}"
        );
    }

    #[tokio::test]
    async fn final_task_completion_divergence_is_reported() {
        // Same recorded history, but the registered code now *fails* after the
        // timer instead of completing. The divergence is in the FINAL task, so it
        // is caught positionally against the events after the last
        // DecisionTaskStarted.
        #[derive(Clone)]
        struct FailingAfterTimerWorkflow;
        impl Workflow for FailingAfterTimerWorkflow {
            fn execute(
                &self,
                ctx: crabdance_workflow::context::WorkflowContext,
                _input: Option<Vec<u8>>,
            ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
            {
                Box::pin(async move {
                    let _ = ctx
                        .execute_activity("DoThing", None, ActivityOptions::default())
                        .await?;
                    ctx.sleep(Duration::from_secs(1)).await;
                    Err(crate::registry::WorkflowError::message("divergent failure"))
                })
            }
        }

        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("ActivityTimerWorkflow", Box::new(FailingAfterTimerWorkflow));
        let replayer = WorkflowReplayer::new(registry);

        let report = replayer
            .replay_history("wf", "run", activity_timer_marker_history("DoThing"))
            .await;
        let err = report
            .outcome
            .as_ref()
            .expect_err("failing code must diverge from the completed history");
        let details = match err {
            ReplayError::NonDeterministic(inner) => inner,
            other => panic!("expected NonDeterministic, got {other:?}"),
        };
        let decision_text = details
            .decision_text
            .as_deref()
            .expect("mismatch names the emitted decision");
        assert!(
            decision_text.contains("FailWorkflowExecution"),
            "error should name the divergent decision, got: {decision_text}"
        );
    }

    /// Signals an external workflow, then requests its cancellation — the two
    /// operations whose replay correlation is keyed by the `control` field.
    /// The context draws ids from the deterministic sequence, so the signal's
    /// control is `"0"` and the cancellation's is `"1"`.
    #[derive(Clone)]
    struct SignalThenCancelWorkflow;
    impl Workflow for SignalThenCancelWorkflow {
        fn execute(
            &self,
            ctx: crabdance_workflow::context::WorkflowContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
        {
            Box::pin(async move {
                ctx.signal_external_workflow("target-wf", None, "go", None)
                    .await
                    .map_err(|e| crate::registry::WorkflowError::message(e.to_string()))?;
                ctx.request_cancel_external_workflow("target-wf", None)
                    .await
                    .map_err(|e| crate::registry::WorkflowError::message(e.to_string()))?;
                Ok(vec![])
            })
        }
    }

    #[tokio::test]
    async fn cli_json_history_with_base64_control_replays_clean() {
        // A CLI-exported history carries `control` base64-encoded ("MA==" ==
        // b"0", "MQ==" == b"1" — the ids the workflow's deterministic sequence
        // generates), while re-execution keys its signal/cancel state machines
        // by the UTF-8 id. The loader must decode control at the JSON boundary
        // or the pre-initiated machines never match and replay spuriously
        // diverges (#146).
        let json = r#"[
            {"eventId":1,"eventType":"WorkflowExecutionStarted",
             "workflowExecutionStartedEventAttributes":{
                "workflowType":{"name":"SignalThenCancelWorkflow"},
                "taskList":{"name":"test-list"},
                "executionStartToCloseTimeoutSeconds":60,
                "taskStartToCloseTimeoutSeconds":10,
                "identity":"cli"}},
            {"eventId":2,"eventType":"DecisionTaskScheduled",
             "decisionTaskScheduledEventAttributes":{"taskList":{"name":"test-list"},"startToCloseTimeoutSeconds":10}},
            {"eventId":3,"eventType":"DecisionTaskStarted",
             "decisionTaskStartedEventAttributes":{"scheduledEventId":2}},
            {"eventId":4,"eventType":"DecisionTaskCompleted",
             "decisionTaskCompletedEventAttributes":{"scheduledEventId":2,"startedEventId":3}},
            {"eventId":5,"eventType":"SignalExternalWorkflowExecutionInitiated",
             "signalExternalWorkflowExecutionInitiatedEventAttributes":{
                "decisionTaskCompletedEventId":4,
                "workflowExecution":{"workflowId":"target-wf"},
                "signalName":"go","control":"MA=="}},
            {"eventId":6,"eventType":"ExternalWorkflowExecutionSignaled",
             "externalWorkflowExecutionSignaledEventAttributes":{
                "initiatedEventId":5,
                "workflowExecution":{"workflowId":"target-wf"},
                "control":"MA=="}},
            {"eventId":7,"eventType":"DecisionTaskScheduled",
             "decisionTaskScheduledEventAttributes":{"taskList":{"name":"test-list"},"startToCloseTimeoutSeconds":10}},
            {"eventId":8,"eventType":"DecisionTaskStarted",
             "decisionTaskStartedEventAttributes":{"scheduledEventId":7}},
            {"eventId":9,"eventType":"DecisionTaskCompleted",
             "decisionTaskCompletedEventAttributes":{"scheduledEventId":7,"startedEventId":8}},
            {"eventId":10,"eventType":"RequestCancelExternalWorkflowExecutionInitiated",
             "requestCancelExternalWorkflowExecutionInitiatedEventAttributes":{
                "decisionTaskCompletedEventId":9,
                "workflowExecution":{"workflowId":"target-wf"},
                "control":"MQ=="}},
            {"eventId":11,"eventType":"ExternalWorkflowExecutionCancelRequested",
             "externalWorkflowExecutionCancelRequestedEventAttributes":{
                "initiatedEventId":10,
                "workflowExecution":{"workflowId":"target-wf"}}},
            {"eventId":12,"eventType":"DecisionTaskScheduled",
             "decisionTaskScheduledEventAttributes":{"taskList":{"name":"test-list"},"startToCloseTimeoutSeconds":10}},
            {"eventId":13,"eventType":"DecisionTaskStarted",
             "decisionTaskStartedEventAttributes":{"scheduledEventId":12}},
            {"eventId":14,"eventType":"DecisionTaskCompleted",
             "decisionTaskCompletedEventAttributes":{"scheduledEventId":12,"startedEventId":13}},
            {"eventId":15,"eventType":"WorkflowExecutionCompleted",
             "workflowExecutionCompletedEventAttributes":{"result":"","decisionTaskCompletedEventId":14}}
        ]"#;

        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow(
            "SignalThenCancelWorkflow",
            Box::new(SignalThenCancelWorkflow),
        );
        let replayer = WorkflowReplayer::new(registry);

        let report = replayer
            .replay_from_json_string("wf", "run", json)
            .await
            .expect("CLI JSON history loads");
        assert!(report.is_deterministic(), "outcome: {:?}", report.outcome);
    }

    /// Signals an external workflow, then requests its cancellation, tolerating
    /// failure of both (the recorded history carries the *Failed* events), and
    /// completes cleanly.
    #[derive(Clone)]
    struct SignalCancelFailureTolerantWorkflow;
    impl Workflow for SignalCancelFailureTolerantWorkflow {
        fn execute(
            &self,
            ctx: crabdance_workflow::context::WorkflowContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
        {
            Box::pin(async move {
                let _ = ctx
                    .signal_external_workflow("target-wf", None, "go", None)
                    .await;
                let _ = ctx
                    .request_cancel_external_workflow("target-wf", None)
                    .await;
                Ok(vec![])
            })
        }
    }

    #[tokio::test]
    async fn cli_json_history_with_failed_signal_and_cancel_replays_clean() {
        // A CLI-exported history where both the external signal and the external
        // cancel request FAILED (SignalExternalWorkflowExecutionFailed /
        // RequestCancelExternalWorkflowExecutionFailed) — event types the loader
        // rejected outright before #155. Control is base64 as the CLI emits it
        // ("MA==" == b"0", "MQ==" == b"1", the deterministic-sequence ids).
        let json = r#"[
            {"eventId":1,"eventType":"WorkflowExecutionStarted",
             "workflowExecutionStartedEventAttributes":{
                "workflowType":{"name":"SignalCancelFailureTolerantWorkflow"},
                "taskList":{"name":"test-list"},
                "executionStartToCloseTimeoutSeconds":60,
                "taskStartToCloseTimeoutSeconds":10,
                "identity":"cli"}},
            {"eventId":2,"eventType":"DecisionTaskScheduled",
             "decisionTaskScheduledEventAttributes":{"taskList":{"name":"test-list"},"startToCloseTimeoutSeconds":10}},
            {"eventId":3,"eventType":"DecisionTaskStarted",
             "decisionTaskStartedEventAttributes":{"scheduledEventId":2}},
            {"eventId":4,"eventType":"DecisionTaskCompleted",
             "decisionTaskCompletedEventAttributes":{"scheduledEventId":2,"startedEventId":3}},
            {"eventId":5,"eventType":"SignalExternalWorkflowExecutionInitiated",
             "signalExternalWorkflowExecutionInitiatedEventAttributes":{
                "decisionTaskCompletedEventId":4,
                "workflowExecution":{"workflowId":"target-wf"},
                "signalName":"go","control":"MA=="}},
            {"eventId":6,"eventType":"SignalExternalWorkflowExecutionFailed",
             "signalExternalWorkflowExecutionFailedEventAttributes":{
                "cause":"UNKNOWN_EXTERNAL_WORKFLOW_EXECUTION",
                "decisionTaskCompletedEventId":4,
                "workflowExecution":{"workflowId":"target-wf"},
                "initiatedEventId":5,"control":"MA=="}},
            {"eventId":7,"eventType":"DecisionTaskScheduled",
             "decisionTaskScheduledEventAttributes":{"taskList":{"name":"test-list"},"startToCloseTimeoutSeconds":10}},
            {"eventId":8,"eventType":"DecisionTaskStarted",
             "decisionTaskStartedEventAttributes":{"scheduledEventId":7}},
            {"eventId":9,"eventType":"DecisionTaskCompleted",
             "decisionTaskCompletedEventAttributes":{"scheduledEventId":7,"startedEventId":8}},
            {"eventId":10,"eventType":"RequestCancelExternalWorkflowExecutionInitiated",
             "requestCancelExternalWorkflowExecutionInitiatedEventAttributes":{
                "decisionTaskCompletedEventId":9,
                "workflowExecution":{"workflowId":"target-wf"},
                "control":"MQ=="}},
            {"eventId":11,"eventType":"RequestCancelExternalWorkflowExecutionFailed",
             "requestCancelExternalWorkflowExecutionFailedEventAttributes":{
                "cause":"WORKFLOW_ALREADY_COMPLETED",
                "decisionTaskCompletedEventId":9,
                "workflowExecution":{"workflowId":"target-wf"},
                "initiatedEventId":10,"control":"MQ=="}},
            {"eventId":12,"eventType":"DecisionTaskScheduled",
             "decisionTaskScheduledEventAttributes":{"taskList":{"name":"test-list"},"startToCloseTimeoutSeconds":10}},
            {"eventId":13,"eventType":"DecisionTaskStarted",
             "decisionTaskStartedEventAttributes":{"scheduledEventId":12}},
            {"eventId":14,"eventType":"DecisionTaskCompleted",
             "decisionTaskCompletedEventAttributes":{"scheduledEventId":12,"startedEventId":13}},
            {"eventId":15,"eventType":"WorkflowExecutionCompleted",
             "workflowExecutionCompletedEventAttributes":{"result":"","decisionTaskCompletedEventId":14}}
        ]"#;

        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow(
            "SignalCancelFailureTolerantWorkflow",
            Box::new(SignalCancelFailureTolerantWorkflow),
        );
        let replayer = WorkflowReplayer::new(registry);

        let report = replayer
            .replay_from_json_string("wf", "run", json)
            .await
            .expect("CLI JSON history loads");
        assert!(report.is_deterministic(), "outcome: {:?}", report.outcome);
    }

    /// Starts a child workflow whose recorded start FAILED (the child id was
    /// already running) and completes cleanly on the failure.
    #[derive(Clone)]
    struct ChildStartFailedWorkflow;
    impl Workflow for ChildStartFailedWorkflow {
        fn execute(
            &self,
            ctx: crabdance_workflow::context::WorkflowContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
        {
            Box::pin(async move {
                let result = ctx
                    .execute_child_workflow(
                        "ChildFlow",
                        None,
                        crabdance_core::ChildWorkflowOptions {
                            workflow_id: "child-1".to_string(),
                            ..Default::default()
                        },
                    )
                    .await;
                match result {
                    Ok(_) => Err(crate::registry::WorkflowError::message(
                        "expected the child start to fail",
                    )),
                    Err(_) => Ok(vec![]),
                }
            })
        }
    }

    #[tokio::test]
    async fn cli_json_history_with_start_child_failed_replays_clean() {
        // A CLI-exported history where the child workflow could not be started
        // (StartChildWorkflowExecutionFailed, WORKFLOW_ALREADY_RUNNING) — an
        // event type the loader rejected outright before #155. The failure must
        // resolve the child future as an error so the recorded completion
        // replays clean.
        let json = r#"[
            {"eventId":1,"eventType":"WorkflowExecutionStarted",
             "workflowExecutionStartedEventAttributes":{
                "workflowType":{"name":"ChildStartFailedWorkflow"},
                "taskList":{"name":"test-list"},
                "executionStartToCloseTimeoutSeconds":60,
                "taskStartToCloseTimeoutSeconds":10,
                "identity":"cli"}},
            {"eventId":2,"eventType":"DecisionTaskScheduled",
             "decisionTaskScheduledEventAttributes":{"taskList":{"name":"test-list"},"startToCloseTimeoutSeconds":10}},
            {"eventId":3,"eventType":"DecisionTaskStarted",
             "decisionTaskStartedEventAttributes":{"scheduledEventId":2}},
            {"eventId":4,"eventType":"DecisionTaskCompleted",
             "decisionTaskCompletedEventAttributes":{"scheduledEventId":2,"startedEventId":3}},
            {"eventId":5,"eventType":"StartChildWorkflowExecutionInitiated",
             "startChildWorkflowExecutionInitiatedEventAttributes":{
                "domain":"d","workflowId":"child-1","workflowType":{"name":"ChildFlow"},
                "taskList":{"name":"test-list"},"decisionTaskCompletedEventId":4}},
            {"eventId":6,"eventType":"StartChildWorkflowExecutionFailed",
             "startChildWorkflowExecutionFailedEventAttributes":{
                "domain":"d","workflowId":"child-1","workflowType":{"name":"ChildFlow"},
                "cause":"WORKFLOW_ALREADY_RUNNING",
                "initiatedEventId":5,"decisionTaskCompletedEventId":4}},
            {"eventId":7,"eventType":"DecisionTaskScheduled",
             "decisionTaskScheduledEventAttributes":{"taskList":{"name":"test-list"},"startToCloseTimeoutSeconds":10}},
            {"eventId":8,"eventType":"DecisionTaskStarted",
             "decisionTaskStartedEventAttributes":{"scheduledEventId":7}},
            {"eventId":9,"eventType":"DecisionTaskCompleted",
             "decisionTaskCompletedEventAttributes":{"scheduledEventId":7,"startedEventId":8}},
            {"eventId":10,"eventType":"WorkflowExecutionCompleted",
             "workflowExecutionCompletedEventAttributes":{"result":"","decisionTaskCompletedEventId":9}}
        ]"#;

        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow(
            "ChildStartFailedWorkflow",
            Box::new(ChildStartFailedWorkflow),
        );
        let replayer = WorkflowReplayer::new(registry);

        let report = replayer
            .replay_from_json_string("wf", "run", json)
            .await
            .expect("CLI JSON history loads");
        assert!(report.is_deterministic(), "outcome: {:?}", report.outcome);
    }

    /// Records the domain from `workflow_info()` into a shared slot so a test can
    /// assert what the workflow saw during replay. Completes with an empty result
    /// so `minimal_history` still replays deterministically.
    #[derive(Clone)]
    struct DomainCapturingWorkflow {
        seen_domain: Arc<std::sync::Mutex<Option<String>>>,
    }
    impl Workflow for DomainCapturingWorkflow {
        fn execute(
            &self,
            ctx: crabdance_workflow::context::WorkflowContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
        {
            let slot = self.seen_domain.clone();
            Box::pin(async move {
                *slot.lock().unwrap() = Some(ctx.workflow_info().domain.clone());
                Ok(vec![])
            })
        }
    }

    #[tokio::test]
    async fn replays_under_go_replay_domain() {
        let seen_domain = Arc::new(std::sync::Mutex::new(None));
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow(
            "DomainCapturing",
            Box::new(DomainCapturingWorkflow {
                seen_domain: seen_domain.clone(),
            }),
        );
        let replayer = WorkflowReplayer::new(registry);

        let report = replayer
            .replay_history("wf", "run", minimal_history("DomainCapturing"))
            .await;
        assert!(report.is_deterministic(), "outcome: {:?}", report.outcome);
        assert_eq!(
            seen_domain.lock().unwrap().as_deref(),
            Some(REPLAY_DOMAIN_NAME)
        );
        assert_eq!(seen_domain.lock().unwrap().as_deref(), Some("ReplayDomain"));
    }

    /// Records the task list from `workflow_info()` into a shared slot so a test
    /// can assert what the workflow saw during replay. Completes with an empty
    /// result so `minimal_history` still replays deterministically.
    #[derive(Clone)]
    struct TaskListCapturingWorkflow {
        seen_task_list: Arc<std::sync::Mutex<Option<String>>>,
    }
    impl Workflow for TaskListCapturingWorkflow {
        fn execute(
            &self,
            ctx: crabdance_workflow::context::WorkflowContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
        {
            let slot = self.seen_task_list.clone();
            Box::pin(async move {
                *slot.lock().unwrap() = Some(ctx.workflow_info().task_list.clone());
                Ok(vec![])
            })
        }
    }

    #[tokio::test]
    async fn replays_under_go_replay_task_list() {
        let seen_task_list = Arc::new(std::sync::Mutex::new(None));
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow(
            "TaskListCapturing",
            Box::new(TaskListCapturingWorkflow {
                seen_task_list: seen_task_list.clone(),
            }),
        );
        let replayer = WorkflowReplayer::new(registry);

        let report = replayer
            .replay_history("wf", "run", minimal_history("TaskListCapturing"))
            .await;
        assert!(report.is_deterministic(), "outcome: {:?}", report.outcome);
        assert_eq!(
            seen_task_list.lock().unwrap().as_deref(),
            Some(REPLAY_TASK_LIST_NAME)
        );
        assert_eq!(
            seen_task_list.lock().unwrap().as_deref(),
            Some("ReplayTaskList")
        );
    }

    #[tokio::test]
    async fn strict_mode_flags_result_drift_the_default_mode_tolerates() {
        // The recorded completion result differs from what the workflow now
        // returns. Non-strict verification (the default, matching Go's
        // matchReplayWithHistory) only checks the decision/event types, so the
        // replay is deterministic; strict mode also compares the result bytes
        // (Go's isDecisionMatchEvent strictMode) and flags the drift.
        let mut history = minimal_history("Noop");
        if let Some(EventAttributes::WorkflowExecutionCompletedEventAttributes(attrs)) =
            &mut history.last_mut().unwrap().attributes
        {
            attrs.result = Some(vec![9, 9, 9]);
        }

        let report = replayer_with("Noop")
            .replay_history("wf", "run", history.clone())
            .await;
        assert!(report.is_deterministic(), "outcome: {:?}", report.outcome);

        let report = replayer_with("Noop")
            .with_strict_mode(true)
            .replay_history("wf", "run", history)
            .await;
        assert!(
            matches!(report.outcome, Err(ReplayError::NonDeterministic(_))),
            "outcome: {:?}",
            report.outcome
        );
    }

    #[tokio::test]
    async fn reports_missing_started_event() {
        let replayer = replayer_with("Noop");
        let report = replayer.replay_history("wf", "run", vec![]).await;
        assert!(matches!(report.outcome, Err(ReplayError::NoWorkflowType)));
    }

    #[tokio::test]
    async fn reports_non_empty_history_without_started_event() {
        // A non-empty history that carries no WorkflowExecutionStarted event has
        // no workflow type to resolve, so replay fails cleanly with a typed
        // error rather than panicking or misreplaying (issue #176: a history
        // missing WorkflowExecutionStarted must produce a clean typed error).
        let replayer = replayer_with("Noop");
        let history = vec![
            decision_scheduled(2),
            decision_started(3, 2),
            decision_completed(4, 2, 3),
        ];
        let report = replayer.replay_history("wf", "run", history).await;
        assert!(
            matches!(report.outcome, Err(ReplayError::NoWorkflowType)),
            "outcome: {:?}",
            report.outcome
        );
    }

    #[tokio::test]
    async fn replays_registered_workflow_with_correct_metadata() {
        let replayer = replayer_with("Noop");
        let report = replayer
            .replay_history("wf-1", "run-1", minimal_history("Noop"))
            .await;
        assert_eq!(report.workflow_id, "wf-1");
        assert_eq!(report.run_id, "run-1");
        assert_eq!(report.workflow_type, "Noop");
        // A trivial workflow that immediately completes replays deterministically.
        assert!(report.is_deterministic(), "outcome: {:?}", report.outcome);
    }

    #[tokio::test]
    async fn batch_replays_in_order() {
        let replayer = replayer_with("Noop");
        let reports = replayer
            .replay_histories(vec![
                ("a".to_string(), "ra".to_string(), minimal_history("Noop")),
                ("b".to_string(), "rb".to_string(), minimal_history("Noop")),
            ])
            .await;
        assert_eq!(reports.len(), 2);
        assert_eq!(reports[0].workflow_id, "a");
        assert_eq!(reports[1].workflow_id, "b");
    }

    struct MockSource {
        executions: Vec<(String, String)>,
        histories: std::collections::HashMap<String, Vec<HistoryEvent>>,
    }

    #[async_trait]
    impl HistorySource for MockSource {
        async fn list_executions(
            &self,
            _query: &str,
            limit: Option<usize>,
        ) -> Result<Vec<(String, String)>, CadenceError> {
            let mut execs = self.executions.clone();
            if let Some(n) = limit {
                execs.truncate(n);
            }
            Ok(execs)
        }
        async fn fetch_history(
            &self,
            workflow_id: &str,
            _run_id: &str,
        ) -> Result<Vec<HistoryEvent>, CadenceError> {
            self.histories
                .get(workflow_id)
                .cloned()
                .ok_or_else(|| CadenceError::Other(format!("no history for {workflow_id}")))
        }
    }

    #[tokio::test]
    async fn shadower_replays_each_listed_execution() {
        let mut histories = std::collections::HashMap::new();
        histories.insert("wf-1".to_string(), minimal_history("Noop"));
        histories.insert("wf-2".to_string(), minimal_history("Noop"));
        let source = Arc::new(MockSource {
            executions: vec![
                ("wf-1".to_string(), "r1".to_string()),
                ("wf-2".to_string(), "r2".to_string()),
            ],
            histories,
        });

        let shadower = WorkflowShadower::new(source, "WorkflowType='Noop'", replayer_with("Noop"));
        let reports = shadower.run().await.unwrap();

        assert_eq!(reports.len(), 2);
        assert!(reports.iter().all(|r| r.is_deterministic()));
        assert_eq!(reports[0].workflow_id, "wf-1");
    }

    #[tokio::test]
    async fn shadower_reports_fetch_failure() {
        let source = Arc::new(MockSource {
            executions: vec![("missing".to_string(), "r".to_string())],
            histories: std::collections::HashMap::new(),
        });
        let shadower = WorkflowShadower::new(source, "q", replayer_with("Noop"));
        let reports = shadower.run().await.unwrap();
        assert_eq!(reports.len(), 1);
        assert!(matches!(
            reports[0].outcome,
            Err(ReplayError::FetchFailed(_))
        ));
    }
}
