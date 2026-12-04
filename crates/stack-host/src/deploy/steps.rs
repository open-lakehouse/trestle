//! Running a release's [steps](olai_stack_topology::distribution::Step): a program from the
//! release's own CLI tarball, with the env the step declares, which the deploy engine supplies
//! per branch. This is how a release's migrations and grants reach a deploy without the
//! engine knowing them.

use std::path::Path;

use anyhow::ensure;
use async_trait::async_trait;
use olai_stack_runtime::SecretValue;
use olai_stack_topology::distribution::Step;

/// Runs a step.
#[async_trait]
pub trait StepRunner: Send + Sync {
    /// Run `step`'s `program` (its `argv[0]`, found in the release's CLI tarball) with the rest
    /// of its `argv`, and `env` set on top of this process's environment.
    async fn run(
        &self,
        program: &Path,
        step: &Step,
        env: &[(String, SecretValue)],
    ) -> anyhow::Result<()>;
}

/// [`StepRunner`] by running the program, its output passed through.
#[derive(Clone, Copy, Debug, Default)]
pub struct ExecRunner;

#[async_trait]
impl StepRunner for ExecRunner {
    async fn run(
        &self,
        program: &Path,
        step: &Step,
        env: &[(String, SecretValue)],
    ) -> anyhow::Result<()> {
        let status = tokio::process::Command::new(program)
            .args(step.argv.iter().skip(1))
            .envs(env.iter().map(|(k, v)| (k, v.expose())))
            .status()
            .await
            .map_err(|e| anyhow::anyhow!("running {}: {e}", program.display()))?;
        ensure!(
            status.success(),
            "the step `{}` of {} failed ({status})",
            step.argv.join(" "),
            step.function
        );
        Ok(())
    }
}
