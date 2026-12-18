//! What a *module* is ([`Module`]): the unit of selection and composition that a
//! catalog is made of, and that the planner resolves into an environment.
//!
//! A module is the reusable building block an environment is composed from: a unit a
//! [`Selection`](crate::Selection) can pick (directly or by capability), authored either as
//! data (a [`DataModule`], the shape `Catalog::from_manifests`
//! reads with the `catalog` feature) or as a hand-written [`Module`] impl when it varies its topology with a knob. A
//! module:
//!
//! - declares the [`ServiceSpec`]s it contributes to the topology (often more than
//!   one — Postgres plus its init job, an object store plus its bucket-init);
//! - declares non-routing [`Provides`] (databases and buckets it needs, ports,
//!   free-form extras) — but **never** its own gateway routes or clusters, which
//!   are the planner's to assign across all modules at once;
//! - declares its dependency edges ([`requires`](Module::requires)) and any
//!   [`conflicts_with`](Module::conflicts_with);
//! - exposes optional config [`Knob`]s (which can drive a generated UI); and
//! - carries a [`RenderSpec`] describing how it produces its
//!   [`RenderOutput`] — a MiniJinja template this crate renders
//!   against the typed [`Connection`](crate::Connection)s so a fragment can read plan-resolved
//!   values and branch on the chosen credential flavour.
//!
//! The module declares *intent and ingredients*; the planner decides *routing and
//! wiring*. Keeping routes out of the module is the whole point — only the planner,
//! seeing every module at once, can assign prefixes that don't collide (see
//! [`plan`](crate::plan) and [`RoutePlan`](crate::RoutePlan)).

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::catalog::deploy::DeployStepSpec;
use crate::model::connection::{ConnectionField, ConnectionTemplate};
use crate::model::role::ServiceSpec;
use crate::plan::hosted::{HostedKind, HostedResource};
use crate::render::{InjectedEnv, RenderFile, RenderOutput};
use crate::target::TargetId;

/// A module's stable identifier within a catalog (e.g. `"mlflow"`).
///
/// An **open set** — a string newtype, not an enum — exactly like
/// [`Role`](crate::Role): a new module drops into a catalog as *data*, with no
/// change to this crate. Conventionally lower-kebab-case to match the directory
/// names catalogs are discovered from.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ModuleId(pub String);

impl ModuleId {
    /// Construct a module id from anything string-like.
    pub fn new(s: impl Into<String>) -> Self {
        ModuleId(s.into())
    }

    /// The id as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for ModuleId {
    fn from(s: &str) -> Self {
        ModuleId(s.to_string())
    }
}

impl From<String> for ModuleId {
    fn from(s: String) -> Self {
        ModuleId(s)
    }
}

impl std::fmt::Display for ModuleId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The non-routing contributions a module makes to the assembled environment.
///
/// This deliberately **omits gateway routes and clusters**: a module declares only
/// its endpoints' [`RouteIntent`](crate::RouteIntent) (on its [`ServiceSpec`]s) and
/// lets the planner assign the actual prefixes/rewrites/listeners. Clusters are
/// likewise derived by the planner from each service's
/// [`Placement`](crate::Placement) and endpoint port — never authored here. What
/// remains is genuinely declarative module data: the named resources it needs and
/// any free-form extras.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provides {
    /// Resource kinds this module *provisions* for other modules, keyed by kind
    /// (e.g. `"relational_db"`, `"object_store"`). A consuming module declares a
    /// [`ResourceDemand`] for a kind; the planner finds the provider here, ensures it
    /// is deployed, provisions the named resource, and resolves the provider's
    /// [`ConnectionTemplate`] into a typed [`Connection`](crate::Connection) the consumer
    /// binds back (see [`ResourceDemand`] and [`ConnectionBinding`]).
    #[serde(default)]
    pub resource_kinds: BTreeMap<String, ConnectionTemplate>,
    /// Named, defaulted ports this module exposes (a knob-like surface for ports
    /// without forcing every one through [`Knob`]).
    #[serde(default)]
    pub ports: Vec<PortDecl>,
    /// Environment variables this module contributes to the materialized stack
    /// (compose-`${VAR}`-style values are preserved verbatim). The planner merges
    /// these across modules in dependency order — a later module overrides an
    /// earlier one for the same key — into the environment it renders to `.env`.
    #[serde(default)]
    pub env_vars: BTreeMap<String, String>,
    /// Free-form per-module data, for options that don't warrant a dedicated typed
    /// field. The planner namespaces each entry by the contributing module id when
    /// it surfaces them to a consumer.
    #[serde(default)]
    pub extras: BTreeMap<String, String>,
    /// Public cloud hostnames this module answers *inside the compose network*, for
    /// clients that cannot be pointed at a custom endpoint (they always call the real cloud
    /// name). When any selected module declares one, the gateway holds every such host as a
    /// network alias, terminates TLS for it with a locally minted CA, and forwards it to the
    /// declared upstream. The provider's connections then carry a
    /// [`TlsTrust`](crate::TlsTrust) so consumers can trust that CA.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub impersonated_hosts: Vec<ImpersonatedHost>,
    /// What a consumer of this provider's resources waits on before it starts, if anything
    /// (see [`ReadyGate`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_gate: Option<ReadyGate>,
    /// The variables a *client* of this module (an app, notebook, or engine) loads to reach
    /// it — keyed by env-var name. Each value is resolved per caller [`Vantage`](crate::Vantage)
    /// against the settled plan, so ports, gateway prefixes and base-path rewrites are always
    /// the ones the stack actually serves. Aggregated into
    /// [`Plan::client_env`](crate::Plan::client_env).
    ///
    /// Never put a credential here: the client environment is written unredacted and is meant
    /// to be shared. Clients authenticate separately (a gateway login, or temporary
    /// credentials vended by the catalog).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub client_env: BTreeMap<String, ClientValue>,
    /// What this module adds to the generated Python client workspace (`client/`): the
    /// packages a client needs to talk to it, and example notebooks that exercise it. Only
    /// used when the selection asks for the workspace (see
    /// [`ClientSelection`](crate::ClientSelection)).
    #[serde(default, skip_serializing_if = "PythonClient::is_empty")]
    pub python: PythonClient,
    /// Set for a **hosted** provider: one the environment uses but does not run (a managed
    /// database, a cloud object store). Its consumers bind a [`HostedConnection`] of this kind
    /// instead of [`resource_kinds`](Self::resource_kinds)' template, its services are
    /// reached directly at that connection's origin, and no deploy target renders it. See
    /// [`plan::hosted`](crate::plan::hosted).
    ///
    /// [`HostedConnection`]: crate::HostedConnection
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hosted: Option<HostedKind>,
    /// A hosted provider's own default configuration, used when the selection configures it
    /// with none (else its kind's [default](HostedKind::default_resource)): `neon-storage`'s
    /// Neon endpoint and keys, say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hosted_default: Option<HostedResource>,
    /// Set for a service module that can run as a function (a Neon Function): the slug it is
    /// deployed under (`[a-z0-9]{1,20}`, e.g. `unitycatalog`). A selection hosts it with a
    /// [`HostedConnection::Function`](crate::HostedConnection::Function) entry, and the
    /// environment then reaches it at the function's URL instead of running it (see
    /// [`plan::hosted`](crate::plan::hosted)).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub function: Option<String>,
    /// For a module that can run as a function: how its function authenticates its callers,
    /// when its own deployment (the [`function_env`](Self::function_env) trestle renders) does.
    /// A function's URL is reachable from the internet, so a module that leaves it `None` runs
    /// as a function only from a release, whose manifest says how its function does
    /// ([`DistributionFunction::callers`](crate::distribution::DistributionFunction::callers)).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub function_callers: Option<crate::distribution::Callers>,
    /// Set for a service module that can run as a Databricks App: how (see
    /// [`AppSpec`](crate::catalog::app::AppSpec)). A selection hosts it with a
    /// [`HostedConnection::App`](crate::HostedConnection::App) entry, and the environment's
    /// asset bundle deploys it to the workspace (see [`plan::hosted`](crate::plan::hosted)).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<crate::catalog::app::AppSpec>,
    /// For a module that can run as a function: the environment it is deployed with (e.g. its
    /// configuration document), the same configuration its container renders, so both
    /// placements behave alike. Listed in the function's deployment step and in
    /// [`NeonRequirements`](crate::NeonRequirements); never a secret.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub function_env: BTreeMap<String, String>,
    /// For a module that can run as a function: the secret variables the deployment must set
    /// (a key-encryption key, say). Only their names are known here; trestle never writes the
    /// values.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub function_secrets: Vec<String>,
    /// The secret variables this module's containers read from the process that starts the
    /// stack (a provider key, a key-encryption passphrase). Only their names are known here:
    /// the fragment passes each through by name, so no value is ever rendered, and whoever
    /// launches the stack (the runtime's secret providers, or the user's shell) supplies them.
    /// [`Module::secrets_in`] narrows the list by knobs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secrets: Vec<DeclaredSecret>,
    /// The [`secrets`](Self::secrets) this module's containers read over SDS from the
    /// environment's secret server rather than from their environment: each by the name the
    /// service asks for, and the launch variable that holds it. The planner gives the module a
    /// socket at `/run/trestle-sds/sds.sock` (also in `TRESTLE_SDS_SOCKET`) and the secret
    /// server a listener serving it these names; each variable then reaches the secret server
    /// alone, so the module's fragment must not pass it through. [`Module::sds_secrets_in`]
    /// narrows the list by knobs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sds_secrets: Vec<SdsSecret>,
    /// The keys this module seals data under through the secret server's key service, by
    /// name (e.g. `"server-kek"`). The module never holds a key: it asks the server to wrap and
    /// unwrap its data keys (`olai.keys.v1`, `olai_key_service::KeyServiceProvider`) on the
    /// same socket as its [SDS secrets](Self::sds_secrets), at `/run/trestle-sds/sds.sock` (also
    /// in `TRESTLE_SDS_SOCKET`), and finds each key's name in `TRESTLE_KEY_<KEY>` (the name in
    /// upper snake case). The planner gives the secret server a listener listing them, each
    /// keyring held by a variable it derives (`TRESTLE_KEYRING_<MODULE>__<KEY>`) and declares on
    /// the secret server alone; `trestle key` mints and rotates the keyrings.
    /// [`Module::keys_in`] narrows the list by knobs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<String>,
    /// For a key of [`keys`](Self::keys) whose module sealed its data under a key it held
    /// itself before (a key-encryption key in a launch variable), where that key comes from:
    /// when an environment has no keyring for the key yet, its first version is imported from
    /// that variable, under the alias the old key had, so what it sealed still opens. Keyed by
    /// the key's name. `trestle up` imports it once; after that the keyring is all there is.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub key_imports: BTreeMap<String, KeyImport>,
    /// For a module hosted as a function: the resource kinds it demands as a container
    /// (`relational_db`, …), which the function finds where it is deployed (its branch's
    /// Postgres) rather than in the stack. The planner sets it on the
    /// [function-hosted](crate::plan) wrapper, and the environment graph draws each as a uses
    /// edge to the stack's provider of that kind on the same cloud; nothing is provisioned for
    /// them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub function_uses: Vec<String>,
    /// The API this module serves its consumers, when other implementations serve the same one
    /// (e.g. `unity-catalog` for every Unity Catalog server). Consumers that integrate with
    /// such a server look it up by this API ([`StackFacts::serves`]), never by module id, so
    /// any implementation fills in. Implementations of one API are alternatives: at most one
    /// is in an environment, and they keep the same service name, port and paths, so a
    /// consumer's addresses don't depend on which one runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<String>,
    /// The [APIs](Provides::api) this module needs some implementation of, whichever one
    /// (e.g. `unity-catalog` for a consumer that only speaks Unity Catalog's REST API). The
    /// planner uses the implementation already in the environment, else pulls one in (the
    /// preferred or default provider of its role), and starts it before this module, as a
    /// [`requires`](Module::requires) would. The environment graph draws each as a uses edge.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires_apis: Vec<String>,
    /// For a [platform-feature](crate::PlatformFeature) provider (the `auth`, `policy` or
    /// `tracing` role): the protocols it serves its integrators, and on which endpoint. A module
    /// integrates with it over the first protocol both speak (see [`integrations`](Self::integrations)).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub protocols: Vec<crate::ProtocolOffer>,
    /// The [platform features](crate::PlatformFeature) this module can integrate with, and
    /// over which protocols. Each is on by default whenever the selection turns its feature on
    /// and the provider serves one of the protocols; the selection may opt the module out (see
    /// [`Selection::integrations`](crate::Selection::integrations)). The module's templates read
    /// the active ones as `integrations.<feature>` (see [`RenderCtx::integrations`]).
    /// [`Module::integrations_in`] narrows the list by knobs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub integrations: Vec<crate::IntegrationSpec>,
    /// The helper containers this module's fragment may run beside its services (an init job,
    /// a sidecar). They get no routes and fold into the module's node, so only this list lets
    /// an export name every container the stack runs. Whether one runs can depend on knobs or
    /// on the rest of the stack.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub helpers: Vec<HelperService>,
    /// What an operator does to deploy this module beyond what the deploy target runs (create a
    /// hosted resource, review generated accounts), collected with every other module's steps
    /// into the environment's README in deployment order. See [`catalog::deploy`].
    ///
    /// [`catalog::deploy`]: crate::catalog::deploy
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deploy: Vec<DeployStepSpec>,
}

