//! Neon as where an environment runs: an instance bound to a branch of a Neon project. The
//! revision's function-hosted modules (`neon-function`) then run on the branch, and its local
//! services may use the branch's Postgres, object storage and AI Gateway. The binding is the
//! instance's `neon` source, which olai-stack-runtime's [`NeonBranchSource`] resolves at
//! start. `trestle up --neon-branch` and a desktop app bind through the same [`Host`]
//! ([`Host::start`] with [`StartOptions::bind`](crate::run::StartOptions::bind)), so either
//! sees what the other bound. The branch operations a front end calls are the `neon_*` ones
//! on [`Host`].
//!
//! Each environment has its own target ([`NeonTarget`]): a branch, and optionally a project of
//! its own, so a dev and a prod environment can run side by side on different branches or
//! projects. Without one, the project is the workspace's (`trestle ws set-neon <ws> --project
//! <id>`), else the one the front end's [`ProjectDefaults`] name (an environment variable,
//! then a fallback). Branches and functions come from the Neon CLI through
//! olai-stack-runtime's [`NeonControl`], signed in as the CLI is.
//!
//! - [`gateway`]: what a branch's AI Gateway can serve, for a Models choice.
//!
//! [`NeonBranchSource`]: olai_stack_runtime::neon::NeonBranchSource

use std::sync::Arc;
use std::time::Duration;

use olai_stack_runtime::neon::{
    CredentialRef, NEON_SOURCE, NeonBinding, NeonControl, NeonError, StorageCredentialRef, bind,
    bind_ai_gateway, create_owned_branch, delete_owned_branch, expires_in, find_branch,
    reset_owned_branch, unbind,
};
use olai_stack_state::{
    Environment, Instance, SecretRef, SourceBinding, Store, Workspace, WorkspaceId,
};
use olai_stack_topology::NeonRequirements;
use serde::{Deserialize, Serialize};

use crate::Host;
use crate::services::ServiceRoot;
use crate::toolchain::System;

pub mod gateway;

use gateway::{GatewayProblem, ModelsApi, NeonGateway, ProjectInfo};

/// The keys `trestle ws set-neon` stores the project and the parent branch under.
const PROJECT_KEY: &str = "project_id";
const PARENT_KEY: &str = "parent";

/// How long a branch made for an instance lives unless asked otherwise: the CLI's
/// default (`trestle up --neon-branch new --ttl`).
pub const DEFAULT_TTL: Duration = Duration::from_secs(7 * 24 * 3600);

pub(crate) use crate::error::{Error, Result};

/// Where a workspace without a project of its own takes one from: what the front end
/// configures. Both empty (the default) means such a workspace has no project.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProjectDefaults {
    /// An environment variable naming the project, read once when the host is built.
    pub env_var: Option<String>,
    /// The project when the variable is unset.
    pub fallback: Option<String>,
}

/// Where the project id came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub enum ProjectSource {
    /// `trestle ws set-neon`.
    Workspace,
    /// [`ProjectDefaults::env_var`].
    Env,
    /// [`ProjectDefaults::fallback`].
    Default,
    /// The environment's own target.
    Environment,
}

/// A branch of the project, as a front end lists it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct NeonBranch {
    pub id: String,
    pub name: String,
    /// The project's default branch (production).
    pub default: bool,
    /// Created by trestle (an app or the CLI): only such a branch is reset or deleted.
    pub owned: bool,
    /// When it expires (RFC 3339), if it does.
    pub expires_at: Option<String>,
}

impl NeonBranch {
    fn of(b: olai_stack_runtime::neon::Branch) -> Self {
        NeonBranch {
            owned: b.is_owned(),
            id: b.id,
            name: b.name,
            default: b.default,
            expires_at: b.expires_at,
        }
    }
}

/// The workspace's Neon project and its branches.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct NeonBranches {
    pub project_id: String,
    pub source: ProjectSource,
    /// The branch a new one is made from (`trestle ws set-neon --parent`), else the
    /// project's default.
    pub parent: Option<String>,
    pub branches: Vec<NeonBranch>,
}

