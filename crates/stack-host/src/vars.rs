//! An environment's variables, as `trestle var` and an editor set them, and an instance's
//! effective environment, as a view shows it.
//!
//! The var sets, written through [`Store::modify_vars`] (one write transaction, so a
//! concurrent writer's change to another key survives):
//!
//! - the **workspace**'s, which every environment of it inherits;
//! - the **environment**'s, shared with the team when the environment is on a team's store;
//! - the **draft**'s, which the next commit freezes into its revision (a committed revision's
//!   vars never change);
//! - this machine's **local** vars for the environment (`trestle var set --local`), kept in
//!   this machine's `state.db` whichever store holds the environment;
//! - an **instance**'s overrides ([`Store::set_overrides`]).
//!
//! Any value can be a secret: the value goes to the host's secret sink (the keychain,
//! [`Host::with_secrets`]), the var set holds only a [`SecretRef`] to it, under a key built
//! from ids ([`VarTarget`]'s scopes), so a rename never makes two scopes share keys. On a
//! team's store a secret goes to this machine's local vars, and a workspace or draft secret is
//! refused ([`VarTarget::for_secret`]): no colleague's keychain holds it. Every front end gets
//! the same rules: a keyring (`TRESTLE_KEYRING_*`, which only `trestle key` writes) is refused,
//! a keychain key something else refers to is refused, and a secret dropped is forgotten
//! unless something still refers to it (a committed revision, an instance's overrides).
//!
//! The effective view ([`Host::effective_view`]) is [`Host::effective_env`] masked, the same
//! resolution the launch uses, with each layer named as `trestle env show --effective` names
//! it ([`layer_name`]).

use olai_stack_runtime::neon::{NEON_SOURCE, NeonBinding};
use olai_stack_runtime::{EffectiveEnv, Layer};
use olai_stack_state::{
    Environment, EnvironmentId, Instance, InstanceId, SecretRef, Store, VarScope, VarSet, VarValue,
    Workspace, WorkspaceId,
};
use serde::{Deserialize, Serialize};

use crate::Host;
use crate::neon::SecretSink;
use crate::run::RunError;
use crate::state::StateError;

type Result<T, E = StateError> = std::result::Result<T, E>;

/// The keychain provider secrets are kept under.
pub const KEYCHAIN: &str = "keychain";

/// The prefix of a keyring's variable (`TRESTLE_KEYRING_<MODULE>__<KEY>`).
const KEYRING_PREFIX: &str = "TRESTLE_KEYRING_";

/// The var set an edit goes to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(
    tag = "scope",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum VarTarget {
    Workspace {
        workspace: String,
    },
    Environment {
        environment: String,
    },
    /// The draft: the next revision's vars.
    Draft {
        environment: String,
    },
    /// This machine's own vars for the environment.
    Local {
        environment: String,
    },
    /// An instance's overrides.
    Instance {
        instance: String,
    },
}

/// What an edit sets a variable to. A secret's value goes to the secret sink only.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(tag = "kind", content = "value", rename_all = "camelCase")]
pub enum VarInput {
    Literal(String),
    Secret(String),
}

impl std::fmt::Debug for VarInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VarInput::Literal(v) => f.debug_tuple("Literal").field(v).finish(),
            VarInput::Secret(_) => f.write_str("Secret(<redacted>)"),
        }
    }
}

/// Where a secret goes on a team's store ([`Host::set_vars`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SecretRoute {
    /// As [`VarTarget::for_secret`] routes it: an environment's to this machine's local vars,
    /// a workspace's or draft's refused.
    #[default]
    Auto,
    /// Where the target says, even on a team's store (`trestle var set --shared`): every
    /// colleague then needs a keychain entry under the same key.
    AsGiven,
}

/// A variable as the editors show it: a literal's value, a secret's reference
/// (`keychain:<key>`), never a secret's value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct VarEntry {
    pub key: String,
    pub secret: bool,
    /// The literal, or the secret's `provider:key`.
    pub value: String,
}

/// A committed revision's vars, read-only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct RevisionVars {
    pub number: u32,
    pub vars: Vec<VarEntry>,
}

/// An instance's overrides.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct InstanceVars {
    pub id: String,
    pub revision: u32,
    pub vars: Vec<VarEntry>,
}