/// Where the first version of a module's key comes from, for data the module sealed before it
/// sealed through the key service (see [`Provides::key_imports`]): names only, never a value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyImport {
    /// The variable that held the key, e.g. `"EXAMPLE_SERVER_KEK"` (32 bytes, base64).
    pub from: String,
    /// The id the module sealed under with it, kept as an alias of version 1 (e.g. `"kek-1"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
}

impl KeyImport {
    /// The key held by the variable `from`, which sealed under the id `alias`.
    pub fn new(from: impl Into<String>, alias: impl Into<String>) -> Self {
        Self {
            from: from.into(),
            alias: Some(alias.into()),
        }
    }
}

/// A secret a module's containers read over SDS (see [`Provides::sds_secrets`]): names only,
/// never a value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SdsSecret {
    /// The name the service asks the secret server for, e.g. `"server-kek"`.
    pub name: String,
    /// The launch variable that holds the value, e.g. `"EXAMPLE_SERVER_KEK"`: one of the
    /// module's [`secrets`](Provides::secrets).
    pub env: String,
}

impl SdsSecret {
    /// The secret `name`, held by the launch variable `env`.
    pub fn new(name: impl Into<String>, env: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            env: env.into(),
        }
    }
}

/// A secret variable a module's containers read at launch (see [`Provides::secrets`]): its
/// name and how to come by it, never its value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeclaredSecret {
    /// The variable's name, e.g. `"EXAMPLE_API_KEY"`.
    pub name: String,
    /// Whether the stack fails to start without it. An optional secret enables a feature (a
    /// provider's models, say) and is skipped when unset.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub required: bool,
    /// Whether its value is any random string the launcher may generate once and keep (a
    /// key-encryption passphrase), rather than one only the user has (an API key). Changing a
    /// minted value later can make data sealed under the old one unreadable.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub minted: bool,
    /// What it is and where to get it, for a UI or an error message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
}

impl DeclaredSecret {
    /// An optional secret named `name`.
    pub fn optional(name: impl Into<String>, help: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            required: false,
            minted: false,
            help: Some(help.into()),
        }
    }

    /// A required secret named `name`.
    pub fn required(name: impl Into<String>, help: impl Into<String>) -> Self {
        Self {
            required: true,
            ..Self::optional(name, help)
        }
    }

    /// This secret, marked minted (see [`minted`](Self::minted)).
    pub fn minted(mut self) -> Self {
        self.minted = true;
        self
    }
}

/// A container a module's fragment runs to support its services (see [`Provides::helpers`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelperService {
    /// The compose service name.
    pub name: String,
    /// What it does for the module.
    pub kind: HelperKind,
}

impl HelperService {
    /// A one-shot job that runs to completion before (or as) the module starts.
    pub fn init(name: &str) -> Self {
        HelperService {
            name: name.into(),
            kind: HelperKind::Init,
        }
    }

    /// A long-running container serving the module alongside its main service.
    pub fn sidecar(name: &str) -> Self {
        HelperService {
            name: name.into(),
            kind: HelperKind::Sidecar,
        }
    }
}

/// Why [`Module::check_knobs`] rejected a resolved knob set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KnobRejection {
    /// The knob at fault.
    pub key: String,
    /// What is wrong with its value, phrased to follow the knob name.
    pub reason: String,
}

impl KnobRejection {
    /// A rejection of knob `key` because `reason`.
    pub fn new(key: &str, reason: impl Into<String>) -> Self {
        KnobRejection {
            key: key.into(),
            reason: reason.into(),
        }
    }
}

/// The kind of a [`HelperService`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HelperKind {
    /// Runs once and exits (bucket creation, migrations, cert minting, seeding).
    Init,
    /// Keeps running next to the main service.
    Sidecar,
}

/// A module's contribution to the Python client workspace (see [`Provides::python`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PythonClient {
    /// PEP 508 requirements (e.g. `"mlflow>=3"`), merged into the workspace's
    /// `pyproject.toml` across modules.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependencies: Vec<String>,
    /// Example notebooks, emitted only when the selection asks for examples.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notebooks: Vec<ClientNotebook>,
    /// Whether the module needs the workspace itself (e.g. it serves `client/` from a
    /// container), so selecting it generates the workspace even when the selection's
    /// [`client`](crate::Selection::client) section leaves it off.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub requires_workspace: bool,
}

impl PythonClient {
    /// Whether the module contributes nothing.
    pub fn is_empty(&self) -> bool {
        self.dependencies.is_empty() && self.notebooks.is_empty() && !self.requires_workspace
    }
}

/// One example notebook a module ships (see [`PythonClient::notebooks`]): a static
/// [marimo](https://marimo.io) notebook that reads its endpoints from the client environment at
/// runtime, so it needs no templating and stays valid across re-renders.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientNotebook {
    /// The file name under `client/notebooks/` (e.g. `mlflow_quickstart.py`).
    pub file: String,
    /// A one-line description, listed in the workspace README.
    pub title: String,
    /// The notebook source.
    pub contents: String,
}

/// One value a module contributes to the client environment (see [`Provides::client_env`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum ClientValue {
    /// A fixed value, identical from every vantage.
    Literal {
        /// The value.
        value: String,
    },
    /// The address of one of this module's endpoints (or, with [`module`](Self::Endpoint::module),
    /// another graph module's), as seen from the client's vantage — through the gateway when
    /// the endpoint is routed (see [`ServiceRef::address`](crate::ServiceRef::address)).
    Endpoint {
        /// The module whose service hosts the endpoint; `None` is the declaring module. Naming
        /// another module only makes sense for a value contributed while that module is in the
        /// stack (see [`Module::client_env_in`]).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        module: Option<ModuleId>,
        /// The service hosting the endpoint.
        service: String,
        /// The endpoint id on that service.
        endpoint: String,
        /// Which part of the resolved URL to emit.
        #[serde(default)]
        part: UrlPart,
        /// A literal prepended to the emitted part (e.g. a `uc:` registry-URI scheme).
        #[serde(default, skip_serializing_if = "String::is_empty")]
        prefix: String,
    },
    /// The gateway's shared-listener origin (`scheme://host:port`) from the client's vantage.
    GatewayOrigin,
}

impl ClientValue {
    /// A [`Literal`](ClientValue::Literal) value.
    pub fn literal(value: impl Into<String>) -> Self {
        ClientValue::Literal {
            value: value.into(),
        }
    }

    /// An [`Endpoint`](ClientValue::Endpoint) value emitting `part` of the resolved URL.
    pub fn endpoint(
        service: impl Into<String>,
        endpoint: impl Into<String>,
        part: UrlPart,
    ) -> Self {
        ClientValue::Endpoint {
            module: None,
            service: service.into(),
            endpoint: endpoint.into(),
            part,
            prefix: String::new(),
        }
    }

    /// An [`Endpoint`](ClientValue::Endpoint) value on another module's service.
    pub fn module_endpoint(
        module: impl Into<ModuleId>,
        service: impl Into<String>,
        endpoint: impl Into<String>,
        part: UrlPart,
    ) -> Self {
        ClientValue::Endpoint {
            module: Some(module.into()),
            service: service.into(),
            endpoint: endpoint.into(),
            part,
            prefix: String::new(),
        }
    }

