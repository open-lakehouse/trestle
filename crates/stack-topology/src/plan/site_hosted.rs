//! **Site-hosted modules**: a service module the environment reaches on a site instead of
//! running it: as a function (a Neon Function on the branch it is bound to) or as an app (a
//! Databricks App in its workspace).
//!
//! A module that can run as one says so with [`Provides::function`] (its slug) or
//! [`Provides::app`] (its [`AppSpec`](crate::AppSpec)). When the selection's
//! [`hosted`](super::Selection::hosted) entry for it is a [`HostedConnection::Function`] or a
//! [`HostedConnection::App`], the planner plans against a catalog in which the module is
//! wrapped in a [`SiteHosted`]: the same id, services, knobs and client environment, so
//! everything that refers to it (a `stack.has("unity-catalog-oss")` check, a client value naming
//! its endpoint) still does, but hosted like any [hosted provider](super::hosted). Nothing of
//! it renders: no compose service, no helpers, and no module it requires. Its services are
//! reached at the function's or the app's URL, and the gateway fronts them there like a local
//! service's (see [`route`](super::route)).
//!
//! A function brings its own storage, so it demands nothing. An app is granted its database by
//! the workspace (an app resource), so it keeps its `relational_db` demand when its
//! [`AppSpec::database`](crate::AppSpec::database) is set, and the planner checks that the
//! provider is a Lakebase database on the app's workspace.
//!
//! What it calls is still checked, though: its platform-feature integrations, the APIs it
//! consumes, the modules it would require ([`Module::remote_requires`]) and its deployment's
//! variables must all be in reach of where it runs (see [`reach`](super::reach)).
//!
//! What a function would demand as a container is kept as [`Provides::function_uses`]: the
//! environment graph draws it as uses edges to the stack's Neon-hosted providers (the branch's
//! Postgres), which is where the function finds it.
//!
//! [`HostedConnection::Function`]: crate::HostedConnection::Function
//! [`HostedConnection::App`]: crate::HostedConnection::App

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;

use super::{PlanError, Selection};
use crate::catalog::Catalog;
use crate::catalog::deploy::{DeployPhase, DeployStepSpec};
use crate::catalog::module::{
    ClientValue, HelperService, Knob, KnobRejection, Module, ModuleId, Provides, RenderSpec,
    ResolvedKnobs, ResourceDemand, StackFacts,
};
use crate::model::role::{Role, ServiceSpec};
use crate::plan::hosted::HostedKind;
use crate::target::TargetId;

/// The catalog to plan `selection` against: `catalog` with every module the selection hosts
/// as a function or an app wrapped in a [`SiteHosted`], or `None` when it hosts none.
///
/// A function entry for a module that can't run as one (no [`Provides::function`]), an app
/// entry for one that can't run as an app (no valid [`Provides::app`]), or an entry for a
/// module that isn't in the catalog, is a [`PlanError::InvalidHosted`].
pub(super) fn host_on_sites(
    selection: &Selection,
    catalog: &Catalog,
) -> Result<Option<Catalog>, PlanError> {
    let mut hosted = None;
    for (id, resource) in &selection.hosted {
        let kind = resource.connection.kind();
        if !kind.hosts_module() {
            continue;
        }
        let invalid = |reason: &str| PlanError::InvalidHosted {
            module: id.clone(),
            reason: reason.into(),
        };
        let module = catalog
            .get(id)
            .ok_or_else(|| invalid("no such module in the catalog"))?;
        match kind {
            HostedKind::Function if module.provides().function.is_none() => {
                return Err(invalid("it can't run as a function"));
            }
            HostedKind::App => match &module.provides().app {
                None => return Err(invalid("it can't run as a Databricks App")),
                Some(app) if !app.has_valid_name() => {
                    return Err(invalid(&format!(
                        "its app name `{}` isn't 2 to 30 lowercase letters, digits and `-`",
                        app.name
                    )));
                }
                Some(_) => {}
            },
            _ => {}
        }
        hosted
            .get_or_insert_with(|| catalog.clone())
            .insert(Arc::new(SiteHosted::new(Arc::clone(module), kind)));
    }
    Ok(hosted)
}

/// A service module hosted on a site (see the [module docs](self)).
pub(crate) struct SiteHosted {
    inner: Arc<dyn Module>,
    provides: Provides,
    /// What it still demands: an app's database, nothing for a function.
    needs: Vec<ResourceDemand>,
}

