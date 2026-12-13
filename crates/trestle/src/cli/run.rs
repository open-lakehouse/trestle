//! `trestle up` / `down` / `ps` / `logs` / `health` / `services`: run the store's revisions as
//! instances.
//!
//! `up <ws>/<env>[@<rev>]` starts an instance of the revision (the head by default), creating
//! it the first time: its own compose project (`<ws>_<env>_r<n>`), slot and host label, so
//! two revisions of one environment run side by side. The rendered tree lives under
//! `$TRESTLE_HOME/instances/` and holds no credential; they reach Compose as process
//! environment.
//!
//! The commands run on olai-stack-host's runner (`Ctx::host`), as a desktop app does, so either
//! stops what the other started. A start mints the secrets the revision declares as minted and
//! gives each key it seals under a keyring, then prints what it did.
//!
//! `services <ws>/<env>[@<rev>]` lists what `ps` doesn't: each of the instance's services by
//! the key a front end's service directory lists it under, where it runs (`local` on the
//! instance, `remote` on its Neon branch) and its root from the host or from a container on
//! the instance's network, with its UI where it has one. No credential: a remote service's
//! token is the front end's, and the CLI never holds one.

use std::collections::BTreeMap;

use clap::{Args, ValueEnum};
use futures::StreamExt;
use olai_stack_host::Error as HostError;
use olai_stack_host::neon::{BranchChoice, NeonTarget, binding_of};
use olai_stack_host::run::{ContainerState, DownOptions, StartEvent, StartOptions};
use olai_stack_host::services::Placement;
use olai_stack_runtime::{Health, LogOptions};
use olai_stack_state::{Desired, Instance};
use olai_stack_topology::Vantage;
use serde::Serialize;

use super::output::emit;
use super::state::{Ctx, project_of};
use super::target::{Rev, Target, revision};
use crate::error::{Error, Result};

#[derive(Args, Clone)]
pub struct UpArgs {
    /// `<ws>/<env>[@<rev>]` (the head revision by default).
    pub target: Target,

    /// Bind the instance to this branch of the workspace's Neon project (`new`: a branch
    /// created for it), which supplies the Postgres, object storage and functions the revision
    /// runs on Neon. A bound instance stays bound.
    #[clap(long, value_name = "BRANCH")]
    pub neon_branch: Option<String>,

    /// Run the instance on this kube context (a revision on the Kubernetes target; kind's
    /// are `kind-<cluster>`). A bound instance stays bound.
    #[clap(long, value_name = "CONTEXT")]
    pub kube_context: Option<String>,

    /// The namespace (and Helm release) on the kube context; the instance's own by default
    /// (its project, `<ws>-<env>-r<n>`).
    #[clap(long, value_name = "NAMESPACE", requires = "kube_context")]
    pub namespace: Option<String>,

    /// How long a branch `--neon-branch new` creates lives, e.g. `12h`, `7d` (in whole hours,
    /// rounded up).
    #[clap(long, default_value = super::neon::DEFAULT_TTL, value_parser = super::neon::parse_ttl, requires = "neon_branch")]
    pub ttl: std::time::Duration,

    /// Also print each phase as it begins and each container as Compose creates, starts and
    /// checks it. (`TRESTLE_LOG=olai_stack_host=debug,olai_stack_runtime=debug` traces the
    /// host and the runtime.)
    #[clap(long, short)]
    pub verbose: bool,
}

#[derive(Args, Clone)]
pub struct DownArgs {
    /// `<ws>` (all its instances), `<ws>/<env>` (the environment's) or `<ws>/<env>@<rev>`.
    pub target: Target,

    /// Also remove the named volumes (`docker compose down --volumes`).
    #[clap(long)]
    pub volumes: bool,

    /// Also delete the instances, releasing their slots.
    #[clap(long)]
    pub rm: bool,
}

#[derive(Args, Clone)]
pub struct PsArgs {
    /// Only this workspace, environment or revision.
    pub target: Option<Target>,

    /// Print as JSON.
    #[clap(long)]
    pub json: bool,
}

