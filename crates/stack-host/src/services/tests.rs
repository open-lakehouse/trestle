use std::sync::Arc;

use olai_stack_runtime::{FakeEngine, SecretProviders};
use olai_stack_state::{DB_FILE, Draft, EnvironmentId, InstanceId, SourceBinding, Store};
use olai_stack_topology::manifest::EnvManifest;
use olai_stack_topology::{PlanCtx, Selection, SiteId, Vantage, baseline_selection};

use super::*;
use crate::run::{START_TIMEOUT, StartOptions};
use crate::testing::{MemoryProvider, MemorySecrets};

struct Fixture {
    _dir: tempfile::TempDir,
    store: Arc<Store>,
    engine: FakeEngine,
    host: Host,
    dev: String,
}

/// Workspace `local` with environment `dev` on the baseline plus `modules` (a Unity Catalog
/// among them in place of the baseline's), committed, on a fake engine.
fn fixture(modules: &[&str]) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(&dir.path().join(DB_FILE)).unwrap());
    let ws = store.create_workspace("local", false).unwrap();
    let mut selection: Selection = baseline_selection();
    for m in modules {
        // An environment runs one Unity Catalog: a named one replaces the baseline's.
        if m.starts_with("unity-catalog") {
            selection
                .modules
                .retain(|x| !x.as_str().starts_with("unity-catalog"));
        }
        selection.modules.push((*m).into());
    }
    let env = store
        .create_environment(
            &ws.id,
            "dev",
            Draft::new(EnvManifest::new(selection, PlanCtx::default())),
        )
        .unwrap();
    store.commit_draft(&env.id).unwrap();
    let keychain = Arc::new(MemorySecrets::default());
    let engine = FakeEngine::new();
    let host = Host::builder(Arc::clone(&store), Arc::new(engine.clone()))
        .without_port_probe()
        .start_timeout(START_TIMEOUT)
        .secrets(
            keychain.clone(),
            SecretProviders::new().with(MemoryProvider(keychain)),
        )
        .build();
    Fixture {
        _dir: dir,
        store,
        engine,
        host,
        dev: env.id.0,
    }
}

impl Fixture {
    async fn start(&self) -> String {
        self.host
            .start(&self.dev, StartOptions::default())
            .await
            .unwrap()
            .status
            .id
    }
}

fn at<'a>(roots: &'a [ServiceRoot], key: &str) -> &'a str {
    roots
        .iter()
        .find(|r| r.key == key)
        .map(|r| r.url.as_str())
        .unwrap_or_else(|| panic!("no `{key}` in {roots:?}"))
}

#[tokio::test]
async fn a_running_instance_binds_each_service_at_its_own_root_on_the_gateway() {
    let f = fixture(&["headwaters"]);
    let id = f.start().await;
    let roots = f.host.service_roots(&id, &Vantage::Host).unwrap();
    // By the API it serves, at the gateway root: its clients send their own paths.
    assert_eq!(at(&roots, "unity-catalog"), "http://localhost:9080/");
    // headwaters serves itself under /lineage behind the gateway: that's its root.
    assert_eq!(at(&roots, "headwaters"), "http://localhost:9080/lineage/");
    // RustFS has its own (S3) listener.
    let rustfs = at(&roots, "rustfs");
    assert!(
        rustfs.starts_with("http://localhost:") && rustfs != "http://localhost:9080/",
        "{roots:?}"
    );
    let mut keys: Vec<&str> = roots.iter().map(|r| r.key.as_str()).collect();
    let sorted = {
        let mut k = keys.clone();
        k.sort();
        k
    };
    assert_eq!(keys, sorted);
    keys.dedup();
    assert_eq!(keys.len(), roots.len());

    // The directory binds them all as local (no branch, so no functions).
    let dir = f.host.directory(&id, &Vantage::Host).await.unwrap();
    assert_eq!(dir.list().len(), roots.len());
    assert!(dir.list().iter().all(|s| s.placement == Placement::Local));
    assert_eq!(
        dir.resolve("unity-catalog").unwrap().base_url.as_str(),
        "http://localhost:9080/"
    );
}

#[tokio::test]
async fn a_container_reaches_the_gateway_by_its_service_name() {
    let f = fixture(&["headwaters"]);
    let id = f.start().await;
    let roots = f.host.service_roots(&id, &Vantage::Container).unwrap();
    let internal = PlanCtx::default().gateway_internal_port;
    assert_eq!(
        at(&roots, "unity-catalog"),
        format!("http://envoy:{internal}/")
    );
    assert_eq!(
        at(&roots, "headwaters"),
        format!("http://envoy:{internal}/lineage/")
    );
    assert!(
        at(&roots, "rustfs").starts_with("http://envoy:"),
        "{roots:?}"
    );
}

#[tokio::test]
async fn a_remote_caller_reaches_no_local_service() {
    let f = fixture(&[]);
    let id = f.start().await;
    let remote = Vantage::Remote {
        site: SiteId {
            cloud: "neon".into(),
            name: None,
        },
    };
    assert!(f.host.service_roots(&id, &remote).unwrap().is_empty());
    assert!(
        f.host
            .directory(&id, &remote)
            .await
            .unwrap()
            .list()
            .is_empty()
    );
}

