//! `trestle env` — create and render composed Docker-Compose lakehouse
//! environments from the `olai-stack-topology` engine.
//!
//! This is the single, user-facing code path for producing composed environments,
//! kept deliberately separate from `trestle new`'s project scaffolding and
//! `trestle generate`'s codegen. Its three subcommands mirror the engine's phases:
//!
//! - [`EnvCommand::New`] — pick modules and the platform features (identity, policy,
//!   observability), optionally tune knobs, then plan + render into a target directory.
//!   Interactive (a [`cliclack`] wizard) or fully scripted (`--select` / `--identity` /
//!   `--policy` / `--observability` / `--set` / `--prefer`). Every environment gets the gateway (unless
//!   `--no-gateway`); it is not a module to pick.
//! - [`EnvCommand::Render`] — re-render an existing environment from its persisted
//!   `env.toml` ([`EnvManifest`]); ports and routes stay stable by construction.
//! - [`EnvCommand::ListModules`] — enumerate the catalog and the knobs each module
//!   exposes, as text or (`--json`) the catalog projection.
//! - [`EnvCommand::Diagram`] — print an environment's architecture as a Mermaid
//!   flowchart, for Markdown.
//!
//! Every environment persists an editable `env.toml` alongside its rendered
//! artifacts, so re-rendering and hand-editing are the supported edit loop. Each
//! render also writes [`PLAN_JSON`], the settled plan for tools that join the
//! environment to something else.

use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use olai_stack_host::release::{RELEASE_WEB_ORIGIN_VAR, ReleaseDefaults};
use olai_stack_topology::projection::export::{
    ExportMeta, Generator, catalog_export, catalog_export_json, plan_export, plan_export_json,
};
use olai_stack_topology::projection::graph_dto;
use olai_stack_topology::{
    Catalog, DEPLOY_README_PATH, DEPLOY_SCRIPTS_DIR, DeployPhase, DistributionManifest,
    EnvManifest, FeatureChoice, GatewaySettings, Knob, KnobKind, LocalCredentials, ManifestError,
    MaterializedOutput, ModuleId, NeonRelease, PlanCtx, PlanError, PlatformFeature,
    RELEASE_MANIFEST_FILE, RenderError, SECRETS_ENV_PATH, Secrets, Selection, TargetId,
    WORKSPACE_FILE, WorkspaceEnv, WorkspaceManifest, baseline_catalog, baseline_catalog_with,
    baseline_selection, builtin_targets, graph_mermaid, layout_report,
};

use crate::error::{Error, Result};

use super::util::{ensure_writable_dir, parse_selection, validate_name};

/// The `trestle env` subcommand group.
#[derive(Subcommand)]
pub enum EnvCommand {
    /// Create a new composed environment: pick modules, set knobs, render.
    New(Box<EnvNewArgs>),
    /// Re-render an existing environment from its `env.toml`.
    Render(EnvRenderArgs),
    /// List catalog modules and the knobs each exposes.
    ListModules(EnvListModulesArgs),
    /// Print an environment's architecture diagram as Mermaid, for Markdown.
    Diagram(EnvDiagramArgs),
    /// Create an environment of a workspace in the trestle state, as a draft: `<ws>/<env>`.
    Create(super::env_store::CreateArgs),
    /// Show an environment's draft or a revision (`--effective`: what an instance runs with).
    Show(super::env_store::ShowArgs),
    /// Select modules in the draft.
    AddModule(super::env_store::ModulesArgs),
    /// Deselect modules (and drop their knob overrides) in the draft.
    RemoveModule(super::env_store::ModulesArgs),
    /// Set knob overrides in the draft: `module.key=value`.
    SetKnob(super::env_store::SetKnobArgs),
    /// Store a release manifest with the draft and pin its version (`--manifest <file>`).
    SetRelease(super::env_store::SetReleaseArgs),
    /// Commit the draft as the environment's next revision.
    Commit(super::env_store::CommitArgs),
    /// Show or choose where the environment's models come from: provider keys, a Databricks
    /// CLI profile, or the Neon AI Gateway of its branch (`--upstream`).
    Models(super::models::ModelsArgs),
    /// List the environment's revisions.
    Revisions(super::env_store::RevisionsArgs),
    /// Diff two revisions, or a revision and the draft (head → draft by default).
    Diff(super::env_store::DiffArgs),
    /// Export a revision as an environment directory (`env.toml` and module manifests).
    Export(super::env_store::ExportArgs),
    /// Rename an environment, keeping its revisions and vars (once it has no instance).
    Rename(super::env_store::RenameArgs),
    /// Delete an environment from its workspace, with its revisions and instances.
    Rm(super::env_store::RmArgs),
}

#[derive(Args, Clone)]
pub struct EnvNewArgs {
    /// Environment / compose project name. Also the default output directory.
    pub name: String,

    /// Output directory (defaults to `./<name>`).
    #[clap(long, short)]
    pub out_dir: Option<PathBuf>,

    /// Module ids to select, e.g. `--select postgres,mlflow`. Repeatable and
    /// comma-separated. The gateway is included unless `--no-gateway`. When empty in
    /// interactive mode the wizard starts from the default lakehouse selection.
    #[clap(long = "select", value_name = "MODULE[,MODULE]", value_delimiter = ',')]
    pub select: Vec<String>,

    /// Turn on the identity platform feature: the gateway requires sign-in on its API and UI
    /// routes, and services that can take the signed-in user do. Optionally names the
    /// provider (`--identity=authelia`); the catalog's default otherwise.
    #[clap(
        long,
        alias = "auth",
        value_name = "PROVIDER",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = DEFAULT_PROVIDER,
    )]
    pub identity: Option<String>,

    /// Turn on the policy platform feature: an authorization engine (bundled OPA: Rego
    /// policies) for the gateway, which asks it about every signed-in request (with
    /// `--identity`), and for services that authorize their own callers (Unity Catalog).
    /// Needs neither the gateway nor `--identity`. Optionally names the provider
    /// (`--policy=olai-pdp`).
    #[clap(
        long,
        value_name = "PROVIDER",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = DEFAULT_PROVIDER,
    )]
    pub policy: Option<String>,

    /// Turn on the observability platform feature: the gateway and every service that can
    /// export traces send them to the tracing backend (bundled Jaeger). Optionally names the
    /// provider (`--observability=jaeger`).
    #[clap(
        long,
        value_name = "PROVIDER",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = DEFAULT_PROVIDER,
    )]
    pub observability: Option<String>,

    /// Run without a gateway: publish each service on its own host port (e.g. Unity
    /// Catalog at `localhost:8080`). For bare deployments of a service and its backends.
    #[clap(long, conflicts_with = "identity")]
    pub no_gateway: bool,

    /// Knob override, `module.key=value` (e.g. `--set postgres.image=postgres:17`).
    /// Repeatable. A value set here is not asked for again by the wizard.
    #[clap(long = "set", value_name = "MODULE.KEY=VALUE", value_parser = parse_knob_override)]
    pub knobs: Vec<((String, String), String)>,

    /// Prefer a provider for a resource role, `role=provider[,provider...]`
    /// (e.g. `--prefer object_store=azurite,rustfs`). Repeatable.
    #[clap(long = "prefer", value_name = "ROLE=PROVIDER[,PROVIDER]", value_parser = parse_selection)]
    pub prefer: Vec<(String, Vec<String>)>,

    /// Deploy target the environment runs on (default `compose`, Docker Compose).
    #[clap(long, value_name = "TARGET")]
    pub target: Option<String>,

    /// Gateway host-published port (default 9080).
    #[clap(long)]
    pub gateway_host_port: Option<u16>,

    /// Root data directory injected as `${DATA_ROOT}` (default `./.data`).
    #[clap(long)]
    pub data_root: Option<String>,

    /// The release the environment's Neon Functions deploy from (`[context.neon_release]`),
    /// of the repository TRESTLE_RELEASE_REPOSITORY names (`owner/name`), its sign-in pages
    /// served from TRESTLE_RELEASE_WEB_ORIGIN (`https://…`). With that release's
    /// `manifest.json` saved as `neon-manifest.json` beside env.toml, rendering writes their
    /// deploy repository under `neon/`, which needs the web origin.
    #[clap(long, value_name = "VERSION")]
    pub neon_release: Option<String>,

    /// Generate a Python client workspace (uv + marimo) under `client/`.
    #[clap(long)]
    pub client: bool,

    /// Also add the selected services' example notebooks to the client
    /// workspace. Implies `--client`.
    #[clap(long)]
    pub client_examples: bool,

    /// Skip all prompts and take the recommended defaults: the default lakehouse
    /// selection (unless `--select` is given) with every knob at its default
    /// (unless `--set`). Customize later by editing `env.toml`.
    #[clap(long, short = 'y', conflicts_with = "non_interactive")]
    pub defaults: bool,

    /// Ask every knob in the wizard, including advanced ones (container images,
    /// log levels), instead of offering the recommended defaults first.
    #[clap(long, conflicts_with_all = ["defaults", "non_interactive"])]
    pub advanced: bool,

    /// Skip all prompts. A required knob with no value is an error in this mode.
    #[clap(long)]
    pub non_interactive: bool,

    /// Render into the output directory even if it already exists and is
    /// non-empty. Generated files are overwritten; other files are left alone.
    #[clap(long)]
    pub force: bool,
}

