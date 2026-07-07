//! Structural-branch coverage for the `#[workflow]` / `#[activity]` /
//! `call_activity!` macros that have no happy-path usage anywhere else in the
//! tree. Each test exercises a distinct expansion branch end-to-end through the
//! generated wrapper so the branch cannot silently regress.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;

use crabdance::activity::{ActivityContext, ActivityInfo};
use crabdance::core::{
    FromResources, ResourceContext, ResourceError, WorkflowExecution, WorkflowInfo, WorkflowType,
};
use crabdance::macros::{activity, call_activity, workflow};
use crabdance::worker::registry::{ActivityError, Registry, WorkflowError, WorkflowRegistry};
use crabdance::workflow::WorkflowContext;

/// Two independently-resolved resource guards on a single activity — exercises
/// the macro's multi-guard binding loop (2+ `FromResources` args), which no other
/// test covers.
#[derive(Clone)]
struct Resources {
    greeting: String,
    suffix: String,
}

struct Greeting(String);
struct Suffix(String);

#[async_trait]
impl FromResources for Greeting {
    async fn get(ctx: ResourceContext<'_>) -> Result<Self, ResourceError> {
        ctx.resources::<Resources>()
            .map(|r| Greeting(r.greeting.clone()))
            .ok_or_else(|| ResourceError::new("resources not configured"))
    }
}

#[async_trait]
impl FromResources for Suffix {
    async fn get(ctx: ResourceContext<'_>) -> Result<Self, ResourceError> {
        ctx.resources::<Resources>()
            .map(|r| Suffix(r.suffix.clone()))
            .ok_or_else(|| ResourceError::new("resources not configured"))
    }
}

#[activity(name = "two_guard_activity")]
async fn two_guard_activity(
    _ctx: &ActivityContext,
    greeting: Greeting,
    suffix: Suffix,
    name: String,
) -> Result<String, ActivityError> {
    Ok(format!("{} {}{}", greeting.0, name, suffix.0))
}

fn test_activity_info() -> ActivityInfo {
    ActivityInfo {
        activity_id: "activity-1".to_string(),
        activity_type: "two_guard_activity".to_string(),
        task_token: vec![],
        workflow_execution: crabdance::activity::WorkflowExecution::new("wf", "run"),
        attempt: 1,
        scheduled_time: Utc::now(),
        started_time: Utc::now(),
        deadline: None,
        heartbeat_timeout: Duration::from_secs(0),
        heartbeat_details: None,
    }
}

#[tokio::test]
async fn test_activity_with_two_resource_guards_resolves_both() {
    let registry = WorkflowRegistry::new();
    two_guard_activity_cadence::register(&registry);
    let activity = registry
        .get_activity("two_guard_activity")
        .expect("activity registered");

    let resources = Resources {
        greeting: "Hello".to_string(),
        suffix: "!".to_string(),
    };
    let ctx = ActivityContext::with_resources(test_activity_info(), None, Arc::new(resources));

    let input = serde_json::to_vec(&"world".to_string()).expect("encode input");
    let output = activity
        .execute(&ctx, Some(input))
        .await
        .expect("activity ran");
    let decoded: String = serde_json::from_slice(&output).expect("decode output");
    assert_eq!(decoded, "Hello world!");
}

#[tokio::test]
async fn test_guarded_activity_without_resources_yields_retryable_error() {
    let registry = WorkflowRegistry::new();
    two_guard_activity_cadence::register(&registry);
    let activity = registry
        .get_activity("two_guard_activity")
        .expect("activity registered");

    // Context built with no resource set at all — `resource_context()` returns
    // `None`, so the macro-generated guard binding must produce the retryable
    // "resources not configured" error before the guard's own `FromResources`
    // impl runs.
    let ctx = ActivityContext::new(test_activity_info(), None);

    let input = serde_json::to_vec(&"world".to_string()).expect("encode input");
    let err = activity
        .execute(&ctx, Some(input))
        .await
        .expect_err("should fail without resources");

    assert!(err.is_retryable(), "error should be retryable: {err:?}");
    assert!(
        err.to_string().contains("resources not configured"),
        "unexpected error message: {err}"
    );
}

