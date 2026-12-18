//! The serializable projection of a settled [`Plan`] and of a [`Catalog`].
//!
//! Several planner types are deliberately **not** `Serialize`:
//! [`ResolvedGraph`](crate::ResolvedGraph)'s nodes are `Arc<dyn Module>` trait objects, and the
//! gateway config types keep serialization at the artifact-renderer boundary. This module
//! defines plain `#[derive(Serialize)]` DTOs and projects the planner's output into them, so a
//! consumer (the browser planner, the CLI's JSON output) never sees a trait object. It is pure
//! and compiles on every target.
//!
//! [`editor`] is the environment editor's planner over it, on the editor's JSON: what the
//! browser's wasm planner and a native host both call.

pub mod editor;
pub mod export;
pub mod mermaid;
pub mod topology;

use std::collections::BTreeMap;

use crate::{
    Catalog, ClusterConfig, DeployPhase, DeployStep, EnvManifest, GatewayConfig, GatewayRoute,
    HelperService, HostedKind, HostedResource, Integration, IntegrationSpec, Knob,
    LOCAL_CREDENTIALS, ListenerConfig, LocalCredentialError, LocalCredentials, ManifestError, Plan,
    PlanCtx, PlanError, ProtocolOffer, RELEASE_MANIFEST_FILE, RenderError, Role, SECRETS_ENV_PATH,
    Selection, ServiceSpec, TargetId, baseline_catalog, baseline_catalog_with, baseline_selection,
    builtin_targets,
};
use serde::Serialize;

pub use self::mermaid::graph_mermaid;
pub use self::topology::{
    CLIENTS_NODE_ID, ExposedDto, ExposedKind, GraphDto, GraphNodeDto, NodeKind, ProvisionedDto,
    ResourceNounDto, SurfaceDto, SurfaceKind, TopologyEdgeDto, graph_dto, resource_nouns,
};

/// The whole selectable catalog, projected for the picker UI: every module with the metadata a
/// user needs to choose it (name/summary/category), its relationships (requires/conflicts), the
/// capability it provides, and its tunable knobs.
#[derive(Debug, Clone, Serialize)]
pub struct CatalogDto {
    /// Every module in the catalog, in catalog order.
    pub modules: Vec<ModuleDto>,
    /// A sensible starting selection (the baseline lakehouse), so the UI can open pre-populated.
    pub default_selection: Selection,
    /// The deploy targets an environment can run on, the default (Docker Compose) first.
    pub targets: Vec<TargetDto>,
    /// The in-stack credentials a [bundle](bundle_result) can be given fresh values for.
    pub local_credentials: Vec<LocalCredentialDto>,
}

/// One in-stack credential (see [`LocalCredential`](crate::LocalCredential)), for a consumer
/// that generates its value. Its default is deliberately not projected.
#[derive(Debug, Clone, Serialize)]
pub struct LocalCredentialDto {
    /// Its key (e.g. `"postgres_password"`).
    pub key: String,
    /// What it is.
    pub description: String,
    /// The shortest value accepted.
    pub min_len: usize,
    /// The longest value accepted.
    pub max_len: usize,
}

/// One deploy target an environment can run on.
#[derive(Debug, Clone, Serialize)]
pub struct TargetDto {
    /// Stable target id (e.g. `"compose"`), what [`plan_result`] takes.
    pub id: String,
    /// Human-readable name (e.g. `"Docker Compose"`).
    pub display_name: String,
}

/// One selectable module, projected from the [`Module`](crate::Module) trait (which is not `Serialize`).
#[derive(Debug, Clone, Serialize)]
pub struct ModuleDto {
    /// Stable module id (e.g. `"mlflow"`).
    pub id: String,
    /// The implementation the module packages, as an architecture-model element id (see
    /// [`Module::model`](crate::Module::model)).
    pub model: Option<String>,
    /// Human-readable name for a card title; falls back to the id when unset.
    pub display_name: Option<String>,
    /// One-line summary for the card body.
    pub summary: Option<String>,
    /// Wizard category the module slots into (e.g. `"ml"`, `"storage"`), for grouping.
    pub category: Option<String>,
    /// The capability this module provides (e.g. `"experiment_tracking"`), for the
    /// capability-based picker.
    pub provider_of: Option<String>,
    /// Ids of modules this one requires (pulled in transitively when selected).
    pub requires: Vec<String>,
    /// Ids of modules this one cannot coexist with (selecting both is a plan error).
    pub conflicts_with: Vec<String>,
    /// The resource kinds this module provisions on request (e.g. `"relational_db"` for a
    /// database server), so the UI can offer to add an extra database or bucket to it.
    pub resource_kinds: Vec<String>,
    /// What this module calls each kind of resource it provisions (databases, buckets,
    /// containers), for labels.
    pub resource_nouns: Vec<ResourceNounDto>,
    /// The user-tunable config knobs this module exposes. `Knob` already derives `Serialize`, so
    /// it is reused verbatim.
    pub knobs: Vec<Knob>,
    /// The helper containers (init jobs, sidecars) the module may run beside its services.
    pub helpers: Vec<HelperService>,
    /// Set for a hosted provider (a managed database or cloud object store the stack uses but
    /// does not run): what it stands for and the configuration it uses until the selection's
    /// `hosted` entry overrides it.
    pub hosted: Option<HostedModuleDto>,
    /// Set for a service module that can run as a function: the slug it is deployed under. A
    /// selection hosts it with a `hosted` entry whose connection is `{ kind = "function" }`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub function: Option<String>,
    /// Set for a service module that can run as a Databricks App: the app's name. A selection
    /// hosts it with a `hosted` entry whose connection is `{ kind = "app" }`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    /// The API it serves, when other implementations serve the same one (e.g.
    /// `unity-catalog`): modules with the same `api` are alternatives for one component.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api: Option<String>,
    /// The APIs it needs some implementation of (e.g. `unity-catalog`): the stack's server of
    /// each, else one the planner pulls in.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub requires_apis: Vec<String>,
    /// For a platform-feature provider: the protocols it serves its integrators.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub protocols: Vec<ProtocolOffer>,
    /// The platform features it can integrate with, and over which protocols.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub integrations: Vec<IntegrationSpec>,
}

