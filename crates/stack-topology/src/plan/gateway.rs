//! The gateway's structured config ([`GatewayConfig`]: listeners, clusters, forward-auth,
//! TLS) and the helpers the planner uses to claim prefixes and emit clusters onto it.

use std::collections::BTreeMap;

use super::resolve::ResolvedGraph;
use super::{AppUpstream, PlanCtx, PlanError, Selection};
use crate::catalog::Catalog;
use crate::catalog::module::ModuleId;
use crate::model::endpoint::{Endpoint, Rewrite, RouteIntent, RouteOptions, Scheme};
use crate::model::placement::{HOST_GATEWAY_DNS, Placement};
use crate::model::role::{Role, ServiceSpec};

/// An upstream cluster the gateway forwards to — one per surface service.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClusterConfig {
    /// The cluster's logical name (the service name).
    pub name: String,
    /// The upstream host (the service's compose DNS name).
    pub host: String,
    /// The upstream port (the endpoint's internal port).
    pub port: u16,
    /// Whether the upstream speaks HTTP/2 (a gRPC endpoint), so Envoy must too.
    pub http2: bool,
    /// For an upstream outside the stack reached over HTTPS (a function at its public URL):
    /// the TLS server name Envoy connects with. Envoy verifies the upstream's certificate
    /// against the system trust store and sends the upstream's own host as `Host`. `None` is
    /// plaintext, as to every in-stack service.
    pub tls: Option<String>,
    /// The CA file [`tls`](Self::tls) is verified against instead of the system trust store:
    /// the gateway's own local CA, when the cluster is the gateway itself (an identity provider
    /// in the stack, reached at the gateway's secure origin).
    pub trusted_ca: Option<String>,
}

/// One route on a gateway listener.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GatewayRoute {
    /// The client-facing prefix the listener matches.
    pub prefix: String,
    /// The upstream cluster name to forward to.
    pub cluster: String,
    /// The upstream rewrite, if the path is changed before forwarding. `None`
    /// forwards the matched path unchanged (no rewrite emitted); `Some(path)`
    /// rewrites the matched prefix to `path`; `Some("")` cuts it (and a `/` after it), so
    /// `<prefix>/a` is forwarded as `/a`.
    pub rewrite: Option<String>,
    /// How the gateway treats requests on this route, carried from the fronted endpoint's
    /// [`Endpoint::route`](crate::Endpoint::route).
    pub options: RouteOptions,
}

/// A gateway listener: a host port and the routes it serves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListenerConfig {
    /// The host-published port this listener binds.
    pub host_port: u16,
    /// The listener's internal port inside the compose network.
    pub internal_port: u16,
    /// The routes on this listener, most-specific-first (Envoy match priority).
    pub routes: Vec<GatewayRoute>,
    /// Whether this listener is behind the gateway's sign-in when forward-auth is on. Always
    /// true for the shared listener; a dedicated one follows its endpoint's
    /// [`RouteOptions::gated`](crate::RouteOptions::gated).
    pub gated: bool,
}

/// The gateway knob override that turned on forward-auth before version 7 of the manifest,
/// when sign-in became the [identity](crate::PlatformFeature::Identity) platform feature.
/// Only [`migrate_platform`](crate::manifest::migrate_platform) reads it.
pub const ENVOY_AUTH_KNOB: &str = "auth";

/// Legacy override key accepted as an alias of [`ENVOY_AUTH_KNOB`].
pub const ENVOY_AUTH_KNOB_LEGACY: &str = "ENVOY_AUTH";

/// The [`Provides::extras`](crate::Provides::extras) key by which the `auth`-role provider declares the HTTP `ext_authz`
/// endpoint path prefix the gateway posts authorization checks to. Provider-specific (Authelia
/// uses `/api/authz/ext-authz/`, other forward-auth proxies differ), so it lives in catalog data
/// rather than as a planner constant — keeping implementation names out of the planner.
pub const EXT_AUTHZ_PATH_EXTRA: &str = "ext_authz_path";

/// The [`Provides::extras`](crate::Provides::extras) keys by which an `auth`-role provider that
/// signs users in with OpenID Connect ([`OIDC_JWT`](crate::protocol::OIDC_JWT)) declares where:
/// the issuer (the tokens' `iss`), the JWKS they verify against, the authorization and token
/// endpoints, and the gateway's client id. Each value may read `${VAR}`s, resolved from the
/// plan's secrets (an unresolved one stays a reference, and the gateway refuses to start until a
/// render resolves it).
pub const OIDC_ISSUER_EXTRA: &str = "oidc_issuer";
/// See [`OIDC_ISSUER_EXTRA`]: the JWKS URL.
pub const OIDC_JWKS_URI_EXTRA: &str = "oidc_jwks_uri";
/// See [`OIDC_ISSUER_EXTRA`]: the authorization endpoint.
pub const OIDC_AUTHORIZATION_ENDPOINT_EXTRA: &str = "oidc_authorization_endpoint";
/// See [`OIDC_ISSUER_EXTRA`]: the token endpoint (which takes HTTP Basic client auth).
pub const OIDC_TOKEN_ENDPOINT_EXTRA: &str = "oidc_token_endpoint";
/// See [`OIDC_ISSUER_EXTRA`]: the gateway's client id.
pub const OIDC_CLIENT_ID_EXTRA: &str = "oidc_client_id";
/// See [`OIDC_ISSUER_EXTRA`]: the variable holding the gateway client's secret, passed to the
/// gateway by name from whoever starts the stack (never written to the render).
pub const OIDC_CLIENT_SECRET_VAR_EXTRA: &str = "oidc_client_secret_var";
/// See [`OIDC_ISSUER_EXTRA`]: the variable holding the key the gateway signs its session
/// cookies with, passed like the client secret.
pub const OIDC_HMAC_SECRET_VAR_EXTRA: &str = "oidc_hmac_secret_var";
/// See [`OIDC_ISSUER_EXTRA`]: audiences the gateway accepts and asks tokens for, beyond the
/// functions' (comma-separated).
pub const OIDC_AUDIENCES_EXTRA: &str = "oidc_audiences";
/// See [`OIDC_ISSUER_EXTRA`]: the identity headers the gateway sets from a verified token's
/// claims, as comma-separated `Header=claim` pairs (`Remote-User=preferred_username,…`).
/// Without it, `Remote-User` is the token's `sub`.
pub const OIDC_CLAIM_HEADERS_EXTRA: &str = "oidc_claim_headers";

