//! The deploy engine behind `trestle deploy`: it deploys a release to a branch of a Neon
//! project, as a deploy repository's `deploy.toml` describes.
//!
//! It reads the release's [distribution manifest](olai_stack_topology::distribution) and the
//! repository's [deploy config](olai_stack_topology::deploy_config), both owned by
//! `olai-stack-topology`. Product work (migrations, grants) reaches it only as the manifest's
//! [steps](olai_stack_topology::distribution::Step), programs from the release's own CLI
//! tarball, so the engine never names a product.
//!
//! [`deploy`] runs, in order:
//!
//! 1. [`fetch()`]: the release into `.trestle/`, checked against its sums and manifest, and
//!    `.trestle/release.ts`, which the repository's neon.ts spreads;
//!    Every deployed function must say how it authenticates its callers ([`check_callers`]):
//!    a Neon Function's URL is reachable from the internet;
//! 2. the branch, created when missing (from `--parent` or its rule's `parent`, with its
//!    `ttl`), owned by trestle's annotation. `@default` names the project's default branch,
//!    whatever Neon named it ([`branch::resolve`]). `--allow-protected` is for the project's
//!    default branch only;
//! 3. Neon Auth, enabled when the branch has none yet, so it exists for the steps that grant
//!    its users (neon.ts's `auth: true` would only enable it at step 6);
//! 4. the databases the deployed functions keep their state in, created when missing;
//! 5. the `migrate` steps of the deployed functions, in manifest order;
//! 6. `neon deploy --update-existing` of the repository's neon.ts, its env's
//!    `${<SLUG>_FUNCTION_URL}` references resolved from the branch's functions; again when
//!    one of them was only deployed by it (a new branch), so the env that waited on its URL is
//!    set;
//! 7. the `post-apply` steps;
//! 8. [`auth_setup()`]: the branch's Neon Auth;
//! 9. [`secrets`]: a warning here (the functions that need them fail their health check
//!    below);
//! 10. `GET /health` of each deployed function.
//!
//! Each step is idempotent, so a failed deploy is retried by running it again.

pub mod auth_setup;
pub mod branch;
pub mod release;
pub mod render;
pub mod secrets;
pub mod steps;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use async_trait::async_trait;
use olai_stack_runtime::SecretValue;
use olai_stack_runtime::neon::{self, Connection, DeployOptions, NeonControl, NeonError};
use olai_stack_topology::distribution::{Callers, StepEnv, StepPhase};
use olai_stack_topology::{DeployConfig, DistributionManifest};
use serde::{Deserialize, Serialize};

use crate::Host;

pub use auth_setup::auth_setup;
pub use release::{DirRelease, Fetched, GithubRelease, Got, ReleaseSource, fetch, release_source};
pub use render::RELEASE_TS;
pub use steps::{ExecRunner, StepRunner};

/// Where the engine reports progress, a line at a time. Under GitHub Actions it also carries
/// the `::add-mask::` commands for the connection strings steps get, so it should reach the
/// job's output.
pub type Log<'a> = &'a (dyn Fn(&str) + Send + Sync);

/// The env var a deploy's `neon deploy` sets to the branch's name, for a neon.ts with
/// per-branch settings.
pub const BRANCH_VAR: &str = "TRESTLE_NEON_BRANCH";

/// Checks a function's health.
#[async_trait]
pub trait Prober: Send + Sync {
    /// `GET <url>/health`, retried while the function starts.
    async fn healthy(&self, slug: &str, url: &str) -> anyhow::Result<()>;
}

/// [`Prober`] over HTTP: six tries, five seconds apart, a minute each.
pub struct HttpProber {
    client: reqwest::Client,
    tries: u32,
    delay: Duration,
}

impl HttpProber {
    /// The prober.
    pub fn new() -> anyhow::Result<Self> {
        Ok(HttpProber {
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(60))
                .build()?,
            tries: 6,
            delay: Duration::from_secs(5),
        })
    }
}

#[async_trait]
impl Prober for HttpProber {
    async fn healthy(&self, slug: &str, url: &str) -> anyhow::Result<()> {
        let url = format!("{}/health", url.trim_end_matches('/'));
        let mut last = String::new();
        for attempt in 0..self.tries {
            if attempt > 0 {
                tokio::time::sleep(self.delay).await;
            }
            match self.client.get(&url).send().await {
                Ok(r) if r.status().is_success() => return Ok(()),
                Ok(r) => last = r.status().to_string(),
                Err(e) => last = e.to_string(),
            }
        }
        bail!("{slug}: GET {url}: {last}")
    }
}

