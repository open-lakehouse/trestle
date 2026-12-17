//! [`Instances`]: running revisions from the [`Store`] as compose projects.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use olai_stack_state::{AttachmentId, Desired, Instance, InstanceId, Revision, SecretRef, Store};
use olai_stack_topology::{
    Catalog, Instructions, LOCAL_CREDENTIALS, LaunchEnvError, LocalCredentials, LocalSecrets,
    MaterializedOutput, Placement, Plan, PlanError, RenderError, RuntimePlacement, Secrets,
    Vantage, baseline_catalog_with,
};
use serde::Serialize;

use crate::effective::{EffectiveEnv, EnvLayers, Layer};
use crate::engine::{ComposeEngine, DownOptions, EngineStream, Progress, UpOptions};
use crate::events::{EngineEvent, EventAction, EventFilter};
use crate::host_source::{HostEndpointError, HostSecretEndpoint, HostValue, mint_token};
use crate::ports::{BusyPort, probe_host_ports};
use crate::progress::{StartProgress, StartReport, StartStep, no_report, timed};
use crate::secrets::{ENV_PROVIDER, SecretError, SecretProviders};
use crate::source::{Source, SourceCtx, SourceError};
use crate::status::Health;
use olai_stack_topology::plan::egress::SECRET_SERVER_SERVICE;

/// The directory under the state directory instances are materialized into.
pub const INSTANCES_DIR: &str = "instances";

/// Keys the placement reserves in an instance's environment: no layer overrides them.
pub const PLACEMENT_KEYS: &[&str] = &[
    "COMPOSE_PROJECT_NAME",
    "TRESTLE_INSTANCE",
    "TRESTLE_SLOT",
    "TRESTLE_HOST_LABEL",
];

