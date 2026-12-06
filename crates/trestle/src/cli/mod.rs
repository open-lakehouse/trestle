//! Command-line entry point for the `trestle` binary.

pub mod config;
pub mod deploy;
pub mod doctor;
pub mod enrich_openapi;
pub mod env;
pub mod env_store;
pub mod generate;
pub mod key;
pub mod list;
pub mod models;
pub mod neon;
pub mod new;
mod output;
pub mod run;
pub mod secret;
mod state;
pub mod target;
pub mod team;
pub mod var;
pub mod workspace;
pub mod ws;

mod util;

use std::sync::LazyLock;

use clap::{Parser, Subcommand};

use crate::error::Result;

/// `--version`: the crate version, plus the source revision when the build set
/// `TRESTLE_REVISION`, so an installed binary can be checked against a pinned commit.
static VERSION: LazyLock<String> = LazyLock::new(|| {
    let version = env!("CARGO_PKG_VERSION");
    match option_env!("TRESTLE_REVISION") {
        Some(revision) => format!("{version} ({revision})"),
        None => version.to_string(),
    }
});

/// `trestle` — unified CLI for proto codegen and project scaffolding.
#[derive(Parser)]
#[command(
    name = "trestle",
    version = VERSION.as_str(),
    about = "Proto-driven codegen and project scaffolding for open lakehouse architectures"
)]
pub struct Cli {
    /// Work on the team's shared state attached here as NAME (see `trestle state`) rather
    /// than this machine's own. Instances and `--local` vars stay on this machine.
    #[arg(long, global = true, env = "TRESTLE_STATE", value_name = "NAME")]
    pub state: Option<String>,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Scaffold a new project from a base template + zero or more apps.
    New(Box<new::NewArgs>),
    /// Write a deploy repository: `deploy.toml`, `neon.ts`, `package.json`, `.gitignore` and
    /// a workflow that runs `trestle deploy`.
    Init(deploy::InitArgs),
    /// Deploy the release `deploy.toml` pins to a Neon branch (the project's default branch,
    /// `@default`, when none is given), created when missing.
    Deploy(deploy::DeployArgs),
    /// Check the toolchain: Docker, Compose and the daemon, the Neon and Databricks CLIs,
    /// `kubectl`, `helm` and `kind`, and the `PATH` they were found on.
    Doctor(doctor::DoctorArgs),
    /// The secrets a deploy repository's functions need on a branch: `check`.
    #[command(subcommand)]
    Secrets(deploy::SecretsCommand),
    /// Author or update the structured project config (`trestle.yaml` + `buf.gen.yaml`) via
    /// a guided interview, or non-interactively with flags.
    Config(Box<config::ConfigArgs>),
    /// Generate Rust/Python/Node.js code from a proto descriptor.
    Generate(Box<generate::GenerateArgs>),
    /// Enrich an OpenAPI YAML spec with validation rules from buf JSON Schema files.
    EnrichOpenapi(enrich_openapi::EnrichOpenApiArgs),
    /// Create and render composed Docker-Compose lakehouse environments.
    #[command(subcommand)]
    Env(env::EnvCommand),
    /// Workspaces in the trestle state: sets of environments sharing a host.
    #[command(subcommand)]
    Ws(ws::WsCommand),
    /// A team's shared workspaces and environments on its Neon project: set up, attach,
    /// detach, list.
    #[command(subcommand)]
    State(team::StateCommand),
    /// Variables of a workspace, an environment or a draft; `--secret` ones live in the OS
    /// keychain.
    #[command(subcommand)]
    Var(var::VarCommand),
    /// Egress route credentials: `rotate` stores a new value and recreates the secret server
    /// of the environment's running instances with it.
    #[command(subcommand)]
    Secret(secret::SecretCommand),
    /// Keyrings of the keys modules seal their data under through the secret server:
    /// `import`, `rotate`, `retire` (add-only) and `show`.
    #[command(subcommand)]
    Key(key::KeyCommand),
    /// Start a revision of an environment (the head by default): `<ws>/<env>[@<rev>]`.
    Up(run::UpArgs),
    /// Stop the instances of a workspace, an environment or a revision.
    Down(run::DownArgs),
    /// List instances and what Docker runs of them.
    Ps(run::PsArgs),
    /// Print an instance's logs.
    Logs(run::LogsArgs),
    /// Show the health of an instance's services.
    Health(run::HealthArgs),
    /// List an instance's services by the key a service directory lists them under, where
    /// each runs, and its root (and UI) from this machine or a container.
    Services(run::ServicesArgs),
    /// Branches of a workspace's Neon project, which instances bind to with
    /// `up --neon-branch`.
    #[command(subcommand)]
    Neon(neon::NeonCommand),
    /// Deprecated: directory-based workspaces. Use `trestle ws import <dir>` and the store.
    #[command(subcommand)]
    Workspace(workspace::WorkspaceCommand),
    /// List embedded bases + apps.
    ListTemplates,
    /// Alias for `list-templates` filtered to apps only.
    ListApps,
}