    /// This value with `prefix` prepended to an [`Endpoint`](ClientValue::Endpoint)'s output
    /// (other variants are returned unchanged).
    pub fn with_prefix(mut self, value: impl Into<String>) -> Self {
        if let ClientValue::Endpoint { prefix, .. } = &mut self {
            *prefix = value.into();
        }
        self
    }
}

/// Which part of a resolved endpoint URL a [`ClientValue::Endpoint`] emits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UrlPart {
    /// The whole URL (`http://localhost:9080/api/2.1/unity-catalog`).
    #[default]
    Full,
    /// Only `scheme://host:port`, for clients that append their own API path.
    Origin,
    /// Only the path (`/api/v1/lineage`), paired with an [`Origin`](UrlPart::Origin) value.
    Path,
    /// Only `host:port`, for clients whose drivers take their own scheme (e.g. `bolt://`).
    Authority,
}

/// One public hostname a module answers in-network (see
/// [`Provides::impersonated_hosts`]).
///
/// [`host`](Self::host) may contain the `{name}` placeholder, expanded once per resource the
/// module provisions (e.g. a virtual-hosted bucket name, `{name}.s3.amazonaws.com`): compose
/// DNS has no wildcard aliases, so each name needs its own entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImpersonatedHost {
    /// The hostname to answer, optionally templated on `{name}`.
    pub host: String,
    /// The compose service requests for this host are forwarded to.
    pub service: String,
    /// The upstream port on [`service`](Self::service) (plain HTTP).
    pub port: u16,
    /// Headers the gateway sets on every response for this host, where the real service
    /// sends one its emulator doesn't (S3 names a bucket's region on every response).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub response_headers: BTreeMap<String, String>,
}

/// A named, defaulted port a module exposes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortDecl {
    /// The port's logical name (e.g. `"http"`, `"s3"`).
    pub name: String,
    /// The default port number.
    pub default: u16,
    /// Whether this port is only reachable inside the compose network (never
    /// host-published).
    #[serde(default)]
    pub internal_only: bool,
}

/// A resource a module needs: a `(role, name)` the planner must ensure exists, plus how
/// to bind the resolved [`Connection`](crate::Connection) back into this module's env.
///
/// [`resource`](ResourceDemand::resource) names an abstract *role* (e.g.
/// `"object_store"`), not a specific implementation — the planner chooses which
/// registered provider satisfies it (by [`provider`](ResourceDemand::provider) pin,
/// `PlanCtx` preference, uniqueness, or catalog default), deploys it if absent,
/// provisions the named resource, resolves the provider's
/// [`ConnectionTemplate`], and binds each
/// [`ConnectionBinding`] field into this module's environment. Naming the role (not the
/// implementation) is what lets one consumer run on, say, RustFS in one environment and
/// Azurite in another.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceDemand {
    /// The resource *role* needed (e.g. `"object_store"`, `"relational_db"`) — matched
    /// against providers' [`Provides::resource_kinds`].
    pub resource: String,
    /// The concrete resource name to provision (e.g. `"unitycatalog"`, `"unity"`).
    pub name: String,
    /// Pin a specific provider module for this demand, overriding preference/default.
    /// For a consumer that truly needs one backend; normally `None` and the planner chooses.
    /// An environment still has one provider per role, so a pin that disagrees with the
    /// role's other provider is a
    /// [`ConflictingRoleProviders`](crate::PlanError::ConflictingRoleProviders) error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ModuleId>,
    /// How the resolved connection's typed fields map into the demanding module's env so
    /// it can discover the resource at run time.
    #[serde(default)]
    pub bind: ConnectionBinding,
}

/// An environment-level resource to provision that **no module consumes**: an extra database
/// or object-store bucket the operator wants created for a process running *outside* the stack
/// (e.g. a host tool querying it through the gateway), independent of any module's
/// [`needs`](Module::needs).
///
/// Like a [`ResourceDemand`], it names an abstract *role* (e.g. `"object_store"`,
/// `"relational_db"`) — the planner chooses the satisfying provider (by [`provider`] pin,
/// `PlanCtx` preference, uniqueness, or catalog default), pulls it into the graph if no module
/// already demands that role, and folds the name into the provider's provisioning set so its
/// existing init job creates it (the name reaches the provider's render as
/// [`RenderCtx::objects`]).
///
/// Unlike a [`ResourceDemand`] there is **no** [`ConnectionBinding`]: with no consuming module
/// there is nowhere to inject the resolved connection, so an extra resource only *provisions*
/// — it never binds. Reaching it is the operator's job (a bucket through the gateway's dedicated
/// listener, a database directly at the store's host port).
///
/// [`provider`]: ExtraResource::provider
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtraResource {
    /// The resource *role* to provision (e.g. `"object_store"`, `"relational_db"`) — matched
    /// against providers' [`Provides::resource_kinds`].
    pub resource: String,
    /// The concrete resource name to provision (e.g. `"analytics"`, `"exports"`).
    pub name: String,
    /// Pin a specific provider module, overriding preference/default. `None` lets the planner
    /// choose, exactly like [`ResourceDemand::provider`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ModuleId>,
}

/// How a demand maps the resolved [`Connection`](crate::Connection)'s typed fields into
/// the consuming module's [`InjectedEnv`].
///
/// Each `(field, key)` pair binds one [`ConnectionField`] to the env-var `key` the
/// consumer's fragment/files read as `${KEY}` (e.g. `(ConnectionField::Url,
/// "UC_DATABASE_URL")`). A field the chosen provider's connection variant does not carry
/// is a [`PlanError::UnboundConnectionField`](crate::PlanError::UnboundConnectionField).
/// The default (empty) binding injects nothing — the demand still provisions the resource.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ConnectionBinding {
    /// The `(typed field, env-var name)` pairs to bind, in declaration order.
    pub bind: Vec<(ConnectionField, String)>,
}

/// The kind of value a [`Knob`] holds — the bridge to a generated config UI.
///
/// Each variant maps 1:1 to a JSON Schema primitive, so a catalog can emit a schema
/// for a module's knobs and a UI can render the right control. (Schema emission is a
/// later phase; the variants are defined now so knobs are typed from the start.)
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum KnobKind {
    /// A free-text string.
    String,
    /// A boolean toggle.
    Bool,
    /// A choice from a fixed set of string options.
    Enum {
        /// The allowed values.
        options: Vec<String>,
    },
    /// An integer, optionally bounded.
    Integer {
        /// Inclusive minimum, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min: Option<i64>,
        /// Inclusive maximum, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max: Option<i64>,
    },
    /// A TCP port (an integer constrained to `1..=65535`, rendered as a port
    /// control by a UI).
    Port,
}

/// One user-tunable configuration value a module exposes.
///
/// A knob's [`key`](Knob::key) is the public identifier used in `env.toml`,
/// `--set module.key=value`, and templates as `{{ knobs.key }}`. Prefer
/// `snake_case` (e.g. `"auth"`, `"image"`, `"serve_ui"`). [`aliases`](Knob::aliases)
/// accept older spellings (e.g. legacy `SCREAMING_SNAKE_CASE` env-var names) when
/// resolving overrides so existing manifests keep working.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Knob {
    /// The public knob identifier (e.g. `"auth"`, `"image"`).
    pub key: String,
    /// A short human-readable title for a UI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The kind/shape of the value.
    pub kind: KnobKind,
    /// The default value (as a string; coerced per [`kind`](Knob::kind) by a
    /// consumer). Used when the user does not override the knob.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    /// Whether the user must supply a value (no usable default).
    #[serde(default)]
    pub required: bool,
    /// Optional longer help text for a UI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
    /// Alternate override keys accepted when resolving a selection (legacy names).
    /// The canonical [`key`](Knob::key) always wins if both are present.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    /// A tuning knob with a safe default (container images, log levels, …). UIs hide it
    /// unless the user opts into advanced configuration, so a quick-start flow only asks
    /// the knobs that shape the environment.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub advanced: bool,
}

/// How a module produces its [`RenderOutput`]: a MiniJinja template the crate renders
/// against the typed [`RenderCtx`].
///
/// The fragment is rendered in-crate with MiniJinja against the injected `env`, the module's
/// typed `connections`, the resolved `dependencies`, and the provisioned `objects` — so it
/// can read plan-resolved values (`{{ env.DATA_ROOT }}`, `{{ connections.object_store.0.uri }}`)
/// and branch on a resolved [`Connection`](crate::Connection) (e.g. emit S3 keys vs an Azure
/// connection string for whichever object-store backend the planner chose). Plan-time values
/// are rendered *concrete*; any literal compose `${VAR}` left in the source passes through
/// untouched (MiniJinja interprets only `{{ }}`/`{% %}`), so a fragment can still defer a value
/// to a container's own runtime env where that is genuinely a container contract.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderSpec {
    /// The fragment's MiniJinja template source.
    #[serde(default)]
    pub fragment: String,
    /// MiniJinja template sources for files to write and mount.
    #[serde(default)]
    pub files: Vec<RenderFile>,
}

impl RenderSpec {
    /// This spec as a module's only rendering — for the Docker Compose target. The shape
    /// [`DataModule::renders`] takes.
    pub fn for_compose(self) -> BTreeMap<TargetId, RenderSpec> {
        BTreeMap::from([(TargetId::compose(), self)])
    }

