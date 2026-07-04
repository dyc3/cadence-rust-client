//! gRPC client implementation for Cadence workflow service.
//!
//! This module provides the gRPC-based client for communicating with the
//! Cadence server using protocol buffers.

use std::time::Duration;

use async_trait::async_trait;
use crabdance_proto::generated::domain_api_client::DomainApiClient;
use crabdance_proto::generated::visibility_api_client::VisibilityApiClient;
use crabdance_proto::generated::worker_api_client::WorkerApiClient;
use crabdance_proto::generated::workflow_api_client::WorkflowApiClient;
use crabdance_proto::workflow_service::*;
use tonic::metadata::{Ascii, MetadataValue};
use tonic::transport::Channel;
use tonic::{Request, Status};

use crate::auth::{AuthInterceptor, BoxedAuthProvider};
use crate::client::FeatureFlags;
use crate::error::TransportError;
use crate::retry::retry_unary;
use crate::server_error::transport_error_from_status;

/// Retry time budget for unary RPCs. Matches the short unary `grpc-timeout`
/// ([`DEFAULT_RPC_TIMEOUT_HEADER`], 10s) sent on the wire, so the exponential
/// backoff stops retrying at the same deadline the server would abort the call.
const UNARY_RETRY_BUDGET: Duration = Duration::from_secs(10);

/// Invoke a unary RPC through the transient-error retry layer.
///
/// Clones the target sub-client and the (protobuf) request for each attempt so
/// the retry loop can re-issue the call, and decodes typed server errors from
/// the gRPC status. Evaluates to `Result<InnerResponse, TransportError>`.
macro_rules! retry_call {
    ($self:ident . $field:ident . $method:ident ( $req:expr )) => {
        retry_unary(UNARY_RETRY_BUDGET, || {
            let mut client = $self.$field.clone();
            let request = $req.clone();
            async move { client.$method(request).await }
        })
        .await
    };
}

/// Header carrying the client library (SDK) version. The Cadence server keys on
/// this exact name for version gating. Matches the Go client's
/// `libraryVersionHeaderName`.
const LIBRARY_VERSION_HEADER: &str = "cadence-client-library-version";

/// Header carrying the client feature version. Matches the Go client's
/// `featureVersionHeaderName`.
const FEATURE_VERSION_HEADER: &str = "cadence-client-feature-version";

/// Header carrying the client implementation name. Matches the Go client's
/// `clientImplHeaderName`.
const CLIENT_NAME_HEADER: &str = "cadence-client-name";

/// Header carrying the JSON-encoded client feature flags. Matches the Go
/// client's `clientFeatureFlagsHeaderName`.
const FEATURE_FLAGS_HEADER: &str = "cadence-client-feature-flags";

/// Library version sent to Cadence server in headers
const LIBRARY_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Feature version indicating the high-level workflow behaviors this client
/// supports. Kept in sync with the Go client's `FeatureVersion` (`1.7.0`) so the
/// server negotiates the same feature set.
const FEATURE_VERSION: &str = "1.7.0";

/// Client implementation identifier. Analogous to the Go client's `"uber-go"`.
const CLIENT_IMPL_NAME: &str = "cadence-rust";

/// Standard gRPC metadata key carrying the per-call deadline (YARPC reads this
/// as the request TTL).
const GRPC_TIMEOUT_HEADER: &str = "grpc-timeout";

/// Default per-call `grpc-timeout` for unary RPCs. Mirrors the Go client's
/// `defaultRPCTimeout` (10s) in `cadence-go-client/internal/internal_utils.go`.
/// The value is in gRPC timeout format (`<value><unit>`; `S` = seconds).
const DEFAULT_RPC_TIMEOUT_HEADER: &str = "10S";

/// Long-poll `grpc-timeout` for `PollForDecisionTask`, `PollForActivityTask`,
/// and history-wait `GetWorkflowExecutionHistory`. Mirrors Go's
/// `pollTaskServiceTimeOut` (150s = server long-poll of 2m plus delta) in
/// `cadence-go-client/internal/internal_task_pollers.go`. These calls MUST NOT
/// inherit the short unary default, otherwise the client would abort them well
/// before the server's long-poll TTL.
const LONG_POLL_TIMEOUT_HEADER: &str = "150S";

/// Go-compatible wire representation of the client feature flags.
///
/// Serialized to JSON and sent in the `cadence-client-feature-flags` header.
/// Only the flags the server understands are placed on the wire; client-only
/// flags are dropped, mirroring Go's `fromInternalFeatureFlags`.
#[derive(serde::Serialize)]
#[serde(rename_all = "PascalCase")]
struct WireFeatureFlags {
    workflow_execution_already_completed_error_enabled: bool,
}

/// Serialize feature flags into the Go-compatible JSON header value, e.g.
/// `{"WorkflowExecutionAlreadyCompletedErrorEnabled":true}`.
fn serialize_feature_flags(feature_flags: FeatureFlags) -> String {
    let wire = WireFeatureFlags {
        workflow_execution_already_completed_error_enabled: feature_flags
            .workflow_execution_already_completed_error_enabled,
    };
    // The struct is trivially serializable; fall back to an empty object if
    // serialization ever fails, matching Go's empty-string fallback intent.
    serde_json::to_string(&wire).unwrap_or_else(|_| "{}".to_string())
}

