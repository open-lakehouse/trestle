//! The inlined baseline catalog, built purely in Rust (no I/O, no YAML).
//!
//! These are the common local-Lakehouse modules — a gateway, a relational store, an
//! object store, experiment tracking (with an AI Gateway), a data catalog, a query engine,
//! a graph engine, tracing, and an agent platform — most of them transcribed from trestle's
//! `local-stack-*` components. They are the corpus the planner is validated against:
//! planning the default selection must re-derive the routes and materialize the
//! artifacts these components ship today (see the crate's golden tests).
//!
//! # How a module encodes its routing facts (without authoring routes)
//!
//! A module declares only *intent* on its endpoints; the planner assigns the actual
//! prefixes/rewrites. The facts the planner needs to reproduce a service-specific rewrite
//! are typed fields on the services a module emits:
//!
//! - [`ServiceSpec::base_path`](crate::ServiceSpec::base_path) — where the service serves
//!   itself (e.g. MLflow under `/mlflow`). The planner derives an API rewrite as
//!   `base_path + client_path`, and uses it as a prefixable UI's chosen base path.
//! - [`Endpoint::mount_prefix`](crate::Endpoint::mount_prefix) — an `Api` endpoint's client
//!   mount prefix (the endpoint's own `path` stays empty so the resolver does not double it).
//! - [`Endpoint::rewrite`](crate::Endpoint::rewrite) — the [`Rewrite`](crate::Rewrite)
//!   policy: `Inherit` (derive from `base_path`), `Passthrough` (forward unchanged, e.g.
//!   Jaeger's `/v1/traces`), or `To(path)` (an explicit upstream path, e.g. MLflow's
//!   Databricks-shaped `/api/2.0/otel` onto its `/mlflow/v1/traces`).
//! - [`Endpoint::route`](crate::Endpoint::route) — [`RouteOptions`](crate::RouteOptions) for
//!   how the gateway treats requests on the route: `streaming` (no request timeout) and
//!   `strip_client_credentials` (e.g. MLflow's AI Gateway, which holds the provider keys).
//!
//! Most modules need no logic and are built as [`DataModule`](crate::DataModule)s (their
//! static services are returned verbatim). A module that varies its topology with a knob —
//! e.g. [`headwaters`], which drops its UI route when its UI knob is off — is a hand-written
//! type implementing [`Module`](crate::Module).
//!
//! # Compose fragments
//!
//! Each module is a self-contained directory under the crate-root `templates/` tree (a
//! sibling of `src/`): a selectable module's compose `services:` snippet lives at
//! `templates/modules/<name>/compose.yaml.jinja`, and the gateway's templates live together
//! under `templates/gateway/` — `compose.yaml.jinja` for the envoy module fragment,
//! `bootstrap.yaml.jinja` for the aggregated Envoy config rendered by [`crate::render_envoy`],
//! and the `authelia.*.jinja` faces of the bundled forward-auth provider the gateway's
//! sign-in setting pulls in. Each snippet is embedded via `include_str!` (relative paths
//! reach out of `src/catalog/` as `../../templates/…`) and carried on the module's
//! [`RenderSpec`]. The `.jinja` suffix marks a MiniJinja template: every fragment is rendered
//! against the typed [`RenderCtx`](crate::RenderCtx), so it reads plan-resolved values directly
//! (`{{ env.DATA_ROOT }}`, `{{ connections.object_store.0.credential.access_key_id }}`) and
//! branches on a resolved [`Connection`](crate::Connection) where it must. Plan-time values are
//! rendered concrete; RustFS's bucket-init lines, for instance, iterate the provisioned
//! `objects` rather than splicing a planner-filled placeholder.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;

use super::Catalog;
use super::credentials::{self, LocalCredentials};
use crate::catalog::deploy::{DeployPhase, DeployStepSpec};
use crate::catalog::images;
use crate::catalog::module::{
    ClientNotebook, ClientValue, ConnectionBinding, DataModule, DeclaredSecret, EdgeAuth,
    HelperService, ImpersonatedHost, KeyImport, Knob, KnobKind, KnobRejection, Module, ModuleId,
    OutsideService, Provides, PythonClient, Readiness, ReadyGate, RenderSpec, ResolvedKnobs,
    ResourceDemand, StackFacts, UrlPart,
};
use crate::model::connection::{
    Connection, ConnectionField, ConnectionTemplate, ObjectStoreCredential,
};
use crate::model::egress::{EgressRoute, McpRoute};
use crate::model::endpoint::{Endpoint, Rewrite, Scheme};
use crate::model::placement::Placement;
use crate::model::platform::{
    ActiveIntegration, IntegrationSpec, PlatformFeature, ProtocolOffer, protocol,
};
use crate::model::role::{Role, ServiceSpec};
use crate::plan::hosted::{
    DATABRICKS_CLOUD, HostedConnection, HostedKind, HostedResource, HostedVendor, NEON_CLOUD,
};
use crate::render::RenderFile;
use crate::target::TargetId;

/// The render-env key carrying the stack's root data directory, injected into *every*
/// module's render env (see [`PlanCtx::data_root`](crate::PlanCtx::data_root)).
///
/// A module that persists state across `compose down`/`up` mounts its data under
/// `{{ env.DATA_ROOT }}/<module>` by convention, rather than hard-coding a `./.data/...` path
/// relative to the compose file. The value is resolved at *plan time* (baked into the rendered
/// fragment, like [`BASE_PATH`]), so relocating the whole stack's persistence is a single
/// [`PlanCtx::data_root`](crate::PlanCtx::data_root) knob — no per-fragment edit. A module with
/// no durable state simply ignores it.
///
/// [`BASE_PATH`]: crate::InjectedEnv
pub const DATA_ROOT_VAR: &str = "DATA_ROOT";

/// The render-only variable carrying the gateway's public origin as a host-side browser
/// reaches it (`http://localhost:<gateway_host_port>`, or `https://<label>.localhost:<port>` with
/// forward-auth on), so a module that must know its own public URL (e.g. an auth portal's
/// redirect target) follows the configured gateway port instead of hard-coding one.
pub const GATEWAY_URL_VAR: &str = "GATEWAY_URL";

/// The render-only variable carrying the bare hostname of [`GATEWAY_URL_VAR`] (`localhost`, or
/// `<label>.localhost` with forward-auth on), e.g. for a cookie domain.
pub const GATEWAY_HOST_VAR: &str = "GATEWAY_HOST";

/// The render-only variable carrying the gateway's origin as an in-network caller reaches it
/// (`http://<gateway_service>:<gateway_internal_port>`, or `http://<label>.internal:<port>` with
/// forward-auth on): the container-vantage counterpart of [`GATEWAY_URL_VAR`], e.g. for a
/// service that must accept the `Host` its in-network callers send.
pub const GATEWAY_INTERNAL_URL_VAR: &str = "GATEWAY_INTERNAL_URL";

/// The render-only variable carrying the bare hostname of [`GATEWAY_INTERNAL_URL_VAR`].
pub const GATEWAY_INTERNAL_HOST_VAR: &str = "GATEWAY_INTERNAL_HOST";

/// The render-only variable saying whether the gateway authenticates the requests it fronts:
/// `"true"` when its forward-auth knob is on and an auth provider is wired, else `"false"`.
/// A fragment branches on it to trust the identity the gateway asserts (e.g. `Remote-Email`)
/// or to run single-user. It mirrors [`StackFacts::gateway_auth`](crate::StackFacts), which
/// the module's [`services_in`](crate::Module::services_in) sees, so both agree.
pub const GATEWAY_AUTH_VAR: &str = "GATEWAY_AUTH";

/// The render-only variable carrying the hostname an
/// [S3-compatible](crate::Module::s3_compatible_in) store is reached at
/// (`<endpoint>.<label>.localhost`, its endpoint's [`shared_host`](crate::Endpoint::shared_host)),
/// set only for such a store's own module, on the compose target. The gateway holds the name
/// when there is one, and the store itself otherwise. The store pairs it with its
/// `HOST_PORT_<ENDPOINT>` to recognise its one endpoint.
pub const STORE_HOST_VAR: &str = "STORE_HOST";

/// The render-only variable listing every client-environment key the stack defines (the
/// selected modules' [`Provides::client_env`](crate::Provides::client_env) keys, sorted and
/// comma-joined), so a module that launches client processes (an agent runner) can forward
/// exactly the stack's contract to them without naming other modules' variables.
pub const CLIENT_ENV_KEYS_VAR: &str = "CLIENT_ENV_KEYS";

/// The prefix of the render-only variables carrying a module's host ports:
/// `HOST_PORT_<ENDPOINT>` (the endpoint id upper-cased, e.g. `HOST_PORT_S3`) for each of its
/// gatewayed endpoints the gateway publishes on its own port, which is the same on the host and
/// in the network, and for each internal endpoint declaring a host port the module publishes
/// itself (shifted by [`PlanCtx::port_offset`](crate::PlanCtx::port_offset)). A store that must
/// recognise its host-side name (`localhost:<port>`) reads it; a module publishing a port
/// renders it as the `ports:` left side.
pub const HOST_PORT_VAR_PREFIX: &str = "HOST_PORT_";

/// The default value injected for [`DATA_ROOT_VAR`]: `./.data`, relative to the compose
/// file's directory.
pub const DATA_ROOT_DEFAULT: &str = "./.data";

/// The inlined baseline catalog: all common local-Lakehouse modules.
///
/// The `object_store` role has two in-stack providers (RustFS and Azurite) and two hosted ones
/// (`aws-s3`, `azure-storage`); the catalog default is RustFS, so the baseline plans the S3
/// wiring out of the box. `relational_db` is the in-stack `postgres` or `hosted-postgres`. An
/// environment uses one provider per role: selecting another one (or preferring it via
/// [`PlanCtx::provider_preference`](crate::PlanCtx::provider_preference)) replaces the default.
pub fn baseline_catalog() -> Catalog {
    baseline_catalog_with(&LocalCredentials::new())
}

/// The [baseline catalog](baseline_catalog), with the in-stack services' credentials taken from
/// `credentials` instead of their fixed development defaults (see [`LocalCredentials`]).
pub fn baseline_catalog_with(credentials: &LocalCredentials) -> Catalog {
    Catalog::from_modules([
        envoy(),
        egress_gateway(),
        authelia(credentials),
        neon_auth(),
        postgres(credentials),
        rustfs(credentials),
        minio_aistor(credentials),
        azurite(),
        hosted_postgres(),
        aws_s3(),
        azure_storage(),
        neon_storage(),
        vast(),
        lakebase(),
        mlflow(),
        databricks_mlflow(),
        unity_catalog(),
        unity_catalog_rs(),
        databricks_unity_catalog(),
        jaeger(),
        headwaters(),
        omnigent(),
        uc_mcp(),
        marimo(),
        puppygraph(),
        rivers(),
        opa(),
        // After `opa`, so `policy = true` keeps picking the gateway's engine.
        olai_pdp(),
    ] as [Arc<dyn Module>; 28])
    .with_default_provider(Role::OBJECT_STORE, "rustfs")
    .with_default_provider(Role::RELATIONAL_DB, "postgres")
    .with_default_provider(Role::EXPERIMENT_TRACKING, "mlflow")
    // Selecting the `data_catalog` capability picks the OSS server.
    .with_default_provider(Role::DATA_CATALOG, "unity-catalog-oss")
    // No coordinate contracts: a provider vends a typed `Connection`, whose variant fields
    // are all mandatory, so completeness is a compile-time guarantee rather than a runtime
    // check.
}

/// `hosted-postgres` — a managed PostgreSQL server (Amazon RDS, Azure Database for
/// PostgreSQL, Neon, …) in place of the in-stack `postgres`. Consumers connect to it directly;
/// its deployment steps create the databases they demand.
fn hosted_postgres() -> Arc<dyn Module> {
    Arc::new(hosted_module(
        "hosted-postgres",
        "postgresql",
        "Hosted Postgres",
        "A managed PostgreSQL server (Neon, RDS, Azure, …); README.md sets it up.",
        "metadata_db",
        HostedKind::Postgres,
        ServiceSpec {
            name: "db".into(),
            role: Role::relational_db(),
            placement: hosted_placement(),
            endpoints: vec![Endpoint::internal("sql", Scheme::Tcp, 5432, None)],
            depends_on: vec![],
            base_path: String::new(),
        },
    ))
}

/// `aws-s3` — Amazon S3 (or an S3-compatible store at an explicit endpoint) in place of an
/// in-stack object store. Its deployment steps create the buckets consumers demand.
fn aws_s3() -> Arc<dyn Module> {
    Arc::new(hosted_module(
        "aws-s3",
        "amazonS3",
        "Amazon S3",
        "Amazon S3 or an S3-compatible store; README.md sets up the buckets.",
        "storage",
        HostedKind::S3,
        ServiceSpec {
            name: "s3".into(),
            role: Role::object_store(),
            placement: hosted_placement(),
            endpoints: vec![Endpoint::internal("s3", Scheme::Https, 443, None)],
            depends_on: vec![],
            base_path: String::new(),
        },
    ))
}

/// `azure-storage` — an Azure storage account (Blob / ADLS Gen2) in place of an in-stack
/// object store. Its deployment steps create the containers consumers demand.
fn azure_storage() -> Arc<dyn Module> {
    Arc::new(hosted_module(
        "azure-storage",
        "azureBlobStorage",
        "Azure Storage",
        "An Azure storage account (Blob / ADLS Gen2); README.md sets it up.",
        "storage",
        HostedKind::AzureBlob,
        ServiceSpec {
            name: "blob".into(),
            role: Role::object_store(),
            placement: hosted_placement(),
            endpoints: vec![Endpoint::internal("blob", Scheme::Https, 443, None)],
            depends_on: vec![],
            base_path: String::new(),
        },
    ))
}

/// `neon-storage` — the object storage of a Neon branch (S3-compatible, path-style) in place
/// of an in-stack object store. Its endpoint and keys come from the branch the environment is
/// bound to: `NEON_S3_ENDPOINT`, `NEON_S3_REGION`, `NEON_S3_ACCESS_KEY_ID` and
/// `NEON_S3_SECRET_ACCESS_KEY`.
fn neon_storage() -> Arc<dyn Module> {
    let mut module = hosted_module(
        "neon-storage",
        "neonObjectStorage",
        "Neon Object Storage",
        "The S3-compatible object storage of a Neon branch; the branch supplies its keys.",
        "storage",
        HostedKind::S3,
        ServiceSpec {
            name: "s3".into(),
            role: Role::object_store(),
            placement: hosted_placement(),
            endpoints: vec![Endpoint::internal("s3", Scheme::Https, 443, None)],
            depends_on: vec![],
            base_path: String::new(),
        },
    );
    module.provides.hosted_default = Some(HostedResource {
        cloud: Some("neon".into()),
        site: None,
        vendor: Some(HostedVendor::Neon),
        connection: HostedConnection::S3 {
            region: "${NEON_S3_REGION}".into(),
            endpoint: Some("${NEON_S3_ENDPOINT}".into()),
            bucket: "{name}".into(),
            access_key_id: "${NEON_S3_ACCESS_KEY_ID}".into(),
            secret_access_key: "${NEON_S3_SECRET_ACCESS_KEY}".into(),
            role_arn: None,
        },
    });
    Arc::new(module)
}

/// `vast` — a VAST Data cluster's S3-compatible DataStore in place of an in-stack object store.
/// It is reached path-style at a tenant's VIP, `VAST_S3_ENDPOINT`, with an S3 user's keys,
/// `VAST_S3_ACCESS_KEY_ID` and `VAST_S3_SECRET_ACCESS_KEY`. Without a `role_arn` Unity Catalog
/// registers it with those keys alone; with one it vends sessions from VAST's STS, which
/// answers only over HTTPS. Its deployment steps create the buckets consumers demand.
fn vast() -> Arc<dyn Module> {
    let mut module = hosted_module(
        "vast",
        "vastDataStore",
        "VAST DataStore",
        "The S3-compatible DataStore of a VAST Data cluster; bring an endpoint and keys.",
        "storage",
        HostedKind::S3,
        ServiceSpec {
            name: "s3".into(),
            role: Role::object_store(),
            placement: hosted_placement(),
            endpoints: vec![Endpoint::internal("s3", Scheme::Https, 443, None)],
            depends_on: vec![],
            base_path: String::new(),
        },
    );
    module.provides.hosted_default = Some(HostedResource {
        cloud: None,
        site: None,
        vendor: Some(HostedVendor::Vast),
        connection: HostedConnection::S3 {
            // VAST signs with any region; `us-east-1` is what clients assume by default.
            region: "us-east-1".into(),
            endpoint: Some("${VAST_S3_ENDPOINT}".into()),
            bucket: "{name}".into(),
            access_key_id: "${VAST_S3_ACCESS_KEY_ID}".into(),
            secret_access_key: "${VAST_S3_SECRET_ACCESS_KEY}".into(),
            role_arn: None,
        },
    });
    Arc::new(module)
}

/// `lakebase` — a Databricks workspace's Lakebase Postgres in place of the in-stack `postgres`.
/// A Databricks App on the same workspace is granted its database through an app resource; a
/// container connects with an OAuth token as its password.
fn lakebase() -> Arc<dyn Module> {
    let mut module = hosted_module(
        "lakebase",
        "lakebase",
        "Lakebase",
        "The Lakebase Postgres of a Databricks workspace; README.md sets up its project.",
        "metadata_db",
        HostedKind::Postgres,
        ServiceSpec {
            name: "db".into(),
            role: Role::relational_db(),
            placement: hosted_placement(),
            endpoints: vec![Endpoint::internal("sql", Scheme::Tcp, 5432, None)],
            depends_on: vec![],
            base_path: String::new(),
        },
    );
    module.provides.hosted_default = Some(HostedResource {
        cloud: Some(DATABRICKS_CLOUD.into()),
        site: None,
        vendor: Some(HostedVendor::DatabricksLakebase),
        connection: HostedConnection::Postgres {
            host: "${LAKEBASE_HOST}".into(),
            port: 5432,
            database: "{name}".into(),
            username: "${LAKEBASE_USER}".into(),
            password: "${LAKEBASE_PASSWORD}".into(),
            ssl_mode: None,
        },
    });
    Arc::new(module)
}

/// A workspace service the environment uses but does not run, reached at `${DATABRICKS_HOST}`
/// (see [`HostedKind::Service`]): one service of `role`, named `service`, with `endpoints`.
#[allow(clippy::too_many_arguments)]
fn databricks_service(
    id: &str,
    model: &str,
    display_name: &str,
    summary: &str,
    category: &str,
    role: Role,
    service: &str,
    endpoints: Vec<Endpoint>,
) -> DataModule {
    let mut module = hosted_module(
        id,
        model,
        display_name,
        summary,
        category,
        HostedKind::Service,
        ServiceSpec {
            name: service.into(),
            role: role.clone(),
            placement: hosted_placement(),
            endpoints,
            depends_on: vec![],
            base_path: String::new(),
        },
    );
    module.provides.hosted_default = Some(HostedResource {
        cloud: Some(DATABRICKS_CLOUD.into()),
        site: None,
        vendor: Some(HostedVendor::DatabricksWorkspace),
        connection: HostedConnection::Service {
            url: "${DATABRICKS_HOST}".into(),
        },
    });
    module.provides.secrets = vec![
        DeclaredSecret::required(
            "DATABRICKS_HOST",
            "The Databricks workspace URL (`https://<workspace>.cloud.databricks.com`).",
        ),
        DeclaredSecret::optional(
            "DATABRICKS_TOKEN",
            "A workspace token for the stack's calls to it (e.g. from `databricks auth token`); \
             it stops working when it expires.",
        ),
    ];
    module
}

/// `databricks-unity-catalog` — a Databricks workspace's Unity Catalog, serving the
/// [`UNITY_CATALOG_API`] in place of a server the stack runs.
fn databricks_unity_catalog() -> Arc<dyn Module> {
    let mut module = databricks_service(
        "databricks-unity-catalog",
        "databricksUnityCatalog",
        "Unity Catalog (Databricks)",
        "The Unity Catalog of a Databricks workspace.",
        "lakehouse",
        Role::data_catalog(),
        UNITY_CATALOG_SERVICE,
        vec![Endpoint::api(
            "rest",
            UNITY_CATALOG_PORT,
            "/api/2.1/unity-catalog",
            Rewrite::Inherit,
        )],
    );
    module.provides.api = Some(UNITY_CATALOG_API.into());
    Arc::new(module)
}

/// `databricks-mlflow` — a Databricks workspace's MLflow tracking server in place of `mlflow`.
fn databricks_mlflow() -> Arc<dyn Module> {
    let mut module = databricks_service(
        "databricks-mlflow",
        "databricksMlflow",
        "MLflow (Databricks)",
        "The MLflow tracking server of a Databricks workspace.",
        "ml",
        Role::experiment_tracking(),
        "mlflow",
        vec![
            Endpoint::api("tracking", 5000, "/api/2.0/mlflow", Rewrite::Inherit),
            Endpoint::api("tracking_v3", 5000, "/api/3.0/mlflow", Rewrite::Inherit),
        ],
    );
    // A client tracks to the workspace it authenticates to (`DATABRICKS_HOST` and a token).
    for (key, value) in [
        ("MLFLOW_TRACKING_URI", "databricks"),
        ("MLFLOW_REGISTRY_URI", "databricks-uc"),
    ] {
        module
            .provides
            .client_env
            .insert(key.into(), ClientValue::literal(value));
    }
    Arc::new(module)
}

/// The deployment steps of a hosted provider of `kind`: create what consumers demand, in the
/// configured vendor's way (see `templates/hosted/`).
fn hosted_steps(kind: HostedKind) -> Vec<DeployStepSpec> {
    match kind {
        HostedKind::Postgres => vec![
            DeployStepSpec::new(
                "server",
                DeployPhase::Provision,
                "{% if hosted.vendor == \"neon\" %}Create the Neon project\
                 {% elif hosted.vendor == \"aws-rds\" %}Create the RDS instance\
                 {% elif hosted.vendor == \"azure-postgres\" %}Create the Azure Postgres server\
                 {% elif hosted.vendor == \"databricks-lakebase\" %}Create the Lakebase project\
                 {% else %}Provide the Postgres server{% endif %}",
                include_str!("../../templates/hosted/postgres.server.md.jinja"),
            )
            .with_script(include_str!(
                "../../templates/hosted/postgres.server.sh.jinja"
            )),
            DeployStepSpec::new(
                "databases",
                DeployPhase::Provision,
                "Create the databases",
                include_str!("../../templates/hosted/postgres.databases.md.jinja"),
            )
            .with_script(include_str!(
                "../../templates/hosted/postgres.databases.sh.jinja"
            )),
        ],
        HostedKind::S3 => vec![
            DeployStepSpec::new(
                "buckets",
                DeployPhase::Provision,
                "Create the buckets",
                include_str!("../../templates/hosted/s3.buckets.md.jinja"),
            )
            .with_script(include_str!("../../templates/hosted/s3.buckets.sh.jinja")),
        ],
        HostedKind::AzureBlob => vec![
            DeployStepSpec::new(
                "storage",
                DeployPhase::Provision,
                "Create the storage account and containers",
                include_str!("../../templates/hosted/azure.storage.md.jinja"),
            )
            .with_script(include_str!(
                "../../templates/hosted/azure.storage.sh.jinja"
            )),
        ],
        // A module hosted on a site brings its own steps (see `plan::site_hosted`).
        HostedKind::Function | HostedKind::App | HostedKind::Service => vec![],
    }
}

/// A hosted provider of `kind`'s role: one service, reached at the configured connection's
/// origin (the planner fills in the placement), nothing to render, and the
/// [steps](hosted_steps) that create its resources. Its template is the kind's default
/// connection; the planner binds the configured one instead.
fn hosted_module(
    id: &str,
    model: &str,
    display_name: &str,
    summary: &str,
    category: &str,
    kind: HostedKind,
    service: ServiceSpec,
) -> DataModule {
    let mut provides = Provides {
        hosted: Some(kind),
        deploy: hosted_steps(kind),
        ..Provides::default()
    };
    // A resource kind vends its connection; a service keeps its service's role.
    let role = match kind.role() {
        Some(role) => {
            provides.resource_kinds.insert(
                role.into(),
                kind.default_connection()
                    .template()
                    .expect("a hosted resource kind binds a connection"),
            );
            role
        }
        None => service.role.as_str(),
    }
    .to_string();
    DataModule {
        id: ModuleId::from(id),
        model: Some(model.into()),
        display_name: Some(display_name.into()),
        summary: Some(summary.into()),
        category: Some(category.into()),
        provider_of: Some(role),
        requires: vec![],
        conflicts_with: vec![],
        needs: vec![],
        service_specs: vec![service],
        provides,
        knobs: vec![],
        renders: BTreeMap::new(),
    }
}