/// Every var set of an environment the editors show.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct VarsView {
    pub workspace_id: String,
    pub environment_id: String,
    pub workspace: Vec<VarEntry>,
    pub environment: Vec<VarEntry>,
    pub draft: Vec<VarEntry>,
    pub local: Vec<VarEntry>,
    /// The head revision's, if one was committed.
    pub revision: Option<RevisionVars>,
    /// The asked-for instance's overrides.
    pub instance: Option<InstanceVars>,
    /// Whether the environment is on a team's store: its environment, draft and workspace
    /// vars reach every colleague's machine, its local vars don't.
    pub shared: bool,
}

/// The entries of `vars`, by key.
pub fn entries(vars: &VarSet) -> Vec<VarEntry> {
    vars.0
        .iter()
        .map(|(key, value)| match value {
            VarValue::Literal(v) => VarEntry {
                key: key.clone(),
                secret: false,
                value: v.clone(),
            },
            VarValue::Secret(r) => VarEntry {
                key: key.clone(),
                secret: true,
                value: reference(r),
            },
        })
        .collect()
}

/// How a secret's reference shows: `provider:key`.
pub fn reference(r: &SecretRef) -> String {
    format!("{}:{}", r.provider, r.key)
}

/// The keychain key of variable `var` in the scope keyed `prefix`, as `trestle var set
/// --secret` names it.
pub fn keychain_key(prefix: &str, var: &str) -> String {
    format!("{prefix}/{var}")
}

/// Refuse `key` unless it is a variable name: letters, digits and `_`, not starting with a
/// digit.
pub fn check_key(key: &str) -> Result<()> {
    let mut chars = key.chars();
    let valid = matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    if valid {
        Ok(())
    } else {
        Err(StateError::Invalid {
            message: format!(
                "`{key}` is not a variable name (letters, digits and `_`, not starting with a digit)"
            ),
        })
    }
}

/// Whether `var` holds a keyring (`TRESTLE_KEYRING_<MODULE>__<KEY>`), which only `trestle
/// key` writes: keyrings are add-only.
pub fn is_keyring_var(var: &str) -> bool {
    var.starts_with(KEYRING_PREFIX)
}

fn refuse_keyring(key: &str) -> Result<()> {
    if is_keyring_var(key) {
        return Err(StateError::Invalid {
            message: format!(
                "`{key}` holds a keyring, which only `trestle key` changes: keyrings are add-only"
            ),
        });
    }
    Ok(())
}

/// `refs` split into those to forget and the keyrings among them, which are kept: a keyring's
/// material may still decrypt data elsewhere.
pub fn keep_keyrings(refs: Vec<SecretRef>) -> (Vec<SecretRef>, Vec<SecretRef>) {
    refs.into_iter().partition(|r| {
        !r.key
            .rsplit_once('/')
            .is_some_and(|(_, var)| is_keyring_var(var))
    })
}

/// Where a target's vars are: a store scope, or an instance's overrides.
enum Resolved {
    Scope(VarScope),
    Instance(InstanceId),
}

impl VarTarget {
    /// The workspace the target belongs to.
    fn workspace(&self, store: &Store) -> Result<Workspace> {
        let env = |id: &str| store.environment(&EnvironmentId(id.to_owned()));
        let ws = match self {
            VarTarget::Workspace { workspace } => WorkspaceId(workspace.clone()),
            VarTarget::Environment { environment }
            | VarTarget::Draft { environment }
            | VarTarget::Local { environment } => env(environment)?.workspace,
            VarTarget::Instance { instance } => {
                let instance = store.instance(&InstanceId(instance.clone()))?;
                store.environment(&instance.environment)?.workspace
            }
        };
        Ok(store.workspace_by_id(&ws)?)
    }