/// See [`OIDC_ISSUER_EXTRA`]: the scopes the gateway's sign-in asks for, space-separated.
/// Without it, `openid offline_access`.
pub const OIDC_SCOPES_EXTRA: &str = "oidc_scopes";
/// See [`OIDC_ISSUER_EXTRA`]: the algorithm the provider signs its tokens with (`EdDSA`,
/// `RS256`, …), so a service that verifies them again knows whether it can.
pub const OIDC_SIGNING_ALG_EXTRA: &str = "oidc_signing_alg";
/// See [`OIDC_ISSUER_EXTRA`]: the id of a confidential client for the client-credentials grant,
/// which scripts, jobs and the stack's own bootstrap sign in with as a service.
pub const OIDC_SERVICE_CLIENT_ID_EXTRA: &str = "oidc_service_client_id";
/// See [`OIDC_SERVICE_CLIENT_ID_EXTRA`]: the variable holding that client's secret.
pub const OIDC_SERVICE_CLIENT_SECRET_VAR_EXTRA: &str = "oidc_service_client_secret_var";
/// See [`OIDC_ISSUER_EXTRA`]: the compose config holding the provider's file-based accounts (a
/// `users:` map whose entries carry `displayname`, `email` and `disabled`), so a service can
/// add the same users to its own directory.
pub const OIDC_USERS_CONFIG_EXTRA: &str = "oidc_users_config";

/// What an `oidc_*` extra of an identity provider that runs in the stack writes for the
/// gateway's secure origin (`https://<label>.localhost:<port>`), so its issuer is the URL browsers
/// and containers both reach it at. The planner fills it in before resolving `${VAR}`s.
pub const GATEWAY_ORIGIN_REF: &str = "${GATEWAY_URL}";

/// Where the gateway's OpenID Connect sign-in returns the browser to.
pub const OIDC_CALLBACK_PATH: &str = "/oauth2/callback";
/// Where the gateway's OpenID Connect sign-in signs the browser out.
pub const OIDC_SIGNOUT_PATH: &str = "/oauth2/signout";

/// The trusted identity headers the gateway strips on ingress and re-adds from the auth
/// response — so the upstream always reads an auth-provider-asserted value, never a forged one.
/// These are the forward-auth convention (shared across providers, not implementation-specific),
/// so the planner supplies them as the default for any `auth`-role provider.
pub(super) const AUTH_IDENTITY_HEADERS: [&str; 4] = [
    "Remote-User",
    "Remote-Email",
    "Remote-Name",
    "Remote-Groups",
];

/// The `gateway`-role provider an environment runs: the one the selection names, else
/// the first preferred via [`PlanCtx::provider_preference`], else the catalog's first. `None`
/// only for a catalog without a gateway.
pub(super) fn gateway_provider(
    selection: &Selection,
    catalog: &Catalog,
    ctx: &PlanCtx,
) -> Option<ModuleId> {
    let providers = catalog.providers_of(Role::GATEWAY);
    selection
        .modules
        .iter()
        .find(|m| providers.contains(m))
        .or_else(|| {
            ctx.provider_preference
                .get(Role::GATEWAY)
                .into_iter()
                .flatten()
                .find(|m| providers.contains(m))
        })
        .or_else(|| providers.first().copied())
        .cloned()
}

/// Forward-auth (single-sign-on) configuration for the gateway: present only when the
/// gateway's sign-in is on. It tells the Envoy renderer to gate the shared
/// listener (API + UI routes) behind an `ext_authz` HTTP filter pointed at the auth
/// provider, and which identity headers to treat as trusted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthConfig {
    /// The upstream cluster the `ext_authz` filter calls (an entry in
    /// [`GatewayConfig::clusters`]). The bundled provider is `authelia`.
    pub cluster: String,
    /// The auth provider's port (the `server_uri` authority for the `ext_authz` filter).
    pub port: u16,
    /// The auth endpoint path prefix the filter posts to (Authelia's
    /// `/api/authz/ext-authz/`).
    pub path_prefix: String,
    /// The client-facing path prefix the auth provider's **login portal** is served at, routed
    /// through the gateway to the provider's cluster with `ext_authz` disabled on that route (so
    /// a logged-out user can actually reach the login page the deny-redirect sends them to). The
    /// provider's `authelia_url` / session config must point here. Defaults to `/authelia`.
    pub portal_prefix: String,
    /// The trusted identity headers the gateway both **strips on ingress** (so a client
    /// cannot forge them) and **allows upstream** from the auth response (so the app reads
    /// an auth-provider-asserted value). E.g. `Remote-User` / `Remote-Email` / `Remote-Name`
    /// / `Remote-Groups`.
    pub identity_headers: Vec<String>,
}

