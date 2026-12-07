//! The state store as an environment editor sees it: workspaces, environments' draft
//! selections, committed revisions, and a change feed that picks up other processes' writes
//! (the `trestle` CLI's, another window's).
//!
//! The editor edits an environment's draft selection and commits revisions; the store also
//! holds what the editor doesn't show (vars, sources, instances), which these calls leave as
//! they are. Selections cross the boundary as the editor's JSON `Selection` (the serde shape
//! of [`Selection`]). An environment that goes onto Neon plans from its release, which these
//! calls pin and fetch with the host's [releases](crate::HostBuilder::releases).
//!
//! The store's API is synchronous, and so are these calls; a fetch may take seconds, so call
//! them off an async runtime's worker threads (a desktop app runs them on a blocking thread).
//! [`Host::state_changes`] reports changes, the host's own writes included, so a UI reloads
//! after a CLI write within one poll interval.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures::{Stream, StreamExt};
use olai_stack_state::{
    Draft, ENV_FILE, Environment, EnvironmentId, Error as StoreError, Revision, Store, WorkspaceId,
    read_env_dir,
};
use olai_stack_topology::manifest::EnvManifest;
use olai_stack_topology::{
    Catalog, DistributionManifest, NeonRelease, PlanCtx, Selection, WORKSPACE_FILE,
    baseline_catalog, baseline_selection,
};
use serde::Serialize;

use crate::release::{ReleaseDefaults, Releases};
use crate::{Host, Json};

/// How often [`Host::state_changes`] checks the store for other processes' writes, by
/// default.
pub const WATCH_INTERVAL: Duration = Duration::from_millis(300);

/// A workspace in the picker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceInfo {
    pub id: String,
    pub name: String,
    pub mesh: bool,
    pub environments: u32,
}

/// A workspace with its environments' drafts, what the editor loads.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceSnapshot {
    pub id: String,
    pub name: String,
    pub mesh: bool,
    /// By name, as `trestle ws show` lists them.
    pub environments: Vec<EnvironmentDraft>,
}

/// An environment and its draft selection.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentDraft {
    pub id: String,
    pub name: String,
    /// The newest revision, if any was committed.
    pub head: Option<u32>,
    /// The draft's `Selection`, as JSON.
    pub selection: Json,
    /// How many times its draft was edited, as read with it: what
    /// [`Host::set_selection`] checks so it doesn't overwrite an edit made since (by the
    /// CLI, another window, a colleague). A JS number: it counts edits.
    #[cfg_attr(feature = "specta", specta(type = u32))]
    pub draft_version: u64,
    /// The release its Neon Functions come from, when it pins one (an environment on Neon
    /// does).
    pub release: Option<ReleaseInfo>,
}

impl EnvironmentDraft {
    /// `env` as the editor sees it, its release's repository resolved with `defaults`.
    pub fn new(env: Environment, defaults: &ReleaseDefaults) -> Self {
        EnvironmentDraft {
            release: ReleaseInfo::of(&env.draft, defaults),
            selection: selection_json(&env.draft.manifest.selection),
            id: env.id.0,
            name: env.name,
            head: env.head,
            draft_version: env.draft_version,
        }
    }
}

/// The release a draft pins (`[context.neon_release]`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct ReleaseInfo {
    /// Without a leading `v`.
    pub version: String,
    /// The GitHub repository (`owner/name`) whose release it is: the pin's, else the front
    /// end's default; empty when neither names one.
    pub repository: String,
    /// The draft holds the release's manifest, so it plans from it (else the release
    /// couldn't be fetched yet).
    pub fetched: bool,
}

impl ReleaseInfo {
    /// The release `draft` pins, if it pins one.
    pub fn of(draft: &Draft, defaults: &ReleaseDefaults) -> Option<Self> {
        let pin = draft.manifest.context.neon_release.as_ref()?;
        let fetched = draft
            .parsed_release_manifest()
            .ok()
            .flatten()
            .is_some_and(|m| m.version() == pin.version());
        Some(ReleaseInfo {
            version: pin.version().to_owned(),
            repository: defaults.repository_of(pin).unwrap_or_default().to_owned(),
            fetched,
        })
    }
}

