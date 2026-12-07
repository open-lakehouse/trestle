//! [`Error`]: why a [`Host`](crate::Host) operation failed, the one error type at the host's
//! boundary.
//!
//! A front end switches on its [`kind`](Error::kind) (in TypeScript, on the `kind` tag of
//! the serialized error) and shows its message. The kinds say what the user can do about it:
//! fix the input, sign in, install a tool, reload a draft. They don't say which part of the
//! host failed.

use olai_stack_runtime::neon::NeonError;
use serde::Serialize;

use crate::release::ReleaseError;

/// The result of a [`Host`](crate::Host) operation.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Why a [`Host`](crate::Host) operation failed. A front end switches on its
/// [`kind`](Error::kind) (in TypeScript, on the `kind` tag of the serialized error) and shows
/// its message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, thiserror::Error)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
// The name TypeScript sees (the Rust one would shadow a global); JSON carries no type name.
#[serde(rename = "HostError")]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
#[non_exhaustive]
pub enum Error {
    /// A workspace, environment, revision, instance or branch that isn't there.
    #[error("{message}")]
    NotFound { message: String },
    /// A name already taken.
    #[error("{message}")]
    Duplicate { message: String },
    /// A request the host refuses: a bad name, a selection or a draft that doesn't plan, a
    /// choice the environment can't take, a revision the front end's start check refuses.
    #[error("{message}")]
    Invalid { message: String },
    /// Committing a draft that equals its head revision.
    #[error("nothing to commit: the draft is the same as revision {head}")]
    NoChanges { head: u32 },
    /// The draft was edited since it was read (by the CLI, another window, a colleague):
    /// nothing was written. Reload and edit again.
    #[error("{message}")]
    Conflict { message: String },
    /// Start runs a revision; the environment has none yet.
    #[error("{env} has no revision yet: commit one to start it")]
    NoRevision { env: String },
    /// The revision runs on Neon (`needs`) and the instance is bound to no branch.
    #[error("{env} runs on Neon ({needs}), but no branch was chosen")]
    NeedsBranch { env: String, needs: String },
    /// The revision runs on the Kubernetes target and the instance is bound to no kube
    /// context.
    #[error("{env} runs on Kubernetes, but no kube context was chosen")]
    NeedsKubeContext { env: String },
    /// Required secrets the plan declares are set nowhere (no variable, not in the process
    /// environment), so the stack wouldn't start.
    #[error("required secrets are not set: {}", names.join(", "))]
    MissingSecrets { names: Vec<String> },
    /// Host ports the instance needs are taken.
    #[error("ports in use: {}", ports.join(", "))]
    PortsBusy { ports: Vec<String> },
    /// A tool the operation needs isn't there: `docker` (or its daemon isn't running), `neon`,
    /// `databricks`.
    #[error("{message}")]
    Unavailable { tool: String, message: String },
    /// A tool's CLI isn't signed in: `neon`, `databricks`.
    #[error("{message}")]
    NotSignedIn { tool: String, message: String },
    /// The host was built without a Neon binding (no Neon CLI on this machine).
    #[error("this host has no Neon binding: install the Neon CLI (`neon`)")]
    NoNeon,
    /// Neither the workspace nor the front end's
    /// [`ProjectDefaults`](crate::neon::ProjectDefaults) name a Neon project.
    #[error("workspace `{workspace}` has no Neon project")]
    NoProject { workspace: String },
    /// `docker compose` failed; `output` is what it printed.
    #[error("{message}")]
    Compose { message: String, output: String },
    /// What a start on a kube context needs isn't there: the doctor's `kubectl`, `helm` or
    /// `kind`, or the context itself.
    #[error("can't run on Kubernetes: {}", problems.join("; "))]
    Toolchain { problems: Vec<String> },
    /// A kube binding doesn't fit the revision.
    #[error("{message}")]
    Kubernetes { message: String },
    /// A Neon call failed.
    #[error("{message}")]
    Neon { message: String },
    /// A Databricks CLI call failed.
    #[error("{message}")]
    Databricks { message: String },
    /// A secret couldn't be stored, read or forgotten (the keychain refused, say).
    #[error("{message}")]
    Secret { message: String },
    /// The release an environment plans or deploys from couldn't be fetched or read.
    #[error("{message}")]
    Release { message: String },
    /// A deploy step failed. The message is the whole chain of causes.
    #[error("{message}")]
    Deploy { message: String },
    /// The state store failed.
    #[error("{message}")]
    Store { message: String },
    #[error("{message}")]
    Other { message: String },
}