/// A hosted provider module's kind and default configuration (see [`ModuleDto::hosted`]).
#[derive(Debug, Clone, Serialize)]
pub struct HostedModuleDto {
    /// What it stands for (`"postgres"`, `"s3"`, `"azure_blob"`, `"function"`).
    pub kind: HostedKind,
    /// The configuration used when the selection gives none.
    pub default: HostedResource,
}

/// The result of planning a selection: the runtime topology for the diagram, the resolved
/// services, a projected gateway layout, and the non-sensitive materialized files.
#[derive(Debug, Clone, Serialize)]
pub struct PlanResultDto {
    /// The functional topology (see [`topology`]) — the primary input to the React Flow
    /// "markitecture".
    pub graph: GraphDto,
    /// [`graph`](Self::graph) as a Mermaid flowchart (see [`graph_mermaid`]), for Markdown.
    pub mermaid: String,
    /// Each module's resolved services (`ServiceSpec` is `Serialize`), keyed by module id.
    pub services: BTreeMap<String, Vec<ServiceSpec>>,
    /// The gateway layout (listeners → routes, and upstream clusters), projected from the
    /// non-`Serialize` planner types.
    pub gateway: GatewayDto,
    /// Every non-sensitive file the plan materializes (compose fragments, configs, etc.).
    pub files: Vec<OutputFileDto>,
    /// The deployment steps, in order (see [`DeployStepDto`]).
    pub deploy: Vec<DeployStepDto>,
    /// Every host port the environment binds (see [`Plan::host_ports`]), sorted by port, for a
    /// consumer checking that environments sharing a host don't collide.
    pub host_ports: Vec<HostPortDto>,
    /// Every module's integration with each selected platform feature, on or off and why (see
    /// [`Plan::integrations`]).
    pub integrations: Vec<Integration>,
}

/// One host port a plan binds, with what binds it (see [`Plan::host_ports`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HostPortDto {
    /// The host port.
    pub port: u16,
    /// The module publishing it, or `<service>.<endpoint>` for a declared one.
    pub owner: String,
}

/// One deployment step, projected from [`DeployStep`]: what to do, in deployment order, for a
/// tool that walks an operator through it or automates it. A step's script is named by path;
/// its contents are among the materialized files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeployStepDto {
    /// The step's 1-based position in the deployment order.
    pub order: usize,
    /// When it happens (`provision`, `configure`, `start`, `verify`).
    pub phase: DeployPhase,
    /// The module that contributed it; absent for the deploy target's own step.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub module: Option<String>,
    /// The step's id, unique within its module.
    pub id: String,
    /// Its title.
    pub title: String,
    /// What to do, as Markdown.
    pub instructions: String,
    /// The path of the script that does it, if it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub script: Option<String>,
    /// The script's own commands, without its preamble, for a reader to see or paste into a
    /// shell opened at the environment's root that has run
    /// [`DEPLOY_SHELL_SETUP`](crate::DEPLOY_SHELL_SETUP).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commands: Option<String>,
}

/// Project rendered deployment steps (see [`DeployStepDto`]).
pub fn deploy_steps_dto(steps: &[DeployStep]) -> Vec<DeployStepDto> {
    steps
        .iter()
        .map(|s| DeployStepDto {
            order: s.order,
            phase: s.phase,
            module: s.module.as_ref().map(|m| m.as_str().to_string()),
            id: s.id.clone(),
            title: s.title.clone(),
            instructions: s.instructions.clone(),
            script: s.script.as_ref().map(|script| script.path.clone()),
            commands: s.script.as_ref().map(|script| script.body.clone()),
        })
        .collect()
}

/// One materialized file safe to expose in the browser (sensitive paths are filtered out).
#[derive(Debug, Clone, Serialize)]
pub struct OutputFileDto {
    /// Path relative to the environment root (e.g. `compose.yaml`, `modules/postgres/compose.yaml`).
    pub path: String,
    /// The file's rendered contents.
    pub contents: String,
}

