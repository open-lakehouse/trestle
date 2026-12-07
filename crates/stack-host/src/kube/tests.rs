//! A revision on the Kubernetes target, run on a kube context through a fake `kubectl` and
//! `helm`, beside a Compose instance on a fake engine.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use olai_stack_runtime::{FakeCall, FakeEngine, SecretProviders};
use olai_stack_state::{DB_FILE, Draft, Store};
use olai_stack_topology::manifest::EnvManifest;
use olai_stack_topology::{PlanCtx, Selection, TargetId};

use super::engine::parse_pods;
use super::*;
use crate::Error;
use crate::Host;
use crate::run::{DownOptions, StartOptions};
use crate::testing::{MemoryProvider, MemorySecrets, ok};
use crate::toolchain::{CommandOutput, System};

/// A machine with `kubectl`, `helm` and `kind` as the flags say, each answering its version.
#[derive(Clone, Copy)]
struct Tools {
    kubectl: bool,
    helm: bool,
    kind: bool,
}

const ALL: Tools = Tools {
    kubectl: true,
    helm: true,
    kind: true,
};

impl System for Tools {
    fn which(&self, name: &str) -> Option<PathBuf> {
        let on = match name {
            "kubectl" => self.kubectl,
            "helm" => self.helm,
            "kind" => self.kind,
            _ => false,
        };
        on.then(|| PathBuf::from(format!("/usr/local/bin/{name}")))
    }

    fn locate_neon(&self) -> Option<PathBuf> {
        None
    }

    fn run(&self, program: &Path, _args: &[&str]) -> io::Result<CommandOutput> {
        match program.file_name().and_then(|n| n.to_str()) {
            Some("kubectl") => ok(r#"{"clientVersion":{"gitVersion":"v1.37.0"}}"#),
            Some("helm") => ok("v4.3.2+g8346aaa"),
            Some("kind") => ok("kind v0.33.0 go1.27.0 darwin/arm64"),
            _ => ok(""),
        }
    }
}

const PODS: &str = r#"{"items":[
  {"metadata":{"name":"db-0","labels":{"app.kubernetes.io/component":"db"}},
   "status":{"phase":"Running","conditions":[{"type":"Ready","status":"True"}],
             "containerStatuses":[{"state":{"running":{}}}]}},
  {"metadata":{"name":"envoy-5c9d","labels":{"app.kubernetes.io/component":"envoy"}},
   "status":{"phase":"Running","conditions":[{"type":"Ready","status":"False"}],
             "containerStatuses":[{"state":{"running":{}}}]}},
  {"metadata":{"name":"old-envoy","deletionTimestamp":"2026-12-06T19:00:00Z","labels":{"app.kubernetes.io/component":"envoy"}},
   "status":{"phase":"Running","conditions":[{"type":"Ready","status":"True"}]}},
  {"metadata":{"name":"rustfs-init-x1","labels":{"app.kubernetes.io/component":"rustfs-init"}},
   "status":{"phase":"Succeeded",
             "containerStatuses":[{"state":{"terminated":{"exitCode":0}}}]}}
]}"#;

struct Fixture {
    _dir: tempfile::TempDir,
    store: Arc<Store>,
    engine: FakeEngine,
    kube: Arc<FakeKubeCli>,
    host: Host,
    /// An environment on the Kubernetes target.
    cluster: String,
    /// One on Compose.
    compose: String,
}

fn environment(
    store: &Store,
    ws: &olai_stack_state::WorkspaceId,
    name: &str,
    target: TargetId,
) -> String {
    let ctx = PlanCtx {
        target,
        ..PlanCtx::default()
    };
    let env = store
        .create_environment(
            ws,
            name,
            Draft::new(EnvManifest::new(Selection::modules(["postgres"]), ctx)),
        )
        .unwrap();
    store.commit_draft(&env.id).unwrap();
    env.id.0
}

fn fixture(tools: Tools) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(&dir.path().join(DB_FILE)).unwrap());
    let ws = store.create_workspace("local", false).unwrap();
    let cluster = environment(&store, &ws.id, "cluster", TargetId::kubernetes());
    let compose = environment(&store, &ws.id, "dev", TargetId::compose());
    let engine = FakeEngine::new();
    let kube = Arc::new(FakeKubeCli::new());
    kube.answer("config get-contexts", "kind-trestle\nprod\n");
    let keychain = Arc::new(MemorySecrets::default());
    let host = Host::builder(Arc::clone(&store), Arc::new(engine.clone()))
        .system(Arc::new(tools))
        .without_port_probe()
        .kube_cli(kube.clone())
        .secrets(
            keychain.clone(),
            SecretProviders::new().with(MemoryProvider(keychain)),
        )
        .build();
    Fixture {
        _dir: dir,
        store,
        engine,
        kube,
        host,
        cluster,
        compose,
    }
}

