//! **Hosted resources**: a resource provider the environment uses but does not run — a managed
//! Postgres server, an S3 bucket, an Azure storage account — in a stack whose other services run
//! on the deploy target.
//!
//! A hosted provider is its own catalog module (`hosted-postgres`, `aws-s3`, `azure-storage`,
//! `neon-storage`), an alternative to the in-stack provider of the same role (`postgres`,
//! `rustfs`, `azurite`): an environment has exactly one provider per role, so it is either the
//! in-stack one or the hosted one. The module declares its [`HostedKind`]; the planner then
//!
//! - binds its consumers to a [`HostedConnection`] — the selection's
//!   [`hosted`](super::Selection::hosted) entry for it, or the kind's
//!   [default](HostedKind::default_connection) built from the conventional env vars;
//! - places its services [`Placement::External`](crate::Placement::External): reached directly
//!   at the connection's origin from every vantage, never through the gateway;
//! - renders nothing for it. The resources it would provision are created by its
//!   [deploy steps](crate::catalog::deploy), which depend on the resource's [`HostedVendor`].
//!
//! A **service** module can be hosted too: one that can run as a function (it sets
//! [`Provides::function`](crate::Provides::function), as `unity-catalog` and `headwaters` do)
//! is, when the selection's `hosted` entry for it is a [`HostedConnection::Function`]. The
//! module keeps its id, services and client environment, so whatever refers to it still does,
//! but nothing of it is rendered: no compose service, no helpers and none of its resource
//! demands. Its services are reached at the function's URL.
//!
//! Secrets are **env-var references**, so `env.toml` stays committable: a secret-bearing field
//! holds `${VAR}`, and [`PlanCtx::secrets`](super::PlanCtx::secrets) — supplied at plan time by
//! the consumer (e.g. from the process environment) — resolves it. With no secrets supplied (a
//! browser preview) the references stay verbatim.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::catalog::module::{HostedFunction, ModuleId};
use crate::model::connection::{Connection, ConnectionTemplate, ObjectStoreCredential};
use crate::model::role::Role;

/// The cloud id of Neon: a branch's Postgres, object storage, functions and AI Gateway.
pub const NEON_CLOUD: &str = "neon";
/// The cloud id of Databricks: a workspace's Apps, Lakebase, Unity Catalog, MLflow, AI Gateway
/// (serving endpoints) and sandbox host.
pub const DATABRICKS_CLOUD: &str = "databricks";
/// The cloud id of Amazon Web Services.
pub const AWS_CLOUD: &str = "aws";
/// The cloud id of Microsoft Azure.
pub const AZURE_CLOUD: &str = "azure";

/// The name a cloud's group is shown under in the environment graph: `Neon`, `Databricks`,
/// `AWS`, `Azure`, or `Hosted` for an unnamed cloud (`""`). Any other (free-form) id is its
/// own name.
///
/// The one place this mapping lives; the graph carries the result
/// ([`GraphNodeDto::cloud_name`](crate::projection::topology::GraphNodeDto::cloud_name)), so
/// every renderer shows the same names.
pub fn cloud_display_name(cloud: &str) -> &str {
    match cloud {
        "" => "Hosted",
        NEON_CLOUD => "Neon",
        DATABRICKS_CLOUD => "Databricks",
        AWS_CLOUD => "AWS",
        AZURE_CLOUD => "Azure",
        other => other,
    }
}

/// What a hosted provider module stands in for — and so which [`HostedConnection`] variant
/// configures it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum HostedKind {
    /// A managed PostgreSQL server (Amazon RDS, Azure Database for PostgreSQL, Neon, …).
    Postgres,
    /// Amazon S3, or an S3-compatible store at an explicit endpoint.
    S3,
    /// An Azure storage account (Blob / ADLS Gen2).
    AzureBlob,
    /// A service module run as a function (a Neon Function), reached at its URL.
    Function,
    /// A service module run as an app (a Databricks App), reached at its URL.
    App,
    /// A service a site runs for the environment (a Databricks workspace's Unity Catalog or
    /// MLflow), reached at its URL. Like a function, it keeps the role of the module standing
    /// for it.
    Service,
}

impl HostedKind {
    /// The kind's serialized name (`postgres`, `s3`, `azure_blob`, `function`).
    pub fn as_str(self) -> &'static str {
        match self {
            HostedKind::Postgres => "postgres",
            HostedKind::S3 => "s3",
            HostedKind::AzureBlob => "azure_blob",
            HostedKind::Function => "function",
            HostedKind::App => "app",
            HostedKind::Service => "service",
        }
    }

    /// The resource role the kind provides; `None` for a [`Function`](Self::Function) or an
    /// [`App`](Self::App), which keeps the role of the module it hosts.
    pub fn role(self) -> Option<&'static str> {
        match self {
            HostedKind::Postgres => Some(Role::RELATIONAL_DB),
            HostedKind::S3 | HostedKind::AzureBlob => Some(Role::OBJECT_STORE),
            HostedKind::Function | HostedKind::App | HostedKind::Service => None,
        }
    }

    /// Whether the kind hosts a service module the environment deploys (a
    /// [`Function`](Self::Function) or an [`App`](Self::App)).
    pub fn hosts_module(self) -> bool {
        matches!(self, HostedKind::Function | HostedKind::App)
    }

    /// The cloud a resource of this kind lives in, when the kind implies one — the label
    /// external nodes are grouped by in the topology. A hosted Postgres can be anywhere.
    pub fn default_cloud(self) -> Option<&'static str> {
        match self {
            HostedKind::Postgres => None,
            HostedKind::S3 => Some(AWS_CLOUD),
            HostedKind::AzureBlob => Some(AZURE_CLOUD),
            HostedKind::Function => Some(NEON_CLOUD),
            HostedKind::App => Some(DATABRICKS_CLOUD),
            HostedKind::Service => None,
        }
    }

    /// The connection used when the selection configures none: every coordinate a `${VAR}`
    /// reference to the variable its ecosystem conventionally reads (`PGHOST`, `PGUSER`,
    /// `PGPASSWORD`; `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`; `AZURE_STORAGE_ACCOUNT`,
    /// `AZURE_STORAGE_CONNECTION_STRING`).
    pub fn default_connection(self) -> HostedConnection {
        match self {
            HostedKind::Postgres => HostedConnection::Postgres {
                host: "${PGHOST}".into(),
                port: default_postgres_port(),
                database: name_placeholder(),
                username: "${PGUSER}".into(),
                password: "${PGPASSWORD}".into(),
                ssl_mode: None,
            },
            HostedKind::S3 => HostedConnection::S3 {
                region: default_aws_region(),
                endpoint: None,
                bucket: name_placeholder(),
                access_key_id: "${AWS_ACCESS_KEY_ID}".into(),
                secret_access_key: "${AWS_SECRET_ACCESS_KEY}".into(),
                role_arn: None,
            },
            HostedKind::AzureBlob => HostedConnection::AzureBlob {
                account: "${AZURE_STORAGE_ACCOUNT}".into(),
                container: name_placeholder(),
                connection_string: "${AZURE_STORAGE_CONNECTION_STRING}".into(),
            },
            // The URL depends on the module: the planner fills in `${<SLUG>_FUNCTION_URL}`.
            HostedKind::Function => HostedConnection::Function { url: None },
            // Likewise `${<SLUG>_APP_URL}`.
            HostedKind::App => HostedConnection::App { url: None },
            HostedKind::Service => HostedConnection::Service {
                url: "${SERVICE_URL}".into(),
            },
        }
    }

    /// The default [`HostedResource`]: the [default connection](Self::default_connection) in
    /// the [default cloud](Self::default_cloud).
    pub fn default_resource(self) -> HostedResource {
        HostedResource {
            cloud: self.default_cloud().map(Into::into),
            site: None,
            vendor: Some(self.default_vendor()),
            connection: self.default_connection(),
        }
    }

    /// The vendor assumed when the selection names none: AWS for S3, Azure for Azure storage,
    /// and an unspecified server for Postgres.
    pub fn default_vendor(self) -> HostedVendor {
        match self {
            HostedKind::Postgres => HostedVendor::Generic,
            HostedKind::S3 => HostedVendor::AwsS3,
            HostedKind::AzureBlob => HostedVendor::AzureStorage,
            HostedKind::Function => HostedVendor::NeonFunction,
            HostedKind::App => HostedVendor::DatabricksApp,
            HostedKind::Service => HostedVendor::Generic,
        }
    }
}

