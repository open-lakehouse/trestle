//! What [`Host::start_with_progress`](crate::Host::start_with_progress) reports while a start
//! runs: each phase as it begins and ends, and the containers as Compose brings them up, so a
//! front end can say what a start is waiting for (a line per phase in `trestle up`, a step
//! list in an app).

use std::future::Future;
use std::time::Instant;

use olai_stack_runtime::{EventAction, Health, StartProgress, StartStep};
use serde::Serialize;

/// A phase of a start, in the order a start takes them. One that doesn't apply to a start (a
/// Neon branch to bind, a kube context, a host endpoint) isn't reported.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub enum StartPhase {
    /// Mint the secrets the revision needs and make or import its keyrings.
    Secrets,
    /// Find or create the instance, and plan what it needs of Neon.
    Instance,
    /// Bind the instance to its Neon branch, or top up the branch's credentials.
    NeonBranch,
    /// Bind the instance to its kube context.
    Kube,
    /// Stop the workspace's other instances (`one_at_a_time`).
    StopOthers,
    /// Bind the instance to its Databricks profile's token endpoint.
    Profile,
    /// Read the var sets and ask the overlay sources for theirs.
    Sources,
    /// Resolve every variable (secrets from the keychain, the process environment) and plan.
    Resolve,
    /// Render the instance's tree.
    Render,
    /// Check that the plan's host ports are free.
    Ports,
    /// Register the instance with the host's secret endpoint.
    HostEndpoint,
    /// `docker compose up --wait`: create and start the containers, and wait for health.
    Compose,
}

impl StartPhase {
    /// The phase in a few words, as a progress line names it.
    pub fn describe(self) -> &'static str {
        match self {
            StartPhase::Secrets => "minting secrets and keyrings",
            StartPhase::Instance => "preparing the instance",
            StartPhase::NeonBranch => "binding the Neon branch",
            StartPhase::Kube => "binding the kube context",
            StartPhase::StopOthers => "stopping the workspace's other instances",
            StartPhase::Profile => "binding the Databricks profile",
            StartPhase::Sources => "reading variables and sources",
            StartPhase::Resolve => "resolving secrets and planning",
            StartPhase::Render => "rendering",
            StartPhase::Ports => "checking host ports",
            StartPhase::HostEndpoint => "registering with the host endpoint",
            StartPhase::Compose => "starting containers and waiting for health",
        }
    }
}

impl StartPhase {
    /// Whether the phase can wait on something outside the host, so a front end should say
    /// so while it runs, not only once it is done: the OS keychain asking the user to allow
    /// a program it hasn't seen read or write a secret (a new or updated `trestle` binary,
    /// a secret another app made), Compose waiting for the containers' health.
    pub fn may_wait(self) -> bool {
        matches!(
            self,
            StartPhase::Secrets | StartPhase::Resolve | StartPhase::Compose
        )
    }

    /// What the phase may wait on, for a front end to say as it begins, when that isn't
    /// plain from its [`describe`](Self::describe).
    pub fn wait_note(self) -> Option<&'static str> {
        match self {
            StartPhase::Secrets | StartPhase::Resolve => {
                Some("the keychain may ask to allow access")
            }
            _ => None,
        }
    }
}

impl From<StartStep> for StartPhase {
    fn from(step: StartStep) -> Self {
        match step {
            StartStep::Sources => StartPhase::Sources,
            StartStep::Resolve => StartPhase::Resolve,
            StartStep::Render => StartPhase::Render,
            StartStep::Ports => StartPhase::Ports,
            StartStep::HostEndpoint => StartPhase::HostEndpoint,
            StartStep::Compose => StartPhase::Compose,
        }
    }
}

/// What became of a container while Compose brought it up.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ContainerState {
    Created,
    Started,
    Healthy,
    Unhealthy,
    /// Its process exited, with this code when Docker reported one.
    Exited {
        code: Option<i32>,
    },
}

/// What a start reports.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum StartEvent {
    /// `phase` began.
    Began { phase: StartPhase },
    /// `phase` ended, successfully, after `elapsed_ms`. A failed phase ends with the start's
    /// error instead.
    Finished {
        phase: StartPhase,
        #[cfg_attr(feature = "specta", specta(type = u32))]
        elapsed_ms: u64,
    },
    /// A container of the instance (its compose `service`) changed while Compose ran.
    Container {
        service: String,
        state: ContainerState,
    },
}

/// Where a start's events go.
pub type StartReport<'a> = &'a (dyn Fn(StartEvent) + Send + Sync);

/// A report that drops everything.
pub fn no_report(_: StartEvent) {}

/// The event a runtime step's progress is, if any (container events Compose makes that say
/// nothing of a start, a stop or a removal, are left out).
pub(crate) fn from_runtime(progress: StartProgress) -> Option<StartEvent> {
    Some(match progress {
        StartProgress::Began(step) => StartEvent::Began { phase: step.into() },
        StartProgress::Finished { step, elapsed } => StartEvent::Finished {
            phase: step.into(),
            elapsed_ms: millis(elapsed),
        },
        StartProgress::Container(event) => StartEvent::Container {
            state: match event.action {
                EventAction::Create => ContainerState::Created,
                EventAction::Start => ContainerState::Started,
                EventAction::Health(Health::Healthy) => ContainerState::Healthy,
                EventAction::Health(Health::Unhealthy) => ContainerState::Unhealthy,
                EventAction::Die { exit_code } => ContainerState::Exited { code: exit_code },
                _ => return None,
            },
            service: event.service,
        },
    })
}

fn millis(d: std::time::Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// Run `f` as `phase`, reporting its beginning, and its end when it succeeds, to `report` and
/// as a `debug` trace.
pub(crate) async fn timed<T, E>(
    report: StartReport<'_>,
    phase: StartPhase,
    f: impl Future<Output = Result<T, E>>,
) -> Result<T, E> {
    report(StartEvent::Began { phase });
    let began = Instant::now();
    let out = f.await?;
    let elapsed_ms = millis(began.elapsed());
    tracing::debug!(?phase, elapsed_ms, "start phase done");
    report(StartEvent::Finished { phase, elapsed_ms });
    Ok(out)
}
