//! The toolchain doctor: which `docker`, Compose, daemon, Neon CLI and Databricks CLI a host
//! would use, and the tools of the other sites (`kubectl`, `helm`, `kind`, the Databricks
//! CLI's bundles).
//!
//! An app launched from the Finder (or the Dock) inherits launchd's `PATH`
//! (`/usr/bin:/bin:/usr/sbin:/sbin`), which holds none of Homebrew, OrbStack, Docker Desktop
//! or npm's global bin. [`login_shell_path`] reads the user's shell `PATH` once at startup and
//! [`merge_path`] puts it ahead of the inherited one, so `docker` resolves the same way it does
//! in a terminal. A CLI run from a terminal already has that `PATH`.
//!
//! Every tool is looked up the same way, by [`locate_program`]: the `PATH`, then the
//! well-known install directories of [`fallback_dirs`] (Homebrew's and the like), so a tool
//! installed there is found even from a minimal `PATH`. A dangling symlink is reported as
//! such ([`Location::BrokenLink`], [`Tool::BrokenLink`]) rather than as missing, and
//! [`install_hint`] (from [`INSTALL_HINTS`]) says how to get each tool the doctor checks.
//!
//! Every probe runs through [`System`], so the report logic is tested against canned
//! `docker` output (`tests` below) rather than whatever is installed on the machine.

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// How long one probe may take. `docker info` against a wedged daemon can hang.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// What the CLI prints when it can't reach a daemon (the same wordings
/// `olai-stack-runtime`'s `DockerCli` matches).
const UNREACHABLE: &[&str] = &[
    "Cannot connect to the Docker daemon",
    "failed to connect to the docker API",
    "error during connect",
    "Is the docker daemon running",
];

/// Bracket the `PATH` a login shell prints, so profile noise (banners, `echo`s) around it
/// doesn't end up in it.
const PATH_MARK: &str = "__OLAI_STACK_HOST_PATH__";

/// The output of a finished command.
#[derive(Clone, Debug, Default)]
pub struct CommandOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// The directories every program is looked for in after the `PATH`, in order.
pub const FALLBACK_DIRS: &[&str] = &["/opt/homebrew/bin", "/usr/local/bin"];

/// The directories under the user's home every program is looked for in after
/// [`FALLBACK_DIRS`], in order (npm's global bin, the Docker Desktop and OrbStack CLIs).
pub const HOME_FALLBACK_DIRS: &[&str] = &[".npm-global/bin", ".docker/bin", ".orbstack/bin"];

/// [`FALLBACK_DIRS`], then [`HOME_FALLBACK_DIRS`] under `home` (when there is one).
pub fn fallback_dirs(home: Option<&Path>) -> Vec<PathBuf> {
    let fixed = FALLBACK_DIRS.iter().map(PathBuf::from);
    let under_home = home
        .into_iter()
        .flat_map(|home| HOME_FALLBACK_DIRS.iter().map(move |dir| home.join(dir)));
    fixed.chain(under_home).collect()
}

/// Where [`locate_program`] found a program.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Location {
    /// A file at this path.
    Found(PathBuf),
    /// Only a symlink at `path` whose `target` doesn't exist (an uninstalled app's CLI,
    /// say).
    BrokenLink { path: PathBuf, target: PathBuf },
    /// Nowhere.
    Missing,
}

impl Location {
    /// The program's path, when it was found.
    pub fn found(&self) -> Option<&Path> {
        match self {
            Location::Found(path) => Some(path),
            Location::BrokenLink { .. } | Location::Missing => None,
        }
    }
}

/// `name` in the first directory of `path`, then of `fallback`, that holds it as a file
/// (following symlinks). When none does, the first dangling symlink named `name` among them,
/// or [`Location::Missing`].
pub fn locate_program(name: &str, path: Option<&OsStr>, fallback: &[PathBuf]) -> Location {
    let on_path = path.map(|p| std::env::split_paths(p).collect::<Vec<_>>());
    let mut broken = None;
    for dir in on_path.iter().flatten().chain(fallback) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Location::Found(candidate);
        }
        if broken.is_none()
            && let Ok(meta) = std::fs::symlink_metadata(&candidate)
            && meta.file_type().is_symlink()
            && !candidate.exists()
        {
            let target = std::fs::read_link(&candidate).unwrap_or_default();
            broken = Some(Location::BrokenLink {
                path: candidate,
                target,
            });
        }
    }
    broken.unwrap_or(Location::Missing)
}

/// How to get a tool the doctor checks, by the name it reports it under.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallHint {
    /// The tool, as [`doctor`] names it: `docker`, `compose`, `daemon`, `neon`,
    /// `databricks`, `kubectl`, `helm` or `kind`.
    pub tool: &'static str,
    /// The command that installs it (for `daemon`, that starts one).
    pub hint: &'static str,
}

