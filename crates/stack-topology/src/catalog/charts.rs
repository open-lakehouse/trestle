//! The upstream **Helm charts** a module's Kubernetes rendering runs, pinned like its images
//! ([`images`](super::images)).
//!
//! A module's Kubernetes values fragment is a YAML map whose top-level keys are dependency
//! aliases of the environment's umbrella chart (see
//! [`render::kubernetes`](crate::render::kubernetes)). An alias listed here is that upstream
//! chart; any other alias is trestle's own generic `workload` chart. Trestle renders values for
//! the upstream chart and never forks it: what its values can't express (a sidecar, a
//! one-shot) runs on a `workload` alias beside it.

/// A pinned upstream chart: the umbrella chart's dependency on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UpstreamChart {
    /// The alias the umbrella chart and a values fragment know it by.
    pub alias: &'static str,
    /// The chart's name in its repository.
    pub name: &'static str,
    /// The pinned chart version.
    pub version: &'static str,
    /// The chart repository's URL.
    pub repository: &'static str,
}

/// RustFS's official chart, at the version matching [`images::RUSTFS`](super::images::RUSTFS).
pub const RUSTFS: UpstreamChart = UpstreamChart {
    alias: "rustfs",
    name: "rustfs",
    version: "1.0.6",
    repository: "https://charts.rustfs.com",
};

/// Every upstream chart a built-in module runs.
pub const UPSTREAM: &[UpstreamChart] = &[RUSTFS];

/// The upstream chart a values fragment's top-level `alias` stands for, if any.
pub fn upstream(alias: &str) -> Option<&'static UpstreamChart> {
    UPSTREAM.iter().find(|c| c.alias == alias)
}
