//! `trestle env models`: where an environment's models come from, its **Models** choice.
//!
//! The upstream is provider keys, a Databricks CLI profile, or the Neon AI Gateway of the
//! environment's branch, through the environment host's `models` (as a desktop app chooses
//! it). The choice writes the profile's two literal variables and the `upstream` knob of
//! `mlflow`, else `omnigent`, and commits the draft when that knob is all it changes.

use clap::{Args, ValueEnum};
use olai_stack_host::models::{ModelsApplied, ModelsChoice, ModelsInfo, UpstreamCheck};
use olai_stack_host::neon::gateway::HttpModels;
use olai_stack_host::neon::{BranchChoice, NeonTarget};
use serde::Serialize;

use super::output::emit;
use super::state::Ctx;
use super::target::Target;
use crate::error::{Error, Result};

#[derive(Args, Clone)]
pub struct ModelsArgs {
    /// `<ws>/<env>`.
    pub target: Target,

    /// Choose the upstream: the providers' keys, a Databricks CLI profile (`--profile`), or
    /// the Neon AI Gateway of the environment's branch. Without it, show the choice.
    #[clap(long, value_enum)]
    pub upstream: Option<Upstream>,

    /// The Databricks CLI profile, for `--upstream databricks` (`databricks auth profiles`).
    #[clap(long, required_if_eq("upstream", "databricks"))]
    pub profile: Option<String>,

    /// The Neon branch whose gateway the environment uses (by name or id), for the check.
    /// Defaults to the branch an instance is bound to, else the workspace project's parent or
    /// default branch. `trestle up --neon-branch` binds one.
    #[clap(long, value_name = "BRANCH")]
    pub neon_branch: Option<String>,

    /// Don't check whether the upstream can serve (for the Neon AI Gateway the check mints
    /// a credential and revokes it again).
    #[clap(long)]
    pub no_check: bool,

    /// Print as JSON.
    #[clap(long)]
    pub json: bool,
}

/// An upstream, as `--upstream` names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Upstream {
    /// The providers' own keys (`ANTHROPIC_API_KEY`, …).
    Keys,
    /// A profile of the Databricks CLI, and its workspace.
    Databricks,
    /// The Neon AI Gateway of the environment's branch.
    Neon,
}

/// What `env models` prints with `--json`, in the host types' camelCase.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ModelsDoc {
    environment: String,
    models: ModelsInfo,
    /// What choosing did, when `--upstream` was given.
    applied: Option<ModelsApplied>,
    /// Whether the upstream can serve, unless `--no-check` (or nothing takes models).
    check: Option<UpstreamCheck>,
    /// Why the check itself failed.
    check_error: Option<String>,
}

pub(super) fn run_models(args: ModelsArgs) -> Result<()> {
    let ctx = Ctx::open()?;
    args.target.no_rev()?;
    let (ws, env) = args.target.environment(&ctx.store)?;
    let host = ctx.host();
    let name = format!("{}/{}", ws.name, env.name);
    let target = neon_target(&ctx, &ws.id.0, args.neon_branch.as_deref());
    let applied = match args.upstream {
        None => None,
        Some(upstream) => {
            let choice = choice_of(&ctx, upstream, args.profile.as_deref())?;
            let applied =
                host.set_models(&env.id.0, &choice, target.as_ref())
                    .map_err(|e| match (&choice, e) {
                        (
                            ModelsChoice::NeonAiGateway,
                            olai_stack_host::models::Error::Invalid(m),
                        ) if m.contains("Neon branch") => Error::other(m).with_hint(format!(
                            "`trestle ws set-neon {} --project <id>`, or `--neon-branch <branch>`",
                            ws.name
                        )),
                        (_, e) => e.into(),
                    })?;
            Some(applied)
        }
    };
    let models = host.models(&env.id.0)?;
    let (check, check_error) = if args.no_check || !models.wants_models {
        (None, None)
    } else {
        let checked = ctx.block_on(async {
            Ok(host
                .check_models(
                    &env.id.0,
                    &models.choice,
                    target.as_ref(),
                    &HttpModels::default(),
                )
                .await)
        })?;
        match checked {
            Ok(check) => (Some(check), None),
            Err(e) => (None, Some(e.to_string())),
        }
    };
    let doc = ModelsDoc {
        environment: name,
        models,
        applied,
        check,
        check_error,
    };
    emit(args.json, "models", &doc, print)
}