#[derive(Args, Clone)]
pub struct LogsArgs {
    /// `<ws>/<env>[@<rev>]`.
    pub target: Target,

    /// Keep printing new lines.
    #[clap(long, short)]
    pub follow: bool,

    /// Only the last this many lines per container.
    #[clap(long)]
    pub tail: Option<u32>,

    /// Only these services.
    #[clap(long = "service", short = 's')]
    pub services: Vec<String>,
}

#[derive(Args, Clone)]
pub struct HealthArgs {
    /// `<ws>/<env>[@<rev>]`.
    pub target: Target,

    /// Print as JSON.
    #[clap(long)]
    pub json: bool,
}

#[derive(Args, Clone)]
pub struct ServicesArgs {
    /// `<ws>/<env>[@<rev>]`.
    pub target: Target,

    /// Where the roots are reached from: this machine, or a container on the instance's
    /// network.
    #[clap(long, value_enum, default_value_t = Reach::Host)]
    pub from: Reach,

    /// Print as JSON.
    #[clap(long)]
    pub json: bool,
}

/// Where `services` gives the roots from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Reach {
    /// This machine.
    Host,
    /// A container on the instance's network.
    Container,
}

/// The instances `target` names: a workspace's, an environment's, or one revision's.
pub(super) fn instances_of(ctx: &Ctx, target: &Target) -> Result<Vec<Instance>> {
    let ws = target.workspace(&ctx.store)?;
    let envs = match &target.env {
        None => ctx.store.environments(&ws.id)?,
        Some(_) => vec![target.environment(&ctx.store)?.1],
    };
    let mut out = Vec::new();
    for env in envs {
        let mut instances = ctx.store.instances_of(&env.id)?;
        match target.rev {
            None => {}
            Some(Rev::Draft) => return Err(Error::other("the draft doesn't run; commit it")),
            rev => {
                let number = revision(&ctx.store, &env, rev)?.number();
                instances.retain(|i| i.revision == number);
            }
        }
        // By revision, so what `down` prints doesn't follow the ids' order.
        instances.sort_by(|a, b| (a.revision, &a.id.0).cmp(&(b.revision, &b.id.0)));
        out.extend(instances);
    }
    Ok(out)
}

/// The one instance `target` names (the revision's, the head's without `@`): the one wanted
/// running, else the oldest.
fn instance_for(ctx: &Ctx, target: &Target) -> Result<Instance> {
    let (_, env) = target.environment(&ctx.store)?;
    let number = revision(&ctx.store, &env, target.rev.or(Some(Rev::Head)))?.number();
    let mut instances: Vec<Instance> = ctx
        .store
        .instances_of(&env.id)?
        .into_iter()
        .filter(|i| i.revision == number)
        .collect();
    instances.sort_by_key(|i| i.desired != Desired::Running);
    instances.into_iter().next().ok_or_else(|| {
        Error::other(format!("no instance of {target} (r{number})"))
            .with_hint(format!("`trestle up {target}`"))
    })
}

/// The line `trestle up` prints (on stderr) for `event`, if any: a phase when it finishes,
/// with how long it took, and one that can wait on something outside trestle (the keychain
/// asking to allow access, Compose's health wait, [`StartPhase::may_wait`]) when it begins
/// too. With `verbose`, every phase as it begins and every container as Compose brings it
/// up.
fn progress_line(event: &StartEvent, verbose: bool) -> Option<String> {
    match event {
        StartEvent::Began { phase } if verbose || phase.may_wait() => {
            Some(match phase.wait_note() {
                Some(note) => format!("  {} ({note}) …", phase.describe()),
                None => format!("  {} …", phase.describe()),
            })
        }
        StartEvent::Began { .. } => None,
        StartEvent::Finished { phase, elapsed_ms } => {
            Some(format!("  {} ({})", phase.describe(), elapsed(*elapsed_ms)))
        }
        StartEvent::Container { service, state } if verbose => {
            let state = match state {
                ContainerState::Created => "created".to_owned(),
                ContainerState::Started => "started".to_owned(),
                ContainerState::Healthy => "healthy".to_owned(),
                ContainerState::Unhealthy => "unhealthy".to_owned(),
                ContainerState::Exited { code: Some(code) } => format!("exited ({code})"),
                ContainerState::Exited { code: None } => "exited".to_owned(),
            };
            Some(format!("    {service}: {state}"))
        }
        StartEvent::Container { .. } => None,
    }
}

