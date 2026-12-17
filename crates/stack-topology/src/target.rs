//! **Deploy targets**: what an environment runs on, and how a [`Plan`] becomes its files.
//!
//! The planner is target-neutral — a [`Plan`] holds each module's typed
//! [`ModuleBinding`](crate::ModuleBinding), never rendered text. A [`DeployTarget`] owns the rest:
//! it renders every module from its target-specific [`RenderSpec`](crate::RenderSpec) (see
//! [`Module::render_for`](crate::Module::render_for)) and lays the result out on disk as a
//! [`MaterializedOutput`].
//!
//! An environment picks one target ([`PlanCtx::target`](crate::PlanCtx::target), persisted in
//! `env.toml`). The planner rejects a selected module that has no rendering for it
//! ([`PlanError::UnsupportedOnTarget`](crate::PlanError::UnsupportedOnTarget)), so a module
//! never silently vanishes from a stack.
//!
//! The built-in targets are [Docker Compose](Compose) ([`TargetId::COMPOSE`], the default) and
//! [Kubernetes](Kubernetes) ([`TargetId::KUBERNETES`]); look a target up by id with
//! [`builtin`]. A new target implements [`DeployTarget`] and registers a
//! [`RenderSpec`](crate::RenderSpec) per module under its id.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::catalog::credentials::{LOCAL_CREDENTIALS, LocalCredential};
use crate::catalog::deploy::{DeployPhase, DeployStepSpec};
use crate::plan::{Instructions, LocalSecrets, Plan};
use crate::render::RenderError;
use crate::render::deploy::SECRETS_ENV_PATH;
use crate::render::output::MaterializedOutput;

/// A deploy target's stable id (e.g. `"compose"`), as written in `env.toml` and used to key a
/// module's per-target [`RenderSpec`](crate::RenderSpec)s.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TargetId(pub String);

impl TargetId {
    /// The id of the built-in Docker Compose target.
    pub const COMPOSE: &'static str = "compose";
    /// The id of the built-in Kubernetes target.
    pub const KUBERNETES: &'static str = "kubernetes";

    /// A target id from a string.
    pub fn new(s: impl Into<String>) -> Self {
        TargetId(s.into())
    }

    /// The built-in Docker Compose target's id.
    pub fn compose() -> Self {
        TargetId::new(Self::COMPOSE)
    }

    /// The built-in Kubernetes target's id.
    pub fn kubernetes() -> Self {
        TargetId::new(Self::KUBERNETES)
    }

    /// The id as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for TargetId {
    /// Docker Compose, the default target.
    fn default() -> Self {
        TargetId::compose()
    }
}

impl From<&str> for TargetId {
    fn from(s: &str) -> Self {
        TargetId::new(s)
    }
}

impl std::fmt::Display for TargetId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Something an environment can be deployed to: it turns a [`Plan`] into write-ready files.
///
/// Implementations are pure (no I/O): they return a [`MaterializedOutput`] the consumer writes
/// (with the `std-io` feature, `MaterializedOutput::write_to`) or, in a browser, just shows.
pub trait DeployTarget: Send + Sync {
    /// The target's stable id.
    fn id(&self) -> TargetId;
    /// A human-readable name for a wizard/UI.
    fn display_name(&self) -> &str;
    /// Render `plan` and lay it out in this target's on-disk layout.
    ///
    /// Errors with a [`RenderError`] when a module's template fails, or when a module has no
    /// [`RenderSpec`](crate::RenderSpec) for this target (a plan made for a different target).
    fn materialize(&self, plan: &Plan) -> Result<MaterializedOutput, RenderError>;
    /// The deployment steps this target adds to the modules' (see
    /// [`catalog::deploy`](crate::catalog::deploy)): typically supplying secrets and starting
    /// the stack. Within a phase they follow every module's steps.
    fn deploy_steps(&self, plan: &Plan) -> Vec<DeployStepSpec> {
        let _ = plan;
        Vec::new()
    }
    /// [`deploy_steps`](Self::deploy_steps), knowing which rendered files hold a hosted
    /// resource's secret (paths relative to the environment's root). A target whose steps say
    /// where a secret lands overrides this; the default ignores the list.
    fn deploy_steps_rendered(&self, plan: &Plan, secret_files: &[String]) -> Vec<DeployStepSpec> {
        let _ = secret_files;
        self.deploy_steps(plan)
    }
}

