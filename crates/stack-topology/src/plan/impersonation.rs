//! Emulated public hostnames: the gateway's TLS listener for modules that declare
//! [`impersonated_hosts`](crate::Provides::impersonated_hosts), and the rewrite of gatewayed
//! object-store connections onto the gateway origin.

use std::collections::BTreeMap;

use super::demands::ChosenProviders;
use super::gateway::{
    GATEWAY_CERTS_SERVICE, GATEWAY_TLS_PORT, GatewayConfig, TlsListenerConfig, TlsVirtualHost,
    dns_label, ensure_named_cluster, gateway_tls_trust,
};
use super::resolve::ResolvedGraph;
use super::{PlanCtx, PlanError};
use crate::catalog::module::{ModuleId, PortMapping, ResolvedKnobs};
use crate::model::connection::Connection;
use crate::model::endpoint::RouteIntent;
use crate::model::role::ServiceSpec;

/// Plan the gateway's TLS listener from every module's
/// [`impersonated_hosts_in`](crate::Module::impersonated_hosts_in) its `knobs`, or `None` if
/// no module emulates any.
///
/// Walks modules in dependency order, expanding a `{name}` host once per resource the module
/// provisions, and adds a cluster per declared upstream. A host declared by two modules is a
/// [`PlanError::ImpersonatedHostCollision`].
pub(super) fn plan_impersonation(
    graph: &ResolvedGraph,
    knobs: &BTreeMap<ModuleId, ResolvedKnobs>,
    provisioned_by: &BTreeMap<ModuleId, Vec<String>>,
    gateway: &mut GatewayConfig,
) -> Result<Option<TlsListenerConfig>, PlanError> {
    let mut owner: BTreeMap<String, ModuleId> = BTreeMap::new();
    let mut virtual_hosts: Vec<TlsVirtualHost> = Vec::new();
    for module in &graph.nodes {
        let objects = provisioned_by
            .get(module.id())
            .map(Vec::as_slice)
            .unwrap_or_default();
        for decl in module.impersonated_hosts_in(&knobs[module.id()]).iter() {
            ensure_named_cluster(
                gateway,
                &decl.service,
                decl.service.clone(),
                decl.port,
                false,
            )?;
            let hosts: Vec<String> = if decl.host.contains("{name}") {
                objects
                    .iter()
                    .map(|name| decl.host.replace("{name}", name))
                    .collect()
            } else {
                vec![decl.host.clone()]
            };
            for host in hosts {
                if let Some(first) = owner.get(&host) {
                    return Err(PlanError::ImpersonatedHostCollision {
                        host,
                        first: first.clone(),
                        second: module.id().clone(),
                    });
                }
                owner.insert(host.clone(), module.id().clone());
                match virtual_hosts.iter_mut().find(|v| v.cluster == decl.service) {
                    Some(vhost) => {
                        vhost.hosts.push(host);
                        vhost.response_headers.extend(decl.response_headers.clone());
                    }
                    None => virtual_hosts.push(TlsVirtualHost {
                        cluster: decl.service.clone(),
                        hosts: vec![host],
                        response_headers: decl.response_headers.clone(),
                    }),
                }
            }
        }
    }
    if owner.is_empty() {
        return Ok(None);
    }
    Ok(Some(TlsListenerConfig {
        port: GATEWAY_TLS_PORT,
        virtual_hosts,
        hosts: owner.into_keys().collect(),
        trust: gateway_tls_trust(),
        mint_service: GATEWAY_CERTS_SERVICE.into(),
    }))
}

