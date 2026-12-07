//! The trestle environment host: the one object a front end holds.
//!
//! A [`Host`] owns what hosting an environment needs: the [state store](Store), which keeps
//! workspaces, environments, revisions and instances, the [engine](ComposeEngine) that
//! runs them, and the [machine](toolchain::System) whose tools it calls. The `trestle` CLI
//! builds one, and a desktop app or the host server embeds one.
//!
//! # One API
//!
//! - **One way to build it:** [`Host::builder`] takes the store and the engine, then the
//!   seams a front end fills in ([`HostBuilder`]): its secret sink, its Neon CLI and
//!   [`ProjectDefaults`](neon::ProjectDefaults), its [releases](release::Releases), and the
//!   product's own rules, a [`StartCheck`](run::StartCheck) and a [`ServiceUiFilter`].
//! - **One error:** every operation returns [`Result`], whose [`Error`] has kinds a UI
//!   switches on ([`ErrorKind`]).
//! - **Async when it can block:** an operation that runs a tool or reaches the network is
//!   `async` (and does its blocking work off the runtime's worker threads); one that only
//!   reads or writes the store is not.
//! - **Names:** reads are nouns (`workspaces`, `vars`, `neon_branches`), writes verb a noun
//!   (`create_environment`, `set_vars`, `delete_neon_branch`); ids are strings.
//! - **Types a front end can generate bindings from:** with the `specta` feature, every type
//!   an operation takes or returns derives `specta::Type` (`specta::types()`).
//!
//! `docs/environment-host.md`'s "Host API" lists the operations by area: the contract the host
//! server will serve.
//!
//! - [`deploy`]: the deploy engine behind `trestle deploy`.
//! - [`toolchain`]: the doctor (Docker, Compose, the daemon, the Neon and Databricks CLIs,
//!   `kubectl`, `helm`, `kind`, `PATH`), and finding tools the way an app launched from the
//!   Finder must.
//! - [`databricks`]: the Databricks CLI's profiles and the tokens it mints.
//! - [`kube`]: binding instances to a kube context, and (feature `kubernetes`) running them
//!   there with `helm` and `kubectl`, gated by the doctor's Kubernetes tools.
//! - [`neon`]: binding instances to Neon branches, the projects and branches to pick from,
//!   and a branch's AI Gateway ([`HostBuilder::neon`]).
//! - [`models`]: an environment's Models choice (provider keys, a Databricks profile, the
//!   Neon AI Gateway of its branch), whether each upstream can serve, and how an agent reaches
//!   a running instance's MLflow AI Gateway.
//! - [`state`]: the state store as an environment editor sees it: workspaces, drafts,
//!   commits, revisions, imports and exports, and the change feed that picks up the CLI's
//!   writes ([`Host::state_changes`]).
//! - [`vars`]: the var sets (workspace, environment, draft, this machine's, an instance's) as
//!   `trestle var` and an editor set them, secrets in the host's sink, and an instance's
//!   effective environment as a view shows it ([`Host::effective_view`]).
//! - [`planner`]: the editor's planner, natively: olai-stack-topology's, which the browser's
//!   wasm planner runs too, with an environment on Neon planned from its release.
//! - [`release`]: releases of a distribution: their manifests fetched and checked against
//!   their `SHA256SUMS`, once, for the deploy engine and for planning an environment on Neon,
//!   with the front end's defaults ([`HostBuilder::releases`]).
//! - [`run`]: the instance runner: start, stop, reconcile, logs and `changes()` over
//!   olai-stack-runtime's instances, the secrets a start mints and the keyrings it makes.
//! - [`services`]: the service directory behind `@open-lakehouse/host`: each service's key,
//!   its root on a running instance's gateway or its Neon branch from the host, a container
//!   or a remote site, its UI, and (feature `proxy`) the proxy behind `ServiceBinding.fetch`.
//! - `token_endpoint` (feature `token-endpoint`): those tokens for an instance's
//!   containers, as the Databricks SDK's metadata service.
//! - `testing` (feature `testing`): a fake Databricks CLI and an in-memory keychain.
//!
//! The crate grows one area at a time (see `docs/environment-host.md`): next the host server
//! and its MCP tools.
#![cfg_attr(docsrs, feature(doc_cfg))]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

pub use olai_stack_runtime::ComposeEngine;
pub use olai_stack_state::Store;
/// The contracts the [`deploy`] engine takes: a release's distribution manifest and a deploy
/// repository's `deploy.toml`.
pub use olai_stack_topology::{DeployConfig, DistributionManifest};

