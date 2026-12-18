//! A module's [`ServiceSpec`](olai_stack_topology::ServiceSpec)s plus its declared
//! [`helpers`](olai_stack_topology::Provides::helpers) name every container its compose fragment
//! renders, so an export can list them from the plan without reading generated YAML.

use std::collections::{BTreeMap, BTreeSet};

use olai_stack_topology::{Catalog, PlanCtx, Selection, baseline_catalog};

mod support;

fn selections() -> Vec<Selection> {
    let everything = Selection::modules([
        "envoy",
        "authelia",
        "opa",
        "postgres",
        "rustfs",
        "mlflow",
        "unity-catalog-oss",
        "jaeger",
        "headwaters",
        "omnigent",
        "marimo",
        "puppygraph",
        "rivers",
    ]);
    let azure = Selection::modules([
        "envoy",
        "postgres",
        "azurite",
        "unity-catalog-oss",
        "mlflow",
    ]);
    let bare_store = Selection::modules(["envoy", "rustfs"]);
    // MinIO AIStor in place of RustFS (it can't serve PuppyGraph, so not in `everything`).
    let aistor = Selection::modules(["envoy", "postgres", "minio-aistor", "unity-catalog-oss"]);
    // RustFS emulating AWS, with its STS shim.
    let mut emulated_store = Selection::modules(["envoy", "rustfs"]);
    emulated_store.knob_overrides.insert(
        "rustfs".into(),
        [("emulate_aws".to_string(), "true".to_string())].into(),
    );
    // The other Unity Catalog implementation (one per environment).
    let uc_rs = Selection::modules(["envoy", "postgres", "unity-catalog-rs", "mlflow", "uc-mcp"]);
    let mut mounts = Selection::modules(["unity-catalog-oss"]);
    mounts.knob_overrides.insert(
        "unity-catalog-oss".into(),
        [
            ("extra_mounts".to_string(), "./data:/data".to_string()),
            ("writable_mounts".to_string(), "/data".to_string()),
        ]
        .into(),
    );
    // The egress gateway, with a route for Omnigent.
    let mut egress = Selection::modules(["omnigent"]);
    egress.knob_overrides.insert(
        "omnigent".into(),
        [("upstream".to_string(), "keys".to_string())].into(),
    );
    egress.egress.routes = vec![olai_stack_topology::EgressRoute {
        name: "search".into(),
        function: None,
        upstream: Some("https://api.search.example.com".into()),
        path: "/".into(),
        consumers: vec!["omnigent".into()],
        credential: olai_stack_topology::InjectedCredential::Bearer {
            secret: "SEARCH_API_KEY".into(),
        },
        mcp: None,
    }];
    // The decision point Unity Catalog (Rust) asks, next to the gateway's engine.
    let mut pdp = Selection::modules(["envoy", "postgres", "unity-catalog-rs"]);
    pdp.platform.set(
        olai_stack_topology::PlatformFeature::Identity,
        Some(olai_stack_topology::FeatureChoice::Default),
    );
    pdp.platform.set(
        olai_stack_topology::PlatformFeature::Policy,
        Some(olai_stack_topology::FeatureChoice::Provider(
            "olai-pdp".into(),
        )),
    );
    // Unity Catalog (Java) authorizing its callers: Neon Auth's sign-in, OPA's decisions.
    let uc_authorized: Selection = toml::from_str(
        r#"
        modules = ["envoy", "postgres", "rustfs", "unity-catalog-oss", "headwaters"]

        [platform]
        identity = "neon-auth"
        policy = "opa"

        [hosted.headwaters]
        vendor = "neon-function"
        connection = { kind = "function" }
        "#,
    )
    .unwrap();
    vec![
        everything,
        aistor,
        azure,
        bare_store,
        emulated_store,
        uc_rs,
        mounts,
        egress,
        pdp,
        uc_authorized,
    ]
}

