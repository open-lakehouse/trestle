//! `trestle init`, `trestle deploy` and `trestle secrets check`: a deploy repository, and
//! deploying the release it pins to a branch of a Neon project.
//!
//! A deploy repository holds a `deploy.toml` (which release, which functions, the branch
//! policy), a `neon.ts` that applies it, a `package.json` pinning the Neon CLI, a `.gitignore`
//! and a workflow that runs `trestle deploy` on every push. `trestle init` writes one, from
//! the same templates `trestle env render` puts in a rendered environment's `neon/`.
//!
//! `trestle deploy [<branch>]` deploys the release to the branch (`@default`, the project's
//! default branch by whatever name Neon gave it, when none is given), creating it when missing: it
//! fetches and verifies the release, runs the release's own steps (its migrations and grants),
//! applies `neon.ts`, configures Neon Auth, and checks each function's health. Running it
//! again changes nothing. The engine is `olai-stack-host`'s
//! [`deploy`](olai_stack_host::deploy).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use olai_stack_host::deploy::{
    self, Deps, ExecRunner, HttpProber, Options, fetch, release_source, secrets,
};
use olai_stack_runtime::neon::NeonCli;
use olai_stack_topology::deploy_config::{
    Auth, BranchRule, DEFAULT_BRANCH_MATCH, DEPLOY_CONFIG_FILE, DEPLOY_CONFIG_SCHEMA, Neon,
    Release, Web,
};
use olai_stack_topology::{DeployConfig, DeployRepo, deploy_repo_files};

use super::state::{block_on, neon_err};
use crate::error::{Error, Result};

/// `trestle init`: write a deploy repository.
#[derive(Args, Clone, Debug)]
pub struct InitArgs {
    /// The repository's directory.
    #[arg(short = 'C', long = "dir", default_value = ".")]
    pub dir: PathBuf,
    /// The release to deploy (`1.2.3`), for a new `deploy.toml`.
    #[arg(long, value_name = "VERSION")]
    pub release: Option<String>,
    /// The GitHub repository (`owner/name`) whose releases it deploys, for a new
    /// `deploy.toml`.
    #[arg(long, value_name = "OWNER/NAME")]
    pub repository: Option<String>,
    /// The `https://` origin serving the release's sign-in pages, for a new `deploy.toml`.
    #[arg(long, value_name = "URL")]
    pub web_origin: Option<String>,
    /// The Neon project, for a new `deploy.toml` (otherwise `NEON_PROJECT_ID` at deploy time).
    #[arg(long)]
    pub project_id: Option<String>,
    /// Overwrite the files besides `deploy.toml` that are already there.
    #[arg(long)]
    pub force: bool,
}

/// `trestle deploy`: deploy the pinned release to a branch.
#[derive(Args, Clone, Debug)]
pub struct DeployArgs {
    /// The Neon branch, created when missing. `@default` is the project's default branch,
    /// whatever Neon named it (`main`, `production`).
    #[arg(default_value = DEFAULT_BRANCH_MATCH)]
    pub branch: String,
    /// The deploy repository.
    #[arg(short = 'C', long = "dir", default_value = ".")]
    pub dir: PathBuf,
    /// Deploy this release instead of the one `deploy.toml` pins.
    #[arg(long, value_name = "VERSION")]
    pub release: Option<String>,
    /// Read the release's assets from this directory instead of its GitHub release.
    #[arg(long, value_name = "DIR")]
    pub assets: Option<PathBuf>,
    /// The branch a missing one is created from, over its `[[branches]]` rule's.
    #[arg(long)]
    pub parent: Option<String>,
    /// Pass `--allow-protected` to `neon deploy` on the project's default branch, where no
    /// rule marks it protected. Refused for any other branch.
    #[arg(long)]
    pub allow_protected: bool,
    /// The Neon project, over `deploy.toml`'s and `NEON_PROJECT_ID`.
    #[arg(long)]
    pub project_id: Option<String>,
}

/// `trestle secrets`.
#[derive(Subcommand, Clone, Debug)]
pub enum SecretsCommand {
    /// List the secrets the deployed functions lack on a branch, with the command that sets
    /// each; fails when a required one is missing.
    Check(CheckArgs),
}

