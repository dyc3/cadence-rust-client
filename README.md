# Crabdance - A Rust Client for Cadence

A Rust client library for [Cadence](https://cadenceworkflow.io/), Uber's distributed, scalable, durable, and highly available orchestration engine.

This is a port of the official [Cadence Go client](https://github.com/uber-go/crabdance_client) to Rust, providing idiomatic Rust APIs for workflow orchestration.

## Overview

This project is in very early stages of development. Use it at your own risk and expect breaking changes. 

The Cadence Rust Client provides:

- **Workflow Client** - Start, query, signal, and manage workflow executions
- **Domain Client** - Manage Cadence domains (register, describe, update, failover)
- **Worker** - Host and execute workflow and activity implementations
- **Workflow SDK** - Author workflows with deterministic execution guarantees
- **Activity SDK** - Implement activities with heartbeats and cancellation support
- **Testing Framework** - Unit test workflows and activities without a real server

## Architecture

The project is organized as a Cargo workspace with the following crates:

| Crate | Description |
|-------|-------------|
| `crabdance_proto` | Protocol definitions (Thrift/Protobuf) and generated types |
| `crabdance_core` | Core types, error handling, and serialization |
| `crabdance_client` | Client implementation for workflow operations |
| `crabdance_worker` | Worker for hosting workflow and activity executions |
| `crabdance_workflow` | Workflow authoring SDK with deterministic execution |
| `crabdance_activity` | Activity authoring SDK |
| `crabdance_testsuite` | Testing utilities and workflow replayer |

## Quick Start

### Setting up a Worker

> Compile-checked example: [`crabdance/examples/quick_start.rs`](crabdance/examples/quick_start.rs)
> (run with `cargo run -p crabdance --example quick_start`).

Workflows and activities are trait objects. Implement `Workflow`/`Activity`,
register them, and hand the worker a connected `WorkflowService`:

```rust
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

// An activity that builds a greeting for the supplied name.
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

// A workflow that greets a name by scheduling the `greet` activity.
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
```

### Macro-based Workflows and Activities

> Compile-checked in [`crabdance/tests/readme_macro_worker.rs`](crabdance/tests/readme_macro_worker.rs).
> (The `#[workflow]`/`#[activity]` macros resolve the `crabdance` crate path in a
> way that only works from a dependent crate, so this snippet is verified as a
> test rather than an `examples/` target.)

The `#[workflow]` / `#[activity]` macros let you author plain `async fn`s and
inject shared resources (config, connection pools, …) as typed arguments:

```rust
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

#[activity(name = "send_email")]
async fn send_email(
    _ctx: &ActivityContext,
    cfg: AppConfig,
    input: EmailRequest,
) -> Result<(), crabdance_worker::ActivityError> {
    println!("[{}] Sending to {}", cfg.environment, input.to);
    Ok(())
}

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

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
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
```

### Starting a Workflow

```rust
use crabdance_client::{Client, ClientOptions, StartWorkflowOptions, WorkflowClient};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Connect a client to the Cadence server for a domain.
    let client =
        WorkflowClient::connect("http://localhost:7833", "my-domain", ClientOptions::default())
            .await?;

    // Start a workflow. The input is opaque bytes — encode it however your
    // workflow decodes it (JSON here).
    let options = StartWorkflowOptions {
        id: "my-workflow-123".to_string(),
        task_list: "my-task-list".to_string(),
        ..Default::default()
    };

    let input = serde_json::to_vec(&serde_json::json!({ "name": "Alice" }))?;
    let execution = client
        .start_workflow(options, "GreetingWorkflow", Some(&input))
        .await?;

    println!("Started workflow: {:?}", execution);

    // Query the workflow's built-in stack trace.
    let _result = client
        .query_workflow("my-workflow-123", None, "__stack_trace", None)
        .await?;

    Ok(())
}
```

`start_workflow` and `query_workflow` are methods on the `Client` trait, so it
must be in scope.

### Testing Workflows

`WorkflowTestEnv` drives the *real* `WorkflowContext` in-memory, mocking
activities and auto-firing timers — no Cadence server required:

```rust
use crabdance_testsuite::WorkflowTestEnv;

#[tokio::test]
async fn test_greeting_workflow() {
    let mut env = WorkflowTestEnv::new();

    // Mock the `greet` activity the workflow schedules.
    env.on_activity_fn("greet", |args| {
        let greeting: serde_json::Value = serde_json::from_slice(&args.unwrap()).unwrap();
        let name = greeting["name"].as_str().unwrap().to_string();
        Ok(serde_json::to_vec(&format!("Hello, {name}!")).unwrap())
    });

    // Run the workflow body against the real context.
    let run = env.execute(|ctx| async move {
        let input = serde_json::to_vec(&serde_json::json!({ "name": "World" })).unwrap();
        ctx.execute_activity("greet", Some(input), Default::default())
            .await
    });

    let message: String = serde_json::from_slice(&run.unwrap_output()).unwrap();
    assert_eq!(message, "Hello, World!");
}
```

## Features

### Core Workflow Features

- ✅ Workflow execution with deterministic guarantees
- ✅ Activity scheduling with retry policies
- ✅ Child workflow execution
- ✅ Signals and queries
- ✅ Timers and delays
- ✅ Side effects and mutable side effects
- ✅ Versioning for backwards compatibility
- ✅ Search attributes
- ✅ Cancellation support

### Worker Features

- ✅ Concurrent task execution
- ✅ Rate limiting
- ✅ Sticky execution for performance
- ✅ Auto-scaling of pollers
- ✅ Heartbeat support for long-running activities
- ✅ Session management
- ✅ Interceptor chain for cross-cutting concerns

### Client Features

- ✅ Start, execute, and get workflows
- ✅ Signal and query workflows
- ✅ Cancel and terminate workflows
- ✅ List and scan workflows
- ✅ Domain management
- ✅ Async activity completion
- ✅ History retrieval

## Configuration

### Worker Options

```rust
use crabdance_worker::{NonDeterministicWorkflowPolicy, WorkerOptions};
use std::time::Duration;

let options = WorkerOptions {
    // Concurrency limits
    max_concurrent_activity_execution_size: 1000,
    max_concurrent_decision_task_execution_size: 1000,
    
    // Rate limiting (tasks per second)
    worker_activities_per_second: 100_000.0,
    worker_decision_tasks_per_second: 100_000.0,
    
    // Poller configuration
    max_concurrent_decision_task_pollers: 2,
    max_concurrent_activity_task_pollers: 2,
    
    // Sticky execution (caches workflow state)
    disable_sticky_execution: false,
    sticky_schedule_to_start_timeout: Duration::from_secs(5),
    
    // Non-determinism handling
    non_deterministic_workflow_policy: NonDeterministicWorkflowPolicy::BlockWorkflow,
    
    ..Default::default()
};
```

### Client Options

```rust
use crabdance_client::{ClientOptions, FeatureFlags};

let options = ClientOptions {
    identity: "my-client".to_string(),
    feature_flags: FeatureFlags {
        enable_execution_cache: true,
        enable_async_workflow_consistency: false,
        ..Default::default()
    },
    ..Default::default()
};
```

## Error Handling

The client uses a comprehensive error system:

```rust
use crabdance_core::{CadenceError, CustomError, TimeoutError};

match result {
    Err(CadenceError::Custom(e)) => {
        println!("Workflow error: {}", e.reason());
    }
    Err(CadenceError::Timeout(e)) => {
        println!("Timeout: {:?}", e.timeout_type());
    }
    Err(CadenceError::Canceled(_)) => {
        println!("Workflow was canceled");
    }
    _ => {}
}
```

## Architecture Highlights

### Deterministic Execution

Workflows in Cadence must be deterministic - they must produce the same results when replayed. The Rust client achieves this through:

1. **Event Sourcing** - All decisions (activities, timers, etc.) are recorded in the workflow history
2. **Replay-Based Execution** - Workers replay history events to reconstruct workflow state
3. **Side Effect Wrappers** - Non-deterministic operations (random, time, I/O) are wrapped and cached
4. **Decision State Machine** - Tracks the state of each decision through its lifecycle

### Sticky Execution

For performance, workflow state is cached on workers:

- Workers maintain an LRU cache of workflow executions (default 10K entries)
- Subsequent decision tasks for the same workflow are dispatched to the same worker
- This avoids replaying the entire history for every decision task

### Task Polling

Workers use long-polling to receive tasks:

- Decision task pollers poll the decision task list
- Activity task pollers poll the activity task list
- Supports both normal and sticky task lists
- Rate limiting prevents overwhelming the server

## License

MIT License - See [LICENSE](LICENSE) file for details.

## Contributing

Contributions are welcome! Please see [CONTRIBUTING.md](CONTRIBUTING.md) for guidelines.

## Acknowledgments

This project is a port of the [Cadence Go Client](https://github.com/uber-go/crabdance_client) by Uber.
