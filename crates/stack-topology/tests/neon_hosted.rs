//! Neon-hosted placement: service modules run as Neon Functions, and Neon's Postgres and object
//! storage stand in for the in-stack backends, while MLflow and Omnigent run locally.

mod support;

use olai_stack_topology::{
    FunctionRequirement, HostedConnection, HostedResource, HostedVendor, ModuleId, Plan, PlanCtx,
    PlanError, Secrets, Selection, Vantage, baseline_catalog,
};

fn function() -> HostedResource {
    HostedResource {
        cloud: None,
        site: None,
        vendor: Some(HostedVendor::NeonFunction),
        connection: HostedConnection::Function { url: None },
    }
}

/// MLflow and Omnigent locally; Unity Catalog and Headwaters as functions; Postgres and
/// storage from the branch.
fn hybrid() -> Selection {
    let mut selection = Selection::modules([
        "mlflow",
        "omnigent",
        "unity-catalog-rs",
        "headwaters",
        "hosted-postgres",
        "neon-storage",
    ]);
    selection
        .hosted
        .insert(ModuleId::from("unity-catalog-rs"), function());
    selection
        .hosted
        .insert(ModuleId::from("headwaters"), function());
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

/// What binding a branch supplies.
fn branch() -> Secrets {
    [
        ("PGHOST", "ep-x-pooler.example.neon.tech"),
        ("PGUSER", "owner"),
        ("PGPASSWORD", "pg-secret"),
        ("NEON_S3_ENDPOINT", "https://br-x.storage.example.neon.tech"),
        ("NEON_S3_REGION", "eu-central-1"),
        ("NEON_S3_ACCESS_KEY_ID", "key-id"),
        ("NEON_S3_SECRET_ACCESS_KEY", "s3-secret"),
        (
            "UNITYCATALOG_FUNCTION_URL",
            "https://br-x-unitycatalog.compute.example.neon.tech/",
        ),
        (
            "HEADWATERS_FUNCTION_URL",
            "https://br-x-headwaters.compute.example.neon.tech",
        ),
    ]
    .into_iter()
    .collect()
}

/// Plans `selection` on the release the tests pin (see [`support::on_release`]): the functions
/// deploy from it.
fn plan(selection: &Selection, secrets: Option<Secrets>) -> Result<Plan, PlanError> {
    let catalog = baseline_catalog();
    let ctx = support::on_release(
        PlanCtx {
            env_name: "neon".into(),
            secrets,
            ..PlanCtx::default()
        },
        selection,
        &catalog,
    );
    catalog.plan(selection, &ctx)
}

fn modules(plan: &Plan) -> Vec<&str> {
    plan.graph.nodes.iter().map(|m| m.id().as_str()).collect()
}

#[test]
fn function_hosted_modules_run_nothing_and_demand_nothing() {
    let plan = plan(&hybrid(), Some(branch())).unwrap();
    let ids = modules(&plan);
    // Unity Catalog's Postgres and object-store demands are the function's business: no
    // in-stack Postgres or RustFS joins for them, and neither does anything for Headwaters.
    for absent in ["postgres", "rustfs"] {
        assert!(!ids.contains(&absent), "{absent} in {ids:?}");
    }
    for id in ["unity-catalog-rs", "headwaters"] {
        assert!(ids.contains(&id), "{id} in {ids:?}");
        assert!(plan.stack_facts.functions.contains_key(id));
        assert!(!plan.stack_facts.runs(id));
    }
    assert!(plan.stack_facts.runs("mlflow"));

    let out = plan.materialize().unwrap();
    let compose: Vec<&str> = out
        .files
        .iter()
        .map(|f| f.path.as_str())
        .filter(|p| p.ends_with("compose.yaml"))
        .collect();
    assert!(
        compose
            .iter()
            .all(|p| !p.contains("unity-catalog-rs") && !p.contains("headwaters")),
        "{compose:?}"
    );
    // MLflow's registry is the function's, and it doesn't wait for a local UC.
    let mlflow = out
        .files
        .iter()
        .find(|f| f.path == "modules/mlflow/compose.yaml")
        .unwrap();
    assert!(
        mlflow
            .contents
            .contains("uc:https://br-x-unitycatalog.compute.example.neon.tech"),
        "{}",
        mlflow.contents
    );
    assert!(
        !mlflow.contents.contains("unitycatalog:"),
        "{}",
        mlflow.contents
    );
    // A function's URL is an address, not a credential: the fragment holding it can still move
    // its credentials into the launch env.
    let (_, launch) = plan.materialize().unwrap().into_launch_env().unwrap();
    assert!(
        !launch
            .into_vars()
            .values()
            .any(|v| v.contains("compute.example"))
    );
}

#[test]
fn dependants_reach_the_functions_at_their_urls() {
    let plan = plan(&hybrid(), Some(branch())).unwrap();
    for from in [Vantage::Host, Vantage::Container] {
        let env = plan.client_env(from);
        assert_eq!(
            env.get("UNITY_CATALOG_URL"),
            Some("https://br-x-unitycatalog.compute.example.neon.tech/api/2.1/unity-catalog")
        );
        assert_eq!(
            env.get("MLFLOW_REGISTRY_URI"),
            Some("uc:https://br-x-unitycatalog.compute.example.neon.tech")
        );
        assert_eq!(
            env.get("OPENLINEAGE_URL"),
            Some("https://br-x-headwaters.compute.example.neon.tech")
        );
        assert_eq!(env.get("OPENLINEAGE_ENDPOINT"), Some("/api/v1/lineage"));
    }
}

#[test]
fn a_preview_keeps_the_function_urls_as_references() {
    let plan = plan(&hybrid(), None).unwrap();
    let env = plan.client_env(Vantage::Host);
    assert_eq!(
        env.get("UNITY_CATALOG_URL"),
        Some("${UNITYCATALOG_FUNCTION_URL}/api/2.1/unity-catalog")
    );
    assert_eq!(
        env.get("MLFLOW_REGISTRY_URI"),
        Some("uc:${UNITYCATALOG_FUNCTION_URL}")
    );
    assert_eq!(
        env.get("OPENLINEAGE_URL"),
        Some("${HEADWATERS_FUNCTION_URL}")
    );
    // A branch the plan needs but nobody bound is reported, every variable at once.
    let Err(PlanError::UnresolvedSecrets { vars }) = plan_with_partial_branch() else {
        panic!("expected unresolved secrets");
    };
    assert!(
        vars.contains(&"UNITYCATALOG_FUNCTION_URL".to_string()),
        "{vars:?}"
    );
    assert!(vars.contains(&"NEON_S3_ENDPOINT".to_string()), "{vars:?}");
}

fn plan_with_partial_branch() -> Result<Plan, PlanError> {
    let secrets: Secrets = [("PGHOST", "h"), ("PGUSER", "u"), ("PGPASSWORD", "p")]
        .into_iter()
        .collect();
    plan(&hybrid(), Some(secrets))
}

#[test]
fn the_plan_lists_what_the_branch_must_supply() {
    let req = plan(&hybrid(), None).unwrap().neon_requirements();
    // In dependency order: Omnigent no longer requires MLflow.
    assert_eq!(req.databases, ["omnigent", "mlflow"]);
    assert_eq!(req.buckets, ["mlflow"]);
    assert_eq!(
        req.functions,
        [
            FunctionRequirement {
                module: ModuleId::from("headwaters"),
                slug: "headwaters".into(),
                url_var: Some("HEADWATERS_FUNCTION_URL".into()),
                env: Default::default(),
                secrets: vec![],
            },
            FunctionRequirement {
                module: ModuleId::from("unity-catalog-rs"),
                slug: "unitycatalog".into(),
                url_var: Some("UNITYCATALOG_FUNCTION_URL".into()),
                // mangrove's server is deployed with its configuration and a KEK.
                env: req.functions[1].env.clone(),
                secrets: vec!["UC_SERVER_KEK".into()],
            },
        ]
    );
    assert!(req.functions[1].env.contains_key("UC_SERVER_CONFIG_YAML"));
    for var in [
        "HEADWATERS_FUNCTION_URL",
        "NEON_S3_ACCESS_KEY_ID",
        "PGPASSWORD",
        "UNITYCATALOG_FUNCTION_URL",
    ] {
        assert!(req.vars.iter().any(|v| v == var), "{var} in {:?}", req.vars);
    }

    // A fully local environment needs no branch.
    let local = plan(&Selection::modules(["mlflow", "unity-catalog-rs"]), None).unwrap();
    assert!(local.neon_requirements().is_empty());
}

#[test]
fn a_fully_local_environment_is_unchanged() {
    let local = plan(
        &Selection::modules(["mlflow", "unity-catalog-rs", "headwaters"]),
        None,
    )
    .unwrap();
    let ids = modules(&local);
    assert!(
        ids.contains(&"postgres") && ids.contains(&"rustfs"),
        "{ids:?}"
    );
    assert!(local.stack_facts.functions.is_empty());
    assert_eq!(
        local.client_env(Vantage::Host).get("UNITY_CATALOG_URL"),
        Some("http://localhost:9080/api/2.1/unity-catalog")
    );
}

#[test]
fn only_a_function_capable_module_runs_as_one() {
    let mut selection = Selection::modules(["mlflow"]);
    selection
        .hosted
        .insert(ModuleId::from("mlflow"), function());
    let err = plan(&selection, None).unwrap_err();
    assert!(
        matches!(&err, PlanError::InvalidHosted { module, reason }
            if module.as_str() == "mlflow" && reason.contains("function")),
        "{err:?}"
    );

    // A function needs the function vendor, and the function vendor runs nothing else.
    let mut selection = Selection::modules(["unity-catalog-rs"]);
    selection.hosted.insert(
        ModuleId::from("unity-catalog-rs"),
        HostedResource {
            vendor: Some(HostedVendor::Neon),
            ..function()
        },
    );
    assert!(matches!(
        plan(&selection, None),
        Err(PlanError::InvalidHosted { .. })
    ));
    let mut selection = Selection::modules(["hosted-postgres"]);
    selection.hosted.insert(
        ModuleId::from("hosted-postgres"),
        HostedResource {
            cloud: None,
            site: None,
            vendor: Some(HostedVendor::NeonFunction),
            connection: HostedConnection::Postgres {
                host: "h".into(),
                port: 5432,
                database: "{name}".into(),
                username: "u".into(),
                password: "p".into(),
                ssl_mode: None,
            },
        },
    );
    assert!(matches!(
        plan(&selection, None),
        Err(PlanError::InvalidHosted { .. })
    ));
}

#[test]
fn an_explicit_function_url_is_used_as_is() {
    let mut selection = hybrid();
    selection.hosted.insert(
        ModuleId::from("headwaters"),
        HostedResource {
            connection: HostedConnection::Function {
                url: Some("https://lineage.example.com".into()),
            },
            ..function()
        },
    );
    let plan = plan(&selection, Some(branch())).unwrap();
    assert_eq!(
        plan.client_env(Vantage::Host).get("OPENLINEAGE_URL"),
        Some("https://lineage.example.com")
    );
    assert!(
        plan.neon_requirements()
            .functions
            .iter()
            .any(|f| f.slug == "headwaters" && f.url_var.is_none())
    );
}

fn edges(plan: &Plan) -> Vec<(String, String, String)> {
    let graph = olai_stack_topology::projection::graph_dto(plan);
    serde_json::to_value(&graph.edges)
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            let s = |k: &str| e[k].as_str().unwrap_or_default().to_string();
            (s("from"), s("kind"), s("to"))
        })
        .collect()
}

