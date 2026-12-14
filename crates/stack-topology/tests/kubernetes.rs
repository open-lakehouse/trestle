//! The Kubernetes deploy target: the local core renders as one umbrella Helm chart, modules
//! without a Kubernetes rendering are refused, a host-placed service needs a cluster that maps
//! the host in, and hosted resources plan the same as from compose.

use std::sync::Arc;

use olai_stack_topology::{
    Catalog, DataModule, Endpoint, HostedConnection, HostedResource, HostedVendor, ModuleId,
    Placement, Plan, PlanCtx, PlanError, Provides, RenderSpec, Rewrite, Role, RouteIntent, Scheme,
    Secrets, Selection, ServiceSpec, TargetId, Vantage, baseline_catalog,
};

const CORE: [&str; 4] = ["postgres", "rustfs", "unity-catalog-rs", "mlflow"];

fn ctx(target: TargetId) -> PlanCtx {
    PlanCtx {
        env_name: "k8s".into(),
        target,
        ..PlanCtx::default()
    }
}

fn plan_core(target: TargetId) -> Plan {
    baseline_catalog()
        .plan(&Selection::modules(CORE), &ctx(target))
        .expect("the local core plans")
}

fn file<'a>(out: &'a olai_stack_topology::MaterializedOutput, path: &str) -> &'a str {
    &out.files
        .iter()
        .find(|f| f.path == path)
        .unwrap_or_else(|| panic!("no {path} in {:?}", paths(out)))
        .contents
}

fn paths(out: &olai_stack_topology::MaterializedOutput) -> Vec<&str> {
    out.files.iter().map(|f| f.path.as_str()).collect()
}

#[test]
fn kubernetes_is_a_builtin_target() {
    let target = olai_stack_topology::target::builtin(&TargetId::kubernetes()).unwrap();
    assert_eq!(target.display_name(), "Kubernetes (Helm)");
    assert_eq!(TargetId::kubernetes().as_str(), TargetId::KUBERNETES);
}

#[test]
fn the_core_renders_one_umbrella_chart() {
    let out = plan_core(TargetId::kubernetes()).materialize().unwrap();
    let all = paths(&out);
    assert!(!all.iter().any(|p| p.ends_with("compose.yaml")), "{all:?}");
    assert!(!all.iter().any(|p| p.starts_with("modules/")), "{all:?}");

    let chart = file(&out, "kubernetes/Chart.yaml");
    // RustFS runs on its upstream chart; the rest on trestle's workload chart, in `charts/`.
    assert!(
        chart.contains("  - name: rustfs\n    version: 1.0.6\n    repository: https://charts.rustfs.com\n    alias: rustfs\n"),
        "{chart}"
    );
    for alias in [
        "envoy",
        "postgres",
        "unity-catalog-rs",
        "mlflow",
        "rustfs-workload",
    ] {
        assert!(
            chart.contains(&format!(
                "  - name: workload\n    version: 0.1.0\n    alias: {alias}\n"
            )),
            "{alias}: {chart}"
        );
    }
    assert!(all.contains(&"kubernetes/charts/workload/templates/services.yaml"));

    let values = file(&out, "kubernetes/values.yaml");
    let parsed: serde_yaml::Value = serde_yaml::from_str(values).expect("values are YAML");
    let trestle = &parsed["global"]["trestle"];
    assert_eq!(trestle["ports"]["db"], 5432);
    assert_eq!(trestle["ports"]["unitycatalog"], 8080);
    // The gateway's bootstrap and every config file are ConfigMaps, beside the chart.
    assert_eq!(
        trestle["configs"]["envoy/envoy.yaml"],
        "trestle-envoy-envoy-yaml"
    );
    assert!(file(&out, "kubernetes/files/envoy/envoy.yaml").contains("static_resources"));
    assert!(all.contains(&"kubernetes/files/postgres/init-databases.sh"));
    // Envoy reaches its upstreams at their Service names, the compose names.
    assert!(file(&out, "kubernetes/files/envoy/envoy.yaml").contains("address: mlflow"));
}

