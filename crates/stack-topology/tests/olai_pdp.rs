//! `olai-pdp`: breakwater's policy decision point, serving olai-auth's `/v1/authorize` as a
//! container or as a Neon Function, and Unity Catalog (Rust) integrating with it from either
//! placement it can reach.

mod support;

use olai_stack_topology::{
    FeatureChoice, HostedConnection, HostedResource, HostedVendor, IntegrationState,
    MaterializedOutput, ModuleId, Plan, PlanCtx, PlanError, PlatformFeature, ReachEdge, Selection,
    baseline_catalog, protocol,
};

/// Unity Catalog (Rust) with sign-in and `olai-pdp` deciding its policy.
fn selection() -> Selection {
    let mut selection = Selection::modules(["unity-catalog-rs"]);
    // Authelia, not the Neon default (`neon-auth`, which needs the release's audiences): these
    // are about the decision point's wiring, whoever signs users in.
    selection.platform.set(
        PlatformFeature::Identity,
        Some(FeatureChoice::Provider(ModuleId::from("authelia"))),
    );
    selection.platform.set(
        PlatformFeature::Policy,
        Some(FeatureChoice::Provider(ModuleId::from("olai-pdp"))),
    );
    selection
}

fn as_function(mut selection: Selection, id: &str) -> Selection {
    selection.hosted.insert(
        ModuleId::from(id),
        HostedResource {
            cloud: None,
            site: None,
            vendor: Some(HostedVendor::NeonFunction),
            connection: HostedConnection::Function { url: None },
        },
    );
    selection
}

/// Plans without a release: `olai-pdp` may run as a function on its own, as its own
/// deployment authenticates its callers (see [`plan_released`] for Unity Catalog's functions).
fn plan(selection: &Selection) -> Result<Plan, PlanError> {
    baseline_catalog().plan(selection, &PlanCtx::default())
}

/// Plans on the release the tests pin: a Unity Catalog function (which doesn't authenticate its
/// callers itself) deploys from it.
fn plan_released(selection: &Selection) -> Result<Plan, PlanError> {
    let catalog = baseline_catalog();
    let ctx = support::on_release(PlanCtx::default(), selection, &catalog);
    catalog.plan(selection, &ctx)
}

fn state(plan: &Plan, module: &str, feature: PlatformFeature) -> IntegrationState {
    plan.integrations
        .iter()
        .find(|i| i.module.as_str() == module && i.feature == feature)
        .unwrap_or_else(|| panic!("no {feature} integration for {module}"))
        .state
        .clone()
}

fn file<'a>(out: &'a MaterializedOutput, path: &str) -> &'a str {
    out.files
        .iter()
        .find(|f| f.path == path)
        .map(|f| f.contents.as_str())
        .unwrap_or_else(|| panic!("expected {path}"))
}

#[test]
fn both_in_the_stack_reach_each_other_on_the_network() {
    let plan = plan(&selection()).unwrap();
    assert_eq!(
        state(&plan, "unity-catalog-rs", PlatformFeature::Policy),
        IntegrationState::Active {
            protocol: protocol::OLAI_AUTHORIZE.into(),
            endpoint: Some("http://olai-pdp:8080".into()),
        }
    );
    // The gateway asks it too, over Envoy's ext_authz.
    assert!(matches!(
        state(&plan, "envoy", PlatformFeature::Policy),
        IntegrationState::Active { protocol, .. } if protocol == protocol::ENVOY_EXT_AUTHZ_GRPC
    ));
    // The decision point gets a database of its own, migrated before it serves.
    assert!(
        plan.provisioned_for_role("relational_db")
            .contains(&"authz")
    );

    let out = plan.materialize().unwrap();
    let fragment: serde_yaml::Value =
        serde_yaml::from_str(file(&out, "modules/olai-pdp/compose.yaml")).unwrap();
    let services = &fragment["services"];
    assert_eq!(services["olai-pdp-migrate"]["command"][0], "migrate");
    assert_eq!(
        services["olai-pdp"]["depends_on"]["olai-pdp-migrate"]["condition"],
        "service_completed_successfully"
    );
    assert_eq!(
        services["olai-pdp"]["healthcheck"]["test"][1],
        "/usr/local/bin/pdp"
    );
    assert_eq!(
        services["olai-pdp"]["image"],
        "ghcr.io/open-lakehouse/pdp:0.0.3"
    );
    // OPA's decision API on the trusted listener, for Unity Catalog's Java server.
    let env = &services["olai-pdp"]["environment"];
    assert_eq!(env["PDP_TRUSTED_CALLER"], "UCJAVA");
    assert_eq!(env["PDP_TRUSTED_PORT"], "8181");
    assert_eq!(
        env["PDP_CALLERS"],
        "UNITYCATALOG=UnityCatalog,UCJAVA=UnityCatalogOpa,GATEWAY=Gateway"
    );
    assert!(file(&out, "modules/olai-pdp/.env/olai-pdp.env").starts_with("PDP_DATABASE_URL="));
    // Its caller's bearer is a minted secret, never rendered.
    let token = plan.secrets[&ModuleId::from("olai-pdp")]
        .iter()
        .find(|s| s.name == "AUTHZ_TOKEN_UNITYCATALOG")
        .expect("declares Unity Catalog's bearer");
    assert!(token.required && token.minted);
}

