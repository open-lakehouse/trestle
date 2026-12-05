//! `trestle doctor`: the toolchain this machine would run environments with.
//!
//! The report is `olai-stack-host`'s [`toolchain::doctor`], the same one a desktop app shows:
//! Docker, Compose and the daemon (required), and the Neon CLI, the Databricks CLI and its
//! bundles, `kubectl`, `helm` and `kind` (optional). It needs no state store, so it still
//! runs when the store is broken. `--json` prints the report as a `doctor` document.

use std::io::{self, Write};

use clap::Args;
use olai_stack_host::toolchain::{
    self, Daemon, DaemonFlavour, DoctorReport, HostSystem, Support, Tool,
};

use super::output;
use crate::error::{Error, Result};

#[derive(Args, Debug)]
pub struct DoctorArgs {
    /// Print the report as JSON.
    #[arg(long)]
    pub json: bool,
}

pub fn run(args: DoctorArgs) -> Result<()> {
    let report = toolchain::doctor(&HostSystem);
    output::emit(args.json, "doctor", &report, |report| {
        let _ = render(report, &mut io::stdout().lock());
    })?;
    if report.ready() {
        Ok(())
    } else {
        Err(Error::other("Docker isn't ready to run environments")
            .with_hint("install Docker and its Compose plugin, and start the daemon"))
    }
}

/// The human report: one line per tool, then the `PATH` the probes ran with.
fn render(report: &DoctorReport, out: &mut impl Write) -> io::Result<()> {
    writeln!(out, "Required")?;
    tool(out, "docker", &report.docker)?;
    tool(out, "compose", &report.compose)?;
    daemon(out, &report.daemon)?;
    writeln!(out)?;
    writeln!(out, "Optional")?;
    tool(out, "neon", &report.neon)?;
    tool(out, "databricks", &report.databricks)?;
    support(out, "  bundles", &report.databricks_bundles)?;
    for problem in &report.databricks_problems {
        writeln!(
            out,
            "  ! {:<12} instance {} (profile {}): {}",
            "token", problem.instance, problem.profile, problem.message
        )?;
    }
    tool(out, "kubectl", &report.kubectl)?;
    tool(out, "helm", &report.helm)?;
    tool(out, "kind", &report.kind)?;
    writeln!(out)?;
    writeln!(out, "PATH")?;
    for entry in &report.path {
        writeln!(out, "  {entry}")?;
    }
    writeln!(out)?;
    let summary = if report.ready() {
        "Ready to run environments."
    } else {
        "Not ready: Docker, Compose and a running daemon are required."
    };
    writeln!(out, "{summary}")
}

fn tool(out: &mut impl Write, name: &str, tool: &Tool) -> io::Result<()> {
    match tool {
        Tool::Found { path, version } => writeln!(out, "  ✓ {name:<12} {version:<10} {path}"),
        Tool::Missing => writeln!(out, "  ✗ {name:<12} not found"),
        Tool::Broken { path, message } => writeln!(out, "  ! {name:<12} {path}: {message}"),
    }
}

fn daemon(out: &mut impl Write, daemon: &Daemon) -> io::Result<()> {
    match daemon {
        Daemon::Up {
            version,
            flavour,
            context,
            os,
        } => {
            let context = context
                .as_deref()
                .map(|c| format!(", context {c}"))
                .unwrap_or_default();
            writeln!(
                out,
                "  ✓ {:<12} {version:<10} {} ({os}{context})",
                "daemon",
                flavour_name(*flavour)
            )
        }
        Daemon::Down { message } => writeln!(out, "  ✗ {:<12} not reachable: {message}", "daemon"),
        Daemon::Unknown => writeln!(out, "  ✗ {:<12} unknown (no docker CLI)", "daemon"),
    }
}

fn support(out: &mut impl Write, name: &str, support: &Support) -> io::Result<()> {
    match support {
        Support::Supported => writeln!(out, "  ✓ {name:<12} supported"),
        Support::Unknown => Ok(()),
        Support::Unsupported { message } => writeln!(out, "  ! {name:<12} {message}"),
    }
}

fn flavour_name(flavour: DaemonFlavour) -> &'static str {
    match flavour {
        DaemonFlavour::DockerDesktop => "Docker Desktop",
        DaemonFlavour::OrbStack => "OrbStack",
        DaemonFlavour::Colima => "Colima",
        DaemonFlavour::RancherDesktop => "Rancher Desktop",
        DaemonFlavour::Podman => "Podman",
        DaemonFlavour::Engine => "Docker Engine",
    }
}

#[cfg(test)]
mod tests {
    use olai_stack_host::databricks::ProfileProblem;

    use super::*;

    fn found(name: &str, version: &str) -> Tool {
        Tool::Found {
            path: format!("/opt/homebrew/bin/{name}"),
            version: version.into(),
        }
    }

    fn report() -> DoctorReport {
        DoctorReport {
            docker: found("docker", "29.5.2"),
            compose: found("docker", "5.6.1"),
            daemon: Daemon::Up {
                version: "29.5.2".into(),
                flavour: DaemonFlavour::Colima,
                context: Some("colima".into()),
                os: "Ubuntu 24.04.3 LTS".into(),
            },
            neon: Tool::Missing,
            databricks: found("databricks", "1.28.0"),
            databricks_bundles: Support::Supported,
            databricks_problems: vec![ProfileProblem {
                instance: "i1".into(),
                profile: "work".into(),
                message: "run `databricks auth login -p work`".into(),
            }],
            kubectl: found("kubectl", "1.37.3"),
            helm: Tool::Broken {
                path: "/opt/homebrew/bin/helm".into(),
                message: "no answer within 10s".into(),
            },
            kind: Tool::Missing,
            path: vec!["/opt/homebrew/bin".into(), "/usr/bin".into()],
        }
    }

    fn rendered(report: &DoctorReport) -> String {
        let mut out = Vec::new();
        render(report, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn the_report_lists_every_tool_and_the_path() {
        let text = rendered(&report());
        for line in [
            "  ✓ docker       29.5.2     /opt/homebrew/bin/docker",
            "  ✓ daemon       29.5.2     Colima (Ubuntu 24.04.3 LTS, context colima)",
            "  ✗ neon         not found",
            "  ✓   bundles    supported",
            "  ! token        instance i1 (profile work): run `databricks auth login -p work`",
            "  ✓ kubectl      1.37.3     /opt/homebrew/bin/kubectl",
            "  ! helm         /opt/homebrew/bin/helm: no answer within 10s",
            "  ✗ kind         not found",
            "  /opt/homebrew/bin",
            "Ready to run environments.",
        ] {
            assert!(text.contains(line), "missing {line:?} in:\n{text}");
        }
    }

    #[test]
    fn a_down_daemon_is_not_ready() {
        let mut report = report();
        report.daemon = Daemon::Down {
            message: "Cannot connect to the Docker daemon".into(),
        };
        report.databricks_bundles = Support::Unsupported {
            message: "`databricks bundle` isn't there".into(),
        };
        let text = rendered(&report);
        assert!(
            text.contains("  ✗ daemon       not reachable: Cannot connect"),
            "{text}"
        );
        assert!(
            text.contains("  !   bundles    `databricks bundle` isn't there"),
            "{text}"
        );
        assert!(text.contains("Not ready"), "{text}");
    }
}
