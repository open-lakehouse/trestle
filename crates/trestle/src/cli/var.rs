//! `trestle var`: the variables a workspace, an environment or a revision carries.
//!
//! The target picks the set: `<ws>` is the workspace's (every environment sees it), `<ws>/<env>`
//! the environment's (every revision sees it), and `<ws>/<env> --draft` the draft's (frozen into
//! the next revision by `env commit`). `var list <ws>/<env>@<n>` reads a revision's.
//!
//! A `--secret` value goes to the OS keychain; the store keeps only a reference to it.
//!
//! `<ws>/<env> --local` is this machine's own set for the environment: it overrides what the
//! environment shares and stays in the local store, even when the environment is a team's
//! (`--state`). On a team's state a `--secret` goes there by default, since a colleague's
//! keychain doesn't hold this machine's entry; `--shared` puts it in the shared vars anyway.

use std::fmt;
use std::io::{IsTerminal, Read};

use clap::{Args, Subcommand};
use olai_stack_host::vars::{self, SecretRoute, VarInput, VarTarget};
use olai_stack_runtime::SecretValue;
use olai_stack_state::{SecretRef, VarSet, VarValue};
use serde::Serialize;

use super::output::emit;
use super::state::Ctx;
use super::target::{Rev, Target, revision};
use crate::error::{Error, Result};

/// The `trestle var` subcommand group.
#[derive(Subcommand)]
pub enum VarCommand {
    /// Set variables: `KEY=VALUE`, or `KEY` with `--secret` (the value is read from stdin or
    /// asked for).
    Set(SetArgs),
    /// Remove variables (and their keychain entries).
    Unset(UnsetArgs),
    /// List variables.
    List(ListArgs),
}

#[derive(Args, Clone)]
pub struct SetArgs {
    /// `<ws>` or `<ws>/<env>`.
    pub target: Target,

    /// `KEY=VALUE` (or `KEY` with `--secret`).
    #[clap(required = true)]
    pub vars: Vec<String>,

    /// Store the value in the OS keychain, read from stdin (never from the command line).
    #[clap(long)]
    pub secret: bool,

    /// Set it on the draft, so the next revision carries it, rather than on the environment.
    #[clap(long)]
    pub draft: bool,

    /// Set it on this machine only (`<ws>/<env>`): it overrides what the environment shares,
    /// and a team never sees it. A `--secret` on a team's state (`--state`) goes here unless
    /// `--shared`.
    #[clap(long, conflicts_with_all = ["draft", "shared"])]
    pub local: bool,

    /// On a team's state, put a `--secret` in the shared vars anyway: every colleague then
    /// needs a keychain entry under the same key.
    #[clap(long)]
    pub shared: bool,
}

#[derive(Args, Clone)]
pub struct UnsetArgs {
    /// `<ws>` or `<ws>/<env>`.
    pub target: Target,

    /// The variable names.
    #[clap(required = true)]
    pub keys: Vec<String>,

    /// Remove it from the draft rather than from the environment.
    #[clap(long)]
    pub draft: bool,

    /// Remove it from this machine's own vars for the environment.
    #[clap(long, conflicts_with = "draft")]
    pub local: bool,
}

#[derive(Args, Clone)]
pub struct ListArgs {
    /// `<ws>`, `<ws>/<env>` (with the draft's), `<ws>/<env>@<n>` or `<ws>/<env>@draft`.
    pub target: Target,

    /// Print as JSON.
    #[clap(long)]
    pub json: bool,
}

pub fn run(cmd: VarCommand) -> Result<()> {
    let ctx = Ctx::open()?;
    match cmd {
        VarCommand::Set(args) => run_set(&ctx, args),
        VarCommand::Unset(args) => run_unset(&ctx, args),
        VarCommand::List(args) => run_list(&ctx, args),
    }
}

/// The var set `target` (with `--draft` or `--local`) names, by id: the host builds its
/// secrets' keychain keys from the ids, so a renamed workspace or environment never shares
/// keys with a new one that takes its old name.
pub(super) fn target_of(ctx: &Ctx, target: &Target, draft: bool, local: bool) -> Result<VarTarget> {
    target.no_rev()?;
    match &target.env {
        None if draft => Err(Error::other("--draft needs an environment (<ws>/<env>)")),
        None if local => Err(Error::other("--local needs an environment (<ws>/<env>)")),
        None => Ok(VarTarget::Workspace {
            workspace: target.workspace(&ctx.store)?.id.0,
        }),
        Some(_) => {
            let environment = target.environment(&ctx.store)?.1.id.0;
            Ok(if local {
                VarTarget::Local { environment }
            } else if draft {
                VarTarget::Draft { environment }
            } else {
                VarTarget::Environment { environment }
            })
        }
    }
}

pub(super) fn check_key(key: &str) -> Result<()> {
    Ok(vars::check_key(key)?)
}

/// Where a secret for `var_target` goes, as the host routes it on a team's state
/// ([`VarTarget::for_secret`]: this machine's own vars for an environment's), unless `shared`
/// (`--shared`) puts it in the shared vars anyway. A secret a team's workspace or draft would
/// carry is refused: no colleague could resolve it.
fn route_secret(
    ctx: &Ctx,
    target: &Target,
    draft: bool,
    var_target: VarTarget,
    shared: bool,
) -> Result<VarTarget> {
    if shared {
        return Ok(var_target);
    }
    var_target.for_secret(ctx.is_shared()).map_err(|_| {
        Error::other(format!(
            "a secret on {} would be shared with the team, whose keychains don't hold it",
            describe(target, draft)
        ))
        .with_hint(
            "set it on an environment (`<ws>/<env>`, kept on this machine), or pass `--shared` \
             if every colleague sets the same keychain key",
        )
    })
}