/// OpenID Connect sign-in for the gateway, with JWT access tokens: present only when the
/// gateway's identity provider speaks [`OIDC_JWT`](crate::protocol::OIDC_JWT). The Envoy
/// renderer strips the identity headers on ingress, runs the authorization code flow for
/// browsers (`oauth2` filter: session cookies, the token forwarded as `Authorization: Bearer`),
/// lets callers that already send a bearer through, then verifies every request's token
/// (`jwt_authn`: signature, `iss`, `aud`, expiry) and forwards it, with the identity headers
/// set from its verified claims.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JwtAuthConfig {
    /// The identity provider.
    pub provider: ModuleId,
    /// The tokens' issuer (`iss`).
    pub issuer: String,
    /// The JWKS the tokens verify against.
    pub jwks_uri: String,
    /// The cluster the JWKS is fetched over.
    pub jwks_cluster: String,
    /// Where browsers are sent to sign in.
    pub authorization_endpoint: String,
    /// Where the gateway exchanges a code (and a refresh token) for tokens.
    pub token_endpoint: String,
    /// The cluster the token endpoint is reached over.
    pub token_cluster: String,
    /// The gateway's client id.
    pub client_id: String,
    /// The variable holding the client's secret (see [`OIDC_CLIENT_SECRET_VAR_EXTRA`]).
    pub client_secret_var: String,
    /// The variable holding the session cookies' key (see [`OIDC_HMAC_SECRET_VAR_EXTRA`]).
    pub hmac_secret_var: String,
    /// The audiences a token must carry one of, and the resources the gateway asks tokens for:
    /// the functions' OAuth resources, so a service forwarding the caller's token reaches them
    /// as the same caller.
    pub audiences: Vec<String>,
    /// The headers stripped on ingress (no client can forge them).
    pub strip_headers: Vec<String>,
    /// The identity headers set from the verified claims: (header, claim).
    pub claim_headers: Vec<(String, String)>,
    /// The scopes the sign-in asks for.
    pub scopes: Vec<String>,
    /// When the provider runs in the stack: its sign-in pages, routed through the gateway with
    /// no sign-in of their own (they are the sign-in).
    pub portal: Option<PortalRoute>,
}

/// An in-stack identity provider's pages on the gateway (see [`JwtAuthConfig::portal`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortalRoute {
    /// The gateway path they are served under (`/<service>`).
    pub prefix: String,
    /// The provider's cluster.
    pub cluster: String,
}

/// The structured gateway configuration the planner emits — what a consumer turns
/// into an Envoy (or other) config, replacing hand-authored route/cluster lists.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GatewayConfig {
    /// The listeners (the shared one plus any dedicated for fixed-path UIs).
    pub listeners: Vec<ListenerConfig>,
    /// The upstream clusters, deduplicated by name.
    pub clusters: Vec<ClusterConfig>,
    /// The Envoy admin port (bound on both sides). Set from
    /// [`PlanCtx::gateway_admin_port`]; the `Default` of `0` is only ever a transient
    /// accumulator value the planner overwrites.
    pub admin_port: u16,
    /// Forward-auth configuration, present only when gateway sign-in is on.
    /// When set, the Envoy renderer gates the shared listener behind `ext_authz`.
    pub auth: Option<AuthConfig>,
    /// OpenID Connect sign-in, present only when the gateway's identity provider speaks it
    /// (in place of [`auth`](Self::auth)).
    pub jwt: Option<JwtAuthConfig>,
    /// The TLS listener emulating public hostnames, present only when some selected module
    /// declares [`impersonated_hosts`](crate::Provides::impersonated_hosts).
    pub tls: Option<TlsListenerConfig>,
    /// The authorization policy engine, present only when a `policy`-role module is selected.
    /// When set, the Envoy renderer adds a gRPC `ext_authz` check *after* forward-auth on the
    /// shared listener, so the policy decides on the identity the auth provider asserted.
    pub policy: Option<PolicyConfig>,
    /// The shared listener's HTTPS origin, present exactly when [`auth`](Self::auth) is.
    pub secure: Option<SecureOrigin>,
    /// Where the gateway exports a trace of each request, present only when its
    /// observability integration is on.
    pub tracing: Option<TracingConfig>,
    /// Extra in-network names the gateway answers by, sorted: `<endpoint>.<label>.localhost`
    /// when an
    /// [S3-compatible](crate::Module::s3_compatible_in) store is reached through it, so the
    /// store's one endpoint resolves in the network as it does on the host.
    pub aliases: Vec<String>,
}

/// The gateway's trace export (see [`GatewayConfig::tracing`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TracingConfig {
    /// The upstream (HTTP/2) cluster of the tracing backend's OTLP/gRPC endpoint.
    pub cluster: String,
    /// The service name the gateway's spans carry.
    pub service_name: String,
}

/// The shared listener's origin under forward-auth (see [`GatewayConfig::secure`]).
///
/// The auth provider only issues sessions for a secure origin under a dotted cookie domain, so
/// bare `http://localhost` cannot sign anyone in. With auth on, the host side reaches the shared
/// listener at `https://<public_host>:<port>` (TLS with the gateway's minted CA), and the
/// listener keeps accepting plain HTTP from in-network callers, who address it by the dotted
/// [`internal_host`](Self::internal_host) network alias.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecureOrigin {
    /// The host-side hostname, `<label>.localhost`: browsers and most clients resolve every
    /// `*.localhost` name to the loopback address, so it needs no `/etc/hosts` entry.
    pub public_host: String,
    /// The in-network alias, `<label>.internal`. Not a `*.localhost` name, because some clients
    /// (curl among them) resolve those to loopback without asking DNS.
    pub internal_host: String,
    /// Where the CA and the listener's certificate live.
    pub trust: crate::model::connection::TlsTrust,
    /// The compose one-shot service that mints the certificate.
    pub mint_service: String,
}

