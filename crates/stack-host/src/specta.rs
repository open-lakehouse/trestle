//! The types front ends exchange with a [`Host`](crate::Host), for TypeScript bindings
//! generated with specta (feature `specta`).
//!
//! Every type a Host operation takes or returns derives [`specta::Type`]. A front end that
//! generates its bindings from its own commands (tauri-specta, say) gets these types through
//! them, so its bindings and the host can't drift. [`types`] registers them all, for a front
//! end that exports them on their own, and for the host's own checked-in bindings
//! (`crates/stack-host/bindings/host.ts`).
//!
//! Types whose Rust names would shadow a TypeScript global are exported under their own:
//! [`Error`] is `HostError` (and [`ErrorKind`]
//! `HostErrorKind`), the deploy engine's `Event` is `DeployEvent`, and its `Missing` is
//! `MissingSecret`.

use specta::Types;

use crate::{
    Error, ErrorKind, Json, databricks, deploy, kube, models, neon, run, services, state,
    toolchain, vars,
};

/// Every type a [`Host`](crate::Host) operation takes or returns.
pub fn types() -> Types {
    let types = Types::default()
        .register::<Error>()
        .register::<ErrorKind>()
        .register::<Json>()
        // Machine
        .register::<toolchain::DoctorReport>()
        .register::<databricks::DatabricksProfile>()
        .register::<databricks::ProfileProblem>()
        .register::<kube::KubeBinding>()
        .register::<kube::KubernetesTools>()
        // State
        .register::<state::WorkspaceInfo>()
        .register::<state::WorkspaceSnapshot>()
        .register::<state::EnvironmentDraft>()
        .register::<state::ReleaseInfo>()
        .register::<state::RevisionInfo>()
        .register::<state::Imported>()
        // Vars
        .register::<vars::VarTarget>()
        .register::<vars::VarInput>()
        .register::<vars::SecretRoute>()
        .register::<vars::VarsView>()
        .register::<vars::EffectiveView>()
        // Run
        .register::<run::StartOptions>()
        .register::<run::Started>()
        .register::<run::StartEvent>()
        .register::<run::DownOptions>()
        .register::<run::DownReport>()
        .register::<run::WorkspaceRun>()
        .register::<run::InstanceSummary>()
        .register::<run::InstanceChange>()
        .register::<run::LogEntry>()
        .register::<run::ReconcileReport>()
        .register::<run::CurrentEnvironment>()
        .register::<run::SecretNeeds>()
        // Neon
        .register::<neon::NeonTarget>()
        .register::<neon::NeonBranches>()
        .register::<neon::NeonBranch>()
        .register::<neon::NeonProject>()
        .register::<neon::NeonNeeds>()
        .register::<neon::BoundBranch>()
        .register::<neon::gateway::NeonGateway>()
        // Models
        .register::<models::ModelsChoice>()
        .register::<models::ModelsInfo>()
        .register::<models::ModelsApplied>()
        .register::<models::UpstreamCheck>()
        .register::<models::AgentConnect>()
        // Deploy
        .register::<deploy::DeployRequest>()
        .register::<deploy::Event>()
        .register::<deploy::SecretsReport>()
        // Services
        .register::<services::ServiceInfo>()
        .register::<services::ServiceRoot>()
        .register::<services::ServiceUi>();
    #[cfg(feature = "proxy")]
    let types = types
        .register::<services::proxy::ProxyRequest>()
        .register::<services::proxy::ResponseHead>()
        .register::<services::proxy::ProxyError>();
    types
}

/// [`types`] as TypeScript, with serde's shapes (tags, renames), under `header`: what
/// `bindings/host.ts` holds, for a front end that exports the host's types on their own.
pub fn typescript(header: &str) -> Result<String, specta_typescript::Error> {
    specta_typescript::Typescript::default()
        .header(header.to_owned())
        .export(&types(), specta_serde::Format)
}
