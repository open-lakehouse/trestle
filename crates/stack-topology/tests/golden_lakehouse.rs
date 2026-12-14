//! End-to-end planner validation against the inlined baseline catalog.
//!
//! This is the acceptance test for the module + planner layer: planning the default
//! lakehouse selection must re-derive — purely by rule — the gateway routes the
//! trestle `local-stack-*` components hand-author today. It also pins the two
//! behaviours the planner exists to guarantee: a real prefix collision fails loudly,
//! and the plan is deterministic regardless of selection order.

use std::sync::Arc;

use olai_stack_topology::{
    Catalog, DataModule, Endpoint, GatewayRoute, Module, ModuleId, Placement, PlanCtx, PlanError,
    Provides, RenderSpec, Rewrite, Role, RouteIntent, Scheme, Selection, ServiceSpec, Vantage,
    baseline_catalog,
};

/// The always-on + common lakehouse modules.
fn default_selection() -> Selection {
    Selection::modules(["envoy", "postgres", "rustfs", "mlflow", "unity-catalog-oss"])
}

fn route<'a>(routes: &'a [GatewayRoute], prefix: &str) -> &'a GatewayRoute {
    routes
        .iter()
        .find(|r| r.prefix == prefix)
        .unwrap_or_else(|| panic!("expected a gateway route for `{prefix}`"))
}

#[test]
fn default_lakehouse_rederives_the_working_gateway_routes() {
    let p = baseline_catalog()
        .plan(&default_selection(), &PlanCtx::default())
        .expect("default lakehouse should plan cleanly");

    // The shared listener is the gateway's host-published port.
    let shared = &p.gateway.listeners[0];
    assert_eq!(shared.host_port, 9080);
    assert_eq!(shared.internal_port, 10000);
    let routes = &shared.routes;

    // MLflow tracking API: Databricks-shaped client path, rewritten under /mlflow.
    let tracking = route(routes, "/api/2.0/mlflow");
    assert_eq!(tracking.cluster, "mlflow");
    assert_eq!(tracking.rewrite.as_deref(), Some("/mlflow/api/2.0/mlflow"));

    // MLflow OTel: Databricks-shaped mount, rewritten onto MLflow's `/mlflow/v1/traces`.
    assert_eq!(
        route(routes, "/api/2.0/otel").rewrite.as_deref(),
        Some("/mlflow")
    );

    // MLflow AI Gateway: `/ai-gateway/…` reaches MLflow's gateway router under its base path.
    let ai = route(routes, "/ai-gateway");
    assert_eq!(ai.cluster, "mlflow");
    assert_eq!(ai.rewrite.as_deref(), Some("/mlflow/gateway"));

    // MLflow UI: served at its base path, no rewrite.
    let ui = route(routes, "/mlflow");
    assert_eq!(ui.cluster, "mlflow");
    assert_eq!(ui.rewrite, None);

    // Unity Catalog REST: served at root → no rewrite; plus its short alias.
    let uc = route(routes, "/api/2.1/unity-catalog");
    assert_eq!(uc.cluster, "unitycatalog");
    assert_eq!(uc.rewrite, None);
    assert_eq!(route(routes, "/unity-catalog").cluster, "unitycatalog");

    // Routes are ordered most-specific-first (Envoy match priority).
    let lens: Vec<usize> = routes.iter().map(|r| r.prefix.len()).collect();
    let mut by_len = lens.clone();
    by_len.sort_by(|a, b| b.cmp(a));
    assert_eq!(lens, by_len, "routes must be longest-prefix-first");

    // Clusters are synthesized from each service's placement + port.
    let mlflow = p
        .gateway
        .clusters
        .iter()
        .find(|c| c.name == "mlflow")
        .unwrap();
    assert_eq!((mlflow.host.as_str(), mlflow.port), ("mlflow", 5000));

    // The UI's chosen base path is injected back for the module's render.
    assert_eq!(
        p.injected
            .get(&ModuleId::from("mlflow"))
            .and_then(|e| e.get("BASE_PATH")),
        Some("/mlflow")
    );

    // The head file includes every module, in dependency order (deps before
    // dependents): postgres/rustfs/envoy precede mlflow and unitycatalog.
    let arts = olai_stack_topology::render_all(&p).unwrap();
    let order: Vec<&str> = arts
        .head
        .includes
        .iter()
        .map(|i| i.module.as_str())
        .collect();
    let pos = |id: &str| order.iter().position(|x| *x == id).unwrap();
    assert!(pos("postgres") < pos("mlflow"));
    assert!(pos("envoy") < pos("unity-catalog-oss"));
}