#[derive(Args, Clone)]
pub struct EnvRenderArgs {
    /// Directory containing `env.toml` (defaults to the current directory).
    #[clap(default_value = ".")]
    pub dir: PathBuf,

    /// Write rendered artifacts here (defaults to the `env.toml` directory).
    #[clap(long, short)]
    pub out_dir: Option<PathBuf>,

    /// Render even if the output directory is non-empty (overwrites generated files).
    #[clap(long)]
    pub force: bool,
}

#[derive(Args, Clone)]
pub struct EnvDiagramArgs {
    /// Directory containing `env.toml` (defaults to the current directory).
    #[clap(default_value = ".")]
    pub dir: PathBuf,

    /// Wrap the diagram in a ```` ```mermaid ```` fence, ready to paste into Markdown.
    #[clap(long)]
    pub fenced: bool,
}

#[derive(Args, Clone)]
pub struct EnvListModulesArgs {
    /// Also print each module's knobs.
    #[clap(long)]
    pub knobs: bool,

    /// Print the catalog as JSON: every module with its model ref, role, knobs, and helpers,
    /// plus the catalog's identity (as `plan.json` records it).
    #[clap(long)]
    pub json: bool,

    /// Include the module manifests the `env.toml` in this directory lists.
    #[clap(long)]
    pub dir: Option<PathBuf>,
}

/// Parse a `module.key=value` override. The value is split on the *first* `=`
/// (so a value may itself contain `=`, e.g. a connection string), and the
/// `module.key` left-hand side on its *first* `.`.
pub(super) fn parse_knob_override(
    s: &str,
) -> std::result::Result<((String, String), String), String> {
    let (lhs, value) = s
        .split_once('=')
        .ok_or_else(|| format!("expected module.key=value, got `{s}`"))?;
    let (module, knob) = lhs
        .split_once('.')
        .ok_or_else(|| format!("expected module.key=value, got `{s}`"))?;
    let (module, knob) = (module.trim(), knob.trim());
    if module.is_empty() || knob.is_empty() {
        return Err(format!("expected module.key=value, got `{s}`"));
    }
    Ok(((module.to_string(), knob.to_string()), value.to_string()))
}

pub fn run(cmd: EnvCommand) -> Result<()> {
    match cmd {
        EnvCommand::New(args) => run_new(*args),
        EnvCommand::Render(args) => run_render(args),
        EnvCommand::ListModules(args) => run_list_modules(args),
        EnvCommand::Diagram(args) => run_diagram(args),
        EnvCommand::Create(args) => super::env_store::run_create(args),
        EnvCommand::Show(args) => super::env_store::run_show(args),
        EnvCommand::AddModule(args) => super::env_store::run_add_module(args),
        EnvCommand::RemoveModule(args) => super::env_store::run_remove_module(args),
        EnvCommand::SetKnob(args) => super::env_store::run_set_knob(args),
        EnvCommand::SetRelease(args) => super::env_store::run_set_release(args),
        EnvCommand::Commit(args) => super::env_store::run_commit(args),
        EnvCommand::Models(args) => super::models::run_models(args),
        EnvCommand::Revisions(args) => super::env_store::run_revisions(args),
        EnvCommand::Diff(args) => super::env_store::run_diff(args),
        EnvCommand::Export(args) => super::env_store::run_export(args),
        EnvCommand::Rename(args) => super::env_store::run_rename(args),
        EnvCommand::Rm(args) => super::env_store::run_rm(args),
    }
}

/// What a platform-feature flag given without a value stands for: the catalog's provider.
const DEFAULT_PROVIDER: &str = "default";

/// A platform-feature flag's value as the feature's provider choice.
fn feature_choice(flag: &str) -> FeatureChoice {
    match flag {
        DEFAULT_PROVIDER | "true" => FeatureChoice::Default,
        provider => FeatureChoice::Provider(ModuleId::from(provider)),
    }
}

fn run_new(args: EnvNewArgs) -> Result<()> {
    let out_dir = args
        .out_dir
        .clone()
        .unwrap_or_else(|| PathBuf::from(&args.name));
    if let Some(parent) = out_dir
        .parent()
        .filter(|p| p.join(WORKSPACE_FILE).is_file())
    {
        eprintln!(
            "warning: {} is a workspace; `trestle workspace add {}` gives the environment its \
             own ports and project name",
            parent.display(),
            args.name
        );
    }
    new_env(args, None).map(drop)
}

/// Create the environment `args` describes, as `trestle env new` does. As a workspace
/// `member`, it is planned in the workspace's placement (see [`WorkspaceManifest::apply`]),
/// which `env.toml` doesn't record. Returns whether the environment was written (the wizard can
/// be cancelled).
pub(super) fn new_env(
    args: EnvNewArgs,
    member: Option<(&WorkspaceManifest, &WorkspaceEnv)>,
) -> Result<bool> {
    validate_name("env name", &args.name)?;
    let out_dir = args
        .out_dir
        .clone()
        .unwrap_or_else(|| PathBuf::from(&args.name));
    ensure_writable_dir(&out_dir, args.force)?;

    let catalog = baseline_catalog_with(&load_local_credentials(&out_dir)?);

    // `--defaults` and `--non-interactive` both skip every prompt; only the
    // latter is strict about an explicit selection.
    let interactive = !args.non_interactive && !args.defaults;

    // Seed the selection + knob overrides from CLI flags. When nothing was
    // selected, start from the default lakehouse: as the wizard's pre-checks, or
    // as-is under `--defaults`.
    let mut selection = if args.select.is_empty() && !args.non_interactive {
        baseline_selection()
    } else {
        Selection::modules(args.select.iter().cloned())
    };
    selection.gateway = if args.no_gateway {
        GatewaySettings::DIRECT
    } else {
        GatewaySettings::OPEN
    };
    for (feature, flag) in [
        (PlatformFeature::Identity, &args.identity),
        (PlatformFeature::Policy, &args.policy),
        (PlatformFeature::Observability, &args.observability),
    ] {
        if let Some(flag) = flag {
            selection.platform.set(feature, Some(feature_choice(flag)));
        }
    }
    let access_preset = args.identity.is_some()
        || args.policy.is_some()
        || args.observability.is_some()
        || args.no_gateway;
    for ((module, knob), value) in &args.knobs {
        selection
            .knob_overrides
            .entry(ModuleId::from(module.as_str()))
            .or_default()
            .insert(knob.clone(), value.clone());
    }
    selection.client.python = args.client || args.client_examples;
    selection.client.examples = args.client_examples;

    // The context carries the environment-level facts the planner can't derive.
    let mut ctx = PlanCtx {
        env_name: args.name.clone(),
        ..PlanCtx::default()
    };
    if let Some(target) = &args.target {
        ctx.target = TargetId::from(target.as_str());
    }
    if let Some(port) = args.gateway_host_port {
        if member.is_some() {
            return Err(Error::other(
                "--gateway-host-port can't be used in a workspace: the workspace assigns ports",
            ));
        }
        ctx.gateway_host_port = port;
    }
    if let Some(root) = &args.data_root {
        ctx.data_root = root.clone();
    }
    if let Some(version) = &args.neon_release {
        // Of TRESTLE_RELEASE_REPOSITORY's repository and TRESTLE_RELEASE_WEB_ORIGIN's origin,
        // so the deploy repository it renders names where to fetch it and where its sign-in
        // pages are.
        let defaults = ReleaseDefaults::from_env();
        ctx.neon_release = Some(NeonRelease {
            version: version.clone(),
            repository: defaults.repository,
            web_origin: defaults.web_origin,
        });
    }
    for (role, providers) in &args.prefer {
        ctx.provider_preference.insert(
            role.clone(),
            providers
                .iter()
                .map(|p| ModuleId::from(p.as_str()))
                .collect(),
        );
    }
    if let Some((workspace, env)) = member {
        workspace.apply(env, &mut ctx);
    }

    // Interactive: let the wizard pick modules and fill the knobs the user wants
    // to change (by default none). The client workspace is only asked about when
    // no `--client*` flag already decided it.
    if interactive {
        let mode = args.advanced.then_some(wizard::Mode::All);
        let ask_client = !(args.client || args.client_examples);
        wizard::run(
            &catalog,
            &ctx,
            &mut selection,
            access_preset,
            mode,
            ask_client,
        )?;
    }

    // Plan, then materialize + persist. This is the shared core with `env render`.
    // Secrets are runtime-only (never persisted): resolve them for this render only.
    let plan = match catalog.plan(
        &selection,
        &PlanCtx {
            secrets: Some(load_secrets(&out_dir)?),
            release_manifest: load_release_manifest(&out_dir)?,
            ..ctx.clone()
        },
    ) {
        // A hosted provider needs secrets that aren't set yet: keep the choices in env.toml so
        // setting them and running `env render` picks up where this left off.
        Err(PlanError::UnresolvedSecrets { vars }) => {
            let preview = catalog.plan(&selection, &ctx).map_err(map_plan_err)?;
            persist_manifest(
                &preview,
                &EnvManifest::new(selection.clone(), ctx.clone()),
                &out_dir,
            )?;
            write_deploy_guide(&preview, &out_dir)?;
            return Err(unset_secrets(
                &vars,
                &out_dir,
                "saved env.toml and README.md",
            ));
        }
        plan => plan.map_err(map_plan_err)?,
    };

    let summary = config_summary(&plan, &selection, &out_dir);
    if !interactive {
        println!("{summary}\n");
        println!("{}", layout_report(&plan));
    } else {
        cliclack::note("Configuration", summary).map_err(Error::prompt)?;
        cliclack::note("Gateway layout", layout_report(&plan)).map_err(Error::prompt)?;
        let proceed = cliclack::confirm("Render this environment?")
            .initial_value(true)
            .interact()
            .map_err(Error::prompt)?;
        if !proceed {
            cliclack::outro_cancel("Cancelled.").map_err(Error::prompt)?;
            return Ok(false);
        }
    }

    write_env(&plan, &selection, &ctx, &out_dir)?;
    report_written(&plan, &out_dir);
    Ok(true)
}