/// `ms` as a person reads it: `18 ms`, `4.2 s`, `2m 31s`.
fn elapsed(ms: u64) -> String {
    match ms {
        0..1_000 => format!("{ms} ms"),
        1_000..60_000 => format!("{:.1} s", ms as f64 / 1_000.0),
        _ => format!("{}m {:02}s", ms / 60_000, ms % 60_000 / 1_000),
    }
}

pub fn run_up(args: UpArgs) -> Result<()> {
    let ctx = Ctx::open()?;
    let (ws, env) = args.target.environment(&ctx.store)?;
    let rev = revision(&ctx.store, &env, args.target.rev)?;
    if args.target.rev.is_none() && super::env_store::draft_differs(&env, &rev)? {
        eprintln!(
            "note: the draft of {}/{} has uncommitted changes; running r{} (`trestle env commit` \
             to run them)",
            ws.name,
            env.name,
            rev.number()
        );
    }
    let existing = ctx
        .store
        .instances_of(&env.id)?
        .into_iter()
        .filter(|i| i.revision == rev.number())
        .min_by_key(|i| i.desired != Desired::Running);
    let req = super::neon::requirements(&rev)?;
    // The start binds the instance first; it stays bound for later starts.
    let bind = match &args.neon_branch {
        Some(branch) => Some(NeonTarget {
            project: None,
            branch: match branch.as_str() {
                "new" => BranchChoice::New {
                    ttl_hours: Some(super::neon::ttl_hours(args.ttl)),
                },
                branch => BranchChoice::Existing {
                    branch: branch.to_owned(),
                },
            },
        }),
        None if !req.is_empty() && existing.as_ref().and_then(binding_of).is_none() => {
            return Err(Error::other(format!(
                "{}/{} r{} runs on Neon ({}), but the instance is bound to no branch",
                ws.name,
                env.name,
                rev.number(),
                describe(&req)
            ))
            .with_hint("`--neon-branch <branch>`, or `--neon-branch new`"));
        }
        None => None,
    };
    let kube = args
        .kube_context
        .clone()
        .map(|context| olai_stack_host::kube::KubeBinding {
            context,
            namespace: args.namespace.clone(),
        });
    let opts = StartOptions {
        revision: Some(rev.number()),
        bind,
        kube,
        ..Default::default()
    };
    let verbose = args.verbose;
    let report = move |event: StartEvent| {
        if let Some(line) = progress_line(&event, verbose) {
            eprintln!("{line}");
        }
    };
    let started = ctx
        .block_on(async {
            Ok(ctx
                .host()
                .start_with_progress(&env.id.0, opts, &report)
                .await?)
        })
        .map_err(|e: Error| match &e {
            Error::Host(HostError::MissingSecrets { names })
                if super::key::is_keyring_var(&names[0]) =>
            {
                let hint = format!(
                    "{} holds a keyring, which only `trestle key` writes: `trestle key rotate \
                     {}/{} <module>/<key>` for a new one, `trestle key import …` from an \
                     existing key",
                    names[0], ws.name, env.name
                );
                e.with_hint(hint)
            }
            Error::Host(HostError::MissingSecrets { names }) => {
                let hint = format!(
                    "export {0} before `trestle up`, or keep it in the keychain: \
                     `printf %s \"$VALUE\" | trestle var set {1}/{2} --secret {0}` (a key \
                     passphrase can be any random value: `openssl rand -base64 32`)",
                    names[0], ws.name, env.name
                );
                e.with_hint(hint)
            }
            Error::Host(HostError::NeedsKubeContext { .. }) => e.with_hint(
                "`--kube-context <context>` (`kubectl config get-contexts`; a kind cluster's is \
                 `kind-<cluster>`)",
            ),
            Error::Host(HostError::Toolchain { .. }) => e.with_hint("`trestle doctor`"),
            _ => e,
        })?;
    let mut keyrings = false;
    for note in &started.notes {
        println!("{note}");
        keyrings |= note.starts_with("imported `") || note.starts_with("made a keyring");
    }
    if keyrings {
        println!("{}", super::key::BACKUP_WARNING);
    }
    let status = started.status;
    println!(
        "{}/{} r{} is up as {} (slot {})",
        ws.name,
        env.name,
        rev.number(),
        status.project,
        status.slot.unwrap_or_default()
    );
    if let (Some(url), Some(binding)) = (
        &status.gateway_url,
        &kube_binding_of(&ctx, &env, rev.number())?,
    ) {
        // Nothing binds a host port on a cluster: the gateway is reached through a forward.
        let port = url
            .rsplit_once(':')
            .and_then(|(_, p)| p.trim_end_matches('/').parse::<u16>().ok())
            .unwrap_or(9080);
        println!(
            "  gateway: {url} once forwarded: `kubectl --context {} -n {} port-forward svc/envoy {port}:{}`",
            binding.context,
            binding.namespace_for(&status.project),
            rev.manifest().context.gateway_internal_port,
        );
    } else if let Some(url) = status.gateway_url {
        println!("  gateway: {url}");
    }
    Ok(())
}

