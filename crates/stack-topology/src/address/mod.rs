//! The single source of addressing truth: [`ServiceRef`] and its
//! [`address`](ServiceRef::address) / [`address_direct`](ServiceRef::address_direct).
//!
//! A [`ServiceRef`] is obtained from a [`Plan`](crate::Plan) — by id with
//! [`Plan::service`](crate::Plan::service) or by role with
//! [`Plan::service_by_role`](crate::Plan::service_by_role) — and bundles the resolved
//! service with the plan's routing and gateway facts, so resolving a URL needs only the
//! caller's [`Vantage`] and the endpoint id.
//!
//! The platform's posture is *everything goes through the gateway* — so the default,
//! [`address`](ServiceRef::address), routes through the gateway whenever the plan assigned
//! the endpoint a route, and only falls back to a direct address when it doesn't (a database
//! port, an in-process service, anything the planner left off the surface).
//! [`address_direct`](ServiceRef::address_direct) is the explicit escape hatch for the rare
//! case a gatewayed endpoint must be reached straight.
//!
//! A **direct** address depends on the caller's [`Vantage`] and the callee's [`Placement`]:
//!
//! | from \ to        | `Container`                 | `Host` / `InProcess`          |
//! |------------------|-----------------------------|-------------------------------|
//! | `Container`      | `<service_dns>:<internal>`  | `host.docker.internal:<host>` |
//! | `Host`           | `localhost:<host>`          | `127.0.0.1:<host‖internal>`   |
//! | `InProcess`      | `localhost:<host>`          | `127.0.0.1:<host‖internal>`   |
//! | `Remote`         | unreachable                 | unreachable                   |
//!
//! An [`External`](Placement::External) callee is reached at its origin from every vantage. A
//! [`Remote`](Vantage::Remote) caller (a module hosted on a site, such as a Neon Function)
//! reaches *only* those: a container, a host process and the stack's gateway are all
//! [`AddressError::Unreachable`] from there. The planner relies on this to reject an edge from a
//! function-hosted module to anything the stack runs.
//!
//! A **gateway** address ignores the callee's own placement — it is *the gateway's* address
//! (for the route's [`Listener`]), plus the route prefix: the gateway is reached at
//! `envoy:10000` from a container and at `localhost:<host_port>` from the host / in-process
//! (or the dedicated listener's port for a [`Listener::Dedicated`] route).
//!
//! An endpoint with a [`shared_host`](crate::Endpoint::shared_host) keeps the port either rule
//! gives it, but is named by that host from every vantage.
//!
//! Resolution is pure. The runtime facts it needs — the gateway's service name and ports —
//! are the ones the [`Plan`](crate::Plan) captured at plan time.

use url::Url;

use crate::model::endpoint::{Endpoint, Scheme};
use crate::model::placement::{HOST_GATEWAY_DNS, Placement, Vantage};
use crate::model::role::ServiceSpec;
use crate::plan::GatewayFacts;
use crate::plan::routing::{AssignedRoute, Listener, RoutePlan};

/// What can go wrong resolving an address.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum AddressError {
    /// The named endpoint is not on the callee service.
    #[error("service `{service}` has no endpoint `{endpoint}`")]
    UnknownEndpoint { service: String, endpoint: String },
    /// The named service is not one of the module's resolved services.
    #[error("module `{module}` has no service `{service}`")]
    UnknownService { module: String, service: String },
    /// A host-vantage caller needs the callee's host-published port, but the
    /// endpoint declares none.
    #[error(
        "endpoint `{endpoint}` on `{service}` has no host_port, required to reach it from the host"
    )]
    NoHostPort { service: String, endpoint: String },
    /// A [`Remote`](Vantage::Remote) caller can't reach the callee: it runs in the stack (or on
    /// the host), and a site outside the stack reaches only external origins.
    #[error("service `{service}` runs {placement}, which a caller outside the stack can't reach")]
    Unreachable {
        /// The callee service.
        service: String,
        /// Where it runs, for the message (`in a container`, `on the host`, …).
        placement: &'static str,
    },
    /// The resolved components did not form a valid URL.
    #[error("could not build a URL from the resolved address `{0}`")]
    InvalidUrl(String),
    /// [`Plan::service_by_role`](crate::Plan::service_by_role) found no service filling the role.
    #[error("no service fills role `{0}` in this plan")]
    NoSuchRole(String),
    /// [`Plan::service_by_role`](crate::Plan::service_by_role) found more than one service
    /// filling the role, so the lookup is ambiguous — address by id instead.
    #[error("role `{role}` is filled by multiple services {services:?}; address one by id")]
    AmbiguousRole {
        /// The over-subscribed role.
        role: String,
        /// The service names filling it (sorted).
        services: Vec<String>,
    },
}

