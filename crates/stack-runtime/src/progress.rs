//! What a start reports while it runs ([`Instances::start_with`](crate::Instances::start_with)):
//! each step as it begins and ends, and the containers' events while Compose brings them up.

use std::time::{Duration, Instant};

use crate::events::EngineEvent;

/// A step of a start, in the order a start takes them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StartStep {
    /// Read the instance's var sets and ask its overlay sources (a token endpoint, a Neon
    /// branch's credentials) for theirs.
    Sources,
    /// Resolve every variable (secrets from their providers: the keychain, the process
    /// environment) and plan the revision.
    Resolve,
    /// Render the instance's tree from the plan.
    Render,
    /// Check that no other process holds the plan's host ports (`docker compose ls`, then a
    /// bind per port).
    Ports,
    /// Register the instance with the host's secret endpoint (host-source instances only).
    HostEndpoint,
    /// `docker compose up --wait`: create and start the containers, and wait for them to be
    /// healthy.
    Compose,
}

impl StartStep {
    /// The step in a few words, as a progress line names it.
    pub fn describe(self) -> &'static str {
        match self {
            StartStep::Sources => "reading variables and sources",
            StartStep::Resolve => "resolving secrets and planning",
            StartStep::Render => "rendering",
            StartStep::Ports => "checking host ports",
            StartStep::HostEndpoint => "registering with the host endpoint",
            StartStep::Compose => "starting containers and waiting for health",
        }
    }
}

/// What a start reports.
#[derive(Clone, Debug, PartialEq)]
pub enum StartProgress {
    /// `step` began.
    Began(StartStep),
    /// `step` ended, successfully, after `elapsed`.
    Finished { step: StartStep, elapsed: Duration },
    /// A container of the instance changed while Compose brought it up.
    Container(EngineEvent),
}

/// Where a start's progress goes.
pub type StartReport<'a> = &'a (dyn Fn(StartProgress) + Send + Sync);

/// A report that drops everything.
pub fn no_report(_: StartProgress) {}

/// Run `f` as `step`, reporting its beginning, and its end when it succeeds.
pub(crate) async fn timed<T, E>(
    report: StartReport<'_>,
    step: StartStep,
    f: impl Future<Output = Result<T, E>>,
) -> Result<T, E> {
    report(StartProgress::Began(step));
    let began = Instant::now();
    let out = f.await?;
    report(StartProgress::Finished {
        step,
        elapsed: began.elapsed(),
    });
    Ok(out)
}