/// Which branch an instance runs on, as an environment's target stores it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum BranchChoice {
    /// An existing branch, by name or id.
    Existing { branch: String },
    /// A branch made for the instance from the workspace's parent, owned by trestle,
    /// expiring after `ttl_hours` (else [`DEFAULT_TTL`]).
    New { ttl_hours: Option<u32> },
}

/// Where an environment runs on Neon: a branch of a project (the workspace's when
/// `project` is `None`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct NeonTarget {
    pub project: Option<String>,
    pub branch: BranchChoice,
}

/// The branch to bind, as the binding takes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Branch<'a> {
    /// An existing branch, by name or id.
    Existing(&'a str),
    /// A branch made for the instance, owned by trestle, expiring after the duration.
    New(Duration),
}

impl<'a> From<&'a BranchChoice> for Branch<'a> {
    fn from(choice: &'a BranchChoice) -> Self {
        match choice {
            BranchChoice::Existing { branch } => Branch::Existing(branch),
            BranchChoice::New { ttl_hours } => Branch::New(ttl_of(*ttl_hours)),
        }
    }
}

fn ttl_of(hours: Option<u32>) -> Duration {
    hours.map_or(DEFAULT_TTL, |h| Duration::from_secs(u64::from(h) * 3600))
}

/// A project of the account, as a target picker lists it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct NeonProject {
    pub id: String,
    pub name: String,
    /// The organization's name.
    pub org: String,
}

#[derive(Deserialize)]
struct Named {
    id: String,
    name: String,
}

/// Run the Neon CLI with `args` and parse what it prints.
fn neon_json<T: serde::de::DeserializeOwned>(system: &dyn System, args: &[&str]) -> Result<T> {
    let neon = system.locate_neon().ok_or_else(|| Error::Unavailable {
        tool: "neon".into(),
        message: "the Neon CLI isn't installed (see the doctor)".into(),
    })?;
    let command = args.join(" ");
    let out = system
        .run(&neon, args)
        .map_err(|e| Error::neon(format!("`neon {command}`: {e}")))?;
    if !out.success {
        return Err(Error::neon(format!(
            "`neon {command}`: {}",
            out.stderr.trim()
        )));
    }
    serde_json::from_str(&out.stdout)
        .map_err(|e| Error::neon(format!("`neon {command}` printed no JSON: {e}")))
}

/// Every project of every organization the Neon CLI is signed in to: `neon orgs list`, then
/// `neon projects list --org-id` for each (`projects list` alone asks which organization).
pub fn list_projects(system: &dyn System) -> Result<Vec<NeonProject>> {
    let mut projects = Vec::new();
    let orgs: Vec<Named> = neon_json(system, &["orgs", "list", "--output", "json"])?;
    for org in orgs {
        let listed: Vec<Named> = neon_json(
            system,
            &["projects", "list", "--org-id", &org.id, "--output", "json"],
        )?;
        for p in listed {
            projects.push(NeonProject {
                id: p.id,
                name: p.name,
                org: org.name.clone(),
            });
        }
    }
    projects.sort_by(|a, b| a.org.cmp(&b.org).then_with(|| a.name.cmp(&b.name)));
    Ok(projects)
}

/// A project's region and its organization's plan, from the Neon CLI: `neon projects get`
/// (its `region_id` and `org_id`), then `neon orgs list` (each org's `plan`).
pub fn project_info(system: &dyn System, project: &str) -> Result<ProjectInfo> {
    let p: serde_json::Value =
        neon_json(system, &["projects", "get", project, "--output", "json"])?;
    // Some versions wrap it as `{"project": {…}}`.
    let p = p.get("project").cloned().unwrap_or(p);
    let field =
        |v: &serde_json::Value, key: &str| v.get(key).and_then(|x| x.as_str()).map(str::to_owned);
    let region = field(&p, "region_id");
    let plan = match field(&p, "org_id") {
        Some(org) => {
            let orgs: serde_json::Value = neon_json(system, &["orgs", "list", "--output", "json"])?;
            orgs.as_array()
                .and_then(|orgs| {
                    orgs.iter()
                        .find(|o| field(o, "id").as_deref() == Some(&org))
                })
                .and_then(|o| field(o, "plan"))
        }
        None => None,
    };
    Ok(ProjectInfo { region, plan })
}