impl SecureOrigin {
    /// The secure origin for an environment whose hostnames carry `host_label` (see
    /// [`PlanCtx::host_label`](crate::PlanCtx::host_label)).
    pub(super) fn for_label(host_label: &str) -> Self {
        let label = dns_label(host_label);
        SecureOrigin {
            public_host: format!("{label}.localhost"),
            internal_host: format!("{label}.internal"),
            trust: gateway_tls_trust(),
            mint_service: GATEWAY_CERTS_SERVICE.into(),
        }
    }
}

/// `name` as a DNS label: lowercased, with every character outside `[a-z0-9-]` mapped to `-`,
/// no leading or trailing `-`, and at most 63 characters. Falls back to `trestle` when nothing
/// usable remains.
pub(super) fn dns_label(name: &str) -> String {
    let mapped: String = name
        .chars()
        .map(|c| match c.to_ascii_lowercase() {
            c @ ('a'..='z' | '0'..='9') => c,
            _ => '-',
        })
        .collect();
    let mut label = mapped.trim_matches('-').to_string();
    label.truncate(63);
    let label = label.trim_end_matches('-');
    if label.is_empty() {
        "trestle".into()
    } else {
        label.into()
    }
}

/// The gateway's authorization-policy wiring (see [`GatewayConfig::policy`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PolicyConfig {
    /// The upstream (HTTP/2) cluster the gRPC `ext_authz` check calls.
    pub cluster: String,
    /// The secret variable holding the bearer the check presents, when the engine
    /// authenticates its callers ([`ProtocolOffer::bearer`](crate::ProtocolOffer::bearer)).
    /// `envoy.yaml` holds a placeholder for it, which the gateway fills from its environment
    /// as it starts, so the secret is never written to the render.
    pub bearer_var: Option<String>,
}

/// The gateway's in-network TLS listener for emulated public hostnames.
///
/// Internal only: it is never host-published. In-network clients reach it because the
/// gateway holds every [`hosts`](Self::hosts) entry as a compose network alias; host-side
/// clients keep using the plain dedicated listeners via an endpoint override.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TlsListenerConfig {
    /// The port the listener binds inside the compose network ([`GATEWAY_TLS_PORT`]).
    pub port: u16,
    /// One virtual host per upstream cluster, in dependency order.
    pub virtual_hosts: Vec<TlsVirtualHost>,
    /// Every emulated hostname, sorted and deduplicated.
    pub hosts: Vec<String>,
    /// Where the CA and the listener's certificate live.
    pub trust: crate::model::connection::TlsTrust,
    /// The compose one-shot service that mints the certificates.
    pub mint_service: String,
}

/// The hostnames one upstream cluster answers on the [`TlsListenerConfig`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TlsVirtualHost {
    /// The upstream cluster (an entry in [`GatewayConfig::clusters`]).
    pub cluster: String,
    /// The exact hostnames routed to [`cluster`](Self::cluster), without ports.
    pub hosts: Vec<String>,
    /// The [`response_headers`](crate::ImpersonatedHost::response_headers) of every host
    /// routed here, merged.
    pub response_headers: BTreeMap<String, String>,
}

/// The in-network port the gateway's TLS listener binds (see [`TlsListenerConfig`]). Fixed at
/// the HTTPS default because emulated clients call the bare public hostname.
pub const GATEWAY_TLS_PORT: u16 = 443;

/// The compose named volume the gateway's CA material lives in.
pub(super) const GATEWAY_CERTS_VOLUME: &str = "gateway-certs";

/// Where the gateway and its consumers mount [`GATEWAY_CERTS_VOLUME`].
pub(super) const GATEWAY_CERTS_MOUNT: &str = "/certs";

/// The one-shot service that mints the gateway's CA material, defined by the gateway
/// module's fragment.
pub(super) const GATEWAY_CERTS_SERVICE: &str = "gateway-certs";

/// The [`TlsTrust`](crate::TlsTrust) for the gateway's minted CA.
pub(super) fn gateway_tls_trust() -> crate::model::connection::TlsTrust {
    crate::model::connection::TlsTrust {
        volume: GATEWAY_CERTS_VOLUME.into(),
        mount_path: GATEWAY_CERTS_MOUNT.into(),
        ca_pem: format!("{GATEWAY_CERTS_MOUNT}/ca.pem"),
        jvm_truststore: format!("{GATEWAY_CERTS_MOUNT}/truststore.p12"),
        // The JDK's default truststore password; the truststore holds only public certs.
        jvm_truststore_password: "changeit".into(),
    }
}

/// Claim `prefix` for `service.endpoint`, erroring if another endpoint already did.
pub(super) fn claim(
    claimed: &mut BTreeMap<String, String>,
    prefix: &str,
    service: &ServiceSpec,
    endpoint_id: &str,
) -> Result<(), PlanError> {
    let who = format!("{}.{}", service.name, endpoint_id);
    if let Some(first) = claimed.get(prefix) {
        return Err(PlanError::PrefixCollision {
            prefix: prefix.to_string(),
            first: first.clone(),
            second: who,
        });
    }
    claimed.insert(prefix.to_string(), who);
    Ok(())
}

/// Reject an empty mount prefix — it would become a `/` catch-all that shadows every
/// other route.
pub(super) fn require_prefix(
    prefix: &str,
    service: &ServiceSpec,
    endpoint_id: &str,
) -> Result<(), PlanError> {
    if prefix.is_empty() {
        return Err(PlanError::MissingPrefix(format!(
            "{}.{}",
            service.name, endpoint_id
        )));
    }
    Ok(())
}