/// `trestle secrets check`.
#[derive(Args, Clone, Debug)]
pub struct CheckArgs {
    /// The Neon branch. `@default` is the project's default branch, whatever Neon named it.
    #[arg(default_value = DEFAULT_BRANCH_MATCH)]
    pub branch: String,
    /// The deploy repository.
    #[arg(short = 'C', long = "dir", default_value = ".")]
    pub dir: PathBuf,
    /// Check against this release instead of the one `deploy.toml` pins.
    #[arg(long, value_name = "VERSION")]
    pub release: Option<String>,
    /// Read the release's assets from this directory instead of its GitHub release.
    #[arg(long, value_name = "DIR")]
    pub assets: Option<PathBuf>,
    /// The Neon project, over `deploy.toml`'s and `NEON_PROJECT_ID`.
    #[arg(long)]
    pub project_id: Option<String>,
}

fn engine_err(e: anyhow::Error) -> Error {
    Error::other(format!("{e:#}"))
}

fn log(line: &str) {
    println!("{line}");
}

/// The deploy config in `dir`, with `release` over its pin.
fn load_config(dir: &Path, release: Option<&str>) -> Result<DeployConfig> {
    let path = dir.join(DEPLOY_CONFIG_FILE);
    let config = match DeployConfig::load(dir) {
        Ok(parsed) => parsed.map_err(|e| Error::other(format!("{}: {e}", path.display())))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(
                Error::other(format!("{} has no {DEPLOY_CONFIG_FILE}", dir.display()))
                    .with_hint("`trestle init` writes a deploy repository"),
            );
        }
        Err(source) => return Err(Error::Io { path, source }),
    };
    config
        .with_release(release)
        .map_err(|e| Error::other(e.to_string()))
}

/// Run `trestle deploy`.
pub fn run_deploy(args: DeployArgs) -> Result<()> {
    let config = load_config(&args.dir, args.release.as_deref())?;
    let project = deploy::project_id(&config, args.project_id.as_deref()).map_err(engine_err)?;
    let neon = NeonCli::new().map_err(neon_err)?;
    let release = release_source(&config, args.assets.as_deref()).map_err(engine_err)?;
    let prober = HttpProber::new().map_err(engine_err)?;
    let deps = Deps {
        neon: &neon,
        release: release.as_ref(),
        steps: &ExecRunner,
        prober: &prober,
        log: &log,
    };
    let options = Options {
        parent: args.parent.as_deref(),
        allow_protected: args.allow_protected,
    };
    block_on(async {
        deploy::deploy(&deps, &args.dir, &project, &args.branch, &config, &options)
            .await
            .map_err(engine_err)
    })?;
    Ok(())
}

/// Run `trestle secrets`.
pub fn run_secrets(cmd: SecretsCommand) -> Result<()> {
    let SecretsCommand::Check(args) = cmd;
    let config = load_config(&args.dir, args.release.as_deref())?;
    let project = deploy::project_id(&config, args.project_id.as_deref()).map_err(engine_err)?;
    let neon = NeonCli::new().map_err(neon_err)?;
    let release = release_source(&config, args.assets.as_deref()).map_err(engine_err)?;
    let (branch, missing) = block_on(async {
        let branch = deploy::branch::resolve(&neon, &project, &args.branch)
            .await
            .map_err(engine_err)?;
        let (fetched, _) = fetch(&args.dir, &config, release.as_ref())
            .await
            .map_err(engine_err)?;
        let missing = secrets::check(&neon, &project, &branch, &config, &fetched.manifest)
            .await
            .map_err(engine_err)?;
        let required = secrets::report(
            &missing,
            &project,
            &branch,
            |slug| fetched.source(slug),
            &log,
        );
        Ok((
            branch,
            required.then(|| missing.iter().filter(|m| !m.optional).count()),
        ))
    })?;
    match missing {
        Some(n) => Err(Error::other(format!(
            "{n} required secret(s) missing on {branch}"
        ))),
        None => Ok(()),
    }
}

/// What [`init`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Initialized {
    /// The files written, relative to the repository.
    pub written: Vec<String>,
    /// The files already there and kept.
    pub kept: Vec<String>,
}