/// Where a binding keeps a credential's secret (as `trestle up` does).
fn credential_key(ws: &Workspace, env: &Environment, revision: u32, token_id: &str) -> String {
    format!("neon/{}/{}/r{revision}/{token_id}", ws.name, env.name)
}

/// The key a front end addresses a function deployed as `slug` by: the module it runs, say,
/// rather than its slug. A closure `Fn(&str) -> String` is one. `Sync`, so the binding's
/// futures that hold one stay `Send`.
pub trait FunctionKeys: Sync {
    /// The key of the function deployed as `slug`.
    fn function(&self, slug: &str) -> String;
}

impl<F: Fn(&str) -> String + Sync> FunctionKeys for F {
    fn function(&self, slug: &str) -> String {
        self(slug)
    }
}

/// Addresses each function by its slug.
#[derive(Clone, Copy, Debug, Default)]
pub struct SlugKeys;

impl FunctionKeys for SlugKeys {
    fn function(&self, slug: &str) -> String {
        slug.to_owned()
    }
}

/// What a revision needs of a Neon branch, as a start dialog shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct NeonNeeds {
    /// It can't start without a branch.
    pub needed: bool,
    /// The functions it runs on the branch, by their [`FunctionKeys`] key.
    pub functions: Vec<String>,
    /// The databases it uses on the branch.
    pub databases: Vec<String>,
    /// Whether it uses the branch's object storage.
    pub storage: bool,
}

impl NeonNeeds {
    /// What `req` needs, its functions named by `keys`.
    pub fn of(req: &NeonRequirements, keys: &dyn FunctionKeys) -> Self {
        NeonNeeds {
            needed: !req.is_empty(),
            functions: req
                .functions
                .iter()
                .map(|f| keys.function(&f.slug))
                .collect(),
            databases: req.databases.clone(),
            storage: !req.buckets.is_empty() || req.vars.iter().any(|v| v.starts_with("NEON_S3_")),
        }
    }

    /// In a few words, for an error.
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        if !self.functions.is_empty() {
            parts.push(format!("functions {}", self.functions.join(", ")));
        }
        if !self.databases.is_empty() {
            parts.push(format!("databases {}", self.databases.join(", ")));
        }
        if self.storage {
            parts.push("object storage".to_owned());
        }
        if parts.is_empty() {
            "the branch's variables".to_owned()
        } else {
            parts.join("; ")
        }
    }
}

/// The branch an instance is bound to, as its status shows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct BoundBranch {
    /// The Neon project it is a branch of.
    pub project: String,
    pub id: String,
    pub name: String,
    /// What it runs as functions for the instance, by their [`FunctionKeys`] key.
    pub functions: Vec<String>,
}

/// The instance's Neon binding, if it has one.
pub fn binding_of(instance: &Instance) -> Option<NeonBinding> {
    instance
        .sources
        .iter()
        .find(|s| s.name == NEON_SOURCE)
        .and_then(|s| serde_json::from_value(s.config.clone()).ok())
}

/// The instance's branch, as its status shows it.
pub fn bound_branch(instance: &Instance, keys: &dyn FunctionKeys) -> Option<BoundBranch> {
    binding_of(instance).map(|b| BoundBranch {
        project: b.project_id,
        id: b.branch,
        name: b.branch_name,
        functions: b.functions.keys().map(|s| keys.function(s)).collect(),
    })
}

/// Where a binding keeps its credentials' secrets: a keychain, say.
pub trait SecretSink: Send + Sync {
    /// The provider name a [`SecretRef`] names it by.
    fn provider(&self) -> &str;
    /// Store `value` under `key`.
    fn set(&self, key: &str, value: &str) -> Result<(), String>;
    /// Forget `key`.
    fn delete(&self, key: &str) -> Result<(), String>;
}

/// The sink of a host built without one: it keeps nothing.
pub(crate) struct NoSecrets;

impl SecretSink for NoSecrets {
    fn provider(&self) -> &str {
        "none"
    }