/// A hosted service's placement before planning, which replaces the origin with the
/// configured connection's.
fn hosted_placement() -> Placement {
    Placement::External {
        origin: String::new(),
        site: None,
    }
}

/// The default lakehouse selection: the default category picks (a relational store and
/// an object store) and Unity Catalog as the lakehouse's data catalog. The gateway is not
/// listed: every plan includes it. Other modules (ml, query engine, observability, ...)
/// are opt-in.
pub fn baseline_selection() -> crate::plan::Selection {
    crate::plan::Selection::modules(["postgres", "rustfs", "unity-catalog-oss"])
}

/// A container-placed service.
fn container(service: &str) -> Placement {
    Placement::Container {
        service: service.to_string(),
    }
}

/// A [`RenderSpec`] (MiniJinja) carrying just a compose fragment (no extra
/// files). Every module's fragment is rendered against the typed [`RenderCtx`](crate::RenderCtx),
/// so it reads plan-resolved values (`{{ env.X }}`, `{{ connections.* }}`) directly.
fn template(text: &str) -> RenderSpec {
    RenderSpec {
        fragment: text.to_string(),
        files: vec![],
    }
}

/// A [`RenderSpec`] carrying a fragment plus mounted config files. Each
/// file's `path` is module-relative (the planner roots it under `modules/<id>/`), and each
/// file template is rendered against the same [`RenderCtx`](crate::RenderCtx) as the fragment.
fn template_with_files(text: &str, files: Vec<RenderFile>) -> RenderSpec {
    RenderSpec {
        fragment: text.to_string(),
        files,
    }
}

/// A module's renderings for both built-in targets: `compose`, and a Kubernetes values
/// fragment mounting the same files (see [`render::kubernetes`](crate::render::kubernetes)).
fn with_kubernetes(compose: RenderSpec, kubernetes: &str) -> BTreeMap<TargetId, RenderSpec> {
    let kube = RenderSpec {
        fragment: kubernetes.to_string(),
        files: compose.files.clone(),
    };
    BTreeMap::from([
        (TargetId::compose(), compose),
        (TargetId::kubernetes(), kube),
    ])
}

/// A generated credential-bearing file loaded through Compose `env_file`.
fn sensitive_file(path: &str, contents: &str) -> RenderFile {
    RenderFile {
        path: path.into(),
        contents: contents.into(),
        alias: None,
        sensitive: true,
        secret_alias: None,
        at_root: false,
        preserve: false,
        moved_from: None,
    }
}

/// A generated credential-bearing file declared as a top-level Compose secret.
fn secret_file(path: &str, alias: &str, contents: &str) -> RenderFile {
    RenderFile {
        path: path.into(),
        contents: contents.into(),
        alias: None,
        sensitive: true,
        secret_alias: Some(alias.into()),
        at_root: false,
        preserve: false,
        moved_from: None,
    }
}

/// A generated, non-secret file declared as a top-level Compose config.
fn config_file(path: &str, alias: &str, contents: &str) -> RenderFile {
    RenderFile {
        path: path.into(),
        contents: contents.into(),
        alias: Some(alias.into()),
        sensitive: false,
        secret_alias: None,
        at_root: false,
        preserve: false,
        moved_from: None,
    }
}

/// An operator-owned config file: written beside `compose.yaml` on first render and never
/// overwritten (`preserve`), so local edits survive re-renders.
fn operator_file(path: &str, alias: &str, contents: &str) -> RenderFile {
    RenderFile {
        at_root: true,
        preserve: true,
        moved_from: None,
        ..config_file(path, alias, contents)
    }
}

/// The help of every container image knob.
const IMAGE_HELP: &str = "Container image reference (repository:tag or digest). Override to pin or \
     test a different release.";

/// An advanced string knob: `default` is `None` when it has none, and `legacy` is an accepted
/// SCREAMING_SNAKE override alias (the old env-var name).
fn string_knob(
    key: &str,
    title: &str,
    default: Option<&str>,
    help: &str,
    legacy: Option<&str>,
) -> Knob {
    Knob {
        key: key.into(),
        title: Some(title.into()),
        kind: KnobKind::String,
        default: default.map(Into::into),
        required: false,
        help: Some(help.into()),
        aliases: legacy.into_iter().map(Into::into).collect(),
        advanced: true,
    }
}

/// `envoy` — the single-port gateway. Its one endpoint is
/// [`Internal`](crate::RouteIntent::Internal): the gateway is the surface, and its listening
/// port comes from [`PlanCtx`](crate::PlanCtx), not from a routed endpoint. Its rendered Envoy
/// bootstrap config is a planner-emitted artifact, not part of this fragment (which only
/// declares the container that mounts it).
///
/// When a module declares [`impersonated_hosts`](crate::Provides::impersonated_hosts), the
/// fragment also adds those hosts as network aliases and a one-shot that mints the local CA
/// the gateway's TLS listener presents.
///
/// Every environment runs it unless the gateway is turned off: the planner adds the
/// `gateway`-role provider whether or not it was selected (and, without a gateway, only for a
/// module that emulates public hostnames). It integrates with the identity, policy and
/// observability [platform features](crate::PlatformFeature): the planner and the Envoy renderer
/// wire their providers in (the `ext_authz` filters, the OpenTelemetry tracer), so its knobs
/// are its images and whether the admin port is published.
fn envoy() -> Arc<dyn Module> {
    let provides = Provides {
        // Mints the local CA and leaf certificate when a module impersonates a public host.
        helpers: vec![HelperService::init("gateway-certs")],
        // The gateway enforces sign-in and policy for everything behind it, and traces every
        // request it forwards.
        integrations: vec![
            IntegrationSpec::new(
                PlatformFeature::Identity,
                &[protocol::FORWARD_AUTH, protocol::OIDC_JWT],
            ),
            IntegrationSpec::new(PlatformFeature::Policy, &[protocol::ENVOY_EXT_AUTHZ_GRPC])
                .requiring(&[PlatformFeature::Identity]),
            IntegrationSpec::new(PlatformFeature::Observability, &[protocol::OTLP_GRPC]),
        ],
        ..Provides::default()
    };
    Arc::new(DataModule {
        id: ModuleId::from("envoy"),
        model: Some("envoy".into()),
        display_name: Some("Envoy".into()),
        summary: Some("Single-port gateway, Databricks-shaped URL rewrites.".into()),
        category: Some("gateway".into()),
        provider_of: Some(Role::GATEWAY.into()),
        requires: vec![],
        conflicts_with: vec![],
        needs: vec![],
        service_specs: vec![ServiceSpec {
            name: "envoy".into(),
            role: Role::gateway(),
            placement: container("envoy"),
            endpoints: vec![Endpoint::internal("http", Scheme::Http, 10000, Some(9080))],
            depends_on: vec![],
            base_path: String::new(),
        }],
        provides,
        knobs: vec![
            string_knob(
                "image",
                "Envoy image",
                Some(images::ENVOY),
                IMAGE_HELP,
                Some("ENVOY_IMAGE"),
            ),
            string_knob(
                "certs_image",
                "Certificate minting image",
                Some(images::CERTS),
                IMAGE_HELP,
                Some("GATEWAY_CERTS_IMAGE"),
            ),
            Knob {
                key: "publish_admin".into(),
                title: Some("Publish the admin port".into()),
                kind: KnobKind::Bool,
                default: Some("true".into()),
                required: false,
                help: Some(
                    "Publish Envoy's admin endpoint (`gateway_admin_port`) on the host. The \
                     gateway still serves it in-network when off."
                        .into(),
                ),
                aliases: vec![],
                advanced: true,
            },
        ],
        // The certificate script renders only when the gateway emulates public hostnames
        // (`tls` is set); otherwise it is empty and dropped.
        renders: with_kubernetes(
            template_with_files(
                include_str!("../../templates/gateway/compose.yaml.jinja"),
                vec![config_file(
                    "certs.sh",
                    "gateway_certs_script",
                    include_str!("../../templates/gateway/certs.sh.jinja"),
                )],
            ),
            include_str!("../../templates/gateway/kubernetes.values.yaml.jinja"),
        ),
    })
}

/// `egress-gateway` — the Envoy the environment's services reach outside upstreams through,
/// which adds each route's credential to every request, and the secret server that hands it
/// those credentials over SDS (see [`plan::egress`](crate::plan::egress)).
///
/// The planner adds it when the selection has egress routes, or when a module declares an
/// outside endpoint with an [injected credential](crate::Endpoint::inject_credential); it is
/// never picked. Neither service publishes a port or joins the mesh, and Envoy's admin binds
/// its loopback. Its Envoy bootstrap and the secret server's configuration render from the
/// plan's routes and name secrets, never values.
fn egress_gateway() -> Arc<dyn Module> {
    Arc::new(DataModule {
        id: ModuleId::from("egress-gateway"),
        model: Some("envoy".into()),
        display_name: Some("Egress gateway".into()),
        summary: Some(
            "Reaches upstreams outside the environment and adds their credentials, so no \
             caller holds them."
                .into(),
        ),
        category: Some("gateway".into()),
        provider_of: Some(Role::EGRESS.into()),
        requires: vec![],
        conflicts_with: vec![],
        needs: vec![],
        service_specs: vec![
            ServiceSpec {
                name: crate::plan::egress::EGRESS_SERVICE.into(),
                role: Role::egress(),
                placement: container(crate::plan::egress::EGRESS_SERVICE),
                endpoints: vec![],
                depends_on: vec![],
                base_path: String::new(),
            },
            ServiceSpec {
                name: crate::plan::egress::SECRET_SERVER_SERVICE.into(),
                role: Role::egress(),
                placement: container(crate::plan::egress::SECRET_SERVER_SERVICE),
                endpoints: vec![],
                depends_on: vec![],
                base_path: String::new(),
            },
        ],
        provides: Provides::default(),
        knobs: vec![
            string_knob(
                "image",
                "Envoy image",
                Some(images::EGRESS_ENVOY),
                IMAGE_HELP,
                None,
            ),
            string_knob(
                "secret_server_image",
                "Secret server image",
                Some(images::SECRET_SERVER),
                IMAGE_HELP,
                None,
            ),
        ],
        renders: template_with_files(
            include_str!("../../templates/modules/egress-gateway/compose.yaml.jinja"),
            vec![
                config_file(
                    "envoy.yaml",
                    "egress_envoy_config",
                    include_str!("../../templates/modules/egress-gateway/envoy.yaml.jinja"),
                ),
                config_file(
                    "secret-server.yaml",
                    "secret_server_config",
                    include_str!("../../templates/modules/egress-gateway/secret-server.yaml.jinja"),
                ),
            ],
        )
        .for_compose(),
    })
}

/// The variables Authelia's OpenID Connect provider reads: the key its OAuth state is signed with,
/// its clients' secrets, and the key the gateway signs its session cookies with. All minted, and
/// passed to the containers by name (never written to the render). Not `AUTHELIA_*`: Authelia
/// refuses environment variables with its prefix it doesn't know.
const AUTHELIA_OIDC_HMAC_SECRET_VAR: &str = "OIDC_HMAC_SECRET";
const AUTHELIA_GATEWAY_CLIENT_SECRET_VAR: &str = "OIDC_GATEWAY_CLIENT_SECRET";
const AUTHELIA_SERVICE_CLIENT_SECRET_VAR: &str = "OIDC_SERVICE_CLIENT_SECRET";
const AUTHELIA_COOKIE_KEY_VAR: &str = "OIDC_COOKIE_KEY";
/// Authelia's OpenID Connect clients: the gateway's (authorization code) and the service one
/// (client credentials).
const AUTHELIA_GATEWAY_CLIENT: &str = "trestle-gateway";
const AUTHELIA_SERVICE_CLIENT: &str = "trestle-service";
/// The one-shot that mints the key Authelia signs its tokens with.
const AUTHELIA_KEYS: &str = "authelia-keys";

/// `authelia` — the bundled identity provider, pulled in by
/// the [identity](crate::PlatformFeature::Identity) platform feature (it is not part of the default
/// selection and rides in only when sign-in is on). The gateway waits for it to be healthy. Self-contained for the showcase: a file-based user
/// database and local, on-disk storage — no external database.
///
/// It is an OpenID Connect provider ([`OIDC_JWT`](protocol::OIDC_JWT)), which the gateway signs
/// browsers in with: the authorization code flow, JWT access tokens (RS256, with the user's
/// `email`, `preferred_username` and `groups`), checked on every request. Its issuer is
/// `<gateway origin>/authelia`: the gateway routes its pages there, and holds the origin's name in
/// the network, so services in the stack (Unity Catalog) verify the same tokens at the same URL.
/// A second, client-credentials client signs services in. It still serves forward-auth
/// ([`FORWARD_AUTH`](protocol::FORWARD_AUTH)) too.
///
/// Its single endpoint is [`Internal`](crate::model::endpoint::RouteIntent::Internal): the gateway
/// reaches it in-network on port 9091, and browsers through the gateway, so it needs no
/// host-published port. Two mounted files carry its config (`configuration.yml`) and the demo
/// user database (`users.yml`); both render against the typed [`RenderCtx`](crate::RenderCtx)
/// like every other fragment. Its deployment step tells the operator how to manage users.
fn authelia(credentials: &LocalCredentials) -> Arc<dyn Module> {
    // Authelia's HTTP `ext_authz` endpoint path. Declared here (catalog data), not in the
    // planner, so the planner stays free of implementation names: the planner reads it back via
    // [`EXT_AUTHZ_PATH_EXTRA`](crate::plan::EXT_AUTHZ_PATH_EXTRA) off the resolved provider.
    let mut provides = Provides::default();
    // Authelia serves its whole surface under `/authelia` (see configuration.yml), so the
    // ext_authz endpoint the gateway posts to is path-prefixed too.
    provides.extras.insert(
        crate::plan::EXT_AUTHZ_PATH_EXTRA.into(),
        "/authelia/api/authz/ext-authz/".into(),
    );
    // OpenID Connect first: the gateway signs in with it. Forward-auth (`ext_authz` over HTTP)
    // stays on offer.
    provides.protocols = vec![
        ProtocolOffer::new(protocol::OIDC_JWT, "http"),
        ProtocolOffer::new(protocol::FORWARD_AUTH, "http"),
    ];
    {
        use crate::plan::{
            GATEWAY_ORIGIN_REF, OIDC_AUDIENCES_EXTRA, OIDC_AUTHORIZATION_ENDPOINT_EXTRA,
            OIDC_CLAIM_HEADERS_EXTRA, OIDC_CLIENT_ID_EXTRA, OIDC_CLIENT_SECRET_VAR_EXTRA,
            OIDC_HMAC_SECRET_VAR_EXTRA, OIDC_ISSUER_EXTRA, OIDC_JWKS_URI_EXTRA, OIDC_SCOPES_EXTRA,
            OIDC_SERVICE_CLIENT_ID_EXTRA, OIDC_SERVICE_CLIENT_SECRET_VAR_EXTRA,
            OIDC_SIGNING_ALG_EXTRA, OIDC_TOKEN_ENDPOINT_EXTRA, OIDC_USERS_CONFIG_EXTRA,
        };
        // Authelia serves under `/authelia` on the gateway's origin (see configuration.yml).
        let issuer = format!("{GATEWAY_ORIGIN_REF}/authelia");
        provides.extras.extend(
            [
                (OIDC_ISSUER_EXTRA, issuer.clone()),
                (OIDC_JWKS_URI_EXTRA, format!("{issuer}/jwks.json")),
                (
                    OIDC_AUTHORIZATION_ENDPOINT_EXTRA,
                    format!("{issuer}/api/oidc/authorization"),
                ),
                (
                    OIDC_TOKEN_ENDPOINT_EXTRA,
                    format!("{issuer}/api/oidc/token"),
                ),
                (OIDC_CLIENT_ID_EXTRA, AUTHELIA_GATEWAY_CLIENT.to_string()),
                (
                    OIDC_CLIENT_SECRET_VAR_EXTRA,
                    AUTHELIA_GATEWAY_CLIENT_SECRET_VAR.to_string(),
                ),
                (
                    OIDC_HMAC_SECRET_VAR_EXTRA,
                    AUTHELIA_COOKIE_KEY_VAR.to_string(),
                ),
                // The tokens are for the stack: its gateway's origin.
                (OIDC_AUDIENCES_EXTRA, GATEWAY_ORIGIN_REF.to_string()),
                (
                    OIDC_SCOPES_EXTRA,
                    "openid profile email groups trestle".to_string(),
                ),
                // The access tokens carry the user (see configuration.yml's claims policy).
                (
                    OIDC_CLAIM_HEADERS_EXTRA,
                    "Remote-User=preferred_username,Remote-Email=email,Remote-Name=name,\
                     Remote-Groups=groups_csv"
                        .to_string(),
                ),
                (OIDC_SIGNING_ALG_EXTRA, "RS256".to_string()),
                (
                    OIDC_SERVICE_CLIENT_ID_EXTRA,
                    AUTHELIA_SERVICE_CLIENT.to_string(),
                ),
                (
                    OIDC_SERVICE_CLIENT_SECRET_VAR_EXTRA,
                    AUTHELIA_SERVICE_CLIENT_SECRET_VAR.to_string(),
                ),
                (OIDC_USERS_CONFIG_EXTRA, "authelia_users".to_string()),
            ]
            .map(|(k, v)| (k.to_string(), v)),
        );
    }
    provides.secrets = vec![
        DeclaredSecret::required(
            AUTHELIA_OIDC_HMAC_SECRET_VAR,
            "The key Authelia signs its OpenID Connect state with. Any random string, generated \
             once and kept.",
        )
        .minted(),
        DeclaredSecret::required(
            AUTHELIA_GATEWAY_CLIENT_SECRET_VAR,
            "The secret of the gateway's OpenID Connect client at Authelia. Any random string, \
             generated once and kept.",
        )
        .minted(),
        DeclaredSecret::required(
            AUTHELIA_SERVICE_CLIENT_SECRET_VAR,
            "The secret of Authelia's client-credentials client, which scripts and jobs sign in \
             with as a service. Any random string, generated once and kept.",
        )
        .minted(),
        DeclaredSecret::required(
            AUTHELIA_COOKIE_KEY_VAR,
            "The key the gateway signs its sign-in cookies with. Any random string, generated \
             once and kept.",
        )
        .minted(),
    ];
    // Mints the token-signing key once, into a volume.
    provides.helpers = vec![HelperService::init(AUTHELIA_KEYS)];
    // The gateway must not accept requests before it can check them.
    provides.ready_gate = Some(ReadyGate {
        service: "authelia".into(),
        readiness: Readiness::Healthy,
    });
    // Whoever deploys the stack replaces the demo account before sharing it.
    provides.deploy = vec![DeployStepSpec::new(
        "accounts",
        DeployPhase::Configure,
        "Review the sign-in accounts",
        include_str!("../../templates/gateway/authelia.accounts.md.jinja"),
    )];
    Arc::new(DataModule {
        id: ModuleId::from("authelia"),
        model: Some("authelia".into()),
        display_name: Some("Authelia".into()),
        summary: Some(
            "OpenID Connect sign-in for the gateway and the stack's services (file-based users)."
                .into(),
        ),
        category: Some("gateway".into()),
        provider_of: Some(Role::AUTH.into()),
        // No `requires`: the gateway is located by role, not id, so an id edge would break a
        // catalog with a differently-named gateway. Runtime ordering is the gateway fragment's
        // `depends_on: authelia` (Envoy waits on auth), which is the real dependency direction.
        requires: vec![],
        conflicts_with: vec![],
        needs: vec![],
        service_specs: vec![ServiceSpec {
            name: "authelia".into(),
            role: Role::auth(),
            placement: container("authelia"),
            // Internal: Envoy talks to it via the `authelia` cluster (ext_authz); the portal
            // UI is reached through the gateway's redirect, so no host port is published. The
            // planner derives the ext_authz cluster's host/port from this endpoint.
            endpoints: vec![Endpoint::internal("http", Scheme::Http, 9091, None)],
            depends_on: vec![],
            base_path: String::new(),
        }],
        provides,
        knobs: vec![string_knob(
            "image",
            "Authelia image",
            Some(images::AUTHELIA),
            IMAGE_HELP,
            Some("AUTHELIA_IMAGE"),
        )],
        renders: template_with_files(
            include_str!("../../templates/gateway/authelia.compose.yaml.jinja"),
            vec![
                config_file(
                    "configuration.yml",
                    "authelia_config",
                    include_str!("../../templates/gateway/authelia.configuration.yml.jinja"),
                ),
                // Operator-owned local accounts, explained by the module's deployment step. Seeded
                // once (`preserve`) so later renders leave edits alone. Older renders wrote it
                // at the environment root; the writer moves that copy here.
                RenderFile {
                    preserve: true,
                    moved_from: Some("users.yml".into()),
                    ..config_file(
                        "users.yml",
                        "authelia_users",
                        include_str!("../../templates/gateway/authelia.users.yml.jinja"),
                    )
                },
                sensitive_file(
                    ".env/authelia.env",
                    include_str!("../../templates/gateway/authelia.env.jinja"),
                ),
                secret_file(
                    "secrets/session_secret",
                    "authelia_session_secret",
                    &format!(
                        "{}\n",
                        credentials.get(credentials::AUTHELIA_SESSION_SECRET)
                    ),
                ),
                secret_file(
                    "secrets/storage_encryption_key",
                    "authelia_storage_encryption_key",
                    &format!(
                        "{}\n",
                        credentials.get(credentials::AUTHELIA_STORAGE_ENCRYPTION_KEY)
                    ),
                ),
                secret_file(
                    "secrets/jwt_secret",
                    "authelia_jwt_secret",
                    &format!("{}\n", credentials.get(credentials::AUTHELIA_JWT_SECRET)),
                ),
            ],
        )
        .for_compose(),
    })
}

/// The variables `neon-auth` reads, which binding a Neon branch supplies (its Neon Auth's URL,
/// the tokens' issuer, and their JWKS) or the deploy step saves (the gateway's client).
const NEON_AUTH_BASE_URL_VAR: &str = "NEON_AUTH_BASE_URL";
const NEON_AUTH_JWKS_URL_VAR: &str = "NEON_AUTH_JWKS_URL";
const NEON_AUTH_CLIENT_ID_VAR: &str = "NEON_AUTH_CLIENT_ID";
const NEON_AUTH_CLIENT_SECRET_VAR: &str = "NEON_AUTH_CLIENT_SECRET";
/// The key the gateway signs its session cookies with.
const NEON_AUTH_COOKIE_KEY_VAR: &str = "NEON_AUTH_COOKIE_KEY";