/// The hint for every tool the doctor checks, in the order it reports them.
pub const INSTALL_HINTS: &[InstallHint] = &[
    InstallHint {
        tool: "docker",
        hint: "brew install colima docker",
    },
    InstallHint {
        tool: "compose",
        hint: "brew install docker-compose",
    },
    InstallHint {
        tool: "daemon",
        hint: "colima start",
    },
    InstallHint {
        tool: "neon",
        hint: "brew install neonctl",
    },
    InstallHint {
        tool: "databricks",
        hint: "brew install databricks/tap/databricks",
    },
    InstallHint {
        tool: "kubectl",
        hint: "brew install kubectl",
    },
    InstallHint {
        tool: "helm",
        hint: "brew install helm",
    },
    InstallHint {
        tool: "kind",
        hint: "brew install kind",
    },
];

/// The [`INSTALL_HINTS`] entry for `tool`, if it has one.
pub fn install_hint(tool: &str) -> Option<&'static str> {
    INSTALL_HINTS
        .iter()
        .find(|entry| entry.tool == tool)
        .map(|entry| entry.hint)
}

/// The host the doctor probes: program lookup and process execution.
pub trait System {
    /// `name` where [`System::locate`] finds it, when that is a file.
    fn which(&self, name: &str) -> Option<PathBuf>;
    /// Where `name` is. The default is [`System::which`]'s answer (so never a
    /// [`Location::BrokenLink`]); [`HostSystem`] looks with [`locate_program`].
    fn locate(&self, name: &str) -> Location {
        self.which(name).map_or(Location::Missing, Location::Found)
    }
    /// The Neon CLI, wherever `olai-stack-runtime` would find it.
    fn locate_neon(&self) -> Option<PathBuf>;
    /// Run `program args…` with no stdin, up to [`PROBE_TIMEOUT`].
    fn run(&self, program: &Path, args: &[&str]) -> io::Result<CommandOutput>;
}

/// The real machine.
#[derive(Clone, Copy, Debug, Default)]
pub struct HostSystem;

impl System for HostSystem {
    fn which(&self, name: &str) -> Option<PathBuf> {
        self.locate(name).found().map(Path::to_owned)
    }

    fn locate(&self, name: &str) -> Location {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        locate_program(
            name,
            std::env::var_os("PATH").as_deref(),
            &fallback_dirs(home.as_deref()),
        )
    }

    fn locate_neon(&self) -> Option<PathBuf> {
        olai_stack_runtime::neon::locate_neon(None)
    }

    fn run(&self, program: &Path, args: &[&str]) -> io::Result<CommandOutput> {
        run_with_timeout(Command::new(program).args(args), PROBE_TIMEOUT)
    }
}

/// `name` in the first directory of `path` that holds it as a file.
pub fn find_on_path(name: &str, path: Option<&OsStr>) -> Option<PathBuf> {
    std::env::split_paths(path?)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// Run `command` with stdin closed and output captured; kill it after `timeout`.
pub fn run_with_timeout(command: &mut Command, timeout: Duration) -> io::Result<CommandOutput> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // Drain the pipes on their own threads, so a chatty child can't block on a full pipe
    // while we wait for it.
    let stdout = child.stdout.take().map(drain);
    let stderr = child.stderr.take().map(drain);
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("no answer within {}s", timeout.as_secs()),
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let join = |h: Option<std::thread::JoinHandle<String>>| {
        h.and_then(|h| h.join().ok()).unwrap_or_default()
    };
    Ok(CommandOutput {
        success: status.success(),
        stdout: join(stdout),
        stderr: join(stderr),
    })
}

fn drain(mut pipe: impl io::Read + Send + 'static) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    })
}

/// The `PATH` of the user's interactive login shell (`$SHELL -ilc`), or `None` if there is no
/// `$SHELL` or it doesn't answer within [`PROBE_TIMEOUT`]. Interactive as well as login,
/// because zsh users commonly set `PATH` in `.zshrc`.
pub fn login_shell_path() -> Option<String> {
    let shell = std::env::var_os("SHELL")?;
    let script = format!("printf '{PATH_MARK}%s{PATH_MARK}' \"$PATH\"");
    let out = run_with_timeout(Command::new(shell).args(["-ilc", &script]), PROBE_TIMEOUT).ok()?;
    extract_marked_path(&out.stdout)
}

fn extract_marked_path(stdout: &str) -> Option<String> {
    let start = stdout.find(PATH_MARK)? + PATH_MARK.len();
    let len = stdout[start..].find(PATH_MARK)?;
    let path = &stdout[start..start + len];
    (!path.is_empty()).then(|| path.to_owned())
}

/// `preferred`'s entries, then those of `current` it doesn't already have.
pub fn merge_path(preferred: &str, current: &str) -> String {
    let mut seen = Vec::new();
    for entry in preferred.split(':').chain(current.split(':')) {
        if !entry.is_empty() && !seen.contains(&entry) {
            seen.push(entry);
        }
    }
    seen.join(":")
}

/// A CLI a host needs, and whether it was found.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Tool {
    /// Neither on the `PATH` nor in the [`fallback_dirs`].
    Missing,
    /// Found and it answered `--version`.
    Found { path: String, version: String },
    /// Found, but asking for its version failed.
    Broken { path: String, message: String },
    /// Only a symlink at `path` whose `target` doesn't exist.
    BrokenLink { path: String, target: String },
}

/// Which product runs the Docker daemon.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub enum DaemonFlavour {
    DockerDesktop,
    OrbStack,
    Colima,
    RancherDesktop,
    Podman,
    /// A plain Docker Engine (Linux), or something not recognized.
    Engine,
}

