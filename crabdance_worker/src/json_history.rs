//! Loading workflow history from the Cadence CLI's JSON format.
//!
//! The standard debugging loop is to download a workflow's history with
//! `cadence workflow show --output json` and replay it locally. That command
//! emits the Thrift-JSON history representation: a JSON array of event objects
//! (some tools wrap it in `{"events": [...]}`), each carrying `eventId`,
//! `eventType` as the STRING enum name (e.g. `"WorkflowExecutionStarted"`), and
//! a single per-type attribute object with lowerCamelCase field names
//! (`workflowExecutionStartedEventAttributes`). Byte payloads (`input`,
//! `result`, `details`, ...) are base64-encoded strings.
//!
//! This module mirrors Go's `extractHistoryFromReader`
//! (`internal/workflow_replayer.go`): it deserializes that CLI JSON into the
//! crate's [`HistoryEvent`] model, honoring an optional last-event-ID cutoff, so
//! the existing production-executor replayer can consume it unchanged. Unknown or
//! unsupported event types are rejected with an error naming the type rather than
//! being silently skipped, matching Go (whose Thrift enum decode fails on an
//! unrecognized `eventType`).

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde::Deserialize;

use crabdance_proto::shared::{
    ActivityTaskCompletedEventAttributes, ActivityTaskFailedEventAttributes,
    ActivityTaskScheduledEventAttributes, ActivityTaskStartedEventAttributes, ActivityType,
    DecisionTaskCompletedEventAttributes, DecisionTaskScheduledEventAttributes,
    DecisionTaskStartedEventAttributes, EventAttributes, EventType, Header, HistoryEvent,
    MarkerRecordedEventAttributes, TaskList, TaskListKind, TimerFiredEventAttributes,
    TimerStartedEventAttributes, WorkflowExecutionCompletedEventAttributes,
    WorkflowExecutionContinuedAsNewEventAttributes, WorkflowExecutionFailedEventAttributes,
    WorkflowExecutionSignaledEventAttributes, WorkflowExecutionStartedEventAttributes,
    WorkflowType,
};

/// Why loading a CLI JSON history failed. Distinct from a replay
/// nondeterminism verdict: these are all "the input could not be turned into a
/// history at all" failures, surfaced before any workflow code runs.
#[derive(Debug, thiserror::Error)]
pub enum JsonHistoryError {
    /// The file could not be read.
    #[error("could not open file {path:?}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    /// The bytes were not valid JSON in the expected history shape.
    #[error("invalid json contents: {0}")]
    Json(#[source] serde_json::Error),
    /// An event carried an `eventType` this loader does not understand.
    #[error("unsupported history event type {event_type:?} at eventId {event_id}")]
    UnsupportedEventType { event_type: String, event_id: i64 },
    /// A base64 byte payload could not be decoded.
    #[error("invalid base64 payload in field {field:?} at eventId {event_id}: {source}")]
    Base64 {
        field: &'static str,
        event_id: i64,
        #[source]
        source: base64::DecodeError,
    },
}

/// Parse a CLI-format JSON history and honor an optional last-event-ID cutoff.
///
/// Mirrors Go's `extractHistoryFromReader`: when `last_event_id <= 0` the full
/// history is returned; otherwise events are kept up to and including the event
/// whose `eventId` equals `last_event_id` (a bug-reproduction cutoff). If no
/// event matches the cutoff, the whole history is kept, matching Go.
pub fn extract_history_from_json(
    json: &str,
    last_event_id: i64,
) -> Result<Vec<HistoryEvent>, JsonHistoryError> {
    let raw = parse_raw_events(json)?;

    let mut events = Vec::with_capacity(raw.len());
    for raw_event in raw {
        let event = raw_event.into_history_event()?;
        let reached_cutoff = last_event_id > 0 && event.event_id == last_event_id;
        events.push(event);
        if reached_cutoff {
            break;
        }
    }
    Ok(events)
}

/// Read a CLI-format JSON history file, honoring an optional cutoff.
pub fn extract_history_from_file(
    path: &str,
    last_event_id: i64,
) -> Result<Vec<HistoryEvent>, JsonHistoryError> {
    let json = std::fs::read_to_string(path).map_err(|source| JsonHistoryError::Io {
        path: path.to_string(),
        source,
    })?;
    extract_history_from_json(&json, last_event_id)
}

/// An `{"events": [...]}` wrapper some tools emit around the event array.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EventsWrapper {
    #[serde(default)]
    events: Vec<RawEvent>,
}