/// `neon-auth` — sign-in with a Neon branch's Neon Auth (Managed Better Auth), the identity the
/// branch's Neon Functions authenticate callers with. It runs nothing in the stack: the gateway
/// signs browsers in through the branch's OAuth server (authorization code flow, one client per
/// environment, its redirect on the gateway), verifies every request's JWT against the branch's
/// JWKS, and forwards the token, so a service behind it calls a function as the same user.
///
/// The OAuth server, its sign-in and consent pages and the functions' resources come with the
/// branch's release deploy (`trestle deploy`); the module's deploy step registers the
/// gateway's client. Binding the branch (`trestle up --neon-branch`) supplies its Neon Auth's
/// URLs. The identity provider of an environment that runs partly on Neon unless another is
/// chosen.
fn neon_auth() -> Arc<dyn Module> {
    use crate::plan::{
        OIDC_AUTHORIZATION_ENDPOINT_EXTRA, OIDC_CLIENT_ID_EXTRA, OIDC_CLIENT_SECRET_VAR_EXTRA,
        OIDC_HMAC_SECRET_VAR_EXTRA, OIDC_ISSUER_EXTRA, OIDC_JWKS_URI_EXTRA, OIDC_SIGNING_ALG_EXTRA,
        OIDC_TOKEN_ENDPOINT_EXTRA,
    };
    let base = format!("${{{NEON_AUTH_BASE_URL_VAR}}}");
    let mut provides = Provides {
        // Served by the branch, at the addresses below: no endpoint in the stack.
        protocols: vec![ProtocolOffer::new(protocol::OIDC_JWT, "")],
        secrets: vec![
            DeclaredSecret::required(
                NEON_AUTH_CLIENT_SECRET_VAR,
                "The secret of the gateway's Neon Auth OAuth client, which the deploy step \
                 creates and saves.",
            ),
            DeclaredSecret::required(
                NEON_AUTH_COOKIE_KEY_VAR,
                "The key the gateway signs its sign-in cookies with. Any random string, \
                 generated once and kept.",
            )
            .minted(),
        ],
        deploy: vec![
            DeployStepSpec::new(
                "client",
                DeployPhase::Configure,
                "Register the gateway with Neon Auth",
                include_str!("../../templates/hosted/neon-auth.client.md.jinja"),
            )
            .with_script(include_str!(
                "../../templates/hosted/neon-auth.client.sh.jinja"
            )),
        ],
        ..Provides::default()
    };
    provides.extras.extend(
        [
            (OIDC_ISSUER_EXTRA, base.clone()),
            (
                OIDC_JWKS_URI_EXTRA,
                format!("${{{NEON_AUTH_JWKS_URL_VAR}}}"),
            ),
            (
                OIDC_AUTHORIZATION_ENDPOINT_EXTRA,
                format!("{base}/oauth2/authorize"),
            ),
            (OIDC_TOKEN_ENDPOINT_EXTRA, format!("{base}/oauth2/token")),
            (
                OIDC_CLIENT_ID_EXTRA,
                format!("${{{NEON_AUTH_CLIENT_ID_VAR}}}"),
            ),
            (
                OIDC_CLIENT_SECRET_VAR_EXTRA,
                NEON_AUTH_CLIENT_SECRET_VAR.to_string(),
            ),
            (
                OIDC_HMAC_SECRET_VAR_EXTRA,
                NEON_AUTH_COOKIE_KEY_VAR.to_string(),
            ),
            (OIDC_SIGNING_ALG_EXTRA, "EdDSA".to_string()),
        ]
        .map(|(k, v)| (k.to_string(), v)),
    );
    Arc::new(DataModule {
        id: ModuleId::from(crate::plan::NEON_AUTH_MODULE),
        model: Some("neonAuth".into()),
        display_name: Some("Neon Auth".into()),
        summary: Some(
            "Sign-in with a Neon branch's Neon Auth, the identity its functions check; the \
             gateway verifies and forwards its tokens."
                .into(),
        ),
        category: Some("gateway".into()),
        provider_of: Some(Role::AUTH.into()),
        requires: vec![],
        conflicts_with: vec![],
        needs: vec![],
        service_specs: vec![],
        provides,
        knobs: vec![],
        renders: BTreeMap::new(),
    })
}

/// `postgres` — the relational store. Internal-only (a database port is
/// never on the gateway surface).
fn postgres(credentials: &LocalCredentials) -> Arc<dyn Module> {
    let mut provides = Provides::default();
    // The Postgres container reads these to initialize on first boot, so they stay in `.env`.
    // (Ports are written concretely in the fragment, so no `*_PORT` var is needed.)
    //
    // The password is the catalog's local credential (a fixed dev value unless the consumer
    // supplies one), not an override surface: the connection URL below bakes it concretely,
    // and consumers (MLflow, UC) embed that resolved connection. Editing `POSTGRES_PASSWORD`
    // in `.env` would re-credential the container but NOT repoint those consumers, so they
    // must move together.
    let password = credentials.get(credentials::POSTGRES_PASSWORD);
    for (k, v) in [
        ("POSTGRES_USER", "postgres"),
        ("POSTGRES_PASSWORD", password),
        ("POSTGRES_DB", "postgres"),
    ] {
        provides.env_vars.insert(k.into(), v.into());
    }
    // Provisions `relational_db` resources; vends a typed relational connection. The
    // resource-kind key matches the service's role (`relational_db`) — one identity, so
    // role-exclusivity keys off the same name. The credential is folded into the URL,
    // concretely (matching the container's configured user and password) — no compose
    // `${VAR}` fallback for a consumer to resolve at run time.
    provides.resource_kinds.insert(
        Role::RELATIONAL_DB.into(),
        ConnectionTemplate(Connection::postgres(
            "db", 5432, "{name}", "postgres", password,
        )),
    );
    // A consumer that demands `relational_db` should wait for the `db` service to be healthy.
    provides.ready_gate = Some(ReadyGate {
        service: "db".into(),
        readiness: Readiness::Healthy,
    });
    Arc::new(DataModule {
        id: ModuleId::from("postgres"),
        model: Some("postgresql".into()),
        display_name: Some("Postgres".into()),
        summary: Some("Postgres 16; auto-creates DBs other modules declare.".into()),
        category: Some("metadata_db".into()),
        provider_of: Some(Role::RELATIONAL_DB.into()),
        requires: vec![],
        conflicts_with: vec![],
        needs: vec![],
        service_specs: vec![ServiceSpec {
            name: "db".into(),
            role: Role::relational_db(),
            placement: container("db"),
            endpoints: vec![Endpoint::internal("sql", Scheme::Tcp, 5432, Some(5432))],
            depends_on: vec![],
            base_path: String::new(),
        }],
        provides,
        knobs: vec![
            string_knob(
                "image",
                "Postgres image",
                Some(images::POSTGRES),
                IMAGE_HELP,
                Some("POSTGRES_IMAGE"),
            ),
            Knob {
                key: "data".into(),
                title: Some("Data storage".into()),
                kind: KnobKind::Enum {
                    options: vec!["bind".into(), "volume".into()],
                },
                default: Some("bind".into()),
                required: false,
                help: Some(
                    "`bind` keeps the data under the environment's data root \
                     ({{ env.DATA_ROOT }}/postgres, survives `docker compose down -v`); \
                     `volume` uses a named Docker volume, so `docker compose down -v` resets \
                     the database."
                        .into(),
                ),
                aliases: vec![],
                advanced: true,
            },
        ],
        renders: with_kubernetes(
            template_with_files(
                include_str!("../../templates/modules/postgres/compose.yaml.jinja"),
                vec![
                    // Rendered from the databases the planner hands the provider via
                    // `RenderCtx.objects`; co-located under `modules/postgres/` and mounted into
                    // `/docker-entrypoint-initdb.d/` via the `postgres_init` config alias.
                    config_file(
                        "init-databases.sh",
                        "postgres_init",
                        include_str!("../../templates/modules/postgres/init-databases.sh.jinja"),
                    ),
                    sensitive_file(
                        ".env/db.env",
                        include_str!("../../templates/modules/postgres/db.env.jinja"),
                    ),
                    secret_file(
                        "secrets/postgres_password",
                        "postgres_password",
                        &format!("{password}\n"),
                    ),
                ],
            ),
            include_str!("../../templates/modules/postgres/kubernetes.values.yaml.jinja"),
        ),
    })
}

/// `rustfs` — the S3-compatible object store, with STS. Reached by SDKs through the
/// gateway's dedicated listener, like any gatewayed store. Its fragment iterates the buckets
/// it provisions (`objects`) to build the one-shot init.
///
/// By default the store is reached as itself ([`Module::s3_compatible_in`]): one endpoint,
/// `http://s3.<label>.localhost:<port>`, that containers and the host both resolve, path-style,
/// with RustFS's own STS behind it. Unity Catalog 0.8 vends path-scoped credentials from it
/// directly.
///
/// With `emulate_aws = true`, RustFS instead answers the real AWS S3/STS hostnames inside the
/// compose network, through the gateway's TLS listener ([`Provides::impersonated_hosts`]).
/// That is for clients that only call AWS, like Unity Catalog with an `aws_iam_role`
/// credential: it calls `https://sts.<region>.amazonaws.com` to vend credentials, so the
/// store must look like AWS to it. An STS shim sits in front of RustFS because RustFS rejects
/// the session policies such clients send (see `templates/modules/rustfs/compose.yaml.jinja`).
fn rustfs(credentials: &LocalCredentials) -> Arc<dyn Module> {
    // The root credentials, used by the bucket init, the STS shim, and every consumer of the
    // store.
    let access_key = credentials.get(credentials::RUSTFS_ACCESS_KEY);
    let secret_key = credentials.get(credentials::RUSTFS_SECRET_KEY);
    let mut provides = Provides {
        helpers: vec![
            HelperService::sidecar("sts-shim"),
            HelperService::init("rustfs-init"),
        ],
        ..Provides::default()
    };
    // No env vars are declared here: the S3 credentials (`AWS_ACCESS_KEY_ID` /
    // `AWS_SECRET_ACCESS_KEY` / `AWS_DEFAULT_REGION`) are derived from the typed S3 credential
    // below (via `Connection::standard_env`), so they are stated once and enter `.env` only
    // when RustFS is the chosen object_store — no `AWS_*` leak under an Azure provider.
    provides.resource_kinds.insert(
        Role::OBJECT_STORE.into(),
        ConnectionTemplate(Connection::ObjectStore {
            uri: "s3://{name}".into(),
            bucket: "{name}".into(),
            // The in-network direct address. Because the `s3` endpoint is `Gatewayed`, the
            // planner rewrites this to the store's dedicated gateway listener once it allocates
            // it, so consumers reach it via Envoy. On compose, an S3-compatible store is then
            // named `s3.<label>.localhost`, with or without a gateway (see
            // `Endpoint::shared_host`).
            endpoint: "http://rustfs:9000".into(),
            credential: ObjectStoreCredential::S3 {
                access_key_id: access_key.into(),
                secret_access_key: secret_key.into(),
                region: "us-east-1".into(),
                // RustFS ignores the role; any well-formed ARN lets a consumer AssumeRole.
                role_arn: Some("arn:aws:iam::000000000000:role/local-storage".into()),
            },
            tls_trust: None,
            s3_compatible: false,
        }),
    );
    // A consumer that demands `object_store` should wait for the one-shot bucket init to
    // finish (the buckets it needs exist only after `rustfs-init` completes).
    provides.ready_gate = Some(ReadyGate {
        service: "rustfs-init".into(),
        readiness: Readiness::CompletedSuccessfully,
    });
    // Clients get the store's coordinates only — never its root keys. They read and write
    // with temporary credentials Unity Catalog vends for a table or volume.
    provides.client_env.insert(
        "AWS_ENDPOINT_URL_S3".into(),
        ClientValue::endpoint("rustfs", "s3", UrlPart::Full),
    );
    provides
        .client_env
        .insert("AWS_REGION".into(), ClientValue::literal("us-east-1"));
    // The AWS hostnames clients without an endpoint override call. Virtual-hosted bucket names
    // are listed per provisioned bucket (`{name}`).
    let sts = |host: &str| ImpersonatedHost {
        host: host.into(),
        service: "sts-shim".into(),
        port: 8080,
        response_headers: BTreeMap::new(),
    };
    let s3 = |host: &str| ImpersonatedHost {
        host: host.into(),
        service: "rustfs".into(),
        port: 9000,
        // UC (0.7 and later) reads an AWS bucket's region from this header before it vends table
        // credentials; real S3 sends it on every response, RustFS doesn't.
        response_headers: [("x-amz-bucket-region".into(), "us-east-1".into())].into(),
    };
    provides.impersonated_hosts = vec![
        sts("sts.amazonaws.com"),
        sts("sts.us-east-1.amazonaws.com"),
        s3("s3.amazonaws.com"),
        s3("s3.us-east-1.amazonaws.com"),
        s3("{name}.s3.amazonaws.com"),
        s3("{name}.s3.us-east-1.amazonaws.com"),
    ];
    Arc::new(Rustfs(DataModule {
        id: ModuleId::from("rustfs"),
        model: Some("rustfs".into()),
        display_name: Some("RustFS".into()),
        summary: Some(
            "Self-hosted S3-compatible object store with STS; can also answer the AWS S3/STS \
             hostnames in-network."
                .into(),
        ),
        category: Some("storage".into()),
        provider_of: Some(Role::OBJECT_STORE.into()),
        requires: vec![],
        conflicts_with: vec![],
        needs: vec![],
        service_specs: vec![ServiceSpec {
            name: "rustfs".into(),
            role: Role::object_store(),
            placement: container("rustfs"),
            // No raw host port: the store is reached through the gateway on its own dedicated
            // listener (Gatewayed), not a direct compose `ports:` publish. S3 clients (MLflow's
            // artifact store, before an upload) look a bucket's region up with HeadBucket and
            // read it from this header, which real S3 sends even on a 403 and RustFS never does.
            endpoints: vec![
                Endpoint::gatewayed("s3", 9000).response_header("x-amz-bucket-region", "us-east-1"),
            ],
            depends_on: vec![],
            base_path: String::new(),
        }],
        provides,
        knobs: vec![
            string_knob(
                "image",
                "RustFS image",
                Some(images::RUSTFS),
                IMAGE_HELP,
                Some("RUSTFS_IMAGE"),
            ),
            string_knob(
                "init_image",
                "RustFS init image",
                Some(images::RUSTFS_INIT),
                IMAGE_HELP,
                Some("RUSTFS_INIT_IMAGE"),
            ),
            string_knob(
                "sts_shim_image",
                "STS shim image",
                Some(images::STS_SHIM),
                IMAGE_HELP,
                Some("STS_SHIM_IMAGE"),
            ),
            Knob {
                key: "emulate_aws".into(),
                title: Some("Emulate AWS".into()),
                kind: KnobKind::Bool,
                // Follows the stack (see `Rustfs::complete_knobs_in`).
                default: None,
                required: false,
                help: Some(
                    "Also answer the AWS S3 and STS hostnames in-network (a local CA, plus an \
                     STS shim), for clients that only call AWS, like Unity Catalog with an IAM \
                     role credential. Off by default: the store is reached at one \
                     `s3.<env>.localhost` endpoint, and Unity Catalog vends credentials from \
                     RustFS's own STS. Without a gateway, MLflow can't upload models to the \
                     store when this is off (nothing adds the `x-amz-bucket-region` header it \
                     needs). On by default with `puppygraph`, which reads storage only at the \
                     AWS hostnames."
                        .into(),
                ),
                aliases: vec![],
                advanced: true,
            },
            Knob {
                key: "generic_endpoint_env".into(),
                title: Some("Generic endpoint variables".into()),
                kind: KnobKind::Bool,
                default: Some("false".into()),
                required: false,
                help: Some(
                    "Also give clients `AWS_ENDPOINT_URL` and `AWS_ALLOW_HTTP=true`, for \
                     tools that don't read `AWS_ENDPOINT_URL_S3`. Off by default: a global \
                     endpoint also redirects every AWS SDK client's STS calls."
                        .into(),
                ),
                aliases: vec![],
                advanced: true,
            },
        ],
        renders: with_kubernetes(
            template_with_files(
                include_str!("../../templates/modules/rustfs/compose.yaml.jinja"),
                vec![
                    sensitive_file(".env/rustfs.env", &rustfs_env(access_key, secret_key)),
                    config_file(
                        "sts_shim.py",
                        "rustfs_sts_shim",
                        include_str!("../../templates/modules/rustfs/sts_shim.py.jinja"),
                    ),
                ],
            ),
            include_str!("../../templates/modules/rustfs/kubernetes.values.yaml.jinja"),
        ),
    }))
}

/// RustFS, whose `generic_endpoint_env` knob adds the generic AWS endpoint variables to the
/// client environment, and whose `emulate_aws` knob chooses between the AWS hostnames (with
/// the STS shim) and its own endpoint.
struct Rustfs(DataModule);

impl Rustfs {
    fn emulates_aws(knobs: &ResolvedKnobs) -> bool {
        knobs.get("emulate_aws") == Some("true")
    }

    /// Whether a module in the stack reads storage only at the AWS hostnames: PuppyGraph reads
    /// Delta files with the credentials Unity Catalog vends, and takes no vended S3-compatible
    /// endpoint.
    fn needs_aws(stack: &StackFacts) -> bool {
        stack.has("puppygraph")
    }
}

impl Module for Rustfs {
    fn id(&self) -> &ModuleId {
        self.0.id()
    }
    fn model(&self) -> Option<&str> {
        self.0.model()
    }
    fn display_name(&self) -> Option<&str> {
        self.0.display_name()
    }
    fn summary(&self) -> Option<&str> {
        self.0.summary()
    }
    fn category(&self) -> Option<&str> {
        self.0.category()
    }
    fn provider_of(&self) -> Option<&str> {
        self.0.provider_of()
    }
    fn requires(&self) -> &[ModuleId] {
        self.0.requires()
    }
    fn conflicts_with(&self) -> &[ModuleId] {
        self.0.conflicts_with()
    }
    fn needs(&self) -> &[ResourceDemand] {
        self.0.needs()
    }
    fn knobs(&self) -> &[Knob] {
        self.0.knobs()
    }
    fn provides(&self) -> &Provides {
        self.0.provides()
    }
    fn render_for(&self, target: &TargetId) -> Option<&RenderSpec> {
        self.0.render_for(target)
    }
    fn services(&self, knobs: &ResolvedKnobs) -> Vec<ServiceSpec> {
        self.0.services(knobs)
    }
    fn helpers_in(&self, knobs: &ResolvedKnobs) -> Cow<'_, [HelperService]> {
        let helpers = &self.0.provides().helpers;
        if Self::emulates_aws(knobs) {
            return Cow::Borrowed(helpers);
        }
        Cow::Owned(
            helpers
                .iter()
                .filter(|h| h.name != "sts-shim")
                .cloned()
                .collect(),
        )
    }
    fn impersonated_hosts_in(&self, knobs: &ResolvedKnobs) -> Cow<'_, [ImpersonatedHost]> {
        if Self::emulates_aws(knobs) {
            Cow::Borrowed(&self.0.provides().impersonated_hosts)
        } else {
            Cow::Borrowed(&[])
        }
    }
    fn s3_compatible_in(&self, knobs: &ResolvedKnobs) -> bool {
        !Self::emulates_aws(knobs)
    }
    fn complete_knobs_in(&self, knobs: &mut ResolvedKnobs, stack: &StackFacts) {
        if knobs.get("emulate_aws").is_none() {
            let emulate = Self::needs_aws(stack);
            knobs.set("emulate_aws", if emulate { "true" } else { "false" });
        }
    }
    fn check_stack(&self, knobs: &ResolvedKnobs, stack: &StackFacts) -> Result<(), KnobRejection> {
        if !Self::emulates_aws(knobs) && Self::needs_aws(stack) {
            return Err(KnobRejection::new(
                "emulate_aws",
                "must be `true` with `puppygraph`, which reads storage at the AWS S3 hostnames",
            ));
        }
        Ok(())
    }
    fn client_env_in(
        &self,
        knobs: &ResolvedKnobs,
        _stack: &StackFacts,
    ) -> Cow<'_, BTreeMap<String, ClientValue>> {
        if knobs.get("generic_endpoint_env") != Some("true") {
            return Cow::Borrowed(&self.0.provides.client_env);
        }
        let mut env = self.0.provides.client_env.clone();
        env.insert(
            "AWS_ENDPOINT_URL".into(),
            ClientValue::endpoint("rustfs", "s3", UrlPart::Full),
        );
        env.insert("AWS_ALLOW_HTTP".into(), ClientValue::literal("true"));
        Cow::Owned(env)
    }
}

/// The env file every RustFS service loads: the server's root keys, the same keys under the
/// names the bucket init (AWS CLI) and the STS shim read.
fn rustfs_env(access_key: &str, secret_key: &str) -> String {
    format!(
        "RUSTFS_ACCESS_KEY={access_key}\n\
         RUSTFS_SECRET_KEY={secret_key}\n\
         AWS_ACCESS_KEY_ID={access_key}\n\
         AWS_SECRET_ACCESS_KEY={secret_key}\n\
         AWS_DEFAULT_REGION=us-east-1\n\
         STS_ACCESS_KEY={access_key}\n\
         STS_SECRET_KEY={secret_key}\n"
    )
}

/// The secret holding MinIO AIStor's license (the key downloaded from MinIO's SUBNET portal).
pub const AISTOR_LICENSE: &str = "AISTOR_LICENSE";

/// `minio-aistor` — MinIO AIStor, the S3-compatible object store with STS, on its free
/// single-node license. Like RustFS it is reached as itself ([`Module::s3_compatible_in`]):
/// one endpoint, `http://s3.<label>.localhost:<port>`, path-style, through the gateway's
/// dedicated listener, so Unity Catalog vends path-scoped credentials from AIStor's own STS.
///
/// AIStor refuses every S3 call without a license, so the license is a required secret,
/// [`AISTOR_LICENSE`], passed through from the process that starts the stack and written to a
/// file inside the container (the server reads `MINIO_LICENSE` as a path). MinIO also refuses
/// STS `AssumeRole` with the root keys, so the one-shot init creates the buckets and a user
/// allowed only them, and consumers get that user's keys. It never answers the AWS
/// hostnames, so it doesn't serve `puppygraph`.
fn minio_aistor(credentials: &LocalCredentials) -> Arc<dyn Module> {
    let root_user = credentials.get(credentials::AISTOR_ROOT_USER);
    let root_password = credentials.get(credentials::AISTOR_ROOT_PASSWORD);
    let access_key = credentials.get(credentials::AISTOR_ACCESS_KEY);
    let secret_key = credentials.get(credentials::AISTOR_SECRET_KEY);
    let mut provides = Provides {
        helpers: vec![HelperService::init("minio-aistor-init")],
        secrets: vec![DeclaredSecret::required(
            AISTOR_LICENSE,
            "The MinIO AIStor license key: free for a single node, from MinIO's SUBNET portal \
             (https://subnet.min.io, Deployments → License Key). Without it the server denies \
             every S3 call.",
        )],
        deploy: vec![DeployStepSpec::new(
            "license",
            DeployPhase::Configure,
            "Set the MinIO AIStor license",
            include_str!("../../templates/modules/minio-aistor/license.deploy.md.jinja"),
        )],
        ..Provides::default()
    };
    provides.resource_kinds.insert(
        Role::OBJECT_STORE.into(),
        ConnectionTemplate(Connection::ObjectStore {
            uri: "s3://{name}".into(),
            bucket: "{name}".into(),
            // Rewritten to the store's dedicated gateway listener, and named
            // `s3.<label>.localhost` on compose (see `Endpoint::shared_host`).
            endpoint: "http://minio:9000".into(),
            credential: ObjectStoreCredential::S3 {
                access_key_id: access_key.into(),
                secret_access_key: secret_key.into(),
                region: "us-east-1".into(),
                // MinIO ignores the role and scopes a session to the user's policy; any
                // well-formed ARN lets a consumer AssumeRole.
                role_arn: Some("arn:aws:iam::000000000000:role/local-storage".into()),
            },
            tls_trust: None,
            s3_compatible: false,
        }),
    );
    // The buckets and the stack's user exist only once `minio-aistor-init` completes.
    provides.ready_gate = Some(ReadyGate {
        service: "minio-aistor-init".into(),
        readiness: Readiness::CompletedSuccessfully,
    });
    // Clients get the store's coordinates only, never its keys.
    provides.client_env.insert(
        "AWS_ENDPOINT_URL_S3".into(),
        ClientValue::endpoint("minio", "s3", UrlPart::Full),
    );
    provides
        .client_env
        .insert("AWS_REGION".into(), ClientValue::literal("us-east-1"));
    Arc::new(MinioAistor(DataModule {
        id: ModuleId::from("minio-aistor"),
        model: Some("minioAistor".into()),
        display_name: Some("MinIO AIStor".into()),
        summary: Some(
            "MinIO's S3-compatible object store with STS, on its free single-node license.".into(),
        ),
        category: Some("storage".into()),
        provider_of: Some(Role::OBJECT_STORE.into()),
        requires: vec![],
        // PuppyGraph reads storage only at the AWS S3 hostnames, which AIStor doesn't
        // answer: use `rustfs` (with `emulate_aws`) with it.
        conflicts_with: vec![ModuleId::from("puppygraph")],
        needs: vec![],
        service_specs: vec![ServiceSpec {
            name: "minio".into(),
            role: Role::object_store(),
            placement: container("minio"),
            // Reached through the gateway's dedicated listener, like RustFS. S3 clients
            // (MLflow, before an upload) read a bucket's region from this header.
            endpoints: vec![
                Endpoint::gatewayed("s3", 9000).response_header("x-amz-bucket-region", "us-east-1"),
            ],
            depends_on: vec![],
            base_path: String::new(),
        }],
        provides,
        knobs: vec![
            string_knob(
                "image",
                "MinIO AIStor image",
                Some(images::AISTOR),
                IMAGE_HELP,
                Some("AISTOR_IMAGE"),
            ),
            string_knob(
                "mc_image",
                "MinIO client image (bucket and user init)",
                Some(images::AISTOR_MC),
                IMAGE_HELP,
                Some("AISTOR_MC_IMAGE"),
            ),
        ],
        renders: template_with_files(
            include_str!("../../templates/modules/minio-aistor/compose.yaml.jinja"),
            vec![
                sensitive_file(
                    ".env/minio.env",
                    &aistor_env(root_user, root_password, access_key, secret_key),
                ),
                config_file(
                    "init.sh",
                    "minio_aistor_init",
                    include_str!("../../templates/modules/minio-aistor/init.sh.jinja"),
                ),
            ],
        )
        .for_compose(),
    }))
}

