//! Where an environment's models come from: its **Models** choice.
//!
//! The agents in an environment get models from MLflow's AI Gateway. In an environment without
//! MLflow, Omnigent's host calls the upstream itself. Either way the upstream is one of:
//!
//! - **provider keys** (`ANTHROPIC_API_KEY`, …, as variables or in the process environment),
//!   trestle's default;
//! - a **Databricks profile** of the CLI: the literal variables
//!   [`PROFILE_VAR`] and
//!   [`HOST_VAR`]. No token is stored: with the `token-endpoint`
//!   feature, the host serves the profile's tokens to the instance's containers;
//! - the **Neon AI Gateway** of the environment's branch: the knob alone. Its base URL and
//!   token come from the instance's branch binding at start, so nothing is stored here, and it
//!   is offered only for an environment on a branch.
//!
//! The choice is those variables plus one knob, `upstream`, on `mlflow` when the draft runs it,
//! else on `omnigent`. A knob is part of a revision, and a start runs the head. So when the head
//! doesn't have the knob yet, choosing commits the draft, if the draft is the head apart from
//! that knob. A draft with other changes is left for the user to commit.
//!
//! The store-only part ([`info`], [`set`], [`neon_seeded_models`]) takes a [`Store`], for a
//! front end that holds one without a [`Host`]. The `Host` methods add what needs the rest of
//! the host: the branch an instance is bound to, the branch's gateway
//! ([`Host::models_neon_gateway`]), the availability of each upstream ([`Host::check_models`]),
//! and how an agent reaches a running instance's gateway ([`Host::connect_agent`]).

use std::collections::BTreeMap;

use olai_stack_state::{Draft, EnvironmentId, InstanceId, Store, VarScope, VarSet, VarValue};
use olai_stack_topology::manifest::EnvManifest;
use olai_stack_topology::{Catalog, ModuleId, baseline_catalog};
use serde::{Deserialize, Serialize};

use crate::Host;
use crate::databricks::{self, HOST_VAR, PROFILE_VAR};
use crate::neon::gateway::{ModelsApi, NeonGateway, ProjectInfo};
use crate::neon::{self, BranchChoice, NeonTarget};
use crate::run::RunError;

#[cfg(test)]
mod tests;

/// The module whose `upstream` knob the choice sets when the draft runs it.
pub const MLFLOW: &str = "mlflow";
/// The module whose `upstream` knob the choice sets when the draft runs it and not MLflow.
pub const OMNIGENT: &str = "omnigent";
/// The knob.
pub const UPSTREAM_KNOB: &str = "upstream";
/// MLflow's knob listing the `provider:model` pairs its AI Gateway serves.
pub const MLFLOW_MODELS_KNOB: &str = "ai_gateway_models";
/// The models MLflow asks the Neon AI Gateway for when `ai_gateway_models` isn't set
/// (olai-stack-topology's `MLFLOW_AI_GATEWAY_MODELS_NEON`), by model id.
pub const NEON_SEEDED_MODELS: [&str; 3] =
    ["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5"];
/// The provider keys the `keys` upstream reads.
pub const PROVIDER_KEYS: [&str; 3] = ["ANTHROPIC_API_KEY", "OPENAI_API_KEY", "GEMINI_API_KEY"];

/// The client environment trestle renders into an instance's tree for callers on the host.
const CLIENT_HOST_ENV: &str = "client/host.env";
/// The variable in it naming MLflow's AI Gateway.
const MLFLOW_AI_GATEWAY_URL_VAR: &str = "MLFLOW_AI_GATEWAY_URL";

/// Why a Models call failed.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The state store failed (the environment isn't there, say).
    #[error(transparent)]
    State(#[from] olai_stack_state::Error),
    /// A choice the environment can't take, or a draft that doesn't plan.
    #[error("{0}")]
    Invalid(String),
}

type Result<T, E = Error> = std::result::Result<T, E>;

/// An environment's Models choice.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ModelsChoice {
    /// The providers' own keys.
    Keys,
    /// A profile of the Databricks CLI, and its workspace.
    DatabricksProfile { profile: String, host: String },
    /// The Neon AI Gateway of the environment's branch.
    NeonAiGateway,
}