    fn set(&self, key: &str, _: &str) -> Result<(), String> {
        Err(format!("there is no secret store to keep `{key}` in"))
    }

    fn delete(&self, _: &str) -> Result<(), String> {
        Ok(())
    }
}

#[cfg(feature = "keychain")]
#[cfg_attr(docsrs, doc(cfg(feature = "keychain")))]
impl SecretSink for olai_stack_runtime::KeychainProvider {
    fn provider(&self) -> &str {
        "keychain"
    }

    fn set(&self, key: &str, value: &str) -> Result<(), String> {
        olai_stack_runtime::KeychainProvider::set(
            self,
            key,
            &olai_stack_runtime::SecretValue::new(value),
        )
        .map_err(|e| e.to_string())
    }

    fn delete(&self, key: &str) -> Result<(), String> {
        olai_stack_runtime::KeychainProvider::delete(self, key).map_err(|e| e.to_string())
    }
}

/// The workspaces' Neon projects: their branches, and binding instances to them. The host's
/// own (see [`HostBuilder::neon`](crate::HostBuilder::neon)); front ends call the `neon_*`
/// operations on [`Host`].
pub(crate) struct NeonEnvironments {
    store: Arc<Store>,
    neon: Arc<dyn NeonControl>,
    secrets: Arc<dyn SecretSink>,
    /// [`ProjectDefaults::env_var`]'s value, read once.
    env_project: Option<String>,
    fallback: Option<String>,
}

impl NeonEnvironments {
    /// The binding over `store`, working through `neon` (the Neon CLI, or a fake), keeping
    /// credentials' secrets in `secrets`, and taking a project for workspaces without one
    /// from `defaults`.
    pub fn new(
        store: Arc<Store>,
        neon: Arc<dyn NeonControl>,
        secrets: Arc<dyn SecretSink>,
        defaults: ProjectDefaults,
    ) -> Self {
        let set = |p: String| (!p.trim().is_empty()).then_some(p);
        NeonEnvironments {
            store,
            neon,
            secrets,
            env_project: defaults
                .env_var
                .and_then(|var| std::env::var(var).ok())
                .and_then(set),
            fallback: defaults.fallback.and_then(set),
        }
    }

    /// Where it keeps credentials' secrets.
    #[cfg(test)]
    pub(crate) fn secret_sink(&self) -> &dyn SecretSink {
        self.secrets.as_ref()
    }

    /// The Neon CLI (or a fake) it works through.
    pub fn control(&self) -> Arc<dyn NeonControl> {
        Arc::clone(&self.neon)
    }

    fn workspace(&self, workspace_id: &str) -> Result<Workspace> {
        Ok(self
            .store
            .workspace_by_id(&WorkspaceId(workspace_id.to_owned()))?)
    }

    fn setting(ws: &Workspace, key: &str) -> Option<String> {
        ws.sources
            .get(NEON_SOURCE)
            .and_then(|c| c.get(key))
            .and_then(|v| v.as_str())
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
    }

    fn project_of(&self, ws: &Workspace) -> Result<(String, ProjectSource)> {
        if let Some(p) = Self::setting(ws, PROJECT_KEY) {
            return Ok((p, ProjectSource::Workspace));
        }
        if let Some(p) = &self.env_project {
            return Ok((p.clone(), ProjectSource::Env));
        }
        if let Some(p) = &self.fallback {
            return Ok((p.clone(), ProjectSource::Default));
        }
        Err(Error::NoProject {
            workspace: ws.name.clone(),
        })
    }

    /// The project the workspace's branches come from, and where it came from.
    pub fn project(&self, workspace_id: &str) -> Result<(String, ProjectSource)> {
        self.project_of(&self.workspace(workspace_id)?)
    }

    /// A project's branches (the workspace's when `project` is `None`), the default
    /// (production) first.
    pub async fn branches(
        &self,
        workspace_id: &str,
        project: Option<&str>,
    ) -> Result<NeonBranches> {
        let ws = self.workspace(workspace_id)?;
        let (project_id, source) = match project {
            Some(p) => (p.to_owned(), ProjectSource::Environment),
            None => self.project_of(&ws)?,
        };
        let mut branches: Vec<NeonBranch> = self
            .neon
            .branches(&project_id)
            .await?
            .into_iter()
            .map(NeonBranch::of)
            .collect();
        branches.sort_by(|a, b| b.default.cmp(&a.default).then_with(|| a.name.cmp(&b.name)));
        Ok(NeonBranches {
            project_id,
            source,
            parent: Self::setting(&ws, PARENT_KEY),
            branches,
        })
    }