/// Where `var set <target> --secret` (with `--local` / `--shared`) puts a secret: what
/// `secret rotate` and `trestle key` store into.
pub(super) fn secret_target(
    ctx: &Ctx,
    target: &Target,
    local: bool,
    shared: bool,
) -> Result<VarTarget> {
    let var_target = target_of(ctx, target, false, local)?;
    route_secret(ctx, target, false, var_target, shared)
}

fn run_set(ctx: &Ctx, args: SetArgs) -> Result<()> {
    let mut var_target = target_of(ctx, &args.target, args.draft, args.local)?;
    // Where a secret goes (or that it can't go there) is said before any value is read.
    if args.secret {
        var_target = route_secret(ctx, &args.target, args.draft, var_target, args.shared)?;
    }
    let mut changes = Vec::new();
    for var in &args.vars {
        if args.secret {
            if var.contains('=') {
                return Err(Error::other(
                    "a secret's value is read from stdin, not given on the command line",
                )
                .with_hint(format!(
                    "`printf %s \"$VALUE\" | trestle var set {} --secret {}`",
                    args.target,
                    var.split('=').next().unwrap_or_default()
                )));
            }
            check_key(var)?;
            super::key::refuse_keyring_var(var, "trestle var set")?;
            let value = read_secret(var)?;
            changes.push((var.clone(), VarInput::Secret(value.expose().to_owned())));
        } else {
            let (key, value) = var.split_once('=').ok_or_else(|| {
                Error::other(format!("expected KEY=VALUE, got `{var}`"))
                    .with_hint("pass `--secret KEY` to read a secret from stdin")
            })?;
            check_key(key)?;
            super::key::refuse_keyring_var(key, "trestle var set")?;
            changes.push((key.to_owned(), VarInput::Literal(value.to_owned())));
        }
    }
    let wrote = ctx
        .host()
        .set_vars(var_target, changes, SecretRoute::AsGiven)?;
    println!(
        "set {} on {}{}",
        args.vars.len(),
        describe(&args.target, args.draft),
        if matches!(wrote, VarTarget::Local { .. }) {
            " (this machine only)"
        } else {
            ""
        }
    );
    Ok(())
}

fn run_unset(ctx: &Ctx, args: UnsetArgs) -> Result<()> {
    for key in &args.keys {
        super::key::refuse_keyring_var(key, "trestle var unset")?;
    }
    let var_target = target_of(ctx, &args.target, args.draft, args.local)?;
    let missing = ctx.host().unset_vars(&var_target, &args.keys)?;
    for key in &missing {
        eprintln!("warning: `{key}` was not set");
    }
    println!(
        "unset {} on {}",
        args.keys.len() - missing.len(),
        describe(&args.target, args.draft)
    );
    Ok(())
}

pub(super) fn describe(target: &Target, draft: bool) -> String {
    if draft {
        format!("{target} (draft)")
    } else {
        target.to_string()
    }
}

/// A secret's value: stdin when it isn't a terminal, else a prompt.
pub(super) fn read_secret(key: &str) -> Result<SecretValue> {
    let value = if std::io::stdin().is_terminal() {
        cliclack::password(format!("Value of {key}"))
            .mask('•')
            .interact()
            .map_err(Error::prompt)?
    } else {
        let mut value = String::new();
        std::io::stdin().read_to_string(&mut value)?;
        // `echo` adds a newline the value doesn't mean to have.
        value.trim_end_matches(['\r', '\n']).to_owned()
    };
    if value.is_empty() {
        return Err(Error::other(format!("no value given for `{key}`")));
    }
    Ok(SecretValue::new(value))
}

/// A variable as `var list` and `ws show` print it. A secret shows where it lives, never its
/// value.
#[derive(Serialize)]
pub(super) struct VarRow {
    pub name: String,
    /// `workspace`, `environment`, `local` (this machine's own), `draft` or `revision`.
    pub scope: &'static str,
    /// The literal value; `None` for a secret.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// Where a secret lives.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secret: Option<SecretRef>,
}

impl fmt::Display for VarRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (&self.value, &self.secret) {
            (Some(v), _) => write!(f, "{}={v}", self.name),
            (None, Some(s)) => write!(f, "{}=<secret {}:{}>", self.name, s.provider, s.key),
            (None, None) => write!(f, "{}", self.name),
        }
    }
}

/// `vars` as rows of `scope`.
pub(super) fn var_rows(vars: &VarSet, scope: &'static str) -> Vec<VarRow> {
    vars.0
        .iter()
        .map(|(name, v)| {
            let (value, secret) = match v {
                VarValue::Literal(l) => (Some(l.clone()), None),
                VarValue::Secret(r) => (None, Some(r.clone())),
            };
            VarRow {
                name: name.clone(),
                scope,
                value,
                secret,
            }
        })
        .collect()
}

fn run_list(ctx: &Ctx, args: ListArgs) -> Result<()> {
    let rows = match &args.target.env {
        None => var_rows(&args.target.workspace(&ctx.store)?.vars, "workspace"),
        Some(_) => {
            let (_, env) = args.target.environment(&ctx.store)?;
            match args.target.rev {
                None => {
                    let mut rows = var_rows(&env.vars, "environment");
                    rows.extend(var_rows(&ctx.store.local_vars(&env.id)?, "local"));
                    rows.extend(var_rows(&env.draft.vars, "draft"));
                    rows
                }
                Some(Rev::Draft) => var_rows(&env.draft.vars, "draft"),
                rev => var_rows(revision(&ctx.store, &env, rev)?.vars(), "revision"),
            }
        }
    };
    emit(args.json, "vars", &rows, |rows| {
        if rows.is_empty() {
            println!("no vars on {}", args.target);
        }
        for r in rows {
            println!("{:<12} {r}", r.scope);
        }
    })
}
