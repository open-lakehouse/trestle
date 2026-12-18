//! The Envoy gateway bootstrap renderer, shared by every deploy target.
//!
//! Envoy is the gateway *implementation*, not a deploy target: whichever target runs the
//! stack, the gateway reads the same bootstrap, rendered here from the planner's structured
//! [`GatewayConfig`]. Pure and string-only — no I/O.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::plan::GatewayConfig;

/// The on-disk Envoy bootstrap template, embedded at compile time. Lives at
/// `templates/gateway/bootstrap.yaml.jinja` (a sibling of `src/`), alongside the envoy
/// module's compose fragment (`templates/gateway/compose.yaml.jinja`), so the gateway's two
/// template faces sit together and are reviewable as plain files rather than inline strings.
const ENVOY_TEMPLATE: &str = include_str!("../../templates/gateway/bootstrap.yaml.jinja");

/// The flat, owned render context the Envoy template iterates. The ordering decisions
/// (longest-prefix-first routes, app cluster first) stay in Rust; the template only
/// renders what it is handed. The core plan types ([`GatewayConfig`] et al.) deliberately
/// do not derive `Serialize`, so this is the serialization boundary.
#[derive(Serialize)]
struct EnvoyCtx<'a> {
    /// Every listener to emit: the shared, path-multiplexed one first, then any dedicated
    /// listeners (one per fixed-path UI / gatewayed backend) on their own ports.
    listeners: Vec<ListenerCtx<'a>>,
    clusters: Vec<ClusterCtx<'a>>,
    /// The Envoy admin port (bound on both sides).
    admin_port: u16,
    /// Forward-auth config, present only when gateway sign-in is on. When set,
    /// the listener(s) flagged `ext_authz` (the shared one only) gate every route behind it.
    auth: Option<AuthCtx<'a>>,
    /// OpenID Connect sign-in, present only when the gateway's identity provider speaks it.
    /// When set, the listener(s) flagged `jwt` gate every route behind it.
    jwt: Option<JwtCtx<'a>>,
    /// The TLS listener for emulated public hostnames, when any module declares them.
    tls: Option<TlsCtx<'a>>,
    /// The shared listener's certificate, when forward-auth serves it over HTTPS.
    secure: Option<SecureCtx>,
    /// The authorization policy engine's cluster, when a policy module is selected. Checked
    /// after forward-auth on the listener(s) flagged `ext_authz`.
    policy: Option<PolicyCtx<'a>>,
    /// The tracing backend's cluster and the gateway's span service name, when the gateway's
    /// observability integration is on.
    tracing: Option<TracingCtx<'a>>,
}

#[derive(Serialize)]
struct TracingCtx<'a> {
    cluster: &'a str,
    service_name: &'a str,
}

#[derive(Serialize)]
struct PolicyCtx<'a> {
    cluster: &'a str,
    /// The placeholder the gateway fills with its bearer as it starts.
    bearer_placeholder: Option<String>,
}

/// The TLS listener's template context: its port, the certificate it presents, and one
/// virtual host per upstream cluster.
#[derive(Serialize)]
struct TlsCtx<'a> {
    port: u16,
    cert_chain: String,
    private_key: String,
    virtual_hosts: Vec<TlsVhostCtx<'a>>,
}

/// The certificate the shared listener presents under forward-auth.
#[derive(Serialize)]
struct SecureCtx {
    cert_chain: String,
    private_key: String,
}

#[derive(Serialize)]
struct TlsVhostCtx<'a> {
    cluster: &'a str,
    hosts: &'a [String],
    response_headers: &'a BTreeMap<String, String>,
}

/// The forward-auth template context: the `ext_authz` upstream and the trusted identity
/// headers (stripped on ingress, re-added from the auth response).
#[derive(Serialize)]
struct AuthCtx<'a> {
    cluster: &'a str,
    port: u16,
    path_prefix: &'a str,
    /// The gateway path the provider's login portal is routed at (ext_authz disabled on it).
    portal_prefix: &'a str,
    identity_headers: &'a [String],
}