impl ModelsChoice {
    /// The `upstream` knob's value for it: `keys`, `databricks` or `neon`.
    pub fn upstream(&self) -> &'static str {
        match self {
            ModelsChoice::Keys => "keys",
            ModelsChoice::DatabricksProfile { .. } => "databricks",
            ModelsChoice::NeonAiGateway => "neon",
        }
    }

    /// The commit message a choice that commits gets.
    fn message(&self) -> String {
        match self {
            ModelsChoice::DatabricksProfile { profile, .. } => {
                format!("Models: Databricks profile {profile}")
            }
            ModelsChoice::NeonAiGateway => "Models: Neon AI Gateway".to_owned(),
            ModelsChoice::Keys => "Models: provider keys".to_owned(),
        }
    }
}

/// An `upstream` knob, as a revision sets it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct UpstreamKnob {
    pub module: String,
    pub value: String,
}

/// An environment's Models, as a front end shows them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct ModelsInfo {
    /// What its variables and knobs say: a profile when it names one, else keys.
    pub choice: ModelsChoice,
    /// Whether the user chose: it names a profile, or its head sets the knob.
    pub chosen: bool,
    /// Whether its draft runs something that takes models (MLflow or Omnigent).
    pub wants_models: bool,
    /// The knob the choice sets (on the draft's module), as the head revision has it;
    /// `None` when the draft runs neither module, or there is no head.
    pub applied: Option<UpstreamKnob>,
}

/// What [`set`] did.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct ModelsApplied {
    /// The number of the revision it committed, if the knob changed and the draft was
    /// otherwise the head.
    pub committed: Option<u32>,
    /// The draft has the knob, but other changes too: commit it before the next start picks
    /// the choice up (its variables apply at once).
    pub needs_commit: bool,
}

/// How an agent on the laptop (Claude Code, Codex) reaches a running instance's MLflow AI
/// Gateway. It holds no credential: the gateway's route drops whatever a client sends, and
/// calls the upstream with the environment's own.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct AgentConnect {
    /// The plan's `MLFLOW_AI_GATEWAY_URL`, from the host: `http://localhost:<port>/ai-gateway`.
    pub gateway_url: String,
    /// The gateway's endpoints, by the model id clients ask for (`claude-opus-5-5`).
    pub models: Vec<String>,
    /// Its upstream: `keys`, `databricks` or `neon`.
    pub upstream: String,
    /// The Databricks profile its calls run as, under `databricks`.
    pub profile: Option<String>,
    /// The Neon branch whose gateway it calls, under `neon`.
    pub branch: Option<String>,
}

/// Whether a choice's upstream can serve models now ([`Host::check_models`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum UpstreamCheck {
    /// Which of the [`PROVIDER_KEYS`] something sets for the environment (a variable, or the
    /// process environment), and which nothing does.
    Keys {
        set: Vec<String>,
        missing: Vec<String>,
    },
    /// Whether the Databricks CLI has the profile and mints a token for it: `problem` says
    /// why not, and what to do.
    Databricks {
        profile: String,
        problem: Option<String>,
    },
    /// The branch's gateway: its problem, or the models it serves.
    Neon(NeonGateway),
}

impl UpstreamCheck {
    /// What keeps the upstream from serving, if anything.
    pub fn problem(&self) -> Option<String> {
        match self {
            UpstreamCheck::Keys { set, .. } if set.is_empty() => Some(format!(
                "no provider key is set: set one of {} (a variable, or the environment)",
                PROVIDER_KEYS.join(", ")
            )),
            UpstreamCheck::Keys { .. } => None,
            UpstreamCheck::Databricks { problem, .. } => problem.clone(),
            UpstreamCheck::Neon(gateway) => gateway.problem.as_ref().map(|p| p.describe()),
        }
    }
}

fn literal(vars: &VarSet, name: &str) -> Option<String> {
    match vars.get(name) {
        Some(VarValue::Literal(v)) if !v.trim().is_empty() => Some(v.trim().to_owned()),
        _ => None,
    }
}

