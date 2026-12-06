//! The module [`Catalog`]: the set of modules a planner can select from, plus the
//! capability → module index that powers capability-based selection.
//!
//! A catalog is just a collection of [`Module`]s with two derived lookups: by id,
//! and by the capability each module declares it
//! [`provides`](crate::Module::provider_of). The planner resolves a selection
//! (direct module ids, or capabilities mapped through the index) against a catalog.
//!
//! Two ways to build one:
//!
//! - [`baseline_catalog`] — an inlined, pure baseline built in Rust (the common
//!   local-Lakehouse modules), always available with no I/O and no YAML dependency.
//! - `Catalog::from_manifests` (the `catalog` feature) / [`Catalog::merge`] — assemble from
//!   [`crate::DataModule`] values authored as YAML (a `module.yaml` per module
//!   directory) and overlay them onto the baseline. Parsing YAML is the feature-gated
//!   `catalog` concern, kept out of the pure core; on-disk *discovery* (walking a directory
//!   tree) is left to the consumer, which already owns embedding/IO. A YAML manifest is
//!   always a passive `DataModule`; a logic module (one with a hand-written
//!   [`Module`] impl) lives in code, not a manifest.

use std::collections::BTreeMap;
use std::sync::Arc;

#[cfg(any(feature = "catalog", test))]
use crate::catalog::module::DataModule;
use crate::catalog::module::{Module, ModuleId};

pub mod app;
pub(crate) mod baseline;
pub(crate) mod charts;
pub mod credentials;
pub mod deploy;
pub(crate) mod images;
pub mod module;

pub use baseline::{
    DATA_ROOT_DEFAULT, DATA_ROOT_VAR, HOST_PORT_VAR_PREFIX, baseline_catalog,
    baseline_catalog_with, baseline_selection,
};

/// A set of modules to plan against, with id and capability indexes.
///
/// Modules are held as `Arc<dyn Module>` so the catalog is cheap to clone and a module can be
/// either a data-authored [`crate::DataModule`] or a hand-written logic type — the
/// catalog treats them uniformly through the [`Module`] trait.
#[derive(Clone, Default)]
pub struct Catalog {
    modules: Vec<Arc<dyn Module>>,
    /// Default provider per resource role, the deterministic tie-break the planner
    /// uses when a role has more than one provider and neither a demand pin nor a
    /// `PlanCtx` preference selects one. (Role → provider module id.)
    default_provider: BTreeMap<String, ModuleId>,
}

impl std::fmt::Debug for Catalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Catalog")
            .field(
                "modules",
                &crate::catalog::module::module_ids(&self.modules),
            )
            .field("default_provider", &self.default_provider)
            .finish()
    }
}

impl Catalog {
    /// An empty catalog.
    pub fn new() -> Self {
        Catalog::default()
    }

    /// Build a catalog from an explicit list of modules (last id wins on duplicate).
    pub fn from_modules(modules: impl IntoIterator<Item = Arc<dyn Module>>) -> Self {
        let mut cat = Catalog::new();
        for m in modules {
            cat.insert(m);
        }
        cat
    }

    /// Insert (or replace, by id) a single module.
    pub fn insert(&mut self, module: Arc<dyn Module>) {
        if let Some(slot) = self.modules.iter_mut().find(|m| m.id() == module.id()) {
            *slot = module;
        } else {
            self.modules.push(module);
        }
    }

    /// Overlay `other` onto `self`, replacing any module whose id matches and adding
    /// the rest. Returns `self` for chaining. This is how on-disk modules extend or
    /// override the inlined baseline.
    pub fn merge(mut self, other: Catalog) -> Self {
        for m in other.modules {
            self.insert(m);
        }
        // Overlay defaults too — a later catalog can override a role's default provider.
        for (role, provider) in other.default_provider {
            self.default_provider.insert(role, provider);
        }
        self
    }

    /// All modules in the catalog, in insertion order.
    pub fn modules(&self) -> &[Arc<dyn Module>] {
        &self.modules
    }

    /// Look up a module by id.
    pub fn get(&self, id: &ModuleId) -> Option<&Arc<dyn Module>> {
        self.modules.iter().find(|m| m.id() == id)
    }

    /// The ids of modules that declare they provide `capability` (via
    /// [`provider_of`](crate::Module::provider_of)), in catalog order.
    ///
    /// This is the capability → module index: capability-based selection maps each
    /// requested capability to its provider module(s) here, then resolves the union.
    pub fn providers_of(&self, capability: &str) -> Vec<&ModuleId> {
        self.modules
            .iter()
            .filter(|m| m.provider_of() == Some(capability))
            .map(|m| m.id())
            .collect()
    }