pub use error::{Error, ErrorKind, Result};
pub use json::Json;
use olai_stack_runtime::SecretProviders;
use toolchain::{DoctorReport, HostSystem, System};

pub mod databricks;
pub mod deploy;
mod error;
mod json;
pub mod kube;
pub mod models;
pub mod neon;
pub mod planner;
pub mod release;
pub mod run;
pub mod services;
#[cfg(feature = "specta")]
#[cfg_attr(docsrs, doc(cfg(feature = "specta")))]
pub mod specta;
pub mod state;
#[cfg(any(test, feature = "testing"))]
#[cfg_attr(docsrs, doc(cfg(feature = "testing")))]
pub mod testing;
#[cfg(feature = "token-endpoint")]
#[cfg_attr(docsrs, doc(cfg(feature = "token-endpoint")))]
pub mod token_endpoint;
pub mod toolchain;
pub mod vars;

/// Which services get a UI of their own (a window, a tab), by service key: the front end's
/// choice, which [`Host::service_uis`] applies ([`HostBuilder::service_uis`]).
pub type ServiceUiFilter = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// The environment host (see the [crate docs](crate)). Build one with [`Host::builder`].
///
/// Cloning is cheap and shares everything: the store, the engine, the instances and the
/// bindings.
#[derive(Clone)]
pub struct Host {
    store: Arc<Store>,
    engine: Arc<dyn ComposeEngine>,
    system: Arc<dyn System + Send + Sync>,
    #[cfg(feature = "token-endpoint")]
    endpoints: token_endpoint::TokenEndpoints,
    neon: Option<Arc<neon::NeonEnvironments>>,
    run: run::RunConfig,
    instances: Arc<olai_stack_runtime::Instances<run::HostEngine>>,
    releases: Arc<release::Releases>,
    service_uis: Option<ServiceUiFilter>,
    models_api: Arc<dyn neon::gateway::ModelsApi>,
}

/// Builds a [`Host`]: the store and engine it needs, and the seams a front end fills in.
///
/// ```no_run
/// # use std::sync::Arc;
/// # fn build(store: olai_stack_host::Store, engine: Arc<dyn olai_stack_host::ComposeEngine>) {
/// let host = olai_stack_host::Host::builder(store, engine)
///     .start_timeout(olai_stack_host::run::START_TIMEOUT)
///     .build();
/// # }
/// ```
pub struct HostBuilder {
    store: Arc<Store>,
    engine: Arc<dyn ComposeEngine>,
    system: Arc<dyn System + Send + Sync>,
    home: Option<PathBuf>,
    secrets: Option<Arc<dyn neon::SecretSink>>,
    providers: Option<SecretProviders>,
    neon: Option<(
        Arc<dyn olai_stack_runtime::neon::NeonControl>,
        neon::ProjectDefaults,
    )>,
    releases: Option<Arc<release::Releases>>,
    start_check: Option<run::StartCheck>,
    service_uis: Option<ServiceUiFilter>,
    models_api: Option<Arc<dyn neon::gateway::ModelsApi>>,
    start_timeout: Option<Duration>,
    port_probe: bool,
    #[cfg(feature = "token-endpoint")]
    endpoints: Option<token_endpoint::TokenEndpoints>,
    #[cfg(feature = "kubernetes")]
    kube_cli: Option<Arc<dyn kube::KubeCli>>,
}

impl HostBuilder {
    /// Render instances' trees under `home` (`<home>/instances/<id>`), rather than the
    /// directory the store's database is in (`TRESTLE_HOME`).
    pub fn home(mut self, home: impl Into<PathBuf>) -> Self {
        self.home = Some(home.into());
        self
    }

    /// Call the tools of `system` (a fake, in tests) rather than this machine's.
    pub fn system(mut self, system: Arc<dyn System + Send + Sync>) -> Self {
        self.system = system;
        self
    }

    /// Keep secrets in `sink`: the ones a start mints, the keyrings it makes, secret
    /// variables, and the Neon binding's credentials. `providers` resolve instances' secrets
    /// and must read what `sink` writes. Without a sink, a revision that declares a minted
    /// secret or seals under a key doesn't start, and setting a secret fails.
    pub fn secrets(mut self, sink: Arc<dyn neon::SecretSink>, providers: SecretProviders) -> Self {
        self.secrets = Some(sink);
        self.providers = Some(providers);
        self
    }