    /// Make the branch `name` now, in `project` (else the workspace's, from its parent),
    /// owned by trestle and expiring after `ttl_hours` (else [`DEFAULT_TTL`]): what an
    /// environment's target can then point at. A branch made from the parent copies its
    /// functions, so it runs what the parent does.
    pub async fn create_branch(
        &self,
        workspace_id: &str,
        project: Option<&str>,
        name: &str,
        ttl_hours: Option<u32>,
    ) -> Result<NeonBranch> {
        let name = name.trim();
        if name.is_empty() {
            return Err(Error::invalid("a branch needs a name"));
        }
        let ws = self.workspace(workspace_id)?;
        let (project_id, parent) = match project {
            Some(p) => (p.to_owned(), None),
            None => (self.project_of(&ws)?.0, Self::setting(&ws, PARENT_KEY)),
        };
        if self
            .neon
            .branches(&project_id)
            .await?
            .iter()
            .any(|b| b.name == name)
        {
            return Err(Error::invalid(format!(
                "the project already has a branch `{name}`"
            )));
        }
        let b = create_owned_branch(
            self.neon.as_ref(),
            &project_id,
            name,
            parent.as_deref(),
            Some(expires_in(ttl_of(ttl_hours))),
            None,
        )
        .await?;
        Ok(NeonBranch {
            owned: true,
            ..NeonBranch::of(b)
        })
    }

    /// Bind `instance` (revision `revision` of `env` in `ws`) to `target`'s branch, in its
    /// project (else the workspace's), for a plan that needs `req`: see
    /// [`bind_branch`](Self::bind_branch).
    #[cfg(test)]
    pub async fn bind_instance(
        &self,
        ws: &Workspace,
        env: &Environment,
        instance: &Instance,
        revision: u32,
        target: &NeonTarget,
        req: &NeonRequirements,
    ) -> Result<NeonBinding> {
        self.bind_branch(
            ws,
            env,
            instance,
            revision,
            target.project.as_deref(),
            (&target.branch).into(),
            req,
        )
        .await
    }

    /// Bind `instance` (revision `revision` of `env` in `ws`) to `branch` of `project` (else
    /// the workspace's), for a plan that needs `req`. [`Branch::New`] makes one named
    /// `<ws>-<env>-r<revision>` from the workspace's parent (when the project is the
    /// workspace's). Unless the instance is bound to that branch already, any other binding
    /// is undone, the branch is checked for the functions, its missing databases and
    /// buckets are created, and a storage credential is minted when the plan uses object
    /// storage and an AI Gateway credential when it calls the gateway (their secrets in the
    /// [`SecretSink`], the binding holds references). Already bound, the binding gains a
    /// gateway credential if the plan now needs one.
    #[allow(clippy::too_many_arguments)]
    pub async fn bind_branch(
        &self,
        ws: &Workspace,
        env: &Environment,
        instance: &Instance,
        revision: u32,
        project: Option<&str>,
        branch: Branch<'_>,
        req: &NeonRequirements,
    ) -> Result<NeonBinding> {
        let project = match project {
            Some(p) => p.to_owned(),
            None => self.project_of(ws)?.0,
        };
        let own_project = Self::setting(ws, PROJECT_KEY).as_deref() == Some(project.as_str());
        let branch = match branch {
            Branch::Existing(branch) => branch.to_owned(),
            Branch::New(ttl) => {
                let name = format!("{}-{}-r{revision}", ws.name, env.name);
                // The workspace's parent is a branch of the workspace's project.
                let parent = own_project.then(|| Self::setting(ws, PARENT_KEY)).flatten();
                create_owned_branch(
                    self.neon.as_ref(),
                    &project,
                    &name,
                    parent.as_deref(),
                    Some(expires_in(ttl)),
                    Some(&instance.id.0),
                )
                .await?
                .id
            }
        };
        if let Some(current) = binding_of(instance) {
            if current.project_id == project
                && (current.branch == branch || current.branch_name == branch)
            {
                return self
                    .ensure_ai_gateway(ws, env, instance, revision, current, req)
                    .await;
            }
            self.unbind_instance(instance).await?;
        }
        let credential_name = format!("trestle-{}", instance.id);
        let (mut binding, credential) =
            bind(self.neon.as_ref(), &project, &branch, req, &credential_name).await?;
        if let Some(credential) = credential {
            let key = credential_key(ws, env, revision, &credential.token_id);
            if let Err(message) = self
                .secrets
                .set(&key, credential.secret_access_key.expose())
            {
                // Don't leave the credential behind on the branch.
                let _ = self
                    .neon
                    .revoke_credential(&binding.project_id, &binding.branch, &credential.token_id)
                    .await;
                return Err(Error::secret(message));
            }
            binding.storage_credential = Some(StorageCredentialRef {
                token_id: credential.token_id,
                secret: SecretRef {
                    provider: self.secrets.provider().to_owned(),
                    key,
                },
            });
        }
        if req.ai_gateway
            && let Err(e) = self
                .mint_ai_gateway(ws, env, instance, revision, &mut binding)
                .await
        {
            // Don't leave the storage credential behind either.
            let _ = self.release(&binding).await;
            return Err(e);
        }
        self.record(instance, &binding)?;
        Ok(binding)
    }

