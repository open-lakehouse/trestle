//! The **planner** ([`Catalog::plan`](crate::Catalog::plan)): a module selection → a
//! fully-assigned environment.
//!
//! This is the producer the rest of the crate was built to feed. A module declares
//! only intent ([`RouteIntent`] on its endpoints) and ingredients
//! ([`Provides`](crate::Provides)); the planner is the one vantage that sees *every* selected
//! module at once, so it is the only place gateway prefixes can be assigned without
//! colliding. Given a
//! [`Selection`] and a [`Catalog`], it:
//!
//! 1. resolves the dependency graph ([`resolve`](fn@crate::resolve)) — transitive `requires`,
//!    conflicts, topological order;
//! 2. derives a non-colliding gateway route for every surface endpoint, **erroring
//!    loudly on a real collision** rather than silently shadowing one route with
//!    another (the failure mode hand-authored routes invite);
//! 3. emits a structured [`GatewayConfig`] (listeners + clusters) for the gateway,
//!    and a [`RoutePlan`] the [`address`](crate::address) resolver consumes unchanged;
//! 4. binds every module's injected env and typed [`ModuleBinding`] — the target-neutral data a
//!    deploy target renders it from (today [`render::compose`](crate::render::compose)).
//!
//! When a module declares [`impersonated_hosts`](crate::Provides::impersonated_hosts), the
//! planner also gives the gateway a TLS listener for them ([`TlsListenerConfig`]): the
//! gateway holds each host as a network alias, and every connection vended by that module
//! carries the [`TlsTrust`](crate::TlsTrust) a consumer needs to trust the local CA.
//!
//! # How a prefix is derived (the crux)
//!
//! Prefixes are derived from *declared semantic facts*, never invented from names:
//!
//! - An [`Api`](crate::RouteIntent::Api) endpoint's prefix is its declared client mount
//!   ([`Endpoint::mount_prefix`](crate::Endpoint::mount_prefix); the endpoint's own `path`
//!   stays empty so the resolver does not double it). Its upstream rewrite follows the
//!   endpoint's typed [`Rewrite`](crate::Rewrite): `Inherit` joins the service's `base_path`
//!   with the prefix, `To` rewrites to a literal path, `Passthrough` forwards unchanged.
//! - A [`UiPrefixable`](crate::RouteIntent::UiPrefixable) endpoint's prefix and chosen
//!   `base_path` are the module's declared `base_path` (e.g. `/mlflow`).
//! - A [`UiFixed`](crate::RouteIntent::UiFixed) endpoint is given its own dedicated listener
//!   port (allocated by the consumer via [`PlanCtx`]).
//! - An [`Internal`](crate::RouteIntent::Internal) endpoint gets no route (resolves direct).
//!
//! Two surface endpoints resolving to the same prefix is a
//! [`PlanError::PrefixCollision`]: the planner fails, and the fix is an explicit
//! prefix override on one of them — making the exception visible and local.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

mod augment;
pub(crate) use augment::NEON_AUTH_MODULE;
pub use augment::on_neon;
mod bind;
mod client_env;
mod demands;
pub mod egress;
mod gateway;
pub mod hosted;
mod impersonation;
pub mod integrations;
mod knobs;
mod names;
mod python_client;
pub mod reach;
pub mod resolve;
mod route;
pub mod routing;
mod settle;
mod site_hosted;

use crate::address::{AddressError, ServiceRef};
use crate::catalog::Catalog;
use crate::catalog::baseline::DATA_ROOT_DEFAULT;
use crate::catalog::module::{DeclaredSecret, ExtraResource, ModuleId, StackFacts};
use crate::distribution::DistributionManifest;
use crate::model::connection::Connection;
use crate::model::egress::EgressSelection;
use crate::model::endpoint::{RouteIntent, Scheme};
use crate::model::placement::{Placement, Vantage};
use crate::model::platform::{PlatformFeature, PlatformSelection};
use crate::model::role::{Role, ServiceSpec};
use crate::neon_deploy::NeonRelease;
use crate::plan::resolve::{ResolveError, ResolvedGraph};
use crate::plan::routing::RoutePlan;
use crate::render::InjectedEnv;
use crate::target::TargetId;
pub use egress::{
    ConsumedEgressRoute, EgressConfig, HOST_SOURCE_HOST, HOST_SOURCE_TOKEN_VAR, HostSource,
    ServedKey, key_name_var, keyring_var,
};

pub use bind::ModuleBinding;
use client_env::resolve_client_env;
pub use gateway::{
    AuthConfig, ClusterConfig, ENVOY_AUTH_KNOB, ENVOY_AUTH_KNOB_LEGACY, EXT_AUTHZ_PATH_EXTRA,
    GATEWAY_ORIGIN_REF, GATEWAY_TLS_PORT, GatewayConfig, GatewayRoute, JwtAuthConfig,
    ListenerConfig, OIDC_AUDIENCES_EXTRA, OIDC_AUTHORIZATION_ENDPOINT_EXTRA, OIDC_CALLBACK_PATH,
    OIDC_CLAIM_HEADERS_EXTRA, OIDC_CLIENT_ID_EXTRA, OIDC_CLIENT_SECRET_VAR_EXTRA,
    OIDC_HMAC_SECRET_VAR_EXTRA, OIDC_ISSUER_EXTRA, OIDC_JWKS_URI_EXTRA, OIDC_SCOPES_EXTRA,
    OIDC_SERVICE_CLIENT_ID_EXTRA, OIDC_SERVICE_CLIENT_SECRET_VAR_EXTRA, OIDC_SIGNING_ALG_EXTRA,
    OIDC_SIGNOUT_PATH, OIDC_TOKEN_ENDPOINT_EXTRA, OIDC_USERS_CONFIG_EXTRA, PolicyConfig,
    PortalRoute, SecureOrigin, TlsListenerConfig, TlsVirtualHost, TracingConfig,
};
use hosted::SecretValues;
pub use hosted::{
    AWS_CLOUD, AZURE_CLOUD, DATABRICKS_CLOUD, DatabricksRequirements, FunctionRequirement,
    HostedConnection, HostedKind, HostedResource, HostedStepView, HostedVendor,
    NEON_AI_GATEWAY_TOKEN_VAR, NEON_CLOUD, NeonRequirements, Secrets, SiteRequirements,
    app_url_var, cloud_display_name, function_url_var,
};
pub use integrations::{Integration, IntegrationState};
pub use names::{is_valid_resource_name, resource_name_rule};
use python_client::resolve_python_client;
pub use python_client::{ClientSelection, PYTHON_CLIENT_BASE_DEPENDENCIES, PythonWorkspace};
pub use reach::ReachEdge;

/// What modules an environment should contain.
///
/// Modules can be picked directly (combine technologies) or by capability ("I want
/// experiment tracking"); the planner unions both. Capability names are matched
/// against the catalog's [`provider_of`](crate::Module::provider_of) index.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Selection {
    /// Module ids selected directly.
    #[serde(default)]
    pub modules: Vec<ModuleId>,
    /// Capabilities selected; each is mapped to its provider module(s) in the catalog.
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Per-module knob overrides: module id → (knob `key` → value). A value present
    /// here wins over the knob's declared [`default`](crate::Knob::default); a knob
    /// absent from this map falls back to its default. The value is available to the
    /// module's template as `{{ knobs.key }}` (and to [`Module::services`](crate::Module::services) via
    /// [`ResolvedKnobs`](crate::catalog::module::ResolvedKnobs)).
    ///
    /// This is the channel a config UI feeds: it surfaces a module's knobs from the
    /// catalog, lets the user tune them, and hands the chosen values back here.
    #[serde(default)]
    pub knob_overrides: BTreeMap<ModuleId, BTreeMap<String, String>>,
    /// Resources to provision at the environment level that no module consumes — extra
    /// databases or object-store buckets the operator wants created for a process *outside*
    /// the stack (e.g. a host tool querying a bucket through the gateway). Each is provisioned
    /// on its role's chosen provider (pulling that provider into the graph if no module already
    /// demands the role) but never bound into any module's env. See [`ExtraResource`].
    #[serde(default)]
    pub extra_resources: Vec<ExtraResource>,
    /// How each hosted provider is reached — a managed database or cloud object store the
    /// environment uses but does not run — keyed by the hosted module's id (e.g.
    /// `hosted-postgres`, `aws-s3`). An entry selects its module; a hosted module selected
    /// without one uses its kind's [default](HostedKind::default_resource). See [`hosted`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub hosted: BTreeMap<ModuleId, HostedResource>,
    /// Whether to generate the Python client workspace under `client/`, and with which
    /// example notebooks (see [`ClientSelection`]). Off by default.
    #[serde(default, skip_serializing_if = "ClientSelection::is_default")]
    pub client: ClientSelection,
    /// Whether the environment runs a gateway. The gateway itself is not a module selection:
    /// unless [`enabled`](GatewaySettings::enabled) is off, every environment has one (the
    /// catalog's `gateway`-role provider). See [`GatewaySettings`].
    #[serde(default, skip_serializing_if = "GatewaySettings::is_open")]
    pub gateway: GatewaySettings,
    /// The platform features the environment turns on (identity, policy, observability), each
    /// with its provider. The providers join the environment on their own; every module that
    /// can integrate with a feature does so by default (see [`integrations`](Self::integrations)).
    #[serde(default, skip_serializing_if = "PlatformSelection::is_empty")]
    pub platform: PlatformSelection,
    /// Per-module opt-outs of platform-feature integrations: module id → (feature → on). A
    /// module integrates with every selected feature it can unless its entry here says `false`;
    /// only opt-outs need to be written. A UI reads each integration's state off
    /// [`Plan::integrations`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub integrations: BTreeMap<ModuleId, BTreeMap<PlatformFeature, bool>>,
    /// The upstreams outside the environment its services reach through the egress gateway,
    /// which adds each one's credential (see [`EgressSelection`]). Any route runs the gateway.
    #[serde(default, skip_serializing_if = "EgressSelection::is_empty")]
    pub egress: EgressSelection,
}

/// Whether the environment runs a gateway (see [`Selection::gateway`]).
///
/// Manifests before version 7 also configured sign-in and policy here (`auth`, `policy`);
/// those became [platform features](Selection::platform), and
/// [`migrate_platform`](crate::manifest::migrate_platform) moves them over.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewaySettings {
    /// Run the gateway. On by default. Off plans a **direct** environment with no gateway:
    /// every surface endpoint is published on its own host port and addressed at the path the
    /// service itself serves (see [`DIRECT`](Self::DIRECT)). For bare deployments that only
    /// need a service and its backends; identity, policy, emulated public hostnames and an app
    /// upstream all need the gateway ([`PlanError::GatewayRequired`]).
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub enabled: bool,
    /// Legacy (before version 7): require sign-in. Read, never written.
    #[doc(hidden)]
    #[serde(default, skip_serializing)]
    pub auth: bool,
    /// Legacy (before version 7): enforce policy. Read, never written.
    #[doc(hidden)]
    #[serde(default, skip_serializing)]
    pub policy: bool,
}

fn default_true() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

impl Default for GatewaySettings {
    fn default() -> Self {
        Self::OPEN
    }
}

impl GatewaySettings {
    /// Whether these are the default settings: a gateway fronts the environment.
    pub fn is_open(&self) -> bool {
        self.enabled
    }

    /// A gateway fronting the environment (the default).
    pub const OPEN: Self = Self {
        enabled: true,
        auth: false,
        policy: false,
    };
    /// No gateway: services are published directly on their own host ports.
    pub const DIRECT: Self = Self {
        enabled: false,
        auth: false,
        policy: false,
    };
}

impl Selection {
    /// A selection of explicit module ids.
    pub fn modules<I, S>(ids: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<ModuleId>,
    {
        Selection {
            modules: ids.into_iter().map(Into::into).collect(),
            ..Default::default()
        }
    }

    /// This selection with the platform `feature` on, filled by the catalog's default provider.
    pub fn with_feature(mut self, feature: PlatformFeature) -> Self {
        self.platform = self.platform.with(feature);
        self
    }
}

/// The user's own application, which the gateway fronts with a `/` catch-all so any
/// request not matched by a module route reaches the app. Supplied via
/// [`PlanCtx::app`]; the planner emits its cluster and the trailing catch-all route into
/// the [`GatewayConfig`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppUpstream {
    /// The app's compose service / DNS name (the gateway cluster's upstream host).
    pub service: String,
    /// The app's port.
    pub port: u16,
}