/// The module of `manifest`'s selection whose knob the choice sets: `mlflow`, else
/// `omnigent`, else none.
pub fn target_module(manifest: &EnvManifest) -> Option<&'static str> {
    let runs = |m: &str| manifest.selection.modules.iter().any(|id| id.0 == m);
    if runs(MLFLOW) {
        Some(MLFLOW)
    } else if runs(OMNIGENT) {
        Some(OMNIGENT)
    } else {
        None
    }
}

fn knob(manifest: &EnvManifest, module: &str) -> Option<String> {
    knob_named(manifest, module, UPSTREAM_KNOB)
}

fn knob_named(manifest: &EnvManifest, module: &str, key: &str) -> Option<String> {
    manifest
        .selection
        .knob_overrides
        .get(&ModuleId(module.to_owned()))
        .and_then(|k| k.get(key))
        .cloned()
}

fn set_knob(manifest: &mut EnvManifest, module: &str, value: &str) {
    manifest
        .selection
        .knob_overrides
        .entry(ModuleId(module.to_owned()))
        .or_default()
        .insert(UPSTREAM_KNOB.to_owned(), value.to_owned());
}

/// The model ids of an `ai_gateway_models` value (`provider:model,…`).
pub fn model_ids(models: &str) -> Vec<String> {
    models
        .split(',')
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(|m| m.split_once(':').map_or(m, |(_, id)| id).to_owned())
        .collect()
}

/// The catalog a draft plans with: the baseline, plus the draft's own module manifests.
fn draft_catalog(modules: &BTreeMap<String, String>) -> Result<Catalog> {
    let mut catalog = baseline_catalog();
    for (path, text) in modules {
        let custom = Catalog::from_manifests([text.as_str()])
            .map_err(|e| Error::Invalid(format!("module manifest `{path}`: {e}")))?;
        catalog = catalog.merge(custom);
    }
    Ok(catalog)
}

/// That `draft` plans, from the release it holds.
fn validate(draft: &Draft) -> Result<()> {
    let ctx = draft.plan_ctx()?;
    draft_catalog(&draft.modules)?
        .plan(&draft.manifest.selection, &ctx)
        .map(drop)
        .map_err(|e| Error::Invalid(e.to_string()))
}

/// The environment's profile: its literal `PROFILE_VAR` and `HOST_VAR`, else the workspace's.
fn profile_of(
    store: &Store,
    env: &olai_stack_state::Environment,
) -> Result<Option<(String, String)>> {
    let workspace = store.workspace_by_id(&env.workspace)?;
    let var = |name: &str| literal(&env.vars, name).or_else(|| literal(&workspace.vars, name));
    Ok(var(PROFILE_VAR).zip(var(HOST_VAR)))
}

/// Environment `env_id`'s Models.
pub fn info(store: &Store, env_id: &str) -> Result<ModelsInfo> {
    let env_id = EnvironmentId(env_id.to_owned());
    let env = store.environment(&env_id)?;
    let profile = profile_of(store, &env)?;
    let module = target_module(&env.draft.manifest);
    let head = match env.head {
        Some(n) => Some(store.revision(&env_id, n)?),
        None => None,
    };
    let applied = module.zip(head.as_ref()).and_then(|(m, head)| {
        knob(head.manifest(), m).map(|value| UpstreamKnob {
            module: m.to_owned(),
            value,
        })
    });
    let neon = module
        .and_then(|m| knob(&env.draft.manifest, m))
        .is_some_and(|v| v == ModelsChoice::NeonAiGateway.upstream());
    let choice = match profile {
        Some((profile, host)) => ModelsChoice::DatabricksProfile { profile, host },
        None if neon => ModelsChoice::NeonAiGateway,
        None => ModelsChoice::Keys,
    };
    Ok(ModelsInfo {
        chosen: !matches!(choice, ModelsChoice::Keys) || applied.is_some(),
        choice,
        wants_models: module.is_some(),
        applied,
    })
}