/// A resolved service together with the routing context needed to address it.
///
/// Borrowed from a [`Plan`](crate::Plan); obtain one with
/// [`Plan::service`](crate::Plan::service), [`Plan::service_named`](crate::Plan::service_named),
/// or [`Plan::service_by_role`](crate::Plan::service_by_role). It carries the plan's
/// [`RoutePlan`] and gateway facts, so [`address`](Self::address) needs only the caller's
/// [`Vantage`] and the endpoint id.
#[derive(Clone, Copy, Debug)]
pub struct ServiceRef<'a> {
    spec: &'a ServiceSpec,
    routes: &'a RoutePlan,
    facts: &'a GatewayFacts,
}

impl<'a> ServiceRef<'a> {
    /// Build a service reference from its parts. Crate-internal; consumers obtain one from a
    /// [`Plan`](crate::Plan).
    pub(crate) fn new(
        spec: &'a ServiceSpec,
        routes: &'a RoutePlan,
        facts: &'a GatewayFacts,
    ) -> Self {
        ServiceRef {
            spec,
            routes,
            facts,
        }
    }

    /// The underlying resolved [`ServiceSpec`] (placement, endpoints, role, …) — for
    /// inspection or visualization.
    pub fn spec(&self) -> &'a ServiceSpec {
        self.spec
    }

    /// Resolve the URL a caller at `from` should use to reach `endpoint_id`, **through the
    /// gateway when the plan assigned this endpoint a route**.
    ///
    /// When the plan has an [`AssignedRoute`] for this endpoint, the address is the gateway
    /// listener's plus the assigned prefix; otherwise it resolves directly (a database port,
    /// an in-process service, or anything the planner did not front). To force a direct
    /// address for a gatewayed endpoint — the rare exception — use
    /// [`address_direct`](Self::address_direct).
    pub fn address(&self, from: Vantage, endpoint_id: &str) -> Result<Url, AddressError> {
        let endpoint = lookup(self.spec, endpoint_id)?;
        if let Placement::External { origin, .. } = &self.spec.placement {
            return external_url(origin, endpoint);
        }
        // Not even through the gateway: it is on the stack's network too.
        reject_remote(&from, self.spec)?;
        let (scheme, (host, port, path)) = match self.routes.get(&self.spec.name, endpoint_id) {
            Some(route) => gateway_target(&from, route, endpoint, self.facts),
            None => (endpoint.scheme, direct_target(&from, self.spec, endpoint)?),
        };
        // A shared host names the endpoint from every vantage, and the planner gave it the
        // same port on both sides of the boundary, so only the host changes.
        let host = endpoint.shared_host.clone().unwrap_or(host);
        finish(scheme, (host, port, path))
    }

    /// Resolve the **direct** URL a caller at `from` should use to reach `endpoint_id`,
    /// bypassing the gateway even if the endpoint is gatewayed. The explicit escape hatch from
    /// the gateway-by-default posture of [`address`](Self::address).
    pub fn address_direct(&self, from: Vantage, endpoint_id: &str) -> Result<Url, AddressError> {
        let endpoint = lookup(self.spec, endpoint_id)?;
        if let Placement::External { origin, .. } = &self.spec.placement {
            return external_url(origin, endpoint);
        }
        reject_remote(&from, self.spec)?;
        let target = direct_target(&from, self.spec, endpoint)?;
        finish(endpoint.scheme, target)
    }
}

/// A resolved (host, port, path) triple before it is rendered to a [`Url`].
type Target = (String, u16, String);

fn lookup<'a>(to: &'a ServiceSpec, endpoint_id: &str) -> Result<&'a Endpoint, AddressError> {
    to.endpoint(endpoint_id)
        .ok_or_else(|| AddressError::UnknownEndpoint {
            service: to.name.clone(),
            endpoint: endpoint_id.to_string(),
        })
}

fn finish(scheme: Scheme, target: Target) -> Result<Url, AddressError> {
    let (host, port, path) = target;
    build_url(scheme, &host, port, &path)
        .ok_or_else(|| AddressError::InvalidUrl(format!("{host}:{port}{path}")))
}

/// The gateway's shared-listener origin (`scheme://host:port`) as reached from `from`: the
/// gateway's compose service (or its secure in-network alias) on its internal port from a
/// container, `localhost` (or the secure `*.localhost` host, over HTTPS) on the host-published
/// port otherwise. See [`GatewayFacts::shared_listener`].
pub(crate) fn gateway_origin(from: &Vantage, facts: &GatewayFacts) -> Result<Url, AddressError> {
    if from.is_remote() {
        return Err(AddressError::Unreachable {
            service: facts.service.clone(),
            placement: "in a container",
        });
    }
    let (scheme, host, port) = facts.shared_listener(from);
    finish(scheme, (host, port, String::new()))
}