/// The Neon branch the environment runs on, as far as the CLI knows it: `--neon-branch`,
/// else a branch still to be made from the workspace's project (read as its parent or
/// default branch). `None` without either: then only a bound instance makes it a branch's.
fn neon_target(ctx: &Ctx, workspace_id: &str, branch: Option<&str>) -> Option<NeonTarget> {
    if let Some(branch) = branch {
        return Some(NeonTarget {
            project: None,
            branch: BranchChoice::Existing {
                branch: branch.to_owned(),
            },
        });
    }
    let neon = ctx.host().neon()?;
    neon.project(workspace_id).ok().map(|_| NeonTarget {
        project: None,
        branch: BranchChoice::New { ttl_hours: None },
    })
}

/// The choice `--upstream` (and `--profile`) name. A profile's workspace comes from the
/// Databricks CLI.
fn choice_of(ctx: &Ctx, upstream: Upstream, profile: Option<&str>) -> Result<ModelsChoice> {
    Ok(match upstream {
        Upstream::Keys => ModelsChoice::Keys,
        Upstream::Neon => ModelsChoice::NeonAiGateway,
        Upstream::Databricks => {
            let profile = profile.ok_or_else(|| Error::other("`--profile` is required"))?;
            let profiles = ctx
                .host()
                .databricks_profiles()
                .map_err(|e| Error::other(e.message))?;
            let Some(found) = profiles.iter().find(|p| p.name == profile) else {
                let names: Vec<&str> = profiles.iter().map(|p| p.name.as_str()).collect();
                return Err(
                    Error::other(format!("the Databricks CLI has no profile `{profile}`"))
                        .with_hint(if names.is_empty() {
                            format!("`databricks auth login -p {profile} --host <workspace URL>`")
                        } else {
                            format!("one of: {}", names.join(", "))
                        }),
                );
            };
            ModelsChoice::DatabricksProfile {
                profile: found.name.clone(),
                host: found.host.clone(),
            }
        }
    })
}

fn describe(choice: &ModelsChoice) -> String {
    match choice {
        ModelsChoice::Keys => "provider keys".into(),
        ModelsChoice::DatabricksProfile { profile, host } => {
            format!("Databricks profile `{profile}` ({host})")
        }
        ModelsChoice::NeonAiGateway => "the Neon AI Gateway of its branch".into(),
    }
}

fn print(doc: &ModelsDoc) {
    let m = &doc.models;
    println!("{}: models from {}", doc.environment, describe(&m.choice));
    if !m.wants_models {
        println!("  nothing in it takes models (add `mlflow` or `omnigent`)");
        return;
    }
    if let Some(applied) = &doc.applied {
        match (applied.committed, applied.needs_commit) {
            (Some(n), _) => println!("  committed r{n}"),
            (None, true) => println!(
                "  the draft has other changes: `trestle env commit {}` to apply it",
                doc.environment
            ),
            (None, false) => {}
        }
    }
    match &m.applied {
        Some(knob) => println!("  head: {}.upstream = {}", knob.module, knob.value),
        None => println!("  head: no `upstream` knob yet (the module's default)"),
    }
    if let ModelsChoice::DatabricksProfile { profile, .. } = &m.choice {
        println!(
            "  `trestle up` serves no token endpoint: set DATABRICKS_TOKEN (`databricks auth \
             token -p {profile}`), which works until it expires"
        );
    }
    if let Some(e) = &doc.check_error {
        println!("  check: couldn't check: {e}");
    }
    let Some(check) = &doc.check else { return };
    match check.problem() {
        Some(problem) => println!("  check: {problem}"),
        None => match check {
            UpstreamCheck::Keys { set, .. } => println!("  check: ok ({} set)", set.join(", ")),
            UpstreamCheck::Databricks { .. } => println!("  check: ok (the profile mints tokens)"),
            UpstreamCheck::Neon(gateway) => println!(
                "  check: ok (branch `{}` serves {} models)",
                gateway.branch_name,
                gateway.models.len()
            ),
        },
    }
}