/// An [`Error`]'s kind, without its fields: what a Rust front end matches on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
// The name TypeScript sees (the Rust one would shadow a global); JSON carries no type name.
#[serde(rename = "HostErrorKind")]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub enum ErrorKind {
    NotFound,
    Duplicate,
    Invalid,
    NoChanges,
    Conflict,
    NoRevision,
    NeedsBranch,
    NeedsKubeContext,
    MissingSecrets,
    PortsBusy,
    Unavailable,
    NotSignedIn,
    NoNeon,
    NoProject,
    Compose,
    Toolchain,
    Kubernetes,
    Neon,
    Databricks,
    Secret,
    Release,
    Deploy,
    Store,
    Other,
}

impl Error {
    /// Its kind.
    pub fn kind(&self) -> ErrorKind {
        match self {
            Error::NotFound { .. } => ErrorKind::NotFound,
            Error::Duplicate { .. } => ErrorKind::Duplicate,
            Error::Invalid { .. } => ErrorKind::Invalid,
            Error::NoChanges { .. } => ErrorKind::NoChanges,
            Error::Conflict { .. } => ErrorKind::Conflict,
            Error::NoRevision { .. } => ErrorKind::NoRevision,
            Error::NeedsBranch { .. } => ErrorKind::NeedsBranch,
            Error::NeedsKubeContext { .. } => ErrorKind::NeedsKubeContext,
            Error::MissingSecrets { .. } => ErrorKind::MissingSecrets,
            Error::PortsBusy { .. } => ErrorKind::PortsBusy,
            Error::Unavailable { .. } => ErrorKind::Unavailable,
            Error::NotSignedIn { .. } => ErrorKind::NotSignedIn,
            Error::NoNeon => ErrorKind::NoNeon,
            Error::NoProject { .. } => ErrorKind::NoProject,
            Error::Compose { .. } => ErrorKind::Compose,
            Error::Toolchain { .. } => ErrorKind::Toolchain,
            Error::Kubernetes { .. } => ErrorKind::Kubernetes,
            Error::Neon { .. } => ErrorKind::Neon,
            Error::Databricks { .. } => ErrorKind::Databricks,
            Error::Secret { .. } => ErrorKind::Secret,
            Error::Release { .. } => ErrorKind::Release,
            Error::Deploy { .. } => ErrorKind::Deploy,
            Error::Store { .. } => ErrorKind::Store,
            Error::Other { .. } => ErrorKind::Other,
        }
    }

    pub(crate) fn invalid(message: impl Into<String>) -> Self {
        Error::Invalid {
            message: message.into(),
        }
    }

    pub(crate) fn other(message: impl std::fmt::Display) -> Self {
        Error::Other {
            message: message.to_string(),
        }
    }

    pub(crate) fn neon(message: impl Into<String>) -> Self {
        Error::Neon {
            message: message.into(),
        }
    }

    pub(crate) fn secret(message: impl Into<String>) -> Self {
        Error::Secret {
            message: message.into(),
        }
    }
}

impl From<olai_stack_state::Error> for Error {
    fn from(e: olai_stack_state::Error) -> Self {
        use olai_stack_state::Error as StoreError;
        let message = e.to_string();
        match e {
            StoreError::NotFound { .. } => Error::NotFound { message },
            StoreError::Duplicate { .. } => Error::Duplicate { message },
            StoreError::Conflict { .. } => Error::Conflict { message },
            StoreError::InvalidName(_) | StoreError::Manifest(_) | StoreError::Export(_) => {
                Error::Invalid { message }
            }
            _ => Error::Store { message },
        }
    }
}

