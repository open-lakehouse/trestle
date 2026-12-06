//! [`KubeEngine`]: running instances bound to a kube context with `helm` and `kubectl`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use olai_stack_runtime::{
    DownOptions, EngineStream, Health, LogLine, LogOptions, ProjectStatus, ServiceStatus, State,
    UpOptions,
};
use olai_stack_topology::render::kubernetes::{CHART_DIR, LAUNCH_SECRET};
use tokio::io::AsyncWriteExt;

use super::KubeBinding;
use crate::toolchain::System;

/// How long `helm upgrade --wait` waits without a timeout of the start's own.
const DEFAULT_WAIT: Duration = Duration::from_secs(600);

/// The tools the engine runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KubeTool {
    Kubectl,
    Helm,
}

impl KubeTool {
    /// The program's name.
    pub fn program(self) -> &'static str {
        match self {
            KubeTool::Kubectl => "kubectl",
            KubeTool::Helm => "helm",
        }
    }
}

/// What a finished `kubectl` or `helm` printed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KubeOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Runs `kubectl` and `helm`: [`SystemKubeCli`] on this machine, a fake in tests.
#[async_trait]
pub trait KubeCli: Send + Sync {
    /// Run `tool args…`, writing `stdin` to its standard input when given (a manifest that
    /// holds credentials goes there, never on the command line).
    async fn run(
        &self,
        tool: KubeTool,
        args: &[String],
        stdin: Option<String>,
    ) -> std::io::Result<KubeOutput>;
}

/// `kubectl` and `helm` on this machine, found the way the doctor finds them. They read the
/// kubeconfig as the CLIs do (`KUBECONFIG`, else `~/.kube/config`).
pub struct SystemKubeCli {
    system: Arc<dyn System + Send + Sync>,
}

impl SystemKubeCli {
    /// The tools `system` finds.
    pub fn new(system: Arc<dyn System + Send + Sync>) -> Self {
        SystemKubeCli { system }
    }
}