    /// Produce the [`RenderOutput`] for this spec given the planner's render context.
    ///
    /// The source is rendered with MiniJinja against the full [`RenderCtx`] — so a fragment
    /// can branch on a demand's typed [`Connection`](crate::Connection)
    /// (e.g. `{% if c.credential.flavour == "s3" %}`) and read plan-resolved values directly.
    ///
    /// Returns [`TemplateError`] when the template fails to compile or render — e.g. a
    /// malformed fragment, or a reference to a field absent from the context (a module
    /// authored as an on-disk `module.yaml` is external input, so this is a recoverable
    /// error the planner surfaces, not a panic).
    ///
    /// A file whose contents render to nothing but whitespace is dropped, so a template can
    /// make a file conditional (`{% if tls %}…{% endif %}`) without leaving an empty file
    /// and an unused `configs:` declaration behind.
    pub fn render(&self, ctx: &RenderCtx<'_>) -> Result<RenderOutput, TemplateError> {
        let RenderSpec { fragment, files } = self;
        let mut env = minijinja::Environment::new();
        // Rendered files are text files: keep the template's final newline (MiniJinja strips
        // it by default), so appending to e.g. an operator-owned `users.yml` stays valid.
        env.set_keep_trailing_newline(true);
        let mut rendered = Vec::with_capacity(files.len());
        for f in files {
            let contents = render_template(&mut env, &f.contents, ctx)?;
            if contents.trim().is_empty() {
                continue;
            }
            rendered.push((f, contents));
        }
        Ok(RenderOutput {
            fragment: render_template(&mut env, fragment, ctx)?,
            files: rendered
                .into_iter()
                .map(|(f, contents)| {
                    Ok(RenderFile {
                        path: render_template(&mut env, &f.path, ctx)?,
                        contents,
                        alias: f
                            .alias
                            .as_deref()
                            .map(|a| render_template(&mut env, a, ctx))
                            .transpose()?,
                        sensitive: f.sensitive,
                        secret_alias: f
                            .secret_alias
                            .as_deref()
                            .map(|a| render_template(&mut env, a, ctx))
                            .transpose()?,
                        at_root: f.at_root,
                        preserve: f.preserve,
                        moved_from: f.moved_from.clone(),
                    })
                })
                .collect::<Result<_, TemplateError>>()?,
        })
    }
}

/// A [`RenderSpec`] template failed to compile or render.
///
/// Carries the templating engine's message. Surfaced (not panicked) because a module can
/// be authored as an external on-disk `module.yaml`, so a bad template is recoverable
/// input, not an internal invariant violation.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("rendering module template failed: {0}")]
pub struct TemplateError(pub String);

/// How far a dependency must get before a service that waits on it may start.
///
/// Target-neutral: Compose renders a gate as `depends_on: {<service>: {condition:
/// service_<readiness>}}` (each serde value is the Compose condition's suffix, so a Compose
/// template writes `condition: service_{{ dep.readiness }}`); another target maps it onto its
/// own ordering primitive (an init container, a readiness probe, a hook).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Readiness {
    /// The dependency has started (the weakest gate).
    Started,
    /// The dependency reports healthy (its health check passes).
    Healthy,
    /// The dependency ran to a successful exit (a one-shot init job).
    CompletedSuccessfully,
}

/// A readiness gate: a service to wait for and how far it must get ([`Readiness`]).
///
/// A resource provider declares one on [`Provides::ready_gate`] — the service its consumers
/// should wait on (e.g. Postgres' `db` being healthy, or RustFS' one-shot bucket init having
/// completed). For each of a consumer's demands the planner copies the *chosen* provider's gate
/// into [`RenderCtx::dependencies`], so a template renders its whole startup-ordering block by
/// iterating them (`{% for dep in dependencies %}{{ dep.service }}: …`) and never hard-codes
/// which backend it waits on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadyGate {
    /// The service to wait for (e.g. `"db"`, `"rustfs-init"`).
    pub service: String,
    /// How far it must get.
    pub readiness: Readiness,
}

/// The context a module's render reads: the planner-decided [`InjectedEnv`], the module's
/// resolved [`knobs`](ResolvedKnobs), the typed [`Connection`](crate::Connection)s for the
/// module's demands (grouped by role), and the resolved [`ReadyGate`]s it waits on before
/// starting.
///
/// A [`RenderSpec`] render gets the whole context as MiniJinja globals:
/// `env` (planner injections such as `DATA_ROOT` / `BASE_PATH`), `knobs` (user-tunable
/// config — e.g. `{{ knobs.image }}`, `{{ knobs.auth }}`), `connections` (a
/// `{role: [connection, …]}` map a template can branch on — e.g.
/// `{% set obj = connections.object_store.0 %}{% if obj.credential.flavour == "s3" %}`),
/// `dependencies` (the `[{service, readiness}, …]` list a template iterates to write its
/// startup-ordering block — see [`ReadyGate`]), and `objects` (the resource *names* this module's
/// own role provisions, for a provider's init block to iterate).
#[derive(Clone, Debug, Serialize)]
pub struct RenderCtx<'a> {
    /// The planner-decided environment-variable substitutions (`DATA_ROOT`, `BASE_PATH`,
    /// bound connection coordinates). Not the module's config knobs — those live in
    /// [`knobs`](Self::knobs).
    pub env: &'a InjectedEnv,
    /// The module's resolved config knobs (`{{ knobs.image }}`, `{{ knobs.auth }}`, …).
    pub knobs: &'a ResolvedKnobs,
    /// The typed connections resolved for the module's demands, keyed by resource role.
    /// More than one connection per role is possible (a module with two same-role demands).
    /// For a *provider* module, this also carries its own role's connection (resolved for
    /// each name it provisions) so its fragment can read e.g.
    /// `connections.object_store.0.credential.connection_string` instead of a `${VAR}`.
    pub connections: BTreeMap<String, Vec<crate::model::connection::Connection>>,
    /// The resolved readiness gates the module waits on before starting, in dependency
    /// (demand) order. Empty for a module with no demands that gate startup.
    #[serde(default)]
    pub dependencies: Vec<ReadyGate>,
    /// The resource *names* this module provisions for its own provided role (e.g. the
    /// buckets/containers an object-store provider must create), deduplicated in dependency
    /// order. A provider's init block iterates these (`{% for o in objects %}`) instead of
    /// the planner splicing pre-formatted shell lines through a `${VAR}` placeholder. Empty
    /// for a non-provider module.
    #[serde(default)]
    pub objects: Vec<String>,
    /// The gateway's `host:container` port mappings to publish, populated only for the
    /// gateway module: the shared listener plus one entry per dedicated listener the planner
    /// allocated (e.g. an object store's). The gateway fragment iterates these to render its
    /// compose `ports:` — so dedicated listeners are reachable from the host without the
    /// fragment hard-coding a port list. Empty for every non-gateway module.
    #[serde(default)]
    pub published_ports: Vec<PortMapping>,
    /// The in-container port of the gateway's admin endpoint, populated only for the gateway
    /// module. Its health check probes it, whether or not the port is published.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admin_port: Option<u16>,
    /// The gateway's TLS material, populated only for the gateway module and only when some
    /// module declares [`impersonated_hosts`](Provides::impersonated_hosts) or forward-auth
    /// serves the shared listener over HTTPS. The gateway fragment reads it to add network
    /// aliases and to mint a certificate covering its hostnames.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls: Option<GatewayTls>,
    /// The cross-environment network the gateway joins, populated only for the gateway module
    /// and only when [`PlanCtx::mesh_network`](crate::PlanCtx::mesh_network) is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mesh: Option<MeshNetwork>,
    /// Every in-network name the gateway answers by (gateway module only), sorted: the
    /// [`tls`](Self::tls) hostnames, plus `<endpoint>.<label>.localhost` when an
    /// [S3-compatible](Module::s3_compatible_in) store is reached through it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    /// The variables the gateway's upstreams still read, populated only for the gateway
    /// module and only when the plan was made without them (a function's URL): its
    /// `envoy.yaml` names them, so the fragment refuses to start until a render resolves them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved_upstreams: Vec<String>,
    /// The egress gateway's routes, listeners and secret-server sockets, populated only for
    /// the egress module (see [`plan::egress`](crate::plan::egress)).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress: Option<crate::plan::EgressConfig>,
    /// The egress routes this module may call, in listener order (see
    /// [`ConsumedEgressRoute`](crate::plan::ConsumedEgressRoute)): a consumer configures itself
    /// from them, e.g. `{% for r in egress_routes if r.mcp %}`. Empty for a module that calls
    /// no route.
    #[serde(default)]
    pub egress_routes: Vec<crate::plan::ConsumedEgressRoute>,
    /// The module's active [platform-feature](crate::PlatformFeature) integrations, by
    /// feature: a fragment exports traces with
    /// `{% if integrations.observability %}{{ integrations.observability.endpoint }}{% endif %}`.
    #[serde(default)]
    pub integrations: BTreeMap<crate::PlatformFeature, crate::ActiveIntegration>,
    /// The stack-wide facts (see [`StackFacts`]), as the `stack` global: a fragment branches on
    /// an optional partner with `{% if "unity-catalog-oss" in stack.modules %}`.
    pub stack: StackFacts,
}

/// What the gateway's render needs to serve hostnames over TLS (see [`RenderCtx::tls`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayTls {
    /// The gateway's extra network aliases, sorted and deduplicated: every emulated public
    /// hostname, plus the secure in-network alias under forward-auth.
    pub hosts: Vec<String>,
    /// The certificate's subject alternative names, sorted and deduplicated: every emulated
    /// public hostname, plus the host-side `*.localhost` name under forward-auth.
    #[serde(default)]
    pub cert_hosts: Vec<String>,
    /// Where the minted CA material lives and how consumers mount it.
    pub trust: crate::model::connection::TlsTrust,
    /// The compose one-shot service that mints the CA material. The gateway waits for it,
    /// and so does every consumer of an emulated provider.
    pub mint_service: String,
}

/// The cross-environment network the gateway joins (see [`RenderCtx::mesh`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeshNetwork {
    /// The network's name, shared by every environment on it (the compose `name:`).
    pub name: String,
    /// The gateway's alias on it: how other environments address this one (`<env>.mesh`).
    pub alias: String,
}

/// A `host:container` port mapping a module publishes: the gateway, for its listeners, or,
/// without a gateway, a module for its own surface endpoints. Serialized as `{host, container}` so a template renders `"{{ p.host }}:{{ p.container }}"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortMapping {
    /// The host-published port (compose `ports:` left side).
    pub host: u16,
    /// The in-container port the listener binds (compose `ports:` right side).
    pub container: u16,
}

impl<'a> RenderCtx<'a> {
    /// A context carrying an [`InjectedEnv`] and [`ResolvedKnobs`], with empty connections /
    /// dependencies / objects — handy for unit tests.
    pub fn from_env_and_knobs(env: &'a InjectedEnv, knobs: &'a ResolvedKnobs) -> Self {
        RenderCtx {
            env,
            knobs,
            connections: BTreeMap::new(),
            dependencies: Vec::new(),
            objects: Vec::new(),
            published_ports: Vec::new(),
            admin_port: None,
            tls: None,
            mesh: None,
            aliases: Vec::new(),
            unresolved_upstreams: Vec::new(),
            egress: None,
            egress_routes: Vec::new(),
            integrations: BTreeMap::new(),
            stack: StackFacts::default(),
        }
    }