/// Interceptor that adds the Cadence-required client identification headers to
/// every gRPC request.
///
/// These headers let the Cadence server identify the client and negotiate
/// features. The header names and values match those sent by the Go client
/// (`internal/internal_utils.go`).
///
/// The interceptor sets a short default `grpc-timeout` (`DEFAULT_RPC_TIMEOUT_HEADER`)
/// for unary calls, but leaves an already-present `grpc-timeout` untouched. This
/// lets long-poll call sites pre-set the longer `LONG_POLL_TIMEOUT_HEADER` via
/// `long_poll_request` and be exempted from the unary default.
#[derive(Clone)]
pub struct CadenceHeadersInterceptor {
    feature_flags_header: MetadataValue<Ascii>,
}

impl CadenceHeadersInterceptor {
    fn new(feature_flags: FeatureFlags) -> Self {
        let feature_flags_header = serialize_feature_flags(feature_flags)
            .parse()
            .unwrap_or_else(|_| MetadataValue::from_static("{}"));
        Self {
            feature_flags_header,
        }
    }
}

impl tonic::service::Interceptor for CadenceHeadersInterceptor {
    fn call(&mut self, mut req: Request<()>) -> Result<Request<()>, Status> {
        let metadata = req.metadata_mut();

        // Cadence client identification headers (names match the Go client).
        metadata.insert(
            LIBRARY_VERSION_HEADER,
            MetadataValue::from_static(LIBRARY_VERSION),
        );
        metadata.insert(
            FEATURE_VERSION_HEADER,
            MetadataValue::from_static(FEATURE_VERSION),
        );
        metadata.insert(
            CLIENT_NAME_HEADER,
            MetadataValue::from_static(CLIENT_IMPL_NAME),
        );
        metadata.insert(FEATURE_FLAGS_HEADER, self.feature_flags_header.clone());
        metadata.insert("cadence-caller-type", MetadataValue::from_static("sdk"));

        // Add YARPC-required context headers for gRPC transport
        // These are the standard YARPC headers that the server expects
        metadata.insert(
            "rpc-service",
            MetadataValue::from_static("cadence-frontend"),
        );
        metadata.insert("rpc-caller", MetadataValue::from_static(CLIENT_IMPL_NAME));
        metadata.insert("rpc-encoding", MetadataValue::from_static("proto"));

        // Per-call deadline. YARPC expects the TTL in the standard gRPC timeout
        // header (format: value followed by a time unit — H, M, S, m, u, n).
        // Apply the short unary default only when the call site has not already
        // set a deadline (long-poll calls pre-set the longer long-poll TTL).
        if metadata.get(GRPC_TIMEOUT_HEADER).is_none() {
            metadata.insert(
                GRPC_TIMEOUT_HEADER,
                MetadataValue::from_static(DEFAULT_RPC_TIMEOUT_HEADER),
            );
        }

        Ok(req)
    }
}

/// Wrap a request message with the long-poll `grpc-timeout` so the shared
/// [`CadenceHeadersInterceptor`] leaves it intact instead of applying the short
/// unary default. Use for `PollForDecisionTask`, `PollForActivityTask`, and
/// history-wait `GetWorkflowExecutionHistory`.
fn long_poll_request<T>(message: T) -> Request<T> {
    let mut request = Request::new(message);
    request.metadata_mut().insert(
        GRPC_TIMEOUT_HEADER,
        MetadataValue::from_static(LONG_POLL_TIMEOUT_HEADER),
    );
    request
}

// Chained interceptors: Auth -> Headers -> Channel
// AuthInterceptor is innermost (called first), then headers interceptor
pub type InterceptedChannel = tonic::service::interceptor::InterceptedService<
    tonic::service::interceptor::InterceptedService<Channel, AuthInterceptor>,
    CadenceHeadersInterceptor,
>;

/// gRPC-based workflow service client
#[derive(Clone)]
pub struct GrpcWorkflowServiceClient {
    workflow_client: WorkflowApiClient<InterceptedChannel>,
    worker_client: WorkerApiClient<InterceptedChannel>,
    visibility_client: VisibilityApiClient<InterceptedChannel>,
    domain_client: DomainApiClient<InterceptedChannel>,
    domain: String,
}

impl GrpcWorkflowServiceClient {
    /// Create a new gRPC client by connecting to the specified endpoint
    ///
    /// # Arguments
    /// * `endpoint` - The gRPC endpoint URL (e.g., "http://localhost:7833")
    /// * `domain` - The Cadence domain to use
    /// * `auth_provider` - Optional authentication provider for JWT/OAuth
    pub async fn connect(
        endpoint: impl Into<String>,
        domain: impl Into<String>,
        auth_provider: Option<BoxedAuthProvider>,
    ) -> Result<Self, TransportError> {
        Self::connect_with_feature_flags(endpoint, domain, auth_provider, FeatureFlags::default())
            .await
    }