/// The `deploy.toml` of a new deploy repository: the release, the sign-in pages' origin, and
/// a starter branch policy (the default branch protected, `preview/*` expiring after 7 days).
fn starter_config(args: &InitArgs) -> Result<String> {
    let missing: Vec<&str> = [
        ("--release", args.release.is_none()),
        ("--repository", args.repository.is_none()),
        ("--web-origin", args.web_origin.is_none()),
    ]
    .into_iter()
    .filter_map(|(flag, absent)| absent.then_some(flag))
    .collect();
    if !missing.is_empty() {
        return Err(Error::other(format!(
            "a new {DEPLOY_CONFIG_FILE} needs {}",
            missing.join(", ")
        ))
        .with_hint(
            "trestle init --release 1.2.3 --repository owner/name --web-origin https://app.example.com",
        ));
    }
    let config = DeployConfig {
        schema: DEPLOY_CONFIG_SCHEMA,
        functions: None,
        release: Release {
            version: args.release.clone().unwrap_or_default(),
            repository: args.repository.clone(),
        },
        neon: Neon {
            project_id: args.project_id.clone(),
        },
        web: Web {
            origin: args.web_origin.clone().unwrap_or_default(),
        },
        function: BTreeMap::new(),
        auth: Auth::default(),
        branches: vec![
            BranchRule {
                pattern: DEFAULT_BRANCH_MATCH.into(),
                protected: Some(true),
                parent: None,
                ttl: None,
                compute: None,
            },
            BranchRule {
                pattern: "preview/*".into(),
                protected: None,
                parent: None,
                ttl: Some("7d".into()),
                compute: None,
            },
        ],
    };
    let text = format!(
        "# The release this repository deploys to Neon.\n\
         # `trestle deploy <branch>` deploys it; bump `release.version` to upgrade.\n\
         # Written by `trestle init`.\n\n{}",
        config.to_toml()
    );
    // The same checks a deploy runs on it.
    DeployConfig::parse(&text).map_err(|e| Error::other(e.to_string()))?;
    Ok(text)
}

/// Write a deploy repository in `args.dir`: a valid `deploy.toml` there is kept (and the
/// options that only shape a new one are refused), an invalid one stops it before anything is
/// written, and the other files are kept unless `--force`.
pub fn init(args: &InitArgs) -> Result<Initialized> {
    let dir = &args.dir;
    let config_path = dir.join(DEPLOY_CONFIG_FILE);
    let config = if config_path.exists() {
        let text = std::fs::read_to_string(&config_path).map_err(|source| Error::Io {
            path: config_path.clone(),
            source,
        })?;
        DeployConfig::parse(&text).map_err(|e| {
            Error::other(format!("{}: {e}", config_path.display()))
                .with_hint("fix it, or remove it to start over")
        })?;
        let shaping: Vec<&str> = [
            ("--release", args.release.is_some()),
            ("--repository", args.repository.is_some()),
            ("--web-origin", args.web_origin.is_some()),
            ("--project-id", args.project_id.is_some()),
        ]
        .into_iter()
        .filter_map(|(flag, given)| given.then_some(flag))
        .collect();
        if !shaping.is_empty() {
            return Err(Error::other(format!(
                "{} is already there, so {} would change nothing",
                config_path.display(),
                shaping.join(", ")
            ))
            .with_hint(format!("edit {DEPLOY_CONFIG_FILE} instead")));
        }
        None
    } else {
        Some(starter_config(args)?)
    };

    let absolute = std::path::absolute(dir).unwrap_or_else(|_| dir.clone());
    let name = absolute
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("deploy")
        .to_owned();
    let files = deploy_repo_files(&DeployRepo {
        config: config.as_deref().unwrap_or_default(),
        name: &name,
        trestle_version: Some(env!("CARGO_PKG_VERSION")),
    });
    let mut done = Initialized::default();
    for (path, contents) in files {
        let target = dir.join(path);
        let keep = if path == DEPLOY_CONFIG_FILE {
            config.is_none()
        } else {
            target.exists() && !args.force
        };
        if keep {
            done.kept.push(path.to_owned());
            continue;
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|source| Error::Io {
                path: parent.to_owned(),
                source,
            })?;
        }
        std::fs::write(&target, contents).map_err(|source| Error::Io {
            path: target.clone(),
            source,
        })?;
        done.written.push(path.to_owned());
    }
    Ok(done)
}

