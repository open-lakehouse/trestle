//! Phase 1 — **augment**: fold the selection's implied modules and provider preferences in
//! before the graph is resolved.
//!
//! Unless the selection turns it off, every environment has a gateway, so the `gateway`-role
//! provider joins the selection here whether or not it was picked. The providers of the
//! selected [platform features](super::Selection::platform) join too, as does every hosted
//! provider the selection [configures](super::Selection::hosted) (adding a module changes the
//! graph, so this must run before resolution). A provider the user picked directly also becomes
//! the preferred provider of its role, so it satisfies that role's demands ahead of the catalog
//! default.

use std::borrow::Cow;
use std::collections::BTreeMap;

use super::gateway::gateway_provider;
use super::hosted::{HostedConnection, HostedVendor};
use super::{PlanCtx, PlanError, Selection, demands::with_selected_providers};
use crate::catalog::Catalog;
use crate::catalog::module::ModuleId;
use crate::manifest::migrate_platform;
use crate::model::platform::{FeatureChoice, PlatformFeature};
use crate::model::role::Role;

/// The selection and context the rest of the planner runs against, plus the providers the
/// gateway and the integrations are wired to.
pub(super) struct Augmented<'a> {
    /// The selection, with the gateway, the platform-feature providers and the configured
    /// hosted providers added.
    pub selection: Cow<'a, Selection>,
    /// The context, with directly-selected providers preferred for their roles.
    pub ctx: Cow<'a, PlanCtx>,
    /// The gateway module, when the environment has one.
    pub gateway: Option<ModuleId>,
    /// The provider of each selected platform feature.
    pub platform: BTreeMap<PlatformFeature, ModuleId>,
}

/// The selection in its current form: its legacy gateway settings moved to platform features
/// (see [`migrate_platform`]), and any platform-feature provider it selects as a module or
/// capability made that feature's provider instead. The planner adds the providers itself, so
/// listing one is the same as turning its feature on.
///
/// A provider listed and hosted as a function (`olai-pdp` as a Neon Function) stays a module:
/// it runs beside the functions that call it, wired by its release, and the stack's gateway
/// doesn't use it (its identity isn't the functions'), so it turns no feature on. Selecting
/// its feature (`[selection.platform]`) still does.
pub(super) fn normalize_platform<'a>(
    selection: &'a Selection,
    catalog: &Catalog,
) -> Cow<'a, Selection> {
    let feature_of = |s: &Selection, m: &ModuleId| {
        let function_hosted = s
            .hosted
            .get(m)
            .is_some_and(|h| matches!(h.connection, HostedConnection::Function { .. }));
        if function_hosted {
            return None;
        }
        catalog
            .get(m)
            .and_then(|m| m.provider_of())
            .and_then(PlatformFeature::of_role)
    };
    let listed = |s: &Selection| {
        s.modules.iter().any(|m| feature_of(s, m).is_some())
            || s.capabilities
                .iter()
                .any(|c| PlatformFeature::of_role(c).is_some())
    };
    let mut normalized = selection.clone();
    let migrated = migrate_platform(&mut normalized);
    if !migrated && !listed(&normalized) {
        return Cow::Borrowed(selection);
    }
    let modules = std::mem::take(&mut normalized.modules);
    for module in modules {
        match feature_of(&normalized, &module) {
            Some(feature) => match normalized.platform.get(feature) {
                // Listing the provider makes it the feature's, even when the feature is on
                // by default.
                None | Some(FeatureChoice::Default) => normalized
                    .platform
                    .set(feature, Some(FeatureChoice::Provider(module))),
                Some(FeatureChoice::Provider(chosen)) if *chosen == module => {}
                // Another provider of a feature that has one: kept, so `augment` refuses the
                // two (one provider per role).
                Some(FeatureChoice::Provider(_)) => normalized.modules.push(module),
            },
            None => normalized.modules.push(module),
        }
    }
    let capabilities = std::mem::take(&mut normalized.capabilities);
    for capability in capabilities {
        match PlatformFeature::of_role(&capability) {
            Some(feature) => {
                if normalized.platform.get(feature).is_none() {
                    normalized
                        .platform
                        .set(feature, Some(FeatureChoice::Default));
                }
            }
            None => normalized.capabilities.push(capability),
        }
    }
    Cow::Owned(normalized)
}