/// The env file MinIO AIStor's services load: the server's root user, and the stack user the
/// init creates.
fn aistor_env(root_user: &str, root_password: &str, access_key: &str, secret_key: &str) -> String {
    format!(
        "MINIO_ROOT_USER={root_user}\n\
         MINIO_ROOT_PASSWORD={root_password}\n\
         AISTOR_ACCESS_KEY={access_key}\n\
         AISTOR_SECRET_KEY={secret_key}\n"
    )
}

/// MinIO AIStor, always reached as itself.
struct MinioAistor(DataModule);

impl Module for MinioAistor {
    fn id(&self) -> &ModuleId {
        self.0.id()
    }
    fn model(&self) -> Option<&str> {
        self.0.model()
    }
    fn display_name(&self) -> Option<&str> {
        self.0.display_name()
    }
    fn summary(&self) -> Option<&str> {
        self.0.summary()
    }
    fn category(&self) -> Option<&str> {
        self.0.category()
    }
    fn provider_of(&self) -> Option<&str> {
        self.0.provider_of()
    }
    fn requires(&self) -> &[ModuleId] {
        self.0.requires()
    }
    fn conflicts_with(&self) -> &[ModuleId] {
        self.0.conflicts_with()
    }
    fn needs(&self) -> &[ResourceDemand] {
        self.0.needs()
    }
    fn knobs(&self) -> &[Knob] {
        self.0.knobs()
    }
    fn provides(&self) -> &Provides {
        self.0.provides()
    }
    fn render_for(&self, target: &TargetId) -> Option<&RenderSpec> {
        self.0.render_for(target)
    }
    fn services(&self, knobs: &ResolvedKnobs) -> Vec<ServiceSpec> {
        self.0.services(knobs)
    }
    fn s3_compatible_in(&self, _knobs: &ResolvedKnobs) -> bool {
        true
    }
}

/// `azurite` — the Azure Blob flavour of the `object_store` role, an
/// alternative to RustFS. Preferred in environments that need Azure-shaped storage. When
/// chosen, it provisions the demanded containers and vends the Azure connection string as an
/// object_store coordinate; RustFS is not deployed, so no `AWS_*` keys enter the stack.
fn azurite() -> Arc<dyn Module> {
    const CONN: &str = "DefaultEndpointsProtocol=http;AccountName=devstoreaccount1;AccountKey=Eby8vdM02xNOcqFlqUwJPLlmEtlCDXJ1OUzFT50uSRZ6IFsuFq2UVErCz4I6tq/K1SZFPTOtr/KBHBeksoGMGw==;BlobEndpoint=http://azurite:10000/devstoreaccount1;";
    let mut provides = Provides {
        helpers: vec![HelperService::init("azurite-init")],
        ..Provides::default()
    };
    // `AZURE_STORAGE_CONNECTION_STRING` is not hand-listed: the planner derives it from the
    // typed Azure credential below (via `Connection::standard_env`), so it is stated once and
    // enters `.env` only when Azurite is the chosen object_store. The blob port is the
    // emulator's fixed 10000, rendered directly in the fragment — no env var.

    // The Azure flavour of `object_store`: the same role-generic addressing as RustFS
    // (`uri`/`bucket`/`endpoint`), filled with the `wasbs://` shape, plus an Azure
    // connection-string credential.
    provides.resource_kinds.insert(
        Role::OBJECT_STORE.into(),
        ConnectionTemplate(Connection::ObjectStore {
            uri: "wasbs://{name}@devstoreaccount1.blob.core.windows.net".into(),
            bucket: "{name}".into(),
            // In-network direct address; the planner rewrites the origin to the gateway's
            // dedicated listener (keeping the `/devstoreaccount1` path) since `blob` is
            // `Gatewayed`. The `BlobEndpoint=` inside the connection string is rewritten too.
            endpoint: "http://azurite:10000/devstoreaccount1".into(),
            credential: ObjectStoreCredential::AzureBlob {
                connection_string: CONN.into(),
            },
            tls_trust: None,
            s3_compatible: false,
        }),
    );
    // A consumer that demands `object_store` waits for the one-shot container init to finish.
    provides.ready_gate = Some(ReadyGate {
        service: "azurite-init".into(),
        readiness: Readiness::CompletedSuccessfully,
    });

    Arc::new(DataModule {
        id: ModuleId::from("azurite"),
        model: Some("azurite".into()),
        display_name: Some("Azurite".into()),
        summary: Some("Azure Blob emulator; object store with Azure-shaped wiring.".into()),
        category: Some("storage".into()),
        provider_of: Some(Role::OBJECT_STORE.into()),
        requires: vec![],
        // Same-role exclusivity is enforced by the planner (two object_store providers in one
        // environment is a `ConflictingRoleProviders` error), so no hand-listed
        // `conflicts_with` is needed here.
        conflicts_with: vec![],
        needs: vec![],
        service_specs: vec![ServiceSpec {
            name: "azurite".into(),
            role: Role::object_store(),
            placement: container("azurite"),
            // No raw host port: reached through the gateway's dedicated listener.
            endpoints: vec![Endpoint::gatewayed("blob", 10000)],
            depends_on: vec![],
            base_path: String::new(),
        }],
        provides,
        knobs: vec![
            string_knob(
                "image",
                "Azurite image",
                Some(images::AZURITE),
                IMAGE_HELP,
                Some("AZURITE_IMAGE"),
            ),
            string_knob(
                "init_image",
                "Azurite init image",
                Some(images::AZURITE_INIT),
                IMAGE_HELP,
                Some("AZURITE_INIT_IMAGE"),
            ),
        ],
        renders: template_with_files(
            include_str!("../../templates/modules/azurite/compose.yaml.jinja"),
            vec![sensitive_file(
                ".env/azurite-init.env",
                include_str!("../../templates/modules/azurite/init.env.jinja"),
            )],
        )
        .for_compose(),
    })
}

/// The default models [`mlflow`]'s AI Gateway is seeded with under the `keys` upstream:
/// `provider:model` pairs, each becoming an endpoint named the model id (so clients asking for
/// the model by its usual id reach it unchanged).
pub const MLFLOW_AI_GATEWAY_MODELS_DEFAULT: &str =
    "anthropic:claude-opus-5-5,anthropic:claude-sonnet-5-5,anthropic:claude-haiku-5-5";

/// The models [`mlflow`]'s AI Gateway is seeded with under the `databricks` upstream: the
/// workspace's Claude serving endpoints, each served as the model id without the `databricks-`
/// prefix (`claude-opus-5-5`), so clients don't change with the upstream. Unity Catalog names
/// (`system.ai.*`) don't work for Anthropic Messages in MLflow 3.18.
pub const MLFLOW_AI_GATEWAY_MODELS_DATABRICKS: &str = "databricks:databricks-claude-opus-5-5,\
     databricks:databricks-claude-sonnet-5-5,databricks:databricks-claude-haiku-5-5";

/// The models [`mlflow`]'s AI Gateway is seeded with under the `neon` upstream: the Neon AI
/// Gateway serves the same model ids as the providers.
pub const MLFLOW_AI_GATEWAY_MODELS_NEON: &str = MLFLOW_AI_GATEWAY_MODELS_DEFAULT;

/// The [`mlflow`] knob choosing where its AI Gateway calls models: `keys`, `databricks` or `neon`.
const MLFLOW_UPSTREAM_KNOB: &str = "upstream";

/// The cloud AI gateway a model `upstream` (an `upstream` knob value of [`mlflow`] or
/// [`omnigent`]) calls, as a service outside the environment: the Neon AI Gateway of the
/// environment's branch, reached with a token from the environment, or a Databricks
/// workspace's serving endpoints, reached natively (the SDK, with a profile or metadata
/// service). `None` for an upstream that is no cloud gateway (`keys`, `mlflow`).
fn cloud_ai_gateway(upstream: &str) -> Option<OutsideService> {
    let (cloud, summary, auth) = match upstream {
        "neon" => (
            NEON_CLOUD,
            "The Neon AI Gateway of the environment's branch.",
            EdgeAuth::Token,
        ),
        "databricks" => (
            DATABRICKS_CLOUD,
            "A Databricks workspace's AI Gateway (its serving endpoints).",
            EdgeAuth::Native,
        ),
        _ => return None,
    };
    Some(OutsideService {
        cloud: cloud.into(),
        service: "ai-gateway".into(),
        role: Role::AI_GATEWAY.into(),
        display_name: "AI Gateway".into(),
        summary: summary.into(),
        protocol: "HTTP".into(),
        auth,
    })
}
/// The [`mlflow`] knob listing the models its AI Gateway serves.
const MLFLOW_MODELS_KNOB: &str = "ai_gateway_models";
/// Seals the provider keys MLflow's AI Gateway stores.
pub const MLFLOW_KEK_PASSPHRASE: &str = "MLFLOW_CRYPTO_KEK_PASSPHRASE";

/// The secrets an `mlflow` with the given upstream reads (see [`Provides::secrets`]).
fn mlflow_secrets(upstream: &str) -> Vec<DeclaredSecret> {
    let databricks = upstream == "databricks";
    let neon = upstream == "neon";
    let either = |required: bool, name: &str, help: &str| {
        if required {
            DeclaredSecret::required(name, help)
        } else {
            DeclaredSecret::optional(name, help)
        }
    };
    vec![
        DeclaredSecret::required(
            MLFLOW_KEK_PASSPHRASE,
            "Seals the provider keys MLflow's AI Gateway stores, in its database. Any random \
             string, generated once and kept: keys sealed under one can't be read with another.",
        )
        .minted(),
        DeclaredSecret::optional(
            "ANTHROPIC_API_KEY",
            "Anthropic API key, for `anthropic:` models.",
        ),
        DeclaredSecret::optional("OPENAI_API_KEY", "OpenAI API key, for `openai:` models."),
        DeclaredSecret::optional("GEMINI_API_KEY", "Gemini API key, for `gemini:` models."),
        either(
            databricks,
            "DATABRICKS_HOST",
            "The Databricks workspace URL that serves `databricks:` models.",
        ),
        DeclaredSecret::optional(
            "DATABRICKS_METADATA_SERVICE_URL",
            "A Databricks SDK metadata-service token endpoint the MLflow server fetches and \
             refreshes workspace tokens from (the desktop serves one per Databricks profile).",
        ),
        DeclaredSecret::optional(
            "DATABRICKS_TOKEN",
            "A static workspace token (e.g. from `databricks auth token`), used instead of the \
             token endpoint; it stops working when it expires.",
        ),
        either(
            neon,
            "NEON_AI_GATEWAY_BASE_URL",
            "The Neon AI Gateway of the environment's branch (its bare host).",
        ),
        either(
            neon,
            "NEON_AI_GATEWAY_TOKEN",
            "A Neon credential with the `ai_gateway:invoke` scope on the environment's branch.",
        ),
    ]
}

/// `mlflow` — experiment tracking and its built-in AI Gateway.
///
/// It fronts the Databricks-shaped tracking API, the OTel ingest path, the AI Gateway, and the
/// UI. It serves its whole surface under `/mlflow`, so the tracking API
/// (`/api/{2.0,3.0,4.0}/mlflow`) rewrites under that base, and the Databricks-shaped OTel
/// (`/api/2.0/otel`) and AI Gateway (`/ai-gateway`) mounts rewrite onto the paths MLflow
/// serves them at under it.
fn mlflow() -> Arc<dyn Module> {
    let mut provides = Provides {
        helpers: vec![HelperService::init("mlflow-gateway-init")],
        // Under the default upstream; `Mlflow::secrets_in` follows the `upstream` knob.
        secrets: mlflow_secrets("keys"),
        deploy: vec![
            DeployStepSpec::new(
                "kek",
                DeployPhase::Configure,
                "Set the AI Gateway's key passphrase",
                include_str!("../../templates/modules/mlflow/kek.deploy.md.jinja"),
            ),
            DeployStepSpec::new(
                "traces",
                DeployPhase::Verify,
                "Find the AI Gateway's traces",
                include_str!("../../templates/modules/mlflow/traces.deploy.md.jinja"),
            ),
        ],
        ..Provides::default()
    };
    // `MLFLOW_S3_ENDPOINT_URL` and the AWS_* credentials are no longer declared here — they
    // are injected from the object_store provider's coordinates (see `needs` below), so they
    // follow whichever provider the planner chose and carry the in-network endpoint.
    //
    // The tracking API is Databricks-shaped (`/api/2.0/mlflow` at the gateway root), so a
    // client's tracking URI is the gateway origin; the MLflow client appends the API path.
    provides.client_env.insert(
        "MLFLOW_TRACKING_URI".into(),
        ClientValue::endpoint("mlflow", "tracking", UrlPart::Origin),
    );
    // The AI Gateway's base: a client appends the provider surface it speaks, e.g.
    // `/anthropic` (Claude Code's `ANTHROPIC_BASE_URL`) or `/openai/v1`.
    provides.client_env.insert(
        "MLFLOW_AI_GATEWAY_URL".into(),
        ClientValue::endpoint("mlflow", "ai_gateway", UrlPart::Full),
    );
    provides.python = PythonClient {
        dependencies: vec!["mlflow>=3".into(), "scikit-learn".into()],
        notebooks: vec![ClientNotebook {
            file: "mlflow_quickstart.py".into(),
            title: "train a scikit-learn model and track it in MLflow".into(),
            contents: include_str!("../../templates/modules/mlflow/notebooks/quickstart.py").into(),
        }],
        ..PythonClient::default()
    };

    Arc::new(Mlflow(DataModule {
        id: ModuleId::from("mlflow"),
        model: Some("mlflow".into()),
        display_name: Some("MLflow".into()),
        summary: Some(
            "Experiment + model tracking and an AI Gateway; Databricks-shaped URLs.".into(),
        ),
        category: Some("ml".into()),
        provider_of: Some(Role::EXPERIMENT_TRACKING.into()),
        // Only the gateway is a hard module dependency; the relational store and
        // object store arrive via resource demands (auto-provisioned).
        requires: vec![ModuleId::from("envoy")],
        conflicts_with: vec![],
        // The relational store and object store arrive as demands. The role-generic
        // coordinates (`url`, `uri`, `endpoint`) are injected so the fragment no longer
        // hard-codes the backend URL, the `s3://` destination, or the endpoint. The S3
        // credentials themselves are *not* injected here — they are the chosen S3 provider's
        // own `env_vars` contribution (absent under an Azure provider), so MLflow's fragment
        // reads them with `:-` fallbacks.
        needs: vec![
            ResourceDemand {
                resource: Role::RELATIONAL_DB.into(),
                name: "mlflow".into(),
                provider: None,
                bind: ConnectionBinding {
                    bind: vec![(ConnectionField::Url, "MLFLOW_BACKEND_STORE_URI".into())],
                },
            },
            ResourceDemand {
                resource: Role::OBJECT_STORE.into(),
                name: "mlflow".into(),
                provider: None,
                bind: ConnectionBinding {
                    bind: vec![
                        (ConnectionField::Uri, "MLFLOW_ARTIFACTS_DESTINATION".into()),
                        (ConnectionField::Endpoint, "MLFLOW_S3_ENDPOINT_URL".into()),
                    ],
                },
            },
        ],
        service_specs: vec![ServiceSpec {
            name: "mlflow".into(),
            role: Role::experiment_tracking(),
            placement: container("mlflow"),
            // It serves its whole surface under `/mlflow`: the tracking API rewrites under that
            // base (`Inherit`), and the UI is fronted at the base path. OTLP ingest
            // (`/mlflow/v1/traces`) is mounted Databricks-style at `/api/2.0/otel`, and the AI
            // Gateway (`/mlflow/gateway/{anthropic,openai,mlflow}/…`) at `/ai-gateway`. The
            // gateway route streams model output and drops caller credentials, so MLflow
            // authenticates upstream with the provider key it stores rather than a client's
            // placeholder (it forwards a CLI's own key when one is present).
            base_path: "/mlflow".into(),
            endpoints: vec![
                Endpoint::api("tracking", 5000, "/api/2.0/mlflow", Rewrite::Inherit),
                // MLflow 3's client also calls versioned APIs beside 2.0: traces, assessments and
                // `server-info` under `/api/3.0/mlflow`, trace locations under `/api/4.0/mlflow`.
                Endpoint::api("tracking_v3", 5000, "/api/3.0/mlflow", Rewrite::Inherit),
                Endpoint::api("tracking_v4", 5000, "/api/4.0/mlflow", Rewrite::Inherit),
                Endpoint::api("otel", 5000, "/api/2.0/otel", Rewrite::To("/mlflow".into())),
                Endpoint::api(
                    "ai_gateway",
                    5000,
                    "/ai-gateway",
                    Rewrite::To("/mlflow/gateway".into()),
                )
                .streaming()
                .strip_client_credentials(),
                Endpoint::ui_prefixable("ui", 5000, None),
            ],
            // No hand-listed startup edges: MLflow's `depends_on` is demand-driven. The
            // planner injects the chosen relational-db / object-store providers' gates
            // (service + condition) into the fragment, so the wait follows whichever backend
            // it picked rather than naming `db`/`rustfs` here.
            depends_on: vec![],
        }],
        provides,
        knobs: vec![
            string_knob(
                "image",
                "MLflow image",
                Some(images::MLFLOW),
                IMAGE_HELP,
                Some("MLFLOW_IMAGE"),
            ),
            Knob {
                key: MLFLOW_UPSTREAM_KNOB.into(),
                title: Some("AI Gateway upstream".into()),
                kind: KnobKind::Enum {
                    options: vec!["keys".into(), "databricks".into(), "neon".into()],
                },
                default: Some("keys".into()),
                required: false,
                help: Some(
                    "Where the AI Gateway calls models. `keys`: the providers, with your keys \
                     (ANTHROPIC_API_KEY, OPENAI_API_KEY, GEMINI_API_KEY). `databricks`: a \
                     workspace's serving endpoints at DATABRICKS_HOST, authenticated from \
                     DATABRICKS_METADATA_SERVICE_URL or DATABRICKS_TOKEN. `neon`: the Neon AI \
                     Gateway of the environment's branch (NEON_AI_GATEWAY_BASE_URL and \
                     NEON_AI_GATEWAY_TOKEN). It also picks the default models."
                        .into(),
                ),
                aliases: vec![],
                advanced: false,
            },
            Knob {
                key: MLFLOW_MODELS_KNOB.into(),
                title: Some("AI Gateway models".into()),
                kind: KnobKind::String,
                // The upstream's preset (see `Mlflow::complete_knobs`).
                default: None,
                required: false,
                help: Some(
                    "Comma-separated provider:model pairs to seed as AI Gateway endpoints, each \
                     named the model id. A `databricks:` pair names a serving endpoint and drops \
                     its `databricks-` prefix (`databricks:databricks-claude-opus-5-5` serves \
                     `claude-opus-5-5`). Unset, the upstream's preset: the Claude Opus, Sonnet \
                     and Haiku models. A pair is seeded only when its credential is set before \
                     `docker compose up`."
                        .into(),
                ),
                aliases: vec![],
                advanced: false,
            },
            Knob {
                key: "uc_url".into(),
                title: Some("Unity Catalog URL".into()),
                kind: KnobKind::String,
                default: Some(format!(
                    "http://{UNITY_CATALOG_SERVICE}:{UNITY_CATALOG_PORT}"
                )),
                required: false,
                help: Some(
                    "Where MLflow reaches Unity Catalog's REST API when both are in the \
                     environment, directly on the compose network: MLflow's model registry is \
                     then served from Unity Catalog."
                        .into(),
                ),
                aliases: vec![],
                advanced: true,
            },
        ],
        renders: with_kubernetes(
            template_with_files(
                include_str!("../../templates/modules/mlflow/compose.yaml.jinja"),
                vec![
                    sensitive_file(
                        ".env/mlflow.env",
                        include_str!("../../templates/modules/mlflow/mlflow.env.jinja"),
                    ),
                    config_file(
                        "seed_gateway.py",
                        "mlflow_seed_gateway",
                        include_str!("../../templates/modules/mlflow/seed_gateway.py"),
                    ),
                    // A one-module Python distribution whose entry point registers MLflow's own
                    // OSS Unity Catalog registry store for the `uc:` scheme, which `mlflow server`
                    // otherwise only accepts client-side.
                    config_file(
                        "uc-registry/trestle_mlflow_uc_registry.py",
                        "mlflow_uc_registry_module",
                        include_str!(
                            "../../templates/modules/mlflow/uc-registry/trestle_mlflow_uc_registry.py"
                        ),
                    ),
                    config_file(
                        "uc-registry/METADATA",
                        "mlflow_uc_registry_metadata",
                        include_str!("../../templates/modules/mlflow/uc-registry/METADATA"),
                    ),
                    config_file(
                        "uc-registry/entry_points.txt",
                        "mlflow_uc_registry_entry_points",
                        include_str!("../../templates/modules/mlflow/uc-registry/entry_points.txt"),
                    ),
                ],
            ),
            include_str!("../../templates/modules/mlflow/kubernetes.values.yaml.jinja"),
        ),
    }))
}

/// [`mlflow`]: a data module whose model registry moves to Unity Catalog when a Unity Catalog
/// server (any module serving [`UNITY_CATALOG_API`]) is in the stack.
///
/// Both serve registered models, and an environment should have one registry. With UC present,
/// the server's registry store is UC (`--registry-store-uri uc:…`, see the fragment), so
/// MLflow's own registry API and UI read and write UC models, and clients get
/// `MLFLOW_REGISTRY_URI` to talk to UC's API directly (loading a version needs the credentials
/// UC vends). The graph draws the link as an integration edge, and the server starts after UC.
/// UC stays optional: MLflow alone keeps its registry in its own database.
struct Mlflow(DataModule);