    /// Create a new gRPC client, sending the given feature flags in the
    /// `cadence-client-feature-flags` header.
    ///
    /// # Arguments
    /// * `endpoint` - The gRPC endpoint URL (e.g., "http://localhost:7833")
    /// * `domain` - The Cadence domain to use
    /// * `auth_provider` - Optional authentication provider for JWT/OAuth
    /// * `feature_flags` - Client feature flags advertised to the server
    pub async fn connect_with_feature_flags(
        endpoint: impl Into<String>,
        domain: impl Into<String>,
        auth_provider: Option<BoxedAuthProvider>,
        feature_flags: FeatureFlags,
    ) -> Result<Self, TransportError> {
        let endpoint = endpoint.into();

        let channel = Channel::from_shared(endpoint.clone())
            .map_err(|e| TransportError::InvalidEndpoint(format!("Invalid endpoint: {}", e)))?
            .connect()
            .await
            .map_err(|e| TransportError::connection_failed(endpoint.clone(), e))?;

        // Layer 1: Auth interceptor (innermost)
        let auth_interceptor = AuthInterceptor::new(auth_provider);
        let channel_with_auth =
            tonic::service::interceptor::InterceptedService::new(channel, auth_interceptor);

        // Layer 2: Cadence headers (outermost)
        let header_interceptor = CadenceHeadersInterceptor::new(feature_flags);
        let channel_with_headers = tonic::service::interceptor::InterceptedService::new(
            channel_with_auth,
            header_interceptor,
        );

        // Create API clients with chained interceptors
        let workflow_client = WorkflowApiClient::new(channel_with_headers.clone());
        let worker_client = WorkerApiClient::new(channel_with_headers.clone());
        let visibility_client = VisibilityApiClient::new(channel_with_headers.clone());
        let domain_client = DomainApiClient::new(channel_with_headers);

        Ok(Self {
            workflow_client,
            worker_client,
            visibility_client,
            domain_client,
            domain: domain.into(),
        })
    }

    /// Get the domain name this client is configured for
    pub fn domain(&self) -> &str {
        &self.domain
    }
}

/// Go-parity extension fields for `StartWorkflowExecutionRequest` that the
/// api-level request wrapper (`crabdance_proto::workflow_service`) does not yet
/// carry. They are applied directly onto the generated protobuf request after
/// the standard conversion, so the client can reach the wire fields without a
/// change rippling into `crabdance_proto`.
///
/// Mirrors the `FirstRunAt`, `CronOverlapPolicy` and `ActiveClusterSelectionPolicy`
/// fields of the Go client's `StartWorkflowOptions`.
#[derive(Debug, Clone, Default)]
pub struct StartWorkflowExtensions {
    /// `first_run_at` expressed as Unix nanoseconds. `None` leaves the proto
    /// field unset (server falls back to `delay_start`/`jitter_start`).
    pub first_run_at_unix_nanos: Option<i64>,
    /// Proto `CronOverlapPolicy` discriminant (`0`=Invalid, `1`=Skipped, `2`=BufferOne).
    pub cron_overlap_policy: i32,
    /// Active-active cluster selection policy.
    pub active_cluster_selection_policy:
        Option<crabdance_proto::generated::ActiveClusterSelectionPolicy>,
}

/// Apply the Go-parity [`StartWorkflowExtensions`] fields onto a generated
/// `StartWorkflowExecutionRequest` after the standard api→pb conversion. Shared
/// by the plain-start and signal-with-start transport paths so both reach the
/// same wire fields identically.
fn apply_start_extensions(
    request: &mut crabdance_proto::generated::StartWorkflowExecutionRequest,
    ext: StartWorkflowExtensions,
) {
    request.first_run_at = ext
        .first_run_at_unix_nanos
        .map(|nanos| prost_types::Timestamp {
            seconds: nanos.div_euclid(1_000_000_000),
            nanos: nanos.rem_euclid(1_000_000_000) as i32,
        });
    request.cron_overlap_policy = ext.cron_overlap_policy;
    request.active_cluster_selection_policy = ext.active_cluster_selection_policy;
}

/// Inherent visibility/start helpers that talk to the generated gRPC clients
/// directly. These complement the object-safe `WorkflowService` trait impl for
/// methods/fields that the trait and api-wrapper types do not yet expose.
impl GrpcWorkflowServiceClient {
    /// Start a workflow, applying the Go-parity extension fields not present on
    /// the api-level request wrapper (`first_run_at`, `cron_overlap_policy`,
    /// `active_cluster_selection_policy`).
    pub async fn start_workflow_execution_with_extensions(
        &self,
        request: StartWorkflowExecutionRequest,
        ext: StartWorkflowExtensions,
    ) -> Result<StartWorkflowExecutionResponse, TransportError> {
        let mut pb_request: crabdance_proto::generated::StartWorkflowExecutionRequest =
            request.into();
        apply_start_extensions(&mut pb_request, ext);

        let response = retry_unary(UNARY_RETRY_BUDGET, || {
            let mut client = self.workflow_client.clone();
            let request = pb_request.clone();
            async move { client.start_workflow_execution(request).await }
        })
        .await?;
        Ok(response.into())
    }