/// What [`deploy`] drives.
pub struct Deps<'a> {
    /// The Neon project's control.
    pub neon: &'a dyn NeonControl,
    /// Where the release comes from.
    pub release: &'a dyn ReleaseSource,
    /// Runs the release's steps.
    pub steps: &'a dyn StepRunner,
    /// Checks the functions' health.
    pub prober: &'a dyn Prober,
    /// Where progress goes.
    pub log: Log<'a>,
}

/// [`deploy`]'s options.
#[derive(Clone, Debug, Default)]
pub struct Options<'a> {
    /// The parent a missing branch is created from, over its rule's.
    pub parent: Option<&'a str>,
    /// `neon deploy --allow-protected` on the project's default branch where no rule marks it
    /// `protected` (one protected on Neon only). Refused for any other branch; a `protected`
    /// rule implies it wherever it matches.
    pub allow_protected: bool,
}

/// What [`deploy`] did, in order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
// The name TypeScript sees (the Rust one would shadow a global); JSON carries no type name.
#[serde(rename = "DeployEvent")]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Event {
    /// The release is fetched and `release.ts` written.
    Fetched,
    /// The branch was missing, and was created from `parent` (the default branch when `None`).
    CreatedBranch {
        /// Its parent.
        parent: Option<String>,
    },
    /// Neon Auth was enabled on the branch.
    EnabledAuth,
    /// A database a deployed function keeps its state in was created.
    CreatedDatabase {
        /// The database.
        name: String,
    },
    /// A step ran.
    Ran {
        /// Its phase: `migrate` or `post-apply`.
        #[cfg_attr(feature = "specta", specta(type = String))]
        phase: StepPhase,
        /// Its `argv`.
        argv: Vec<String>,
    },
    /// `neon deploy` ran.
    Deployed {
        /// With `--allow-protected`.
        allow_protected: bool,
    },
    /// `neon deploy` again, with the env (`<slug>.<VAR>`) that referred to functions the first
    /// one created.
    Redeployed {
        /// That env.
        resolved: Vec<String>,
    },
    /// Neon Auth was reconciled, with this many changes.
    AuthSetup {
        /// The changes made.
        #[cfg_attr(feature = "specta", specta(type = u32))]
        changes: usize,
    },
    /// The required secrets the branch lacks.
    SecretsMissing {
        /// How many.
        #[cfg_attr(feature = "specta", specta(type = u32))]
        count: usize,
    },
    /// A function answered its health check.
    Healthy {
        /// The function (slug).
        function: String,
    },
}

/// The Neon project: `explicit` (`--project-id`), the config's `neon.project_id`, or
/// `NEON_PROJECT_ID`.
pub fn project_id(config: &DeployConfig, explicit: Option<&str>) -> anyhow::Result<String> {
    explicit
        .map(str::to_owned)
        .or_else(|| config.neon.project_id.clone())
        .or_else(|| {
            std::env::var("NEON_PROJECT_ID")
                .ok()
                .filter(|p| !p.is_empty())
        })
        .context(
            "no Neon project: set `neon.project_id` in deploy.toml, NEON_PROJECT_ID or \
             --project-id",
        )
}

/// Refuse to deploy a function of `manifest` that doesn't say how it authenticates its callers
/// ([`callers`](olai_stack_topology::distribution::DistributionFunction::callers)), or one that
/// authenticates them with Neon Auth but has no OAuth resource to accept tokens for. A Neon
/// Function's URL is reachable from the internet, so there is no opt-out.
pub fn check_callers(config: &DeployConfig, manifest: &DistributionManifest) -> anyhow::Result<()> {
    let mut problems = Vec::new();
    for slug in config.deployed(manifest)? {
        let function = &manifest.functions[slug];
        match function.callers {
            None => problems.push(format!(
                "`{slug}` doesn't say how it authenticates its callers (`callers` in the \
                 release's manifest.json)"
            )),
            Some(Callers::NeonAuth)
                if config.settings(slug).oauth_resource.is_none()
                    && function.oauth_resource.is_none() =>
            {
                problems.push(format!(
                    "`{slug}` authenticates its callers with Neon Auth, but has no OAuth \
                     resource to accept tokens for (`oauthResource` in the manifest, or \
                     deploy.toml's `[function.{slug}] oauth_resource`)"
                ));
            }
            Some(_) => {}
        }
    }
    ensure!(
        problems.is_empty(),
        "release v{} can't be deployed: a Neon Function is reachable from the internet, and {}",
        manifest.version(),
        problems.join("; ")
    );
    Ok(())
}