    /// The var set, and the prefix of its secrets' keychain keys, built from ids so a rename
    /// never makes two scopes share keys: `<workspace id>`, `<environment id>`, `<environment
    /// id>@r<next>` for the draft (each revision's secrets keep keys of their own, so editing
    /// the draft never changes what a committed revision resolves to), `<environment
    /// id>@local`, `<instance id>@instance`.
    fn prefix(&self, store: &Store) -> Result<(Resolved, String)> {
        let env = |id: &str| store.environment(&EnvironmentId(id.to_owned()));
        Ok(match self {
            VarTarget::Workspace { workspace } => {
                let ws = store.workspace_by_id(&WorkspaceId(workspace.clone()))?;
                let prefix = ws.id.0.clone();
                (Resolved::Scope(VarScope::Workspace(ws.id)), prefix)
            }
            VarTarget::Environment { environment } => {
                let env = env(environment)?;
                let prefix = env.id.0.clone();
                (Resolved::Scope(VarScope::Environment(env.id)), prefix)
            }
            VarTarget::Draft { environment } => {
                let env = env(environment)?;
                let next = env.head.unwrap_or(0) + 1;
                let prefix = format!("{}@r{next}", env.id);
                (Resolved::Scope(VarScope::Draft(env.id)), prefix)
            }
            VarTarget::Local { environment } => {
                let env = env(environment)?;
                let prefix = format!("{}@local", env.id);
                (Resolved::Scope(VarScope::Local(env.id)), prefix)
            }
            VarTarget::Instance { instance } => {
                let instance = store.instance(&InstanceId(instance.clone()))?;
                let prefix = format!("{}@instance", instance.id);
                (Resolved::Instance(instance.id), prefix)
            }
        })
    }

    /// Where a secret for this target goes on a store that is `shared` (a team's): an
    /// environment's goes to this machine's local vars, a workspace's or draft's is refused (no
    /// colleague could resolve it), an instance's stays (instances are this machine's).
    pub fn for_secret(self, shared: bool) -> Result<VarTarget> {
        if !shared {
            return Ok(self);
        }
        match self {
            VarTarget::Environment { environment } => Ok(VarTarget::Local { environment }),
            VarTarget::Workspace { .. } | VarTarget::Draft { .. } => Err(StateError::Invalid {
                message: "a secret here would be shared with the team, whose keychains don't \
                          hold it: set it on the environment (kept on this machine)"
                    .into(),
            }),
            other => Ok(other),
        }
    }
}

/// Every keychain reference in `vars`.
pub fn keychain_refs(vars: &VarSet) -> impl Iterator<Item = &SecretRef> {
    vars.0.values().filter_map(|v| match v {
        VarValue::Secret(r) if r.provider == KEYCHAIN => Some(r),
        _ => None,
    })
}

/// Every keychain reference the workspace holds: its vars, and each environment's
/// ([`environment_refs`]).
pub fn workspace_refs(store: &Store, ws: &Workspace) -> Result<Vec<SecretRef>> {
    let mut refs: Vec<SecretRef> = keychain_refs(&ws.vars).cloned().collect();
    for env in store.environments(&ws.id)? {
        refs.extend(environment_refs(store, &env)?);
    }
    refs.sort();
    refs.dedup();
    Ok(refs)
}

/// Every keychain reference the environment holds: its own vars, this machine's, its
/// draft's, every revision's, its instances' overrides.
pub fn environment_refs(store: &Store, env: &Environment) -> Result<Vec<SecretRef>> {
    let local = store.local_vars(&env.id)?;
    let mut refs: Vec<SecretRef> = keychain_refs(&env.vars)
        .chain(keychain_refs(&local))
        .chain(keychain_refs(&env.draft.vars))
        .cloned()
        .collect();
    for rev in store.revisions(&env.id)? {
        refs.extend(keychain_refs(rev.vars()).cloned());
    }
    for instance in store.instances_of(&env.id)? {
        refs.extend(keychain_refs(&instance.overrides).cloned());
    }
    refs.sort();
    refs.dedup();
    Ok(refs)
}

/// `key`'s value in `scope` now.
fn current(store: &Store, scope: &Resolved, key: &str) -> Result<Option<VarValue>> {
    Ok(match scope {
        Resolved::Scope(VarScope::Workspace(id)) => {
            store.workspace_by_id(id)?.vars.get(key).cloned()
        }
        Resolved::Scope(VarScope::Environment(id)) => store.environment(id)?.vars.get(key).cloned(),
        Resolved::Scope(VarScope::Draft(id)) => store.environment(id)?.draft.vars.get(key).cloned(),
        Resolved::Scope(VarScope::Local(id)) => store.local_vars(id)?.get(key).cloned(),
        Resolved::Instance(id) => store.instance(id)?.overrides.get(key).cloned(),
    })
}