/// Runtime facts the planner needs but cannot derive from the model — the gateway's
/// service name and ports, the project name, port allocations, provider preferences, the
/// data root, and the optional app upstream. The consumer supplies these once per
/// environment; the plan captures the gateway facts for the address resolver.
///
/// Every field is `#[serde(default)]` so a persisted manifest can omit any it does not
/// override; the missing fields fall back to this type's [`Default`] (the same values the
/// code uses), keeping a hand-edited TOML terse.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanCtx {
    /// The environment name: the compose project name (the head file's `name:`) unless
    /// [`project_name`](Self::project_name) overrides it, the label of the env's hostnames
    /// unless [`host_label`](Self::host_label) overrides it, and the name hosted resources
    /// are created under.
    #[serde(default = "PlanCtx::default_env_name")]
    pub env_name: String,
    /// The compose project name, when it differs from [`env_name`](Self::env_name). Part of the
    /// runtime placement (see [`RuntimePlacement`](crate::RuntimePlacement)): a workspace sets
    /// it to `<workspace>-<env>` so equally named envs in two workspaces never share a project.
    /// Never persisted in an [`EnvManifest`](crate::EnvManifest).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_name: Option<String>,
    /// The label of the env's hostnames (`<label>.localhost`, `<label>.internal`, the
    /// `<label>.mesh` alias) and so of its sign-in cookie domain, when it differs from
    /// [`env_name`](Self::env_name). Part of the runtime placement: two placements of one
    /// environment get distinct labels, so their sign-in cookies don't collide. Never
    /// persisted in an [`EnvManifest`](crate::EnvManifest).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_label: Option<String>,
    /// The deploy target the environment runs on (see [`target`](crate::target)). Defaults to
    /// Docker Compose. Every selected module must have a rendering for it.
    #[serde(default)]
    pub target: TargetId,
    /// What the plan assumes of the cluster on the [Kubernetes](crate::target::Kubernetes)
    /// target (`[context.kubernetes]`). Ignored on any other target.
    #[serde(default, skip_serializing_if = "KubernetesCtx::is_default")]
    pub kubernetes: KubernetesCtx,
    /// The gateway's compose service / DNS name (e.g. `"envoy"`).
    #[serde(default = "PlanCtx::default_gateway_service")]
    pub gateway_service: String,
    /// The gateway's listening port inside the compose network (e.g. `10000`).
    #[serde(default = "PlanCtx::default_gateway_internal_port")]
    pub gateway_internal_port: u16,
    /// The gateway's host-published port (e.g. `9080`).
    #[serde(default = "PlanCtx::default_gateway_host_port")]
    pub gateway_host_port: u16,
    /// The gateway's Envoy admin port, on both sides (`address:0.0.0.0:<port>` in the
    /// bootstrap and the `<port>:<port>` host publish). Configurable so two stacks rendered
    /// on the same host don't collide on the admin endpoint. Defaults to `9901`.
    #[serde(default = "PlanCtx::default_gateway_admin_port")]
    pub gateway_admin_port: u16,
    /// Explicit host ports to hand out, in order, to endpoints that need their own
    /// dedicated listener ([`UiFixed`](crate::RouteIntent::UiFixed) /
    /// [`Gatewayed`](crate::RouteIntent::Gatewayed)). Consumed first; once exhausted the planner
    /// auto-allocates from [`dedicated_listener_port_base`](Self::dedicated_listener_port_base),
    /// so "every object store is exposed" works with no explicit list.
    #[serde(default)]
    pub dedicated_listener_ports: Vec<u16>,
    /// The base host port the planner auto-allocates dedicated listeners from when
    /// [`dedicated_listener_ports`](Self::dedicated_listener_ports) is exhausted: the first
    /// auto listener binds this port, the next `+1`, and so on. Defaults to `9100` (clear of
    /// the gateway's `9080`).
    #[serde(default = "PlanCtx::default_dedicated_listener_port_base")]
    pub dedicated_listener_port_base: u16,
    /// Added to every host port a *module* declares (an endpoint's `host_port`, and without a
    /// gateway the container port a surface endpoint is published on), so several envs on one
    /// host don't collide on them. The ports above (gateway, admin, dedicated listeners) are
    /// the env's own absolute values and are not shifted. Defaults to `0`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub port_offset: u16,
    /// A compose network shared across environments, which the gateway (and nothing else)
    /// joins under the alias `<label>.mesh` (see [`host_label`](Self::host_label)): cross-env traffic enters and leaves an env only
    /// through its gateway. Declared by name rather than `external`, so whichever env starts
    /// first creates it. `None` (the default) keeps the env on its private network alone, as
    /// does a gateway-less env (nothing fronts it for the others to reach).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mesh_network: Option<String>,
    /// Ordered provider preference per resource role — the environment's say in which
    /// implementation satisfies an abstract demand (e.g. `object_store` →
    /// `["azurite", "rustfs"]` for an env that prefers Azurite). The planner picks the first
    /// preferred provider present in the catalog; an empty/absent entry falls back to
    /// uniqueness then the catalog default. A demand's own `provider` pin still wins over this.
    #[serde(default)]
    pub provider_preference: BTreeMap<String, Vec<ModuleId>>,
    /// The stack's root data directory, injected into every module's render env as
    /// [`DATA_ROOT`](crate::DATA_ROOT_VAR) and resolved at plan time. A module that persists
    /// state mounts it under `${DATA_ROOT}/<module>` by convention, so relocating all
    /// persistence is this single knob (e.g. an absolute path) rather than an edit per
    /// fragment. Defaults to [`DATA_ROOT_DEFAULT`] (`./.data`,
    /// relative to the compose file).
    #[serde(default = "PlanCtx::default_data_root")]
    pub data_root: String,
    /// How the rendered environment holds its local credentials (see [`LocalSecrets`]).
    #[serde(default, skip_serializing_if = "LocalSecrets::is_separate")]
    pub local_secrets: LocalSecrets,
    /// Who follows the deployment guide (`README.md`, each step's instructions): someone
    /// with the trestle CLI, or someone running the rendered folder with Docker alone (see
    /// [`Instructions`]).
    #[serde(default, skip_serializing_if = "Instructions::is_trestle")]
    pub instructions: Instructions,
    /// The user's app, if any: when set, the gateway gets an `app` cluster and a `/`
    /// catch-all route (emitted last, after every module route) forwarding unmatched
    /// requests to it. Defaults to `None`. Part of the plan because the catch-all is a
    /// structural fact about the gateway, not a render-time decoration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<AppUpstream>,
    /// The values `${VAR}` references in [`hosted`](Selection::hosted) connections resolve
    /// against — supplied at plan time by the consumer (e.g. from the process environment),
    /// never persisted. `None` (a preview) leaves the references verbatim; `Some` requires every
    /// one to resolve ([`PlanError::UnresolvedSecrets`]).
    #[serde(skip)]
    pub secrets: Option<Secrets>,
    /// The release the environment's Neon Functions are deployed from (`[context.neon_release]`;
    /// see [`neon_deploy`](crate::neon_deploy)). Only read with a
    /// [`release_manifest`](Self::release_manifest).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub neon_release: Option<NeonRelease>,
    /// That release's [distribution manifest](crate::distribution) (its `manifest.json`), supplied at plan time by the consumer: the CLI reads
    /// [`RELEASE_MANIFEST_FILE`](crate::RELEASE_MANIFEST_FILE), an editor's host passes it in the
    /// JSON context. It is read but never written (an [`EnvManifest`](crate::EnvManifest)'s
    /// `env.toml` doesn't hold it; a bundle carries it beside `env.toml`). With one, the Neon
    /// Functions' env and secrets come from it and the rendered environment gets a deploy
    /// repository ([`StackFacts::neon_deploy`](crate::StackFacts::neon_deploy)); without one,
    /// each function gets a markdown deploy step.
    #[serde(default, skip_serializing)]
    pub release_manifest: Option<DistributionManifest>,
    /// The Databricks workspace the environment's apps deploy to (`[context.databricks]`; see
    /// [`databricks_bundle`](crate::databricks_bundle)).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub databricks: Option<crate::DatabricksSite>,
}

/// What a plan on the [Kubernetes](crate::target::Kubernetes) target assumes of the cluster it
/// is installed on (`[context.kubernetes]` in `env.toml`). kind and a real cluster plan the
/// same; the kube context a runtime binds at start must then allow what this assumes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KubernetesCtx {
    /// Whether the cluster's pods can reach the host, so a service placed on the host
    /// ([`Placement::Host`]) is reached at `host.docker.internal`. Only a kind cluster on
    /// Docker Desktop maps the host in: a binding to any other cluster refuses a plan that
    /// sets it. Without it, a host-placed service is [`PlanError::HostUnreachable`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub host_access: bool,
}

impl KubernetesCtx {
    fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

fn is_zero(n: &u16) -> bool {
    *n == 0
}

impl PlanCtx {
    /// The compose project name: [`project_name`](Self::project_name), else
    /// [`env_name`](Self::env_name).
    pub fn compose_project(&self) -> &str {
        self.project_name.as_deref().unwrap_or(&self.env_name)
    }

    /// The label of the env's hostnames: [`host_label`](Self::host_label), else
    /// [`env_name`](Self::env_name).
    pub fn host_label(&self) -> &str {
        self.host_label.as_deref().unwrap_or(&self.env_name)
    }

    /// This context without its runtime placement: the project name, host label, mesh network
    /// and port offset cleared, and the slot-shifted ports (gateway, admin, dedicated listeners)
    /// moved back by the offset. What an [`EnvManifest`](crate::EnvManifest) persists, so the
    /// same environment can be placed anywhere;
    /// [`RuntimePlacement::apply`](crate::RuntimePlacement::apply) is the inverse.
    pub fn without_placement(&self) -> PlanCtx {
        let offset = self.port_offset;
        PlanCtx {
            project_name: None,
            host_label: None,
            mesh_network: None,
            port_offset: 0,
            gateway_host_port: self.gateway_host_port.saturating_sub(offset),
            gateway_admin_port: self.gateway_admin_port.saturating_sub(offset),
            dedicated_listener_port_base: self.dedicated_listener_port_base.saturating_sub(offset),
            dedicated_listener_ports: self
                .dedicated_listener_ports
                .iter()
                .map(|p| p.saturating_sub(offset))
                .collect(),
            ..self.clone()
        }
    }

    fn default_env_name() -> String {
        "lakehouse".into()
    }
    fn default_gateway_service() -> String {
        "envoy".into()
    }
    fn default_gateway_internal_port() -> u16 {
        10000
    }
    fn default_gateway_host_port() -> u16 {
        9080
    }
    fn default_gateway_admin_port() -> u16 {
        9901
    }
    fn default_dedicated_listener_port_base() -> u16 {
        9100
    }
    fn default_data_root() -> String {
        DATA_ROOT_DEFAULT.into()
    }
}

impl Default for PlanCtx {
    fn default() -> Self {
        PlanCtx {
            env_name: PlanCtx::default_env_name(),
            project_name: None,
            host_label: None,
            target: TargetId::default(),
            kubernetes: KubernetesCtx::default(),
            gateway_service: PlanCtx::default_gateway_service(),
            gateway_internal_port: PlanCtx::default_gateway_internal_port(),
            gateway_host_port: PlanCtx::default_gateway_host_port(),
            gateway_admin_port: PlanCtx::default_gateway_admin_port(),
            dedicated_listener_ports: Vec::new(),
            dedicated_listener_port_base: PlanCtx::default_dedicated_listener_port_base(),
            port_offset: 0,
            mesh_network: None,
            provider_preference: BTreeMap::new(),
            data_root: PlanCtx::default_data_root(),
            local_secrets: LocalSecrets::default(),
            instructions: Instructions::default(),
            app: None,
            secrets: None,
            neon_release: None,
            release_manifest: None,
            databricks: None,
        }
    }
}

/// How a rendered environment holds the credentials of the services it runs (database
/// passwords, object-store keys): never a hosted resource's, which inline refuses.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LocalSecrets {
    /// Credential-bearing files are marked sensitive: written owner-only, git-ignored, and
    /// left out of browser projections.
    #[default]
    Separate,
    /// They are ordinary files, so the rendered environment can be committed and shipped
    /// whole. For stacks whose own credentials are fixed development keys. A file a hosted
    /// resource's secret is resolved into stays sensitive, as does `secrets.env`, so on Docker
    /// Compose a hosted resource's real credentials still never land in an ordinary file.
    Inline,
}

impl LocalSecrets {
    fn is_separate(&self) -> bool {
        *self == LocalSecrets::Separate
    }
}

/// Who the deployment guide is written for ([`PlanCtx::instructions`]). The rendered files
/// are the same either way; only the steps' instructions differ.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Instructions {
    /// Someone with the trestle CLI: steps offer `trestle up` and `trestle var set` as an
    /// alternative to exporting a secret, and say to re-render after changing one.
    #[default]
    Trestle,
    /// Someone who runs the rendered folder with Docker and no trestle CLI, such as the reader
    /// of a downloaded copy: steps say which files to edit instead, and keep a trestle command
    /// only where nothing else does the job (a key held in trestle's keychain, a file only a
    /// render writes).
    Standalone,
}

impl Instructions {
    fn is_trestle(&self) -> bool {
        *self == Instructions::Trestle
    }
}