#[test]
fn every_credential_is_in_the_launch_secret_only() {
    let out = plan_core(TargetId::kubernetes()).materialize().unwrap();
    let sensitive: Vec<&str> = out
        .files
        .iter()
        .filter(|f| f.sensitive)
        .map(|f| f.path.as_str())
        .collect();
    assert_eq!(sensitive, ["kubernetes/launch.env"]);
    let launch = file(&out, "kubernetes/launch.env");
    assert!(launch.contains("TRESTLE_ENV_UNITY_CATALOG_RS_UNITYCATALOG_ENV_DATABASE_URL="));
    assert!(launch.contains("TRESTLE_FILE_MODULES_POSTGRES_SECRETS_POSTGRES_PASSWORD="));
    // The values only name the Secret's keys.
    let values = file(&out, "kubernetes/values.yaml");
    assert!(!values.contains("rustfs-root-secret"), "{values}");
    assert!(file(&out, ".gitignore").contains("kubernetes/launch.env"));

    // A runtime takes them into its launch environment, and writes no credential.
    let (out, env) = out.into_launch_env().unwrap();
    assert!(out.files.iter().all(|f| !f.sensitive));
    assert!(!paths(&out).contains(&"kubernetes/launch.env"));
    assert!(
        env.vars()
            .contains_key("TRESTLE_ENV_POSTGRES_DB_ENV_POSTGRES_USER")
    );
}

#[test]
fn unity_catalog_seals_under_a_minted_kek_without_a_secret_server() {
    let plan = plan_core(TargetId::kubernetes());
    assert!(plan.egress.is_none(), "no secret server in the cluster");
    assert!(
        !plan
            .graph
            .nodes
            .iter()
            .any(|m| m.id().as_str() == "egress-gateway")
    );
    let kek = plan
        .declared_secrets()
        .into_iter()
        .find(|s| s.name == "UC_SERVER_KEK")
        .expect("UC_SERVER_KEK is declared");
    assert!(kek.required && kek.minted);
    let out = plan.materialize().unwrap();
    let config = file(&out, "kubernetes/files/unity-catalog-rs/config.yaml");
    assert!(config.contains("key: { env: UC_SERVER_KEK }"), "{config}");
    assert!(!config.contains("key_service"), "{config}");

    // In compose it keeps the key service.
    let compose = plan_core(TargetId::compose());
    assert!(compose.egress.is_some());
    assert!(
        !compose
            .declared_secrets()
            .iter()
            .any(|s| s.name == "UC_SERVER_KEK")
    );
}

#[test]
fn in_cluster_callers_reach_services_by_their_service_names() {
    let plan = plan_core(TargetId::kubernetes());
    let uc = plan.service(&ModuleId::from("unity-catalog-rs")).unwrap();
    let url = uc.address_direct(Vantage::Container, "rest").unwrap();
    assert_eq!(url.host_str(), Some("unitycatalog"), "{url}");
    assert_eq!(url.port(), Some(8080), "{url}");
    let compose = plan_core(TargetId::compose());
    let compose_url = compose
        .service(&ModuleId::from("unity-catalog-rs"))
        .unwrap()
        .address_direct(Vantage::Container, "rest")
        .unwrap();
    assert_eq!(url, compose_url);
}

#[test]
fn a_module_without_a_kubernetes_rendering_is_refused() {
    let err = baseline_catalog()
        .plan(
            &Selection::modules(["postgres", "jaeger"]),
            &ctx(TargetId::kubernetes()),
        )
        .unwrap_err();
    assert!(
        matches!(&err, PlanError::UnsupportedOnTarget { module, target }
            if module.as_str() == "jaeger" && target == &TargetId::kubernetes()),
        "{err}"
    );
}

/// A module whose one service runs on the host, rendered for both targets.
fn host_app() -> Arc<DataModule> {
    let spec = RenderSpec {
        fragment: String::new(),
        files: vec![],
    };
    Arc::new(DataModule {
        id: ModuleId::from("host-app"),
        model: None,
        display_name: None,
        summary: None,
        category: None,
        provider_of: None,
        requires: vec![],
        conflicts_with: vec![],
        needs: vec![],
        service_specs: vec![ServiceSpec {
            name: "host-app".into(),
            role: Role::new("app"),
            placement: Placement::Host,
            endpoints: vec![Endpoint {
                id: "http".into(),
                scheme: Scheme::Http,
                internal_port: 8181,
                host_port: Some(8181),
                intent: RouteIntent::Internal,
                path: String::new(),
                mount_prefix: None,
                rewrite: Rewrite::Inherit,
                route: Default::default(),
                shared_host: None,
            }],
            depends_on: vec![],
            base_path: String::new(),
        }],
        provides: Provides::default(),
        knobs: vec![],
        renders: [
            (TargetId::compose(), spec.clone()),
            (TargetId::kubernetes(), spec),
        ]
        .into(),
    })
}

