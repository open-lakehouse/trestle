//! Platform features: environment-wide capabilities (identity, policy, observability) that a
//! selection turns on once, and that every capable service then integrates with.
//!
//! A feature is filled by one provider module (the `auth`, `policy` or `tracing` role). Other
//! modules declare what they *can* integrate with ([`IntegrationSpec`]) and over which
//! [protocols](protocol), and a provider declares the protocols it serves
//! ([`ProtocolOffer`]). The planner turns an integration on wherever the two meet, unless the
//! selection opts the module out (see [`Selection::integrations`](crate::Selection::integrations)).

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::role::Role;
use crate::catalog::module::ModuleId;

/// An environment-wide capability services integrate with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlatformFeature {
    /// Who the caller is: sign-in, and the identity it asserts to the services behind it.
    Identity,
    /// What the caller may do: an authorization policy engine.
    Policy,
    /// Where services send their telemetry: a tracing backend.
    Observability,
}

impl PlatformFeature {
    /// Every feature, in the order a UI lists them.
    pub const ALL: [PlatformFeature; 3] = [Self::Identity, Self::Policy, Self::Observability];

    /// The feature's identifier (`identity`, `policy`, `observability`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Identity => "identity",
            Self::Policy => "policy",
            Self::Observability => "observability",
        }
    }

    /// The role its providers fill.
    pub fn role(self) -> &'static str {
        match self {
            Self::Identity => Role::AUTH,
            Self::Policy => Role::POLICY,
            Self::Observability => Role::TRACING,
        }
    }

    /// The feature whose providers fill `role`, if any.
    pub fn of_role(role: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|f| f.role() == role)
    }
}

impl std::fmt::Display for PlatformFeature {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Which provider fills a selected feature.
///
/// Persisted as `true` for the catalog's default provider, or as the provider's module id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FeatureChoice {
    /// The catalog's first provider of the feature's role.
    Default,
    /// This provider.
    Provider(ModuleId),
}

impl FeatureChoice {
    /// The provider it names, if it names one.
    pub fn provider(&self) -> Option<&ModuleId> {
        match self {
            Self::Default => None,
            Self::Provider(id) => Some(id),
        }
    }
}

/// The platform features a selection turns on, each with its provider (see the
/// [module docs](self)). A feature left unset is off.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformSelection {
    /// Sign-in, enforced by the gateway. Needs the gateway.
    #[serde(default, with = "choice", skip_serializing_if = "Option::is_none")]
    pub identity: Option<FeatureChoice>,
    /// An authorization policy engine, which the gateway and capable services ask. It needs
    /// neither the gateway nor [`identity`](Self::identity) to be on: each integration says
    /// what it needs (the gateway's decides on the identity sign-in asserts, so it needs its
    /// identity integration too).
    #[serde(default, with = "choice", skip_serializing_if = "Option::is_none")]
    pub policy: Option<FeatureChoice>,
    /// A tracing backend services export their traces to.
    #[serde(default, with = "choice", skip_serializing_if = "Option::is_none")]
    pub observability: Option<FeatureChoice>,
}

impl PlatformSelection {
    /// Whether no feature is on.
    pub fn is_empty(&self) -> bool {
        PlatformFeature::ALL.iter().all(|f| self.get(*f).is_none())
    }

    /// The choice for `feature`, if it is on.
    pub fn get(&self, feature: PlatformFeature) -> Option<&FeatureChoice> {
        match feature {
            PlatformFeature::Identity => self.identity.as_ref(),
            PlatformFeature::Policy => self.policy.as_ref(),
            PlatformFeature::Observability => self.observability.as_ref(),
        }
    }

    /// Set (or, with `None`, turn off) `feature`.
    pub fn set(&mut self, feature: PlatformFeature, choice: Option<FeatureChoice>) {
        let slot = match feature {
            PlatformFeature::Identity => &mut self.identity,
            PlatformFeature::Policy => &mut self.policy,
            PlatformFeature::Observability => &mut self.observability,
        };
        *slot = choice;
    }

    /// This selection with `feature` on, filled by the catalog's default provider.
    pub fn with(mut self, feature: PlatformFeature) -> Self {
        self.set(feature, Some(FeatureChoice::Default));
        self
    }
}

/// (De)serializes an `Option<FeatureChoice>`: `true` is the default provider, a string names
/// one, and `false` is off.
mod choice {
    use super::*;