/// Ensure the gateway has a cluster for `service`'s `endpoint` and return its name.
///
/// A service's first gateway-facing port gets the service-named cluster; an endpoint on a
/// *different* port of the same service (e.g. a UI and an ingest port) gets its own
/// `<service>_<endpoint>` cluster, so one service can expose several ports at the gateway.
pub(super) fn ensure_cluster(
    gateway: &mut GatewayConfig,
    service: &ServiceSpec,
    endpoint: &Endpoint,
) -> Result<String, PlanError> {
    let (host, port, tls) = match &service.placement {
        Placement::Container { service } => (service.clone(), endpoint.internal_port, None),
        // A service outside the stack (a function) is reached at its origin.
        Placement::External { origin, .. } => {
            external_upstream(origin).ok_or_else(|| PlanError::InvalidHosted {
                module: ModuleId::from(service.name.as_str()),
                reason: format!("the gateway can't front its origin `{origin}`"),
            })?
        }
        // Host/in-process services are reached via the host gateway DNS from a
        // container; the gateway cluster targets that.
        _ => (HOST_GATEWAY_DNS.to_string(), endpoint.internal_port, None),
    };
    let name = match gateway.clusters.iter().find(|c| c.name == service.name) {
        Some(existing) if existing.port != port => format!("{}_{}", service.name, endpoint.id),
        _ => service.name.clone(),
    };
    ensure_named_cluster(gateway, &name, host, port, endpoint.scheme == Scheme::Grpc)?;
    if let Some(cluster) = gateway.clusters.iter_mut().find(|c| c.name == name) {
        cluster.tls = tls;
    }
    Ok(name)
}

/// Whether the gateway can front a service outside the stack at `origin` (see
/// [`external_upstream`]); one it can't is only reached at its origin.
pub(super) fn frontable(origin: &str) -> bool {
    external_upstream(origin).is_some()
}

/// The upstream `(host, port, TLS server name)` of an external origin: an `https` origin's
/// host over TLS on its port (443 by default), an `http` one's in plaintext. Only an origin at
/// its root can be fronted (the gateway forwards the client's path unchanged); `None`
/// otherwise.
pub(super) fn external_upstream(origin: &str) -> Option<(String, u16, Option<String>)> {
    let url = crate::address::origin_url(origin)?;
    if !matches!(url.path(), "" | "/") {
        return None;
    }
    let host = url.host_str()?.to_string();
    let port = url.port_or_known_default()?;
    match url.scheme() {
        "https" => Some((host.clone(), port, Some(host))),
        "http" => Some((host, port, None)),
        _ => None,
    }
}

/// Add the cluster `name` → `host:port` unless it already exists. An existing cluster of the
/// same name on a different port is a [`PlanError::ClusterPortConflict`].
pub(super) fn ensure_named_cluster(
    gateway: &mut GatewayConfig,
    name: &str,
    host: String,
    port: u16,
    http2: bool,
) -> Result<(), PlanError> {
    if let Some(existing) = gateway.clusters.iter().find(|c| c.name == name) {
        if existing.port != port {
            return Err(PlanError::ClusterPortConflict {
                service: name.to_string(),
                first: existing.port,
                second: port,
            });
        }
        return Ok(());
    }
    gateway.clusters.push(ClusterConfig {
        name: name.to_string(),
        host,
        port,
        http2,
        tls: None,
        trusted_ca: None,
    });
    Ok(())
}

/// The gateway rewrite for an API route, for the structured [`GatewayConfig`], from the
/// endpoint's typed [`Rewrite`] and its service's `base_path`.
///
/// `None` means forward the path unchanged (no rewrite emitted); `Some(path)` means rewrite the
/// matched prefix to `path`.
///
/// - [`Rewrite::Passthrough`] forwards unchanged (`None`).
/// - [`Rewrite::To`] rewrites to the literal path.
/// - [`Rewrite::Inherit`] joins the service's `base_path` with the client `prefix`; a
///   service serving at root (empty base path) needs no rewrite (`None`).
pub(super) fn api_rewrite(rewrite: &Rewrite, base_path: &str, prefix: &str) -> Option<String> {
    match rewrite {
        Rewrite::Passthrough => None,
        Rewrite::To(path) => Some(path.clone()),
        Rewrite::Inherit => {
            if base_path.is_empty() {
                None
            } else {
                Some(join_path(base_path, prefix))
            }
        }
    }
}

/// Join two path segments with exactly one slash at the seam, no trailing slash
/// duplication.
pub(super) fn join_path(a: &str, b: &str) -> String {
    let a = a.trim_end_matches('/');
    let b = b.trim_start_matches('/');
    if b.is_empty() {
        a.to_string()
    } else if a.is_empty() {
        format!("/{b}")
    } else {
        format!("{a}/{b}")
    }
}

/// Allocate a dedicated listener port, in graph order, for every endpoint that needs its own
/// listener ([`UiFixed`](RouteIntent::UiFixed) / [`Gatewayed`](RouteIntent::Gatewayed)), keyed
/// by `(service, endpoint)`.
///
/// Ports come from the explicit [`dedicated_listener_ports`](PlanCtx::dedicated_listener_ports)
/// first, then auto-allocate upward from
/// [`dedicated_listener_port_base`](PlanCtx::dedicated_listener_port_base). Done before the
/// main routing loop: a provider is ordered before its consumers, but a consumer binds its
/// connection earlier in its own iteration than the loop would reach the provider's route.
pub(super) fn allocate_dedicated_ports(
    graph: &ResolvedGraph,
    services_of: &BTreeMap<ModuleId, Vec<ServiceSpec>>,
    ctx: &PlanCtx,
) -> BTreeMap<(String, String), u16> {
    let mut explicit = ctx.dedicated_listener_ports.iter().copied();
    let mut next_auto = ctx.dedicated_listener_port_base;
    let mut alloc = || {
        explicit.next().unwrap_or_else(|| {
            let p = next_auto;
            next_auto = next_auto.saturating_add(1);
            p
        })
    };
    let mut ports = BTreeMap::new();
    for module in &graph.nodes {
        for service in &services_of[module.id()] {
            for endpoint in &service.endpoints {
                if matches!(
                    endpoint.intent,
                    RouteIntent::UiFixed | RouteIntent::Gatewayed
                ) {
                    ports.insert((service.name.clone(), endpoint.id.clone()), alloc());
                }
            }
        }
    }
    ports
}