/// A committed revision.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct RevisionInfo {
    pub number: u32,
    /// The store's digest (of manifest, module manifests and vars).
    pub digest: String,
    /// The revision's `Selection`, as JSON.
    pub selection: Json,
    pub manifest_toml: String,
    /// Why it was committed, if the committer said.
    pub message: Option<String>,
    /// When it was committed (RFC 3339, UTC).
    pub created_at: String,
}

impl From<&Revision> for RevisionInfo {
    fn from(revision: &Revision) -> Self {
        RevisionInfo {
            number: revision.number(),
            digest: revision.digest().to_owned(),
            selection: selection_json(&revision.manifest().selection),
            manifest_toml: revision.manifest_toml().to_owned(),
            message: revision.message().map(str::to_owned),
            created_at: chrono::DateTime::<chrono::Utc>::from(revision.created_at())
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        }
    }
}

/// What [`Host::import`] made of a directory.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Imported {
    /// A workspace directory (`trestle-workspace.toml`): a new workspace, each member an
    /// environment at revision 1.
    Workspace { workspace: WorkspaceInfo },
    /// An environment directory (`env.toml`): a new environment of the workspace, at
    /// revision 1.
    Environment {
        workspace_id: String,
        environment: EnvironmentDraft,
    },
}

use crate::error::{Error, Result, blocking};

fn invalid(message: impl Into<String>) -> Error {
    Error::Invalid {
        message: message.into(),
    }
}

fn selection_from(value: Json) -> Result<Selection> {
    serde_json::from_value(value.0).map_err(|e| invalid(format!("not a selection: {e}")))
}

fn selection_json(selection: &Selection) -> Json {
    Json(serde_json::to_value(selection).expect("a Selection serializes"))
}

/// The catalog a draft or revision with `modules` (its module manifests) plans against: the
/// baseline with them merged over it, as the CLI plans.
pub fn catalog_for(modules: &BTreeMap<String, String>) -> Result<Catalog> {
    let mut catalog = baseline_catalog();
    for (path, text) in modules {
        let custom = Catalog::from_manifests([text.as_str()])
            .map_err(|e| invalid(format!("module manifest `{path}`: {e}")))?;
        catalog = catalog.merge(custom);
    }
    Ok(catalog)
}

/// That `draft` plans (without secrets, so hosted references stay as they are), from the
/// release manifest it holds: what creating an environment and committing it check.
pub fn validate(draft: &Draft) -> Result<()> {
    let catalog = catalog_for(&draft.modules)?;
    let ctx = draft.plan_ctx().map_err(|e| invalid(e.to_string()))?;
    catalog
        .plan(&draft.manifest.selection, &ctx)
        .map(drop)
        .map_err(|e| invalid(e.to_string()))
}

/// Give `draft` its release ([`Releases::attach`]) and check that it plans. A release that
/// can't be fetched is the error, when the draft doesn't plan without it.
fn attach_and_validate(releases: &Releases, draft: &mut Draft) -> Result<()> {
    let catalog = catalog_for(&draft.modules)?;
    let attached = releases.attach(draft, &catalog);
    match (validate(draft), attached.error) {
        (Ok(()), _) => Ok(()),
        (Err(_), Some(fetch)) => Err(fetch.into()),
        (Err(e), None) => Err(e),
    }
}

/// `manifest` as `env.toml` text, under the environment name `name`.
fn toml_as(name: &str, manifest: &EnvManifest) -> Result<String> {
    let mut manifest = manifest.clone();
    manifest.context.env_name = name.to_owned();
    manifest.to_toml().map_err(|e| Error::Store {
        message: format!("serializing the manifest: {e}"),
    })
}

/// Whether `env`'s draft would commit as something other than `rev`. A revision keeps the
/// `env_name` it was committed with, but an instance is planned under the current one, so a
/// rename alone isn't a change.
pub fn draft_differs(env: &Environment, rev: &Revision) -> Result<bool> {
    let revision_toml = if rev.manifest().context.env_name == env.name {
        rev.manifest_toml().to_owned()
    } else {
        toml_as(&env.name, rev.manifest())?
    };
    Ok(toml_as(&env.name, &env.draft.manifest)? != revision_toml
        || &env.draft.modules != rev.modules()
        || &env.draft.vars != rev.vars()
        || env.draft.release_manifest.as_deref() != rev.release_manifest_json())
}

