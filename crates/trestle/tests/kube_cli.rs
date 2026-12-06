//! `trestle up --kube-context` / `ps` / `health` / `down` on a revision on the Kubernetes target,
//! through the real binary, with stub `kubectl`, `helm` and `kind` on the `PATH` (feature
//! `test-engine`: the fake Docker and keychain keep the rest off this machine).

use std::path::{Path, PathBuf};

use assert_cmd::Command;
use serde_json::Value;

/// Pods the stub `kubectl` reports for the release: every service ready.
const PODS: &str = r#"{"items":[{"metadata":{"name":"db-0","labels":{"app.kubernetes.io/component":"db"}},"status":{"phase":"Running","conditions":[{"type":"Ready","status":"True"}]}},{"metadata":{"name":"envoy-1","labels":{"app.kubernetes.io/component":"envoy"}},"status":{"phase":"Running","conditions":[{"type":"Ready","status":"True"}]}}]}"#;

struct Home {
    dir: tempfile::TempDir,
}

impl Home {
    fn new() -> Self {
        let home = Home {
            dir: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir_all(home.path("bin")).unwrap();
        home.stub(
            "kubectl",
            &format!(
                r#"case "$*" in
  "version --client -o json") echo '{{"clientVersion":{{"gitVersion":"v1.37.0"}}}}' ;;
  "config get-contexts -o name") echo kind-stub ;;
  *" apply "*) cat > "{stdin}" ;;
  *" get pods -o json") echo '{PODS}' ;;
  *) ;;
esac"#,
                stdin = home.path("apply.json").display()
            ),
        );
        home.stub(
            "helm",
            r#"case "$*" in
  "version --short") echo v4.3.2+gstub ;;
  *) ;;
esac"#,
        );
        home.stub("kind", r#"echo "kind v0.33.0 go1.27.0 darwin/arm64""#);
        home
    }

    /// A stub `name` that logs its arguments to `calls.log`, then runs `body`.
    fn stub(&self, name: &str, body: &str) {
        let path = self.path("bin").join(name);
        let script = format!(
            "#!/bin/sh\necho \"{name} $*\" >> \"{log}\"\n{body}\n",
            log = self.path("calls.log").display()
        );
        std::fs::write(&path, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.path("calls.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let path = format!(
            "{}:{}",
            self.path("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut cmd = Command::cargo_bin("trestle").unwrap();
        cmd.args(args)
            .current_dir(self.dir.path())
            .env("PATH", path)
            .env("TRESTLE_HOME", self.path("home"))
            .env("TRESTLE_FAKE_ENGINE", self.path("engine.json"))
            .env("TRESTLE_FAKE_KEYCHAIN", self.path("keychain.json"))
            .env("NEON_CLI", self.path("bin/no-neon"))
            .env_remove("TRESTLE_LOG");
        cmd
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.cmd(args).output().unwrap();
        assert!(
            out.status.success(),
            "trestle {args:?} failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn fails(&self, args: &[&str]) -> String {
        let out = self.cmd(args).output().unwrap();
        assert!(!out.status.success(), "trestle {args:?} succeeded");
        String::from_utf8(out.stderr).unwrap()
    }
}

fn scenario() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/scenarios/kubernetes/env.toml")
}

#[test]
fn up_ps_health_and_down_on_a_kube_context() {
    let home = Home::new();
    home.ok(&["ws", "create", "demo"]);
    home.ok(&[
        "env",
        "create",
        "demo/core",
        "--from",
        scenario().to_str().unwrap(),
    ]);
    home.ok(&["env", "commit", "demo/core"]);

    let err = home.fails(&["up", "demo/core"]);
    assert!(
        err.contains("runs on Kubernetes, but no kube context"),
        "{err}"
    );
    assert!(err.contains("--kube-context"), "{err}");
    let err = home.fails(&["up", "demo/core", "--kube-context", "prod"]);
    assert!(err.contains("`prod` isn't in the kubeconfig"), "{err}");

    let out = home.ok(&["up", "demo/core", "--kube-context", "kind-stub"]);
    assert!(
        out.contains("bound to kube context `kind-stub` (namespace `demo-core-r1`)"),
        "{out}"
    );
    assert!(out.contains("port-forward svc/envoy"), "{out}");
    let calls = home.calls();
    let upgrade = calls
        .iter()
        .find(|c| c.contains("upgrade --install"))
        .expect("helm installs the chart");
    assert!(
        upgrade.starts_with(
            "helm --kube-context kind-stub --namespace demo-core-r1 upgrade --install demo-core-r1 "
        ),
        "{upgrade}"
    );
    // The minted secrets reach the cluster in the launch Secret, on stdin only.
    let applied: Value =
        serde_json::from_str(&std::fs::read_to_string(home.path("apply.json")).unwrap()).unwrap();
    let kek = applied["items"][1]["stringData"]["UC_SERVER_KEK"]
        .as_str()
        .expect("the minted key-encryption key is in the Secret");
    assert!(calls.iter().all(|c| !c.contains(kek)));
    // Nothing ran on Docker.
    let projects = std::fs::read_to_string(home.path("engine.json")).unwrap_or_default();
    assert!(!projects.contains("demo_core_r1"), "{projects}");

    let ps: Value = serde_json::from_str(&home.ok(&["ps", "--json"])).unwrap();
    let row = &ps["data"][0];
    assert_eq!(row["kube_context"], "kind-stub", "{ps}");
    assert_eq!(row["containers"]["running"], 2, "{ps}");
    let health = home.ok(&["health", "demo/core"]);
    assert!(
        health.contains("db") && health.contains("healthy"),
        "{health}"
    );

    home.ok(&["down", "demo/core", "--volumes"]);
    let calls = home.calls();
    assert!(calls.iter().any(|c| c
        == "helm --kube-context kind-stub --namespace demo-core-r1 uninstall demo-core-r1 --ignore-not-found --wait"));
    assert!(calls.iter().any(|c| c
        == "kubectl --context kind-stub --namespace demo-core-r1 delete namespace demo-core-r1 --ignore-not-found --wait=true"));
}