/// Materialize a plan to `dir` and persist the `env.toml` manifest beside it.
/// The pure core shared by `env new` and `env render`, with no prompting so it
/// is directly exercisable in tests.
fn write_env(
    plan: &olai_stack_topology::Plan,
    selection: &Selection,
    ctx: &PlanCtx,
    dir: &Path,
) -> Result<()> {
    let manifest = EnvManifest::new(selection.clone(), ctx.clone());
    write_rendered(plan, &manifest, &baseline_catalog(), dir)?;
    persist_manifest(plan, &manifest, dir)
}

/// The file every render writes beside `compose.yaml`: the settled plan as JSON.
pub const PLAN_JSON: &str = "plan.json";

/// Materialize `plan` (planned from `manifest` against `catalog`) to `dir`, with its
/// [`PLAN_JSON`] export of the same plan beside the files.
fn write_rendered(
    plan: &olai_stack_topology::Plan,
    manifest: &EnvManifest,
    catalog: &Catalog,
    dir: &Path,
) -> Result<()> {
    let materialized = plan.materialize().map_err(map_render_err)?;
    let export = plan_export(plan, &materialized, manifest, catalog, &export_meta())
        .and_then(|export| plan_export_json(&export))
        .map_err(|e| Error::other(format!("serializing {PLAN_JSON}: {e}")))?;
    materialized
        .write_to(dir)
        .map_err(|e| Error::io_at(dir, e))?;
    let path = dir.join(PLAN_JSON);
    std::fs::write(&path, export).map_err(|e| Error::io_at(&path, e))
}

/// This build's provenance for [`PLAN_JSON`]. `TRESTLE_REVISION`, when set at build time,
/// records the source revision; without it the output stays identical across rebuilds.
fn export_meta() -> ExportMeta {
    ExportMeta::new(Generator {
        name: "trestle".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        revision: option_env!("TRESTLE_REVISION").map(str::to_string),
    })
}

/// The catalog `manifest` plans against: the baseline, with the module manifests its
/// `[catalog] manifests` lists (relative to `dir`) merged over it in order, so a manifest
/// module with a baseline id replaces that module.
pub(super) fn load_catalog(manifest: &EnvManifest, dir: &Path) -> Result<Catalog> {
    let mut catalog = baseline_catalog_with(&load_local_credentials(dir)?);
    for rel in &manifest.catalog.manifests {
        let path = dir.join(rel);
        let text = std::fs::read_to_string(&path).map_err(|e| Error::io_at(&path, e))?;
        let custom =
            Catalog::from_manifests([text.as_str()]).map_err(|e| Error::yaml_at(&path, e))?;
        catalog = catalog.merge(custom);
    }
    Ok(catalog)
}

/// Persist `manifest` as the `env.toml` in `dir`, followed by a commented reference of what
/// `plan` (planned from it) leaves at its defaults.
fn persist_manifest(
    plan: &olai_stack_topology::Plan,
    manifest: &EnvManifest,
    dir: &Path,
) -> Result<()> {
    let selection = &manifest.selection;
    std::fs::create_dir_all(dir).map_err(|e| Error::io_at(dir, e))?;
    let manifest_path = dir.join("env.toml");
    manifest
        .write_to(&manifest_path)
        .map_err(map_manifest_err)?;
    // Defaults are listed as comments, not written as overrides, so a later
    // trestle release's defaults (e.g. image bumps) still apply on re-render.
    let reference = knob_reference(plan, selection) + &hosted_reference(plan, selection);
    if !reference.is_empty() {
        use std::io::Write as _;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&manifest_path)
            .and_then(|mut f| f.write_all(reference.as_bytes()))
            .map_err(|e| Error::io_at(&manifest_path, e))?;
    }
    Ok(())
}

/// The knob values `selection` overrides, as `module.key = value` lines.
fn non_default_knobs(selection: &Selection) -> Vec<String> {
    selection
        .knob_overrides
        .iter()
        .flat_map(|(module, knobs)| {
            knobs
                .iter()
                .map(move |(key, value)| format!("{module}.{key} = {value}"))
        })
        .collect()
}

/// A short, human summary of what is about to be rendered: the planned modules
/// and only the knobs that differ from their defaults.
fn config_summary(plan: &olai_stack_topology::Plan, selection: &Selection, dir: &Path) -> String {
    let modules: Vec<String> = plan
        .graph
        .nodes
        .iter()
        .map(|m| m.id().to_string())
        .collect();
    // Who signs requests in: the forward-auth provider's cluster, or the OpenID Connect provider.
    let sign_in = plan
        .gateway
        .auth
        .as_ref()
        .map(|a| a.cluster.clone())
        .or_else(|| plan.gateway.jwt.as_ref().map(|j| j.provider.to_string()));
    let access = match (sign_in, &plan.gateway.policy) {
        _ if !plan.has_gateway() => "none (each service on its own host port)".to_string(),
        (None, _) => "open (no sign-in)".to_string(),
        (Some(provider), None) => format!("sign-in ({provider})"),
        (Some(provider), Some(policy)) => {
            format!("sign-in + policy ({provider}, {})", policy.cluster)
        }
    };
    let platform: Vec<String> = plan
        .stack_facts
        .platform
        .iter()
        .map(|(feature, provider)| format!("{feature} ({provider})"))
        .collect();
    let platform = if platform.is_empty() {
        "none".to_string()
    } else {
        platform.join(", ")
    };
    let overrides = non_default_knobs(selection);
    let settings = if overrides.is_empty() {
        "all defaults".to_string()
    } else {
        format!("\n  {}", overrides.join("\n  "))
    };
    format!(
        "Modules:  {}\nGateway:  {access}\nPlatform: {platform}\nSettings: {settings}\nCustomize later: edit {}/env.toml, then `trestle env render {}`",
        modules.join(", "),
        dir.display(),
        dir.display(),
    )
}

/// A commented TOML block for the end of `env.toml` that lists every knob of the
/// planned modules that `selection` leaves at its default, with that default. It
/// makes the edit surface discoverable without pinning anything.
///
/// A module with no overrides gets a commented table header to uncomment; one
/// that already has a `[selection.knob_overrides.<id>]` table above only lists
/// its remaining keys, since TOML forbids defining the same table twice.
fn knob_reference(plan: &olai_stack_topology::Plan, selection: &Selection) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    for module in &plan.graph.nodes {
        let id = module.id();
        let overridden = selection.knob_overrides.get(id);
        let remaining: Vec<(&Knob, &str)> = module
            .knobs()
            .iter()
            .filter(|k| overridden.is_none_or(|o| !o.contains_key(&k.key)))
            .filter_map(|k| Some((k, k.default.as_deref()?)))
            .collect();
        if remaining.is_empty() {
            continue;
        }
        out.push('\n');
        if overridden.is_some() {
            let _ = writeln!(out, "# more for [selection.knob_overrides.{id}] above:");
        } else {
            let _ = writeln!(out, "# [selection.knob_overrides.{id}]");
        }
        for (knob, default) in remaining {
            let _ = writeln!(out, "# {} = {}", knob.key, toml_string(default));
        }
    }
    if out.is_empty() {
        return out;
    }
    format!(
        "\n# --- Available knobs (defaults shown; uncomment to override) ---\n\
         # Values are strings. See `trestle env list-modules --knobs` for what each does.\n{out}"
    )
}