/// The model ids environment `env_id` asks the Neon AI Gateway for: its MLflow's
/// `ai_gateway_models`, else Omnigent's `model` and `fast_model` when it runs Omnigent without
/// MLflow, else [`NEON_SEEDED_MODELS`].
pub fn neon_seeded_models(store: &Store, env_id: &str) -> Result<Vec<String>> {
    let env = store.environment(&EnvironmentId(env_id.to_owned()))?;
    let manifest = &env.draft.manifest;
    let set = match target_module(manifest) {
        Some(MLFLOW) => knob_named(manifest, MLFLOW, MLFLOW_MODELS_KNOB)
            .map(|m| model_ids(&m))
            .unwrap_or_default(),
        Some(OMNIGENT) => ["model", "fast_model"]
            .iter()
            .filter_map(|k| knob_named(manifest, OMNIGENT, k))
            .collect(),
        _ => Vec::new(),
    };
    Ok(if set.is_empty() {
        NEON_SEEDED_MODELS.iter().map(|m| (*m).to_owned()).collect()
    } else {
        set
    })
}

/// Choose environment `env_id`'s Models: write its variables (a profile's two literals, or
/// none) and the `upstream` knob into its draft, and commit the draft when that knob is all it
/// changes from the head.
///
/// The Neon AI Gateway needs `on_branch`: the environment has a Neon branch (a target, or an
/// instance bound to one), whose binding supplies the gateway at start. It is refused, too,
/// when nothing in the draft takes models.
pub fn set(
    store: &Store,
    env_id: &str,
    choice: &ModelsChoice,
    on_branch: bool,
) -> Result<ModelsApplied> {
    let env_id = EnvironmentId(env_id.to_owned());
    if let ModelsChoice::NeonAiGateway = choice {
        if !on_branch {
            return Err(Error::Invalid(
                "the Neon AI Gateway is its branch's: pick a Neon branch for the environment \
                 first"
                    .into(),
            ));
        }
        if target_module(&store.environment(&env_id)?.draft.manifest).is_none() {
            return Err(Error::Invalid(
                "nothing in the environment takes models: add MLflow or Omnigent first".into(),
            ));
        }
    }
    store.modify_vars(&VarScope::Environment(env_id.clone()), |vars| {
        match choice {
            ModelsChoice::DatabricksProfile { profile, host } => {
                vars.set(PROFILE_VAR, VarValue::Literal(profile.trim().to_owned()));
                vars.set(
                    HOST_VAR,
                    VarValue::Literal(databricks::normalize_host(host)),
                );
            }
            _ => {
                // Only the literals a profile choice wrote: a secret set by hand stays.
                for name in [PROFILE_VAR, HOST_VAR] {
                    if matches!(vars.get(name), Some(VarValue::Literal(_))) {
                        vars.remove(name);
                    }
                }
            }
        }
        Ok::<_, Error>(())
    })?;
    let env = store.environment(&env_id)?;
    let unchanged = ModelsApplied {
        committed: None,
        needs_commit: false,
    };
    let Some(module) = target_module(&env.draft.manifest) else {
        return Ok(unchanged);
    };
    let value = choice.upstream();
    let mut draft = env.draft.clone();
    set_knob(&mut draft.manifest, module, value);
    if draft != env.draft {
        // One knob, set on whatever the draft is now: an edit made elsewhere meanwhile is
        // kept, so this needs no version check.
        store.modify_draft(&env_id, |d| {
            set_knob(&mut d.manifest, module, value);
            Ok::<_, Error>(())
        })?;
    }
    let Some(head) = env.head else {
        // Nothing to start yet: the first commit carries it.
        return Ok(unchanged);
    };
    let head = store.revision(&env_id, head)?;
    if knob(head.manifest(), module).as_deref() == Some(value) {
        return Ok(unchanged);
    }
    let mut wanted = head.manifest().clone();
    set_knob(&mut wanted, module, value);
    let clean =
        wanted == draft.manifest && head.modules() == &draft.modules && head.vars() == &draft.vars;
    if !clean {
        return Ok(ModelsApplied {
            committed: None,
            needs_commit: true,
        });
    }
    validate(&draft)?;
    let revision = store.commit_draft_with(&env_id, Some(&choice.message()))?;
    Ok(ModelsApplied {
        committed: Some(revision.number()),
        needs_commit: false,
    })
}

