//! What a service offers ([`Endpoint`]), declared once and free of any caller's
//! vantage — and free of any *routing* decision.
//!
//! An endpoint names a port the service listens on, the scheme to speak to it, and
//! its [`RouteIntent`] — whether it should be fronted by the gateway, and if so
//! what *shape* it is (API, prefixable UI, fixed-path UI). The
//! [`address`](crate::address) resolver combines an endpoint with the caller's
//! [`Vantage`](crate::Vantage), the callee's [`Placement`](crate::Placement), and
//! the coordinator's [`RoutePlan`](crate::RoutePlan) to produce a concrete URL.
//!
//! # Module declares intent; the coordinator assigns the route
//!
//! A module (this catalog entry) declares only its *intrinsic*, planner-independent
//! facts. It does **not** pick its own gateway prefix, rewrite, or listener: those
//! are assigned by the coordinator/planner when the full environment is assembled,
//! because only the planner sees every module at once and can avoid path collisions
//! (two modules wanting `/api`, two UIs wanting `/`). The planner's choices live in
//! a [`RoutePlan`](crate::RoutePlan); this type carries only intent.
//!
//! The platform's posture is *everything that can be, goes through the gateway* —
//! that one unified front is where authn/authz and the rest of the cross-cutting
//! concerns are configured uniformly. How a service can be fronted depends on what
//! it serves ([`RouteIntent`]):
//!
//! - An **API** ([`RouteIntent::Api`]) is path-agnostic: the planner can mount it
//!   under any prefix and rewrite to the service root harmlessly.
//! - A **prefixable UI** ([`RouteIntent::UiPrefixable`]) emits self-referential
//!   links, so it can only be cleanly fronted when the *service itself* serves
//!   under the planner's chosen base path. The planner announces that base path as
//!   a value (on the [`AssignedRoute`](crate::AssignedRoute)); *how* the service is
//!   told it — a CLI flag like MLflow's `--static-prefix`, an env var, a line in a
//!   mounted config file — is a service-specific mechanic the **template** owns, not
//!   something this model encodes.
//! - A **fixed-path UI** ([`RouteIntent::UiFixed`]) cannot take a base path at all,
//!   so the planner must give it its own listener / external port rather than
//!   path-multiplex it on the shared one.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// The wire scheme an endpoint speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scheme {
    Http,
    Https,
    /// gRPC over HTTP/2. Rendered with an `http://` URL scheme (gRPC clients take a
    /// plain `host:port` target); the variant is kept distinct so callers and the
    /// gateway can configure HTTP/2 explicitly.
    Grpc,
    /// A raw TCP endpoint (e.g. a database port). Rendered as `tcp://host:port`.
    Tcp,
}

impl Scheme {
    /// The URL scheme string used when rendering an address for this endpoint.
    pub fn url_scheme(self) -> &'static str {
        match self {
            Scheme::Http | Scheme::Grpc => "http",
            Scheme::Https => "https",
            Scheme::Tcp => "tcp",
        }
    }
}

/// What an endpoint is *for*, as far as gateway fronting goes — the intrinsic shape
/// the module declares. The coordinator reads this to assign an actual route (see
/// [`RoutePlan`](crate::RoutePlan)); the module never names a prefix itself, and it
/// never describes *how* a base path is applied (that is the template's job).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum RouteIntent {
    /// Not part of the platform surface — reached only directly (e.g. a database
    /// port, an inter-service-only endpoint). The gateway never fronts it.
    Internal,
    /// A path-agnostic API. The planner may mount it under any prefix and rewrite
    /// to the service root without breaking it.
    Api,
    /// A UI that emits self-referential links and *can* serve under a base path.
    /// The planner picks the base path and announces it (on the
    /// [`AssignedRoute`](crate::AssignedRoute)); the template applies it however the
    /// service requires (flag, env var, mounted config file). This model says only
    /// that the UI is prefixable, not how the prefix is wired.
    UiPrefixable,
    /// A UI that cannot take a base path. The planner must give it its own
    /// listener / external port rather than path-multiplex it.
    UiFixed,
    /// A whole-service backend that must be fronted at the *origin* of its own
    /// external port — not path-multiplexed under a shared-listener prefix. The
    /// planner gives it a dedicated listener serving `/` (like
    /// [`UiFixed`](RouteIntent::UiFixed)), but the intent is semantically distinct:
    /// this is for services whose clients construct URLs from the endpoint origin and
    /// would break under a path prefix — chiefly object stores (S3/Blob SDKs build
    /// `<endpoint>/<bucket>/<key>` and sign against the host), which therefore cannot
    /// sit behind a shared-listener prefix the way an [`Api`](RouteIntent::Api) can.
    Gatewayed,
}