    /// The ids of modules that provision `resource_kind` (declare it under
    /// [`Provides::resource_kinds`](crate::Provides::resource_kinds)), in catalog
    /// order. This is the resource index the planner uses to auto-provision a provider
    /// for a [`ResourceDemand`](crate::ResourceDemand).
    pub fn providers_for(&self, resource_kind: &str) -> Vec<&ModuleId> {
        self.modules
            .iter()
            .filter(|m| m.provides().resource_kinds.contains_key(resource_kind))
            .map(|m| m.id())
            .collect()
    }

    /// Declare the default provider for a resource role (builder-style; returns `self`).
    /// The planner uses this as the final tie-break when a role has multiple providers
    /// and no pin/preference selects one.
    pub fn with_default_provider(
        mut self,
        role: impl Into<String>,
        provider: impl Into<ModuleId>,
    ) -> Self {
        self.default_provider.insert(role.into(), provider.into());
        self
    }

    /// The declared default provider for `role`, if any.
    pub fn default_provider_for(&self, role: &str) -> Option<&ModuleId> {
        self.default_provider.get(role)
    }

    /// Parse and assemble a catalog from a sequence of module-manifest YAML strings.
    ///
    /// Each element is the text of one module manifest (a `module.yaml`), a single
    /// [`DataModule`] document — the passive, data-authored module shape (a `module.yaml`
    /// cannot express a logic module's Rust). The pure core can construct
    /// [`baseline_catalog`] without this; YAML parsing is gated behind the `catalog`
    /// feature so the core stays free of `serde_yaml`.
    #[cfg(feature = "catalog")]
    pub fn from_manifests<'a>(
        manifests: impl IntoIterator<Item = &'a str>,
    ) -> Result<Catalog, serde_yaml::Error> {
        let mut cat = Catalog::new();
        for text in manifests {
            let module: DataModule = serde_yaml::from_str(text)?;
            cat.insert(Arc::new(module));
        }
        Ok(cat)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn baseline_has_the_default_lakehouse_modules() {
        let cat = baseline_catalog();
        for id in ["envoy", "postgres", "rustfs", "mlflow", "unity-catalog-oss"] {
            assert!(cat.get(&id.into()).is_some(), "baseline missing {id}");
        }
    }

    #[test]
    fn capability_index_maps_provider_of() {
        let cat = baseline_catalog();
        assert_eq!(
            cat.providers_of("experiment_tracking"),
            vec![
                &ModuleId::from("mlflow"),
                &ModuleId::from("databricks-mlflow")
            ]
        );
        assert_eq!(
            cat.providers_of("data_catalog"),
            vec![
                &ModuleId::from("unity-catalog-oss"),
                &ModuleId::from("unity-catalog-rs"),
                &ModuleId::from("databricks-unity-catalog")
            ]
        );
    }

    #[cfg(feature = "catalog")]
    #[test]
    fn manifest_model_ref_round_trips() {
        let cat = Catalog::from_manifests(["id: probe\nmodel: lakehouse.catalog\n"]).unwrap();
        let probe = cat.get(&"probe".into()).unwrap();
        assert_eq!(probe.model(), Some("lakehouse.catalog"));

        let bare = Catalog::from_manifests(["id: bare\n"]).unwrap();
        assert_eq!(bare.get(&"bare".into()).unwrap().model(), None);
    }

    #[cfg(feature = "catalog")]
    #[test]
    fn manifest_rejects_a_malformed_model_ref() {
        for bad in ["unity-catalog-oss", "lakehouse..table", "9lives", ""] {
            let err = Catalog::from_manifests([format!("id: probe\nmodel: '{bad}'\n").as_str()])
                .err()
                .unwrap_or_else(|| panic!("`{bad}` was accepted"));
            assert!(err.to_string().contains("invalid model ref"), "{err}");
        }
    }

    #[test]
    fn merge_overlays_by_id_without_duplicating() {
        // Overlay a same-id module (a data module carrying a new summary) onto the baseline.
        let overlay = DataModule {
            id: "envoy".into(),
            model: None,
            display_name: None,
            summary: Some("overridden".into()),
            category: None,
            provider_of: None,
            requires: vec![],
            conflicts_with: vec![],
            needs: vec![],
            service_specs: vec![],
            provides: Default::default(),
            knobs: vec![],
            renders: crate::RenderSpec::default().for_compose(),
        };
        let cat =
            baseline_catalog().merge(Catalog::from_modules(
                [Arc::new(overlay) as Arc<dyn Module>],
            ));
        assert_eq!(
            cat.get(&"envoy".into()).unwrap().summary(),
            Some("overridden")
        );
        assert_eq!(
            cat.modules()
                .iter()
                .filter(|m| m.id().as_str() == "envoy")
                .count(),
            1
        );
    }
}