/// The kube binding of the instance running revision `revision` of `env`, if it has one.
fn kube_binding_of(
    ctx: &Ctx,
    env: &olai_stack_state::Environment,
    revision: u32,
) -> Result<Option<olai_stack_host::kube::KubeBinding>> {
    Ok(ctx
        .store
        .instances_of(&env.id)?
        .iter()
        .filter(|i| i.revision == revision)
        .find_map(olai_stack_host::kube::binding_of))
}

/// What a plan needs of a Neon branch, in a few words.
fn describe(req: &olai_stack_topology::NeonRequirements) -> String {
    let mut parts = Vec::new();
    if !req.functions.is_empty() {
        let slugs: Vec<&str> = req.functions.iter().map(|f| f.slug.as_str()).collect();
        parts.push(format!("functions {}", slugs.join(", ")));
    }
    if !req.databases.is_empty() {
        parts.push(format!("databases {}", req.databases.join(", ")));
    }
    if !req.buckets.is_empty() {
        parts.push(format!("buckets {}", req.buckets.join(", ")));
    }
    if req.ai_gateway {
        parts.push("its AI Gateway".to_owned());
    }
    if parts.is_empty() {
        parts.push(req.vars.join(", "));
    }
    parts.join("; ")
}

pub fn run_down(args: DownArgs) -> Result<()> {
    let ctx = Ctx::open()?;
    let instances = instances_of(&ctx, &args.target)?;
    if instances.is_empty() {
        println!("no instances of {}", args.target);
        return Ok(());
    }
    let ids: Vec<String> = instances.into_iter().map(|i| i.id.0).collect();
    let opts = DownOptions {
        volumes: args.volumes,
        remove: args.rm,
    };
    let report = ctx.block_on(async { Ok(ctx.host().down(&ids, opts).await?) })?;
    for project in &report.stopped {
        println!("stopped {project}");
    }
    for project in &report.removed {
        println!("removed {project}");
    }
    for network in &report.networks {
        println!("removed network {network}");
    }
    Ok(())
}

/// An instance in `ps`.
#[derive(Serialize)]
struct PsRow {
    workspace: String,
    environment: String,
    revision: u32,
    instance: String,
    project: String,
    slot: Option<u16>,
    /// `running` or `stopped`.
    desired: String,
    /// Containers per state, as Docker reports them (empty when it doesn't know the project).
    containers: BTreeMap<String, u32>,
    /// The Neon branch it is bound to, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    neon_branch: Option<String>,
    /// The kube context it runs on, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    kube_context: Option<String>,
}