/// Make the user's app the gateway's catch-all: an `app` cluster and a `/` route on the shared
/// listener, after the same collision checks every module route gets — so an app-vs-module
/// conflict fails here rather than as an Envoy config error at launch.
pub(super) fn wire_app_upstream(
    app: &AppUpstream,
    claimed: &BTreeMap<String, String>,
    gateway: &mut GatewayConfig,
    shared_routes: &mut Vec<GatewayRoute>,
) -> Result<(), PlanError> {
    // A module that already claimed `/` (an Api `mount_prefix: "/"` or a UiPrefixable
    // `base_path: "/"`) would be silently shadowed by the catch-all; reject instead.
    if let Some(first) = claimed.get("/") {
        return Err(PlanError::AppUpstreamCollision {
            conflict: first.clone(),
            reason: "it already claims the `/` route the app catch-all needs".into(),
        });
    }
    // `app` is the reserved cluster name for the upstream; a module service named `app`
    // would produce a duplicate Envoy cluster.
    if let Some(c) = gateway.clusters.iter().find(|c| c.name == "app") {
        return Err(PlanError::AppUpstreamCollision {
            conflict: c.name.clone(),
            reason: "a module contributes a service named `app`, the cluster name the app \
                     upstream reserves"
                .into(),
        });
    }
    gateway.clusters.push(ClusterConfig {
        name: "app".into(),
        host: app.service.clone(),
        port: app.port,
        http2: false,
        tls: None,
        trusted_ca: None,
    });
    shared_routes.push(GatewayRoute {
        prefix: "/".into(),
        cluster: "app".into(),
        rewrite: None,
        options: RouteOptions::default(),
    });
    Ok(())
}

/// Wire forward-auth onto the gateway for the resolved auth `provider`: its upstream cluster
/// plus the [`AuthConfig`] that gates the shared listener behind `ext_authz`.
///
/// The cluster name/host/port come from the provider's resolved service and `Internal`
/// endpoint — not hardcoded constants — so a differently-named or -ported provider is wired
/// correctly; the `ext_authz` path is the provider's declared [`EXT_AUTHZ_PATH_EXTRA`].
pub(super) fn wire_auth(
    provider: &ModuleId,
    services_of: &BTreeMap<ModuleId, Vec<ServiceSpec>>,
    catalog: &Catalog,
    gateway: &mut GatewayConfig,
) -> Result<(), PlanError> {
    let service =
        services_of[provider]
            .first()
            .ok_or_else(|| PlanError::AuthProviderMisconfigured {
                module: provider.clone(),
                reason: "declares no service".into(),
            })?;
    let endpoint = service
        .endpoints
        .iter()
        .find(|e| e.intent == RouteIntent::Internal)
        .ok_or_else(|| PlanError::AuthProviderMisconfigured {
            module: provider.clone(),
            reason: "service has no Internal endpoint".into(),
        })?;
    let path_prefix = catalog
        .get(provider)
        .and_then(|m| m.provides().extras.get(EXT_AUTHZ_PATH_EXTRA))
        .ok_or_else(|| PlanError::AuthProviderMisconfigured {
            module: provider.clone(),
            reason: format!("does not declare the `{EXT_AUTHZ_PATH_EXTRA}` extra"),
        })?
        .clone();
    let cluster = ensure_cluster(gateway, service, endpoint)?;
    // The login portal is routed through the gateway at `/<service>` (a generic, provider-
    // agnostic path — `/authelia` for the bundled provider), so the deny-redirect a
    // logged-out browser follows actually resolves. The provider's session config must point
    // its `authelia_url` here.
    let portal_prefix = format!("/{}", service.name);
    gateway.auth = Some(AuthConfig {
        cluster,
        port: endpoint.internal_port,
        path_prefix,
        portal_prefix,
        identity_headers: AUTH_IDENTITY_HEADERS
            .iter()
            .map(|h| (*h).to_string())
            .collect(),
    });
    Ok(())
}

/// Whether the auth `provider` signs users in with OpenID Connect (it offers
/// [`OIDC_JWT`](crate::protocol::OIDC_JWT)) rather than forward-auth.
pub(super) fn signs_in_with_oidc(provider: &ModuleId, catalog: &Catalog) -> bool {
    catalog.get(provider).is_some_and(|m| {
        m.provides()
            .protocols
            .iter()
            .any(|o| o.protocol == crate::protocol::OIDC_JWT)
    })
}