/// How the gateway rewrites the matched prefix before forwarding to an
/// [`Api`](RouteIntent::Api) endpoint's upstream.
///
/// The planner turns it into the structured gateway config's optional rewrite (and the
/// [`AssignedRoute`](crate::AssignedRoute)'s `rewrite`): [`Passthrough`](Rewrite::Passthrough)
/// and [`Inherit`](Rewrite::Inherit)-at-root emit no rewrite block; the others rewrite the
/// matched prefix to a concrete upstream path.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rewrite {
    /// Derive the rewrite from the service's [`base_path`](crate::ServiceSpec::base_path):
    /// an empty base path forwards the matched prefix unchanged (no rewrite); a non-empty
    /// one rewrites the prefix to `base_path` joined with the client prefix. The default.
    #[default]
    Inherit,
    /// Forward the matched prefix to the upstream unchanged — no rewrite block emitted. For
    /// an upstream that serves at the same path the client mounts (e.g. an OTel ingest path).
    Passthrough,
    /// Rewrite the matched prefix to this literal upstream path (e.g. stripping a client mount
    /// down to the service root).
    To(String),
}

/// How the gateway treats the requests it forwards to an endpoint, beyond where they go.
///
/// Every option defaults off, so an endpoint that doesn't ask for them is routed exactly as
/// before. They apply wherever the endpoint is fronted (its shared-listener route, or its
/// dedicated listener).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteOptions {
    /// The endpoint holds requests open (server-sent events, streamed model output, long
    /// polls), so the gateway must not apply its default per-request timeout to the route.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub streaming: bool,
    /// The upstream authenticates to *its* upstream with credentials it holds itself (e.g. a
    /// model gateway with stored provider keys), so the gateway drops any caller-supplied
    /// `Authorization` / `x-api-key` before forwarding rather than letting it shadow them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub strip_client_credentials: bool,
    /// The endpoint's [dedicated listener](RouteIntent::UiFixed) sits behind the gateway's
    /// sign-in when forward-auth is on, like the shared listener: requests are checked with the
    /// auth provider and arrive carrying its asserted identity headers. Off, a dedicated
    /// listener stays open (it fronts a backend with its own login, or an object store). Has
    /// no effect on a shared-listener route, which is always gated under forward-auth.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub gated: bool,
    /// The endpoint is outside the stack and needs a credential the caller must not hold: the
    /// planner gives its module a route through the egress gateway, which adds the credential
    /// to every request (see [`InjectedCredential`]). Only meaningful on an endpoint of a
    /// service [placed](crate::Placement::External) at an outside origin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inject_credential: Option<InjectedCredential>,
    /// Headers the gateway adds to every response on the route, e.g. the
    /// `x-amz-bucket-region` an S3-compatible store doesn't send but S3 clients read.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub response_headers: BTreeMap<String, String>,
}

/// A credential the egress gateway adds to each request it forwards to an upstream outside the
/// environment, so no caller holds it.
///
/// Every `secret` / `client_secret` names a variable, as a module's
/// [declared secrets](crate::DeclaredSecret) do: it is never a value. The variable reaches only
/// the environment's secret server, which hands its value to the egress gateway over SDS.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InjectedCredential {
    /// `Authorization: Bearer <secret>`.
    Bearer {
        /// The variable holding the token.
        secret: String,
    },
    /// `<name>: <prefix><secret>`.
    Header {
        /// The header to set (e.g. `x-api-key`).
        name: String,
        /// The variable holding the value.
        secret: String,
        /// What goes before the value (e.g. `"Token "`); nothing when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prefix: Option<String>,
    },
    /// The OAuth2 client-credentials grant: the gateway fetches and refreshes the access token
    /// itself, so only the client secret is a secret.
    #[serde(rename = "oauth2_client_credentials")]
    OAuth2ClientCredentials {
        /// The token endpoint's URL.
        token_url: String,
        /// The client id (not a secret).
        client_id: String,
        /// The variable holding the client secret.
        client_secret: String,
        /// The scopes to request.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        scopes: Vec<String>,
    },
}