pub fn run_ps(args: PsArgs) -> Result<()> {
    let ctx = Ctx::open()?;
    let instances = match &args.target {
        Some(t) => instances_of(&ctx, t)?,
        None => ctx.store.instances()?,
    };
    let ids: Vec<String> = instances.into_iter().map(|i| i.id.0).collect();
    let rows: Vec<PsRow> = ctx
        .block_on(async { Ok(ctx.host().instance_summaries(&ids).await?) })?
        .into_iter()
        .map(|r| PsRow {
            workspace: r.workspace,
            environment: r.environment,
            revision: r.revision,
            instance: r.instance,
            project: r.project,
            slot: r.slot,
            desired: r.desired,
            containers: r.containers,
            neon_branch: r.neon_branch,
            kube_context: r.kube_context,
        })
        .collect();
    emit(args.json, "instances", &rows, |rows| {
        if rows.is_empty() {
            println!("no instances; `trestle up <ws>/<env>`");
            return;
        }
        println!(
            "{:<28} {:>4} {:<8} CONTAINERS",
            "INSTANCE", "SLOT", "WANTED"
        );
        for r in rows {
            let containers = if r.containers.is_empty() {
                "-".to_owned()
            } else {
                r.containers
                    .iter()
                    .map(|(s, n)| format!("{s}({n})"))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let desired = r.desired.as_str();
            let neon = r
                .neon_branch
                .as_ref()
                .map_or(String::new(), |b| format!("  neon:{b}"));
            let kube = r
                .kube_context
                .as_ref()
                .map_or(String::new(), |c| format!("  kube:{c}"));
            println!(
                "{:<28} {:>4} {desired:<8} {containers}{neon}{kube}",
                format!("{}/{}@{}", r.workspace, r.environment, r.revision),
                r.slot.map_or("-".to_owned(), |s| s.to_string()),
            );
        }
    })
}

pub fn run_logs(args: LogsArgs) -> Result<()> {
    let ctx = Ctx::open()?;
    let instance = instance_for(&ctx, &args.target)?;
    let opts = LogOptions {
        follow: args.follow,
        tail: args.tail,
        services: args.services,
    };
    ctx.block_on(async {
        let mut lines = ctx.host().logs(&instance.id.0, opts).await?;
        while let Some(line) = lines.next().await {
            let line = line.map_err(Error::other)?;
            match (line.container.is_empty(), &line.timestamp) {
                (true, _) => println!("{}", line.text),
                (false, Some(ts)) => println!("{} | {ts} {}", line.container, line.text),
                (false, None) => println!("{} | {}", line.container, line.text),
            }
        }
        Ok(())
    })
}

/// A service in `health`.
#[derive(Serialize)]
struct HealthDoc {
    instance: String,
    project: String,
    services: BTreeMap<String, Health>,
}

pub fn run_health(args: HealthArgs) -> Result<()> {
    let ctx = Ctx::open()?;
    let instance = instance_for(&ctx, &args.target)?;
    let project = project_of(&ctx.store, &instance)?;
    let services = ctx.block_on(async { Ok(ctx.host().health(&instance.id.0).await?) })?;
    let doc = HealthDoc {
        instance: instance.id.0,
        project,
        services,
    };
    emit(args.json, "health", &doc, |d| {
        if d.services.is_empty() {
            println!("{} is not running", d.project);
        }
        for (service, health) in &d.services {
            let h = match health {
                Health::None => "no healthcheck",
                Health::Starting => "starting",
                Health::Healthy => "healthy",
                Health::Unhealthy => "unhealthy",
            };
            println!("{service:<24} {h}");
        }
    })
}

/// An instance's services, in `services`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ServicesDoc {
    instance: String,
    project: String,
    from: Reach,
    services: Vec<ServiceDoc>,
}

/// One service of an instance.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ServiceDoc {
    key: String,
    placement: Placement,
    url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    ui: Option<String>,
}