/// The address of an [`External`](Placement::External) service's `endpoint`: its origin plus
/// the endpoint's mount prefix and path, identical from every vantage.
///
/// An origin that is one `${VAR}` reference (a function's URL, read from the environment at
/// launch) is addressed as a [placeholder origin](placeholder_origin), which
/// [`restore_refs`] turns back into the reference once the URL is a string.
fn external_url(origin: &str, endpoint: &Endpoint) -> Result<Url, AddressError> {
    let invalid = || AddressError::InvalidUrl(origin.to_string());
    let parsed = match whole_ref(origin) {
        Some(var) => Url::parse(&placeholder_origin(var)),
        // A reference inside an origin can't be addressed until it is resolved.
        None if origin.contains("${") => return Err(invalid()),
        None => Url::parse(origin),
    };
    let mut url = parsed.map_err(|_| invalid())?;
    let path = format!(
        "{}{}{}",
        url.path().trim_end_matches('/'),
        endpoint.mount_prefix.as_deref().unwrap_or_default(),
        endpoint.path
    );
    if !path.is_empty() {
        url.set_path(&path);
    }
    Ok(url)
}

/// An [`External`](Placement::External) origin as a URL: the origin itself, or, when it is one
/// `${VAR}` reference not resolved yet (a plan without secrets), its
/// [placeholder origin](placeholder_origin). `None` for anything else that isn't a URL.
pub(crate) fn origin_url(origin: &str) -> Option<Url> {
    match whole_ref(origin) {
        Some(var) => Url::parse(&placeholder_origin(var)).ok(),
        None if origin.contains("${") => None,
        None => Url::parse(origin).ok(),
    }
}

/// The host a placeholder origin's URL carries, before the hex-encoded variable name.
const PLACEHOLDER_HOST_PREFIX: &str = "trestle-ref-";
/// The reserved TLD placeholder hosts sit under, so one is never a real host.
const PLACEHOLDER_HOST_SUFFIX: &str = ".invalid";

/// The variable `s` reads when it is exactly one `${VAR}` reference.
pub(crate) fn whole_ref(s: &str) -> Option<&str> {
    let name = s.strip_prefix("${")?.strip_suffix('}')?;
    let valid = name
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    valid.then_some(name)
}

/// A URL origin standing for the `${var}` reference: `https://trestle-ref-<hex>.invalid`. Host
/// names are case-insensitive, so the name is hex-encoded to survive URL parsing.
fn placeholder_origin(var: &str) -> String {
    format!(
        "https://{PLACEHOLDER_HOST_PREFIX}{}{PLACEHOLDER_HOST_SUFFIX}",
        hex_encode(var)
    )
}

fn hex_encode(s: &str) -> String {
    s.bytes().map(|b| format!("{b:02x}")).collect()
}

/// The variable a bare [placeholder](placeholder_origin) host stands for (a function's URL
/// not resolved yet, as an Envoy cluster's address); `None` for a real host.
pub(crate) fn placeholder_var(host: &str) -> Option<String> {
    if !host.starts_with(PLACEHOLDER_HOST_PREFIX) {
        return None;
    }
    let restored = restore_refs(host);
    let var = restored.strip_prefix("${")?.strip_suffix('}')?;
    Some(var.to_string())
}

/// `s` with every [placeholder origin](placeholder_origin), and every bare placeholder host,
/// put back as the `${VAR}` reference it stands for.
pub(crate) fn restore_refs(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find(PLACEHOLDER_HOST_PREFIX) {
        let hex_start = at + PLACEHOLDER_HOST_PREFIX.len();
        let hex_len = rest[hex_start..]
            .find(|c: char| !c.is_ascii_hexdigit())
            .unwrap_or(rest.len() - hex_start);
        let hex = &rest[hex_start..hex_start + hex_len];
        let after = &rest[hex_start + hex_len..];
        let decoded = (hex.len().is_multiple_of(2) && after.starts_with(PLACEHOLDER_HOST_SUFFIX))
            .then(|| {
                (0..hex.len())
                    .step_by(2)
                    .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok())
                    .collect::<Option<Vec<u8>>>()
                    .and_then(|b| String::from_utf8(b).ok())
            })
            .flatten();
        let Some(var) = decoded else {
            out.push_str(&rest[..hex_start]);
            rest = &rest[hex_start..];
            continue;
        };
        // Drop the scheme the placeholder origin added: the reference holds its own.
        let head = &rest[..at];
        let head = head.strip_suffix("https://").unwrap_or(head);
        out.push_str(head);
        out.push_str(&format!("${{{var}}}"));
        rest = &after[PLACEHOLDER_HOST_SUFFIX.len()..];
    }
    out.push_str(rest);
    out
}

/// Where `placement` runs, as an [`AddressError::Unreachable`] message puts it.
fn placement_phrase(placement: &Placement) -> &'static str {
    match placement {
        Placement::Container { .. } => "in a container",
        Placement::Host => "on the host",
        Placement::InProcess => "in the host process",
        Placement::External { .. } => "outside the stack",
    }
}