/// A commented TOML block for the end of `env.toml` showing the connection each planned hosted
/// provider uses by default (`selection` doesn't configure it), to uncomment and edit, plus the
/// env vars its `${VAR}` references read.
fn hosted_reference(plan: &olai_stack_topology::Plan, selection: &Selection) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    for (id, resource) in &plan.hosted {
        if selection.hosted.contains_key(id) {
            continue;
        }
        let vars: Vec<String> = resource.connection.secret_refs().into_iter().collect();
        // Nested maps over the resource itself (not a `toml::Table`, which sorts keys) keep the
        // connection's fields in declaration order, `kind` first.
        let table = std::collections::BTreeMap::from([(
            "selection",
            std::collections::BTreeMap::from([(
                "hosted",
                std::collections::BTreeMap::from([(id, resource)]),
            )]),
        )]);
        let block = toml::to_string_pretty(&table).expect("a hosted resource serializes");
        out.push('\n');
        if !vars.is_empty() {
            let _ = writeln!(out, "# {id} reads: {}", vars.join(", "));
        }
        for line in block.lines().filter(|l| !l.is_empty()) {
            let _ = writeln!(out, "# {line}");
        }
    }
    if out.is_empty() {
        return out;
    }
    format!(
        "\n# --- Hosted connections (defaults shown; uncomment to configure) ---\n\
         # Set the `${{VAR}}` secrets in the environment or `{SECRETS_FILE}`; never write them here.\n{out}"
    )
}

/// `value` as a TOML basic string literal.
fn toml_string(value: &str) -> String {
    toml::Value::String(value.to_string()).to_string()
}

fn report_written(plan: &olai_stack_topology::Plan, dir: &Path) {
    print!("{}", next_steps(plan, dir));
}

/// Write just the deployment guide of `preview` (a plan made without secrets) to `dir`: the
/// README and the `deploy/` scripts, whose steps create the hosted resources and save their
/// secrets. The rest of the stack needs those secrets to render.
fn write_deploy_guide(preview: &olai_stack_topology::Plan, dir: &Path) -> Result<()> {
    let materialized = preview.materialize().map_err(map_render_err)?;
    let guide = MaterializedOutput {
        files: materialized
            .files
            .into_iter()
            .filter(|f| {
                f.path == DEPLOY_README_PATH
                    || f.path.starts_with(&format!("{DEPLOY_SCRIPTS_DIR}/"))
            })
            .collect(),
        deploy: materialized.deploy,
    };
    guide.write_to(dir).map_err(|e| Error::io_at(dir, e))
}

/// The error for hosted secrets `vars` that aren't set yet, pointing at the deployment guide
/// in `dir` that creates them; `saved` says what was written anyway.
fn unset_secrets(vars: &[String], dir: &Path, saved: &str) -> Error {
    let dir = dir.display();
    Error::other(format!(
        "hosted resources reference unset secrets: {}",
        vars.join(", ")
    ))
    .with_hint(format!(
        "{saved} in {dir}: follow its Provision steps to create the resources (the scripts save \
         what they create to `{SECRETS_FILE}`), or export the secrets, then run \
         `trestle env render {dir}`"
    ))
}

/// What to do after rendering: start the stack, where it is reachable, and the generated
/// files a user is expected to read or edit.
fn next_steps(plan: &olai_stack_topology::Plan, dir: &Path) -> String {
    use std::fmt::Write as _;

    let dir = dir.display();
    let mut out = format!("Wrote composed environment to {dir}\n\nNext steps:\n");
    // Steps to do before the stack starts (creating hosted resources, reviewing accounts).
    let kubernetes = plan.target == olai_stack_topology::TargetId::kubernetes();
    let target: &dyn olai_stack_topology::DeployTarget = if kubernetes {
        &olai_stack_topology::Kubernetes
    } else {
        &olai_stack_topology::Compose
    };
    let before_start = olai_stack_topology::render_steps(plan, target).map_or(0, |steps| {
        steps
            .iter()
            .filter(|s| s.phase < DeployPhase::Start)
            .count()
    });
    if before_start > 0 {
        let _ = writeln!(
            out,
            "  First:     {DEPLOY_README_PATH}  ({before_start} deployment step{} before starting)",
            if before_start == 1 { "" } else { "s" }
        );
    }
    if kubernetes {
        let _ = writeln!(
            out,
            "  trestle up <ws>/<env> --kube-context <context>  (or helm, as README.md shows)"
        );
    } else {
        let _ = writeln!(out, "  cd {dir} && docker compose up -d --wait");
    }
    match plan.gateway_url() {
        Some(url) => {
            let _ = writeln!(out, "  Gateway:   {url}  (routes: LAYOUT.md)");
        }
        None => {
            let _ = writeln!(
                out,
                "  Services:  no gateway; each on its own host port  (URLs: LAYOUT.md)"
            );
        }
    }
    if let (Some(_), true) = (&plan.gateway.secure, kubernetes) {
        let _ = writeln!(
            out,
            "  Trust:     README.md  (copy the gateway's local CA out of its pod)"
        );
    } else if let Some(secure) = &plan.gateway.secure {
        let _ = writeln!(
            out,
            "  Trust:     docker compose cp {}:{} .  (the gateway's local CA, for your browser or `curl --cacert`)",
            secure.mint_service, secure.trust.ca_pem
        );
    }
    if plan.gateway.auth.is_some() {
        let _ = writeln!(
            out,
            "  Sign in:   demo / authelia by default  (accounts: modules/authelia/users.yml, see README.md; APIs take basic auth)"
        );
    } else if plan
        .gateway
        .jwt
        .as_ref()
        .is_some_and(|j| j.provider.as_str() == "authelia")
    {
        let _ = writeln!(
            out,
            "  Sign in:   demo / authelia by default  (accounts: modules/authelia/users.yml, see README.md; APIs take an Authelia access token)"
        );
    }
    if plan
        .stack_facts
        .platform
        .contains_key(&PlatformFeature::Policy)
    {
        let _ = writeln!(
            out,
            "  Policy:    policies/  (yours to edit, see README.md; the defaults are placeholders)"
        );
    }
    let _ = writeln!(
        out,
        "  Clients:   {} (host) or {} (in-network): endpoints only, no credentials",
        olai_stack_topology::CLIENT_HOST_ENV_PATH,
        olai_stack_topology::CLIENT_CONTAINER_ENV_PATH,
    );
    if let Some(url) = plan.client_env_host.get("MARIMO_URL") {
        // The stack serves the workspace itself (the `marimo` module).
        let _ = writeln!(
            out,
            "  Notebooks: {url}/  (hosted; edits land in {dir}/{})",
            olai_stack_topology::PYTHON_CLIENT_DIR,
        );
    } else if plan.python_client.is_some() {
        let _ = writeln!(
            out,
            "  Notebooks: cd {dir}/{} && uv sync && uv run marimo edit notebooks",
            olai_stack_topology::PYTHON_CLIENT_DIR,
        );
    }
    if let Some(url) = plan.client_env_host.get("PUPPYGRAPH_URL") {
        let _ = writeln!(
            out,
            "  Graph:     {url}  (schema: graphs/puppygraph/schema.json; then `docker compose up puppygraph-schema`)"
        );
    }
    if let Some(url) = plan.client_env_host.get("RIVERS_URL") {
        let _ = writeln!(
            out,
            "  Pipelines: {url}  (code: pipelines/rivers/; reload the code location from the UI after editing)"
        );
    }
    let _ = writeln!(
        out,
        "  Re-render: edit env.toml, then `trestle env render {dir}`"
    );
    out
}

/// The `env.toml` in `dir`, with a hint to create one when it is missing.
fn read_env_manifest(dir: &Path) -> Result<EnvManifest> {
    EnvManifest::read_from(&dir.join("env.toml")).map_err(|e| {
        map_manifest_err(e).with_hint(format!(
            "expected an `env.toml` in {} — create one with `trestle env new`",
            dir.display()
        ))
    })
}

fn run_render(args: EnvRenderArgs) -> Result<()> {
    let workspace = workspace_of(&args.dir)?;
    let member = workspace
        .as_ref()
        .and_then(|(dir, ws)| Some((ws, member_at(ws, dir, &args.dir)?)));
    render_env(&args.dir, args.out_dir.as_deref(), args.force, member).map(drop)
}