impl Module for Mlflow {
    fn id(&self) -> &ModuleId {
        self.0.id()
    }
    fn model(&self) -> Option<&str> {
        self.0.model()
    }
    fn display_name(&self) -> Option<&str> {
        self.0.display_name()
    }
    fn summary(&self) -> Option<&str> {
        self.0.summary()
    }
    fn category(&self) -> Option<&str> {
        self.0.category()
    }
    fn provider_of(&self) -> Option<&str> {
        self.0.provider_of()
    }
    fn requires(&self) -> &[ModuleId] {
        self.0.requires()
    }
    fn conflicts_with(&self) -> &[ModuleId] {
        self.0.conflicts_with()
    }
    fn needs(&self) -> &[ResourceDemand] {
        self.0.needs()
    }
    fn knobs(&self) -> &[Knob] {
        self.0.knobs()
    }
    fn complete_knobs(&self, knobs: &mut ResolvedKnobs) {
        if knobs.get(MLFLOW_MODELS_KNOB).is_none() {
            let preset = match knobs.get(MLFLOW_UPSTREAM_KNOB) {
                Some("databricks") => MLFLOW_AI_GATEWAY_MODELS_DATABRICKS,
                Some("neon") => MLFLOW_AI_GATEWAY_MODELS_NEON,
                _ => MLFLOW_AI_GATEWAY_MODELS_DEFAULT,
            };
            knobs.set(MLFLOW_MODELS_KNOB, preset);
        }
    }
    fn secrets_in(&self, knobs: &ResolvedKnobs, _stack: &StackFacts) -> Cow<'_, [DeclaredSecret]> {
        Cow::Owned(mlflow_secrets(
            knobs.get(MLFLOW_UPSTREAM_KNOB).unwrap_or("keys"),
        ))
    }
    fn provides(&self) -> &Provides {
        self.0.provides()
    }
    fn render_for(&self, target: &TargetId) -> Option<&RenderSpec> {
        self.0.render_for(target)
    }
    fn services(&self, knobs: &ResolvedKnobs) -> Vec<ServiceSpec> {
        self.0.services(knobs)
    }
    fn client_env_in(
        &self,
        _knobs: &ResolvedKnobs,
        stack: &StackFacts,
    ) -> Cow<'_, BTreeMap<String, ClientValue>> {
        let hosted_store = stack.is_hosted(Role::OBJECT_STORE);
        let uc = stack.serves(UNITY_CATALOG_API);
        if hosted_store && uc.is_none() {
            return Cow::Borrowed(&self.0.provides.client_env);
        }
        let mut env = self.0.provides.client_env.clone();
        // With the object store in the stack, artifacts go through the server's proxy
        // (`--serve-artifacts`). Otherwise `server-info` has the client move them with presigned
        // URLs, signed for the store's in-network endpoint, which a host client can't reach. A
        // hosted store's URLs are signed for its public endpoint, so they work from anywhere and
        // stay on.
        if !hosted_store {
            for key in [
                "MLFLOW_ENABLE_PROXY_MULTIPART_DOWNLOAD",
                "MLFLOW_ENABLE_PROXY_MULTIPART_UPLOAD",
            ] {
                env.insert(key.into(), ClientValue::literal("false"));
            }
        }
        if uc.is_some_and(|uc| uc.as_str() == DATABRICKS_UNITY_CATALOG) {
            // A workspace's Unity Catalog is the client's own `databricks-uc` registry.
            env.insert(
                "MLFLOW_REGISTRY_URI".into(),
                ClientValue::literal("databricks-uc"),
            );
        } else if let Some(uc) = uc {
            // The MLflow client's OSS Unity Catalog registry: `uc:` + the origin it appends
            // `/api/2.1/unity-catalog` to (UC's REST mount sits at the gateway root). The server's
            // UC store already serves clients that only set the tracking URI, but just for
            // registering: a version's download URI is UC's raw storage location, which
            // `--serve-artifacts` doesn't proxy. Loading a version reads it with credentials UC
            // vends, and only a client whose registry is UC asks UC for them.
            env.insert(
                "MLFLOW_REGISTRY_URI".into(),
                ClientValue::module_endpoint(
                    uc.as_str(),
                    UNITY_CATALOG_SERVICE,
                    "rest",
                    UrlPart::Origin,
                )
                .with_prefix("uc:"),
            );
        }
        Cow::Owned(env)
    }
    fn calls_outside_in(&self, knobs: &ResolvedKnobs, _stack: &StackFacts) -> Vec<OutsideService> {
        cloud_ai_gateway(knobs.get(MLFLOW_UPSTREAM_KNOB).unwrap_or("keys"))
            .into_iter()
            .collect()
    }
    fn integrates_with_in(&self, _knobs: &ResolvedKnobs, stack: &StackFacts) -> Vec<ModuleId> {
        // The server's model registry is UC's when both are in the stack.
        stack
            .serves(UNITY_CATALOG_API)
            .cloned()
            .into_iter()
            .collect()
    }
}

/// The API every Unity Catalog server serves (see [`Provides::api`]). Consumers find the
/// stack's UC by it, whichever implementation runs.
const UNITY_CATALOG_API: &str = "unity-catalog";
/// The workspace Unity Catalog's module id (see [`databricks_unity_catalog`]).
const DATABRICKS_UNITY_CATALOG: &str = "databricks-unity-catalog";
/// Unity Catalog's compose service, and the port its REST API listens on in the container: the
/// same for every implementation of [`UNITY_CATALOG_API`].
/// Shared with consumers that call UC directly on the compose network (see [`puppygraph`]).
const UNITY_CATALOG_SERVICE: &str = "unitycatalog";
/// The helper that registers the stack's object stores in Unity Catalog's database, then
/// stays up (healthy) so `up --wait` covers it.
const UNITY_CATALOG_STORAGE: &str = "unitycatalog-storage";
const UNITY_CATALOG_MOUNTS: &str = "unitycatalog-mounts";
/// The one-shot that sets up or upgrades Unity Catalog's metadata schema before the server
/// starts (`bin/start-uc-server --upgrade-schema`; UC 0.8 never changes it at startup).
const UNITY_CATALOG_SCHEMA: &str = "unitycatalog-schema";
/// The one-shot that signs an admin token with the server's key once it is up
/// (`bin/uc-admin-token`), for `unitycatalog-storage` to register storage with when the server
/// authorizes its callers.
const UNITY_CATALOG_ADMIN_TOKEN: &str = "unitycatalog-admin-token";
/// The one-shot that adds the identity provider's users to UC once it authorizes its callers.
const UNITY_CATALOG_USERS: &str = "unitycatalog-users";
const UNITY_CATALOG_PORT: u16 = 8080;
/// The key Unity Catalog (0.8 and later) seals the storage credentials' secrets under: 32
/// random bytes, base64. Without it, registering an S3-compatible store's keys fails.
pub const UNITY_CATALOG_CREDENTIAL_KEY: &str = "UC_SERVER_CREDENTIAL_ENCRYPTION_KEY";

/// `unity-catalog-oss` — the open-source (Java) Unity Catalog server, one implementation of
/// [`UNITY_CATALOG_API`] (`unity-catalog-rs` is the other).
/// Databricks-shaped path at root, so `/api/2.1/unity-catalog` fronts with no rewrite;
/// a second `/unity-catalog` alias points at the same service.
fn unity_catalog() -> Arc<dyn Module> {
    let mut provides = Provides {
        helpers: vec![
            HelperService::init(UNITY_CATALOG_SCHEMA),
            HelperService::sidecar(UNITY_CATALOG_STORAGE),
            HelperService::init(UNITY_CATALOG_MOUNTS),
            HelperService::init(UNITY_CATALOG_ADMIN_TOKEN),
            HelperService::init(UNITY_CATALOG_USERS),
        ],
        // Not a function: the Unity Catalog Neon Function is mangrove's server
        // (`unity-catalog-rs`).
        api: Some(UNITY_CATALOG_API.into()),
        // With both on, the server authorizes its callers (`server.authorization=enable`): it
        // signs in users with the identity provider's tokens, exchanged for its own, and asks
        // the policy engine about each privilege check over OPA's decision API
        // (`server.authorization.provider=opa`). Each needs the other: authorization without
        // the engine would decide with UC's own grants, and the engine needs signed-in callers.
        integrations: vec![
            IntegrationSpec::new(PlatformFeature::Identity, &[protocol::OIDC_JWT])
                .requiring(&[PlatformFeature::Policy])
                .noting(
                    "Unity Catalog verifies the identity provider's OpenID Connect tokens \
                     itself",
                ),
            IntegrationSpec::new(PlatformFeature::Policy, &[protocol::OPA_DECISION_HTTP])
                .requiring(&[PlatformFeature::Identity]),
        ],
        // Without an object store (`embedded_metadata`) there is nothing to seal;
        // `UnityCatalog::secrets_in` drops it.
        secrets: vec![
            DeclaredSecret::required(
                UNITY_CATALOG_CREDENTIAL_KEY,
                "Seals the storage credentials' secrets Unity Catalog stores, in its database. \
                 32 random bytes, base64, generated once and kept: secrets sealed under one \
                 can't be read with another.",
            )
            .minted(),
        ],
        deploy: vec![
            DeployStepSpec::new(
                "credential-key",
                DeployPhase::Configure,
                "Set Unity Catalog's credential encryption key",
                include_str!(
                    "../../templates/modules/unity-catalog-oss/credential-key.deploy.md.jinja"
                ),
            ),
            DeployStepSpec::new(
                "authorization",
                DeployPhase::Configure,
                "Add Unity Catalog's users",
                include_str!(
                    "../../templates/modules/unity-catalog-oss/authorization.deploy.md.jinja"
                ),
            ),
        ],
        ..Provides::default()
    };
    provides.client_env.insert(
        "UNITY_CATALOG_URL".into(),
        ClientValue::endpoint(UNITY_CATALOG_SERVICE, "rest", UrlPart::Full),
    );
    // UC reads its master AWS identity from a rendered `server.properties` and its
    // metadata-store config from a rendered `hibernate.properties` (both mounted as secrets:
    // they carry keys and a password). The server (0.8 and later) starts only on a database at
    // its schema version, so with a relational_db the `unitycatalog-schema` one-shot runs
    // `--upgrade-schema` against the same files first. Storage is registered in UC's database instead: with
    // `storage_bootstrap = api`, the `unitycatalog-storage` helper creates a storage credential and
    // an external location per S3 bucket. The templates read the typed connections directly,
    // so this module injects no env vars of its own. An S3-compatible store is registered at
    // its own endpoint, path-style, with its keys (and role, when it has an STS). Any other S3
    // store is registered by IAM role at the AWS hostnames, which an in-stack store answers
    // itself (see `rustfs`), and the fragment trusts the gateway's local CA when the
    // connection carries a `tls_trust`.

    Arc::new(UnityCatalog(DataModule {
        id: ModuleId::from("unity-catalog-oss"),
        model: Some("unityCatalogServer".into()),
        display_name: Some("Unity Catalog (OSS)".into()),
        summary: Some(
            "Open-source Unity Catalog server (0.8 or later); Databricks-shaped REST API.".into(),
        ),
        category: Some("catalog".into()),
        provider_of: Some(Role::DATA_CATALOG.into()),
        // Only the gateway is a hard module dependency; Postgres + S3 arrive as demands.
        requires: vec![ModuleId::from("envoy")],
        conflicts_with: vec![],
        // The relational store and object store arrive as demands, but nothing is bound into
        // UC's env: its config files read the resolved connections directly —
        // `hibernate.properties` takes the database's typed parts (JDBC URL, user, password), so
        // the metadata lives in the provider rather than UC's embedded H2 file, and
        // `server.properties` takes the object stores.
        needs: vec![
            ResourceDemand {
                resource: Role::RELATIONAL_DB.into(),
                name: "unitycatalog".into(),
                provider: None,
                bind: ConnectionBinding::default(),
            },
            ResourceDemand {
                resource: Role::OBJECT_STORE.into(),
                name: "unity".into(),
                provider: None,
                bind: ConnectionBinding::default(),
            },
        ],
        service_specs: vec![ServiceSpec {
            name: UNITY_CATALOG_SERVICE.into(),
            role: Role::data_catalog(),
            placement: container(UNITY_CATALOG_SERVICE),
            // UC serves its REST API at root (empty base_path), so each mount `Inherit`s to no
            // rewrite: `/api/2.1/unity-catalog` fronts unchanged, and `/unity-catalog` is a
            // second alias to the same service.
            base_path: String::new(),
            endpoints: vec![
                Endpoint::api(
                    "rest",
                    UNITY_CATALOG_PORT,
                    "/api/2.1/unity-catalog",
                    Rewrite::Inherit,
                ),
                Endpoint::api(
                    "rest_alias",
                    UNITY_CATALOG_PORT,
                    "/unity-catalog",
                    Rewrite::Inherit,
                ),
            ],
            // Demand-driven, like MLflow: the planner injects the chosen providers' gates
            // (see the fragment's `depends_on`), so nothing is hand-listed here.
            depends_on: vec![],
        }],
        provides,
        knobs: vec![
            string_knob(
                "image",
                "Unity Catalog image",
                Some(images::UNITY_CATALOG),
                IMAGE_HELP,
                Some("UC_IMAGE"),
            ),
            string_knob(
                "storage_image",
                "Unity Catalog helper image (storage registration, writable mounts)",
                Some(images::UNITY_CATALOG_STORAGE),
                IMAGE_HELP,
                Some("UC_STORAGE_IMAGE"),
            ),
            Knob {
                key: "storage_bootstrap".into(),
                title: Some("Storage registration".into()),
                kind: KnobKind::Enum {
                    options: vec!["api".into(), "none".into()],
                },
                default: Some("api".into()),
                required: false,
                help: Some(
                    "`api` registers a storage credential and an external location per S3 \
                     bucket through UC's API once the server is up. `none` leaves storage \
                     unregistered, for docs and tests that register it themselves."
                        .into(),
                ),
                aliases: vec![],
                advanced: true,
            },
            Knob {
                key: "bucket".into(),
                title: Some("Bucket".into()),
                kind: KnobKind::String,
                default: Some("unity".into()),
                required: false,
                help: Some(
                    "The bucket UC's object-store demand provisions. Other modules that demand \
                     `unity` (PuppyGraph) get a separate bucket when this changes."
                        .into(),
                ),
                aliases: vec![],
                advanced: true,
            },
            Knob {
                key: "static_key_vending".into(),
                title: Some("Static-key vending".into()),
                kind: KnobKind::Bool,
                default: Some("false".into()),
                required: false,
                help: Some(
                    "For an S3-compatible store registered without a role (no STS), vend its \
                     own keys to engines instead of the endpoint alone. The keys are not \
                     scoped to the requested path or operation."
                        .into(),
                ),
                aliases: vec![],
                advanced: true,
            },
            string_knob(
                "master_role_arn",
                "Master role ARN",
                None,
                "The IAM role UC reports as its own identity (`aws.masterRoleArn`), which a \
                 storage role's trust policy names. Defaults to the object store's role.",
                None,
            ),
            string_knob(
                "default_catalog",
                "Default catalog",
                None,
                "Also create this catalog, with managed storage under the first registered \
                 bucket. Needs `storage_bootstrap = api`.",
                None,
            ),
            Knob {
                key: "embedded_metadata".into(),
                title: Some("Embedded metadata".into()),
                kind: KnobKind::Bool,
                default: Some("false".into()),
                required: false,
                help: Some(
                    "Keep metadata in the server's own H2 file and store data on local paths, \
                     so the stack runs no relational or object store. Metadata is lost with \
                     the container."
                        .into(),
                ),
                aliases: vec![],
                advanced: false,
            },
            string_knob(
                "container_name",
                "Container name",
                None,
                "A fixed Docker container name, for `docker exec <name> ...` instructions.",
                None,
            ),
            string_knob(
                "extra_mounts",
                "Extra mounts",
                None,
                "More volumes for the server, `;`-separated, each in Compose short syntax \
                 (`source:target[:mode]`). Variable interpolation is passed through.",
                None,
            ),
            string_knob(
                "writable_mounts",
                "Writable mounts",
                None,
                "`;`-separated `extra_mounts` targets to make writable by any user before the \
                 server starts: Docker creates a missing bind source owned by root, and \
                 host-side clients write to the same directory as the server.",
                None,
            ),
            string_knob(
                "build",
                "Build context",
                None,
                "Build the server image from this directory (relative to the rendered \
                 compose.yaml) and tag it with the `image` knob.",
                None,
            ),
        ],
        renders: template_with_files(
            include_str!("../../templates/modules/unity-catalog-oss/compose.yaml.jinja"),
            vec![
                // Rendered under `modules/unity-catalog/` before the split (manifest version 6).
                RenderFile {
                    moved_from: Some("modules/unity-catalog/secrets/server.properties".into()),
                    ..secret_file(
                        "secrets/server.properties",
                        "unitycatalog_server_properties",
                        include_str!(
                            "../../templates/modules/unity-catalog-oss/server.properties.jinja"
                        ),
                    )
                },
                // The metadata store: the relational_db demand's connection, as the
                // Hibernate config the server reads (a secret: it holds the password).
                // Rendered under `modules/unity-catalog/` before the split (manifest version 6).
                RenderFile {
                    moved_from: Some("modules/unity-catalog/secrets/hibernate.properties".into()),
                    ..secret_file(
                        "secrets/hibernate.properties",
                        "unitycatalog_hibernate_properties",
                        include_str!(
                            "../../templates/modules/unity-catalog-oss/hibernate.properties.jinja"
                        ),
                    )
                },
                // What `unitycatalog-storage` registers (a secret: an S3-compatible store's
                // credential carries its keys). A config file before UC 0.8.
                RenderFile {
                    moved_from: Some("modules/unity-catalog-oss/storage.txt".into()),
                    ..secret_file(
                        "secrets/storage.txt",
                        "unitycatalog_storage",
                        include_str!("../../templates/modules/unity-catalog-oss/storage.txt.jinja"),
                    )
                },
                config_file(
                    "bootstrap_storage.py",
                    "unitycatalog_bootstrap_storage",
                    include_str!(
                        "../../templates/modules/unity-catalog-oss/bootstrap_storage.py.jinja"
                    ),
                ),
                // What `unitycatalog-users` runs: the identity provider's users, added to UC.
                config_file(
                    "bootstrap_users.py",
                    "unitycatalog_bootstrap_users",
                    include_str!(
                        "../../templates/modules/unity-catalog-oss/bootstrap_users.py.jinja"
                    ),
                ),
            ],
        )
        .for_compose(),
    }))
}

/// Unity Catalog, with knobs that change what it needs: `embedded_metadata` keeps metadata in
/// the server's H2 file and data on local paths, so it demands no relational or object store.
struct UnityCatalog(DataModule);

impl UnityCatalog {
    fn embedded(knobs: &ResolvedKnobs) -> bool {
        knobs.get("embedded_metadata") == Some("true")
    }

    /// Whether `unitycatalog-storage` runs: an object store to register, and registration on.
    fn registers_storage(knobs: &ResolvedKnobs) -> bool {
        !Self::embedded(knobs) && knobs.get("storage_bootstrap") == Some("api")
    }

    /// Whether the server authorizes its callers, as its fragment decides: both its identity
    /// and its policy integrations are on, and the gateway signs in with OpenID Connect, whose
    /// issuer the server then trusts (the gateway's own identity integration can be off).
    fn authorizes(
        integrations: &BTreeMap<PlatformFeature, ActiveIntegration>,
        stack: &StackFacts,
    ) -> bool {
        integrations.contains_key(&PlatformFeature::Identity)
            && integrations.contains_key(&PlatformFeature::Policy)
            && stack.gateway_oidc.is_some()
    }

    /// Whether `unitycatalog-users` adds the identity provider's users (once the server
    /// authorizes): the provider keeps its accounts in the stack, or has a service client.
    fn seeds_users(stack: &StackFacts) -> bool {
        stack
            .gateway_oidc
            .as_ref()
            .is_some_and(|o| o.users_config.is_some() || o.service_client.is_some())
    }
}

impl Module for UnityCatalog {
    fn id(&self) -> &ModuleId {
        self.0.id()
    }
    fn model(&self) -> Option<&str> {
        self.0.model()
    }
    fn display_name(&self) -> Option<&str> {
        self.0.display_name()
    }
    fn summary(&self) -> Option<&str> {
        self.0.summary()
    }
    fn category(&self) -> Option<&str> {
        self.0.category()
    }
    fn provider_of(&self) -> Option<&str> {
        self.0.provider_of()
    }
    fn requires(&self) -> &[ModuleId] {
        self.0.requires()
    }
    fn conflicts_with(&self) -> &[ModuleId] {
        self.0.conflicts_with()
    }
    fn needs(&self) -> &[ResourceDemand] {
        self.0.needs()
    }
    fn needs_in(&self, knobs: &ResolvedKnobs) -> Cow<'_, [ResourceDemand]> {
        if Self::embedded(knobs) {
            return Cow::Borrowed(&[]);
        }
        match knobs.get("bucket") {
            Some(bucket) if bucket != "unity" => Cow::Owned(
                self.0
                    .needs()
                    .iter()
                    .cloned()
                    .map(|mut demand| {
                        if demand.resource == Role::OBJECT_STORE {
                            demand.name = bucket.into();
                        }
                        demand
                    })
                    .collect(),
            ),
            _ => Cow::Borrowed(self.0.needs()),
        }
    }
    fn knobs(&self) -> &[Knob] {
        self.0.knobs()
    }
    fn check_knobs(&self, knobs: &ResolvedKnobs) -> Result<(), KnobRejection> {
        if let Some(name) = knobs.get("container_name") {
            let mut chars = name.chars();
            let valid = chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
                && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
            if !valid {
                return Err(KnobRejection::new(
                    "container_name",
                    "must start with a letter or digit and use only letters, digits, `_`, `.`, `-`",
                ));
            }
        }
        if let Some(mounts) = knobs.get("extra_mounts") {
            for mount in mounts.split(';').map(str::trim) {
                if mount.is_empty() || !mount.contains(':') {
                    return Err(KnobRejection::new(
                        "extra_mounts",
                        "needs `;`-separated `source:target[:mode]` entries",
                    ));
                }
                if mount.contains(['"', '\'', '\n', '\r']) {
                    return Err(KnobRejection::new(
                        "extra_mounts",
                        "can't contain quotes or line breaks",
                    ));
                }
            }
        }
        if let Some(paths) = knobs.get("writable_mounts") {
            if knobs.get("extra_mounts").is_none() {
                return Err(KnobRejection::new(
                    "writable_mounts",
                    "needs `extra_mounts` to mount the paths it opens",
                ));
            }
            for path in paths.split(';').map(str::trim) {
                if !(path.starts_with('/') || path.starts_with("${"))
                    || path.contains(['"', '\'', '\n', '\r'])
                {
                    return Err(KnobRejection::new(
                        "writable_mounts",
                        "needs `;`-separated absolute container paths, without quotes",
                    ));
                }
            }
        }
        if let Some(arn) = knobs.get("master_role_arn")
            && !(arn.starts_with("arn:")
                && arn.contains(":role/")
                && !arn.contains(char::is_whitespace))
        {
            return Err(KnobRejection::new(
                "master_role_arn",
                "must be an IAM role ARN (`arn:aws:iam::<account>:role/<name>`)",
            ));
        }
        if let Some(catalog) = knobs.get("default_catalog") {
            let mut chars = catalog.chars();
            let valid = chars
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
            if !valid {
                return Err(KnobRejection::new(
                    "default_catalog",
                    "must be letters, digits, and `_`, not starting with a digit",
                ));
            }
            if !Self::registers_storage(knobs) {
                return Err(KnobRejection::new(
                    "default_catalog",
                    "needs `storage_bootstrap = api` and an object store \
                     (not `embedded_metadata`)",
                ));
            }
        }
        if let Some(context) = knobs.get("build") {
            let path = std::path::Path::new(context);
            let escapes = path
                .components()
                .any(|c| !matches!(c, std::path::Component::Normal(_)));
            if context.trim().is_empty()
                || escapes
                || context.contains(['"', '\'', '\n', '\r', '\\'])
            {
                return Err(KnobRejection::new(
                    "build",
                    "must be a relative path inside the render root (no `..`, `/`, or `.` prefix)",
                ));
            }
        }
        Ok(())
    }
    fn provides(&self) -> &Provides {
        self.0.provides()
    }
    fn secrets_in(&self, knobs: &ResolvedKnobs, stack: &StackFacts) -> Cow<'_, [DeclaredSecret]> {
        if Self::embedded(knobs) {
            Cow::Borrowed(&[])
        } else {
            self.0.secrets_in(knobs, stack)
        }
    }
    fn helpers_in(&self, knobs: &ResolvedKnobs) -> Cow<'_, [HelperService]> {
        // Each helper under the condition its fragment renders it with.
        let writable =
            knobs.get("writable_mounts").is_some() && knobs.get("extra_mounts").is_some();
        let helpers =
            self.0
                .provides()
                .helpers
                .iter()
                .filter(|helper| match helper.name.as_str() {
                    UNITY_CATALOG_SCHEMA => !Self::embedded(knobs),
                    UNITY_CATALOG_STORAGE => Self::registers_storage(knobs),
                    UNITY_CATALOG_MOUNTS => writable,
                    // Only once the server authorizes (see `helpers_with`).
                    UNITY_CATALOG_ADMIN_TOKEN | UNITY_CATALOG_USERS => false,
                    _ => true,
                });
        Cow::Owned(helpers.cloned().collect())
    }
    fn helpers_with(
        &self,
        knobs: &ResolvedKnobs,
        integrations: &BTreeMap<PlatformFeature, ActiveIntegration>,
        stack: &StackFacts,
    ) -> Cow<'_, [HelperService]> {
        let mut helpers = self.helpers_in(knobs).into_owned();
        // Once the server authorizes its callers, the fragment signs an admin token to add the
        // identity provider's users and register storage with.
        if Self::authorizes(integrations, stack) {
            let seeds = Self::seeds_users(stack);
            if seeds || Self::registers_storage(knobs) {
                helpers.push(HelperService::init(UNITY_CATALOG_ADMIN_TOKEN));
            }
            if seeds {
                helpers.push(HelperService::init(UNITY_CATALOG_USERS));
            }
        }
        Cow::Owned(helpers)
    }
    fn render_for(&self, target: &TargetId) -> Option<&RenderSpec> {
        self.0.render_for(target)
    }
    fn services(&self, knobs: &ResolvedKnobs) -> Vec<ServiceSpec> {
        self.0.services(knobs)
    }
}