impl From<ReleaseError> for Error {
    fn from(e: ReleaseError) -> Self {
        Error::Release {
            message: e.to_string(),
        }
    }
}

impl From<NeonError> for Error {
    fn from(e: NeonError) -> Self {
        match e {
            NeonError::NotInstalled => Error::Unavailable {
                tool: "neon".into(),
                message: e.to_string(),
            },
            NeonError::NotAuthenticated(_) => Error::NotSignedIn {
                tool: "neon".into(),
                message: e.to_string(),
            },
            e => Error::neon(e.to_string()),
        }
    }
}

impl From<crate::databricks::Error> for Error {
    fn from(e: crate::databricks::Error) -> Self {
        Error::Databricks { message: e.message }
    }
}

impl From<olai_stack_topology::projection::editor::EditorError> for Error {
    fn from(e: olai_stack_topology::projection::editor::EditorError) -> Self {
        use olai_stack_topology::projection::editor::EditorError;
        match e {
            EditorError::Input { message } | EditorError::Plan { message } => {
                Error::Invalid { message }
            }
        }
    }
}

impl From<olai_stack_runtime::InstanceError> for Error {
    fn from(e: olai_stack_runtime::InstanceError) -> Self {
        use olai_stack_runtime::InstanceError;
        match e {
            InstanceError::Engine(engine) => engine.into(),
            InstanceError::PortsBusy(busy) => Error::PortsBusy {
                ports: busy
                    .iter()
                    .map(|b| format!("{} ({})", b.port, b.owner))
                    .collect(),
            },
            InstanceError::MissingSecrets(names) => Error::MissingSecrets { names },
            other => Error::other(other),
        }
    }
}

impl From<olai_stack_runtime::Error> for Error {
    fn from(e: olai_stack_runtime::Error) -> Self {
        if e.is_unavailable() {
            return Error::Unavailable {
                tool: "docker".into(),
                message: e.to_string(),
            };
        }
        match e {
            olai_stack_runtime::Error::Failed {
                command, stderr, ..
            } => Error::Compose {
                message: format!("`{command}` failed"),
                output: stderr,
            },
            other => Error::other(other),
        }
    }
}

impl From<tokio::task::JoinError> for Error {
    fn from(e: tokio::task::JoinError) -> Self {
        Error::other(format!("a blocking task failed: {e}"))
    }
}

/// Runs `f`, which blocks (it runs a tool or fetches over the network), off the async
/// runtime's worker threads.
pub(crate) async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(f).await?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_neon_clis_failures_keep_their_kind() {
        assert_eq!(
            Error::from(NeonError::NotInstalled).kind(),
            ErrorKind::Unavailable
        );
        assert_eq!(
            Error::from(NeonError::NotAuthenticated("expired".into())).kind(),
            ErrorKind::NotSignedIn
        );
    }

    #[test]
    fn an_error_serializes_with_its_kind() {
        let e = Error::NoChanges { head: 3 };
        assert_eq!(
            serde_json::to_value(&e).unwrap(),
            serde_json::json!({"kind": "noChanges", "head": 3})
        );
        assert_eq!(
            serde_json::to_value(e.kind()).unwrap(),
            serde_json::json!("noChanges")
        );
        assert_eq!(
            serde_json::to_value(Error::NoNeon).unwrap(),
            serde_json::json!({"kind": "noNeon"})
        );
        // A Databricks CLI failure reaches a front end as `databricks`, with what it said.
        let cli = crate::testing::FakeCli::default();
        let e = Error::from(crate::databricks::list_profiles(&cli).unwrap_err());
        let Error::Databricks { message } = &e else {
            panic!("expected a Databricks error: {e:?}");
        };
        assert!(message.contains("isn't installed"), "{message}");
        assert_eq!(serde_json::to_value(&e).unwrap()["kind"], "databricks");
    }
}