/// The workspace `dir` belongs to, if its parent holds a [`WORKSPACE_FILE`]: the workspace
/// directory and its manifest.
fn workspace_of(dir: &Path) -> Result<Option<(PathBuf, WorkspaceManifest)>> {
    let Some(parent) = std::fs::canonicalize(dir)
        .ok()
        .and_then(|d| d.parent().map(Path::to_path_buf))
    else {
        return Ok(None);
    };
    let path = parent.join(WORKSPACE_FILE);
    if !path.is_file() {
        return Ok(None);
    }
    let manifest = WorkspaceManifest::read_from(&path)
        .map_err(|e| Error::other(format!("{}: {e}", path.display())))?;
    Ok(Some((parent, manifest)))
}

/// The member of `workspace` (in `workspace_dir`) whose directory is `dir`.
pub(super) fn member_at<'a>(
    workspace: &'a WorkspaceManifest,
    workspace_dir: &Path,
    dir: &Path,
) -> Option<&'a WorkspaceEnv> {
    let dir = std::fs::canonicalize(dir).ok()?;
    workspace
        .envs
        .iter()
        .find(|e| std::fs::canonicalize(workspace_dir.join(&e.path)).ok() == Some(dir.clone()))
}

/// Re-render the environment in `dir` from its `env.toml` into `out_dir` (default `dir`), as
/// `trestle env render` does, and return its plan. As a workspace `member`, it is planned in the
/// placement the workspace gives it (ports, names, mesh); `env.toml` never records that.
pub(super) fn render_env(
    dir: &Path,
    out_dir: Option<&Path>,
    force: bool,
    member: Option<(&WorkspaceManifest, &WorkspaceEnv)>,
) -> Result<olai_stack_topology::Plan> {
    let mut manifest = read_env_manifest(dir)?;

    let catalog = load_catalog(&manifest, dir)?;
    let out_dir = out_dir.unwrap_or(dir);
    // The manifest dir is expected to be non-empty (it holds env.toml); only
    // guard a *different* output dir against clobbering unrelated files.
    if out_dir != dir {
        ensure_writable_dir(out_dir, force)?;
    }
    if let Some((workspace, env)) = member {
        workspace.apply(env, &mut manifest.context);
    }

    manifest.context.secrets = Some(load_secrets(dir)?);
    manifest.context.release_manifest = load_release_manifest(dir)?;
    // A pin without a web origin takes TRESTLE_RELEASE_WEB_ORIGIN's, as the state store's do.
    if let Some(pin) = &mut manifest.context.neon_release
        && pin.web_origin.is_none()
    {
        pin.web_origin = ReleaseDefaults::from_env().web_origin;
    }
    let plan = match manifest.plan(&catalog) {
        // The deployment guide creates the hosted resources (and saves their secrets), so
        // write it from a secret-free preview even though the stack can't render yet.
        Err(PlanError::UnresolvedSecrets { vars }) => {
            manifest.context.secrets = None;
            let preview = manifest.plan(&catalog).map_err(map_plan_err)?;
            write_deploy_guide(&preview, out_dir)?;
            return Err(unset_secrets(&vars, out_dir, "updated README.md"));
        }
        plan => plan.map_err(map_plan_err)?,
    };
    println!("{}", layout_report(&plan));
    write_rendered(&plan, &manifest, &catalog, out_dir)?;
    report_written(&plan, out_dir);
    Ok(plan)
}

fn run_diagram(args: EnvDiagramArgs) -> Result<()> {
    let manifest = read_env_manifest(&args.dir)?;
    let catalog = load_catalog(&manifest, &args.dir)?;
    // Secret-free, like the deployment guide's preview: the topology doesn't depend on them.
    let plan = manifest.plan(&catalog).map_err(map_plan_err)?;
    let diagram = graph_mermaid(&graph_dto(&plan));
    if args.fenced {
        print!("```mermaid\n{diagram}```\n");
    } else {
        print!("{diagram}");
    }
    Ok(())
}

fn run_list_modules(args: EnvListModulesArgs) -> Result<()> {
    let (catalog, manifests) = match &args.dir {
        Some(dir) => {
            let manifest =
                EnvManifest::read_from(&dir.join("env.toml")).map_err(map_manifest_err)?;
            (load_catalog(&manifest, dir)?, manifest.catalog.manifests)
        }
        None => (baseline_catalog(), Vec::new()),
    };
    if args.json {
        let listing = catalog_export(&catalog, &manifests, &export_meta())
            .and_then(|export| catalog_export_json(&export))
            .map_err(|e| Error::other(format!("serializing the catalog: {e}")))?;
        print!("{listing}");
        return Ok(());
    }
    for module in catalog.modules() {
        let id = module.id();
        let name = module.display_name().unwrap_or(id.as_str());
        let category = module
            .category()
            .map(|c| format!("  [{c}]"))
            .unwrap_or_default();
        let notebooks = if module.provides().python.notebooks.is_empty() {
            ""
        } else {
            "  (+notebooks)"
        };
        // The planner adds these itself; say how instead of implying `--select`.
        let category = match module.provider_of() {
            _ if module.hosted().is_some() => format!("{category} (hosted: not run)"),
            Some(olai_stack_topology::Role::GATEWAY) => format!("{category} (always included)"),
            Some(olai_stack_topology::Role::AUTH) => format!("{category} (enabled by --identity)"),
            Some(olai_stack_topology::Role::POLICY) => format!("{category} (enabled by --policy)"),
            Some(olai_stack_topology::Role::TRACING) => {
                format!("{category} (enabled by --observability)")
            }
            _ => category,
        };
        match module.summary() {
            Some(summary) => println!("{id}  {name} — {summary}{category}{notebooks}"),
            None => println!("{id}  {name}{category}{notebooks}"),
        }
        if args.knobs {
            for knob in module.knobs() {
                println!("    {}", fmt_knob(knob));
            }
        }
    }
    Ok(())
}

/// One line describing a knob for `env list-modules --knobs`.
fn fmt_knob(knob: &Knob) -> String {
    let kind = match &knob.kind {
        KnobKind::String => "string".to_string(),
        KnobKind::Bool => "bool".to_string(),
        KnobKind::Enum { options } => format!("enum{{{}}}", options.join("|")),
        KnobKind::Integer { min, max } => match (min, max) {
            (Some(lo), Some(hi)) => format!("integer[{lo}..={hi}]"),
            (Some(lo), None) => format!("integer[{lo}..]"),
            (None, Some(hi)) => format!("integer[..={hi}]"),
            (None, None) => "integer".to_string(),
        },
        KnobKind::Port => "port".to_string(),
    };
    let mut line = format!("{} ({kind})", knob.key);
    if knob.required {
        line.push_str(" [required]");
    }
    if knob.advanced {
        line.push_str(" [advanced]");
    }
    if let Some(default) = &knob.default {
        line.push_str(&format!(" default={default}"));
    }
    if let Some(help) = &knob.help {
        line.push_str(&format!(" — {help}"));
    }
    line
}

/// The file beside `env.toml` that may supply secrets for hosted resources (git-ignored).
const SECRETS_FILE: &str = SECRETS_ENV_PATH;

/// The secrets `${VAR}` references in hosted resources resolve against: `KEY=VALUE` lines
/// from [`SECRETS_FILE`] in `dir` (if present), overridden by the process environment.
fn load_secrets(dir: &Path) -> Result<Secrets> {
    let mut secrets = Secrets::new();
    let path = dir.join(SECRETS_FILE);
    if path.is_file() {
        let text = std::fs::read_to_string(&path).map_err(|e| Error::io_at(&path, e))?;
        for (name, value) in parse_env_lines(&text) {
            secrets.insert(name, value);
        }
    }
    for (name, value) in std::env::vars() {
        secrets.insert(name, value);
    }
    Ok(secrets)
}

/// The release manifest saved beside the environment's env.toml in `dir`
/// ([`RELEASE_MANIFEST_FILE`]), if there is one.
fn load_release_manifest(dir: &Path) -> Result<Option<DistributionManifest>> {
    let path = dir.join(RELEASE_MANIFEST_FILE);
    if !path.is_file() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(&path).map_err(|e| Error::io_at(&path, e))?;
    DistributionManifest::from_json(&text)
        .map(Some)
        .map_err(|e| Error::other(format!("{}: {e}", path.display())))
}

/// The in-stack services' credentials an environment in `dir` keeps in [`SECRETS_FILE`] (or the
/// process environment) under their `LOCAL_*` names; the ones not set keep their development
/// defaults.
fn load_local_credentials(dir: &Path) -> Result<LocalCredentials> {
    LocalCredentials::from_secrets(&load_secrets(dir)?)
        .map_err(|e| Error::other(format!("{}: {e}", dir.join(SECRETS_FILE).display())))
}