    #[derive(Serialize, Deserialize)]
    #[serde(untagged)]
    enum Wire {
        On(bool),
        Provider(String),
    }

    pub(super) fn serialize<S: Serializer>(
        value: &Option<FeatureChoice>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            None => Wire::On(false),
            Some(FeatureChoice::Default) => Wire::On(true),
            Some(FeatureChoice::Provider(id)) => Wire::Provider(id.as_str().to_string()),
        }
        .serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<FeatureChoice>, D::Error> {
        Ok(match Option::<Wire>::deserialize(deserializer)? {
            None | Some(Wire::On(false)) => None,
            Some(Wire::On(true)) => Some(FeatureChoice::Default),
            Some(Wire::Provider(id)) => Some(FeatureChoice::Provider(ModuleId::from(id))),
        })
    }
}

/// The protocols platform features are spoken over. An open set, like [`Role`]: a catalog may
/// use any string, and these are the ones the baseline catalog speaks.
pub mod protocol {
    /// An HTTP forward-auth check: the gateway asks the provider about each request and
    /// forwards the identity it asserts.
    pub const FORWARD_AUTH: &str = "forward-auth";
    /// OpenID Connect sign-in with JWT access tokens: the gateway runs the authorization code
    /// flow against the provider's issuer, verifies each request's bearer against its JWKS,
    /// and forwards the token, so a service behind it sees the same caller.
    pub const OIDC_JWT: &str = "oidc-jwt";
    /// Envoy's gRPC external-authorization API (`envoy.service.auth.v3.Authorization`).
    pub const ENVOY_EXT_AUTHZ_GRPC: &str = "envoy-ext-authz-grpc";
    /// olai-auth's policy-decision API (`POST /v1/authorize`).
    pub const OLAI_AUTHORIZE: &str = "olai-authorize";
    /// The Open Policy Agent decision API: `POST /v1/data/<package path>` with `{"input": …}`,
    /// answered `{"result": …}`. The offer's path names the package, so a consumer gets the
    /// whole decision URL as its endpoint.
    pub const OPA_DECISION_HTTP: &str = "opa-decision-http";
    /// OTLP over gRPC.
    pub const OTLP_GRPC: &str = "otlp-grpc";
    /// OTLP over HTTP (protobuf), at the traces path.
    pub const OTLP_HTTP: &str = "otlp-http";
    /// The identity the gateway asserts in its trusted `Remote-*` headers, used by an
    /// integration [via the gateway](super::IntegrationSpec::via_gateway).
    pub const GATEWAY_HEADERS: &str = "gateway-headers";
}

/// A protocol a platform-feature provider serves, and where (see [`Provides::protocols`]).
///
/// [`Provides::protocols`]: crate::Provides::protocols
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolOffer {
    /// The protocol (see [`protocol`]).
    pub protocol: String,
    /// The provider's endpoint serving it (an [`Endpoint::id`](crate::Endpoint::id) of one of
    /// its services).
    pub endpoint: String,
    /// The path the protocol is served at on that endpoint (e.g. `/v1/traces`); empty for its
    /// root.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub path: String,
    /// Served only where the provider runs in the stack, not where it is hosted: a listener
    /// that takes no credential and trusts the stack network to admit only its callers.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub in_stack: bool,
    /// The secret variable holding the bearer an integrating module presents with each call,
    /// when the provider authenticates its callers: a value the stack mints and passes to both
    /// sides by name (the gateway sends it in its `ext_authz` gRPC metadata).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bearer: Option<String>,
}

impl ProtocolOffer {
    /// `protocol` served at the root of `endpoint`.
    pub fn new(protocol: &str, endpoint: &str) -> Self {
        ProtocolOffer {
            protocol: protocol.into(),
            endpoint: endpoint.into(),
            path: String::new(),
            in_stack: false,
            bearer: None,
        }
    }

    /// This offer, served at `path`.
    pub fn at(mut self, path: &str) -> Self {
        self.path = path.into();
        self
    }

    /// This offer, served only in the stack (see [`in_stack`](Self::in_stack)).
    pub fn in_stack(mut self) -> Self {
        self.in_stack = true;
        self
    }

    /// This offer, for callers that present the bearer in `var` (see [`bearer`](Self::bearer)).
    pub fn with_bearer(mut self, var: &str) -> Self {
        self.bearer = Some(var.into());
        self
    }
}