/// The built-in **Docker Compose** target: a top-level `compose.yaml` that `include:`s one
/// fragment per module under `modules/<id>/`, plus the `.env` overlay, the Envoy bootstrap and
/// the client environments (see [`render::compose`](crate::render::compose)).
#[derive(Clone, Copy, Debug, Default)]
pub struct Compose;

impl DeployTarget for Compose {
    fn id(&self) -> TargetId {
        TargetId::compose()
    }
    fn display_name(&self) -> &str {
        "Docker Compose"
    }
    fn materialize(&self, plan: &Plan) -> Result<MaterializedOutput, RenderError> {
        crate::render::compose::materialize(plan)
    }
    fn deploy_steps(&self, plan: &Plan) -> Vec<DeployStepSpec> {
        self.deploy_steps_rendered(plan, &[])
    }
    fn deploy_steps_rendered(&self, plan: &Plan, secret_files: &[String]) -> Vec<DeployStepSpec> {
        let mut steps = credential_steps(
            plan,
            &CredentialPlaces {
                files: "`.env`, `modules/*/.env/`, `modules/*/secrets/`",
                data: "under the data root, `.data/` by default",
            },
            secret_files,
        );

        let reach = match plan.gateway_url() {
            Some(url) => format!("The gateway then serves the stack at <{url}>."),
            None => "Each service is then published on its own host port.".into(),
        };
        steps.push(DeployStepSpec::new(
            "up",
            DeployPhase::Start,
            "Start the stack",
            raw(format!(
                "Start every service and wait until each one is healthy:\n\n\
                 ```bash\ndocker compose up -d --wait\n```\n\n{reach} [LAYOUT.md](LAYOUT.md) \
                 lists every route and address."
            )),
        ));

        if let Some(secure) = &plan.gateway.secure {
            steps.push(DeployStepSpec::new(
                "trust",
                DeployPhase::Verify,
                "Trust the gateway's local certificate authority",
                raw(format!(
                    "The gateway serves HTTPS with a certificate from a CA minted for this \
                     environment. Copy it out, then add it to your browser or pass it to \
                     `curl --cacert`:\n\n\
                     ```bash\ndocker compose cp {}:{} .\n```",
                    secure.mint_service, secure.trust.ca_pem
                )),
            ));
        }
        steps
    }
}

/// A step's text, built here rather than templated: wrapped so nothing in it is read as
/// template syntax.
fn raw(text: String) -> String {
    format!("{{% raw %}}{text}{{% endraw %}}")
}

/// Where a target writes the services' credentials, and where the services persist what
/// they started with, as the local-credentials step names them.
struct CredentialPlaces {
    /// The files rendering writes each credential into, as markdown.
    files: &'static str,
    /// Where the services keep their data.
    data: &'static str,
}

