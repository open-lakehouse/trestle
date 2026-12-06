//! Running environments: a revision of an environment as a Docker Compose instance, through
//! olai-stack-runtime's [`Instances`]. Every front end on a machine shares the instances (the
//! store records them and their slots), so `trestle down` stops what a desktop app started,
//! and the other way round.
//!
//! What runs comes from the engine (`compose ls` / `ps`); the store only records what is
//! wanted. [`Host::changes`] follows the engine's events for every instance, so a front end
//! refreshes when a container starts, dies or changes health, whoever started it, and
//! [`Host::reconcile`] matches the store to the engine after a restart.
//!
//! A start ([`Host::start`]) mints the secrets the revision declares as minted, gives every
//! key it seals under a keyring ([`secrets`]), binds the instance to a Neon branch when asked
//! (or refuses a revision that runs on Neon unbound), and, with the `token-endpoint` feature,
//! serves its Databricks profile's tokens.
//!
//! Two seams keep product code out: [`ModuleKeys`] names the modules and functions as a front
//! end's views address them ([`Host::with_keys`]), and a [`StartCheck`] refuses a revision a
//! front end won't run ([`Host::with_start_check`]).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::{Stream, StreamExt};
use olai_stack_runtime::neon::{NeonBinding, NeonBranchSource};
use olai_stack_runtime::{
    ComposeEngine, DownOptions, EngineEvent, EngineStream, EnvProvider, EventAction, EventFilter,
    Health, InstanceError, Instances, LogLine, LogOptions, ProjectStatus, ReconcileOptions,
    SecretProviders, ServiceStatus, State, UpOptions, instance_project, parse_instance_project,
    remove_mesh_if_idle,
};
use olai_stack_state::{
    Desired, EnvironmentId, Instance, InstanceId, Revision, Store, WorkspaceId,
};
use olai_stack_topology::manifest::EnvManifest;
use olai_stack_topology::{Catalog, NeonRequirements, Plan, Selection, baseline_catalog};
use serde::Serialize;

use crate::Host;
use crate::neon::{self, BoundBranch, Branch, FunctionKeys, NeonNeeds, NeonTarget, SecretSink};

pub mod secrets;
#[cfg(test)]
mod tests;

/// How long `compose up --wait` may wait for the services to be healthy, for a front end that
/// sets a limit ([`Host::with_start_timeout`]).
pub const START_TIMEOUT: Duration = Duration::from_secs(300);

/// The keychain service trestle keeps secrets under (`trestle var set --secret`).
pub const KEYCHAIN_SERVICE: &str = "trestle";

/// The variables an instance takes from a source rather than a variable: they never count
/// as missing.
const FROM_SOURCES: [&str; 3] = [
    crate::databricks::METADATA_SERVICE_URL_VAR,
    olai_stack_runtime::neon::AI_GATEWAY_BASE_URL_VAR,
    olai_stack_runtime::neon::AI_GATEWAY_TOKEN_VAR,
];

/// What a front end's views address a module or function by: the key its directory lists
/// the service under. The default ([`ModuleIds`]) is the module id and the function's slug.
pub trait ModuleKeys: FunctionKeys + Send {
    /// The key of module `id`.
    fn module(&self, id: &str) -> String;
}

/// Module ids and function slugs, as they are.
#[derive(Clone, Copy, Debug, Default)]
pub struct ModuleIds;

impl FunctionKeys for ModuleIds {
    fn function(&self, slug: &str) -> String {
        slug.to_owned()
    }
}

impl ModuleKeys for ModuleIds {
    fn module(&self, id: &str) -> String {
        id.to_owned()
    }
}

/// Makes the [`ModuleKeys`] of a revision from the catalog it plans with and what it needs of
/// a Neon branch ([`Host::with_keys`]).
pub type KeysFactory =
    Arc<dyn Fn(&Catalog, &NeonRequirements) -> Box<dyn ModuleKeys> + Send + Sync>;

/// Refuses to start a revision, saying why ([`Host::with_start_check`]).
pub type StartCheck = Arc<dyn Fn(&Revision) -> std::result::Result<(), String> + Send + Sync>;

/// The engine the host runs on, as olai-stack-runtime's [`Instances`] takes one: Compose, and
/// with the `kubernetes` feature, the [`KubeEngine`](crate::kube::KubeEngine) for every
/// instance bound to a kube context. Each call goes to the engine its instance runs on (by its
/// directory or its project); listings merge both.
#[derive(Clone)]
pub struct HostEngine {
    compose: Arc<dyn ComposeEngine>,
    #[cfg(feature = "kubernetes")]
    kube: Option<crate::kube::KubeEngine>,
}

impl HostEngine {
    /// Every instance on `compose`.
    pub fn new(compose: Arc<dyn ComposeEngine>) -> Self {
        HostEngine {
            compose,
            #[cfg(feature = "kubernetes")]
            kube: None,
        }
    }

    /// Instances bound to a kube context on `kube`, the rest on Compose.
    #[cfg(feature = "kubernetes")]
    #[cfg_attr(docsrs, doc(cfg(feature = "kubernetes")))]
    pub fn with_kube(mut self, kube: crate::kube::KubeEngine) -> Self {
        self.kube = Some(kube);
        self
    }

    #[cfg(feature = "kubernetes")]
    fn kube_by_dir(
        &self,
        dir: &Path,
    ) -> Option<(&crate::kube::KubeEngine, crate::kube::KubeTarget)> {
        let kube = self.kube.as_ref()?;
        kube.target_for_dir(dir).map(|t| (kube, t))
    }

    #[cfg(feature = "kubernetes")]
    fn kube_by_project(
        &self,
        project: &str,
    ) -> Option<(&crate::kube::KubeEngine, crate::kube::KubeTarget)> {
        let kube = self.kube.as_ref()?;
        kube.target_for_project(project).map(|t| (kube, t))
    }
}

#[async_trait]
impl ComposeEngine for HostEngine {
    async fn up(&self, dir: &Path, opts: &UpOptions) -> olai_stack_runtime::Result<()> {
        #[cfg(feature = "kubernetes")]
        if let Some((kube, target)) = self.kube_by_dir(dir) {
            return kube.up(&target, opts).await;
        }
        self.compose.up(dir, opts).await
    }

    async fn recreate_service(
        &self,
        dir: &Path,
        service: &str,
        opts: &UpOptions,
    ) -> olai_stack_runtime::Result<()> {
        // The chart has no single-service restart; installing it again rolls what changed.
        #[cfg(feature = "kubernetes")]
        if let Some((kube, target)) = self.kube_by_dir(dir) {
            return kube.up(&target, opts).await;
        }
        self.compose.recreate_service(dir, service, opts).await
    }

    async fn down(&self, dir: &Path, opts: &DownOptions) -> olai_stack_runtime::Result<()> {
        #[cfg(feature = "kubernetes")]
        if let Some((kube, target)) = self.kube_by_dir(dir) {
            return kube.down(&target, opts).await;
        }
        self.compose.down(dir, opts).await
    }

    async fn ls(&self) -> olai_stack_runtime::Result<Vec<ProjectStatus>> {
        #[cfg(feature = "kubernetes")]
        if let Some(kube) = &self.kube {
            let mut projects = kube.ls().await;
            match self.compose.ls().await {
                Ok(compose) => projects.extend(compose),
                // Without Docker, the kube instances are still listed.
                Err(e) if !projects.is_empty() && e.is_unavailable() => {}
                Err(e) => return Err(e),
            }
            return Ok(projects);
        }
        self.compose.ls().await
    }

    async fn ps(&self, project: &str) -> olai_stack_runtime::Result<Vec<ServiceStatus>> {
        #[cfg(feature = "kubernetes")]
        if let Some((kube, target)) = self.kube_by_project(project) {
            return kube.ps(&target).await;
        }
        self.compose.ps(project).await
    }

    async fn logs(
        &self,
        project: &str,
        opts: &LogOptions,
    ) -> olai_stack_runtime::Result<EngineStream<LogLine>> {
        #[cfg(feature = "kubernetes")]
        if let Some((kube, target)) = self.kube_by_project(project) {
            return kube.logs(&target, opts).await;
        }
        self.compose.logs(project, opts).await
    }

    async fn events(
        &self,
        filter: &EventFilter,
    ) -> olai_stack_runtime::Result<EngineStream<EngineEvent>> {
        // Kubernetes instances send no events yet: a front end sees them change on reconcile.
        self.compose.events(filter).await
    }

    async fn network_rm(&self, name: &str) -> olai_stack_runtime::Result<bool> {
        self.compose.network_rm(name).await
    }
}