    /// Signal-with-start a workflow, applying the Go-parity extension fields not
    /// present on the api-level request wrapper (`first_run_at`,
    /// `cron_overlap_policy`, `active_cluster_selection_policy`) onto the embedded
    /// start request. Mirrors [`start_workflow_execution_with_extensions`] so
    /// signal-with-start carries the same start options as a plain start, matching
    /// Go's `SignalWithStartWorkflow`.
    ///
    /// [`start_workflow_execution_with_extensions`]: Self::start_workflow_execution_with_extensions
    pub async fn signal_with_start_workflow_execution_with_extensions(
        &self,
        request: SignalWithStartWorkflowExecutionRequest,
        ext: StartWorkflowExtensions,
    ) -> Result<StartWorkflowExecutionResponse, TransportError> {
        let mut pb_request: crabdance_proto::generated::SignalWithStartWorkflowExecutionRequest =
            request.into();
        if let Some(start_request) = pb_request.start_request.as_mut() {
            apply_start_extensions(start_request, ext);
        }

        let response = retry_unary(UNARY_RETRY_BUDGET, || {
            let mut client = self.workflow_client.clone();
            let request = pb_request.clone();
            async move { client.signal_with_start_workflow_execution(request).await }
        })
        .await?;
        Ok(response.into())
    }

    /// Transport wrapper for the unified `ListWorkflowExecutions` visibility API
    /// (open + closed, query based) used by Go's `ListWorkflow`.
    ///
    /// Returns the response shaped as `ScanWorkflowExecutionsResponse` (the
    /// structurally identical wrapper) so it reuses the existing `From`
    /// conversion for `WorkflowExecutionInfo`.
    pub async fn list_workflow_executions(
        &self,
        request: crabdance_proto::generated::ListWorkflowExecutionsRequest,
    ) -> Result<ScanWorkflowExecutionsResponse, TransportError> {
        let response = retry_unary(UNARY_RETRY_BUDGET, || {
            let mut client = self.visibility_client.clone();
            let request = request.clone();
            async move { client.list_workflow_executions(request).await }
        })
        .await?;
        Ok(crabdance_proto::generated::ScanWorkflowExecutionsResponse {
            executions: response.executions,
            next_page_token: response.next_page_token,
        }
        .into())
    }

    /// Transport wrapper for `ListArchivedWorkflowExecutions`, used by Go's
    /// `ListArchivedWorkflow`.
    pub async fn list_archived_workflow_executions(
        &self,
        request: crabdance_proto::generated::ListArchivedWorkflowExecutionsRequest,
    ) -> Result<ScanWorkflowExecutionsResponse, TransportError> {
        let response = retry_unary(UNARY_RETRY_BUDGET, || {
            let mut client = self.visibility_client.clone();
            let request = request.clone();
            async move { client.list_archived_workflow_executions(request).await }
        })
        .await?;
        Ok(crabdance_proto::generated::ScanWorkflowExecutionsResponse {
            executions: response.executions,
            next_page_token: response.next_page_token,
        }
        .into())
    }
}

#[async_trait]
impl WorkflowService for GrpcWorkflowServiceClient {
    type Error = TransportError;

    async fn start_workflow_execution(
        &self,
        request: StartWorkflowExecutionRequest,
    ) -> Result<StartWorkflowExecutionResponse, Self::Error> {
        // Convert our API request type to protobuf type
        let pb_request: crabdance_proto::generated::StartWorkflowExecutionRequest = request.into();

        // Make the gRPC call with transient-error retry.
        let response = retry_call!(self.workflow_client.start_workflow_execution(pb_request))?;

        // Convert protobuf response back to our API type
        Ok(response.into())
    }

    async fn signal_workflow_execution(
        &self,
        request: SignalWorkflowExecutionRequest,
    ) -> Result<SignalWorkflowExecutionResponse, Self::Error> {
        // Convert our API request type to protobuf type
        let pb_request: crabdance_proto::generated::SignalWorkflowExecutionRequest = request.into();

        // Make the gRPC call with transient-error retry.
        let response = retry_call!(self.workflow_client.signal_workflow_execution(pb_request))?;

        // Convert protobuf response back to our API type
        Ok(response.into())
    }

    async fn signal_with_start_workflow_execution(
        &self,
        request: SignalWithStartWorkflowExecutionRequest,
    ) -> Result<StartWorkflowExecutionResponse, Self::Error> {
        let pb_request: crabdance_proto::generated::SignalWithStartWorkflowExecutionRequest =
            request.into();

        let response = retry_call!(self
            .workflow_client
            .signal_with_start_workflow_execution(pb_request))?;

        Ok(response.into())
    }

    async fn request_cancel_workflow_execution(
        &self,
        request: RequestCancelWorkflowExecutionRequest,
    ) -> Result<RequestCancelWorkflowExecutionResponse, Self::Error> {
        let pb_request: crabdance_proto::generated::RequestCancelWorkflowExecutionRequest =
            request.into();

        let response = retry_call!(self
            .workflow_client
            .request_cancel_workflow_execution(pb_request))?;

        Ok(response.into())
    }