pub fn run_services(args: ServicesArgs) -> Result<()> {
    let ctx = Ctx::open()?;
    let instance = instance_for(&ctx, &args.target)?;
    let project = project_of(&ctx.store, &instance)?;
    let from = match args.from {
        Reach::Host => Vantage::Host,
        Reach::Container => Vantage::Container,
    };
    let host = ctx.host();
    let dir = ctx.block_on(async { Ok(host.directory(&instance.id.0, &from).await?) })?;
    // The UIs are on the instance's own host name, which only this machine resolves.
    let uis: BTreeMap<String, String> = match args.from {
        Reach::Host => host
            .service_uis(&instance.id.0)?
            .into_iter()
            .map(|ui| (ui.key, ui.url))
            .collect(),
        Reach::Container => BTreeMap::new(),
    };
    let services = dir
        .roots()
        .into_iter()
        .map(|(info, url)| ServiceDoc {
            ui: uis.get(&info.key).cloned(),
            key: info.key,
            placement: info.placement,
            url,
        })
        .collect();
    let doc = ServicesDoc {
        instance: instance.id.0,
        project,
        from: args.from,
        services,
    };
    emit(args.json, "services", &doc, |d| {
        if d.services.is_empty() {
            println!(
                "{} has no services to reach (start it with `trestle up {}`)",
                d.project, args.target
            );
            return;
        }
        let width = d.services.iter().map(|s| s.key.len()).max().unwrap_or(0);
        println!("{:<width$}  PLACEMENT  URL", "KEY");
        for s in &d.services {
            let placement = match s.placement {
                Placement::Local => "local",
                Placement::Remote => "remote",
            };
            println!("{:<width$}  {placement:<9}  {}", s.key, s.url);
            if let Some(ui) = &s.ui {
                println!("{:<width$}  {:<9}  ui: {ui}", "", "");
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use olai_stack_host::run::StartPhase;

    use super::*;

    #[test]
    fn a_phase_prints_when_it_finishes_and_compose_when_it_begins_too() {
        let began = |phase| StartEvent::Began { phase };
        let finished = |phase, elapsed_ms| StartEvent::Finished { phase, elapsed_ms };
        assert_eq!(progress_line(&began(StartPhase::Render), false), None);
        assert_eq!(
            progress_line(&began(StartPhase::Resolve), false).as_deref(),
            Some("  resolving secrets and planning (the keychain may ask to allow access) …")
        );
        assert_eq!(
            progress_line(&finished(StartPhase::Resolve, 13), false).as_deref(),
            Some("  resolving secrets and planning (13 ms)")
        );
        assert_eq!(
            progress_line(&finished(StartPhase::Secrets, 18), false).as_deref(),
            Some("  minting secrets and keyrings (18 ms)")
        );
        assert_eq!(
            progress_line(&began(StartPhase::Compose), false).as_deref(),
            Some("  starting containers and waiting for health …")
        );
        assert_eq!(
            progress_line(&finished(StartPhase::Compose, 151_000), false).as_deref(),
            Some("  starting containers and waiting for health (2m 31s)")
        );
        let healthy = StartEvent::Container {
            service: "mlflow".into(),
            state: ContainerState::Healthy,
        };
        assert_eq!(progress_line(&healthy, false), None);
    }

    #[test]
    fn verbose_prints_every_phase_and_container() {
        assert_eq!(
            progress_line(
                &StartEvent::Began {
                    phase: StartPhase::Render
                },
                true
            )
            .as_deref(),
            Some("  rendering …")
        );
        let exited = StartEvent::Container {
            service: "gateway-init".into(),
            state: ContainerState::Exited { code: Some(0) },
        };
        assert_eq!(
            progress_line(&exited, true).as_deref(),
            Some("    gateway-init: exited (0)")
        );
    }

    #[test]
    fn durations_read_as_a_person_reads_them() {
        assert_eq!(elapsed(0), "0 ms");
        assert_eq!(elapsed(999), "999 ms");
        assert_eq!(elapsed(4_200), "4.2 s");
        assert_eq!(elapsed(60_000), "1m 00s");
        assert_eq!(elapsed(166_000), "2m 46s");
    }
}