/// The configuration mangrove's Unity Catalog server runs with wherever it runs, before its
/// placement's `encryption` block: mounted in its container, and the `UC_SERVER_CONFIG_YAML` a
/// Neon Function is deployed with.
const UNITY_CATALOG_RS_CONFIG: &str =
    include_str!("../../templates/modules/unity-catalog-rs/uc-server.yaml");
/// What the container adds to [`UNITY_CATALOG_RS_CONFIG`]: where it listens, and its database.
const UNITY_CATALOG_RS_LOCAL: &str =
    include_str!("../../templates/modules/unity-catalog-rs/server.local.yaml");
/// The container's `encryption`: through the secret server's key service.
const UNITY_CATALOG_RS_KEY_SERVICE: &str =
    include_str!("../../templates/modules/unity-catalog-rs/encryption.key-service.yaml");
/// The function's `encryption`: a local key-encryption key, from [`UNITY_CATALOG_RS_KEK`].
const UNITY_CATALOG_RS_LOCAL_KEK: &str =
    include_str!("../../templates/modules/unity-catalog-rs/encryption.local.yaml");
/// The variable mangrove's server reads its key-encryption key from as a function, and the one
/// a container's keyring is imported from.
const UNITY_CATALOG_RS_KEK: &str = "UC_SERVER_KEK";
/// The variable a Unity Catalog function's deployment reads its policy decision point's URL
/// from, when its policy integration is on.
const UNITY_CATALOG_RS_PDP_URL: &str = "AUTHZ_URL";
/// The Unity Catalog container's database env file.
const UNITY_CATALOG_RS_DATABASE_ENV: &str =
    include_str!("../../templates/modules/unity-catalog-rs/database.env.jinja");
/// The key the container seals under through the key service.
const UNITY_CATALOG_RS_KEY: &str = "server-kek";
/// The id the server sealed under with [`UNITY_CATALOG_RS_KEK`], kept as an alias of the
/// keyring's version 1.
const UNITY_CATALOG_RS_KEK_ID: &str = "kek-1";

/// `unity-catalog-rs` — mangrove's Rust Unity Catalog server, another implementation of
/// [`UNITY_CATALOG_API`]. It keeps the OSS server's service name, port and REST path, so
/// consumers reach either one the same way.
///
/// Both placements run one configuration document ([`UNITY_CATALOG_RS_CONFIG`]), and differ
/// in how the server seals what it stores:
///
/// - The container mounts it with the listen address and the database added, and seals
///   through the secret server's key service, under the keyring of its key `server-kek`
///   ([`Provides::keys`]). It holds no key-encryption key: the socket and the key's name are
///   all it gets. An environment that ran it with `UC_SERVER_KEK` has that key imported as
///   version 1, aliased `kek-1` ([`Provides::key_imports`]).
/// - Run as a Neon Function, which can't reach the socket, the deployment sets it as
///   `UC_SERVER_CONFIG_YAML` with a local key-encryption key read from `UC_SERVER_KEK`
///   ([`Provides::function_secrets`]), and the branch supplies the database.
fn unity_catalog_rs() -> Arc<dyn Module> {
    let mut provides = Provides {
        helpers: vec![HelperService::init("unitycatalog-migrate")],
        // The Neon Function deployed from mangrove's server library.
        function: Some("unitycatalog".into()),
        function_env: [(
            "UC_SERVER_CONFIG_YAML".to_string(),
            format!("{UNITY_CATALOG_RS_CONFIG}\n{UNITY_CATALOG_RS_LOCAL_KEK}"),
        )]
        .into(),
        function_secrets: vec![UNITY_CATALOG_RS_KEK.into()],
        keys: vec![UNITY_CATALOG_RS_KEY.into()],
        key_imports: [(
            UNITY_CATALOG_RS_KEY.to_string(),
            KeyImport::new(UNITY_CATALOG_RS_KEK, UNITY_CATALOG_RS_KEK_ID),
        )]
        .into(),
        api: Some(UNITY_CATALOG_API.into()),
        // Its authorizer asks a policy decision point over olai-auth's API, for callers it
        // authenticated itself. As a function, the deployment gets the decision point's URL in
        // `AUTHZ_URL` and the token it presents in `AUTHZ_TOKEN_UNITYCATALOG` (the names a
        // `policy: { url: { env: AUTHZ_URL }, token: { env: AUTHZ_TOKEN_UNITYCATALOG } }`
        // block reads); the decision point must then run as a function on the same branch.
        integrations: vec![
            IntegrationSpec::new(PlatformFeature::Policy, &[protocol::OLAI_AUTHORIZE])
                .noting(
                    "`olai-pdp` serves it; its authorizer also needs callers to present \
                     olai-auth tokens, which the gateway's sign-in doesn't issue",
                )
                .as_function_env(UNITY_CATALOG_RS_PDP_URL, &[OLAI_PDP_UNITY_CATALOG_TOKEN]),
        ],
        // As a function, the function's own step says where the key goes instead.
        deploy: vec![DeployStepSpec::new(
            "kek",
            DeployPhase::Configure,
            "Give Unity Catalog's key a keyring",
            include_str!("../../templates/modules/unity-catalog-rs/kek.deploy.md.jinja"),
        )],
        ..Provides::default()
    };
    provides.client_env.insert(
        "UNITY_CATALOG_URL".into(),
        ClientValue::endpoint(UNITY_CATALOG_SERVICE, "rest", UrlPart::Full),
    );
    Arc::new(UnityCatalogRs(DataModule {
        id: ModuleId::from("unity-catalog-rs"),
        model: Some("mangrove".into()),
        display_name: Some("Unity Catalog (Rust)".into()),
        summary: Some(
            "mangrove's Rust Unity Catalog server; the same REST API, in a container or as a \
             Neon Function."
                .into(),
        ),
        category: Some("catalog".into()),
        provider_of: Some(Role::DATA_CATALOG.into()),
        requires: vec![ModuleId::from("envoy")],
        conflicts_with: vec![],
        // The database URL is read straight from the resolved connection in the env file, so
        // nothing is bound into the module's env here.
        needs: vec![ResourceDemand {
            resource: Role::RELATIONAL_DB.into(),
            name: "unitycatalog".into(),
            provider: None,
            bind: ConnectionBinding::default(),
        }],
        service_specs: vec![ServiceSpec {
            name: UNITY_CATALOG_SERVICE.into(),
            role: Role::data_catalog(),
            placement: container(UNITY_CATALOG_SERVICE),
            base_path: String::new(),
            endpoints: vec![Endpoint::api(
                "rest",
                UNITY_CATALOG_PORT,
                "/api/2.1/unity-catalog",
                Rewrite::Inherit,
            )],
            depends_on: vec![],
        }],
        provides,
        knobs: vec![string_knob(
            "image",
            "Unity Catalog image",
            Some(images::UNITY_CATALOG_RS),
            IMAGE_HELP,
            None,
        )],
        renders: BTreeMap::from([
            (
                TargetId::compose(),
                template_with_files(
                    include_str!("../../templates/modules/unity-catalog-rs/compose.yaml.jinja"),
                    vec![
                        config_file(
                            "config.yaml",
                            "unity_catalog_rs_config",
                            &format!(
                                "{UNITY_CATALOG_RS_LOCAL}\n{UNITY_CATALOG_RS_CONFIG}\n\
                                 {UNITY_CATALOG_RS_KEY_SERVICE}"
                            ),
                        ),
                        sensitive_file(".env/unitycatalog.env", UNITY_CATALOG_RS_DATABASE_ENV),
                    ],
                ),
            ),
            // No secret server runs in a cluster: the server seals under a local key-encryption
            // key, as it does as a Neon Function.
            (
                TargetId::kubernetes(),
                template_with_files(
                    include_str!(
                        "../../templates/modules/unity-catalog-rs/kubernetes.values.yaml.jinja"
                    ),
                    vec![
                        config_file(
                            "config.yaml",
                            "unity_catalog_rs_config",
                            &format!(
                                "{UNITY_CATALOG_RS_LOCAL}\n{UNITY_CATALOG_RS_CONFIG}\n\
                                 {UNITY_CATALOG_RS_LOCAL_KEK}"
                            ),
                        ),
                        sensitive_file(".env/unitycatalog.env", UNITY_CATALOG_RS_DATABASE_ENV),
                    ],
                ),
            ),
        ]),
    }))
}

/// [`unity_catalog_rs`]: a data module that seals through the secret server's key service in
/// compose, and under a local key-encryption key on Kubernetes, where no secret server runs.
/// There it keeps no keys and instead reads [`UNITY_CATALOG_RS_KEK`] at launch, a minted
/// secret the runtime generates once and keeps.
struct UnityCatalogRs(DataModule);

impl UnityCatalogRs {
    fn on_kubernetes(stack: &StackFacts) -> bool {
        stack.target == TargetId::kubernetes()
    }
}

impl Module for UnityCatalogRs {
    fn id(&self) -> &ModuleId {
        self.0.id()
    }
    fn model(&self) -> Option<&str> {
        self.0.model()
    }
    fn display_name(&self) -> Option<&str> {
        self.0.display_name()
    }
    fn summary(&self) -> Option<&str> {
        self.0.summary()
    }
    fn category(&self) -> Option<&str> {
        self.0.category()
    }
    fn provider_of(&self) -> Option<&str> {
        self.0.provider_of()
    }
    fn requires(&self) -> &[ModuleId] {
        self.0.requires()
    }
    fn conflicts_with(&self) -> &[ModuleId] {
        self.0.conflicts_with()
    }
    fn needs(&self) -> &[ResourceDemand] {
        self.0.needs()
    }
    fn knobs(&self) -> &[Knob] {
        self.0.knobs()
    }
    fn secrets_in(&self, knobs: &ResolvedKnobs, stack: &StackFacts) -> Cow<'_, [DeclaredSecret]> {
        if !Self::on_kubernetes(stack) {
            return self.0.secrets_in(knobs, stack);
        }
        let mut secrets = self.0.secrets_in(knobs, stack).into_owned();
        secrets.push(
            DeclaredSecret::required(
                UNITY_CATALOG_RS_KEK,
                "Unity Catalog's key-encryption key (32 random bytes, base64)",
            )
            .minted(),
        );
        Cow::Owned(secrets)
    }
    fn keys_in(&self, knobs: &ResolvedKnobs, stack: &StackFacts) -> Cow<'_, [String]> {
        if Self::on_kubernetes(stack) {
            Cow::Borrowed(&[])
        } else {
            self.0.keys_in(knobs, stack)
        }
    }
    fn provides(&self) -> &Provides {
        self.0.provides()
    }
    fn render_for(&self, target: &TargetId) -> Option<&RenderSpec> {
        self.0.render_for(target)
    }
    fn runs_nothing(&self) -> bool {
        self.0.runs_nothing()
    }
    fn services(&self, knobs: &ResolvedKnobs) -> Vec<ServiceSpec> {
        self.0.services(knobs)
    }
}

/// `jaeger` — all-in-one OTLP tracing backend, UI fronted at `/jaeger`.
fn jaeger() -> Arc<dyn Module> {
    let mut provides = Provides::default();
    // Clients export traces over OTLP/HTTP through the gateway (`/v1/traces` on the shared
    // listener), so host-side apps reach Jaeger without it publishing a port. The
    // signal-specific variable is used as-is by OTel SDKs; the generic
    // `OTEL_EXPORTER_OTLP_ENDPOINT` would also send metrics and logs, which Jaeger rejects.
    provides.client_env.insert(
        "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT".into(),
        ClientValue::endpoint("jaeger", "otlp_http", UrlPart::Full),
    );
    provides.client_env.insert(
        "OTEL_EXPORTER_OTLP_TRACES_PROTOCOL".into(),
        ClientValue::literal("http/protobuf"),
    );
    // In-network, services export straight to its OTLP ports.
    provides.protocols = vec![
        ProtocolOffer::new(protocol::OTLP_GRPC, "otlp_grpc"),
        ProtocolOffer::new(protocol::OTLP_HTTP, "otlp_http").at("/v1/traces"),
    ];
    Arc::new(DataModule {
        id: ModuleId::from("jaeger"),
        model: Some("jaeger".into()),
        display_name: Some("Jaeger".into()),
        summary: Some("All-in-one OTLP tracing backend with the Jaeger UI.".into()),
        category: Some("observability".into()),
        provider_of: Some(Role::TRACING.into()),
        // The gateway fronts its UI when there is one; a gatewayless stack publishes it.
        requires: vec![],
        conflicts_with: vec![],
        needs: vec![],
        service_specs: vec![ServiceSpec {
            name: "jaeger".into(),
            role: Role::tracing(),
            placement: container("jaeger"),
            // The Jaeger UI is fronted at `/jaeger`.
            base_path: "/jaeger".into(),
            endpoints: vec![
                Endpoint::ui_prefixable("ui", 16686, Some(16686)),
                // OTLP/gRPC ingest, reached directly in-network (not gatewayed).
                Endpoint::internal("otlp_grpc", Scheme::Grpc, 4317, Some(4317)),
                // OTLP/HTTP trace ingest, fronted at the OTLP-standard path: the client-facing
                // export endpoint (see `client_env` above).
                Endpoint::api("otlp_http", 4318, "/v1/traces", Rewrite::Passthrough),
            ],
            depends_on: vec![],
        }],
        provides,
        knobs: vec![string_knob(
            "image",
            "Jaeger image",
            Some(images::JAEGER),
            IMAGE_HELP,
            Some("JAEGER_IMAGE"),
        )],
        renders: template(include_str!(
            "../../templates/modules/jaeger/compose.yaml.jinja"
        ))
        .for_compose(),
    })
}

/// The knob key gating Headwaters' bundled lineage UI.
const HEADWATERS_SERVE_UI: &str = "serve_ui";
const HEADWATERS_SERVE_UI_LEGACY: &str = "HEADWATERS_SERVE_UI";

/// Headwaters' baked-in, Databricks-style OpenLineage REST API path — a server constant the
/// planner must know to match the API route at the gateway (analogous to Unity Catalog's
/// `/api/2.1/unity-catalog`). The API is always served here; when the UI relocates the whole
/// surface under a base path, the gateway rewrites this prefix to carry the base path.
const HEADWATERS_API_PREFIX: &str = "/api/v1/lineage";

/// The base path Headwaters' whole surface (UI, REST read API, ConnectRPC, ingest) is served
/// under, told to the server via the generated `config.toml`'s `[ui].base_path`.
const HEADWATERS_BASE_PATH: &str = "/lineage";

/// `headwaters` — an OpenLineage lineage service, and the baseline's one *logic* module: the
/// set of services and routes it emits varies with a knob, so it implements [`Module`] by hand
/// rather than being a [`DataModule`].
///
/// Its whole surface is served under [`HEADWATERS_BASE_PATH`] (`/lineage`), and its OpenLineage
/// ingest path is additionally fronted at a fixed, Databricks-style path
/// ([`HEADWATERS_API_PREFIX`], `/api/v1/lineage`) rewritten under the base path. The bundled web
/// UI is gated on the `serve_ui` knob, which decides whether `/lineage` is fronted as a
/// [`UiPrefixable`](crate::RouteIntent::UiPrefixable) UI or as an [`Api`](crate::RouteIntent::Api) passthrough
/// (API-only, e.g. behind a custom UI) — the knob-driven service shape a `DataModule` cannot
/// express.
///
/// It demands only a `relational_db` (named `lineage`); Postgres provisions the database and
/// the planner injects the `db:service_healthy` gate.
struct Headwaters {
    id: ModuleId,
    needs: Vec<ResourceDemand>,
    knobs: Vec<Knob>,
    provides: Provides,
    render: RenderSpec,
    requires: Vec<ModuleId>,
}

impl Headwaters {
    fn new() -> Self {
        Headwaters {
            id: ModuleId::from("headwaters"),
            // Only the gateway is a hard module dependency; the relational store arrives as a
            // demand (auto-provisioned), and its startup gate is injected by the planner.
            requires: vec![ModuleId::from("envoy")],
            // The DSN is read straight from the resolved connection in the fragment
            // (`connections.relational_db.0.url`) — so nothing is bound into Headwaters' env
            // here.
            needs: vec![ResourceDemand {
                resource: Role::RELATIONAL_DB.into(),
                name: "lineage".into(),
                provider: None,
                bind: ConnectionBinding::default(),
            }],
            // Whether to serve the bundled lineage UI. The value lands in the module's
            // `InjectedEnv` under `HEADWATERS_SERVE_UI` (the generated `config.toml` reads it as
            // `ui.serve`), and it also drives `services()`'s route choice below.
            knobs: vec![
                Knob {
                    key: HEADWATERS_SERVE_UI.into(),
                    title: Some("Serve the lineage UI".into()),
                    kind: KnobKind::Bool,
                    default: Some("true".into()),
                    required: false,
                    help: Some(
                        "Serve the bundled lineage web UI. Turn off to run the service API-only \
                         (e.g. when embedding a custom UI built on the shipped components)."
                            .into(),
                    ),
                    aliases: vec![HEADWATERS_SERVE_UI_LEGACY.into()],
                    advanced: false,
                },
                string_knob(
                    "image",
                    "Headwaters image",
                    Some(images::HEADWATERS),
                    IMAGE_HELP,
                    Some("HEADWATERS_IMAGE"),
                ),
            ],
            // The OpenLineage client contract (`OPENLINEAGE_URL` + `OPENLINEAGE_ENDPOINT`), as
            // read by e.g. `datafusion-openlineage`. The ingest path is the static API prefix
            // at the gateway regardless of the UI knob; the gateway applies any base-path
            // rewrite, so clients never see it.
            provides: Provides {
                helpers: vec![HelperService::init("headwaters-migrate")],
                // It can also run as a Neon Function (see `plan::site_hosted`).
                function: Some("headwaters".into()),
                client_env: [
                    (
                        "OPENLINEAGE_URL".to_string(),
                        ClientValue::endpoint("headwaters", "api", UrlPart::Origin),
                    ),
                    (
                        "OPENLINEAGE_ENDPOINT".to_string(),
                        ClientValue::endpoint("headwaters", "api", UrlPart::Path),
                    ),
                ]
                .into(),
                ..Provides::default()
            },
            // The service config is rendered to a mounted `config.toml` (so an environment's
            // effective Headwaters config is inspectable on disk) rather than threaded as
            // individual env vars; the DSN stays in `DATABASE_URL`, which Headwaters overlays
            // over the file so the secret never lands in the checked-in config.
            render: template_with_files(
                include_str!("../../templates/modules/headwaters/compose.yaml.jinja"),
                vec![
                    config_file(
                        "config.toml",
                        "headwaters_config",
                        include_str!("../../templates/modules/headwaters/config.toml.jinja"),
                    ),
                    sensitive_file(
                        ".env/headwaters-migrate.env",
                        include_str!("../../templates/modules/headwaters/database.env.jinja"),
                    ),
                    sensitive_file(
                        ".env/headwaters.env",
                        include_str!("../../templates/modules/headwaters/database.env.jinja"),
                    ),
                ],
            ),
        }
    }
}

impl Module for Headwaters {
    fn id(&self) -> &ModuleId {
        &self.id
    }
    fn model(&self) -> Option<&str> {
        Some("headwaters")
    }
    fn display_name(&self) -> Option<&str> {
        Some("Headwaters")
    }
    fn summary(&self) -> Option<&str> {
        Some("OpenLineage lineage service; Databricks-style API + optional UI.")
    }
    fn category(&self) -> Option<&str> {
        Some("lineage")
    }
    fn provider_of(&self) -> Option<&str> {
        Some(Role::LINEAGE)
    }
    fn requires(&self) -> &[ModuleId] {
        &self.requires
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
        (target.as_str() == TargetId::COMPOSE).then_some(&self.render)
    }
    fn services(&self, knobs: &ResolvedKnobs) -> Vec<ServiceSpec> {
        // The gateway fronts the base path either as a `UiPrefixable` UI (UI on) or as an `Api`
        // passthrough (UI off: a custom UI built on the shipped components still needs the read
        // API and ConnectRPC behind it). The ingest path is matched at its static prefix either way.
        let serve_ui = knobs.bool(HEADWATERS_SERVE_UI, true);
        let surface = if serve_ui {
            Endpoint::ui_prefixable("ui", 8091, None)
        } else {
            // The same prefix, fronted as an API: REST reads, ConnectRPC and ingest, but no UI.
            Endpoint::api("surface", 8091, HEADWATERS_BASE_PATH, Rewrite::Passthrough)
        };
        let endpoints = vec![
            surface,
            Endpoint::api("api", 8091, HEADWATERS_API_PREFIX, Rewrite::Inherit),
        ];
        vec![ServiceSpec {
            name: "headwaters".into(),
            role: Role::lineage(),
            placement: container("headwaters"),
            base_path: HEADWATERS_BASE_PATH.into(),
            endpoints,
            // Demand-driven, like MLflow: the planner injects the chosen relational-db
            // provider's gate into the fragment's `depends_on`.
            depends_on: vec![],
        }]
    }
}

fn headwaters() -> Arc<dyn Module> {
    Arc::new(Headwaters::new())
}

/// The [`omnigent`] knob for running an agent host inside the stack.
const OMNIGENT_HOST_KNOB: &str = "host";
/// The [`omnigent`] knob choosing where its host's harnesses call models.
const OMNIGENT_UPSTREAM_KNOB: &str = "upstream";
/// The [`omnigent`] knob choosing where its sessions run.
const OMNIGENT_SANDBOX_HOST_KNOB: &str = "sandbox_host";

/// Whether an `omnigent` with the given knobs runs its agent host in the stack: its `host`
/// knob is on and the gateway is open (under forward-auth a host can't present the
/// gateway-asserted identity).
fn omnigent_runs_host(knobs: &ResolvedKnobs, stack: &StackFacts) -> bool {
    knobs.bool(OMNIGENT_HOST_KNOB, true) && !stack.gateway_auth
}

/// Whether an `omnigent` with the given knobs runs its sessions on a Databricks workspace's
/// sandbox host.
fn omnigent_sandbox_on_databricks(knobs: &ResolvedKnobs) -> bool {
    knobs.get(OMNIGENT_SANDBOX_HOST_KNOB) == Some("databricks")
}

/// Where an `omnigent` host's harnesses call models with the given knobs, in `stack`: its
/// `upstream` knob, with `auto` standing for MLflow's AI Gateway. An error says why the
/// choice doesn't fit the stack.
fn omnigent_upstream<'a>(knobs: &'a ResolvedKnobs, stack: &StackFacts) -> Result<&'a str, String> {
    match knobs.get(OMNIGENT_UPSTREAM_KNOB).unwrap_or("auto") {
        "auto" | "mlflow" if !stack.has("mlflow") => Err(
            "needs the `mlflow` module for its AI Gateway; add it, or choose the `neon`, \
             `databricks` or `keys` upstream"
                .into(),
        ),
        "auto" => Ok("mlflow"),
        other => Ok(other),
    }
}

/// The secrets an `omnigent` host reads with the given upstream (see [`Provides::secrets`]).
fn omnigent_secrets(upstream: &str) -> Vec<DeclaredSecret> {
    match upstream {
        "neon" => vec![
            DeclaredSecret::required(
                "NEON_AI_GATEWAY_BASE_URL",
                "The Neon AI Gateway of the environment's branch (its bare host).",
            ),
            DeclaredSecret::required(
                "NEON_AI_GATEWAY_TOKEN",
                "A Neon credential with the `ai_gateway:invoke` scope on the environment's \
                 branch.",
            ),
        ],
        "databricks" => vec![
            DeclaredSecret::required(
                "DATABRICKS_HOST",
                "The Databricks workspace URL whose serving endpoints the agents call.",
            ),
            DeclaredSecret::optional(
                "DATABRICKS_METADATA_SERVICE_URL",
                "A Databricks SDK metadata-service token endpoint the agents fetch workspace \
                 tokens from (the desktop serves one per Databricks profile).",
            ),
            DeclaredSecret::optional(
                "DATABRICKS_TOKEN",
                "A static workspace token, used without the token endpoint; it stops working \
                 when it expires.",
            ),
        ],
        "keys" => vec![
            DeclaredSecret::optional("ANTHROPIC_API_KEY", "Anthropic API key, for Claude."),
            DeclaredSecret::optional("OPENAI_API_KEY", "OpenAI API key, for Codex."),
        ],
        _ => vec![],
    }
}
/// Where Omnigent serves its whole surface (web UI, `/v1` API, WebSockets, SSE) at the gateway.
const OMNIGENT_BASE_PATH: &str = "/omnigent";
/// The port Omnigent's server image listens on.
const OMNIGENT_PORT: u16 = 8000;