/// The OpenID Connect template context (see [`JwtAuthConfig`](crate::JwtAuthConfig)).
#[derive(Serialize)]
struct JwtCtx<'a> {
    issuer: &'a str,
    jwks_uri: &'a str,
    jwks_cluster: &'a str,
    authorization_endpoint: &'a str,
    token_endpoint: &'a str,
    token_cluster: &'a str,
    client_id: &'a str,
    client_secret_var: &'a str,
    hmac_secret_var: &'a str,
    audiences: &'a [String],
    scopes: &'a [String],
    strip_headers: &'a [String],
    claim_headers: Vec<ClaimHeaderCtx<'a>>,
    callback_path: &'static str,
    signout_path: &'static str,
    /// An in-stack provider's pages (see [`JwtAuthConfig::portal`](crate::JwtAuthConfig)).
    portal: Option<PortalCtx<'a>>,
}

#[derive(Serialize)]
struct PortalCtx<'a> {
    prefix: &'a str,
    cluster: &'a str,
}

#[derive(Serialize)]
struct ClaimHeaderCtx<'a> {
    header: &'a str,
    claim: &'a str,
}

/// One Envoy listener: the port it binds and its route table.
#[derive(Serialize)]
struct ListenerCtx<'a> {
    name: String,
    internal_port: u16,
    /// A second port the listener binds in the container: the host port, when an identity
    /// provider in the stack serves its issuer on the gateway's secure origin, so in-network
    /// callers reach that origin at the very URL browsers do.
    origin_port: Option<u16>,
    routes: Vec<RouteCtx<'a>>,
    /// Whether this listener gates its routes behind the `ext_authz` filter (and strips the
    /// trusted identity headers on ingress). Only the shared listener — the one carrying the
    /// API/UI routes — is gated; dedicated listeners (gatewayed object stores, fixed-path UIs)
    /// are deliberately left open, so resource backends are never behind auth.
    ext_authz: bool,
    /// Whether this listener gates its routes behind OpenID Connect sign-in (`oauth2` and
    /// `jwt_authn`), on the same listeners forward-auth would gate.
    jwt: bool,
}

#[derive(Serialize)]
struct RouteCtx<'a> {
    prefix: &'a str,
    /// [`prefix`](Self::prefix) as a literal RE2 pattern, for the `regex_rewrite` match.
    prefix_regex: String,
    cluster: &'a str,
    rewrite: Option<&'a str>,
    /// Cut the prefix from the path (and a `/` after it), keeping the rest rooted at `/`.
    strip: bool,
    /// Hold the request open with no route timeout (SSE, streamed model output).
    streaming: bool,
    /// Drop caller credentials before forwarding (the upstream holds its own).
    strip_client_credentials: bool,
    /// The headers the route adds to every response: its endpoint's own
    /// ([`RouteOptions::response_headers`](crate::RouteOptions::response_headers)), plus those
    /// the cluster's emulated hostnames add, so a backend reached on its own port answers like
    /// the public service it stands in for there too.
    response_headers: BTreeMap<&'a str, &'a str>,
    /// Send the upstream's own host as `Host` (an external upstream over TLS, which routes on
    /// it), not the client's `localhost`.
    host_rewrite: bool,
}

/// Escape `literal` so RE2 matches it verbatim, in a form that is also valid inside a YAML
/// double-quoted scalar: path-safe characters pass through, anything else becomes a
/// `\\x{HH}` escape (YAML turns the doubled backslash into the single one RE2 reads). A prefix
/// like `/api/2.1/unity-catalog` would otherwise let its `.` match any character.
/// The placeholder `envoy.yaml` holds for the secret in `var`, which the gateway's fragment
/// replaces with the variable's value as Envoy starts (Envoy reads no variables itself). The
/// fragment builds the same `@VAR@`.
fn bearer_placeholder(var: &str) -> String {
    format!("@{var}@")
}

