//! Workflow and activity registry.
//!
//! This module provides the registry for registering workflows and activities.

use crabdance_activity::ActivityContext;
use crabdance_workflow::context::WorkflowContext;
pub use crabdance_workflow::ActivityError;
pub use crabdance_workflow::DefaultActivityError as ActivityErrorDefault;
pub use crabdance_workflow::DefaultWorkflowError as WorkflowErrorDefault;
pub use crabdance_workflow::WorkflowError;
use dashmap::DashMap;
use dyn_clone::DynClone;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

/// Workflow trait
pub trait Workflow: Send + Sync + DynClone {
    fn execute(
        &self,
        ctx: WorkflowContext,
        input: Option<Vec<u8>>,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, WorkflowErrorDefault>> + Send>>;

    /// The concrete Rust type name of this workflow, used as the default
    /// registration name when [`Registry::register_workflow_with_options`] is
    /// called without an explicit `name` (Go derives the registration name from
    /// the function name). The default implementation returns
    /// [`std::any::type_name`] of the concrete type, so it is never the
    /// placeholder literal `"workflow"`.
    fn type_name(&self) -> &'static str {
        std::any::type_name::<Self>()
    }
}

dyn_clone::clone_trait_object!(Workflow);

/// Activity trait
pub trait Activity: Send + Sync + DynClone {
    fn execute(
        &self,
        ctx: &ActivityContext,
        input: Option<Vec<u8>>,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, ActivityErrorDefault>> + Send>>;

    /// The concrete Rust type name of this activity, used as the default
    /// registration name when [`Registry::register_activity_with_options`] is
    /// called without an explicit `name` (Go derives the registration name from
    /// the function name). The default implementation returns
    /// [`std::any::type_name`] of the concrete type, so it is never the
    /// placeholder literal `"activity"`.
    fn type_name(&self) -> &'static str {
        std::any::type_name::<Self>()
    }
}

dyn_clone::clone_trait_object!(Activity);

/// Registry trait
pub trait Registry: Send + Sync {
    /// Register a workflow under `name`.
    ///
    /// Panics if `name` is already registered, mirroring Go's
    /// `RegisterWorkflow` (`registry.go`), which panics on a duplicate
    /// registration. Use [`register_workflow_with_options`] with
    /// `disable_already_registered_check` set to intentionally replace an
    /// existing registration.
    ///
    /// [`register_workflow_with_options`]: Registry::register_workflow_with_options
    fn register_workflow(&self, name: &str, workflow: Box<dyn Workflow>);

    /// Register a workflow with options.
    ///
    /// When `options.name` is `None` the registration name is derived from the
    /// workflow's concrete type ([`Workflow::type_name`]) — never the
    /// placeholder literal `"workflow"`. Panics on a duplicate registration
    /// unless `options.disable_already_registered_check` is set, in which case
    /// the earlier entry is replaced (Go's `RegisterWorkflowWithOptions`).
    fn register_workflow_with_options(
        &self,
        workflow: Box<dyn Workflow>,
        options: WorkflowRegisterOptions,
    );

    /// Get registered workflow info
    fn get_registered_workflows(&self) -> Vec<RegistryInfo>;

    /// Register an activity under `name`.
    ///
    /// Panics if `name` is already registered, mirroring Go's
    /// `RegisterActivity`. Use [`register_activity_with_options`] with
    /// `disable_already_registered_check` set to intentionally replace an
    /// existing registration.
    ///
    /// [`register_activity_with_options`]: Registry::register_activity_with_options
    fn register_activity(&self, name: &str, activity: Box<dyn Activity>);

    /// Register an activity with options.
    ///
    /// When `options.name` is `None` the registration name is derived from the
    /// activity's concrete type ([`Activity::type_name`]) — never the
    /// placeholder literal `"activity"`. Panics on a duplicate registration
    /// unless `options.disable_already_registered_check` is set, in which case
    /// the earlier entry is replaced (Go's `RegisterActivityWithOptions`).
    fn register_activity_with_options(
        &self,
        activity: Box<dyn Activity>,
        options: ActivityRegisterOptions,
    );

    /// Get registered activity info
    fn get_registered_activities(&self) -> Vec<RegistryInfo>;

    /// Get workflow by name
    fn get_workflow(&self, name: &str) -> Option<Box<dyn Workflow>>;

    /// Get activity by name
    fn get_activity(&self, name: &str) -> Option<Box<dyn Activity>>;
}

/// Workflow register options
#[derive(Debug, Clone, Default)]
pub struct WorkflowRegisterOptions {
    pub name: Option<String>,
    pub disable_already_registered_check: bool,
}

/// Activity register options
#[derive(Debug, Clone, Default)]
pub struct ActivityRegisterOptions {
    pub name: Option<String>,
    pub disable_already_registered_check: bool,
}

/// Registry information
#[derive(Debug, Clone)]
pub struct RegistryInfo {
    pub name: String,
    pub type_name: String,
}