/// Rewrite every gatewayed object store's resolved connection so its `endpoint` (and the
/// `BlobEndpoint=` inside an Azure connection string) points at the gateway's dedicated
/// listener instead of the provider's in-network address.
///
/// An object-store provider advertises a [`Gatewayed`](RouteIntent::Gatewayed) endpoint;
/// `dedicated_ports` carries the listener host port assigned to it. For each such provider we
/// derive the in-network gateway origin `http://<gateway_service>:<port>` and swap it in for
/// the original origin in every `chosen` connection vended by that provider — keeping any path
/// the original endpoint carried (e.g. Azure's `/devstoreaccount1`). This is what makes
/// consumers (and the provider's own fragment) reach the store through Envoy.
///
/// An [S3-compatible](crate::Module::s3_compatible_in) store is addressed as
/// `http://<endpoint>.<label>.localhost:<port>` instead ([`shared_store_host`]), one name for
/// the host and the network, since a consumer that vends credentials (Unity Catalog) hands that
/// one endpoint to every client. Returns the gateway's extra network aliases that make those
/// names resolve in-network.
pub(super) fn rewrite_gatewayed_object_store_endpoints(
    chosen: &mut ChosenProviders,
    services_of: &mut BTreeMap<ModuleId, Vec<ServiceSpec>>,
    graph: &ResolvedGraph,
    knobs: &BTreeMap<ModuleId, ResolvedKnobs>,
    ctx: &PlanCtx,
    dedicated_ports: &BTreeMap<(String, String), u16>,
) -> Vec<String> {
    let mut aliases: Vec<String> = Vec::new();
    // provider module id → the in-network gateway origin its store is now reached at.
    let mut provider_origin: BTreeMap<ModuleId, String> = BTreeMap::new();
    for module in &graph.nodes {
        // A Kubernetes cluster has no `*.localhost` names; the store keeps the gateway's.
        let shared = module.s3_compatible_in(&knobs[module.id()])
            && ctx.target == crate::target::TargetId::compose();
        let Some(services) = services_of.get_mut(module.id()) else {
            continue;
        };
        for service in services {
            for endpoint in &mut service.endpoints {
                if endpoint.intent == RouteIntent::Gatewayed
                    && let Some(port) =
                        dedicated_ports.get(&(service.name.clone(), endpoint.id.clone()))
                {
                    let host = if shared {
                        let host = shared_store_host(ctx, &endpoint.id);
                        if !aliases.contains(&host) {
                            aliases.push(host.clone());
                        }
                        endpoint.shared_host = Some(host.clone());
                        host
                    } else {
                        ctx.gateway_service.clone()
                    };
                    provider_origin.insert(module.id().clone(), format!("http://{host}:{port}"));
                }
            }
        }
    }
    aliases.sort();
    if provider_origin.is_empty() {
        return aliases;
    }
    for resolved in chosen.values_mut() {
        if let Some(new_origin) = provider_origin.get(&resolved.provider) {
            rewrite_object_store_origin(&mut resolved.connection, new_origin);
        }
    }
    aliases
}

/// Give every [S3-compatible](crate::Module::s3_compatible_in) store of a gateway-less compose
/// environment the endpoint it has behind a gateway, `http://<endpoint>.<label>.localhost:<port>`,
/// with the store itself holding the name ([`shared_store_host`]).
///
/// The store's endpoint is published as `P:P`, on the host port the direct routing picked, and
/// the store listens on `P`. The host resolves `*.localhost` to loopback, and the store's
/// fragment declares the name as its network alias, so the one endpoint a catalog vends works
/// for the server, other containers and host clients alike. Each such endpoint gets the name as
/// its [`shared_host`](crate::Endpoint::shared_host), and the store's connections are rewritten
/// to it. `published` holds each module's port mappings.
pub(super) fn share_direct_store_endpoints(
    chosen: &mut ChosenProviders,
    services_of: &mut BTreeMap<ModuleId, Vec<ServiceSpec>>,
    graph: &ResolvedGraph,
    knobs: &BTreeMap<ModuleId, ResolvedKnobs>,
    ctx: &PlanCtx,
    published: &mut BTreeMap<ModuleId, Vec<PortMapping>>,
) {
    if ctx.target != crate::target::TargetId::compose() {
        return;
    }
    let mut provider_origin: BTreeMap<ModuleId, String> = BTreeMap::new();
    for module in &graph.nodes {
        if !module.s3_compatible_in(&knobs[module.id()]) {
            continue;
        }
        let (Some(services), Some(mappings)) = (
            services_of.get_mut(module.id()),
            published.get_mut(module.id()),
        ) else {
            continue;
        };
        for endpoint in services.iter_mut().flat_map(|s| &mut s.endpoints) {
            let Some(port) = endpoint.host_port else {
                continue;
            };
            if endpoint.intent != RouteIntent::Gatewayed {
                continue;
            }
            for mapping in mappings.iter_mut() {
                if mapping.host == port && mapping.container == endpoint.internal_port {
                    mapping.container = port;
                }
            }
            endpoint.internal_port = port;
            let host = shared_store_host(ctx, &endpoint.id);
            provider_origin.insert(module.id().clone(), format!("http://{host}:{port}"));
            endpoint.shared_host = Some(host);
        }
    }
    for resolved in chosen.values_mut() {
        if let Some(new_origin) = provider_origin.get(&resolved.provider) {
            rewrite_object_store_origin(&mut resolved.connection, new_origin);
        }
    }
}

