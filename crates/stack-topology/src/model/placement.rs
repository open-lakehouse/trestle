//! Where a service runs ([`Placement`]) and where a caller sits ([`Vantage`]).
//!
//! These two, together with the callee's [`Endpoint`](crate::Endpoint), are all the
//! address resolver needs to pick the right host and port. The caller's vantage and the
//! callee's placement together determine the host part of every address; centralizing them
//! here keeps that rule in one tested place instead of re-derived at each call site.

use serde::{Deserialize, Serialize};

use super::site::SiteId;

/// The DNS name a container uses to reach the host machine — the one place the address
/// resolver and the gateway's cluster wiring cross the container → host boundary.
///
/// Docker's convention; the only deploy target today is Docker Compose.
pub(crate) const HOST_GATEWAY_DNS: &str = "host.docker.internal";

/// Where a service physically runs. This is what a callee carries; the resolver
/// reads it (against the caller's [`Vantage`]) to decide the host part of an
/// address.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum Placement {
    /// Runs inside the host process itself (e.g. an embedded query engine reached
    /// by direct in-process dispatch rather than over the network).
    InProcess,
    /// A host-bound process outside any container — a sidecar or an
    /// app-level shared service (e.g. a catalog server bound to `127.0.0.1`, a
    /// shared telemetry collector). Reached on `127.0.0.1`/`localhost` from the
    /// host and across the container boundary via the host-gateway DNS name
    /// (`host.docker.internal`).
    Host,
    /// A container on the stack's network, addressed by its service name — its DNS name on
    /// that network, whichever deploy target runs it (a Compose service, a Kubernetes
    /// `Service`, …).
    Container {
        /// The service / DNS name (e.g. `"db"`, `"mlflow"`, `"marquez-api"`).
        service: String,
    },
    /// Provided outside the stack — a managed cloud service (a hosted database, a cloud object
    /// store) the environment uses but does not run. Reached directly at its `origin` from
    /// every vantage; the gateway never fronts it.
    External {
        /// The service's origin, `scheme://host[:port]` (e.g.
        /// `https://s3.us-east-1.amazonaws.com`, `tcp://db.example.com:5432`). An endpoint's
        /// address is this origin plus the endpoint's path; its declared ports don't apply.
        origin: String,
        /// The [site](crate::SiteId) it is hosted on, when it is a hosted module or resource
        /// (`None` for an origin no site owns).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        site: Option<SiteId>,
    },
}

/// Where the *caller* sits. The same callee resolves to different addresses
/// depending on this — the crux the resolver exists to centralize.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Vantage {
    /// Calling from inside the host process (e.g. the embedded engine wiring up
    /// its catalog / lineage endpoints).
    InProcess,
    /// Calling from a host-side process or the desktop UI — anything that resolves
    /// `localhost` to the host and reaches containers only via the gateway's
    /// published port.
    Host,
    /// Calling from inside a container on the stack's network.
    Container,
    /// Calling from a site outside the stack: a module hosted off the orchestrator (a Neon
    /// Function on a branch). It is outside every network the stack runs, so it reaches only
    /// [`External`](Placement::External) origins: those on its own site, and those elsewhere
    /// at their public origin. A container, a host process and the stack's gateway are all out
    /// of its reach.
    Remote {
        /// The site it runs on.
        site: SiteId,
    },
}

impl Vantage {
    /// Whether this is a caller on a site, outside the stack (see [`Remote`](Self::Remote)).
    pub fn is_remote(&self) -> bool {
        matches!(self, Self::Remote { .. })
    }
}