impl InjectedCredential {
    /// The variable holding the credential's secret part.
    pub fn secret_var(&self) -> &str {
        match self {
            Self::Bearer { secret } | Self::Header { secret, .. } => secret,
            Self::OAuth2ClientCredentials { client_secret, .. } => client_secret,
        }
    }

    /// The header the credential is sent in, and what precedes its value; `None` for OAuth2,
    /// whose token always goes in `Authorization: Bearer`.
    pub fn header(&self) -> Option<(&str, &str)> {
        match self {
            Self::Bearer { .. } => Some(("Authorization", "Bearer ")),
            Self::Header { name, prefix, .. } => Some((name, prefix.as_deref().unwrap_or(""))),
            Self::OAuth2ClientCredentials { .. } => None,
        }
    }
}

impl RouteOptions {
    /// Whether every option is at its default (so serializing it can be skipped).
    pub fn is_default(&self) -> bool {
        self == &RouteOptions::default()
    }
}

/// A single network endpoint a service offers.
///
/// Carries both the **internal port** (what the service listens on, used for
/// in-process / host / container-direct vantages) and the optional **host port**
/// (the compose `ports:` mapping or a dynamically-allocated host port, used when a
/// host-side caller reaches a [`Host`](crate::Placement::Host) service or a
/// gateway directly). Conflating the two is the classic addressing bug; keeping
/// them distinct is deliberate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Endpoint {
    /// Stable endpoint identifier on its service (e.g. `"rest"`, `"s3"`,
    /// `"otlp_grpc"`, `"lineage"`). Unique within a service's endpoint list.
    pub id: String,
    /// The scheme to speak to this endpoint.
    pub scheme: Scheme,
    /// The port the service listens on (in its container, or on the host process
    /// for a host/in-process placement). Used for every vantage except a host-side
    /// caller that must hit a host-published port.
    pub internal_port: u16,
    /// The host-published port, when the service exposes one (compose `ports:`
    /// left-hand side, or a sidecar's bound host port). `None` for endpoints only
    /// reachable inside the compose network or in-process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_port: Option<u16>,
    /// What this endpoint is for, as far as gateway fronting goes. The coordinator
    /// reads this to assign an actual route; the module never picks its own prefix.
    pub intent: RouteIntent,
    /// A path appended after the host/port (and, for a gateway reach, after the
    /// assigned route prefix) — e.g. a catalog API's `"/api/2.1/unity-catalog/"`.
    /// Empty for a bare `host:port` endpoint or a UI served at its base path.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub path: String,
    /// The client-facing mount prefix for an [`Api`](RouteIntent::Api) endpoint. The planner
    /// uses this as the
    /// gateway route prefix and as the [`AssignedRoute`](crate::AssignedRoute) prefix; the
    /// endpoint's [`path`](Endpoint::path) stays empty so the resolver's `join(prefix, path)`
    /// round-trips to exactly the prefix. `None` for a non-`Api` endpoint (a UI's prefix is
    /// its service's [`base_path`](crate::ServiceSpec::base_path); an internal endpoint has
    /// no route).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mount_prefix: Option<String>,
    /// How the gateway rewrites the matched prefix before forwarding. Only meaningful for an
    /// [`Api`](RouteIntent::Api) endpoint; defaults to [`Inherit`](Rewrite::Inherit).
    #[serde(default)]
    pub rewrite: Rewrite,
    /// How the gateway treats requests on this endpoint's route (timeouts, caller
    /// credentials). Defaults to plain request/response routing.
    #[serde(default, skip_serializing_if = "RouteOptions::is_default")]
    pub route: RouteOptions,
    /// The one hostname the endpoint is reached at from the host and from the stack's
    /// containers alike, on the same port from both (e.g. an S3-compatible store's
    /// `s3.<label>.localhost`, whose endpoint a catalog vends to every client). Planner-set;
    /// `None` for an endpoint addressed per vantage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_host: Option<String>,
}