/// [`AddressError::Unreachable`] when a [`Remote`](Vantage::Remote) caller targets anything but an
/// [`External`](Placement::External) service.
fn reject_remote(from: &Vantage, to: &ServiceSpec) -> Result<(), AddressError> {
    if from.is_remote() && !matches!(to.placement, Placement::External { .. }) {
        return Err(unreachable(to));
    }
    Ok(())
}

/// [`AddressError::Unreachable`] for `to`.
fn unreachable(to: &ServiceSpec) -> AddressError {
    AddressError::Unreachable {
        service: to.name.clone(),
        placement: placement_phrase(&to.placement),
    }
}

/// Whether a caller at `from` can reach `to` at all, wherever its endpoints are.
///
/// A [`Remote`](Vantage::Remote) caller reaches an [`External`](Placement::External) service on
/// its own site (a Lakebase database from a Databricks App on the same workspace) and one on any
/// other site or none, at its public origin; nothing else.
pub(crate) fn reachable(from: &Vantage, to: &ServiceSpec) -> Result<(), AddressError> {
    reject_remote(from, to)
}

/// The URL a caller at `from` reaches a protocol served at `path` on `endpoint` of `to` with,
/// directly (never through the gateway): `scheme://host:port<path>` for a service the stack
/// runs, or the origin followed by `path` for an [`External`](Placement::External) one (a
/// `${VAR}` origin stays a reference). What a platform-feature integration's endpoint is.
pub(crate) fn protocol_url(
    from: &Vantage,
    to: &ServiceSpec,
    endpoint: &Endpoint,
    path: &str,
) -> Result<String, AddressError> {
    if let Placement::External { origin, .. } = &to.placement {
        return Ok(format!("{}{path}", origin.trim_end_matches('/')));
    }
    let (host, port, _) = direct_target(from, to, endpoint)?;
    Ok(format!(
        "{}://{host}:{port}{path}",
        endpoint.scheme.url_scheme()
    ))
}

/// The (host, port, path) for a direct reach — straight to the callee. Never called for an
/// [`External`](Placement::External) service (see [`external_url`]).
fn direct_target(
    from: &Vantage,
    to: &ServiceSpec,
    endpoint: &Endpoint,
) -> Result<Target, AddressError> {
    let host = match (from, &to.placement) {
        // Inside the stack's network, a container is reached by its DNS name on its
        // internal port.
        (Vantage::Container, Placement::Container { service }) => service.clone(),
        // Crossing the boundary toward the host (a host process or the in-process
        // host itself) — the container reaches it via the host-gateway DNS name on
        // the host-published port.
        (Vantage::Container, Placement::Host | Placement::InProcess) => {
            HOST_GATEWAY_DNS.to_string()
        }
        // A host-side or in-process caller reaching a container goes to the
        // container's host-published port on localhost.
        (Vantage::Host | Vantage::InProcess, Placement::Container { .. }) => {
            "localhost".to_string()
        }
        // Host/in-process caller reaching a host process or another in-process
        // service: loopback.
        (Vantage::Host | Vantage::InProcess, Placement::Host | Placement::InProcess) => {
            "127.0.0.1".to_string()
        }
        (_, Placement::External { origin, .. }) => {
            return Err(AddressError::InvalidUrl(origin.clone()));
        }
        // Outside the stack, nothing in it is in reach.
        (Vantage::Remote { .. }, _) => return Err(unreachable(to)),
    };

    // Port: a container-internal target uses its internal port; everything that
    // crosses to or lives on the host uses the host-published port.
    let port = match (from, &to.placement) {
        (Vantage::Container, Placement::Container { .. }) => endpoint.internal_port,
        // A host/in-process service's bound port is its host port; fall back to
        // the internal port when none is declared separately (they coincide for a
        // host-bound sidecar).
        (_, Placement::Host | Placement::InProcess | Placement::External { .. }) => {
            endpoint.host_port.unwrap_or(endpoint.internal_port)
        }
        // Reaching a container from the host requires its host-published port.
        (Vantage::Host | Vantage::InProcess, Placement::Container { .. }) => {
            endpoint.host_port.ok_or_else(|| AddressError::NoHostPort {
                service: to.name.clone(),
                endpoint: endpoint.id.clone(),
            })?
        }
        (Vantage::Remote { .. }, _) => return Err(unreachable(to)),
    };

    Ok((host, port, endpoint.path.clone()))
}