/// Workflow registry implementation using DashMap for concurrent access
pub struct WorkflowRegistry {
    workflows: Arc<DashMap<String, Box<dyn Workflow>>>,
    activities: Arc<DashMap<String, Box<dyn Activity>>>,
}

impl WorkflowRegistry {
    pub fn new() -> Self {
        Self {
            workflows: Arc::new(DashMap::new()),
            activities: Arc::new(DashMap::new()),
        }
    }
}

impl Default for WorkflowRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for WorkflowRegistry {
    fn clone(&self) -> Self {
        Self {
            workflows: Arc::clone(&self.workflows),
            activities: Arc::clone(&self.activities),
        }
    }
}

impl WorkflowRegistry {
    /// Insert a workflow, enforcing the already-registered check unless
    /// `disable_check` is set. Panics on a duplicate when the check is enabled,
    /// mirroring Go's `registry.RegisterWorkflowWithOptions`.
    fn insert_workflow(&self, name: String, workflow: Box<dyn Workflow>, disable_check: bool) {
        if !disable_check && self.workflows.contains_key(&name) {
            panic!("workflow name \"{name}\" is already registered");
        }
        self.workflows.insert(name, workflow);
    }

    /// Insert an activity, enforcing the already-registered check unless
    /// `disable_check` is set. Panics on a duplicate when the check is enabled,
    /// mirroring Go's `registry.registerActivityFunction`.
    fn insert_activity(&self, name: String, activity: Box<dyn Activity>, disable_check: bool) {
        if !disable_check && self.activities.contains_key(&name) {
            panic!("activity type \"{name}\" is already registered");
        }
        self.activities.insert(name, activity);
    }
}

impl Registry for WorkflowRegistry {
    fn register_workflow(&self, name: &str, workflow: Box<dyn Workflow>) {
        self.insert_workflow(name.to_string(), workflow, false);
    }

    fn register_workflow_with_options(
        &self,
        workflow: Box<dyn Workflow>,
        options: WorkflowRegisterOptions,
    ) {
        // Default to the workflow's concrete type name (Go derives the register
        // name from the function name), never the placeholder literal "workflow".
        let name = options
            .name
            .unwrap_or_else(|| workflow.type_name().to_string());
        self.insert_workflow(name, workflow, options.disable_already_registered_check);
    }

    fn get_registered_workflows(&self) -> Vec<RegistryInfo> {
        self.workflows
            .iter()
            .map(|entry| RegistryInfo {
                name: entry.key().clone(),
                type_name: "workflow".to_string(),
            })
            .collect()
    }

    fn register_activity(&self, name: &str, activity: Box<dyn Activity>) {
        self.insert_activity(name.to_string(), activity, false);
    }

    fn register_activity_with_options(
        &self,
        activity: Box<dyn Activity>,
        options: ActivityRegisterOptions,
    ) {
        // Default to the activity's concrete type name (Go derives the register
        // name from the function name), never the placeholder literal "activity".
        let name = options
            .name
            .unwrap_or_else(|| activity.type_name().to_string());
        self.insert_activity(name, activity, options.disable_already_registered_check);
    }

    fn get_registered_activities(&self) -> Vec<RegistryInfo> {
        self.activities
            .iter()
            .map(|entry| RegistryInfo {
                name: entry.key().clone(),
                type_name: "activity".to_string(),
            })
            .collect()
    }

    fn get_workflow(&self, name: &str) -> Option<Box<dyn Workflow>> {
        self.workflows.get(name).map(|entry| entry.clone())
    }