/// What can go wrong planning an environment.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PlanError {
    /// Resolving the module graph failed (unknown id, conflict, or cycle).
    #[error(transparent)]
    Resolve(#[from] ResolveError),
    /// [`LocalSecrets::Inline`] was asked for on the Kubernetes target, but the environment
    /// uses hosted resources, whose credentials share `kubernetes/launch.env` with the
    /// stack's own.
    #[error(
        "local_secrets = \"inline\" can't be used with hosted modules on the kubernetes target: {}",
        modules.iter().map(ModuleId::as_str).collect::<Vec<_>>().join(", ")
    )]
    InlineSecretsWithHosted {
        /// The hosted modules in the environment.
        modules: Vec<ModuleId>,
    },
    /// A [hosted](Selection::hosted) connection references secrets (`${VAR}`) that
    /// [`PlanCtx::secrets`] does not supply.
    #[error("hosted resources reference unset secrets: {}", vars.join(", "))]
    UnresolvedSecrets {
        /// The unset secret names, sorted.
        vars: Vec<String>,
    },
    /// A [`hosted`](Selection::hosted) entry is unusable: its module is not a hosted
    /// provider, or the connection is for another kind of resource.
    #[error("hosted module `{module}`: {reason}")]
    InvalidHosted {
        /// The module the entry configures.
        module: ModuleId,
        /// What is wrong with it.
        reason: String,
    },
    /// A host port shifted by [`PlanCtx::port_offset`] lands past `65535`.
    #[error("port {port} of `{endpoint}` plus port_offset {offset} exceeds 65535")]
    PortOutOfRange {
        /// `service.endpoint` whose port overflowed.
        endpoint: String,
        /// The port before the offset.
        port: u16,
        /// The offset that pushed it out of range.
        offset: u16,
    },
    /// Two parts of the environment bind the same host port.
    #[error("host port {port} is bound by both `{first}` and `{second}`")]
    HostPortCollision {
        /// The doubly bound port.
        port: u16,
        /// The first owner (see [`Plan::host_ports`]).
        first: String,
        /// The second owner.
        second: String,
    },
    /// The environment's deploy target is not a known target.
    #[error("unknown deploy target `{0}`")]
    UnknownTarget(TargetId),
    /// A selected (or auto-provisioned) module has no rendering for the environment's deploy
    /// target, so it can't run there. Pick another provider or target.
    #[error("module `{module}` cannot run on deploy target `{target}`")]
    UnsupportedOnTarget {
        /// The module without a rendering for `target`.
        module: ModuleId,
        /// The environment's deploy target.
        target: TargetId,
    },
    /// A module's service runs on the host (or in a host process), and the deploy target's
    /// containers can't reach the host unless the binding says they can (see
    /// [`KubernetesCtx::host_access`]).
    #[error(
        "`{module}`'s service `{service}` runs on the host, which containers on deploy target \
         `{target}` can't reach; run it in a container, or set \
         `[context.kubernetes] host_access = true` for a cluster that maps the host in (kind)"
    )]
    HostUnreachable {
        /// The module with a host-placed service.
        module: ModuleId,
        /// The service.
        service: String,
        /// The environment's deploy target.
        target: TargetId,
    },
    /// A requested capability has no provider module in the catalog.
    #[error("no module in the catalog provides capability `{0}`")]
    UnknownCapability(String),
    /// Two surface endpoints derived the same gateway prefix. The fix is an explicit
    /// prefix override on one of them.
    #[error(
        "prefix `{prefix}` is claimed by both `{first}` and `{second}`; \
         give one an explicit prefix override"
    )]
    PrefixCollision {
        /// The colliding prefix.
        prefix: String,
        /// `service.endpoint` that claimed it first.
        first: String,
        /// `service.endpoint` that collided with it.
        second: String,
    },
    /// A surface endpoint derived an empty mount prefix, which would shadow every
    /// other route as a catch-all. An API needs an `api_prefix:<id>` extra; a
    /// prefixable UI needs a non-empty `base_path`.
    #[error("surface endpoint `{0}` has no mount prefix (would be a catch-all `/`)")]
    MissingPrefix(String),
    /// Two upstreams claim the same gateway cluster name on different ports (e.g. two
    /// modules' emulated hostnames forwarding to one service on different ports).
    #[error("cluster `{service}` is claimed on conflicting ports {first} and {second}")]
    ClusterPortConflict {
        /// The service with conflicting endpoint ports.
        service: String,
        /// The port the first cluster was built on.
        first: u16,
        /// The conflicting port a later endpoint declared.
        second: u16,
    },
    /// A module demands a resource kind no catalog module provisions.
    #[error("no module provides resource kind `{resource}` demanded by `{module}`")]
    UnsatisfiedDemand {
        /// The demanding module.
        module: String,
        /// The unmet resource kind.
        resource: String,
    },
    /// A demanded or extra resource name isn't valid for its role. Names reach the providers'
    /// init jobs (SQL, shell) verbatim, so the planner rejects anything outside the role's
    /// [`resource_name_rule`].
    #[error("invalid {resource} name `{name}`: use {rule}")]
    InvalidResourceName {
        /// The resource role.
        resource: String,
        /// The rejected name.
        name: String,
        /// What a valid name looks like.
        rule: &'static str,
    },
    /// More than one catalog module provisions a demanded resource kind and there is
    /// no tie-break, so the planner will not guess which to deploy.
    #[error(
        "resource kind `{resource}` has multiple providers {providers:?}; selection is ambiguous"
    )]
    AmbiguousProvider {
        /// The demanded resource kind.
        resource: String,
        /// The candidate provider module ids (sorted).
        providers: Vec<ModuleId>,
    },
    /// A module [requires an API](crate::Provides::requires_apis) no catalog module serves.
    #[error("no module serves the `{api}` API required by `{module}`")]
    UnservedApi {
        /// The requiring module.
        module: ModuleId,
        /// The unserved API.
        api: String,
    },
    /// A module [requires an API](crate::Provides::requires_apis) several catalog modules
    /// serve, none is in the environment, and no preference or default picks one.
    #[error(
        "the `{api}` API required by `{module}` is served by {providers:?}; select one of them"
    )]
    AmbiguousApiProvider {
        /// The requiring module.
        module: ModuleId,
        /// The required API.
        api: String,
        /// The modules that serve it (sorted).
        providers: Vec<ModuleId>,
    },
    /// A demand binds a [`ConnectionField`](crate::ConnectionField) the chosen provider's
    /// connection variant does not carry (e.g. binding `url` against an object store, or an
    /// S3 credential field against an Azure-backed store).
    #[error("connection for `{resource}` has no field `{field:?}` to bind (needed by `{module}`)")]
    UnboundConnectionField {
        /// The demanding module.
        module: String,
        /// The resource role.
        resource: String,
        /// The connection field the variant does not carry.
        field: crate::model::connection::ConnectionField,
    },
    /// Two or more providers of the same resource role are in one environment. An environment
    /// has one provider per role (e.g. one object store), so drop all but one from the
    /// selection (or align the demands that pin a different one).
    #[error(
        "role `{role}` has multiple providers {providers:?} in one environment; \
         an environment uses one provider per role, so remove all but one"
    )]
    ConflictingRoleProviders {
        /// The over-subscribed role.
        role: String,
        /// The provider module ids present for the role (sorted).
        providers: Vec<ModuleId>,
    },
    /// Two or more implementations of the same [API](crate::Provides::api) are in one
    /// environment (two Unity Catalog servers, say). They are alternatives: keep one.
    #[error(
        "{providers:?} all serve the `{api}` API; an environment runs one of them, so \
         remove all but one"
    )]
    ConflictingApiProviders {
        /// The API.
        api: String,
        /// The modules that serve it (sorted).
        providers: Vec<ModuleId>,
    },
    /// A module declares a [`required`](crate::Knob::required) knob with no
    /// [`default`](crate::Knob::default), and the [`Selection`] supplied no override for
    /// it. The fix is to set the knob in
    /// [`Selection::knob_overrides`](Selection::knob_overrides) (or give the knob a
    /// default in the catalog).
    #[error("module `{module}` requires a value for knob `{key}` (no default, none supplied)")]
    MissingRequiredKnob {
        /// The module that owns the knob.
        module: ModuleId,
        /// The knob's `key`.
        key: String,
    },
    /// A knob value (an override or the declared default) is not a valid member of the
    /// knob's [`KnobKind`](crate::KnobKind) — e.g. a non-boolean for a `Bool`, an
    /// off-list choice for an `Enum`, or an out-of-range/non-numeric `Integer`/`Port`.
    /// Caught at plan time so a malformed knob can never reach a rendered config and
    /// surface only as a container startup failure.
    #[error("knob `{key}` on module `{module}` rejected value `{value}` for kind {kind:?}")]
    InvalidKnobValue {
        /// The module that owns the knob.
        module: ModuleId,
        /// The knob's `key`.
        key: String,
        /// The offending value.
        value: String,
        /// The kind the value failed to satisfy.
        kind: crate::catalog::module::KnobKind,
    },
    /// A module rejected its resolved knobs (see [`Module::check_knobs`](crate::Module::check_knobs)):
    /// a value's syntax, or a combination of knobs it can't honour.
    #[error("knob `{key}` on module `{module}` {reason}")]
    RejectedKnob {
        /// The module that owns the knob.
        module: ModuleId,
        /// The knob's `key`.
        key: String,
        /// Why the module rejected it.
        reason: String,
    },
    /// Gateway sign-in is on and an `auth`-role provider was selected, but that
    /// provider does not declare what the gateway needs to wire `ext_authz`: a service with an
    /// [`Internal`](crate::RouteIntent::Internal) endpoint (the upstream the filter calls) and the
    /// [`EXT_AUTHZ_PATH_EXTRA`] extra (the endpoint path). The fix is on the auth provider
    /// module, not the selection.
    #[error(
        "auth provider `{module}` is misconfigured for forward-auth: {reason} \
         (needs an Internal endpoint and the `{}` extra)",
        EXT_AUTHZ_PATH_EXTRA
    )]
    AuthProviderMisconfigured {
        /// The auth-role provider module.
        module: ModuleId,
        /// What specifically is missing.
        reason: String,
    },
    /// A module's [`client_env`](crate::Provides::client_env) entry could not be resolved —
    /// it names a service or endpoint the module does not have.
    #[error("client env `{key}` of module `{module}`: {source}")]
    ClientEnv {
        /// The contributing module.
        module: ModuleId,
        /// The env-var name.
        key: String,
        /// Why the value did not resolve.
        #[source]
        source: AddressError,
    },
    /// Modules would run as Neon Functions whose deployments don't authenticate their callers
    /// ([`Provides::function_callers`](crate::Provides::function_callers)), outside a release
    /// that says how they do. A function's URL is reachable from the internet, so there is no
    /// opt-out.
    #[error(
        "{} would run as a Neon Function without authenticating its callers, and a function's \
         URL is reachable from the internet: deploy it from a release whose manifest says how \
         it does (`[context.neon_release]` with the release's manifest), or run it in the stack",
        quote_modules(modules)
    )]
    UnauthenticatedFunction {
        /// The modules.
        modules: Vec<ModuleId>,
    },
    /// A selected platform feature names a module that doesn't provide it, or the catalog has
    /// no provider for it.
    #[error("no provider for {feature}: {reason}")]
    UnknownPlatformProvider {
        /// The feature.
        feature: PlatformFeature,
        /// What is wrong.
        reason: String,
    },
    /// A module hosted on a site (a Neon Function, a Databricks App) calls a module the stack
    /// runs: from outside the stack's network, it can't reach it. See [`reach`].
    #[error("`{consumer}` runs outside the stack and can't reach `{provider}` ({edge}): {hint}")]
    Unreachable {
        /// The site-hosted module making the call.
        consumer: ModuleId,
        /// The module it calls, which runs in the stack.
        provider: ModuleId,
        /// What makes it call: an integration, an API it consumes, a module it requires, or a
        /// variable of its deployment.
        edge: ReachEdge,
        /// How to fix it.
        hint: String,
    },
    /// A platform-feature provider doesn't declare what its integrations need.
    #[error("platform provider `{module}` is misconfigured: {reason}")]
    PlatformProviderMisconfigured {
        /// The provider.
        module: ModuleId,
        /// What specifically is missing.
        reason: String,
    },
    /// The selection's [`integrations`](Selection::integrations) opts out a module that isn't
    /// in the environment, or of a feature it can't integrate with.
    #[error("unknown integration for `{module}`: {reason}")]
    UnknownIntegration {
        /// The module named.
        module: ModuleId,
        /// What is wrong.
        reason: String,
    },
    /// The selection turns the gateway off ([`GatewaySettings::enabled`]) but asks for
    /// something only the gateway provides: sign-in, policy, a module emulating public
    /// hostnames, an app upstream, or a `gateway`-role module selected explicitly.
    #[error("{reason} needs the gateway; drop it or remove `[selection.gateway] enabled = false`")]
    GatewayRequired {
        /// What needs the gateway.
        reason: String,
    },
    /// An [egress route](Selection::egress) names a consumer that isn't in the environment, or
    /// one with nothing running in it to call the route from.
    #[error("egress route `{route}`: consumer `{module}` {reason}")]
    UnknownEgressConsumer {
        /// The route.
        route: String,
        /// The consumer named.
        module: ModuleId,
        /// What is wrong with it.
        reason: String,
    },
    /// An [egress route](Selection::egress) names a function that can't be the one it means: a
    /// malformed slug, or the function of a module that runs in the environment as a container.
    #[error("egress route `{route}`: function `{function}` {reason}")]
    UnknownEgressFunction {
        /// The route.
        route: String,
        /// The function named.
        function: String,
        /// What is wrong with it.
        reason: String,
    },
    /// An [egress route](Selection::egress) is unusable: a bad name, path, upstream or
    /// credential, a name another route has, or no egress gateway in the catalog.
    #[error("egress route `{route}`: {reason}")]
    InvalidEgressRoute {
        /// The route.
        route: String,
        /// What is wrong with it.
        reason: String,
    },
    /// A module's [SDS secret](crate::Provides::sds_secrets) is unusable: a bad or repeated
    /// name, a variable the module doesn't declare, a module with no container to mount the
    /// socket in, or no egress gateway (which runs the secret server) in the catalog.
    #[error("module `{module}`: SDS secret `{secret}`: {reason}")]
    InvalidSdsSecret {
        /// The module reading it.
        module: ModuleId,
        /// The secret's name.
        secret: String,
        /// What is wrong with it.
        reason: String,
    },
    /// A module's [key](crate::Provides::keys) can't be served: a bad or duplicate name, a
    /// module with no container to mount the socket in, or no egress gateway (which runs the
    /// secret server) in the catalog.
    #[error("module `{module}`: key `{key}`: {reason}")]
    InvalidModuleKey {
        /// The module sealing under it.
        module: ModuleId,
        /// The key's name.
        key: String,
        /// What is wrong with it.
        reason: String,
    },
    /// The selected `policy`-role provider does not declare what the gateway needs to wire its
    /// gRPC `ext_authz` check.
    #[error("policy provider `{module}` is misconfigured: {reason}")]
    PolicyProviderMisconfigured {
        /// The policy-role provider module.
        module: ModuleId,
        /// What specifically is missing.
        reason: String,
    },
    /// Two modules declared the same [`impersonated_hosts`](crate::Provides::impersonated_hosts)
    /// hostname. The gateway can only forward a host to one upstream.
    #[error("impersonated host `{host}` is declared by both `{first}` and `{second}`")]
    ImpersonatedHostCollision {
        /// The hostname both modules claim.
        host: String,
        /// The module that declared it first (in dependency order).
        first: ModuleId,
        /// The module that declared it again.
        second: ModuleId,
    },
    /// The app upstream ([`PlanCtx::app`]) collides with a selected module: either a module
    /// already claimed the `/` route the app catch-all needs, or a module contributes a service
    /// named `app` (the cluster name the app upstream reserves). The fix is to drop the app
    /// upstream or rename/re-prefix the conflicting module.
    #[error("app upstream collides with module `{conflict}`: {reason}")]
    AppUpstreamCollision {
        /// The `service.endpoint` (for a route collision) or service name (for a cluster-name
        /// collision) that conflicts with the app upstream.
        conflict: String,
        /// What specifically collides (the `/` route or the `app` cluster name).
        reason: String,
    },
    /// The release manifest ([`PlanCtx::release_manifest`]) doesn't fit the environment: no
    /// [`neon_release`](PlanCtx::neon_release) pins its release, it is another release's, or
    /// it lacks a function the environment runs.
    #[error("Neon release: {0}")]
    NeonRelease(String),
}

/// The gateway facts the address resolver needs but cannot derive from the model: the
/// gateway's compose service name and its internal / host-published ports. Captured from
/// [`PlanCtx`] at plan time and held on the [`Plan`], so addressing a service
/// ([`Plan::service`] → [`ServiceRef::address`]) needs no separately-constructed context.
#[derive(Clone, Debug)]
pub(crate) struct GatewayFacts {
    /// The gateway's compose service / DNS name (e.g. `"envoy"`).
    pub service: String,
    /// The gateway's listening port inside the compose network (e.g. `10000`).
    pub internal_port: u16,
    /// The gateway's host-published port (e.g. `9080`).
    pub host_port: u16,
    /// The shared listener's HTTPS origin when forward-auth is on: host-side callers reach it
    /// at `https://<public_host>`, in-network ones at `http://<internal_host>`. `None` keeps
    /// `http://localhost` and the gateway's service name.
    pub secure: Option<SecureOrigin>,
}