#[tokio::test]
async fn an_instance_without_a_slot_has_no_roots_and_gets_none() {
    let f = fixture(&[]);
    let env = EnvironmentId(f.dev.clone());
    let instance = f.store.create_instance(&env, 1).unwrap();
    assert_eq!(instance.slot, None);
    assert!(
        f.host
            .service_roots(&instance.id.0, &Vantage::Host)
            .unwrap()
            .is_empty()
    );
    assert!(f.host.service_uis(&instance.id.0).unwrap().is_empty());
    // Asking leased nothing.
    assert_eq!(f.store.instance(&instance.id).unwrap().slot, None);
}

#[tokio::test]
async fn an_instance_on_a_kube_context_has_no_local_roots() {
    let f = fixture(&[]);
    let id = f.start().await;
    f.store
        .set_sources(
            &InstanceId(id.clone()),
            &[SourceBinding {
                name: crate::kube::SOURCE.into(),
                config: serde_json::to_value(crate::kube::KubeBinding::new("kind-dev")).unwrap(),
            }],
        )
        .unwrap();
    assert!(
        f.host
            .service_roots(&id, &Vantage::Host)
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn service_uis_open_on_the_instance_s_own_host_name() {
    let f = fixture(&["mlflow", "jaeger", "omnigent"]);
    let id = f.start().await;
    let uis = f.host.service_uis(&id).unwrap();
    let url = |key: &str| {
        uis.iter()
            .find(|u| u.key == key)
            .map(|u| u.url.clone())
            .unwrap_or_else(|| panic!("no `{key}` UI in {uis:?}"))
    };
    assert_eq!(url("mlflow"), "http://local-dev-r1.localhost:9080/mlflow/");
    assert_eq!(
        url("omnigent"),
        "http://local-dev-r1.localhost:9080/omnigent/"
    );
    assert!(
        url("jaeger").starts_with("http://local-dev-r1.localhost:"),
        "{uis:?}"
    );
    // A service with no UI endpoint isn't listed.
    assert!(uis.iter().all(|u| u.key != "rustfs"), "{uis:?}");
}

/// Omnigent under its base path, and `uc-mcp`, which has none, at the gateway root, where an
/// agent's `/uc-mcp/mcp` lands on its endpoint. Omnigent trusts only the `Origin`s on its
/// allowlist for uploads and WebSockets: its UI's, on the instance's host name, must be on it.
#[tokio::test]
async fn the_agent_services_are_bound_where_an_agent_reaches_them() {
    let f = fixture(&["unity-catalog-rs", "mlflow", "omnigent", "uc-mcp"]);
    let id = f.start().await;
    let roots = f.host.service_roots(&id, &Vantage::Host).unwrap();
    assert_eq!(at(&roots, "omnigent"), "http://localhost:9080/omnigent/");
    let uc_mcp = reqwest::Url::parse(at(&roots, "uc-mcp")).unwrap();
    assert_eq!(uc_mcp.as_str(), "http://localhost:9080/");
    #[cfg(feature = "proxy")]
    assert_eq!(
        crate::services::join_under(&uc_mcp, "/uc-mcp/mcp")
            .unwrap()
            .as_str(),
        "http://localhost:9080/uc-mcp/mcp"
    );

    let ui = f
        .host
        .service_uis(&id)
        .unwrap()
        .into_iter()
        .find(|ui| ui.key == "omnigent")
        .expect("an Omnigent UI");
    let ui = reqwest::Url::parse(&ui.url).unwrap();
    assert!(ui.host_str().unwrap().ends_with(".localhost"), "{ui}");
    let dir = f
        .engine
        .calls()
        .into_iter()
        .find_map(|c| match c {
            olai_stack_runtime::FakeCall::Up { dir, .. } => Some(dir),
            _ => None,
        })
        .expect("an up");
    let fragment = std::fs::read_to_string(dir.join("modules/omnigent/compose.yaml")).unwrap();
    let allowed = fragment
        .lines()
        .find_map(|l| l.trim().strip_prefix("OMNIGENT_WS_ALLOWED_ORIGINS:"))
        .unwrap_or_else(|| panic!("no origin allowlist: {fragment}"))
        .trim()
        .trim_matches('"');
    let port = ui.port_or_known_default().unwrap();
    assert_eq!(allowed, format!("http://*.localhost:{port}"), "{fragment}");
}

#[tokio::test]
async fn the_front_end_chooses_which_service_uis_are_listed() {
    let f = fixture(&["mlflow", "jaeger", "omnigent"]);
    let id = f.start().await;
    let keep: crate::ServiceUiFilter = Arc::new(|key: &str| key != "jaeger");
    let host = Host {
        service_uis: Some(keep),
        ..f.host.clone()
    };
    let keys: Vec<String> = host
        .service_uis(&id)
        .unwrap()
        .into_iter()
        .map(|u| u.key)
        .collect();
    assert_eq!(keys, ["mlflow", "omnigent"]);
}

#[test]
fn dns_labels() {
    assert_eq!(dns_label("local-dev-r1"), "local-dev-r1");
    assert_eq!(dns_label("My_WS-dev-r2"), "my-ws-dev-r2");
    assert_eq!(dns_label("--"), "trestle");
    let long = dns_label(&format!("{}-x", "a".repeat(62)));
    assert_eq!(long.len(), 62, "no trailing dash: {long}");
}
