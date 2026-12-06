//! The **Kubernetes** rendering of a [`Plan`]: one umbrella Helm chart per environment, under
//! `kubernetes/` ([`materialize`]).
//!
//! Each module's Kubernetes [`RenderSpec`](crate::RenderSpec) renders a *values fragment*: a
//! YAML map whose top-level keys are the umbrella chart's dependency aliases. An alias that is
//! a pinned upstream chart ([`catalog::charts`](crate::catalog::charts)) gets that chart's
//! values; any other alias is an instance of trestle's generic `workload` chart, which runs
//! each of its `services` as a Deployment (a StatefulSet with `data`) behind a Service of the
//! same name, so in-cluster DNS matches the compose network's, and each of its `jobs` as a
//! post-install hook. The chart is rendered into the output beside the umbrella, so the
//! environment never depends on a chart trestle publishes.
//!
//! What a module mounts is split by sensitivity:
//!
//! - a **config file** is written under `kubernetes/files/<module>/` and held in a ConfigMap
//!   the umbrella's `templates/trestle-files.yaml` builds with `.Files.Get` (so nothing in the
//!   file is read as a Helm template);
//! - every **sensitive value** goes into one Secret, [`LAUNCH_SECRET`]: a module env file's
//!   variables and a secret file's contents, each under the key the Compose launch
//!   environment uses for it ([`into_launch_env`](crate::MaterializedOutput::into_launch_env)).
//!   The rendered tree holds them in `kubernetes/launch.env` (git-ignored), which the README's
//!   steps load into the Secret; a runtime passes them in without writing the file.
//!
//! The values' `global.trestle` block, written here, maps each file to its ConfigMap or Secret
//! key and each in-cluster service to its port (for the init containers that wait on it).

use std::collections::BTreeMap;
use std::fmt::Write as _;

use crate::catalog::charts;
use crate::catalog::module::ModuleId;
use crate::model::placement::Vantage;
use crate::plan::{LocalSecrets, Plan};
use crate::render::compose::{render_each, runs_gateway, site_files};
use crate::render::deploy::{DEPLOY_README_PATH, render_readme, render_steps};
use crate::render::envoy::render_envoy;
use crate::render::output::{
    CLIENT_CONTAINER_ENV_PATH, CLIENT_HOST_ENV_PATH, MaterializedOutput, OutputFile,
    render_client_env,
};
use crate::render::{RenderError, RenderOutput};
use crate::target::{Kubernetes, TargetId};

/// The directory the umbrella chart is rendered into.
pub const CHART_DIR: &str = "kubernetes";
/// Where the rendered tree keeps every sensitive value, as `KEY=value` lines for
/// `kubectl create secret generic --from-env-file`. Git-ignored.
pub const LAUNCH_ENV_PATH: &str = "kubernetes/launch.env";
/// The Secret the chart reads every sensitive value from. It is created before the chart is
/// installed, never by it, so no credential is a chart value.
pub const LAUNCH_SECRET: &str = "trestle-launch-env";
/// The image of the init containers that wait for a service to accept connections.
const WAIT_IMAGE: &str = crate::catalog::images::BUSYBOX;

/// The `workload` chart's version, as the umbrella chart depends on it.
pub const WORKLOAD_CHART_VERSION: &str = "0.1.0";
/// The `workload` chart's sources, by path under its directory.
const WORKLOAD_CHART: &[(&str, &str)] = &[
    (
        "Chart.yaml",
        include_str!("../../templates/kubernetes/workload/Chart.yaml"),
    ),
    (
        "values.yaml",
        include_str!("../../templates/kubernetes/workload/values.yaml"),
    ),
    (
        "templates/_helpers.tpl",
        include_str!("../../templates/kubernetes/workload/templates/_helpers.tpl"),
    ),
    (
        "templates/services.yaml",
        include_str!("../../templates/kubernetes/workload/templates/services.yaml"),
    ),
    (
        "templates/jobs.yaml",
        include_str!("../../templates/kubernetes/workload/templates/jobs.yaml"),
    ),
];
/// The umbrella's template that holds each config file in a ConfigMap.
const FILES_TEMPLATE: &str = include_str!("../../templates/kubernetes/trestle-files.yaml");