/// The scheme and (host, port, path) for a gateway reach — the gateway listener's address
/// plus the coordinator-assigned prefix. The callee's own placement is irrelevant
/// here; what matters is the assigned route's [`Listener`]. The endpoint's scheme is kept,
/// except that an HTTP endpoint on a shared listener that serves HTTPS is reached over HTTPS.
fn gateway_target(
    from: &Vantage,
    route: &AssignedRoute,
    endpoint: &Endpoint,
    facts: &GatewayFacts,
) -> (Scheme, Target) {
    let (scheme, host, port) = match (from, &route.listener) {
        // The shared listener's origin depends on the vantage and on whether it serves HTTPS.
        (_, Listener::Shared) => {
            let (listener_scheme, host, port) = facts.shared_listener(from);
            let scheme = match (endpoint.scheme, listener_scheme) {
                (Scheme::Http, Scheme::Https) => Scheme::Https,
                (scheme, _) => scheme,
            };
            (scheme, host, port)
        }
        // A gated dedicated listener under forward-auth serves the shared listener's secure
        // origin (same hosts and scheme), on its own port.
        (_, Listener::Dedicated { port }) if endpoint.route.gated && facts.secure.is_some() => {
            let (listener_scheme, host, _) = facts.shared_listener(from);
            let scheme = match (endpoint.scheme, listener_scheme) {
                (Scheme::Http, Scheme::Https) => Scheme::Https,
                (scheme, _) => scheme,
            };
            (scheme, host, *port)
        }
        // From inside the compose network, the gateway is just another container: a
        // dedicated listener listens on its declared port (we control both ends, so no remap).
        (Vantage::Container, Listener::Dedicated { port }) => {
            (endpoint.scheme, facts.service.clone(), *port)
        }
        // From the host or in-process, a dedicated listener is reached on localhost. (A remote
        // caller never gets here: `address` rejects it first.)
        (
            Vantage::Host | Vantage::InProcess | Vantage::Remote { .. },
            Listener::Dedicated { port },
        ) => (endpoint.scheme, "localhost".to_string(), *port),
    };

    // Client-facing path is the route prefix followed by the endpoint's own path.
    // For a UI the prefix is the service's base path and the endpoint path is
    // typically empty; for an API the endpoint path nests below the prefix. The
    // gateway applies any upstream `rewrite` itself — that is not part of the
    // client-facing address. Collapse a double slash at the join (a prefix ending
    // in `/` meeting a path beginning with `/`) — the `url` crate does not
    // normalize interior `//`, so we do it here to keep the address well-formed.
    let path = join_path(&route.prefix, &endpoint.path);
    (scheme, (host, port, path))
}

/// Join a route prefix and an endpoint path, collapsing a single `/` at the seam
/// so a trailing-slash prefix and a leading-slash path don't yield `//`.
fn join_path(prefix: &str, path: &str) -> String {
    match (prefix.ends_with('/'), path.starts_with('/')) {
        (true, true) => format!("{}{}", prefix, &path[1..]),
        _ => format!("{prefix}{path}"),
    }
}