fn has_edge(edges: &[(String, String, String)], from: &str, kind: &str, to: &str) -> bool {
    edges
        .iter()
        .any(|(f, k, t)| f == from && k == kind && t == to)
}

#[test]
fn the_graph_shows_what_a_function_uses_on_its_branch() {
    let plan = plan(&hybrid(), None).unwrap();
    let edges = edges(&plan);
    // The functions keep their database, the branch's Postgres, and the gateway fronts them.
    for function in ["unity-catalog-rs", "headwaters"] {
        assert!(
            has_edge(&edges, function, "uses", "hosted-postgres"),
            "{function} in {edges:?}"
        );
        assert!(
            has_edge(&edges, "envoy", "route", function),
            "{function} in {edges:?}"
        );
    }
    // Drawn, not provisioned: the branch's function brings its own database.
    assert_eq!(plan.neon_requirements().databases, ["omnigent", "mlflow"]);

    // With the stack's Postgres local, the function's isn't drawn there: it isn't that one.
    let mut local_db = Selection::modules(["mlflow", "unity-catalog-rs"]);
    local_db
        .hosted
        .insert(ModuleId::from("unity-catalog-rs"), function());
    let edges = self::edges(&plan_ok(&local_db));
    assert!(
        !has_edge(&edges, "unity-catalog-rs", "uses", "postgres"),
        "{edges:?}"
    );
    assert!(
        has_edge(&edges, "envoy", "route", "unity-catalog-rs"),
        "{edges:?}"
    );
}

