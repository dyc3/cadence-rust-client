//! Conversions for domain management operations

use crate::generated as pb;
use crate::workflow_service as api;

use super::helpers::*;

// ============================================================================
// Register Domain
// ============================================================================

impl From<api::RegisterDomainRequest> for pb::RegisterDomainRequest {
    fn from(req: api::RegisterDomainRequest) -> Self {
        // Determine if this is a global domain
        let is_global = req.is_global_domain.unwrap_or(false);

        // For local domains, ensure active_cluster_name is truly empty
        // Cadence's persistence layer has conditional checks that fail when
        // is_global_domain=false but active_cluster_name is set (even if empty string)
        let active_cluster_name = if is_global || !req.clusters.is_empty() {
            req.active_cluster_name
        } else {
            // For local domains without clusters, use empty string
            String::new()
        };

        pb::RegisterDomainRequest {
            security_token: req.security_token.unwrap_or_default(),
            name: req.name,
            description: req.description.unwrap_or_default(),
            owner_email: req.owner_email,
            workflow_execution_retention_period: seconds_to_duration(Some(
                req.workflow_execution_retention_period_in_days * 86400, // days to seconds
            )),
            clusters: req
                .clusters
                .into_iter()
                .map(|c| pb::ClusterReplicationConfiguration {
                    cluster_name: c.cluster_name,
                })
                .collect(),
            active_cluster_name,
            data: req.data,
            is_global_domain: is_global,
            history_archival_status: archival_status_to_pb(req.history_archival_status),
            history_archival_uri: req.history_archival_uri.unwrap_or_default(),
            visibility_archival_status: archival_status_to_pb(req.visibility_archival_status),
            visibility_archival_uri: req.visibility_archival_uri.unwrap_or_default(),
            active_clusters: None,
            active_clusters_by_region: std::collections::HashMap::new(),
        }
    }
}

// ============================================================================
// Describe Domain
// ============================================================================

impl From<api::DescribeDomainRequest> for pb::DescribeDomainRequest {
    fn from(req: api::DescribeDomainRequest) -> Self {
        let describe_by = if let Some(uuid) = req.uuid {
            Some(pb::describe_domain_request::DescribeBy::Id(uuid))
        } else {
            req.name.map(pb::describe_domain_request::DescribeBy::Name)
        };

        pb::DescribeDomainRequest { describe_by }
    }
}

impl From<pb::DescribeDomainResponse> for api::DescribeDomainResponse {
    fn from(resp: pb::DescribeDomainResponse) -> Self {
        if let Some(d) = resp.domain {
            let domain_info = Some(api::DomainInfo {
                name: d.name.clone(),
                status: Some(
                    domain_status_from_pb(d.status).unwrap_or(api::DomainStatus::Registered),
                ),
                description: d.description.clone(),
                owner_email: d.owner_email.clone(),
                data: d.data.clone(),
                uuid: d.id.clone(),
            });

            let configuration = Some(api::DomainConfiguration {
                workflow_execution_retention_period_in_days: duration_to_seconds(
                    d.workflow_execution_retention_period,
                )
                .unwrap_or(0)
                    / 86400, // seconds to days
                emit_metric: d.bad_binaries.is_some(),
                history_archival_status: archival_status_from_pb(d.history_archival_status),
                history_archival_uri: d.history_archival_uri.clone(),
                visibility_archival_status: archival_status_from_pb(d.visibility_archival_status),
                visibility_archival_uri: d.visibility_archival_uri.clone(),
            });

            let replication_configuration = Some(api::DomainReplicationConfiguration {
                active_cluster_name: d.active_cluster_name,
                clusters: d
                    .clusters
                    .into_iter()
                    .map(|c| api::ClusterReplicationConfiguration {
                        cluster_name: c.cluster_name,
                    })
                    .collect(),
            });

            api::DescribeDomainResponse {
                domain_info,
                configuration,
                replication_configuration,
            }
        } else {
            api::DescribeDomainResponse {
                domain_info: None,
                configuration: None,
                replication_configuration: None,
            }
        }
    }
}