/// Parse the top-level history document: either a bare array of events (the
/// shape Go reads and the raw CLI output) or an `{"events": [...]}` wrapper.
fn parse_raw_events(json: &str) -> Result<Vec<RawEvent>, JsonHistoryError> {
    // Prefer the bare-array form (matches Go); fall back to the wrapper.
    match serde_json::from_str::<Vec<RawEvent>>(json) {
        Ok(events) => Ok(events),
        Err(array_err) => match serde_json::from_str::<EventsWrapper>(json) {
            Ok(wrapper) => Ok(wrapper.events),
            // Report the array error: it is the primary, Go-compatible shape.
            Err(_) => Err(JsonHistoryError::Json(array_err)),
        },
    }
}

/// One CLI JSON event: the common envelope plus every per-type attribute object
/// as an optional field. Exactly one attribute field is populated per event.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawEvent {
    #[serde(default)]
    event_id: i64,
    #[serde(default)]
    timestamp: i64,
    event_type: String,
    #[serde(default)]
    version: i64,
    #[serde(default)]
    task_id: i64,

    #[serde(default)]
    workflow_execution_started_event_attributes: Option<RawWorkflowStarted>,
    #[serde(default)]
    workflow_execution_completed_event_attributes: Option<RawWorkflowCompleted>,
    #[serde(default)]
    workflow_execution_failed_event_attributes: Option<RawWorkflowFailed>,
    #[serde(default)]
    workflow_execution_continued_as_new_event_attributes: Option<RawContinuedAsNew>,
    #[serde(default)]
    workflow_execution_signaled_event_attributes: Option<RawWorkflowSignaled>,
    #[serde(default)]
    decision_task_scheduled_event_attributes: Option<RawDecisionScheduled>,
    #[serde(default)]
    decision_task_started_event_attributes: Option<RawDecisionStarted>,
    #[serde(default)]
    decision_task_completed_event_attributes: Option<RawDecisionCompleted>,
    #[serde(default)]
    activity_task_scheduled_event_attributes: Option<RawActivityScheduled>,
    #[serde(default)]
    activity_task_started_event_attributes: Option<RawActivityStarted>,
    #[serde(default)]
    activity_task_completed_event_attributes: Option<RawActivityCompleted>,
    #[serde(default)]
    activity_task_failed_event_attributes: Option<RawActivityFailed>,
    #[serde(default)]
    timer_started_event_attributes: Option<RawTimerStarted>,
    #[serde(default)]
    timer_fired_event_attributes: Option<RawTimerFired>,
    #[serde(default)]
    marker_recorded_event_attributes: Option<RawMarkerRecorded>,
}

impl RawEvent {
    fn into_history_event(self) -> Result<HistoryEvent, JsonHistoryError> {
        let event_id = self.event_id;
        let (event_type, attributes) = self.classify()?;
        Ok(HistoryEvent {
            event_id,
            timestamp: self.timestamp,
            event_type,
            version: self.version,
            task_id: self.task_id,
            attributes,
        })
    }