/// Who runs a hosted resource: what its [deploy steps](crate::DeployStepSpec) provision it
/// with, and the connection defaults that vendor needs (managed Postgres services require TLS).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum HostedVendor {
    /// Any provider of the kind: setup is described, not scripted (beyond what works against
    /// any server, such as creating databases). For S3, an S3-compatible store.
    Generic,
    /// A Neon serverless Postgres project.
    Neon,
    /// An Amazon RDS for PostgreSQL instance.
    AwsRds,
    /// An Azure Database for PostgreSQL flexible server.
    AzurePostgres,
    /// Amazon S3.
    AwsS3,
    /// An Azure storage account.
    AzureStorage,
    /// A Neon Function deployed on a Neon branch.
    NeonFunction,
    /// A Databricks App deployed in a Databricks workspace, from the environment's asset bundle.
    DatabricksApp,
    /// A Lakebase Postgres database in a Databricks workspace.
    DatabricksLakebase,
    /// A service of a Databricks workspace (its Unity Catalog, its MLflow).
    DatabricksWorkspace,
    /// A VAST Data cluster's S3-compatible DataStore: path-style, with an STS only over HTTPS.
    Vast,
}

impl HostedVendor {
    /// Every vendor, in display order.
    pub const ALL: [HostedVendor; 11] = [
        HostedVendor::Generic,
        HostedVendor::Neon,
        HostedVendor::AwsRds,
        HostedVendor::AzurePostgres,
        HostedVendor::AwsS3,
        HostedVendor::AzureStorage,
        HostedVendor::NeonFunction,
        HostedVendor::DatabricksApp,
        HostedVendor::DatabricksLakebase,
        HostedVendor::DatabricksWorkspace,
        HostedVendor::Vast,
    ];

    /// The vendor's serialized name (`generic`, `neon`, `aws-rds`, …).
    pub fn as_str(self) -> &'static str {
        match self {
            HostedVendor::Generic => "generic",
            HostedVendor::Neon => "neon",
            HostedVendor::AwsRds => "aws-rds",
            HostedVendor::AzurePostgres => "azure-postgres",
            HostedVendor::AwsS3 => "aws-s3",
            HostedVendor::AzureStorage => "azure-storage",
            HostedVendor::NeonFunction => "neon-function",
            HostedVendor::DatabricksApp => "databricks-app",
            HostedVendor::DatabricksLakebase => "databricks-lakebase",
            HostedVendor::DatabricksWorkspace => "databricks-workspace",
            HostedVendor::Vast => "vast",
        }
    }

    /// A human-readable name for a wizard/UI.
    pub fn display_name(self) -> &'static str {
        match self {
            HostedVendor::Generic => "Other",
            HostedVendor::Neon => "Neon",
            HostedVendor::AwsRds => "Amazon RDS",
            HostedVendor::AzurePostgres => "Azure Database for PostgreSQL",
            HostedVendor::AwsS3 => "Amazon S3",
            HostedVendor::AzureStorage => "Azure Storage",
            HostedVendor::NeonFunction => "Neon Function",
            HostedVendor::DatabricksApp => "Databricks App",
            HostedVendor::DatabricksLakebase => "Lakebase",
            HostedVendor::DatabricksWorkspace => "Databricks workspace",
            HostedVendor::Vast => "VAST",
        }
    }

    /// Whether this vendor offers resources of `kind`. [`Generic`](Self::Generic) fits every
    /// resource kind; only [`NeonFunction`](Self::NeonFunction) runs functions, and only
    /// [`DatabricksApp`](Self::DatabricksApp) runs apps.
    pub fn offers(self, kind: HostedKind) -> bool {
        match self {
            HostedVendor::Generic => !kind.hosts_module(),
            // A Neon branch has a Postgres database and an S3-compatible object store.
            HostedVendor::Neon => matches!(kind, HostedKind::Postgres | HostedKind::S3),
            HostedVendor::AwsRds | HostedVendor::AzurePostgres => kind == HostedKind::Postgres,
            HostedVendor::AwsS3 | HostedVendor::Vast => kind == HostedKind::S3,
            HostedVendor::AzureStorage => kind == HostedKind::AzureBlob,
            HostedVendor::NeonFunction => kind == HostedKind::Function,
            HostedVendor::DatabricksApp => kind == HostedKind::App,
            HostedVendor::DatabricksLakebase => kind == HostedKind::Postgres,
            HostedVendor::DatabricksWorkspace => kind == HostedKind::Service,
        }
    }

    /// The cloud label a resource of this vendor is grouped under, when the selection sets
    /// none.
    pub fn default_cloud(self) -> Option<&'static str> {
        match self {
            HostedVendor::Generic | HostedVendor::Vast => None,
            HostedVendor::Neon | HostedVendor::NeonFunction => Some(NEON_CLOUD),
            HostedVendor::AwsRds | HostedVendor::AwsS3 => Some(AWS_CLOUD),
            HostedVendor::AzurePostgres | HostedVendor::AzureStorage => Some(AZURE_CLOUD),
            HostedVendor::DatabricksApp
            | HostedVendor::DatabricksLakebase
            | HostedVendor::DatabricksWorkspace => Some(DATABRICKS_CLOUD),
        }
    }

    /// The Postgres `sslmode` this vendor's servers need, when the connection sets none: the
    /// managed services all refuse unencrypted connections.
    pub fn default_ssl_mode(self) -> Option<&'static str> {
        match self {
            HostedVendor::Neon
            | HostedVendor::AwsRds
            | HostedVendor::AzurePostgres
            | HostedVendor::DatabricksLakebase => Some("require"),
            _ => None,
        }
    }
}

