//! Kubernetes: binding an instance to a kube context, and (feature `kubernetes`) running it
//! there with `helm` and `kubectl`.
//!
//! An environment on the [Kubernetes target](olai_stack_topology::Kubernetes) renders one
//! umbrella Helm chart; its plan is the same for every cluster. Which cluster runs it is the
//! instance's binding: a kube context (and optionally a namespace), recorded as the instance's
//! [`SOURCE`] source the way a Neon branch is, at the first [`Host::start`](crate::Host::start)
//! that names one. kind and a real cluster are the same target with different contexts; a
//! context named `kind-*` is a kind cluster's ([`KubeBinding::is_kind`]), the only kind that
//! may map the host into the cluster.
//!
//! With the `kubernetes` feature, [`KubeEngine`] runs bound instances behind the runner's
//! engine seam ([`HostEngine`](crate::run::HostEngine)): `up` creates the release's namespace
//! and its launch Secret (on `kubectl`'s stdin, never on a command line), then `helm upgrade
//! --install --wait`; `ps` reads the pods. Every other instance stays on Compose. A start is
//! gated on the doctor's `kubectl` and `helm` (and `kind`, for a kind context) and on the
//! context existing ([`KubernetesTools::problems`]).

use serde::{Deserialize, Serialize};

use olai_stack_state::Instance;

#[cfg(feature = "kubernetes")]
mod engine;
#[cfg(all(feature = "kubernetes", any(test, feature = "testing")))]
mod fake;
#[cfg(all(test, feature = "kubernetes"))]
mod tests;

#[cfg(feature = "kubernetes")]
pub use engine::{KubeCli, KubeEngine, KubeOutput, KubeTarget, KubeTool, SystemKubeCli};
#[cfg(all(feature = "kubernetes", any(test, feature = "testing")))]
pub use fake::{FakeKubeCall, FakeKubeCli};

use crate::toolchain::Tool;

/// The name of the source an instance's kube binding is recorded under.
pub const SOURCE: &str = "kube";

/// The kube context (and namespace) an instance runs in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct KubeBinding {
    /// The kube context, as `kubectl config get-contexts` names it.
    pub context: String,
    /// The namespace the release goes in; the instance's project, as a DNS label, without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
}

impl KubeBinding {
    /// A binding to `context`, in the instance's own namespace.
    pub fn new(context: impl Into<String>) -> Self {
        KubeBinding {
            context: context.into(),
            namespace: None,
        }
    }

    /// Whether the context is a kind cluster's (`kind-<cluster>`).
    pub fn is_kind(&self) -> bool {
        self.context.starts_with("kind-")
    }

    /// The namespace (and release) of the instance whose compose project is `project`.
    pub fn namespace_for(&self, project: &str) -> String {
        self.namespace
            .clone()
            .unwrap_or_else(|| olai_stack_topology::render::kubernetes::dns_label(project))
    }
}

/// The instance's kube binding, if it has one.
pub fn binding_of(instance: &Instance) -> Option<KubeBinding> {
    instance
        .sources
        .iter()
        .find(|s| s.name == SOURCE)
        .and_then(|s| serde_json::from_value(s.config.clone()).ok())
}

/// The source a kube binding is recorded under. It adds nothing to the instance's
/// environment (the chart reaches its services by Service name); it is registered so an
/// instance bound to a context resolves.
#[derive(Clone, Copy, Debug, Default)]
pub struct KubeSource;

#[async_trait::async_trait]
impl olai_stack_runtime::Source for KubeSource {
    fn name(&self) -> &str {
        SOURCE
    }

    async fn overlay(
        &self,
        _ctx: &olai_stack_runtime::SourceCtx,
    ) -> Result<olai_stack_runtime::Overlay, olai_stack_runtime::SourceError> {
        Ok(olai_stack_runtime::Overlay::default())
    }
}

/// The doctor's Kubernetes tools, as a start on a kube context needs them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct KubernetesTools {
    pub kubectl: Tool,
    pub helm: Tool,
    pub kind: Tool,
}

impl KubernetesTools {
    /// What keeps a start on a kube context from working: `kubectl` and `helm` must answer,
    /// and `kind` too for a kind cluster's context (`kind`). Empty when nothing does.
    pub fn problems(&self, kind: bool) -> Vec<String> {
        let mut problems = Vec::new();
        let mut need = |name: &str, tool: &Tool, why: &str| match tool {
            Tool::Found { .. } => {}
            Tool::Missing => problems.push(format!("`{name}` is not installed ({why})")),
            Tool::Broken { path, message } => {
                problems.push(format!("`{name}` at {path} doesn't answer: {message}"))
            }
            Tool::BrokenLink { path, target } => problems.push(format!(
                "`{name}` at {path} is a broken link to {target} ({why})"
            )),
        };
        need("kubectl", &self.kubectl, "it talks to the cluster");
        need("helm", &self.helm, "it installs the environment's chart");
        if kind {
            need("kind", &self.kind, "the context is a kind cluster's");
        }
        problems
    }
}