/// The gateway layout, projected from the non-`Serialize` [`GatewayConfig`].
#[derive(Debug, Clone, Serialize)]
pub struct GatewayDto {
    /// The listeners (the shared, path-multiplexed one plus any dedicated ones).
    pub listeners: Vec<ListenerDto>,
    /// The upstream clusters the routes forward to.
    pub clusters: Vec<ClusterDto>,
    /// The Envoy admin port (published 1:1 on the host).
    pub admin_port: u16,
    /// Forward-auth, present only when the gateway's `auth` knob is on.
    pub auth: Option<AuthDto>,
    /// The in-network TLS listener for emulated public hostnames, present only when a module
    /// declares impersonated hosts.
    pub tls: Option<TlsDto>,
    /// The authorization policy check, present only when a policy engine is selected.
    pub policy: Option<PolicyDto>,
    /// The gateway's trace export, present only when its observability integration is on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tracing: Option<TracingDto>,
    /// The host name of the shared listener's HTTPS origin (`<label>.localhost`), present
    /// whenever the gateway signs requests in (forward-auth or OpenID Connect): a host-side
    /// browser then reaches it at `https://<secure_host>:<port>`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secure_host: Option<String>,
}

/// The gateway's trace export, projected from [`TracingConfig`](crate::TracingConfig).
#[derive(Debug, Clone, Serialize)]
pub struct TracingDto {
    /// The tracing backend's OTLP/gRPC cluster.
    pub cluster: String,
}

/// The gateway's forward-auth wiring, projected from [`AuthConfig`](crate::AuthConfig).
#[derive(Debug, Clone, Serialize)]
pub struct AuthDto {
    /// The upstream cluster the `ext_authz` check calls.
    pub cluster: String,
    /// The client-facing prefix of the provider's login portal (not gated).
    pub portal_prefix: String,
}

/// The gateway's authorization-policy wiring, projected from
/// [`PolicyConfig`](crate::PolicyConfig).
#[derive(Debug, Clone, Serialize)]
pub struct PolicyDto {
    /// The upstream cluster the gRPC `ext_authz` check calls.
    pub cluster: String,
}

/// The gateway's emulated-hostname TLS listener, projected from
/// [`TlsListenerConfig`](crate::TlsListenerConfig).
#[derive(Debug, Clone, Serialize)]
pub struct TlsDto {
    /// The listener's in-network port (never host-published).
    pub port: u16,
    /// Every emulated hostname, sorted.
    pub hosts: Vec<String>,
    /// The hostnames each upstream cluster answers.
    pub virtual_hosts: Vec<VirtualHostDto>,
}

/// The hostnames one upstream cluster answers on the TLS listener.
#[derive(Debug, Clone, Serialize)]
pub struct VirtualHostDto {
    /// The upstream cluster.
    pub cluster: String,
    /// The exact hostnames routed to it.
    pub hosts: Vec<String>,
}

/// A gateway listener and its routes.
#[derive(Debug, Clone, Serialize)]
pub struct ListenerDto {
    /// The host-published port this listener binds.
    pub host_port: u16,
    /// The routes on this listener, most-specific-first.
    pub routes: Vec<RouteDto>,
}

/// One route on a listener.
#[derive(Debug, Clone, Serialize)]
pub struct RouteDto {
    /// The client-facing prefix matched.
    pub prefix: String,
    /// The upstream cluster forwarded to.
    pub cluster: String,
    /// The upstream rewrite, if the path is changed before forwarding.
    pub rewrite: Option<String>,
}

/// An upstream cluster.
#[derive(Debug, Clone, Serialize)]
pub struct ClusterDto {
    /// The cluster's logical name (the service name).
    pub name: String,
    /// The upstream host (compose DNS name).
    pub host: String,
    /// The upstream port.
    pub port: u16,
}

/// Project the baseline catalog into a [`CatalogDto`] for the picker.
///
/// Reads each module through the [`Module`](crate::Module) trait accessors (the trait is not `Serialize`) and
/// reuses `Knob`'s own `Serialize` impl for the knob list.
pub fn catalog_dto() -> CatalogDto {
    catalog_dto_of(&baseline_catalog())
}

/// Project `catalog` (the baseline, or the baseline merged with custom manifests) for a picker
/// or a JSON listing.
pub fn catalog_dto_of(catalog: &Catalog) -> CatalogDto {
    let modules = catalog
        .modules()
        .iter()
        .map(|m| ModuleDto {
            id: m.id().as_str().to_string(),
            model: m.model().map(str::to_string),
            display_name: m.display_name().map(str::to_string),
            summary: m.summary().map(str::to_string),
            category: m.category().map(str::to_string),
            provider_of: m.provider_of().map(str::to_string),
            requires: m
                .requires()
                .iter()
                .map(|r| r.as_str().to_string())
                .collect(),
            conflicts_with: m
                .conflicts_with()
                .iter()
                .map(|c| c.as_str().to_string())
                .collect(),
            resource_kinds: m.provides().resource_kinds.keys().cloned().collect(),
            resource_nouns: resource_nouns(m.as_ref()),
            knobs: m.knobs().to_vec(),
            helpers: m.provides().helpers.clone(),
            hosted: m.hosted().map(|kind| HostedModuleDto {
                kind,
                default: m
                    .provides()
                    .hosted_default
                    .clone()
                    .unwrap_or_else(|| kind.default_resource()),
            }),
            function: m.provides().function.clone(),
            app: m.provides().app.as_ref().map(|a| a.name.clone()),
            api: m.provides().api.clone(),
            requires_apis: m.provides().requires_apis.clone(),
            protocols: m.provides().protocols.clone(),
            integrations: m.provides().integrations.clone(),
        })
        .collect();
    CatalogDto {
        modules,
        default_selection: baseline_selection(),
        targets: builtin_targets()
            .iter()
            .map(|t| TargetDto {
                id: t.id().0,
                display_name: t.display_name().to_string(),
            })
            .collect(),
        local_credentials: LOCAL_CREDENTIALS
            .iter()
            .map(|c| LocalCredentialDto {
                key: c.key.into(),
                description: c.description.into(),
                min_len: c.min_len,
                max_len: c.max_len,
            })
            .collect(),
    }
}

