//! Conversions for visibility operations (scan, count, search attributes)

use crate::generated as pb;
use crate::workflow_service as api;

use super::helpers::indexed_value_type_from_pb;
use super::workflow::pb_workflow_execution_info_to_api;

// ============================================================================
// Scan Workflow Executions
// ============================================================================

impl From<api::ScanWorkflowExecutionsRequest> for pb::ScanWorkflowExecutionsRequest {
    fn from(req: api::ScanWorkflowExecutionsRequest) -> Self {
        pb::ScanWorkflowExecutionsRequest {
            domain: req.domain,
            page_size: req.page_size,
            next_page_token: req.next_page_token.unwrap_or_default(),
            query: req.query.unwrap_or_default(),
        }
    }
}

impl From<pb::ScanWorkflowExecutionsResponse> for api::ScanWorkflowExecutionsResponse {
    fn from(resp: pb::ScanWorkflowExecutionsResponse) -> Self {
        api::ScanWorkflowExecutionsResponse {
            executions: resp
                .executions
                .into_iter()
                .map(pb_workflow_execution_info_to_api)
                .collect(),
            next_page_token: if resp.next_page_token.is_empty() {
                None
            } else {
                Some(resp.next_page_token)
            },
        }
    }
}

// ============================================================================
// Count Workflow Executions
// ============================================================================

impl From<api::CountWorkflowExecutionsRequest> for pb::CountWorkflowExecutionsRequest {
    fn from(req: api::CountWorkflowExecutionsRequest) -> Self {
        pb::CountWorkflowExecutionsRequest {
            domain: req.domain,
            query: req.query.unwrap_or_default(),
        }
    }
}

impl From<pb::CountWorkflowExecutionsResponse> for api::CountWorkflowExecutionsResponse {
    fn from(resp: pb::CountWorkflowExecutionsResponse) -> Self {
        api::CountWorkflowExecutionsResponse { count: resp.count }
    }
}

// ============================================================================
// Get Search Attributes
// ============================================================================

impl From<api::GetSearchAttributesRequest> for pb::GetSearchAttributesRequest {
    fn from(_req: api::GetSearchAttributesRequest) -> Self {
        pb::GetSearchAttributesRequest {}
    }
}

impl From<pb::GetSearchAttributesResponse> for api::GetSearchAttributesResponse {
    fn from(resp: pb::GetSearchAttributesResponse) -> Self {
        let keys = resp
            .keys
            .into_iter()
            .map(|(k, v)| {
                // Unknown/Invalid wire types default to String, matching prior behaviour.
                (
                    k,
                    indexed_value_type_from_pb(v).unwrap_or(api::IndexedValueType::String),
                )
            })
            .collect();
        api::GetSearchAttributesResponse { keys }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    /// Issue #190: a known wire `IndexedValueType` maps to its domain counterpart,
    /// while an unknown/`Invalid` wire value falls back to `String` rather than
    /// being dropped.
    #[test]
    fn test_get_search_attributes_unknown_type_defaults_to_string() {
        let resp = pb::GetSearchAttributesResponse {
            keys: HashMap::from([
                ("KnownInt".to_string(), pb::IndexedValueType::Int as i32),
                ("UnknownType".to_string(), 9999), // no such wire variant
                (
                    "InvalidType".to_string(),
                    pb::IndexedValueType::Invalid as i32,
                ),
            ]),
        };

        let api: api::GetSearchAttributesResponse = resp.into();

        assert_eq!(api.keys.get("KnownInt"), Some(&api::IndexedValueType::Int));
        assert_eq!(
            api.keys.get("UnknownType"),
            Some(&api::IndexedValueType::String)
        );
        assert_eq!(
            api.keys.get("InvalidType"),
            Some(&api::IndexedValueType::String)
        );
    }
}