    /// Bind instances to Neon branches through `control` (the Neon CLI, or a fake), taking a
    /// project for workspaces without one from `defaults`. Credentials' secrets go to the
    /// [`secrets`](Self::secrets) sink.
    pub fn neon(
        mut self,
        control: Arc<dyn olai_stack_runtime::neon::NeonControl>,
        defaults: neon::ProjectDefaults,
    ) -> Self {
        self.neon = Some((control, defaults));
        self
    }

    /// Fetch environments' releases with `releases`, with the front end's
    /// [`ReleaseDefaults`](release::ReleaseDefaults): the release a new environment on Neon is
    /// pinned to, the repository and web origin a pin without them names. Without it, releases come from
    /// GitHub and nothing is pinned for you.
    pub fn releases(mut self, releases: Arc<release::Releases>) -> Self {
        self.releases = Some(releases);
        self
    }

    /// Refuse to start a revision `check` refuses, before anything stops or starts: the
    /// front end's own rules ([`Error::Invalid`]).
    pub fn start_check(mut self, check: run::StartCheck) -> Self {
        self.start_check = Some(check);
        self
    }

    /// List only the services `filter` keeps in [`Host::service_uis`] (by service key): the
    /// ones the front end gives a UI of their own. Every service with a UI, without it.
    pub fn service_uis(mut self, filter: ServiceUiFilter) -> Self {
        self.service_uis = Some(filter);
        self
    }

    /// List the models a Neon AI Gateway serves through `api` (a fake, in tests) rather than
    /// over HTTP ([`HttpModels`](neon::gateway::HttpModels)).
    pub fn models_api(mut self, api: Arc<dyn neon::gateway::ModelsApi>) -> Self {
        self.models_api = Some(api);
        self
    }

    /// Wait at most `timeout` for a start's services to be healthy (Compose's default
    /// without; [`run::START_TIMEOUT`] is a front end's usual limit).
    pub fn start_timeout(mut self, timeout: Duration) -> Self {
        self.start_timeout = Some(timeout);
        self
    }

    /// Don't check that an instance's host ports are free before it starts (a fake engine
    /// binds none).
    pub fn without_port_probe(mut self) -> Self {
        self.port_probe = false;
        self
    }

    /// Serve the Databricks token endpoints from `endpoints` (one reachable from containers,
    /// say: [`TokenEndpoints::with_reach`](token_endpoint::TokenEndpoints::with_reach)), rather
    /// than loopback ones over the builder's [`system`](Self::system).
    #[cfg(feature = "token-endpoint")]
    #[cfg_attr(docsrs, doc(cfg(feature = "token-endpoint")))]
    pub fn token_endpoints(mut self, endpoints: token_endpoint::TokenEndpoints) -> Self {
        self.endpoints = Some(endpoints);
        self
    }

    /// Run instances bound to a kube context with `cli` (a fake, in tests) rather than this
    /// machine's `kubectl` and `helm`.
    #[cfg(feature = "kubernetes")]
    #[cfg_attr(docsrs, doc(cfg(feature = "kubernetes")))]
    pub fn kube_cli(mut self, cli: Arc<dyn kube::KubeCli>) -> Self {
        self.kube_cli = Some(cli);
        self
    }

    /// The host.
    pub fn build(self) -> Host {
        let store = self.store;
        let home = self.home.unwrap_or_else(|| {
            store
                .path()
                .parent()
                .map_or_else(|| PathBuf::from("."), PathBuf::from)
        });
        let mut run = run::RunConfig::new(home);
        run.secrets = self.secrets.clone();
        if let Some(providers) = self.providers {
            run.providers = providers;
        }
        run.start_check = self.start_check;
        run.wait_timeout = self.start_timeout;
        run.port_probe = self.port_probe;
        #[cfg(feature = "kubernetes")]
        {
            run.kube_cli =
                Some(self.kube_cli.unwrap_or_else(|| {
                    Arc::new(kube::SystemKubeCli::new(Arc::clone(&self.system)))
                }));
        }
        #[cfg(feature = "token-endpoint")]
        let endpoints = self
            .endpoints
            .unwrap_or_else(|| token_endpoint::TokenEndpoints::new(Arc::clone(&self.system)));
        let neon = self.neon.map(|(control, defaults)| {
            let sink = self
                .secrets
                .unwrap_or_else(|| Arc::new(neon::NoSecrets) as Arc<dyn neon::SecretSink>);
            Arc::new(neon::NeonEnvironments::new(
                Arc::clone(&store),
                control,
                sink,
                defaults,
            ))
        });
        let instances = Arc::new(run::build_instances(
            &store,
            &self.engine,
            &run,
            neon.as_ref(),
            #[cfg(feature = "token-endpoint")]
            &endpoints,
        ));
        Host {
            store,
            engine: self.engine,
            system: self.system,
            #[cfg(feature = "token-endpoint")]
            endpoints,
            neon,
            run,
            instances,
            releases: self
                .releases
                .unwrap_or_else(|| Arc::new(release::Releases::default())),
            service_uis: self.service_uis,
            models_api: self
                .models_api
                .unwrap_or_else(|| Arc::new(neon::gateway::HttpModels::default())),
        }
    }
}