/// The configure steps every target shares: supplying the hosted resources' secrets, and the
/// services' own credentials. With the trestle CLI both end by rendering the environment
/// again; [standalone](Instructions::Standalone), a step names a render only for a file
/// nothing else writes (one of `secret_files`, which hold a hosted secret).
fn credential_steps(
    plan: &Plan,
    places: &CredentialPlaces,
    secret_files: &[String],
) -> Vec<DeployStepSpec> {
    let standalone = plan.instructions == Instructions::Standalone;
    let mut steps = Vec::new();
    let secrets: BTreeSet<String> = plan
        .hosted
        .values()
        .flat_map(|r| r.connection.secret_refs())
        .collect();
    if !secrets.is_empty() {
        let list = secrets
            .iter()
            .map(|s| format!("`{s}`"))
            .collect::<Vec<_>>()
            .join(", ");
        let set = format!(
            "The hosted resources read {list}. Set them in `{SECRETS_ENV_PATH}` beside \
             `env.toml` (git-ignored; the scripts above save what they create there) or export \
             them"
        );
        // Without resolved secrets the plan can't tell which files would hold them, so it
        // keeps the render either way.
        let text = if standalone && plan.secrets_resolved && secret_files.is_empty() {
            format!(
                "{set}. Every step's script reads them from there when it runs, and no other \
                 file holds them, so nothing needs rendering again."
            )
        } else if standalone && plan.secrets_resolved {
            let files = secret_files
                .iter()
                .map(|f| format!("`{f}`"))
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "{set}. The stack also reads them from {files}, which only rendering writes: \
                 once they are set, render the environment again with the trestle CLI:\n\n\
                 ```bash\ntrestle env render .\n```"
            )
        } else {
            format!(
                "{set}, then render again so the stack picks them up:\n\n\
                 ```bash\ntrestle env render .\n```"
            )
        };
        steps.push(DeployStepSpec::new(
            "secrets",
            DeployPhase::Configure,
            "Supply the hosted resources' secrets",
            raw(text),
        ));
    }

    let credentials: Vec<&LocalCredential> = LOCAL_CREDENTIALS
        .iter()
        .filter(|c| plan.graph.nodes.iter().any(|m| m.id().as_str() == c.module))
        .collect();
    if !credentials.is_empty() {
        let mut table = String::from("| Credential | Name in `secrets.env` |\n| --- | --- |\n");
        let mut lines = String::new();
        for c in &credentials {
            let _ = writeln!(table, "| {} | `{}` |", c.description, c.env_var());
            // Hex of the longest length every service accepts, capped at 64 characters.
            let _ = writeln!(
                lines,
                "{}=$(openssl rand -hex {})",
                c.env_var(),
                c.max_len.min(64) / 2
            );
        }
        // Inline credentials are committed with the rest (see `LocalSecrets`).
        let ignored = if plan.local_secrets == LocalSecrets::Inline {
            ""
        } else {
            ", all git-ignored"
        };
        let keep = format!(
            "Do this before the first start. Services keep the credentials they first started \
             with in their persisted data ({data}), so a later change also needs that data \
             removed, or the credential changed inside the service.",
            data = places.data,
        );
        let text = if standalone {
            let list: String = credentials
                .iter()
                .map(|c| format!("- {}\n", c.description))
                .collect();
            format!(
                "The services the stack runs use these credentials, fixed development values \
                 that are the same in every environment:\n\n{list}\n\
                 To use your own, change a value in every file that holds it ({files}{ignored}); \
                 `grep -rlF '<current value>' .` lists them.\n\n{keep}",
                files = places.files,
            )
        } else {
            format!(
                "The services the stack runs use these credentials. Unless \
                 `{SECRETS_ENV_PATH}` sets them, they are fixed development values, the \
                 same in every environment.\n\n{table}\n\
                 To replace them with random ones, add them to `{SECRETS_ENV_PATH}` and \
                 render again. Rendering writes each value into every file that uses it \
                 ({files}{ignored}):\n\n\
                 ```bash\ncat >> {SECRETS_ENV_PATH} <<EOF\n{lines}EOF\ntrestle env render .\n```\n\n\
                 {keep}",
                files = places.files,
            )
        };
        steps.push(DeployStepSpec::new(
            "local-credentials",
            DeployPhase::Configure,
            "Set the services' own credentials",
            raw(text),
        ));
    }

    steps
}

/// The built-in **Kubernetes** target: one umbrella Helm chart per environment under
/// `kubernetes/`, with a values fragment per module, trestle's `workload` chart for modules no
/// upstream chart runs, and the Envoy bootstrap and config files as ConfigMaps (see
/// [`render::kubernetes`](crate::render::kubernetes)).
///
/// kind and a real cluster are the same target: the plan doesn't change between them, only the
/// kube context it is installed on.
#[derive(Clone, Copy, Debug, Default)]
pub struct Kubernetes;