/// The provider of each platform feature `selection` turns on. Errors with
/// [`PlanError::UnknownPlatformProvider`] for a feature naming a module that doesn't provide
/// it, or one the catalog has no provider for.
pub(super) fn platform_providers(
    selection: &Selection,
    catalog: &Catalog,
) -> Result<BTreeMap<PlatformFeature, ModuleId>, PlanError> {
    let mut providers = BTreeMap::new();
    for feature in PlatformFeature::ALL {
        let Some(choice) = selection.platform.get(feature) else {
            continue;
        };
        let candidates = catalog.providers_of(feature.role());
        let provider = match choice {
            FeatureChoice::Default => default_provider(feature, &candidates, selection, catalog)
                .ok_or_else(|| PlanError::UnknownPlatformProvider {
                    feature,
                    reason: format!("the catalog has no `{}` provider", feature.role()),
                })?,
            FeatureChoice::Provider(id) if candidates.contains(&id) => id.clone(),
            FeatureChoice::Provider(id) => {
                return Err(PlanError::UnknownPlatformProvider {
                    feature,
                    reason: format!("`{id}` is not a `{}` provider", feature.role()),
                });
            }
        };
        providers.insert(feature, provider);
    }
    Ok(providers)
}

/// The provider a feature that is on by default gets: the catalog's first, except for
/// identity in an environment that runs partly on Neon (a module hosted by a Neon vendor),
/// whose functions authenticate callers with the branch's Neon Auth. There the default is
/// the catalog's `neon-auth`, so the gateway's identity is the functions' too.
fn default_provider(
    feature: PlatformFeature,
    candidates: &[&ModuleId],
    selection: &Selection,
    catalog: &Catalog,
) -> Option<ModuleId> {
    if feature == PlatformFeature::Identity && on_neon(selection, catalog) {
        let neon_auth = ModuleId::from(NEON_AUTH_MODULE);
        if candidates.contains(&&neon_auth) {
            return Some(neon_auth);
        }
    }
    candidates.first().map(|p| (*p).clone())
}

/// The module that signs users in with a Neon branch's Neon Auth (see [`default_provider`]).
pub(crate) const NEON_AUTH_MODULE: &str = "neon-auth";

/// Whether `selection` runs partly on Neon: some module it lists is hosted by a Neon vendor,
/// configured so (`[selection.hosted]`), or by its own default (`neon-storage`). Such an
/// environment plans from its release ([`PlanCtx::release_manifest`](crate::PlanCtx)), and its
/// identity defaults to the branch's Neon Auth.
pub fn on_neon(selection: &Selection, catalog: &Catalog) -> bool {
    selection
        .hosted
        .values()
        .any(|h| h.vendor.is_some_and(HostedVendor::is_neon))
        || selection.modules.iter().any(|m| {
            catalog
                .get(m)
                .and_then(|m| m.provides().hosted_default.as_ref())
                .and_then(|h| h.vendor)
                .is_some_and(HostedVendor::is_neon)
        })
}

/// Refuse a module `selection` lists that provides a platform feature another module
/// provides: an environment has one provider per role (see [`normalize_platform`], which
/// keeps such a module listed).
fn check_one_provider_per_feature(
    selection: &Selection,
    platform: &BTreeMap<PlatformFeature, ModuleId>,
    catalog: &Catalog,
) -> Result<(), PlanError> {
    for (feature, chosen) in platform {
        let role = feature.role();
        let function_hosted = |m: &ModuleId| {
            selection
                .hosted
                .get(m)
                .is_some_and(|h| matches!(h.connection, HostedConnection::Function { .. }))
        };
        let others: Vec<&ModuleId> = selection
            .modules
            .iter()
            .filter(|m| *m != chosen && !function_hosted(m))
            .filter(|m| catalog.get(m).and_then(|m| m.provider_of()) == Some(role))
            .collect();
        if !others.is_empty() {
            let mut providers: Vec<ModuleId> =
                others.into_iter().chain([chosen]).cloned().collect();
            providers.sort();
            return Err(PlanError::ConflictingRoleProviders {
                role: role.to_string(),
                providers,
            });
        }
    }
    Ok(())
}