fn plan_ok(selection: &Selection) -> Plan {
    plan(selection, None).unwrap()
}

#[test]
fn the_gateway_fronts_the_functions_over_tls() {
    let plan = plan(&hybrid(), Some(branch())).unwrap();
    let uc = plan
        .gateway
        .clusters
        .iter()
        .find(|c| c.name == "unitycatalog")
        .expect("a cluster for the function");
    assert_eq!(uc.host, "br-x-unitycatalog.compute.example.neon.tech");
    assert_eq!(uc.port, 443);
    assert_eq!(uc.tls.as_deref(), Some(uc.host.as_str()));

    let envoy = olai_stack_topology::render_envoy(&plan.gateway);
    let route = |prefix: &str| {
        let at = envoy
            .find(&format!("prefix: \"{prefix}\" }}"))
            .unwrap_or_else(|| panic!("no route {prefix} in {envoy}"));
        let rest = &envoy[at..];
        let end = rest[1..].find("- match:").map_or(rest.len(), |i| i + 1);
        rest[..end].to_string()
    };
    // Unity Catalog serves its API at the function's root, as in its container.
    let api = route("/api/2.1/unity-catalog");
    assert!(api.contains("cluster: unitycatalog"), "{api}");
    assert!(api.contains("auto_host_rewrite: true"), "{api}");
    assert!(!api.contains("regex_rewrite"), "{api}");
    // Headwaters serves at its root what its container serves under `/lineage`.
    let ui = route("/lineage");
    assert!(ui.contains("regex: \"^/lineage/?(.*)$\""), "{ui}");
    assert!(ui.contains("substitution: \"/\\\\1\""), "{ui}");
    let ingest = route("/api/v1/lineage");
    assert!(!ingest.contains("regex_rewrite"), "{ingest}");
    // Verified TLS to the function's host.
    assert!(
        envoy.contains("sni: br-x-unitycatalog.compute.example.neon.tech"),
        "{envoy}"
    );
    assert!(envoy.contains("UpstreamTlsContext"), "{envoy}");
    // MLflow stays a plaintext in-stack upstream.
    assert!(!route("/mlflow").contains("auto_host_rewrite"));
}

