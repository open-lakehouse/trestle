//! The trestle environment host: the one object a front end holds.
//!
//! A [`Host`] owns what hosting an environment needs: the [state store](Store), which keeps
//! workspaces, environments, revisions and instances, the [engine](ComposeEngine) that
//! runs them, and the [machine](toolchain::System) whose tools it calls. The `trestle` CLI
//! builds one, and a desktop app or the host server embeds one.
//!
//! - [`deploy`]: the deploy engine behind `trestle deploy`.
//! - [`toolchain`]: the doctor (Docker, Compose, the daemon, the Neon and Databricks CLIs,
//!   `kubectl`, `helm`, `kind`, `PATH`), and finding tools the way an app launched from the
//!   Finder must.
//! - [`databricks`]: the Databricks CLI's profiles and the tokens it mints.
//! - [`kube`]: binding instances to a kube context, and (feature `kubernetes`) running them
//!   there with `helm` and `kubectl`, gated by the doctor's Kubernetes tools.
//! - [`neon`]: binding instances to Neon branches, the projects and branches to pick from,
//!   and a branch's AI Gateway ([`Host::with_neon`]).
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
//!   with the front end's defaults ([`Host::with_releases`]).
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

pub use olai_stack_runtime::ComposeEngine;
pub use olai_stack_state::Store;
/// The contracts the [`deploy`] engine takes: a release's distribution manifest and a deploy
/// repository's `deploy.toml`.
pub use olai_stack_topology::{DeployConfig, DistributionManifest};

pub use json::Json;
use toolchain::{DoctorReport, HostSystem, System};

pub mod databricks;
pub mod deploy;
mod json;
pub mod kube;
pub mod models;
pub mod neon;
pub mod planner;
pub mod release;
pub mod run;
pub mod services;
pub mod state;
#[cfg(any(test, feature = "testing"))]
#[cfg_attr(docsrs, doc(cfg(feature = "testing")))]
pub mod testing;
#[cfg(feature = "token-endpoint")]
#[cfg_attr(docsrs, doc(cfg(feature = "token-endpoint")))]
pub mod token_endpoint;
pub mod toolchain;
pub mod vars;

/// The environment host (see the [crate docs](crate)).
pub struct Host {
    store: Arc<Store>,
    engine: Arc<dyn ComposeEngine>,
    system: Arc<dyn System + Send + Sync>,
    #[cfg(feature = "token-endpoint")]
    endpoints: token_endpoint::TokenEndpoints,
    neon: Option<Arc<neon::NeonEnvironments>>,
    run: run::RunConfig,
    instances: olai_stack_runtime::Instances<run::HostEngine>,
    releases: Arc<release::Releases>,
}

impl Host {
    /// A host over `store`, running environments on `engine`, calling this machine's tools.
    /// Instances render under the directory the store's database is in (`TRESTLE_HOME`);
    /// [`with_home`](Self::with_home) puts them elsewhere.
    pub fn new(store: impl Into<Arc<Store>>, engine: Arc<dyn ComposeEngine>) -> Self {
        Self::with_system(store, engine, Arc::new(HostSystem))
    }

    /// A host calling the tools of `system` (a fake, in tests).
    pub fn with_system(
        store: impl Into<Arc<Store>>,
        engine: Arc<dyn ComposeEngine>,
        system: Arc<dyn System + Send + Sync>,
    ) -> Self {
        let store: Arc<Store> = store.into();
        let home = store
            .path()
            .parent()
            .map_or_else(|| PathBuf::from("."), PathBuf::from);
        #[allow(unused_mut)]
        let mut run = run::RunConfig::new(home);
        #[cfg(feature = "kubernetes")]
        {
            run.kube_cli = Some(Arc::new(kube::SystemKubeCli::new(Arc::clone(&system))));
        }
        #[cfg(feature = "token-endpoint")]
        let endpoints = token_endpoint::TokenEndpoints::new(Arc::clone(&system));
        let instances = run::build_instances(
            &store,
            &engine,
            &run,
            None,
            #[cfg(feature = "token-endpoint")]
            &endpoints,
        );
        Host {
            store,
            engine,
            #[cfg(feature = "token-endpoint")]
            endpoints,
            system,
            neon: None,
            run,
            instances,
            releases: Arc::new(release::Releases::default()),
        }
    }

    /// The host, rendering instances' trees under `home` (`<home>/instances/<id>`).
    pub fn with_home(mut self, home: impl Into<PathBuf>) -> Self {
        self.run.home = home.into();
        self.rebuild();
        self
    }

    /// The host, serving the Databricks token endpoints from `endpoints` (one reachable from
    /// containers, say: [`TokenEndpoints::with_reach`](token_endpoint::TokenEndpoints::with_reach)).
    #[cfg(feature = "token-endpoint")]
    #[cfg_attr(docsrs, doc(cfg(feature = "token-endpoint")))]
    pub fn with_token_endpoints(mut self, endpoints: token_endpoint::TokenEndpoints) -> Self {
        self.endpoints = endpoints;
        self.rebuild();
        self
    }

    /// The host, binding instances to Neon branches through `control` (the Neon CLI, or a
    /// fake), keeping credentials' secrets in `secrets`, and taking a project for workspaces
    /// without one from `defaults`.
    pub fn with_neon(
        self,
        control: Arc<dyn olai_stack_runtime::neon::NeonControl>,
        secrets: Arc<dyn neon::SecretSink>,
        defaults: neon::ProjectDefaults,
    ) -> Self {
        let neon = Arc::new(neon::NeonEnvironments::new(
            Arc::clone(&self.store),
            control,
            secrets,
            defaults,
        ));
        self.with_neon_environments(neon)
    }