/// How a hosted provider module is configured: which cloud environment it lives in and how
/// consumers reach it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostedResource {
    /// The cloud environment it lives in (e.g. `"aws"`, `"azure"`, `"neon"`) — a free-form
    /// label that groups hosted resources in the topology. `None` for an unnamed environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud: Option<String>,
    /// Which of the cloud's sites it is on (a Neon branch, a Databricks workspace, a cloud
    /// account), when the environment uses more than one of the same cloud: resources with the
    /// same `cloud` and `site` are on one [site](crate::SiteId). `None` for the cloud's only
    /// site.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site: Option<String>,
    /// Who runs it, which decides its setup steps; defaults to the kind's
    /// [default vendor](HostedKind::default_vendor). The planner fills it in, along with a
    /// `cloud` derived from it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor: Option<HostedVendor>,
    /// How consumers reach it.
    pub connection: HostedConnection,
}

impl HostedResource {
    /// The [site](crate::SiteId) it is on: its `cloud` (`""` when unnamed) and `site`. Read
    /// after planning, when the cloud is filled in from the vendor.
    pub fn site_id(&self) -> crate::SiteId {
        crate::SiteId {
            cloud: self.cloud.clone().unwrap_or_default(),
            name: self.site.clone(),
        }
    }

    /// The effective vendor: the configured one, else the kind's default.
    pub fn vendor(&self) -> HostedVendor {
        self.vendor
            .unwrap_or_else(|| self.connection.kind().default_vendor())
    }

    /// This resource with every default the planner derives filled in: the vendor, the cloud
    /// label from it, and a Postgres `sslmode` the vendor requires.
    fn settled(mut self) -> HostedResource {
        let vendor = self.vendor();
        self.vendor = Some(vendor);
        if self.cloud.is_none() {
            self.cloud = vendor.default_cloud().map(Into::into);
        }
        if let HostedConnection::Postgres { ssl_mode, .. } = &mut self.connection
            && ssl_mode.is_none()
        {
            *ssl_mode = vendor.default_ssl_mode().map(Into::into);
        }
        self
    }

    /// The resource as a deploy step sees it (see [`HostedStepView`]), for the consumers'
    /// demanded resource names `objects`.
    pub fn step_view(&self, objects: &[String]) -> HostedStepView {
        let (fields, name_field): (Vec<StepField>, &str) = match &self.connection {
            HostedConnection::Function { url } | HostedConnection::App { url } => {
                (vec![("url", url.clone().unwrap_or_default(), None)], "")
            }
            HostedConnection::Service { url } => (vec![("url", url.clone(), None)], ""),
            HostedConnection::Postgres {
                host,
                port,
                database,
                username,
                password,
                ssl_mode,
            } => {
                let mut fields = vec![
                    ("host", host.clone(), None),
                    ("port", port.to_string(), None),
                    ("database", database.clone(), None),
                    ("username", username.clone(), None),
                    ("password", password.clone(), Some("PGPASSWORD")),
                ];
                fields.extend(ssl_mode.iter().map(|m| ("ssl_mode", m.clone(), None)));
                (fields, database)
            }
            HostedConnection::S3 {
                region,
                endpoint,
                bucket,
                access_key_id,
                secret_access_key,
                role_arn,
            } => {
                let mut fields = vec![
                    ("region", region.clone(), None),
                    ("bucket", bucket.clone(), None),
                    (
                        "access_key_id",
                        access_key_id.clone(),
                        Some("AWS_ACCESS_KEY_ID"),
                    ),
                    (
                        "secret_access_key",
                        secret_access_key.clone(),
                        Some("AWS_SECRET_ACCESS_KEY"),
                    ),
                ];
                fields.extend(endpoint.iter().map(|e| ("endpoint", e.clone(), None)));
                fields.extend(role_arn.iter().map(|a| ("role_arn", a.clone(), None)));
                (fields, bucket)
            }
            HostedConnection::AzureBlob {
                account,
                container,
                connection_string,
            } => (
                vec![
                    ("account", account.clone(), None),
                    ("container", container.clone(), None),
                    (
                        "connection_string",
                        connection_string.clone(),
                        Some("AZURE_STORAGE_CONNECTION_STRING"),
                    ),
                ],
                container,
            ),
        };
        let mut values = BTreeMap::new();
        let mut vars = BTreeMap::new();
        for (field, value, conventional) in fields {
            // A secret field set inline maps to its conventional variable, so a script reads
            // the environment rather than embedding the value.
            if let Some(var) = single_ref(&value).or(conventional) {
                vars.insert(field, var.to_string());
            }
            if conventional.is_none() {
                values.insert(field, value);
            }
        }
        HostedStepView {
            kind: self.connection.kind(),
            vendor: self.vendor(),
            cloud: self.cloud.clone(),
            values,
            vars,
            resources: if name_field.is_empty() {
                Vec::new()
            } else {
                objects
                    .iter()
                    .map(|o| name_field.replace("{name}", o))
                    .collect()
            },
            secrets: self.connection.secret_refs().into_iter().collect(),
        }
    }
}

/// A hosted resource as its [deploy steps](crate::DeployStepSpec) see it: the `hosted`
/// template global. It carries coordinates and the *names* of the variables secrets are read
/// from, never a secret's value, so rendered instructions and scripts are safe to commit and
/// show.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HostedStepView {
    /// The resource kind (`postgres`, `s3`, `azure_blob`).
    pub kind: HostedKind,
    /// The effective vendor (`neon`, `aws-rds`, `aws-s3`, …).
    pub vendor: HostedVendor,
    /// The cloud label, if any.
    pub cloud: Option<String>,
    /// The connection's non-secret fields as configured (`host`, `port`, `database`,
    /// `username`, `ssl_mode`; `region`, `endpoint`, `bucket`, `role_arn`; `account`,
    /// `container`). A `${VAR}` reference stays verbatim, which a shell expands.
    pub values: BTreeMap<&'static str, String>,
    /// The variable each field is read from: every field that is exactly one `${VAR}`, and
    /// every secret field (`password`, `access_key_id`, `secret_access_key`,
    /// `connection_string`), whose variable is the conventional one when it's set inline.
    pub vars: BTreeMap<&'static str, String>,
    /// The resources consumers demand, by their real names: each demanded name substituted
    /// into the connection's database / bucket / container field.
    pub resources: Vec<String>,
    /// Every `${VAR}` the connection references, sorted.
    pub secrets: Vec<String>,
}

/// One connection field as [`HostedResource::step_view`] reads it: its name, its configured
/// value, and, for a secret field, the conventional variable it is read from when set inline.
type StepField = (&'static str, String, Option<&'static str>);

/// The variable `s` reads when it is exactly one `${VAR}` reference.
fn single_ref(s: &str) -> Option<&str> {
    match env_refs(s).as_slice() {
        [(span, name)] if *span == (0..s.len()) => Some(name),
        _ => None,
    }
}