    async fn terminate_workflow_execution(
        &self,
        request: TerminateWorkflowExecutionRequest,
    ) -> Result<TerminateWorkflowExecutionResponse, Self::Error> {
        let pb_request: crabdance_proto::generated::TerminateWorkflowExecutionRequest =
            request.into();

        let response = retry_call!(self
            .workflow_client
            .terminate_workflow_execution(pb_request))?;

        Ok(response.into())
    }

    async fn query_workflow(
        &self,
        request: QueryWorkflowRequest,
    ) -> Result<QueryWorkflowResponse, Self::Error> {
        let pb_request: crabdance_proto::generated::QueryWorkflowRequest = request.into();

        let response = retry_call!(self.workflow_client.query_workflow(pb_request))?;

        Ok(response.into())
    }

    async fn poll_for_decision_task(
        &self,
        request: PollForDecisionTaskRequest,
    ) -> Result<PollForDecisionTaskResponse, Self::Error> {
        let pb_request: crabdance_proto::generated::PollForDecisionTaskRequest = request.into();

        let mut client = self.worker_client.clone();
        // Long-poll: exempt from the short unary deadline and the unary retry
        // layer (the worker drives its own poll retry loop).
        let response = client
            .poll_for_decision_task(long_poll_request(pb_request))
            .await
            .map_err(transport_error_from_status)?;

        Ok(response.into_inner().into())
    }

    async fn respond_decision_task_completed(
        &self,
        request: RespondDecisionTaskCompletedRequest,
    ) -> Result<RespondDecisionTaskCompletedResponse, Self::Error> {
        let pb_request: crabdance_proto::generated::RespondDecisionTaskCompletedRequest =
            request.into();

        let response = retry_call!(self
            .worker_client
            .respond_decision_task_completed(pb_request))?;

        Ok(response.into())
    }

    async fn respond_decision_task_failed(
        &self,
        request: RespondDecisionTaskFailedRequest,
    ) -> Result<RespondDecisionTaskFailedResponse, Self::Error> {
        let pb_request: crabdance_proto::generated::RespondDecisionTaskFailedRequest =
            request.into();

        let response = retry_call!(self.worker_client.respond_decision_task_failed(pb_request))?;

        Ok(response.into())
    }

    async fn respond_query_task_completed(
        &self,
        request: RespondQueryTaskCompletedRequest,
    ) -> Result<RespondQueryTaskCompletedResponse, Self::Error> {
        let pb_request: crabdance_proto::generated::RespondQueryTaskCompletedRequest =
            request.into();

        let response = retry_call!(self.worker_client.respond_query_task_completed(pb_request))?;

        Ok(response.into())
    }

    async fn poll_for_activity_task(
        &self,
        request: PollForActivityTaskRequest,
    ) -> Result<PollForActivityTaskResponse, Self::Error> {
        let pb_request: crabdance_proto::generated::PollForActivityTaskRequest = request.into();

        let mut client = self.worker_client.clone();
        // Long-poll: exempt from the short unary deadline and the unary retry
        // layer (the worker drives its own poll retry loop).
        let response = client
            .poll_for_activity_task(long_poll_request(pb_request))
            .await
            .map_err(transport_error_from_status)?;

        Ok(response.into_inner().into())
    }

    async fn record_activity_task_heartbeat(
        &self,
        request: RecordActivityTaskHeartbeatRequest,
    ) -> Result<RecordActivityTaskHeartbeatResponse, Self::Error> {
        let pb_request: crabdance_proto::generated::RecordActivityTaskHeartbeatRequest =
            request.into();

        let response = retry_call!(self
            .worker_client
            .record_activity_task_heartbeat(pb_request))?;

        Ok(response.into())
    }

    async fn respond_activity_task_completed(
        &self,
        request: RespondActivityTaskCompletedRequest,
    ) -> Result<RespondActivityTaskCompletedResponse, Self::Error> {
        let pb_request: crabdance_proto::generated::RespondActivityTaskCompletedRequest =
            request.into();

        let response = retry_call!(self
            .worker_client
            .respond_activity_task_completed(pb_request))?;

        Ok(response.into())
    }

    async fn respond_activity_task_failed(
        &self,
        request: RespondActivityTaskFailedRequest,
    ) -> Result<RespondActivityTaskFailedResponse, Self::Error> {
        let pb_request: crabdance_proto::generated::RespondActivityTaskFailedRequest =
            request.into();

        let response = retry_call!(self.worker_client.respond_activity_task_failed(pb_request))?;

        Ok(response.into())
    }

    async fn respond_activity_task_canceled(
        &self,
        request: RespondActivityTaskCanceledRequest,
    ) -> Result<RespondActivityTaskCanceledResponse, Self::Error> {
        let pb_request: crabdance_proto::generated::RespondActivityTaskCanceledRequest =
            request.into();

        let response = retry_call!(self
            .worker_client
            .respond_activity_task_canceled(pb_request))?;

        Ok(response.into())
    }