/// How the host runs instances: what [`Host`]'s builders set, from which it builds its
/// [`Instances`].
pub(crate) struct RunConfig {
    pub(crate) home: std::path::PathBuf,
    pub(crate) secrets: Option<Arc<dyn SecretSink>>,
    pub(crate) providers: SecretProviders,
    pub(crate) keys: KeysFactory,
    pub(crate) start_check: Option<StartCheck>,
    pub(crate) wait_timeout: Option<Duration>,
    pub(crate) port_probe: bool,
    /// Runs `kubectl` and `helm` for the instances bound to a kube context.
    #[cfg(feature = "kubernetes")]
    pub(crate) kube_cli: Option<Arc<dyn crate::kube::KubeCli>>,
}

impl RunConfig {
    pub(crate) fn new(home: std::path::PathBuf) -> Self {
        RunConfig {
            home,
            secrets: None,
            providers: SecretProviders::new().with(EnvProvider),
            keys: Arc::new(|_, _| Box::new(ModuleIds)),
            start_check: None,
            wait_timeout: None,
            port_probe: true,
            #[cfg(feature = "kubernetes")]
            kube_cli: None,
        }
    }
}

/// One container of a running instance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct ServiceRow {
    pub service: String,
    /// The key the views address the service's module by ([`ModuleKeys`]), from the
    /// revision's plan. A service's name needn't be its module's. `None` for a container the
    /// plan doesn't list, such as a module's one-shot helper.
    pub module: Option<String>,
    /// `running`, `exited`, `restarting`, …
    pub state: String,
    /// `none` (no healthcheck), `starting`, `healthy` or `unhealthy`.
    pub health: String,
    /// Docker's own status line (`Up 2 minutes (healthy)`).
    pub status: String,
    /// The exit code, for an exited container: a one-shot job (certificates, a migration)
    /// exits 0 when it is done.
    pub exit_code: i32,
    /// Published ports, `host→container`.
    pub ports: Vec<String>,
    /// Running, and healthy if it has a healthcheck.
    pub ready: bool,
}

/// An instance and what the engine says about it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct InstanceStatus {
    pub id: String,
    pub revision: u32,
    /// What the store says is wanted: `running` or `stopped`.
    pub desired: String,
    pub slot: Option<u16>,
    /// The compose project, `<workspace>_<env>_r<n>`.
    pub project: String,
    /// Where the gateway listens, once the instance has a slot.
    pub gateway_url: Option<String>,
    pub services: Vec<ServiceRow>,
    /// The Neon branch it runs on, if any.
    pub branch: Option<BoundBranch>,
    /// Why its models don't work, if they don't: its Databricks profile can't mint tokens,
    /// say.
    pub models_problem: Option<String>,
}

/// A declared secret nothing sets ([`Host::missing_secrets`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct SecretNeed {
    pub name: String,
    /// What it is for, as the module declares it.
    pub help: Option<String>,
}

/// The declared secrets of an environment's head revision that nothing sets.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct SecretNeeds {
    /// Start fails without them.
    pub required: Vec<SecretNeed>,
    /// A feature is left out without them (a provider's key).
    pub optional: Vec<SecretNeed>,
}

/// An environment's instances.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentRun {
    pub id: String,
    pub name: String,
    /// The newest revision, what Start runs.
    pub head: Option<u32>,
    pub instances: Vec<InstanceStatus>,
}

/// A workspace's environments and their instances.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceRun {
    pub environments: Vec<EnvironmentRun>,
    /// The engine couldn't be asked (Docker not installed, the daemon down): the instances'
    /// containers are unknown, not absent.
    pub engine_problem: Option<String>,
}

/// One container of an instance started, stopped, died or changed health: the engine's
/// event, from any process's instance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct InstanceChange {
    /// The compose project, `<workspace>_<env>_r<n>`.
    pub project: String,
    pub workspace: String,
    pub service: String,
    /// `create`, `start`, `stop`, `kill`, `die`, `destroy`, `health:<state>`, or Docker's own
    /// word.
    pub action: String,
}

/// One line a container of an instance logged.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct LogEntry {
    /// The compose service (`postgres`), what a viewer filters on.
    pub service: String,
    /// The container as Compose names it (`postgres-1`).
    pub container: String,
    /// RFC 3339, as Docker recorded it.
    pub timestamp: Option<String>,
    pub text: String,
}

impl From<LogLine> for LogEntry {
    fn from(line: LogLine) -> Self {
        // Compose prefixes a line with `<service>-<n>`.
        let service = match line.container.rsplit_once('-') {
            Some((service, n)) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => {
                service.to_owned()
            }
            _ => line.container.clone(),
        };
        LogEntry {
            service,
            container: line.container,
            timestamp: line.timestamp,
            text: line.text,
        }
    }
}

/// An instance, as a front end names it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct InstanceLabel {
    pub id: String,
    /// `<workspace>/<env> #<revision>`.
    pub label: String,
}

/// What matching the engine against the store found ([`Host::reconcile`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct ReconcileReport {
    /// Running, and now recorded as wanted running.
    pub adopted: Vec<InstanceLabel>,
    /// Wanted running, but gone from the engine: now recorded as stopped.
    pub stale: Vec<InstanceLabel>,
    /// Instance projects in the engine the store doesn't know (left alone).
    pub orphans: Vec<String>,
}

impl ReconcileReport {
    /// Nothing to tell.
    pub fn is_quiet(&self) -> bool {
        self.stale.is_empty() && self.orphans.is_empty()
    }
}

/// The environment a front end currently shows: a running instance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum CurrentEnvironment {
    Instance {
        instance_id: String,
        workspace_id: String,
        workspace: String,
        environment_id: String,
        environment: String,
        revision: u32,
    },
}

impl CurrentEnvironment {
    /// The key a UI remounts on: one per instance.
    pub fn key(&self) -> String {
        let CurrentEnvironment::Instance { instance_id, .. } = self;
        format!("instance:{instance_id}")
    }

    /// Whether it is an instance of environment `environment_id`.
    pub fn is_instance_of(&self, environment_id: &str) -> bool {
        matches!(self, CurrentEnvironment::Instance { environment_id: e, .. } if e == environment_id)
    }
}

/// An instance, as `trestle ps` lists it: from one `compose ls` ([`Host::summaries`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct InstanceSummary {
    pub workspace: String,
    pub environment: String,
    pub revision: u32,
    pub instance: String,
    pub project: String,
    pub slot: Option<u16>,
    pub desired: Desired,
    /// Containers per state, as the engine reports them (empty when it doesn't know the
    /// project).
    pub containers: BTreeMap<String, u32>,
    /// The Neon branch it is bound to, if any.
    pub neon_branch: Option<String>,
    /// The kube context it runs on, if it is bound to one.
    pub kube_context: Option<String>,
}

/// The Neon branch a start binds the instance to ([`StartOptions::bind`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BindTo<'a> {
    /// A project of its own, else the environment's or workspace's.
    pub project: Option<&'a str>,
    pub branch: Branch<'a>,
}

impl<'a> From<&'a NeonTarget> for BindTo<'a> {
    fn from(target: &'a NeonTarget) -> Self {
        BindTo {
            project: target.project.as_deref(),
            branch: (&target.branch).into(),
        }
    }
}

/// How [`Host::start`] starts an environment.
#[derive(Clone, Copy, Debug, Default)]
pub struct StartOptions<'a> {
    /// The revision to run, else the head.
    pub revision: Option<u32>,
    /// Stop the workspace's other instances first (data volumes kept), so only this one runs.
    pub one_at_a_time: bool,
    /// Bind the instance to this Neon branch first. It stays bound for later starts.
    pub bind: Option<BindTo<'a>>,
    /// Run the instance on this kube context (a revision on the Kubernetes target). It stays
    /// bound for later starts.
    pub kube: Option<&'a crate::kube::KubeBinding>,
}

/// What [`Host::start`] started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Started {
    pub status: InstanceStatus,
    /// What it did on the way, a line each, for the front end to show: the branch it bound,
    /// the secrets it minted, the keyrings it made or imported.
    pub notes: Vec<String>,
}

/// What [`Host::down`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DownReport {
    /// The compose projects it stopped.
    pub stopped: Vec<String>,
    /// The compose projects it removed with their instances.
    pub removed: Vec<String>,
    /// The mesh networks it removed, their workspaces' last instances gone.
    pub networks: Vec<String>,
}