impl DeployTarget for Kubernetes {
    fn id(&self) -> TargetId {
        TargetId::kubernetes()
    }
    fn display_name(&self) -> &str {
        "Kubernetes (Helm)"
    }
    fn materialize(&self, plan: &Plan) -> Result<MaterializedOutput, RenderError> {
        crate::render::kubernetes::materialize(plan)
    }
    fn deploy_steps(&self, plan: &Plan) -> Vec<DeployStepSpec> {
        use crate::render::kubernetes::{CHART_DIR, LAUNCH_ENV_PATH, LAUNCH_SECRET, dns_label};
        let ns = dns_label(&plan.project_name);
        let mut steps = credential_steps(
            plan,
            &CredentialPlaces {
                files: "`kubernetes/launch.env`",
                data: "the release's PersistentVolumeClaims",
            },
            &[],
        );

        let declared = plan.declared_secrets();
        let passed = if declared.is_empty() {
            String::new()
        } else {
            let list = declared
                .iter()
                .map(|s| {
                    let note = match (s.required, s.minted) {
                        (_, true) => " (any random value, kept: `openssl rand -base64 32`)",
                        (true, false) => " (required)",
                        (false, false) => "",
                    };
                    format!("- `{}`{note}", s.name)
                })
                .collect::<Vec<_>>()
                .join("\n");
            format!(
                "\n\nThe services also read these from whoever starts them. Append the ones you \
                 set to `{LAUNCH_ENV_PATH}` first, as `NAME=value` lines:\n\n{list}"
            )
        };
        steps.push(DeployStepSpec::new(
            "launch-secret",
            DeployPhase::Configure,
            "Create the release's namespace and its credentials",
            raw(format!(
                "The chart reads every credential from the Secret `{LAUNCH_SECRET}`, never from \
                 its values. Create the namespace, and the Secret from `{LAUNCH_ENV_PATH}` \
                 (git-ignored), on the kube context you deploy to:\n\n\
                 ```bash\nkubectl create namespace {ns}\n\
                 kubectl -n {ns} create secret generic {LAUNCH_SECRET} \\\n  \
                 --from-env-file={LAUNCH_ENV_PATH}\n```{passed}"
            )),
        ));

        steps.push(DeployStepSpec::new(
            "up",
            DeployPhase::Start,
            "Install the chart",
            raw(format!(
                "Fetch the upstream charts, then install the release and wait until every \
                 service is ready and every one-shot job has run:\n\n\
                 ```bash\nhelm dependency build {CHART_DIR}\n\
                 helm upgrade --install {ns} {CHART_DIR} -n {ns} --wait --wait-for-jobs \
                 --timeout 10m\n```\n\n\
                 `trestle up --kube-context <context>` does this, and the step before, for you."
            )),
        ));

        let gateway = plan
            .services
            .iter()
            .flat_map(|(m, specs)| specs.iter().map(move |s| (m, s)))
            .find(|(_, s)| s.role == crate::Role::gateway());
        if let Some((module, spec)) = gateway {
            let ports = plan.bindings[module]
                .published_ports
                .iter()
                .map(|p| format!("{}:{}", p.host, p.container))
                .collect::<Vec<_>>()
                .join(" ");
            if !ports.is_empty() {
                let reach = match plan.gateway_url() {
                    Some(url) => format!(" The gateway then serves the stack at <{url}>."),
                    None => String::new(),
                };
                steps.push(DeployStepSpec::new(
                    "reach",
                    DeployPhase::Verify,
                    "Reach the gateway from the host",
                    raw(format!(
                        "Inside the cluster, every service is reached at its Service name in \
                         the release's namespace. From the host, forward the gateway's \
                         listeners:\n\n\
                         ```bash\nkubectl -n {ns} port-forward svc/{} {ports}\n```\n\n\
                         {reach} [LAYOUT.md](LAYOUT.md) lists every route and address.",
                        spec.name
                    )),
                ));
            }
            if let Some(secure) = &plan.gateway.secure {
                steps.push(DeployStepSpec::new(
                    "trust",
                    DeployPhase::Verify,
                    "Trust the gateway's local certificate authority",
                    raw(format!(
                        "The gateway serves HTTPS with a certificate from a CA minted for this \
                         environment. Copy it out, then add it to your browser or pass it to \
                         `curl --cacert`:\n\n\
                         ```bash\nkubectl -n {ns} exec deploy/{} -- cat {} > ca.pem\n```",
                        spec.name, secure.trust.ca_pem
                    )),
                ));
            }
        }
        steps
    }
}

/// Every built-in deploy target, in display order.
pub fn builtin_targets() -> Vec<Arc<dyn DeployTarget>> {
    vec![Arc::new(Compose), Arc::new(Kubernetes)]
}

/// The built-in deploy target with id `id`, if there is one.
pub fn builtin(id: &TargetId) -> Option<Arc<dyn DeployTarget>> {
    builtin_targets().into_iter().find(|t| &t.id() == id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compose_is_the_default_builtin_target() {
        assert_eq!(TargetId::default(), TargetId::compose());
        let compose = builtin(&TargetId::default()).expect("compose is built in");
        assert_eq!(compose.display_name(), "Docker Compose");
        assert!(builtin(&TargetId::from("helm")).is_none());
    }

    #[test]
    fn target_id_serializes_as_a_bare_string() {
        #[derive(Serialize, Deserialize)]
        struct Wrap {
            target: TargetId,
        }
        let toml = toml::to_string(&Wrap {
            target: TargetId::compose(),
        })
        .unwrap();
        assert_eq!(toml.trim(), r#"target = "compose""#);
        let back: Wrap = toml::from_str(&toml).unwrap();
        assert_eq!(back.target, TargetId::compose());
    }
}
