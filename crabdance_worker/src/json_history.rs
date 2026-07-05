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
    ChildWorkflowExecutionCanceledEventAttributes, ChildWorkflowExecutionCompletedEventAttributes,
    ChildWorkflowExecutionFailedEventAttributes, ChildWorkflowExecutionStartedEventAttributes,
    ChildWorkflowExecutionTerminatedEventAttributes, ChildWorkflowExecutionTimedOutEventAttributes,
    ContinueAsNewInitiator, DecisionTaskCompletedEventAttributes,
    DecisionTaskScheduledEventAttributes, DecisionTaskStartedEventAttributes, EventAttributes,
    EventType, ExternalWorkflowExecutionCancelRequestedEventAttributes,
    ExternalWorkflowExecutionSignaledEventAttributes, Header, HistoryEvent,
    MarkerRecordedEventAttributes, Memo,
    RequestCancelExternalWorkflowExecutionFailedEventAttributes,
    RequestCancelExternalWorkflowExecutionInitiatedEventAttributes, RetryPolicy, SearchAttributes,
    SignalExternalWorkflowExecutionFailedEventAttributes,
    SignalExternalWorkflowExecutionInitiatedEventAttributes,
    StartChildWorkflowExecutionFailedEventAttributes,
    StartChildWorkflowExecutionInitiatedEventAttributes, TaskList, TaskListKind, TimeoutType,
    TimerFiredEventAttributes, TimerStartedEventAttributes, WorkflowExecution,
    WorkflowExecutionCancelRequestedEventAttributes, WorkflowExecutionCanceledEventAttributes,
    WorkflowExecutionCompletedEventAttributes, WorkflowExecutionContinuedAsNewEventAttributes,
    WorkflowExecutionFailedEventAttributes, WorkflowExecutionSignaledEventAttributes,
    WorkflowExecutionStartedEventAttributes, WorkflowExecutionTerminatedEventAttributes,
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

    // Child-workflow lifecycle events.
    #[serde(default)]
    start_child_workflow_execution_initiated_event_attributes:
        Option<RawStartChildWorkflowInitiated>,
    #[serde(default)]
    start_child_workflow_execution_failed_event_attributes: Option<RawStartChildWorkflowFailed>,
    #[serde(default)]
    child_workflow_execution_started_event_attributes: Option<RawChildWorkflowStarted>,
    #[serde(default)]
    child_workflow_execution_completed_event_attributes: Option<RawChildWorkflowCompleted>,
    #[serde(default)]
    child_workflow_execution_failed_event_attributes: Option<RawChildWorkflowFailed>,
    #[serde(default)]
    child_workflow_execution_timed_out_event_attributes: Option<RawChildWorkflowTimedOut>,
    #[serde(default)]
    child_workflow_execution_canceled_event_attributes: Option<RawChildWorkflowCanceled>,
    #[serde(default)]
    child_workflow_execution_terminated_event_attributes: Option<RawChildWorkflowTerminated>,

    // External signal / cancel events.
    #[serde(default)]
    signal_external_workflow_execution_initiated_event_attributes:
        Option<RawSignalExternalInitiated>,
    #[serde(default)]
    signal_external_workflow_execution_failed_event_attributes: Option<RawSignalExternalFailed>,
    #[serde(default)]
    external_workflow_execution_signaled_event_attributes: Option<RawExternalWorkflowSignaled>,
    #[serde(default)]
    request_cancel_external_workflow_execution_initiated_event_attributes:
        Option<RawRequestCancelExternalInitiated>,
    #[serde(default)]
    request_cancel_external_workflow_execution_failed_event_attributes:
        Option<RawRequestCancelExternalFailed>,
    #[serde(default)]
    external_workflow_execution_cancel_requested_event_attributes:
        Option<RawExternalWorkflowCancelRequested>,

    // Workflow cancel / terminate events.
    #[serde(default)]
    workflow_execution_cancel_requested_event_attributes: Option<RawWorkflowCancelRequested>,
    #[serde(default)]
    workflow_execution_canceled_event_attributes: Option<RawWorkflowCanceled>,
    #[serde(default)]
    workflow_execution_terminated_event_attributes: Option<RawWorkflowTerminated>,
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
            "StartChildWorkflowExecutionInitiated" => (
                EventType::StartChildWorkflowExecutionInitiated,
                convert_opt(
                    &self.start_child_workflow_execution_initiated_event_attributes,
                    |a| {
                        a.convert(id).map(|c| {
                            EventAttributes::StartChildWorkflowExecutionInitiatedEventAttributes(
                                Box::new(c),
                            )
                        })
                    },
                )?,
            ),
            "StartChildWorkflowExecutionFailed" => (
                EventType::StartChildWorkflowExecutionFailed,
                convert_opt(
                    &self.start_child_workflow_execution_failed_event_attributes,
                    |a| {
                        Ok(
                            EventAttributes::StartChildWorkflowExecutionFailedEventAttributes(
                                Box::new(a.convert()),
                            ),
                        )
                    },
                )?,
            ),
            "ChildWorkflowExecutionStarted" => (
                EventType::ChildWorkflowExecutionStarted,
                convert_opt(
                    &self.child_workflow_execution_started_event_attributes,
                    |a| {
                        Ok(
                            EventAttributes::ChildWorkflowExecutionStartedEventAttributes(
                                Box::new(a.convert()),
                            ),
                        )
                    },
                )?,
            ),
            "ChildWorkflowExecutionCompleted" => (
                EventType::ChildWorkflowExecutionCompleted,
                convert_opt(
                    &self.child_workflow_execution_completed_event_attributes,
                    |a| {
                        a.convert(id).map(|c| {
                            EventAttributes::ChildWorkflowExecutionCompletedEventAttributes(
                                Box::new(c),
                            )
                        })
                    },
                )?,
            ),
            "ChildWorkflowExecutionFailed" => (
                EventType::ChildWorkflowExecutionFailed,
                convert_opt(
                    &self.child_workflow_execution_failed_event_attributes,
                    |a| {
                        a.convert(id).map(|c| {
                            EventAttributes::ChildWorkflowExecutionFailedEventAttributes(Box::new(
                                c,
                            ))
                        })
                    },
                )?,
            ),
            "ChildWorkflowExecutionTimedOut" => (
                EventType::ChildWorkflowExecutionTimedOut,
                convert_opt(
                    &self.child_workflow_execution_timed_out_event_attributes,
                    |a| {
                        Ok(
                            EventAttributes::ChildWorkflowExecutionTimedOutEventAttributes(
                                Box::new(a.convert()),
                            ),
                        )
                    },
                )?,
            ),
            "ChildWorkflowExecutionCanceled" => (
                EventType::ChildWorkflowExecutionCanceled,
                convert_opt(
                    &self.child_workflow_execution_canceled_event_attributes,
                    |a| {
                        a.convert(id).map(|c| {
                            EventAttributes::ChildWorkflowExecutionCanceledEventAttributes(
                                Box::new(c),
                            )
                        })
                    },
                )?,
            ),
            "ChildWorkflowExecutionTerminated" => (
                EventType::ChildWorkflowExecutionTerminated,
                convert_opt(
                    &self.child_workflow_execution_terminated_event_attributes,
                    |a| {
                        Ok(
                            EventAttributes::ChildWorkflowExecutionTerminatedEventAttributes(
                                Box::new(a.convert()),
                            ),
                        )
                    },
                )?,
            ),
            "SignalExternalWorkflowExecutionInitiated" => (
                EventType::SignalExternalWorkflowExecutionInitiated,
                convert_opt(
                    &self.signal_external_workflow_execution_initiated_event_attributes,
                    |a| {
                        a.convert(id).map(|c| {
                            EventAttributes::SignalExternalWorkflowExecutionInitiatedEventAttributes(
                                Box::new(c),
                            )
                        })
                    },
                )?,
            ),
            "SignalExternalWorkflowExecutionFailed" => (
                EventType::SignalExternalWorkflowExecutionFailed,
                convert_opt(
                    &self.signal_external_workflow_execution_failed_event_attributes,
                    |a| {
                        Ok(
                            EventAttributes::SignalExternalWorkflowExecutionFailedEventAttributes(
                                Box::new(a.convert()),
                            ),
                        )
                    },
                )?,
            ),
            "ExternalWorkflowExecutionSignaled" => (
                EventType::ExternalWorkflowExecutionSignaled,
                convert_opt(
                    &self.external_workflow_execution_signaled_event_attributes,
                    |a| {
                        Ok(
                            EventAttributes::ExternalWorkflowExecutionSignaledEventAttributes(
                                Box::new(a.convert()),
                            ),
                        )
                    },
                )?,
            ),
            "RequestCancelExternalWorkflowExecutionInitiated" => (
                EventType::RequestCancelExternalWorkflowExecutionInitiated,
                convert_opt(
                    &self.request_cancel_external_workflow_execution_initiated_event_attributes,
                    |a| {
                        Ok(
                            EventAttributes::RequestCancelExternalWorkflowExecutionInitiatedEventAttributes(
                                Box::new(a.convert()),
                            ),
                        )
                    },
                )?,
            ),
            "RequestCancelExternalWorkflowExecutionFailed" => (
                EventType::RequestCancelExternalWorkflowExecutionFailed,
                convert_opt(
                    &self.request_cancel_external_workflow_execution_failed_event_attributes,
                    |a| {
                        Ok(
                            EventAttributes::RequestCancelExternalWorkflowExecutionFailedEventAttributes(
                                Box::new(a.convert()),
                            ),
                        )
                    },
                )?,
            ),
            "ExternalWorkflowExecutionCancelRequested" => (
                EventType::ExternalWorkflowExecutionCancelRequested,
                convert_opt(
                    &self.external_workflow_execution_cancel_requested_event_attributes,
                    |a| {
                        Ok(
                            EventAttributes::ExternalWorkflowExecutionCancelRequestedEventAttributes(
                                Box::new(a.convert()),
                            ),
                        )
                    },
                )?,
            ),
            "WorkflowExecutionCancelRequested" => (
                EventType::WorkflowExecutionCancelRequested,
                convert_opt(
                    &self.workflow_execution_cancel_requested_event_attributes,
                    |a| {
                        Ok(
                            EventAttributes::WorkflowExecutionCancelRequestedEventAttributes(
                                Box::new(a.convert()),
                            ),
                        )
                    },
                )?,
            ),
            "WorkflowExecutionCanceled" => (
                EventType::WorkflowExecutionCanceled,
                convert_opt(&self.workflow_execution_canceled_event_attributes, |a| {
                    a.convert(id).map(|c| {
                        EventAttributes::WorkflowExecutionCanceledEventAttributes(Box::new(c))
                    })
                })?,
            ),
            "WorkflowExecutionTerminated" => (
                EventType::WorkflowExecutionTerminated,
                convert_opt(&self.workflow_execution_terminated_event_attributes, |a| {
                    a.convert(id).map(|c| {
                        EventAttributes::WorkflowExecutionTerminatedEventAttributes(Box::new(c))
                    })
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

/// Normalize a CLI-JSON `control` field to the representation replay
/// correlation expects (#146).
///
/// `control` is Thrift `binary`, so the CLI base64-encodes it like every other
/// byte payload — but the internal model keeps it as a `String`, and the gRPC
/// pb→api path yields the UTF-8 id this client generated (e.g. `"sig-0"`).
/// The signal/cancel replay correlation in the executor keys pre-initiated
/// state machines by that id, so a base64 form passed through undecoded can
/// never match. Decode the base64 and keep the decoded string when it is valid
/// UTF-8; anything else (not base64, or non-UTF-8 bytes) keeps the raw CLI
/// string, which is lossless and — like the gRPC path's lossy decode of
/// non-UTF-8 bytes — cannot be a worker-generated id anyway.
fn decode_control(value: &Option<String>) -> Option<String> {
    let raw = value.as_ref()?;
    match BASE64.decode(raw) {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(decoded) => Some(decoded),
            Err(_) => Some(raw.clone()),
        },
        Err(_) => Some(raw.clone()),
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
struct RawWorkflowExecution {
    #[serde(default)]
    workflow_id: String,
    #[serde(default)]
    run_id: String,
}

impl RawWorkflowExecution {
    fn convert(&self) -> WorkflowExecution {
        WorkflowExecution {
            workflow_id: self.workflow_id.clone(),
            run_id: self.run_id.clone(),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMemo {
    #[serde(default)]
    fields: std::collections::HashMap<String, String>,
}

impl RawMemo {
    fn convert(&self, event_id: i64) -> Result<Option<Memo>, JsonHistoryError> {
        if self.fields.is_empty() {
            return Ok(None);
        }
        let mut fields = std::collections::HashMap::with_capacity(self.fields.len());
        for (k, v) in &self.fields {
            fields.insert(k.clone(), decode_b64("memo.fields", event_id, v)?);
        }
        Ok(Some(Memo { fields }))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawSearchAttributes {
    #[serde(default)]
    indexed_fields: std::collections::HashMap<String, String>,
}

impl RawSearchAttributes {
    fn convert(&self, event_id: i64) -> Result<Option<SearchAttributes>, JsonHistoryError> {
        if self.indexed_fields.is_empty() {
            return Ok(None);
        }
        let mut indexed_fields =
            std::collections::HashMap::with_capacity(self.indexed_fields.len());
        for (k, v) in &self.indexed_fields {
            indexed_fields.insert(
                k.clone(),
                decode_b64("searchAttributes.indexedFields", event_id, v)?,
            );
        }
        Ok(Some(SearchAttributes { indexed_fields }))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawRetryPolicy {
    #[serde(default)]
    initial_interval_in_seconds: i32,
    #[serde(default)]
    backoff_coefficient: f64,
    #[serde(default)]
    maximum_interval_in_seconds: i32,
    #[serde(default)]
    maximum_attempts: i32,
    // The CLI exports this under Cadence's Thrift name; the internal model calls
    // it `non_retryable_error_types`.
    #[serde(default, rename = "nonRetriableErrorReasons")]
    non_retriable_error_reasons: Vec<String>,
    #[serde(default)]
    expiration_interval_in_seconds: i32,
}

impl RawRetryPolicy {
    fn convert(&self) -> RetryPolicy {
        RetryPolicy {
            initial_interval_in_seconds: self.initial_interval_in_seconds,
            backoff_coefficient: self.backoff_coefficient,
            maximum_interval_in_seconds: self.maximum_interval_in_seconds,
            maximum_attempts: self.maximum_attempts,
            non_retryable_error_types: self.non_retriable_error_reasons.clone(),
            expiration_interval_in_seconds: self.expiration_interval_in_seconds,
        }
    }
}

/// Map the CLI's string `initiator` enum name onto the internal
/// [`ContinueAsNewInitiator`]. Cadence's Thrift JSON encodes the enum by its
/// name (`"Decider"` / `"RetryPolicy"` / `"CronSchedule"`); unknown names yield
/// `None` rather than a hard error, matching Go's lenient enum decode.
fn parse_initiator(raw: &Option<String>) -> Option<ContinueAsNewInitiator> {
    match raw.as_deref() {
        Some("Decider") => Some(ContinueAsNewInitiator::Decider),
        // Go names variant 1 "RetryPolicy"; the internal enum names it `Retry`.
        Some("RetryPolicy") | Some("Retry") => Some(ContinueAsNewInitiator::Retry),
        Some("CronSchedule") => Some(ContinueAsNewInitiator::CronSchedule),
        Some("Workflow") => Some(ContinueAsNewInitiator::Workflow),
        _ => None,
    }
}

/// Normalize a CLI (Thrift-JSON) failed-event `cause` enum name onto the string
/// the gRPC pb→api path stores (the api-v1 enum's `as_str_name()`), so both
/// ingestion paths agree on the cause text. Thrift JSON encodes the enum by its
/// bare member name (e.g. `"WORKFLOW_ALREADY_COMPLETED"`); the pb form is the
/// same member name under the proto enum's prefix. A name not in `known`
/// (including Thrift's numeric fallback for unrecognized values) is kept
/// verbatim: lossless, and replay treats the cause as opaque text.
fn normalize_failed_cause(raw: &Option<String>, prefix: &str, known: &[&str]) -> Option<String> {
    let name = raw.as_ref()?;
    if known.contains(&name.as_str()) {
        Some(format!("{prefix}{name}"))
    } else {
        Some(name.clone())
    }
}

/// Map the CLI's string `timeoutType` enum name onto the internal
/// [`TimeoutType`], defaulting to `StartToClose` when absent/unknown (the
/// Thrift default).
fn parse_timeout_type(raw: &Option<String>) -> TimeoutType {
    match raw.as_deref() {
        Some("SCHEDULE_TO_START") => TimeoutType::ScheduleToStart,
        Some("SCHEDULE_TO_CLOSE") => TimeoutType::ScheduleToClose,
        Some("HEARTBEAT") => TimeoutType::Heartbeat,
        _ => TimeoutType::StartToClose,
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
    // Parent / continue-as-new / retry / memo / search-attribute fidelity. A
    // workflow that branches on any of these would otherwise replay against
    // hard-coded `None`s and diverge — the exact scenario the loader exists for.
    #[serde(default)]
    parent_workflow_domain: Option<String>,
    #[serde(default)]
    parent_workflow_execution: Option<RawWorkflowExecution>,
    #[serde(default)]
    continued_execution_run_id: Option<String>,
    #[serde(default)]
    initiator: Option<String>,
    #[serde(default)]
    continued_failure_details: Option<String>,
    #[serde(default)]
    last_completion_result: Option<String>,
    #[serde(default)]
    retry_policy: Option<RawRetryPolicy>,
    #[serde(default)]
    expiration_timestamp: Option<i64>,
    #[serde(default)]
    memo: Option<RawMemo>,
    #[serde(default)]
    search_attributes: Option<RawSearchAttributes>,
    #[serde(default)]
    header: Option<RawHeader>,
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
            parent_workflow_execution: self.parent_workflow_execution.as_ref().map(|e| e.convert()),
            task_list: self.task_list.as_ref().map(|t| t.convert()),
            input: decode_b64_opt("input", event_id, &self.input)?.unwrap_or_default(),
            execution_start_to_close_timeout_seconds: self.execution_start_to_close_timeout_seconds,
            task_start_to_close_timeout_seconds: self.task_start_to_close_timeout_seconds,
            identity: self.identity.clone(),
            continued_execution_run_id: self.continued_execution_run_id.clone(),
            initiator: parse_initiator(&self.initiator),
            continued_failure_details: decode_b64_opt(
                "continuedFailureDetails",
                event_id,
                &self.continued_failure_details,
            )?,
            last_completion_result: decode_b64_opt(
                "lastCompletionResult",
                event_id,
                &self.last_completion_result,
            )?,
            parent_workflow_domain: self.parent_workflow_domain.clone(),
            original_execution_run_id: self.original_execution_run_id.clone(),
            first_execution_run_id: self.first_execution_run_id.clone(),
            retry_policy: self.retry_policy.as_ref().map(|r| r.convert()),
            attempt: self.attempt,
            expiration_timestamp: self.expiration_timestamp,
            cron_schedule: self.cron_schedule.clone(),
            first_decision_task_backoff_seconds: self.first_decision_task_backoff_seconds,
            memo: match &self.memo {
                Some(m) => m.convert(event_id)?,
                None => None,
            },
            search_attributes: match &self.search_attributes {
                Some(sa) => sa.convert(event_id)?,
                None => None,
            },
            header: match &self.header {
                Some(h) => h.convert(event_id)?,
                None => None,
            },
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
    #[serde(default)]
    header: Option<RawHeader>,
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
            header: match &self.header {
                Some(h) => h.convert(event_id)?,
                None => None,
            },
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

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawStartChildWorkflowInitiated {
    #[serde(default)]
    domain: String,
    #[serde(default)]
    workflow_id: String,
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
    decision_task_completed_event_id: i64,
    #[serde(default)]
    retry_policy: Option<RawRetryPolicy>,
    #[serde(default)]
    cron_schedule: Option<String>,
    #[serde(default)]
    header: Option<RawHeader>,
    #[serde(default)]
    control: Option<String>,
}

impl RawStartChildWorkflowInitiated {
    fn convert(
        &self,
        event_id: i64,
    ) -> Result<StartChildWorkflowExecutionInitiatedEventAttributes, JsonHistoryError> {
        Ok(StartChildWorkflowExecutionInitiatedEventAttributes {
            domain: self.domain.clone(),
            workflow_id: self.workflow_id.clone(),
            workflow_type: self.workflow_type.as_ref().map(|w| WorkflowType {
                name: w.name.clone(),
            }),
            task_list: self.task_list.as_ref().map(|t| t.convert()),
            input: decode_b64_opt("input", event_id, &self.input)?,
            execution_start_to_close_timeout_seconds: self.execution_start_to_close_timeout_seconds,
            task_start_to_close_timeout_seconds: self.task_start_to_close_timeout_seconds,
            decision_task_completed_event_id: self.decision_task_completed_event_id,
            // Enum policies are not needed to replay the child-workflow claim
            // (matched on workflow_id + workflow_type name); leave them unset.
            workflow_id_reuse_policy: None,
            retry_policy: self.retry_policy.as_ref().map(|r| r.convert()),
            cron_schedule: self.cron_schedule.clone(),
            header: match &self.header {
                Some(h) => h.convert(event_id)?,
                None => None,
            },
            parent_close_policy: None,
            control: decode_control(&self.control),
        })
    }
}

/// `StartChildWorkflowExecutionFailedEventAttributes` in the CLI's Thrift JSON
/// (Go `.gen/go/shared/shared.go`): `domain`, `workflowId`, `workflowType`,
/// `cause`, `control`, `initiatedEventId`, `decisionTaskCompletedEventId`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawStartChildWorkflowFailed {
    #[serde(default)]
    domain: String,
    #[serde(default)]
    workflow_id: String,
    #[serde(default)]
    workflow_type: Option<RawWorkflowType>,
    #[serde(default)]
    cause: Option<String>,
    #[serde(default)]
    control: Option<String>,
    #[serde(default)]
    initiated_event_id: i64,
    #[serde(default)]
    decision_task_completed_event_id: i64,
}

impl RawStartChildWorkflowFailed {
    fn convert(&self) -> StartChildWorkflowExecutionFailedEventAttributes {
        StartChildWorkflowExecutionFailedEventAttributes {
            domain: self.domain.clone(),
            workflow_id: self.workflow_id.clone(),
            workflow_type: self.workflow_type.as_ref().map(|w| WorkflowType {
                name: w.name.clone(),
            }),
            cause: normalize_failed_cause(
                &self.cause,
                "CHILD_WORKFLOW_EXECUTION_FAILED_CAUSE_",
                &["WORKFLOW_ALREADY_RUNNING"],
            ),
            control: decode_control(&self.control),
            initiated_event_id: self.initiated_event_id,
            decision_task_completed_event_id: self.decision_task_completed_event_id,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawChildWorkflowStarted {
    #[serde(default)]
    workflow_execution: Option<RawWorkflowExecution>,
    #[serde(default)]
    workflow_type: Option<RawWorkflowType>,
    #[serde(default)]
    initiated_event_id: i64,
}

impl RawChildWorkflowStarted {
    fn convert(&self) -> ChildWorkflowExecutionStartedEventAttributes {
        ChildWorkflowExecutionStartedEventAttributes {
            workflow_execution: self.workflow_execution.as_ref().map(|e| e.convert()),
            workflow_type: self.workflow_type.as_ref().map(|w| WorkflowType {
                name: w.name.clone(),
            }),
            initiated_event_id: self.initiated_event_id,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawChildWorkflowCompleted {
    #[serde(default)]
    workflow_execution: Option<RawWorkflowExecution>,
    #[serde(default)]
    workflow_type: Option<RawWorkflowType>,
    #[serde(default)]
    result: Option<String>,
    #[serde(default)]
    initiated_event_id: i64,
    #[serde(default)]
    started_event_id: i64,
}

impl RawChildWorkflowCompleted {
    fn convert(
        &self,
        event_id: i64,
    ) -> Result<ChildWorkflowExecutionCompletedEventAttributes, JsonHistoryError> {
        Ok(ChildWorkflowExecutionCompletedEventAttributes {
            workflow_execution: self.workflow_execution.as_ref().map(|e| e.convert()),
            workflow_type: self.workflow_type.as_ref().map(|w| WorkflowType {
                name: w.name.clone(),
            }),
            result: decode_b64_opt("result", event_id, &self.result)?,
            initiated_event_id: self.initiated_event_id,
            started_event_id: self.started_event_id,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawChildWorkflowFailed {
    #[serde(default)]
    workflow_execution: Option<RawWorkflowExecution>,
    #[serde(default)]
    workflow_type: Option<RawWorkflowType>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    details: Option<String>,
    #[serde(default)]
    initiated_event_id: i64,
    #[serde(default)]
    started_event_id: i64,
}

impl RawChildWorkflowFailed {
    fn convert(
        &self,
        event_id: i64,
    ) -> Result<ChildWorkflowExecutionFailedEventAttributes, JsonHistoryError> {
        Ok(ChildWorkflowExecutionFailedEventAttributes {
            workflow_execution: self.workflow_execution.as_ref().map(|e| e.convert()),
            workflow_type: self.workflow_type.as_ref().map(|w| WorkflowType {
                name: w.name.clone(),
            }),
            reason: self.reason.clone(),
            details: decode_b64_opt("details", event_id, &self.details)?,
            initiated_event_id: self.initiated_event_id,
            started_event_id: self.started_event_id,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawChildWorkflowTimedOut {
    #[serde(default)]
    workflow_execution: Option<RawWorkflowExecution>,
    #[serde(default)]
    workflow_type: Option<RawWorkflowType>,
    #[serde(default)]
    timeout_type: Option<String>,
    #[serde(default)]
    initiated_event_id: i64,
    #[serde(default)]
    started_event_id: i64,
    #[serde(default)]
    domain: Option<String>,
}

impl RawChildWorkflowTimedOut {
    fn convert(&self) -> ChildWorkflowExecutionTimedOutEventAttributes {
        ChildWorkflowExecutionTimedOutEventAttributes {
            workflow_execution: self.workflow_execution.as_ref().map(|e| e.convert()),
            workflow_type: self.workflow_type.as_ref().map(|w| WorkflowType {
                name: w.name.clone(),
            }),
            timeout_type: parse_timeout_type(&self.timeout_type),
            initiated_event_id: self.initiated_event_id,
            started_event_id: self.started_event_id,
            domain: self.domain.clone(),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawChildWorkflowCanceled {
    #[serde(default)]
    workflow_execution: Option<RawWorkflowExecution>,
    #[serde(default)]
    workflow_type: Option<RawWorkflowType>,
    #[serde(default)]
    details: Option<String>,
    #[serde(default)]
    initiated_event_id: i64,
    #[serde(default)]
    started_event_id: i64,
    #[serde(default)]
    domain: Option<String>,
}

impl RawChildWorkflowCanceled {
    fn convert(
        &self,
        event_id: i64,
    ) -> Result<ChildWorkflowExecutionCanceledEventAttributes, JsonHistoryError> {
        Ok(ChildWorkflowExecutionCanceledEventAttributes {
            workflow_execution: self.workflow_execution.as_ref().map(|e| e.convert()),
            workflow_type: self.workflow_type.as_ref().map(|w| WorkflowType {
                name: w.name.clone(),
            }),
            details: decode_b64_opt("details", event_id, &self.details)?,
            initiated_event_id: self.initiated_event_id,
            started_event_id: self.started_event_id,
            domain: self.domain.clone(),
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawChildWorkflowTerminated {
    #[serde(default)]
    workflow_execution: Option<RawWorkflowExecution>,
    #[serde(default)]
    workflow_type: Option<RawWorkflowType>,
    #[serde(default)]
    initiated_event_id: i64,
    #[serde(default)]
    started_event_id: i64,
    #[serde(default)]
    domain: Option<String>,
}

impl RawChildWorkflowTerminated {
    fn convert(&self) -> ChildWorkflowExecutionTerminatedEventAttributes {
        ChildWorkflowExecutionTerminatedEventAttributes {
            workflow_execution: self.workflow_execution.as_ref().map(|e| e.convert()),
            workflow_type: self.workflow_type.as_ref().map(|w| WorkflowType {
                name: w.name.clone(),
            }),
            initiated_event_id: self.initiated_event_id,
            started_event_id: self.started_event_id,
            domain: self.domain.clone(),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawSignalExternalInitiated {
    #[serde(default)]
    decision_task_completed_event_id: i64,
    #[serde(default)]
    domain: Option<String>,
    #[serde(default)]
    workflow_execution: Option<RawWorkflowExecution>,
    #[serde(default)]
    signal_name: String,
    #[serde(default)]
    input: Option<String>,
    #[serde(default)]
    control: Option<String>,
    #[serde(default)]
    child_workflow_only: bool,
}

impl RawSignalExternalInitiated {
    fn convert(
        &self,
        event_id: i64,
    ) -> Result<SignalExternalWorkflowExecutionInitiatedEventAttributes, JsonHistoryError> {
        Ok(SignalExternalWorkflowExecutionInitiatedEventAttributes {
            workflow_id: self
                .workflow_execution
                .as_ref()
                .map(|e| e.workflow_id.clone())
                .unwrap_or_default(),
            run_id: self
                .workflow_execution
                .as_ref()
                .map(|e| e.run_id.clone())
                .filter(|r| !r.is_empty()),
            signal_name: self.signal_name.clone(),
            input: decode_b64_opt("input", event_id, &self.input)?,
            decision_task_completed_event_id: self.decision_task_completed_event_id,
            control: decode_control(&self.control),
            child_workflow_only: self.child_workflow_only,
            domain: self.domain.clone(),
        })
    }
}

/// `SignalExternalWorkflowExecutionFailedEventAttributes` in the CLI's Thrift
/// JSON (Go `.gen/go/shared/shared.go`): `cause`,
/// `decisionTaskCompletedEventId`, `domain`, `workflowExecution`,
/// `initiatedEventId`, `control`. The Thrift `domain` is accepted but dropped:
/// the internal mirror does not model it, matching the gRPC pb→api conversion.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawSignalExternalFailed {
    #[serde(default)]
    cause: Option<String>,
    #[serde(default)]
    decision_task_completed_event_id: i64,
    #[serde(default)]
    workflow_execution: Option<RawWorkflowExecution>,
    #[serde(default)]
    initiated_event_id: i64,
    #[serde(default)]
    control: Option<String>,
}

impl RawSignalExternalFailed {
    fn convert(&self) -> SignalExternalWorkflowExecutionFailedEventAttributes {
        SignalExternalWorkflowExecutionFailedEventAttributes {
            cause: normalize_failed_cause(
                &self.cause,
                "SIGNAL_EXTERNAL_WORKFLOW_EXECUTION_FAILED_CAUSE_",
                &[
                    "UNKNOWN_EXTERNAL_WORKFLOW_EXECUTION",
                    "WORKFLOW_ALREADY_COMPLETED",
                ],
            ),
            decision_task_completed_event_id: self.decision_task_completed_event_id,
            initiated_event_id: self.initiated_event_id,
            workflow_execution: self.workflow_execution.as_ref().map(|e| e.convert()),
            control: decode_control(&self.control),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawExternalWorkflowSignaled {
    #[serde(default)]
    initiated_event_id: i64,
    #[serde(default)]
    domain: Option<String>,
    #[serde(default)]
    workflow_execution: Option<RawWorkflowExecution>,
    #[serde(default)]
    control: Option<String>,
}

impl RawExternalWorkflowSignaled {
    fn convert(&self) -> ExternalWorkflowExecutionSignaledEventAttributes {
        ExternalWorkflowExecutionSignaledEventAttributes {
            initiated_event_id: self.initiated_event_id,
            domain: self.domain.clone(),
            workflow_execution: self.workflow_execution.as_ref().map(|e| e.convert()),
            control: decode_control(&self.control),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawRequestCancelExternalInitiated {
    #[serde(default)]
    decision_task_completed_event_id: i64,
    #[serde(default)]
    domain: Option<String>,
    #[serde(default)]
    workflow_execution: Option<RawWorkflowExecution>,
    #[serde(default)]
    control: Option<String>,
    #[serde(default)]
    child_workflow_only: bool,
}

impl RawRequestCancelExternalInitiated {
    fn convert(&self) -> RequestCancelExternalWorkflowExecutionInitiatedEventAttributes {
        RequestCancelExternalWorkflowExecutionInitiatedEventAttributes {
            decision_task_completed_event_id: self.decision_task_completed_event_id,
            domain: self.domain.clone(),
            workflow_execution: self.workflow_execution.as_ref().map(|e| e.convert()),
            control: decode_control(&self.control),
            child_workflow_only: self.child_workflow_only,
        }
    }
}

/// `RequestCancelExternalWorkflowExecutionFailedEventAttributes` in the CLI's
/// Thrift JSON (Go `.gen/go/shared/shared.go`): `cause`,
/// `decisionTaskCompletedEventId`, `domain`, `workflowExecution`,
/// `initiatedEventId`, `control`. The Thrift `domain` is accepted but dropped:
/// the internal mirror does not model it, matching the gRPC pb→api conversion.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawRequestCancelExternalFailed {
    #[serde(default)]
    cause: Option<String>,
    #[serde(default)]
    decision_task_completed_event_id: i64,
    #[serde(default)]
    workflow_execution: Option<RawWorkflowExecution>,
    #[serde(default)]
    initiated_event_id: i64,
    #[serde(default)]
    control: Option<String>,
}

impl RawRequestCancelExternalFailed {
    fn convert(&self) -> RequestCancelExternalWorkflowExecutionFailedEventAttributes {
        RequestCancelExternalWorkflowExecutionFailedEventAttributes {
            cause: normalize_failed_cause(
                &self.cause,
                "CANCEL_EXTERNAL_WORKFLOW_EXECUTION_FAILED_CAUSE_",
                &[
                    "UNKNOWN_EXTERNAL_WORKFLOW_EXECUTION",
                    "WORKFLOW_ALREADY_COMPLETED",
                ],
            ),
            decision_task_completed_event_id: self.decision_task_completed_event_id,
            initiated_event_id: self.initiated_event_id,
            workflow_execution: self.workflow_execution.as_ref().map(|e| e.convert()),
            control: decode_control(&self.control),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawExternalWorkflowCancelRequested {
    #[serde(default)]
    initiated_event_id: i64,
    #[serde(default)]
    domain: Option<String>,
    #[serde(default)]
    workflow_execution: Option<RawWorkflowExecution>,
}

impl RawExternalWorkflowCancelRequested {
    fn convert(&self) -> ExternalWorkflowExecutionCancelRequestedEventAttributes {
        ExternalWorkflowExecutionCancelRequestedEventAttributes {
            initiated_event_id: self.initiated_event_id,
            domain: self.domain.clone(),
            workflow_execution: self.workflow_execution.as_ref().map(|e| e.convert()),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawWorkflowCancelRequested {
    #[serde(default)]
    cause: Option<String>,
    #[serde(default)]
    external_initiated_event_id: i64,
    #[serde(default)]
    external_workflow_execution: Option<RawWorkflowExecution>,
    #[serde(default)]
    identity: String,
}

impl RawWorkflowCancelRequested {
    fn convert(&self) -> WorkflowExecutionCancelRequestedEventAttributes {
        WorkflowExecutionCancelRequestedEventAttributes {
            cause: self.cause.clone(),
            external_initiated_event_id: self.external_initiated_event_id,
            external_workflow_execution: self
                .external_workflow_execution
                .as_ref()
                .map(|e| e.convert()),
            identity: self.identity.clone(),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawWorkflowCanceled {
    #[serde(default)]
    details: Option<String>,
    #[serde(default)]
    decision_task_completed_event_id: i64,
    #[serde(default)]
    identity: String,
}

impl RawWorkflowCanceled {
    fn convert(
        &self,
        event_id: i64,
    ) -> Result<WorkflowExecutionCanceledEventAttributes, JsonHistoryError> {
        Ok(WorkflowExecutionCanceledEventAttributes {
            details: decode_b64_opt("details", event_id, &self.details)?,
            decision_task_completed_event_id: self.decision_task_completed_event_id,
            identity: self.identity.clone(),
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawWorkflowTerminated {
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    details: Option<String>,
    #[serde(default)]
    identity: String,
}

impl RawWorkflowTerminated {
    fn convert(
        &self,
        event_id: i64,
    ) -> Result<WorkflowExecutionTerminatedEventAttributes, JsonHistoryError> {
        Ok(WorkflowExecutionTerminatedEventAttributes {
            reason: self.reason.clone(),
            details: decode_b64_opt("details", event_id, &self.details)?,
            identity: self.identity.clone(),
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
    fn cancel_requested_event_carries_external_initiated_event_id() {
        let json = r#"[
            {"eventId":5,"eventType":"WorkflowExecutionCancelRequested",
             "workflowExecutionCancelRequestedEventAttributes":{
                "cause":"testing",
                "externalInitiatedEventId":12,
                "externalWorkflowExecution":{"workflowId":"ext-wf","runId":"ext-run"},
                "identity":"cli"}}
        ]"#;
        let events = extract_history_from_json(json, 0).unwrap();
        assert_eq!(
            events[0].event_type,
            EventType::WorkflowExecutionCancelRequested
        );
        match &events[0].attributes {
            Some(EventAttributes::WorkflowExecutionCancelRequestedEventAttributes(a)) => {
                assert_eq!(a.cause.as_deref(), Some("testing"));
                assert_eq!(a.external_initiated_event_id, 12);
                let ext = a.external_workflow_execution.as_ref().unwrap();
                assert_eq!(ext.workflow_id, "ext-wf");
                assert_eq!(ext.run_id, "ext-run");
                assert_eq!(a.identity, "cli");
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

    /// CLI JSON that carries propagation headers on the started / scheduled
    /// events surfaces them on the internal mirrors (issue #39), base64-decoded
    /// like every other binary field.
    #[test]
    fn started_and_activity_scheduled_events_carry_headers() {
        // "dHJhY2U=" == b"trace"
        let json = r#"[
            {"eventId":1,"eventType":"WorkflowExecutionStarted",
             "workflowExecutionStartedEventAttributes":{
                "workflowType":{"name":"HeaderWorkflow"},
                "taskList":{"name":"tl"},
                "executionStartToCloseTimeoutSeconds":60,
                "taskStartToCloseTimeoutSeconds":10,
                "identity":"cli",
                "header":{"fields":{"traceparent":"dHJhY2U="}}}},
            {"eventId":6,"eventType":"ActivityTaskScheduled",
             "activityTaskScheduledEventAttributes":{
                "activityId":"0","activityType":{"name":"main.doThing"},
                "taskList":{"name":"tl"},"decisionTaskCompletedEventId":4,
                "header":{"fields":{"traceparent":"dHJhY2U="}}}}
        ]"#;
        let events = extract_history_from_json(json, 0).unwrap();
        match &events[0].attributes {
            Some(EventAttributes::WorkflowExecutionStartedEventAttributes(a)) => {
                let header = a.header.as_ref().expect("started header parsed");
                assert_eq!(header.fields.get("traceparent"), Some(&b"trace".to_vec()));
            }
            other => panic!("unexpected attributes: {other:?}"),
        }
        match &events[1].attributes {
            Some(EventAttributes::ActivityTaskScheduledEventAttributes(a)) => {
                let header = a.header.as_ref().expect("scheduled header parsed");
                assert_eq!(header.fields.get("traceparent"), Some(&b"trace".to_vec()));
            }
            other => panic!("unexpected attributes: {other:?}"),
        }
    }

    #[test]
    fn started_event_carries_memo_search_attributes_and_retry_policy() {
        let json = r#"[
            {"eventId":1,"eventType":"WorkflowExecutionStarted",
             "workflowExecutionStartedEventAttributes":{
                "workflowType":{"name":"MemoWorkflow"},
                "taskList":{"name":"tl"},
                "input":"aGk=",
                "executionStartToCloseTimeoutSeconds":60,
                "taskStartToCloseTimeoutSeconds":10,
                "identity":"cli",
                "initiator":"CronSchedule",
                "continuedExecutionRunId":"run-prev",
                "lastCompletionResult":"AQ==",
                "parentWorkflowDomain":"parent-domain",
                "parentWorkflowExecution":{"workflowId":"parent-wf","runId":"parent-run"},
                "expirationTimestamp":123456,
                "retryPolicy":{"initialIntervalInSeconds":1,"backoffCoefficient":2.0,
                    "maximumIntervalInSeconds":10,"maximumAttempts":5,
                    "nonRetriableErrorReasons":["BadThing"],"expirationIntervalInSeconds":100},
                "memo":{"fields":{"branch":"Ag=="}},
                "searchAttributes":{"indexedFields":{"CustomKey":"Aw=="}}}}
        ]"#;
        let events = extract_history_from_json(json, 0).unwrap();
        match &events[0].attributes {
            Some(EventAttributes::WorkflowExecutionStartedEventAttributes(a)) => {
                assert_eq!(a.memo.as_ref().unwrap().fields["branch"], b"\x02");
                assert_eq!(
                    a.search_attributes.as_ref().unwrap().indexed_fields["CustomKey"],
                    b"\x03"
                );
                let rp = a.retry_policy.as_ref().unwrap();
                assert_eq!(rp.maximum_attempts, 5);
                assert_eq!(rp.non_retryable_error_types, vec!["BadThing".to_string()]);
                assert_eq!(a.last_completion_result.as_deref(), Some(&b"\x01"[..]));
                assert_eq!(a.initiator, Some(ContinueAsNewInitiator::CronSchedule));
                assert_eq!(a.continued_execution_run_id.as_deref(), Some("run-prev"));
                assert_eq!(a.parent_workflow_domain.as_deref(), Some("parent-domain"));
                assert_eq!(a.expiration_timestamp, Some(123456));
                let parent = a.parent_workflow_execution.as_ref().unwrap();
                assert_eq!(parent.workflow_id, "parent-wf");
                assert_eq!(parent.run_id, "parent-run");
            }
            other => panic!("unexpected attributes: {other:?}"),
        }
    }

    #[test]
    fn converts_child_workflow_lifecycle_events() {
        let json = r#"[
            {"eventId":5,"eventType":"StartChildWorkflowExecutionInitiated",
             "startChildWorkflowExecutionInitiatedEventAttributes":{
                "domain":"d","workflowId":"child-1","workflowType":{"name":"ChildFlow"},
                "taskList":{"name":"tl"},"input":"AQ==","decisionTaskCompletedEventId":4}},
            {"eventId":6,"eventType":"ChildWorkflowExecutionStarted",
             "childWorkflowExecutionStartedEventAttributes":{
                "workflowExecution":{"workflowId":"child-1","runId":"child-run"},
                "workflowType":{"name":"ChildFlow"},"initiatedEventId":5}},
            {"eventId":7,"eventType":"ChildWorkflowExecutionCompleted",
             "childWorkflowExecutionCompletedEventAttributes":{
                "result":"Ag==","initiatedEventId":5,"startedEventId":6,
                "workflowType":{"name":"ChildFlow"}}}
        ]"#;
        let events = extract_history_from_json(json, 0).unwrap();
        assert_eq!(events.len(), 3);
        match &events[0].attributes {
            Some(EventAttributes::StartChildWorkflowExecutionInitiatedEventAttributes(a)) => {
                assert_eq!(a.workflow_id, "child-1");
                assert_eq!(a.workflow_type.as_ref().unwrap().name, "ChildFlow");
                assert_eq!(a.input.as_deref(), Some(&b"\x01"[..]));
            }
            other => panic!("unexpected attributes: {other:?}"),
        }
        match &events[1].attributes {
            Some(EventAttributes::ChildWorkflowExecutionStartedEventAttributes(a)) => {
                assert_eq!(a.initiated_event_id, 5);
                assert_eq!(a.workflow_execution.as_ref().unwrap().run_id, "child-run");
            }
            other => panic!("unexpected attributes: {other:?}"),
        }
        match &events[2].attributes {
            Some(EventAttributes::ChildWorkflowExecutionCompletedEventAttributes(a)) => {
                assert_eq!(a.result.as_deref(), Some(&b"\x02"[..]));
                assert_eq!(a.started_event_id, 6);
            }
            other => panic!("unexpected attributes: {other:?}"),
        }
    }

    #[test]
    fn converts_child_workflow_terminal_events() {
        let json = r#"[
            {"eventId":8,"eventType":"ChildWorkflowExecutionFailed",
             "childWorkflowExecutionFailedEventAttributes":{
                "workflowExecution":{"workflowId":"child-1","runId":"child-run"},
                "workflowType":{"name":"ChildFlow"},"reason":"boom","details":"AQI=",
                "initiatedEventId":5,"startedEventId":6}},
            {"eventId":9,"eventType":"ChildWorkflowExecutionTimedOut",
             "childWorkflowExecutionTimedOutEventAttributes":{
                "workflowExecution":{"workflowId":"child-1","runId":"child-run"},
                "workflowType":{"name":"ChildFlow"},"timeoutType":"SCHEDULE_TO_CLOSE",
                "initiatedEventId":5,"startedEventId":6,"domain":"d"}},
            {"eventId":10,"eventType":"ChildWorkflowExecutionCanceled",
             "childWorkflowExecutionCanceledEventAttributes":{
                "workflowExecution":{"workflowId":"child-1","runId":"child-run"},
                "workflowType":{"name":"ChildFlow"},"details":"Aw==",
                "initiatedEventId":5,"startedEventId":6,"domain":"d"}},
            {"eventId":11,"eventType":"ChildWorkflowExecutionTerminated",
             "childWorkflowExecutionTerminatedEventAttributes":{
                "workflowExecution":{"workflowId":"child-1","runId":"child-run"},
                "workflowType":{"name":"ChildFlow"},
                "initiatedEventId":5,"startedEventId":6,"domain":"d"}}
        ]"#;
        let events = extract_history_from_json(json, 0).unwrap();
        assert_eq!(events.len(), 4);
        match &events[0].attributes {
            Some(EventAttributes::ChildWorkflowExecutionFailedEventAttributes(a)) => {
                assert_eq!(a.reason.as_deref(), Some("boom"));
                assert_eq!(a.details.as_deref(), Some(&b"\x01\x02"[..]));
                assert_eq!(a.initiated_event_id, 5);
                assert_eq!(a.started_event_id, 6);
                assert_eq!(a.workflow_execution.as_ref().unwrap().run_id, "child-run");
                assert_eq!(a.workflow_type.as_ref().unwrap().name, "ChildFlow");
            }
            other => panic!("unexpected attributes: {other:?}"),
        }
        match &events[1].attributes {
            Some(EventAttributes::ChildWorkflowExecutionTimedOutEventAttributes(a)) => {
                assert_eq!(a.timeout_type, TimeoutType::ScheduleToClose);
                assert_eq!(a.domain.as_deref(), Some("d"));
                assert_eq!(a.started_event_id, 6);
            }
            other => panic!("unexpected attributes: {other:?}"),
        }
        match &events[2].attributes {
            Some(EventAttributes::ChildWorkflowExecutionCanceledEventAttributes(a)) => {
                assert_eq!(a.details.as_deref(), Some(&b"\x03"[..]));
                assert_eq!(a.domain.as_deref(), Some("d"));
                assert_eq!(a.initiated_event_id, 5);
            }
            other => panic!("unexpected attributes: {other:?}"),
        }
        match &events[3].attributes {
            Some(EventAttributes::ChildWorkflowExecutionTerminatedEventAttributes(a)) => {
                assert_eq!(a.domain.as_deref(), Some("d"));
                assert_eq!(
                    a.workflow_execution.as_ref().unwrap().workflow_id,
                    "child-1"
                );
                assert_eq!(a.started_event_id, 6);
            }
            other => panic!("unexpected attributes: {other:?}"),
        }
    }

    #[test]
    fn converts_external_signal_and_cancel_events() {
        let json = r#"[
            {"eventId":5,"eventType":"SignalExternalWorkflowExecutionInitiated",
             "signalExternalWorkflowExecutionInitiatedEventAttributes":{
                "decisionTaskCompletedEventId":4,"domain":"d",
                "workflowExecution":{"workflowId":"other-wf","runId":"other-run"},
                "signalName":"go","input":"AQ==","childWorkflowOnly":false}},
            {"eventId":6,"eventType":"ExternalWorkflowExecutionSignaled",
             "externalWorkflowExecutionSignaledEventAttributes":{
                "initiatedEventId":5,"domain":"d",
                "workflowExecution":{"workflowId":"other-wf","runId":"other-run"}}},
            {"eventId":7,"eventType":"RequestCancelExternalWorkflowExecutionInitiated",
             "requestCancelExternalWorkflowExecutionInitiatedEventAttributes":{
                "decisionTaskCompletedEventId":4,"domain":"d",
                "workflowExecution":{"workflowId":"other-wf","runId":"other-run"}}},
            {"eventId":8,"eventType":"ExternalWorkflowExecutionCancelRequested",
             "externalWorkflowExecutionCancelRequestedEventAttributes":{
                "initiatedEventId":7,"domain":"d",
                "workflowExecution":{"workflowId":"other-wf","runId":"other-run"}}}
        ]"#;
        let events = extract_history_from_json(json, 0).unwrap();
        assert_eq!(events.len(), 4);
        match &events[0].attributes {
            Some(EventAttributes::SignalExternalWorkflowExecutionInitiatedEventAttributes(a)) => {
                assert_eq!(a.workflow_id, "other-wf");
                assert_eq!(a.run_id.as_deref(), Some("other-run"));
                assert_eq!(a.signal_name, "go");
                assert_eq!(a.input.as_deref(), Some(&b"\x01"[..]));
            }
            other => panic!("unexpected attributes: {other:?}"),
        }
        assert!(matches!(
            events[1].attributes,
            Some(EventAttributes::ExternalWorkflowExecutionSignaledEventAttributes(_))
        ));
        assert!(matches!(
            events[2].attributes,
            Some(
                EventAttributes::RequestCancelExternalWorkflowExecutionInitiatedEventAttributes(_)
            )
        ));
        assert!(matches!(
            events[3].attributes,
            Some(EventAttributes::ExternalWorkflowExecutionCancelRequestedEventAttributes(_))
        ));
    }

    /// The three *Failed event types the loader previously rejected outright
    /// (#155). Field mapping: Thrift-JSON cause enum names normalize to the
    /// string the gRPC pb→api path stores, and base64 `control` decodes to the
    /// worker-generated UTF-8 id per #146's convention. `"c2lnLTA="` ==
    /// b"sig-0", `"Y2FuY2VsLTA="` == b"cancel-0", `"MA=="` == b"0".
    #[test]
    fn converts_failed_external_and_child_start_events() {
        let json = r#"[
            {"eventId":6,"eventType":"SignalExternalWorkflowExecutionFailed",
             "signalExternalWorkflowExecutionFailedEventAttributes":{
                "cause":"UNKNOWN_EXTERNAL_WORKFLOW_EXECUTION",
                "decisionTaskCompletedEventId":4,"domain":"d",
                "workflowExecution":{"workflowId":"other-wf","runId":"other-run"},
                "initiatedEventId":5,"control":"c2lnLTA="}},
            {"eventId":8,"eventType":"RequestCancelExternalWorkflowExecutionFailed",
             "requestCancelExternalWorkflowExecutionFailedEventAttributes":{
                "cause":"WORKFLOW_ALREADY_COMPLETED",
                "decisionTaskCompletedEventId":4,"domain":"d",
                "workflowExecution":{"workflowId":"other-wf","runId":"other-run"},
                "initiatedEventId":7,"control":"Y2FuY2VsLTA="}},
            {"eventId":10,"eventType":"StartChildWorkflowExecutionFailed",
             "startChildWorkflowExecutionFailedEventAttributes":{
                "domain":"d","workflowId":"child-1","workflowType":{"name":"ChildFlow"},
                "cause":"WORKFLOW_ALREADY_RUNNING","control":"MA==",
                "initiatedEventId":9,"decisionTaskCompletedEventId":4}}
        ]"#;
        let events = extract_history_from_json(json, 0).unwrap();
        assert_eq!(events.len(), 3);

        assert_eq!(
            events[0].event_type,
            EventType::SignalExternalWorkflowExecutionFailed
        );
        match &events[0].attributes {
            Some(EventAttributes::SignalExternalWorkflowExecutionFailedEventAttributes(a)) => {
                assert_eq!(
                    a.cause.as_deref(),
                    Some("SIGNAL_EXTERNAL_WORKFLOW_EXECUTION_FAILED_CAUSE_UNKNOWN_EXTERNAL_WORKFLOW_EXECUTION")
                );
                assert_eq!(a.decision_task_completed_event_id, 4);
                assert_eq!(a.initiated_event_id, 5);
                let we = a.workflow_execution.as_ref().unwrap();
                assert_eq!(we.workflow_id, "other-wf");
                assert_eq!(we.run_id, "other-run");
                assert_eq!(a.control.as_deref(), Some("sig-0"));
            }
            other => panic!("unexpected attributes: {other:?}"),
        }

        assert_eq!(
            events[1].event_type,
            EventType::RequestCancelExternalWorkflowExecutionFailed
        );
        match &events[1].attributes {
            Some(EventAttributes::RequestCancelExternalWorkflowExecutionFailedEventAttributes(
                a,
            )) => {
                assert_eq!(
                    a.cause.as_deref(),
                    Some("CANCEL_EXTERNAL_WORKFLOW_EXECUTION_FAILED_CAUSE_WORKFLOW_ALREADY_COMPLETED")
                );
                assert_eq!(a.decision_task_completed_event_id, 4);
                assert_eq!(a.initiated_event_id, 7);
                let we = a.workflow_execution.as_ref().unwrap();
                assert_eq!(we.workflow_id, "other-wf");
                assert_eq!(a.control.as_deref(), Some("cancel-0"));
            }
            other => panic!("unexpected attributes: {other:?}"),
        }

        assert_eq!(
            events[2].event_type,
            EventType::StartChildWorkflowExecutionFailed
        );
        match &events[2].attributes {
            Some(EventAttributes::StartChildWorkflowExecutionFailedEventAttributes(a)) => {
                assert_eq!(a.domain, "d");
                assert_eq!(a.workflow_id, "child-1");
                assert_eq!(a.workflow_type.as_ref().unwrap().name, "ChildFlow");
                assert_eq!(
                    a.cause.as_deref(),
                    Some("CHILD_WORKFLOW_EXECUTION_FAILED_CAUSE_WORKFLOW_ALREADY_RUNNING")
                );
                assert_eq!(a.control.as_deref(), Some("0"));
                assert_eq!(a.initiated_event_id, 9);
                assert_eq!(a.decision_task_completed_event_id, 4);
            }
            other => panic!("unexpected attributes: {other:?}"),
        }
    }

    /// A cause name the loader does not recognize — including Thrift's numeric
    /// fallback for out-of-range enum values — is kept verbatim rather than
    /// prefixed or dropped; absent cause/control/execution fields stay absent.
    #[test]
    fn unknown_failed_cause_kept_verbatim_and_absent_fields_stay_absent() {
        let json = r#"[
            {"eventId":6,"eventType":"SignalExternalWorkflowExecutionFailed",
             "signalExternalWorkflowExecutionFailedEventAttributes":{
                "cause":"5","initiatedEventId":5}},
            {"eventId":8,"eventType":"StartChildWorkflowExecutionFailed",
             "startChildWorkflowExecutionFailedEventAttributes":{
                "workflowId":"child-1","initiatedEventId":7}}
        ]"#;
        let events = extract_history_from_json(json, 0).unwrap();
        match &events[0].attributes {
            Some(EventAttributes::SignalExternalWorkflowExecutionFailedEventAttributes(a)) => {
                assert_eq!(a.cause.as_deref(), Some("5"));
                assert_eq!(a.control, None);
                assert_eq!(a.workflow_execution, None);
            }
            other => panic!("unexpected attributes: {other:?}"),
        }
        match &events[1].attributes {
            Some(EventAttributes::StartChildWorkflowExecutionFailedEventAttributes(a)) => {
                assert_eq!(a.cause, None);
                assert_eq!(a.control, None);
                assert_eq!(a.workflow_id, "child-1");
                assert_eq!(a.initiated_event_id, 7);
            }
            other => panic!("unexpected attributes: {other:?}"),
        }
    }

    #[test]
    fn converts_workflow_cancel_and_terminate_events() {
        let json = r#"[
            {"eventId":5,"eventType":"WorkflowExecutionCancelRequested",
             "workflowExecutionCancelRequestedEventAttributes":{
                "cause":"user request","identity":"cli",
                "externalWorkflowExecution":{"workflowId":"ext-wf","runId":"ext-run"}}},
            {"eventId":6,"eventType":"WorkflowExecutionCanceled",
             "workflowExecutionCanceledEventAttributes":{
                "decisionTaskCompletedEventId":4,"details":"AQ==","identity":"cli"}},
            {"eventId":7,"eventType":"WorkflowExecutionTerminated",
             "workflowExecutionTerminatedEventAttributes":{
                "reason":"stopped","details":"Ag==","identity":"admin"}}
        ]"#;
        let events = extract_history_from_json(json, 0).unwrap();
        assert_eq!(events.len(), 3);
        match &events[0].attributes {
            Some(EventAttributes::WorkflowExecutionCancelRequestedEventAttributes(a)) => {
                assert_eq!(a.cause.as_deref(), Some("user request"));
                assert_eq!(
                    a.external_workflow_execution.as_ref().unwrap().workflow_id,
                    "ext-wf"
                );
            }
            other => panic!("unexpected attributes: {other:?}"),
        }
        match &events[1].attributes {
            Some(EventAttributes::WorkflowExecutionCanceledEventAttributes(a)) => {
                assert_eq!(a.details.as_deref(), Some(&b"\x01"[..]));
            }
            other => panic!("unexpected attributes: {other:?}"),
        }
        match &events[2].attributes {
            Some(EventAttributes::WorkflowExecutionTerminatedEventAttributes(a)) => {
                assert_eq!(a.reason.as_deref(), Some("stopped"));
                assert_eq!(a.details.as_deref(), Some(&b"\x02"[..]));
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

    /// The CLI base64-encodes `control` (Thrift binary), but the gRPC pb→api
    /// path yields the UTF-8 id (`"sig-0"`), and control-based signal/cancel
    /// replay correlation keys state machines by that id. The loader must
    /// therefore decode base64 control back to the UTF-8 string on every
    /// control carrier it parses (#146). `"c2lnLTA="` == b"sig-0",
    /// `"Y2FuY2VsLTA="` == b"cancel-0", `"MA=="` == b"0".
    #[test]
    fn base64_control_fields_decode_to_utf8_ids() {
        let json = r#"[
            {"eventId":5,"eventType":"SignalExternalWorkflowExecutionInitiated",
             "signalExternalWorkflowExecutionInitiatedEventAttributes":{
                "decisionTaskCompletedEventId":4,
                "workflowExecution":{"workflowId":"other-wf"},
                "signalName":"go","control":"c2lnLTA="}},
            {"eventId":6,"eventType":"ExternalWorkflowExecutionSignaled",
             "externalWorkflowExecutionSignaledEventAttributes":{
                "initiatedEventId":5,"control":"c2lnLTA="}},
            {"eventId":7,"eventType":"RequestCancelExternalWorkflowExecutionInitiated",
             "requestCancelExternalWorkflowExecutionInitiatedEventAttributes":{
                "decisionTaskCompletedEventId":4,
                "workflowExecution":{"workflowId":"other-wf"},
                "control":"Y2FuY2VsLTA="}},
            {"eventId":8,"eventType":"StartChildWorkflowExecutionInitiated",
             "startChildWorkflowExecutionInitiatedEventAttributes":{
                "domain":"d","workflowId":"child-1","workflowType":{"name":"ChildFlow"},
                "decisionTaskCompletedEventId":4,"control":"MA=="}}
        ]"#;
        let events = extract_history_from_json(json, 0).unwrap();
        match &events[0].attributes {
            Some(EventAttributes::SignalExternalWorkflowExecutionInitiatedEventAttributes(a)) => {
                assert_eq!(a.control.as_deref(), Some("sig-0"));
            }
            other => panic!("unexpected attributes: {other:?}"),
        }
        match &events[1].attributes {
            Some(EventAttributes::ExternalWorkflowExecutionSignaledEventAttributes(a)) => {
                assert_eq!(a.control.as_deref(), Some("sig-0"));
            }
            other => panic!("unexpected attributes: {other:?}"),
        }
        match &events[2].attributes {
            Some(
                EventAttributes::RequestCancelExternalWorkflowExecutionInitiatedEventAttributes(a),
            ) => {
                assert_eq!(a.control.as_deref(), Some("cancel-0"));
            }
            other => panic!("unexpected attributes: {other:?}"),
        }
        match &events[3].attributes {
            Some(EventAttributes::StartChildWorkflowExecutionInitiatedEventAttributes(a)) => {
                assert_eq!(a.control.as_deref(), Some("0"));
            }
            other => panic!("unexpected attributes: {other:?}"),
        }
    }

    /// A control payload whose base64 decodes to non-UTF-8 bytes — or that is
    /// not base64 at all — is kept verbatim: lossless, and never a
    /// worker-generated id, so correlation semantics are unchanged (#146).
    #[test]
    fn undecodable_control_fields_are_kept_verbatim() {
        // "//4=" decodes to [0xFF, 0xFE], which is not valid UTF-8; "sig-0"
        // is not valid base64 ('-' is outside the standard alphabet).
        let json = r#"[
            {"eventId":5,"eventType":"SignalExternalWorkflowExecutionInitiated",
             "signalExternalWorkflowExecutionInitiatedEventAttributes":{
                "decisionTaskCompletedEventId":4,
                "workflowExecution":{"workflowId":"other-wf"},
                "signalName":"go","control":"//4="}},
            {"eventId":7,"eventType":"RequestCancelExternalWorkflowExecutionInitiated",
             "requestCancelExternalWorkflowExecutionInitiatedEventAttributes":{
                "decisionTaskCompletedEventId":4,
                "workflowExecution":{"workflowId":"other-wf"},
                "control":"sig-0"}},
            {"eventId":8,"eventType":"SignalExternalWorkflowExecutionInitiated",
             "signalExternalWorkflowExecutionInitiatedEventAttributes":{
                "decisionTaskCompletedEventId":4,
                "workflowExecution":{"workflowId":"other-wf"},
                "signalName":"go"}}
        ]"#;
        let events = extract_history_from_json(json, 0).unwrap();
        match &events[0].attributes {
            Some(EventAttributes::SignalExternalWorkflowExecutionInitiatedEventAttributes(a)) => {
                assert_eq!(a.control.as_deref(), Some("//4="));
            }
            other => panic!("unexpected attributes: {other:?}"),
        }
        match &events[1].attributes {
            Some(
                EventAttributes::RequestCancelExternalWorkflowExecutionInitiatedEventAttributes(a),
            ) => {
                assert_eq!(a.control.as_deref(), Some("sig-0"));
            }
            other => panic!("unexpected attributes: {other:?}"),
        }
        // An absent control stays absent.
        match &events[2].attributes {
            Some(EventAttributes::SignalExternalWorkflowExecutionInitiatedEventAttributes(a)) => {
                assert_eq!(a.control, None);
            }
            other => panic!("unexpected attributes: {other:?}"),
        }
    }

    fn err_display_contains(needle: &str, err: &JsonHistoryError) -> bool {
        err.to_string().contains(needle)
    }
}
