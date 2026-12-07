//! Error type for the trestle crate.

use std::path::PathBuf;

/// Result alias used throughout the trestle crate.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Top-level error for trestle operations.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("I/O error: {0}")]
    PlainIo(#[from] std::io::Error),

    #[error("YAML parse error in {path}: {source}")]
    Yaml {
        path: PathBuf,
        #[source]
        source: serde_yaml::Error,
    },

    #[error("YAML error: {0}")]
    PlainYaml(#[from] serde_yaml::Error),

    #[error("template `{name}` not found")]
    TemplateNotFound { name: String },

    #[error("component `{name}` not found")]
    ComponentNotFound { name: String },

    #[error("variable `{name}` is required but was not provided")]
    MissingVariable { name: String },

    #[error("invalid value for variable `{name}`: {reason}")]
    InvalidVariable { name: String, reason: String },

    #[error("template rendering failed in {file}: {source}")]
    Render {
        file: PathBuf,
        #[source]
        source: minijinja::Error,
    },

    #[error("template engine error: {0}")]
    PlainRender(#[from] minijinja::Error),

    #[error("manifest validation failed: {0}")]
    Manifest(String),

    #[error("component dependency cycle detected involving `{0}`")]
    DependencyCycle(String),

    #[error("git operation failed: {0}")]
    Git(String),

    #[error("output directory `{0}` already exists and is not empty")]
    OutputExists(PathBuf),

    #[error("post-init hook failed: {0}")]
    Hook(String),

    #[error("codegen error: {0}")]
    Codegen(#[from] olai_codegen::Error),

    #[error(transparent)]
    State(#[from] olai_stack_state::Error),

    #[error(transparent)]
    Instance(#[from] olai_stack_runtime::InstanceError),

    /// The environment host's runner failed (`up`, `down`, …).
    #[error("{}", run_message(.0))]
    Run(olai_stack_host::run::RunError),

    #[error(transparent)]
    Engine(#[from] olai_stack_runtime::Error),

    #[error(transparent)]
    Neon(#[from] olai_stack_runtime::neon::NeonError),

    /// An error carrying an actionable suggestion, rendered as a `try:` line.
    /// The wrapped error is the real cause; [`hint`](Error::hint) exposes the
    /// suggestion so the CLI can print it after the error chain. Display
    /// delegates to the wrapped error (the CLI peels this layer for rendering).
    #[error("{source}")]
    WithHint {
        #[source]
        source: Box<Error>,
        hint: String,
    },

    #[error("{0}")]
    Other(String),
}

impl Error {
    pub fn other(msg: impl Into<String>) -> Self {
        Self::Other(msg.into())
    }

    /// Attach an actionable suggestion to this error. Rendered by the CLI as a
    /// `try: <hint>` line after the `caused by:` chain.
    pub fn with_hint(self, hint: impl Into<String>) -> Self {
        Self::WithHint {
            source: Box::new(self),
            hint: hint.into(),
        }
    }

    /// The actionable suggestion attached via [`with_hint`](Error::with_hint),
    /// if any.
    pub fn hint(&self) -> Option<&str> {
        match self {
            Self::WithHint { hint, .. } => Some(hint),
            _ => None,
        }
    }

    pub fn io_at(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }

    pub fn yaml_at(path: impl Into<PathBuf>, source: serde_yaml::Error) -> Self {
        Self::Yaml {
            path: path.into(),
            source,
        }
    }

    /// A failed interactive prompt (a terminal read or write error from `cliclack`).
    pub fn prompt(source: std::io::Error) -> Self {
        Self::other(format!("prompt failed: {source}"))
    }
}

/// `e` as one message: with what Compose printed, when it failed.
fn run_message(e: &olai_stack_host::run::RunError) -> String {
    match e {
        olai_stack_host::run::RunError::Compose { message, output }
            if !output.trim().is_empty() =>
        {
            format!("{message}: {}", output.trim_end())
        }
        e => e.to_string(),
    }
}

// Not `#[from]`: that would make the runner's error the source too, and the CLI print it twice.
impl From<olai_stack_host::models::Error> for Error {
    fn from(e: olai_stack_host::models::Error) -> Self {
        match e {
            olai_stack_host::models::Error::State(e) => Error::State(e),
            olai_stack_host::models::Error::Invalid(message) => Error::Other(message),
        }
    }
}

impl From<olai_stack_host::state::StateError> for Error {
    fn from(e: olai_stack_host::state::StateError) -> Self {
        Error::Other(e.to_string())
    }
}

impl From<olai_stack_host::planner::PlanError> for Error {
    fn from(e: olai_stack_host::planner::PlanError) -> Self {
        Error::Other(e.to_string())
    }
}

impl From<olai_stack_host::run::RunError> for Error {
    fn from(e: olai_stack_host::run::RunError) -> Self {
        Error::Run(e)
    }
}
