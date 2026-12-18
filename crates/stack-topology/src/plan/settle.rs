//! Phase 2 — **settle**: resolve the module graph and fix every per-module fact the later
//! phases read — each demand's provider and typed connection, each module's knobs and
//! services, and the resources each provider provisions.
//!
//! Everything here is computed exactly once; routing, binding and rendering read these caches
//! instead of re-resolving.

use std::collections::BTreeMap;

use super::demands::{
    ChosenProviders, check_role_exclusivity, provisioned_by_provider, resolve_demand_providers,
    resolve_with_demands,
};
use super::hosted::{
    HostedConnection, HostedProvider, HostedProviders, HostedResource, ResolveHostedError,
    resolve_hosted,
};
use super::integrations::{Integration, IntegrationState, resolve_endpoints, resolve_integrations};
use super::knobs::resolve_module_knobs;
use super::resolve::ResolvedGraph;
use super::{LocalSecrets, PlanCtx, PlanError, Selection, names};
use crate::catalog::Catalog;
use crate::catalog::module::{HostedApp, HostedFunction, ModuleId, ResolvedKnobs, StackFacts};
use crate::model::endpoint::RouteIntent;
use crate::model::placement::Placement;
use crate::model::platform::PlatformFeature;
use crate::model::role::{Role, ServiceSpec};
use crate::target::TargetId;

/// The settled environment: the graph plus every fact resolved over it.
pub(super) struct Settled {
    /// The resolved, ordered module graph (auto-provisioned providers included).
    pub graph: ResolvedGraph,
    /// Each demand's chosen provider and resolved connection, keyed by `(module, demand index)`.
    pub chosen: ChosenProviders,
    /// Each module's knobs, resolved to canonical values.
    pub knobs: BTreeMap<ModuleId, ResolvedKnobs>,
    /// Stack-wide facts a module's topology may depend on.
    pub stack_facts: StackFacts,
    /// Each module's services, resolved against its knobs and the stack facts.
    pub services: BTreeMap<ModuleId, Vec<ServiceSpec>>,
    /// Every resource each provider provisions, keyed by provider.
    pub provisioned: BTreeMap<ModuleId, Vec<String>>,
    /// The hosted providers, resolved.
    pub hosted: HostedProviders,
    /// Every module's platform-feature integrations, on or off.
    pub integrations: Vec<Integration>,
}

impl Settled {
    /// The provider `gateway` integrates with for `feature`, if that integration is on.
    pub(super) fn gateway_integration(
        &self,
        gateway: Option<&ModuleId>,
        feature: PlatformFeature,
    ) -> Option<&ModuleId> {
        let gateway = gateway?;
        self.integrations
            .iter()
            .find(|i| &i.module == gateway && i.feature == feature && i.is_active())
            .map(|i| &i.provider)
    }
}