/// Whether the daemon answers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Daemon {
    /// No `docker` CLI to ask.
    Unknown,
    /// The CLI can't reach it.
    Down { message: String },
    /// It answers.
    Up {
        version: String,
        flavour: DaemonFlavour,
        /// The `docker context` in use.
        context: Option<String>,
        /// The daemon's `OperatingSystem` (e.g. `Docker Desktop`, `OrbStack`, `Ubuntu 24.04`).
        os: String,
    },
}

/// Whether a tool supports a feature the host needs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Support {
    /// No tool to ask.
    Unknown,
    /// It supports it.
    Supported,
    /// It doesn't, and why (e.g. the legacy Python `databricks-cli`, which has no bundles).
    Unsupported { message: String },
}

/// Everything the doctor reports.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "camelCase")]
pub struct DoctorReport {
    pub docker: Tool,
    pub compose: Tool,
    pub daemon: Daemon,
    pub neon: Tool,
    /// The Databricks CLI, for environments that take their models from one of its
    /// profiles (optional).
    pub databricks: Tool,
    /// Whether that CLI deploys asset bundles (`databricks bundle`), which a Databricks
    /// site's deploy needs.
    pub databricks_bundles: Support,
    /// Running instances whose profile can't mint tokens (the token endpoint);
    /// [`Host::doctor`](crate::Host::doctor) fills it in.
    pub databricks_problems: Vec<crate::databricks::ProfileProblem>,
    /// `kubectl`, for Kubernetes sites (optional).
    pub kubectl: Tool,
    /// `helm`, which installs a Kubernetes site's charts (optional).
    pub helm: Tool,
    /// `kind`, which runs a local Kubernetes cluster (optional).
    pub kind: Tool,
    /// The `PATH` the probes ran with, one entry per item.
    pub path: Vec<String>,
}

impl DoctorReport {
    /// What keeps an environment from running on a kube context (a kind cluster's, with
    /// `kind`); see [`KubernetesTools::problems`](crate::kube::KubernetesTools::problems).
    pub fn kubernetes_problems(&self, kind: bool) -> Vec<String> {
        crate::kube::KubernetesTools {
            kubectl: self.kubectl.clone(),
            helm: self.helm.clone(),
            kind: self.kind.clone(),
        }
        .problems(kind)
    }

    /// The directory holding `program` (a [`Tool`]'s `path`) when it isn't on the
    /// [`path`](Self::path) the probes ran with, i.e. it was found in a fallback directory.
    pub fn dir_off_path<'a>(&self, program: &'a str) -> Option<&'a str> {
        let dir = Path::new(program).parent()?.to_str()?;
        let on_path = self
            .path
            .iter()
            .any(|entry| Path::new(entry) == Path::new(dir));
        (!on_path && !dir.is_empty()).then_some(dir)
    }

    /// Whether everything a local environment needs is there (the Neon, Databricks and
    /// Kubernetes tools are optional).
    pub fn ready(&self) -> bool {
        matches!(self.docker, Tool::Found { .. })
            && matches!(self.compose, Tool::Found { .. })
            && matches!(self.daemon, Daemon::Up { .. })
    }
}

/// The Kubernetes tools (`kubectl`, `helm`, `kind`), as [`doctor`] reports them: what a start
/// on a kube context is gated on ([`KubernetesTools::problems`](crate::kube::KubernetesTools::problems)).
pub fn kubernetes_tools(system: &dyn System) -> crate::kube::KubernetesTools {
    let kubectl_path = system.locate("kubectl");
    let kubectl = probe_version(
        system,
        &kubectl_path,
        &["version", "--client", "-o", "json"],
        kubectl_version,
    );
    let helm_path = system.locate("helm");
    let helm = probe_version(system, &helm_path, &["version", "--short"], |out| {
        // `v4.3.2+g8346aaa` → `4.3.2`.
        let first = out.lines().next()?.trim();
        Some(first.split('+').next()?.trim_start_matches('v').to_owned())
    });
    let kind_path = system.locate("kind");
    let kind = probe_version(system, &kind_path, &["version"], |out| {
        // `kind v0.33.0 go1.27.0 darwin/arm64` → `0.33.0`.
        let version = out.split_whitespace().nth(1)?;
        Some(version.trim_start_matches('v').to_owned())
    });
    crate::kube::KubernetesTools {
        kubectl,
        helm,
        kind,
    }
}