/// How consumers reach a hosted resource, one variant per [`HostedKind`]. The parts a cloud
/// derives by convention (an S3 endpoint from its region, Azure URLs from the account name)
/// are derived here too.
///
/// Every string may hold the `{name}` placeholder (substituted per demanded resource, like a
/// provider's [`ConnectionTemplate`]) and `${VAR}` secret references (resolved from
/// [`PlanCtx::secrets`](super::PlanCtx::secrets)).
///
/// `Debug` is hand-written to redact every secret-bearing field, since a literal secret may be
/// written here.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
#[non_exhaustive]
pub enum HostedConnection {
    /// A managed PostgreSQL server.
    Postgres {
        /// The server's host (e.g. `mydb.abc123.us-east-1.rds.amazonaws.com`).
        host: String,
        /// The server's port.
        #[serde(default = "default_postgres_port")]
        port: u16,
        /// The database to connect to; defaults to the demanded resource's name.
        #[serde(default = "name_placeholder")]
        database: String,
        /// The role to connect as.
        username: String,
        /// The role's password — typically a `${VAR}` reference.
        password: String,
        /// The libpq `sslmode` consumers connect with (e.g. `require`); defaults to what the
        /// [vendor](HostedVendor::default_ssl_mode) needs, else the client's default.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ssl_mode: Option<String>,
    },
    /// Amazon S3 (or an S3-compatible store, via `endpoint`).
    S3 {
        /// The bucket region.
        #[serde(default = "default_aws_region")]
        region: String,
        /// The S3 API endpoint; defaults to `https://s3.<region>.amazonaws.com`. Set it for an
        /// S3-compatible store (Cloudflare R2, a remote MinIO, …): any endpoint outside
        /// `amazonaws.com` is addressed path-style, and a consumer that vends credentials
        /// (Unity Catalog) registers the store at it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        endpoint: Option<String>,
        /// The bucket name; defaults to the demanded resource's name.
        #[serde(default = "name_placeholder")]
        bucket: String,
        /// The access key id — typically a `${VAR}` reference.
        access_key_id: String,
        /// The secret access key — typically a `${VAR}` reference.
        secret_access_key: String,
        /// An IAM role consumers may assume to vend scoped, temporary credentials.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        role_arn: Option<String>,
    },
    /// An Azure storage account (Blob / ADLS Gen2).
    AzureBlob {
        /// The storage account name; the blob endpoint and `abfss://` URIs derive from it.
        account: String,
        /// The container name; defaults to the demanded resource's name.
        #[serde(default = "name_placeholder")]
        container: String,
        /// The account's connection string — typically a `${VAR}` reference.
        connection_string: String,
    },
    /// A service module run as a function.
    Function {
        /// Where the function is reached: its origin (e.g.
        /// `https://<branch>-<slug>.compute.<region>/`), typically a `${VAR}` reference. Defaults
        /// to `${<SLUG>_FUNCTION_URL}`, with the slug the module runs as (see
        /// [`function_url_var`]).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
    },
    /// A service module run as an app.
    App {
        /// Where the app is reached: its origin (e.g. `https://<name>-<id>.<region>.databricksapps.com`),
        /// typically a `${VAR}` reference. Defaults to `${<SLUG>_APP_URL}`, with the name the
        /// module runs as (see [`app_url_var`]).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
    },
    /// A service a site runs for the environment.
    Service {
        /// Where the service is reached: its origin (a workspace's URL), typically a `${VAR}`
        /// reference such as `${DATABRICKS_HOST}`.
        url: String,
    },
}

/// The variable an app-hosted module's URL is read from by default: `<NAME>_APP_URL`, its
/// name upper-cased with `-` as `_` (`FACTORY_SERVER_APP_URL`).
pub fn app_url_var(name: &str) -> String {
    format!("{}_APP_URL", name.to_ascii_uppercase().replace('-', "_"))
}

/// The variable a function-hosted module's URL is read from by default:
/// `<SLUG>_FUNCTION_URL` (`UNITYCATALOG_FUNCTION_URL`).
pub fn function_url_var(slug: &str) -> String {
    format!("{}_FUNCTION_URL", slug.to_ascii_uppercase())
}

fn default_postgres_port() -> u16 {
    5432
}

fn default_aws_region() -> String {
    "us-east-1".into()
}

fn name_placeholder() -> String {
    "{name}".into()
}

impl std::fmt::Debug for HostedConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HostedConnection::Postgres {
                host,
                port,
                database,
                username,
                ssl_mode,
                ..
            } => f
                .debug_struct("Postgres")
                .field("host", host)
                .field("port", port)
                .field("database", database)
                .field("username", username)
                .field("password", &"<redacted>")
                .field("ssl_mode", ssl_mode)
                .finish(),
            HostedConnection::S3 {
                region,
                endpoint,
                bucket,
                role_arn,
                ..
            } => f
                .debug_struct("S3")
                .field("region", region)
                .field("endpoint", endpoint)
                .field("bucket", bucket)
                .field("access_key_id", &"<redacted>")
                .field("secret_access_key", &"<redacted>")
                .field("role_arn", role_arn)
                .finish(),
            HostedConnection::AzureBlob {
                account, container, ..
            } => f
                .debug_struct("AzureBlob")
                .field("account", account)
                .field("container", container)
                .field("connection_string", &"<redacted>")
                .finish(),
            HostedConnection::Function { url } => {
                f.debug_struct("Function").field("url", url).finish()
            }
            HostedConnection::App { url } => f.debug_struct("App").field("url", url).finish(),
            HostedConnection::Service { url } => {
                f.debug_struct("Service").field("url", url).finish()
            }
        }
    }
}

impl HostedConnection {
    /// The [`HostedKind`] this connection configures.
    pub fn kind(&self) -> HostedKind {
        match self {
            HostedConnection::Postgres { .. } => HostedKind::Postgres,
            HostedConnection::S3 { .. } => HostedKind::S3,
            HostedConnection::AzureBlob { .. } => HostedKind::AzureBlob,
            HostedConnection::Function { .. } => HostedKind::Function,
            HostedConnection::App { .. } => HostedKind::App,
            HostedConnection::Service { .. } => HostedKind::Service,
        }
    }

    /// The service origin consumers reach: the object store's endpoint, or the database's
    /// `tcp://host:port`.
    pub(super) fn origin(&self) -> String {
        match self {
            HostedConnection::Postgres { host, port, .. } => format!("tcp://{host}:{port}"),
            HostedConnection::S3 {
                region, endpoint, ..
            } => s3_endpoint(region, endpoint.as_deref()),
            HostedConnection::AzureBlob { account, .. } => azure_blob_endpoint(account),
            HostedConnection::Function { url } | HostedConnection::App { url } => url
                .as_deref()
                .unwrap_or_default()
                .trim_end_matches('/')
                .to_string(),
            HostedConnection::Service { url } => url.trim_end_matches('/').to_string(),
        }
    }