/// What can go wrong running an instance.
#[derive(Debug, thiserror::Error)]
pub enum InstanceError {
    /// The store failed.
    #[error(transparent)]
    Store(#[from] olai_stack_state::Error),
    /// The instance runs a revision of an attached store that isn't open here (see
    /// [`Instances::with_attached`]).
    #[error("the instance runs a revision of attached store `{0}`, which isn't open")]
    StoreNotOpen(AttachmentId),
    /// The engine failed.
    #[error(transparent)]
    Engine(#[from] crate::Error),
    /// A module manifest the revision embeds doesn't parse.
    #[error("module manifest `{path}` of the revision: {reason}")]
    Module {
        /// The path the revision lists it under.
        path: String,
        /// The parse error.
        reason: String,
    },
    /// The revision doesn't plan.
    #[error(transparent)]
    Plan(#[from] PlanError),
    /// The plan doesn't render.
    #[error(transparent)]
    Render(#[from] RenderError),
    /// The rendered output would need a credential on disk.
    #[error(transparent)]
    LaunchEnv(#[from] LaunchEnvError),
    /// A secret couldn't be resolved.
    #[error(transparent)]
    Secret(#[from] SecretError),
    /// A source failed, or the instance names one that isn't configured.
    #[error(transparent)]
    Source(#[from] SourceError),
    /// A local credential the environment sets isn't valid.
    #[error("local credential: {0}")]
    LocalCredential(String),
    /// Host ports the instance would bind are taken.
    #[error("host ports are already in use: {}", ports(.0))]
    PortsBusy(Vec<BusyPort>),
    /// Secrets the plan's modules require are set nowhere: not in the instance's variables,
    /// and not in this process's environment.
    #[error("required secrets are not set: {}", .0.join(", "))]
    MissingSecrets(Vec<String>),
    /// The environment's secret server takes its values from a host endpoint
    /// (`[selection.egress] source = "host"`), and this runtime has none
    /// ([`Instances::with_host_endpoint`]).
    #[error(
        "this environment's secret server takes its values from a host endpoint, which this launcher doesn't run (the desktop does); set `[selection.egress] source = \"env\"` to start it here"
    )]
    NoHostEndpoint,
    /// Registering the instance with the host endpoint failed.
    #[error(transparent)]
    HostEndpoint(#[from] HostEndpointError),
    /// Another instance of the same revision is running (they would share a compose project).
    #[error("instance {running} already runs revision {revision} of this environment")]
    RevisionRunning {
        /// The revision.
        revision: u32,
        /// The instance running it.
        running: InstanceId,
    },
    /// The instance's project isn't running, so it has no service to recreate.
    #[error("instance {0} is not running")]
    NotRunning(InstanceId),
    /// The instance's plan has no container of this name.
    #[error("the instance runs no service `{service}`")]
    UnknownService {
        /// The service asked for.
        service: String,
    },
    /// Writing the materialized tree failed.
    #[error("{path}: {source}")]
    Io {
        /// The file or directory.
        path: PathBuf,
        /// The I/O error.
        #[source]
        source: std::io::Error,
    },
}

fn ports(busy: &[BusyPort]) -> String {
    busy.iter()
        .map(|b| format!("{} ({})", b.port, b.owner))
        .collect::<Vec<_>>()
        .join(", ")
}

type Result<T, E = InstanceError> = std::result::Result<T, E>;

/// What happened to one service of an instance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct InstanceEvent {
    /// The instance.
    pub instance: InstanceId,
    /// The compose service.
    pub service: String,
    /// What happened (see [`EventAction`]).
    pub action: EventAction,
}

/// What [`Instances::reconcile`] found.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Reconciled {
    /// Instances found running and marked as such.
    pub adopted: Vec<InstanceId>,
    /// Instances the store wanted running whose project is gone, now marked stopped.
    pub stale: Vec<InstanceId>,
    /// Instance-shaped projects no store instance accounts for.
    pub orphans: Vec<String>,
    /// Orphans that were taken down (with [`ReconcileOptions::remove_orphans`]).
    pub removed: Vec<String>,
    /// Instances of attached stores that aren't open, so their projects can't be named. While
    /// there are any, orphans are reported but never taken down: one may be theirs.
    pub unresolved: Vec<InstanceId>,
}

/// How [`Instances::reconcile`] treats what it finds.
#[derive(Clone, Copy, Debug, Default)]
pub struct ReconcileOptions {
    /// Take down orphaned projects rather than only report them.
    pub remove_orphans: bool,
}

/// What [`Instances::materialize`] produced.
#[derive(Debug)]
pub struct Materialized {
    /// Where the tree was written.
    pub dir: PathBuf,
    /// The plan.
    pub plan: Plan,
    /// The resolved environment.
    pub env: EffectiveEnv,
    /// Everything Compose needs in its process environment: the effective environment plus
    /// the credentials moved out of the tree. Holds secrets; never print it.
    launch: BTreeMap<String, String>,
    /// The required secrets the plan declares that nothing set (see
    /// [`InstanceError::MissingSecrets`]).
    missing_secrets: Vec<String>,
    /// With a host source: the secret server's variables, for the endpoint, taken out of
    /// `launch`.
    host: Option<HostLaunch>,
}

/// What a host-source instance registers with the endpoint.
#[derive(Debug)]
struct HostLaunch {
    /// The launch variable for the path token.
    token_env: String,
    /// The variables the secret server fetches.
    vars: BTreeMap<String, HostValue>,
}

impl Materialized {
    /// The variable names the instance launches with (values withheld: they hold secrets).
    pub fn launch_var_names(&self) -> impl Iterator<Item = &str> {
        self.launch.keys().map(String::as_str)
    }

    /// The required secrets the plan's modules declare that nothing set, by name. Starting
    /// the instance fails with them.
    pub fn missing_secrets(&self) -> &[String] {
        &self.missing_secrets
    }

    /// With a host source, the variables the endpoint serves the secret server (they aren't
    /// in the launch environment). Empty otherwise.
    pub fn host_var_names(&self) -> impl Iterator<Item = &str> {
        self.host
            .iter()
            .flat_map(|h| h.vars.keys().map(String::as_str))
    }
}

/// Runs the store's instances on an engine. Each instance runs one revision in its own compose
/// project, on its own slot and under its own host label, so two revisions of one environment
/// run side by side:
///
/// - project `<workspace>_<env>_r<revision>`: trestle names can't contain `_`, so a project
///   name parses back to its parts and [`reconcile`](Self::reconcile) tells instance projects
///   from any other;
/// - host label `<workspace>-<env>-r<revision>` (`demo-dev-r2.localhost`);
/// - the slot the store leases the instance, host-wide.
///
/// The rendered tree lives in `<state>/instances/<id>/` (owner-only) and is a cache,
/// re-rendered from the revision on every start. It holds no credential: they reach Compose as
/// process environment only (see [`MaterializedOutput::into_launch_env`]).
pub struct Instances<E> {
    store: Arc<Store>,
    /// The attached stores whose instances this runs too, by attachment.
    attached: BTreeMap<AttachmentId, Arc<Store>>,
    /// The local store, opened on first need when `store` is an attached one.
    local: Mutex<Option<Arc<Store>>>,
    engine: E,
    root: PathBuf,
    providers: SecretProviders,
    sources: BTreeMap<String, Arc<dyn Source>>,
    probe_ports: bool,
    wait_timeout: Option<Duration>,
    host_endpoint: Option<Arc<dyn HostSecretEndpoint>>,
}

/// The compose project of revision `revision` of `env` in `workspace`.
pub fn instance_project(workspace: &str, env: &str, revision: u32) -> String {
    format!("{workspace}_{env}_r{revision}")
}

/// `(workspace, env, revision)` of an instance project name, if it is one.
pub fn parse_instance_project(project: &str) -> Option<(&str, &str, u32)> {
    let mut parts = project.split('_');
    let (workspace, env, revision) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let revision = revision.strip_prefix('r')?.parse().ok()?;
    let valid = olai_stack_topology::workspace::is_valid_name;
    (valid(workspace) && valid(env)).then_some((workspace, env, revision))
}

impl<E: ComposeEngine> Instances<E> {
    /// Run `store`'s instances on `engine`, materializing them under `state_dir`
    /// (`<state_dir>/instances/<id>/`). Secrets resolve with the `env` provider only until
    /// [`with_providers`](Self::with_providers) says otherwise.
    pub fn new(store: Arc<Store>, engine: E, state_dir: impl Into<PathBuf>) -> Self {
        Instances {
            store,
            attached: BTreeMap::new(),
            local: Mutex::new(None),
            engine,
            root: state_dir.into().join(INSTANCES_DIR),
            providers: SecretProviders::new().with(crate::secrets::EnvProvider),
            sources: BTreeMap::new(),
            probe_ports: true,
            wait_timeout: None,
            host_endpoint: None,
        }
    }

    /// Run the instances of `store`, an attached store, too. Instances name the store their
    /// revision is in; one whose store isn't open fails with [`InstanceError::StoreNotOpen`].
    /// A store that isn't attached is the local one, which needs no adding.
    pub fn with_attached(mut self, store: Arc<Store>) -> Self {
        if let Some(id) = store.attachment_id().cloned() {
            self.attached.insert(id, store);
        }
        self
    }

    /// The store holding the instance's environment.
    pub fn store_of(&self, instance: &Instance) -> Result<Arc<Store>> {
        if instance.store.as_ref() == self.store.attachment_id() {
            return Ok(Arc::clone(&self.store));
        }
        match &instance.store {
            Some(id) => self
                .attached
                .get(id)
                .cloned()
                .ok_or_else(|| InstanceError::StoreNotOpen(id.clone())),
            None => {
                let mut local = self.local.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(store) = &*local {
                    return Ok(Arc::clone(store));
                }
                let store = Arc::new(Store::open(self.store.path())?);
                *local = Some(Arc::clone(&store));
                Ok(store)
            }
        }
    }

    /// Resolve secrets with `providers` (and no others).
    pub fn with_providers(mut self, providers: SecretProviders) -> Self {
        self.providers = providers;
        self
    }

    /// Make `source` available to instances that name it.
    pub fn with_source(mut self, source: impl Source + 'static) -> Self {
        self.sources
            .insert(source.name().to_owned(), Arc::new(source));
        self
    }

    /// Register instances whose secret server uses the host source with `endpoint`. Without
    /// one, starting such an instance fails with [`InstanceError::NoHostEndpoint`].
    pub fn with_host_endpoint(mut self, endpoint: Arc<dyn HostSecretEndpoint>) -> Self {
        self.host_endpoint = Some(endpoint);
        self
    }

    /// Don't check host ports before starting (tests on a shared host, a fake engine).
    pub fn without_port_probe(mut self) -> Self {
        self.probe_ports = false;
        self
    }

    /// Give up waiting for health after `timeout` on start.
    pub fn with_wait_timeout(mut self, timeout: Duration) -> Self {
        self.wait_timeout = Some(timeout);
        self
    }

    /// The engine.
    pub fn engine(&self) -> &E {
        &self.engine
    }

    /// The store.
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// Where the instance's tree is materialized.
    pub fn dir(&self, id: &InstanceId) -> PathBuf {
        self.root.join(&id.0)
    }

    /// Where the instance runs: its compose project, host label, mesh and slot. Leases it a
    /// slot if it has none.
    pub fn placement(&self, id: &InstanceId) -> Result<RuntimePlacement> {
        let (instance, workspace, env) = self.describe(id)?;
        let slot = match instance.slot {
            Some(slot) => slot,
            None => self.store.lease_slot(id)?.slot,
        };
        Ok(RuntimePlacement {
            slot,
            project_name: instance_project(&workspace.name, &env.name, instance.revision),
            mesh_network: workspace
                .mesh
                .then(|| format!("trestle-{}-mesh", workspace.name)),
            host_label: format!("{}-{}-r{}", workspace.name, env.name, instance.revision),
        })
    }

    fn describe(
        &self,
        id: &InstanceId,
    ) -> Result<(
        Instance,
        olai_stack_state::Workspace,
        olai_stack_state::Environment,
    )> {
        let instance = self.store.instance(id)?;
        let store = self.store_of(&instance)?;
        let env = store.environment(&instance.environment)?;
        let workspace = store.workspace_by_id(&env.workspace)?;
        Ok((instance, workspace, env))
    }

    /// The layers of the instance's environment that don't depend on its plan.
    async fn base_layers(
        &self,
        id: &InstanceId,
    ) -> Result<(EnvLayers, Revision, RuntimePlacement)> {
        let (instance, workspace, env) = self.describe(id)?;
        let store = self.store_of(&instance)?;
        let revision = store.revision(&instance.environment, instance.revision)?;
        // This machine's own vars: kept in the local file whichever store holds the
        // environment.
        let local_vars = store.local_vars(&env.id)?;
        let placement = self.placement(id)?;
        let defaults: BTreeMap<String, String> = LOCAL_CREDENTIALS
            .iter()
            .map(|c| (c.env_var(), c.default.to_owned()))
            .collect();
        let reserved: BTreeMap<String, String> = [
            ("COMPOSE_PROJECT_NAME", placement.project_name.clone()),
            ("TRESTLE_INSTANCE", id.0.clone()),
            ("TRESTLE_SLOT", placement.slot.to_string()),
            ("TRESTLE_HOST_LABEL", placement.host_label.clone()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
        let mut layers = EnvLayers::new()
            .with_secrets(Layer::CatalogDefaults, &defaults)
            .with_plain(Layer::Placement, &reserved)
            .with_vars(Layer::WorkspaceVars, &workspace.vars)
            .with_vars(Layer::EnvironmentVars, &env.vars)
            .with_vars(Layer::RevisionVars, revision.vars())
            .with_vars(Layer::LocalVars, &local_vars)
            .with_vars(Layer::InstanceOverrides, &instance.overrides);
        for binding in &instance.sources {
            let name = &binding.name;
            let source = self.sources.get(name).ok_or_else(|| SourceError {
                source_name: name.clone(),
                reason: "no such source is configured".into(),
            })?;
            let ctx = SourceCtx {
                instance: id.clone(),
                workspace: workspace.name.clone(),
                environment: env.name.clone(),
                revision: instance.revision,
                config: merge_config(workspace.sources.get(name), &binding.config),
            };
            let mut overlay = source.overlay(&ctx).await?;
            if overlay.is_expired(std::time::SystemTime::now()) {
                overlay = source.refresh(&ctx, &overlay).await?;
            }
            layers = layers.with_overlay(name, &overlay);
        }
        Ok((layers, revision, placement))
    }

    /// Plan the instance's revision in its placement under `env` (its secrets and local
    /// credentials come from there).
    fn plan(
        &self,
        revision: &Revision,
        env_name: &str,
        placement: &RuntimePlacement,
        env: &EffectiveEnv,
    ) -> Result<Plan> {
        let secrets: Secrets = env.launch_vars().into_iter().collect();
        let credentials = LocalCredentials::from_secrets(&secrets)
            .map_err(|e| InstanceError::LocalCredential(e.to_string()))?;
        let mut catalog = baseline_catalog_with(&credentials);
        for (path, text) in revision.modules() {
            let custom =
                Catalog::from_manifests([text.as_str()]).map_err(|e| InstanceError::Module {
                    path: path.clone(),
                    reason: e.to_string(),
                })?;
            catalog = catalog.merge(custom);
        }
        // With the release manifest the revision carries, so the functions' env and secrets
        // are the release's, as `env render` plans them.
        let mut ctx = revision.plan_ctx();
        ctx.env_name = env_name.to_owned();
        placement.apply(&mut ctx);
        // Credentials go to Compose as process env, never inline in a file.
        ctx.local_secrets = LocalSecrets::Separate;
        // `trestle up` runs the instance, so its guide may name trestle commands.
        ctx.instructions = Instructions::Trestle;
        ctx.secrets = Some(secrets);
        Ok(catalog.plan(&revision.manifest().selection, &ctx)?)
    }

    /// The instance's environment, every variable with its provenance (see [`EffectiveEnv`]).
    pub async fn effective_env(&self, id: &InstanceId) -> Result<EffectiveEnv> {
        Ok(self.resolve(id).await?.0)
    }

    async fn resolve(&self, id: &InstanceId) -> Result<(EffectiveEnv, Plan)> {
        self.resolve_with(id, &no_report).await
    }

    async fn resolve_with(
        &self,
        id: &InstanceId,
        report: StartReport<'_>,
    ) -> Result<(EffectiveEnv, Plan)> {
        let (layers, revision, placement) =
            timed(report, StartStep::Sources, self.base_layers(id)).await?;
        timed(report, StartStep::Resolve, async {
            self.resolve_layers(id, layers, &revision, &placement)
        })
        .await
    }

    /// [`resolve`](Self::resolve) once the base layers are read.
    fn resolve_layers(
        &self,
        id: &InstanceId,
        layers: EnvLayers,
        revision: &Revision,
        placement: &RuntimePlacement,
    ) -> Result<(EffectiveEnv, Plan)> {
        let env_name = self.describe(id)?.2.name;
        // The plan's own variables are layers too, but planning needs the credentials the
        // other layers resolve to: plan with those, then add the plan's layers and resolve
        // again.
        let first = layers.resolve(&self.providers)?;
        let plan = self.plan(revision, &env_name, placement, &first)?;
        // The plan's variables can carry a credential under a key of their own (a module's
        // password variable, say): those are secrets too.
        let secrets: Vec<&str> = first
            .vars()
            .values()
            .filter(|r| r.value.is_secret() && !r.value.expose().is_empty())
            .map(|r| r.value.expose())
            .collect();
        let split = |env: &olai_stack_topology::InjectedEnv| {
            let (secret, plain): (BTreeMap<_, _>, BTreeMap<_, _>) = env
                .iter()
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .partition(|(_, v)| secrets.iter().any(|s| v.contains(s)));
            (secret, plain)
        };
        let (injected_secret, injected) = split(&plan.env);
        let (client_secret, client) = split(plan.client_env(Vantage::Host));
        let env = layers
            .with_plain(Layer::RevisionManifest, &injected)
            .with_secrets(Layer::RevisionManifest, &injected_secret)
            .with_plain(Layer::ClientEnv, &client)
            .with_secrets(Layer::ClientEnv, &client_secret)
            .resolve(&self.providers)?;
        Ok((env, plan))
    }

    /// Render the instance into its directory, from scratch, and return what it launches
    /// with. The tree holds no credential.
    pub async fn materialize(&self, id: &InstanceId) -> Result<Materialized> {
        self.materialize_with(id, &no_report).await
    }

    async fn materialize_with(
        &self,
        id: &InstanceId,
        report: StartReport<'_>,
    ) -> Result<Materialized> {
        let (env, plan) = self.resolve_with(id, report).await?;
        timed(report, StartStep::Render, async {
            self.render(id, env, plan)
        })
        .await
    }

    /// Write the tree `plan` renders to, and gather the launch environment.
    fn render(&self, id: &InstanceId, env: EffectiveEnv, plan: Plan) -> Result<Materialized> {
        let (output, launch_env) = plan.materialize()?.into_launch_env()?;
        let dir = self.dir(id);
        write_tree(&dir, &output)?;
        let mut launch = env.launch_vars();
        launch.extend(launch_env.into_vars());
        let missing_secrets = self.declared_secrets(&plan, &mut launch);
        let host = host_launch(&plan, &env, &mut launch);
        Ok(Materialized {
            dir,
            plan,
            env,
            launch,
            missing_secrets,
            host,
        })
    }

    /// Register a host-source instance with the endpoint under a fresh token, and add the
    /// token to its launch environment. Nothing for any other instance.
    async fn register_host(&self, id: &InstanceId, materialized: &mut Materialized) -> Result<()> {
        let Some(host) = &materialized.host else {
            return Ok(());
        };
        let endpoint = self
            .host_endpoint
            .as_ref()
            .ok_or(InstanceError::NoHostEndpoint)?;
        let token = mint_token()?;
        endpoint.register(id, &token, host.vars.clone()).await?;
        materialized
            .launch
            .insert(host.token_env.clone(), token.expose().to_owned());
        Ok(())
    }

    /// Add the secrets the plan's modules declare (names only, see [`Plan::declared_secrets`])
    /// to `launch` by name: one the instance's variables don't set comes from this process's
    /// environment (the `env` provider, when registered). Returns the required ones set
    /// nowhere.
    fn declared_secrets(&self, plan: &Plan, launch: &mut BTreeMap<String, String>) -> Vec<String> {
        let mut missing = Vec::new();
        for secret in plan.declared_secrets() {
            if launch.get(&secret.name).is_some_and(|v| !v.is_empty()) {
                continue;
            }
            let from_env = self
                .providers
                .resolve(&SecretRef {
                    provider: ENV_PROVIDER.into(),
                    key: secret.name.clone(),
                })
                .ok()
                .filter(|v| !v.expose().is_empty());
            match from_env {
                Some(value) => {
                    launch.insert(secret.name, value.expose().to_owned());
                }
                None if secret.required => missing.push(secret.name),
                None => {}
            }
        }
        missing
    }

    /// Start the instance: lease it a slot (if it has none), check its host ports, render it
    /// afresh and `up` it, waiting for health. The store records it as wanted running first,
    /// so a crash mid-start is reconciled as running.
    pub async fn start(&self, id: &InstanceId) -> Result<Materialized> {
        self.start_with(id, &no_report).await
    }

    /// [`start`](Self::start), reporting each [`StartStep`] as it begins and ends to `report`,
    /// and, while Compose runs, the instance's container events (created, started, healthy),
    /// so a front end can say what a start is waiting for.
    pub async fn start_with(
        &self,
        id: &InstanceId,
        report: StartReport<'_>,
    ) -> Result<Materialized> {
        let instance = self.store.instance(id)?;
        let project = self.placement(id)?.project_name;
        for other in self.store.instances()? {
            if other.id != *id
                && other.environment == instance.environment
                && other.revision == instance.revision
                && other.desired == Desired::Running
            {
                return Err(InstanceError::RevisionRunning {
                    revision: instance.revision,
                    running: other.id,
                });
            }
        }
        let mut materialized = self.materialize_with(id, report).await?;
        if !materialized.missing_secrets.is_empty() {
            return Err(InstanceError::MissingSecrets(
                materialized.missing_secrets.clone(),
            ));
        }
        if materialized.host.is_some() && self.host_endpoint.is_none() {
            return Err(InstanceError::NoHostEndpoint);
        }
        // A cluster binds no host ports: its gateway is reached through a forward.
        let binds_host_ports =
            materialized.plan.target != olai_stack_topology::TargetId::kubernetes();
        if self.probe_ports && binds_host_ports {
            timed(report, StartStep::Ports, async {
                let running = self
                    .engine
                    .ls()
                    .await?
                    .into_iter()
                    .any(|p| p.name == project && p.is_running());
                // A running project holds its own ports.
                if !running {
                    let busy = probe_host_ports(&materialized.plan);
                    if !busy.is_empty() {
                        return Err(InstanceError::PortsBusy(busy));
                    }
                }
                Ok(())
            })
            .await?;
        }
        if materialized.host.is_some() {
            timed(
                report,
                StartStep::HostEndpoint,
                self.register_host(id, &mut materialized),
            )
            .await?;
        }
        self.store.set_desired(id, Desired::Running)?;
        let opts = UpOptions {
            wait: true,
            wait_timeout: self.wait_timeout,
            env: materialized.launch.clone(),
            progress: Progress::Quiet,
        };
        timed(
            report,
            StartStep::Compose,
            self.up_watched(&project, &materialized.dir, &opts, report),
        )
        .await?;
        Ok(materialized)
    }

    /// `up` the project in `dir`, reporting its containers' events meanwhile. Events are a
    /// courtesy: when the engine can't stream them, the `up` runs all the same.
    async fn up_watched(
        &self,
        project: &str,
        dir: &Path,
        opts: &UpOptions,
        report: StartReport<'_>,
    ) -> Result<()> {
        // Subscribed before the `up`, so its first containers' events are in.
        let events = self
            .engine
            .events(&EventFilter::Project(project.to_owned()))
            .await;
        let Ok(mut events) = events else {
            return Ok(self.engine.up(dir, opts).await?);
        };
        let up = self.engine.up(dir, opts);
        tokio::pin!(up);
        let mut streaming = true;
        let out = loop {
            tokio::select! {
                biased;
                out = &mut up => break out,
                event = events.next(), if streaming => match event {
                    Some(Ok(event)) => report(StartProgress::Container(event)),
                    Some(Err(_)) | None => streaming = false,
                },
            }
        };
        // What the engine had already sent when the `up` returned.
        while streaming {
            match futures::FutureExt::now_or_never(events.next()) {
                Some(Some(Ok(event))) => report(StartProgress::Container(event)),
                _ => streaming = false,
            }
        }
        Ok(out?)
    }

    /// Recreate `service` of the running instance alone, with the launch environment it
    /// resolves to now (`up --no-deps --force-recreate <service>`, waiting for it). Every other
    /// container keeps running untouched.
    ///
    /// This is how a rotated secret reaches the instance: rotating an egress route's credential
    /// recreates the `secret-server` service, the egress Envoy's SDS stream reconnects and it
    /// swaps the new value in without a restart. The tree is rendered afresh first, as on
    /// [`start`](Self::start), and a required secret set nowhere fails with
    /// [`InstanceError::MissingSecrets`] before Compose runs.
    pub async fn recreate_service(&self, id: &InstanceId, service: &str) -> Result<Materialized> {
        let project = self.placement(id)?.project_name;
        let running = self
            .engine
            .ls()
            .await?
            .into_iter()
            .any(|p| p.name == project && p.is_running());
        if !running {
            return Err(InstanceError::NotRunning(id.clone()));
        }
        let mut materialized = self.materialize(id).await?;
        let known = materialized.plan.services.values().flatten().any(
            |s| matches!(&s.placement, Placement::Container { service: name } if name == service),
        );
        if !known {
            return Err(InstanceError::UnknownService {
                service: service.to_owned(),
            });
        }
        if !materialized.missing_secrets.is_empty() {
            return Err(InstanceError::MissingSecrets(
                materialized.missing_secrets.clone(),
            ));
        }
        // A recreated secret server gets a fresh token, and the endpoint drops the old one.
        // Any other service leaves the running server, and its registration, alone.
        if service == SECRET_SERVER_SERVICE {
            self.register_host(id, &mut materialized).await?;
        }
        let opts = UpOptions {
            wait: true,
            wait_timeout: self.wait_timeout,
            env: materialized.launch.clone(),
            progress: Progress::Quiet,
        };
        self.engine
            .recreate_service(&materialized.dir, service, &opts)
            .await?;
        Ok(materialized)
    }

    /// Stop the instance (`down`, with its volumes when `volumes`), keeping its slot.
    ///
    /// When a source fails (a Neon outage, say), the tree rendered at the last start is taken
    /// down without its launch env: Compose then interpolates the missing variables as empty,
    /// which `down` doesn't mind, so a source never keeps an instance from stopping.
    pub async fn stop(&self, id: &InstanceId, volumes: bool) -> Result<()> {
        // Compose interpolates the files on `down` too, so it needs the launch env again.
        let (dir, env) = match self.materialize(id).await {
            Ok(m) => (m.dir, m.launch),
            Err(InstanceError::Source(_)) if self.dir(id).join("compose.yaml").is_file() => {
                (self.dir(id), BTreeMap::new())
            }
            Err(e) => return Err(e),
        };
        let opts = DownOptions {
            volumes,
            env,
            progress: Progress::Quiet,
        };
        self.engine.down(&dir, &opts).await?;
        if let Some(endpoint) = &self.host_endpoint {
            endpoint.unregister(id).await;
        }
        self.store.set_desired(id, Desired::Stopped)?;
        Ok(())
    }

    /// Stop the instance if it runs, drop its tree, and delete it from the store (releasing
    /// its slot).
    pub async fn remove(&self, id: &InstanceId, volumes: bool) -> Result<()> {
        let project = self.placement(id)?.project_name;
        if self.engine.ls().await?.iter().any(|p| p.name == project) {
            self.stop(id, volumes).await?;
        }
        let dir = self.dir(id);
        if dir.exists() {
            std::fs::remove_dir_all(&dir)
                .map_err(|source| InstanceError::Io { path: dir, source })?;
        }
        self.store.delete_instance(id)?;
        Ok(())
    }

    /// The health of each of the instance's services (empty when it doesn't run).
    pub async fn health(&self, id: &InstanceId) -> Result<BTreeMap<String, Health>> {
        let project = self.placement(id)?.project_name;
        Ok(self
            .engine
            .ps(&project)
            .await?
            .into_iter()
            .map(|s| (s.service, s.health))
            .collect())
    }

    /// The instance's events from now on: its containers' lifecycle and health changes.
    pub async fn events(&self, id: &InstanceId) -> Result<EngineStream<InstanceEvent>> {
        let project = self.placement(id)?.project_name;
        let id = id.clone();
        Ok(self
            .engine
            .events(&EventFilter::Project(project))
            .await?
            .map(move |e: crate::Result<EngineEvent>| {
                e.map(|e| InstanceEvent {
                    instance: id.clone(),
                    service: e.service,
                    action: e.action,
                })
            })
            .boxed())
    }

    /// Match what Docker runs against the store, after a restart of the runtime: a running
    /// instance project is adopted (its instance marked running), an instance wanted running
    /// whose project is gone is marked stopped, and an instance-shaped project the store
    /// doesn't know is an orphan (taken down with [`ReconcileOptions::remove_orphans`]).
    pub async fn reconcile(&self, opts: ReconcileOptions) -> Result<Reconciled> {
        let projects = self.engine.ls().await?;
        let mut by_project: BTreeMap<String, InstanceId> = BTreeMap::new();
        let instances = self.store.instances()?;
        let mut out = Reconciled::default();
        for instance in &instances {
            let store = match self.store_of(instance) {
                Ok(store) => store,
                Err(InstanceError::StoreNotOpen(_)) => {
                    out.unresolved.push(instance.id.clone());
                    continue;
                }
                Err(e) => return Err(e),
            };
            let env = store.environment(&instance.environment)?;
            let ws = store.workspace_by_id(&env.workspace)?;
            by_project.insert(
                instance_project(&ws.name, &env.name, instance.revision),
                instance.id.clone(),
            );
        }
        let mut present = BTreeSet::new();
        for project in &projects {
            if parse_instance_project(&project.name).is_none() {
                continue;
            }
            present.insert(project.name.clone());
            match by_project.get(&project.name) {
                Some(id) if project.is_running() => {
                    // Several instances of one revision share a project name; the first
                    // wanted running (or the first) is the one that runs it.
                    self.store.set_desired(id, Desired::Running)?;
                    out.adopted.push(id.clone());
                }
                Some(_) => {}
                None => {
                    out.orphans.push(project.name.clone());
                    if opts.remove_orphans
                        && out.unresolved.is_empty()
                        && self.remove_orphan(&project.config_files).await?
                    {
                        out.removed.push(project.name.clone());
                    }
                }
            }
        }
        for instance in instances {
            if instance.desired != Desired::Running || out.unresolved.contains(&instance.id) {
                continue;
            }
            let project = by_project
                .iter()
                .find(|(_, id)| **id == instance.id)
                .map(|(p, _)| p.clone())
                .unwrap_or_default();
            if !present.contains(&project) {
                self.store.set_desired(&instance.id, Desired::Stopped)?;
                out.stale.push(instance.id);
            }
        }
        Ok(out)
    }

    /// Take down the project started from `config_files`; `false` when Compose didn't say
    /// where that was (or it is gone), so there is nothing to run `down` in.
    async fn remove_orphan(&self, config_files: &str) -> Result<bool> {
        // Compose lists the files it started the project from; `down` needs their directory.
        let Some(dir) = config_files
            .split(',')
            .next()
            .filter(|f| !f.is_empty())
            .map(Path::new)
            .and_then(Path::parent)
            .filter(|d| d.is_dir())
        else {
            return Ok(false);
        };
        let opts = DownOptions {
            progress: Progress::Quiet,
            ..DownOptions::default()
        };
        self.engine.down(dir, &opts).await?;
        Ok(true)
    }
}

/// A source's config for one instance: the binding's keys over the workspace's (objects merge
/// one level deep; anything else replaces).
fn merge_config(
    workspace: Option<&serde_json::Value>,
    binding: &serde_json::Value,
) -> serde_json::Value {
    use serde_json::Value;
    match (workspace, binding) {
        (None, b) => b.clone(),
        (Some(w), Value::Null) => w.clone(),
        (Some(Value::Object(w)), Value::Object(b)) => {
            let mut merged = w.clone();
            merged.extend(b.iter().map(|(k, v)| (k.clone(), v.clone())));
            Value::Object(merged)
        }
        (Some(_), b) => b.clone(),
    }
}

/// The file in an instance's tree that lists what the last render wrote there, one relative
/// path per line, so the next render knows what it may remove.
const RENDERED_FILE: &str = ".trestle-rendered";

/// Write `output` into `dir` over the previous render, with the directory owner-only.
///
/// Only what a render wrote is replaced or removed: files the previous render listed in
/// [`RENDERED_FILE`] and this one doesn't are deleted, and everything else in `dir` is left
/// alone. The containers write there too (bind-mounted data, generated certificates), and on
/// Linux those files belong to root: deleting the whole tree first would fail on them, and
/// with it every re-render, `stop` included.
fn write_tree(dir: &Path, output: &MaterializedOutput) -> Result<()> {
    let io = |path: &Path| {
        let path = path.to_owned();
        move |source| InstanceError::Io { path, source }
    };
    std::fs::create_dir_all(dir).map_err(io(dir))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).map_err(io(dir))?;
    }
    let listing = dir.join(RENDERED_FILE);
    let previous = match std::fs::read_to_string(&listing) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(io(&listing)(e)),
    };
    // Written first: a relocated file (`moved_from`) is carried over before its old path is
    // cleared as stale.
    output.write_to(dir).map_err(io(dir))?;
    let current: BTreeSet<&str> = output.files.iter().map(|f| f.path.as_str()).collect();
    for stale in previous.lines().filter(|l| !l.is_empty()) {
        // Only paths inside the tree: the listing is ours, but a hand edit shouldn't reach out.
        let relative = Path::new(stale);
        let inside = relative
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)));
        if current.contains(stale) || !inside {
            continue;
        }
        let path = dir.join(relative);
        match std::fs::remove_file(&path) {
            Ok(()) => remove_empty_parents(dir, &path),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io(&path)(e)),
        }
    }
    let mut text = current.into_iter().collect::<Vec<_>>().join("\n");
    text.push('\n');
    std::fs::write(&listing, text).map_err(io(&listing))
}