    async fn get_workflow_execution_history(
        &self,
        request: GetWorkflowExecutionHistoryRequest,
    ) -> Result<GetWorkflowExecutionHistoryResponse, Self::Error> {
        // History-wait calls (`wait_for_new_event`) are long-polls and must use
        // the longer deadline; plain paged reads keep the short unary default.
        let wait_for_new_event = request.wait_for_new_event;
        let pb_request: crabdance_proto::generated::GetWorkflowExecutionHistoryRequest =
            request.into();

        let response = if wait_for_new_event {
            // Long-poll history wait: single attempt on the longer deadline,
            // outside the unary retry layer.
            let mut client = self.workflow_client.clone();
            client
                .get_workflow_execution_history(long_poll_request(pb_request))
                .await
                .map(tonic::Response::into_inner)
                .map_err(transport_error_from_status)?
        } else {
            retry_call!(self
                .workflow_client
                .get_workflow_execution_history(pb_request))?
        };

        Ok(response.into())
    }

    async fn describe_workflow_execution(
        &self,
        request: DescribeWorkflowExecutionRequest,
    ) -> Result<DescribeWorkflowExecutionResponse, Self::Error> {
        let pb_request: crabdance_proto::generated::DescribeWorkflowExecutionRequest =
            request.into();

        let response = retry_call!(self.workflow_client.describe_workflow_execution(pb_request))?;

        Ok(response.into())
    }

    async fn list_open_workflow_executions(
        &self,
        request: ListOpenWorkflowExecutionsRequest,
    ) -> Result<ListOpenWorkflowExecutionsResponse, Self::Error> {
        let pb_request: crabdance_proto::generated::ListOpenWorkflowExecutionsRequest =
            request.into();
        let response = retry_call!(self
            .visibility_client
            .list_open_workflow_executions(pb_request))?;
        Ok(response.into())
    }

    async fn list_closed_workflow_executions(
        &self,
        request: ListClosedWorkflowExecutionsRequest,
    ) -> Result<ListClosedWorkflowExecutionsResponse, Self::Error> {
        let pb_request: crabdance_proto::generated::ListClosedWorkflowExecutionsRequest =
            request.into();
        let response = retry_call!(self
            .visibility_client
            .list_closed_workflow_executions(pb_request))?;
        Ok(response.into())
    }

    async fn register_domain(&self, request: RegisterDomainRequest) -> Result<(), Self::Error> {
        let pb_request: crabdance_proto::generated::RegisterDomainRequest = request.into();
        retry_call!(self.domain_client.register_domain(pb_request))?;
        Ok(())
    }

    async fn describe_domain(
        &self,
        request: DescribeDomainRequest,
    ) -> Result<DescribeDomainResponse, Self::Error> {
        let pb_request: crabdance_proto::generated::DescribeDomainRequest = request.into();
        let response = retry_call!(self.domain_client.describe_domain(pb_request))?;
        Ok(response.into())
    }

    async fn update_domain(
        &self,
        request: UpdateDomainRequest,
    ) -> Result<UpdateDomainResponse, Self::Error> {
        let pb_request: crabdance_proto::generated::UpdateDomainRequest = request.into();
        let response = retry_call!(self.domain_client.update_domain(pb_request))?;
        Ok(response.into())
    }

    async fn failover_domain(
        &self,
        request: FailoverDomainRequest,
    ) -> Result<FailoverDomainResponse, Self::Error> {
        let pb_request: crabdance_proto::generated::FailoverDomainRequest = request.into();
        retry_call!(self.domain_client.failover_domain(pb_request))?;
        Ok(FailoverDomainResponse {})
    }

    async fn respond_activity_task_completed_by_id(
        &self,
        request: RespondActivityTaskCompletedByIdRequest,
    ) -> Result<RespondActivityTaskCompletedByIdResponse, Self::Error> {
        let pb_request: crabdance_proto::generated::RespondActivityTaskCompletedByIdRequest =
            request.into();
        let response = retry_call!(self
            .worker_client
            .respond_activity_task_completed_by_id(pb_request))?;
        Ok(response.into())
    }

    async fn respond_activity_task_failed_by_id(
        &self,
        request: RespondActivityTaskFailedByIdRequest,
    ) -> Result<RespondActivityTaskFailedByIdResponse, Self::Error> {
        let pb_request: crabdance_proto::generated::RespondActivityTaskFailedByIdRequest =
            request.into();
        let response = retry_call!(self
            .worker_client
            .respond_activity_task_failed_by_id(pb_request))?;
        Ok(response.into())
    }

    async fn respond_activity_task_canceled_by_id(
        &self,
        request: RespondActivityTaskCanceledByIdRequest,
    ) -> Result<RespondActivityTaskCanceledByIdResponse, Self::Error> {
        let pb_request: crabdance_proto::generated::RespondActivityTaskCanceledByIdRequest =
            request.into();
        let response = retry_call!(self
            .worker_client
            .respond_activity_task_canceled_by_id(pb_request))?;
        Ok(response.into())
    }