    /// A context carrying just an [`InjectedEnv`] and empty knobs — the shape a module with
    /// no resource demands or knobs renders against in tests.
    pub fn from_env(env: &'a InjectedEnv) -> Self {
        Self::from_env_and_knobs(env, ResolvedKnobs::empty_ref())
    }
}

/// Render one MiniJinja template string against the [`RenderCtx`], reusing `env`.
///
/// Pure and in-memory (no `loader`, no filesystem). A compile or render failure (malformed
/// source, or a reference to a field absent from `ctx`) is returned as a [`TemplateError`]
/// rather than panicking — a `Template` can come from an external on-disk manifest.
/// `render_named_str` compiles and renders in one call, so no template name is registered.
fn render_template(
    env: &mut minijinja::Environment<'_>,
    source: &str,
    ctx: &RenderCtx<'_>,
) -> Result<String, TemplateError> {
    env.render_named_str("fragment", source, ctx)
        .map_err(|e| TemplateError(e.to_string()))
}

/// How a connection to something outside the environment is authenticated, as the
/// environment graph labels it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeAuth {
    /// The service's own client and configuration (an SDK with a CLI profile, a metadata
    /// service, or a credential the platform injects where the caller runs).
    Native,
    /// A credential in the service's environment (a token, a password in a DSN).
    Token,
    /// A credential the egress gateway injects; the service holds none.
    Injected,
}

impl EdgeAuth {
    /// The label the graph shows (`native`, `token`, `injected`).
    pub fn as_str(self) -> &'static str {
        match self {
            EdgeAuth::Native => "native",
            EdgeAuth::Token => "token",
            EdgeAuth::Injected => "injected",
        }
    }
}

impl std::fmt::Display for EdgeAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A service in a cloud, outside the environment, that a module calls directly (see
/// [`Module::calls_outside_in`]): e.g. a cloud's AI gateway an agent platform gets its models
/// from. Nothing in the plan provisions or runs it; the environment graph draws it in its
/// cloud's group, with a uses edge from each caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutsideService {
    /// The cloud that holds it (e.g. [`NEON_CLOUD`](crate::NEON_CLOUD)).
    pub cloud: String,
    /// Its id within the cloud (e.g. `"ai-gateway"`). Callers naming the same cloud and id
    /// share one node.
    pub service: String,
    /// The function it fills, as a role (e.g. `"ai_gateway"`).
    pub role: String,
    /// Its human-readable name (e.g. `"AI Gateway"`).
    pub display_name: String,
    /// One-line summary, for a tooltip.
    pub summary: String,
    /// How the caller speaks to it (e.g. `"HTTP"`).
    pub protocol: String,
    /// How the caller authenticates.
    pub auth: EdgeAuth,
}

/// Stack-wide facts a module's topology may depend on beyond its own knobs, settled by the
/// planner before any module's services are computed (see [`Module::services_in`] and
/// [`Module::client_env_in`]).
///
/// The same facts reach every fragment, as render-only variables (e.g. `GATEWAY_AUTH`) and as
/// the `stack` global (`{% if "mlflow" in stack.modules %}`), so a module's services and
/// its rendered compose can't disagree.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct StackFacts {
    /// The deploy target the stack is planned for (see [`PlanCtx::target`](crate::PlanCtx)):
    /// a module whose wiring differs by target branches on it (`stack.target`).
    pub target: TargetId,
    /// Who the deployment guide is written for (see [`PlanCtx::instructions`](crate::PlanCtx)):
    /// a step template that offers a trestle command reads `stack.instructions`.
    pub instructions: crate::Instructions,
    /// Whether the gateway authenticates the requests it fronts (its forward-auth knob is on
    /// and an auth provider is wired).
    pub gateway_auth: bool,
    /// Every module in the resolved graph (auto-provisioned providers included). A module
    /// integrates with an optional partner by checking it here rather than requiring it.
    pub modules: BTreeSet<ModuleId>,
    /// The resource roles a hosted provider serves (e.g. `"object_store"` for a cloud
    /// bucket): consumers reach those at a public origin, not on the stack's network.
    pub hosted_roles: BTreeSet<String>,
    /// The modules hosted as functions, by id: none of them runs in the stack, and each is
    /// reached at its function's URL (see [`plan::site_hosted`](crate::plan)).
    pub functions: BTreeMap<String, HostedFunction>,
    /// The module serving each API in the stack, by API (see [`Provides::api`]). A template
    /// reads it as `stack.apis["unity-catalog-oss"]`.
    pub apis: BTreeMap<String, ModuleId>,
    /// The provider of each [platform feature](crate::PlatformFeature) the selection turns on.
    /// A template reads it as `stack.platform.observability`.
    pub platform: BTreeMap<crate::PlatformFeature, ModuleId>,
    /// How the [`functions`](Self::functions) are deployed when the plan has a release
    /// manifest: from the deploy repository the bundle carries (see
    /// [`neon_deploy`](crate::neon_deploy)). `None` leaves each function's own deploy step.
    pub neon_deploy: Option<crate::NeonDeploy>,
    /// The modules hosted as Databricks Apps, by id: none of them runs in the stack, and the
    /// environment's asset bundle deploys each to its workspace (see
    /// [`databricks_bundle`](crate::databricks_bundle)).
    pub apps: BTreeMap<String, HostedApp>,
    /// The URL of every service module the stack reaches on a site instead of running it (a
    /// function, an app, a workspace's own service), by id: a `${VAR}` reference until the plan
    /// has secrets. A template reads it as `stack.hosted_urls[stack.apis["unity-catalog"]]`.
    pub hosted_urls: BTreeMap<String, String>,
    /// How the [`apps`](Self::apps) are deployed: from the asset bundle the environment carries
    /// (see [`databricks_bundle`](crate::databricks_bundle)). `None` without apps.
    pub databricks_bundle: Option<crate::DatabricksBundle>,
    /// The gateway's OpenID Connect sign-in, when its identity provider speaks
    /// [`OIDC_JWT`](crate::protocol::OIDC_JWT) (set once the gateway is routed). The gateway
    /// then forwards each caller's verified token, so a service can pass it on.
    pub gateway_oidc: Option<GatewayOidc>,
    /// The secret variable holding the bearer the gateway presents to its policy engine, when
    /// the engine authenticates its callers (set once the gateway is routed): the gateway's
    /// fragment passes it through by name and fills `envoy.yaml`'s placeholder with it.
    pub gateway_policy_bearer: Option<String>,
}

/// The gateway's OpenID Connect sign-in (see [`StackFacts::gateway_oidc`]): what registering the
/// gateway with its identity provider takes, and what the gateway reads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GatewayOidc {
    /// The identity provider.
    pub provider: ModuleId,
    /// The provider's issuer (its tokens' `iss`), so a service can verify the same tokens: a
    /// `${VAR}` reference until the plan has secrets.
    pub issuer: String,
    /// The JWKS the provider's tokens verify against, like [`issuer`](Self::issuer).
    pub jwks_uri: String,
    /// The origin browsers reach the gateway at (`https://<env>.localhost:<port>`), which the
    /// provider must trust.
    pub origin: String,
    /// Where the provider sends the browser back to, on the gateway.
    pub redirect_uri: String,
    /// Every callback the provider must accept: [`redirect_uri`](Self::redirect_uri), then
    /// one per dedicated listener the sign-in gates (each on its own port).
    pub redirect_uris: Vec<String>,
    /// The identity headers the gateway sets from each verified token (`Remote-User`, and
    /// `Remote-Email` and the like when the provider's tokens carry those claims).
    pub identity_headers: Vec<String>,
    /// The name the gateway's client is registered under: one client per environment.
    pub client_name: String,
    /// The audiences tokens carry, which the gateway asks for and checks.
    pub audiences: Vec<String>,
    /// The gateway's client id, or the `${VAR}` reference it is read from.
    pub client_id: String,
    /// The variable the client id is read from, when it is one `${VAR}`.
    pub client_id_var: Option<String>,
    /// The variable holding the client's secret, passed to the gateway by name.
    pub client_secret_var: String,
    /// The variable holding the key the gateway signs its session cookies with, passed to it by
    /// name.
    pub hmac_secret_var: String,
    /// The trust a service needs to reach the issuer, when it runs in the stack: it is then
    /// served on the gateway's secure origin, whose certificate the gateway's local CA signs.
    /// The gateway holds that origin's name as a network alias, so the issuer is the same URL
    /// in the network as on the host.
    pub tls_trust: Option<crate::model::connection::TlsTrust>,
    /// The algorithm the provider signs its tokens with (`EdDSA`, `RS256`, …), when it says,
    /// so a service that would verify them again knows whether it can.
    pub signing_alg: Option<String>,
    /// The provider's client for the client-credentials grant, when it has one: what scripts,
    /// jobs and the stack's bootstrap sign in with as a service.
    pub service_client: Option<OidcServiceClient>,
    /// The compose config holding the provider's file-based accounts, when it keeps them in
    /// the stack (see [`OIDC_USERS_CONFIG_EXTRA`](crate::OIDC_USERS_CONFIG_EXTRA)).
    pub users_config: Option<String>,
}

/// An identity provider's client-credentials client (see [`GatewayOidc::service_client`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct OidcServiceClient {
    /// Its client id: a service's tokens carry it as `client_id` / `azp`.
    pub client_id: String,
    /// The variable holding its secret.
    pub secret_var: String,
}

/// A module hosted as a Databricks App (see [`StackFacts::apps`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct HostedApp {
    /// How it runs as an app (see [`Provides::app`]).
    pub spec: crate::AppSpec,
    /// Its origin: the app's URL, or the `${VAR}` reference it is read from.
    pub url: String,
    /// The workspace it runs in.
    pub site: crate::SiteId,
    /// The Lakebase database it is granted, when its
    /// [`AppSpec::database`](crate::AppSpec::database) is set: the database its
    /// `relational_db` demand names, and the provider serving it.
    pub database: Option<(String, ModuleId)>,
}