#[test]
fn a_function_url_with_a_path_is_reached_but_not_fronted() {
    let mut selection = hybrid();
    selection.hosted.insert(
        ModuleId::from("headwaters"),
        HostedResource {
            connection: HostedConnection::Function {
                url: Some("https://example.com/lineage-fn".into()),
            },
            ..function()
        },
    );
    let plan = plan(&selection, Some(branch())).unwrap();
    assert!(!plan.gateway.clusters.iter().any(|c| c.name == "headwaters"));
    assert!(!has_edge(&edges(&plan), "envoy", "route", "headwaters"));
    // Its consumers still reach it at its URL.
    assert_eq!(
        plan.client_env(Vantage::Host).get("OPENLINEAGE_URL"),
        Some("https://example.com")
    );
}

/// A rendered file of `plan` by path.
fn rendered(plan: &Plan, path: &str) -> String {
    let out = plan.materialize().expect("materializes");
    out.files
        .iter()
        .find(|f| f.path == path)
        .unwrap_or_else(|| panic!("no {path}"))
        .contents
        .clone()
}

#[test]
fn a_preview_gateway_names_the_function_urls_it_still_needs() {
    let plan = plan(&hybrid(), None).unwrap();
    // The gateway still fronts the functions, as it will once the branch is bound.
    assert!(
        plan.gateway
            .clusters
            .iter()
            .any(|c| c.name == "unitycatalog")
    );
    let envoy = rendered(&plan, "modules/envoy/envoy.yaml");
    assert!(!envoy.contains("trestle-ref-"), "{envoy}");
    assert!(!envoy.contains(".invalid"), "{envoy}");
    assert!(
        envoy.contains("address: ${UNITYCATALOG_FUNCTION_URL}"),
        "{envoy}"
    );
    assert!(envoy.contains("sni: ${HEADWATERS_FUNCTION_URL}"), "{envoy}");
    // Envoy can't read them, so Compose refuses to start the gateway until a render does.
    let compose = rendered(&plan, "modules/envoy/compose.yaml");
    assert!(
        compose.contains("${TRESTLE_GATEWAY_RENDERED:?the gateway was rendered without"),
        "{compose}"
    );
    assert!(
        compose.contains("HEADWATERS_FUNCTION_URL and UNITYCATALOG_FUNCTION_URL"),
        "{compose}"
    );
}

#[test]
fn a_bound_gateway_starts_without_the_guard() {
    let plan = plan(&hybrid(), Some(branch())).unwrap();
    let compose = rendered(&plan, "modules/envoy/compose.yaml");
    assert!(!compose.contains("TRESTLE_GATEWAY_RENDERED"), "{compose}");
    let envoy = rendered(&plan, "modules/envoy/envoy.yaml");
    assert!(!envoy.contains("${"), "{envoy}");
}

