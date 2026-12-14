//! The secrets an environment's modules declare as minted, one of each per environment, and
//! the keyrings of the keys they seal under.
//!
//! A module declares the secrets it reads (`Provides::secrets`). Some are `minted`: the
//! launcher may generate the value once and keep it. A server that encrypts what it stores
//! under a key from a variable, say, refuses to start without one. In a container, trestle
//! passes such a variable through from Compose's process environment by name and never
//! renders it.
//!
//! So on the first start of a revision whose plan declares one, the host mints it: 32 bytes
//! from the OS CSPRNG, base64, in the front end's [`SecretSink`] (the CLI's keychain) under
//! `<environment id>/<VAR>`. The environment's local vars on this machine hold only a
//! reference, so every front end on the machine uses the same value. Local vars and not the
//! environment's: on a team's shared store the environment's vars reach every colleague's
//! machine, whose keychain lacks this key. An environment that already holds a reference in
//! its environment vars keeps it there. When the sink refuses, the start fails: there is no
//! fallback.
//!
//! A module hosted elsewhere (a Neon Function) declares nothing here: its key is on its
//! deployment.
//!
//! # Keyrings
//!
//! A module may instead seal through the secret server's key service, under a key it names
//! (`Provides::keys`), and never see a key-encryption key. The secret server reads the key's
//! keyring (versions, the active one, aliases) from a variable only its launch environment
//! has, `TRESTLE_KEYRING_<MODULE>__<KEY>`. Before a start, each key the revision seals under
//! gets a keyring ([`ensure_keyrings`]):
//!
//! - imported, once, from the variable the module sealed under before
//!   (`Provides::key_imports`), so what it sealed still opens. That variable is kept: it is
//!   version 1's only other copy;
//! - generated, when there is nothing to import and no earlier instance of the environment
//!   ran a revision that seals under the key, so nothing can be sealed yet;
//! - otherwise, the start fails: a new keyring would leave what was sealed unreadable.
//!
//! The keyring goes to the sink, and the environment's vars hold the reference, where
//! `trestle key` reads it. On a team's store no keyring is written and such a revision doesn't
//! start (trestle#471): the environment's vars reach every colleague's machine, whose
//! keychain would hold a different keyring for the same data.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use olai_stack_runtime::{Keyring, SecretProviders, SecretValue, kek_id};
use olai_stack_state::{EnvironmentId, SecretRef, Store, VarScope, VarSet, VarValue};
use olai_stack_topology::{DeclaredSecret, KeyImport, ModuleId, Plan};

use super::Error;
use crate::neon::SecretSink;

/// The variable MLflow derives the key that seals its AI Gateway secrets from.
pub const MLFLOW_PASSPHRASE_VAR: &str = "MLFLOW_CRYPTO_KEK_PASSPHRASE";

/// The passphrase trestle's `mlflow` module hard-coded before it declared
/// [`MLFLOW_PASSPHRASE_VAR`] (olai-stack-topology 0.0.21 and older). An environment whose
/// MLflow ran under it gets it as its minted value, so the keys MLflow stored keep
/// decrypting.
pub const LEGACY_MLFLOW_PASSPHRASE: &str = "lakehouse-dev-kek";

/// MLflow's env file in an instance's tree, where olai-stack-topology 0.0.21 and older set
/// [`MLFLOW_PASSPHRASE_VAR`] to [`LEGACY_MLFLOW_PASSPHRASE`].
pub(super) const LEGACY_MLFLOW_ENV_FILE: &str = "modules/mlflow/.env/mlflow.env";

/// The secrets `plan` declares as minted.
pub fn minted(plan: &Plan) -> Vec<DeclaredSecret> {
    plan.declared_secrets()
        .into_iter()
        .filter(|s| s.minted)
        .collect()
}

/// The keychain key `prefix`'s `var` is stored under, as `trestle var set --secret` names it
/// (`<environment id>/<VAR>` for an environment's own vars).
pub fn keychain_key(prefix: &str, var: &str) -> String {
    format!("{prefix}/{var}")
}

/// The keychain key `env`'s `var` is stored under.
pub fn secret_key(env: &EnvironmentId, var: &str) -> String {
    keychain_key(&env.0, var)
}

/// What to mint a secret as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seed {
    /// 32 random bytes, base64.
    Random,
    /// A value fixed by an older release, which data already depends on.
    Legacy(&'static str),
}