/// The store the `trestle` CLI uses (`$TRESTLE_HOME`, else the platform data dir), or the one
/// under `home` (tests, a separate demo home), which is created if needed.
pub fn open_store(home: Option<&Path>) -> Result<Store> {
    Ok(match home {
        Some(home) => {
            std::fs::create_dir_all(home).map_err(|e| Error::Store {
                message: format!("creating {}: {e}", home.display()),
            })?;
            Store::open(&home.join(olai_stack_state::DB_FILE))?
        }
        None => Store::open_default()?,
    })
}

/// `<parent>/<name>`, which mustn't exist yet: an export never writes over files.
fn fresh_dir(parent: &Path, name: &str) -> Result<PathBuf> {
    if !parent.is_dir() {
        return Err(invalid(format!("{} is not a directory", parent.display())));
    }
    let dir = parent.join(name);
    if dir.exists() {
        return Err(Error::Duplicate {
            message: format!("{} already exists", dir.display()),
        });
    }
    std::fs::create_dir(&dir).map_err(|e| Error::Store {
        message: format!("creating {}: {e}", dir.display()),
    })?;
    Ok(dir)
}

fn env_id(id: &str) -> EnvironmentId {
    EnvironmentId(id.to_owned())
}

/// The editor's state (see the [module docs](self)).
impl Host {
    fn draft_of(&self, env: Environment) -> EnvironmentDraft {
        EnvironmentDraft::new(env, self.releases.defaults())
    }

    fn workspace_info(&self, ws: olai_stack_state::Workspace) -> Result<WorkspaceInfo> {
        let environments = self.store.environments(&ws.id)?.len() as u32;
        Ok(WorkspaceInfo {
            id: ws.id.0,
            name: ws.name,
            mesh: ws.mesh,
            environments,
        })
    }

    /// The workspaces.
    pub fn workspaces(&self) -> Result<Vec<WorkspaceInfo>> {
        self.store
            .workspaces()?
            .into_iter()
            .map(|ws| self.workspace_info(ws))
            .collect()
    }

    /// A new workspace, with one environment `first_env` on the baseline selection (an empty
    /// workspace is nothing an editor can show).
    pub fn create_workspace(
        &self,
        name: &str,
        mesh: bool,
        first_env: &str,
    ) -> Result<WorkspaceInfo> {
        let ws = self.store.create_workspace(name, mesh)?;
        // The baseline selection doesn't run on Neon: nothing to fetch.
        self.create_environment_blocking(&ws.id.0, first_env, None)?;
        Ok(WorkspaceInfo {
            id: ws.id.0,
            name: ws.name,
            mesh: ws.mesh,
            environments: 1,
        })
    }

    /// Workspace `id` with its environments' drafts, by name.
    pub fn workspace_snapshot(&self, id: &str) -> Result<WorkspaceSnapshot> {
        let ws = self.store.workspace_by_id(&WorkspaceId(id.to_owned()))?;
        let mut environments: Vec<EnvironmentDraft> = self
            .store
            .environments(&ws.id)?
            .into_iter()
            .map(|env| self.draft_of(env))
            .collect();
        environments.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(WorkspaceSnapshot {
            id: ws.id.0,
            name: ws.name,
            mesh: ws.mesh,
            environments,
        })
    }

    /// A new environment in `workspace`, its draft on `selection` (the baseline when
    /// `None`), as `trestle env create` makes one, with its release when it goes onto Neon
    /// (which may be fetched). Refused if it doesn't plan.
    pub async fn create_environment(
        &self,
        workspace: &str,
        name: &str,
        selection: Option<Json>,
    ) -> Result<EnvironmentDraft> {
        let (host, workspace, name) = (self.clone(), workspace.to_owned(), name.to_owned());
        blocking(move || host.create_environment_blocking(&workspace, &name, selection)).await
    }

    fn create_environment_blocking(
        &self,
        workspace: &str,
        name: &str,
        selection: Option<Json>,
    ) -> Result<EnvironmentDraft> {
        let selection = match selection {
            Some(value) => selection_from(value)?,
            None => baseline_selection(),
        };
        let draft = Draft::new(EnvManifest::new(selection, PlanCtx::default()));
        self.create_environment_from_blocking(workspace, name, draft)
    }