    fn get_activity(&self, name: &str) -> Option<Box<dyn Activity>> {
        self.activities.get(name).map(|entry| entry.clone())
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;

    use super::*;

    // Two distinct workflow types so a test can tell which registration a lookup
    // resolved to via `type_name()` — without constructing a WorkflowContext.
    macro_rules! test_workflow {
        ($name:ident) => {
            #[derive(Clone)]
            struct $name;
            impl Workflow for $name {
                fn execute(
                    &self,
                    _ctx: WorkflowContext,
                    _input: Option<Vec<u8>>,
                ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, WorkflowErrorDefault>> + Send>>
                {
                    Box::pin(async move { Ok(vec![]) })
                }
            }
        };
    }

    macro_rules! test_activity {
        ($name:ident) => {
            #[derive(Clone)]
            struct $name;
            impl Activity for $name {
                fn execute(
                    &self,
                    _ctx: &ActivityContext,
                    _input: Option<Vec<u8>>,
                ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, ActivityErrorDefault>> + Send>>
                {
                    Box::pin(async move { Ok(vec![]) })
                }
            }
        };
    }

    test_workflow!(WfA);
    test_workflow!(WfB);
    test_activity!(ActA);
    test_activity!(ActB);

    #[test]
    fn test_register_and_lookup_the_workflow() {
        let registry = WorkflowRegistry::new();
        registry.register_workflow("Greet", Box::new(WfA));

        assert!(
            registry.get_workflow("Greet").is_some(),
            "registered workflow resolves"
        );
        assert!(registry.get_workflow("Missing").is_none());

        let infos = registry.get_registered_workflows();
        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].name, "Greet");
    }

    #[test]
    fn test_register_and_lookup_the_activity() {
        let registry = WorkflowRegistry::new();
        registry.register_activity("Charge", Box::new(ActA));

        assert!(
            registry.get_activity("Charge").is_some(),
            "registered activity resolves"
        );
        assert!(registry.get_activity("Missing").is_none());

        let infos = registry.get_registered_activities();
        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].name, "Charge");
    }

    #[test]
    #[should_panic(expected = "workflow name \"Dup\" is already registered")]
    fn test_duplicate_workflow_registration_panics() {
        // Mirrors Go's TestWorkflowRegistration "register duplicated workflow ...
        // (should panic)": a second registration under the same name is an error.
        let registry = WorkflowRegistry::new();
        registry.register_workflow("Dup", Box::new(WfA));
        registry.register_workflow("Dup", Box::new(WfB));
    }

    #[test]
    #[should_panic(expected = "activity type \"Dup\" is already registered")]
    fn test_duplicate_activity_registration_panics() {
        let registry = WorkflowRegistry::new();
        registry.register_activity("Dup", Box::new(ActA));
        registry.register_activity("Dup", Box::new(ActB));
    }

    #[test]
    fn test_disable_already_registered_check_replaces_workflow() {
        // With the check disabled, re-registration replaces the earlier entry
        // without panicking (Go's DisableAlreadyRegisteredCheck). The resolved
        // workflow is the later type, told apart via `type_name()`.
        let registry = WorkflowRegistry::new();
        registry.register_workflow("Dup", Box::new(WfA));
        registry.register_workflow_with_options(
            Box::new(WfB),
            WorkflowRegisterOptions {
                name: Some("Dup".to_string()),
                disable_already_registered_check: true,
            },
        );

        let looked_up = registry.get_workflow("Dup").expect("registered workflow");
        assert!(
            looked_up.type_name().contains("WfB"),
            "replaced by the later registration, got: {}",
            looked_up.type_name()
        );
        assert_eq!(registry.get_registered_workflows().len(), 1);
    }

    #[test]
    fn test_disable_already_registered_check_replaces_activity() {
        let registry = WorkflowRegistry::new();
        registry.register_activity("Dup", Box::new(ActA));
        registry.register_activity_with_options(
            Box::new(ActB),
            ActivityRegisterOptions {
                name: Some("Dup".to_string()),
                disable_already_registered_check: true,
            },
        );

        let looked_up = registry.get_activity("Dup").expect("registered activity");
        assert!(
            looked_up.type_name().contains("ActB"),
            "replaced by the later registration, got: {}",
            looked_up.type_name()
        );
        assert_eq!(registry.get_registered_activities().len(), 1);
    }

    #[test]
    #[should_panic(expected = "is already registered")]
    fn test_options_without_flag_still_panics_on_duplicate() {
        // register_*_with_options enforces the check when the flag is unset.
        let registry = WorkflowRegistry::new();
        registry.register_workflow("Dup", Box::new(WfA));
        registry.register_workflow_with_options(
            Box::new(WfB),
            WorkflowRegisterOptions {
                name: Some("Dup".to_string()),
                disable_already_registered_check: false,
            },
        );
    }

    #[test]
    fn test_options_none_name_derives_type_name_not_placeholder() {
        // The name-defaulting footgun: a missing name must derive from the
        // concrete type, never the literal "workflow"/"activity".
        let registry = WorkflowRegistry::new();
        registry.register_workflow_with_options(Box::new(WfA), WorkflowRegisterOptions::default());
        registry.register_activity_with_options(Box::new(ActA), ActivityRegisterOptions::default());

        let wf_name = registry.get_registered_workflows().remove(0).name;
        assert_ne!(
            wf_name, "workflow",
            "must not default to the placeholder literal"
        );
        assert!(wf_name.contains("WfA"), "derived name: {wf_name}");
        assert!(
            registry.get_workflow(&wf_name).is_some(),
            "resolvable under the derived name"
        );

        let act_name = registry.get_registered_activities().remove(0).name;
        assert_ne!(
            act_name, "activity",
            "must not default to the placeholder literal"
        );
        assert!(act_name.contains("ActA"), "derived name: {act_name}");
        assert!(
            registry.get_activity(&act_name).is_some(),
            "resolvable under the derived name"
        );
    }

    #[test]
    fn test_two_unnamed_options_registrations_do_not_collide() {
        // Two distinct workflow types registered without explicit names derive
        // distinct type-based names — the old "workflow" literal collapsed them
        // into one entry (the footgun this fixes).
        let registry = WorkflowRegistry::new();
        registry.register_workflow_with_options(Box::new(WfA), WorkflowRegisterOptions::default());
        registry.register_workflow_with_options(Box::new(WfB), WorkflowRegisterOptions::default());
        assert_eq!(
            registry.get_registered_workflows().len(),
            2,
            "distinct types must not collide under one default name"
        );
    }
}