#[async_trait]
impl KubeCli for SystemKubeCli {
    async fn run(
        &self,
        tool: KubeTool,
        args: &[String],
        stdin: Option<String>,
    ) -> std::io::Result<KubeOutput> {
        let program = self.system.which(tool.program()).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("`{}` is not on the PATH", tool.program()),
            )
        })?;
        let mut child = tokio::process::Command::new(program)
            .args(args)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
            pipe.write_all(text.as_bytes()).await?;
            drop(pipe);
        }
        let out = child.wait_with_output().await?;
        Ok(KubeOutput {
            success: out.status.success(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}

/// An instance bound to a kube context, as the engine runs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KubeTarget {
    /// Its compose project (`<ws>_<env>_r<n>`), which the runner names it by.
    pub project: String,
    /// The directory it is rendered in.
    pub dir: PathBuf,
    /// Where it runs.
    pub binding: KubeBinding,
}

impl KubeTarget {
    /// Its namespace, which is also its Helm release's name.
    pub fn namespace(&self) -> String {
        self.binding.namespace_for(&self.project)
    }

    fn context_args(&self, tool: KubeTool) -> Vec<String> {
        let flag = match tool {
            KubeTool::Kubectl => "--context",
            KubeTool::Helm => "--kube-context",
        };
        vec![
            flag.to_owned(),
            self.binding.context.clone(),
            "--namespace".to_owned(),
            self.namespace(),
        ]
    }
}

/// Lists the instances bound to a kube context, from the store, each time it is asked.
pub type KubeTargets = Arc<dyn Fn() -> Vec<KubeTarget> + Send + Sync>;

/// Runs instances bound to a kube context (see the [module docs](super)).
#[derive(Clone)]
pub struct KubeEngine {
    cli: Arc<dyn KubeCli>,
    targets: KubeTargets,
}

fn io_error(command: String, message: impl Into<String>) -> olai_stack_runtime::Error {
    olai_stack_runtime::Error::Io {
        command,
        source: std::io::Error::other(message.into()),
    }
}

impl KubeEngine {
    /// An engine running `cli`, for the instances `targets` lists.
    pub fn new(cli: Arc<dyn KubeCli>, targets: KubeTargets) -> Self {
        KubeEngine { cli, targets }
    }

    /// The bound instance rendered in `dir`, if there is one.
    pub fn target_for_dir(&self, dir: &Path) -> Option<KubeTarget> {
        (self.targets)().into_iter().find(|t| t.dir == dir)
    }

    /// The bound instance named `project`, if there is one.
    pub fn target_for_project(&self, project: &str) -> Option<KubeTarget> {
        (self.targets)().into_iter().find(|t| t.project == project)
    }

    /// Run `tool` against `target`'s context and namespace, failing unless it succeeds.
    async fn run(
        &self,
        target: &KubeTarget,
        tool: KubeTool,
        args: &[&str],
        stdin: Option<String>,
    ) -> olai_stack_runtime::Result<String> {
        let mut argv = target.context_args(tool);
        argv.extend(args.iter().map(|a| (*a).to_owned()));
        let command = format!("{} {}", tool.program(), args.join(" "));
        let out = self.cli.run(tool, &argv, stdin).await.map_err(|source| {
            olai_stack_runtime::Error::Io {
                command: command.clone(),
                source,
            }
        })?;
        if out.success {
            Ok(out.stdout)
        } else {
            Err(io_error(command, out.stderr.trim().to_owned()))
        }
    }

    /// Create the release's namespace and launch Secret, then install or upgrade its chart.
    pub async fn up(
        &self,
        target: &KubeTarget,
        opts: &UpOptions,
    ) -> olai_stack_runtime::Result<()> {
        let namespace = target.namespace();
        let manifest = serde_json::json!({
            "apiVersion": "v1",
            "kind": "List",
            "items": [
                {
                    "apiVersion": "v1",
                    "kind": "Namespace",
                    "metadata": {
                        "name": namespace,
                        "labels": { "app.kubernetes.io/managed-by": "trestle" },
                        "annotations": { "trestle.dev/project": target.project },
                    },
                },
                {
                    "apiVersion": "v1",
                    "kind": "Secret",
                    "type": "Opaque",
                    "metadata": { "name": LAUNCH_SECRET, "namespace": namespace },
                    "stringData": opts.env,
                },
            ],
        });
        // Server-side apply keeps no `last-applied-configuration` annotation, which would hold
        // the Secret's values in the clear.
        self.run(
            target,
            KubeTool::Kubectl,
            &[
                "apply",
                "--server-side",
                "--force-conflicts",
                "--field-manager",
                "trestle",
                "-f",
                "-",
            ],
            Some(manifest.to_string()),
        )
        .await?;
        let chart = target.dir.join(CHART_DIR);
        let chart = chart.to_string_lossy().into_owned();
        // Fetch the upstream charts (no cluster involved, so no context).
        let command = format!("helm dependency build {chart}");
        let out = self
            .cli
            .run(
                KubeTool::Helm,
                &["dependency".into(), "build".into(), chart.clone()],
                None,
            )
            .await
            .map_err(|source| olai_stack_runtime::Error::Io {
                command: command.clone(),
                source,
            })?;
        if !out.success {
            return Err(io_error(command, out.stderr.trim().to_owned()));
        }
        let timeout = format!(
            "{}s",
            opts.wait_timeout.unwrap_or(DEFAULT_WAIT).as_secs().max(1)
        );
        let mut args = vec!["upgrade", "--install", &namespace, &chart];
        if opts.wait {
            args.extend(["--wait", "--wait-for-jobs", "--timeout", &timeout]);
        }
        self.run(target, KubeTool::Helm, &args, None).await?;
        Ok(())
    }

    /// Uninstall the release; with `volumes`, delete its namespace too (its claims with it).
    pub async fn down(
        &self,
        target: &KubeTarget,
        opts: &DownOptions,
    ) -> olai_stack_runtime::Result<()> {
        let namespace = target.namespace();
        self.run(
            target,
            KubeTool::Helm,
            &["uninstall", &namespace, "--ignore-not-found", "--wait"],
            None,
        )
        .await?;
        if opts.volumes {
            self.run(
                target,
                KubeTool::Kubectl,
                &[
                    "delete",
                    "namespace",
                    &namespace,
                    "--ignore-not-found",
                    "--wait=true",
                ],
                None,
            )
            .await?;
        }
        Ok(())
    }

    /// The release's pods, one row each, named by their component.
    pub async fn ps(&self, target: &KubeTarget) -> olai_stack_runtime::Result<Vec<ServiceStatus>> {
        let json = self
            .run(
                target,
                KubeTool::Kubectl,
                &["get", "pods", "-o", "json"],
                None,
            )
            .await?;
        parse_pods(&json).map_err(|source| olai_stack_runtime::Error::Parse {
            command: "kubectl get pods -o json".into(),
            source,
        })
    }

    /// Every bound instance, as a project. One whose cluster doesn't answer is left out.
    pub async fn ls(&self) -> Vec<ProjectStatus> {
        let mut projects = Vec::new();
        for target in (self.targets)() {
            let pods = match self.ps(&target).await {
                Ok(pods) => pods,
                Err(e) => {
                    tracing::warn!(project = %target.project, error = %e, "kube context unreachable");
                    continue;
                }
            };
            if pods.is_empty() {
                continue;
            }
            let mut states: BTreeMap<String, u32> = BTreeMap::new();
            for pod in &pods {
                *states.entry(state_word(&pod.state).to_owned()).or_default() += 1;
            }
            let status = states
                .iter()
                .map(|(s, n)| format!("{s}({n})"))
                .collect::<Vec<_>>()
                .join(", ");
            projects.push(ProjectStatus {
                name: target.project.clone(),
                status,
                states,
                config_files: target.dir.join(CHART_DIR).to_string_lossy().into_owned(),
            });
        }
        projects
    }

    /// The release's log lines (`kubectl logs`), each named by its pod. Following isn't
    /// supported yet.
    pub async fn logs(
        &self,
        target: &KubeTarget,
        opts: &LogOptions,
    ) -> olai_stack_runtime::Result<EngineStream<LogLine>> {
        if opts.follow {
            return Err(io_error(
                "kubectl logs --follow".into(),
                "following a Kubernetes instance's logs isn't supported yet",
            ));
        }
        let selector = if opts.services.is_empty() {
            format!("app.kubernetes.io/instance={}", target.namespace())
        } else {
            format!(
                "app.kubernetes.io/instance={},app.kubernetes.io/component in ({})",
                target.namespace(),
                opts.services.join(",")
            )
        };
        let tail = opts.tail.map_or("-1".to_owned(), |n| n.to_string());
        let text = self
            .run(
                target,
                KubeTool::Kubectl,
                &[
                    "logs",
                    "-l",
                    &selector,
                    "--all-containers",
                    "--prefix",
                    "--timestamps",
                    "--max-log-requests",
                    "50",
                    "--tail",
                    &tail,
                ],
                None,
            )
            .await?;
        let lines: Vec<olai_stack_runtime::Result<LogLine>> =
            text.lines().map(|l| Ok(parse_log_line(l))).collect();
        Ok(Box::pin(futures::stream::iter(lines)))
    }
}

/// `[pod/db-0/db] 2026-12-06T19:00:00.000000000Z text` → the pod, the timestamp, the text.
fn parse_log_line(line: &str) -> LogLine {
    let (container, rest) = match line.strip_prefix('[').and_then(|l| l.split_once("] ")) {
        Some((prefix, rest)) => {
            let pod = prefix
                .strip_prefix("pod/")
                .and_then(|p| p.split('/').next())
                .unwrap_or(prefix);
            (pod.to_owned(), rest)
        }
        None => (String::new(), line),
    };
    let (timestamp, text) = match rest.split_once(' ') {
        Some((ts, text)) if ts.ends_with('Z') && ts.contains('T') => (Some(ts.to_owned()), text),
        _ => (None, rest),
    };
    LogLine {
        container,
        timestamp,
        text: text.to_owned(),
    }
}

fn state_word(state: &State) -> &str {
    match state {
        State::Created => "created",
        State::Running => "running",
        State::Paused => "paused",
        State::Restarting => "restarting",
        State::Removing => "removing",
        State::Exited => "exited",
        State::Dead => "dead",
        State::Other(s) => s,
    }
}

/// `kubectl get pods -o json` → one row per pod.
pub(crate) fn parse_pods(json: &str) -> Result<Vec<ServiceStatus>, serde_json::Error> {
    let list: serde_json::Value = serde_json::from_str(json)?;
    let empty = Vec::new();
    let items = list["items"].as_array().unwrap_or(&empty);
    let mut rows: Vec<ServiceStatus> = items.iter().map(pod_row).collect();
    rows.sort_by(|a, b| (&a.service, &a.container).cmp(&(&b.service, &b.container)));
    Ok(rows)
}

fn pod_row(pod: &serde_json::Value) -> ServiceStatus {
    let meta = &pod["metadata"];
    let name = meta["name"].as_str().unwrap_or_default().to_owned();
    let service = meta["labels"]["app.kubernetes.io/component"]
        .as_str()
        .unwrap_or(&name)
        .to_owned();
    let phase = pod["status"]["phase"].as_str().unwrap_or("Unknown");
    let ready = pod["status"]["conditions"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|c| c["type"] == "Ready" && c["status"] == "True");
    let statuses = pod["status"]["containerStatuses"].as_array();
    let restarting = statuses.into_iter().flatten().any(|c| {
        c["state"]["waiting"]["reason"]
            .as_str()
            .is_some_and(|r| r == "CrashLoopBackOff")
    });
    let exit_code = statuses
        .into_iter()
        .flatten()
        .find_map(|c| c["state"]["terminated"]["exitCode"].as_i64())
        .unwrap_or(0) as i32;
    let terminating = !meta["deletionTimestamp"].is_null();
    let (state, health) = match phase {
        _ if terminating => (State::Removing, Health::None),
        "Running" if restarting => (State::Restarting, Health::Unhealthy),
        "Running" if ready => (State::Running, Health::Healthy),
        "Running" => (State::Running, Health::Starting),
        "Pending" => (State::Created, Health::Starting),
        "Succeeded" => (State::Exited, Health::None),
        "Failed" => (State::Exited, Health::None),
        other => (State::Other(other.to_lowercase()), Health::None),
    };
    let reason = statuses
        .into_iter()
        .flatten()
        .find_map(|c| c["state"]["waiting"]["reason"].as_str())
        .or_else(|| {
            pod["status"]["initContainerStatuses"]
                .as_array()
                .into_iter()
                .flatten()
                .find_map(|c| c["state"]["waiting"]["reason"].as_str())
        });
    let status = match (phase, ready, reason) {
        (_, _, Some(reason)) => format!("{phase} ({reason})"),
        ("Running", true, None) => "Running (ready)".to_owned(),
        _ => phase.to_owned(),
    };
    ServiceStatus {
        service,
        container: name,
        state,
        health,
        exit_code,
        status,
        published: Vec::new(),
    }
}