/// Remove the directories between `file` (just removed) and `root` that are now empty.
fn remove_empty_parents(root: &Path, file: &Path) {
    let mut dir = file.parent();
    while let Some(d) = dir {
        if d == root || !d.starts_with(root) || std::fs::remove_dir(d).is_err() {
            break;
        }
        dir = d.parent();
    }
}

/// With a host source: take the secret server's variables out of `launch`, each with how the
/// endpoint gets its value. A variable a reference set resolves again there; one the `env`
/// provider filled in ([`Instances::declared_secrets`]) is read from that provider; anything
/// else is a fixed value.
fn host_launch(
    plan: &Plan,
    env: &EffectiveEnv,
    launch: &mut BTreeMap<String, String>,
) -> Option<HostLaunch> {
    let egress = plan.egress.as_ref()?;
    let host = egress.host.as_ref()?;
    let mut vars = BTreeMap::new();
    for var in &egress.secrets {
        let Some(value) = launch.remove(var) else {
            continue;
        };
        let source = match env.secret_ref(var) {
            Some(r) => HostValue::Ref(r.clone()),
            None if env.get(var).is_none() => HostValue::Ref(SecretRef {
                provider: ENV_PROVIDER.into(),
                key: var.clone(),
            }),
            None => HostValue::Fixed(crate::secrets::SecretValue::new(value)),
        };
        vars.insert(var.clone(), source);
    }
    Some(HostLaunch {
        token_env: host.token_env.clone(),
        vars,
    })
}