/// The `secrets` nothing sets for `env`: no variable in the environment, its workspace or
/// this machine's local vars (set by hand, or by an earlier start), and nothing in this
/// process's environment (as `trestle up` lets one pass a value). Only these need minting.
pub fn unset(
    store: &Store,
    env: &EnvironmentId,
    secrets: &[DeclaredSecret],
) -> Result<Vec<DeclaredSecret>, Error> {
    let environment = store.environment(env)?;
    let workspace = store.workspace_by_id(&environment.workspace)?;
    let local = store.local_vars(env)?;
    Ok(secrets
        .iter()
        .filter(|secret| {
            let name = secret.name.as_str();
            ![&environment.vars, &workspace.vars, &local]
                .iter()
                .any(|vars| vars.get(name).is_some())
                && !std::env::var_os(name).is_some_and(|v| !v.is_empty())
        })
        .cloned()
        .collect())
}

/// Give `env` each of `secrets` it has no variable for (set by hand, in the environment, the
/// workspace or this machine's local vars, or by an earlier start) and this process's
/// environment doesn't set: mint the value `seed`
/// picks into `sink` and set the local variable to a reference to it. Returns the names it
/// minted.
pub fn ensure_minted(
    store: &Store,
    env: &EnvironmentId,
    sink: &dyn SecretSink,
    secrets: &[DeclaredSecret],
    seed: impl Fn(&str) -> Seed,
) -> Result<Vec<String>, Error> {
    let mut minted = Vec::new();
    for secret in unset(store, env, secrets)? {
        let name = secret.name.as_str();
        let value = match seed(name) {
            Seed::Random => random_value(name)?,
            Seed::Legacy(value) => value.to_owned(),
        };
        let key = secret_key(env, name);
        sink.set(&key, &value).map_err(|message| Error::Other {
            message: format!("the keychain refused {name}: {message}"),
        })?;
        let reference = VarValue::Secret(SecretRef {
            provider: sink.provider().to_owned(),
            key,
        });
        store.modify_vars(&VarScope::Local(env.clone()), |vars| {
            // Another writer set it in the meantime: keep theirs.
            if vars.get(name).is_none() {
                vars.set(name, reference);
            }
            Ok::<_, Error>(())
        })?;
        minted.push(name.to_owned());
    }
    Ok(minted)
}

fn random_value(name: &str) -> Result<String, Error> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| Error::Other {
        message: format!("no randomness for {name}: {e}"),
    })?;
    Ok(STANDARD.encode(bytes))
}

/// A key a revision's modules seal under through the secret server
/// ([Keyrings](self#keyrings)).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SealingKey {
    /// `<module>/<key>`, as `trestle key` names it.
    pub name: String,
    /// The variable holding its keyring.
    pub var: String,
    /// Where its first version comes from, when its module says.
    pub import: Option<KeyImport>,
}

/// The keys `plan` seals under.
pub fn sealing_keys(plan: &Plan) -> Vec<SealingKey> {
    plan.egress
        .iter()
        .flat_map(|e| e.keys())
        .map(|(module, key): (&ModuleId, _)| SealingKey {
            name: format!("{module}/{}", key.name),
            var: key.env.clone(),
            import: key.import.clone(),
        })
        .collect()
}