/// Run the augment phase (see the [module docs](self)) on a
/// [normalized](normalize_platform) selection. Errors with [`PlanError::PolicyRequiresIdentity`]
/// when policy is on without identity.
///
/// With the gateway off, `emulating` still adds it: some module in the graph emulates public
/// hostnames, which only the gateway's in-network TLS listener answers (see
/// [`route`](super::route)). The egress gateway joins when the selection has egress routes, or
/// when `injecting` says a module in the graph declares an outside endpoint with an injected
/// credential (see [`egress`](super::egress)).
pub(super) fn augment<'a>(
    selection: &'a Selection,
    catalog: &Catalog,
    ctx: &'a PlanCtx,
    emulating: bool,
    injecting: bool,
) -> Result<Augmented<'a>, PlanError> {
    let platform = platform_providers(selection, catalog)?;
    if let (Some(module), None) = (
        platform.get(&PlatformFeature::Policy),
        platform.get(&PlatformFeature::Identity),
    ) {
        return Err(PlanError::PolicyRequiresIdentity {
            module: module.clone(),
        });
    }
    check_one_provider_per_feature(selection, &platform, catalog)?;
    if !selection.gateway.enabled {
        require_no_gateway_features(selection, &platform, catalog, ctx)?;
    }

    // The gateway, the platform-feature providers, and every configured hosted provider join the
    // selection like any directly selected module (a hosted provider satisfies its role's
    // demands and appears in the topology; it is just not deployed).
    let gateway = (selection.gateway.enabled || emulating)
        .then(|| gateway_provider(selection, catalog, ctx))
        .flatten();
    let egress = (selection.egress.is_enabled() || injecting)
        .then(|| super::egress::egress_provider(catalog))
        .flatten();
    let implied: Vec<&ModuleId> = gateway
        .iter()
        .chain(egress.iter())
        .chain(platform.values())
        .chain(selection.hosted.keys())
        .filter(|m| !selection.modules.contains(m))
        .collect();
    let selection = if implied.is_empty() {
        Cow::Borrowed(selection)
    } else {
        let mut s = selection.clone();
        for module in implied {
            if !s.modules.contains(module) {
                s.modules.push(module.clone());
            }
        }
        Cow::Owned(s)
    };
    let ctx = match with_selected_providers(ctx, &selection, catalog) {
        Some(preferred) => Cow::Owned(preferred),
        None => Cow::Borrowed(ctx),
    };

    Ok(Augmented {
        selection,
        ctx,
        gateway,
        platform,
    })
}

/// Reject a gateway-less selection that asks for something only the gateway provides: identity
/// or policy, an app upstream (the gateway's catch-all), or a `gateway`-role module selected
/// explicitly. Emulated public hostnames are only known once the graph is resolved, so the route
/// phase checks those.
fn require_no_gateway_features(
    selection: &Selection,
    platform: &BTreeMap<PlatformFeature, ModuleId>,
    catalog: &Catalog,
    ctx: &PlanCtx,
) -> Result<(), PlanError> {
    let required = |reason: String| Err(PlanError::GatewayRequired { reason });
    if let Some(module) = selection
        .modules
        .iter()
        .find(|m| catalog.providers_of(Role::GATEWAY).contains(m))
    {
        return required(format!("selecting the gateway module `{module}`"));
    }
    for feature in [PlatformFeature::Identity, PlatformFeature::Policy] {
        if platform.contains_key(&feature) {
            return required(feature.to_string());
        }
    }
    if ctx.app.is_some() {
        return required("an app upstream".into());
    }
    Ok(())
}