#[test]
fn a_unity_catalog_function_cant_reach_a_decision_point_in_the_stack() {
    let err = plan_released(&as_function(selection(), "unity-catalog-rs")).unwrap_err();
    let message = err.to_string();
    let PlanError::Unreachable {
        consumer,
        provider,
        edge,
        hint,
    } = err
    else {
        panic!("expected Unreachable, got {message}");
    };
    assert_eq!(consumer.as_str(), "unity-catalog-rs");
    assert_eq!(provider.as_str(), "olai-pdp");
    assert_eq!(
        edge,
        ReachEdge::Integration {
            feature: PlatformFeature::Policy,
            protocol: protocol::OLAI_AUTHORIZE.into(),
        }
    );
    assert!(
        hint.contains("host `olai-pdp` on the same Neon branch"),
        "{hint}"
    );
    assert!(message.contains("unity-catalog-rs") && message.contains("olai-pdp"));
}

#[test]
fn both_as_functions_the_unity_catalog_deployment_gets_the_decision_points_url() {
    let plan = plan_released(&as_function(
        as_function(selection(), "unity-catalog-rs"),
        "olai-pdp",
    ))
    .unwrap();
    assert_eq!(
        state(&plan, "unity-catalog-rs", PlatformFeature::Policy),
        IntegrationState::Active {
            protocol: protocol::OLAI_AUTHORIZE.into(),
            endpoint: Some("${AUTHZ_FUNCTION_URL}".into()),
        }
    );

    let functions = plan.neon_requirements().functions;
    let slugs: Vec<&str> = functions.iter().map(|f| f.slug.as_str()).collect();
    assert_eq!(slugs, ["authz", "unitycatalog"]);
    let uc = functions.iter().find(|f| f.slug == "unitycatalog").unwrap();
    assert_eq!(
        uc.env.get("AUTHZ_URL").map(String::as_str),
        Some("${AUTHZ_FUNCTION_URL}")
    );
    assert!(uc.env.contains_key("UC_SERVER_CONFIG_YAML"));
    assert_eq!(uc.secrets, ["UC_SERVER_KEK", "AUTHZ_TOKEN_UNITYCATALOG"]);
    let authz = functions.iter().find(|f| f.slug == "authz").unwrap();
    assert_eq!(authz.url_var.as_deref(), Some("AUTHZ_FUNCTION_URL"));
    assert_eq!(
        authz.env.get("PDP_CALLERS").map(String::as_str),
        Some("UNITYCATALOG=UnityCatalog")
    );
    assert_eq!(authz.secrets, ["AUTHZ_TOKEN_UNITYCATALOG"]);
    // Nothing of either renders in the stack.
    let out = plan.materialize().unwrap();
    assert!(
        out.files
            .iter()
            .all(|f| !f.path.starts_with("modules/olai-pdp/")
                && !f.path.starts_with("modules/unity-catalog-rs/")),
    );
}

#[test]
fn a_unity_catalog_container_reaches_a_decision_point_function() {
    // Without a release: the decision point is the only function, and it authenticates its
    // callers itself, so it deploys from the markdown step (no release needed).
    let plan = plan(&as_function(selection(), "olai-pdp")).unwrap();
    assert_eq!(
        state(&plan, "unity-catalog-rs", PlatformFeature::Policy),
        IntegrationState::Active {
            protocol: protocol::OLAI_AUTHORIZE.into(),
            endpoint: Some("${AUTHZ_FUNCTION_URL}".into()),
        }
    );
    let out = plan.materialize().unwrap();
    let readme = file(&out, "README.md");
    assert!(
        readme.contains("Deploy the function (`olai-pdp`)")
            && readme.contains("neon functions deploy"),
        "{readme}"
    );
    assert!(!readme.contains("neon/deploy.toml"), "{readme}");
}

#[test]
fn opted_out_of_policy_the_unity_catalog_function_is_as_before() {
    let mut selection = as_function(as_function(selection(), "unity-catalog-rs"), "olai-pdp");
    selection
        .integrations
        .entry(ModuleId::from("unity-catalog-rs"))
        .or_default()
        .insert(PlatformFeature::Policy, false);
    let plan = plan_released(&selection).unwrap();
    let uc = plan
        .neon_requirements()
        .functions
        .into_iter()
        .find(|f| f.slug == "unitycatalog")
        .unwrap();
    assert!(!uc.env.contains_key("AUTHZ_URL"));
    assert_eq!(uc.secrets, ["UC_SERVER_KEK"]);
}