/// Why starting, stopping or asking about an instance failed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, thiserror::Error)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum RunError {
    /// Start runs a revision; the environment has none yet.
    #[error("{env} has no revision yet: commit one to start it")]
    NoRevision { env: String },
    /// Docker isn't there or the daemon isn't running.
    #[error("{message}")]
    Unavailable { message: String },
    /// Host ports the instance needs are taken.
    #[error("ports in use: {}", ports.join(", "))]
    PortsBusy { ports: Vec<String> },
    /// `docker compose` failed; `output` is what it printed.
    #[error("{message}")]
    Compose { message: String, output: String },
    /// The Neon CLI isn't there, isn't signed in, or a call failed.
    #[error("{message}")]
    Neon { message: String },
    /// The revision runs on Neon (`needs`) and the instance is bound to no branch.
    #[error("{env} runs on Neon ({needs}), but no branch was chosen")]
    NeedsBranch { env: String, needs: String },
    /// Required secrets the plan declares are set nowhere (no variable, not in the process
    /// environment), so the stack wouldn't start.
    #[error("required secrets are not set: {}", names.join(", "))]
    MissingSecrets { names: Vec<String> },
    /// The revision runs on the Kubernetes target and the instance is bound to no kube
    /// context.
    #[error("{env} runs on Kubernetes, but no kube context was chosen")]
    NeedsKubeContext { env: String },
    /// What a start on a kube context needs isn't there: the doctor's `kubectl`, `helm` or
    /// `kind`, or the context itself.
    #[error("can't run on Kubernetes: {}", problems.join("; "))]
    Toolchain { problems: Vec<String> },
    /// A kube binding doesn't fit the revision.
    #[error("{message}")]
    Kubernetes { message: String },
    /// The Databricks CLI isn't there, or a call failed.
    #[error("{message}")]
    Databricks { message: String },
    #[error("{message}")]
    Other { message: String },
}

impl From<InstanceError> for RunError {
    fn from(e: InstanceError) -> Self {
        match e {
            InstanceError::Engine(engine) => engine_error(engine),
            InstanceError::PortsBusy(busy) => RunError::PortsBusy {
                ports: busy
                    .iter()
                    .map(|b| format!("{} ({})", b.port, b.owner))
                    .collect(),
            },
            InstanceError::MissingSecrets(names) => RunError::MissingSecrets { names },
            other => RunError::Other {
                message: other.to_string(),
            },
        }
    }
}

impl From<olai_stack_runtime::neon::NeonError> for RunError {
    fn from(e: olai_stack_runtime::neon::NeonError) -> Self {
        RunError::Neon {
            message: e.to_string(),
        }
    }
}

impl From<neon::Error> for RunError {
    fn from(e: neon::Error) -> Self {
        match e {
            neon::Error::State(e) => e.into(),
            e => RunError::Neon {
                message: e.to_string(),
            },
        }
    }
}

impl From<crate::databricks::Error> for RunError {
    fn from(e: crate::databricks::Error) -> Self {
        RunError::Databricks { message: e.message }
    }
}

impl From<olai_stack_state::Error> for RunError {
    fn from(e: olai_stack_state::Error) -> Self {
        RunError::Other {
            message: e.to_string(),
        }
    }
}

fn engine_error(e: olai_stack_runtime::Error) -> RunError {
    if e.is_unavailable() {
        return RunError::Unavailable {
            message: e.to_string(),
        };
    }
    match e {
        olai_stack_runtime::Error::Failed {
            command, stderr, ..
        } => RunError::Compose {
            message: format!("`{command}` failed"),
            output: stderr,
        },
        other => RunError::Other {
            message: other.to_string(),
        },
    }
}

type Result<T> = std::result::Result<T, RunError>;

fn action_word(action: &EventAction) -> String {
    match action {
        EventAction::Create => "create".into(),
        EventAction::Start => "start".into(),
        EventAction::Stop => "stop".into(),
        EventAction::Kill => "kill".into(),
        EventAction::Die { .. } => "die".into(),
        EventAction::Destroy => "destroy".into(),
        EventAction::Health(h) => format!("health:{}", health_word(h)),
        EventAction::Other(other) => other.clone(),
    }
}

fn health_word(health: &Health) -> &'static str {
    match health {
        Health::None => "none",
        Health::Starting => "starting",
        Health::Healthy => "healthy",
        Health::Unhealthy => "unhealthy",
    }
}

fn state_word(state: &State) -> String {
    match state {
        State::Created => "created".into(),
        State::Running => "running".into(),
        State::Paused => "paused".into(),
        State::Restarting => "restarting".into(),
        State::Removing => "removing".into(),
        State::Exited => "exited".into(),
        State::Dead => "dead".into(),
        State::Other(s) => s.clone(),
    }
}

fn service_row(s: &ServiceStatus) -> ServiceRow {
    ServiceRow {
        service: s.service.clone(),
        module: None,
        state: state_word(&s.state),
        health: health_word(&s.health).into(),
        status: s.status.clone(),
        exit_code: s.exit_code,
        ports: s
            .published
            .iter()
            .filter(|p| p.host_port != 0)
            .map(|p| format!("{}→{}", p.host_port, p.container_port))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect(),
        ready: s.is_ready(),
    }
}

fn env_id(id: &str) -> EnvironmentId {
    EnvironmentId(id.to_owned())
}

fn instance_id(id: &str) -> InstanceId {
    InstanceId(id.to_owned())
}

/// The instance runner (see the [module docs](self)).
impl Host {
    /// The host's instances, as olai-stack-runtime runs them: their trees
    /// ([`Instances::dir`]) and placements, for a front end's own views of them.
    pub fn instances(&self) -> &Instances<HostEngine> {
        &self.instances
    }

    /// The host, keeping the secrets it mints and the keyrings it makes in `sink`, and
    /// resolving instances' secrets with `providers`, which must read what `sink` writes.
    /// Without a sink, a revision that declares a minted secret or seals under a key doesn't
    /// start.
    pub fn with_secrets(mut self, sink: Arc<dyn SecretSink>, providers: SecretProviders) -> Self {
        self.run.secrets = Some(sink);
        self.run.providers = providers;
        self.rebuild();
        self
    }

    /// The host, naming modules and functions with the [`ModuleKeys`] `keys` makes per
    /// revision ([`ModuleIds`] without).
    pub fn with_keys(mut self, keys: KeysFactory) -> Self {
        self.run.keys = keys;
        self
    }

    /// The host, refusing to start a revision `check` refuses, before it stops or starts
    /// anything.
    pub fn with_start_check(mut self, check: StartCheck) -> Self {
        self.run.start_check = Some(check);
        self
    }

    /// The host, waiting at most `timeout` for a start's services to be healthy (Compose's
    /// default without).
    pub fn with_start_timeout(mut self, timeout: Duration) -> Self {
        self.run.wait_timeout = Some(timeout);
        self.rebuild();
        self
    }

    /// The host, not checking that an instance's host ports are free before it starts (a
    /// fake engine binds none).
    pub fn without_port_probe(mut self) -> Self {
        self.run.port_probe = false;
        self.rebuild();
        self
    }

    /// Build [`Self::instances`] from the host's configuration.
    pub(crate) fn rebuild(&mut self) {
        self.instances = build_instances(
            &self.store,
            &self.engine,
            &self.run,
            self.neon.as_ref(),
            #[cfg(feature = "token-endpoint")]
            &self.endpoints,
        );
    }

    /// For a revision on the Kubernetes target: the kube context the instance runs on (`bind`,
    /// recorded for later starts, else the one an earlier start recorded), once the doctor's
    /// tools and the context check out. Refuses a binding for any other revision.
    async fn bind_kube(
        &self,
        env: &olai_stack_state::Environment,
        revision: &Revision,
        instance: &Instance,
        bind: Option<&crate::kube::KubeBinding>,
    ) -> Result<Vec<String>> {
        let context = &revision.manifest().context;
        if context.target != olai_stack_topology::TargetId::kubernetes() {
            return match bind {
                Some(b) => Err(RunError::Kubernetes {
                    message: format!(
                        "{} r{} runs on `{}`, not on a kube context like `{}`",
                        env.name,
                        revision.number(),
                        context.target,
                        b.context
                    ),
                }),
                None => Ok(Vec::new()),
            };
        }
        let binding = match bind {
            Some(b) => b.clone(),
            None => {
                crate::kube::binding_of(instance).ok_or_else(|| RunError::NeedsKubeContext {
                    env: env.name.clone(),
                })?
            }
        };
        self.check_kube(&binding, context.kubernetes.host_access)
            .await?;
        if bind.is_none() || crate::kube::binding_of(instance).as_ref() == Some(&binding) {
            return Ok(Vec::new());
        }
        let config = serde_json::to_value(&binding).map_err(|e| RunError::Other {
            message: e.to_string(),
        })?;
        let mut sources: Vec<olai_stack_state::SourceBinding> = instance
            .sources
            .iter()
            .filter(|s| s.name != crate::kube::SOURCE)
            .cloned()
            .collect();
        sources.push(olai_stack_state::SourceBinding::new(crate::kube::SOURCE).with_config(config));
        self.store.set_sources(&instance.id, &sources)?;
        let ws = self.store.workspace_by_id(&env.workspace)?;
        let project = instance_project(&ws.name, &env.name, instance.revision);
        Ok(vec![format!(
            "bound to kube context `{}` (namespace `{}`)",
            binding.context,
            binding.namespace_for(&project)
        )])
    }