/// Give `env` a keyring for each of `keys` it has none for ([Keyrings](self#keyrings)):
/// imported from the key's old variable when that resolves (through `providers`, or this
/// process's environment), else generated when `sealed_before` says no earlier instance
/// sealed under it. The keyring goes into `sink` and the environment's vars hold a reference
/// to it. Returns what it did, a line per key, for the front end to show.
///
/// Refuses on a team's store (`shared`), whose environment vars would share the reference
/// with machines that lack the keyring.
pub fn ensure_keyrings(
    store: &Store,
    env: &EnvironmentId,
    sink: &dyn SecretSink,
    providers: &SecretProviders,
    keys: &[SealingKey],
    shared: bool,
    sealed_before: impl Fn(&SealingKey) -> bool,
) -> Result<Vec<String>, Error> {
    let environment = store.environment(env)?;
    let workspace = store.workspace_by_id(&environment.workspace)?;
    let local = store.local_vars(env)?;
    let missing: Vec<&SealingKey> = keys
        .iter()
        .filter(|k| {
            ![&environment.vars, &workspace.vars, &local]
                .iter()
                .any(|vars| vars.get(&k.var).is_some())
        })
        .collect();
    if missing.is_empty() {
        return Ok(Vec::new());
    }
    let label = format!("{}/{}", workspace.name, environment.name);
    if shared {
        let names: Vec<String> = missing.iter().map(|k| format!("`{}`", k.name)).collect();
        return Err(Error::Other {
            message: format!(
                "{} seals under {}, whose keyring a team's state can't hold yet: keyrings live \
                 in one machine's keychain, so each machine would hold a different one for the \
                 same sealed data. Run it on this machine's own state \
                 (https://github.com/open-lakehouse/trestle/issues/471)",
                label,
                names.join(", ")
            ),
        });
    }
    let mut done = Vec::new();
    for key in missing {
        let imported = match &key.import {
            Some(import) => lookup(
                [&environment.vars, &workspace.vars, &local],
                providers,
                &import.from,
            )?
            .map(|value| (import, value)),
            None => None,
        };
        let (ring, line) = match imported {
            Some((import, value)) => {
                let ring =
                    Keyring::import(value.expose(), import.alias.as_deref()).map_err(|e| {
                        Error::Other {
                            message: format!("importing {} for {}: {e}", import.from, key.name),
                        }
                    })?;
                let alias = import
                    .alias
                    .as_deref()
                    .map(|a| format!(" (alias {a})"))
                    .unwrap_or_default();
                let line = format!(
                    "imported `{0}` as {1}{alias} for {2} on {3}, once: from now on its keyring \
                     is used, and `{0}` is no longer read",
                    import.from,
                    kek_id(key_of(&key.name), 1),
                    key.name,
                    label,
                );
                (ring, line)
            }
            None if !sealed_before(key) => {
                let ring = Keyring::generate().map_err(|e| Error::Other {
                    message: format!("a keyring for {}: {e}", key.name),
                })?;
                (ring, format!("made a keyring for {} on {label}", key.name))
            }
            None => {
                let rotate = format!("`trestle key rotate {label} {}`", key.name);
                let message = match &key.import {
                    Some(import) => {
                        let alias = import
                            .alias
                            .as_deref()
                            .map(|a| format!(" --alias {a}"))
                            .unwrap_or_default();
                        format!(
                            "{0} has no keyring on {label}, and `{1}`, which {2} sealed under \
                             before, is set neither on it nor in this process's environment: \
                             starting on a new keyring would leave what it sealed unreadable. \
                             Set `{1}` again and start it (or `trestle key import {label} {0} \
                             --from {1}{alias}`); if nothing was sealed, {rotate} makes one",
                            key.name,
                            import.from,
                            module_of(&key.name),
                        )
                    }
                    None => format!(
                        "{} has no keyring on {label}, and an earlier instance may have sealed \
                         under it: starting on a new keyring would leave that unreadable. \
                         Restore it, or, if nothing was sealed, {rotate} makes one",
                        key.name
                    ),
                };
                return Err(Error::Other { message });
            }
        };
        write(store, env, sink, providers, &key.var, &ring)?;
        done.push(line);
    }
    Ok(done)
}

/// `<module>` of `<module>/<key>`.
fn module_of(name: &str) -> &str {
    name.split_once('/').map_or(name, |(module, _)| module)
}

/// `<key>` of `<module>/<key>`.
fn key_of(name: &str) -> &str {
    name.rsplit_once('/').map_or(name, |(_, key)| key)
}

/// `var`'s value in the first of `layers` that sets it, else in this process's environment.
fn lookup(
    layers: [&VarSet; 3],
    providers: &SecretProviders,
    var: &str,
) -> Result<Option<SecretValue>, Error> {
    match layers.iter().find_map(|vars| vars.get(var)) {
        Some(VarValue::Secret(r)) => providers.resolve(r).map(Some).map_err(|e| Error::Other {
            message: format!("reading {var}: {e}"),
        }),
        Some(VarValue::Literal(v)) => Ok(Some(SecretValue::new(v.clone()))),
        None => Ok(std::env::var(var)
            .ok()
            .filter(|v| !v.is_empty())
            .map(SecretValue::new)),
    }
}

/// Keep `ring` in `sink` under `env`'s key for `var`, reference it from the environment's
/// vars, and read it back: what was written must be what is stored.
fn write(
    store: &Store,
    env: &EnvironmentId,
    sink: &dyn SecretSink,
    providers: &SecretProviders,
    var: &str,
    ring: &Keyring,
) -> Result<(), Error> {
    let key = secret_key(env, var);
    sink.set(&key, ring.to_secret().expose())
        .map_err(|message| Error::Other {
            message: format!("the keychain refused {var}: {message}"),
        })?;
    let reference = SecretRef {
        provider: sink.provider().to_owned(),
        key,
    };
    store.modify_vars(&VarScope::Environment(env.clone()), |vars| {
        if vars.get(var).is_none() {
            vars.set(var, VarValue::Secret(reference.clone()));
        }
        Ok::<_, Error>(())
    })?;
    let stored = match store.environment(env)?.vars.get(var) {
        Some(VarValue::Secret(r)) => providers.resolve(r).ok(),
        _ => None,
    };
    match stored.map(|v| Keyring::from_json(v.expose())) {
        Some(Ok(back)) if &back == ring => Ok(()),
        _ => Err(Error::Other {
            message: format!(
                "the keyring {var} read back differs from what was written; check the keychain \
                 entry before starting again"
            ),
        }),
    }
}