    /// The host, binding instances to Neon branches through `neon`, a binding the front end
    /// holds too (over the same store).
    pub fn with_neon_environments(mut self, neon: Arc<neon::NeonEnvironments>) -> Self {
        self.neon = Some(neon);
        self.rebuild();
        self
    }

    /// The host, running instances bound to a kube context with `cli` (a fake, in tests)
    /// rather than this machine's `kubectl` and `helm`.
    #[cfg(feature = "kubernetes")]
    #[cfg_attr(docsrs, doc(cfg(feature = "kubernetes")))]
    pub fn with_kube_cli(mut self, cli: Arc<dyn kube::KubeCli>) -> Self {
        self.run.kube_cli = Some(cli);
        self.rebuild();
        self
    }

    /// The host, fetching environments' releases with `releases` (with the front end's
    /// [`ReleaseDefaults`](release::ReleaseDefaults): the release a new environment on Neon is
    /// pinned to, the repository a pin without one names). Without it, releases come from
    /// GitHub and nothing is pinned for you.
    pub fn with_releases(mut self, releases: Arc<release::Releases>) -> Self {
        self.releases = releases;
        self
    }

    /// Where environments' releases come from ([`with_releases`](Self::with_releases)).
    pub fn releases(&self) -> &Arc<release::Releases> {
        &self.releases
    }

    /// The Neon binding, if the host has one ([`with_neon`](Self::with_neon)).
    pub fn neon(&self) -> Option<&Arc<neon::NeonEnvironments>> {
        self.neon.as_ref()
    }

    /// The state store.
    pub fn store(&self) -> &Arc<Store> {
        &self.store
    }

    /// The engine environments run on.
    pub fn engine(&self) -> &Arc<dyn ComposeEngine> {
        &self.engine
    }

    /// The machine whose tools the host calls.
    pub fn system(&self) -> &Arc<dyn System + Send + Sync> {
        &self.system
    }

    /// The doctor's report on this machine, with the running instances whose Databricks
    /// profile can't mint tokens. It runs the tools, so call it off an async runtime's
    /// worker threads.
    pub fn doctor(&self) -> DoctorReport {
        #[allow(unused_mut)]
        let mut report = toolchain::doctor(self.system.as_ref());
        #[cfg(feature = "token-endpoint")]
        {
            report.databricks_problems = self.endpoints.problems();
        }
        report
    }

    /// The Databricks CLI's profiles, sorted by name.
    pub fn databricks_profiles(
        &self,
    ) -> Result<Vec<databricks::DatabricksProfile>, databricks::Error> {
        databricks::list_profiles(self.system.as_ref())
    }

    /// A token for the Databricks CLI profile `profile`.
    pub fn databricks_token(&self, profile: &str) -> Result<databricks::Token, databricks::Error> {
        databricks::token(self.system.as_ref(), profile)
    }

    /// The token endpoints of the instances that take their models from a Databricks
    /// profile.
    #[cfg(feature = "token-endpoint")]
    #[cfg_attr(docsrs, doc(cfg(feature = "token-endpoint")))]
    pub fn token_endpoints(&self) -> &token_endpoint::TokenEndpoints {
        &self.endpoints
    }

    /// The runtime source an instance binds to for its token endpoint's URL
    /// ([`token_endpoint::SOURCE`]).
    #[cfg(feature = "token-endpoint")]
    #[cfg_attr(docsrs, doc(cfg(feature = "token-endpoint")))]
    pub fn profile_source(&self) -> token_endpoint::ProfileSource {
        token_endpoint::ProfileSource::new(self.endpoints.clone())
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
        let host = Host::new(store, engine.clone());
        assert!(Arc::ptr_eq(host.engine(), &engine));
        assert!(host.store().workspaces().unwrap().is_empty());
    }

    #[test]
    fn a_host_asks_its_system_for_profiles_and_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.db")).unwrap();
        let cli = testing::FakeCli::new();
        cli.answer(
            "auth profiles --skip-validate -o json",
            testing::ok(r#"{"profiles":[{"name":"work","host":"dbc-1.cloud.databricks.com"}]}"#),
        );
        cli.token("work", "dapi-secret", "2026-11-18T18:00:26+01:00");
        let host = Host::with_system(store, Arc::new(FakeEngine::default()), Arc::new(cli));
        let profiles = host.databricks_profiles().unwrap();
        assert_eq!(profiles[0].host, "https://dbc-1.cloud.databricks.com");
        assert_eq!(
            host.databricks_token("work").unwrap().access_token,
            "dapi-secret"
        );
        let report = host.doctor();
        assert!(matches!(report.databricks, toolchain::Tool::Broken { .. }));
        assert!(report.databricks_problems.is_empty());
    }

    #[tokio::test]
    async fn a_host_binds_neon_branches_over_its_own_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("state.db")).unwrap());
        let host = Host::new(Arc::clone(&store), Arc::new(FakeEngine::default()));
        assert!(host.neon().is_none());
        let ws = store.create_workspace("local", false).unwrap();
        let fake = Arc::new(olai_stack_runtime::neon::FakeNeon::new("p"));
        let host = host.with_neon(
            fake,
            Arc::new(testing::MemorySecrets::default()),
            neon::ProjectDefaults {
                env_var: None,
                fallback: Some("p".into()),
            },
        );
        let neon = host.neon().unwrap();
        let branches = neon.branches(&ws.id.0, None).await.unwrap();
        assert_eq!(branches.project_id, "p");
        assert_eq!(branches.branches[0].name, "main");
    }
}