impl Host {
    /// Start building a host over `store`, running environments on `engine`, calling this
    /// machine's tools.
    pub fn builder(store: impl Into<Arc<Store>>, engine: Arc<dyn ComposeEngine>) -> HostBuilder {
        HostBuilder {
            store: store.into(),
            engine,
            system: Arc::new(HostSystem),
            home: None,
            secrets: None,
            providers: None,
            neon: None,
            releases: None,
            start_check: None,
            service_uis: None,
            models_api: None,
            start_timeout: None,
            port_probe: true,
            #[cfg(feature = "token-endpoint")]
            endpoints: None,
            #[cfg(feature = "kubernetes")]
            kube_cli: None,
        }
    }

    /// Where environments' releases come from ([`HostBuilder::releases`]).
    pub fn releases(&self) -> &Arc<release::Releases> {
        &self.releases
    }

    /// Whether the host binds Neon branches ([`HostBuilder::neon`]).
    pub fn has_neon(&self) -> bool {
        self.neon.is_some()
    }

    pub(crate) fn neon_binding(&self) -> Result<&Arc<neon::NeonEnvironments>> {
        self.neon.as_ref().ok_or(Error::NoNeon)
    }

    /// The state store, for what the host has no operation for (a front end's own tables).
    pub fn store(&self) -> &Arc<Store> {
        &self.store
    }

    /// The engine environments run on.
    pub fn engine(&self) -> &Arc<dyn ComposeEngine> {
        &self.engine
    }

    /// The doctor's report on this machine, with the running instances whose Databricks
    /// profile can't mint tokens. It runs the tools, off the async runtime's worker threads.
    pub async fn doctor(&self) -> DoctorReport {
        let host = self.clone();
        tokio::task::spawn_blocking(move || host.doctor_blocking())
            .await
            .unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()))
    }

    fn doctor_blocking(&self) -> DoctorReport {
        #[allow(unused_mut)]
        let mut report = toolchain::doctor(self.system.as_ref());
        #[cfg(feature = "token-endpoint")]
        {
            report.databricks_problems = self.endpoints.problems();
        }
        report
    }

    /// The Databricks CLI's profiles, sorted by name.
    pub async fn databricks_profiles(&self) -> Result<Vec<databricks::DatabricksProfile>> {
        let system = Arc::clone(&self.system);
        error::blocking(move || Ok(databricks::list_profiles(system.as_ref())?)).await
    }

    /// The token endpoints of the instances that take their models from a Databricks
    /// profile.
    #[cfg(feature = "token-endpoint")]
    #[cfg_attr(docsrs, doc(cfg(feature = "token-endpoint")))]
    pub fn token_endpoints(&self) -> &token_endpoint::TokenEndpoints {
        &self.endpoints
    }
}

/// What the crate's tests change on a host they built (a fixture's), as the builder would have.
#[cfg(test)]
impl Host {
    pub(crate) fn with_neon(
        mut self,
        control: Arc<dyn olai_stack_runtime::neon::NeonControl>,
        secrets: Arc<dyn neon::SecretSink>,
        defaults: neon::ProjectDefaults,
    ) -> Self {
        self.neon = Some(Arc::new(neon::NeonEnvironments::new(
            Arc::clone(&self.store),
            control,
            secrets,
            defaults,
        )));
        self.rebuild()
    }

    pub(crate) fn with_secrets(
        mut self,
        sink: Arc<dyn neon::SecretSink>,
        providers: SecretProviders,
    ) -> Self {
        self.run.secrets = Some(sink);
        self.run.providers = providers;
        self.rebuild()
    }