/// Project a [`GatewayConfig`] into a [`GatewayDto`].
fn gateway_dto(gateway: &GatewayConfig) -> GatewayDto {
    GatewayDto {
        listeners: gateway
            .listeners
            .iter()
            .map(|l: &ListenerConfig| ListenerDto {
                host_port: l.host_port,
                routes: l
                    .routes
                    .iter()
                    .map(|r: &GatewayRoute| RouteDto {
                        prefix: r.prefix.clone(),
                        cluster: r.cluster.clone(),
                        rewrite: r.rewrite.clone(),
                    })
                    .collect(),
            })
            .collect(),
        clusters: gateway
            .clusters
            .iter()
            .map(|c: &ClusterConfig| ClusterDto {
                name: c.name.clone(),
                host: c.host.clone(),
                port: c.port,
            })
            .collect(),
        admin_port: gateway.admin_port,
        secure_host: gateway.secure.as_ref().map(|s| s.public_host.clone()),
        auth: gateway.auth.as_ref().map(|a| AuthDto {
            cluster: a.cluster.clone(),
            portal_prefix: a.portal_prefix.clone(),
        }),
        tls: gateway.tls.as_ref().map(|t| TlsDto {
            port: t.port,
            hosts: t.hosts.clone(),
            virtual_hosts: t
                .virtual_hosts
                .iter()
                .map(|v| VirtualHostDto {
                    cluster: v.cluster.clone(),
                    hosts: v.hosts.clone(),
                })
                .collect(),
        }),
        policy: gateway.policy.as_ref().map(|p| PolicyDto {
            cluster: p.cluster.clone(),
        }),
        tracing: gateway.tracing.as_ref().map(|t| TracingDto {
            cluster: t.cluster.clone(),
        }),
    }
}

