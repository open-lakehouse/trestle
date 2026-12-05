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
//! - `token_endpoint` (feature `token-endpoint`): those tokens for an instance's
//!   containers, as the Databricks SDK's metadata service.
//! - `testing` (feature `testing`): a fake Databricks CLI.
//!
//! The crate grows one area at a time (see `docs/environment-host.md`): next the Neon
//! binding, the instance runner, models and gateways, and the service directory and proxy.
#![cfg_attr(docsrs, feature(doc_cfg))]

use std::sync::Arc;

pub use olai_stack_runtime::ComposeEngine;
pub use olai_stack_state::Store;
/// The contracts the [`deploy`] engine takes: a release's distribution manifest and a deploy
/// repository's `deploy.toml`.
pub use olai_stack_topology::{DeployConfig, DistributionManifest};

use toolchain::{DoctorReport, HostSystem, System};

pub mod databricks;
pub mod deploy;
#[cfg(any(test, feature = "testing"))]
#[cfg_attr(docsrs, doc(cfg(feature = "testing")))]
pub mod testing;
#[cfg(feature = "token-endpoint")]
#[cfg_attr(docsrs, doc(cfg(feature = "token-endpoint")))]
pub mod token_endpoint;
pub mod toolchain;

/// The environment host (see the [crate docs](crate)).
pub struct Host {
    store: Store,
    engine: Arc<dyn ComposeEngine>,
    system: Arc<dyn System + Send + Sync>,
    #[cfg(feature = "token-endpoint")]
    endpoints: token_endpoint::TokenEndpoints,
}

impl Host {
    /// A host over `store`, running environments on `engine`, calling this machine's tools.
    pub fn new(store: Store, engine: Arc<dyn ComposeEngine>) -> Self {
        Self::with_system(store, engine, Arc::new(HostSystem))
    }

    /// A host calling the tools of `system` (a fake, in tests).
    pub fn with_system(
        store: Store,
        engine: Arc<dyn ComposeEngine>,
        system: Arc<dyn System + Send + Sync>,
    ) -> Self {
        Host {
            store,
            engine,
            #[cfg(feature = "token-endpoint")]
            endpoints: token_endpoint::TokenEndpoints::new(Arc::clone(&system)),
            system,
        }
    }

    /// The state store.
    pub fn store(&self) -> &Store {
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
}