/// Apply `changes` (a key and its new value, `None` to unset) to `scope` in one write; the
/// values each replaced, in order.
fn write(
    store: &Store,
    scope: &Resolved,
    changes: &[(String, Option<VarValue>)],
) -> Result<Vec<Option<VarValue>>> {
    let apply = |vars: &mut VarSet| -> Vec<Option<VarValue>> {
        changes
            .iter()
            .map(|(key, value)| match value.clone() {
                Some(v) => {
                    let old = vars.remove(key);
                    vars.set(key, v);
                    old
                }
                None => vars.remove(key),
            })
            .collect()
    };
    match scope {
        Resolved::Scope(scope) => {
            let mut old = Vec::new();
            store.modify_vars(scope, |vars| {
                old = apply(vars);
                Ok::<_, StateError>(())
            })?;
            Ok(old)
        }
        Resolved::Instance(id) => {
            let Instance { mut overrides, .. } = store.instance(id)?;
            let old = apply(&mut overrides);
            store.set_overrides(id, &overrides)?;
            Ok(old)
        }
    }
}

/// A layer, as the view shows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct LayerRef {
    /// As `trestle env show --effective` names it ([`layer_name`]).
    pub name: String,
    /// For showing: the name, or what a source is (`Neon branch main`).
    pub label: String,
}

/// One variable of an instance's effective environment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct EffectiveEntry {
    pub key: String,
    /// The value, or [`MASK`](olai_stack_runtime::MASK) for a secret.
    pub value: String,
    pub secret: bool,
    /// A secret's reference (`keychain:<key>`), when a var set holds it.
    pub reference: Option<String>,
    /// The layer that set it.
    pub layer: LayerRef,
    /// The lower layers that set it too, lowest first.
    pub shadowed: Vec<LayerRef>,
}

/// An instance's effective environment from the host's vantage, secrets masked.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct EffectiveView {
    pub instance: String,
    pub revision: u32,
    /// By key.
    pub entries: Vec<EffectiveEntry>,
    /// The entries as a dotenv file, secrets masked ([`dotenv`]).
    pub dotenv: String,
}

/// `layer` as `trestle env show --effective` names it.
pub fn layer_name(layer: &Layer) -> String {
    match layer {
        Layer::CatalogDefaults => "catalog defaults".into(),
        Layer::RevisionManifest => "revision manifest".into(),
        Layer::Placement => "placement".into(),
        Layer::ClientEnv => "client env".into(),
        Layer::WorkspaceVars => "workspace vars".into(),
        Layer::EnvironmentVars => "environment vars".into(),
        Layer::RevisionVars => "revision vars".into(),
        Layer::LocalVars => "local vars".into(),
        Layer::Source(name) => format!("source:{name}"),
        Layer::InstanceOverrides => "instance overrides".into(),
    }
}

/// The layers' names in resolution order, lowest first (`source:<name>` stands for each
/// source, in the order the instance binds them): a view's legend.
pub const LAYER_ORDER: [&str; 10] = [
    "catalog defaults",
    "revision manifest",
    "placement",
    "client env",
    "workspace vars",
    "environment vars",
    "revision vars",
    "local vars",
    "source:<name>",
    "instance overrides",
];

/// What a source is, from the instance's binding to it: the Neon branch, the Databricks
/// profile.
fn source_label(instance: &Instance, name: &str) -> Option<String> {
    let config = &instance.sources.iter().find(|b| b.name == name)?.config;
    match name {
        NEON_SOURCE => {
            let binding: NeonBinding = serde_json::from_value(config.clone()).ok()?;
            let branch = if binding.branch_name.is_empty() {
                binding.branch
            } else {
                binding.branch_name
            };
            Some(format!("Neon branch {branch}"))
        }
        #[cfg(feature = "token-endpoint")]
        crate::token_endpoint::SOURCE => {
            let profile = config.get("profile")?.as_str()?;
            Some(format!("Databricks profile {profile}"))
        }
        _ => None,
    }
}