// ============================================================================
// Update Domain
// ============================================================================

impl From<api::UpdateDomainRequest> for pb::UpdateDomainRequest {
    fn from(req: api::UpdateDomainRequest) -> Self {
        let mut update_req = pb::UpdateDomainRequest {
            security_token: req.security_token.unwrap_or_default(),
            name: req.name.unwrap_or_default(),
            update_mask: None,
            description: String::new(),
            owner_email: String::new(),
            data: std::collections::HashMap::new(),
            workflow_execution_retention_period: None,
            bad_binaries: None,
            history_archival_status: 0,
            history_archival_uri: String::new(),
            visibility_archival_status: 0,
            visibility_archival_uri: String::new(),
            delete_bad_binary: String::new(),
            active_cluster_name: String::new(),
            clusters: Vec::new(),
            failover_timeout: None,
            active_clusters: None,
        };

        // The server only updates fields named in the update_mask. Without it, an
        // UpdateDomain is interpreted as touching every field — including replication
        // config — which Cadence rejects on local domains. Collect the proto field
        // paths for exactly the sections the caller provided.
        let mut paths: Vec<String> = Vec::new();

        // Apply updated_info fields
        if let Some(info) = req.updated_info {
            update_req.description = info.description;
            update_req.owner_email = info.owner_email;
            update_req.data = info.data;
            paths.push("description".to_string());
            paths.push("owner_email".to_string());
            paths.push("data".to_string());
        }

        // Apply configuration fields
        if let Some(config) = req.configuration {
            update_req.workflow_execution_retention_period = seconds_to_duration(Some(
                config.workflow_execution_retention_period_in_days * 86400,
            ));
            update_req.history_archival_status = config
                .history_archival_status
                .map(|s| s as i32)
                .unwrap_or(0);
            update_req.history_archival_uri = config.history_archival_uri;
            update_req.visibility_archival_status = config
                .visibility_archival_status
                .map(|s| s as i32)
                .unwrap_or(0);
            update_req.visibility_archival_uri = config.visibility_archival_uri;
            paths.push("workflow_execution_retention_period".to_string());
            paths.push("history_archival_status".to_string());
            paths.push("history_archival_uri".to_string());
            paths.push("visibility_archival_status".to_string());
            paths.push("visibility_archival_uri".to_string());
        }

        // Apply replication configuration
        if let Some(repl) = req.replication_configuration {
            update_req.active_cluster_name = repl.active_cluster_name;
            update_req.clusters = repl
                .clusters
                .into_iter()
                .map(|c| pb::ClusterReplicationConfiguration {
                    cluster_name: c.cluster_name,
                })
                .collect();
            paths.push("active_cluster_name".to_string());
            paths.push("clusters".to_string());
        }

        // Apply delete-bad-binary (a standalone updatable field).
        if let Some(bad) = req.delete_bad_binary {
            update_req.delete_bad_binary = bad;
            paths.push("delete_bad_binary".to_string());
        }

        if !paths.is_empty() {
            update_req.update_mask = Some(::prost_types::FieldMask { paths });
        }

        update_req
    }
}

impl From<pb::UpdateDomainResponse> for api::UpdateDomainResponse {
    fn from(resp: pb::UpdateDomainResponse) -> Self {
        if let Some(d) = resp.domain {
            let domain_info = Some(api::DomainInfo {
                name: d.name.clone(),
                status: Some(
                    domain_status_from_pb(d.status).unwrap_or(api::DomainStatus::Registered),
                ),
                description: d.description.clone(),
                owner_email: d.owner_email.clone(),
                data: d.data.clone(),
                uuid: d.id.clone(),
            });

            let configuration = Some(api::DomainConfiguration {
                workflow_execution_retention_period_in_days: duration_to_seconds(
                    d.workflow_execution_retention_period,
                )
                .unwrap_or(0)
                    / 86400,
                emit_metric: d.bad_binaries.is_some(),
                history_archival_status: archival_status_from_pb(d.history_archival_status),
                history_archival_uri: d.history_archival_uri.clone(),
                visibility_archival_status: archival_status_from_pb(d.visibility_archival_status),
                visibility_archival_uri: d.visibility_archival_uri.clone(),
            });

            let replication_configuration = Some(api::DomainReplicationConfiguration {
                active_cluster_name: d.active_cluster_name,
                clusters: d
                    .clusters
                    .into_iter()
                    .map(|c| api::ClusterReplicationConfiguration {
                        cluster_name: c.cluster_name,
                    })
                    .collect(),
            });

            api::UpdateDomainResponse {
                domain_info,
                configuration,
                replication_configuration,
            }
        } else {
            api::UpdateDomainResponse {
                domain_info: None,
                configuration: None,
                replication_configuration: None,
            }
        }
    }
}