/// Run the settle phase (see the [module docs](self)) for the environment's `gateway` and its
/// `platform` feature providers.
pub(super) fn settle(
    selection: &Selection,
    catalog: &Catalog,
    ctx: &PlanCtx,
    gateway: Option<&ModuleId>,
    platform: &BTreeMap<PlatformFeature, ModuleId>,
) -> Result<Settled, PlanError> {
    // Resolve the selection, auto-provisioning a provider for every resource demand
    // (a demanded relational store, object store, …) before anything else runs.
    let graph = resolve_with_demands(selection, catalog, ctx)?;

    // Hosted providers: resolve their connections (and secret references) up front. Every
    // `hosted` entry must configure a hosted module (each one joined the graph).
    if let Some(id) = selection
        .hosted
        .keys()
        .find(|id| graph.module(id).is_some_and(|m| m.hosted().is_none()))
    {
        return Err(PlanError::InvalidHosted {
            module: id.clone(),
            reason: "it is not a hosted provider; select a hosted module for its role instead"
                .into(),
        });
    }
    let hosted_modules: BTreeMap<ModuleId, HostedProvider> = graph
        .nodes
        .iter()
        .filter_map(|m| {
            Some((
                m.id().clone(),
                HostedProvider {
                    kind: m.hosted()?,
                    default: m.provides().hosted_default.clone(),
                    function_slug: m.provides().function.clone(),
                    app_name: m.provides().app.as_ref().map(|a| a.name.clone()),
                },
            ))
        })
        .collect();
    if ctx.local_secrets == LocalSecrets::Inline
        && !hosted_modules.is_empty()
        && ctx.target == TargetId::kubernetes()
    {
        return Err(PlanError::InlineSecretsWithHosted {
            modules: hosted_modules.into_keys().collect(),
        });
    }
    let hosted =
        resolve_hosted(&hosted_modules, &selection.hosted, ctx.secrets.as_ref()).map_err(|e| {
            match e {
                ResolveHostedError::Unresolved(vars) => PlanError::UnresolvedSecrets { vars },
                ResolveHostedError::Invalid { module, reason } => {
                    PlanError::InvalidHosted { module, reason }
                }
            }
        })?;

    // Every module the target runs — selected or auto-provisioned, not hosted — must have a
    // rendering for it.
    if crate::target::builtin(&ctx.target).is_none() {
        return Err(PlanError::UnknownTarget(ctx.target.clone()));
    }
    if let Some(module) = graph
        .nodes
        .iter()
        .find(|m| m.hosted().is_none() && !m.runs_nothing() && m.render_for(&ctx.target).is_none())
    {
        return Err(PlanError::UnsupportedOnTarget {
            module: module.id().clone(),
            target: ctx.target.clone(),
        });
    }

    // Every name the plan provisions reaches a provider's init job verbatim, so check them all
    // (module demands and environment-level extras alike) before anything renders.
    for module in &graph.nodes {
        for demand in graph.needs(module.id()) {
            names::check_resource_name(&demand.resource, &demand.name)?;
        }
    }
    for extra in &selection.extra_resources {
        names::check_resource_name(&extra.resource, &extra.name)?;
    }

    // Resolve each demand's provider and its typed connection exactly once, up front:
    // `choose_provider` is a pure function of `(ctx, catalog, demand)`, so the downstream
    // passes (role exclusivity, provisioning, binding) all read the same chosen provider and
    // resolved connection from here instead of re-running the selection (and its per-call
    // catalog scan) at each site. A connection variant's fields are mandatory, so provider
    // completeness is a compile-time guarantee — no runtime contract check is needed.
    let mut chosen = resolve_demand_providers(&graph, catalog, ctx)?;
    // A demand served by a hosted provider binds the hosted connection instead.
    for ((module, idx), resolved) in chosen.iter_mut() {
        let Some(provider) = hosted.modules.get(&resolved.provider) else {
            continue;
        };
        let demand = &graph.needs(module)[*idx];
        if let Some(template) = &provider.template {
            resolved.connection = template.resolve(&demand.name);
        }
    }

    // At most one provider per resource role may end up in an environment.
    check_role_exclusivity(&graph)?;

    // Resolve each module's knobs to their canonical values once, up front, and compute each
    // module's services from them. Knob resolution depends only on the knob defaults and the
    // selection overrides (never on services), so there is no circularity: the services a
    // module emits may *vary* with its knobs, but the knobs are settled first.
    let mut knobs = resolve_module_knobs(&graph, selection)?;
    for module in &graph.nodes {
        module
            .check_knobs(&knobs[module.id()])
            .map_err(|rejection| PlanError::RejectedKnob {
                module: module.id().clone(),
                key: rejection.key,
                reason: rejection.reason,
            })?;
    }
    // Which module integrates with which platform feature, before the stack facts: whether the
    // gateway authenticates is its identity integration.
    let is_hosted = |m: &ModuleId| selection.hosted.contains_key(m);
    let mut integrations = resolve_integrations(
        &graph,
        &knobs,
        platform,
        &selection.integrations,
        gateway,
        &is_hosted,
    )?;
    let gateway_auth = gateway.is_some_and(|g| {
        super::integrations::is_active(&integrations, g, PlatformFeature::Identity)
    });
    let mut stack_facts = StackFacts {
        target: ctx.target.clone(),
        instructions: ctx.instructions,
        gateway_auth,
        platform: platform.clone(),
        modules: graph.nodes.iter().map(|m| m.id().clone()).collect(),
        hosted_roles: graph
            .nodes
            .iter()
            .filter(|m| hosted.modules.contains_key(m.id()))
            .filter_map(|m| m.provider_of().map(str::to_string))
            .collect(),
        functions: hosted
            .resources
            .iter()
            .filter(|(_, resource)| {
                matches!(resource.connection, HostedConnection::Function { .. })
            })
            .map(|(id, _)| {
                (
                    id.to_string(),
                    HostedFunction {
                        slug: hosted_modules[id].function_slug.clone().unwrap_or_default(),
                        // Resolved when the plan has secrets, a `${VAR}` in a preview.
                        url: hosted.modules[id].origin.clone(),
                        env: graph
                            .module(id)
                            .map(|m| m.provides().function_env.clone())
                            .unwrap_or_default(),
                        secrets: graph
                            .module(id)
                            .map(|m| m.provides().function_secrets.clone())
                            .unwrap_or_default(),
                        site: hosted.resources[id].site_id(),
                    },
                )
            })
            .map(|(id, function)| (id, from_release(function, ctx)))
            .collect(),
        apis: graph
            .nodes
            .iter()
            .filter_map(|m| Some((m.provides().api.clone()?, m.id().clone())))
            .collect(),
        neon_deploy: None,
        databricks_bundle: None,
        gateway_oidc: None,
        gateway_policy_bearer: None,
        apps: hosted
            .resources
            .iter()
            .filter(|(_, resource)| matches!(resource.connection, HostedConnection::App { .. }))
            .filter_map(|(id, resource)| {
                let module = graph.module(id)?;
                let spec = module.provides().app.clone()?;
                // The database its `relational_db` demand binds, and who serves it.
                let database = spec.database.as_ref().and_then(|_| {
                    let needs = graph.needs(id);
                    let idx = needs
                        .iter()
                        .position(|d| d.resource == crate::model::role::Role::RELATIONAL_DB)?;
                    let provider = chosen.get(&(id.clone(), idx))?.provider.clone();
                    Some((needs[idx].name.clone(), provider))
                });
                Some((
                    id.to_string(),
                    HostedApp {
                        spec,
                        url: hosted.modules[id].origin.clone(),
                        site: resource.site_id(),
                        database,
                    },
                ))
            })
            .collect(),
        hosted_urls: hosted
            .resources
            .iter()
            .filter(|(_, resource)| resource.connection.kind().role().is_none())
            .map(|(id, _)| (id.to_string(), hosted.modules[id].origin.clone()))
            .collect(),
    };
    stack_facts.databricks_bundle = crate::databricks_bundle::resolve(
        &ctx.env_name,
        ctx.databricks.as_ref(),
        &stack_facts.apps,
    );
    // With the release's manifest, the functions deploy from a repository pinning it.
    let slugs: Vec<String> = stack_facts
        .functions
        .values()
        .map(|f| f.slug.clone())
        .collect();
    stack_facts.neon_deploy = crate::neon_deploy::resolve(
        ctx.neon_release.as_ref(),
        ctx.release_manifest.as_ref(),
        &slugs,
    )
    .map_err(PlanError::NeonRelease)?;
    // A function's URL is reachable from the internet. Outside a release (whose manifest says
    // how each function authenticates its callers, which `trestle deploy` checks), a module
    // runs as a function only when its own deployment authenticates them.
    if stack_facts.neon_deploy.is_none() {
        let open: Vec<ModuleId> = graph
            .nodes
            .iter()
            .filter(|m| stack_facts.functions.contains_key(m.id().as_str()))
            .filter(|m| m.provides().function_callers.is_none())
            .map(|m| m.id().clone())
            .collect();
        if !open.is_empty() {
            return Err(PlanError::UnauthenticatedFunction { modules: open });
        }
    }
    // Knobs whose default follows the stack, now that it is settled.
    for module in &graph.nodes {
        if let Some(module_knobs) = knobs.get_mut(module.id()) {
            module.complete_knobs_in(module_knobs, &stack_facts);
        }
    }
    for module in &graph.nodes {
        module
            .check_stack(&knobs[module.id()], &stack_facts)
            .map_err(|rejection| PlanError::RejectedKnob {
                module: module.id().clone(),
                key: rejection.key,
                reason: rejection.reason,
            })?;
    }
    let mut services = BTreeMap::new();
    for module in &graph.nodes {
        let mut module_services = module.services_in(&knobs[module.id()], &stack_facts);
        // A hosted provider's services are reached directly at its origin. A database or a
        // bucket is never routed; a function's HTTP surface keeps its routes, so the gateway
        // fronts it at its URL like an in-stack service (its consumers still call the URL).
        if let Some(provider) = hosted.modules.get(module.id()) {
            // An app is reached through its workspace's Apps proxy, which authenticates its
            // callers: the stack's gateway doesn't front it.
            let fronted = stack_facts.functions.contains_key(module.id().as_str())
                && super::gateway::frontable(&provider.origin);
            let site = hosted.resources[module.id()].site_id();
            for service in &mut module_services {
                service.placement = Placement::External {
                    origin: provider.origin.clone(),
                    site: Some(site.clone()),
                };
                for endpoint in &mut service.endpoints {
                    if !fronted {
                        endpoint.intent = RouteIntent::Internal;
                    }
                }
            }
        } else {
            offset_host_ports(&mut module_services, ctx.port_offset)?;
        }
        // A cluster's pods reach the host only where the binding maps it in (see
        // `KubernetesCtx::host_access`).
        if ctx.target == TargetId::kubernetes()
            && !ctx.kubernetes.host_access
            && let Some(service) = module_services
                .iter()
                .find(|s| matches!(s.placement, Placement::Host | Placement::InProcess))
        {
            return Err(PlanError::HostUnreachable {
                module: module.id().clone(),
                service: service.name.clone(),
                target: ctx.target.clone(),
            });
        }
        services.insert(module.id().clone(), module_services);
    }

    resolve_endpoints(&mut integrations, &graph, &services, &stack_facts)?;
    // A function deployment learns where its active integrations reach their providers.
    for integration in &integrations {
        let IntegrationState::Active {
            endpoint: Some(endpoint),
            ..
        } = &integration.state
        else {
            continue;
        };
        let Some(function) = stack_facts.functions.get_mut(integration.module.as_str()) else {
            continue;
        };
        let Some(spec) = graph.module(&integration.module).and_then(|m| {
            m.integrations_in(&knobs[&integration.module])
                .iter()
                .find(|s| s.feature == integration.feature)
                .cloned()
        }) else {
            continue;
        };
        if let Some(var) = &spec.function_env {
            // A function on the branch is reached at the URL the branch binds
            // (`${AUTHZ_FUNCTION_URL}`), as the release writes it, not at this plan's resolved
            // one: the deploy repository serves every branch.
            let endpoint = match hosted.resources.get(&integration.provider) {
                Some(HostedResource {
                    connection: HostedConnection::Function { url: Some(url) },
                    ..
                }) => url.clone(),
                _ => endpoint.clone(),
            };
            function.env.insert(var.clone(), endpoint);
        }
        for secret in spec.function_secrets {
            if !function.secrets.contains(&secret) {
                function.secrets.push(secret);
            }
        }
    }
    // What the plan wires into a function beyond its release (an integration's endpoint): the
    // deploy repository sets the env, the README names the secrets.
    if let (Some(deploy), Some(manifest)) = (
        stack_facts.neon_deploy.as_mut(),
        ctx.release_manifest.as_ref(),
    ) {
        deploy.add_plan_wiring(stack_facts.functions.values(), manifest);
    }
    super::reach::check(&graph, &knobs, &stack_facts, &services, &hosted.resources)?;
    let provisioned = provisioned_by_provider(&graph, &chosen, selection, catalog, ctx)?;

    Ok(Settled {
        graph,
        chosen,
        knobs,
        stack_facts,
        services,
        provisioned,
        hosted,
        integrations,
    })
}

