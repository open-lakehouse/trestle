//! Services: the directory and proxy that implement `@open-lakehouse/host`'s
//! `ServiceDirectory` and `ServiceBinding`.
//!
//! A UI addresses a service by its key ([`ServiceKeys`]: the API it serves, else its module
//! id) and never sees a URL or a credential. The host gives each running instance's services
//! their roots ([`Host::service_roots`], [`Host::function_roots`]) from the vantage a caller
//! has: the host itself, a container on the instance's network, or a remote site, which
//! reaches only the functions of the instance's Neon branch. [`Host::directory`] binds them,
//! and a front end keeps the environment it shows in a [`CurrentDirectory`], under any
//! services bound by hand. With the `proxy` feature, [`Proxy`] forwards a UI's requests to
//! them, adding each remote service's token ([`ServiceTokens`]).
//!
//! Which services a front end shows as their own windows, and what it calls them, is the
//! front end's: [`Host::service_uis`] lists the service UIs its
//! [`ServiceUiFilter`](crate::ServiceUiFilter) keeps ([`HostBuilder::service_uis`](crate::HostBuilder::service_uis)).

use std::collections::{BTreeMap, BTreeSet};

use olai_stack_state::{Instance, InstanceId};
use olai_stack_topology::projection::topology::{ExposedKind, graph_dto};
use olai_stack_topology::{Plan, Vantage};
use serde::Serialize;
use url::Url;

use crate::Host;
use crate::error::{Error, Result};

mod directory;
mod keys;
#[cfg(feature = "proxy")]
#[cfg_attr(docsrs, doc(cfg(feature = "proxy")))]
pub mod proxy;
#[cfg(test)]
mod tests;

pub use directory::{
    CurrentDirectory, ParseError, Placement, ServiceDirectory, ServiceInfo, ServiceRoot,
    ServiceTokens, StaticDirectory, Upstream, instance_directory,
};
pub use keys::ServiceKeys;
#[cfg(feature = "proxy")]
pub use proxy::{BodyStream, Proxy, ProxyError, ProxyRequest, ResponseHead, join_under};

/// A service's own UI, at its gateway root on the instance's own host name
/// (`<label>.localhost`), so its cookies stay apart from another instance's.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct ServiceUi {
    /// Its service key: the API its module serves, else its module id (`ServiceKeys`).
    pub key: String,
    pub url: String,
}

/// `name` as a DNS label: lowercase ASCII letters, digits and `-`, at most 63 characters, not
/// starting or ending with `-` (`trestle` when nothing is left).
pub fn dns_label(name: &str) -> String {
    let mapped: String = name
        .chars()
        .map(|c| match c.to_ascii_lowercase() {
            c @ ('a'..='z' | '0'..='9') => c,
            _ => '-',
        })
        .collect();
    let trimmed = mapped.trim_matches('-');
    let label: String = trimmed.chars().take(63).collect();
    let label = label.trim_end_matches('-');
    if label.is_empty() {
        "trestle".into()
    } else {
        label.to_owned()
    }
}

/// The service directory (see the [module docs](self)).
impl Host {
    /// The roots of the instance's services on its gateway, from `from`, by key, sorted by
    /// key: each service's root on the gateway listener that serves it, under the base path
    /// the service serves itself at (so its UI's links resolve behind the gateway). A
    /// service's clients send their own paths under its root, as they do to a function's URL.
    ///
    /// None for an instance without a slot (it has no ports, and asking for its placement
    /// would lease one), one bound to a kube context (its gateway isn't published on this
    /// machine), a revision with no gateway, or a [`Remote`](Vantage::Remote) caller, which
    /// can't reach the gateway.
    pub fn service_roots(&self, instance_id: &str, from: &Vantage) -> Result<Vec<ServiceRoot>> {
        let instance = self.store.instance(&InstanceId(instance_id.to_owned()))?;
        Ok(self
            .gateway_roots(&instance, from)?
            .into_iter()
            .map(|(key, url)| ServiceRoot {
                key,
                url: url.to_string(),
            })
            .collect())
    }

    /// Each key's root on the instance's gateway, from `from`.
    fn gateway_roots(&self, instance: &Instance, from: &Vantage) -> Result<BTreeMap<String, Url>> {
        match self.gateway_plan(instance)? {
            Some((plan, keys)) => roots_on(&plan, &keys, from),
            None => Ok(BTreeMap::new()),
        }
    }