impl Fixture {
    async fn start_on(&self, context: &str) -> Result<crate::run::Started, Error> {
        let binding = KubeBinding::new(context);
        self.host
            .start(
                &self.cluster,
                StartOptions {
                    kube: Some(binding.clone()),
                    ..StartOptions::default()
                },
            )
            .await
    }

    fn instance_ids(&self, env: &str) -> Vec<String> {
        self.store
            .instances_of(&olai_stack_state::EnvironmentId(env.to_owned()))
            .unwrap()
            .into_iter()
            .map(|i| i.id.0)
            .collect()
    }
}

#[tokio::test]
async fn a_start_on_a_kube_context_installs_the_chart_and_records_the_binding() {
    let f = fixture(ALL);
    let started = f.start_on("kind-trestle").await.unwrap();
    assert!(
        started
            .notes
            .iter()
            .any(|n| n == "bound to kube context `kind-trestle` (namespace `local-cluster-r1`)"),
        "{:?}",
        started.notes
    );
    // Nothing went to Compose.
    assert!(
        !f.engine
            .calls()
            .iter()
            .any(|c| matches!(c, FakeCall::Up { .. }))
    );

    let calls = f.kube.calls();
    let apply = calls
        .iter()
        .find(|c| c.args.contains(&"apply".to_owned()))
        .expect("the namespace and Secret are applied");
    assert_eq!(
        apply.line(),
        "kubectl --context kind-trestle --namespace local-cluster-r1 apply --server-side \
         --force-conflicts --field-manager trestle -f -"
    );
    // The credentials go on stdin, in the launch Secret, never on a command line.
    let manifest: serde_json::Value =
        serde_json::from_str(apply.stdin.as_deref().unwrap()).unwrap();
    let secret = &manifest["items"][1];
    assert_eq!(secret["metadata"]["name"], "trestle-launch-env");
    let password = secret["stringData"]["TRESTLE_FILE_MODULES_POSTGRES_SECRETS_POSTGRES_PASSWORD"]
        .as_str()
        .expect("the Postgres password is in the Secret");
    assert!(calls.iter().all(|c| !c.line().contains(password)));
    assert!(!format!("{apply:?}").contains(password));

    let lines = f.kube.lines();
    let dir = f.host.runtime().dir(&olai_stack_state::InstanceId(
        f.instance_ids(&f.cluster)[0].clone(),
    ));
    let chart = dir.join("kubernetes");
    assert!(chart.join("Chart.yaml").is_file());
    assert!(
        !dir.join("kubernetes/launch.env").exists(),
        "no credential on disk"
    );
    assert!(lines.contains(&format!("helm dependency build {}", chart.display())));
    let upgrade = lines
        .iter()
        .find(|l| l.contains("upgrade --install"))
        .expect("an install");
    assert_eq!(
        upgrade,
        &format!(
            "helm --kube-context kind-trestle --namespace local-cluster-r1 upgrade --install \
             local-cluster-r1 {} --wait --wait-for-jobs --timeout 600s",
            chart.display()
        )
    );

    // A later start runs on the recorded context.
    f.host.stop_environment(&f.cluster).await.unwrap();
    f.host
        .start(&f.cluster, StartOptions::default())
        .await
        .unwrap();
    assert_eq!(
        f.kube
            .lines()
            .iter()
            .filter(|l| l.contains("upgrade --install"))
            .count(),
        2
    );
}

#[tokio::test]
async fn ps_and_down_go_to_the_cluster_and_compose_instances_stay_on_compose() {
    let f = fixture(ALL);
    f.kube.answer("get pods -o json", PODS);
    f.start_on("kind-trestle").await.unwrap();
    f.host
        .start(&f.compose, StartOptions::default())
        .await
        .unwrap();
    assert!(
        f.engine
            .calls()
            .iter()
            .any(|c| matches!(c, FakeCall::Up { .. }))
    );

    let mut all = f.store.instances().unwrap();
    all.sort_by_key(|i| i.revision);
    let summaries = f
        .host
        .instance_summaries(&crate::run::tests::ids_of(all))
        .await
        .unwrap();
    let cluster = summaries
        .iter()
        .find(|s| s.environment == "cluster")
        .unwrap();
    assert_eq!(cluster.kube_context.as_deref(), Some("kind-trestle"));
    assert_eq!(cluster.containers.get("running"), Some(&2));
    assert_eq!(cluster.containers.get("exited"), Some(&1));
    assert_eq!(cluster.containers.get("removing"), Some(&1));
    let dev = summaries.iter().find(|s| s.environment == "dev").unwrap();
    assert_eq!(dev.kube_context, None);

    let ids = f.instance_ids(&f.cluster);
    f.host
        .down(
            &ids,
            DownOptions {
                volumes: true,
                remove: false,
            },
        )
        .await
        .unwrap();
    let lines = f.kube.lines();
    assert!(
        lines.contains(
            &"helm --kube-context kind-trestle --namespace local-cluster-r1 uninstall \
          local-cluster-r1 --ignore-not-found --wait"
                .to_owned()
        )
    );
    assert!(
        lines.contains(
            &"kubectl --context kind-trestle --namespace local-cluster-r1 delete namespace \
          local-cluster-r1 --ignore-not-found --wait=true"
                .to_owned()
        )
    );
    assert!(
        !f.engine
            .calls()
            .iter()
            .any(|c| matches!(c, FakeCall::Down { .. }))
    );
}