/// Wire OpenID Connect sign-in onto the gateway for the auth `provider` (see
/// [`JwtAuthConfig`]): its endpoints from the provider's `oidc_*` extras (each
/// [`GATEWAY_ORIGIN_REF`] replaced with the gateway's host-side origin (from `facts`), then each
/// `${VAR}` resolved from
/// `secrets` where supplied), a TLS cluster for each host they are on, and `audiences` plus the
/// provider's own [`OIDC_AUDIENCES_EXTRA`]. No audience is a
/// [`PlanError::AuthProviderMisconfigured`]: the gateway would accept any of the issuer's
/// tokens.
///
/// A provider that runs in the stack (it has a service) is reached through the gateway's own
/// secure origin, so its issuer is one URL for browsers and containers alike: its pages are
/// routed at `/<service>` ([`JwtAuthConfig::portal`]), and an endpoint on the secure origin is
/// fetched over a cluster to the gateway's own listener, verified against its local CA.
pub(super) fn wire_jwt(
    provider: &ModuleId,
    catalog: &Catalog,
    services_of: &BTreeMap<ModuleId, Vec<ServiceSpec>>,
    secrets: Option<&super::Secrets>,
    audiences: Vec<String>,
    facts: &super::GatewayFacts,
    gateway: &mut GatewayConfig,
) -> Result<(), PlanError> {
    let misconfigured = |reason: String| PlanError::AuthProviderMisconfigured {
        module: provider.clone(),
        reason,
    };
    let (origin, _) = facts.origin(&crate::model::placement::Vantage::Host);
    let origin = origin.trim_end_matches('/');
    let internal_port = facts.internal_port;
    let extras = &catalog
        .get(provider)
        .ok_or_else(|| misconfigured("is not in the catalog".into()))?
        .provides()
        .extras;
    let resolve = |value: &str| {
        super::hosted::resolve_refs(&value.replace(GATEWAY_ORIGIN_REF, origin), secrets)
    };
    let extra = |key: &str| {
        extras
            .get(key)
            .map(|v| resolve(v))
            .ok_or_else(|| misconfigured(format!("does not declare the `{key}` extra")))
    };
    let issuer = extra(OIDC_ISSUER_EXTRA)?;
    let jwks_uri = extra(OIDC_JWKS_URI_EXTRA)?;
    let authorization_endpoint = extra(OIDC_AUTHORIZATION_ENDPOINT_EXTRA)?;
    let token_endpoint = extra(OIDC_TOKEN_ENDPOINT_EXTRA)?;
    let client_id = extra(OIDC_CLIENT_ID_EXTRA)?;
    let client_secret_var = extra(OIDC_CLIENT_SECRET_VAR_EXTRA)?;
    let hmac_secret_var = extra(OIDC_HMAC_SECRET_VAR_EXTRA)?;
    let mut audiences = audiences;
    if let Some(own) = extras.get(OIDC_AUDIENCES_EXTRA) {
        audiences.extend(
            own.split(',')
                .map(str::trim)
                .filter(|a| !a.is_empty())
                .map(resolve),
        );
    }
    audiences.sort();
    audiences.dedup();
    if audiences.is_empty() {
        return Err(misconfigured(
            "has no audience to check tokens for: the environment's functions declare no OAuth \
             resource (`oauthResource` in the release manifest), and it sets no `oidc_audiences`"
                .into(),
        ));
    }
    let claim_headers = match extras.get(OIDC_CLAIM_HEADERS_EXTRA) {
        Some(pairs) => pairs
            .split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(|pair| {
                pair.split_once('=')
                    .map(|(h, c)| (h.trim().to_string(), c.trim().to_string()))
                    .ok_or_else(|| {
                        misconfigured(format!(
                            "its `{OIDC_CLAIM_HEADERS_EXTRA}` entry `{pair}` is not `Header=claim`"
                        ))
                    })
            })
            .collect::<Result<Vec<_>, _>>()?,
        // An access token need carry no more than the user's `sub` (no e-mail or name), so
        // that is the identity the gateway asserts.
        None => vec![("Remote-User".into(), "sub".into())],
    };
    if let Some((header, _)) = claim_headers.iter().find(|(h, _)| {
        !AUTH_IDENTITY_HEADERS
            .iter()
            .any(|known| known.eq_ignore_ascii_case(h))
    }) {
        // Only the stripped headers are safe to set: any other a client could send itself.
        return Err(misconfigured(format!(
            "sets `{header}` from a claim, which is not one of the identity headers the gateway \
             strips ({})",
            AUTH_IDENTITY_HEADERS.join(", ")
        )));
    }

    // In the stack: the provider's pages on the gateway, and its endpoints on the gateway's own
    // secure origin reached over the gateway itself.
    let in_stack = services_of.get(provider).and_then(|s| s.first());
    let portal = match in_stack {
        Some(service) => {
            let endpoint = service
                .endpoints
                .iter()
                .find(|e| e.intent == RouteIntent::Internal)
                .ok_or_else(|| misconfigured("service has no Internal endpoint".into()))?;
            if gateway.secure.is_none() {
                return Err(misconfigured(
                    "runs in the stack, but the gateway has no secure origin to serve it on".into(),
                ));
            }
            let cluster = ensure_cluster(gateway, service, endpoint)?;
            Some(PortalRoute {
                prefix: format!("/{}", service.name),
                cluster,
            })
        }
        None => None,
    };
    let own_host = portal
        .as_ref()
        .and(gateway.secure.as_ref())
        .map(|s| (s.public_host.clone(), s.trust.ca_pem.clone()));

    let mut cluster_for = |what: &str, url: &str, name: &str| -> Result<String, PlanError> {
        let (host, port, tls) = url_upstream(url)
            .ok_or_else(|| misconfigured(format!("its {what} `{url}` is not an https URL")))?;
        // The gateway's own origin: connect to its listener directly (in the container), with
        // the origin's name and its local CA.
        let (host, port, trusted_ca) = match &own_host {
            Some((own, ca)) if *own == host => {
                ("127.0.0.1".to_string(), internal_port, Some(ca.clone()))
            }
            _ => (host, port, None),
        };
        if let Some(existing) = gateway.clusters.iter().find(|c| {
            c.host == host && c.port == port && c.tls == tls && c.trusted_ca == trusted_ca
        }) {
            return Ok(existing.name.clone());
        }
        ensure_named_cluster(gateway, name, host, port, false)?;
        if let Some(c) = gateway.clusters.iter_mut().find(|c| c.name == name) {
            c.tls = tls;
            c.trusted_ca = trusted_ca;
        }
        Ok(name.to_string())
    };
    let token_cluster = cluster_for("token endpoint", &token_endpoint, "oidc_issuer")?;
    let jwks_cluster = cluster_for("JWKS", &jwks_uri, "oidc_jwks")?;
    gateway.jwt = Some(JwtAuthConfig {
        provider: provider.clone(),
        issuer,
        jwks_uri,
        jwks_cluster,
        authorization_endpoint,
        token_endpoint,
        token_cluster,
        client_id,
        client_secret_var,
        hmac_secret_var,
        audiences,
        strip_headers: AUTH_IDENTITY_HEADERS
            .iter()
            .map(|h| (*h).to_string())
            .collect(),
        claim_headers,
        scopes: extras
            .get(OIDC_SCOPES_EXTRA)
            .map_or("openid offline_access", String::as_str)
            .split_whitespace()
            .map(str::to_string)
            .collect(),
        portal,
    });
    Ok(())
}