impl GatewayFacts {
    /// The shared listener's (scheme, host, port) as reached from `from`.
    ///
    /// A [`Remote`](Vantage::Remote) caller can't reach the gateway at all, and the resolver's
    /// entry points ([`ServiceRef::address`], the client environment's gateway origin) reject it
    /// before asking; it is grouped with the host here only so the match stays total.
    pub(crate) fn shared_listener(&self, from: &Vantage) -> (Scheme, String, u16) {
        match (from, &self.secure) {
            (Vantage::Container, None) => (Scheme::Http, self.service.clone(), self.internal_port),
            (Vantage::Container, Some(s)) => {
                (Scheme::Http, s.internal_host.clone(), self.internal_port)
            }
            (Vantage::Host | Vantage::InProcess | Vantage::Remote { .. }, None) => {
                (Scheme::Http, "localhost".into(), self.host_port)
            }
            (Vantage::Host | Vantage::InProcess | Vantage::Remote { .. }, Some(s)) => {
                (Scheme::Https, s.public_host.clone(), self.host_port)
            }
        }
    }

    /// The shared listener's origin (`scheme://host:port`, no trailing slash) as reached from
    /// `from`, with its bare host.
    pub(crate) fn origin(&self, from: &Vantage) -> (String, String) {
        let (scheme, host, port) = self.shared_listener(from);
        (format!("{}://{host}:{port}", scheme.url_scheme()), host)
    }
}

/// A fully-assigned environment: the resolved graph, the routing plan, the rendered
/// modules, and the consolidated head + gateway config. Everything is data; the
/// consumer does the I/O (serialize, write, mount, launch).
///
/// Build one with [`Catalog::plan`](crate::Catalog::plan). Render its artifacts with
/// [`render_all`](crate::render_all), and resolve a service's address from a given
/// [`Vantage`] with [`Plan::service`] / [`Plan::service_by_role`] →
/// [`ServiceRef::address`].
///
/// Not `PartialEq`/`Eq`: it embeds the [`ResolvedGraph`], whose modules are trait objects.
#[derive(Clone, Debug)]
pub struct Plan {
    /// The environment's name (see [`PlanCtx::env_name`]).
    pub env_name: String,
    /// The compose project name (see [`PlanCtx::compose_project`]).
    pub project_name: String,
    /// How the rendered environment holds its local credentials (see [`PlanCtx::local_secrets`]).
    pub local_secrets: LocalSecrets,
    /// Who the deployment guide is written for (see [`PlanCtx::instructions`]).
    pub instructions: Instructions,
    /// The deploy target the plan was made for (see [`PlanCtx::target`]); every module in the
    /// graph has a rendering for it.
    pub target: TargetId,
    /// The resolved, ordered module graph.
    pub graph: ResolvedGraph,
    /// The per-endpoint route assignments the [`address`](crate::address) resolver
    /// consumes.
    pub routes: RoutePlan,
    /// Each module's injected env (the values the planner decided for it).
    pub injected: BTreeMap<ModuleId, InjectedEnv>,
    /// Each module's services, resolved against its knobs (the same values the planner routed
    /// over). Exposed so consumers — and the artifact renderers — read the settled services
    /// instead of recomputing `module.services(...)`.
    pub services: BTreeMap<ModuleId, Vec<ServiceSpec>>,
    /// The typed [`Connection`] resolved for each demand, keyed by `(demanding module id,
    /// demand index)`. The same handshake the planner flattens into [`injected`](Self::injected)
    /// today, exposed in typed form so a consumer can make explicit per-flavour rendering
    /// decisions (e.g. branch on S3 vs Azure credentials) without re-parsing strings.
    pub connections: BTreeMap<(ModuleId, usize), Connection>,
    /// The hosted providers in the environment — used but not run (see [`hosted`]) — with how
    /// they are reached (secrets unresolved; a provider the selection didn't configure shows
    /// its kind's default, and every entry has its vendor and cloud filled in). A deploy target
    /// renders nothing for them; their deployment steps create the resources
    /// [`provisioned`](Self::provisioned) on them.
    pub hosted: BTreeMap<ModuleId, HostedResource>,
    /// The secret values substituted into hosted connections (for sensitivity marking).
    pub(crate) secret_values: SecretValues,
    /// Whether the plan was made with secrets ([`PlanCtx::secrets`]): only then does
    /// [`secret_values`](Self::secret_values) tell which rendered files hold one.
    pub(crate) secrets_resolved: bool,
    /// Each hosted provider's coordinates for clients (see [`HostedConnection::client_env`](hosted::HostedConnection::client_env)),
    /// from its connection with secrets resolved: written to the client environment.
    pub(crate) hosted_client_env: BTreeMap<ModuleId, Vec<(&'static str, String)>>,
    /// Each module's typed render data — its knobs, connections, readiness gates, provisioned
    /// objects and (for the gateway) published ports and TLS. Together with
    /// [`injected`](Self::injected) this is everything a deploy target renders a module from
    /// (see [`ModuleBinding::render_ctx`]); the plan itself holds no rendered text.
    pub bindings: BTreeMap<ModuleId, ModuleBinding>,
    /// The structured gateway config.
    pub gateway: GatewayConfig,
    /// Every resource each provider provisions, keyed by the chosen provider: the databases,
    /// buckets or containers its consumers demand, then the selection's
    /// [`extra_resources`](Selection::extra_resources) that landed on it, deduplicated in
    /// dependency order. This is exactly what each provider's init job creates (its
    /// `RenderCtx.objects`). Read one provider's list with [`Plan::provisioned_by`], or every
    /// provider of a resource role's with [`Plan::provisioned_for_role`].
    pub provisioned: BTreeMap<ModuleId, Vec<String>>,
    /// The stack's aggregated environment variables (drives the `.env` artifact),
    /// last-writer-wins in dependency order.
    pub env: InjectedEnv,
    /// The client environment resolved from the host (see [`Plan::client_env`]).
    pub client_env_host: InjectedEnv,
    /// The client environment resolved from inside the compose network (see
    /// [`Plan::client_env`]).
    pub client_env_container: InjectedEnv,
    /// The Python client workspace to generate, when the selection asks for one (see
    /// [`Selection::client`]): the merged dependencies and example notebooks of every module.
    pub python_client: Option<PythonWorkspace>,
    /// The secret variables each module's containers read at launch, by name only (see
    /// [`Provides::secrets`](crate::Provides::secrets)): modules that declare none are absent.
    /// [`Plan::declared_secrets`] merges them.
    pub secrets: BTreeMap<ModuleId, Vec<DeclaredSecret>>,
    /// The stack-wide facts every module's services, client env and render were settled
    /// against.
    pub stack_facts: StackFacts,
    /// The egress gateway, when the environment runs one: its routes, their listeners and
    /// consumers, and the secret server's sockets (see [`egress`]).
    pub egress: Option<EgressConfig>,
    /// Every module's integration with each selected platform feature, on or off (and why).
    pub integrations: Vec<Integration>,
    /// The gateway facts the address resolver reads (captured from [`PlanCtx`]). Private:
    /// callers reach addressing through [`Plan::service`] → [`ServiceRef::address`], never
    /// by reconstructing this.
    pub(crate) gateway_facts: GatewayFacts,
}

impl Plan {
    /// Every secret variable the stack reads at launch, once per name, in name order: required
    /// (or minted) when any module that declares it says so, with the first declaration's help.
    pub fn declared_secrets(&self) -> Vec<DeclaredSecret> {
        let mut merged: BTreeMap<&str, DeclaredSecret> = BTreeMap::new();
        for secret in self.secrets.values().flatten() {
            merged
                .entry(&secret.name)
                .and_modify(|seen| {
                    seen.required |= secret.required;
                    seen.minted |= secret.minted;
                })
                .or_insert_with(|| secret.clone());
        }
        merged.into_values().collect()
    }

    /// Render this plan on its own deploy [`target`](Self::target) and flatten the result —
    /// the stack artifacts plus every module's rendered files — into one write-ready
    /// [`MaterializedOutput`](crate::MaterializedOutput) in that target's on-disk layout. Pure
    /// (no I/O); with the `std-io` feature, `MaterializedOutput::write_to` writes it to disk.
    ///
    /// Errors with a [`RenderError`](crate::RenderError) when a module's template fails or two
    /// modules declare the same config alias. Use
    /// [`materialize_with`](Self::materialize_with) for a target that isn't built in.
    pub fn materialize(
        &self,
    ) -> Result<crate::render::output::MaterializedOutput, crate::render::RenderError> {
        // The planner only accepts a built-in target, so the lookup cannot miss.
        let target =
            crate::target::builtin(&self.target).expect("the planner validated the plan's target");
        target.materialize(self)
    }

    /// Render this plan with `target` (see [`materialize`](Self::materialize)).
    pub fn materialize_with(
        &self,
        target: &dyn crate::target::DeployTarget,
    ) -> Result<crate::render::output::MaterializedOutput, crate::render::RenderError> {
        target.materialize(self)
    }

    /// A handle to address the module `module`'s first service. Most modules contribute a
    /// single service; use [`service_named`](Self::service_named) to pick among several.
    pub fn service(&self, module: &ModuleId) -> Option<ServiceRef<'_>> {
        let spec = self.services.get(module)?.first()?;
        Some(ServiceRef::new(spec, &self.routes, &self.gateway_facts))
    }