/// `s` as a DNS-1123 label (what Kubernetes and Helm names must be): lower-cased, every run of
/// other characters a single `-`, trimmed of `-`, at most 63 characters.
pub fn dns_label(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let out = out.trim_matches('-');
    let out = &out[..out.len().min(63)];
    out.trim_end_matches('-').to_string()
}

/// `s` upper-cased, with every character outside `[A-Z0-9]` mapped to `_`: how a launch
/// variable names a file or a key (the same names the Compose launch environment uses).
fn var_part(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect()
}

/// A `KEY=value` line (not a comment or blank).
fn split_env_line(line: &str) -> Option<(&str, &str)> {
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let (key, value) = line.split_once('=')?;
    let key = key.trim();
    (!key.is_empty() && !key.contains(char::is_whitespace)).then_some((key, value))
}

/// The top-level keys of a values fragment: its lines that start a map key at column 0.
fn top_level_keys(fragment: &str) -> Vec<String> {
    fragment
        .lines()
        .filter(|l| !l.starts_with([' ', '\t', '#', '-']) && !l.trim().is_empty())
        .filter_map(|l| {
            l.split_once(':')
                .map(|(k, _)| k.trim().trim_matches('"').to_string())
        })
        .collect()
}

/// A YAML double-quoted scalar (JSON's string syntax is valid YAML).
fn quoted(s: &str) -> String {
    serde_json::to_string(s).expect("a string serializes")
}

/// What the umbrella chart's `global.trestle` values say, and the launch Secret's contents.
#[derive(Default)]
struct Globals {
    /// Each in-cluster service's port.
    ports: BTreeMap<String, u16>,
    /// Each env file: its variables and their launch keys.
    env_files: BTreeMap<String, BTreeMap<String, String>>,
    /// Each config file: its ConfigMap.
    configs: BTreeMap<String, String>,
    /// Each sensitive file: its launch key.
    secret_files: BTreeMap<String, String>,
    /// The launch Secret's contents.
    launch: BTreeMap<String, String>,
}

impl Globals {
    fn render(&self) -> String {
        let mut out = String::from(
            "global:\n  trestle:\n    # Every sensitive value is read from this Secret, which is created before the chart\n    # is installed (see README.md).\n",
        );
        let _ = writeln!(out, "    launchSecret: {LAUNCH_SECRET}");
        let _ = writeln!(out, "    waitImage: {WAIT_IMAGE}");
        let map = |out: &mut String, name: &str, entries: Vec<(String, String)>| {
            if entries.is_empty() {
                let _ = writeln!(out, "    {name}: {{}}");
                return;
            }
            let _ = writeln!(out, "    {name}:");
            for (k, v) in entries {
                let _ = writeln!(out, "      {}: {v}", quoted(&k));
            }
        };
        map(
            &mut out,
            "ports",
            self.ports
                .iter()
                .map(|(k, v)| (k.clone(), v.to_string()))
                .collect(),
        );
        if self.env_files.is_empty() {
            out.push_str("    envFiles: {}\n");
        } else {
            out.push_str("    envFiles:\n");
            for (file, vars) in &self.env_files {
                let _ = writeln!(out, "      {}:", quoted(file));
                for (var, key) in vars {
                    let _ = writeln!(out, "        {var}: {key}");
                }
            }
        }
        map(
            &mut out,
            "configs",
            self.configs
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        );
        map(
            &mut out,
            "secretFiles",
            self.secret_files
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        );
        out
    }

    fn launch_env(&self) -> String {
        let mut out = String::from(
            "# Every credential the chart reads, for its launch Secret. Generated and git-ignored.\n",
        );
        for (k, v) in &self.launch {
            let _ = writeln!(out, "{k}={v}");
        }
        out
    }
}