#[test]
fn a_host_placed_service_needs_a_cluster_that_maps_the_host_in() {
    let mut catalog: Catalog = baseline_catalog();
    catalog.insert(host_app());
    let selection = Selection::modules(["host-app"]);
    let err = catalog
        .plan(&selection, &ctx(TargetId::kubernetes()))
        .unwrap_err();
    assert!(
        matches!(&err, PlanError::HostUnreachable { module, service, .. }
            if module.as_str() == "host-app" && service == "host-app"),
        "{err}"
    );
    assert!(err.to_string().contains("host_access = true"), "{err}");

    let mut allowed = ctx(TargetId::kubernetes());
    allowed.kubernetes.host_access = true;
    let plan = catalog.plan(&selection, &allowed).unwrap();
    let url = plan
        .service(&ModuleId::from("host-app"))
        .unwrap()
        .address_direct(Vantage::Container, "http")
        .unwrap();
    assert_eq!(url.as_str(), "http://host.docker.internal:8181/");
    // Compose reaches the host as it always has.
    assert!(catalog.plan(&selection, &ctx(TargetId::compose())).is_ok());
}

#[test]
fn the_kubernetes_context_round_trips_through_toml() {
    let mut ctx = ctx(TargetId::kubernetes());
    let plain = toml::to_string(&ctx).unwrap();
    assert!(!plain.contains("[kubernetes]"), "{plain}");
    ctx.kubernetes.host_access = true;
    let text = toml::to_string(&ctx).unwrap();
    assert!(text.contains("[kubernetes]\nhost_access = true"), "{text}");
    let back: PlanCtx = toml::from_str(&text).unwrap();
    assert!(back.kubernetes.host_access);
}

/// The core on a Neon branch's Postgres.
fn on_neon() -> Selection {
    let mut selection = Selection::modules(["hosted-postgres", "rustfs", "unity-catalog-rs"]);
    selection.hosted.insert(
        ModuleId::from("hosted-postgres"),
        HostedResource {
            cloud: None,
            site: None,
            vendor: Some(HostedVendor::Neon),
            connection: HostedConnection::Postgres {
                host: "${PGHOST}".into(),
                port: 5432,
                database: "{name}".into(),
                username: "${PGUSER}".into(),
                password: "${PGPASSWORD}".into(),
                ssl_mode: None,
            },
        },
    );
    selection
}

#[test]
fn neon_hosted_postgres_from_a_cluster_plans_as_from_compose() {
    let catalog = baseline_catalog();
    let secrets: Secrets = [
        ("PGHOST", "ep-example.neon.tech"),
        ("PGUSER", "owner"),
        ("PGPASSWORD", "pg-secret"),
    ]
    .into_iter()
    .collect();
    let plan = |target| {
        let mut ctx = ctx(target);
        ctx.secrets = Some(secrets.clone());
        catalog.plan(&on_neon(), &ctx).unwrap()
    };
    let (kube, compose) = (plan(TargetId::kubernetes()), plan(TargetId::compose()));
    assert_eq!(kube.neon_requirements(), compose.neon_requirements());
    assert!(!kube.neon_requirements().databases.is_empty());

    // The chart runs nothing for the hosted database (its deploy step's script is the same as
    // compose's), and its resolved password stays in the Secret.
    let out = kube.materialize().unwrap();
    assert!(
        !paths(&out)
            .iter()
            .any(|p| p.starts_with("kubernetes/") && p.contains("hosted-postgres"))
    );
    assert!(!file(&out, "kubernetes/Chart.yaml").contains("alias: hosted-postgres"));
    assert!(!file(&out, "kubernetes/values.yaml").contains("pg-secret"));
    assert!(file(&out, "kubernetes/launch.env").contains("pg-secret"));
}