/// Why [`plan_result`] failed: the selection didn't plan, or the plan didn't render.
#[derive(Debug, thiserror::Error)]
pub enum PlanResultError {
    /// Planning the selection failed.
    #[error(transparent)]
    Plan(#[from] PlanError),
    /// Rendering the plan's files failed.
    #[error(transparent)]
    Render(#[from] RenderError),
}

/// Plan a selection against the baseline catalog and project the whole result into a
/// [`PlanResultDto`]. Pure — no I/O — so it runs identically native and on wasm32.
///
/// Plans for the deploy target `target` (Docker Compose when `None`) and otherwise uses
/// [`PlanCtx::default`] for the environment context (gateway service/ports, data root); the
/// planner itself prefers the providers the selection names. [`plan_result_in`] takes the
/// whole context.
pub fn plan_result(
    selection: &Selection,
    target: Option<&str>,
) -> Result<PlanResultDto, PlanResultError> {
    let ctx = PlanCtx {
        target: target.map(TargetId::from).unwrap_or_default(),
        ..PlanCtx::default()
    };
    plan_result_in(selection, &ctx)
}

/// Plan a selection under `ctx` (env name, ports, project, mesh — e.g. a workspace member's,
/// see [`WorkspaceManifest::apply`](crate::WorkspaceManifest::apply)) against the baseline
/// catalog, and project the result as [`plan_result`] does.
pub fn plan_result_in(
    selection: &Selection,
    ctx: &PlanCtx,
) -> Result<PlanResultDto, PlanResultError> {
    let plan = baseline_catalog().plan(selection, ctx)?;
    project_result(&plan)
}

/// Plan `manifest` with its whole [`PlanCtx`] (gateway ports, provider preferences, env name,
/// …) against `catalog`, and project the result as [`plan_result`] does. Where
/// [`plan_result`] defaults everything but the target, this honours a saved environment.
pub fn plan_result_for_manifest(
    manifest: &EnvManifest,
    catalog: &Catalog,
) -> Result<PlanResultDto, PlanResultError> {
    project_result(&manifest.plan(catalog)?)
}

/// Everything an environment needs on disk, for a consumer to package as a download: unlike
/// [`PlanResultDto::files`], it includes the credential-bearing files, plus the `env.toml` the
/// CLI re-renders it from.
#[derive(Debug, Clone, Serialize)]
pub struct BundleDto {
    /// The environment's name, a natural root directory and archive name.
    pub env_name: String,
    /// Every file, in materialization order, then `env.toml` and `secrets.env`.
    pub files: Vec<BundleFileDto>,
}

/// One file of a [`BundleDto`].
#[derive(Debug, Clone, Serialize)]
pub struct BundleFileDto {
    /// Path relative to the environment root.
    pub path: String,
    /// The file's contents.
    pub contents: String,
    /// It holds credentials: write it owner-only.
    pub sensitive: bool,
    /// It is a script to run: write it executable.
    pub executable: bool,
}

/// Why [`bundle_result`] failed.
#[derive(Debug, thiserror::Error)]
pub enum BundleError {
    /// A supplied credential was refused.
    #[error(transparent)]
    Credentials(#[from] LocalCredentialError),
    /// Planning the selection failed.
    #[error(transparent)]
    Plan(#[from] PlanError),
    /// Rendering the plan's files failed.
    #[error(transparent)]
    Render(#[from] RenderError),
    /// Serializing `env.toml` failed.
    #[error(transparent)]
    Manifest(#[from] ManifestError),
}

/// Plan a selection as [`plan_result`] does, with the in-stack services' credentials taken
/// from `credentials`, and collect every file of the rendered environment into a
/// [`BundleDto`]. Pure — no I/O.
///
/// The set credentials are also written to the bundle's `secrets.env` (see
/// [`LocalCredentials::to_secrets_env`]), so `trestle env render` in the unpacked directory
/// keeps them. Hosted resources' secrets are never known here: their `${VAR}` references stay
/// unresolved, and the bundle's README says how to set them.
pub fn bundle_result(
    selection: &Selection,
    target: Option<&str>,
    credentials: &LocalCredentials,
) -> Result<BundleDto, BundleError> {
    let ctx = PlanCtx {
        target: target.map(TargetId::from).unwrap_or_default(),
        ..PlanCtx::default()
    };
    bundle_result_in(selection, ctx, credentials)
}

/// [`bundle_result`] under a whole `ctx`, which the bundle's `env.toml` records.
pub fn bundle_result_in(
    selection: &Selection,
    ctx: PlanCtx,
    credentials: &LocalCredentials,
) -> Result<BundleDto, BundleError> {
    let catalog = baseline_catalog_with(credentials);
    let plan = catalog.plan(selection, &ctx)?;
    let materialized = plan.materialize()?;
    let scripts: Vec<&str> = materialized
        .deploy
        .iter()
        .filter_map(|step| step.script.as_ref().map(|s| s.path.as_str()))
        .collect();
    let mut files: Vec<BundleFileDto> = materialized
        .files
        .iter()
        .map(|f| BundleFileDto {
            path: f.path.clone(),
            contents: f.contents.clone(),
            sensitive: f.sensitive,
            executable: scripts.contains(&f.path.as_str()),
        })
        .collect();
    // The release manifest the deploy repository was rendered from, where `trestle env render`
    // reads it again (env.toml never holds it).
    if let Some(manifest) = &ctx.release_manifest {
        files.push(BundleFileDto {
            path: RELEASE_MANIFEST_FILE.into(),
            contents: serde_json::to_string_pretty(manifest)
                .expect("a release manifest serializes")
                + "\n",
            sensitive: false,
            executable: false,
        });
    }
    files.push(BundleFileDto {
        path: "env.toml".into(),
        contents: EnvManifest::new(selection.clone(), ctx).to_toml()?,
        sensitive: false,
        executable: false,
    });
    if !credentials.is_empty() {
        files.push(BundleFileDto {
            path: SECRETS_ENV_PATH.into(),
            contents: format!(
                "# The in-stack services' generated credentials; `trestle env render` reuses \
                 them.\n{}",
                credentials.to_secrets_env()
            ),
            sensitive: true,
            executable: false,
        });
    }
    Ok(BundleDto {
        env_name: plan.env_name.clone(),
        files,
    })
}

fn project_result(plan: &Plan) -> Result<PlanResultDto, PlanResultError> {
    let materialized = plan.materialize()?;
    let deploy = deploy_steps_dto(&materialized.deploy);
    // Omit secrets and LAYOUT.md — the topology diagram is the richer layout view.
    let files = materialized
        .files
        .into_iter()
        .filter(|f| !f.sensitive && f.path != "LAYOUT.md")
        .map(|f| OutputFileDto {
            path: f.path,
            contents: f.contents,
        })
        .collect();
    let graph = graph_dto(plan);
    Ok(PlanResultDto {
        mermaid: graph_mermaid(&graph),
        graph,
        services: services_by_module(plan),
        gateway: gateway_dto(&plan.gateway),
        files,
        deploy,
        host_ports: plan
            .host_ports()
            .into_iter()
            .map(|(port, owner)| HostPortDto { port, owner })
            .collect(),
        integrations: plan.integrations.clone(),
    })
}

/// Each module's resolved services, keyed by module id.
fn services_by_module(plan: &Plan) -> BTreeMap<String, Vec<ServiceSpec>> {
    plan.services
        .iter()
        .map(|(id, specs)| (id.as_str().to_string(), specs.clone()))
        .collect()
}

/// Well-known role strings, re-exported as a convenience for the JS side's role→theme map. Kept
/// here so a single Rust source lists them (they mirror [`Role`]'s consts).
pub const KNOWN_ROLES: &[&str] = &[
    Role::OBJECT_STORE,
    Role::RELATIONAL_DB,
    Role::DATA_CATALOG,
    Role::GATEWAY,
    Role::SQL_ENGINE,
    Role::EXPERIMENT_TRACKING,
    Role::TRACING,
    Role::LINEAGE,
    Role::AUTH,
    Role::POLICY,
    Role::AGENT_PLATFORM,
    Role::EGRESS,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_dto_projects_all_baseline_modules_with_knobs() {
        let dto = catalog_dto();
        // The baseline ships the common lakehouse modules.
        let ids: Vec<&str> = dto.modules.iter().map(|m| m.id.as_str()).collect();
        for expected in [
            "envoy",
            "postgres",
            "rustfs",
            "mlflow",
            "unity-catalog-oss",
            "omnigent",
        ] {
            assert!(
                ids.contains(&expected),
                "catalog missing {expected}: {ids:?}"
            );
        }
        // The gateway (envoy) module exposes its image knob, flagged advanced — proves knobs
        // project with their tier.
        let envoy = dto.modules.iter().find(|m| m.id == "envoy").unwrap();
        assert!(
            envoy.knobs.iter().any(|k| k.key == "image" && k.advanced),
            "envoy should expose an advanced `image` knob: {:?}",
            envoy.knobs
        );
        // The default selection is non-empty (opens the UI pre-populated).
        assert!(!dto.default_selection.modules.is_empty());
    }

    #[test]
    fn capability_provider_is_projected() {
        let dto = catalog_dto();
        let mlflow = dto.modules.iter().find(|m| m.id == "mlflow").unwrap();
        assert_eq!(mlflow.provider_of.as_deref(), Some("experiment_tracking"));
    }

    #[test]
    fn plan_result_in_plans_under_the_callers_context() {
        let ctx = PlanCtx {
            env_name: "prod".into(),
            gateway_host_port: 10080,
            gateway_admin_port: 10901,
            ..PlanCtx::default()
        };
        let result = plan_result_in(&Selection::modules(["unity-catalog-oss"]), &ctx).unwrap();
        let ports: Vec<u16> = result.host_ports.iter().map(|p| p.port).collect();
        assert!(
            ports.contains(&10080) && ports.contains(&10901),
            "{ports:?}"
        );
        assert!(!ports.contains(&9080), "{ports:?}");
    }

    #[test]
    fn plan_result_projects_graph_edges_and_files() {
        // Selecting mlflow pulls in its transitive requires (postgres, an object store, envoy).
        let selection = Selection::modules(["mlflow"]);
        let result = plan_result(&selection, None).expect("plan should succeed");

        let node_ids: Vec<&str> = result.graph.nodes.iter().map(|n| n.id.as_str()).collect();
        assert!(
            node_ids.contains(&"mlflow"),
            "graph missing mlflow: {node_ids:?}"
        );
        assert!(
            node_ids.contains(&"postgres"),
            "graph missing postgres: {node_ids:?}"
        );

        // mlflow uses its backing capabilities (the full topology is pinned in `topology`'s
        // tests).
        assert!(
            result.graph.edges.iter().any(|e| matches!(
                e,
                TopologyEdgeDto::Uses { from, to, .. } if from == "mlflow" && to == "postgres"
            )),
            "expected mlflow to use postgres: {:?}",
            result.graph.edges
        );

        // A node carries the role of its primary service (mlflow = experiment_tracking).
        let mlflow_node = result
            .graph
            .nodes
            .iter()
            .find(|n| n.id == "mlflow")
            .unwrap();
        assert_eq!(mlflow_node.role.as_deref(), Some("experiment_tracking"));

        let paths: Vec<&str> = result.files.iter().map(|f| f.path.as_str()).collect();
        assert!(
            paths.contains(&"compose.yaml"),
            "compose.yaml should be present: {paths:?}"
        );
        assert!(
            paths.contains(&"modules/mlflow/compose.yaml"),
            "module compose fragment should be present: {paths:?}"
        );
        assert!(
            !paths.contains(&"LAYOUT.md"),
            "LAYOUT.md should be omitted in favor of the topology diagram: {paths:?}"
        );
        assert!(
            !paths.contains(&".env"),
            "sensitive .env should be filtered: {paths:?}"
        );
        assert!(
            !paths.iter().any(|p| p.contains("/secrets/")),
            "secret files should be filtered: {paths:?}"
        );
    }

    /// The selection the `node/stack-wasm` fixtures are captured from.
    fn fixture_selection() -> Selection {
        Selection::modules(["postgres", "rustfs", "unity-catalog-oss", "mlflow"])
            .with_feature(crate::PlatformFeature::Identity)
            .with_feature(crate::PlatformFeature::Policy)
            .with_feature(crate::PlatformFeature::Observability)
    }

    #[test]
    #[ignore = "manual: regenerate node/stack-wasm fixture files"]
    fn dump_fixture_files_json() {
        let selection = fixture_selection();
        let result = plan_result(&selection, None).expect("plan should succeed");
        eprintln!(
            "{}",
            serde_json::to_string_pretty(&result.files).expect("serialize files")
        );
    }

    #[test]
    #[ignore = "manual: regenerate node/stack-wasm FIXTURE_CATALOG + FIXTURE_PLAN"]
    fn dump_fixture_plan_json() {
        // A borrowing struct, not `serde_json::json!`: `json!` sorts keys, while this keeps
        // the DTOs' declaration order (what the wasm build emits).
        #[derive(Serialize)]
        struct Dump<'a> {
            catalog: CatalogDto,
            graph: &'a GraphDto,
            mermaid: &'a str,
            services: &'a BTreeMap<String, Vec<ServiceSpec>>,
            gateway: &'a GatewayDto,
            deploy: &'a [DeployStepDto],
            integrations: &'a [Integration],
        }
        let result = plan_result(&fixture_selection(), None).expect("plan should succeed");
        let dump = Dump {
            catalog: catalog_dto(),
            graph: &result.graph,
            mermaid: &result.mermaid,
            services: &result.services,
            gateway: &result.gateway,
            deploy: &result.deploy,
            integrations: &result.integrations,
        };
        eprintln!(
            "{}",
            serde_json::to_string_pretty(&dump).expect("serialize plan")
        );
    }

    #[test]
    fn providers_name_their_resources_by_connection() {
        let catalog = catalog_dto();
        let nouns = |id: &str| -> Vec<(String, String)> {
            catalog
                .modules
                .iter()
                .find(|m| m.id == id)
                .expect("module in catalog")
                .resource_nouns
                .iter()
                .map(|n| (n.kind.clone(), n.plural.clone()))
                .collect()
        };
        assert_eq!(
            nouns("azurite"),
            [("object_store".into(), "containers".into())]
        );
        assert_eq!(nouns("rustfs"), [("object_store".into(), "buckets".into())]);
        assert_eq!(
            nouns("postgres"),
            [("relational_db".into(), "databases".into())]
        );
        assert!(nouns("mlflow").is_empty());
    }

    #[test]
    fn a_selected_provider_replaces_the_default() {
        let selection = Selection::modules(["envoy", "postgres", "azurite", "unity-catalog-oss"]);
        let result = plan_result(&selection, None).expect("plan should succeed");
        let ids: Vec<&str> = result.graph.nodes.iter().map(|n| n.id.as_str()).collect();
        assert!(ids.contains(&"azurite"), "{ids:?}");
        assert!(!ids.contains(&"rustfs"), "{ids:?}");
    }

    #[test]
    fn catalog_lists_compose_as_the_default_target() {
        let targets = catalog_dto().targets;
        assert_eq!(targets[0].id, "compose");
        assert_eq!(targets[0].display_name, "Docker Compose");
        // Planning on it explicitly is the same as the default.
        let selection = Selection::modules(["mlflow"]);
        let explicit = plan_result(&selection, Some("compose")).unwrap();
        let default = plan_result(&selection, None).unwrap();
        assert_eq!(explicit.files.len(), default.files.len());
        assert!(plan_result(&selection, Some("helm")).is_err());
    }

    #[test]
    fn hosted_providers_are_external_nodes_grouped_by_cloud() {
        use crate::HostedConnection;
        let mut selection = Selection::modules(["envoy", "hosted-postgres", "aws-s3", "mlflow"]);
        selection.hosted.insert(
            "hosted-postgres".into(),
            HostedResource {
                cloud: Some("neon".into()),
                site: None,
                vendor: None,
                connection: HostedConnection::Postgres {
                    host: "db.example.com".into(),
                    port: 5432,
                    database: "{name}".into(),
                    username: "app".into(),
                    password: "${PG_PASSWORD}".into(),
                    ssl_mode: None,
                },
            },
        );
        let result = plan_result(&selection, None).expect("plan should succeed");
        let node = |id: &str| result.graph.nodes.iter().find(|n| n.id == id).unwrap();
        let pg = node("hosted-postgres");
        assert_eq!(pg.kind, NodeKind::External);
        assert_eq!(pg.cloud.as_deref(), Some("neon"));
        assert_eq!(pg.cloud_name.as_deref(), Some("Neon"));
        // Unconfigured, a hosted provider sits in its kind's default cloud.
        assert_eq!(node("aws-s3").cloud.as_deref(), Some("aws"));
        assert_eq!(node("aws-s3").cloud_name.as_deref(), Some("AWS"));
        assert_eq!(
            pg.placement.as_deref(),
            Some("external:tcp://db.example.com:5432")
        );
        assert_eq!(node("mlflow").cloud, None);
        assert_eq!(node("mlflow").cloud_name, None);
        // The stack reaches them with the credentials in its environment.
        for to in ["hosted-postgres", "aws-s3"] {
            let auth = result.graph.edges.iter().find_map(|e| match e {
                TopologyEdgeDto::Uses {
                    from, to: t, auth, ..
                } if from == "mlflow" && t == to => Some(*auth),
                _ => None,
            });
            assert_eq!(auth, Some(Some(crate::EdgeAuth::Token)), "mlflow → {to}");
        }
        // Its consumers still use it, and nothing is rendered for it.
        assert!(
            result
                .graph
                .edges
                .iter()
                .any(|e| e.endpoints() == ("mlflow", "hosted-postgres"))
        );
        assert!(
            !result
                .files
                .iter()
                .any(|f| f.path.starts_with("modules/hosted-postgres/"))
        );
    }

    #[test]
    fn a_manifest_plans_with_its_whole_context() {
        let selection = Selection::modules(["unity-catalog-oss"]);
        let ctx = PlanCtx {
            gateway_host_port: 8080,
            ..PlanCtx::default()
        };
        let manifest = EnvManifest::new(selection.clone(), ctx);
        let host_ports = |r: &PlanResultDto| -> Vec<u16> {
            r.gateway.listeners.iter().map(|l| l.host_port).collect()
        };
        let saved = plan_result_for_manifest(&manifest, &baseline_catalog()).unwrap();
        let defaulted = plan_result(&selection, None).unwrap();
        assert!(
            host_ports(&saved).contains(&8080),
            "{:?}",
            host_ports(&saved)
        );
        assert!(!host_ports(&defaulted).contains(&8080));
    }

    #[test]
    fn invalid_selection_surfaces_a_plan_error() {
        // An unknown module id cannot be resolved against the catalog, so planning fails — the
        // error path the JS wrapper turns into a rejected promise / inline error.
        let selection = Selection::modules(["not-a-real-module"]);
        assert!(
            plan_result(&selection, None).is_err(),
            "an unknown module should be a plan error"
        );
    }

    /// A distinct value per credential, each within its bounds.
    fn generated_credentials() -> LocalCredentials {
        LocalCredentials::from_map(LOCAL_CREDENTIALS.iter().enumerate().map(|(i, c)| {
            (
                c.key.to_string(),
                format!("gen{i}x").repeat(20)[..c.max_len.min(40)].to_string(),
            )
        }))
        .unwrap()
    }

    #[test]
    fn bundle_carries_generated_credentials_only_in_sensitive_files() {
        let creds = generated_credentials();
        let selection = Selection::modules(["mlflow", "unity-catalog-oss", "rustfs", "authelia"]);
        let bundle = bundle_result(&selection, None, &creds).unwrap();
        for spec in LOCAL_CREDENTIALS {
            let value = creds.get(spec.key);
            let holders: Vec<&BundleFileDto> = bundle
                .files
                .iter()
                .filter(|f| f.contents.contains(value))
                .collect();
            assert!(!holders.is_empty(), "{} is used nowhere", spec.key);
            for f in &holders {
                assert!(
                    f.sensitive,
                    "{} leaks into non-sensitive {}",
                    spec.key, f.path
                );
            }
            // The development default is gone (the short Postgres one is too common a word
            // to search for).
            if spec.default.len() > 8 {
                assert!(
                    !bundle
                        .files
                        .iter()
                        .any(|f| f.contents.contains(spec.default)),
                    "{} default survives",
                    spec.key
                );
            }
        }
    }

    #[test]
    fn bundle_includes_sensitive_files_manifest_and_secrets_env() {
        let creds = generated_credentials();
        let bundle = bundle_result(&baseline_selection(), None, &creds).unwrap();
        let file = |path: &str| bundle.files.iter().find(|f| f.path == path);
        assert!(file(".env").is_some_and(|f| f.sensitive));
        assert!(file("modules/postgres/secrets/postgres_password").is_some_and(|f| f.sensitive));
        assert!(file("LAYOUT.md").is_some());
        let manifest = file("env.toml").expect("env.toml");
        assert_eq!(
            EnvManifest::from_toml(&manifest.contents)
                .unwrap()
                .selection,
            baseline_selection()
        );
        let secrets_env = file(SECRETS_ENV_PATH).expect("secrets.env");
        assert!(secrets_env.sensitive);
        let secrets: crate::Secrets = secrets_env
            .contents
            .lines()
            .filter(|l| !l.starts_with('#'))
            .filter_map(|l| l.split_once('='))
            .collect();
        assert_eq!(LocalCredentials::from_secrets(&secrets).unwrap(), creds);
        // Without generated credentials there is nothing to keep.
        let defaults =
            bundle_result(&baseline_selection(), None, &LocalCredentials::new()).unwrap();
        assert!(!defaults.files.iter().any(|f| f.path == SECRETS_ENV_PATH));
    }

    #[test]
    fn bundle_marks_deploy_scripts_executable() {
        let selection = Selection::modules(["hosted-postgres", "mlflow"]);
        let bundle = bundle_result(&selection, None, &LocalCredentials::new()).unwrap();
        let scripts: Vec<&str> = bundle
            .files
            .iter()
            .filter(|f| f.executable)
            .map(|f| f.path.as_str())
            .collect();
        assert!(!scripts.is_empty());
        // The hosted secrets aren't known in a bundle; its README says how to supply them.
        let readme = bundle.files.iter().find(|f| f.path == "README.md").unwrap();
        assert!(
            readme
                .contents
                .contains("Supply the hosted resources' secrets"),
            "{}",
            readme.contents
        );
        assert!(
            scripts
                .iter()
                .all(|p| p.starts_with("deploy/") && p.ends_with(".sh")),
            "{scripts:?}"
        );
    }
}
