//! The trestle environment host: the one object a front end holds.
//!
//! A [`Host`] owns what hosting an environment needs: the [state store](Store), which keeps
//! workspaces, environments, revisions and instances, and the [engine](ComposeEngine) that
//! runs them. The `trestle` CLI builds one, and a desktop app or the host server embeds one.
//!
//! The crate grows one area at a time (see `docs/environment-host.md`): the [`deploy`]
//! engine, then the toolchain doctor, the site bindings (Neon, Databricks, Kubernetes), the
//! instance runner, models and gateways, and the service directory and proxy.
#![cfg_attr(docsrs, feature(doc_cfg))]

use std::sync::Arc;

pub use olai_stack_runtime::ComposeEngine;
pub use olai_stack_state::Store;
/// The contracts the [`deploy`] engine takes: a release's distribution manifest and a deploy
/// repository's `deploy.toml`.
pub use olai_stack_topology::{DeployConfig, DistributionManifest};

pub mod deploy;

/// The environment host (see the [crate docs](crate)).
pub struct Host {
    store: Store,
    engine: Arc<dyn ComposeEngine>,
}

impl Host {
    /// A host over `store`, running environments on `engine`.
    pub fn new(store: Store, engine: Arc<dyn ComposeEngine>) -> Self {
        Host { store, engine }
    }

    /// The state store.
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// The engine environments run on.
    pub fn engine(&self) -> &Arc<dyn ComposeEngine> {
        &self.engine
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
}