fn re2_literal(literal: &str) -> String {
    literal
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '~') {
                c.to_string()
            } else {
                format!("\\\\x{{{:X}}}", c as u32)
            }
        })
        .collect()
}

#[derive(Serialize)]
struct ClusterCtx<'a> {
    name: &'a str,
    host: &'a str,
    port: u16,
    http2: bool,
    /// The TLS server name of an external upstream (see [`ClusterConfig::tls`]).
    tls: Option<&'a str>,
    /// The CA it is verified against, when not the system store.
    trusted_ca: Option<&'a str>,
}

/// Render the Envoy bootstrap config for the plan's gateway.
///
/// Reproduces the Databricks-edge shape: the shared, path-multiplexed listener on the
/// gateway's internal port (each [`GatewayRoute`](crate::GatewayRoute) in order, with a
/// `regex_rewrite` block only when the route has a rewrite), then one dedicated listener per
/// fixed-path UI / gatewayed backend (serving `/` to its own cluster on its own port), the
/// upstream clusters, and the admin endpoint. The [`GatewayConfig`] is the single source of
/// truth — the app catch-all route and cluster, when present, are already in it (the planner
/// puts them there from [`PlanCtx::app`](crate::PlanCtx::app)).
pub fn render_envoy(gateway: &GatewayConfig) -> String {
    let impersonated_headers = |cluster: &str| {
        gateway
            .tls
            .iter()
            .flat_map(|t| &t.virtual_hosts)
            .find(|v| v.cluster == cluster && !v.response_headers.is_empty())
            .map(|v| &v.response_headers)
    };
    let tls_clusters: Vec<&str> = gateway
        .clusters
        .iter()
        .filter(|c| c.tls.is_some())
        .map(|c| c.name.as_str())
        .collect();
    // Each planner listener becomes an Envoy listener. The shared listener is first (it carries
    // the API/UI routes and, when present, the app catch-all the planner already appended);
    // dedicated listeners (their own port, a single `/` route) follow. An empty gateway still
    // emits a valid, route-less shared listener.
    let mut listeners: Vec<ListenerCtx> = gateway
        .listeners
        .iter()
        .enumerate()
        .map(|(i, l)| ListenerCtx {
            name: if i == 0 {
                "gateway".to_string()
            } else {
                format!("dedicated_{}", l.host_port)
            },
            internal_port: l.internal_port,
            origin_port: (i == 0
                && l.host_port != l.internal_port
                && gateway.secure.is_some()
                && gateway.jwt.as_ref().is_some_and(|j| j.portal.is_some()))
            .then_some(l.host_port),
            routes: l
                .routes
                .iter()
                .map(|r| RouteCtx {
                    prefix: &r.prefix,
                    prefix_regex: re2_literal(&r.prefix),
                    cluster: &r.cluster,
                    // An empty rewrite strips the prefix (see `strip`).
                    rewrite: r.rewrite.as_deref().filter(|r| !r.is_empty()),
                    strip: r.rewrite.as_deref() == Some(""),
                    streaming: r.options.streaming,
                    strip_client_credentials: r.options.strip_client_credentials,
                    response_headers: impersonated_headers(&r.cluster)
                        .into_iter()
                        .flatten()
                        .chain(&r.options.response_headers)
                        .map(|(k, v)| (k.as_str(), v.as_str()))
                        .collect(),
                    host_rewrite: tls_clusters.contains(&r.cluster.as_str()),
                })
                .collect(),
            // The shared listener is gated: it carries the API/UI routes. Dedicated listeners
            // front resource backends (gatewayed object stores) or UIs with their own login, and
            // stay open unless their endpoint asks for the sign-in.
            ext_authz: (i == 0 || l.gated) && gateway.auth.is_some(),
            jwt: (i == 0 || l.gated) && gateway.jwt.is_some(),
        })
        .collect();
    if listeners.is_empty() && gateway.tls.is_none() {
        // No listeners at all (empty plan) — emit a bare shared listener so the config is
        // still valid Envoy. A gateway-less plan's TLS listener for emulated hostnames is
        // listener enough.
        listeners.push(ListenerCtx {
            name: "gateway".to_string(),
            internal_port: 10000,
            origin_port: None,
            routes: Vec::new(),
            ext_authz: gateway.auth.is_some(),
            jwt: gateway.jwt.is_some(),
        });
    }

    let clusters: Vec<ClusterCtx> = gateway
        .clusters
        .iter()
        .map(|c| ClusterCtx {
            name: &c.name,
            host: &c.host,
            port: c.port,
            http2: c.http2,
            tls: c.tls.as_deref(),
            trusted_ca: c.trusted_ca.as_deref(),
        })
        .collect();

    let ctx = EnvoyCtx {
        listeners,
        clusters,
        admin_port: gateway.admin_port,
        auth: gateway.auth.as_ref().map(|a| AuthCtx {
            cluster: &a.cluster,
            port: a.port,
            path_prefix: &a.path_prefix,
            portal_prefix: &a.portal_prefix,
            identity_headers: &a.identity_headers,
        }),
        jwt: gateway.jwt.as_ref().map(|j| JwtCtx {
            issuer: &j.issuer,
            jwks_uri: &j.jwks_uri,
            jwks_cluster: &j.jwks_cluster,
            authorization_endpoint: &j.authorization_endpoint,
            token_endpoint: &j.token_endpoint,
            token_cluster: &j.token_cluster,
            client_id: &j.client_id,
            client_secret_var: &j.client_secret_var,
            hmac_secret_var: &j.hmac_secret_var,
            audiences: &j.audiences,
            scopes: &j.scopes,
            strip_headers: &j.strip_headers,
            claim_headers: j
                .claim_headers
                .iter()
                .map(|(header, claim)| ClaimHeaderCtx { header, claim })
                .collect(),
            callback_path: crate::OIDC_CALLBACK_PATH,
            signout_path: crate::OIDC_SIGNOUT_PATH,
            portal: j.portal.as_ref().map(|p| PortalCtx {
                prefix: &p.prefix,
                cluster: &p.cluster,
            }),
        }),
        policy: gateway.policy.as_ref().map(|p| PolicyCtx {
            cluster: &p.cluster,
            bearer_placeholder: p.bearer_var.as_deref().map(bearer_placeholder),
        }),
        tracing: gateway.tracing.as_ref().map(|t| TracingCtx {
            cluster: &t.cluster,
            service_name: &t.service_name,
        }),
        secure: gateway.secure.as_ref().map(|s| SecureCtx {
            cert_chain: format!("{}/leaf.pem", s.trust.mount_path),
            private_key: format!("{}/leaf-key.pem", s.trust.mount_path),
        }),
        tls: gateway.tls.as_ref().map(|t| TlsCtx {
            port: t.port,
            cert_chain: format!("{}/leaf.pem", t.trust.mount_path),
            private_key: format!("{}/leaf-key.pem", t.trust.mount_path),
            virtual_hosts: t
                .virtual_hosts
                .iter()
                .map(|v| TlsVhostCtx {
                    cluster: &v.cluster,
                    hosts: &v.hosts,
                    response_headers: &v.response_headers,
                })
                .collect(),
        }),
    };

    let mut env = minijinja::Environment::new();
    env.set_keep_trailing_newline(true);
    env.add_template("envoy", ENVOY_TEMPLATE)
        .expect("the embedded Envoy template is valid");
    env.get_template("envoy")
        .expect("the Envoy template was just added")
        .render(&ctx)
        .expect("rendering the Envoy template with a valid context cannot fail")
}