#[test]
fn real_prefix_collision_fails_loudly() {
    // Two modules whose Api endpoints both claim `/api` with nothing to distinguish
    // them — exactly the silent-shadowing the planner refuses.
    fn api_module(id: &str) -> Arc<dyn Module> {
        // Both modules' `rest` endpoints claim the `/api` mount prefix (a typed
        // `Endpoint.mount_prefix`), so the planner must reject the collision.
        Arc::new(DataModule {
            id: ModuleId::from(id),
            model: None,
            display_name: None,
            summary: None,
            category: None,
            provider_of: None,
            requires: vec![],
            conflicts_with: vec![],
            needs: vec![],
            service_specs: vec![ServiceSpec {
                name: id.to_string(),
                role: Role::new("svc"),
                placement: Placement::Container {
                    service: id.to_string(),
                },
                base_path: String::new(),
                endpoints: vec![Endpoint {
                    id: "rest".into(),
                    scheme: Scheme::Http,
                    internal_port: 8080,
                    host_port: None,
                    intent: RouteIntent::Api,
                    path: String::new(),
                    mount_prefix: Some("/api".into()),
                    rewrite: Rewrite::Inherit,
                    route: Default::default(),
                    shared_host: None,
                }],
                depends_on: vec![],
            }],
            provides: Provides::default(),
            knobs: vec![],
            renders: RenderSpec::default().for_compose(),
        })
    }

    let catalog = Catalog::from_modules([api_module("svc-a"), api_module("svc-b")]);
    let err = catalog
        .plan(&Selection::modules(["svc-a", "svc-b"]), &PlanCtx::default())
        .expect_err("two endpoints claiming /api must collide");

    match err {
        PlanError::PrefixCollision { prefix, .. } => assert_eq!(prefix, "/api"),
        other => panic!("expected PrefixCollision, got {other:?}"),
    }
}

/// Build a single-service container module with one Api endpoint, parameterized by the
/// service name and its mount prefix — enough to provoke app-upstream collisions.
fn svc_module(id: &str, service_name: &str, mount_prefix: &str) -> Arc<dyn Module> {
    Arc::new(DataModule {
        id: ModuleId::from(id),
        model: None,
        display_name: None,
        summary: None,
        category: None,
        provider_of: None,
        requires: vec![],
        conflicts_with: vec![],
        needs: vec![],
        service_specs: vec![ServiceSpec {
            name: service_name.to_string(),
            role: Role::new("svc"),
            placement: Placement::Container {
                service: service_name.to_string(),
            },
            base_path: String::new(),
            endpoints: vec![Endpoint {
                id: "rest".into(),
                scheme: Scheme::Http,
                internal_port: 8080,
                host_port: None,
                intent: RouteIntent::Api,
                path: String::new(),
                mount_prefix: Some(mount_prefix.into()),
                rewrite: Rewrite::Inherit,
                route: Default::default(),
                shared_host: None,
            }],
            depends_on: vec![],
        }],
        provides: Provides::default(),
        knobs: vec![],
        renders: RenderSpec::default().for_compose(),
    })
}

#[test]
fn app_upstream_collides_with_a_module_claiming_root() {
    use olai_stack_topology::AppUpstream;

    // A module whose Api endpoint mounts at `/` claims the same route the app catch-all needs.
    // The planner must reject this loudly rather than silently shadow one of the two `/` routes.
    let catalog = Catalog::from_modules([svc_module("root", "root", "/")]);
    let err = catalog
        .plan(
            &Selection::modules(["root"]),
            &PlanCtx {
                app: Some(AppUpstream {
                    service: "my-app".into(),
                    port: 8000,
                }),
                ..Default::default()
            },
        )
        .expect_err("a module claiming `/` must collide with the app catch-all");
    match err {
        PlanError::AppUpstreamCollision { conflict, .. } => assert_eq!(conflict, "root.rest"),
        other => panic!("expected AppUpstreamCollision, got {other:?}"),
    }
}