/// Plans `selection` with no release: nothing pins the functions' release or its manifest.
fn plan_without_release(selection: &Selection) -> Result<Plan, PlanError> {
    baseline_catalog().plan(
        selection,
        &PlanCtx {
            env_name: "neon".into(),
            secrets: Some(branch()),
            ..PlanCtx::default()
        },
    )
}

#[test]
fn a_function_that_doesnt_authenticate_its_callers_is_refused_without_a_release() {
    // Unity Catalog's and Headwaters' deployments don't authenticate their callers, and a
    // function's URL is reachable from the internet: outside a release, the plan refuses them,
    // naming each module.
    let err = plan_without_release(&hybrid()).unwrap_err();
    let PlanError::UnauthenticatedFunction { modules } = &err else {
        panic!("expected UnauthenticatedFunction, got {err:?}");
    };
    let mut names: Vec<&str> = modules.iter().map(ModuleId::as_str).collect();
    names.sort();
    assert_eq!(names, ["headwaters", "unity-catalog-rs"]);
    let message = err.to_string();
    assert!(message.contains("`unity-catalog-rs`"), "{message}");
    assert!(
        message.contains("reachable from the internet") && message.contains("release"),
        "{message}"
    );

    // Each on its own is refused the same way.
    let mut selection = Selection::modules(["mlflow", "unity-catalog-rs"]);
    selection
        .hosted
        .insert(ModuleId::from("unity-catalog-rs"), function());
    assert!(matches!(
        plan_without_release(&selection),
        Err(PlanError::UnauthenticatedFunction { modules })
            if modules == [ModuleId::from("unity-catalog-rs")]
    ));
    // With the release, the same selection plans, and the functions deploy from it.
    let catalog = baseline_catalog();
    let ctx = support::on_release(
        PlanCtx {
            env_name: "neon".into(),
            secrets: Some(branch()),
            ..PlanCtx::default()
        },
        &selection,
        &catalog,
    );
    let plan = catalog.plan(&selection, &ctx).unwrap();
    assert!(plan.stack_facts.neon_deploy.is_some());
}

#[test]
fn olai_pdp_as_a_function_plans_without_a_release() {
    // Its deployment authenticates its callers itself (a token per caller), so it may run as a
    // function on its own, deployed by the markdown step.
    let mut selection = Selection::modules(["olai-pdp"]);
    selection
        .hosted
        .insert(ModuleId::from("olai-pdp"), function());
    let secrets: Secrets = [(
        "AUTHZ_FUNCTION_URL",
        "https://br-x-authz.compute.example.neon.tech",
    )]
    .into_iter()
    .collect();
    let plan = baseline_catalog()
        .plan(
            &selection,
            &PlanCtx {
                env_name: "neon".into(),
                secrets: Some(secrets),
                ..PlanCtx::default()
            },
        )
        .unwrap();
    assert!(plan.stack_facts.functions.contains_key("olai-pdp"));
    assert!(plan.stack_facts.neon_deploy.is_none());
    let out = plan.materialize().unwrap();
    let readme = rendered(&plan, "README.md");
    assert!(
        readme.contains("Deploy the function (`olai-pdp`)"),
        "{readme}"
    );
    assert!(
        out.files.iter().all(|f| !f.path.starts_with("neon/")),
        "no deploy repository without a release"
    );
}

#[test]
fn clients_reach_the_branch_directly() {
    let plan = plan(&hybrid(), Some(branch())).unwrap();
    let edges = edges(&plan);
    // The branch's storage, with the credentials Unity Catalog vends, and the functions the
    // client environment addresses: never through the stack's gateway.
    for to in ["neon-storage", "unity-catalog-rs", "headwaters"] {
        assert!(
            has_edge(&edges, "@clients", "access", to),
            "{to} in {edges:?}"
        );
    }
    // The database is the services' own: clients don't reach it.
    assert!(!has_edge(&edges, "@clients", "access", "hosted-postgres"));
    // The storage's coordinates come from the branch, its keys stay out.
    let env = plan.client_env(Vantage::Host);
    assert_eq!(
        env.get("AWS_ENDPOINT_URL_S3"),
        Some("https://br-x.storage.example.neon.tech")
    );
    assert_eq!(env.get("AWS_REGION"), Some("eu-central-1"));
    assert!(env.iter().all(|(_, v)| v != "key-id" && v != "s3-secret"));
}