/// A module hosted as a function (see [`StackFacts::functions`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct HostedFunction {
    /// The slug it is deployed under (see [`Provides::function`]).
    pub slug: String,
    /// Its origin: the function's URL, or the `${VAR}` reference it is read from.
    pub url: String,
    /// The environment it is deployed with (see [`Provides::function_env`]).
    pub env: BTreeMap<String, String>,
    /// The secret variables its deployment must set (see [`Provides::function_secrets`]).
    pub secrets: Vec<String>,
    /// The site it runs on (a Neon branch).
    pub site: crate::SiteId,
}

impl StackFacts {
    /// The site the module `id` runs on, when it is hosted as a function or an app.
    pub fn site_of(&self, id: &str) -> Option<&crate::SiteId> {
        self.functions
            .get(id)
            .map(|f| &f.site)
            .or_else(|| self.apps.get(id).map(|a| &a.site))
    }

    /// Whether the module `id` is in the stack.
    pub fn has(&self, id: &str) -> bool {
        self.modules.iter().any(|m| m.as_str() == id)
    }

    /// Whether a hosted provider serves the resource `role`.
    pub fn is_hosted(&self, role: &str) -> bool {
        self.hosted_roles.contains(role)
    }

    /// The module serving `api` in the stack, if any (see [`Provides::api`]).
    pub fn serves(&self, api: &str) -> Option<&ModuleId> {
        self.apis.get(api)
    }

    /// Whether the module `id` is in the stack and runs there (not hosted as a function).
    pub fn runs(&self, id: &str) -> bool {
        self.has(id) && !self.functions.contains_key(id)
    }
}

/// A module's knobs resolved to their canonical, coerced values — the input a module's
/// [`services`](Module::services) reads to decide its knob-driven topology, and the
/// `knobs` map a template reads as `{{ knobs.key }}`.
///
/// Distinct from [`InjectedEnv`]: this carries *only* the module's knob values (validated
/// and canonicalized per [`KnobKind`] at plan time), never the planner's later injections
/// (`BASE_PATH`, `DATA_ROOT`, bound connection coordinates). The planner builds one per
/// module up front — before it needs the module's services — so there is no circularity.
///
/// Accessors are typed: a `Bool` knob reads back through [`bool`](ResolvedKnobs::bool), an
/// `Integer`/`Port` through [`int`](ResolvedKnobs::int), a `String`/`Enum` through
/// [`str`](ResolvedKnobs::str). The stored values are already canonical (a `Bool` is the bare
/// `"true"`/`"false"`, an `Integer` a decimal), so these never re-validate.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct ResolvedKnobs {
    values: BTreeMap<String, String>,
}

impl ResolvedKnobs {
    /// An empty set (no knobs resolved).
    pub fn new() -> Self {
        ResolvedKnobs::default()
    }

    /// A process-wide empty knobs map, for a context with no module's knobs (tests, a deploy
    /// target's own steps).
    pub(crate) fn empty_ref() -> &'static ResolvedKnobs {
        use std::sync::OnceLock;
        static EMPTY: OnceLock<ResolvedKnobs> = OnceLock::new();
        EMPTY.get_or_init(ResolvedKnobs::new)
    }

    /// Set `key` to its canonical resolved `value`. The planner populates these from a
    /// knob's selection override or declared default, coerced per its [`KnobKind`].
    pub fn set(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.values.insert(key.into(), value.into());
    }

    /// The raw canonical value for `key`, if the knob resolved to one.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.values.get(key).map(String::as_str)
    }

    /// A `Bool` knob's value, or `default` if the knob is unset (or, defensively, not a
    /// canonical bool). Canonical `Bool` values are the bare `"true"`/`"false"`.
    pub fn bool(&self, key: &str, default: bool) -> bool {
        match self.get(key) {
            Some("true") => true,
            Some("false") => false,
            _ => default,
        }
    }

    /// An `Integer`/`Port` knob's value parsed back to `i64`, or `None` if unset/unparsable.
    pub fn int(&self, key: &str) -> Option<i64> {
        self.get(key).and_then(|v| v.parse().ok())
    }

    /// A `String`/`Enum` knob's value, or `None` if unset.
    pub fn str(&self, key: &str) -> Option<&str> {
        self.get(key)
    }

    /// Iterate the resolved `(key, value)` pairs in deterministic (key) order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.values.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }
}