/// Parse dotenv-style `KEY=VALUE` lines: blank lines and `#` comments are skipped, an
/// `export ` prefix is allowed, and one pair of matching surrounding quotes is stripped.
fn parse_env_lines(text: &str) -> Vec<(String, String)> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| {
            let l = l.strip_prefix("export ").unwrap_or(l);
            let (k, v) = l.split_once('=')?;
            let v = v.trim();
            let v = ['"', '\'']
                .iter()
                .find_map(|q| v.strip_prefix(*q).and_then(|v| v.strip_suffix(*q)))
                .unwrap_or(v);
            Some((k.trim().to_string(), v.to_string()))
        })
        .collect()
}

pub(super) fn map_plan_err(e: PlanError) -> Error {
    let hint = match &e {
        PlanError::UnresolvedSecrets { .. } => format!(
            "export them, or set them in `{SECRETS_FILE}` beside env.toml (it is git-ignored)"
        ),
        PlanError::UnknownTarget(_) => {
            let targets: Vec<String> = builtin_targets().iter().map(|t| t.id().0).collect();
            format!("valid deploy targets: {}", targets.join(", "))
        }
        PlanError::NeonRelease(m) if m.contains("`web_origin`") => format!(
            "set {RELEASE_WEB_ORIGIN_VAR}, or `web_origin` under `[context.neon_release]` in \
             env.toml"
        ),
        _ => "run `trestle env list-modules` to see valid module ids and knobs".to_string(),
    };
    Error::other(format!("planning the environment failed: {e}")).with_hint(hint)
}

fn map_render_err(e: RenderError) -> Error {
    Error::other(format!("rendering the environment failed: {e}"))
}

fn map_manifest_err(e: ManifestError) -> Error {
    Error::other(format!("environment manifest error: {e}"))
}

mod wizard {
    use super::{
        Catalog, Error, FeatureChoice, GatewaySettings, Knob, KnobKind, ModuleId, PlanCtx,
        PlatformFeature, Result, Selection, map_plan_err,
    };
    use olai_stack_topology::{Module, Role};
    use std::collections::BTreeMap;

    /// How much of the knob surface the wizard asks about.
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub enum Mode {
        /// Ask nothing: every knob the CLI didn't `--set` takes its default.
        Defaults,
        /// Ask only the knobs that shape the environment (not [`Knob::advanced`]).
        Key,
        /// Ask the key knobs, then offer each module's advanced knobs.
        All,
    }

    /// Drive the interactive create flow, mutating `selection` in place: pick the
    /// module set and how the gateway guards access (unless `access_preset`), choose
    /// how much to configure (unless `mode` is preset), fill the knobs that mode
    /// covers for every module the plan will run (the gateway included), then (when
    /// `ask_client`) whether to generate the Python client workspace.
    pub fn run(
        catalog: &Catalog,
        ctx: &PlanCtx,
        selection: &mut Selection,
        access_preset: bool,
        mode: Option<Mode>,
        ask_client: bool,
    ) -> Result<()> {
        cliclack::intro("trestle env new").map_err(Error::prompt)?;

        selection.modules = ask_modules(catalog, &selection.modules)?;
        if !access_preset {
            ask_platform(catalog, selection)?;
        }
        let mode = match mode {
            Some(mode) => mode,
            None => ask_mode()?,
        };
        if mode != Mode::Defaults {
            let planned: Vec<ModuleId> = catalog
                .plan(selection, ctx)
                .map_err(map_plan_err)?
                .graph
                .nodes
                .iter()
                .map(|m| m.id().clone())
                .collect();
            configure_knobs(catalog, &planned, &mut selection.knob_overrides, mode)?;
        }
        if ask_client {
            ask_client_workspace(catalog, selection)?;
        }

        Ok(())
    }

    /// Ask whether to generate the Python client workspace and, when any selected module
    /// ships example notebooks, whether to include them.
    fn ask_client_workspace(catalog: &Catalog, selection: &mut Selection) -> Result<()> {
        selection.client.python =
            cliclack::confirm("Generate a Python client workspace (uv + marimo)?")
                .initial_value(false)
                .interact()
                .map_err(Error::prompt)?;
        if !selection.client.python {
            return Ok(());
        }
        // Only directly-selected modules are listed; dependencies pulled in by the planner
        // contribute their notebooks too.
        let with_examples: Vec<&str> = selection
            .modules
            .iter()
            .filter_map(|id| catalog.get(id))
            .filter(|m| !m.provides().python.notebooks.is_empty())
            .map(|m| m.id().as_str())
            .collect();
        if !with_examples.is_empty() {
            selection.client.examples = cliclack::confirm(format!(
                "Include example notebooks ({})?",
                with_examples.join(", ")
            ))
            .initial_value(true)
            .interact()
            .map_err(Error::prompt)?;
        }
        Ok(())
    }

    /// Whether `module` is one the planner adds on its own (see [`Role::PLATFORM`]).
    fn gateway_managed(module: &dyn Module) -> bool {
        module
            .provider_of()
            .is_some_and(|role| Role::PLATFORM.contains(&role))
    }

    /// Multi-select the module set, pre-checking `preselected`. The gateway and its
    /// sign-in / policy providers are not offered: the plan adds them itself. A
    /// preselected one (from `--select`) is kept as-is.
    fn ask_modules(catalog: &Catalog, preselected: &[ModuleId]) -> Result<Vec<ModuleId>> {
        let items: Vec<(String, String, String)> = catalog
            .modules()
            .iter()
            .filter(|m| !gateway_managed(m.as_ref()))
            .map(|m| {
                let id = m.id().to_string();
                let label = m.display_name().unwrap_or(&id).to_string();
                let hint = m.summary().unwrap_or("").to_string();
                (id, label, hint)
            })
            .collect();
        let initial: Vec<String> = preselected.iter().map(ToString::to_string).collect();

        let picked: Vec<String> =
            cliclack::multiselect("Select modules (space to toggle, enter to confirm)")
                .items(&items)
                .initial_values(initial)
                .required(true)
                .interact()
                .map_err(Error::prompt)?;
        let managed = preselected
            .iter()
            .filter(|id| catalog.get(id).is_some_and(|m| gateway_managed(m.as_ref())));
        Ok(managed
            .cloned()
            .chain(picked.into_iter().map(ModuleId::from))
            .collect())
    }

    /// Whether the environment has a gateway, and which platform features it turns on
    /// (identity and policy only with a gateway). Each feature is off, or one of the catalog's
    /// providers of its role.
    fn ask_platform(catalog: &Catalog, selection: &mut Selection) -> Result<()> {
        let gateway = cliclack::select("Gateway?")
            .item(
                true,
                "Gateway",
                "one port, path-routed, with optional sign-in",
            )
            .item(
                false,
                "No gateway",
                "publish each service on its own host port",
            )
            .initial_value(selection.gateway.enabled)
            .interact()
            .map_err(Error::prompt)?;
        selection.gateway = if gateway {
            GatewaySettings::OPEN
        } else {
            GatewaySettings::DIRECT
        };
        for feature in PlatformFeature::ALL {
            // Sign-in is the gateway's; services ask the policy engine themselves.
            if feature == PlatformFeature::Identity && !gateway {
                selection.platform.set(feature, None);
                continue;
            }
            let (prompt, hint) = match feature {
                PlatformFeature::Identity => ("Sign-in?", "the gateway requires single-sign-on"),
                PlatformFeature::Policy => (
                    "Policy?",
                    "an authorization engine for the gateway and capable services",
                ),
                PlatformFeature::Observability => {
                    ("Tracing?", "the gateway and capable services export traces")
                }
            };
            let current = selection
                .platform
                .get(feature)
                .map(|choice| match choice {
                    FeatureChoice::Default => catalog
                        .providers_of(feature.role())
                        .first()
                        .map(|p| p.to_string())
                        .unwrap_or_default(),
                    FeatureChoice::Provider(id) => id.to_string(),
                })
                .unwrap_or_default();
            let mut select = cliclack::select(prompt).item(String::new(), "Off", "");
            for provider in catalog.providers_of(feature.role()) {
                let label = catalog
                    .get(provider)
                    .and_then(|m| m.display_name().map(str::to_string))
                    .unwrap_or_else(|| provider.to_string());
                select = select.item(provider.to_string(), label, hint);
            }
            let picked: String = select
                .initial_value(current)
                .interact()
                .map_err(Error::prompt)?;
            let default = catalog
                .providers_of(feature.role())
                .first()
                .map(|p| p.as_str());
            selection.platform.set(
                feature,
                match picked.as_str() {
                    "" => None,
                    id if Some(id) == default => Some(FeatureChoice::Default),
                    id => Some(FeatureChoice::Provider(ModuleId::from(id))),
                },
            );
        }
        Ok(())
    }