/// A module's rendered output, split into the chart's files and its launch values.
fn add_module(
    id: &ModuleId,
    out: RenderOutput,
    globals: &mut Globals,
    files: &mut Vec<OutputFile>,
) -> Result<(), RenderError> {
    for f in out.files {
        if f.at_root {
            files.push(OutputFile {
                path: f.path,
                contents: f.contents,
                sensitive: f.sensitive,
                preserve: f.preserve,
                moved_from: f.moved_from,
            });
            continue;
        }
        let key = format!("{id}/{}", f.path);
        if let Some(name) = f.path.strip_prefix(".env/") {
            let prefix = format!("TRESTLE_ENV_{}_", var_part(&format!("{id}_{name}")));
            let vars = globals.env_files.entry(key).or_default();
            for (var, value) in f.contents.lines().filter_map(split_env_line) {
                let launch = format!("{prefix}{}", var_part(var));
                vars.insert(var.to_string(), launch.clone());
                globals.launch.insert(launch, value.to_string());
            }
        } else if f.sensitive || f.secret_alias.is_some() {
            let launch = format!("TRESTLE_FILE_{}", var_part(&format!("modules/{key}")));
            let value = f.contents.strip_suffix('\n').unwrap_or(&f.contents);
            if value.contains('\n') {
                return Err(RenderError::MultilineSecret {
                    module: id.clone(),
                    path: f.path,
                });
            }
            globals.secret_files.insert(key, launch.clone());
            globals.launch.insert(launch, value.to_string());
        } else {
            globals
                .configs
                .insert(key.clone(), format!("trestle-{}", dns_label(&key)));
            files.push(OutputFile {
                path: format!("{CHART_DIR}/files/{key}"),
                contents: f.contents,
                sensitive: false,
                preserve: f.preserve,
                moved_from: None,
            });
        }
    }
    Ok(())
}

/// The umbrella chart's `Chart.yaml`: one dependency per alias the modules' fragments use.
fn chart_yaml(plan: &Plan, aliases: &[String]) -> String {
    let mut out = String::from(
        "# The environment's umbrella chart, rendered by trestle: one dependency per module alias.\n\
         # Upstream charts are fetched with `helm dependency build`; `workload` is in `charts/`.\n\
         apiVersion: v2\n",
    );
    let _ = writeln!(out, "name: {}", dns_label(&plan.project_name));
    out.push_str("description: A trestle environment.\ntype: application\nversion: 0.1.0\n");
    out.push_str("dependencies:\n");
    for alias in aliases {
        match charts::upstream(alias) {
            Some(chart) => {
                let _ = writeln!(
                    out,
                    "  - name: {}\n    version: {}\n    repository: {}\n    alias: {alias}",
                    chart.name, chart.version, chart.repository
                );
            }
            None => {
                let _ = writeln!(
                    out,
                    "  - name: workload\n    version: {WORKLOAD_CHART_VERSION}\n    alias: {alias}"
                );
            }
        }
    }
    out
}

/// The ignore rules: the launch values, the fetched upstream charts, and the hosted secrets.
fn gitignore(plan: &Plan) -> String {
    if plan.local_secrets == LocalSecrets::Inline {
        return format!("{CHART_DIR}/charts/*.tgz\n{CHART_DIR}/Chart.lock\n");
    }
    format!("{LAUNCH_ENV_PATH}\nsecrets.env\n{CHART_DIR}/charts/*.tgz\n{CHART_DIR}/Chart.lock\n")
}