    pub(crate) fn with_start_check(mut self, check: run::StartCheck) -> Self {
        self.run.start_check = Some(check);
        self
    }

    pub(crate) fn with_releases(mut self, releases: Arc<release::Releases>) -> Self {
        self.releases = releases;
        self
    }

    #[cfg(feature = "token-endpoint")]
    pub(crate) fn with_token_endpoints(
        mut self,
        endpoints: token_endpoint::TokenEndpoints,
    ) -> Self {
        self.endpoints = endpoints;
        self.rebuild()
    }

    pub(crate) fn with_models_api(mut self, api: Arc<dyn neon::gateway::ModelsApi>) -> Self {
        self.models_api = api;
        self
    }

    fn rebuild(mut self) -> Self {
        self.instances = Arc::new(run::build_instances(
            &self.store,
            &self.engine,
            &self.run,
            self.neon.as_ref(),
            #[cfg(feature = "token-endpoint")]
            &self.endpoints,
        ));
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use olai_stack_runtime::FakeEngine;

    #[test]
    fn a_host_holds_its_store_and_engine() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.db")).unwrap();
        let engine: Arc<dyn ComposeEngine> = Arc::new(FakeEngine::default());
        let host = Host::builder(store, engine.clone()).build();
        assert!(Arc::ptr_eq(host.engine(), &engine));
        assert!(host.store().workspaces().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_host_asks_its_system_for_profiles_and_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.db")).unwrap();
        let cli = testing::FakeCli::new();
        cli.answer(
            "auth profiles --skip-validate -o json",
            testing::ok(r#"{"profiles":[{"name":"work","host":"dbc-1.cloud.databricks.com"}]}"#),
        );
        cli.token("work", "dapi-secret", "2026-11-18T18:00:26+01:00");
        let host = Host::builder(store, Arc::new(FakeEngine::default()))
            .system(Arc::new(cli))
            .build();
        let profiles = host.databricks_profiles().await.unwrap();
        assert_eq!(profiles[0].host, "https://dbc-1.cloud.databricks.com");
        assert_eq!(
            databricks::token(host.system.as_ref(), "work")
                .unwrap()
                .access_token,
            "dapi-secret"
        );
        let report = host.doctor().await;
        assert!(matches!(report.databricks, toolchain::Tool::Broken { .. }));
        assert!(report.databricks_problems.is_empty());
    }

    #[tokio::test]
    async fn a_host_binds_neon_branches_over_its_own_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("state.db")).unwrap());
        let ws = store.create_workspace("local", false).unwrap();
        let without = Host::builder(Arc::clone(&store), Arc::new(FakeEngine::default())).build();
        assert!(!without.has_neon());
        assert_eq!(
            without.neon_branches(&ws.id.0, None).await.unwrap_err(),
            Error::NoNeon
        );
        let fake = Arc::new(olai_stack_runtime::neon::FakeNeon::new("p"));
        let host = Host::builder(Arc::clone(&store), Arc::new(FakeEngine::default()))
            .neon(
                fake,
                neon::ProjectDefaults {
                    env_var: None,
                    fallback: Some("p".into()),
                },
            )
            .build();
        let branches = host.neon_branches(&ws.id.0, None).await.unwrap();
        assert_eq!(branches.project_id, "p");
        assert_eq!(branches.branches[0].name, "main");
    }

    #[tokio::test]
    async fn the_neon_binding_keeps_credentials_in_the_hosts_one_sink() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("state.db")).unwrap());
        let sink = Arc::new(testing::MemorySecrets::default());
        let host = Host::builder(Arc::clone(&store), Arc::new(FakeEngine::default()))
            .secrets(
                sink.clone(),
                SecretProviders::new().with(testing::MemoryProvider(sink.clone())),
            )
            .neon(
                Arc::new(olai_stack_runtime::neon::FakeNeon::new("p")),
                neon::ProjectDefaults::default(),
            )
            .build();
        // The binding writes through the same sink the vars do: one keychain, not two.
        let neon = host.neon_binding().unwrap();
        assert!(std::ptr::eq(
            neon.secret_sink() as *const dyn neon::SecretSink as *const u8,
            Arc::as_ptr(&sink) as *const u8
        ));
        assert!(std::ptr::eq(
            host.run.secrets.as_deref().unwrap() as *const dyn neon::SecretSink as *const u8,
            Arc::as_ptr(&sink) as *const u8
        ));
    }
}