    /// The [`ConnectionTemplate`] consumers bind; `None` for a function, which no resource
    /// demand binds.
    pub(crate) fn template(&self) -> Option<ConnectionTemplate> {
        Some(ConnectionTemplate(match self {
            HostedConnection::Postgres {
                host,
                port,
                database,
                username,
                password,
                ssl_mode,
            } => Connection::postgres(
                host.clone(),
                *port,
                database.clone(),
                username.clone(),
                password.clone(),
            )
            .with_ssl_mode(ssl_mode.clone()),
            HostedConnection::S3 {
                region,
                endpoint,
                bucket,
                access_key_id,
                secret_access_key,
                role_arn,
            } => Connection::ObjectStore {
                uri: format!("s3://{bucket}"),
                bucket: bucket.clone(),
                endpoint: s3_endpoint(region, endpoint.as_deref()),
                credential: ObjectStoreCredential::S3 {
                    access_key_id: access_key_id.clone(),
                    secret_access_key: secret_access_key.clone(),
                    region: region.clone(),
                    role_arn: role_arn.clone(),
                },
                tls_trust: None,
                s3_compatible: is_s3_compatible(endpoint.as_deref()),
            },
            HostedConnection::AzureBlob {
                account,
                container,
                connection_string,
            } => Connection::ObjectStore {
                uri: format!("abfss://{container}@{account}.dfs.core.windows.net"),
                bucket: container.clone(),
                endpoint: azure_blob_endpoint(account),
                credential: ObjectStoreCredential::AzureBlob {
                    connection_string: connection_string.clone(),
                },
                tls_trust: None,
                s3_compatible: false,
            },
            HostedConnection::Function { .. }
            | HostedConnection::App { .. }
            | HostedConnection::Service { .. } => return None,
        }))
    }

    /// The coordinates a *client* of this resource (an app, a notebook) loads to reach it, as
    /// `(env var, value)`: never a credential, and never a value still holding a `${VAR}`
    /// reference. The planner takes them from the connection with secrets resolved, so an
    /// endpoint or region read from a variable (a VAST cluster's, a Neon branch's) reaches
    /// clients once [`PlanCtx::secrets`](super::PlanCtx::secrets) supplies it.
    pub(super) fn client_env(&self) -> Vec<(&'static str, String)> {
        let coordinates = match self {
            HostedConnection::Postgres { .. } => vec![],
            HostedConnection::S3 { region, .. } => vec![
                ("AWS_ENDPOINT_URL_S3", self.origin()),
                ("AWS_REGION", region.clone()),
            ],
            HostedConnection::AzureBlob { account, .. } => {
                vec![("AZURE_STORAGE_ACCOUNT", account.clone())]
            }
            // Clients reach a function or an app through the hosted module's own client
            // environment.
            HostedConnection::Function { .. }
            | HostedConnection::App { .. }
            | HostedConnection::Service { .. } => vec![],
        };
        coordinates
            .into_iter()
            .filter(|(_, value)| env_refs(value).is_empty())
            .collect()
    }

    /// Apply `f` to every string field (to scan or substitute secret references).
    fn map_strings(&self, mut f: impl FnMut(&str) -> String) -> HostedConnection {
        match self {
            HostedConnection::Postgres {
                host,
                port,
                database,
                username,
                password,
                ssl_mode,
            } => HostedConnection::Postgres {
                host: f(host),
                port: *port,
                database: f(database),
                username: f(username),
                password: f(password),
                ssl_mode: ssl_mode.as_deref().map(&mut f),
            },
            HostedConnection::S3 {
                region,
                endpoint,
                bucket,
                access_key_id,
                secret_access_key,
                role_arn,
            } => HostedConnection::S3 {
                region: f(region),
                endpoint: endpoint.as_deref().map(&mut f),
                bucket: f(bucket),
                access_key_id: f(access_key_id),
                secret_access_key: f(secret_access_key),
                role_arn: role_arn.as_deref().map(&mut f),
            },
            HostedConnection::AzureBlob {
                account,
                container,
                connection_string,
            } => HostedConnection::AzureBlob {
                account: f(account),
                container: f(container),
                connection_string: f(connection_string),
            },
            HostedConnection::Function { url } => HostedConnection::Function {
                url: url.as_deref().map(&mut f),
            },
            HostedConnection::App { url } => HostedConnection::App {
                url: url.as_deref().map(&mut f),
            },
            HostedConnection::Service { url } => HostedConnection::Service { url: f(url) },
        }
    }

    /// The values of its credential fields: the password, the access keys, the connection
    /// string.
    fn credentials(&self) -> Vec<&str> {
        match self {
            HostedConnection::Postgres { password, .. } => vec![password],
            HostedConnection::S3 {
                access_key_id,
                secret_access_key,
                ..
            } => vec![access_key_id, secret_access_key],
            HostedConnection::AzureBlob {
                connection_string, ..
            } => vec![connection_string],
            HostedConnection::Function { .. }
            | HostedConnection::App { .. }
            | HostedConnection::Service { .. } => vec![],
        }
    }

    /// Every `${VAR}` secret reference in this connection, sorted.
    pub fn secret_refs(&self) -> BTreeSet<String> {
        let mut refs = BTreeSet::new();
        self.map_strings(|s| {
            refs.extend(env_refs(s).into_iter().map(|(_, name)| name.to_string()));
            String::new()
        });
        refs
    }

    /// Substitute every `${VAR}` from `secrets`, recording each resolved value in `values`
    /// (for redaction downstream) and each missing name in `missing`.
    fn resolve(
        &self,
        secrets: &BTreeMap<String, String>,
        values: &mut BTreeSet<String>,
        missing: &mut BTreeSet<String>,
    ) -> HostedConnection {
        self.map_strings(|s| {
            let mut out = String::with_capacity(s.len());
            let mut rest = 0;
            for (span, name) in env_refs(s) {
                out.push_str(&s[rest..span.start]);
                match secrets.get(name) {
                    Some(value) => {
                        out.push_str(value);
                        if !value.is_empty() {
                            values.insert(value.clone());
                        }
                    }
                    None => {
                        missing.insert(name.to_string());
                        out.push_str(&s[span.clone()]);
                    }
                }
                rest = span.end;
            }
            out.push_str(&s[rest..]);
            out
        })
    }
}

/// Why `vendor` can't serve `connection`, if it can't: VAST's STS refuses plain HTTP, so a
/// role (STS vending) needs an `https://` endpoint. An endpoint still a `${VAR}` reference is
/// checked once it resolves.
fn vendor_rejects(vendor: HostedVendor, connection: &HostedConnection) -> Option<&'static str> {
    match (vendor, connection) {
        (
            HostedVendor::Vast,
            HostedConnection::S3 {
                endpoint: Some(endpoint),
                role_arn: Some(_),
                ..
            },
        ) if endpoint.starts_with("http://") => Some(
            "VAST's STS answers only over HTTPS; use an `https://` endpoint, or drop `role_arn` \
             to register the store with its keys alone",
        ),
        _ => None,
    }
}