/// Deploy `config`'s release to the branch `name` of `project` (`@default`: the project's
/// default branch), from the deploy repository at `root` (see the [module docs](self)).
pub async fn deploy(
    deps: &Deps<'_>,
    root: &Path,
    project: &str,
    name: &str,
    config: &DeployConfig,
    options: &Options<'_>,
) -> anyhow::Result<Vec<Event>> {
    let log = deps.log;
    let mut events = Vec::new();
    if !["neon.ts", "neon.mts", "neon.js", "neon.mjs"]
        .iter()
        .any(|f| root.join(f).is_file())
    {
        bail!(
            "{} has no neon.ts (`trestle init` writes one)",
            root.display()
        );
    }

    let resolved = branch::resolve(deps.neon, project, name).await?;
    if resolved != name {
        log(&format!("→ {name} is {resolved}"));
    }
    let name = resolved.as_str();

    log(&format!(
        "→ fetching release v{} from {}",
        config.release.version(),
        deps.release.describe()
    ));
    let (mut fetched, got) = fetch(root, config, deps.release).await?;
    for (slug, how) in &got {
        let how = match how {
            Got::Downloaded => "downloaded",
            Got::Cached => "cached",
        };
        log(&format!("  {slug}: {how} ({})", fetched.sources[slug]));
    }
    check_callers(config, &fetched.manifest)?;
    events.push(Event::Fetched);

    let refuse_protected = |branch: &str| {
        anyhow::anyhow!(
            "--allow-protected is for the project's default branch only, and {branch} isn't \
             it; a `[[branches]]` rule with `protected = true` deploys a protected branch"
        )
    };
    let branch = match neon::find_branch(deps.neon, project, name).await {
        Ok(b) if options.allow_protected && !b.default => return Err(refuse_protected(&b.name)),
        Ok(b) => b,
        Err(NeonError::NoSuchBranch(_)) if options.allow_protected => {
            return Err(refuse_protected(name));
        }
        Err(NeonError::NoSuchBranch(_)) => {
            let treatment = branch::treatment(config, name, false);
            let parent = options
                .parent
                .map(str::to_owned)
                .or(treatment.parent.clone());
            let expires = treatment.ttl.map(neon::expires_in);
            log(&format!(
                "→ creating branch {name} from {}{}",
                parent.as_deref().unwrap_or("the default branch"),
                expires
                    .as_deref()
                    .map(|e| format!(", expiring {e}"))
                    .unwrap_or_default()
            ));
            let b = neon::create_owned_branch(
                deps.neon,
                project,
                name,
                parent.as_deref(),
                expires,
                None,
            )
            .await
            .with_context(|| format!("creating branch {name}"))?;
            events.push(Event::CreatedBranch { parent });
            b
        }
        Err(e) => return Err(e.into()),
    };
    let treatment = branch::treatment(config, &branch.name, branch.default);

    // The main database's direct connection: where Neon Auth keeps its users, and what a
    // step's `direct-url` is (migrators hold a session advisory lock the pooler can't keep).
    let main = deps
        .neon
        .connection(project, &branch.name, None, false)
        .await
        .with_context(|| format!("the direct connection string of {}", branch.name))?;
    if std::env::var_os("GITHUB_ACTIONS").is_some() {
        log(&format!("::add-mask::{}", main.url.expose()));
    }

    if deps.neon.neon_auth(project, &branch.name).await?.is_none() {
        log(&format!("→ enabling Neon Auth on {}", branch.name));
        deps.neon
            .enable_neon_auth(project, &branch.name, &main.database)
            .await?;
        events.push(Event::EnabledAuth);
    }

    let deployed: Vec<String> = config
        .deployed(&fetched.manifest)?
        .into_iter()
        .map(str::to_owned)
        .collect();
    let deployed: Vec<&str> = deployed.iter().map(String::as_str).collect();
    let mut have: Option<Vec<String>> = None;
    for slug in &deployed {
        let database = &fetched.manifest.functions[*slug].database;
        if *database == main.database {
            continue;
        }
        let have = match &mut have {
            Some(d) => d,
            None => have.insert(deps.neon.databases(project, &branch.name).await?),
        };
        if !have.contains(database) {
            log(&format!(
                "→ creating database {database} on {}",
                branch.name
            ));
            deps.neon
                .create_database(project, &branch.name, database)
                .await?;
            have.push(database.clone());
            events.push(Event::CreatedDatabase {
                name: database.clone(),
            });
        }
    }

    let mut cli: Option<PathBuf> = None;
    run_steps(
        deps,
        &fetched,
        &deployed,
        StepPhase::Migrate,
        &main,
        &mut cli,
        &branch.name,
        &mut events,
    )
    .await?;

    log(&format!("→ neon deploy to {}", branch.name));
    let allow_protected = treatment.protected || options.allow_protected;
    let urls = function_urls(deps.neon, project, &branch.name).await?;
    let pending = fetched.render(root, config, &urls)?.to_vec();
    neon_deploy(deps, project, &branch.name, root, allow_protected).await?;
    events.push(Event::Deployed { allow_protected });
    if !pending.is_empty() {
        let urls = function_urls(deps.neon, project, &branch.name).await?;
        let still = fetched.render(root, config, &urls)?;
        ensure!(
            still.is_empty(),
            "{} refer to functions that aren't on {} after `neon deploy`",
            still.join(", "),
            branch.name
        );
        log(&format!(
            "→ neon deploy to {} again, with {} (the functions' URLs are new)",
            branch.name,
            pending.join(", ")
        ));
        neon_deploy(deps, project, &branch.name, root, allow_protected).await?;
        events.push(Event::Redeployed { resolved: pending });
    }

    run_steps(
        deps,
        &fetched,
        &deployed,
        StepPhase::PostApply,
        &main,
        &mut cli,
        &branch.name,
        &mut events,
    )
    .await?;

    let changes = auth_setup(
        deps.neon,
        project,
        &branch.name,
        branch.default,
        config,
        &fetched.manifest,
        log,
    )
    .await?;
    events.push(Event::AuthSetup { changes });

    let missing =
        secrets::check(deps.neon, project, &branch.name, config, &fetched.manifest).await?;
    let required = missing.iter().filter(|m| !m.optional).count();
    if !missing.is_empty() {
        secrets::report(
            &missing,
            project,
            &branch.name,
            |slug| fetched.source(slug),
            log,
        );
    }
    events.push(Event::SecretsMissing { count: required });

    let on_branch = deps.neon.functions(project, &branch.name).await?;
    for slug in &deployed {
        let function = on_branch
            .iter()
            .find(|f| f.slug == *slug)
            .with_context(|| {
                format!(
                    "{slug} isn't deployed on {} after `neon deploy`",
                    branch.name
                )
            })?;
        deps.prober
            .healthy(slug, &function.invocation_url)
            .await
            .with_context(|| {
                if required > 0 {
                    "unhealthy, and secrets are missing (above)".to_owned()
                } else {
                    "unhealthy".to_owned()
                }
            })?;
        log(&format!("  {slug}: healthy ({})", function.invocation_url));
        events.push(Event::Healthy {
            function: (*slug).to_owned(),
        });
    }
    log(&format!(
        "→ deployed v{} to {}",
        fetched.manifest.version(),
        branch.name
    ));
    Ok(events)
}