    /// Offer the recommended defaults first; customizing is opt-in.
    fn ask_mode() -> Result<Mode> {
        cliclack::select("How do you want to configure it?")
            .item(
                Mode::Defaults,
                "Use recommended defaults",
                "customize later in env.toml",
            )
            .item(Mode::Key, "Customize key settings", "auth, UIs, models")
            .item(
                Mode::All,
                "Customize everything",
                "also images and other advanced knobs",
            )
            .initial_value(Mode::Defaults)
            .interact()
            .map_err(Error::prompt)
    }

    /// For each selected module, prompt the knobs `mode` covers — skipping any the
    /// CLI already set via `--set`, so a fully-scripted `--set` run asks nothing.
    /// Only answers that differ from a knob's default are recorded, so `env.toml`
    /// pins just what the user changed.
    fn configure_knobs(
        catalog: &Catalog,
        selected: &[ModuleId],
        overrides: &mut BTreeMap<ModuleId, BTreeMap<String, String>>,
        mode: Mode,
    ) -> Result<()> {
        if mode == Mode::Defaults {
            return Ok(());
        }
        for id in selected {
            let Some(module) = catalog.get(id) else {
                continue;
            };
            let unset = |k: &&Knob| !overrides.get(id).is_some_and(|m| m.contains_key(&k.key));
            let (key, advanced): (Vec<&Knob>, Vec<&Knob>) = module
                .knobs()
                .iter()
                .filter(unset)
                .partition(|k| !k.advanced);
            let offer_advanced = mode == Mode::All && !advanced.is_empty();
            if key.is_empty() && !offer_advanced {
                continue;
            }
            cliclack::log::step(format!("Configure {id}")).map_err(Error::prompt)?;
            let mut asked = key;
            if offer_advanced {
                let keys: Vec<&str> = advanced.iter().map(|k| k.key.as_str()).collect();
                let tune = cliclack::confirm(format!(
                    "Change advanced settings for {id}? ({})",
                    keys.join(", ")
                ))
                .initial_value(false)
                .interact()
                .map_err(Error::prompt)?;
                if tune {
                    asked.extend(advanced);
                }
            }
            for knob in asked {
                if let Some(help) = &knob.help {
                    cliclack::log::info(format!("  {help}")).map_err(Error::prompt)?;
                }
                if let Some(value) = prompt_knob(id, knob)?
                    && !is_default(knob, &value)
                {
                    overrides
                        .entry(id.clone())
                        .or_default()
                        .insert(knob.key.clone(), value);
                }
            }
        }
        Ok(())
    }

    /// Whether a prompted `value` equals the knob's default (integers compared
    /// numerically; the other kinds are prompted in their canonical form).
    pub(super) fn is_default(knob: &Knob, value: &str) -> bool {
        let Some(default) = knob.default.as_deref() else {
            return false;
        };
        match knob.kind {
            KnobKind::Integer { .. } | KnobKind::Port => {
                match (default.trim().parse::<i64>(), value.trim().parse::<i64>()) {
                    (Ok(d), Ok(v)) => d == v,
                    _ => default == value,
                }
            }
            _ => default == value,
        }
    }

    /// Render the right `cliclack` control for a knob's [`KnobKind`] and return
    /// the chosen value as a string (the form the engine stores every knob in).
    /// Returns `None` when an optional knob is left blank.
    fn prompt_knob(module: &ModuleId, knob: &Knob) -> Result<Option<String>> {
        let label = knob.title.clone().unwrap_or_else(|| knob.key.clone());
        let prompt = format!("{module}.{label}");
        match &knob.kind {
            KnobKind::Bool => {
                let initial = knob.default.as_deref() == Some("true");
                let value = cliclack::confirm(prompt)
                    .initial_value(initial)
                    .interact()
                    .map_err(Error::prompt)?;
                Ok(Some(value.to_string()))
            }
            KnobKind::Enum { options } => {
                let items: Vec<(String, String, String)> = options
                    .iter()
                    .map(|o| (o.clone(), o.clone(), String::new()))
                    .collect();
                let mut select = cliclack::select(prompt).items(&items);
                if let Some(default) = &knob.default {
                    select = select.initial_value(default.clone());
                }
                Ok(Some(select.interact().map_err(Error::prompt)?))
            }
            KnobKind::Integer { min, max } => prompt_int(prompt, knob, *min, *max),
            KnobKind::Port => prompt_int(prompt, knob, Some(1), Some(65535)),
            KnobKind::String => {
                let mut input = cliclack::input(prompt);
                if let Some(default) = &knob.default {
                    input = input.default_input(default);
                }
                if !knob.required {
                    input = input.required(false);
                }
                let value: String = input.interact().map_err(Error::prompt)?;
                Ok(non_empty(value))
            }
        }
    }

    /// A validated integer/port input honoring an optional inclusive range.
    fn prompt_int(
        prompt: String,
        knob: &Knob,
        min: Option<i64>,
        max: Option<i64>,
    ) -> Result<Option<String>> {
        let mut input =
            cliclack::input(prompt).validate(move |s: &String| validate_int(s, min, max));
        if let Some(default) = &knob.default {
            input = input.default_input(default);
        }
        if !knob.required {
            input = input.required(false);
        }
        let value: String = input.interact().map_err(Error::prompt)?;
        Ok(non_empty(value))
    }

    /// `cliclack` validator: the input parses as an `i64` within `[min, max]`.
    fn validate_int(
        s: &str,
        min: Option<i64>,
        max: Option<i64>,
    ) -> std::result::Result<(), String> {
        // Allow an empty string through so an optional knob can be left blank;
        // `required(false)` lets cliclack accept it, and `non_empty` drops it.
        if s.trim().is_empty() {
            return Ok(());
        }
        let n: i64 = s
            .trim()
            .parse()
            .map_err(|_| format!("`{s}` is not a whole number"))?;
        if let Some(lo) = min
            && n < lo
        {
            return Err(format!("must be at least {lo}"));
        }
        if let Some(hi) = max
            && n > hi
        {
            return Err(format!("must be at most {hi}"));
        }
        Ok(())
    }

    /// `Some(value)` when non-blank, else `None` (an optional knob left empty).
    fn non_empty(value: String) -> Option<String> {
        if value.trim().is_empty() {
            None
        } else {
            Some(value)
        }
    }
}

#[cfg(test)]
mod tests {
    use olai_stack_topology::{
        EnvManifest, KnobKind, ModuleId, PlanCtx, PlatformFeature, Selection, baseline_catalog,
    };

    use super::{
        config_summary, hosted_reference, knob_reference, load_catalog, next_steps,
        parse_env_lines, wizard,
    };

    #[test]
    fn a_render_keeps_the_local_credentials_in_secrets_env() {
        let dir = tempfile::tempdir().unwrap();
        let password = "p".repeat(32);
        std::fs::write(
            dir.path().join("secrets.env"),
            format!("LOCAL_POSTGRES_PASSWORD={password}\n"),
        )
        .unwrap();
        let manifest = EnvManifest::new(Selection::modules(["postgres"]), PlanCtx::default());
        let catalog = load_catalog(&manifest, dir.path()).unwrap();
        let out = manifest.plan(&catalog).unwrap().materialize().unwrap();
        let secret = out
            .files
            .iter()
            .find(|f| f.path == "modules/postgres/secrets/postgres_password")
            .unwrap();
        assert_eq!(secret.contents, format!("{password}\n"));

        // A value a service would refuse is an error, not silently replaced.
        std::fs::write(
            dir.path().join("secrets.env"),
            "LOCAL_POSTGRES_PASSWORD=x\n",
        )
        .unwrap();
        assert!(load_catalog(&manifest, dir.path()).is_err());
    }

    #[test]
    fn env_lines_parse_like_dotenv() {
        let parsed = parse_env_lines(
            "# comment\n\nPG_PASSWORD=s3cr3t\nexport A = \"quoted value\"\nB='x=y'\nnot a pair\n",
        );
        assert_eq!(
            parsed,
            vec![
                ("PG_PASSWORD".to_string(), "s3cr3t".to_string()),
                ("A".to_string(), "quoted value".to_string()),
                ("B".to_string(), "x=y".to_string()),
            ]
        );
    }