    async fn record_activity_task_heartbeat_by_id(
        &self,
        request: RecordActivityTaskHeartbeatByIdRequest,
    ) -> Result<RecordActivityTaskHeartbeatByIdResponse, Self::Error> {
        let pb_request: crabdance_proto::generated::RecordActivityTaskHeartbeatByIdRequest =
            request.into();
        let response = retry_call!(self
            .worker_client
            .record_activity_task_heartbeat_by_id(pb_request))?;
        Ok(response.into())
    }

    async fn scan_workflow_executions(
        &self,
        request: ScanWorkflowExecutionsRequest,
    ) -> Result<ScanWorkflowExecutionsResponse, Self::Error> {
        let pb_request: crabdance_proto::generated::ScanWorkflowExecutionsRequest = request.into();
        let response = retry_call!(self.visibility_client.scan_workflow_executions(pb_request))?;
        Ok(response.into())
    }

    async fn count_workflow_executions(
        &self,
        request: CountWorkflowExecutionsRequest,
    ) -> Result<CountWorkflowExecutionsResponse, Self::Error> {
        let pb_request: crabdance_proto::generated::CountWorkflowExecutionsRequest = request.into();
        let response = retry_call!(self.visibility_client.count_workflow_executions(pb_request))?;
        Ok(response.into())
    }

    async fn get_search_attributes(
        &self,
        request: GetSearchAttributesRequest,
    ) -> Result<GetSearchAttributesResponse, Self::Error> {
        let pb_request: crabdance_proto::generated::GetSearchAttributesRequest = request.into();
        let response = retry_call!(self.visibility_client.get_search_attributes(pb_request))?;
        Ok(response.into())
    }

    async fn reset_workflow_execution(
        &self,
        request: ResetWorkflowExecutionRequest,
    ) -> Result<ResetWorkflowExecutionResponse, Self::Error> {
        let pb_request: crabdance_proto::generated::ResetWorkflowExecutionRequest = request.into();
        let response = retry_call!(self.workflow_client.reset_workflow_execution(pb_request))?;
        Ok(response.into())
    }

    async fn describe_task_list(
        &self,
        request: DescribeTaskListRequest,
    ) -> Result<DescribeTaskListResponse, Self::Error> {
        let pb_request: crabdance_proto::generated::DescribeTaskListRequest = request.into();
        let response = retry_call!(self.workflow_client.describe_task_list(pb_request))?;
        Ok(response.into())
    }

    async fn refresh_workflow_tasks(
        &self,
        request: RefreshWorkflowTasksRequest,
    ) -> Result<RefreshWorkflowTasksResponse, Self::Error> {
        let pb_request: crabdance_proto::generated::RefreshWorkflowTasksRequest = request.into();
        let response = retry_call!(self.workflow_client.refresh_workflow_tasks(pb_request))?;
        Ok(response.into())
    }
}

#[cfg(test)]
mod tests {
    use tonic::service::Interceptor;
    use tonic::Request;

    use super::*;