/// Run the steps of `phase` for the `deployed` functions, fetching the release's CLI tarball
/// into `cli` the first time one runs.
#[allow(clippy::too_many_arguments)]
async fn run_steps(
    deps: &Deps<'_>,
    fetched: &Fetched,
    deployed: &[&str],
    phase: StepPhase,
    main: &Connection,
    cli: &mut Option<PathBuf>,
    branch: &str,
    events: &mut Vec<Event>,
) -> anyhow::Result<()> {
    for step in fetched.manifest.steps_for(phase, deployed) {
        let dir = match cli {
            Some(dir) => dir,
            None => cli.insert(fetched.cli(deps.release).await?),
        };
        let program = release::find_program(dir, &step.argv[0])?;
        let env: Vec<(String, SecretValue)> = step
            .env
            .iter()
            .map(|(name, source)| {
                let value = match source {
                    StepEnv::DirectUrl => main.url.clone(),
                };
                (name.clone(), value)
            })
            .collect();
        (deps.log)(&format!(
            "→ {} step of {} on {branch}: {}",
            phase_name(phase),
            step.function,
            step.argv.join(" ")
        ));
        deps.steps.run(&program, step, &env).await?;
        events.push(Event::Ran {
            phase,
            argv: step.argv.clone(),
        });
    }
    Ok(())
}

fn phase_name(phase: StepPhase) -> &'static str {
    match phase {
        StepPhase::Migrate => "migrate",
        StepPhase::PostApply => "post-apply",
    }
}

/// The branch's function URLs, by slug.
async fn function_urls(
    neon: &dyn NeonControl,
    project: &str,
    branch: &str,
) -> anyhow::Result<BTreeMap<String, String>> {
    Ok(neon
        .functions(project, branch)
        .await?
        .into_iter()
        .map(|f| (f.slug, f.invocation_url))
        .collect())
}

