//! Quick-start worker example using the trait-based [`Workflow`]/[`Activity`] API.
//!
//! This is the compile-checked source for the "Setting up a Worker" section of
//! the crate README. Start a Cadence server first (see `docker compose up -d`),
//! then run:
//!
//! ```bash
//! cargo run -p crabdance --example quick_start
//! ```

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crabdance_activity::ActivityContext;
use crabdance_client::GrpcWorkflowServiceClient;
use crabdance_core::{ActivityOptions, TransportError};
use crabdance_proto::workflow_service::WorkflowService;
use crabdance_worker::registry::{
    Activity, ActivityError, Registry, Workflow, WorkflowError, WorkflowRegistry,
};
use crabdance_worker::{CadenceWorker, Worker, WorkerOptions};
use crabdance_workflow::WorkflowContext;

#[derive(Debug, Serialize, Deserialize)]
struct Greeting {
    name: String,
}

/// An activity that builds a greeting for the supplied name.
#[derive(Clone)]
struct GreetActivity;

impl Activity for GreetActivity {
    fn execute(
        &self,
        _ctx: &ActivityContext,
        input: Option<Vec<u8>>,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, ActivityError>> + Send>> {
        Box::pin(async move {
            let input = input.unwrap_or_default();
            let greeting: Greeting =
                serde_json::from_slice(&input).map_err(ActivityError::execution_failed_error)?;
            let message = format!("Hello, {}!", greeting.name);
            serde_json::to_vec(&message).map_err(ActivityError::execution_failed_error)
        })
    }
}

/// A workflow that greets a name by scheduling the `greet` activity.
#[derive(Clone)]
struct GreetingWorkflow;

impl Workflow for GreetingWorkflow {
    fn execute(
        &self,
        ctx: WorkflowContext,
        input: Option<Vec<u8>>,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, WorkflowError>> + Send>> {
        Box::pin(async move {
            let options = ActivityOptions {
                schedule_to_close_timeout: Duration::from_secs(30),
                schedule_to_start_timeout: Duration::from_secs(30),
                start_to_close_timeout: Duration::from_secs(30),
                ..Default::default()
            };
            let result = ctx.execute_activity("greet", input, options).await?;
            Ok(result)
        })
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Connect to the Cadence server and expose it as a `WorkflowService`.
    let client =
        GrpcWorkflowServiceClient::connect("http://localhost:7833", "my-domain", None).await?;
    let service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync> = Arc::new(client);

    // Register the workflow and activity implementations.
    let registry = Arc::new(WorkflowRegistry::new());
    registry.register_workflow("GreetingWorkflow", Box::new(GreetingWorkflow));
    registry.register_activity("greet", Box::new(GreetActivity));

    // Configure worker concurrency and identity.
    let options = WorkerOptions {
        max_concurrent_activity_execution_size: 100,
        max_concurrent_decision_task_execution_size: 100,
        identity: "my-worker".to_string(),
        ..Default::default()
    };

    // Create and run the worker until Ctrl+C.
    let worker = CadenceWorker::new("my-domain", "my-task-list", options, registry, service);
    worker.run().await?;

    Ok(())
}