    /// The gate on a start on a kube context: the doctor's `kubectl` and `helm` (and `kind`
    /// for a kind cluster's context), the context in the kubeconfig, and, for a plan that
    /// reaches the host, a cluster that maps it in (kind).
    async fn check_kube(
        &self,
        binding: &crate::kube::KubeBinding,
        host_access: bool,
    ) -> Result<()> {
        let mut problems =
            crate::toolchain::kubernetes_tools(self.system.as_ref()).problems(binding.is_kind());
        if host_access && !binding.is_kind() {
            problems.push(format!(
                "the plan reaches the host (`[context.kubernetes] host_access`), which only a \
                 kind cluster maps in, and `{}` isn't a kind context",
                binding.context
            ));
        }
        #[cfg(not(feature = "kubernetes"))]
        {
            let _ = binding;
            problems.push("this build runs no Kubernetes engine (feature `kubernetes`)".into());
        }
        #[cfg(feature = "kubernetes")]
        if problems.is_empty()
            && let Some(cli) = &self.run.kube_cli
        {
            let args: Vec<String> = ["config", "get-contexts", "-o", "name"]
                .map(str::to_owned)
                .to_vec();
            match cli.run(crate::kube::KubeTool::Kubectl, &args, None).await {
                Ok(out) if out.success => {
                    if !out.stdout.lines().any(|l| l.trim() == binding.context) {
                        problems.push(format!(
                            "kube context `{}` isn't in the kubeconfig (`kubectl config get-contexts`)",
                            binding.context
                        ));
                    }
                }
                Ok(out) => problems.push(format!(
                    "`kubectl config get-contexts` failed: {}",
                    out.stderr.trim()
                )),
                Err(e) => problems.push(format!("`kubectl` didn't run: {e}")),
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(RunError::Toolchain { problems })
        }
    }

    fn neon_binding(&self) -> Result<&Arc<neon::NeonEnvironments>> {
        self.neon.as_ref().ok_or_else(|| RunError::Neon {
            message: "the Neon CLI isn't available (see the doctor)".into(),
        })
    }

    /// The [`ModuleKeys`] of a revision planned with `catalog`, needing `req` of a branch.
    pub fn keys(&self, catalog: &Catalog, req: &NeonRequirements) -> Box<dyn ModuleKeys> {
        (self.run.keys)(catalog, req)
    }

    /// What revision `revision` of `env` needs of a Neon branch, from its plan, and the keys
    /// the views address its services by.
    fn requirements(
        &self,
        env: &EnvironmentId,
        revision: u32,
    ) -> Result<(NeonRequirements, Box<dyn ModuleKeys>)> {
        let (plan, catalog) = self.revision_plan(&env.0, revision)?;
        let req = plan.neon_requirements();
        let keys = self.keys(&catalog, &req);
        Ok((req, keys))
    }

    /// Revision `revision` of environment `env_id`, planned without a placement or secrets,
    /// and the catalog it plans with ([`revision_catalog`]).
    pub fn revision_plan(&self, env_id: &str, revision: u32) -> Result<(Plan, Catalog)> {
        let revision = self.store.revision(&env_id_of(env_id), revision)?;
        let catalog = revision_catalog(&revision);
        let plan = revision
            .plan(&catalog)
            .map_err(|e| revision_plan_error(&revision, &catalog, e))?;
        Ok((plan, catalog))
    }

    /// Mint the secrets revision `revision` of `env` declares as minted and the environment
    /// has none of, then give each key the revision seals under a keyring
    /// ([`secrets::ensure_keyrings`]). `before` are the environment's instances from before
    /// this start: whether one ran a revision that seals under a key decides whether a key
    /// with nothing to import from may get a new keyring.
    ///
    /// An environment whose MLflow ran under the passphrase trestle's template hard-coded
    /// before it declared one keeps that passphrase, so the keys MLflow stored still decrypt.
    fn ensure_secrets(
        &self,
        env: &EnvironmentId,
        revision: u32,
        before: &[Instance],
    ) -> Result<Vec<String>> {
        let (plan, _) = self.revision_plan(&env.0, revision)?;
        let wanted = secrets::minted(&plan);
        let keys = secrets::sealing_keys(&plan);
        if wanted.is_empty() && keys.is_empty() {
            return Ok(Vec::new());
        }
        let sink = self.run.secrets.as_deref().ok_or_else(|| RunError::Other {
            message: format!(
                "{} must be minted and there is no keychain to keep it in",
                wanted
                    .iter()
                    .map(|s| s.name.as_str())
                    .chain(keys.iter().map(|k| k.var.as_str()))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        })?;
        let mlflow_ran = wanted
            .iter()
            .any(|s| s.name == secrets::MLFLOW_PASSPHRASE_VAR)
            && self.mlflow_ran_under_legacy(env)?;
        let environment = self.store.environment(env)?;
        let workspace = self.store.workspace_by_id(&environment.workspace)?;
        let mut notes: Vec<String> =
            secrets::ensure_minted(&self.store, env, sink, &wanted, |name| {
                if mlflow_ran && name == secrets::MLFLOW_PASSPHRASE_VAR {
                    secrets::Seed::Legacy(secrets::LEGACY_MLFLOW_PASSPHRASE)
                } else {
                    secrets::Seed::Random
                }
            })?
            .into_iter()
            .map(|name| format!("minted {name} for {}/{}", workspace.name, environment.name))
            .collect();
        // Only an instance that ran (it has a slot) can have sealed anything.
        let sealed_before = |key: &secrets::SealingKey| {
            before.iter().filter(|i| i.slot.is_some()).any(|instance| {
                // A revision this trestle can't plan any more may have sealed under it.
                self.revision_plan(&env.0, instance.revision)
                    .map(|(plan, _)| secrets::sealing_keys(&plan).contains(key))
                    .unwrap_or(true)
            })
        };
        notes.extend(secrets::ensure_keyrings(
            &self.store,
            env,
            sink,
            &self.run.providers,
            &keys,
            self.store.attachment_id().is_some(),
            sealed_before,
        )?);
        Ok(notes)
    }

    /// Whether an earlier start ran MLflow for `env` under the legacy passphrase: the tree an
    /// older trestle rendered for one of its instances still sets the variable in MLflow's
    /// env file. This trestle passes the variable by name and renders no such line, so a
    /// start renders the file again without it: once rotated, the passphrase stays rotated.
    fn mlflow_ran_under_legacy(&self, env: &EnvironmentId) -> Result<bool> {
        let line = format!("{}=", secrets::MLFLOW_PASSPHRASE_VAR);
        for instance in self.store.instances_of(env)? {
            let file = self
                .instances
                .dir(&instance.id)
                .join(secrets::LEGACY_MLFLOW_ENV_FILE);
            if std::fs::read_to_string(file)
                .is_ok_and(|text| text.lines().any(|l| l.starts_with(&line)))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The secrets the head revision of `env_id` declares that nothing sets yet (no variable
    /// in the workspace, the environment, the revision, this machine's local vars or the
    /// head's instance's overrides, not in this process's environment), as a start would find
    /// them: `required` ones fail it ([`RunError::MissingSecrets`]), `optional` ones only
    /// leave a feature out. Minted ones and keyrings aren't listed: a start makes them. Nor
    /// are those an instance takes from a source (the token endpoint's URL, a Neon branch's
    /// gateway).
    pub fn missing_secrets(&self, env_id: &str) -> Result<SecretNeeds> {
        let env = self.store.environment(&env_id_of(env_id))?;
        let Some(head) = env.head else {
            return Ok(SecretNeeds::default());
        };
        let (plan, _) = self.revision_plan(env_id, head)?;
        let set = self.setter(&env)?;
        let keyrings: Vec<String> = secrets::sealing_keys(&plan)
            .into_iter()
            .map(|k| k.var)
            .collect();
        let mut needs = SecretNeeds::default();
        for secret in plan.declared_secrets() {
            if secret.minted
                || FROM_SOURCES.contains(&secret.name.as_str())
                || keyrings.contains(&secret.name)
                || set(&secret.name)
            {
                continue;
            }
            let need = SecretNeed {
                name: secret.name,
                help: secret.help,
            };
            if secret.required {
                needs.required.push(need);
            } else {
                needs.optional.push(need);
            }
        }
        Ok(needs)
    }

    /// Whether something sets the variable a start of the environment's head would read: the
    /// workspace, the environment, the head revision, this machine's local vars, the head's
    /// instance's overrides, or this process's environment.
    pub(crate) fn is_set(&self, env_id: &str, name: &str) -> Result<bool> {
        let env = self.store.environment(&env_id_of(env_id))?;
        Ok(self.setter(&env)?(name))
    }

    /// [`is_set`](Self::is_set) for `env`, its sets read once.
    fn setter(&self, env: &olai_stack_state::Environment) -> Result<impl Fn(&str) -> bool + use<>> {
        let workspace = self.store.workspace_by_id(&env.workspace)?;
        let mut sets = vec![
            workspace.vars,
            env.vars.clone(),
            self.store.local_vars(&env.id)?,
        ];
        if let Some(head) = env.head {
            sets.push(self.store.revision(&env.id, head)?.vars().clone());
            // A start of the head reuses its instance.
            sets.extend(
                self.store
                    .instances_of(&env.id)?
                    .into_iter()
                    .filter(|i| i.revision == head)
                    .map(|i| i.overrides),
            );
        }
        Ok(move |name: &str| {
            sets.iter().any(|vars| vars.get(name).is_some())
                || std::env::var_os(name).is_some_and(|v| !v.is_empty())
        })
    }

    /// The keys the views address the services of revision `revision` of `env` by. Without
    /// a plan, functions keep their slugs.
    fn service_keys(&self, env: &EnvironmentId, revision: u32) -> Result<Box<dyn ModuleKeys>> {
        match self.requirements(env, revision) {
            Ok((_, keys)) => Ok(keys),
            Err(RunError::Other { .. }) => {
                let revision = self.store.revision(env, revision)?;
                Ok(self.keys(&revision_catalog(&revision), &NeonRequirements::default()))
            }
            Err(e) => Err(e),
        }
    }

    /// What the environment's head revision needs of a Neon branch: what a start asks for.
    /// Nothing without a revision.
    pub fn neon_needs(&self, env_id: &str) -> Result<NeonNeeds> {
        let env = self.store.environment(&env_id_of(env_id))?;
        match env.head {
            Some(head) => {
                let (req, keys) = self.requirements(&env.id, head)?;
                Ok(NeonNeeds::of(&req, keys.as_ref()))
            }
            None => Ok(NeonNeeds::default()),
        }
    }

    /// The URLs of the functions the instance's branch runs for it, by the key the views
    /// address them by (none when it isn't bound to one).
    pub async fn function_roots(&self, instance_id: &str) -> Result<Vec<neon::FunctionRoot>> {
        let instance = self.store.instance(&self::instance_id(instance_id))?;
        let Some(binding) = neon::binding_of(&instance) else {
            return Ok(Vec::new());
        };
        let keys = self.service_keys(&instance.environment, instance.revision)?;
        Ok(self
            .neon_binding()?
            .function_roots(&binding, keys.as_ref())
            .await?)
    }

    /// Before branch `branch_id` goes: unbind the workspace's stopped instances on it.
    /// Refused while one of them runs.
    pub async fn release_branch(&self, workspace_id: &str, branch_id: &str) -> Result<()> {
        let ws = WorkspaceId(workspace_id.to_owned());
        let mut bound = Vec::new();
        for env in self.store.environments(&ws)? {
            for instance in self.store.instances_of(&env.id)? {
                if neon::binding_of(&instance).is_some_and(|b| b.branch == branch_id) {
                    if instance.desired == Desired::Running {
                        return Err(RunError::Neon {
                            message: format!(
                                "{} #{} runs on the branch: stop it first",
                                env.name, instance.revision
                            ),
                        });
                    }
                    bound.push(instance);
                }
            }
        }
        for instance in bound {
            self.neon_binding()?.unbind_instance(&instance).await?;
        }
        Ok(())
    }

    /// The branch the environment's instances are bound to: its head revision's instance's,
    /// else any of its instances'.
    pub fn branch_binding(&self, env_id: &str) -> Result<Option<NeonBinding>> {
        let env = self.store.environment(&env_id_of(env_id))?;
        let mut instances = self.store.instances_of(&env.id)?;
        instances.sort_by_key(|i| Some(i.revision) != env.head);
        Ok(instances.iter().find_map(neon::binding_of))
    }

    /// Undo the instance's branch binding (its credentials revoked).
    pub async fn unbind(&self, instance_id: &str) -> Result<()> {
        let instance = self.store.instance(&self::instance_id(instance_id))?;
        if neon::binding_of(&instance).is_none() {
            return Ok(());
        }
        Ok(self.neon_binding()?.unbind_instance(&instance).await?)
    }

    /// The instance's effective environment, as it launches (or launched) with it: the
    /// runtime's [`Instances::effective_env`], the one resolver a start launches through too,
    /// so the view and the launch can't differ. It asks the instance's sources as a launch
    /// does (a Neon branch's connection over the Neon CLI, say). Show it
    /// [masked](olai_stack_runtime::EffectiveEnv::masked).
    pub async fn effective_env(
        &self,
        instance_id: &str,
    ) -> Result<olai_stack_runtime::EffectiveEnv> {
        Ok(self
            .instances
            .effective_env(&self::instance_id(instance_id))
            .await?)
    }

    /// Start a revision of the environment (the head, unless `opts` names one): reuse its
    /// instance (the one wanted running, else any), or create one, then lease a slot, render
    /// and `up` it, waiting for health. A failed `up` leaves it wanted running: what came up
    /// stays to look at, and [`stop`](Self::stop) cleans up.
    ///
    /// Before anything starts, the [`StartCheck`] may refuse the revision, and the secrets it
    /// mints and the keyrings it seals under are made ([`secrets`]).
    ///
    /// Side by side is the default: other instances keep running. With
    /// [`one_at_a_time`](StartOptions::one_at_a_time), the workspace's other instances are
    /// stopped first (data volumes kept).
    ///
    /// With [`bind`](StartOptions::bind), the instance is bound to that Neon branch first; it
    /// stays bound for later starts. A revision that runs on Neon (function-hosted modules,
    /// the branch's Postgres or storage) refuses to start unbound
    /// ([`RunError::NeedsBranch`]).
    pub async fn start(&self, env_id: &str, opts: StartOptions<'_>) -> Result<Started> {
        let env = self.store.environment(&env_id_of(env_id))?;
        let number = match opts.revision.or(env.head) {
            Some(n) => n,
            None => {
                return Err(RunError::NoRevision {
                    env: env.name.clone(),
                });
            }
        };
        let revision = self.store.revision(&env.id, number)?;
        if let Some(check) = &self.run.start_check {
            check(&revision).map_err(|message| RunError::Other { message })?;
        }
        let before = self.store.instances_of(&env.id)?;
        let mut notes = self.ensure_secrets(&env.id, number, &before)?;
        let existing = before
            .iter()
            .filter(|i| i.revision == number)
            .min_by_key(|i| i.desired != Desired::Running)
            .cloned();
        let instance = match existing {
            Some(instance) => instance,
            None => self.store.create_instance(&env.id, number)?,
        };
        let (req, keys) = self.requirements(&env.id, number)?;
        match opts.bind {
            Some(to) => {
                let ws = self.store.workspace_by_id(&env.workspace)?;
                let binding = self
                    .neon_binding()?
                    .bind_branch(&ws, &env, &instance, number, to.project, to.branch, &req)
                    .await?;
                notes.push(format!(
                    "bound to Neon branch `{}` ({})",
                    binding.branch_name, binding.branch
                ));
            }
            None => match neon::binding_of(&instance) {
                None if !req.is_empty() => {
                    return Err(RunError::NeedsBranch {
                        env: env.name.clone(),
                        needs: NeonNeeds::of(&req, keys.as_ref()).describe(),
                    });
                }
                None => {}
                // Bound by an earlier start: it may lack the gateway credential the plan
                // calls for.
                Some(binding) if req.ai_gateway && binding.ai_gateway_credential.is_none() => {
                    let ws = self.store.workspace_by_id(&env.workspace)?;
                    self.neon_binding()?
                        .ensure_ai_gateway(&ws, &env, &instance, number, binding, &req)
                        .await?;
                }
                Some(_) => {}
            },
        }
        notes.extend(
            self.bind_kube(&env, &revision, &instance, opts.kube)
                .await?,
        );
        if opts.one_at_a_time {
            for other in self.live_instances(&env.workspace).await? {
                if other != instance.id {
                    self.stop_instance(&other.0).await?;
                }
            }
        }
        // Binding recorded a source: read the instance again.
        let instance = self.store.instance(&instance.id)?;
        #[cfg(feature = "token-endpoint")]
        self.bind_profile(&env, &instance)?;
        self.instances.start(&instance.id).await?;
        let status = self
            .instance_status(&self.store.instance(&instance.id)?, true)
            .await?;
        Ok(Started { status, notes })
    }

    /// Hand a rotated credential to the environment's running instances: recreate each one's
    /// `secret-server` alone (`up --no-deps --force-recreate`). The egress gateway's SDS
    /// stream reconnects and swaps the new value in; nothing else restarts. Returns the
    /// instances it recreated it in.
    pub async fn recreate_secret_server(&self, env_id: &str) -> Result<Vec<String>> {
        let env = self.store.environment(&env_id_of(env_id))?;
        let projects = self.running_projects().await?;
        let ws = self.store.workspace_by_id(&env.workspace)?;
        let mut recreated = Vec::new();
        for instance in self.store.instances_of(&env.id)? {
            let project = instance_project(&ws.name, &env.name, instance.revision);
            if !projects.contains(&project) {
                continue;
            }
            self.instances
                .recreate_service(
                    &instance.id,
                    olai_stack_topology::plan::egress::SECRET_SERVER_SERVICE,
                )
                .await?;
            recreated.push(instance.id.0);
        }
        Ok(recreated)
    }

    /// Stop the environment's instances that are wanted running or still have containers
    /// (`compose down`, data volumes kept), then drop the workspace's mesh network if no other
    /// instance uses it.
    pub async fn stop(&self, env_id: &str) -> Result<()> {
        let env = self.store.environment(&env_id_of(env_id))?;
        let ids: Vec<String> = self
            .store
            .instances_of(&env.id)?
            .into_iter()
            .map(|i| i.id.0)
            .collect();
        self.down(&ids, false, false).await.map(drop)
    }

    /// Stop one instance (data volumes kept), then drop the workspace's mesh network if no
    /// other instance uses it.
    pub async fn stop_instance(&self, instance_id: &str) -> Result<()> {
        let instance = self.store.instance(&self::instance_id(instance_id))?;
        let env = self.store.environment(&instance.environment)?;
        self.instances.stop(&instance.id, false).await?;
        self.drop_endpoint(&instance.id).await?;
        self.drop_idle_mesh(&env.workspace).await.map(drop)
    }

    /// Take `instance_ids` down: each that is wanted running or still has containers is
    /// stopped (with its named volumes when `volumes`), or, with `remove`, removed with its
    /// tree, its row and its Neon binding's credentials, releasing its slot. Then each
    /// workspace's mesh network goes if no instance of it is left.
    pub async fn down(
        &self,
        instance_ids: &[String],
        volumes: bool,
        remove: bool,
    ) -> Result<DownReport> {
        let all = self.store_projects().await?;
        let mut report = DownReport::default();
        let mut workspaces = BTreeSet::new();
        for id in instance_ids {
            let instance = self.store.instance(&self::instance_id(id))?;
            let env = self.store.environment(&instance.environment)?;
            let ws = self.store.workspace_by_id(&env.workspace)?;
            let project = instance_project(&ws.name, &env.name, instance.revision);
            workspaces.insert(env.workspace.clone());
            let known = all.iter().any(|p| p.name == project);
            if remove {
                self.instances.remove(&instance.id, volumes).await?;
                #[cfg(feature = "token-endpoint")]
                self.endpoints.remove(&instance.id.0).await;
                // A removed instance's credentials go too.
                if let Some(binding) = neon::binding_of(&instance) {
                    self.neon_binding()?.release(&binding).await?;
                }
                report.removed.push(project);
            } else if known || instance.desired == Desired::Running {
                self.instances.stop(&instance.id, volumes).await?;
                self.drop_endpoint(&instance.id).await?;
                report.stopped.push(project);
            }
        }
        for ws in workspaces {
            report.networks.extend(self.drop_idle_mesh(&ws).await?);
        }
        Ok(report)
    }

    /// Bind `instance` to its environment's Databricks profile (the literal variables
    /// [`PROFILE_VAR`](crate::databricks::PROFILE_VAR) and
    /// [`HOST_VAR`](crate::databricks::HOST_VAR)) when the environment names one; otherwise
    /// drop such a binding. The binding holds the profile and its host; the endpoint's URL is
    /// made at launch and never stored.
    #[cfg(feature = "token-endpoint")]
    fn bind_profile(&self, env: &olai_stack_state::Environment, instance: &Instance) -> Result<()> {
        use crate::token_endpoint::{ProfileBinding, SOURCE};
        use olai_stack_state::{SourceBinding, VarValue};
        let workspace = self.store.workspace_by_id(&env.workspace)?;
        let literal = |name: &str| {
            [&env.vars, &workspace.vars]
                .into_iter()
                .find_map(|vars| match vars.get(name) {
                    Some(VarValue::Literal(v)) if !v.trim().is_empty() => Some(v.trim().to_owned()),
                    _ => None,
                })
        };
        let binding = match (
            literal(crate::databricks::PROFILE_VAR),
            literal(crate::databricks::HOST_VAR),
        ) {
            (Some(profile), Some(host)) => Some(ProfileBinding { profile, host }),
            _ => None,
        };
        let mut sources: Vec<SourceBinding> = instance
            .sources
            .iter()
            .filter(|b| b.name != SOURCE)
            .cloned()
            .collect();
        if let Some(binding) = binding {
            sources.push(
                SourceBinding::new(SOURCE)
                    .with_config(serde_json::to_value(binding).expect("a binding serializes")),
            );
        }
        if sources != instance.sources {
            self.store.set_sources(&instance.id, &sources)?;
        }
        Ok(())
    }

    /// Drop a stopped instance's token endpoint and its binding, so its URL stops answering
    /// and a front end that serves none still starts it.
    #[allow(clippy::unused_async)]
    async fn drop_endpoint(&self, id: &InstanceId) -> Result<()> {
        #[cfg(feature = "token-endpoint")]
        {
            use crate::token_endpoint::SOURCE;
            self.endpoints.remove(&id.0).await;
            let instance = self.store.instance(id)?;
            if instance.sources.iter().any(|b| b.name == SOURCE) {
                let sources: Vec<olai_stack_state::SourceBinding> = instance
                    .sources
                    .into_iter()
                    .filter(|b| b.name != SOURCE)
                    .collect();
                self.store.set_sources(id, &sources)?;
            }
        }
        #[cfg(not(feature = "token-endpoint"))]
        let _ = id;
        Ok(())
    }

    /// Drop the token endpoints of instances that no longer run (stopped by another front
    /// end, or their containers gone).
    #[cfg(feature = "token-endpoint")]
    #[cfg_attr(docsrs, doc(cfg(feature = "token-endpoint")))]
    pub async fn prune_endpoints(&self) -> Result<()> {
        for id in self.endpoints.instances() {
            let running = match self.is_running(&id).await {
                Ok(running) => running,
                // Deleted from the store.
                Err(RunError::Other { .. }) => false,
                Err(e) => return Err(e),
            };
            if !running {
                self.endpoints.remove(&id).await;
            }
        }
        Ok(())
    }

    /// The workspace's instances that are wanted running or still have containers.
    async fn live_instances(&self, workspace: &WorkspaceId) -> Result<Vec<InstanceId>> {
        let ws = self.store.workspace_by_id(workspace)?;
        let projects = self.running_projects().await?;
        let mut live = Vec::new();
        for env in self.store.environments(workspace)? {
            for instance in self.store.instances_of(&env.id)? {
                let project = instance_project(&ws.name, &env.name, instance.revision);
                if instance.desired == Desired::Running || projects.contains(&project) {
                    live.push(instance.id);
                }
            }
        }
        Ok(live)
    }

    /// Remove the workspace's mesh network if no instance of it has containers; its name if
    /// it did.
    async fn drop_idle_mesh(&self, workspace: &WorkspaceId) -> Result<Option<String>> {
        let ws = self.store.workspace_by_id(workspace)?;
        if !ws.mesh {
            return Ok(None);
        }
        let members = self.workspace_projects(&ws.id)?;
        let network = format!("trestle-{}-mesh", ws.name);
        let removed = remove_mesh_if_idle(self.instances.engine(), &network, &members)
            .await
            .map_err(engine_error)?;
        Ok(removed.then_some(network))
    }

    /// Every instance's container changes from now on, from the engine's events (any
    /// process's instances), health changes included. Ends when the event stream fails (the
    /// daemon went away): call it again to resume.
    pub async fn changes(&self) -> Result<impl Stream<Item = InstanceChange> + Send + 'static> {
        let events = self
            .instances
            .engine()
            .events(&EventFilter::All)
            .await
            .map_err(engine_error)?;
        Ok(events
            .take_while(|e| futures::future::ready(e.is_ok()))
            .filter_map(|e| {
                let change = e.ok().and_then(|e| {
                    let (workspace, _, _) = parse_instance_project(&e.project)?;
                    Some(InstanceChange {
                        workspace: workspace.to_owned(),
                        action: action_word(&e.action),
                        service: e.service,
                        project: e.project,
                    })
                });
                futures::future::ready(change)
            }))
    }

    /// Match what the engine runs against the store, as at a front end's launch: a running
    /// instance is recorded as wanted running (adopted), one wanted running whose project is
    /// gone as stopped (stale). Instance projects the store doesn't know are reported, not
    /// removed.
    pub async fn reconcile(&self) -> Result<ReconcileReport> {
        let found = self
            .instances
            .reconcile(ReconcileOptions {
                remove_orphans: false,
            })
            .await?;
        let label = |id: &InstanceId| -> Result<InstanceLabel> {
            let instance = self.store.instance(id)?;
            let env = self.store.environment(&instance.environment)?;
            let ws = self.store.workspace_by_id(&env.workspace)?;
            Ok(InstanceLabel {
                id: id.0.clone(),
                label: format!("{}/{} #{}", ws.name, env.name, instance.revision),
            })
        };
        Ok(ReconcileReport {
            adopted: found.adopted.iter().map(label).collect::<Result<_>>()?,
            stale: found.stale.iter().map(label).collect::<Result<_>>()?,
            orphans: found.orphans,
        })
    }

    /// The instance's logs (`docker compose logs`): the last `tail` lines of each service
    /// (every line without it), of `services` (all without), then, with `follow`, what they
    /// log from now on. Ends when the containers do (or the stream fails), or when dropped.
    pub async fn logs(
        &self,
        instance_id: &str,
        opts: LogOptions,
    ) -> Result<impl Stream<Item = std::result::Result<LogEntry, String>> + Send + 'static> {
        let instance = self.store.instance(&self::instance_id(instance_id))?;
        // Asking for a placement leases a slot: an instance without one never ran.
        if instance.slot.is_none() {
            return Err(RunError::Other {
                message: "the instance hasn't been started, so it has no logs".into(),
            });
        }
        let project = self.instances.placement(&instance.id)?.project_name;
        let lines = self
            .instances
            .engine()
            .logs(&project, &opts)
            .await
            .map_err(engine_error)?;
        Ok(lines.map(|line| line.map(LogEntry::from).map_err(|e| e.to_string())))
    }

    /// Each service of the instance and its health, stopped containers included (empty when
    /// it has none).
    pub async fn health(&self, instance_id: &str) -> Result<BTreeMap<String, Health>> {
        Ok(self
            .instances
            .health(&self::instance_id(instance_id))
            .await?)
    }

    /// The id of the environment's workspace.
    pub fn workspace_of(&self, env_id: &str) -> Result<String> {
        Ok(self.store.environment(&env_id_of(env_id))?.workspace.0)
    }

    /// Whether the instance's project runs.
    pub async fn is_running(&self, instance_id: &str) -> Result<bool> {
        let instance = self.store.instance(&self::instance_id(instance_id))?;
        let project = self.project_of(&instance)?;
        Ok(self.running_projects().await?.contains(&project))
    }

    /// The compose project `instance` runs as (computed, so no slot is leased for it).
    pub fn project_of(&self, instance: &Instance) -> Result<String> {
        let env = self.store.environment(&instance.environment)?;
        let ws = self.store.workspace_by_id(&env.workspace)?;
        Ok(instance_project(&ws.name, &env.name, instance.revision))
    }

    /// `instances` as `trestle ps` lists them, from one `compose ls` (nothing runs when the
    /// engine isn't there), sorted by workspace, environment, revision and id.
    pub async fn summaries(&self, instances: Vec<Instance>) -> Result<Vec<InstanceSummary>> {
        let projects = self.store_projects().await?;
        let mut rows = Vec::new();
        for i in instances {
            let env = self.store.environment(&i.environment)?;
            let ws = self.store.workspace_by_id(&env.workspace)?;
            let project = instance_project(&ws.name, &env.name, i.revision);
            let containers = projects
                .iter()
                .find(|p| p.name == project)
                .map(|p| p.states.clone())
                .unwrap_or_default();
            rows.push(InstanceSummary {
                neon_branch: neon::binding_of(&i).map(|b| b.branch_name),
                kube_context: crate::kube::binding_of(&i).map(|b| b.context),
                workspace: ws.name,
                environment: env.name,
                revision: i.revision,
                instance: i.id.0,
                project,
                slot: i.slot,
                desired: i.desired,
                containers,
            });
        }
        rows.sort_by(|a, b| {
            (&a.workspace, &a.environment, a.revision, &a.instance).cmp(&(
                &b.workspace,
                &b.environment,
                b.revision,
                &b.instance,
            ))
        });
        Ok(rows)
    }

    /// The workspace's environments, each with its instances and their containers.
    pub async fn workspace(&self, workspace_id: &str) -> Result<WorkspaceRun> {
        let ws = WorkspaceId(workspace_id.to_owned());
        let mut environments = Vec::new();
        let mut engine_problem = None;
        let mut envs = self.store.environments(&ws)?;
        envs.sort_by(|a, b| a.name.cmp(&b.name));
        for env in envs {
            let mut instances = Vec::new();
            for instance in self.store.instances_of(&env.id)? {
                let ask = engine_problem.is_none();
                match self.instance_status(&instance, ask).await {
                    Ok(status) => instances.push(status),
                    Err(RunError::Unavailable { message }) => {
                        engine_problem = Some(message);
                        instances.push(self.instance_status(&instance, false).await?);
                    }
                    Err(e) => return Err(e),
                }
            }
            instances.sort_by_key(|i| std::cmp::Reverse(i.revision));
            environments.push(EnvironmentRun {
                id: env.id.0,
                name: env.name,
                head: env.head,
                instances,
            });
        }
        Ok(WorkspaceRun {
            environments,
            engine_problem,
        })
    }

    /// `instance` with its containers (when `ask_engine`) and its gateway URL.
    async fn instance_status(
        &self,
        instance: &Instance,
        ask_engine: bool,
    ) -> Result<InstanceStatus> {
        let env = self.store.environment(&instance.environment)?;
        let workspace = self.store.workspace_by_id(&env.workspace)?;
        let project = instance_project(&workspace.name, &env.name, instance.revision);
        let mut services: Vec<ServiceRow> = if ask_engine {
            self.engine
                .ps(&project)
                .await
                .map_err(engine_error)?
                .iter()
                .map(service_row)
                .collect()
        } else {
            Vec::new()
        };
        // Only an instance with a slot has its ports: asking for a placement would lease one.
        let (gateway_url, modules) = match instance.slot {
            Some(_) => self.plan_facts(instance, &env.name)?,
            None => (None, BTreeMap::new()),
        };
        for row in &mut services {
            row.module = modules.get(&row.service).cloned();
        }
        let keys = self.service_keys(&instance.environment, instance.revision)?;
        Ok(InstanceStatus {
            id: instance.id.0.clone(),
            revision: instance.revision,
            desired: match instance.desired {
                Desired::Running => "running",
                Desired::Stopped => "stopped",
            }
            .into(),
            slot: instance.slot,
            project,
            gateway_url,
            services,
            branch: neon::bound_branch(instance, keys.as_ref()),
            models_problem: self.models_problem(instance),
        })
    }

    /// Why `instance`'s models don't work: its profile can't mint tokens, or it is bound to a
    /// profile and runs with no endpoint (started by a session of the front end that has
    /// ended: its containers have a URL that no longer answers).
    #[cfg(feature = "token-endpoint")]
    fn models_problem(&self, instance: &Instance) -> Option<String> {
        use crate::token_endpoint::{ProfileBinding, SOURCE};
        let binding = instance.sources.iter().find(|b| b.name == SOURCE)?;
        if let Some(problem) = self.endpoints.problem(&instance.id.0) {
            return Some(problem);
        }
        if instance.desired == Desired::Running && !self.endpoints.serves(&instance.id.0) {
            let profile = serde_json::from_value::<ProfileBinding>(binding.config.clone())
                .map(|b| b.profile)
                .unwrap_or_default();
            return Some(format!(
                "restart the environment: its Databricks tokens (profile {profile}) came from a session that has ended"
            ));
        }
        None
    }

    #[cfg(not(feature = "token-endpoint"))]
    fn models_problem(&self, _instance: &Instance) -> Option<String> {
        None
    }

    /// The instance's revision, planned at its placement (without secrets, which neither the
    /// gateway URL nor a service's root depend on), as a manifest whose context carries that
    /// placement, and the catalog it plans with. A front end's service directory reads where
    /// each module is reached from it.
    pub fn placed_manifest(&self, instance_id: &str) -> Result<(EnvManifest, Catalog)> {
        let instance = self.store.instance(&self::instance_id(instance_id))?;
        let env = self.store.environment(&instance.environment)?;
        self.placed(&instance, &env.name)
    }

    fn placed(&self, instance: &Instance, env_name: &str) -> Result<(EnvManifest, Catalog)> {
        let revision = self
            .store
            .revision(&instance.environment, instance.revision)?;
        let placement = self.instances.placement(&instance.id)?;
        let mut manifest: EnvManifest = revision.manifest().clone();
        // With the release manifest the revision plans from.
        manifest.context = revision.plan_ctx();
        manifest.context.env_name = env_name.to_owned();
        placement.apply(&mut manifest.context);
        Ok((manifest, revision_catalog(&revision)))
    }

    /// From the instance's plan at its placement: the gateway's URL from the host, and the
    /// key of the module each compose service belongs to ([`ModuleKeys`]), by service name.
    fn plan_facts(
        &self,
        instance: &Instance,
        env_name: &str,
    ) -> Result<(Option<String>, BTreeMap<String, String>)> {
        let (manifest, catalog) = self.placed(instance, env_name)?;
        let plan = match manifest.plan(&catalog) {
            Ok(plan) => plan,
            Err(e) => {
                tracing::warn!(instance = %instance.id.0, "the instance's revision doesn't plan: {e}");
                return Ok((None, BTreeMap::new()));
            }
        };
        let keys = self.keys(&catalog, &plan.neon_requirements());
        let modules = plan
            .services
            .iter()
            .flat_map(|(id, specs)| {
                let key = keys.module(id.as_str());
                specs
                    .iter()
                    .map(move |spec| (spec.name.to_string(), key.clone()))
            })
            .collect();
        Ok((plan.gateway_url(), modules))
    }

    /// The instance, as the current environment.
    pub fn describe(&self, instance_id: &str) -> Result<CurrentEnvironment> {
        let instance = self.store.instance(&self::instance_id(instance_id))?;
        let env = self.store.environment(&instance.environment)?;
        let workspace = self.store.workspace_by_id(&env.workspace)?;
        Ok(CurrentEnvironment::Instance {
            instance_id: instance.id.0,
            workspace_id: workspace.id.0,
            workspace: workspace.name,
            environment_id: env.id.0,
            environment: env.name,
            revision: instance.revision,
        })
    }

    /// The compose projects that run (none without a daemon).
    async fn running_projects(&self) -> Result<BTreeSet<String>> {
        Ok(self
            .store_projects()
            .await?
            .into_iter()
            .filter(|p| p.is_running())
            .map(|p| p.name)
            .collect())
    }

    /// Every compose project the engine knows, stopped ones included (none without a daemon).
    async fn store_projects(&self) -> Result<Vec<ProjectStatus>> {
        match self.instances.engine().ls().await {
            Ok(projects) => Ok(projects),
            // Nothing can be running without a daemon.
            Err(e) if e.is_unavailable() => Ok(Vec::new()),
            Err(e) => Err(engine_error(e)),
        }
    }

    fn workspace_projects(&self, workspace: &WorkspaceId) -> Result<BTreeSet<String>> {
        let ws = self.store.workspace_by_id(workspace)?;
        let mut members = BTreeSet::new();
        for env in self.store.environments(workspace)? {
            for instance in self.store.instances_of(&env.id)? {
                members.insert(instance_project(&ws.name, &env.name, instance.revision));
            }
        }
        Ok(members)
    }
}

fn env_id_of(id: &str) -> EnvironmentId {
    env_id(id)
}

/// The [`Instances`] the host's configuration describes.
pub(crate) fn build_instances(
    store: &Arc<Store>,
    engine: &Arc<dyn ComposeEngine>,
    run: &RunConfig,
    neon: Option<&Arc<neon::NeonEnvironments>>,
    #[cfg(feature = "token-endpoint")] endpoints: &crate::token_endpoint::TokenEndpoints,
) -> Instances<HostEngine> {
    #[allow(unused_mut)]
    let mut engine = HostEngine::new(Arc::clone(engine));
    #[cfg(feature = "kubernetes")]
    if let Some(cli) = &run.kube_cli {
        let store = Arc::clone(store);
        let root = run.home.join(olai_stack_runtime::INSTANCES_DIR);
        engine = engine.with_kube(crate::kube::KubeEngine::new(
            Arc::clone(cli),
            Arc::new(move || kube_targets(&store, &root)),
        ));
    }
    let mut instances = Instances::new(Arc::clone(store), engine, run.home.clone())
        .with_providers(run.providers.clone())
        .with_source(crate::kube::KubeSource);
    if let Some(neon) = neon {
        instances =
            instances.with_source(NeonBranchSource::new(neon.control(), run.providers.clone()));
    }
    #[cfg(feature = "token-endpoint")]
    {
        instances =
            instances.with_source(crate::token_endpoint::ProfileSource::new(endpoints.clone()));
    }
    if let Some(timeout) = run.wait_timeout {
        instances = instances.with_wait_timeout(timeout);
    }
    if !run.port_probe {
        instances = instances.without_port_probe();
    }
    instances
}

/// Every instance bound to a kube context, as the engine runs it: rendered under `root`.
#[cfg(feature = "kubernetes")]
fn kube_targets(store: &Store, root: &Path) -> Vec<crate::kube::KubeTarget> {
    let Ok(instances) = store.instances() else {
        return Vec::new();
    };
    instances
        .into_iter()
        .filter_map(|i| {
            let binding = crate::kube::binding_of(&i)?;
            let env = store.environment(&i.environment).ok()?;
            let ws = store.workspace_by_id(&env.workspace).ok()?;
            Some(crate::kube::KubeTarget {
                project: instance_project(&ws.name, &env.name, i.revision),
                dir: root.join(&i.id.0),
                binding,
            })
        })
        .collect()
}

/// The catalog `revision` plans with: the baseline, plus the revision's own modules.
pub fn revision_catalog(revision: &Revision) -> Catalog {
    let mut catalog = baseline_catalog();
    for text in revision.modules().values() {
        if let Ok(custom) = Catalog::from_manifests([text.as_str()]) {
            catalog = catalog.merge(custom);
        }
    }
    catalog
}

/// Whether `selection` runs partly on Neon: a module it lists is hosted by a Neon vendor,
/// configured so or by its own default.
fn on_neon(selection: &Selection, catalog: &Catalog) -> bool {
    selection
        .hosted
        .values()
        .any(|h| h.vendor.is_some_and(|v| v.is_neon()))
        || selection.modules.iter().any(|m| {
            catalog
                .get(m)
                .and_then(|m| m.provides().hosted_default.as_ref())
                .and_then(|h| h.vendor)
                .is_some_and(|v| v.is_neon())
        })
}

/// Why `revision` doesn't plan: the planner's message, and for a revision on Neon committed
/// before revisions kept their release manifest, how to give it one.
fn revision_plan_error(
    revision: &Revision,
    catalog: &Catalog,
    e: olai_stack_topology::PlanError,
) -> RunError {
    let mut message = e.to_string();
    if revision.release_manifest().is_none() && on_neon(&revision.manifest().selection, catalog) {
        message.push_str(
            ". The revision runs on Neon but holds no release manifest (it was committed \
             before revisions kept one): commit the environment again to plan it from its \
             release",
        );
    }
    RunError::Other { message }
}