    /// A handle to address the module `module`'s service named `name`.
    pub fn service_named(&self, module: &ModuleId, name: &str) -> Option<ServiceRef<'_>> {
        let spec = self.services.get(module)?.iter().find(|s| s.name == name)?;
        Some(ServiceRef::new(spec, &self.routes, &self.gateway_facts))
    }

    /// A handle to address the single service filling `role`.
    ///
    /// A caller usually knows a role ("the catalog", "the object store") rather than a module
    /// id. Errors with [`AddressError::NoSuchRole`] if nothing fills it, or
    /// [`AddressError::AmbiguousRole`] if more than one service does (address one by id then).
    pub fn service_by_role(&self, role: &Role) -> Result<ServiceRef<'_>, AddressError> {
        let matches: Vec<&ServiceSpec> = self
            .services
            .values()
            .flatten()
            .filter(|s| &s.role == role)
            .collect();
        match matches.as_slice() {
            [] => Err(AddressError::NoSuchRole(role.as_str().to_string())),
            [only] => Ok(ServiceRef::new(only, &self.routes, &self.gateway_facts)),
            many => {
                let mut services: Vec<String> = many.iter().map(|s| s.name.clone()).collect();
                services.sort();
                Err(AddressError::AmbiguousRole {
                    role: role.as_str().to_string(),
                    services,
                })
            }
        }
    }

    /// The resource names provider `module` provisions (its databases, buckets, …), in
    /// dependency order. Empty when `module` provisions nothing or isn't in the plan.
    pub fn provisioned_by(&self, module: &ModuleId) -> &[String] {
        self.provisioned.get(module).map_or(&[], Vec::as_slice)
    }

    /// What the Neon branch the environment is bound to must supply (empty when nothing in it
    /// is Neon-hosted): the databases and buckets its Neon Postgres and object storage serve,
    /// the functions its function-hosted modules run as, and the variables binding the branch
    /// must set.
    ///
    /// The Neon case of [`site_requirements`](Self::site_requirements), across every Neon site
    /// (an environment has one branch, so that is the only one).
    pub fn neon_requirements(&self) -> NeonRequirements {
        self.neon_site_requirements(None)
    }

    /// Every [site](crate::SiteId) the plan hosts a module or resource on, sorted.
    pub fn sites(&self) -> Vec<crate::SiteId> {
        self.hosted
            .values()
            .map(HostedResource::site_id)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// What `site` must supply for the environment, by the kind of site it is: a Neon branch's
    /// [`NeonRequirements`]. `None` for a site the plan has nothing on, or one whose
    /// requirements aren't modeled (a cloud account's resources are set up by their deploy
    /// steps).
    pub fn site_requirements(&self, site: &crate::SiteId) -> Option<SiteRequirements> {
        if self.is_neon_site(site) {
            return Some(SiteRequirements::Neon(
                self.neon_site_requirements(Some(site)),
            ));
        }
        let on_site: Vec<(&ModuleId, &HostedResource)> = self
            .hosted
            .iter()
            .filter(|(_, r)| r.site_id() == *site && r.vendor().is_databricks())
            .collect();
        if on_site.is_empty() {
            return None;
        }
        let mut req = hosted::DatabricksRequirements::default();
        let mut vars = BTreeSet::new();
        for (module, resource) in on_site {
            if let Some(app) = self.stack_facts.apps.get(module.as_str()) {
                req.apps.push(app.spec.name.clone());
                req.secrets
                    .extend(app.spec.secrets.iter().map(|s| s.key.clone()));
            }
            if resource.vendor() == HostedVendor::DatabricksLakebase {
                req.databases
                    .extend(resource.step_view(self.provisioned_by(module)).resources);
            }
            vars.extend(resource.connection.secret_refs());
        }
        req.vars = vars.into_iter().collect();
        Some(SiteRequirements::Databricks(req))
    }

    /// Whether `site` is a Neon branch: something on it is Neon-hosted.
    fn is_neon_site(&self, site: &crate::SiteId) -> bool {
        self.hosted
            .values()
            .any(|r| r.site_id() == *site && r.vendor().is_neon())
    }

    /// The [`NeonRequirements`] of `site`, or of every Neon site when `None`. What the stack
    /// needs of a branch beyond its hosted resources (the egress gateway's function routes, the
    /// AI Gateway) belongs to the first Neon site.
    fn neon_site_requirements(&self, site: Option<&crate::SiteId>) -> NeonRequirements {
        let mut req = hosted::neon_requirements(
            &self.hosted,
            site,
            |m| self.provisioned_by(m),
            |m| self.stack_facts.functions.get(m.as_str()),
        );
        let primary = self.sites().into_iter().find(|s| self.is_neon_site(s));
        if site.is_some() && site != primary.as_ref() {
            return req;
        }
        // A function route reaches a function on the branch that no module may run.
        for route in self.egress.iter().flat_map(|e| &e.routes) {
            let (Some(slug), Some(egress)) = (&route.function, &self.egress) else {
                continue;
            };
            if req.functions.iter().any(|f| &f.slug == slug) {
                continue;
            }
            req.functions.push(FunctionRequirement {
                module: egress.module.clone(),
                slug: slug.clone(),
                url_var: Some(function_url_var(slug)),
                env: BTreeMap::new(),
                secrets: Vec::new(),
            });
        }
        req.ai_gateway = self
            .secrets
            .values()
            .flatten()
            .any(|s| s.required && s.name == hosted::NEON_AI_GATEWAY_TOKEN_VAR);
        // The gateway signs users in with the branch's Neon Auth: binding supplies its issuer
        // and JWKS (the variables its extras read, as declared, whether or not this plan had
        // them).
        if let Some(provider) = self
            .gateway
            .jwt
            .as_ref()
            .map(|j| &j.provider)
            .filter(|p| p.as_str() == NEON_AUTH_MODULE)
            .and_then(|p| self.graph.module(p))
        {
            let extras = &provider.provides().extras;
            let mut vars: BTreeSet<String> = req.vars.drain(..).collect();
            for key in [OIDC_ISSUER_EXTRA, OIDC_JWKS_URI_EXTRA] {
                if let Some(value) = extras.get(key) {
                    vars.extend(
                        hosted::env_refs(value)
                            .into_iter()
                            .map(|(_, v)| v.to_string()),
                    );
                }
            }
            req.vars = vars.into_iter().collect();
        }
        req
    }

    /// Every resource name provisioned for the resource role `role` (e.g.
    /// `"relational_db"`), across all of the plan's providers of that role, in plan
    /// (dependency) order. One provider fills a role, so this is that provider's list.
    pub fn provisioned_for_role(&self, role: &str) -> Vec<&str> {
        self.graph
            .nodes
            .iter()
            .filter(|m| m.provides().resource_kinds.contains_key(role))
            .flat_map(|m| self.provisioned_by(m.id()))
            .map(String::as_str)
            .collect()
    }

    /// The **client environment** from `from`: every variable a client (an app, notebook, or
    /// engine) loads to reach this stack — catalog, tracking, lineage and tracing endpoints,
    /// object-store coordinates — aggregated from each module's
    /// [`client_env`](crate::Provides::client_env) and resolved against this plan's routes.
    ///
    /// Credential-free by construction: clients authenticate separately. A host or in-process
    /// caller gets `localhost` addresses; a container on the compose network gets in-network
    /// ones.
    pub fn client_env(&self, from: Vantage) -> &InjectedEnv {
        match from {
            Vantage::Container => &self.client_env_container,
            Vantage::Host | Vantage::InProcess => &self.client_env_host,
            // A caller outside the stack reaches none of what the client environment points at.
            Vantage::Remote { .. } => {
                static EMPTY: std::sync::OnceLock<InjectedEnv> = std::sync::OnceLock::new();
                EMPTY.get_or_init(InjectedEnv::new)
            }
        }
    }

    /// Whether a gateway fronts the environment's services (see [`GatewaySettings::enabled`]).
    /// A gateway-less plan may still run the gateway module, for its in-network TLS listener
    /// alone ([`GatewayConfig::tls`]); that does not count, since it has no listener a caller
    /// addresses.
    pub fn has_gateway(&self) -> bool {
        !self.gateway.listeners.is_empty()
    }

    /// The gateway's host-published port — what a host-side caller reaches the shared listener
    /// at — or `None` without a gateway. The full origin is [`gateway_url`](Self::gateway_url);
    /// the URL to a specific service is [`service`](Self::service) → [`ServiceRef::address`].
    pub fn gateway_host_port(&self) -> Option<u16> {
        self.has_gateway().then_some(self.gateway_facts.host_port)
    }

    /// The shared listener's origin as a host-side caller reaches it: `http://localhost:<port>`,
    /// or `https://<label>.localhost:<port>` when forward-auth is on (see
    /// [`GatewayConfig::secure`]). `None` without a gateway.
    pub fn gateway_url(&self) -> Option<String> {
        self.has_gateway()
            .then(|| self.gateway_facts.origin(&Vantage::Host).0)
    }

    /// The origin (`scheme://host:port`, no trailing slash) a caller at `from` reaches the
    /// gateway listener that publishes `host_port` at: the shared listener as
    /// [`gateway_url`](Self::gateway_url) gives it from the host, a dedicated one on its own
    /// port. From a container that is the gateway's compose service (or its secure in-network
    /// alias) on the listener's internal port. `None` without such a listener, or for a
    /// [`Remote`](Vantage::Remote) caller, which can't reach the gateway at all.
    ///
    /// A front end's service directory joins a service's own base path onto it, so the
    /// service's clients send their paths under it.
    pub fn gateway_listener_origin(&self, from: &Vantage, host_port: u16) -> Option<String> {
        if from.is_remote() {
            return None;
        }
        let (index, listener) = self
            .gateway
            .listeners
            .iter()
            .enumerate()
            .find(|(_, l)| l.host_port == host_port)?;
        let facts = &self.gateway_facts;
        let (scheme, host, port) = if index == 0 {
            // The shared listener.
            facts.shared_listener(from)
        } else {
            let port = match from {
                Vantage::Container => listener.internal_port,
                _ => listener.host_port,
            };
            match &facts.secure {
                // A gated dedicated listener under forward-auth serves the shared listener's
                // secure origin, on its own port.
                Some(_) if listener.gated => {
                    let (scheme, host, _) = facts.shared_listener(from);
                    (scheme, host, port)
                }
                _ => {
                    let host = match from {
                        Vantage::Container => facts.service.clone(),
                        _ => "localhost".to_owned(),
                    };
                    (Scheme::Http, host, port)
                }
            }
        };
        Some(format!("{}://{host}:{port}", scheme.url_scheme()))
    }

    /// Every host port the environment binds, sorted by port, each with its owner: the ports a
    /// module publishes (the gateway's listeners and admin endpoint, or without a gateway the
    /// direct publishes), as `<module>`, and the host ports internal endpoints declare, as
    /// `<service>.<endpoint>`. Two environments on one host must not share any of them.
    pub fn host_ports(&self) -> Vec<(u16, String)> {
        let published = self.bindings.iter().flat_map(|(module, binding)| {
            binding
                .published_ports
                .iter()
                .map(move |p| (p.host, module.to_string()))
        });
        let declared = self
            .services
            .values()
            .flatten()
            .filter(|s| {
                s.role != Role::gateway() && !matches!(s.placement, Placement::External { .. })
            })
            .flat_map(|s| {
                s.endpoints
                    .iter()
                    .filter(|e| e.intent == RouteIntent::Internal)
                    .filter_map(move |e| Some((e.host_port?, format!("{}.{}", s.name, e.id))))
            });
        let mut ports: Vec<_> = published.chain(declared).collect();
        ports.sort();
        ports.dedup();
        ports
    }
}

impl Catalog {
    /// Resolve `selection` against this catalog under `ctx` into a fully-materialized [`Plan`].
    ///
    /// This is the producer the rest of the crate feeds: it resolves the dependency graph,
    /// assigns non-colliding gateway routes, and resolves knobs, connections and every module's
    /// binding. See the [module docs](crate::plan) for the prefix-derivation rules. Returns a
    /// [`Plan`], or a [`PlanError`] (notably [`PlanError::PrefixCollision`]).
    pub fn plan(&self, selection: &Selection, ctx: &PlanCtx) -> Result<Plan, PlanError> {
        plan_env(selection, self, ctx)
    }
}

/// The platform-feature providers the gateway integrates with, which the route and bind phases
/// wire into its config.
pub(super) struct GatewayWiring {
    /// The identity provider gating its listeners.
    pub auth: Option<ModuleId>,
    /// The policy engine checking each gated request.
    pub policy: Option<ModuleId>,
    /// Where it exports its traces.
    pub tracing: Option<crate::model::platform::ActiveIntegration>,
}

/// The planner implementation behind [`Catalog::plan`]: four pure phases, each in its own
/// module, run in order.
///
/// 1. [`augment`] — pull in the auth provider and prefer directly-selected providers;
/// 2. [`settle`] — resolve the graph, each demand's provider and connection, knobs, services,
///    and provisioned resources;
/// 3. [`route`] — assign gateway routes and build the [`GatewayConfig`];
/// 4. [`bind`] — each module's injected env and typed render data, plus the stack env.
///
/// Rendering is not a planner phase: the plan is target-neutral, and a deploy target renders
/// it (today [`render::compose`](crate::render::compose)).
///
/// The client environment is resolved last, through the finished plan's own addressing API.
fn plan_env(selection: &Selection, catalog: &Catalog, ctx: &PlanCtx) -> Result<Plan, PlanError> {
    // A module the selection hosts on a site plans as its hosted wrapper.
    let functions = site_hosted::host_on_sites(selection, catalog)?;
    let catalog = functions.as_ref().unwrap_or(catalog);
    let selection = &*augment::normalize_platform(selection, catalog);
    let mut augmented = augment::augment(selection, catalog, ctx, false, false)?;
    let mut settled = settle::settle(
        &augmented.selection,
        catalog,
        &augmented.ctx,
        augmented.gateway.as_ref(),
        &augmented.platform,
    )?;
    // Without a gateway, a module emulating public hostnames (only known once the graph is
    // resolved) still needs the gateway's in-network TLS listener; and a module declaring an
    // outside endpoint with an injected credential needs the egress gateway. Plan again with
    // them.
    let emulating = !selection.gateway.enabled
        && settled
            .graph
            .nodes
            .iter()
            .any(|m| !m.impersonated_hosts_in(&settled.knobs[m.id()]).is_empty());
    // A module reading secrets over SDS, or sealing under keys, needs the secret server, which
    // the egress module runs.
    let reads_sds = settled.graph.nodes.iter().any(|m| {
        let knobs = &settled.knobs[m.id()];
        !m.sds_secrets_in(knobs, &settled.stack_facts).is_empty()
            || !m.keys_in(knobs, &settled.stack_facts).is_empty()
    });
    let injecting = (egress::injects_credentials(&settled.services) || reads_sds)
        && egress::egress_provider(catalog).is_some_and(|m| !settled.stack_facts.has(m.as_str()));
    if emulating || injecting {
        augmented = augment::augment(selection, catalog, ctx, emulating, injecting)?;
        settled = settle::settle(
            &augmented.selection,
            catalog,
            &augmented.ctx,
            augmented.gateway.as_ref(),
            &augmented.platform,
        )?;
    }
    let (selection, ctx) = (&*augmented.selection, &*augmented.ctx);
    // What the gateway is wired to: the providers of the features it integrates with.
    let gateway = augmented.gateway.as_ref();
    let wired = GatewayWiring {
        auth: settled
            .gateway_integration(gateway, PlatformFeature::Identity)
            .cloned(),
        policy: settled
            .gateway_integration(gateway, PlatformFeature::Policy)
            .cloned(),
        tracing: gateway.and_then(|g| {
            settled
                .integrations
                .iter()
                .find(|i| &i.module == g && i.feature == PlatformFeature::Observability)
                .and_then(Integration::active)
        }),
    };
    let routed = route::route(
        &mut settled,
        catalog,
        ctx,
        selection.gateway.enabled,
        &wired,
    )?;
    let mut secrets: BTreeMap<ModuleId, Vec<DeclaredSecret>> = settled
        .graph
        .nodes
        .iter()
        .filter_map(|m| {
            let declared = m.secrets_in(&settled.knobs[m.id()], &settled.stack_facts);
            (!declared.is_empty()).then(|| (m.id().clone(), declared.into_owned()))
        })
        .collect();
    let sds: Vec<egress::SdsDemand> = settled
        .graph
        .nodes
        .iter()
        .filter_map(|m| {
            let knobs = &settled.knobs[m.id()];
            let secrets = m.sds_secrets_in(knobs, &settled.stack_facts);
            let keys = m.keys_in(knobs, &settled.stack_facts);
            (!secrets.is_empty() || !keys.is_empty()).then(|| {
                let imports =
                    egress::key_imports(m.id(), &m.provides().keys, &m.provides().key_imports)?;
                Ok(egress::SdsDemand {
                    module: m.id().clone(),
                    secrets: secrets.into_owned(),
                    keys: keys.into_owned(),
                    imports,
                })
            })
        })
        .collect::<Result<_, PlanError>>()?;
    let egress = egress::plan_egress(
        selection,
        catalog,
        &settled.stack_facts,
        &settled.services,
        ctx.secrets.as_ref(),
        &egress::SdsDemands {
            sds,
            declared: &secrets,
        },
    )?;
    let bound = bind::bind(&settled, &routed, catalog, ctx, &wired, egress.as_ref())?;

    // The secrets the secret server serves are the egress module's alone: a route's, each one a
    // module reads over SDS (moved off that module, keeping its declaration), and each key's
    // keyring (declared here: no module names it).
    if let Some(egress) = &egress {
        let mut moved = egress.declared_route_secrets();
        for consumer in &egress.sds_consumers {
            let Some(module) = &consumer.module else {
                continue;
            };
            let Some(own) = secrets.get_mut(module) else {
                continue;
            };
            let (served, kept): (Vec<_>, Vec<_>) = std::mem::take(own)
                .into_iter()
                .partition(|d| consumer.secrets.iter().any(|s| s.env == d.name));
            *own = kept;
            moved.extend(served);
        }
        for (module, key) in egress.keys() {
            moved.push(DeclaredSecret::required(
                key.env.clone(),
                format!(
                    "The keyring of `{module}`'s key `{}`, which the secret server wraps and \
                     unwraps its data keys under. Minted and rotated with `trestle key`.",
                    key.name
                ),
            ));
        }
        secrets.retain(|_, declared| !declared.is_empty());
        if !moved.is_empty() {
            secrets
                .entry(egress.module.clone())
                .or_default()
                .extend(moved);
        }
    }
    let mut plan = Plan {
        env_name: ctx.env_name.clone(),
        project_name: ctx.compose_project().to_owned(),
        local_secrets: ctx.local_secrets,
        instructions: ctx.instructions,
        target: ctx.target.clone(),
        graph: settled.graph,
        routes: routed.routes,
        injected: bound.injected,
        services: settled.services,
        // The typed connections, exposed for downstream consumers (deterministic: `chosen` is
        // populated walking the graph in dependency order).
        connections: settled
            .chosen
            .into_iter()
            .map(|(key, c)| (key, c.connection))
            .collect(),
        hosted: std::mem::take(&mut settled.hosted.resources),
        secret_values: std::mem::take(&mut settled.hosted.secret_values),
        secrets_resolved: ctx.secrets.is_some(),
        hosted_client_env: std::mem::take(&mut settled.hosted.modules)
            .into_iter()
            .map(|(id, resolved)| (id, resolved.client_env))
            .collect(),
        bindings: bound.bindings,
        gateway: routed.gateway,
        provisioned: settled.provisioned,
        env: bound.env,
        gateway_facts: routed.facts,
        stack_facts: settled.stack_facts,
        integrations: settled.integrations,
        client_env_host: InjectedEnv::new(),
        client_env_container: InjectedEnv::new(),
        python_client: None,
        secrets,
        egress,
    };
    // Resolved last: client addresses read the settled routes through the plan's own
    // addressing API.
    plan.client_env_host = resolve_client_env(&plan, Vantage::Host)?;
    plan.client_env_container = resolve_client_env(&plan, Vantage::Container)?;
    plan.python_client = resolve_python_client(&plan, selection.client);
    if let Some(pair) = plan.host_ports().windows(2).find(|w| w[0].0 == w[1].0) {
        return Err(PlanError::HostPortCollision {
            port: pair[0].0,
            first: pair[0].1.clone(),
            second: pair[1].1.clone(),
        });
    }
    Ok(plan)
}