    /// For a plan that calls the branch's AI Gateway: give the instance's `binding` a
    /// gateway credential when it has none (it was bound before the environment chose the
    /// gateway), and record it. Otherwise the binding as it is.
    pub async fn ensure_ai_gateway(
        &self,
        ws: &Workspace,
        env: &Environment,
        instance: &Instance,
        revision: u32,
        mut binding: NeonBinding,
        req: &NeonRequirements,
    ) -> Result<NeonBinding> {
        if !req.ai_gateway || binding.ai_gateway_credential.is_some() {
            return Ok(binding);
        }
        self.mint_ai_gateway(ws, env, instance, revision, &mut binding)
            .await?;
        self.record(instance, &binding)?;
        Ok(binding)
    }

    /// Check the branch's gateway, mint the instance a credential that may call it (its
    /// token in the sink) and put it on `binding`.
    async fn mint_ai_gateway(
        &self,
        ws: &Workspace,
        env: &Environment,
        instance: &Instance,
        revision: u32,
        binding: &mut NeonBinding,
    ) -> Result<()> {
        let name = format!("trestle-{}-ai-gateway", instance.id);
        let credential = bind_ai_gateway(self.neon.as_ref(), binding, &name).await?;
        let key = credential_key(ws, env, revision, &credential.token_id);
        if let Err(message) = self.secrets.set(&key, credential.token.expose()) {
            let _ = self
                .neon
                .revoke_credential(&binding.project_id, &binding.branch, &credential.token_id)
                .await;
            return Err(Error::secret(message));
        }
        binding.ai_gateway_credential = Some(CredentialRef {
            token_id: credential.token_id,
            secret: SecretRef {
                provider: self.secrets.provider().to_owned(),
                key,
            },
        });
        Ok(())
    }

    /// Write `binding` as the instance's `neon` source.
    fn record(&self, instance: &Instance, binding: &NeonBinding) -> Result<()> {
        let config = serde_json::to_value(binding).map_err(|e| Error::invalid(e.to_string()))?;
        let mut sources: Vec<SourceBinding> = instance
            .sources
            .iter()
            .filter(|s| s.name != NEON_SOURCE)
            .cloned()
            .collect();
        sources.push(SourceBinding::new(NEON_SOURCE).with_config(config));
        self.store.set_sources(&instance.id, &sources)?;
        Ok(())
    }