/// A `#[workflow]` whose context argument is taken **by reference**
/// (`ctx: &WorkflowContext`) — exercises the `ctx_by_ref` / `&ctx` binding branch
/// in the macro, which every other workflow test avoids by taking `ctx` by value.
#[workflow(name = "by_ref_workflow")]
async fn by_ref_workflow(ctx: &WorkflowContext, input: String) -> Result<String, WorkflowError> {
    // Touch `ctx` so the reference binding is genuinely used, not optimized away.
    let _ = ctx.workflow_info();
    Ok(format!("ref:{input}"))
}

#[tokio::test]
async fn test_workflow_taking_context_by_reference_runs() {
    let registry = WorkflowRegistry::new();
    by_ref_workflow_cadence::register(&registry);
    let workflow = registry
        .get_workflow("by_ref_workflow")
        .expect("workflow registered");

    let ctx = WorkflowContext::new(test_workflow_info("by_ref_workflow"));
    let input = serde_json::to_vec(&"hi".to_string()).expect("encode input");
    let output = workflow
        .execute(ctx, Some(input))
        .await
        .expect("workflow ran");
    let decoded: String = serde_json::from_slice(&output).expect("decode output");
    assert_eq!(decoded, "ref:hi");
}

/// A qualified activity path in `call_activity!(ctx, module::fn, ...)` — exercises
/// the macro's last-segment rewrite (`module::fn` → `module::fn_cadence::NAME`)
/// on a multi-segment path, which no other call site does. Compiling and
/// registering the workflow proves the rewritten path resolves.
mod activities {
    use super::*;

    #[activity(name = "qualified_activity")]
    pub async fn qualified_activity(
        _ctx: &ActivityContext,
        input: String,
    ) -> Result<String, ActivityError> {
        Ok(format!("did:{input}"))
    }
}

#[workflow(name = "qualified_path_workflow")]
async fn qualified_path_workflow(
    ctx: WorkflowContext,
    input: String,
) -> Result<String, WorkflowError> {
    let options = crabdance::core::ActivityOptions::default();
    let result: String =
        call_activity!(ctx, activities::qualified_activity, input, options).await?;
    Ok(result)
}

#[test]
fn test_call_activity_qualified_path_registers() {
    let registry = WorkflowRegistry::new();
    qualified_path_workflow_cadence::register(&registry);
    activities::qualified_activity_cadence::register(&registry);

    assert!(registry.get_workflow("qualified_path_workflow").is_some());
    assert!(registry.get_activity("qualified_activity").is_some());
    // The generated `NAME` const the qualified path rewrites to must equal the
    // registered activity type name.
    assert_eq!(
        activities::qualified_activity_cadence::NAME,
        "qualified_activity"
    );
}

fn test_workflow_info(name: &str) -> WorkflowInfo {
    WorkflowInfo {
        workflow_execution: WorkflowExecution::new("wf", "run"),
        workflow_type: WorkflowType {
            name: name.to_string(),
        },
        task_list: "test-task-list".to_string(),
        start_time: Utc::now(),
        execution_start_to_close_timeout: Duration::from_secs(10),
        task_start_to_close_timeout: Duration::from_secs(10),
        attempt: 1,
        continued_execution_run_id: None,
        parent_workflow_execution: None,
        cron_schedule: None,
        memo: None,
        search_attributes: None,
        domain: String::new(),
        original_run_id: None,
        parent_workflow_domain: None,
        retry_policy: None,
        first_execution_run_id: None,
        binary_checksum: None,
        decision_started_event_id: 0,
        history_bytes_server: 0,
        history_count: 0,
        total_history_bytes: 0,
        last_completion_result: None,
    }
}