/// `name`'s value in a dotenv file's `text`.
fn dotenv_value(text: &str, name: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let (key, value) = line.trim().split_once('=')?;
        (key.trim() == name).then(|| value.trim().trim_matches('"').to_owned())
    })
}

/// The Models choice (see the [module docs](self)).
impl Host {
    /// Environment `env_id`'s Models ([`info`]).
    pub fn models(&self, env_id: &str) -> Result<ModelsInfo> {
        info(&self.store, env_id)
    }

    /// The model ids environment `env_id` asks the Neon AI Gateway for
    /// ([`neon_seeded_models`]).
    pub fn neon_seeded_models(&self, env_id: &str) -> Result<Vec<String>> {
        neon_seeded_models(&self.store, env_id)
    }

    /// Choose environment `env_id`'s Models ([`set`]). It is on a Neon branch when the front
    /// end has a `target` for it, or an instance of it is bound to one.
    pub fn set_models(
        &self,
        env_id: &str,
        choice: &ModelsChoice,
        target: Option<&NeonTarget>,
    ) -> Result<ModelsApplied> {
        let on_branch = target.is_some() || self.bound_branch_of(env_id)?.is_some();
        set(&self.store, env_id, choice, on_branch)
    }

    /// The branch an instance of the environment is bound to (its head's first).
    fn bound_branch_of(
        &self,
        env_id: &str,
    ) -> Result<Option<olai_stack_runtime::neon::NeonBinding>> {
        let env = self.store.environment(&EnvironmentId(env_id.to_owned()))?;
        let mut instances = self.store.instances_of(&env.id)?;
        instances.sort_by_key(|i| Some(i.revision) != env.head);
        Ok(instances.iter().find_map(neon::binding_of))
    }

    /// The Neon AI Gateway of environment `env_id`'s branch, as a Models choice shows it: the
    /// branch an instance is bound to, else `target`'s. A branch still to be made reads as the
    /// one it would be made from: the workspace's parent, else the project's default branch.
    /// Then the project's plan and region (a courtesy: without them the gateway still says),
    /// and the models it serves, listed through `models` with a credential revoked again at
    /// once ([`NeonEnvironments::gateway`](neon::NeonEnvironments::gateway)).
    pub async fn models_neon_gateway(
        &self,
        env_id: &str,
        target: Option<&NeonTarget>,
        models: &dyn ModelsApi,
    ) -> Result<NeonGateway, RunError> {
        let neon = self.neon().ok_or_else(|| RunError::Neon {
            message: "the Neon CLI isn't available (see the doctor)".into(),
        })?;
        let workspace = self.workspace_of(env_id)?;
        let (project, branch) = match self.bound_branch_of(env_id)? {
            Some(binding) => (Some(binding.project_id), binding.branch),
            None => {
                let target = target.ok_or_else(|| RunError::Neon {
                    message: "the environment has no Neon branch: pick one first".into(),
                })?;
                let branch = match &target.branch {
                    BranchChoice::Existing { branch } => branch.clone(),
                    BranchChoice::New { .. } => {
                        let branches = neon.branches(&workspace, target.project.as_deref()).await?;
                        branches
                            .parent
                            .filter(|_| target.project.is_none())
                            .or_else(|| {
                                branches
                                    .branches
                                    .iter()
                                    .find(|b| b.default)
                                    .map(|b| b.id.clone())
                            })
                            .ok_or_else(|| RunError::Neon {
                                message: "the project has no default branch".into(),
                            })?
                    }
                };
                (target.project.clone(), branch)
            }
        };
        let project_id = match &project {
            Some(p) => p.clone(),
            None => neon.project(&workspace)?.0,
        };
        let info = neon::project_info(self.system.as_ref(), &project_id).unwrap_or_else(|e| {
            tracing::warn!("the Neon project's plan and region: {e}");
            ProjectInfo::default()
        });
        let seeded = self.neon_seeded_models(env_id)?;
        Ok(neon
            .gateway(
                &workspace,
                project.as_deref(),
                &branch,
                &info,
                models,
                &format!("trestle-models-{env_id}"),
                &seeded,
            )
            .await?)
    }