    /// The instance's plan at its placement and its service keys, when its gateway is
    /// published on this machine (see [`Host::service_roots`]).
    fn gateway_plan(&self, instance: &Instance) -> Result<Option<(Plan, ServiceKeys)>> {
        if instance.slot.is_none() || crate::kube::binding_of(instance).is_some() {
            return Ok(None);
        }
        let env = self.store.environment(&instance.environment)?;
        let (manifest, catalog) = self.placed(instance, &env.name)?;
        match manifest.plan(&catalog) {
            Ok(plan) => {
                let keys = ServiceKeys::new(&catalog, &plan.neon_requirements());
                Ok(Some((plan, keys)))
            }
            Err(e) => {
                tracing::warn!(instance = %instance.id.0, "the instance's revision doesn't plan: {e}");
                Ok(None)
            }
        }
    }

    /// The instance's services as [`Host::directory`] binds them, by key: its gateway roots
    /// from `from` ([`Host::service_roots`]), and the functions of the Neon branch it runs on
    /// ([`Host::function_roots`]), which every vantage reaches at their URLs (or, from the
    /// host or a container, through the gateway when it fronts them).
    pub async fn directory(&self, instance_id: &str, from: &Vantage) -> Result<StaticDirectory> {
        let local = self.service_roots(instance_id, from)?;
        let remote = self.function_roots(instance_id).await?;
        instance_directory(&local, &remote).map_err(Error::other)
    }

    /// The UIs of the instance's services, by key, sorted by key: each service with a UI
    /// endpoint on the gateway that the front end's
    /// [`ServiceUiFilter`](crate::ServiceUiFilter) keeps, at its root on the instance's own
    /// host name. None where [`Host::service_roots`] gives none.
    pub fn service_uis(&self, instance_id: &str) -> Result<Vec<ServiceUi>> {
        let instance = self.store.instance(&InstanceId(instance_id.to_owned()))?;
        let Some((plan, keys)) = self.gateway_plan(&instance)? else {
            return Ok(Vec::new());
        };
        let with_ui: BTreeSet<String> = graph_dto(&plan)
            .nodes
            .iter()
            .flat_map(|n| &n.surfaces)
            .flat_map(|s| &s.exposes)
            .filter(|e| e.kind == ExposedKind::Ui)
            .map(|e| keys.module(&e.module))
            .collect();
        let label = dns_label(&self.instances.placement(&instance.id)?.host_label);
        let host = format!("{label}.localhost");
        let mut uis = Vec::new();
        for (key, mut url) in roots_on(&plan, &keys, &Vantage::Host)? {
            if !with_ui.contains(&key) || self.service_uis.as_ref().is_some_and(|keep| !keep(&key))
            {
                continue;
            }
            url.set_host(Some(&host)).map_err(|e| Error::Other {
                message: format!("the UI of `{key}` on `{host}`: {e}"),
            })?;
            uis.push(ServiceUi {
                key,
                url: url.to_string(),
            });
        }
        Ok(uis)
    }
}

/// Each key's root on `plan`'s gateway from `from`: the first listener that exposes one of
/// the key's endpoints (the shared one first), under the service's base path.
fn roots_on(plan: &Plan, keys: &ServiceKeys, from: &Vantage) -> Result<BTreeMap<String, Url>> {
    let mut roots = BTreeMap::new();
    for surface in graph_dto(plan).nodes.iter().flat_map(|n| &n.surfaces) {
        let Some(origin) = plan.gateway_listener_origin(from, surface.host_port) else {
            continue;
        };
        for exposed in &surface.exposes {
            let key = keys.module(&exposed.module);
            if roots.contains_key(&key) {
                continue;
            }
            let base = plan
                .services
                .iter()
                .find(|(id, _)| id.as_str() == exposed.module)
                .and_then(|(_, specs)| specs.iter().find(|s| !s.base_path.is_empty()))
                .map_or("", |s| s.base_path.trim_end_matches('/'));
            let url = Url::parse(&format!("{origin}{base}/")).map_err(|e| Error::Other {
                message: format!("the root of `{key}` (`{origin}{base}/`): {e}"),
            })?;
            roots.insert(key, url);
        }
    }
    Ok(roots)
}