/// An S3 endpoint: the explicit one (without a trailing `/`), else AWS's regional endpoint.
fn s3_endpoint(region: &str, endpoint: Option<&str>) -> String {
    match endpoint {
        Some(endpoint) => endpoint.trim_end_matches('/').to_string(),
        None => format!("https://s3.{region}.amazonaws.com"),
    }
}

/// Whether an S3 store at `endpoint` is S3-compatible rather than Amazon S3: an explicit
/// endpoint outside `amazonaws.com` (a `${VAR}` reference included, since only another
/// store's endpoint is ever configured that way). Such a store is addressed path-style at its
/// endpoint, with its own STS there if it has one.
fn is_s3_compatible(endpoint: Option<&str>) -> bool {
    endpoint.is_some_and(|endpoint| {
        let host = endpoint
            .split_once("://")
            .map_or(endpoint, |(_, rest)| rest)
            .split(['/', ':'])
            .next()
            .unwrap_or_default();
        !(host == "amazonaws.com" || host.ends_with(".amazonaws.com"))
    })
}

/// An Azure storage account's blob endpoint.
fn azure_blob_endpoint(account: &str) -> String {
    format!("https://{account}.blob.core.windows.net")
}

/// `s` with every `${VAR}` that `secrets` supplies substituted; the others stay references.
pub(super) fn resolve_refs(s: &str, secrets: Option<&Secrets>) -> String {
    let Some(secrets) = secrets else {
        return s.to_string();
    };
    let mut out = String::with_capacity(s.len());
    let mut rest = 0;
    for (span, name) in env_refs(s) {
        out.push_str(&s[rest..span.start]);
        out.push_str(secrets.get(name).unwrap_or(&s[span.clone()]));
        rest = span.end;
    }
    out.push_str(&s[rest..]);
    out
}

/// The `${NAME}` references in `s`: each one's byte span and name. Only the bare `${NAME}` form
/// counts (an identifier, not starting with a digit).
pub(super) fn env_refs(s: &str) -> Vec<(std::ops::Range<usize>, &str)> {
    let mut refs = Vec::new();
    let mut i = 0;
    while let Some(off) = s[i..].find("${") {
        let start = i + off;
        let name_start = start + 2;
        let Some(len) = s[name_start..].find('}') else {
            break;
        };
        let name = &s[name_start..name_start + len];
        let valid = !name.is_empty()
            && !name.as_bytes()[0].is_ascii_digit()
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
        if valid {
            refs.push((start..name_start + len + 1, name));
        }
        i = name_start;
    }
    refs
}

/// Secret values supplied at plan time, keyed by env-var name — what `${VAR}` references in an
/// [`HostedConnection`] resolve against (see [`PlanCtx::secrets`](super::PlanCtx::secrets)).
///
/// `Debug` shows only the names, never the values.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Secrets(BTreeMap<String, String>);

impl Secrets {
    /// No secrets.
    pub fn new() -> Self {
        Secrets::default()
    }

    /// Set the secret `name` to `value`.
    pub fn insert(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.0.insert(name.into(), value.into());
    }

    /// The value of the secret `name`, if supplied.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str)
    }
}

impl<K: Into<String>, V: Into<String>> FromIterator<(K, V)> for Secrets {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(iter: I) -> Self {
        Secrets(
            iter.into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
        )
    }
}

impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.0.keys()).finish()
    }
}

/// The secret values a plan substituted into hosted connections, so a renderer can treat
/// any file containing one as sensitive. `Debug` shows only how many there are.
#[derive(Clone, Default)]
pub(crate) struct SecretValues(pub(crate) BTreeSet<String>);

impl SecretValues {
    /// Whether `text` contains any of the values.
    pub(crate) fn appear_in(&self, text: &str) -> bool {
        self.0.iter().any(|v| text.contains(v.as_str()))
    }
}

impl std::fmt::Debug for SecretValues {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SecretValues({} redacted)", self.0.len())
    }
}

/// A hosted provider, resolved for planning: its connection template with secrets substituted,
/// and where consumers reach it.
#[derive(Clone, Debug)]
pub(super) struct ResolvedHosted {
    /// The connection template consumers bind (secrets resolved); `None` for a function.
    pub template: Option<ConnectionTemplate>,
    /// The origin its services are reached at.
    pub origin: String,
    /// The coordinates its clients load (see [`HostedConnection::client_env`]), secrets
    /// resolved.
    pub client_env: Vec<(&'static str, String)>,
}

/// The hosted providers in the graph, resolved: the per-module [`ResolvedHosted`]s plus every
/// secret value substituted into them (so renderers can treat files that contain one as
/// sensitive).
#[derive(Default)]
pub(super) struct HostedProviders {
    /// Each hosted provider's effective configuration (the selection's, or the kind's default),
    /// secrets unresolved — what [`Plan::hosted`](super::Plan::hosted) exposes.
    pub resources: BTreeMap<ModuleId, HostedResource>,
    pub modules: BTreeMap<ModuleId, ResolvedHosted>,
    pub secret_values: SecretValues,
}

/// Resolve every hosted provider against the selection's `configured` entries and `secrets`.
///
/// A provider with no entry uses its own default resource when it has one (see
/// [`HostedProvider::default`]), else its kind's [default](HostedKind::default_resource). A
/// function without a URL reads it from [`function_url_var`] of its slug. An entry
/// whose connection is for another kind is `Err(Invalid)`. `secrets: None` (a preview) leaves
/// `${VAR}` references verbatim; `Some` resolves them and collects every missing name into
/// `Err(Unresolved)`.
pub(super) fn resolve_hosted(
    providers: &BTreeMap<ModuleId, HostedProvider>,
    configured: &BTreeMap<ModuleId, HostedResource>,
    secrets: Option<&Secrets>,
) -> Result<HostedProviders, ResolveHostedError> {
    let mut out = HostedProviders::default();
    let mut missing = BTreeSet::new();
    for (module, provider) in providers {
        let kind = &provider.kind;
        let mut resource = match configured.get(module) {
            Some(resource) if resource.connection.kind() != *kind => {
                return Err(ResolveHostedError::Invalid {
                    module: module.clone(),
                    reason: format!(
                        "it is a `{}` provider, but the connection is for `{}`",
                        kind.as_str(),
                        resource.connection.kind().as_str()
                    ),
                });
            }
            Some(resource) if !resource.vendor().offers(*kind) => {
                return Err(ResolveHostedError::Invalid {
                    module: module.clone(),
                    reason: format!(
                        "vendor `{}` offers no `{}` resources",
                        resource.vendor().as_str(),
                        kind.as_str()
                    ),
                });
            }
            Some(resource) => resource.clone().settled(),
            None => provider
                .default
                .clone()
                .unwrap_or_else(|| kind.default_resource())
                .settled(),
        };
        if let (HostedConnection::Function { url }, Some(slug)) =
            (&mut resource.connection, &provider.function_slug)
            && url.is_none()
        {
            *url = Some(format!("${{{}}}", function_url_var(slug)));
        }
        if let (HostedConnection::App { url }, Some(name)) =
            (&mut resource.connection, &provider.app_name)
            && url.is_none()
        {
            *url = Some(format!("${{{}}}", app_url_var(name)));
        }
        let connection = match secrets {
            Some(secrets) => {
                let mut resolved_values = BTreeSet::new();
                let connection =
                    resource
                        .connection
                        .resolve(&secrets.0, &mut resolved_values, &mut missing);
                // Only credentials make a file sensitive: a host, a region or a function URL may
                // appear anywhere (and a short one, such as a region, inside other values).
                out.secret_values.0.extend(
                    connection
                        .credentials()
                        .into_iter()
                        .filter(|v| !v.is_empty())
                        .map(str::to_owned),
                );
                connection
            }
            None => resource.connection.clone(),
        };
        if let Some(reason) = vendor_rejects(resource.vendor(), &connection) {
            return Err(ResolveHostedError::Invalid {
                module: module.clone(),
                reason: reason.into(),
            });
        }
        out.modules.insert(
            module.clone(),
            ResolvedHosted {
                template: connection.template(),
                origin: connection.origin(),
                client_env: connection.client_env(),
            },
        );
        out.resources.insert(module.clone(), resource);
    }
    if missing.is_empty() {
        Ok(out)
    } else {
        Err(ResolveHostedError::Unresolved(
            missing.into_iter().collect(),
        ))
    }
}

/// What the Neon branch an environment is bound to must supply: the databases and buckets its
/// Neon-hosted Postgres and object storage serve, the functions its function-hosted modules run
/// as, and the variables those connections read. See [`Plan::neon_requirements`].
///
/// [`Plan::neon_requirements`]: super::Plan::neon_requirements
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct NeonRequirements {
    /// The databases the branch's Postgres must have.
    pub databases: Vec<String>,
    /// The buckets its object storage must have.
    pub buckets: Vec<String>,
    /// The functions deployed on it.
    pub functions: Vec<FunctionRequirement>,
    /// Every `${VAR}` the Neon-hosted connections read, sorted: what binding the branch must
    /// set.
    pub vars: Vec<String>,
    /// Whether a module calls the branch's AI Gateway: it declares
    /// [`NEON_AI_GATEWAY_TOKEN`](NEON_AI_GATEWAY_TOKEN_VAR) a required secret, which binding
    /// the branch supplies along with `NEON_AI_GATEWAY_BASE_URL`.
    pub ai_gateway: bool,
}

/// The secret a module requires to call its Neon branch's AI Gateway (see
/// [`NeonRequirements::ai_gateway`]).
pub const NEON_AI_GATEWAY_TOKEN_VAR: &str = "NEON_AI_GATEWAY_TOKEN";

impl NeonRequirements {
    /// Whether the environment needs no Neon branch.
    pub fn is_empty(&self) -> bool {
        self.databases.is_empty()
            && self.buckets.is_empty()
            && self.functions.is_empty()
            && self.vars.is_empty()
            && !self.ai_gateway
    }
}

/// A function a Neon branch must run (see [`NeonRequirements::functions`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FunctionRequirement {
    /// The module it runs.
    pub module: ModuleId,
    /// The slug it is deployed under.
    pub slug: String,
    /// The variable its URL is read from, when it is one `${VAR}`.
    pub url_var: Option<String>,
    /// The environment it is deployed with: the module's configuration, the same one its
    /// container would run with.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// The secret variables its deployment must set; only their names.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secrets: Vec<String>,
}