impl Endpoint {
    /// An [`Internal`](RouteIntent::Internal) endpoint (a database/inter-service port the
    /// gateway never fronts), with the given scheme and ports. No mount prefix or rewrite.
    pub(crate) fn internal(
        id: &str,
        scheme: Scheme,
        internal_port: u16,
        host_port: Option<u16>,
    ) -> Endpoint {
        Endpoint {
            id: id.into(),
            scheme,
            internal_port,
            host_port,
            intent: RouteIntent::Internal,
            path: String::new(),
            mount_prefix: None,
            rewrite: Rewrite::Inherit,
            route: RouteOptions::default(),
            shared_host: None,
        }
    }

    /// An HTTP [`Api`](RouteIntent::Api) endpoint mounted at `mount_prefix`, with the given
    /// [`Rewrite`] policy. Its `path` stays empty so the resolver round-trips the prefix.
    pub(crate) fn api(
        id: &str,
        internal_port: u16,
        mount_prefix: &str,
        rewrite: Rewrite,
    ) -> Endpoint {
        Endpoint {
            id: id.into(),
            scheme: Scheme::Http,
            internal_port,
            host_port: None,
            intent: RouteIntent::Api,
            path: String::new(),
            mount_prefix: Some(mount_prefix.into()),
            rewrite,
            route: RouteOptions::default(),
            shared_host: None,
        }
    }

    /// An HTTP [`UiPrefixable`](RouteIntent::UiPrefixable) endpoint (its base path is the
    /// owning service's [`base_path`](crate::ServiceSpec::base_path)).
    pub(crate) fn ui_prefixable(id: &str, internal_port: u16, host_port: Option<u16>) -> Endpoint {
        Endpoint {
            id: id.into(),
            scheme: Scheme::Http,
            internal_port,
            host_port,
            intent: RouteIntent::UiPrefixable,
            path: String::new(),
            mount_prefix: None,
            rewrite: Rewrite::Inherit,
            route: RouteOptions::default(),
            shared_host: None,
        }
    }

    /// An HTTP [`UiFixed`](RouteIntent::UiFixed) endpoint (a UI that only serves at `/`,
    /// reached through its own dedicated listener).
    pub(crate) fn ui_fixed(id: &str, internal_port: u16) -> Endpoint {
        Endpoint {
            id: id.into(),
            scheme: Scheme::Http,
            internal_port,
            host_port: None,
            intent: RouteIntent::UiFixed,
            path: String::new(),
            mount_prefix: None,
            rewrite: Rewrite::Inherit,
            route: RouteOptions::default(),
            shared_host: None,
        }
    }

    /// An HTTP [`Gatewayed`](RouteIntent::Gatewayed) endpoint (a whole-service backend, e.g.
    /// an object store, reached through its own dedicated listener serving `/`).
    pub(crate) fn gatewayed(id: &str, internal_port: u16) -> Endpoint {
        Endpoint {
            id: id.into(),
            scheme: Scheme::Http,
            internal_port,
            host_port: None,
            intent: RouteIntent::Gatewayed,
            path: String::new(),
            mount_prefix: None,
            rewrite: Rewrite::Inherit,
            route: RouteOptions::default(),
            shared_host: None,
        }
    }

    /// This endpoint with [`RouteOptions::streaming`] set: its route carries no request timeout.
    pub(crate) fn streaming(mut self) -> Endpoint {
        self.route.streaming = true;
        self
    }

    /// This endpoint with [`RouteOptions::strip_client_credentials`] set: the gateway drops
    /// caller credentials on its route.
    pub(crate) fn strip_client_credentials(mut self) -> Endpoint {
        self.route.strip_client_credentials = true;
        self
    }

    /// This endpoint with `name: value` added to [`RouteOptions::response_headers`]: the
    /// gateway sets it on every response it forwards from the endpoint.
    pub(crate) fn response_header(mut self, name: &str, value: &str) -> Endpoint {
        self.route
            .response_headers
            .insert(name.to_string(), value.to_string());
        self
    }

    /// This endpoint with [`RouteOptions::gated`] set: its dedicated listener is behind the
    /// gateway's sign-in when forward-auth is on.
    pub(crate) fn gated(mut self) -> Endpoint {
        self.route.gated = true;
        self
    }

    /// This endpoint with [`RouteOptions::inject_credential`] set: its module reaches it through
    /// the egress gateway, which adds `credential` to every request. The counterpart of
    /// `strip_client_credentials` (crate-internal) for an upstream outside the
    /// environment.
    pub fn inject_credential(mut self, credential: InjectedCredential) -> Endpoint {
        self.route.inject_credential = Some(credential);
        self
    }
}