/// `omnigent` — the Omnigent agent platform: a coordinating server (web UI + API) behind the
/// gateway, and an agent host in the stack that runs the agents.
///
/// The host is what makes agents part of the environment. It loads the stack's
/// container-vantage client env (every selected module's address, through the gateway) and
/// forwards it to each agent. It gets its models from [`mlflow`]'s AI Gateway, which holds
/// the provider keys, so the host carries none. Agents reach [`uc_mcp`]'s tools the same way,
/// so the graph draws Omnigent using it when the stack has it.
///
/// The host runs only while the gateway is open. Under forward-auth the server trusts the
/// gateway-asserted `Remote-Email`, and a host can't present that identity, so it is dropped;
/// browsers and laptop hosts still reach the server through the gateway.
struct Omnigent {
    id: ModuleId,
    requires: Vec<ModuleId>,
    needs: Vec<ResourceDemand>,
    knobs: Vec<Knob>,
    provides: Provides,
    render: RenderSpec,
}

impl Omnigent {
    fn new() -> Self {
        Omnigent {
            id: ModuleId::from("omnigent"),
            // The gateway fronts the server. The agents' models come from MLflow's AI Gateway
            // when the stack has one, else straight from the upstream (`upstream` knob).
            requires: vec![ModuleId::from("envoy")],
            // The server's state (sessions, agents, hosts) lives in the stack's relational store;
            // the fragment reads the DSN straight from the resolved connection.
            needs: vec![ResourceDemand {
                resource: Role::RELATIONAL_DB.into(),
                name: "omnigent".into(),
                provider: None,
                bind: ConnectionBinding::default(),
            }],
            knobs: vec![
                Knob {
                    key: OMNIGENT_HOST_KNOB.into(),
                    title: Some("Run an agent host in the stack".into()),
                    kind: KnobKind::Bool,
                    default: Some("true".into()),
                    required: false,
                    help: Some(
                        "Run agents in a host container on the stack's network, with the \
                         lakehouse's client env and models from MLflow's AI Gateway. Off: \
                         attach your own host with `omnigent host $OMNIGENT_URL`. Always off \
                         while the gateway authenticates."
                            .into(),
                    ),
                    aliases: vec![],
                    advanced: false,
                },
                Knob {
                    key: OMNIGENT_UPSTREAM_KNOB.into(),
                    title: Some("Models from".into()),
                    kind: KnobKind::Enum {
                        options: vec![
                            "auto".into(),
                            "mlflow".into(),
                            "neon".into(),
                            "databricks".into(),
                            "keys".into(),
                        ],
                    },
                    default: Some("auto".into()),
                    required: false,
                    help: Some(
                        "Where the host's harnesses call models. `mlflow`: the stack's MLflow \
                         AI Gateway, which holds the credentials and traces every call. \
                         Without MLflow, the upstream directly: `neon`, the Neon AI Gateway of \
                         the environment's branch (NEON_AI_GATEWAY_BASE_URL, \
                         NEON_AI_GATEWAY_TOKEN); `databricks`, a workspace's serving endpoints \
                         (DATABRICKS_HOST, with tokens from DATABRICKS_METADATA_SERVICE_URL or \
                         DATABRICKS_TOKEN); `keys`, the providers (ANTHROPIC_API_KEY, \
                         OPENAI_API_KEY). `auto`: `mlflow`, which the stack must then have."
                            .into(),
                    ),
                    aliases: vec![],
                    advanced: false,
                },
                Knob {
                    key: OMNIGENT_SANDBOX_HOST_KNOB.into(),
                    title: Some("Sessions run on".into()),
                    kind: KnobKind::Enum {
                        options: vec!["local".into(), "databricks".into()],
                    },
                    default: Some("local".into()),
                    required: false,
                    help: Some(
                        "Where Omnigent's sessions run. `local`: on the agent hosts attached to \
                         the server (the stack's host, or your own). `databricks`: on the \
                         sandbox host of a Databricks workspace (DATABRICKS_HOST, passed to \
                         the server); the graph draws it in the Databricks group."
                            .into(),
                    ),
                    aliases: vec![],
                    advanced: true,
                },
                Knob {
                    advanced: false,
                    ..string_knob(
                        "model",
                        "Agent model",
                        Some("claude-opus-5-5"),
                        "The model agents use by default: an AI Gateway endpoint name (see \
                     mlflow.ai_gateway_models), or the upstream's model id. Under the \
                     `databricks` upstream it names the serving endpoint \
                     `databricks-<model>`.",
                        None,
                    )
                },
                Knob {
                    advanced: false,
                    ..string_knob(
                        "fast_model",
                        "Background model",
                        Some("claude-haiku-5-5"),
                        "The model harnesses use for quick background calls, named like \
                     `model`.",
                        None,
                    )
                },
                string_knob(
                    "image",
                    "Omnigent server image",
                    Some(images::OMNIGENT_SERVER),
                    IMAGE_HELP,
                    Some("OMNIGENT_IMAGE"),
                ),
                string_knob(
                    "host_image",
                    "Omnigent host image",
                    Some(images::OMNIGENT_HOST),
                    IMAGE_HELP,
                    Some("OMNIGENT_HOST_IMAGE"),
                ),
                string_knob(
                    "features",
                    "Release features",
                    None,
                    "Omnigent's release features to turn on or off, comma-separated, as the \
                     server's OMNIGENT_FEATURES: a name turns a feature on, `-name` turns it \
                     off (`workspace_api_server_access,-spaces`). Empty keeps the image's \
                     defaults.",
                    None,
                ),
            ],
            // Where a client (`omnigent run --server`, `omnigent host`) reaches the server: its
            // whole surface sits under the base path.
            provides: Provides {
                client_env: [(
                    "OMNIGENT_URL".to_string(),
                    ClientValue::endpoint("omnigent", "ui", UrlPart::Full),
                )]
                .into(),
                // Signs users in by the identity the gateway asserts (`Remote-Email`).
                integrations: vec![IntegrationSpec::via_gateway(PlatformFeature::Identity)],
                ..Provides::default()
            },
            render: template_with_files(
                include_str!("../../templates/modules/omnigent/compose.yaml.jinja"),
                vec![
                    sensitive_file(
                        ".env/omnigent.env",
                        include_str!("../../templates/modules/omnigent/omnigent.env.jinja"),
                    ),
                    // The `databricks` upstream's provider config and token helper: the
                    // workspace and token endpoint stay `$VAR`s, read at run time.
                    config_file(
                        "databricks/config.yaml",
                        "omnigent_databricks_config",
                        include_str!(
                            "../../templates/modules/omnigent/databricks/config.yaml.jinja"
                        ),
                    ),
                    config_file(
                        "databricks/databricks_token.py",
                        "omnigent_databricks_token",
                        include_str!(
                            "../../templates/modules/omnigent/databricks/databricks_token.py"
                        ),
                    ),
                    // The MCP registry: one service per egress route serving MCP. Only with
                    // such a route; the egress gateway adds the credential, so none is here.
                    config_file(
                        "mcp-registry.yaml",
                        "omnigent_mcp_registry",
                        include_str!("../../templates/modules/omnigent/mcp-registry.yaml.jinja"),
                    ),
                ],
            ),
        }
    }
}

impl Module for Omnigent {
    fn id(&self) -> &ModuleId {
        &self.id
    }
    fn model(&self) -> Option<&str> {
        Some("omnigent")
    }
    fn display_name(&self) -> Option<&str> {
        Some("Omnigent")
    }
    fn summary(&self) -> Option<&str> {
        Some(
            "AI-agent platform; agents run in the stack, models via MLflow's AI Gateway or an upstream.",
        )
    }
    fn category(&self) -> Option<&str> {
        Some("agents")
    }
    fn provider_of(&self) -> Option<&str> {
        Some(Role::AGENT_PLATFORM)
    }
    fn requires(&self) -> &[ModuleId] {
        &self.requires
    }
    fn needs(&self) -> &[ResourceDemand] {
        &self.needs
    }
    fn knobs(&self) -> &[Knob] {
        &self.knobs
    }
    fn check_stack(&self, knobs: &ResolvedKnobs, stack: &StackFacts) -> Result<(), KnobRejection> {
        omnigent_upstream(knobs, stack)
            .map(drop)
            .map_err(|reason| KnobRejection::new(OMNIGENT_UPSTREAM_KNOB, reason))
    }
    fn check_egress_route(&self, route: &EgressRoute) -> Result<(), String> {
        match &route.mcp {
            Some(mcp) => omnigent_mcp_service(&route.name, mcp),
            None => Ok(()),
        }
    }
    fn secrets_in(&self, knobs: &ResolvedKnobs, stack: &StackFacts) -> Cow<'_, [DeclaredSecret]> {
        // The upstream's are the host's; the sandbox host's workspace is the server's.
        let mut secrets = if omnigent_runs_host(knobs, stack) {
            omnigent_secrets(omnigent_upstream(knobs, stack).unwrap_or_default())
        } else {
            Vec::new()
        };
        if omnigent_sandbox_on_databricks(knobs) {
            secrets.retain(|s| s.name != "DATABRICKS_HOST");
            secrets.insert(
                0,
                DeclaredSecret::required(
                    "DATABRICKS_HOST",
                    "The Databricks workspace URL whose serving endpoints the agents call, and \
                     whose sandbox host runs Omnigent's sessions.",
                ),
            );
        }
        Cow::Owned(secrets)
    }
    fn calls_outside_in(&self, knobs: &ResolvedKnobs, stack: &StackFacts) -> Vec<OutsideService> {
        let mut calls = Vec::new();
        // The host's harnesses call the upstream; a host attached from outside the stack
        // brings its own configuration.
        if omnigent_runs_host(knobs, stack)
            && let Some(gateway) = omnigent_upstream(knobs, stack)
                .ok()
                .and_then(cloud_ai_gateway)
        {
            calls.push(gateway);
        }
        if omnigent_sandbox_on_databricks(knobs) {
            calls.push(OutsideService {
                cloud: DATABRICKS_CLOUD.into(),
                service: "sandbox-host".into(),
                role: Role::SANDBOX_HOST.into(),
                display_name: "Sandbox host".into(),
                summary: "The Databricks workspace's sandbox host Omnigent runs sessions on."
                    .into(),
                protocol: "HTTP".into(),
                auth: EdgeAuth::Native,
            });
        }
        calls
    }
    fn integrates_with_in(&self, knobs: &ResolvedKnobs, stack: &StackFacts) -> Vec<ModuleId> {
        let mut with = match omnigent_upstream(knobs, stack) {
            Ok("mlflow") => vec![ModuleId::from("mlflow")],
            _ => vec![],
        };
        // Agents get every MCP server's address in their client env, wherever their host runs.
        if stack.has(UC_MCP_SERVICE) {
            with.push(ModuleId::from(UC_MCP_SERVICE));
        }
        with
    }
    fn provides(&self) -> &Provides {
        &self.provides
    }
    fn render_for(&self, target: &TargetId) -> Option<&RenderSpec> {
        (target.as_str() == TargetId::COMPOSE).then_some(&self.render)
    }
    fn services(&self, knobs: &ResolvedKnobs) -> Vec<ServiceSpec> {
        self.services_in(knobs, &StackFacts::default())
    }
    fn services_in(&self, knobs: &ResolvedKnobs, stack: &StackFacts) -> Vec<ServiceSpec> {
        // The server relocates its whole surface under the base path (told via
        // `OMNIGENT_WEB_BASE_PATH`), so one prefixable endpoint fronts the UI, the `/v1` API and
        // its WebSockets. Session views stream over SSE, so the route carries no timeout.
        let mut services = vec![ServiceSpec {
            name: "omnigent".into(),
            role: Role::agent_platform(),
            placement: container("omnigent"),
            base_path: OMNIGENT_BASE_PATH.into(),
            endpoints: vec![Endpoint::ui_prefixable("ui", OMNIGENT_PORT, None).streaming()],
            // Demand-driven: the planner injects the chosen relational-db provider's gate.
            depends_on: vec![],
        }];
        if knobs.bool(OMNIGENT_HOST_KNOB, true) && !stack.gateway_auth {
            // The host dials the server directly on the compose network (it serves nothing).
            services.push(ServiceSpec {
                name: "omnigent-host".into(),
                role: Role::agent_platform(),
                placement: container("omnigent-host"),
                base_path: String::new(),
                endpoints: vec![],
                depends_on: vec!["omnigent".into()],
            });
        }
        services
    }
}

fn omnigent() -> Arc<dyn Module> {
    Arc::new(Omnigent::new())
}

/// Whether an MCP route named `name` makes a valid Omnigent registry service: the route's name
/// is the service's id, which Omnigent requires to be lowercase (`^[a-z][a-z0-9_-]{0,39}$`,
/// without `__`), and a service lists the tools it allows, at least one.
fn omnigent_mcp_service(name: &str, mcp: &McpRoute) -> Result<(), String> {
    let id_ok = name.bytes().next().is_some_and(|b| b.is_ascii_lowercase())
        && name.len() <= 40
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        && !name.contains("__");
    if !id_ok {
        return Err(
            "Omnigent's MCP registry names its service after the route: lowercase letters, \
             digits, `-` and `_`, starting with a letter, at most 40 characters and no `__`"
                .into(),
        );
    }
    if mcp.tools.is_empty() {
        return Err(
            "Omnigent's MCP registry allows only the tools it lists: set the route's `mcp.tools`"
                .into(),
        );
    }
    Ok(())
}

/// The compose service (and module id) of [`uc_mcp`].
const UC_MCP_SERVICE: &str = "uc-mcp";
/// The port `uc mcp serve` listens on in its container.
const UC_MCP_PORT: u16 = 8090;
/// Where the MCP endpoint is served, in-network and at the gateway alike. The server answers
/// `/health` beside it, unrouted.
const UC_MCP_PATH: &str = "/uc-mcp/mcp";

/// `uc-mcp` — the Unity Catalog tools for agents: mangrove's `uc mcp serve` over Streamable
/// HTTP, fronted at the gateway at `/uc-mcp/mcp` (`UC_MCP_URL`) and reached in-network at
/// `http://uc-mcp:8090/uc-mcp/mcp`.
///
/// It runs from the same image as [`unity_catalog_rs`] and calls that server directly on the
/// compose network, with the credentials it was started with: none, since the local server is
/// anonymous. It needs mangrove's server rather than the OSS one, because some of its tools
/// (principal search) use mangrove's SCIM API. Tools that only an MCP App's UI should call are
/// offered only to clients that declare the `io.modelcontextprotocol/ui` extension.
///
/// The server does no inbound authentication: the gateway is its only boundary (its sign-in
/// gates the route when forward-auth is on). It checks the `Host` header against an allowlist:
/// the gateway's host-side and in-network names (which Envoy forwards unchanged), its own
/// service name, and loopback.
///
/// It is its own module and service rather than part of the catalog's, so a host can bind it
/// independently of the catalog.
fn uc_mcp() -> Arc<dyn Module> {
    let mut provides = Provides::default();
    provides.client_env.insert(
        "UC_MCP_URL".into(),
        ClientValue::endpoint(UC_MCP_SERVICE, "mcp", UrlPart::Full),
    );
    Arc::new(DataModule {
        id: ModuleId::from(UC_MCP_SERVICE),
        model: Some("ucMcp".into()),
        display_name: Some("Unity Catalog MCP".into()),
        summary: Some("Unity Catalog tools for agents, served over MCP (mangrove's `uc`).".into()),
        category: Some("agents".into()),
        provider_of: None,
        requires: vec![ModuleId::from("envoy"), ModuleId::from("unity-catalog-rs")],
        conflicts_with: vec![],
        needs: vec![],
        service_specs: vec![ServiceSpec {
            name: UC_MCP_SERVICE.into(),
            role: Role::mcp_server(),
            placement: container(UC_MCP_SERVICE),
            base_path: String::new(),
            // Streamable HTTP holds a long-lived GET event stream open and answers POSTs as
            // event streams, so the route carries no timeout. The server serves at the same
            // path the gateway mounts, so it is forwarded unchanged.
            endpoints: vec![
                Endpoint::api("mcp", UC_MCP_PORT, UC_MCP_PATH, Rewrite::Passthrough).streaming(),
            ],
            depends_on: vec![UNITY_CATALOG_SERVICE.into()],
        }],
        provides,
        knobs: vec![
            string_knob(
                "image",
                "Unity Catalog MCP image",
                Some(images::UNITY_CATALOG_RS),
                IMAGE_HELP,
                None,
            ),
            string_knob(
                "uc_url",
                "Unity Catalog URL",
                None,
                "Where the MCP server reaches Unity Catalog's REST API. Unset, the stack's own: \
                 `http://unitycatalog:8080` directly on the compose network (not through the \
                 gateway), or the function's URL when Unity Catalog runs as a function. Set, \
                 used as is wherever Unity Catalog runs.",
                None,
            ),
        ],
        renders: template(include_str!(
            "../../templates/modules/uc-mcp/compose.yaml.jinja"
        ))
        .for_compose(),
    })
}

/// Where marimo serves its editor (pages, API, kernel WebSockets) at the gateway.
const MARIMO_BASE_PATH: &str = "/marimo";
/// The port the marimo editor listens on in its container.
const MARIMO_PORT: u16 = 2718;

/// `marimo` — the stack's Python client workspace served by a hosted
/// [marimo](https://marimo.io) editor, behind the gateway at `/marimo`.
///
/// It edits the same `client/` workspace as the host workflow (`uv run marimo edit
/// notebooks`), so selecting it generates the workspace
/// ([`requires_workspace`](crate::PythonClient::requires_workspace)). Inside the container the
/// notebooks load the in-network `container.env` in place of `host.env`, and packages install
/// into a container-owned virtualenv, so the host's `client/.venv` is never touched.
///
/// Single-user: the editor runs without its own token, so the gateway (and its sign-in, when
/// enabled) is the only boundary. Anyone who reaches `/marimo` can run code in the stack.
fn marimo() -> Arc<dyn Module> {
    let mut provides = Provides::default();
    provides.client_env.insert(
        "MARIMO_URL".into(),
        ClientValue::endpoint("marimo", "ui", UrlPart::Full),
    );
    provides.python.requires_workspace = true;
    Arc::new(DataModule {
        id: ModuleId::from("marimo"),
        model: Some("marimo".into()),
        display_name: Some("marimo".into()),
        summary: Some("Hosted marimo editor for the client workspace's notebooks.".into()),
        category: Some("notebooks".into()),
        provider_of: Some(Role::NOTEBOOKS.into()),
        requires: vec![ModuleId::from("envoy")],
        conflicts_with: vec![],
        needs: vec![],
        service_specs: vec![ServiceSpec {
            name: "marimo".into(),
            role: Role::notebooks(),
            placement: container("marimo"),
            // `--base-url` moves the whole editor under the prefix; kernels talk over a
            // long-lived WebSocket, so the route carries no timeout.
            base_path: MARIMO_BASE_PATH.into(),
            endpoints: vec![Endpoint::ui_prefixable("ui", MARIMO_PORT, None).streaming()],
            depends_on: vec![],
        }],
        provides,
        knobs: vec![
            string_knob(
                "image",
                "marimo runtime image",
                Some(images::MARIMO),
                IMAGE_HELP,
                Some("MARIMO_IMAGE"),
            ),
            Knob {
                key: "index_url".into(),
                title: Some("Python package index".into()),
                kind: KnobKind::String,
                default: None,
                required: false,
                help: Some(
                    "The package index the editor installs the workspace's packages from \
                     (`UV_DEFAULT_INDEX`), e.g. a mirror's `/simple/` URL where PyPI is \
                     unreachable. Unset uses PyPI."
                        .into(),
                ),
                aliases: vec![],
                advanced: true,
            },
        ],
        renders: template(include_str!(
            "../../templates/modules/marimo/compose.yaml.jinja"
        ))
        .for_compose(),
    })
}

/// The ports PuppyGraph listens on in its container: the web UI + REST API, Gremlin (over
/// WebSocket), and openCypher over Bolt.
const PUPPYGRAPH_UI_PORT: u16 = 8081;
const PUPPYGRAPH_GREMLIN_PORT: u16 = 8182;
const PUPPYGRAPH_BOLT_PORT: u16 = 7687;

/// `puppygraph` — [PuppyGraph](https://docs.puppygraph.com), a graph query engine (openCypher
/// over Bolt, Gremlin) that reads the lakehouse's Delta tables in place, with Unity Catalog as
/// its metastore. Any [`UNITY_CATALOG_API`] server will do: the stack's own when it runs one,
/// else the default (`unity-catalog-oss`).
///
/// The graph's shape (which tables are nodes and edges) is operator-owned: `graphs/puppygraph/
/// schema.json` is written beside `compose.yaml` once and never overwritten. The connection
/// half is generated: a `catalog.json` naming the UC metastore. On every start a one-shot
/// (`puppygraph-schema`) merges the two and uploads the result to PuppyGraph, unless the schema
/// maps no nodes yet (so a schema built in the web UI isn't replaced by an empty one).
///
/// UC is called directly on the compose network, not through the gateway: with forward-auth on,
/// an in-network metastore call through the gateway would be rejected. A UC hosted as a
/// function is called at the function's URL, and the schema upload doesn't wait for it. PuppyGraph reads the
/// Delta files with credentials UC vends, at the real AWS S3 hostnames, which the object store
/// answers through the gateway's local CA (see `rustfs`). The `object_store` demand (named like
/// UC's) carries that CA's [`TlsTrust`](crate::TlsTrust) and the store's startup gate; its keys
/// are not used. UC vends no credentials for an Azure store, so on Azurite the graph can't read
/// table data. Vended reads rely on the OSS server's storage registration; on
/// `unity-catalog-rs`, which registers no storage, the graph maps tables but reads them only if
/// the server vends credentials for them, and the demand provisions the bucket itself.
///
/// The web UI only serves at `/`, so it gets a dedicated gateway listener; Bolt and Gremlin are
/// published on their standard ports, shifted by [`PlanCtx::port_offset`](crate::PlanCtx::port_offset). All three use PuppyGraph's own login (the `password`
/// knob); the dedicated listener is not behind the gateway's sign-in.
fn puppygraph() -> Arc<dyn Module> {
    let mut provides = Provides {
        helpers: vec![HelperService::init("puppygraph-schema")],
        // Whichever Unity Catalog server the stack runs, else the default one.
        requires_apis: vec![UNITY_CATALOG_API.into()],
        ..Provides::default()
    };
    for (key, endpoint, part) in [
        ("PUPPYGRAPH_URL", "ui", UrlPart::Full),
        ("PUPPYGRAPH_BOLT_ADDRESS", "bolt", UrlPart::Authority),
        ("PUPPYGRAPH_GREMLIN_ADDRESS", "gremlin", UrlPart::Authority),
    ] {
        provides.client_env.insert(
            key.into(),
            ClientValue::endpoint("puppygraph", endpoint, part),
        );
    }
    provides.python = PythonClient {
        dependencies: vec!["neo4j>=5".into(), "gremlinpython>=3.7".into()],
        notebooks: vec![ClientNotebook {
            file: "puppygraph_quickstart.py".into(),
            title: "query the lakehouse as a graph with PuppyGraph (Cypher and Gremlin)".into(),
            contents: include_str!("../../templates/modules/puppygraph/notebooks/quickstart.py")
                .into(),
        }],
        ..PythonClient::default()
    };
    Arc::new(DataModule {
        id: ModuleId::from("puppygraph"),
        model: Some("puppygraph".into()),
        display_name: Some("PuppyGraph".into()),
        summary: Some("Graph queries (Cypher, Gremlin) over Unity Catalog tables.".into()),
        category: Some("graph".into()),
        provider_of: Some(Role::GRAPH.into()),
        // Unity Catalog arrives through `requires_apis`: any implementation serves as the
        // metastore.
        requires: vec![ModuleId::from("envoy")],
        conflicts_with: vec![],
        // Named like UC's demand, so it resolves to the store UC vends credentials for. Nothing
        // is bound into env: the fragment reads the connection's CA trust directly.
        needs: vec![ResourceDemand {
            resource: Role::OBJECT_STORE.into(),
            name: "unity".into(),
            provider: None,
            bind: ConnectionBinding::default(),
        }],
        service_specs: vec![ServiceSpec {
            name: "puppygraph".into(),
            role: Role::graph(),
            placement: container("puppygraph"),
            base_path: String::new(),
            endpoints: vec![
                Endpoint::ui_fixed("ui", PUPPYGRAPH_UI_PORT),
                Endpoint::internal(
                    "gremlin",
                    Scheme::Http,
                    PUPPYGRAPH_GREMLIN_PORT,
                    Some(PUPPYGRAPH_GREMLIN_PORT),
                ),
                Endpoint::internal(
                    "bolt",
                    Scheme::Tcp,
                    PUPPYGRAPH_BOLT_PORT,
                    Some(PUPPYGRAPH_BOLT_PORT),
                ),
            ],
            // Demand-driven: the planner injects the object store's gate.
            depends_on: vec![],
        }],
        provides,
        knobs: vec![
            Knob {
                advanced: false,
                ..string_knob(
                    "catalog",
                    "Unity Catalog catalog",
                    Some("unity"),
                    "The UC catalog whose schemas and tables the graph schema maps.",
                    None,
                )
            },
            string_knob(
                "uc_url",
                "Unity Catalog URL",
                None,
                "Where PuppyGraph reaches Unity Catalog's REST API. Unset, the stack's own: \
                 `http://unitycatalog:8080` directly on the compose network (not through the \
                 gateway), or the function's URL when Unity Catalog runs as a function. Set, \
                 used as is wherever Unity Catalog runs.",
                None,
            ),
            string_knob(
                "password",
                "PuppyGraph password",
                Some("puppygraph123"),
                "Password of the `puppygraph` user for the web UI, Bolt and Gremlin. A local \
                 default; set your own if the ports are reachable by others.",
                None,
            ),
            string_knob(
                "image",
                "PuppyGraph image",
                Some(images::PUPPYGRAPH),
                IMAGE_HELP,
                Some("PUPPYGRAPH_IMAGE"),
            ),
        ],
        renders: template_with_files(
            include_str!("../../templates/modules/puppygraph/compose.yaml.jinja"),
            vec![
                sensitive_file(
                    ".env/puppygraph.env",
                    include_str!("../../templates/modules/puppygraph/puppygraph.env.jinja"),
                ),
                // The connection half of the schema (the UC metastore), regenerated on every
                // render so knob changes flow through.
                config_file(
                    "catalog.json",
                    "puppygraph_catalog",
                    include_str!("../../templates/modules/puppygraph/catalog.json.jinja"),
                ),
                config_file(
                    "seed_schema.py",
                    "puppygraph_seed_schema",
                    include_str!("../../templates/modules/puppygraph/seed_schema.py"),
                ),
                operator_file(
                    "graphs/puppygraph/schema.json",
                    "puppygraph_schema",
                    include_str!("../../templates/modules/puppygraph/schema.json"),
                ),
            ],
        )
        .for_compose(),
    })
}