#[cfg(test)]
mod tests {
    use olai_stack_topology::OutputFile;

    use super::*;

    #[test]
    fn instance_projects_parse_back() {
        let name = instance_project("demo-x", "prod", 3);
        assert_eq!(name, "demo-x_prod_r3");
        assert_eq!(parse_instance_project(&name), Some(("demo-x", "prod", 3)));
        for other in ["demo-dev", "a_b", "a_b_c", "a_b_r", "A_b_r1", "a_b_r1_x"] {
            assert_eq!(parse_instance_project(other), None, "{other}");
        }
    }

    fn output(files: &[(&str, &str)]) -> MaterializedOutput {
        MaterializedOutput {
            files: files
                .iter()
                .map(|(path, contents)| OutputFile {
                    path: (*path).into(),
                    contents: (*contents).into(),
                    sensitive: false,
                    preserve: false,
                    moved_from: None,
                })
                .collect(),
            deploy: Vec::new(),
        }
    }

    #[test]
    fn a_render_replaces_its_own_files_and_leaves_the_containers_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("inst");
        write_tree(
            &dir,
            &output(&[("compose.yaml", "v1"), ("modules/old/a.env", "A=1")]),
        )
        .unwrap();

        // What a container leaves behind: on Linux, root-owned files the user can't delete.
        // A read-only directory stands in for that here.
        let data = dir.join("data/postgres");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("PG_VERSION"), "16").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o500)).unwrap();
        }

        write_tree(
            &dir,
            &output(&[("compose.yaml", "v2"), ("modules/new/b.env", "B=2")]),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("compose.yaml")).unwrap(),
            "v2"
        );
        assert!(dir.join("modules/new/b.env").is_file());
        assert!(
            !dir.join("modules/old").exists(),
            "the previous render's stale file and its empty directory are gone"
        );
        assert_eq!(
            std::fs::read_to_string(data.join("PG_VERSION")).unwrap(),
            "16",
            "what the containers wrote stays"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
    }

    #[test]
    fn the_listing_never_reaches_outside_the_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("keep.txt");
        std::fs::write(&outside, "keep").unwrap();
        let dir = tmp.path().join("inst");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(RENDERED_FILE), "../keep.txt\n/etc/hosts\n").unwrap();
        write_tree(&dir, &output(&[("compose.yaml", "v1")])).unwrap();
        assert!(outside.is_file());
    }
}