/// Shift every host port a module's services declare by `offset` (see
/// [`PlanCtx::port_offset`]). The gateway's own ports come from the [`PlanCtx`], so its
/// services are left alone.
fn offset_host_ports(services: &mut [ServiceSpec], offset: u16) -> Result<(), PlanError> {
    if offset == 0 {
        return Ok(());
    }
    for service in services.iter_mut().filter(|s| s.role != Role::gateway()) {
        for endpoint in &mut service.endpoints {
            if let Some(port) = endpoint.host_port {
                endpoint.host_port =
                    Some(
                        port.checked_add(offset)
                            .ok_or_else(|| PlanError::PortOutOfRange {
                                endpoint: format!("{}.{}", service.name, endpoint.id),
                                port,
                                offset,
                            })?,
                    );
            }
        }
    }
    Ok(())
}

/// `function` deployed from the release `ctx` has a manifest of: its env and secrets are the
/// manifest's (the module's own are for its container). A function the manifest lacks keeps
/// its own; resolving the deploy reports it.
fn from_release(mut function: HostedFunction, ctx: &PlanCtx) -> HostedFunction {
    if let Some(released) = ctx
        .release_manifest
        .as_ref()
        .and_then(|m| m.functions.get(&function.slug))
    {
        function.env = released.env.clone();
        function.secrets = released.secrets.clone();
    }
    function
}