/// `neon deploy --update-existing` of the deploy repository at `root` (its neon.ts) to
/// `branch`, logging what the CLI reported.
async fn neon_deploy(
    deps: &Deps<'_>,
    project: &str,
    branch: &str,
    root: &Path,
    allow_protected: bool,
) -> anyhow::Result<()> {
    let out = deps
        .neon
        .deploy(
            project,
            branch,
            &DeployOptions {
                dir: root.to_owned(),
                update_existing: true,
                allow_protected,
                env: [(BRANCH_VAR.to_owned(), branch.to_owned())].into(),
            },
        )
        .await
        .with_context(|| format!("`neon deploy` to {branch}"))?;
    for line in out.lines().filter(|l| !l.trim().is_empty()) {
        (deps.log)(&format!("  {line}"));
    }
    Ok(())
}

/// What [`Host::deploy`] and [`Host::check_secrets`] deploy, and where: a deploy repository
/// and a branch, as `trestle deploy` and `trestle secrets check` take them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase", default)]
pub struct DeployRequest {
    /// The deploy repository: its `deploy.toml` and `neon.ts`.
    pub root: PathBuf,
    /// The branch, created when missing. `@default` is the project's default branch.
    pub branch: String,
    /// The Neon project, over `deploy.toml`'s `neon.project_id` and `NEON_PROJECT_ID`.
    pub project: Option<String>,
    /// The release version, over `deploy.toml`'s pin.
    pub release: Option<String>,
    /// Read the release's assets from this directory, not from GitHub.
    pub assets: Option<PathBuf>,
    /// The parent a missing branch is created from, over its rule's.
    pub parent: Option<String>,
    /// `--allow-protected`, for the project's default branch (see [`Options`]).
    pub allow_protected: bool,
}

/// The secrets a branch lacks ([`Host::check_secrets`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct SecretsReport {
    /// The branch, resolved (`@default` named).
    pub branch: String,
    /// What it lacks, in deploy order.
    pub missing: Vec<secrets::Missing>,
}

impl DeployRequest {
    fn config(&self) -> anyhow::Result<DeployConfig> {
        let path = self
            .root
            .join(olai_stack_topology::deploy_config::DEPLOY_CONFIG_FILE);
        let config = DeployConfig::load(&self.root)
            .with_context(|| format!("reading {}", path.display()))?
            .with_context(|| path.display().to_string())?;
        Ok(config.with_release(self.release.as_deref())?)
    }
}

fn deploy_error(e: anyhow::Error) -> crate::Error {
    crate::Error::Deploy {
        message: format!("{e:#}"),
    }
}

/// The deploy engine on the host's Neon binding (see the [module docs](self)).
impl Host {
    /// Deploy the release `request`'s deploy repository pins to its branch, as `trestle
    /// deploy` does, through the host's Neon CLI, reporting progress to `log`. Each step is
    /// idempotent: run it again after a failure.
    pub async fn deploy(&self, request: &DeployRequest, log: Log<'_>) -> crate::Result<Vec<Event>> {
        let neon = self.neon_binding()?.control();
        let run = async {
            let config = request.config()?;
            let project = project_id(&config, request.project.as_deref())?;
            let release = release_source(&config, request.assets.as_deref())?;
            let prober = HttpProber::new()?;
            let deps = Deps {
                neon: neon.as_ref(),
                release: release.as_ref(),
                steps: &ExecRunner,
                prober: &prober,
                log,
            };
            let options = Options {
                parent: request.parent.as_deref(),
                allow_protected: request.allow_protected,
            };
            deploy(
                &deps,
                &request.root,
                &project,
                &request.branch,
                &config,
                &options,
            )
            .await
        };
        run.await.map_err(deploy_error)
    }

    /// The secrets the functions `request` deploys lack on its branch, as `trestle secrets
    /// check` lists them, reporting each (with the command that sets it) to `log`.
    pub async fn check_secrets(
        &self,
        request: &DeployRequest,
        log: Log<'_>,
    ) -> crate::Result<SecretsReport> {
        let neon = self.neon_binding()?.control();
        let run = async {
            let config = request.config()?;
            let project = project_id(&config, request.project.as_deref())?;
            let release = release_source(&config, request.assets.as_deref())?;
            let branch = branch::resolve(neon.as_ref(), &project, &request.branch).await?;
            let (fetched, _) = fetch(&request.root, &config, release.as_ref()).await?;
            let missing =
                secrets::check(neon.as_ref(), &project, &branch, &config, &fetched.manifest)
                    .await?;
            secrets::report(
                &missing,
                &project,
                &branch,
                |slug| fetched.source(slug),
                log,
            );
            anyhow::Ok(SecretsReport { branch, missing })
        };
        run.await.map_err(deploy_error)
    }
}