/// Probe the toolchain.
pub fn doctor(system: &dyn System) -> DoctorReport {
    let docker_path = system.locate("docker");
    let docker = probe_version(system, &docker_path, &["--version"], docker_version);
    let compose = probe_version(
        system,
        &docker_path,
        &["compose", "version", "--short"],
        |out| Some(out.trim().trim_start_matches('v').to_owned()),
    );
    let daemon = match docker_path.found() {
        Some(path) => probe_daemon(system, path),
        None => Daemon::Unknown,
    };
    let neon_path = locate_neon(system);
    let neon = probe_version(system, &neon_path, &["--version"], |out| {
        out.lines().next().map(|l| l.trim().to_owned())
    });
    let databricks_path = system.locate("databricks");
    let databricks = probe_version(system, &databricks_path, &["--version"], |out| {
        // `Databricks CLI v1.26.0` → `1.26.0`.
        out.lines().next().map(|l| {
            l.trim()
                .trim_start_matches("Databricks CLI")
                .trim()
                .trim_start_matches('v')
                .to_owned()
        })
    });
    let databricks_bundles = probe_bundles(system, databricks_path.found(), &databricks);
    let crate::kube::KubernetesTools {
        kubectl,
        helm,
        kind,
    } = kubernetes_tools(system);
    let path = std::env::var("PATH")
        .unwrap_or_default()
        .split(':')
        .filter(|e| !e.is_empty())
        .map(str::to_owned)
        .collect();
    DoctorReport {
        docker,
        compose,
        daemon,
        neon,
        databricks,
        databricks_bundles,
        databricks_problems: Vec::new(),
        kubectl,
        helm,
        kind,
        path,
    }
}

/// The Neon CLI, looked up like every other tool (`neon`, then `neonctl`). When neither is
/// there, [`System::locate_neon`] gets the last word, for the places only it knows (an
/// explicit `$NEON_CLI`, a login shell's `command -v`).
fn locate_neon(system: &dyn System) -> Location {
    let neon = system.locate("neon");
    if !matches!(neon, Location::Missing) {
        return neon;
    }
    let neonctl = system.locate("neonctl");
    if !matches!(neonctl, Location::Missing) {
        return neonctl;
    }
    system
        .locate_neon()
        .map_or(Location::Missing, Location::Found)
}

fn probe_version(
    system: &dyn System,
    location: &Location,
    args: &[&str],
    parse: impl Fn(&str) -> Option<String>,
) -> Tool {
    let program = match location {
        Location::Found(program) => program,
        Location::Missing => return Tool::Missing,
        Location::BrokenLink { path, target } => {
            return Tool::BrokenLink {
                path: path.display().to_string(),
                target: target.display().to_string(),
            };
        }
    };
    let path = program.display().to_string();
    match system.run(program, args) {
        Ok(out) if out.success => match parse(&out.stdout) {
            Some(version) if !version.is_empty() => Tool::Found { path, version },
            _ => Tool::Broken {
                path,
                message: format!("unexpected output: {}", out.stdout.trim()),
            },
        },
        Ok(out) => Tool::Broken {
            path,
            message: first_line(&out.stderr, &out.stdout),
        },
        Err(e) => Tool::Broken {
            path,
            message: e.to_string(),
        },
    }
}

/// Whether the Databricks CLI at `program` has `bundle`: the Go CLI (0.205 on) does, the
/// legacy Python `databricks-cli`, which installs a `databricks` too, doesn't.
fn probe_bundles(system: &dyn System, program: Option<&Path>, cli: &Tool) -> Support {
    let Some(program) = program else {
        return Support::Unknown;
    };
    if !matches!(cli, Tool::Found { .. }) {
        return Support::Unknown;
    }
    match system.run(program, &["bundle", "--help"]) {
        Ok(out) if out.success => Support::Supported,
        Ok(out) => Support::Unsupported {
            message: format!(
                "`databricks bundle` isn't there ({}); install the Databricks CLI 0.205 or later",
                first_line(&out.stderr, &out.stdout)
            ),
        },
        Err(e) => Support::Unsupported {
            message: e.to_string(),
        },
    }
}

/// `kubectl version --client -o json`'s `clientVersion.gitVersion`, `v1.37.3` → `1.37.3`.
fn kubectl_version(out: &str) -> Option<String> {
    let doc: serde_json::Value = serde_json::from_str(out.trim()).ok()?;
    let version = doc.pointer("/clientVersion/gitVersion")?.as_str()?;
    Some(version.trim_start_matches('v').to_owned())
}

/// `Docker version 29.5.2, build 1234567` → `29.5.2`.
fn docker_version(out: &str) -> Option<String> {
    let rest = out.trim().strip_prefix("Docker version ")?;
    Some(rest.split(',').next()?.trim().to_owned())
}

/// The fields of `docker info --format '{{json .}}'` the doctor reads.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct DockerInfo {
    server_version: String,
    operating_system: String,
    name: String,
    server_errors: Vec<String>,
    client_info: ClientInfo,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct ClientInfo {
    context: Option<String>,
}

fn probe_daemon(system: &dyn System, docker: &Path) -> Daemon {
    let out = match system.run(docker, &["info", "--format", "{{json .}}"]) {
        Ok(out) => out,
        Err(e) => {
            return Daemon::Down {
                message: e.to_string(),
            };
        }
    };
    // With the daemon down, `docker info` still prints the client half (with
    // `ServerErrors`) and exits non-zero.
    let info: Option<DockerInfo> = serde_json::from_str(out.stdout.trim()).ok();
    match info {
        Some(info) if info.server_errors.is_empty() && !info.server_version.is_empty() => {
            Daemon::Up {
                flavour: flavour(&info),
                version: info.server_version,
                context: info.client_info.context,
                os: info.operating_system,
            }
        }
        Some(info) if !info.server_errors.is_empty() => Daemon::Down {
            message: info.server_errors.join("; "),
        },
        _ => Daemon::Down {
            message: unreachable_message(&out.stderr)
                .unwrap_or_else(|| first_line(&out.stderr, &out.stdout)),
        },
    }
}

