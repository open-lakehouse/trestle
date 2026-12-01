//! **Reachability**: whether a module hosted off the stack can reach what it calls.
//!
//! A module hosted on a site, as a function (a Neon Function on a branch) or an app (a
//! Databricks App in a workspace), runs outside every network the stack runs, at the
//! [`Remote`](Vantage::Remote) vantage of its site. From there it reaches only what is
//! hosted too, at a public origin ([`External`](crate::Placement::External)): never a container,
//! a host process, or the stack's gateway. The planner checks each edge such a module has:
//!
//! - its **integrations** with platform features: the provider's endpoint is resolved from its
//!   vantage (see [`integrations`](super::integrations));
//! - the **APIs it consumes**: its client-environment entries naming another module's endpoint;
//! - the **modules it requires** ([`Module::remote_requires`]), except the gateway, which fronts
//!   the function rather than being called by it;
//! - its deployment's **variables** ([`Provides::function_env`], an app's
//!   [`AppSpec::env`](crate::AppSpec::env)): a `${<SLUG>_FUNCTION_URL}` or `${<NAME>_APP_URL}`
//!   naming a module that can run on a site but runs in the stack;
//! - an app's **database**: the workspace grants it only a Lakebase database of its own (the
//!   stack's Postgres is out of reach; a database elsewhere is an
//!   [`InvalidHosted`](PlanError::InvalidHosted)).
//!
//! An edge out of reach is a [`PlanError::Unreachable`].
//!
//! [`Module::remote_requires`]: crate::Module::remote_requires
//! [`Provides::function_env`]: crate::Provides::function_env

use std::collections::BTreeMap;
use std::fmt;

use serde::Serialize;

use super::PlanError;
use super::hosted::{HostedResource, HostedVendor, app_url_var, env_refs, function_url_var};
use super::resolve::ResolvedGraph;
use crate::address::reachable;
use crate::catalog::module::{ClientValue, ModuleId, ResolvedKnobs, StackFacts};
use crate::model::placement::Vantage;
use crate::model::platform::PlatformFeature;
use crate::model::role::{Role, ServiceSpec};
use crate::model::site::SiteId;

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
    /// A variable of its app's `app.yaml` holds the other module's address.
    AppEnv {
        /// The variable.
        var: String,
    },
    /// It is granted a database the other module serves.
    Database {
        /// The database.
        name: String,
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
            Self::AppEnv { var } => write!(f, "its app's `{var}`"),
            Self::Database { name } => write!(f, "its database `{name}`"),
        }
    }
}

/// The [`PlanError::Unreachable`] for `consumer`, on `site`, calling `provider` over `edge`.
pub(super) fn unreachable(
    consumer: &ModuleId,
    provider: &ModuleId,
    edge: ReachEdge,
    site: Option<&SiteId>,
) -> PlanError {
    let place = match site.map(|s| s.cloud.as_str()) {
        Some(crate::DATABRICKS_CLOUD) => "in the same Databricks workspace",
        Some(crate::NEON_CLOUD) | None => "on the same Neon branch",
        Some(_) => "on the same site",
    };
    PlanError::Unreachable {
        consumer: consumer.clone(),
        provider: provider.clone(),
        edge,
        hint: format!(
            "host `{provider}` {place}, pick an implementation of its role that runs there, or \
             run `{consumer}` in the stack"
        ),
    }
}

/// Check every edge of every module hosted on a site (see the [module docs](self)), other than
/// its integrations, which [`resolve_endpoints`](super::integrations::resolve_endpoints)
/// resolves from its vantage.
pub(super) fn check(
    graph: &ResolvedGraph,
    knobs: &BTreeMap<ModuleId, ResolvedKnobs>,
    facts: &StackFacts,
    services: &BTreeMap<ModuleId, Vec<ServiceSpec>>,
    hosted: &BTreeMap<ModuleId, HostedResource>,
) -> Result<(), PlanError> {
    for module in &graph.nodes {
        let id = module.id();
        let Some(site) = facts.site_of(id.as_str()) else {
            continue;
        };
        let unreachable = |provider: &ModuleId, edge| unreachable(id, provider, edge, Some(site));
        let from = Vantage::Remote { site: site.clone() };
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
            // The gateway fronts the module: the call goes the other way.
            if provider.provider_of() == Some(Role::GATEWAY) {
                continue;
            }
            if !in_reach(required, None) {
                return Err(unreachable(required, ReachEdge::Requires));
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
                return Err(unreachable(owner, ReachEdge::Api { key: key.clone() }));
            }
        }

        // A variable of its deployment naming a module that can run on a site but runs in the
        // stack.
        let (env, edge): (Vec<&String>, fn(String) -> ReachEdge) = match (
            facts.functions.get(id.as_str()),
            facts.apps.get(id.as_str()),
        ) {
            (Some(function), _) => (function.env.values().collect(), |var| {
                ReachEdge::FunctionEnv { var }
            }),
            (None, Some(app)) => (app.spec.env.values().collect(), |var| ReachEdge::AppEnv {
                var,
            }),
            (None, None) => (Vec::new(), |var| ReachEdge::FunctionEnv { var }),
        };
        for value in env {
            for (_, var) in env_refs(value) {
                let named = graph.nodes.iter().find(|m| {
                    let p = m.provides();
                    p.function
                        .as_deref()
                        .is_some_and(|slug| function_url_var(slug) == var)
                        || p.app.as_ref().is_some_and(|a| app_url_var(&a.name) == var)
                });
                if let Some(provider) = named
                    && facts.site_of(provider.id().as_str()).is_none()
                {
                    return Err(unreachable(provider.id(), edge(var.to_string())));
                }
            }
        }

        // An app is granted its database by its workspace: a Lakebase database there.
        if let Some(app) = facts.apps.get(id.as_str())
            && let Some((database, provider)) = &app.database
        {
            let lakebase = hosted.get(provider).is_some_and(|r| {
                r.vendor() == HostedVendor::DatabricksLakebase && r.site_id() == *site
            });
            if !lakebase {
                return Err(match hosted.get(provider) {
                    // A hosted database is reachable, but no app resource can grant it.
                    Some(resource) => PlanError::InvalidHosted {
                        module: id.clone(),
                        reason: format!(
                            "its database `{database}` is served by `{provider}` ({} on `{}`), but \
                             an app is granted only a Lakebase database in its own workspace \
                             (`{site}`)",
                            resource.vendor().display_name(),
                            resource.site_id(),
                        ),
                    },
                    None => unreachable(
                        provider,
                        ReachEdge::Database {
                            name: database.clone(),
                        },
                    ),
                });
            }
        }
    }
    Ok(())
}