    /// Whether `choice`'s upstream can serve environment `env_id` now: the provider keys
    /// something sets, the Databricks profile minting a token, or the branch's gateway
    /// ([`models_neon_gateway`](Self::models_neon_gateway)). The CLI and the Databricks calls
    /// run tools, so call it off an async runtime's worker threads.
    pub async fn check_models(
        &self,
        env_id: &str,
        choice: &ModelsChoice,
        target: Option<&NeonTarget>,
        models: &dyn ModelsApi,
    ) -> Result<UpstreamCheck, RunError> {
        Ok(match choice {
            ModelsChoice::Keys => {
                let (set, missing) = PROVIDER_KEYS.iter().map(|k| (*k).to_owned()).try_fold(
                    (Vec::new(), Vec::new()),
                    |(mut set, mut missing), key| {
                        if self.is_set(env_id, &key)? {
                            set.push(key);
                        } else {
                            missing.push(key);
                        }
                        Ok::<_, RunError>((set, missing))
                    },
                )?;
                UpstreamCheck::Keys { set, missing }
            }
            ModelsChoice::DatabricksProfile { profile, .. } => {
                let known = databricks::list_profiles(self.system.as_ref())?
                    .iter()
                    .any(|p| &p.name == profile);
                let problem = if !known {
                    Some(format!(
                        "the Databricks CLI has no profile `{profile}`: {}",
                        databricks::login_hint(profile)
                    ))
                } else {
                    databricks::token(self.system.as_ref(), profile)
                        .err()
                        .map(|e| format!("{e}: {}", databricks::login_hint(profile)))
                };
                UpstreamCheck::Databricks {
                    profile: profile.clone(),
                    problem,
                }
            }
            ModelsChoice::NeonAiGateway => {
                UpstreamCheck::Neon(self.models_neon_gateway(env_id, target, models).await?)
            }
        })
    }

    /// How an agent on the laptop reaches instance `instance_id`'s MLflow AI Gateway, once its
    /// tree is rendered (`None` without MLflow).
    pub fn connect_agent(&self, instance_id: &str) -> Result<Option<AgentConnect>, RunError> {
        let instance = self.store.instance(&InstanceId(instance_id.to_owned()))?;
        let file = self.instances().dir(&instance.id).join(CLIENT_HOST_ENV);
        let Some(gateway_url) = std::fs::read_to_string(file)
            .ok()
            .and_then(|text| dotenv_value(&text, MLFLOW_AI_GATEWAY_URL_VAR))
            .filter(|url| !url.is_empty())
        else {
            return Ok(None);
        };
        let (plan, _) = self.revision_plan(&instance.environment.0, instance.revision)?;
        let Some(mlflow) = plan.bindings.get(&ModuleId(MLFLOW.to_owned())) else {
            return Ok(None);
        };
        let upstream = mlflow
            .knobs
            .get(UPSTREAM_KNOB)
            .unwrap_or(ModelsChoice::Keys.upstream())
            .to_owned();
        // The seed names each endpoint after the model id, without Databricks' prefix.
        let models = model_ids(mlflow.knobs.get(MLFLOW_MODELS_KNOB).unwrap_or(""))
            .into_iter()
            .map(|id| {
                id.strip_prefix("databricks-")
                    .map(str::to_owned)
                    .unwrap_or(id)
            })
            .collect();
        let env = self.store.environment(&instance.environment)?;
        let workspace = self.store.workspace_by_id(&env.workspace)?;
        let profile =
            literal(&env.vars, PROFILE_VAR).or_else(|| literal(&workspace.vars, PROFILE_VAR));
        Ok(Some(AgentConnect {
            gateway_url: gateway_url.trim_end_matches('/').to_owned(),
            models,
            profile: (upstream == "databricks").then_some(profile).flatten(),
            branch: (upstream == "neon")
                .then(|| neon::binding_of(&instance).map(|b| b.branch_name))
                .flatten(),
            upstream,
        }))
    }
}

impl From<Error> for RunError {
    fn from(e: Error) -> Self {
        match e {
            Error::State(e) => e.into(),
            Error::Invalid(message) => RunError::Other { message },
        }
    }
}