/// A reusable building block in a catalog: the services it contributes (possibly varying
/// with its resolved knobs), what it needs, its dependencies, its config knobs, and how it
/// renders.
///
/// A module is a *trait*, not a data struct, so a module can **internalize logic keyed off
/// the planner's chosen knob values**: [`services`](Module::services) takes the module's
/// [`ResolvedKnobs`] and returns the [`ServiceSpec`]s — letting a module emit a different
/// [`RouteIntent`](crate::RouteIntent), port, or even set of services depending on how it was
/// configured. The planner stays generic: it resolves knobs, calls `services`, and assigns
/// routing over whatever the module emits, without understanding any knob's *meaning*.
///
/// Most modules need no logic and are authored as data — see [`DataModule`], a passive
/// implementation that returns its static services verbatim (its knob effects, if any, happen
/// in its template via the injected env). A module that genuinely varies its topology with a
/// knob (e.g. a lineage service that drops its UI route when the UI is disabled) is a
/// hand-written type implementing this trait.
///
/// Selection picks a set of modules (directly or via capabilities); the planner resolves their
/// dependency graph and assigns routing. See [`plan`](crate::plan).
pub trait Module: Send + Sync {
    /// The module's stable id within its catalog.
    fn id(&self) -> &ModuleId;
    /// The implementation this module packages, as an external architecture model's element
    /// id (a dotted identifier, e.g. `"postgresql"`). Identity only: it says what a node *is*,
    /// so a downstream tool can join the plan to its model; the planner never reads it.
    fn model(&self) -> Option<&str> {
        None
    }
    /// A human-readable name for a wizard/UI.
    fn display_name(&self) -> Option<&str> {
        None
    }
    /// A one-line summary for a wizard/UI.
    fn summary(&self) -> Option<&str> {
        None
    }
    /// The wizard category this module slots into (e.g. `"ml"`, `"storage"`), if any.
    fn category(&self) -> Option<&str> {
        None
    }
    /// The capability this module provides, if any (e.g. `"experiment_tracking"`). Used to
    /// build the capability → module index for capability-based selection.
    fn provider_of(&self) -> Option<&str> {
        None
    }
    /// Other modules (by id) this one requires; pulled in transitively and ordered before
    /// this module by the resolver.
    fn requires(&self) -> &[ModuleId] {
        &[]
    }
    /// The modules (by id) this one calls when it runs off the stack (a module hosted as a
    /// function): what its [`requires`](Module::requires) would be in the stack, kept so the
    /// planner can check each is in its reach (see [`plan::reach`](crate::plan::reach)) while
    /// nothing is started for it. Empty for a module the stack runs.
    fn remote_requires(&self) -> &[ModuleId] {
        &[]
    }
    /// Modules (by id) this one cannot coexist with; the planner rejects a selection
    /// containing both.
    fn conflicts_with(&self) -> &[ModuleId] {
        &[]
    }
    /// Resources this module needs a provider to vend (databases, buckets, …). Unlike
    /// [`requires`](Module::requires) — a dependency on a *specific* module — a
    /// [`ResourceDemand`] names a resource *kind*; the planner finds (and auto-deploys) a
    /// provider for it, provisions the named resource, and injects its coordinates back in.
    fn needs(&self) -> &[ResourceDemand] {
        &[]
    }
    /// The resources this module needs given its resolved `knobs` — what the planner reads.
    /// Defaults to [`needs`](Module::needs); a module overrides it only when a knob changes
    /// which resources it needs (e.g. an embedded store that replaces a demanded one).
    fn needs_in(&self, knobs: &ResolvedKnobs) -> Cow<'_, [ResourceDemand]> {
        let _ = knobs;
        Cow::Borrowed(self.needs())
    }
    /// User-tunable config knobs this module exposes.
    fn knobs(&self) -> &[Knob] {
        &[]
    }
    /// Checks the resolved `knobs` beyond what each knob's [`KnobKind`] expresses: a value's
    /// syntax, or two knobs that exclude each other. The planner runs it once knobs resolve.
    fn check_knobs(&self, knobs: &ResolvedKnobs) -> Result<(), KnobRejection> {
        let _ = knobs;
        Ok(())
    }
    /// Fills in knobs whose default follows another knob (a preset chosen by a mode knob, say):
    /// such a knob declares no [`default`](Knob::default), and this sets it when the selection
    /// left it unset. The planner runs it once knobs resolve, before
    /// [`check_knobs`](Module::check_knobs).
    fn complete_knobs(&self, knobs: &mut ResolvedKnobs) {
        let _ = knobs;
    }
    /// Fills in knobs whose default follows the rest of the stack (a mode a partner module
    /// needs, say): such a knob declares no [`default`](Knob::default), and this sets it when
    /// the selection left it unset. The planner runs it once the stack's [`StackFacts`] are
    /// settled, before [`check_stack`](Module::check_stack) and before anything reads the
    /// module's services, helpers or hostnames. No stack fact may follow such a knob.
    fn complete_knobs_in(&self, knobs: &mut ResolvedKnobs, stack: &StackFacts) {
        let _ = (knobs, stack);
    }
    /// Checks the resolved `knobs` against the rest of the stack (a mode that needs a partner
    /// module, say). The planner runs it once the stack's [`StackFacts`] are settled.
    fn check_stack(&self, knobs: &ResolvedKnobs, stack: &StackFacts) -> Result<(), KnobRejection> {
        let _ = (knobs, stack);
        Ok(())
    }
    /// Checks an egress route this module consumes against what the module can use (a
    /// registry's naming rules, say); the reason becomes the route's plan error. Accepts every
    /// route by default.
    fn check_egress_route(&self, route: &crate::model::egress::EgressRoute) -> Result<(), String> {
        let _ = route;
        Ok(())
    }
    /// The secret variables this module reads at launch with the resolved `knobs`, in a stack
    /// with the given [`StackFacts`]. Defaults to [`Provides::secrets`]; a module overrides it
    /// when a knob or a partner module changes which secrets it needs, or whether one is
    /// required.
    fn secrets_in(&self, knobs: &ResolvedKnobs, stack: &StackFacts) -> Cow<'_, [DeclaredSecret]> {
        let _ = (knobs, stack);
        Cow::Borrowed(&self.provides().secrets)
    }
    /// The secrets this module reads over SDS with the resolved `knobs`, in a stack with the
    /// given [`StackFacts`]. Defaults to [`Provides::sds_secrets`]; a module overrides it when
    /// a knob changes which secrets it reads that way.
    fn sds_secrets_in(&self, knobs: &ResolvedKnobs, stack: &StackFacts) -> Cow<'_, [SdsSecret]> {
        let _ = (knobs, stack);
        Cow::Borrowed(&self.provides().sds_secrets)
    }
    /// The keys this module seals under through the key service with the resolved `knobs`, in
    /// a stack with the given [`StackFacts`]. Defaults to [`Provides::keys`]; a module overrides
    /// it when a knob changes which keys it uses.
    fn keys_in(&self, knobs: &ResolvedKnobs, stack: &StackFacts) -> Cow<'_, [String]> {
        let _ = (knobs, stack);
        Cow::Borrowed(&self.provides().keys)
    }
    /// Non-routing declarative contributions (resource kinds it provisions, ports, env vars,
    /// extras).
    fn provides(&self) -> &Provides;
    /// The kind of hosted resource this module stands for, if it is a hosted provider (see
    /// [`Provides::hosted`]). A hosted provider needs no [`render_for`](Module::render_for).
    fn hosted(&self) -> Option<HostedKind> {
        self.provides().hosted
    }
    /// Whether the module runs nothing on any deploy target: it declares no service and no
    /// rendering, and only contributes what it [`provides`](Module::provides) (an identity
    /// provider served from outside the stack, such as an OpenID Connect issuer). Like a hosted
    /// provider, it needs no [`render_for`](Module::render_for).
    fn runs_nothing(&self) -> bool {
        false
    }
    /// How this module renders on the deploy target `target` (its fragment and mountable
    /// files in that target's format), or `None` if the module can't run on it — the planner
    /// then rejects it with [`PlanError::UnsupportedOnTarget`](crate::PlanError::UnsupportedOnTarget).
    fn render_for(&self, target: &TargetId) -> Option<&RenderSpec>;
    /// The topology services this module contributes, with their routing facts resolved
    /// against the module's chosen `knobs`. Pure and deterministic. A data module returns its
    /// static services verbatim; a logic module may branch on `knobs`.
    fn services(&self, knobs: &ResolvedKnobs) -> Vec<ServiceSpec>;
    /// The topology services this module contributes to a stack with the given
    /// [`StackFacts`] — what the planner calls. Defaults to [`services`](Module::services); a
    /// module overrides it only when a stack-wide fact (e.g. whether the gateway authenticates)
    /// changes which services it runs.
    fn services_in(&self, knobs: &ResolvedKnobs, stack: &StackFacts) -> Vec<ServiceSpec> {
        let _ = stack;
        self.services(knobs)
    }
    /// The client-environment entries this module contributes, given its resolved `knobs`, to
    /// a stack with the given [`StackFacts`] — what the planner resolves. Defaults to
    /// [`Provides::client_env`]; a module overrides it only when a knob or a stack-wide fact
    /// (e.g. an optional partner module being present) changes what clients should load.
    fn client_env_in(
        &self,
        knobs: &ResolvedKnobs,
        stack: &StackFacts,
    ) -> Cow<'_, BTreeMap<String, ClientValue>> {
        let _ = (knobs, stack);
        Cow::Borrowed(&self.provides().client_env)
    }
    /// The modules this one integrates with in a stack with the given [`StackFacts`], without
    /// requiring them (e.g. an experiment tracker serving its model registry from a data
    /// catalog when one is present). Each draws a uses edge in the environment graph, like a
    /// [`requires`](Module::requires) entry. Defaults to none.
    fn integrates_with_in(&self, knobs: &ResolvedKnobs, stack: &StackFacts) -> Vec<ModuleId> {
        let _ = (knobs, stack);
        Vec::new()
    }
    /// The services outside the environment this module calls directly with the resolved
    /// `knobs`, in a stack with the given [`StackFacts`] (a cloud's AI gateway, say). Each draws
    /// a node in its cloud's group and an authenticated uses edge in the environment graph.
    /// Defaults to none.
    fn calls_outside_in(&self, knobs: &ResolvedKnobs, stack: &StackFacts) -> Vec<OutsideService> {
        let _ = (knobs, stack);
        Vec::new()
    }
    /// The [platform features](crate::PlatformFeature) this module can integrate with under
    /// the resolved `knobs`. Defaults to [`Provides::integrations`].
    fn integrations_in(&self, knobs: &ResolvedKnobs) -> Cow<'_, [crate::IntegrationSpec]> {
        let _ = knobs;
        Cow::Borrowed(&self.provides().integrations)
    }
    /// The helper containers this module renders with the resolved `knobs`. Defaults to
    /// [`Provides::helpers`]; a module overrides it when a knob turns a helper off.
    fn helpers_in(&self, knobs: &ResolvedKnobs) -> Cow<'_, [HelperService]> {
        let _ = knobs;
        Cow::Borrowed(&self.provides().helpers)
    }
    /// The helper containers this module renders with the resolved `knobs`, its active
    /// platform-feature `integrations` and the `stack` facts, as its fragment sees them.
    /// Defaults to [`helpers_in`](Self::helpers_in); a module overrides it when an integration
    /// turns a helper on or off.
    fn helpers_with(
        &self,
        knobs: &ResolvedKnobs,
        integrations: &BTreeMap<crate::PlatformFeature, crate::ActiveIntegration>,
        stack: &StackFacts,
    ) -> Cow<'_, [HelperService]> {
        let _ = (integrations, stack);
        self.helpers_in(knobs)
    }
    /// The public hostnames this module emulates with the resolved `knobs`. Defaults to
    /// [`Provides::impersonated_hosts`]; a module overrides it when a knob turns the emulation
    /// off.
    fn impersonated_hosts_in(&self, knobs: &ResolvedKnobs) -> Cow<'_, [ImpersonatedHost]> {
        let _ = knobs;
        Cow::Borrowed(&self.provides().impersonated_hosts)
    }
    /// Whether the object stores this module provides are reached as themselves, path-style,
    /// at one endpoint the host and the network both resolve, with their own STS there (see
    /// [`Connection::ObjectStore`](crate::Connection)'s `s3_compatible`). Defaults to `false`.
    ///
    /// When `true` and the store's endpoint is gatewayed (on the compose target), the planner
    /// addresses it as `http://<endpoint>.<label>.localhost:<port>` (the endpoint id, the env's
    /// [host label](crate::PlanCtx::host_label), and the store's dedicated listener port, the
    /// same on the host and in the network) and gives the gateway that name as a network alias. Every `*.localhost` name resolves to
    /// loopback on the host, so a vended endpoint works from containers and the host alike.
    fn s3_compatible_in(&self, knobs: &ResolvedKnobs) -> bool {
        let _ = knobs;
        false
    }
    /// The deployment steps this module contributes (see [`Provides::deploy`]). Each is
    /// rendered against the module's [`DeployCtx`](crate::DeployCtx), so a step can branch on
    /// knobs, the stack, or a hosted resource's vendor.
    fn deploy_steps(&self) -> &[DeployStepSpec] {
        &self.provides().deploy
    }
    /// Look up one of this module's services by `name`, given the resolved knobs.
    fn service(&self, name: &str, knobs: &ResolvedKnobs) -> Option<ServiceSpec> {
        self.services(knobs).into_iter().find(|s| s.name == name)
    }
}

/// The ids of a slice of modules, for the hand-written `Debug` impls on the trait-object
/// collections (`Catalog`, `ResolvedGraph`) — an `Arc<dyn Module>` is not itself `Debug`, so
/// they render the module list by id. Shared so the projection lives in one place.
pub(crate) fn module_ids(modules: &[std::sync::Arc<dyn Module>]) -> Vec<&ModuleId> {
    modules.iter().map(|m| m.id()).collect()
}

/// A passive, data-authored [`Module`]: it holds its services and metadata as plain fields and
/// performs no knob-driven logic. [`services`](Module::services) returns its static
/// [`service_specs`](DataModule::service_specs) verbatim — any knob effects for such a module
/// happen in its template (via the planner-injected env), not in Rust.
///
/// This is the shape an on-disk `module.yaml` deserializes into (it derives serde), and the
/// shape every module that needs no programmatic logic takes. A module that *does* vary its
/// topology with a knob is a hand-written type implementing [`Module`] directly.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataModule {
    /// The module's stable id within its catalog.
    pub id: ModuleId,
    /// The estate-model implementation this module is (see [`Module::model`]).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_model_ref"
    )]
    pub model: Option<String>,
    /// A human-readable name for a wizard/UI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// A one-line summary for a wizard/UI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// The wizard category this module slots into, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// The capability this module provides, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_of: Option<String>,
    /// Other modules (by id) this one requires.
    #[serde(default)]
    pub requires: Vec<ModuleId>,
    /// Modules (by id) this one cannot coexist with.
    #[serde(default)]
    pub conflicts_with: Vec<ModuleId>,
    /// Resources this module needs a provider to vend.
    #[serde(default)]
    pub needs: Vec<ResourceDemand>,
    /// The static topology services this module contributes (often more than one). Returned
    /// verbatim by [`services`](Module::services) — a data module does no knob branching.
    #[serde(default, rename = "services")]
    pub service_specs: Vec<ServiceSpec>,
    /// Non-routing declarative contributions.
    #[serde(default)]
    pub provides: Provides,
    /// User-tunable config knobs this module exposes.
    #[serde(default)]
    pub knobs: Vec<Knob>,
    /// How this module renders, per deploy target (see [`Module::render_for`]). A target with
    /// no entry is one the module can't run on.
    #[serde(default)]
    pub renders: BTreeMap<TargetId, RenderSpec>,
}