/// The view of `instance`'s effective environment `env`. A secret a var set holds shows its
/// reference; a source's credential (a Neon branch's password) only its mask. `env`'s values
/// stay here: only [`EffectiveEnv::masked`] reaches the view.
pub fn effective_view(
    store: &Store,
    instance: &Instance,
    env: &EffectiveEnv,
) -> Result<EffectiveView> {
    let environment = store.environment(&instance.environment)?;
    let ws = store.workspace_by_id(&environment.workspace)?;
    let revision = store.revision(&environment.id, instance.revision)?;
    let local = store.local_vars(&environment.id)?;
    let layer = |layer: &Layer| {
        let name = layer_name(layer);
        let label = match layer {
            Layer::Source(source) => source_label(instance, source).unwrap_or_else(|| name.clone()),
            _ => name.clone(),
        };
        LayerRef { name, label }
    };
    let set_of = |layer: &Layer| -> Option<&VarSet> {
        match layer {
            Layer::WorkspaceVars => Some(&ws.vars),
            Layer::EnvironmentVars => Some(&environment.vars),
            Layer::RevisionVars => Some(revision.vars()),
            Layer::LocalVars => Some(&local),
            Layer::InstanceOverrides => Some(&instance.overrides),
            _ => None,
        }
    };
    let entries: Vec<EffectiveEntry> = env
        .masked()
        .into_iter()
        .map(|(key, var)| {
            let reference = match set_of(&var.provenance).and_then(|vars| vars.get(&key)) {
                Some(VarValue::Secret(r)) if var.secret => Some(reference(r)),
                _ => None,
            };
            EffectiveEntry {
                layer: layer(&var.provenance),
                shadowed: var.shadowed.iter().map(layer).collect(),
                key,
                value: var.value,
                secret: var.secret,
                reference,
            }
        })
        .collect();
    let header = format!(
        "{}/{}@{} ({}), from the host; secrets masked",
        ws.name, environment.name, instance.revision, instance.id
    );
    Ok(EffectiveView {
        instance: instance.id.0.clone(),
        revision: instance.revision,
        dotenv: dotenv(&header, &entries),
        entries,
    })
}

/// `entries` as a dotenv file under a `# header` comment, one `KEY=value` line each (a
/// secret's value is its mask), each line after a comment naming its layer. Values with
/// spaces, quotes, `#` or line breaks are double-quoted.
pub fn dotenv(header: &str, entries: &[EffectiveEntry]) -> String {
    let mut out = format!("# {header}\n");
    for e in entries {
        out.push_str(&format!(
            "# {}\n{}={}\n",
            e.layer.label,
            e.key,
            quote(&e.value)
        ));
    }
    out
}