/// Render `plan` for Kubernetes and lay it out on disk (see the [module docs](self)).
pub fn materialize(plan: &Plan) -> Result<MaterializedOutput, RenderError> {
    let target = TargetId::kubernetes();
    let deploy = render_steps(plan, &Kubernetes)?;
    let mut globals = Globals::default();
    // Every in-cluster service, by its Service name, at its first port.
    for spec in plan.services.values().flatten() {
        if let (crate::Placement::Container { service }, Some(endpoint)) =
            (&spec.placement, spec.endpoints.first())
        {
            globals
                .ports
                .entry(service.clone())
                .or_insert(endpoint.internal_port);
        }
    }

    let mut chart_files = Vec::new();
    let mut fragments: Vec<(ModuleId, String)> = Vec::new();
    let mut alias_owner: BTreeMap<String, ModuleId> = BTreeMap::new();
    let mut aliases: Vec<String> = Vec::new();
    for (id, mut out) in render_each(plan, &target)? {
        let fragment = std::mem::take(&mut out.fragment);
        for alias in top_level_keys(&fragment) {
            if let Some(first) = alias_owner.get(&alias) {
                return Err(RenderError::AliasCollision {
                    alias,
                    first: first.clone(),
                    second: id.clone(),
                });
            }
            alias_owner.insert(alias.clone(), id.clone());
            aliases.push(alias);
        }
        add_module(&id, out, &mut globals, &mut chart_files)?;
        if !fragment.trim().is_empty() {
            fragments.push((id, fragment));
        }
    }

    // The gateway's bootstrap is the shared Envoy renderer's, held in a ConfigMap like any
    // config file.
    if runs_gateway(plan) {
        let key = "envoy/envoy.yaml".to_string();
        globals
            .configs
            .insert(key.clone(), format!("trestle-{}", dns_label(&key)));
        chart_files.push(OutputFile::plain(
            format!("{CHART_DIR}/files/{key}"),
            crate::address::restore_refs(&render_envoy(&plan.gateway)),
        ));
    }

    let mut values = String::from(
        "# Values for the environment's umbrella chart, rendered by trestle from the plan.\n\
         # Each top-level key below `global` is a dependency alias (see Chart.yaml).\n",
    );
    values.push_str(&globals.render());
    for (id, fragment) in &fragments {
        let _ = write!(values, "\n# {id}\n{}", fragment.trim_start_matches('\n'));
        if !values.ends_with('\n') {
            values.push('\n');
        }
    }

    let mut files = vec![
        OutputFile::plain(
            format!("{CHART_DIR}/Chart.yaml"),
            chart_yaml(plan, &aliases),
        ),
        OutputFile::plain(format!("{CHART_DIR}/values.yaml"), values),
        OutputFile::plain(
            format!("{CHART_DIR}/templates/trestle-files.yaml"),
            FILES_TEMPLATE,
        ),
        OutputFile {
            sensitive: true,
            ..OutputFile::plain(LAUNCH_ENV_PATH, globals.launch_env())
        },
        OutputFile::plain(".gitignore", gitignore(plan)),
        OutputFile::plain(
            CLIENT_HOST_ENV_PATH,
            render_client_env(
                plan.client_env(Vantage::Host),
                "on the host (localhost addresses, through `kubectl port-forward`)",
            ),
        ),
        OutputFile::plain(
            CLIENT_CONTAINER_ENV_PATH,
            render_client_env(
                plan.client_env(Vantage::Container),
                "inside the cluster (in the release's namespace)",
            ),
        ),
        OutputFile::plain("LAYOUT.md", crate::report::layout_report(plan)),
        OutputFile::plain(DEPLOY_README_PATH, render_readme(plan, &deploy)),
    ];
    files.extend(WORKLOAD_CHART.iter().map(|(path, contents)| {
        OutputFile::plain(format!("{CHART_DIR}/charts/workload/{path}"), *contents)
    }));
    files.extend(chart_files);
    files.extend(site_files(plan, &deploy));

    if plan.local_secrets == LocalSecrets::Inline {
        for file in &mut files {
            file.sensitive = false;
        }
    }
    Ok(MaterializedOutput { files, deploy })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_become_dns_labels() {
        assert_eq!(dns_label("local_dev_r3"), "local-dev-r3");
        assert_eq!(
            dns_label("Unity Catalog/config.yaml"),
            "unity-catalog-config-yaml"
        );
        assert_eq!(dns_label("--a--"), "a");
        assert_eq!(dns_label(&"x".repeat(70)).len(), 63);
    }

    #[test]
    fn a_fragments_aliases_are_its_top_level_keys() {
        let fragment =
            "# comment\nrustfs:\n  mode: {}\n\"rustfs-workload\":\n  jobs:\n    - a: b\n";
        assert_eq!(top_level_keys(fragment), ["rustfs", "rustfs-workload"]);
    }
}
