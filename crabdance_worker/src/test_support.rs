//! Shared [`WorkflowService`] test double (#132).
//!
//! The `WorkflowService` trait has ~30 methods, but a typical worker test cares
//! about one or two of them. Hand-rolling the full trait per test meant every
//! new service method forced edits across every test file. Instead, tests
//! implement [`WorkflowServiceStub`] — a mirror trait in which **every method
//! has a default body that panics with `unimplemented!`** — overriding only the
//! methods the test exercises, and wrap the double in [`Stubbed`] to obtain a
//! real [`WorkflowService`].
//!
//! ```ignore
//! use crabdance_worker::test_support::{Stubbed, WorkflowServiceStub};
//!
//! #[derive(Default)]
//! struct RecordingService { /* ... */ }
//!
//! #[async_trait::async_trait]
//! impl WorkflowServiceStub for RecordingService {
//!     async fn respond_decision_task_completed(
//!         &self,
//!         request: RespondDecisionTaskCompletedRequest,
//!     ) -> Result<RespondDecisionTaskCompletedResponse, TransportError> {
//!         // record + respond
//!         # unimplemented!()
//!     }
//! }
//!
//! let service = std::sync::Arc::new(Stubbed(RecordingService::default()));
//! // `service` coerces to Arc<dyn WorkflowService<Error = TransportError> + Send + Sync>,
//! // and `service.some_inherent_method()` still reaches RecordingService via Deref.
//! ```
//!
//! Adding a method to `WorkflowService` now only requires adding one line to
//! the `workflow_service_stub!` invocation below — no test file changes.
//!
//! The module is compiled for this crate's own unit tests via `cfg(test)` and
//! exposed to integration tests (`tests/*.rs`) through the `test-support`
//! feature, which the crate enables for its own dev targets with a
//! self-referential `[dev-dependencies]` entry.

use std::ops::Deref;

use crabdance_core::TransportError;
use crabdance_proto::workflow_service::*;

/// Adapter that turns any [`WorkflowServiceStub`] into a [`WorkflowService`]
/// with `Error = TransportError` by delegating every method to the inner stub.
///
/// The inner double stays reachable both as the public `.0` field and through
/// `Deref`, so `Arc<Stubbed<S>>` call sites can invoke the double's inherent
/// helpers (recorders, counters, …) directly.
pub struct Stubbed<S>(pub S);

impl<S> Deref for Stubbed<S> {
    type Target = S;

    fn deref(&self) -> &S {
        &self.0
    }
}

/// Generates the [`WorkflowServiceStub`] mirror trait (all methods defaulting
/// to `unimplemented!`) and the delegating [`WorkflowService`] impl for
/// [`Stubbed`] from a single method list, keeping the two in lockstep.
macro_rules! workflow_service_stub {
    ($( $method:ident($req:ty) -> $resp:ty; )+) => {
        /// Mirror of [`WorkflowService`] whose methods all default to
        /// `unimplemented!`. Test doubles implement this trait, overriding only
        /// the methods the test exercises, then wrap themselves in [`Stubbed`].
        #[async_trait::async_trait]
        pub trait WorkflowServiceStub: Send + Sync {
            $(
                async fn $method(&self, _request: $req) -> Result<$resp, TransportError> {
                    unimplemented!(concat!(
                        "WorkflowService::",
                        stringify!($method),
                        " is not stubbed for this test double",
                    ))
                }
            )+
        }

        #[async_trait::async_trait]
        impl<S: WorkflowServiceStub> WorkflowService for Stubbed<S> {
            type Error = TransportError;

            $(
                async fn $method(&self, request: $req) -> Result<$resp, TransportError> {
                    self.0.$method(request).await
                }
            )+
        }
    };
}

workflow_service_stub! {
    start_workflow_execution(StartWorkflowExecutionRequest) -> StartWorkflowExecutionResponse;
    signal_workflow_execution(SignalWorkflowExecutionRequest) -> SignalWorkflowExecutionResponse;
    signal_with_start_workflow_execution(SignalWithStartWorkflowExecutionRequest) -> StartWorkflowExecutionResponse;
    request_cancel_workflow_execution(RequestCancelWorkflowExecutionRequest) -> RequestCancelWorkflowExecutionResponse;
    terminate_workflow_execution(TerminateWorkflowExecutionRequest) -> TerminateWorkflowExecutionResponse;
    query_workflow(QueryWorkflowRequest) -> QueryWorkflowResponse;
    poll_for_decision_task(PollForDecisionTaskRequest) -> PollForDecisionTaskResponse;
    respond_decision_task_completed(RespondDecisionTaskCompletedRequest) -> RespondDecisionTaskCompletedResponse;
    respond_decision_task_failed(RespondDecisionTaskFailedRequest) -> RespondDecisionTaskFailedResponse;
    respond_query_task_completed(RespondQueryTaskCompletedRequest) -> RespondQueryTaskCompletedResponse;
    poll_for_activity_task(PollForActivityTaskRequest) -> PollForActivityTaskResponse;
    record_activity_task_heartbeat(RecordActivityTaskHeartbeatRequest) -> RecordActivityTaskHeartbeatResponse;
    respond_activity_task_completed(RespondActivityTaskCompletedRequest) -> RespondActivityTaskCompletedResponse;
    respond_activity_task_failed(RespondActivityTaskFailedRequest) -> RespondActivityTaskFailedResponse;
    respond_activity_task_canceled(RespondActivityTaskCanceledRequest) -> RespondActivityTaskCanceledResponse;
    get_workflow_execution_history(GetWorkflowExecutionHistoryRequest) -> GetWorkflowExecutionHistoryResponse;
    describe_workflow_execution(DescribeWorkflowExecutionRequest) -> DescribeWorkflowExecutionResponse;
    list_open_workflow_executions(ListOpenWorkflowExecutionsRequest) -> ListOpenWorkflowExecutionsResponse;
    list_closed_workflow_executions(ListClosedWorkflowExecutionsRequest) -> ListClosedWorkflowExecutionsResponse;
    register_domain(RegisterDomainRequest) -> ();
    describe_domain(DescribeDomainRequest) -> DescribeDomainResponse;
    update_domain(UpdateDomainRequest) -> UpdateDomainResponse;
    failover_domain(FailoverDomainRequest) -> FailoverDomainResponse;
    respond_activity_task_completed_by_id(RespondActivityTaskCompletedByIdRequest) -> RespondActivityTaskCompletedByIdResponse;
    respond_activity_task_failed_by_id(RespondActivityTaskFailedByIdRequest) -> RespondActivityTaskFailedByIdResponse;
    respond_activity_task_canceled_by_id(RespondActivityTaskCanceledByIdRequest) -> RespondActivityTaskCanceledByIdResponse;
    record_activity_task_heartbeat_by_id(RecordActivityTaskHeartbeatByIdRequest) -> RecordActivityTaskHeartbeatByIdResponse;
    scan_workflow_executions(ScanWorkflowExecutionsRequest) -> ScanWorkflowExecutionsResponse;
    count_workflow_executions(CountWorkflowExecutionsRequest) -> CountWorkflowExecutionsResponse;
    get_search_attributes(GetSearchAttributesRequest) -> GetSearchAttributesResponse;
    reset_workflow_execution(ResetWorkflowExecutionRequest) -> ResetWorkflowExecutionResponse;
    describe_task_list(DescribeTaskListRequest) -> DescribeTaskListResponse;
    refresh_workflow_tasks(RefreshWorkflowTasksRequest) -> RefreshWorkflowTasksResponse;
}