    #[allow(
        clippy::result_large_err,
        reason = "tonic's Interceptor::call forces a Result<_, Status>; Status is large"
    )]
    fn intercept(req: Request<()>) -> Request<()> {
        let mut interceptor = CadenceHeadersInterceptor::new(FeatureFlags::default());
        interceptor.call(req).expect("interceptor")
    }

    #[test]
    fn test_signal_with_start_extensions_reach_proto_request() {
        // All five start options must flow through to the embedded start_request:
        // delay_start / jitter_start via the api conversion, and first_run_at /
        // cron_overlap_policy / active_cluster_selection_policy via the extensions.
        let api_request = SignalWithStartWorkflowExecutionRequest {
            domain: "test-domain".to_string(),
            workflow_id: "wf-1".to_string(),
            workflow_type: None,
            task_list: None,
            input: None,
            execution_start_to_close_timeout_seconds: None,
            task_start_to_close_timeout_seconds: None,
            identity: "id".to_string(),
            request_id: "req".to_string(),
            workflow_id_reuse_policy: None,
            signal_name: "sig".to_string(),
            signal_input: None,
            retry_policy: None,
            cron_schedule: None,
            memo: None,
            search_attributes: None,
            header: None,
            delay_start_seconds: Some(5),
            jitter_start_seconds: Some(3),
        };

        let ext = StartWorkflowExtensions {
            first_run_at_unix_nanos: Some(1_500_000_000_750_000_000),
            cron_overlap_policy: 2,
            active_cluster_selection_policy: Some(
                crabdance_proto::generated::ActiveClusterSelectionPolicy::default(),
            ),
        };

        let mut pb_request: crabdance_proto::generated::SignalWithStartWorkflowExecutionRequest =
            api_request.into();
        let start_request = pb_request
            .start_request
            .as_mut()
            .expect("embedded start_request");
        apply_start_extensions(start_request, ext);

        let start_request = pb_request.start_request.expect("embedded start_request");
        assert_eq!(
            start_request.delay_start,
            Some(prost_types::Duration {
                seconds: 5,
                nanos: 0,
            })
        );
        assert_eq!(
            start_request.jitter_start,
            Some(prost_types::Duration {
                seconds: 3,
                nanos: 0,
            })
        );
        assert_eq!(
            start_request.first_run_at,
            Some(prost_types::Timestamp {
                seconds: 1_500_000_000,
                nanos: 750_000_000,
            })
        );
        assert_eq!(start_request.cron_overlap_policy, 2);
        assert!(start_request.active_cluster_selection_policy.is_some());
    }

    #[test]
    fn test_serialize_feature_flags_matches_go_format() {
        let flags = FeatureFlags {
            workflow_execution_already_completed_error_enabled: true,
            ..Default::default()
        };
        assert_eq!(
            serialize_feature_flags(flags),
            r#"{"WorkflowExecutionAlreadyCompletedErrorEnabled":true}"#
        );

        // Client-only flags must not leak onto the wire.
        let client_only = FeatureFlags {
            enable_execution_cache: true,
            enable_async_workflow_consistency: true,
            workflow_execution_already_completed_error_enabled: false,
        };
        assert_eq!(
            serialize_feature_flags(client_only),
            r#"{"WorkflowExecutionAlreadyCompletedErrorEnabled":false}"#
        );
    }

    #[test]
    fn test_headers_interceptor_sets_default_unary_timeout() {
        let req = intercept(Request::new(()));
        let metadata = req.metadata();

        // Unary calls get the short default deadline.
        assert_eq!(
            metadata.get(GRPC_TIMEOUT_HEADER).unwrap(),
            DEFAULT_RPC_TIMEOUT_HEADER
        );
        assert_eq!(metadata.get(GRPC_TIMEOUT_HEADER).unwrap(), "10S");

        // Identification/YARPC headers are always present.
        assert_eq!(
            metadata.get("cadence-client-name").unwrap(),
            CLIENT_IMPL_NAME
        );
        assert_eq!(metadata.get("cadence-caller-type").unwrap(), "sdk");
        assert_eq!(metadata.get("rpc-service").unwrap(), "cadence-frontend");
        assert_eq!(metadata.get("rpc-encoding").unwrap(), "proto");
    }

    #[test]
    fn test_headers_interceptor_preserves_preset_long_poll_timeout() {
        // A call site that has already set a (long-poll) deadline must not be
        // overwritten with the short unary default.
        let mut req = Request::new(());
        req.metadata_mut().insert(
            GRPC_TIMEOUT_HEADER,
            MetadataValue::from_static(LONG_POLL_TIMEOUT_HEADER),
        );

        let req = intercept(req);
        assert_eq!(
            req.metadata().get(GRPC_TIMEOUT_HEADER).unwrap(),
            LONG_POLL_TIMEOUT_HEADER
        );
        assert_eq!(req.metadata().get(GRPC_TIMEOUT_HEADER).unwrap(), "150S");
    }

    #[test]
    fn test_long_poll_request_sets_long_poll_timeout() {
        let req = long_poll_request(());
        assert_eq!(
            req.metadata().get(GRPC_TIMEOUT_HEADER).unwrap(),
            LONG_POLL_TIMEOUT_HEADER
        );
    }

    #[test]
    fn test_long_poll_request_survives_interceptor() {
        // End-to-end for the long-poll category: the pre-set long-poll deadline
        // reaches the wire unchanged after the shared headers interceptor runs.
        let req = intercept(long_poll_request(()));
        assert_eq!(req.metadata().get(GRPC_TIMEOUT_HEADER).unwrap(), "150S");
    }

    #[test]
    fn test_cadence_headers_use_go_compatible_keys() {
        let mut interceptor = CadenceHeadersInterceptor::new(FeatureFlags::default());
        let request = interceptor.call(Request::new(())).unwrap();
        let metadata = request.metadata();

        assert_eq!(
            metadata
                .get("cadence-client-library-version")
                .expect("library version header present"),
            env!("CARGO_PKG_VERSION")
        );
        assert_eq!(
            metadata
                .get("cadence-client-feature-version")
                .expect("feature version header present"),
            "1.7.0"
        );
        assert_eq!(
            metadata
                .get("cadence-client-name")
                .expect("client name header present"),
            "cadence-rust"
        );
        assert_eq!(
            metadata
                .get("cadence-caller-type")
                .expect("caller type header present"),
            "sdk"
        );

        // The stale `crabdance_client-*` keys must no longer be sent.
        assert!(metadata.get("crabdance_client-library-version").is_none());
        assert!(metadata.get("crabdance_client-feature-version").is_none());
        assert!(metadata.get("crabdance_client-name").is_none());
    }

    #[test]
    fn test_feature_flags_header_populated_from_flags() {
        let flags = FeatureFlags {
            workflow_execution_already_completed_error_enabled: true,
            ..Default::default()
        };
        let mut interceptor = CadenceHeadersInterceptor::new(flags);
        let request = interceptor.call(Request::new(())).unwrap();

        assert_eq!(
            request
                .metadata()
                .get("cadence-client-feature-flags")
                .expect("feature flags header present"),
            r#"{"WorkflowExecutionAlreadyCompletedErrorEnabled":true}"#
        );
    }
}
