//! Decoding of gRPC status details into typed Cadence server errors.
//!
//! When the Cadence server rejects an RPC it returns a `google.rpc.Status`
//! serialized into the `grpc-status-details-bin` response trailer. tonic
//! surfaces those raw bytes via [`tonic::Status::details`]. The `Status`
//! carries a repeated `google.protobuf.Any` list whose first entry identifies
//! the concrete Cadence error type (e.g. `EntityNotExistsError`,
//! `WorkflowExecutionAlreadyStartedError`, `ServiceBusyError`).
//!
//! This module decodes that payload and, combined with the gRPC status code,
//! maps it to a [`ServerError`]. The mapping mirrors the Go client's
//! `internal/compatibility/thrift/error.go`, which keys off the yarpc/gRPC code
//! plus the first detail message. The human-readable message always comes from
//! the status message; the detail is only used to disambiguate codes that map
//! to more than one error type.

use prost::Message;
use tonic::{Code, Status};

use crabdance_core::{ServerError, TransportError};

/// Minimal decoding view of `google.rpc.Status`, the payload carried in the
/// `grpc-status-details-bin` trailer. Only the fields needed to identify the
/// error type are modeled.
#[derive(Clone, PartialEq, Message)]
struct RpcStatus {
    #[prost(int32, tag = "1")]
    code: i32,
    #[prost(string, tag = "2")]
    message: ::prost::alloc::string::String,
    #[prost(message, repeated, tag = "3")]
    details: ::prost::alloc::vec::Vec<::prost_types::Any>,
}

/// Convert a gRPC [`Status`] into a [`TransportError`], decoding the typed
/// server error from the status details when possible. Falls back to the opaque
/// [`TransportError::GrpcStatus`] when the payload cannot be classified.
pub(crate) fn transport_error_from_status(status: Status) -> TransportError {
    match decode_server_error(&status) {
        Some(server) => TransportError::Server(server),
        None => TransportError::from(status),
    }
}