impl SiteHosted {
    fn new(inner: Arc<dyn Module>, kind: HostedKind) -> Self {
        let own = inner.provides();
        let app = kind == HostedKind::App;
        let provides = Provides {
            client_env: own.client_env.clone(),
            python: own.python.clone(),
            function: own.function.clone(),
            function_callers: own.function_callers,
            function_env: own.function_env.clone(),
            function_secrets: own.function_secrets.clone(),
            app: own.app.clone(),
            // Still the API's server: consumers reach it at the function's or the app's URL.
            api: own.api.clone(),
            // A platform feature's provider still serves its protocols there, and the module
            // still integrates with the features it can; the planner checks what it reaches.
            protocols: own.protocols.clone(),
            integrations: own.integrations.clone(),
            hosted: Some(kind),
            function_uses: if app {
                Vec::new()
            } else {
                demanded_kinds(inner.needs())
            },
            // The bundle deploys every app in one step (see `render::databricks_bundle`).
            deploy: if app { Vec::new() } else { function_steps() },
            ..Provides::default()
        };
        let needs = match &own.app {
            Some(spec) if app && spec.database.is_some() => inner
                .needs()
                .iter()
                .filter(|d| d.resource == Role::RELATIONAL_DB)
                .cloned()
                .collect(),
            _ => Vec::new(),
        };
        SiteHosted {
            inner,
            provides,
            needs,
        }
    }
}

/// The resource kinds `needs` demands, deduplicated in order.
fn demanded_kinds(needs: &[ResourceDemand]) -> Vec<String> {
    let mut kinds: Vec<String> = Vec::new();
    for demand in needs {
        if !kinds.contains(&demand.resource) {
            kinds.push(demand.resource.clone());
        }
    }
    kinds
}

/// The step that deploys the function on the branch.
fn function_steps() -> Vec<DeployStepSpec> {
    vec![DeployStepSpec::new(
        "function",
        DeployPhase::Provision,
        "Deploy the function",
        include_str!("../../templates/hosted/function.deploy.md.jinja"),
    )]
}

impl Module for SiteHosted {
    fn id(&self) -> &ModuleId {
        self.inner.id()
    }
    fn model(&self) -> Option<&str> {
        self.inner.model()
    }
    fn display_name(&self) -> Option<&str> {
        self.inner.display_name()
    }
    fn summary(&self) -> Option<&str> {
        self.inner.summary()
    }
    fn category(&self) -> Option<&str> {
        self.inner.category()
    }
    fn provider_of(&self) -> Option<&str> {
        self.inner.provider_of()
    }
    // What it would run beside (the gateway it registers with) is the site's business: nothing
    // renders or starts for it.
    fn requires(&self) -> &[ModuleId] {
        &[]
    }
    // What it calls is still checked: from where it runs, it reaches only what is hosted too.
    fn remote_requires(&self) -> &[ModuleId] {
        self.inner.requires()
    }
    fn conflicts_with(&self) -> &[ModuleId] {
        self.inner.conflicts_with()
    }
    // A function's storage is its own; an app keeps the database the workspace grants it.
    fn needs(&self) -> &[ResourceDemand] {
        &self.needs
    }
    fn needs_in(&self, _knobs: &ResolvedKnobs) -> Cow<'_, [ResourceDemand]> {
        Cow::Borrowed(&self.needs)
    }
    fn knobs(&self) -> &[Knob] {
        self.inner.knobs()
    }
    fn check_knobs(&self, knobs: &ResolvedKnobs) -> Result<(), KnobRejection> {
        self.inner.check_knobs(knobs)
    }
    fn complete_knobs(&self, knobs: &mut ResolvedKnobs) {
        self.inner.complete_knobs(knobs);
    }
    fn complete_knobs_in(&self, knobs: &mut ResolvedKnobs, stack: &StackFacts) {
        self.inner.complete_knobs_in(knobs, stack);
    }
    fn check_stack(&self, knobs: &ResolvedKnobs, stack: &StackFacts) -> Result<(), KnobRejection> {
        self.inner.check_stack(knobs, stack)
    }
    // The secrets its containers would read are the deployment's business (`function_secrets`,
    // an app's secret scope): the stack launches nothing that reads them.
    fn provides(&self) -> &Provides {
        &self.provides
    }
    fn render_for(&self, _target: &TargetId) -> Option<&RenderSpec> {
        None
    }
    fn services(&self, knobs: &ResolvedKnobs) -> Vec<ServiceSpec> {
        self.inner.services(knobs)
    }
    fn services_in(&self, knobs: &ResolvedKnobs, stack: &StackFacts) -> Vec<ServiceSpec> {
        self.inner.services_in(knobs, stack)
    }
    fn client_env_in(
        &self,
        knobs: &ResolvedKnobs,
        stack: &StackFacts,
    ) -> Cow<'_, BTreeMap<String, ClientValue>> {
        self.inner.client_env_in(knobs, stack)
    }
    fn integrates_with_in(&self, knobs: &ResolvedKnobs, stack: &StackFacts) -> Vec<ModuleId> {
        self.inner.integrates_with_in(knobs, stack)
    }
    fn integrations_in(&self, knobs: &ResolvedKnobs) -> Cow<'_, [crate::IntegrationSpec]> {
        self.inner.integrations_in(knobs)
    }
    fn helpers_in(&self, _knobs: &ResolvedKnobs) -> Cow<'_, [HelperService]> {
        Cow::Borrowed(&[])
    }
}