/// What one [site](crate::SiteId) must supply, by the kind of site it is (see
/// [`Plan::site_requirements`](super::Plan::site_requirements)).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum SiteRequirements {
    /// A Neon branch.
    Neon(NeonRequirements),
    /// A Databricks workspace.
    Databricks(DatabricksRequirements),
}

/// What the Databricks workspace an environment is bound to must supply (see
/// [`Plan::site_requirements`](super::Plan::site_requirements)): the apps its bundle deploys,
/// the Lakebase databases they and the stack use, the secrets the apps read from the bundle's
/// secret scope, and the variables the workspace-hosted connections read.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct DatabricksRequirements {
    /// The apps deployed on it, by name.
    pub apps: Vec<String>,
    /// The databases its Lakebase must have.
    pub databases: Vec<String>,
    /// The keys the apps read from the bundle's secret scope.
    pub secrets: Vec<String>,
    /// Every `${VAR}` the workspace-hosted connections read, sorted.
    pub vars: Vec<String>,
}

impl HostedVendor {
    /// Whether a resource of this vendor is in a Databricks workspace.
    pub fn is_databricks(self) -> bool {
        matches!(
            self,
            HostedVendor::DatabricksApp
                | HostedVendor::DatabricksLakebase
                | HostedVendor::DatabricksWorkspace
        )
    }
}

impl HostedVendor {
    /// Whether a resource of this vendor is on a Neon branch.
    pub fn is_neon(self) -> bool {
        matches!(self, HostedVendor::Neon | HostedVendor::NeonFunction)
    }
}

/// The [`NeonRequirements`] of `hosted` resources (those on `site` alone, or on every site when
/// it is `None`), with each provider's provisioned names from `provisioned` and each function's
/// slug and deployment from `functions`.
pub(super) fn neon_requirements<'a>(
    hosted: &BTreeMap<ModuleId, HostedResource>,
    site: Option<&crate::SiteId>,
    provisioned: impl Fn(&ModuleId) -> &'a [String],
    functions: impl Fn(&ModuleId) -> Option<&'a HostedFunction>,
) -> NeonRequirements {
    let mut out = NeonRequirements::default();
    let mut vars = BTreeSet::new();
    let on_site = hosted
        .iter()
        .filter(|(_, resource)| site.is_none_or(|site| resource.site_id() == *site));
    for (module, resource) in on_site {
        let view = resource.step_view(provisioned(module));
        match (resource.vendor(), &resource.connection) {
            (HostedVendor::Neon, HostedConnection::Postgres { .. }) => {
                out.databases.extend(view.resources)
            }
            (HostedVendor::Neon, HostedConnection::S3 { .. }) => out.buckets.extend(view.resources),
            (HostedVendor::NeonFunction, HostedConnection::Function { url }) => {
                let function = functions(module);
                out.functions.push(FunctionRequirement {
                    module: module.clone(),
                    slug: function.map(|f| f.slug.clone()).unwrap_or_default(),
                    url_var: url.as_deref().and_then(single_ref).map(str::to_string),
                    env: function.map(|f| f.env.clone()).unwrap_or_default(),
                    secrets: function.map(|f| f.secrets.clone()).unwrap_or_default(),
                })
            }
            _ => continue,
        }
        vars.extend(resource.connection.secret_refs());
    }
    out.vars = vars.into_iter().collect();
    out
}

/// A hosted module as [`resolve_hosted`] sees it.
#[derive(Clone, Debug)]
pub(super) struct HostedProvider {
    /// What it stands for.
    pub kind: HostedKind,
    /// Its own default resource, when it has one (`neon-storage`'s Neon endpoint and keys).
    pub default: Option<HostedResource>,
    /// The slug it runs as, for a function.
    pub function_slug: Option<String>,
    /// The name it runs as, for an app.
    pub app_name: Option<String>,
}

