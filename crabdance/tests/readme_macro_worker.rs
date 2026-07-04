//! Compile-check for the macro-based worker example shown in the README's
//! "Macro-based Workflows and Activities" section.
//!
//! The `#[workflow]` / `#[activity]` macros resolve the `crabdance` crate path
//! via `proc_macro_crate`, which reports the crate as *itself* inside an
//! `examples/` target (emitting an invalid `::crate::…` path) but resolves it as
//! an external crate inside a `tests/` target. So this snippet lives here as a
//! test rather than under `examples/`. Keep it in sync with the README.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crabdance_activity::{activity, ActivityContext};
use crabdance_client::GrpcWorkflowServiceClient;
use crabdance_core::{
    ActivityOptions, FromResources, ResourceContext, ResourceError, TransportError,
};
use crabdance_proto::workflow_service::WorkflowService;
use crabdance_worker::{CadenceWorker, Registry, Worker, WorkerOptions, WorkflowRegistry};
use crabdance_workflow::{call_activity, workflow, WorkflowContext};

#[derive(Debug, Serialize, Deserialize)]
struct WelcomeInput {
    email: String,
    name: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct EmailRequest {
    to: String,
    subject: String,
    body: String,
}

/// An activity that "sends" an email. The `AppConfig` argument is injected from
/// the worker's resources via [`FromResources`] before `input` is decoded.
#[activity(name = "send_email")]
async fn send_email(
    _ctx: &ActivityContext,
    cfg: AppConfig,
    input: EmailRequest,
) -> Result<(), crabdance_worker::ActivityError> {
    println!("[{}] Sending to {}", cfg.environment, input.to);
    Ok(())
}

/// A workflow that sends a welcome email by scheduling the `send_email`
/// activity. `AppConfig` is likewise injected from resources.
#[workflow(name = "welcome_flow")]
async fn welcome_flow(
    ctx: WorkflowContext,
    _cfg: AppConfig,
    input: WelcomeInput,
) -> Result<(), crabdance_worker::WorkflowError> {
    let options = ActivityOptions {
        schedule_to_close_timeout: Duration::from_secs(30),
        schedule_to_start_timeout: Duration::from_secs(30),
        start_to_close_timeout: Duration::from_secs(30),
        heartbeat_timeout: Duration::from_secs(0),
        ..Default::default()
    };

    let request = EmailRequest {
        to: input.email,
        subject: "Welcome".to_string(),
        body: format!("Hi {}, welcome!", input.name),
    };

    let _: () = call_activity!(ctx, send_email, request, options).await?;
    Ok(())
}

fn register_all(registry: &dyn Registry) {
    welcome_flow_cadence::register(registry);
    send_email_cadence::register(registry);
}

/// Resources shared with every workflow/activity on the worker.
#[derive(Clone)]
struct Resources {
    config: AppConfig,
}

#[derive(Clone)]
struct AppConfig {
    environment: String,
}

#[async_trait]
impl FromResources for AppConfig {
    async fn get(ctx: ResourceContext<'_>) -> Result<Self, ResourceError> {
        ctx.resources::<Resources>()
            .map(|resources| resources.config.clone())
            .ok_or_else(|| ResourceError::new("resources not configured"))
    }
}

/// The `main`-equivalent worker wiring. Never invoked (it would connect to a
/// live server and block on `run`), but fully type-checked so the README worker
/// snippet cannot silently rot.
#[allow(dead_code)]
async fn run_worker() -> Result<(), Box<dyn std::error::Error>> {
    let registry = Arc::new(WorkflowRegistry::new());
    register_all(registry.as_ref());

    let resources = Resources {
        config: AppConfig {
            environment: "dev".to_string(),
        },
    };

    // Connect to the Cadence server and expose it as a `WorkflowService`.
    let client =
        GrpcWorkflowServiceClient::connect("http://localhost:7833", "my-domain", None).await?;
    let service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync> = Arc::new(client);

    let worker = CadenceWorker::new(
        "my-domain",
        "my-task-list",
        WorkerOptions::default(),
        registry,
        service,
    )
    .with_resources(resources);
    worker.run().await?;

    Ok(())
}

#[tokio::test]
async fn test_register_all_registers_welcome_flow_and_send_email() {
    let registry = WorkflowRegistry::new();
    register_all(&registry);

    assert!(registry.get_workflow("welcome_flow").is_some());
    assert!(registry.get_activity("send_email").is_some());
}