    /// A new environment in `workspace` with `draft` (read from an `env.toml`, say), given
    /// its release when it goes onto Neon (which may be fetched). Refused if it doesn't plan.
    pub async fn create_environment_from(
        &self,
        workspace: &str,
        name: &str,
        draft: Draft,
    ) -> Result<EnvironmentDraft> {
        let (host, workspace, name) = (self.clone(), workspace.to_owned(), name.to_owned());
        blocking(move || host.create_environment_from_blocking(&workspace, &name, draft)).await
    }

    fn create_environment_from_blocking(
        &self,
        workspace: &str,
        name: &str,
        mut draft: Draft,
    ) -> Result<EnvironmentDraft> {
        attach_and_validate(&self.releases, &mut draft)?;
        let env = self
            .store
            .create_environment(&WorkspaceId(workspace.to_owned()), name, draft)?;
        Ok(self.draft_of(env))
    }

    /// Replace the draft's selection, keeping its context, module manifests and vars, if the
    /// draft is still at `expected` (the [`EnvironmentDraft::draft_version`] the editor loaded
    /// it at). Returns the new version; [`Error::Conflict`] when it was edited since, and
    /// nothing is written. Not validated: an editor saves as you edit, and may pass through
    /// selections that don't plan yet; a commit checks. A selection that goes onto Neon gets
    /// its release, which may be fetched.
    pub async fn set_selection(&self, id: &str, selection: Json, expected: u64) -> Result<u64> {
        let (host, id) = (self.clone(), id.to_owned());
        blocking(move || host.set_selection_blocking(&id, selection, expected)).await
    }

    fn set_selection_blocking(&self, id: &str, selection: Json, expected: u64) -> Result<u64> {
        let selection = selection_from(selection)?;
        let id = env_id(id);
        // The draft read here may be newer than `expected`; then the write is refused, so
        // nothing of it is kept unseen.
        let mut draft = self.store.environment(&id)?.draft;
        draft.manifest.selection = selection;
        // A selection that goes onto Neon gets its release; one that can't be fetched yet is
        // fetched again at commit, which says why.
        let catalog = catalog_for(&draft.modules)?;
        if let Some(e) = self.releases.attach(&mut draft, &catalog).error {
            tracing::warn!(env = %id.0, "{e}");
        }
        Ok(self.store.update_draft_if(&id, &draft, expected)?)
    }

    /// Change the draft with `f`, give it its release, and write it if it still plans (in one
    /// write transaction, so a concurrent edit isn't lost): what `trestle env add-module` and
    /// its kin do. It may fetch the draft's release, on this thread: call it off the async
    /// runtime's worker threads.
    pub fn modify_draft(
        &self,
        id: &str,
        f: impl FnOnce(&mut Draft) -> Result<()>,
    ) -> Result<EnvironmentDraft> {
        let id = env_id(id);
        self.store.modify_draft(&id, |draft| {
            f(draft)?;
            attach_and_validate(&self.releases, draft)
        })?;
        Ok(self.draft_of(self.store.environment(&id)?))
    }

    /// The release the draft pins, if it pins one.
    pub fn draft_release(&self, id: &str) -> Result<Option<ReleaseInfo>> {
        let env = self.store.environment(&env_id(id))?;
        Ok(ReleaseInfo::of(&env.draft, self.releases.defaults()))
    }

    /// Pin the draft's Neon Functions to release `version` (of its repository, or the
    /// default one) and fetch its manifest. Nothing is written when it can't be fetched.
    pub async fn set_release(&self, id: &str, version: &str) -> Result<EnvironmentDraft> {
        let (host, id, version) = (self.clone(), id.to_owned(), version.to_owned());
        blocking(move || host.set_release_blocking(&id, &version)).await
    }

    fn set_release_blocking(&self, id: &str, version: &str) -> Result<EnvironmentDraft> {
        let version = version.trim().trim_start_matches('v');
        if version.is_empty() {
            return Err(invalid("a release has a version"));
        }
        let id = env_id(id);
        let env = self.store.environment(&id)?;
        let mut draft = env.draft;
        let defaults = self.releases.defaults();
        let release = match draft.manifest.context.neon_release.clone() {
            Some(pin) => NeonRelease {
                version: version.to_owned(),
                ..defaults.resolve(&pin)
            },
            None => NeonRelease {
                version: version.to_owned(),
                repository: defaults.repository.clone(),
                web_origin: defaults.web_origin.clone(),
            },
        };
        self.releases.set(&mut draft, release)?;
        self.store.update_draft_if(&id, &draft, env.draft_version)?;
        Ok(self.draft_of(self.store.environment(&id)?))
    }