#[test]
fn app_upstream_collides_with_a_module_service_named_app() {
    use olai_stack_topology::AppUpstream;

    // A module contributing a service literally named `app` reserves the cluster name the app
    // upstream uses; injecting a second `app` cluster would be a duplicate Envoy cluster.
    let catalog = Catalog::from_modules([svc_module("appmod", "app", "/appmod")]);
    let err = catalog
        .plan(
            &Selection::modules(["appmod"]),
            &PlanCtx {
                app: Some(AppUpstream {
                    service: "my-app".into(),
                    port: 8000,
                }),
                ..Default::default()
            },
        )
        .expect_err("a module service named `app` must collide with the app cluster name");
    match err {
        PlanError::AppUpstreamCollision { conflict, .. } => assert_eq!(conflict, "app"),
        other => panic!("expected AppUpstreamCollision, got {other:?}"),
    }
}

#[test]
fn planner_routes_round_trip_through_the_address_resolver() {
    // The planner's RoutePlan must be consumable by the existing `address` resolver
    // without doubling the path: the resolver composes `join(prefix, endpoint.path)`,
    // so an API endpoint's `path` must stay empty while the mount lives in the route
    // prefix. This is the round-trip the GatewayConfig-only golden test does not cover.
    let p = baseline_catalog()
        .plan(&default_selection(), &PlanCtx::default())
        .unwrap();
    // The plan carries the gateway facts, so addressing needs no separate context: a
    // `ServiceRef` from the plan resolves a URL from just a vantage + endpoint id.
    let mlflow = p.service(&ModuleId::from("mlflow")).unwrap();

    // From a container, the gateway is `envoy:10000`; the tracking API resolves to the
    // single mount prefix — not `/api/2.0/mlflow/api/2.0/mlflow`.
    let tracking = mlflow.address(Vantage::Container, "tracking").unwrap();
    assert_eq!(tracking.as_str(), "http://envoy:10000/api/2.0/mlflow");

    // From the host, the UI resolves at the gateway's host port under its base path.
    let ui = mlflow.address(Vantage::Host, "ui").unwrap();
    assert_eq!(ui.as_str(), "http://localhost:9080/mlflow");

    // Unity Catalog REST, container vantage — single, un-doubled path. Addressed by role
    // here, to exercise that path too ("the data catalog", whichever module fills it).
    let uc = p.service_by_role(&Role::data_catalog()).unwrap();
    let rest = uc.address(Vantage::Container, "rest").unwrap();
    assert_eq!(rest.as_str(), "http://envoy:10000/api/2.1/unity-catalog");
}

#[test]
fn service_by_role_resolves_uniquely_and_reports_misses() {
    use olai_stack_topology::AddressError;

    let p = baseline_catalog()
        .plan(&default_selection(), &PlanCtx::default())
        .unwrap();

    // A role filled by exactly one service resolves to it.
    let catalog = p.service_by_role(&Role::data_catalog()).unwrap();
    assert_eq!(catalog.spec().name, "unitycatalog");

    // A role no service fills is a clean `NoSuchRole`, not a panic.
    let err = p
        .service_by_role(&Role::new("nonexistent_role"))
        .unwrap_err();
    assert!(matches!(err, AddressError::NoSuchRole(r) if r == "nonexistent_role"));
}

#[test]
fn plan_is_byte_identical_regardless_of_selection_order() {
    let cat = baseline_catalog();
    let forward = cat.plan(&default_selection(), &PlanCtx::default()).unwrap();
    let reversed = cat
        .plan(
            &Selection::modules(["unity-catalog-oss", "mlflow", "rustfs", "postgres", "envoy"]),
            &PlanCtx::default(),
        )
        .unwrap();
    // `Plan` is no longer `Eq` (its graph holds trait objects), so compare the
    // observable artifacts the planner is contracted to produce deterministically: the
    // gateway config, the routing plan, the head file, and the include order.
    assert_eq!(forward.gateway, reversed.gateway);
    assert_eq!(
        olai_stack_topology::render_all(&forward).unwrap().head,
        olai_stack_topology::render_all(&reversed).unwrap().head
    );
    assert_eq!(forward.routes, reversed.routes);
    let order = |p: &olai_stack_topology::Plan| {
        olai_stack_topology::render_all(p)
            .unwrap()
            .head
            .includes
            .iter()
            .map(|i| i.module.0.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(order(&forward), order(&reversed));
}