    /// Map the string `eventType` to the internal enum and convert the matching
    /// attribute object. An unrecognized type is an error naming the type.
    fn classify(&self) -> Result<(EventType, Option<EventAttributes>), JsonHistoryError> {
        let id = self.event_id;
        let attrs = match self.event_type.as_str() {
            "WorkflowExecutionStarted" => (
                EventType::WorkflowExecutionStarted,
                convert_opt(&self.workflow_execution_started_event_attributes, |a| {
                    a.convert(id).map(|c| {
                        EventAttributes::WorkflowExecutionStartedEventAttributes(Box::new(c))
                    })
                })?,
            ),
            "WorkflowExecutionCompleted" => (
                EventType::WorkflowExecutionCompleted,
                convert_opt(&self.workflow_execution_completed_event_attributes, |a| {
                    a.convert(id).map(|c| {
                        EventAttributes::WorkflowExecutionCompletedEventAttributes(Box::new(c))
                    })
                })?,
            ),
            "WorkflowExecutionFailed" => (
                EventType::WorkflowExecutionFailed,
                convert_opt(&self.workflow_execution_failed_event_attributes, |a| {
                    a.convert(id).map(|c| {
                        EventAttributes::WorkflowExecutionFailedEventAttributes(Box::new(c))
                    })
                })?,
            ),
            "WorkflowExecutionContinuedAsNew" => (
                EventType::WorkflowExecutionContinuedAsNew,
                convert_opt(
                    &self.workflow_execution_continued_as_new_event_attributes,
                    |a| {
                        Ok(
                            EventAttributes::WorkflowExecutionContinuedAsNewEventAttributes(
                                Box::new(a.convert()),
                            ),
                        )
                    },
                )?,
            ),
            "WorkflowExecutionSignaled" => (
                EventType::WorkflowExecutionSignaled,
                convert_opt(&self.workflow_execution_signaled_event_attributes, |a| {
                    a.convert(id).map(|c| {
                        EventAttributes::WorkflowExecutionSignaledEventAttributes(Box::new(c))
                    })
                })?,
            ),
            "DecisionTaskScheduled" => (
                EventType::DecisionTaskScheduled,
                convert_opt(&self.decision_task_scheduled_event_attributes, |a| {
                    Ok(EventAttributes::DecisionTaskScheduledEventAttributes(
                        Box::new(a.convert()),
                    ))
                })?,
            ),
            "DecisionTaskStarted" => (
                EventType::DecisionTaskStarted,
                convert_opt(&self.decision_task_started_event_attributes, |a| {
                    Ok(EventAttributes::DecisionTaskStartedEventAttributes(
                        Box::new(a.convert()),
                    ))
                })?,
            ),
            "DecisionTaskCompleted" => (
                EventType::DecisionTaskCompleted,
                convert_opt(&self.decision_task_completed_event_attributes, |a| {
                    Ok(EventAttributes::DecisionTaskCompletedEventAttributes(
                        Box::new(a.convert()),
                    ))
                })?,
            ),
            "ActivityTaskScheduled" => (
                EventType::ActivityTaskScheduled,
                convert_opt(&self.activity_task_scheduled_event_attributes, |a| {
                    a.convert(id)
                        .map(|c| EventAttributes::ActivityTaskScheduledEventAttributes(Box::new(c)))
                })?,
            ),
            "ActivityTaskStarted" => (
                EventType::ActivityTaskStarted,
                convert_opt(&self.activity_task_started_event_attributes, |a| {
                    a.convert(id)
                        .map(|c| EventAttributes::ActivityTaskStartedEventAttributes(Box::new(c)))
                })?,
            ),
            "ActivityTaskCompleted" => (
                EventType::ActivityTaskCompleted,
                convert_opt(&self.activity_task_completed_event_attributes, |a| {
                    a.convert(id)
                        .map(|c| EventAttributes::ActivityTaskCompletedEventAttributes(Box::new(c)))
                })?,
            ),
            "ActivityTaskFailed" => (
                EventType::ActivityTaskFailed,
                convert_opt(&self.activity_task_failed_event_attributes, |a| {
                    a.convert(id)
                        .map(|c| EventAttributes::ActivityTaskFailedEventAttributes(Box::new(c)))
                })?,
            ),
            "TimerStarted" => (
                EventType::TimerStarted,
                convert_opt(&self.timer_started_event_attributes, |a| {
                    Ok(EventAttributes::TimerStartedEventAttributes(Box::new(
                        a.convert(),
                    )))
                })?,
            ),
            "TimerFired" => (
                EventType::TimerFired,
                convert_opt(&self.timer_fired_event_attributes, |a| {
                    Ok(EventAttributes::TimerFiredEventAttributes(Box::new(
                        a.convert(),
                    )))
                })?,
            ),
            "MarkerRecorded" => (
                EventType::MarkerRecorded,
                convert_opt(&self.marker_recorded_event_attributes, |a| {
                    a.convert(id)
                        .map(|c| EventAttributes::MarkerRecordedEventAttributes(Box::new(c)))
                })?,
            ),
            other => {
                return Err(JsonHistoryError::UnsupportedEventType {
                    event_type: other.to_string(),
                    event_id: id,
                });
            }
        };
        Ok(attrs)
    }
}