    /// Revoke the binding's credentials (storage, AI Gateway) and forget their secrets,
    /// leaving the instance's source as it is: for an instance that is being removed.
    pub async fn release(&self, binding: &NeonBinding) -> Result<()> {
        unbind(self.neon.as_ref(), binding).await?;
        let credentials = [&binding.storage_credential, &binding.ai_gateway_credential];
        for credential in credentials.into_iter().flatten() {
            self.secrets
                .delete(&credential.secret.key)
                .map_err(Error::secret)?;
        }
        Ok(())
    }

    /// Undo the instance's binding: revoke its credentials (storage, AI Gateway), forget
    /// their secrets, drop the source.
    pub async fn unbind_instance(&self, instance: &Instance) -> Result<()> {
        let Some(binding) = binding_of(instance) else {
            return Ok(());
        };
        self.release(&binding).await?;
        let sources: Vec<SourceBinding> = instance
            .sources
            .iter()
            .filter(|s| s.name != NEON_SOURCE)
            .cloned()
            .collect();
        self.store.set_sources(&instance.id, &sources)?;
        Ok(())
    }

    /// The AI Gateway of the branch `name_or_id` of `project` (the workspace's when `None`),
    /// as a Models choice shows it (see [`gateway`]): `info`'s plan and region first, then
    /// the gateway's host, then its models, listed with a credential called `listing_name`
    /// that is revoked again whatever the listing answers. `seeded` are the model ids the
    /// environment asks it for.
    #[allow(clippy::too_many_arguments)]
    pub async fn gateway(
        &self,
        workspace_id: &str,
        project: Option<&str>,
        name_or_id: &str,
        info: &ProjectInfo,
        models: &dyn ModelsApi,
        listing_name: &str,
        seeded: &[String],
    ) -> Result<NeonGateway> {
        let project = match project {
            Some(p) => p.to_owned(),
            None => self.project(workspace_id)?.0,
        };
        let branch = find_branch(self.neon.as_ref(), &project, name_or_id).await?;
        let mut out = NeonGateway {
            console_url: gateway::console_url(&project, &branch.id),
            project_id: project.clone(),
            branch: branch.id.clone(),
            branch_name: branch.name.clone(),
            base_url: None,
            models: Vec::new(),
            locked: 0,
            missing_seeded: Vec::new(),
            problem: None,
        };
        if let Some(problem) = info.problem() {
            out.problem = Some(problem);
            return Ok(out);
        }
        let region = || GatewayProblem::Region {
            region: info.region.clone(),
        };
        let base_url = match self.neon.ai_gateway(&project, &branch.id).await {
            Ok(g) if g.enabled && !g.base_url.is_empty() => g.base_url,
            Ok(_) => {
                out.problem = Some(region());
                return Ok(out);
            }
            Err(NeonError::Failed { stderr, .. }) if gateway::says_unavailable(&stderr) => {
                out.problem = Some(region());
                return Ok(out);
            }
            Err(e) => return Err(e.into()),
        };
        out.base_url = Some(base_url.trim_end_matches('/').to_owned());
        let credential = self
            .neon
            .create_ai_gateway_credential(&project, &branch.id, listing_name)
            .await?;
        let listed = models
            .get_models(&base_url, credential.token.expose())
            .await;
        // Revoked whatever the listing answered: it is never stored.
        let revoked = self
            .neon
            .revoke_credential(&project, &branch.id, &credential.token_id)
            .await;
        let listed = match listed {
            Ok((status, body)) => gateway::interpret(status, &body),
            Err(message) => Err(GatewayProblem::Unreachable { message }),
        };
        match listed {
            Ok(list) => {
                out.missing_seeded = gateway::missing_seeded(seeded, &list.enabled);
                out.locked = list.locked;
                out.models = list.enabled;
            }
            Err(problem) => out.problem = Some(problem),
        }
        revoked?;
        Ok(out)
    }

    /// The URLs of the functions the binding runs, by their `keys` key, sorted by key: what
    /// a front end reaches for the modules on the branch.
    pub async fn function_roots(
        &self,
        binding: &NeonBinding,
        keys: &dyn FunctionKeys,
    ) -> Result<Vec<ServiceRoot>> {
        let mut roots: Vec<ServiceRoot> = self
            .neon
            .functions(&binding.project_id, &binding.branch)
            .await?
            .into_iter()
            .filter(|f| binding.functions.contains_key(&f.slug))
            .map(|f| ServiceRoot {
                key: keys.function(&f.slug),
                url: f.invocation_url,
            })
            .collect();
        roots.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(roots)
    }