/// A platform feature a module can integrate with (see [`Provides::integrations`]).
///
/// [`Provides::integrations`]: crate::Provides::integrations
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntegrationSpec {
    /// The feature.
    pub feature: PlatformFeature,
    /// The protocols the module can speak to the feature's provider, most preferred first. The
    /// integration uses the first one the provider serves.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub protocols: Vec<String>,
    /// The features this integration only works together with, in the same module (a policy
    /// check decides on the identity the module knows).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<PlatformFeature>,
    /// The module takes the feature from the gateway in front of it rather than from the
    /// provider: it trusts the identity the gateway asserts (its `Remote-*` headers). Active
    /// whenever the gateway's own integration with the feature is.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub via_gateway: bool,
    /// Why the module can't integrate with a provider that serves none of its protocols, when
    /// there is more to say than that (e.g. a second requirement the provider can't meet).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// For a module that can run as a function: the variable its deployment is given the
    /// provider's endpoint in when it runs as one and the integration is on (e.g. `AUTHZ_URL`),
    /// added to its [`function_env`](crate::Provides::function_env). The planner checks the
    /// endpoint is in the function's reach.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub function_env: Option<String>,
    /// The secret variables the function's deployment must also set then (the token it presents
    /// to the provider), added to its [`function_secrets`](crate::Provides::function_secrets).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub function_secrets: Vec<String>,
}

impl IntegrationSpec {
    /// Integrate with `feature` over `protocols`, most preferred first.
    pub fn new(feature: PlatformFeature, protocols: &[&str]) -> Self {
        IntegrationSpec {
            feature,
            protocols: protocols.iter().map(|p| (*p).to_string()).collect(),
            requires: Vec::new(),
            via_gateway: false,
            note: None,
            function_env: None,
            function_secrets: Vec::new(),
        }
    }

    /// Integrate with `feature` through the gateway in front of the module (see
    /// [`via_gateway`](Self::via_gateway)).
    pub fn via_gateway(feature: PlatformFeature) -> Self {
        IntegrationSpec {
            via_gateway: true,
            ..Self::new(feature, &[])
        }
    }

    /// This spec, needing `features` too.
    pub fn requiring(mut self, features: &[PlatformFeature]) -> Self {
        self.requires = features.to_vec();
        self
    }

    /// This spec, with a [`note`](Self::note).
    pub fn noting(mut self, note: &str) -> Self {
        self.note = Some(note.into());
        self
    }

    /// This spec, giving a function deployment the provider's endpoint in `var` and these
    /// `secrets` (see [`function_env`](Self::function_env)).
    pub fn as_function_env(mut self, var: &str, secrets: &[&str]) -> Self {
        self.function_env = Some(var.into());
        self.function_secrets = secrets.iter().map(|s| (*s).to_string()).collect();
        self
    }
}

/// A platform-feature integration the planner turned on for a module: what its templates read
/// as `integrations.<feature>` (see [`RenderCtx::integrations`](crate::RenderCtx::integrations)).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveIntegration {
    /// The feature's provider.
    pub provider: ModuleId,
    /// The protocol spoken (see [`protocol`]).
    pub protocol: String,
    /// Where the module reaches the provider over that protocol, from inside the stack: an
    /// absolute URL (`http://jaeger:4317`). `None` for an integration
    /// [via the gateway](IntegrationSpec::via_gateway).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choices_read_true_false_and_provider_ids() {
        let platform: PlatformSelection =
            toml::from_str("identity = true\npolicy = \"opa\"\nobservability = false\n").unwrap();
        assert_eq!(platform.identity, Some(FeatureChoice::Default));
        assert_eq!(
            platform.policy,
            Some(FeatureChoice::Provider(ModuleId::from("opa")))
        );
        assert_eq!(platform.observability, None);
        // Off features are not written.
        assert_eq!(
            toml::to_string(&platform).unwrap(),
            "identity = true\npolicy = \"opa\"\n"
        );
    }

    #[test]
    fn features_map_to_their_roles() {
        for feature in PlatformFeature::ALL {
            assert_eq!(PlatformFeature::of_role(feature.role()), Some(feature));
        }
        assert_eq!(PlatformFeature::of_role(Role::GATEWAY), None);
    }
}