#[tokio::test]
async fn a_revision_on_kubernetes_needs_a_context() {
    let f = fixture(ALL);
    let err = f
        .host
        .start(&f.cluster, StartOptions::default())
        .await
        .unwrap_err();
    assert_eq!(
        err,
        Error::NeedsKubeContext {
            env: "cluster".into()
        }
    );
    assert!(f.kube.calls().is_empty());
}

#[tokio::test]
async fn the_doctors_tools_gate_a_start() {
    let f = fixture(Tools {
        helm: false,
        kind: false,
        ..ALL
    });
    let Err(Error::Toolchain { problems }) = f.start_on("kind-trestle").await else {
        panic!("a start without helm and kind must fail")
    };
    assert_eq!(problems.len(), 2, "{problems:?}");
    assert!(
        problems[0].contains("`helm` is not installed"),
        "{problems:?}"
    );
    assert!(
        problems[1].contains("`kind` is not installed"),
        "{problems:?}"
    );
    assert!(!f.kube.lines().iter().any(|l| l.contains("upgrade")));

    // A real cluster's context doesn't need kind.
    let f = fixture(Tools { kind: false, ..ALL });
    f.start_on("prod").await.unwrap();
}

#[tokio::test]
async fn an_unknown_context_is_refused() {
    let f = fixture(ALL);
    let Err(Error::Toolchain { problems }) = f.start_on("kind-gone").await else {
        panic!("an unknown context must fail")
    };
    assert!(
        problems[0].contains("`kind-gone` isn't in the kubeconfig"),
        "{problems:?}"
    );
}

#[tokio::test]
async fn a_compose_revision_refuses_a_kube_context() {
    let f = fixture(ALL);
    let binding = KubeBinding::new("kind-trestle");
    let err = f
        .host
        .start(
            &f.compose,
            StartOptions {
                kube: Some(binding.clone()),
                ..StartOptions::default()
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&err, Error::Kubernetes { message } if message.contains("runs on `compose`")),
        "{err}"
    );
}

#[tokio::test]
async fn a_plan_that_reaches_the_host_runs_only_on_kind() {
    let f = fixture(ALL);
    let env = olai_stack_state::EnvironmentId(f.cluster.clone());
    let mut draft = f.store.environment(&env).unwrap().draft;
    draft.manifest.context.kubernetes.host_access = true;
    f.store.update_draft(&env, &draft).unwrap();
    f.store.commit_draft(&env).unwrap();
    let Err(Error::Toolchain { problems }) = f.start_on("prod").await else {
        panic!("host access on a real cluster must fail")
    };
    assert!(
        problems[0].contains("only a kind cluster maps in"),
        "{problems:?}"
    );
    f.start_on("kind-trestle").await.unwrap();
}

#[test]
fn pods_parse_into_services() {
    let rows = parse_pods(PODS).unwrap();
    let by = |s: &str| rows.iter().find(|r| r.service == s).unwrap();
    assert!(by("db").is_ready());
    assert_eq!(by("envoy").health, olai_stack_runtime::Health::Starting);
    assert_eq!(by("rustfs-init").state, olai_stack_runtime::State::Exited);
    assert_eq!(by("rustfs-init").exit_code, 0);
    let old = rows.iter().find(|r| r.container == "old-envoy").unwrap();
    assert_eq!(old.state, olai_stack_runtime::State::Removing);
    assert!(parse_pods(r#"{"items":[]}"#).unwrap().is_empty());
}

#[test]
fn bindings_name_their_namespace() {
    let binding = KubeBinding::new("kind-trestle");
    assert!(binding.is_kind());
    assert_eq!(binding.namespace_for("local_dev_r3"), "local-dev-r3");
    let pinned = KubeBinding {
        namespace: Some("team".into()),
        ..KubeBinding::new("prod")
    };
    assert!(!pinned.is_kind());
    assert_eq!(pinned.namespace_for("local_dev_r3"), "team");
    let json = serde_json::to_value(&binding).unwrap();
    assert_eq!(json, serde_json::json!({"context": "kind-trestle"}));
}