fn quote(value: &str) -> String {
    let plain = !value.is_empty()
        && value
            .chars()
            .all(|c| !c.is_whitespace() && !matches!(c, '"' | '\'' | '#' | '\\' | '$' | '`'));
    if plain || value.is_empty() {
        return value.to_owned();
    }
    let mut out = String::from('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '$' => out.push_str("\\$"),
            '`' => out.push_str("\\`"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The variables (see the [module docs](self)).
impl Host {
    fn secret_sink(&self) -> Option<&dyn SecretSink> {
        self.run.secrets.as_deref()
    }

    /// Whether the store is a team's (an attached store): what the environment, draft and
    /// workspace vars hold reaches every colleague's machine.
    pub fn is_shared(&self) -> bool {
        self.store.attachment_id().is_some()
    }

    /// The var sets of environment `id`, and the overrides of `instance` (one of its).
    pub fn vars(&self, id: &str, instance: Option<&str>) -> Result<VarsView> {
        let store = &self.store;
        let env = store.environment(&EnvironmentId(id.to_owned()))?;
        let ws = store.workspace_by_id(&env.workspace)?;
        let revision = match env.head {
            Some(head) => {
                let rev = store.revision(&env.id, head)?;
                Some(RevisionVars {
                    number: head,
                    vars: entries(rev.vars()),
                })
            }
            None => None,
        };
        let instance = match instance {
            Some(i) => {
                let i = store.instance(&InstanceId(i.to_owned()))?;
                if i.environment != env.id {
                    return Err(StateError::Invalid {
                        message: format!("instance {} isn't one of {}", i.id, env.name),
                    });
                }
                Some(InstanceVars {
                    id: i.id.0.clone(),
                    revision: i.revision,
                    vars: entries(&i.overrides),
                })
            }
            None => None,
        };
        Ok(VarsView {
            workspace_id: ws.id.0.clone(),
            environment_id: env.id.0.clone(),
            workspace: entries(&ws.vars),
            environment: entries(&env.vars),
            draft: entries(&env.draft.vars),
            local: entries(&store.local_vars(&env.id)?),
            revision,
            instance,
            shared: self.is_shared(),
        })
    }

    /// Set `key` in `target` to `input` ([`set_vars`](Self::set_vars) with one variable).
    pub fn set_var(&self, target: VarTarget, key: &str, input: VarInput) -> Result<VarTarget> {
        self.set_vars(target, vec![(key.to_owned(), input)], SecretRoute::Auto)
    }

    /// Set each of `vars` in `target`, in one write. A secret's value goes to the host's
    /// secret sink (none: refused) under its scope's key, the var set gets its reference;
    /// with secrets on a team's store, `route` says where they go. Returns where they went (a
    /// secret on a team's environment goes to this machine's local vars). A keyring, or a
    /// keychain key something else refers to, is refused before anything is written. A
    /// secret a value replaces is forgotten unless something still refers to it.
    pub fn set_vars(
        &self,
        target: VarTarget,
        vars: Vec<(String, VarInput)>,
        route: SecretRoute,
    ) -> Result<VarTarget> {
        self.write_vars(target, vars, route, false)
    }

    /// Store keyring `var`'s material (`TRESTLE_KEYRING_<MODULE>__<KEY>`, a serialized
    /// keyring) as a secret of `target`, as [`set_vars`](Self::set_vars) stores a secret.
    /// Only a keyring writer that checks its writes are add-only (`trestle key`) should call
    /// it: it is the one way past [`set_vars`](Self::set_vars)' keyring refusal. The keychain
    /// key may be the one a start minted the keyring under (its local vars share the
    /// environment's keys), which it then writes in place.
    pub fn store_keyring(&self, target: VarTarget, var: &str, material: &str) -> Result<VarTarget> {
        if !is_keyring_var(var) {
            return Err(StateError::Invalid {
                message: format!("`{var}` isn't a keyring"),
            });
        }
        self.write_vars(
            target,
            vec![(var.to_owned(), VarInput::Secret(material.to_owned()))],
            SecretRoute::Auto,
            true,
        )
    }

    fn write_vars(
        &self,
        target: VarTarget,
        vars: Vec<(String, VarInput)>,
        route: SecretRoute,
        keyrings: bool,
    ) -> Result<VarTarget> {
        for (key, input) in &vars {
            check_key(key)?;
            if !keyrings {
                refuse_keyring(key)?;
            }
            if matches!(input, VarInput::Secret(s) if s.is_empty()) {
                return Err(StateError::Invalid {
                    message: format!("no value for the secret {key}"),
                });
            }
        }
        let store = &self.store;
        let has_secret = vars.iter().any(|(_, v)| matches!(v, VarInput::Secret(_)));
        let target = match (has_secret, route) {
            (true, SecretRoute::Auto) => target.for_secret(self.is_shared())?,
            _ => target,
        };
        let (scope, prefix) = target.prefix(store)?;
        let ws = target.workspace(store)?;
        let sink = if has_secret {
            Some(self.secret_sink().ok_or_else(|| StateError::Store {
                message: "there is no keychain to keep the secret in".into(),
            })?)
        } else {
            None
        };
        // Every value first, every refusal before the sink or the store is written.
        let in_use = if has_secret {
            workspace_refs(store, &ws)?
        } else {
            Vec::new()
        };
        let mut changes = Vec::with_capacity(vars.len());
        let mut secrets = Vec::new();
        for (key, input) in vars {
            let value = match input {
                VarInput::Literal(v) => VarValue::Literal(v),
                VarInput::Secret(secret) => {
                    let sink = sink.expect("a sink for secrets");
                    let reference = SecretRef {
                        provider: sink.provider().to_owned(),
                        key: keychain_key(&prefix, &key),
                    };
                    // The same key held under another variable or scope (a minted key, say)
                    // would change under it.
                    let current = current(store, &scope, &key)?;
                    if !keyrings
                        && current.as_ref() != Some(&VarValue::Secret(reference.clone()))
                        && in_use.contains(&reference)
                    {
                        return Err(StateError::Invalid {
                            message: format!(
                                "the keychain key {} is in use elsewhere: unset that first",
                                reference.key
                            ),
                        });
                    }
                    secrets.push((key.clone(), reference.key.clone(), secret));
                    VarValue::Secret(reference)
                }
            };
            changes.push((key, Some(value)));
        }
        if let Some(sink) = sink {
            for (key, sink_key, secret) in &secrets {
                sink.set(sink_key, secret)
                    .map_err(|message| StateError::Store {
                        message: format!("the keychain refused {key}: {message}"),
                    })?;
            }
        }
        let old = write(store, &scope, &changes)?;
        self.forget_unused(&ws, old.into_iter().flatten())?;
        Ok(target)
    }

    /// Unset `key` in `target` ([`unset_vars`](Self::unset_vars) with one key).
    pub fn unset_var(&self, target: &VarTarget, key: &str) -> Result<()> {
        self.unset_vars(target, &[key.to_owned()]).map(drop)
    }

    /// Unset each of `keys` in `target`, in one write; a secret among them is forgotten unless
    /// something still refers to it. Returns the keys that weren't set.
    pub fn unset_vars(&self, target: &VarTarget, keys: &[String]) -> Result<Vec<String>> {
        for key in keys {
            refuse_keyring(key)?;
        }
        let store = &self.store;
        let (scope, _) = target.prefix(store)?;
        let ws = target.workspace(store)?;
        let changes: Vec<(String, Option<VarValue>)> =
            keys.iter().map(|k| (k.clone(), None)).collect();
        let old = write(store, &scope, &changes)?;
        let missing = keys
            .iter()
            .zip(&old)
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| k.clone())
            .collect();
        self.forget_unused(&ws, old.into_iter().flatten())?;
        Ok(missing)
    }

    /// Delete the sink's entries of `dropped`, values just replaced or unset, unless they
    /// aren't the sink's secrets or something in the workspace still refers to them.
    fn forget_unused(
        &self,
        ws: &Workspace,
        dropped: impl IntoIterator<Item = VarValue>,
    ) -> Result<()> {
        let Some(sink) = self.secret_sink() else {
            return Ok(());
        };
        let dropped: Vec<SecretRef> = dropped
            .into_iter()
            .filter_map(|v| match v {
                VarValue::Secret(r) if r.provider == sink.provider() => Some(r),
                _ => None,
            })
            .collect();
        if dropped.is_empty() {
            return Ok(());
        }
        let used = workspace_refs(&self.store, ws)?;
        let unused = dropped.into_iter().filter(|r| !used.contains(r)).collect();
        self.forget_secrets(unused)
    }

    /// Delete `refs`' entries from the host's secret sink (those it holds).
    pub fn forget_secrets(&self, refs: Vec<SecretRef>) -> Result<()> {
        let Some(sink) = self.secret_sink() else {
            return Ok(());
        };
        for r in refs.into_iter().filter(|r| r.provider == sink.provider()) {
            sink.delete(&r.key).map_err(|message| StateError::Store {
                message: format!("the keychain kept {}: {message}", r.key),
            })?;
        }
        Ok(())
    }

    /// Delete environment `id` (refused while it has instances) and forget the secrets only
    /// it referred to, keyrings kept ([`keep_keyrings`]). Returns the keyrings kept.
    pub fn delete_environment(&self, id: &str) -> Result<Vec<SecretRef>> {
        let env = self.store.environment(&EnvironmentId(id.to_owned()))?;
        let (forget, kept) = keep_keyrings(environment_refs(&self.store, &env)?);
        self.store.delete_environment(&env.id)?;
        // What the workspace still refers to stays (another environment sharing a key).
        let ws = self.store.workspace_by_id(&env.workspace)?;
        let used = workspace_refs(&self.store, &ws)?;
        self.forget_secrets(forget.into_iter().filter(|r| !used.contains(r)).collect())?;
        Ok(kept)
    }

    /// The view of instance `instance_id`'s effective environment ([`effective_env`]
    /// masked, each layer named), as the launch resolves it.
    ///
    /// [`effective_env`]: Self::effective_env
    pub async fn effective_view(&self, instance_id: &str) -> Result<EffectiveView, RunError> {
        let env = self.effective_env(instance_id).await?;
        let other = |e: StateError| RunError::Other {
            message: e.to_string(),
        };
        let instance = self
            .store
            .instance(&InstanceId(instance_id.to_owned()))
            .map_err(|e| other(e.into()))?;
        effective_view(&self.store, &instance, &env).map_err(other)
    }
}

#[cfg(test)]
mod tests;