/// Why [`resolve_hosted`] failed.
pub(super) enum ResolveHostedError {
    /// Secret references with no supplied value.
    Unresolved(Vec<String>),
    /// A configured connection that doesn't fit its module.
    Invalid { module: ModuleId, reason: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rds() -> HostedConnection {
        HostedConnection::Postgres {
            host: "db.example.com".into(),
            port: 5432,
            database: "{name}".into(),
            username: "app".into(),
            password: "${PG_PASSWORD}".into(),
            ssl_mode: None,
        }
    }

    #[test]
    fn clouds_have_display_names() {
        for (cloud, name) in [
            ("neon", "Neon"),
            ("databricks", "Databricks"),
            ("aws", "AWS"),
            ("azure", "Azure"),
            ("", "Hosted"),
            ("on-prem", "on-prem"),
        ] {
            assert_eq!(cloud_display_name(cloud), name);
        }
    }

    #[test]
    fn secret_refs_are_found_and_resolved() {
        let c = rds();
        assert_eq!(
            c.secret_refs().into_iter().collect::<Vec<_>>(),
            vec!["PG_PASSWORD".to_string()]
        );
        let value = "resolved-value";
        let secrets = BTreeMap::from([("PG_PASSWORD".to_string(), value.to_string())]);
        let (mut values, mut missing) = (BTreeSet::new(), BTreeSet::new());
        let resolved = c.resolve(&secrets, &mut values, &mut missing);
        assert!(missing.is_empty());
        assert!(values.contains(value));
        let Some(ConnectionTemplate(Connection::RelationalDb { url, password, .. })) =
            resolved.template()
        else {
            panic!("relational template");
        };
        assert_eq!(password, value);
        // The derived URL embeds the resolved value, not the reference.
        assert!(url.contains(value) && !url.contains("${"), "{url}");
        assert!(url.ends_with("@db.example.com:5432/{name}"), "{url}");
    }

    #[test]
    fn missing_secrets_are_reported_and_left_verbatim() {
        let (mut values, mut missing) = (BTreeSet::new(), BTreeSet::new());
        let resolved = rds().resolve(&BTreeMap::new(), &mut values, &mut missing);
        assert_eq!(missing.into_iter().collect::<Vec<_>>(), vec!["PG_PASSWORD"]);
        assert_eq!(resolved, rds());
    }

    #[test]
    fn env_refs_ignore_malformed_references() {
        let refs: Vec<&str> = env_refs("a${OK}b${1BAD}c${}d${ALSO_OK}${unclosed")
            .into_iter()
            .map(|(_, n)| n)
            .collect();
        assert_eq!(refs, vec!["OK", "ALSO_OK"]);
    }

    #[test]
    fn debug_redacts_secrets() {
        let debug = format!("{:?}", rds());
        assert!(!debug.contains("PG_PASSWORD"));
        assert!(debug.contains("<redacted>"));
        let debug = format!("{:?}", HostedKind::S3.default_connection());
        assert!(!debug.contains("AWS_SECRET_ACCESS_KEY"), "{debug}");
        let debug = format!("{:?}", HostedKind::AzureBlob.default_connection());
        assert!(!debug.contains("CONNECTION_STRING"), "{debug}");
    }

    #[test]
    fn azure_urls_derive_from_the_account() {
        let azure = HostedConnection::AzureBlob {
            account: "acct".into(),
            container: "{name}".into(),
            connection_string: "${AZURE_STORAGE_CONNECTION_STRING}".into(),
        };
        assert_eq!(azure.origin(), "https://acct.blob.core.windows.net");
        let Some(ConnectionTemplate(Connection::ObjectStore { uri, .. })) = azure.template() else {
            panic!("object-store template");
        };
        assert_eq!(uri, "abfss://{name}@acct.dfs.core.windows.net");
    }

    #[test]
    fn s3_endpoint_derives_from_the_region_unless_set() {
        assert_eq!(rds().origin(), "tcp://db.example.com:5432");
        let HostedConnection::S3 {
            access_key_id,
            secret_access_key,
            ..
        } = HostedKind::S3.default_connection()
        else {
            panic!("s3 default");
        };
        let s3 = |region: &str, endpoint: Option<&str>| HostedConnection::S3 {
            region: region.into(),
            endpoint: endpoint.map(Into::into),
            bucket: "{name}".into(),
            access_key_id: access_key_id.clone(),
            secret_access_key: secret_access_key.clone(),
            role_arn: None,
        };
        assert_eq!(
            s3("eu-west-1", None).origin(),
            "https://s3.eu-west-1.amazonaws.com"
        );
        assert_eq!(
            s3("auto", Some("https://acct.r2.cloudflarestorage.com/")).origin(),
            "https://acct.r2.cloudflarestorage.com"
        );
    }

    #[test]
    fn an_endpoint_outside_amazonaws_is_s3_compatible() {
        for endpoint in [
            "https://acct.r2.cloudflarestorage.com",
            "http://storage.example.com:9000/",
            "${VAST_S3_ENDPOINT}",
            "https://amazonaws.com.example.com",
        ] {
            assert!(is_s3_compatible(Some(endpoint)), "{endpoint}");
        }
        for endpoint in [
            None,
            Some("https://s3.eu-west-1.amazonaws.com"),
            Some("https://s3.us-east-1.amazonaws.com:443/"),
            Some("s3.amazonaws.com"),
        ] {
            assert!(!is_s3_compatible(endpoint), "{endpoint:?}");
        }
    }

    #[test]
    fn client_env_has_coordinates_but_no_references() {
        assert_eq!(
            HostedKind::S3.default_connection().client_env(),
            vec![
                (
                    "AWS_ENDPOINT_URL_S3",
                    "https://s3.us-east-1.amazonaws.com".into()
                ),
                ("AWS_REGION", "us-east-1".to_string()),
            ]
        );
        // The default account is a `${VAR}` reference: not written for clients.
        assert!(
            HostedKind::AzureBlob
                .default_connection()
                .client_env()
                .is_empty()
        );
        assert!(rds().client_env().is_empty());
    }

    #[test]
    fn a_connection_for_another_kind_is_invalid() {
        let providers = BTreeMap::from([(
            ModuleId::from("aws-s3"),
            HostedProvider {
                kind: HostedKind::S3,
                default: None,
                function_slug: None,
                app_name: None,
            },
        )]);
        let configured = BTreeMap::from([(
            ModuleId::from("aws-s3"),
            HostedResource {
                cloud: None,
                site: None,
                vendor: None,
                connection: rds(),
            },
        )]);
        assert!(matches!(
            resolve_hosted(&providers, &configured, None),
            Err(ResolveHostedError::Invalid { .. })
        ));
        // Unconfigured, the kind's default applies.
        let out = resolve_hosted(&providers, &BTreeMap::new(), None)
            .ok()
            .unwrap();
        assert_eq!(
            out.resources[&ModuleId::from("aws-s3")],
            HostedKind::S3.default_resource()
        );
    }
}