/// Run `trestle init`.
pub fn run_init(args: InitArgs) -> Result<()> {
    let done = init(&args)?;
    for path in &done.written {
        println!("  wrote {path}");
    }
    for path in &done.kept {
        println!("  kept  {path}");
    }
    println!(
        "→ a deploy repository in {}: `trestle deploy <branch>` deploys it",
        args.dir.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use olai_stack_topology::render::neon_repo::DEPLOY_WORKFLOW_FILE;

    use super::*;

    fn args(dir: &Path) -> InitArgs {
        InitArgs {
            dir: dir.to_owned(),
            release: Some("1.2.3".into()),
            repository: Some("example/release".into()),
            web_origin: Some("https://pages.example.com".into()),
            project_id: None,
            force: false,
        }
    }

    fn bare(dir: &Path) -> InitArgs {
        InitArgs {
            release: None,
            repository: None,
            web_origin: None,
            ..args(dir)
        }
    }

    #[test]
    fn writes_a_repository_and_keeps_what_exists() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("My Deploy");
        std::fs::create_dir_all(&dir).unwrap();
        let done = init(&args(&dir)).unwrap();
        assert_eq!(
            done.written,
            [
                DEPLOY_CONFIG_FILE,
                "neon.ts",
                "package.json",
                ".gitignore",
                DEPLOY_WORKFLOW_FILE
            ]
        );
        let config = DeployConfig::load(&dir).unwrap().unwrap();
        assert_eq!(config.release.version, "1.2.3");
        assert_eq!(
            config.release.repository.as_deref(),
            Some("example/release")
        );
        assert_eq!(config.branches.len(), 2);
        let workflow = std::fs::read_to_string(dir.join(DEPLOY_WORKFLOW_FILE)).unwrap();
        assert!(
            workflow.contains(&format!(
                r#"TRESTLE_VERSION: "{}""#,
                env!("CARGO_PKG_VERSION")
            )),
            "the workflow installs this trestle: {workflow}"
        );
        let package = std::fs::read_to_string(dir.join("package.json")).unwrap();
        assert!(package.contains(r#""name": "my-deploy""#), "{package}");

        // Again: everything is kept, and a valid deploy.toml needs no flags.
        std::fs::write(dir.join("neon.ts"), "// mine\n").unwrap();
        let done = init(&bare(&dir)).unwrap();
        assert!(done.written.is_empty(), "{done:?}");
        assert_eq!(done.kept.len(), 5);
        assert_eq!(
            std::fs::read_to_string(dir.join("neon.ts")).unwrap(),
            "// mine\n"
        );
        // --force rewrites all but deploy.toml.
        let done = init(&InitArgs {
            force: true,
            ..bare(&dir)
        })
        .unwrap();
        assert_eq!(done.kept, [DEPLOY_CONFIG_FILE]);
        assert_ne!(
            std::fs::read_to_string(dir.join("neon.ts")).unwrap(),
            "// mine\n"
        );
    }

    #[test]
    fn refuses_options_that_only_shape_a_new_config() {
        let dir = tempfile::tempdir().unwrap();
        init(&args(dir.path())).unwrap();
        let e = init(&args(dir.path())).unwrap_err();
        assert!(
            e.to_string()
                .contains("--release, --repository, --web-origin"),
            "{e}"
        );
    }

    #[test]
    fn a_new_config_needs_its_release_and_origin() {
        let dir = tempfile::tempdir().unwrap();
        let e = init(&bare(dir.path())).unwrap_err();
        assert!(
            e.to_string()
                .contains("--release, --repository, --web-origin"),
            "{e}"
        );
        let e = init(&InitArgs {
            web_origin: Some("http://pages.example.com".into()),
            ..args(dir.path())
        })
        .unwrap_err();
        assert!(e.to_string().contains("https"), "{e}");
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            0,
            "nothing written"
        );
    }

    #[test]
    fn refuses_an_invalid_config_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(DEPLOY_CONFIG_FILE), "schema = 2\n").unwrap();
        let e = init(&bare(dir.path())).unwrap_err();
        assert!(e.to_string().contains("schema = 2"), "{e}");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_deploy_needs_a_config() {
        let dir = tempfile::tempdir().unwrap();
        let e = load_config(dir.path(), None).unwrap_err();
        assert!(e.to_string().contains("has no deploy.toml"), "{e}");
        init(&args(dir.path())).unwrap();
        let config = load_config(dir.path(), Some("2.0.0")).unwrap();
        assert_eq!(config.release.version(), "2.0.0");
    }
}