// ============================================================================
// Failover Domain
// ============================================================================

impl From<api::FailoverDomainRequest> for pb::FailoverDomainRequest {
    fn from(req: api::FailoverDomainRequest) -> Self {
        // Use the first cluster from the list as the active cluster name
        let active_cluster = req.clusters.first().cloned().unwrap_or_default();

        pb::FailoverDomainRequest {
            domain_name: req.name,
            domain_active_cluster_name: active_cluster,
            active_clusters: None,
            reason: String::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn base_register_request() -> api::RegisterDomainRequest {
        api::RegisterDomainRequest {
            name: "d".to_string(),
            description: None,
            owner_email: "o@example.com".to_string(),
            workflow_execution_retention_period_in_days: 3,
            emit_metric: None,
            clusters: Vec::new(),
            active_cluster_name: "primary".to_string(),
            data: HashMap::new(),
            security_token: None,
            is_global_domain: None,
            history_archival_status: None,
            history_archival_uri: None,
            visibility_archival_status: None,
            visibility_archival_uri: None,
        }
    }

    /// Local domain with no clusters: `active_cluster_name` must be blanked, or
    /// Cadence's persistence layer rejects the register (the `!is_global &&
    /// clusters.is_empty()` branch).
    #[test]
    fn test_register_local_empty_clusters_blanks_active_cluster() {
        let req = base_register_request();
        let pb: pb::RegisterDomainRequest = req.into();

        assert!(!pb.is_global_domain);
        assert_eq!(pb.active_cluster_name, "");
        assert_eq!(
            pb.workflow_execution_retention_period.unwrap().seconds,
            3 * 86400
        );
    }

    /// Global domain: `active_cluster_name` is preserved (the `is_global` branch).
    #[test]
    fn test_register_global_preserves_active_cluster() {
        let req = api::RegisterDomainRequest {
            is_global_domain: Some(true),
            ..base_register_request()
        };
        let pb: pb::RegisterDomainRequest = req.into();

        assert!(pb.is_global_domain);
        assert_eq!(pb.active_cluster_name, "primary");
    }

    /// Local domain WITH clusters: `active_cluster_name` is preserved (the
    /// `!clusters.is_empty()` branch), and the cluster list carries through.
    #[test]
    fn test_register_local_with_clusters_preserves_active_cluster() {
        let req = api::RegisterDomainRequest {
            is_global_domain: Some(false),
            clusters: vec![api::ClusterReplicationConfiguration {
                cluster_name: "primary".to_string(),
            }],
            ..base_register_request()
        };
        let pb: pb::RegisterDomainRequest = req.into();

        assert!(!pb.is_global_domain);
        assert_eq!(pb.active_cluster_name, "primary");
        assert_eq!(pb.clusters.len(), 1);
        assert_eq!(pb.clusters[0].cluster_name, "primary");
    }

    fn empty_update_request() -> api::UpdateDomainRequest {
        api::UpdateDomainRequest {
            name: Some("d".to_string()),
            uuid: None,
            updated_info: None,
            configuration: None,
            replication_configuration: None,
            security_token: None,
            delete_bad_binary: None,
        }
    }

    /// An update touching no section produces no `update_mask` — the server must
    /// not interpret it as touching every field.
    #[test]
    fn test_update_domain_empty_produces_no_mask() {
        let pb: pb::UpdateDomainRequest = empty_update_request().into();
        assert_eq!(pb.update_mask, None);
    }

    #[test]
    fn test_update_domain_updated_info_mask() {
        let req = api::UpdateDomainRequest {
            updated_info: Some(api::UpdateDomainInfo {
                description: "desc".to_string(),
                owner_email: "o@example.com".to_string(),
                data: HashMap::from([("k".to_string(), "v".to_string())]),
            }),
            ..empty_update_request()
        };
        let pb: pb::UpdateDomainRequest = req.into();
        assert_eq!(
            pb.update_mask.unwrap().paths,
            vec!["description", "owner_email", "data"]
        );
    }

    #[test]
    fn test_update_domain_configuration_mask() {
        let req = api::UpdateDomainRequest {
            configuration: Some(api::DomainConfiguration {
                workflow_execution_retention_period_in_days: 7,
                emit_metric: false,
                history_archival_status: Some(api::ArchivalStatus::Enabled),
                history_archival_uri: "s3://h".to_string(),
                visibility_archival_status: Some(api::ArchivalStatus::Disabled),
                visibility_archival_uri: "s3://v".to_string(),
            }),
            ..empty_update_request()
        };
        let pb: pb::UpdateDomainRequest = req.into();
        assert_eq!(
            pb.update_mask.unwrap().paths,
            vec![
                "workflow_execution_retention_period",
                "history_archival_status",
                "history_archival_uri",
                "visibility_archival_status",
                "visibility_archival_uri",
            ]
        );
        assert_eq!(
            pb.workflow_execution_retention_period.unwrap().seconds,
            7 * 86400
        );
    }

    #[test]
    fn test_update_domain_replication_mask() {
        let req = api::UpdateDomainRequest {
            replication_configuration: Some(api::DomainReplicationConfiguration {
                active_cluster_name: "primary".to_string(),
                clusters: vec![api::ClusterReplicationConfiguration {
                    cluster_name: "primary".to_string(),
                }],
            }),
            ..empty_update_request()
        };
        let pb: pb::UpdateDomainRequest = req.into();
        assert_eq!(
            pb.update_mask.unwrap().paths,
            vec!["active_cluster_name", "clusters"]
        );
    }

    #[test]
    fn test_update_domain_delete_bad_binary_mask() {
        let req = api::UpdateDomainRequest {
            delete_bad_binary: Some("checksum-1".to_string()),
            ..empty_update_request()
        };
        let pb: pb::UpdateDomainRequest = req.into();
        assert_eq!(pb.update_mask.unwrap().paths, vec!["delete_bad_binary"]);
        assert_eq!(pb.delete_bad_binary, "checksum-1");
    }

    /// All sections populated: the mask concatenates each section's paths in
    /// order.
    #[test]
    fn test_update_domain_all_sections_mask() {
        let req = api::UpdateDomainRequest {
            updated_info: Some(api::UpdateDomainInfo {
                description: "desc".to_string(),
                owner_email: "o@example.com".to_string(),
                data: HashMap::new(),
            }),
            configuration: Some(api::DomainConfiguration {
                workflow_execution_retention_period_in_days: 7,
                emit_metric: false,
                history_archival_status: None,
                history_archival_uri: String::new(),
                visibility_archival_status: None,
                visibility_archival_uri: String::new(),
            }),
            replication_configuration: Some(api::DomainReplicationConfiguration {
                active_cluster_name: "primary".to_string(),
                clusters: Vec::new(),
            }),
            delete_bad_binary: Some("checksum-1".to_string()),
            ..empty_update_request()
        };
        let pb: pb::UpdateDomainRequest = req.into();
        assert_eq!(
            pb.update_mask.unwrap().paths,
            vec![
                "description",
                "owner_email",
                "data",
                "workflow_execution_retention_period",
                "history_archival_status",
                "history_archival_uri",
                "visibility_archival_status",
                "visibility_archival_uri",
                "active_cluster_name",
                "clusters",
                "delete_bad_binary",
            ]
        );
    }
}