/// The upstream `(host, port, TLS server name)` an `https` URL is reached at, whatever its
/// path. A URL that starts with an unresolved `${VAR}` (`${ISSUER}/oauth2/token`) is reached
/// at that variable's placeholder host, which the render puts back as the reference.
fn url_upstream(url: &str) -> Option<(String, u16, Option<String>)> {
    let origin = match url.strip_prefix("${").and_then(|rest| rest.find('}')) {
        Some(end) => &url[..end + 3],
        None => url,
    };
    let parsed = crate::address::origin_url(origin).or_else(|| {
        (!url.contains("${"))
            .then(|| url::Url::parse(url).ok())
            .flatten()
    })?;
    if parsed.scheme() != "https" {
        return None;
    }
    let host = parsed.host_str()?.to_string();
    let port = parsed.port_or_known_default()?;
    Some((host.clone(), port, Some(host)))
}

/// Wire the authorization policy engine onto the gateway: an HTTP/2 cluster for the provider's
/// gRPC [`Internal`](RouteIntent::Internal) endpoint, and the [`PolicyConfig`] the Envoy
/// renderer turns into a gRPC `ext_authz` check after forward-auth.
pub(super) fn wire_policy(
    provider: &ModuleId,
    services_of: &BTreeMap<ModuleId, Vec<ServiceSpec>>,
    bearer_var: Option<String>,
    gateway: &mut GatewayConfig,
) -> Result<(), PlanError> {
    let misconfigured = |reason: &str| PlanError::PolicyProviderMisconfigured {
        module: provider.clone(),
        reason: reason.into(),
    };
    let service = services_of[provider]
        .first()
        .ok_or_else(|| misconfigured("declares no service"))?;
    let endpoint = service
        .endpoints
        .iter()
        .find(|e| e.intent == RouteIntent::Internal && e.scheme == Scheme::Grpc)
        .ok_or_else(|| misconfigured("service has no Internal gRPC endpoint"))?;
    let cluster = ensure_cluster(gateway, service, endpoint)?;
    gateway.policy = Some(PolicyConfig {
        cluster,
        bearer_var,
    });
    Ok(())
}

/// Wire the gateway's trace export to the tracing backend `provider`: an HTTP/2 cluster for the
/// endpoint the provider serves OTLP/gRPC on, and the [`TracingConfig`] the Envoy renderer turns
/// into its OpenTelemetry tracer.
pub(super) fn wire_tracing(
    provider: &ModuleId,
    services_of: &BTreeMap<ModuleId, Vec<ServiceSpec>>,
    catalog: &Catalog,
    service_name: &str,
    gateway: &mut GatewayConfig,
) -> Result<(), PlanError> {
    let misconfigured = |reason: String| PlanError::PlatformProviderMisconfigured {
        module: provider.clone(),
        reason,
    };
    let offer = catalog
        .get(provider)
        .and_then(|m| {
            m.provides()
                .protocols
                .iter()
                .find(|o| o.protocol == crate::protocol::OTLP_GRPC)
                .cloned()
        })
        .ok_or_else(|| misconfigured("it doesn't serve OTLP/gRPC".into()))?;
    let (service, endpoint) = services_of[provider]
        .iter()
        .find_map(|s| {
            s.endpoints
                .iter()
                .find(|e| e.id == offer.endpoint)
                .map(|e| (s, e))
        })
        .ok_or_else(|| misconfigured(format!("no service declares `{}`", offer.endpoint)))?;
    let cluster = ensure_cluster(gateway, service, endpoint)?;
    if let Some(c) = gateway.clusters.iter_mut().find(|c| c.name == cluster) {
        c.http2 = true;
    }
    gateway.tracing = Some(TracingConfig {
        cluster,
        service_name: service_name.into(),
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_names_become_dns_labels() {
        for (name, label) in [
            ("demo", "demo"),
            ("My_Stack", "my-stack"),
            ("-edge-", "edge"),
            ("___", "trestle"),
            ("", "trestle"),
        ] {
            assert_eq!(dns_label(name), label, "{name:?}");
        }
        assert_eq!(dns_label(&"a".repeat(80)).len(), 63);
        assert_eq!(dns_label(&format!("{}-b", "a".repeat(62))), "a".repeat(62));
    }

    #[test]
    fn secure_origin_hosts_follow_the_host_label() {
        let origin = SecureOrigin::for_label("demo");
        assert_eq!(origin.public_host, "demo.localhost");
        assert_eq!(origin.internal_host, "demo.internal");
        assert_eq!(origin.mint_service, GATEWAY_CERTS_SERVICE);
    }
}