    /// Delete the branch `name_or_id` of the workspace's project, if trestle created it.
    pub async fn delete_branch(&self, workspace_id: &str, name_or_id: &str) -> Result<NeonBranch> {
        let (project, _) = self.project(workspace_id)?;
        let b = delete_owned_branch(self.neon.as_ref(), &project, name_or_id).await?;
        Ok(NeonBranch {
            owned: true,
            ..NeonBranch::of(b)
        })
    }

    /// Reset the branch `name_or_id` of the workspace's project to its parent, if trestle
    /// created it.
    pub async fn reset_branch(&self, workspace_id: &str, name_or_id: &str) -> Result<()> {
        let (project, _) = self.project(workspace_id)?;
        reset_owned_branch(self.neon.as_ref(), &project, name_or_id).await?;
        Ok(())
    }

    /// The branch `name_or_id` of the workspace's project.
    pub async fn find(&self, workspace_id: &str, name_or_id: &str) -> Result<NeonBranch> {
        let (project, _) = self.project(workspace_id)?;
        let b = find_branch(self.neon.as_ref(), &project, name_or_id).await?;
        Ok(NeonBranch::of(b))
    }
}

/// The Neon binding's operations (see the [module docs](self)). Each fails with
/// [`Error::NoNeon`] on a host built without one ([`HostBuilder::neon`](crate::HostBuilder::neon)).
impl Host {
    /// Every project of the organizations the Neon CLI is signed in to: what an
    /// environment's target can point at.
    pub async fn neon_projects(&self) -> Result<Vec<NeonProject>> {
        let system = Arc::clone(&self.system);
        crate::error::blocking(move || list_projects(system.as_ref())).await
    }

    /// The Neon project of workspace `workspace_id` (`trestle ws set-neon`, else the front
    /// end's [`ProjectDefaults`]), and where it came from.
    pub fn neon_project(&self, workspace_id: &str) -> Result<(String, ProjectSource)> {
        self.neon_binding()?.project(workspace_id)
    }

    /// The branches of `project` (the workspace's when `None`), and the parent new branches
    /// are made from.
    pub async fn neon_branches(
        &self,
        workspace_id: &str,
        project: Option<&str>,
    ) -> Result<NeonBranches> {
        self.neon_binding()?.branches(workspace_id, project).await
    }

    /// Make branch `name` now (in `project`, else the workspace's, from its parent), owned by
    /// trestle and expiring after `ttl_hours` (else [`DEFAULT_TTL`]): an environment's target
    /// can then point at it.
    pub async fn create_neon_branch(
        &self,
        workspace_id: &str,
        project: Option<&str>,
        name: &str,
        ttl_hours: Option<u32>,
    ) -> Result<NeonBranch> {
        self.neon_binding()?
            .create_branch(workspace_id, project, name, ttl_hours)
            .await
    }

    /// Delete branch `name_or_id` of the workspace's project, if trestle created it and no
    /// running instance is on it: the stopped ones are unbound first (their credentials
    /// revoked, [`release_neon_branch`](Self::release_neon_branch)).
    pub async fn delete_neon_branch(
        &self,
        workspace_id: &str,
        name_or_id: &str,
    ) -> Result<NeonBranch> {
        let neon = self.neon_binding()?;
        let found = neon.find(workspace_id, name_or_id).await?;
        if !found.owned {
            return Err(Error::invalid(format!(
                "`{}` wasn't created by trestle, so it isn't deleted here",
                found.name
            )));
        }
        self.release_neon_branch(workspace_id, &found.id).await?;
        neon.delete_branch(workspace_id, &found.id).await
    }

    /// Reset branch `name_or_id` of the workspace's project to its parent's data, if trestle
    /// created it.
    pub async fn reset_neon_branch(&self, workspace_id: &str, name_or_id: &str) -> Result<()> {
        self.neon_binding()?
            .reset_branch(workspace_id, name_or_id)
            .await
    }
}

#[cfg(test)]
mod tests;
