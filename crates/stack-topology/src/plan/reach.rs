//! **Reachability**: whether a module hosted off the stack can reach what it calls.
//!
//! A module hosted as a function (a Neon Function on a branch) runs outside every network the
//! stack runs, at the [`Remote`](Vantage::Remote) vantage. From there it reaches only what is
//! hosted too, at a public origin ([`External`](crate::Placement::External)): never a container,
//! a host process, or the stack's gateway. The planner checks each edge such a module has:
//!
//! - its **integrations** with platform features: the provider's endpoint is resolved from its
//!   vantage (see [`integrations`](super::integrations));
//! - the **APIs it consumes**: its client-environment entries naming another module's endpoint;
//! - the **modules it requires** ([`Module::remote_requires`]), except the gateway, which fronts
//!   the function rather than being called by it;
//! - its deployment's **variables** ([`Provides::function_env`]): a `${<SLUG>_FUNCTION_URL}`
//!   naming a module that can run as a function but runs in the stack.
//!
//! An edge out of reach is a [`PlanError::Unreachable`].
//!
//! [`Module::remote_requires`]: crate::Module::remote_requires
//! [`Provides::function_env`]: crate::Provides::function_env

use std::collections::BTreeMap;
use std::fmt;

use serde::Serialize;

use super::PlanError;
use super::hosted::{env_refs, function_url_var};
use super::resolve::ResolvedGraph;
use crate::address::reachable;
use crate::catalog::module::{ClientValue, ModuleId, ResolvedKnobs, StackFacts};
use crate::model::placement::Vantage;
use crate::model::platform::PlatformFeature;
use crate::model::role::{Role, ServiceSpec};

/// What makes a module call another (see [`PlanError::Unreachable`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReachEdge {
    /// Its integration with a platform feature the other module provides.
    Integration {
        /// The feature.
        feature: PlatformFeature,
        /// The protocol it speaks to the provider.
        protocol: String,
    },
    /// An API of the other module it consumes: one of its client-environment entries.
    Api {
        /// The client-environment variable.
        key: String,
    },
    /// It requires the other module.
    Requires,
    /// A variable of its function deployment holds the other module's address.
    FunctionEnv {
        /// The variable.
        var: String,
    },
}

impl fmt::Display for ReachEdge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Integration { feature, protocol } => {
                write!(f, "its {feature} integration, over {protocol}")
            }
            Self::Api { key } => write!(f, "the API it consumes for `{key}`"),
            Self::Requires => f.write_str("a module it requires"),
            Self::FunctionEnv { var } => write!(f, "its deployment's `{var}`"),
        }
    }
}

/// The [`PlanError::Unreachable`] for `consumer` calling `provider` over `edge`.
pub(super) fn unreachable(consumer: &ModuleId, provider: &ModuleId, edge: ReachEdge) -> PlanError {
    PlanError::Unreachable {
        consumer: consumer.clone(),
        provider: provider.clone(),
        edge,
        hint: format!(
            "host `{provider}` on the same Neon branch, pick an implementation of its role that \
             runs there, or run `{consumer}` in the stack"
        ),
    }
}

/// Check every edge of every function-hosted module (see the [module docs](self)), other than
/// its integrations, which [`resolve_endpoints`](super::integrations::resolve_endpoints)
/// resolves from its vantage.
pub(super) fn check(
    graph: &ResolvedGraph,
    knobs: &BTreeMap<ModuleId, ResolvedKnobs>,
    facts: &StackFacts,
    services: &BTreeMap<ModuleId, Vec<ServiceSpec>>,
) -> Result<(), PlanError> {
    for module in &graph.nodes {
        let id = module.id();
        let Some(function) = facts.functions.get(id.as_str()) else {
            continue;
        };
        let from = Vantage::Remote {
            site: function.site.clone(),
        };
        let in_reach = |provider: &ModuleId, service: Option<&str>| {
            services
                .get(provider)
                .into_iter()
                .flatten()
                .filter(|s| service.is_none_or(|name| s.name == name))
                .all(|s| reachable(&from, s).is_ok())
        };

        for required in module.remote_requires() {
            let Some(provider) = graph.module(required) else {
                continue;
            };
            // The gateway fronts the function: the call goes the other way.
            if provider.provider_of() == Some(Role::GATEWAY) {
                continue;
            }
            if !in_reach(required, None) {
                return Err(unreachable(id, required, ReachEdge::Requires));
            }
        }

        for (key, value) in module.client_env_in(&knobs[id], facts).iter() {
            let ClientValue::Endpoint {
                module: Some(owner),
                service,
                ..
            } = value
            else {
                continue;
            };
            if owner != id && !in_reach(owner, Some(service)) {
                return Err(unreachable(id, owner, ReachEdge::Api { key: key.clone() }));
            }
        }

        for value in function.env.values() {
            for (_, var) in env_refs(value) {
                let named = graph.nodes.iter().find(|m| {
                    m.provides()
                        .function
                        .as_deref()
                        .is_some_and(|slug| function_url_var(slug) == var)
                });
                if let Some(provider) = named
                    && !facts.functions.contains_key(provider.id().as_str())
                {
                    return Err(unreachable(
                        id,
                        provider.id(),
                        ReachEdge::FunctionEnv {
                            var: var.to_string(),
                        },
                    ));
                }
            }
        }
    }
    Ok(())
}