pub fn run() -> Result<()> {
    let cli = Cli::parse();
    state::select_state(cli.state);
    match cli.command {
        Commands::New(args) => new::run(*args),
        Commands::Init(args) => deploy::run_init(args),
        Commands::Deploy(args) => deploy::run_deploy(args),
        Commands::Doctor(args) => doctor::run(args),
        Commands::Secrets(cmd) => deploy::run_secrets(cmd),
        Commands::Config(args) => config::run(*args),
        Commands::Generate(args) => generate::run(*args),
        Commands::EnrichOpenapi(args) => enrich_openapi::run(args),
        Commands::Env(cmd) => env::run(cmd),
        Commands::Ws(cmd) => ws::run(cmd),
        Commands::State(cmd) => team::run(cmd),
        Commands::Var(cmd) => var::run(cmd),
        Commands::Secret(cmd) => secret::run(cmd),
        Commands::Key(cmd) => key::run(cmd),
        Commands::Up(args) => run::run_up(args),
        Commands::Down(args) => run::run_down(args),
        Commands::Ps(args) => run::run_ps(args),
        Commands::Logs(args) => run::run_logs(args),
        Commands::Health(args) => run::run_health(args),
        Commands::Services(args) => run::run_services(args),
        Commands::Neon(cmd) => neon::run(cmd),
        Commands::Workspace(cmd) => workspace::run(cmd),
        Commands::ListTemplates => list::run_templates(),
        Commands::ListApps => list::run_apps(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    /// clap's own lint pass — catches conflicting flags, duplicate names, bad
    /// value-parser wiring, etc. across the whole command tree at test time.
    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(args).expect("args should parse")
    }

    #[test]
    fn generate_defaults() {
        let cli = parse(&["trestle", "generate"]);
        let Commands::Generate(args) = cli.command else {
            panic!("expected generate");
        };
        assert_eq!(args.config, std::path::PathBuf::from("trestle.yaml"));
        assert!(args.descriptors.is_none());
    }

    #[test]
    fn generate_descriptors_is_a_path_flag() {
        // `--descriptors <path>` takes a pre-built descriptor file.
        let cli = parse(&["trestle", "generate", "--descriptors", "api.bin"]);
        let Commands::Generate(args) = cli.command else {
            panic!("expected generate");
        };
        assert_eq!(
            args.descriptors.as_deref(),
            Some(std::path::Path::new("api.bin"))
        );
    }

    #[test]
    fn init_writes_a_deploy_repo_and_config_the_project_config() {
        let Commands::Init(args) = parse(&["trestle", "init", "--release", "1.2.3"]).command else {
            panic!("expected init");
        };
        assert_eq!(args.release.as_deref(), Some("1.2.3"));
        assert_eq!(args.dir, std::path::PathBuf::from("."));
        assert!(matches!(
            parse(&["trestle", "config"]).command,
            Commands::Config(_)
        ));
    }

    #[test]
    fn doctor_takes_json() {
        let Commands::Doctor(args) = parse(&["trestle", "doctor", "--json"]).command else {
            panic!("expected doctor");
        };
        assert!(args.json);
        let Commands::Doctor(args) = parse(&["trestle", "doctor"]).command else {
            panic!("expected doctor");
        };
        assert!(!args.json);
    }

    #[test]
    fn deploy_and_secrets_check_take_a_branch() {
        let Commands::Deploy(args) = parse(&[
            "trestle",
            "deploy",
            "preview/pr-1",
            "-C",
            "repo",
            "--release",
            "1.2.4",
            "--assets",
            "dist",
            "--allow-protected",
        ])
        .command
        else {
            panic!("expected deploy");
        };
        assert_eq!(args.branch, "preview/pr-1");
        assert_eq!(args.dir, std::path::PathBuf::from("repo"));
        assert_eq!(args.release.as_deref(), Some("1.2.4"));
        assert_eq!(args.assets.as_deref(), Some(std::path::Path::new("dist")));
        assert!(args.allow_protected);
        // Without one, the project's default branch, by whatever name Neon gave it.
        let Commands::Deploy(args) = parse(&["trestle", "deploy"]).command else {
            panic!("expected deploy");
        };
        assert_eq!(args.branch, "@default");
        let Commands::Secrets(deploy::SecretsCommand::Check(args)) =
            parse(&["trestle", "secrets", "check", "main"]).command
        else {
            panic!("expected secrets check");
        };
        assert_eq!(args.branch, "main");
        let Commands::Secrets(deploy::SecretsCommand::Check(args)) =
            parse(&["trestle", "secrets", "check"]).command
        else {
            panic!("expected secrets check");
        };
        assert_eq!(args.branch, "@default");
    }

    #[test]
    fn new_parses_repeatable_apps_and_selections() {
        let cli = parse(&[
            "trestle",
            "new",
            "my-app",
            "--app",
            "databricks-app-rust",
            "--select",
            "storage=rustfs,minio",
        ]);
        let Commands::New(args) = cli.command else {
            panic!("expected new");
        };
        assert_eq!(args.name, "my-app");
        assert_eq!(args.apps, vec!["databricks-app-rust".to_string()]);
        assert_eq!(
            args.selections,
            vec![(
                "storage".to_string(),
                vec!["rustfs".to_string(), "minio".to_string()]
            )]
        );
    }

    #[test]
    fn new_runtime_rejects_unknown_value() {
        assert!(Cli::try_parse_from(["trestle", "new", "x", "--runtime", "capnp"]).is_err());
        assert!(Cli::try_parse_from(["trestle", "new", "x", "--runtime", "buffa"]).is_ok());
    }

    #[test]
    fn new_requires_a_name() {
        assert!(Cli::try_parse_from(["trestle", "new"]).is_err());
    }

    #[test]
    fn secret_rotate_takes_a_name_and_never_a_value() {
        let cli = parse(&[
            "trestle",
            "secret",
            "rotate",
            "demo/dev@2",
            "SEARCH_API_KEY",
        ]);
        let Commands::Secret(secret::SecretCommand::Rotate(args)) = cli.command else {
            panic!("expected secret rotate");
        };
        assert_eq!(args.target.to_string(), "demo/dev@2");
        assert_eq!(args.name, "SEARCH_API_KEY");
        assert!(!args.local && !args.shared);
        // No argument carries the value: it comes from stdin.
        assert!(
            Cli::try_parse_from(["trestle", "secret", "rotate", "demo/dev", "KEY", "value"])
                .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "trestle", "secret", "rotate", "demo/dev", "KEY", "--local", "--shared"
            ])
            .is_err()
        );
    }

    #[test]
    fn key_commands_take_a_module_key_and_never_material() {
        let cli = parse(&[
            "trestle",
            "key",
            "retire",
            "demo/dev",
            "keys-app/server-kek",
            "--below",
            "2",
            "--confirm-swept",
        ]);
        let Commands::Key(key::KeyCommand::Retire(args)) = cli.command else {
            panic!("expected key retire");
        };
        assert_eq!(args.key.key.to_string(), "keys-app/server-kek");
        assert_eq!(args.below, 2);
        assert!(args.confirm_swept);
        // `--below` is required; no argument carries key material.
        assert!(Cli::try_parse_from(["trestle", "key", "retire", "demo/dev", "m/k"]).is_err());
        assert!(
            Cli::try_parse_from(["trestle", "key", "import", "demo/dev", "m/k", "AQID"]).is_err()
        );
        assert!(Cli::try_parse_from(["trestle", "key", "rotate", "demo/dev", "nokey"]).is_err());
    }

    #[test]
    fn unknown_subcommand_errors() {
        assert!(Cli::try_parse_from(["trestle", "frobnicate"]).is_err());
    }

    #[test]
    fn removed_component_commands_and_flags_error() {
        for args in [
            &["trestle", "list-components"][..],
            &["trestle", "list-categories"],
            &["trestle", "new", "x", "--with", "y"],
            &["trestle", "new", "x", "--profile", "p"],
        ] {
            assert!(Cli::try_parse_from(args).is_err(), "{args:?}");
        }
    }

    fn env_new(args: &[&str]) -> env::EnvNewArgs {
        let mut full = vec!["trestle", "env", "new"];
        full.extend_from_slice(args);
        let Commands::Env(env::EnvCommand::New(a)) = parse(&full).command else {
            panic!("expected env new");
        };
        *a
    }

    #[test]
    fn env_new_parses_target() {
        assert_eq!(env_new(&["lakehouse"]).target, None);
        let args = env_new(&["lakehouse", "--target", "compose"]);
        assert_eq!(args.target.as_deref(), Some("compose"));
    }

    #[test]
    fn env_new_parses_select_and_set() {
        let args = env_new(&[
            "lakehouse",
            "--select",
            "headwaters,postgres",
            "--set",
            "headwaters.serve_ui=false",
        ]);
        assert_eq!(args.name, "lakehouse");
        assert_eq!(
            args.select,
            vec!["headwaters".to_string(), "postgres".to_string()]
        );
        assert_eq!(
            args.knobs,
            vec![(
                ("headwaters".to_string(), "serve_ui".to_string()),
                "false".to_string()
            )]
        );
    }

    #[test]
    fn env_new_set_value_may_contain_equals() {
        // The value is split on the *first* `=`, so a value that itself contains
        // `=` (e.g. a query string or base64 padding) survives intact.
        let args = env_new(&["lh", "--set", "svc.opts=a=1&b=2"]);
        assert_eq!(
            args.knobs,
            vec![(
                ("svc".to_string(), "opts".to_string()),
                "a=1&b=2".to_string()
            )]
        );
    }

    #[test]
    fn env_new_rejects_malformed_set() {
        // No `.` in the module.key half.
        assert!(
            Cli::try_parse_from(["trestle", "env", "new", "lh", "--set", "auth=true"]).is_err()
        );
        // No `=` at all.
        assert!(
            Cli::try_parse_from(["trestle", "env", "new", "lh", "--set", "envoy.auth"]).is_err()
        );
    }

    #[test]
    fn env_new_parses_prefer() {
        let args = env_new(&["lh", "--prefer", "object_store=azurite,rustfs"]);
        assert_eq!(
            args.prefer,
            vec![(
                "object_store".to_string(),
                vec!["azurite".to_string(), "rustfs".to_string()]
            )]
        );
    }

    #[test]
    fn env_new_requires_a_name() {
        assert!(Cli::try_parse_from(["trestle", "env", "new"]).is_err());
    }

    #[test]
    fn env_render_defaults_dir_to_dot() {
        let Commands::Env(env::EnvCommand::Render(args)) =
            parse(&["trestle", "env", "render"]).command
        else {
            panic!("expected env render");
        };
        assert_eq!(args.dir, std::path::PathBuf::from("."));
    }
}