#[test]
fn policy_by_default_is_still_the_gateways_engine() {
    let selection = Selection::modules(["unity-catalog-rs"])
        .with_feature(PlatformFeature::Identity)
        .with_feature(PlatformFeature::Policy);
    let plan = plan(&selection).unwrap();
    assert!(plan.graph.module(&ModuleId::from("opa")).is_some());
    assert!(plan.graph.module(&ModuleId::from("olai-pdp")).is_none());
    assert!(matches!(
        state(&plan, "unity-catalog-rs", PlatformFeature::Policy),
        IntegrationState::Incompatible { .. }
    ));
}

#[test]
fn listed_as_a_function_it_turns_no_policy_on() {
    // Beside a Unity Catalog function, wired by their release: the gateway isn't a policy
    // engine, so it needs no identity.
    let listed = Selection::modules(["unity-catalog-rs", "olai-pdp"]);
    let plan = plan_released(&as_function(
        as_function(listed.clone(), "unity-catalog-rs"),
        "olai-pdp",
    ))
    .unwrap();
    let slugs: Vec<String> = plan
        .neon_requirements()
        .functions
        .into_iter()
        .map(|f| f.slug)
        .collect();
    assert_eq!(slugs, ["authz", "unitycatalog"]);
    assert!(
        plan.materialize()
            .unwrap()
            .files
            .iter()
            .all(|f| !f.path.starts_with("modules/authelia/"))
    );
    // Listed as a container it is the stack's policy engine, which needs no identity of its
    // own: Unity Catalog authenticates its callers, and the gateway's check stays off.
    let container = baseline_catalog()
        .plan(&listed, &PlanCtx::default())
        .unwrap();
    assert!(
        container
            .graph
            .module(&ModuleId::from("authelia"))
            .is_none()
    );
    assert!(matches!(
        state(&container, "unity-catalog-rs", PlatformFeature::Policy),
        IntegrationState::Active { .. }
    ));
    assert!(matches!(
        state(&container, "envoy", PlatformFeature::Policy),
        IntegrationState::Incompatible { .. }
    ));
}

#[test]
fn the_gateway_presents_its_bearer_without_writing_it() {
    let plan = plan(&selection()).unwrap();
    let policy = plan
        .gateway
        .policy
        .as_ref()
        .expect("the gateway checks requests");
    assert_eq!(policy.bearer_var.as_deref(), Some("AUTHZ_TOKEN_GATEWAY"));
    let cluster = plan
        .gateway
        .clusters
        .iter()
        .find(|c| c.name == policy.cluster)
        .unwrap();
    assert_eq!((cluster.host.as_str(), cluster.port), ("olai-pdp", 9191));
    assert!(cluster.http2);

    let out = plan.materialize().unwrap();
    let envoy = file(&out, "modules/envoy/envoy.yaml");
    assert!(
        envoy.contains("value: \"Bearer @AUTHZ_TOKEN_GATEWAY@\""),
        "{envoy}"
    );
    // The gateway fills the placeholder from its environment as it starts.
    let fragment: serde_yaml::Value =
        serde_yaml::from_str(file(&out, "modules/envoy/compose.yaml")).unwrap();
    let envoy_service = &fragment["services"]["envoy"];
    assert!(
        envoy_service["environment"]
            .as_mapping()
            .unwrap()
            .contains_key("AUTHZ_TOKEN_GATEWAY")
    );
    let command = envoy_service["command"][2].as_str().unwrap();
    assert!(command.contains("@AUTHZ_TOKEN_GATEWAY@"), "{command}");
    assert!(
        command.contains("exec envoy -c /tmp/envoy.yaml"),
        "{command}"
    );
    // The decision point takes the gateway as a caller of its own namespace.
    let pdp: serde_yaml::Value =
        serde_yaml::from_str(file(&out, "modules/olai-pdp/compose.yaml")).unwrap();
    let env = &pdp["services"]["olai-pdp"]["environment"];
    assert_eq!(env["PDP_EXT_AUTHZ_PORT"], "9191");
    assert_eq!(env["PDP_UNRESOLVED_PRINCIPALS"], "user");
    assert!(
        env.as_mapping()
            .unwrap()
            .contains_key("AUTHZ_TOKEN_GATEWAY")
    );
    let gateway_policy = out
        .files
        .iter()
        .find(|f| f.path == "policies/olai-pdp-gateway.cedar")
        .unwrap();
    assert!(gateway_policy.preserve);
}

#[test]
fn a_hosted_decision_point_leaves_the_gateway_unchecked() {
    // Its ext_authz listener is in the stack only.
    let listed = as_function(selection(), "olai-pdp");
    let plan = plan_released(&listed).unwrap();
    assert_eq!(
        state(&plan, "envoy", PlatformFeature::Policy),
        IntegrationState::Incompatible {
            reason: "`olai-pdp` serves envoy-ext-authz-grpc only in the stack, and it is hosted"
                .into()
        }
    );
    assert!(plan.gateway.policy.is_none());
}