/// Whether `s` is well-formed as a [`Module::model`] ref: dot-separated identifiers, each an
/// ASCII letter or `_` followed by letters, digits, or `_`. Only the shape is checked — whether
/// the element exists is the model's to say.
pub fn is_model_ref(s: &str) -> bool {
    s.split('.').all(|seg| {
        let mut chars = seg.chars();
        chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

fn deserialize_model_ref<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    match value {
        Some(s) if !is_model_ref(&s) => Err(serde::de::Error::custom(format!(
            "invalid model ref `{s}`: expected dot-separated identifiers (e.g. `postgresql`)"
        ))),
        other => Ok(other),
    }
}

impl Module for DataModule {
    fn id(&self) -> &ModuleId {
        &self.id
    }
    fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }
    fn display_name(&self) -> Option<&str> {
        self.display_name.as_deref()
    }
    fn summary(&self) -> Option<&str> {
        self.summary.as_deref()
    }
    fn category(&self) -> Option<&str> {
        self.category.as_deref()
    }
    fn provider_of(&self) -> Option<&str> {
        self.provider_of.as_deref()
    }
    fn requires(&self) -> &[ModuleId] {
        &self.requires
    }
    fn conflicts_with(&self) -> &[ModuleId] {
        &self.conflicts_with
    }
    fn needs(&self) -> &[ResourceDemand] {
        &self.needs
    }
    fn knobs(&self) -> &[Knob] {
        &self.knobs
    }
    fn provides(&self) -> &Provides {
        &self.provides
    }
    fn render_for(&self, target: &TargetId) -> Option<&RenderSpec> {
        self.renders.get(target)
    }
    fn services(&self, _knobs: &ResolvedKnobs) -> Vec<ServiceSpec> {
        self.service_specs.clone()
    }
    fn runs_nothing(&self) -> bool {
        self.service_specs.is_empty() && self.renders.is_empty() && self.provides.hosted.is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> InjectedEnv {
        let mut e = InjectedEnv::new();
        for (k, v) in pairs {
            e.set(*k, *v);
        }
        e
    }

    #[test]
    fn template_render_reads_env_and_branches_on_connection_flavour() {
        use crate::model::connection::{Connection, ObjectStoreCredential};

        // A Template fragment reads `${...}`-free MiniJinja: `env.*` for injected values and
        // `connections.*` to branch on the chosen credential flavour.
        let spec = RenderSpec {
            fragment: "url: {{ env.DB_URL }}\n\
                       {%- set o = connections.object_store.0 %}\n\
                       {%- if o.credential.flavour == \"s3\" %}\n\
                       key: {{ o.credential.access_key_id }}\n\
                       {%- else %}\n\
                       conn: {{ o.credential.connection_string }}\n\
                       {%- endif %}\n"
                .into(),
            files: vec![],
        };

        let s3 = Connection::ObjectStore {
            uri: "s3://b".into(),
            bucket: "b".into(),
            endpoint: "http://store:1".into(),
            credential: ObjectStoreCredential::S3 {
                access_key_id: "AKIA".into(),
                secret_access_key: "shh".into(),
                region: "us-east-1".into(),
                role_arn: None,
            },
            tls_trust: None,
            s3_compatible: false,
        };
        let mut connections = BTreeMap::new();
        connections.insert("object_store".to_string(), vec![s3]);
        let env = env(&[("DB_URL", "postgresql://db/x")]);
        let knobs = ResolvedKnobs::new();
        let out = spec
            .render(&RenderCtx {
                env: &env,
                knobs: &knobs,
                connections,
                dependencies: Vec::new(),
                objects: Vec::new(),
                published_ports: Vec::new(),
                admin_port: None,
                tls: None,
                mesh: None,
                aliases: Vec::new(),
                unresolved_upstreams: Vec::new(),
                egress: None,
                egress_routes: Vec::new(),
                integrations: BTreeMap::new(),
                stack: StackFacts::default(),
            })
            .expect("template renders");
        assert!(out.fragment.contains("url: postgresql://db/x"));
        assert!(
            out.fragment.contains("key: AKIA"),
            "S3 branch taken: {out:?}"
        );
        assert!(
            !out.fragment.contains("conn:"),
            "Azure branch skipped: {out:?}"
        );
    }

    #[test]
    fn template_iterates_typed_dependencies_into_depends_on() {
        // A template renders its whole `depends_on` block by iterating the typed
        // `dependencies` the planner resolved — service + readiness, no env-var strings.
        let spec = RenderSpec {
            fragment: "depends_on:\n\
                       {%- for dep in dependencies %}\n\
                       \x20 {{ dep.service }}:\n\
                       \x20   condition: service_{{ dep.readiness }}\n\
                       {%- endfor %}\n"
                .into(),
            files: vec![],
        };
        let empty_env = InjectedEnv::new();
        let empty_knobs = ResolvedKnobs::new();
        let ctx = RenderCtx {
            env: &empty_env,
            knobs: &empty_knobs,
            connections: BTreeMap::new(),
            dependencies: vec![
                ReadyGate {
                    service: "db".into(),
                    readiness: Readiness::Healthy,
                },
                ReadyGate {
                    service: "rustfs-init".into(),
                    readiness: Readiness::CompletedSuccessfully,
                },
            ],
            objects: Vec::new(),
            published_ports: Vec::new(),
            admin_port: None,
            tls: None,
            mesh: None,
            aliases: Vec::new(),
            unresolved_upstreams: Vec::new(),
            egress: None,
            egress_routes: Vec::new(),
            integrations: BTreeMap::new(),
            stack: StackFacts::default(),
        };
        let out = spec.render(&ctx).expect("template renders");
        // Each readiness serializes to the Compose condition's suffix.
        assert!(out.fragment.contains("db:\n    condition: service_healthy"));
        assert!(
            out.fragment
                .contains("rustfs-init:\n    condition: service_completed_successfully")
        );
    }

    #[test]
    fn malformed_template_is_a_recoverable_error_not_a_panic() {
        // A `Template` can come from an external on-disk manifest, so a bad fragment is a
        // returned `TemplateError`, never a panic.
        let bad_syntax = RenderSpec {
            fragment: "{% if %}".into(), // unparsable
            files: vec![],
        };
        assert!(
            bad_syntax
                .render(&RenderCtx::from_env(&InjectedEnv::new()))
                .is_err(),
            "malformed template syntax must return Err"
        );

        // Referencing a context field that isn't there (no object_store connection) also
        // errors rather than panicking.
        let missing_field = RenderSpec {
            fragment: "{{ connections.object_store.0.uri }}".into(),
            files: vec![],
        };
        assert!(
            missing_field
                .render(&RenderCtx::from_env(&InjectedEnv::new()))
                .is_err(),
            "indexing an absent connection must return Err"
        );
    }

    #[test]
    fn resolved_knobs_typed_accessors() {
        let mut k = ResolvedKnobs::new();
        k.set("SERVE_UI", "false");
        k.set("WORKERS", "8");
        k.set("BACKEND", "s3");

        // Bool reads the canonical "true"/"false"; an unset key falls back to the default.
        assert!(!k.bool("SERVE_UI", true));
        assert!(k.bool("MISSING", true));
        // Int parses the canonical decimal.
        assert_eq!(k.int("WORKERS"), Some(8));
        assert_eq!(k.int("MISSING"), None);
        // String/Enum read through.
        assert_eq!(k.str("BACKEND"), Some("s3"));
        assert_eq!(k.get("SERVE_UI"), Some("false"));
    }

    #[test]
    fn data_module_services_ignores_knobs_and_returns_static_specs() {
        // A `DataModule` performs no knob logic: `services` returns its `service_specs`
        // verbatim regardless of the knobs passed.
        let svc = ServiceSpec {
            name: "svc".into(),
            role: crate::model::role::Role::new("svc"),
            placement: crate::model::placement::Placement::Container {
                service: "svc".into(),
            },
            endpoints: vec![],
            depends_on: vec![],
            base_path: "/x".into(),
        };
        let m = DataModule {
            id: "svc".into(),
            model: None,
            display_name: None,
            summary: None,
            category: None,
            provider_of: None,
            requires: vec![],
            conflicts_with: vec![],
            needs: vec![],
            service_specs: vec![svc.clone()],
            provides: Provides::default(),
            knobs: vec![],
            renders: RenderSpec::default().for_compose(),
        };
        let mut knobs = ResolvedKnobs::new();
        knobs.set("ANYTHING", "true");
        assert_eq!(Module::services(&m, &knobs), vec![svc.clone()]);
        assert_eq!(Module::services(&m, &ResolvedKnobs::new()), vec![svc]);
    }

    #[cfg(feature = "catalog")]
    #[test]
    fn data_module_round_trips_through_yaml() {
        // A `module.yaml`-shaped `DataModule` deserializes and re-serializes losslessly — the
        // on-disk authoring path the trait split preserves.
        let yaml = "\
id: demo
display_name: Demo
services:
  - name: demo
    role: experiment_tracking
    placement: { kind: container, service: demo }
    base_path: /demo
    endpoints:
      - id: ui
        scheme: http
        internal_port: 5000
        intent: { kind: ui_prefixable }
";
        let m: DataModule = serde_yaml::from_str(yaml).expect("DataModule deserializes");
        assert_eq!(m.id, ModuleId::from("demo"));
        let services = Module::services(&m, &ResolvedKnobs::new());
        assert_eq!(services[0].base_path, "/demo");
        assert_eq!(services[0].endpoints[0].id, "ui");
        // Round-trips back to a value-equal module.
        let reser = serde_yaml::to_string(&m).expect("serializes");
        let m2: DataModule = serde_yaml::from_str(&reser).expect("re-deserializes");
        assert_eq!(m, m2);
    }

    #[cfg(feature = "catalog")]
    #[test]
    fn render_spec_serializes_without_a_kind_discriminator() {
        // `RenderSpec` serializes as a plain struct with `fragment` and `files` fields, and no
        // `kind:` discriminator. It round-trips losslessly from that flat shape.
        let spec = RenderSpec {
            fragment: "services:\n  demo: {}\n".into(),
            files: vec![],
        };
        let yaml = serde_yaml::to_string(&spec).expect("serializes");
        assert!(
            !yaml.contains("kind:"),
            "RenderSpec must not emit a discriminator: {yaml}"
        );
        let back: RenderSpec = serde_yaml::from_str(&yaml).expect("re-deserializes");
        assert_eq!(spec, back);
        // The flat, discriminator-free shape also deserializes directly.
        let direct: RenderSpec =
            serde_yaml::from_str("fragment: \"x\"\n").expect("flat shape deserializes");
        assert_eq!(direct.fragment, "x");
        assert!(direct.files.is_empty());
    }
}