/// Extract the short protobuf message name of the first status detail, e.g.
/// `"EntityNotExistsError"` from a type URL of
/// `type.googleapis.com/uber.cadence.api.v1.EntityNotExistsError`.
fn first_detail_type_name(details: &[u8]) -> Option<String> {
    if details.is_empty() {
        return None;
    }
    let status = RpcStatus::decode(details).ok()?;
    let any = status.details.first()?;
    let name = any.type_url.rsplit(['/', '.']).next()?;
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

/// Map a gRPC status to a [`ServerError`] following the Go client's
/// code + first-detail classification. Returns `None` for statuses that do not
/// correspond to a known Cadence server error (the caller then keeps the raw
/// gRPC status).
fn decode_server_error(status: &Status) -> Option<ServerError> {
    let message = status.message().to_string();
    let detail = first_detail_type_name(status.details());
    let detail = detail.as_deref();

    match status.code() {
        Code::Internal => Some(ServerError::InternalService { message }),
        Code::NotFound => match detail {
            Some("WorkflowExecutionAlreadyCompletedError") => {
                Some(ServerError::WorkflowExecutionAlreadyCompleted { message })
            }
            // EntityNotExistsError, or a bare NotFound (the common case).
            _ => Some(ServerError::EntityNotExists { message }),
        },
        Code::InvalidArgument => match detail {
            Some("QueryFailedError") => Some(ServerError::QueryFailed { message }),
            _ => Some(ServerError::BadRequest { message }),
        },
        Code::AlreadyExists => match detail {
            Some("CancellationAlreadyRequestedError") => {
                Some(ServerError::CancellationAlreadyRequested { message })
            }
            Some("DomainAlreadyExistsError") => Some(ServerError::DomainAlreadyExists { message }),
            // WorkflowExecutionAlreadyStartedError, or a bare AlreadyExists.
            _ => Some(ServerError::WorkflowExecutionAlreadyStarted { message }),
        },
        Code::FailedPrecondition => match detail {
            Some("ClientVersionNotSupportedError") => {
                Some(ServerError::ClientVersionNotSupported { message })
            }
            Some("DomainNotActiveError") => Some(ServerError::DomainNotActive { message }),
            // FeatureNotEnabledError has no dedicated variant; leave it opaque.
            _ => None,
        },
        Code::ResourceExhausted => match detail {
            // Distinct from service-busy: Go's isServiceTransientError lists
            // LimitExceededError as intentionally-not-retried.
            Some("LimitExceededError") => Some(ServerError::LimitExceeded { message }),
            // ServiceBusyError, or a bare ResourceExhausted.
            _ => Some(ServerError::ServiceBusy { message }),
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use prost_types::Any;

    use super::*;

    /// Build a `grpc-status-details-bin` payload carrying a single detail with
    /// the given api-v1 message name.
    fn details_with(type_name: &str) -> Vec<u8> {
        let status = RpcStatus {
            code: 0,
            message: String::new(),
            details: vec![Any {
                type_url: format!("type.googleapis.com/uber.cadence.api.v1.{type_name}"),
                value: Vec::new(),
            }],
        };
        status.encode_to_vec()
    }

    fn status_with_detail(code: Code, message: &str, type_name: &str) -> Status {
        Status::with_details(code, message, details_with(type_name).into())
    }

    #[test]
    fn test_decode_entity_not_exists() {
        let err = transport_error_from_status(status_with_detail(
            Code::NotFound,
            "workflow not found",
            "EntityNotExistsError",
        ));
        match err {
            TransportError::Server(ServerError::EntityNotExists { message }) => {
                assert_eq!(message, "workflow not found");
            }
            other => panic!("expected EntityNotExists, got {other:?}"),
        }
    }

    #[test]
    fn test_decode_already_started() {
        let err = transport_error_from_status(status_with_detail(
            Code::AlreadyExists,
            "already started",
            "WorkflowExecutionAlreadyStartedError",
        ));
        assert!(matches!(
            err,
            TransportError::Server(ServerError::WorkflowExecutionAlreadyStarted { .. })
        ));
    }

    #[test]
    fn test_decode_already_completed() {
        let err = transport_error_from_status(status_with_detail(
            Code::NotFound,
            "already completed",
            "WorkflowExecutionAlreadyCompletedError",
        ));
        assert!(matches!(
            err,
            TransportError::Server(ServerError::WorkflowExecutionAlreadyCompleted { .. })
        ));
    }

    #[test]
    fn test_decode_service_busy() {
        let err = transport_error_from_status(status_with_detail(
            Code::ResourceExhausted,
            "service busy",
            "ServiceBusyError",
        ));
        assert!(matches!(
            err,
            TransportError::Server(ServerError::ServiceBusy { .. })
        ));
        assert!(err.is_retryable());
        assert!(err.is_service_busy());
    }

    #[test]
    fn test_decode_internal_service_is_retryable() {
        let err = transport_error_from_status(Status::new(Code::Internal, "boom"));
        assert!(matches!(
            err,
            TransportError::Server(ServerError::InternalService { .. })
        ));
        assert!(err.is_retryable());
    }

    #[test]
    fn test_decode_bad_request_without_details() {
        let err = transport_error_from_status(Status::new(Code::InvalidArgument, "bad"));
        assert!(matches!(
            err,
            TransportError::Server(ServerError::BadRequest { .. })
        ));
        // Caller-caused: must not be retried.
        assert!(!err.is_retryable());
    }

    #[test]
    fn test_decode_query_failed() {
        let err = transport_error_from_status(status_with_detail(
            Code::InvalidArgument,
            "query failed",
            "QueryFailedError",
        ));
        assert!(matches!(
            err,
            TransportError::Server(ServerError::QueryFailed { .. })
        ));
    }

    #[test]
    fn test_decode_domain_not_active() {
        let err = transport_error_from_status(status_with_detail(
            Code::FailedPrecondition,
            "not active",
            "DomainNotActiveError",
        ));
        assert!(matches!(
            err,
            TransportError::Server(ServerError::DomainNotActive { .. })
        ));
        assert!(!err.is_retryable());
    }

    #[test]
    fn test_limit_exceeded_is_typed_and_not_retryable() {
        let err = transport_error_from_status(status_with_detail(
            Code::ResourceExhausted,
            "limit exceeded",
            "LimitExceededError",
        ));
        // Unlike service-busy (same gRPC code), limit-exceeded is
        // intentionally-not-retried per Go's isServiceTransientError, and must
        // not pick up the service-busy retry-after delay either.
        assert!(matches!(
            err,
            TransportError::Server(ServerError::LimitExceeded { .. })
        ));
        assert!(!err.is_retryable());
        assert!(!err.is_service_busy());
    }

    #[test]
    fn test_bare_resource_exhausted_is_service_busy() {
        let err = transport_error_from_status(Status::new(Code::ResourceExhausted, "busy"));
        assert!(matches!(
            err,
            TransportError::Server(ServerError::ServiceBusy { .. })
        ));
    }

    #[test]
    fn test_decode_cancellation_already_requested() {
        let err = transport_error_from_status(status_with_detail(
            Code::AlreadyExists,
            "cancellation already requested",
            "CancellationAlreadyRequestedError",
        ));
        assert!(matches!(
            err,
            TransportError::Server(ServerError::CancellationAlreadyRequested { .. })
        ));
    }

    #[test]
    fn test_decode_domain_already_exists() {
        let err = transport_error_from_status(status_with_detail(
            Code::AlreadyExists,
            "domain already exists",
            "DomainAlreadyExistsError",
        ));
        assert!(matches!(
            err,
            TransportError::Server(ServerError::DomainAlreadyExists { .. })
        ));
    }

    #[test]
    fn test_decode_client_version_not_supported() {
        let err = transport_error_from_status(status_with_detail(
            Code::FailedPrecondition,
            "client too old",
            "ClientVersionNotSupportedError",
        ));
        assert!(matches!(
            err,
            TransportError::Server(ServerError::ClientVersionNotSupported { .. })
        ));
    }

    #[test]
    fn test_decode_failed_precondition_fallthrough_stays_opaque() {
        // FeatureNotEnabledError has no dedicated variant, so decoding returns
        // None and the caller keeps the raw gRPC status. It must remain a
        // non-retryable opaque status (caller-caused, not transient).
        let err = transport_error_from_status(status_with_detail(
            Code::FailedPrecondition,
            "feature disabled",
            "FeatureNotEnabledError",
        ));
        match err {
            TransportError::GrpcStatus { code, .. } => {
                assert_eq!(code, Code::FailedPrecondition);
            }
            other => panic!("expected opaque GrpcStatus, got {other:?}"),
        }
        assert!(!err.is_retryable());
    }

    #[test]
    fn test_decode_bare_already_exists_is_already_started() {
        let err = transport_error_from_status(Status::new(Code::AlreadyExists, "already started"));
        assert!(matches!(
            err,
            TransportError::Server(ServerError::WorkflowExecutionAlreadyStarted { .. })
        ));
    }

    #[test]
    fn test_decode_bare_not_found_is_entity_not_exists() {
        let err = transport_error_from_status(Status::new(Code::NotFound, "not found"));
        assert!(matches!(
            err,
            TransportError::Server(ServerError::EntityNotExists { .. })
        ));
    }

    #[test]
    fn test_undecodable_status_falls_back_to_grpc_status() {
        let err = transport_error_from_status(Status::new(Code::Unavailable, "down"));
        match err {
            TransportError::GrpcStatus { code, .. } => assert_eq!(code, Code::Unavailable),
            other => panic!("expected GrpcStatus, got {other:?}"),
        }
        // Transport failure: transient, should be retried.
        assert!(err.is_retryable());
    }
}