    /// Store the release manifest `text` (a release's `manifest.json`, read from a file) with
    /// the draft and pin its version, keeping the pin's repository, as `trestle env
    /// set-release --manifest` does. Refused if it isn't a manifest or the draft doesn't plan
    /// with it.
    pub fn set_release_manifest(&self, id: &str, text: String) -> Result<EnvironmentDraft> {
        let manifest =
            DistributionManifest::from_json(&text).map_err(|e| invalid(e.to_string()))?;
        self.modify_draft(id, |draft| {
            let release = draft
                .manifest
                .context
                .neon_release
                .get_or_insert_with(|| NeonRelease {
                    version: String::new(),
                    repository: None,
                    web_origin: None,
                });
            release.version = manifest.version().to_owned();
            draft.release_manifest = Some(text);
            Ok(())
        })
    }

    /// Rename an environment (its manifest's `env_name` too), as `trestle env rename`.
    pub fn rename_environment(&self, id: &str, name: &str) -> Result<()> {
        Ok(self.store.rename_environment(&env_id(id), name)?)
    }

    /// The environment's revisions, newest first.
    pub fn revisions(&self, id: &str) -> Result<Vec<RevisionInfo>> {
        let mut revisions: Vec<RevisionInfo> = self
            .store
            .revisions(&env_id(id))?
            .iter()
            .map(RevisionInfo::from)
            .collect();
        revisions.reverse();
        Ok(revisions)
    }