/// The one hostname an [S3-compatible](crate::Module::s3_compatible_in) store's gatewayed
/// `endpoint` is reached at, `<endpoint>.<label>.localhost` (e.g. `s3.lakehouse.localhost`):
/// loopback on the host, the gateway in-network. Not the gateway's sign-in host
/// (`<label>.localhost`), which in-network callers never resolve to the gateway.
pub(super) fn shared_store_host(ctx: &PlanCtx, endpoint: &str) -> String {
    format!(
        "{}.{}.localhost",
        dns_label(endpoint),
        dns_label(ctx.host_label())
    )
}

/// Mark every object-store connection an [S3-compatible](crate::Module::s3_compatible_in)
/// provider vends, so a consumer registers the store at its own endpoint.
pub(super) fn mark_s3_compatible_stores(
    chosen: &mut ChosenProviders,
    graph: &ResolvedGraph,
    knobs: &BTreeMap<ModuleId, ResolvedKnobs>,
) {
    let compatible: Vec<&ModuleId> = graph
        .nodes
        .iter()
        .filter(|m| m.s3_compatible_in(&knobs[m.id()]))
        .map(|m| m.id())
        .collect();
    for resolved in chosen.values_mut() {
        if compatible.contains(&&resolved.provider)
            && let Connection::ObjectStore { s3_compatible, .. } = &mut resolved.connection
        {
            *s3_compatible = true;
        }
    }
}

/// Swap the origin (`scheme://host:port`) of an object-store connection's `endpoint` — and the
/// `BlobEndpoint=` segment of an Azure connection string — to `new_origin`, preserving any
/// path. A no-op for non-object-store connections.
pub(super) fn rewrite_object_store_origin(connection: &mut Connection, new_origin: &str) {
    let Connection::ObjectStore {
        endpoint,
        credential,
        ..
    } = connection
    else {
        return;
    };
    *endpoint = swap_origin(endpoint, new_origin);
    if let crate::model::connection::ObjectStoreCredential::AzureBlob { connection_string } =
        credential
    {
        // The connection string embeds `BlobEndpoint=<url>;`; rewrite that URL's origin too.
        *connection_string = connection_string
            .split(';')
            .map(|seg| match seg.strip_prefix("BlobEndpoint=") {
                Some(url) => format!("BlobEndpoint={}", swap_origin(url, new_origin)),
                None => seg.to_string(),
            })
            .collect::<Vec<_>>()
            .join(";");
    }
}

/// Replace the `scheme://host[:port]` origin of `url` with `new_origin`, keeping the path.
/// `new_origin` is itself an origin (no trailing path). If `url` has no `://`, it is returned
/// unchanged.
pub(super) fn swap_origin(url: &str, new_origin: &str) -> String {
    match url.split_once("://") {
        Some((_scheme, rest)) => {
            // The path is everything from the first '/' after the authority.
            match rest.find('/') {
                Some(slash) => format!("{}{}", new_origin, &rest[slash..]),
                None => new_origin.to_string(),
            }
        }
        None => url.to_string(),
    }
}