fn flavour(info: &DockerInfo) -> DaemonFlavour {
    let os = info.operating_system.to_ascii_lowercase();
    let name = info.name.to_ascii_lowercase();
    let context = info
        .client_info
        .context
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let any =
        |needle: &str| os.contains(needle) || name.contains(needle) || context.contains(needle);
    if any("orbstack") {
        DaemonFlavour::OrbStack
    } else if any("docker desktop") || name == "docker-desktop" || context == "desktop-linux" {
        DaemonFlavour::DockerDesktop
    } else if any("rancher") {
        DaemonFlavour::RancherDesktop
    } else if any("colima") {
        DaemonFlavour::Colima
    } else if any("podman") {
        DaemonFlavour::Podman
    } else {
        DaemonFlavour::Engine
    }
}

fn unreachable_message(stderr: &str) -> Option<String> {
    stderr
        .lines()
        .find(|line| UNREACHABLE.iter().any(|m| line.contains(m)))
        .map(|line| line.trim().to_owned())
}

fn first_line(preferred: &str, fallback: &str) -> String {
    [preferred, fallback]
        .into_iter()
        .flat_map(str::lines)
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("no output")
        .to_owned()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    /// A machine with canned answers, keyed by the joined argument list.
    #[derive(Default)]
    struct Canned {
        docker: Option<PathBuf>,
        neon: Option<PathBuf>,
        databricks: Option<PathBuf>,
        /// The other sites' tools, by name.
        tools: HashMap<&'static str, PathBuf>,
        /// Dangling symlinks (path, target), by name.
        links: HashMap<&'static str, (PathBuf, PathBuf)>,
        answers: HashMap<String, io::Result<CommandOutput>>,
    }

    impl Canned {
        fn with_docker() -> Self {
            Canned {
                docker: Some(PathBuf::from("/opt/homebrew/bin/docker")),
                ..Default::default()
            }
            .answer("--version", ok("Docker version 29.5.2, build 79f2e0f\n"))
            .answer("compose version --short", ok("v5.6.1\n"))
        }

        fn answer(mut self, args: &str, out: io::Result<CommandOutput>) -> Self {
            self.answers.insert(args.to_owned(), out);
            self
        }

        fn info(self, json: &str) -> Self {
            self.answer("info --format {{json .}}", ok(json))
        }

        /// `name` installed in Homebrew's bin.
        fn tool(mut self, name: &'static str) -> Self {
            self.tools
                .insert(name, PathBuf::from(format!("/opt/homebrew/bin/{name}")));
            self
        }
    }

    impl System for Canned {
        fn which(&self, name: &str) -> Option<PathBuf> {
            match name {
                "docker" => self.docker.clone(),
                "databricks" => self.databricks.clone(),
                other => self.tools.get(other).cloned(),
            }
        }
        fn locate(&self, name: &str) -> Location {
            if let Some((path, target)) = self.links.get(name) {
                return Location::BrokenLink {
                    path: path.clone(),
                    target: target.clone(),
                };
            }
            self.which(name).map_or(Location::Missing, Location::Found)
        }
        fn locate_neon(&self) -> Option<PathBuf> {
            self.neon.clone()
        }
        fn run(&self, program: &Path, args: &[&str]) -> io::Result<CommandOutput> {
            let key = match program.file_name().and_then(|n| n.to_str()) {
                Some(name @ ("databricks" | "kubectl" | "helm" | "kind")) => {
                    format!("{name} {}", args.join(" "))
                }
                _ => args.join(" "),
            };
            match self.answers.get(&key) {
                Some(Ok(out)) => Ok(out.clone()),
                Some(Err(e)) => Err(io::Error::new(e.kind(), e.to_string())),
                None => panic!("unexpected command: {args:?}"),
            }
        }
    }

    fn ok(stdout: &str) -> io::Result<CommandOutput> {
        Ok(CommandOutput {
            success: true,
            stdout: stdout.to_owned(),
            stderr: String::new(),
        })
    }

    fn failed(stdout: &str, stderr: &str) -> io::Result<CommandOutput> {
        Ok(CommandOutput {
            success: false,
            stdout: stdout.to_owned(),
            stderr: stderr.to_owned(),
        })
    }

    fn up(system: &Canned) -> (DaemonFlavour, Option<String>) {
        match doctor(system).daemon {
            Daemon::Up {
                flavour, context, ..
            } => (flavour, context),
            other => panic!("daemon not up: {other:?}"),
        }
    }

    #[test]
    fn docker_desktop() {
        let system = Canned::with_docker().info(
            r#"{"ServerVersion":"29.0.1","OperatingSystem":"Docker Desktop","Name":"docker-desktop","ClientInfo":{"Context":"desktop-linux"}}"#,
        );
        let report = doctor(&system);
        assert_eq!(
            report.docker,
            Tool::Found {
                path: "/opt/homebrew/bin/docker".into(),
                version: "29.5.2".into()
            }
        );
        assert_eq!(
            report.compose,
            Tool::Found {
                path: "/opt/homebrew/bin/docker".into(),
                version: "5.6.1".into()
            }
        );
        assert_eq!(
            up(&system),
            (DaemonFlavour::DockerDesktop, Some("desktop-linux".into()))
        );
        assert!(report.ready());
        assert_eq!(report.neon, Tool::Missing);
        assert_eq!(report.databricks, Tool::Missing);
    }

    #[test]
    fn the_databricks_cli_is_optional_and_found_on_the_path() {
        let mut system = Canned::with_docker()
            .info(r#"{"ServerVersion":"28.5.2","OperatingSystem":"OrbStack","Name":"orbstack"}"#)
            .answer("databricks --version", ok("Databricks CLI v1.26.0\n"))
            .answer(
                "databricks bundle --help",
                ok("Declarative Automation Bundles\n"),
            );
        system.databricks = Some(PathBuf::from("/opt/homebrew/bin/databricks"));
        let report = doctor(&system);
        assert_eq!(
            report.databricks,
            Tool::Found {
                path: "/opt/homebrew/bin/databricks".into(),
                version: "1.26.0".into()
            }
        );
        assert_eq!(report.databricks_bundles, Support::Supported);
        assert!(report.ready());
    }

    #[test]
    fn no_databricks_cli_no_bundles() {
        let report = doctor(&Canned::default());
        assert_eq!(report.databricks, Tool::Missing);
        assert_eq!(report.databricks_bundles, Support::Unknown);
    }

    #[test]
    fn the_legacy_python_databricks_cli_has_no_bundles() {
        let mut system = Canned::default()
            .answer("databricks --version", ok("Version 0.18.0\n"))
            .answer(
                "databricks bundle --help",
                failed("", "Error: No such command 'bundle'.\n"),
            );
        system.databricks = Some(PathBuf::from("/usr/local/bin/databricks"));
        let Support::Unsupported { message } = doctor(&system).databricks_bundles else {
            panic!("expected unsupported");
        };
        assert!(message.contains("No such command 'bundle'"), "{message}");
        assert!(message.contains("0.205"), "{message}");
    }

    #[test]
    fn the_kubernetes_tools_are_optional_and_report_their_versions() {
        let system = Canned::with_docker()
            .info(r#"{"ServerVersion":"28.5.2","OperatingSystem":"OrbStack","Name":"orbstack"}"#)
            .tool("kubectl")
            .tool("helm")
            .tool("kind")
            .answer(
                "kubectl version --client -o json",
                ok(r#"{"clientVersion":{"major":"1","minor":"37","gitVersion":"v1.37.3"},"kustomizeVersion":"v5.7.1"}"#),
            )
            .answer("helm version --short", ok("v4.3.2+g8346aaa\n"))
            .answer("kind version", ok("kind v0.33.0 go1.27.0 darwin/arm64\n"));
        let report = doctor(&system);
        let found = |name: &str, version: &str| Tool::Found {
            path: format!("/opt/homebrew/bin/{name}"),
            version: version.into(),
        };
        assert_eq!(report.kubectl, found("kubectl", "1.37.3"));
        assert_eq!(report.helm, found("helm", "4.3.2"));
        assert_eq!(report.kind, found("kind", "0.33.0"));
        assert!(report.ready());

        let bare = doctor(&Canned::default());
        assert_eq!(
            (bare.kubectl, bare.helm, bare.kind),
            (Tool::Missing, Tool::Missing, Tool::Missing)
        );
    }

    #[test]
    fn a_kubectl_without_json_output_is_broken() {
        let system = Canned::default().tool("kubectl").answer(
            "kubectl version --client -o json",
            ok("Client Version: v1.37.3\n"),
        );
        assert_eq!(
            doctor(&system).kubectl,
            Tool::Broken {
                path: "/opt/homebrew/bin/kubectl".into(),
                message: "unexpected output: Client Version: v1.37.3".into()
            }
        );
    }

    #[test]
    fn the_report_serializes_as_the_desktop_reads_it() {
        let report = doctor(&Canned::default());
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["docker"], serde_json::json!({"status": "missing"}));
        assert_eq!(json["daemon"], serde_json::json!({"status": "unknown"}));
        assert_eq!(
            json["databricksBundles"],
            serde_json::json!({"status": "unknown"})
        );
        assert_eq!(json["databricksProblems"], serde_json::json!([]));
        assert!(json.get("kubectl").is_some() && json.get("path").is_some());
    }

    #[test]
    fn orbstack() {
        let system = Canned::with_docker().info(
            r#"{"ServerVersion":"28.5.2","OperatingSystem":"OrbStack","Name":"orbstack","ClientInfo":{"Context":"orbstack"}}"#,
        );
        assert_eq!(up(&system).0, DaemonFlavour::OrbStack);
    }

    #[test]
    fn colima() {
        let system = Canned::with_docker().info(
            r#"{"ServerVersion":"29.5.2","OperatingSystem":"Ubuntu 24.04.3 LTS","Name":"colima","ClientInfo":{"Context":"colima"}}"#,
        );
        assert_eq!(up(&system).0, DaemonFlavour::Colima);
    }

    #[test]
    fn plain_engine() {
        let system = Canned::with_docker().info(
            r#"{"ServerVersion":"29.5.2","OperatingSystem":"Ubuntu 24.04.3 LTS","Name":"runner","ClientInfo":{"Context":"default"}}"#,
        );
        assert_eq!(up(&system), (DaemonFlavour::Engine, Some("default".into())));
    }

    #[test]
    fn daemon_down_reports_server_errors() {
        let system = Canned::with_docker().answer(
            "info --format {{json .}}",
            failed(
                r#"{"ServerErrors":["Cannot connect to the Docker daemon at unix:///var/run/docker.sock. Is the docker daemon running?"],"ClientInfo":{"Context":"default"}}"#,
                "",
            ),
        );
        let report = doctor(&system);
        let Daemon::Down { message } = &report.daemon else {
            panic!("expected down: {:?}", report.daemon);
        };
        assert!(message.contains("Cannot connect"), "{message}");
        assert!(!report.ready());
    }

    #[test]
    fn daemon_down_without_json() {
        let system = Canned::with_docker().answer(
            "info --format {{json .}}",
            failed(
                "",
                "some preamble\nerror during connect: Get \"http://%2F%2F.%2Fpipe/docker_engine\": open: no such file\n",
            ),
        );
        let Daemon::Down { message } = doctor(&system).daemon else {
            panic!("expected down");
        };
        assert!(message.starts_with("error during connect"), "{message}");
    }

    #[test]
    fn no_docker() {
        let report = doctor(&Canned::default());
        assert_eq!(report.docker, Tool::Missing);
        assert_eq!(report.compose, Tool::Missing);
        assert_eq!(report.daemon, Daemon::Unknown);
        assert!(!report.ready());
    }

    #[test]
    fn compose_plugin_missing() {
        let system = Canned::with_docker()
            .answer(
                "compose version --short",
                failed("", "docker: 'compose' is not a docker command.\n"),
            )
            .info(r#"{"ServerVersion":"29.5.2","OperatingSystem":"Ubuntu","Name":"x"}"#);
        let report = doctor(&system);
        assert_eq!(
            report.compose,
            Tool::Broken {
                path: "/opt/homebrew/bin/docker".into(),
                message: "docker: 'compose' is not a docker command.".into()
            }
        );
        assert!(!report.ready());
    }

    #[test]
    fn neon_found() {
        let mut system = Canned::default().answer("--version", ok("8.16.0\n"));
        system.neon = Some(PathBuf::from("/opt/homebrew/bin/neon"));
        assert_eq!(
            doctor(&system).neon,
            Tool::Found {
                path: "/opt/homebrew/bin/neon".into(),
                version: "8.16.0".into()
            }
        );
    }

    #[test]
    fn neon_is_looked_up_like_every_tool_then_as_neonctl() {
        let system = Canned::default()
            .tool("neonctl")
            .answer("--version", ok("8.16.0\n"));
        assert_eq!(
            doctor(&system).neon,
            Tool::Found {
                path: "/opt/homebrew/bin/neonctl".into(),
                version: "8.16.0".into()
            }
        );
        let system = Canned::default()
            .tool("neon")
            .tool("neonctl")
            .answer("--version", ok("8.16.0\n"));
        assert!(matches!(
            doctor(&system).neon,
            Tool::Found { path, .. } if path == "/opt/homebrew/bin/neon"
        ));
    }

    #[test]
    fn a_dangling_docker_link_is_a_broken_link_not_missing() {
        let mut system = Canned::default();
        system.links.insert(
            "docker",
            (
                PathBuf::from("/usr/local/bin/docker"),
                PathBuf::from("/Applications/OrbStack.app/Contents/MacOS/xbin/docker"),
            ),
        );
        let report = doctor(&system);
        let link = Tool::BrokenLink {
            path: "/usr/local/bin/docker".into(),
            target: "/Applications/OrbStack.app/Contents/MacOS/xbin/docker".into(),
        };
        assert_eq!(report.docker, link);
        assert_eq!(report.compose, link);
        assert_eq!(report.daemon, Daemon::Unknown);
        assert!(!report.ready());
        assert_eq!(
            serde_json::to_value(&report.docker).unwrap(),
            serde_json::json!({
                "status": "brokenLink",
                "path": "/usr/local/bin/docker",
                "target": "/Applications/OrbStack.app/Contents/MacOS/xbin/docker",
            })
        );
    }

    #[test]
    fn every_tool_the_doctor_checks_has_an_install_hint() {
        for tool in [
            "docker",
            "compose",
            "daemon",
            "neon",
            "databricks",
            "kubectl",
            "helm",
            "kind",
        ] {
            assert!(install_hint(tool).is_some(), "no hint for {tool}");
        }
        assert_eq!(install_hint("docker"), Some("brew install colima docker"));
        assert_eq!(install_hint("compose"), Some("brew install docker-compose"));
        assert_eq!(
            install_hint("databricks"),
            Some("brew install databricks/tap/databricks")
        );
        assert_eq!(install_hint("kubectl"), Some("brew install kubectl"));
        assert_eq!(install_hint("nope"), None);
        let mut names: Vec<_> = INSTALL_HINTS.iter().map(|h| h.tool).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), INSTALL_HINTS.len(), "one entry per tool");
    }

    #[test]
    fn fallback_dirs_are_the_fixed_ones_then_those_under_home() {
        assert_eq!(
            fallback_dirs(None),
            ["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from)
        );
        let dirs = fallback_dirs(Some(Path::new("/home/me")));
        assert_eq!(dirs[2], PathBuf::from("/home/me/.npm-global/bin"));
        assert_eq!(dirs.len(), FALLBACK_DIRS.len() + HOME_FALLBACK_DIRS.len());
    }

    /// An executable-ish file `name` in `dir`.
    fn install(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        path
    }

    #[test]
    fn locate_program_prefers_the_path_then_the_fallback_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let (on_path, fallback) = (tmp.path().join("bin"), tmp.path().join("brew"));
        std::fs::create_dir_all(&on_path).unwrap();
        std::fs::create_dir_all(&fallback).unwrap();
        let path = std::env::join_paths([&on_path]).unwrap();
        let fallbacks = [fallback.clone()];

        // On the PATH, ahead of the fallback dir.
        let first = install(&on_path, "tool");
        install(&fallback, "tool");
        assert_eq!(
            locate_program("tool", Some(&path), &fallbacks),
            Location::Found(first)
        );
        // Only in the fallback dir.
        let brewed = install(&fallback, "brewed");
        assert_eq!(
            locate_program("brewed", Some(&path), &fallbacks),
            Location::Found(brewed.clone())
        );
        assert_eq!(
            locate_program("brewed", None, &fallbacks),
            Location::Found(brewed)
        );
        // Nowhere; a directory of that name doesn't count.
        std::fs::create_dir(on_path.join("dir")).unwrap();
        assert_eq!(
            locate_program("absent", Some(&path), &fallbacks),
            Location::Missing
        );
        assert_eq!(
            locate_program("dir", Some(&path), &fallbacks),
            Location::Missing
        );
        assert_eq!(locate_program("absent", None, &[]), Location::Missing);
    }

    #[cfg(unix)]
    #[test]
    fn locate_program_reports_a_dangling_symlink_unless_a_real_one_follows() {
        let tmp = tempfile::tempdir().unwrap();
        let (on_path, fallback) = (tmp.path().join("bin"), tmp.path().join("brew"));
        std::fs::create_dir_all(&on_path).unwrap();
        std::fs::create_dir_all(&fallback).unwrap();
        let path = std::env::join_paths([&on_path]).unwrap();
        let target = tmp.path().join("Gone.app/docker");
        let link = on_path.join("docker");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        assert_eq!(
            locate_program("docker", Some(&path), std::slice::from_ref(&fallback)),
            Location::BrokenLink {
                path: link.clone(),
                target: target.clone()
            }
        );
        // A working symlink is found like a file.
        let real = install(tmp.path(), "real");
        std::os::unix::fs::symlink(&real, on_path.join("linked")).unwrap();
        assert_eq!(
            locate_program("linked", Some(&path), &[]),
            Location::Found(on_path.join("linked"))
        );
        // A real one further on wins over the dangling link.
        let installed = install(&fallback, "docker");
        assert_eq!(
            locate_program("docker", Some(&path), &[fallback]),
            Location::Found(installed)
        );
    }

    #[test]
    fn a_tool_outside_the_path_names_its_dir() {
        let mut report = doctor(&Canned::default());
        report.path = vec!["/usr/bin".into(), "/bin/".into()];
        assert_eq!(
            report.dir_off_path("/opt/homebrew/bin/kind"),
            Some("/opt/homebrew/bin")
        );
        assert_eq!(report.dir_off_path("/usr/bin/git"), None);
        assert_eq!(report.dir_off_path("/bin/sh"), None);
        assert_eq!(report.dir_off_path("kind"), None);
    }

    #[test]
    fn probe_timeout_is_broken_not_panic() {
        let system = Canned::with_docker().answer(
            "info --format {{json .}}",
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "no answer within 10s",
            )),
        );
        assert_eq!(
            doctor(&system).daemon,
            Daemon::Down {
                message: "no answer within 10s".into()
            }
        );
    }

    #[test]
    fn marked_path_ignores_profile_noise() {
        let out = format!("Welcome!\n{PATH_MARK}/opt/homebrew/bin:/usr/bin{PATH_MARK}\nbye\n");
        assert_eq!(
            extract_marked_path(&out).as_deref(),
            Some("/opt/homebrew/bin:/usr/bin")
        );
        assert_eq!(extract_marked_path("no marks"), None);
        assert_eq!(
            extract_marked_path(&format!("{PATH_MARK}{PATH_MARK}")),
            None
        );
    }

    #[test]
    fn merge_keeps_order_and_drops_duplicates() {
        assert_eq!(
            merge_path("/opt/homebrew/bin:/usr/bin", "/usr/bin:/bin::/usr/sbin"),
            "/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin"
        );
    }

    #[test]
    fn run_with_timeout_kills_slow_children() {
        let err = run_with_timeout(
            Command::new("sh").args(["-c", "sleep 5"]),
            Duration::from_millis(100),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        let out = run_with_timeout(
            Command::new("sh").args(["-c", "echo out; echo err >&2; exit 3"]),
            Duration::from_secs(5),
        )
        .unwrap();
        assert!(!out.success);
        assert_eq!(
            (out.stdout.as_str(), out.stderr.as_str()),
            ("out\n", "err\n")
        );
    }
}