    /// One revision, `None` if the environment has no such number.
    pub fn revision(&self, id: &str, number: u32) -> Result<Option<RevisionInfo>> {
        match self.store.revision(&env_id(id), number) {
            Ok(revision) => Ok(Some(RevisionInfo::from(&revision))),
            Err(StoreError::NotFound { .. }) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Commit the draft as the next revision, recording `message` as why (`trestle env commit
    /// -m`). The draft gets its release first, which may be fetched. Refused if it doesn't
    /// plan, or if it would commit as the head revision ([`draft_differs`];
    /// [`Error::NoChanges`], where `trestle env commit` says "nothing to commit").
    pub async fn commit(&self, id: &str, message: Option<&str>) -> Result<RevisionInfo> {
        let (host, id, message) = (self.clone(), id.to_owned(), message.map(str::to_owned));
        blocking(move || host.commit_blocking(&id, message.as_deref())).await
    }

    fn commit_blocking(&self, id: &str, message: Option<&str>) -> Result<RevisionInfo> {
        let env_id = env_id(id);
        let mut env = self.store.environment(&env_id)?;
        let before = env.draft.clone();
        attach_and_validate(&self.releases, &mut env.draft)?;
        if env.draft != before {
            env.draft_version =
                self.store
                    .update_draft_if(&env_id, &env.draft, env.draft_version)?;
        }
        if let Some(head) = env.head {
            let revision = self.store.revision(&env_id, head)?;
            if !draft_differs(&env, &revision)? {
                return Err(Error::NoChanges { head });
            }
        }
        let message = message.map(str::trim).filter(|m| !m.is_empty());
        Ok(RevisionInfo::from(
            &self.store.commit_draft_with(&env_id, message)?,
        ))
    }

    /// Import directory `dir`, as `trestle ws import` / `env import` read it:
    ///
    /// - with a `trestle-workspace.toml`, as a new workspace (slots and `secrets.env` aren't
    ///   imported: the store leases slots and holds secret references only);
    /// - with an `env.toml`, as a new environment of `workspace`, named `name` or else after
    ///   the directory. It must plan, and is committed as revision 1.
    ///
    /// All or nothing: a failed import leaves nothing behind. An environment on Neon gets its
    /// release, which may be fetched.
    pub async fn import(
        &self,
        dir: &Path,
        workspace: Option<&str>,
        name: Option<&str>,
    ) -> Result<Imported> {
        let host = self.clone();
        let (dir, workspace, name) = (
            dir.to_owned(),
            workspace.map(str::to_owned),
            name.map(str::to_owned),
        );
        blocking(move || host.import_blocking(&dir, workspace.as_deref(), name.as_deref())).await
    }

    fn import_blocking(
        &self,
        dir: &Path,
        workspace: Option<&str>,
        name: Option<&str>,
    ) -> Result<Imported> {
        if dir.join(WORKSPACE_FILE).is_file() {
            let ws = self.store.import_workspace(dir)?;
            return Ok(Imported::Workspace {
                workspace: self.workspace_info(ws)?,
            });
        }
        if !dir.join(ENV_FILE).is_file() {
            return Err(invalid(format!(
                "{} holds neither a {WORKSPACE_FILE} nor an {ENV_FILE}",
                dir.display()
            )));
        }
        let workspace =
            workspace.ok_or_else(|| invalid("an environment is imported into a workspace"))?;
        let name = match name {
            Some(name) => name.to_owned(),
            None => dir
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| invalid(format!("{} has no name to use", dir.display())))?
                .to_owned(),
        };
        let mut draft = read_env_dir(dir)?;
        attach_and_validate(&self.releases, &mut draft)?;
        let env =
            self.store
                .create_environment(&WorkspaceId(workspace.to_owned()), &name, draft)?;
        if let Err(e) = self.store.commit_draft(&env.id) {
            let _ = self.store.delete_environment(&env.id);
            return Err(e.into());
        }
        let env = self.store.environment(&env.id)?;
        Ok(Imported::Environment {
            workspace_id: workspace.to_owned(),
            environment: self.draft_of(env),
        })
    }

    /// Export the workspace's head revisions as a workspace directory, `<parent>/<name>`, as
    /// `trestle ws export` writes one. Returns the directory. Refused if it exists, or if an
    /// environment has no revision.
    pub fn export_workspace(&self, id: &str, parent: &Path) -> Result<PathBuf> {
        let ws_id = WorkspaceId(id.to_owned());
        let ws = self.store.workspace_by_id(&ws_id)?;
        let dir = fresh_dir(parent, &ws.name)?;
        self.store.export_workspace(&ws_id, &dir).inspect_err(|_| {
            let _ = std::fs::remove_dir_all(&dir);
        })?;
        Ok(dir)
    }

    /// Export revision `number` of environment `id` as an environment directory,
    /// `<parent>/<env>-r<number>`. Returns the directory. Refused if it exists.
    pub fn export_revision(&self, id: &str, number: u32, parent: &Path) -> Result<PathBuf> {
        let env_id = env_id(id);
        let env = self.store.environment(&env_id)?;
        // Before creating the directory: a missing revision leaves nothing behind.
        self.store.revision(&env_id, number)?;
        let dir = fresh_dir(parent, &format!("{}-r{number}", env.name))?;
        self.store
            .export_revision(&env_id, number, &dir)
            .inspect_err(|_| {
                let _ = std::fs::remove_dir_all(&dir);
            })?;
        Ok(dir)
    }

    /// The release the draft of environment `env_name` pins, and the manifest text it holds
    /// for it; of the workspace whose member's compose project `project_name` is
    /// (`<workspace>-<env>`, as the editor plans it), when given. What the editor's plans of
    /// that environment plan from.
    pub(crate) fn release_for_plan(
        &self,
        project_name: Option<&str>,
        env_name: &str,
    ) -> Option<(NeonRelease, Option<String>)> {
        for ws in self.store.workspaces().ok()? {
            if project_name.is_some_and(|p| p != format!("{}-{env_name}", ws.name)) {
                continue;
            }
            let Ok(envs) = self.store.environments(&ws.id) else {
                continue;
            };
            if let Some(env) = envs.into_iter().find(|e| e.name == env_name) {
                let pin = env.draft.manifest.context.neon_release.clone()?;
                return Some((pin, env.draft.release_manifest));
            }
        }
        None
    }

    /// One item per change to the store (any process's, this host's included), checked every
    /// `interval` ([`WATCH_INTERVAL`], say). Ends if the store can't be read.
    pub fn state_changes(
        &self,
        interval: Duration,
    ) -> Result<impl Stream<Item = ()> + Send + 'static> {
        let watcher = self.store.watcher()?;
        Ok(watcher
            .changes(interval)
            .take_while(|r| futures::future::ready(r.is_ok()))
            .map(drop))
    }
}

#[cfg(test)]
pub(crate) mod tests;