/// What `selection` plans against: a function it hosts deploys from the release the tests pin.
fn ctx_for(selection: &Selection, catalog: &Catalog) -> PlanCtx {
    if selection.hosted.is_empty() {
        PlanCtx::default()
    } else {
        support::on_release(PlanCtx::default(), selection, catalog)
    }
}

fn rendered_services(fragment: &str) -> BTreeSet<String> {
    let yaml: serde_yaml::Value = serde_yaml::from_str(fragment).expect("fragment is YAML");
    yaml["services"]
        .as_mapping()
        .into_iter()
        .flat_map(|m| m.keys())
        .map(|k| k.as_str().expect("service names are strings").to_string())
        .collect()
}

#[test]
fn every_rendered_container_is_a_service_or_a_declared_helper() {
    let catalog = baseline_catalog();
    let mut helpers_seen: BTreeSet<String> = BTreeSet::new();
    for selection in selections() {
        let plan = catalog
            .plan(&selection, &ctx_for(&selection, &catalog))
            .unwrap();
        let out = plan.materialize().unwrap();
        for module in &plan.graph.nodes {
            let id = module.id();
            let path = format!("modules/{id}/compose.yaml");
            let Some(file) = out.files.iter().find(|f| f.path == path) else {
                continue;
            };
            let rendered = rendered_services(&file.contents);
            let services: BTreeSet<String> = plan
                .services
                .get(id)
                .into_iter()
                .flatten()
                .map(|s| s.name.clone())
                .collect();
            let helpers: BTreeSet<String> = module
                .provides()
                .helpers
                .iter()
                .map(|h| h.name.clone())
                .collect();
            let undeclared: Vec<_> = rendered
                .iter()
                .filter(|n| !services.contains(*n) && !helpers.contains(*n))
                .collect();
            assert!(
                undeclared.is_empty(),
                "{id} renders undeclared {undeclared:?}"
            );
            assert!(
                services.is_subset(&rendered),
                "{id}: services {services:?} not all rendered in {rendered:?}"
            );
            helpers_seen.extend(rendered.intersection(&helpers).cloned());
        }
    }
    // A declaration no selection renders is stale (or the selections above need widening).
    let declared: BTreeMap<String, String> = catalog
        .modules()
        .iter()
        .flat_map(|m| {
            m.provides()
                .helpers
                .iter()
                .map(|h| (h.name.clone(), m.id().to_string()))
        })
        .collect();
    for (helper, module) in declared {
        assert!(
            helpers_seen.contains(&helper),
            "{module} declares helper `{helper}`, which no tested selection renders"
        );
    }
}

/// Long-running services (`restart: unless-stopped`) with nothing to probe: a worker with no
/// listener of its own, and the secret server (a distroless image, serving only Unix sockets;
/// the egress gateway's own readiness covers it).
const UNPROBED: &[&str] = &["omnigent-host", "secret-server"];

#[test]
fn every_long_running_service_has_a_health_check() {
    let catalog = baseline_catalog();
    for selection in selections() {
        let plan = catalog
            .plan(&selection, &ctx_for(&selection, &catalog))
            .unwrap();
        for file in plan.materialize().unwrap().files {
            if !file.path.ends_with("compose.yaml") {
                continue;
            }
            let yaml: serde_yaml::Value = serde_yaml::from_str(&file.contents).unwrap();
            let Some(services) = yaml["services"].as_mapping() else {
                continue;
            };
            for (name, service) in services {
                let name = name.as_str().unwrap();
                // One-shots (`restart: "no"` / `on-failure`) are gated on their exit instead.
                if service["restart"].as_str() != Some("unless-stopped") {
                    continue;
                }
                assert_eq!(
                    service["healthcheck"]["test"].is_sequence(),
                    !UNPROBED.contains(&name),
                    "{}: `{name}` health check (or a stale UNPROBED entry)",
                    file.path
                );
            }
        }
    }
}