/// The port the Rivers web UI (pages, API, server-sent events) listens on in its container.
const RIVERS_UI_PORT: u16 = 3000;
/// The `rivers` knob naming the Python module (under `pipelines/rivers/`) whose
/// `CodeRepository` the dev server loads.
const RIVERS_MODULE_KNOB: &str = "module";

/// `rivers` — [Rivers](https://orchestrator.rs), an asset-based orchestrator: pipelines are
/// Python assets (`@rs.Asset`) collected in a `CodeRepository`, scheduled and run by a Rust
/// core, with a web UI to launch and follow runs.
///
/// One container runs `rivers dev`: the web UI, the scheduler and the code location in one
/// process, with SurrealDB embedded. The pipelines are operator-owned: `pipelines/rivers/` is
/// written beside `compose.yaml` once (a quickstart repository) and never overwritten; reload
/// the code location from the UI after editing. Packages come from the client workspace
/// ([`requires_workspace`](crate::PythonClient::requires_workspace), which carries `rivers`),
/// installed into a container-owned virtualenv as for `marimo`; the pipelines read the stack's
/// in-network client environment. The embedded storage does not outlive the container, so run
/// history resets on restart.
///
/// The UI only serves at `/`, so it gets a dedicated gateway listener, behind the gateway's
/// sign-in when forward-auth is on: Rivers then runs in its forward-auth mode, taking the user
/// from the `Remote-*` headers the gateway asserts (and strips from clients).
fn rivers() -> Arc<dyn Module> {
    let mut provides = Provides {
        // Attributes runs to the identity the gateway asserts (forward mode).
        integrations: vec![IntegrationSpec::via_gateway(PlatformFeature::Identity)],
        ..Provides::default()
    };
    provides.client_env.insert(
        "RIVERS_URL".into(),
        ClientValue::endpoint("rivers", "ui", UrlPart::Full),
    );
    provides.python = PythonClient {
        dependencies: vec!["rivers[delta]>=0.5".into()],
        notebooks: vec![ClientNotebook {
            file: "rivers_quickstart.py".into(),
            title: "define and materialize assets with the Rivers SDK".into(),
            contents: include_str!("../../templates/modules/rivers/notebooks/quickstart.py").into(),
        }],
        requires_workspace: true,
    };
    Arc::new(DataModule {
        id: ModuleId::from("rivers"),
        model: Some("rivers".into()),
        display_name: Some("Rivers".into()),
        summary: Some("Asset-based orchestration of Python pipelines, with a run UI.".into()),
        category: Some("orchestration".into()),
        provider_of: Some(Role::ORCHESTRATION.into()),
        requires: vec![ModuleId::from("envoy")],
        conflicts_with: vec![],
        needs: vec![],
        service_specs: vec![ServiceSpec {
            name: "rivers".into(),
            role: Role::orchestration(),
            placement: container("rivers"),
            base_path: String::new(),
            // Run state streams to the UI over SSE, so the route carries no timeout.
            endpoints: vec![Endpoint::ui_fixed("ui", RIVERS_UI_PORT).streaming().gated()],
            depends_on: vec![],
        }],
        provides,
        knobs: vec![
            Knob {
                key: RIVERS_MODULE_KNOB.into(),
                title: Some("Pipeline module".into()),
                kind: KnobKind::String,
                default: Some("quickstart".into()),
                required: false,
                help: Some(
                    "The Python module under `pipelines/rivers/` whose `repo` CodeRepository \
                     the server loads."
                        .into(),
                ),
                aliases: vec![],
                advanced: true,
            },
            string_knob(
                "image",
                "Rivers runtime image",
                Some(images::RIVERS),
                IMAGE_HELP,
                Some("RIVERS_IMAGE"),
            ),
        ],
        renders: template_with_files(
            include_str!("../../templates/modules/rivers/compose.yaml.jinja"),
            vec![RenderFile {
                // Bind-mounted as a directory (so added modules show up), not a config.
                alias: None,
                ..operator_file(
                    "pipelines/rivers/quickstart.py",
                    "rivers_quickstart",
                    include_str!("../../templates/modules/rivers/pipelines/quickstart.py"),
                )
            }],
        )
        .for_compose(),
    })
}

/// The OPA package Unity Catalog asks about, as the path of its decision URL.
const UC_OPA_DECISION_PATH: &str = "/v1/data/uc/authz";

/// `opa` — Open Policy Agent, the stack's authorization engine, for the gateway and for the
/// services that authorize their own callers.
///
/// - **The gateway** asks it over gRPC `ext_authz` on the shared listener, *after* sign-in, so
///   the policy decides on the identity the auth provider asserted (the `Remote-User` /
///   `Remote-Groups` headers). Without identity the gateway doesn't ask.
/// - **Services** such as `unity-catalog-oss` ask its REST decision API
///   ([`protocol::OPA_DECISION_HTTP`]) at `/v1/data/uc/authz`, one privilege check at a time.
///
/// The policies are operator-owned, written beside `compose.yaml` once and never overwritten:
/// `policies/authz.rego` for the gateway, and `policies/uc_authz.rego` for Unity Catalog, which
/// allows everything until the operator replaces it (each with its tests).
fn opa() -> Arc<dyn Module> {
    Arc::new(DataModule {
        id: ModuleId::from("opa"),
        model: Some("openPolicyAgent".into()),
        display_name: Some("Open Policy Agent".into()),
        summary: Some(
            "Rego authorization for gateway requests after sign-in, and for Unity Catalog's \
             privilege checks."
                .into(),
        ),
        category: Some("gateway".into()),
        provider_of: Some(Role::POLICY.into()),
        // Like Authelia, located by role: Envoy depends on it at runtime, not the reverse.
        requires: vec![],
        conflicts_with: vec![],
        needs: vec![],
        service_specs: vec![ServiceSpec {
            name: "opa".into(),
            role: Role::policy(),
            placement: container("opa"),
            endpoints: vec![
                // The REST API, for services' decisions.
                Endpoint::internal("http", Scheme::Http, 8181, None),
                // The ext_authz gRPC port; the planner builds the gateway's HTTP/2 cluster
                // from it.
                Endpoint::internal("grpc", Scheme::Grpc, 9191, None),
            ],
            depends_on: vec![],
            base_path: String::new(),
        }],
        // The gateway waits for the engine to report healthy: the check fails closed.
        provides: Provides {
            ready_gate: Some(ReadyGate {
                service: "opa".into(),
                readiness: Readiness::Healthy,
            }),
            protocols: vec![
                // Envoy's gRPC `ext_authz` API, on the plugin's port.
                ProtocolOffer::new(protocol::ENVOY_EXT_AUTHZ_GRPC, "grpc"),
                // The decision API, for Unity Catalog's package.
                ProtocolOffer::new(protocol::OPA_DECISION_HTTP, "http").at(UC_OPA_DECISION_PATH),
            ],
            // A span per decision, over OTLP/gRPC (`distributed_tracing`).
            integrations: vec![IntegrationSpec::new(
                PlatformFeature::Observability,
                &[protocol::OTLP_GRPC],
            )],
            deploy: vec![DeployStepSpec::new(
                "policies",
                DeployPhase::Configure,
                "Write your authorization policies",
                include_str!("../../templates/modules/opa/policies.deploy.md.jinja"),
            )],
            ..Provides::default()
        },
        knobs: vec![
            string_knob(
                "image",
                "OPA image",
                Some(images::OPA),
                IMAGE_HELP,
                Some("OPA_IMAGE"),
            ),
            Knob {
                key: "dry_run".into(),
                title: Some("Dry run".into()),
                kind: KnobKind::Bool,
                default: Some("false".into()),
                required: false,
                help: Some(
                    "Allow every request and only log the policy's decision — for rolling out \
                     a policy change safely."
                        .into(),
                ),
                aliases: vec![],
                advanced: true,
            },
            Knob {
                key: "log_level".into(),
                title: Some("Log level".into()),
                kind: KnobKind::Enum {
                    options: ["debug", "info", "warn", "error"]
                        .map(String::from)
                        .to_vec(),
                },
                default: Some("info".into()),
                required: false,
                help: None,
                aliases: vec![],
                advanced: true,
            },
        ],
        renders: template_with_files(
            include_str!("../../templates/modules/opa/compose.yaml.jinja"),
            vec![
                config_file(
                    "config.yaml",
                    "opa_config",
                    include_str!("../../templates/modules/opa/config.yaml.jinja"),
                ),
                // Limits the REST API, which the stack network reaches, to decisions and health.
                config_file(
                    "system_authz.rego",
                    "opa_system_authz",
                    include_str!("../../templates/modules/opa/system_authz.rego"),
                ),
                operator_file(
                    "policies/authz.rego",
                    "opa_policy",
                    include_str!("../../templates/modules/opa/authz.rego"),
                ),
                operator_file(
                    "policies/authz_test.rego",
                    "opa_policy_test",
                    include_str!("../../templates/modules/opa/authz_test.rego"),
                ),
                operator_file(
                    "policies/uc_authz.rego",
                    "opa_uc_policy",
                    include_str!("../../templates/modules/opa/uc_authz.rego"),
                ),
                operator_file(
                    "policies/uc_authz_test.rego",
                    "opa_uc_policy_test",
                    include_str!("../../templates/modules/opa/uc_authz_test.rego"),
                ),
            ],
        )
        .for_compose(),
    })
}

/// The callers `olai-pdp` answers, as `NAME=Namespace` (breakwater's `PDP_CALLERS`): each
/// presents the bearer in `AUTHZ_TOKEN_<NAME>` and asks only about its own Cedar namespace.
const OLAI_PDP_CALLERS: &str = "UNITYCATALOG=UnityCatalog";
/// The bearer Unity Catalog presents to `olai-pdp`, which both read.
const OLAI_PDP_UNITY_CATALOG_TOKEN: &str = "AUTHZ_TOKEN_UNITYCATALOG";
/// The bearer the gateway presents to `olai-pdp` in its ext_authz gRPC metadata.
const OLAI_PDP_GATEWAY_TOKEN: &str = "AUTHZ_TOKEN_GATEWAY";
/// The port of `olai-pdp`'s Envoy ext_authz (gRPC) listener.
const OLAI_PDP_EXT_AUTHZ_PORT: u16 = 9191;
/// The port `olai-pdp` serves on.
const OLAI_PDP_PORT: u16 = 8080;
/// The port of `olai-pdp`'s trusted listener: OPA's decision API, for a caller that sends no
/// credential (Unity Catalog's Java server).
const OLAI_PDP_TRUSTED_PORT: u16 = 8181;

/// `olai-pdp` — breakwater's Cedar policy decision point, serving the services that ask it:
/// olai-auth's PDP wire API (`POST /v1/authorize`, [`protocol::OLAI_AUTHORIZE`]) for
/// `unity-catalog-rs`'s authorizer, and OPA's decision API ([`protocol::OPA_DECISION_HTTP`]) for
/// `unity-catalog-oss`. Unlike `opa`, the gateway doesn't call it: a service checks each request
/// itself, for a caller it authenticated.
///
/// The OPA route runs on a trusted listener (`:8181`), because Unity Catalog's Java server sends
/// no credential: the listener takes none and decides every request as `UCJAVA`, in the
/// privilege-level `UnityCatalogOpa` namespace. The stack network is its boundary, so it is
/// offered only [in the stack](ProtocolOffer::in_stack). Its policy is the operator-owned
/// `policies/olai-pdp-uc.cedar`, which allows every check until the operator replaces it.
///
/// **The gateway** asks it over Envoy's gRPC `ext_authz` (`:9191`), as the `GATEWAY` caller in
/// the `Gateway` namespace, presenting the minted `AUTHZ_TOKEN_GATEWAY` in the call's metadata
/// ([`ProtocolOffer::bearer`]). Its policy is `policies/olai-pdp-gateway.cedar`, which allows
/// every signed-in request until replaced. With the gateway signing in over OpenID Connect, the
/// decision point verifies the forwarded token again.
///
/// In the stack it decides for principals no user source knows
/// (`PDP_UNRESOLVED_PRINCIPALS=user`), as bare users the policies match by id: it has no Neon
/// Auth, and its callers (Unity Catalog, the gateway) authenticate their users.
///
/// - **In the stack** it is a container on the network (`http://olai-pdp:8080`). A one-shot
///   `pdp migrate` applies olai-auth's `authz` schema (grants, service accounts, memberships)
///   to its own database first. It decides with breakwater's built-in `Lakehouse` policies plus
///   the operator-owned `policies/olai-pdp.cedar`, written once; a caller's namespace (Unity
///   Catalog's `UnityCatalog`) needs its schema fragments and policies there.
/// - **As a Neon Function** (slug `authz`) its deployment brings the policies and the branch's
///   database. A function calling it must run on the same branch.
///
/// Each caller authenticates with its own bearer, `AUTHZ_TOKEN_<NAME>`
/// ([`OLAI_PDP_CALLERS`]): minted for the container, a named secret of the function.
fn olai_pdp() -> Arc<dyn Module> {
    Arc::new(DataModule {
        id: ModuleId::from("olai-pdp"),
        model: Some("olaiPdp".into()),
        display_name: Some("olai policy decision point".into()),
        summary: Some(
            "breakwater's Cedar decision point for services that authorize their own callers \
             (olai-auth's /v1/authorize); in a container or as a Neon Function."
                .into(),
        ),
        category: Some("gateway".into()),
        provider_of: Some(Role::POLICY.into()),
        requires: vec![],
        conflicts_with: vec![],
        // The database URL is read straight from the resolved connection in the env file.
        needs: vec![ResourceDemand {
            resource: Role::RELATIONAL_DB.into(),
            name: "authz".into(),
            provider: None,
            bind: ConnectionBinding::default(),
        }],
        service_specs: vec![ServiceSpec {
            name: "olai-pdp".into(),
            role: Role::policy(),
            placement: container("olai-pdp"),
            // In-network only: services ask it directly, never through the gateway.
            endpoints: vec![
                Endpoint::internal("http", Scheme::Http, OLAI_PDP_PORT, None),
                Endpoint::internal("opa", Scheme::Http, OLAI_PDP_TRUSTED_PORT, None),
                // The planner builds the gateway's HTTP/2 cluster from it.
                Endpoint::internal("grpc", Scheme::Grpc, OLAI_PDP_EXT_AUTHZ_PORT, None),
            ],
            depends_on: vec![],
            base_path: String::new(),
        }],
        provides: Provides {
            ready_gate: Some(ReadyGate {
                service: "olai-pdp".into(),
                readiness: Readiness::Healthy,
            }),
            helpers: vec![HelperService::init("olai-pdp-migrate")],
            protocols: vec![
                // olai-auth's client appends `/v1/authorize` to the decision point's base URL.
                ProtocolOffer::new(protocol::OLAI_AUTHORIZE, "http"),
                // The trusted listener, which only the stack network may reach.
                ProtocolOffer::new(protocol::OPA_DECISION_HTTP, "opa")
                    .at(UC_OPA_DECISION_PATH)
                    .in_stack(),
                // Envoy's gRPC `ext_authz`, for the gateway in the stack.
                ProtocolOffer::new(protocol::ENVOY_EXT_AUTHZ_GRPC, "grpc")
                    .in_stack()
                    .with_bearer(OLAI_PDP_GATEWAY_TOKEN),
            ],
            secrets: vec![
                DeclaredSecret::required(
                    OLAI_PDP_UNITY_CATALOG_TOKEN,
                    "The bearer Unity Catalog presents to the policy decision point. Any random \
                     string, generated once and kept.",
                )
                .minted(),
                DeclaredSecret::required(
                    OLAI_PDP_GATEWAY_TOKEN,
                    "The bearer the gateway presents to the policy decision point. Any random \
                     string, generated once and kept.",
                )
                .minted(),
            ],
            function: Some("authz".into()),
            // Each caller presents its own token (`PDP_CALLERS`), held as a function secret.
            function_callers: Some(crate::distribution::Callers::Token),
            function_env: [("PDP_CALLERS".to_string(), OLAI_PDP_CALLERS.to_string())].into(),
            function_secrets: vec![OLAI_PDP_UNITY_CATALOG_TOKEN.into()],
            deploy: vec![DeployStepSpec::new(
                "policies",
                DeployPhase::Configure,
                "Write the decision point's policies",
                include_str!("../../templates/modules/olai-pdp/policies.deploy.md.jinja"),
            )],
            ..Provides::default()
        },
        knobs: vec![string_knob(
            "image",
            "Policy decision point image",
            Some(images::OLAI_PDP),
            IMAGE_HELP,
            None,
        )],
        renders: template_with_files(
            include_str!("../../templates/modules/olai-pdp/compose.yaml.jinja"),
            vec![
                sensitive_file(
                    ".env/olai-pdp.env",
                    include_str!("../../templates/modules/olai-pdp/database.env.jinja"),
                ),
                operator_file(
                    "policies/olai-pdp.cedar",
                    "olai_pdp_policy",
                    include_str!("../../templates/modules/olai-pdp/policies.cedar"),
                ),
                operator_file(
                    "policies/olai-pdp-uc.cedar",
                    "olai_pdp_uc_opa_policy",
                    include_str!("../../templates/modules/olai-pdp/uc-opa.cedar"),
                ),
                operator_file(
                    "policies/olai-pdp-gateway.cedar",
                    "olai_pdp_gateway_policy",
                    include_str!("../../templates/modules/olai-pdp/gateway.cedar"),
                ),
            ],
        )
        .for_compose(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::endpoint::RouteIntent;

    #[test]
    fn every_baseline_module_names_its_implementation() {
        // Exhaustive on purpose: a new module must pick a ref (or this test must say why not),
        // and a hand-written module that forgets to implement `model()` fails here.
        let expected = [
            ("envoy", "envoy"),
            ("egress-gateway", "envoy"),
            ("authelia", "authelia"),
            ("postgres", "postgresql"),
            ("rustfs", "rustfs"),
            ("minio-aistor", "minioAistor"),
            ("azurite", "azurite"),
            ("hosted-postgres", "postgresql"),
            ("aws-s3", "amazonS3"),
            ("azure-storage", "azureBlobStorage"),
            ("neon-storage", "neonObjectStorage"),
            ("vast", "vastDataStore"),
            ("lakebase", "lakebase"),
            ("mlflow", "mlflow"),
            ("databricks-mlflow", "databricksMlflow"),
            ("unity-catalog-oss", "unityCatalogServer"),
            ("unity-catalog-rs", "mangrove"),
            ("databricks-unity-catalog", "databricksUnityCatalog"),
            ("jaeger", "jaeger"),
            ("headwaters", "headwaters"),
            ("omnigent", "omnigent"),
            ("uc-mcp", "ucMcp"),
            ("marimo", "marimo"),
            ("puppygraph", "puppygraph"),
            ("rivers", "rivers"),
            ("opa", "openPolicyAgent"),
            ("olai-pdp", "olaiPdp"),
            ("neon-auth", "neonAuth"),
        ];
        let cat = baseline_catalog();
        let actual: BTreeMap<&str, Option<&str>> = cat
            .modules()
            .iter()
            .map(|m| (m.id().as_str(), m.model()))
            .collect();
        let expected: BTreeMap<&str, Option<&str>> =
            expected.into_iter().map(|(id, r)| (id, Some(r))).collect();
        assert_eq!(actual, expected);
        assert!(
            actual.values().flatten().all(|r| crate::is_model_ref(r)),
            "a baseline ref is malformed"
        );
    }

    #[test]
    fn headwaters_emits_api_and_optional_ui_per_knob() {
        let m = headwaters();
        fn ep<'a>(s: &'a ServiceSpec, id: &str) -> &'a Endpoint {
            s.endpoints
                .iter()
                .find(|e| e.id == id)
                .unwrap_or_else(|| panic!("no endpoint {id}"))
        }

        // UI on (the default): two endpoints on one service — the UI prefixable at `/lineage`,
        // and the API matched at its static path but rewritten to carry the base path.
        let mut on = ResolvedKnobs::new();
        on.set(HEADWATERS_SERVE_UI, "true");
        let svcs = m.services(&on);
        assert_eq!(svcs.len(), 1);
        assert_eq!(svcs[0].base_path, "/lineage");
        assert_eq!(ep(&svcs[0], "ui").intent, RouteIntent::UiPrefixable);
        assert_eq!(ep(&svcs[0], "ui").mount_prefix, None);
        let api = ep(&svcs[0], "api");
        assert_eq!(api.intent, RouteIntent::Api);
        assert_eq!(api.mount_prefix.as_deref(), Some(HEADWATERS_API_PREFIX));
        // `Inherit` against base_path `/lineage` joins to the relocated upstream path.
        assert_eq!(api.rewrite, Rewrite::Inherit);

        // UI off: the surface stays under the base path, fronted as an API passthrough (the
        // read API and ConnectRPC remain reachable), and ingest keeps its static path.
        let mut off = ResolvedKnobs::new();
        off.set(HEADWATERS_SERVE_UI, "false");
        let svcs = m.services(&off);
        assert_eq!(svcs[0].base_path, HEADWATERS_BASE_PATH);
        assert!(svcs[0].endpoints.iter().all(|e| e.id != "ui"));
        let surface = ep(&svcs[0], "surface");
        assert_eq!(surface.intent, RouteIntent::Api);
        assert_eq!(surface.mount_prefix.as_deref(), Some(HEADWATERS_BASE_PATH));
        assert_eq!(surface.rewrite, Rewrite::Passthrough);
        let api = ep(&svcs[0], "api");
        assert_eq!(api.intent, RouteIntent::Api);
        assert_eq!(api.mount_prefix.as_deref(), Some(HEADWATERS_API_PREFIX));
        assert_eq!(api.rewrite, Rewrite::Inherit);

        // The default (no knob value resolved) keeps the UI on.
        let svcs = m.services(&ResolvedKnobs::new());
        assert!(svcs[0].endpoints.iter().any(|e| e.id == "ui"));
    }
}