/// Assemble a URL from parts.
///
/// `tcp://` targets carry no path; a non-empty path on a `Tcp` endpoint is a
/// modeling error (a raw port has no path), so we debug-assert rather than
/// silently drop it.
///
/// Note: the `url` crate elides a scheme's *default* port from the rendered
/// string (`http://h:80` → `http://h`). That is correct URL semantics, and these
/// services never bind 80/443 in practice; callers that need a bare `host:port`
/// authority should read [`Url::host`]/[`Url::port_or_known_default`] rather than
/// parse the string.
fn build_url(scheme: Scheme, host: &str, port: u16, path: &str) -> Option<Url> {
    debug_assert!(
        scheme != Scheme::Tcp || path.is_empty(),
        "tcp endpoint carries a non-empty path `{path}`; tcp targets have no path"
    );
    let base = format!("{}://{host}:{port}", scheme.url_scheme());
    let mut url = Url::parse(&base).ok()?;
    if scheme != Scheme::Tcp && !path.is_empty() {
        url.set_path(path);
    }
    Some(url)
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_reference_origin_round_trips_through_a_url() {
        let endpoint = Endpoint::api("rest", 8080, "/api/2.1/unity-catalog", Rewrite::Inherit);
        let url = external_url("${UNITYCATALOG_FUNCTION_URL}", &endpoint).unwrap();
        assert_eq!(
            restore_refs(url.as_str()),
            "${UNITYCATALOG_FUNCTION_URL}/api/2.1/unity-catalog"
        );
        assert_eq!(
            restore_refs(url.host_str().unwrap()),
            "${UNITYCATALOG_FUNCTION_URL}"
        );
        // Anything else is left alone, including near misses.
        for s in [
            "https://trestle-ref-zz.invalid",
            "https://trestle-ref-414.invalid",
            "trestle-ref-41",
            "plain",
        ] {
            assert_eq!(restore_refs(s), s);
        }
        // A reference inside an origin isn't one origin.
        assert!(external_url("https://${HOST}.example.com", &endpoint).is_err());
    }

    #[test]
    fn an_external_address_keeps_the_mount_prefix_and_the_origins_path() {
        let endpoint = Endpoint::api("rest", 8080, "/api/2.1/unity-catalog", Rewrite::Inherit);
        for origin in ["https://fn.example.com", "https://fn.example.com/"] {
            assert_eq!(
                external_url(origin, &endpoint).unwrap().as_str(),
                "https://fn.example.com/api/2.1/unity-catalog"
            );
        }
        assert_eq!(
            external_url("https://fn.example.com/base/", &endpoint)
                .unwrap()
                .as_str(),
            "https://fn.example.com/base/api/2.1/unity-catalog"
        );
        let internal = Endpoint::internal("sql", Scheme::Tcp, 5432, None);
        assert_eq!(
            external_url("tcp://db.example.com:5432", &internal)
                .unwrap()
                .as_str(),
            "tcp://db.example.com:5432"
        );
    }

    use super::*;
    use crate::model::endpoint::{Rewrite, RouteIntent, Scheme};
    use crate::model::placement::Placement;
    use crate::model::role::Role;
    use crate::plan::routing::{AssignedRoute, Listener, RoutePlan};

    fn facts() -> GatewayFacts {
        GatewayFacts {
            service: "envoy".into(),
            internal_port: 10000,
            host_port: 9080,
            secure: None,
        }
    }

    /// A shared-listener API route the coordinator assigned at `prefix`.
    fn api_route(prefix: &str) -> AssignedRoute {
        AssignedRoute {
            prefix: prefix.into(),
            rewrite: None,
            listener: Listener::Shared,
            base_path: None,
        }
    }

    /// A host-bound catalog sidecar: bound to a dynamic host port, reached over REST.
    /// Reached directly (not through the gateway), so its endpoint is
    /// [`RouteIntent::Internal`]. `host_port == internal_port` because it is a single host
    /// process.
    fn host_catalog(port: u16) -> ServiceSpec {
        ServiceSpec {
            name: "unity-catalog-oss".into(),
            role: Role::data_catalog(),
            placement: Placement::Host,
            endpoints: vec![Endpoint {
                id: "rest".into(),
                scheme: Scheme::Http,
                internal_port: port,
                host_port: Some(port),
                intent: RouteIntent::Internal,
                path: "/api/2.1/unity-catalog/".into(),
                mount_prefix: None,
                rewrite: crate::model::endpoint::Rewrite::Inherit,
                route: Default::default(),
                shared_host: None,
            }],
            depends_on: vec![],
            base_path: String::new(),
        }
    }

    /// Postgres in a container: reached only inside the network on `db:5432`.
    fn container_postgres() -> ServiceSpec {
        ServiceSpec {
            name: "postgres".into(),
            role: Role::relational_db(),
            placement: Placement::Container {
                service: "db".into(),
            },
            endpoints: vec![Endpoint::internal("sql", Scheme::Tcp, 5432, None)],
            depends_on: vec![],
            base_path: String::new(),
        }
    }

    /// Marquez in a container; its lineage endpoint is an API the gateway can front.
    fn container_marquez() -> ServiceSpec {
        ServiceSpec {
            name: "marquez".into(),
            role: Role::lineage(),
            placement: Placement::Container {
                service: "marquez-api".into(),
            },
            endpoints: vec![Endpoint::api(
                "lineage",
                5000,
                "/api/v1/lineage",
                crate::model::endpoint::Rewrite::Inherit,
            )],
            depends_on: vec![],
            base_path: String::new(),
        }
    }

    /// MLflow in a container; its UI can take a base path (`--static-prefix`), so
    /// the planner can front it on the shared gateway without breaking links.
    fn container_mlflow_ui() -> ServiceSpec {
        ServiceSpec {
            name: "mlflow".into(),
            role: Role::experiment_tracking(),
            placement: Placement::Container {
                service: "mlflow".into(),
            },
            endpoints: vec![Endpoint::ui_prefixable("ui", 5000, None)],
            depends_on: vec![],
            base_path: String::new(),
        }
    }

    /// [`ServiceRef::address`] (gateway-when-the-plan-assigns-it) as a string.
    fn addr(from: Vantage, to: &ServiceSpec, ep: &str, plan: &RoutePlan) -> String {
        let facts = facts();
        ServiceRef::new(to, plan, &facts)
            .address(from, ep)
            .unwrap()
            .to_string()
    }

    /// A caller on the unnamed Neon site.
    fn remote() -> Vantage {
        Vantage::Remote {
            site: crate::SiteId::of("neon"),
        }
    }

    #[test]
    fn remote_reaches_only_external_origins() {
        let facts = facts();
        let mut routed = RoutePlan::new();
        routed.assign("marquez", "lineage", api_route("/api/v1/lineage"));
        let mut in_process = host_catalog(54321);
        in_process.placement = Placement::InProcess;
        // Everything the stack runs is out of reach, routed through the gateway or not.
        for (spec, endpoint, routes) in [
            (container_postgres(), "sql", RoutePlan::new()),
            (container_marquez(), "lineage", routed.clone()),
            (host_catalog(54321), "rest", RoutePlan::new()),
            (in_process, "rest", RoutePlan::new()),
        ] {
            let svc = ServiceRef::new(&spec, &routes, &facts);
            let unreachable = |e: AddressError| matches!(e, AddressError::Unreachable { ref service, .. } if *service == spec.name);
            let ep = spec.endpoint(endpoint).unwrap();
            for err in [
                svc.address(remote(), endpoint).unwrap_err(),
                svc.address_direct(remote(), endpoint).unwrap_err(),
                protocol_url(&remote(), &spec, ep, "").unwrap_err(),
            ] {
                assert!(unreachable(err), "{}", spec.name);
            }
            assert!(reachable(&remote(), &spec).is_err());
        }
        assert!(matches!(
            gateway_origin(&remote(), &facts),
            Err(AddressError::Unreachable { .. })
        ));

        // An external origin is reached from a remote caller as from every other vantage: on
        // the caller's own site, on another site, or on none.
        let mut function = container_marquez();
        function.placement = Placement::External {
            origin: "${LINEAGE_FUNCTION_URL}".into(),
            site: Some(crate::SiteId::of("neon")),
        };
        let ep = function.endpoint("lineage").unwrap().clone();
        for from in [
            remote(),
            Vantage::Remote {
                site: crate::SiteId::named("neon", "other"),
            },
            Vantage::Remote {
                site: crate::SiteId::of("databricks"),
            },
            Vantage::Container,
            Vantage::Host,
            Vantage::InProcess,
        ] {
            let svc = ServiceRef::new(&function, &routed, &facts);
            assert_eq!(
                restore_refs(svc.address(from.clone(), "lineage").unwrap().as_str()),
                "${LINEAGE_FUNCTION_URL}/api/v1/lineage"
            );
            assert_eq!(
                protocol_url(&from, &function, &ep, "/v1/x").unwrap(),
                "${LINEAGE_FUNCTION_URL}/v1/x"
            );
            assert!(reachable(&from, &function).is_ok());
        }
    }

    #[test]
    fn a_protocol_url_is_the_direct_authority_plus_the_offer_path() {
        let pg = container_postgres();
        let ep = pg.endpoint("sql").unwrap();
        assert_eq!(
            protocol_url(&Vantage::Container, &pg, ep, "").unwrap(),
            "tcp://db:5432"
        );
        let marquez = container_marquez();
        let ep = marquez.endpoint("lineage").unwrap();
        // The offer's path replaces the endpoint's own, and the gateway is never in the way.
        assert_eq!(
            protocol_url(&Vantage::Container, &marquez, ep, "/v1/traces").unwrap(),
            "http://marquez-api:5000/v1/traces"
        );
        let uc = host_catalog(54321);
        assert_eq!(
            protocol_url(&Vantage::Container, &uc, &uc.endpoints[0], "").unwrap(),
            "http://host.docker.internal:54321"
        );
    }

    #[test]
    fn host_bound_catalog_is_reached_from_each_vantage() {
        let uc = host_catalog(54321);
        let cases = [
            // A container crosses the boundary via host.docker.internal.
            (
                Vantage::Container,
                "http://host.docker.internal:54321/api/2.1/unity-catalog/",
            ),
            // In-process and host-side callers reach a host-bound sidecar on loopback.
            (
                Vantage::InProcess,
                "http://127.0.0.1:54321/api/2.1/unity-catalog/",
            ),
            (
                Vantage::Host,
                "http://127.0.0.1:54321/api/2.1/unity-catalog/",
            ),
        ];
        for (from, want) in cases {
            assert_eq!(
                addr(from.clone(), &uc, "rest", &RoutePlan::new()),
                want,
                "{from:?}"
            );
        }
    }

    #[test]
    fn container_to_container_uses_compose_dns() {
        // mlflow/marquez (container) → postgres (container) on db:5432.
        let pg = container_postgres();
        assert_eq!(
            addr(Vantage::Container, &pg, "sql", &RoutePlan::new()),
            "tcp://db:5432"
        );
    }

    #[test]
    fn host_to_container_without_host_port_errors() {
        // Postgres is not host-published; a host caller cannot reach it directly.
        let pg = container_postgres();
        let facts = facts();
        let empty = RoutePlan::new();
        let err = ServiceRef::new(&pg, &empty, &facts)
            .address(Vantage::Host, "sql")
            .unwrap_err();
        assert!(matches!(err, AddressError::NoHostPort { .. }));
    }

    #[test]
    fn in_process_to_marquez_defaults_through_gateway() {
        // An in-process caller reaches a gatewayed service through the gateway on its
        // host-published port.
        let marquez = container_marquez();
        let mut plan = RoutePlan::new();
        plan.assign("marquez", "lineage", api_route("/api/v1/lineage"));
        assert_eq!(
            addr(Vantage::InProcess, &marquez, "lineage", &plan),
            "http://localhost:9080/api/v1/lineage"
        );
    }

    #[test]
    fn container_to_gatewayed_service_uses_envoy_internal() {
        // An in-container caller reaches a gatewayed service at the gateway's internal
        // listener (envoy:10000), not its host-published port (localhost:9080).
        let marquez = container_marquez();
        let mut plan = RoutePlan::new();
        plan.assign("marquez", "lineage", api_route("/api/v1/lineage"));
        assert_eq!(
            addr(Vantage::Container, &marquez, "lineage", &plan),
            "http://envoy:10000/api/v1/lineage"
        );
    }

    #[test]
    fn ui_route_fronts_at_assigned_base_path() {
        let mlflow = container_mlflow_ui();
        let mut plan = RoutePlan::new();
        plan.assign(
            "mlflow",
            "ui",
            AssignedRoute {
                prefix: "/mlflow".into(),
                rewrite: None,
                listener: Listener::Shared,
                base_path: Some("/mlflow".into()),
            },
        );
        // Host UI reaches the MLflow UI at the shared gateway under /mlflow.
        assert_eq!(
            addr(Vantage::Host, &mlflow, "ui", &plan),
            "http://localhost:9080/mlflow"
        );
        // In-container caller reaches the same UI via envoy:10000/mlflow.
        assert_eq!(
            addr(Vantage::Container, &mlflow, "ui", &plan),
            "http://envoy:10000/mlflow"
        );
    }

    #[test]
    fn dedicated_listener_uses_its_own_port() {
        // A UI the planner put on its own external port (e.g. it couldn't take a
        // base path) is reached at that port, not the shared one.
        let mlflow = container_mlflow_ui();
        let mut plan = RoutePlan::new();
        plan.assign(
            "mlflow",
            "ui",
            AssignedRoute {
                prefix: "/".into(),
                rewrite: None,
                listener: Listener::Dedicated { port: 9443 },
                base_path: Some("/".into()),
            },
        );
        // Host caller hits the dedicated host port.
        assert_eq!(
            addr(Vantage::Host, &mlflow, "ui", &plan),
            "http://localhost:9443/"
        );
        // In-container caller hits the same listener on the gateway container.
        assert_eq!(
            addr(Vantage::Container, &mlflow, "ui", &plan),
            "http://envoy:9443/"
        );
    }

    #[test]
    fn address_direct_bypasses_gateway() {
        // Marquez is gatewayed in this plan, but address_direct reaches its container directly.
        let marquez = container_marquez();
        let mut plan = RoutePlan::new();
        plan.assign("marquez", "lineage", api_route("/api/v1/lineage"));
        assert_eq!(
            addr(Vantage::Container, &marquez, "lineage", &plan),
            "http://envoy:10000/api/v1/lineage"
        );
        let facts = facts();
        let direct = ServiceRef::new(&marquez, &plan, &facts)
            .address_direct(Vantage::Container, "lineage")
            .unwrap();
        assert_eq!(direct.to_string(), "http://marquez-api:5000/");
    }

    #[test]
    fn unknown_endpoint_errors() {
        let uc = host_catalog(54321);
        let facts = facts();
        let empty = RoutePlan::new();
        let svc = ServiceRef::new(&uc, &empty, &facts);
        let err = svc.address(Vantage::Host, "nope").unwrap_err();
        assert!(matches!(err, AddressError::UnknownEndpoint { .. }));
        let err = svc.address_direct(Vantage::Host, "nope").unwrap_err();
        assert!(matches!(err, AddressError::UnknownEndpoint { .. }));
    }

    #[test]
    fn api_gateway_route_with_path_concatenates() {
        // An API endpoint fronted by the gateway that also has its own nested path.
        let mut uc = host_catalog(54321);
        uc.placement = Placement::Container {
            service: "unitycatalog".into(),
        };
        uc.endpoints[0].intent = RouteIntent::Api;
        let mut plan = RoutePlan::new();
        plan.assign(
            "unity-catalog-oss",
            "rest",
            api_route("/api/2.1/unity-catalog"),
        );
        // prefix (no trailing slash) + path (leading slash) join cleanly.
        assert_eq!(
            addr(Vantage::Container, &uc, "rest", &plan),
            "http://envoy:10000/api/2.1/unity-catalog/api/2.1/unity-catalog/"
        );
    }

    #[test]
    fn gateway_join_collapses_double_slash_at_seam() {
        // A trailing-slash prefix meeting a leading-slash path must not yield
        // `//` — the url crate does not normalize interior double slashes.
        let mut svc = container_marquez();
        svc.endpoints[0].path = "/lineage".into();
        let mut plan = RoutePlan::new();
        plan.assign("marquez", "lineage", api_route("/api/v1/"));
        assert_eq!(
            addr(Vantage::Container, &svc, "lineage", &plan),
            "http://envoy:10000/api/v1/lineage"
        );
    }
}
