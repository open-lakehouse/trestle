//! The `kubernetes` scenario's rendered umbrella chart, checked by the tools that consume it.
//!
//! `helm template` runs when `helm` is installed and can fetch the upstream charts (network);
//! `kubectl apply --dry-run=client` needs a cluster's API to map the kinds against, so it runs
//! only on the kube context `TRESTLE_TEST_KUBE_CONTEXT` names (a kind cluster, say). Each check
//! skips with its reason otherwise.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use olai_stack_topology::{EnvManifest, baseline_catalog};

fn scenario() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../test/scenarios/kubernetes/env.toml")
}

fn installed(tool: &str) -> bool {
    Command::new(tool)
        .arg("version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn render(dir: &Path) {
    let manifest = EnvManifest::read_from(&scenario()).expect("the scenario loads");
    let plan = manifest.plan(&baseline_catalog()).expect("it plans");
    plan.materialize()
        .unwrap()
        .write_to(dir)
        .expect("it writes");
}

/// `helm template` of the rendered chart, or why it couldn't run.
fn helm_template(dir: &Path) -> Result<String, String> {
    if !installed("helm") {
        return Err("helm is not installed".into());
    }
    let chart = dir.join("kubernetes");
    let build = Command::new("helm")
        .args(["dependency", "build"])
        .arg(&chart)
        .output()
        .expect("helm runs");
    if !build.status.success() {
        return Err(format!(
            "`helm dependency build` failed (offline?): {}",
            String::from_utf8_lossy(&build.stderr).trim()
        ));
    }
    let out = Command::new("helm")
        .args(["template", "trestle-test"])
        .arg(&chart)
        .args(["--namespace", "trestle-test"])
        .output()
        .expect("helm runs");
    assert!(
        out.status.success(),
        "helm template failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8(out.stdout).expect("helm writes UTF-8"))
}

#[test]
fn the_rendered_chart_templates_and_validates() {
    let dir = tempfile::tempdir().unwrap();
    render(dir.path());
    let manifests = match helm_template(dir.path()) {
        Ok(manifests) => manifests,
        Err(reason) => {
            eprintln!("skipping helm template: {reason}");
            return;
        }
    };
    for kind in [
        "kind: StatefulSet",
        "kind: Deployment",
        "kind: ConfigMap",
        "kind: Job",
    ] {
        assert!(manifests.contains(kind), "no {kind} in the rendered chart");
    }
    // Every Service the plan addresses by its compose name exists.
    let has_service = |service: &str| {
        manifests.contains(&format!("kind: Service\nmetadata:\n  name: {service}\n"))
    };
    for service in ["db", "rustfs", "unitycatalog", "mlflow", "envoy"] {
        assert!(has_service(service), "no Service `{service}`");
    }
    // RustFS isn't emulating AWS, so there is no STS shim.
    assert!(!has_service("sts-shim"));

    let Some(context) = std::env::var_os("TRESTLE_TEST_KUBE_CONTEXT") else {
        eprintln!("skipping kubectl dry-run: set TRESTLE_TEST_KUBE_CONTEXT to a kube context");
        return;
    };
    if !installed("kubectl") {
        eprintln!("skipping kubectl dry-run: kubectl is not installed");
        return;
    }
    let mut child = Command::new("kubectl")
        .arg("--context")
        .arg(&context)
        .args([
            "apply",
            "--dry-run=client",
            "--namespace",
            "trestle-test",
            "-f",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("kubectl runs");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(manifests.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "kubectl apply --dry-run=client failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}