/// Run `convert` over an optional attribute object, yielding `None` when the
/// attribute object was absent (an event may legitimately carry no attributes).
fn convert_opt<T, F>(
    attr: &Option<T>,
    convert: F,
) -> Result<Option<EventAttributes>, JsonHistoryError>
where
    F: FnOnce(&T) -> Result<EventAttributes, JsonHistoryError>,
{
    match attr {
        Some(a) => Ok(Some(convert(a)?)),
        None => Ok(None),
    }
}

/// Decode a required base64 byte payload.
fn decode_b64(
    field: &'static str,
    event_id: i64,
    value: &str,
) -> Result<Vec<u8>, JsonHistoryError> {
    BASE64
        .decode(value)
        .map_err(|source| JsonHistoryError::Base64 {
            field,
            event_id,
            source,
        })
}

/// Decode an optional base64 byte payload (absent -> `None`).
fn decode_b64_opt(
    field: &'static str,
    event_id: i64,
    value: &Option<String>,
) -> Result<Option<Vec<u8>>, JsonHistoryError> {
    match value {
        Some(v) => Ok(Some(decode_b64(field, event_id, v)?)),
        None => Ok(None),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawWorkflowType {
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawActivityType {
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTaskList {
    #[serde(default)]
    name: String,
}

impl RawTaskList {
    fn convert(&self) -> TaskList {
        TaskList {
            name: self.name.clone(),
            kind: TaskListKind::Normal,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawHeader {
    #[serde(default)]
    fields: std::collections::HashMap<String, String>,
}

impl RawHeader {
    fn convert(&self, event_id: i64) -> Result<Option<Header>, JsonHistoryError> {
        if self.fields.is_empty() {
            return Ok(None);
        }
        let mut fields = std::collections::HashMap::with_capacity(self.fields.len());
        for (k, v) in &self.fields {
            fields.insert(k.clone(), decode_b64("header.fields", event_id, v)?);
        }
        Ok(Some(Header { fields }))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawWorkflowStarted {
    #[serde(default)]
    workflow_type: Option<RawWorkflowType>,
    #[serde(default)]
    task_list: Option<RawTaskList>,
    #[serde(default)]
    input: Option<String>,
    #[serde(default)]
    execution_start_to_close_timeout_seconds: i32,
    #[serde(default)]
    task_start_to_close_timeout_seconds: i32,
    #[serde(default)]
    identity: String,
    #[serde(default)]
    attempt: i32,
    #[serde(default)]
    original_execution_run_id: Option<String>,
    #[serde(default)]
    first_execution_run_id: Option<String>,
    #[serde(default)]
    cron_schedule: Option<String>,
    #[serde(default)]
    first_decision_task_backoff_seconds: i32,
}

impl RawWorkflowStarted {
    fn convert(
        &self,
        event_id: i64,
    ) -> Result<WorkflowExecutionStartedEventAttributes, JsonHistoryError> {
        Ok(WorkflowExecutionStartedEventAttributes {
            workflow_type: self.workflow_type.as_ref().map(|w| WorkflowType {
                name: w.name.clone(),
            }),
            parent_workflow_execution: None,
            task_list: self.task_list.as_ref().map(|t| t.convert()),
            input: decode_b64_opt("input", event_id, &self.input)?.unwrap_or_default(),
            execution_start_to_close_timeout_seconds: self.execution_start_to_close_timeout_seconds,
            task_start_to_close_timeout_seconds: self.task_start_to_close_timeout_seconds,
            identity: self.identity.clone(),
            continued_execution_run_id: None,
            initiator: None,
            continued_failure_details: None,
            last_completion_result: None,
            parent_workflow_domain: None,
            original_execution_run_id: self.original_execution_run_id.clone(),
            first_execution_run_id: self.first_execution_run_id.clone(),
            retry_policy: None,
            attempt: self.attempt,
            expiration_timestamp: None,
            cron_schedule: self.cron_schedule.clone(),
            first_decision_task_backoff_seconds: self.first_decision_task_backoff_seconds,
            memo: None,
            search_attributes: None,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawWorkflowCompleted {
    #[serde(default)]
    result: Option<String>,
    #[serde(default)]
    decision_task_completed_event_id: i64,
}

impl RawWorkflowCompleted {
    fn convert(
        &self,
        event_id: i64,
    ) -> Result<WorkflowExecutionCompletedEventAttributes, JsonHistoryError> {
        Ok(WorkflowExecutionCompletedEventAttributes {
            result: decode_b64_opt("result", event_id, &self.result)?,
            decision_task_completed_event_id: self.decision_task_completed_event_id,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawWorkflowFailed {
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    details: Option<String>,
    #[serde(default)]
    decision_task_completed_event_id: i64,
}

impl RawWorkflowFailed {
    fn convert(
        &self,
        event_id: i64,
    ) -> Result<WorkflowExecutionFailedEventAttributes, JsonHistoryError> {
        Ok(WorkflowExecutionFailedEventAttributes {
            reason: self.reason.clone(),
            details: decode_b64_opt("details", event_id, &self.details)?,
            decision_task_completed_event_id: self.decision_task_completed_event_id,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawContinuedAsNew {
    #[serde(default)]
    new_execution_run_id: String,
}

impl RawContinuedAsNew {
    fn convert(&self) -> WorkflowExecutionContinuedAsNewEventAttributes {
        WorkflowExecutionContinuedAsNewEventAttributes {
            new_execution_run_id: self.new_execution_run_id.clone(),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawWorkflowSignaled {
    #[serde(default)]
    signal_name: String,
    #[serde(default)]
    input: Option<String>,
    #[serde(default)]
    identity: String,
}

impl RawWorkflowSignaled {
    fn convert(
        &self,
        event_id: i64,
    ) -> Result<WorkflowExecutionSignaledEventAttributes, JsonHistoryError> {
        Ok(WorkflowExecutionSignaledEventAttributes {
            signal_name: self.signal_name.clone(),
            input: decode_b64_opt("input", event_id, &self.input)?,
            identity: self.identity.clone(),
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawDecisionScheduled {
    #[serde(default)]
    task_list: Option<RawTaskList>,
    #[serde(default)]
    start_to_close_timeout_seconds: i32,
    #[serde(default)]
    attempt: i32,
}

impl RawDecisionScheduled {
    fn convert(&self) -> DecisionTaskScheduledEventAttributes {
        DecisionTaskScheduledEventAttributes {
            task_list: self.task_list.as_ref().map(|t| t.convert()),
            start_to_close_timeout_seconds: self.start_to_close_timeout_seconds,
            attempt: self.attempt,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawDecisionStarted {
    #[serde(default)]
    scheduled_event_id: i64,
    #[serde(default)]
    identity: String,
    #[serde(default)]
    request_id: String,
}

impl RawDecisionStarted {
    fn convert(&self) -> DecisionTaskStartedEventAttributes {
        DecisionTaskStartedEventAttributes {
            scheduled_event_id: self.scheduled_event_id,
            identity: self.identity.clone(),
            request_id: self.request_id.clone(),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawDecisionCompleted {
    #[serde(default)]
    scheduled_event_id: i64,
    #[serde(default)]
    started_event_id: i64,
    #[serde(default)]
    identity: String,
    #[serde(default)]
    binary_checksum: String,
}

impl RawDecisionCompleted {
    fn convert(&self) -> DecisionTaskCompletedEventAttributes {
        DecisionTaskCompletedEventAttributes {
            scheduled_event_id: self.scheduled_event_id,
            started_event_id: self.started_event_id,
            identity: self.identity.clone(),
            binary_checksum: self.binary_checksum.clone(),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawActivityScheduled {
    #[serde(default)]
    activity_id: String,
    #[serde(default)]
    activity_type: Option<RawActivityType>,
    #[serde(default)]
    task_list: Option<RawTaskList>,
    #[serde(default)]
    input: Option<String>,
    #[serde(default)]
    schedule_to_close_timeout_seconds: Option<i32>,
    #[serde(default)]
    schedule_to_start_timeout_seconds: Option<i32>,
    #[serde(default)]
    start_to_close_timeout_seconds: Option<i32>,
    #[serde(default)]
    heartbeat_timeout_seconds: Option<i32>,
    #[serde(default)]
    decision_task_completed_event_id: i64,
}

impl RawActivityScheduled {
    fn convert(
        &self,
        event_id: i64,
    ) -> Result<ActivityTaskScheduledEventAttributes, JsonHistoryError> {
        Ok(ActivityTaskScheduledEventAttributes {
            activity_id: self.activity_id.clone(),
            activity_type: self.activity_type.as_ref().map(|a| ActivityType {
                name: a.name.clone(),
            }),
            task_list: self.task_list.as_ref().map(|t| t.convert()),
            input: decode_b64_opt("input", event_id, &self.input)?,
            schedule_to_close_timeout_seconds: self.schedule_to_close_timeout_seconds,
            schedule_to_start_timeout_seconds: self.schedule_to_start_timeout_seconds,
            start_to_close_timeout_seconds: self.start_to_close_timeout_seconds,
            heartbeat_timeout_seconds: self.heartbeat_timeout_seconds,
            decision_task_completed_event_id: self.decision_task_completed_event_id,
            retry_policy: None,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawActivityStarted {
    #[serde(default)]
    scheduled_event_id: i64,
    #[serde(default)]
    identity: String,
    #[serde(default)]
    request_id: String,
    #[serde(default)]
    attempt: i32,
    #[serde(default)]
    last_failure_details: Option<String>,
}

impl RawActivityStarted {
    fn convert(
        &self,
        event_id: i64,
    ) -> Result<ActivityTaskStartedEventAttributes, JsonHistoryError> {
        Ok(ActivityTaskStartedEventAttributes {
            scheduled_event_id: self.scheduled_event_id,
            identity: self.identity.clone(),
            request_id: self.request_id.clone(),
            attempt: self.attempt,
            last_failure_details: decode_b64_opt(
                "lastFailureDetails",
                event_id,
                &self.last_failure_details,
            )?,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawActivityCompleted {
    #[serde(default)]
    result: Option<String>,
    #[serde(default)]
    scheduled_event_id: i64,
    #[serde(default)]
    started_event_id: i64,
    #[serde(default)]
    identity: String,
}

impl RawActivityCompleted {
    fn convert(
        &self,
        event_id: i64,
    ) -> Result<ActivityTaskCompletedEventAttributes, JsonHistoryError> {
        Ok(ActivityTaskCompletedEventAttributes {
            result: decode_b64_opt("result", event_id, &self.result)?,
            scheduled_event_id: self.scheduled_event_id,
            started_event_id: self.started_event_id,
            identity: self.identity.clone(),
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawActivityFailed {
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    details: Option<String>,
    #[serde(default)]
    scheduled_event_id: i64,
    #[serde(default)]
    started_event_id: i64,
    #[serde(default)]
    identity: String,
}

impl RawActivityFailed {
    fn convert(
        &self,
        event_id: i64,
    ) -> Result<ActivityTaskFailedEventAttributes, JsonHistoryError> {
        Ok(ActivityTaskFailedEventAttributes {
            reason: self.reason.clone(),
            details: decode_b64_opt("details", event_id, &self.details)?,
            scheduled_event_id: self.scheduled_event_id,
            started_event_id: self.started_event_id,
            identity: self.identity.clone(),
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTimerStarted {
    #[serde(default)]
    timer_id: String,
    #[serde(default)]
    start_to_fire_timeout_seconds: i64,
    #[serde(default)]
    decision_task_completed_event_id: i64,
}

impl RawTimerStarted {
    fn convert(&self) -> TimerStartedEventAttributes {
        TimerStartedEventAttributes {
            timer_id: self.timer_id.clone(),
            start_to_fire_timeout_seconds: self.start_to_fire_timeout_seconds,
            decision_task_completed_event_id: self.decision_task_completed_event_id,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTimerFired {
    #[serde(default)]
    timer_id: String,
    #[serde(default)]
    started_event_id: i64,
}

impl RawTimerFired {
    fn convert(&self) -> TimerFiredEventAttributes {
        TimerFiredEventAttributes {
            timer_id: self.timer_id.clone(),
            started_event_id: self.started_event_id,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMarkerRecorded {
    #[serde(default)]
    marker_name: String,
    #[serde(default)]
    details: Option<String>,
    #[serde(default)]
    decision_task_completed_event_id: i64,
    #[serde(default)]
    header: Option<RawHeader>,
}

impl RawMarkerRecorded {
    fn convert(&self, event_id: i64) -> Result<MarkerRecordedEventAttributes, JsonHistoryError> {
        Ok(MarkerRecordedEventAttributes {
            marker_name: self.marker_name.clone(),
            details: decode_b64_opt("details", event_id, &self.details)?,
            decision_task_completed_event_id: self.decision_task_completed_event_id,
            header: match &self.header {
                Some(h) => h.convert(event_id)?,
                None => None,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bare_array_and_maps_event_types() {
        let json = r#"[
            {"eventId":1,"eventType":"WorkflowExecutionStarted",
             "workflowExecutionStartedEventAttributes":{
                "workflowType":{"name":"Greeting"},
                "taskList":{"name":"tl"},
                "input":"aGk=",
                "executionStartToCloseTimeoutSeconds":60,
                "taskStartToCloseTimeoutSeconds":10,
                "identity":"cli"}},
            {"eventId":2,"eventType":"DecisionTaskScheduled",
             "decisionTaskScheduledEventAttributes":{"taskList":{"name":"tl"},"startToCloseTimeoutSeconds":10}}
        ]"#;
        let events = extract_history_from_json(json, 0).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event_type, EventType::WorkflowExecutionStarted);
        match &events[0].attributes {
            Some(EventAttributes::WorkflowExecutionStartedEventAttributes(a)) => {
                assert_eq!(a.workflow_type.as_ref().unwrap().name, "Greeting");
                assert_eq!(a.input, b"hi");
                assert_eq!(a.task_list.as_ref().unwrap().name, "tl");
            }
            other => panic!("unexpected attributes: {other:?}"),
        }
        assert_eq!(events[1].event_type, EventType::DecisionTaskScheduled);
    }

    #[test]
    fn parses_events_wrapper_object() {
        let json = r#"{"events":[
            {"eventId":1,"eventType":"TimerStarted",
             "timerStartedEventAttributes":{"timerId":"0","startToFireTimeoutSeconds":1,"decisionTaskCompletedEventId":4}}
        ]}"#;
        let events = extract_history_from_json(json, 0).unwrap();
        assert_eq!(events.len(), 1);
        match &events[0].attributes {
            Some(EventAttributes::TimerStartedEventAttributes(a)) => {
                assert_eq!(a.timer_id, "0");
                assert_eq!(a.start_to_fire_timeout_seconds, 1);
            }
            other => panic!("unexpected attributes: {other:?}"),
        }
    }

    #[test]
    fn converts_activity_and_marker_event_types() {
        let json = r#"[
            {"eventId":6,"eventType":"ActivityTaskScheduled",
             "activityTaskScheduledEventAttributes":{
                "activityId":"0","activityType":{"name":"main.doThing"},
                "taskList":{"name":"tl"},"input":"AQ==","decisionTaskCompletedEventId":4}},
            {"eventId":7,"eventType":"ActivityTaskCompleted",
             "activityTaskCompletedEventAttributes":{"result":"Ag==","scheduledEventId":6,"startedEventId":6}},
            {"eventId":8,"eventType":"MarkerRecorded",
             "markerRecordedEventAttributes":{"markerName":"Version","details":"Aw==","decisionTaskCompletedEventId":4}}
        ]"#;
        let events = extract_history_from_json(json, 0).unwrap();
        assert_eq!(events.len(), 3);
        match &events[0].attributes {
            Some(EventAttributes::ActivityTaskScheduledEventAttributes(a)) => {
                assert_eq!(a.activity_id, "0");
                assert_eq!(a.activity_type.as_ref().unwrap().name, "main.doThing");
                assert_eq!(a.input.as_deref(), Some(&b"\x01"[..]));
            }
            other => panic!("unexpected attributes: {other:?}"),
        }
        match &events[1].attributes {
            Some(EventAttributes::ActivityTaskCompletedEventAttributes(a)) => {
                assert_eq!(a.result.as_deref(), Some(&b"\x02"[..]));
            }
            other => panic!("unexpected attributes: {other:?}"),
        }
        match &events[2].attributes {
            Some(EventAttributes::MarkerRecordedEventAttributes(a)) => {
                assert_eq!(a.marker_name, "Version");
                assert_eq!(a.details.as_deref(), Some(&b"\x03"[..]));
            }
            other => panic!("unexpected attributes: {other:?}"),
        }
    }

    #[test]
    fn cutoff_keeps_events_up_to_and_including_last_event_id() {
        let json = r#"[
            {"eventId":1,"eventType":"DecisionTaskScheduled","decisionTaskScheduledEventAttributes":{}},
            {"eventId":2,"eventType":"DecisionTaskScheduled","decisionTaskScheduledEventAttributes":{}},
            {"eventId":3,"eventType":"DecisionTaskScheduled","decisionTaskScheduledEventAttributes":{}},
            {"eventId":4,"eventType":"DecisionTaskScheduled","decisionTaskScheduledEventAttributes":{}}
        ]"#;
        let events = extract_history_from_json(json, 2).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events.last().unwrap().event_id, 2);

        // A non-positive cutoff keeps everything.
        assert_eq!(extract_history_from_json(json, 0).unwrap().len(), 4);
        // A cutoff past the end keeps everything (matches Go).
        assert_eq!(extract_history_from_json(json, 99).unwrap().len(), 4);
    }

    #[test]
    fn unsupported_event_type_errors_naming_the_type() {
        let json = r#"[{"eventId":5,"eventType":"SomeFutureEventType"}]"#;
        let err = extract_history_from_json(json, 0).unwrap_err();
        match err {
            JsonHistoryError::UnsupportedEventType {
                event_type,
                event_id,
            } => {
                assert_eq!(event_type, "SomeFutureEventType");
                assert_eq!(event_id, 5);
            }
            other => panic!("expected UnsupportedEventType, got {other:?}"),
        }
        assert!(err_display_contains(
            "SomeFutureEventType",
            &extract_history_from_json(json, 0).unwrap_err()
        ));
    }

    #[test]
    fn invalid_json_errors() {
        let err = extract_history_from_json("not json", 0).unwrap_err();
        assert!(matches!(err, JsonHistoryError::Json(_)));
    }

    fn err_display_contains(needle: &str, err: &JsonHistoryError) -> bool {
        err.to_string().contains(needle)
    }
}