/// `modules` as "`a`" or "`a`, `b`", for [`PlanError::UnauthenticatedFunction`].
fn quote_modules(modules: &[ModuleId]) -> String {
    modules
        .iter()
        .map(|m| format!("`{m}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::baseline_catalog;
    use crate::model::endpoint::{Endpoint, Rewrite};
    use knobs::resolve_knob;

    fn default_selection() -> Selection {
        Selection::modules(["envoy", "postgres", "rustfs", "mlflow", "unity-catalog-oss"])
    }

    fn shared_routes(plan: &Plan) -> &[GatewayRoute] {
        &plan.gateway.listeners[0].routes
    }

    fn route_for<'a>(plan: &'a Plan, prefix: &str) -> &'a GatewayRoute {
        shared_routes(plan)
            .iter()
            .find(|r| r.prefix == prefix)
            .unwrap_or_else(|| panic!("no route for {prefix}"))
    }

    /// The rendered `mlflow` module of `plan`.
    fn mlflow_output(plan: &Plan) -> crate::render::RenderOutput {
        crate::render_all(plan)
            .unwrap()
            .modules
            .into_iter()
            .find(|(id, _)| id == &ModuleId::from("mlflow"))
            .unwrap()
            .1
    }

    /// A one-service module with `endpoints`, for exercising planner guards. Returns a
    /// concrete [`DataModule`] so a test can still tweak fields (e.g. `render`) before
    /// wrapping it as an `Arc<dyn Module>` for the catalog.
    fn module_with(
        id: &str,
        endpoints: Vec<Endpoint>,
        provides: crate::catalog::module::Provides,
    ) -> crate::catalog::module::DataModule {
        crate::catalog::module::DataModule {
            id: id.into(),
            model: None,
            display_name: None,
            summary: None,
            category: None,
            provider_of: None,
            requires: vec![],
            conflicts_with: vec![],
            needs: vec![],
            service_specs: vec![ServiceSpec {
                name: id.to_string(),
                role: crate::model::role::Role::new("svc"),
                placement: Placement::Container {
                    service: id.to_string(),
                },
                endpoints,
                depends_on: vec![],
                base_path: String::new(),
            }],
            provides,
            knobs: vec![],
            renders: crate::RenderSpec::default().for_compose(),
        }
    }

    fn ep(id: &str, port: u16, intent: RouteIntent) -> Endpoint {
        // An `Api` endpoint needs a mount prefix; default it to `/<id>` so the guard tests
        // (which exercise `Api`) have a non-empty prefix. Non-`Api` intents ignore it.
        let mount_prefix = matches!(intent, RouteIntent::Api).then(|| format!("/{id}"));
        Endpoint {
            id: id.into(),
            scheme: crate::model::endpoint::Scheme::Http,
            internal_port: port,
            host_port: None,
            intent,
            path: String::new(),
            mount_prefix,
            rewrite: Rewrite::Inherit,
            route: Default::default(),
            shared_host: None,
        }
    }

    /// Wrap a [`DataModule`] as an `Arc<dyn Module>` for the catalog.
    fn arc(
        m: crate::catalog::module::DataModule,
    ) -> std::sync::Arc<dyn crate::catalog::module::Module> {
        std::sync::Arc::new(m)
    }

    /// A minimal gateway module (role `gateway`) carrying the `ENVOY_AUTH` knob, under a
    /// deliberately NON-`envoy` id — so the by-role lookups are exercised, not an id match.
    /// A gateway that enforces sign-in over forward-auth, like the baseline's.
    fn gateway_module() -> crate::catalog::module::DataModule {
        let mut m = module_with(
            "edge",
            vec![ep("http", 10000, RouteIntent::Internal)],
            crate::catalog::module::Provides {
                integrations: vec![crate::IntegrationSpec::new(
                    PlatformFeature::Identity,
                    &[crate::protocol::FORWARD_AUTH],
                )],
                ..Default::default()
            },
        );
        m.provider_of = Some("gateway".into());
        m.service_specs[0].role = Role::gateway();
        m
    }

    /// An auth-role provider deliberately NOT named `authelia` and NOT on 9091, with its own
    /// ext_authz path — so the planner must read the provider's real coordinates, not constants.
    fn auth_provider_module() -> crate::catalog::module::DataModule {
        let mut provides = crate::catalog::module::Provides::default();
        provides
            .extras
            .insert(EXT_AUTHZ_PATH_EXTRA.into(), "/verify".into());
        provides.protocols = vec![crate::ProtocolOffer::new(
            crate::protocol::FORWARD_AUTH,
            "http",
        )];
        let mut m = module_with(
            "gatekeeper",
            vec![ep("http", 4180, RouteIntent::Internal)],
            provides,
        );
        m.provider_of = Some("auth".into());
        m.service_specs[0].role = Role::auth();
        m
    }

    #[test]
    fn ext_authz_wiring_follows_a_renamed_reported_auth_provider() {
        // Identity on, provider `gatekeeper` on :4180 with path /verify: the emitted cluster and
        // the AuthConfig must follow the resolved provider, never the bundled authelia/9091.
        let p = plan_env(
            &Selection::modules(["edge"]).with_feature(PlatformFeature::Identity),
            &Catalog::from_modules([arc(gateway_module()), arc(auth_provider_module())]),
            &PlanCtx::default(),
        )
        .expect("plan succeeds");
        let auth = p.gateway.auth.expect("auth wired when a provider exists");
        assert_eq!(auth.cluster, "gatekeeper");
        assert_eq!(auth.port, 4180);
        assert_eq!(auth.path_prefix, "/verify");
        assert_eq!(auth.portal_prefix, "/gatekeeper");
        // The provider's cluster is emitted under its real name/port; no phantom authelia.
        let c = p
            .gateway
            .clusters
            .iter()
            .find(|c| c.name == "gatekeeper")
            .expect("provider cluster emitted");
        assert_eq!((c.host.as_str(), c.port), ("gatekeeper", 4180));
        assert!(!p.gateway.clusters.iter().any(|c| c.name == "authelia"));
    }

    #[test]
    fn selecting_an_auth_provider_turns_gateway_auth_on() {
        // Picking the IdP without touching the gateway's knob must still wire it in; otherwise
        // it would run as an orphan that authenticates nothing.
        for selection in [
            Selection::modules(["envoy", "authelia", "mlflow"]),
            Selection {
                capabilities: vec![Role::AUTH.into()],
                ..Selection::modules(["envoy", "mlflow"])
            },
        ] {
            let p = plan_env(&selection, &baseline_catalog(), &PlanCtx::default())
                .expect("plan succeeds");
            // Authelia signs in over OpenID Connect, its pages routed through the gateway.
            let jwt = p.gateway.jwt.as_ref().expect("gateway sign-in on");
            assert_eq!(
                jwt.portal.as_ref().expect("in-stack portal").cluster,
                "authelia"
            );
            assert!(p.gateway.auth.is_none());
        }
    }

    #[test]
    fn an_explicit_auth_off_override_wins_over_a_selected_provider() {
        let mut selection = Selection::modules(["envoy", "authelia", "mlflow"]);
        selection
            .knob_overrides
            .entry(ModuleId::from("envoy"))
            .or_default()
            .insert(ENVOY_AUTH_KNOB.into(), "false".into());
        let p =
            plan_env(&selection, &baseline_catalog(), &PlanCtx::default()).expect("plan succeeds");
        assert!(p.gateway.auth.is_none(), "explicit auth=false is honoured");
    }

    #[test]
    fn identity_without_a_provider_is_rejected() {
        // The catalog has no `auth`-role provider: the gateway can't gate anything, and saying
        // so beats leaving it silently open.
        let err = plan_env(
            &Selection::modules(["edge"]).with_feature(PlatformFeature::Identity),
            &Catalog::from_modules([arc(gateway_module())]),
            &PlanCtx::default(),
        )
        .unwrap_err();
        assert!(
            matches!(
                err,
                PlanError::UnknownPlatformProvider {
                    feature: PlatformFeature::Identity,
                    ..
                }
            ),
            "{err:?}"
        );
    }

    #[test]
    fn auth_provider_without_ext_authz_path_extra_is_rejected() {
        // A misconfigured auth provider (Internal endpoint but no ext_authz path extra) is a
        // plan-time error, not a silently malformed gateway config.
        let mut provider = module_with(
            "gatekeeper",
            vec![ep("http", 4180, RouteIntent::Internal)],
            crate::catalog::module::Provides::default(),
        );
        provider.provider_of = Some("auth".into());
        provider.service_specs[0].role = Role::auth();
        provider.provides.protocols = vec![crate::ProtocolOffer::new(
            crate::protocol::FORWARD_AUTH,
            "http",
        )];
        let err = plan_env(
            &Selection::modules(["edge"]).with_feature(PlatformFeature::Identity),
            &Catalog::from_modules([arc(gateway_module()), arc(provider)]),
            &PlanCtx::default(),
        )
        .unwrap_err();
        assert!(
            matches!(err, PlanError::AuthProviderMisconfigured { .. }),
            "expected AuthProviderMisconfigured, got {err:?}"
        );
    }

    #[test]
    fn a_module_with_no_rendering_for_the_target_is_rejected() {
        // A module that can't run on the environment's target must fail planning loudly
        // rather than silently drop out of the rendered stack.
        let mut m = module_with("svc", vec![], Default::default());
        m.renders.clear();
        let err = plan_env(
            &Selection::modules(["svc"]),
            &Catalog::from_modules([arc(m)]),
            &PlanCtx::default(),
        )
        .unwrap_err();
        assert_eq!(
            err,
            PlanError::UnsupportedOnTarget {
                module: ModuleId::from("svc"),
                target: TargetId::compose(),
            }
        );
    }

    #[test]
    fn an_unknown_target_is_rejected() {
        let ctx = PlanCtx {
            target: TargetId::from("helm"),
            ..PlanCtx::default()
        };
        let err = plan_env(&default_selection(), &baseline_catalog(), &ctx).unwrap_err();
        assert_eq!(err, PlanError::UnknownTarget(TargetId::from("helm")));
    }

    #[test]
    fn materialize_with_renders_through_the_given_target() {
        // A target outside the crate plugs in through the trait: here one that wraps Compose
        // and adds a marker file.
        struct Marked;
        impl crate::target::DeployTarget for Marked {
            fn id(&self) -> TargetId {
                TargetId::from("marked")
            }
            fn display_name(&self) -> &str {
                "Marked compose"
            }
            fn materialize(
                &self,
                plan: &Plan,
            ) -> Result<crate::MaterializedOutput, crate::RenderError> {
                let mut out = crate::target::Compose.materialize(plan)?;
                out.files.push(crate::OutputFile {
                    path: "MARKER".into(),
                    contents: String::new(),
                    sensitive: false,
                    preserve: false,
                    moved_from: None,
                });
                Ok(out)
            }
        }
        let p = plan_env(
            &default_selection(),
            &baseline_catalog(),
            &PlanCtx::default(),
        )
        .unwrap();
        let default = p.materialize().unwrap();
        let marked = p.materialize_with(&Marked).unwrap();
        assert_eq!(marked.files.len(), default.files.len() + 1);
        assert!(marked.files.iter().any(|f| f.path == "MARKER"));
    }

    #[test]
    fn empty_ui_base_path_is_rejected_not_a_catch_all() {
        // A UiPrefixable with no base_path would mount at `/` and shadow everything.
        let m = module_with(
            "svc",
            vec![ep("ui", 8080, RouteIntent::UiPrefixable)],
            Default::default(),
        );
        let err = plan_env(
            &Selection::modules(["svc"]),
            &Catalog::from_modules([arc(m)]),
            &PlanCtx::default(),
        )
        .unwrap_err();
        assert_eq!(err, PlanError::MissingPrefix("svc.ui".into()));
    }

    #[test]
    fn duplicate_config_alias_across_modules_is_rejected() {
        use crate::catalog::module::RenderSpec;
        use crate::render::RenderFile;

        // Two modules each declare a `RenderFile` under the same alias. Aliases share one
        // top-level `configs:` namespace, so rendering must refuse rather than let one
        // silently shadow the other.
        let with_alias = |id: &str| {
            let mut m = module_with(id, vec![], Default::default());
            m.renders = RenderSpec {
                fragment: format!("services:\n  {id}: {{}}\n"),
                files: vec![RenderFile {
                    path: "conf.yaml".into(),
                    contents: "k: v\n".into(),
                    alias: Some("shared_alias".into()),
                    sensitive: false,
                    secret_alias: None,
                    at_root: false,
                    preserve: false,
                    moved_from: None,
                }],
            }
            .for_compose();
            arc(m)
        };
        // Planning is target-neutral and succeeds; rendering for compose is what rejects it.
        let p = plan_env(
            &Selection::modules(["a", "b"]),
            &Catalog::from_modules([with_alias("a"), with_alias("b")]),
            &PlanCtx::default(),
        )
        .expect("plan succeeds");
        assert_eq!(
            crate::render_all(&p).unwrap_err(),
            crate::RenderError::AliasCollision {
                alias: "shared_alias".into(),
                first: ModuleId::from("a"),
                second: ModuleId::from("b"),
            }
        );
    }

    #[test]
    fn config_alias_is_rooted_and_declared_in_the_head() {
        use crate::catalog::module::RenderSpec;
        use crate::render::RenderFile;

        // A single aliased file is rooted under its module dir and surfaces as one `configs:`
        // declaration on the head.
        let mut m = module_with("svc", vec![], Default::default());
        m.renders = RenderSpec {
            fragment: "services:\n  svc: {}\n".into(),
            files: vec![RenderFile {
                path: "app.toml".into(),
                contents: "x = 1\n".into(),
                alias: Some("svc_config".into()),
                sensitive: false,
                secret_alias: None,
                at_root: false,
                preserve: false,
                moved_from: None,
            }],
        }
        .for_compose();
        let p = plan_env(
            &Selection::modules(["svc"]),
            &Catalog::from_modules([arc(m)]),
            &PlanCtx::default(),
        )
        .expect("plan succeeds");
        assert_eq!(
            crate::render_all(&p).unwrap().head.configs,
            vec![crate::ConfigDecl {
                alias: "svc_config".into(),
                path: "modules/svc/app.toml".into(),
            }]
        );
        // The render output's file path is rooted to match.
        let (_, out) = crate::render_all(&p)
            .unwrap()
            .modules
            .into_iter()
            .find(|(id, _)| id.as_str() == "svc")
            .unwrap();
        assert_eq!(out.files[0].path, "modules/svc/app.toml");
    }

    #[test]
    fn endpoints_on_different_ports_of_one_service_get_their_own_clusters() {
        // Two API endpoints on the same service but different ports: the first port keeps the
        // service-named cluster, the second gets `<service>_<endpoint>`, and each route
        // forwards to the cluster for its own port.
        let m = module_with(
            "svc",
            vec![
                ep("a", 8080, RouteIntent::Api),
                ep("b", 9090, RouteIntent::Api),
            ],
            Default::default(),
        );
        let p = plan_env(
            &Selection::modules(["svc"]),
            &Catalog::from_modules([arc(m)]),
            &PlanCtx::default(),
        )
        .expect("plan should succeed");
        let port_of = |name: &str| {
            p.gateway
                .clusters
                .iter()
                .find(|c| c.name == name)
                .unwrap_or_else(|| panic!("no cluster {name}"))
                .port
        };
        assert_eq!(port_of("svc"), 8080);
        assert_eq!(port_of("svc_b"), 9090);
        assert_eq!(route_for(&p, "/a").cluster, "svc");
        assert_eq!(route_for(&p, "/b").cluster, "svc_b");
    }

    #[test]
    fn default_lakehouse_rederives_working_routes() {
        let p = plan_env(
            &default_selection(),
            &baseline_catalog(),
            &PlanCtx::default(),
        )
        .unwrap();

        // MLflow tracking API rewrites under the service base path.
        let mlflow = route_for(&p, "/api/2.0/mlflow");
        assert_eq!(mlflow.cluster, "mlflow");
        assert_eq!(mlflow.rewrite.as_deref(), Some("/mlflow/api/2.0/mlflow"));
        // So do the versioned APIs MLflow 3's client calls beside it (traces, server-info).
        for version in ["3.0", "4.0"] {
            let api = route_for(&p, &format!("/api/{version}/mlflow"));
            assert_eq!(api.cluster, "mlflow");
            assert_eq!(
                api.rewrite.as_deref(),
                Some(format!("/mlflow/api/{version}/mlflow").as_str())
            );
        }

        // MLflow OTLP ingest is mounted Databricks-style and rewritten onto the path MLflow
        // serves it at under its base (`/mlflow/v1/traces`).
        let otel = route_for(&p, "/api/2.0/otel");
        assert_eq!(otel.rewrite.as_deref(), Some("/mlflow"));

        // The AI Gateway is mounted at `/ai-gateway`, rewritten onto MLflow's gateway router,
        // and routed for streaming with caller credentials dropped.
        let ai = route_for(&p, "/ai-gateway");
        assert_eq!(ai.cluster, "mlflow");
        assert_eq!(ai.rewrite.as_deref(), Some("/mlflow/gateway"));
        assert!(ai.options.streaming && ai.options.strip_client_credentials);

        // MLflow UI fronts at its base path, no rewrite.
        let ui = route_for(&p, "/mlflow");
        assert_eq!(ui.cluster, "mlflow");
        assert_eq!(ui.rewrite, None);

        // Unity Catalog REST fronts at the Databricks-shaped path, served at root → no
        // rewrite.
        let uc = route_for(&p, "/api/2.1/unity-catalog");
        assert_eq!(uc.cluster, "unitycatalog");
        assert_eq!(uc.rewrite, None);
        route_for(&p, "/unity-catalog");
    }

    #[test]
    fn depends_on_gates_follow_the_chosen_provider() {
        // MLflow demands relational_db + object_store; the planner resolves each demand's
        // chosen provider's declared gate into the typed `dependencies` its fragment iterates.
        // Asserting on the rendered fragment is the real contract.

        // Default (RustFS): db healthy + rustfs-init completed.
        let s3 = plan_env(
            &Selection::modules(["mlflow"]),
            &baseline_catalog(),
            &PlanCtx::default(),
        )
        .unwrap();
        let mlflow = mlflow_output(&s3);
        assert!(
            mlflow
                .fragment
                .contains("db:\n        condition: service_healthy")
        );
        assert!(
            mlflow
                .fragment
                .contains("rustfs-init:\n        condition: service_completed_successfully")
        );
        assert!(!mlflow.fragment.contains("azurite-init"));

        // Azurite-preferred: the object-store gate switches to azurite-init.
        let mut preference = BTreeMap::new();
        preference.insert(
            "object_store".to_string(),
            vec![ModuleId::from("azurite"), ModuleId::from("rustfs")],
        );
        let az = plan_env(
            &Selection::modules(["mlflow"]),
            &baseline_catalog(),
            &PlanCtx {
                provider_preference: preference,
                ..Default::default()
            },
        )
        .unwrap();
        let mlflow_az = mlflow_output(&az);
        assert!(
            mlflow_az
                .fragment
                .contains("azurite-init:\n        condition: service_completed_successfully")
        );
        assert!(!mlflow_az.fragment.contains("rustfs-init"));
    }

    #[test]
    fn ui_base_path_is_injected_for_render() {
        let p = plan_env(
            &default_selection(),
            &baseline_catalog(),
            &PlanCtx::default(),
        )
        .unwrap();
        let env = p.injected.get(&"mlflow".into()).unwrap();
        assert_eq!(env.get("BASE_PATH"), Some("/mlflow"));
    }

    #[test]
    fn routes_are_most_specific_first() {
        let p = plan_env(
            &default_selection(),
            &baseline_catalog(),
            &PlanCtx::default(),
        )
        .unwrap();
        let lens: Vec<usize> = shared_routes(&p).iter().map(|r| r.prefix.len()).collect();
        let mut sorted = lens.clone();
        sorted.sort_by(|a, b| b.cmp(a));
        assert_eq!(lens, sorted, "routes must be ordered longest-prefix-first");
    }

    #[test]
    fn clusters_are_derived_from_placement() {
        let p = plan_env(
            &default_selection(),
            &baseline_catalog(),
            &PlanCtx::default(),
        )
        .unwrap();
        let mlflow = p
            .gateway
            .clusters
            .iter()
            .find(|c| c.name == "mlflow")
            .unwrap();
        assert_eq!(mlflow.host, "mlflow");
        assert_eq!(mlflow.port, 5000);
        let uc = p
            .gateway
            .clusters
            .iter()
            .find(|c| c.name == "unitycatalog")
            .unwrap();
        assert_eq!(uc.host, "unitycatalog");
        assert_eq!(uc.port, 8080);
    }

    #[test]
    fn capability_selection_pulls_in_provider() {
        let sel = Selection {
            modules: vec![],
            capabilities: vec!["experiment_tracking".into()],
            ..Default::default()
        };
        let p = plan_env(&sel, &baseline_catalog(), &PlanCtx::default()).unwrap();
        // mlflow + its transitive requires (postgres, rustfs, envoy).
        for id in ["mlflow", "postgres", "rustfs", "envoy"] {
            assert!(p.graph.module(&id.into()).is_some(), "missing {id}");
        }
    }

    #[test]
    fn unknown_capability_errors() {
        let sel = Selection {
            modules: vec![],
            capabilities: vec!["telepathy".into()],
            ..Default::default()
        };
        let err = plan_env(&sel, &baseline_catalog(), &PlanCtx::default()).unwrap_err();
        assert_eq!(err, PlanError::UnknownCapability("telepathy".into()));
    }

    #[test]
    fn plan_is_deterministic_regardless_of_selection_order() {
        let cat = baseline_catalog();
        let a = plan_env(&default_selection(), &cat, &PlanCtx::default()).unwrap();
        let reversed =
            Selection::modules(["unity-catalog-oss", "mlflow", "rustfs", "postgres", "envoy"]);
        let b = plan_env(&reversed, &cat, &PlanCtx::default()).unwrap();
        // `Plan` is not `Eq` (its graph holds trait objects); compare the
        // observable, contracted-deterministic artifacts instead.
        assert_eq!(a.gateway, b.gateway);
        assert_eq!(
            crate::render_all(&a).unwrap().head,
            crate::render_all(&b).unwrap().head
        );
        assert_eq!(a.routes, b.routes);
    }

    #[test]
    fn resolve_knob_prefers_override_then_default() {
        use crate::catalog::module::{Knob, KnobKind};

        let module = ModuleId::from("m");
        let knob = Knob {
            key: "serve_ui".into(),
            title: None,
            kind: KnobKind::Bool,
            default: Some("true".into()),
            required: false,
            help: None,
            aliases: vec!["SERVE_UI".into()],
            advanced: false,
        };

        // No override → the declared default.
        assert_eq!(
            resolve_knob(&module, &knob, None).unwrap().as_deref(),
            Some("true")
        );

        // An override wins over the default.
        let overrides = BTreeMap::from([("serve_ui".to_string(), "false".to_string())]);
        assert_eq!(
            resolve_knob(&module, &knob, Some(&overrides))
                .unwrap()
                .as_deref(),
            Some("false")
        );

        // A legacy alias also wins.
        let legacy = BTreeMap::from([("SERVE_UI".to_string(), "false".to_string())]);
        assert_eq!(
            resolve_knob(&module, &knob, Some(&legacy))
                .unwrap()
                .as_deref(),
            Some("false")
        );
    }

    #[test]
    fn resolve_knob_coerces_to_canonical_form_per_kind() {
        use crate::catalog::module::{Knob, KnobKind};

        let module = ModuleId::from("m");
        let knob = |kind: KnobKind, default: &str| Knob {
            key: "k".into(),
            title: None,
            kind,
            default: Some(default.into()),
            required: false,
            help: None,
            aliases: vec![],
            advanced: false,
        };
        let resolved = |k: &Knob| resolve_knob(&module, k, None).unwrap().unwrap();

        // Bool: liberal input ("True", "yes", "1", "on", whitespace) → bare true/false.
        for truthy in ["true", "True", "YES", " 1 ", "on"] {
            assert_eq!(resolved(&knob(KnobKind::Bool, truthy)), "true", "{truthy}");
        }
        for falsey in ["false", "No", "0", "OFF"] {
            assert_eq!(resolved(&knob(KnobKind::Bool, falsey)), "false", "{falsey}");
        }

        // Integer/Port: parsed and re-emitted canonically (trimmed).
        assert_eq!(
            resolved(&knob(
                KnobKind::Integer {
                    min: Some(1),
                    max: Some(10)
                },
                " 7 "
            )),
            "7"
        );
        assert_eq!(resolved(&knob(KnobKind::Port, "8091")), "8091");

        // Enum: an exact member passes through.
        assert_eq!(
            resolved(&knob(
                KnobKind::Enum {
                    options: vec!["a".into(), "b".into()]
                },
                "b"
            )),
            "b"
        );
    }

    #[test]
    fn resolve_knob_rejects_values_outside_their_kind() {
        use crate::catalog::module::{Knob, KnobKind};

        let module = ModuleId::from("m");
        let reject = |kind: KnobKind, value: &str| {
            let k = Knob {
                key: "k".into(),
                title: None,
                kind: kind.clone(),
                default: Some(value.into()),
                required: false,
                help: None,
                aliases: vec![],
                advanced: false,
            };
            assert_eq!(
                resolve_knob(&module, &k, None).unwrap_err(),
                PlanError::InvalidKnobValue {
                    module: module.clone(),
                    key: "k".into(),
                    value: value.into(),
                    kind,
                },
                "expected {value:?} to be rejected"
            );
        };

        reject(KnobKind::Bool, "maybe");
        reject(KnobKind::Bool, "");
        reject(KnobKind::Port, "0"); // 0 is not a usable TCP port
        reject(KnobKind::Port, "99999"); // out of u16 range
        reject(
            KnobKind::Integer {
                min: Some(1),
                max: Some(10),
            },
            "11",
        );
        reject(
            KnobKind::Enum {
                options: vec!["a".into()],
            },
            "z",
        );
    }

    #[test]
    fn resolve_knob_errors_only_when_required_and_unset() {
        use crate::catalog::module::{Knob, KnobKind};

        let module = ModuleId::from("m");
        let base = Knob {
            key: "token".into(),
            title: None,
            kind: KnobKind::String,
            default: None,
            required: false,
            help: None,
            aliases: vec![],
            advanced: false,
        };

        // No value + not required → nothing injected (the template owns its own fallback).
        assert_eq!(resolve_knob(&module, &base, None).unwrap(), None);

        // No value + required → a loud error naming the module and key.
        let required = Knob {
            required: true,
            ..base
        };
        assert_eq!(
            resolve_knob(&module, &required, None).unwrap_err(),
            PlanError::MissingRequiredKnob {
                module,
                key: "token".into(),
            }
        );
    }

    fn graph_ids(p: &Plan) -> Vec<String> {
        p.graph.nodes.iter().map(|m| m.id().to_string()).collect()
    }

    #[test]
    fn every_environment_gets_the_gateway() {
        // Postgres declares no dependency on the gateway, yet the stack still needs its front
        // door: the plan advertises a gateway URL to clients.
        let p = plan_env(
            &Selection::modules(["postgres"]),
            &baseline_catalog(),
            &PlanCtx::default(),
        )
        .unwrap();
        assert!(
            graph_ids(&p).contains(&"envoy".to_string()),
            "{:?}",
            graph_ids(&p)
        );
        assert!(p.gateway.auth.is_none() && p.gateway.policy.is_none());
    }

    #[test]
    fn platform_features_pull_in_their_providers() {
        let catalog = baseline_catalog();
        let selection = Selection::modules(["postgres", "mlflow"]);

        let p = plan_env(
            &selection.clone().with_feature(PlatformFeature::Identity),
            &catalog,
            &PlanCtx::default(),
        )
        .unwrap();
        let ids = graph_ids(&p);
        assert!(ids.contains(&"authelia".to_string()) && !ids.contains(&"opa".to_string()));
        let portal = p.gateway.jwt.as_ref().and_then(|j| j.portal.as_ref());
        assert_eq!(portal.unwrap().cluster, "authelia");
        assert!(p.gateway.policy.is_none());
        // The gateway waits for the auth provider it checks every request against.
        let envoy = &p.bindings[&ModuleId::from("envoy")];
        assert!(
            envoy
                .dependencies
                .contains(&crate::catalog::module::ReadyGate {
                    service: "authelia".into(),
                    readiness: crate::catalog::module::Readiness::Healthy,
                }),
            "{:?}",
            envoy.dependencies
        );

        let p = plan_env(
            &selection
                .clone()
                .with_feature(PlatformFeature::Identity)
                .with_feature(PlatformFeature::Policy),
            &catalog,
            &PlanCtx::default(),
        )
        .unwrap();
        let ids = graph_ids(&p);
        assert!(ids.contains(&"authelia".to_string()) && ids.contains(&"opa".to_string()));
        assert!(p.gateway.jwt.is_some() && p.gateway.policy.is_some());
    }

    /// The gateway's policy integration, as `p` resolved it.
    fn gateway_policy(p: &Plan) -> &IntegrationState {
        &p.integrations
            .iter()
            .find(|i| i.module.as_str() == "envoy" && i.feature == PlatformFeature::Policy)
            .expect("envoy integrates with policy")
            .state
    }

    #[test]
    fn policy_without_identity_leaves_the_gateway_check_off() {
        // The engine runs, for services that authenticate their own callers; the gateway's
        // check needs sign-in to decide on, so it stays off and says why.
        let p = plan_env(
            &Selection::modules(["mlflow"]).with_feature(PlatformFeature::Policy),
            &baseline_catalog(),
            &PlanCtx::default(),
        )
        .unwrap();
        assert!(graph_ids(&p).contains(&"opa".to_string()));
        assert!(p.gateway.policy.is_none());
        assert_eq!(
            gateway_policy(&p),
            &IntegrationState::Incompatible {
                reason: "it needs its identity integration on too".into()
            }
        );
    }

    #[test]
    fn legacy_gateway_selections_plan_like_their_platform_features() {
        use PlatformFeature::*;
        let catalog = baseline_catalog();
        let ctx = PlanCtx::default();
        let base = ["envoy", "postgres", "rustfs", "mlflow"];
        let with_auth_override = |key: &str, value: &str| {
            let mut s = Selection::modules(base);
            s.knob_overrides
                .entry(ModuleId::from("envoy"))
                .or_default()
                .insert(key.into(), value.into());
            s
        };
        let mut sign_in = Selection::modules(base);
        sign_in.gateway.auth = true;
        let mut policy = Selection::modules(base);
        policy.gateway.policy = true;
        let cases: Vec<(Selection, Vec<PlatformFeature>)> = vec![
            (Selection::modules(base), vec![]),
            (sign_in, vec![Identity]),
            (policy, vec![Identity, Policy]),
            (with_auth_override(ENVOY_AUTH_KNOB, "true"), vec![Identity]),
            (
                with_auth_override(ENVOY_AUTH_KNOB_LEGACY, "yes"),
                vec![Identity],
            ),
            (with_auth_override(ENVOY_AUTH_KNOB, "false"), vec![]),
            (
                Selection::modules(["envoy", "authelia", "postgres", "rustfs", "mlflow"]),
                vec![Identity],
            ),
            (
                Selection {
                    capabilities: vec![Role::AUTH.into()],
                    ..Selection::modules(base)
                },
                vec![Identity],
            ),
            (
                Selection::modules(["envoy", "postgres", "rustfs", "mlflow", "opa"]),
                vec![Identity, Policy],
            ),
            (
                Selection::modules(["envoy", "postgres", "rustfs", "mlflow", "jaeger"]),
                vec![Observability],
            ),
        ];
        for (legacy, features) in cases {
            let current = features
                .iter()
                .fold(Selection::modules(base), |s, f| s.with_feature(*f));
            let before = plan_env(&legacy, &catalog, &ctx)
                .unwrap()
                .materialize()
                .unwrap();
            let after = plan_env(&current, &catalog, &ctx)
                .unwrap()
                .materialize()
                .unwrap();
            assert_eq!(before, after, "{legacy:?} plans unlike {features:?}");
        }
    }

    #[test]
    fn policy_with_sign_in_explicitly_off_leaves_the_gateway_check_off() {
        let mut selection = Selection::modules(["envoy", "opa", "mlflow"]);
        selection
            .knob_overrides
            .entry(ModuleId::from("envoy"))
            .or_default()
            .insert(ENVOY_AUTH_KNOB.into(), "false".into());
        let p = plan_env(&selection, &baseline_catalog(), &PlanCtx::default()).unwrap();
        assert!(p.gateway.auth.is_none() && p.gateway.policy.is_none());
        assert!(!gateway_policy(&p).eq(&IntegrationState::Disabled));
        assert!(
            !p.integrations
                .iter()
                .any(|i| i.module.as_str() == "envoy" && i.is_active())
        );
    }

    fn direct(modules: &[&str]) -> Selection {
        Selection {
            gateway: GatewaySettings::DIRECT,
            ..Selection::modules(modules.iter().copied())
        }
    }

    fn host_url(p: &Plan, module: &str, service: &str, endpoint: &str, from: Vantage) -> String {
        p.service_named(&ModuleId::from(module), service)
            .unwrap()
            .address(from, endpoint)
            .unwrap()
            .to_string()
    }

    #[test]
    fn a_direct_environment_publishes_each_service_on_its_own_port() {
        let p = plan_env(
            &direct(&["unity-catalog-oss", "postgres", "azurite"]),
            &baseline_catalog(),
            &PlanCtx::default(),
        )
        .unwrap();
        assert!(
            !graph_ids(&p).contains(&"envoy".to_string()),
            "{:?}",
            graph_ids(&p)
        );
        assert!(!p.has_gateway() && p.gateway_url().is_none());

        assert_eq!(
            host_url(
                &p,
                "unity-catalog-oss",
                "unitycatalog",
                "rest",
                Vantage::Host
            ),
            "http://localhost:8080/api/2.1/unity-catalog"
        );
        assert_eq!(
            host_url(
                &p,
                "unity-catalog-oss",
                "unitycatalog",
                "rest",
                Vantage::Container
            ),
            "http://unitycatalog:8080/api/2.1/unity-catalog"
        );
        assert_eq!(
            host_url(&p, "azurite", "azurite", "blob", Vantage::Host),
            "http://localhost:10000/"
        );
        // Both UC mounts share the one published port.
        let uc = &p.bindings[&ModuleId::from("unity-catalog-oss")];
        assert_eq!(
            uc.published_ports,
            vec![crate::catalog::module::PortMapping {
                host: 8080,
                container: 8080
            }]
        );
        let injected = &p.injected[&ModuleId::from("azurite")];
        assert_eq!(injected.get("HOST_PORT_BLOB"), Some("10000"));
        assert_eq!(injected.get("GATEWAY_URL"), None);
        assert_eq!(injected.get("GATEWAY_AUTH"), Some("false"));
    }

    #[test]
    fn a_direct_address_is_the_path_the_service_serves() {
        let p = plan_env(
            &direct(&["mlflow", "postgres", "azurite"]),
            &baseline_catalog(),
            &PlanCtx::default(),
        )
        .unwrap();
        let url = |endpoint| host_url(&p, "mlflow", "mlflow", endpoint, Vantage::Host);
        // The gateway's rewrites, applied: `Inherit` under the base path, `To` verbatim.
        assert_eq!(
            url("tracking"),
            "http://localhost:5000/mlflow/api/2.0/mlflow"
        );
        assert_eq!(url("otel"), "http://localhost:5000/mlflow");
        assert_eq!(url("ai_gateway"), "http://localhost:5000/mlflow/gateway");
        assert_eq!(url("ui"), "http://localhost:5000/mlflow");
    }

    #[test]
    fn a_taken_direct_port_falls_back_to_the_allocator() {
        let mut other = module_with(
            "other",
            vec![Endpoint::api("api", 8080, "/other", Rewrite::Passthrough)],
            Default::default(),
        );
        other.service_specs[0].name = "other".into();
        let mut catalog = baseline_catalog();
        catalog.insert(arc(other));
        let ctx = PlanCtx {
            dedicated_listener_ports: vec![18080],
            ..PlanCtx::default()
        };
        let p = plan_env(&direct(&["unity-catalog-oss", "other"]), &catalog, &ctx).unwrap();
        let uc = host_url(
            &p,
            "unity-catalog-oss",
            "unitycatalog",
            "rest",
            Vantage::Host,
        );
        let other = host_url(&p, "other", "other", "api", Vantage::Host);
        // Graph order decides who keeps 8080; the other gets the pinned fallback.
        let mut ports = [uc, other].map(|u| u.split(':').nth(2).unwrap()[..5].to_string());
        ports.sort();
        assert_eq!(ports, ["18080", "8080/"]);
    }

    #[test]
    fn a_direct_environment_keeps_the_gateway_only_for_emulated_hostnames() {
        // RustFS answers the AWS hostnames UC vends credentials against, in-network.
        let mut selection = direct(&["unity-catalog-oss", "rustfs"]);
        selection.knob_overrides.insert(
            "rustfs".into(),
            [("emulate_aws".to_string(), "true".to_string())].into(),
        );
        let p = plan_env(&selection, &baseline_catalog(), &PlanCtx::default()).unwrap();
        assert!(graph_ids(&p).contains(&"envoy".to_string()));
        assert!(!p.has_gateway() && p.gateway.listeners.is_empty());
        assert!(p.gateway.tls.is_some());
        assert!(
            p.bindings[&ModuleId::from("envoy")]
                .published_ports
                .is_empty()
        );
        assert_eq!(
            host_url(&p, "rustfs", "rustfs", "s3", Vantage::Host),
            "http://localhost:9000/"
        );
        // Consumers reach the store directly, trusting the gateway CA for the AWS hostnames.
        let uc_store =
            &p.bindings[&ModuleId::from("unity-catalog-oss")].connections["object_store"][0];
        let Connection::ObjectStore {
            endpoint,
            tls_trust,
            ..
        } = uc_store
        else {
            panic!("{uc_store:?}");
        };
        assert_eq!(endpoint, "http://rustfs:9000");
        assert!(tls_trust.is_some());
    }

    #[test]
    fn a_direct_environment_gives_an_s3_compatible_store_its_shared_name() {
        // No gateway, so the store holds `s3.<label>.localhost` itself, on its host port inside
        // and out: the endpoint UC vends works from the server, containers and the host.
        let p = plan_env(
            &direct(&["unity-catalog-oss", "rustfs"]),
            &baseline_catalog(),
            &PlanCtx::default(),
        )
        .unwrap();
        assert!(p.gateway.tls.is_none() && p.gateway.aliases.is_empty());
        let uc_store =
            &p.bindings[&ModuleId::from("unity-catalog-oss")].connections["object_store"][0];
        let Connection::ObjectStore {
            endpoint,
            tls_trust,
            s3_compatible,
            ..
        } = uc_store
        else {
            panic!("{uc_store:?}");
        };
        assert_eq!(endpoint, "http://s3.lakehouse.localhost:9000");
        assert!(tls_trust.is_none() && *s3_compatible);
        let rustfs = &p.bindings[&ModuleId::from("rustfs")];
        assert_eq!(rustfs.aliases, ["s3.lakehouse.localhost"]);
        assert_eq!(
            rustfs.published_ports,
            [crate::catalog::module::PortMapping {
                host: 9000,
                container: 9000
            }]
        );
        // Every vantage names the store the way its connections do.
        for from in [Vantage::Host, Vantage::Container, Vantage::InProcess] {
            assert_eq!(
                host_url(&p, "rustfs", "rustfs", "s3", from.clone()).trim_end_matches('/'),
                endpoint,
                "{from:?}"
            );
        }
        assert_eq!(
            p.client_env(Vantage::Host).get("AWS_ENDPOINT_URL_S3"),
            Some(endpoint.as_str())
        );

        // Shifted ports move both sides of the mapping, and the listen port with them.
        let shifted = plan_env(
            &direct(&["unity-catalog-oss", "rustfs"]),
            &baseline_catalog(),
            &PlanCtx {
                port_offset: 100,
                ..PlanCtx::default()
            },
        )
        .unwrap();
        assert_eq!(
            shifted.bindings[&ModuleId::from("rustfs")].published_ports,
            [crate::catalog::module::PortMapping {
                host: 9100,
                container: 9100
            }]
        );

        // A Kubernetes cluster has no `*.localhost` names: the store keeps its own address.
        let k8s = plan_env(
            &direct(&["rustfs"]),
            &baseline_catalog(),
            &PlanCtx {
                target: TargetId::kubernetes(),
                ..PlanCtx::default()
            },
        )
        .unwrap();
        let rustfs = ModuleId::from("rustfs");
        assert!(k8s.bindings[&rustfs].aliases.is_empty());
        assert_eq!(k8s.injected[&rustfs].get("STORE_HOST"), None);
        assert!(
            !host_url(&k8s, "rustfs", "rustfs", "s3", Vantage::Container).contains("localhost")
        );
    }

    #[test]
    fn a_direct_environment_runs_a_policy_engine() {
        // Services ask the engine themselves, so policy needs no gateway.
        let p = plan_env(
            &direct(&["mlflow"]).with_feature(PlatformFeature::Policy),
            &baseline_catalog(),
            &PlanCtx::default(),
        )
        .unwrap();
        let ids = graph_ids(&p);
        assert!(ids.contains(&"opa".to_string()));
        assert!(!ids.contains(&"envoy".to_string()));
    }

    #[test]
    fn a_direct_environment_rejects_what_needs_the_gateway() {
        let catalog = baseline_catalog();
        let required = |selection: Selection, ctx: PlanCtx| {
            let err = plan_env(&selection, &catalog, &ctx).unwrap_err();
            assert!(matches!(err, PlanError::GatewayRequired { .. }), "{err:?}");
        };
        let mut sign_in = direct(&["mlflow"]);
        sign_in.gateway.auth = true;
        required(sign_in, PlanCtx::default());
        // The legacy gateway policy switch implied sign-in, which needs the gateway.
        let mut policy = direct(&["mlflow"]);
        policy.gateway.policy = true;
        required(policy, PlanCtx::default());
        required(direct(&["mlflow", "authelia"]), PlanCtx::default());
        required(direct(&["envoy", "mlflow"]), PlanCtx::default());
        required(
            direct(&["mlflow"]),
            PlanCtx {
                app: Some(AppUpstream {
                    service: "app".into(),
                    port: 3000,
                }),
                ..PlanCtx::default()
            },
        );
    }
}