    #[test]
    fn next_steps_point_at_the_files_a_user_needs() {
        let plain = baseline_catalog()
            .plan(
                &Selection::modules(["postgres", "mlflow"]),
                &PlanCtx {
                    gateway_host_port: 9090,
                    ..PlanCtx::default()
                },
            )
            .unwrap();
        let text = next_steps(&plain, std::path::Path::new("lh"));
        assert!(text.contains("http://localhost:9090"), "{text}");
        assert!(text.contains("client/host.env"), "{text}");
        assert!(text.contains("trestle env render lh"), "{text}");
        assert!(
            !text.contains("Sign in") && !text.contains("Policy") && !text.contains("Trust"),
            "{text}"
        );

        let guarded = baseline_catalog()
            .plan(
                &Selection::modules(["postgres", "mlflow"])
                    .with_feature(PlatformFeature::Identity)
                    .with_feature(PlatformFeature::Policy),
                &PlanCtx::default(),
            )
            .unwrap();
        let text = next_steps(&guarded, std::path::Path::new("lh"));
        assert!(text.contains("https://lakehouse.localhost:9080"), "{text}");
        assert!(
            text.contains("docker compose cp gateway-certs:/certs/ca.pem ."),
            "{text}"
        );
        assert!(text.contains("modules/authelia/users.yml"), "{text}");
        assert!(text.contains("Policy:    policies/"), "{text}");

        // Policy points at its files with or without the gateway's check.
        let services_only = baseline_catalog()
            .plan(
                &Selection::modules(["postgres", "mlflow"]).with_feature(PlatformFeature::Policy),
                &PlanCtx::default(),
            )
            .unwrap();
        let text = next_steps(&services_only, std::path::Path::new("lh"));
        assert!(text.contains("Policy:    policies/"), "{text}");
        assert!(!text.contains("Sign in"), "{text}");
    }

    #[test]
    fn next_steps_point_at_the_graph_schema() {
        let plan = baseline_catalog()
            .plan(&Selection::modules(["puppygraph"]), &PlanCtx::default())
            .unwrap();
        let text = next_steps(&plan, std::path::Path::new("lh"));
        assert!(text.contains("graphs/puppygraph/schema.json"), "{text}");
        assert!(
            !next_steps(
                &baseline_catalog()
                    .plan(&lakehouse(), &PlanCtx::default())
                    .unwrap(),
                std::path::Path::new("lh")
            )
            .contains("Graph:")
        );
    }

    #[test]
    fn next_steps_point_at_the_pipelines() {
        let plan = baseline_catalog()
            .plan(&Selection::modules(["rivers"]), &PlanCtx::default())
            .unwrap();
        let text = next_steps(&plan, std::path::Path::new("lh"));
        assert!(text.contains("Pipelines: http://localhost:"), "{text}");
        assert!(text.contains("pipelines/rivers/"), "{text}");
    }

    fn lakehouse() -> Selection {
        Selection::modules(["postgres", "mlflow"])
    }

    #[test]
    fn every_image_knob_is_advanced() {
        for module in baseline_catalog().modules() {
            for knob in module.knobs() {
                if knob.key == "image" || knob.key.ends_with("_image") {
                    assert!(
                        knob.advanced,
                        "{}.{} should be advanced",
                        module.id(),
                        knob.key
                    );
                }
            }
        }
        let catalog = baseline_catalog();
        let headwaters = catalog.get(&ModuleId::from("headwaters")).unwrap();
        let serve_ui = headwaters
            .knobs()
            .iter()
            .find(|k| k.key == "serve_ui")
            .unwrap();
        assert!(!serve_ui.advanced, "headwaters.serve_ui is a key setting");
        // Sign-in is a gateway setting now, not a knob to tune.
        let envoy = catalog.get(&ModuleId::from("envoy")).unwrap();
        assert!(envoy.knobs().iter().all(|k| k.key != "auth"));
    }

    #[test]
    fn summary_lists_only_non_default_knobs() {
        let plan = |s: &Selection| baseline_catalog().plan(s, &PlanCtx::default()).unwrap();
        let dir = std::path::Path::new("lh");

        let defaults = lakehouse();
        let text = config_summary(&plan(&defaults), &defaults, dir);
        assert!(text.contains("Settings: all defaults"), "{text}");
        assert!(text.contains("Gateway:  open (no sign-in)"), "{text}");
        assert!(
            text.contains("envoy, ") || text.contains(", envoy"),
            "{text}"
        );
        assert!(text.contains("trestle env render lh"), "{text}");

        let mut tuned = lakehouse();
        tuned
            .knob_overrides
            .entry(ModuleId::from("postgres"))
            .or_default()
            .insert("image".into(), "postgres:17".into());
        let tuned = tuned
            .with_feature(PlatformFeature::Identity)
            .with_feature(PlatformFeature::Policy);
        let text = config_summary(&plan(&tuned), &tuned, dir);
        assert!(text.contains("postgres.image = postgres:17"), "{text}");
        assert!(!text.contains("all defaults"), "{text}");
        assert!(
            text.contains("Gateway:  sign-in + policy (authelia, opa)"),
            "{text}"
        );
        assert!(
            text.contains("Platform: identity (authelia), policy (opa)\n"),
            "{text}"
        );
    }

    #[test]
    fn knob_reference_comments_out_defaults_and_stays_valid_toml() {
        let mut selection = lakehouse().with_feature(PlatformFeature::Identity);
        selection
            .knob_overrides
            .entry(ModuleId::from("envoy"))
            .or_default()
            .insert("image".into(), "envoy:pinned".into());
        let plan = baseline_catalog()
            .plan(&selection, &PlanCtx::default())
            .unwrap();
        let reference = knob_reference(&plan, &selection);

        // Untouched modules get a commented header; overridden ones only their remaining keys.
        assert!(
            reference.contains("# [selection.knob_overrides.postgres]\n# image = \"postgres:18\""),
            "{reference}"
        );
        assert!(
            !reference.contains("# [selection.knob_overrides.envoy]"),
            "{reference}"
        );
        assert!(
            reference.contains("# more for [selection.knob_overrides.envoy] above:"),
            "{reference}"
        );
        assert!(!reference.contains("# image = \"envoyproxy"), "{reference}");
        assert!(reference.contains("# certs_image = "), "{reference}");
        // Sign-in pulls in authelia; its knobs are listed too.
        assert!(
            reference.contains("[selection.knob_overrides.authelia]"),
            "{reference}"
        );
        assert!(
            reference
                .lines()
                .all(|l| l.is_empty() || l.starts_with('#')),
            "{reference}"
        );

        // Appended to the manifest it parses back to the same choices.
        let manifest = EnvManifest::new(selection.clone(), PlanCtx::default());
        let text = format!("{}{reference}", manifest.to_toml().unwrap());
        assert_eq!(EnvManifest::from_toml(&text).unwrap(), manifest);

        // Uncommenting a module's block yields a valid override table.
        let uncommented = reference
            .lines()
            .skip_while(|l| *l != "# [selection.knob_overrides.postgres]")
            .take(2)
            .map(|l| l.trim_start_matches("# "))
            .collect::<Vec<_>>()
            .join("\n");
        let edited =
            EnvManifest::from_toml(&format!("{}\n{uncommented}\n", manifest.to_toml().unwrap()))
                .unwrap();
        assert_eq!(
            edited.selection.knob_overrides[&ModuleId::from("postgres")]["image"],
            "postgres:18"
        );
    }

    #[test]
    fn hosted_reference_shows_the_default_connection_to_uncomment() {
        let selection = Selection::modules(["aws-s3", "unity-catalog-oss"]);
        let plan = baseline_catalog()
            .plan(&selection, &PlanCtx::default())
            .unwrap();
        let reference = hosted_reference(&plan, &selection);
        assert!(
            reference.contains("# aws-s3 reads: AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY"),
            "{reference}"
        );
        assert!(
            reference
                .lines()
                .all(|l| l.is_empty() || l.starts_with('#')),
            "{reference}"
        );
        // Uncommented, it configures the provider with exactly its default.
        let manifest = EnvManifest::new(selection, PlanCtx::default());
        let uncommented: String = reference
            .lines()
            .filter(|l| l.starts_with("# [") || l.contains(" = "))
            .filter(|l| !l.starts_with("# ---"))
            .map(|l| format!("{}\n", l.trim_start_matches("# ")))
            .collect();
        let edited =
            EnvManifest::from_toml(&format!("{}\n{uncommented}", manifest.to_toml().unwrap()))
                .unwrap();
        assert_eq!(
            edited.selection.hosted[&ModuleId::from("aws-s3")],
            olai_stack_topology::HostedKind::S3.default_resource()
        );
        // A configured provider is not repeated.
        assert!(hosted_reference(&plan, &edited.selection).is_empty());
    }

    #[test]
    fn answers_equal_to_the_default_are_not_recorded() {
        let knob = |kind: KnobKind, default: &str| olai_stack_topology::Knob {
            key: "k".into(),
            title: None,
            kind,
            default: Some(default.into()),
            required: false,
            help: None,
            aliases: vec![],
            advanced: false,
        };
        assert!(wizard::is_default(&knob(KnobKind::Bool, "true"), "true"));
        assert!(!wizard::is_default(&knob(KnobKind::Bool, "true"), "false"));
        assert!(wizard::is_default(&knob(KnobKind::Port, "9080"), " 09080"));
        assert!(!wizard::is_default(
            &knob(KnobKind::String, "postgres:16"),
            "postgres:17"
        ));
    }
}
