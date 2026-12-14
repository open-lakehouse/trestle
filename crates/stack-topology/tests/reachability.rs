//! Reachability: a module hosted as a function runs outside the stack, so everything it calls
//! must be hosted too. Each kind of edge it has is checked at plan time.

mod support;

use std::collections::BTreeMap;
use std::sync::Arc;

use olai_stack_topology::{
    Catalog, ClientValue, DataModule, Endpoint, FeatureChoice, HostedConnection, HostedResource,
    HostedVendor, IntegrationState, ModuleId, Placement, Plan, PlanCtx, PlanError, PlatformFeature,
    ProtocolOffer, Provides, ReachEdge, RenderSpec, Rewrite, Role, RouteIntent, Scheme, Selection,
    ServiceSpec, UrlPart, baseline_catalog, protocol,
};

/// A one-service module `id` serving plain HTTP on port 8181 in a container.
fn module(id: &str, provides: Provides, requires: &[&str]) -> DataModule {
    DataModule {
        id: ModuleId::from(id),
        model: None,
        display_name: None,
        summary: None,
        category: None,
        provider_of: None,
        requires: requires.iter().copied().map(ModuleId::from).collect(),
        conflicts_with: vec![],
        needs: vec![],
        service_specs: vec![ServiceSpec {
            name: id.into(),
            role: Role::new("app"),
            placement: Placement::Container { service: id.into() },
            endpoints: vec![Endpoint {
                id: "http".into(),
                scheme: Scheme::Http,
                internal_port: 8181,
                host_port: None,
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
        provides,
        knobs: vec![],
        renders: RenderSpec {
            fragment: format!("services:\n  {id}: {{}}\n"),
            files: vec![],
        }
        .for_compose(),
    }
}

/// A policy engine serving olai-auth's decision API in a container.
fn test_pdp() -> Arc<DataModule> {
    let mut pdp = module(
        "test-pdp",
        Provides {
            protocols: vec![ProtocolOffer::new(protocol::OLAI_AUTHORIZE, "http")],
            ..Provides::default()
        },
        &[],
    );
    pdp.provider_of = Some(Role::POLICY.into());
    pdp.service_specs[0].role = Role::policy();
    Arc::new(pdp)
}

/// A module that can run as the function `fnapp`.
fn function_app(provides: Provides, requires: &[&str]) -> Arc<DataModule> {
    Arc::new(module(
        "fn-app",
        Provides {
            function: Some("fnapp".into()),
            ..provides
        },
        requires,
    ))
}

fn catalog(modules: impl IntoIterator<Item = Arc<DataModule>>) -> Catalog {
    let mut catalog = baseline_catalog();
    for module in modules {
        catalog.insert(module);
    }
    catalog
}

fn as_function(selection: &mut Selection, id: &str) {
    selection.hosted.insert(
        ModuleId::from(id),
        HostedResource {
            cloud: None,
            site: None,
            vendor: Some(HostedVendor::NeonFunction),
            connection: HostedConnection::Function { url: None },
        },
    );
}

/// Unity Catalog (Rust) with sign-in and the test policy engine.
fn uc_with_test_pdp() -> Selection {
    let mut selection = Selection::modules(["unity-catalog-rs"]);
    // Authelia, not the Neon default (`neon-auth`, which needs the release's audiences): these
    // are about the decision point's wiring, whoever signs users in.
    selection.platform.set(
        PlatformFeature::Identity,
        Some(FeatureChoice::Provider(ModuleId::from("authelia"))),
    );
    selection.platform.set(
        PlatformFeature::Policy,
        Some(FeatureChoice::Provider(ModuleId::from("test-pdp"))),
    );
    selection
}

/// Plans `selection` on the release the tests pin: the functions deploy from it.
fn plan(catalog: &Catalog, selection: &Selection) -> Result<Plan, PlanError> {
    let ctx = support::on_release(PlanCtx::default(), selection, catalog);
    catalog.plan(selection, &ctx)
}

/// The `(consumer, provider, edge)` of an [`PlanError::Unreachable`].
fn unreachable(result: Result<Plan, PlanError>) -> (String, String, ReachEdge) {
    match result {
        Err(PlanError::Unreachable {
            consumer,
            provider,
            edge,
            hint,
        }) => {
            assert!(hint.contains(provider.as_str()), "{hint}");
            (consumer.to_string(), provider.to_string(), edge)
        }
        Err(other) => panic!("expected Unreachable, got {other}"),
        Ok(_) => panic!("expected Unreachable, got a plan"),
    }
}

#[test]
fn a_service_in_the_stack_reaches_a_policy_engine_in_the_stack() {
    let catalog = catalog([test_pdp()]);
    let plan = plan(&catalog, &uc_with_test_pdp()).unwrap();
    let uc = plan
        .integrations
        .iter()
        .find(|i| i.module.as_str() == "unity-catalog-rs" && i.feature == PlatformFeature::Policy)
        .unwrap();
    assert_eq!(
        uc.state,
        IntegrationState::Active {
            protocol: protocol::OLAI_AUTHORIZE.into(),
            endpoint: Some("http://test-pdp:8181".into()),
        }
    );
}

#[test]
fn a_function_cant_integrate_with_a_policy_engine_in_the_stack() {
    let catalog = catalog([test_pdp()]);
    let mut selection = uc_with_test_pdp();
    as_function(&mut selection, "unity-catalog-rs");
    let result = plan(&catalog, &selection);
    let message = result.as_ref().err().map(ToString::to_string);
    assert_eq!(
        unreachable(result),
        (
            "unity-catalog-rs".into(),
            "test-pdp".into(),
            ReachEdge::Integration {
                feature: PlatformFeature::Policy,
                protocol: protocol::OLAI_AUTHORIZE.into(),
            }
        )
    );
    let message = message.unwrap();
    assert!(
        message.contains("same Neon branch")
            && message.contains("run `unity-catalog-rs` in the stack"),
        "{message}"
    );
}

#[test]
fn opting_the_function_out_of_the_integration_plans() {
    let catalog = catalog([test_pdp()]);
    let mut selection = uc_with_test_pdp();
    as_function(&mut selection, "unity-catalog-rs");
    selection
        .integrations
        .entry(ModuleId::from("unity-catalog-rs"))
        .or_default()
        .insert(PlatformFeature::Policy, false);
    plan(&catalog, &selection).unwrap();
}

#[test]
fn a_function_cant_require_a_module_in_the_stack() {
    // It requires the gateway too, which fronts it rather than being called by it.
    let catalog = catalog([
        function_app(Provides::default(), &["envoy", "peer"]),
        Arc::new(module("peer", Provides::default(), &[])),
    ]);
    let mut selection = Selection::modules(["fn-app", "peer"]);
    // In the stack, it plans.
    plan(&catalog, &selection).unwrap();
    as_function(&mut selection, "fn-app");
    assert_eq!(
        unreachable(plan(&catalog, &selection)),
        ("fn-app".into(), "peer".into(), ReachEdge::Requires)
    );
}

#[test]
fn a_function_cant_consume_an_api_in_the_stack() {
    let mut provides = Provides::default();
    provides.client_env.insert(
        "PEER_URL".into(),
        ClientValue::Endpoint {
            module: Some(ModuleId::from("peer")),
            service: "peer".into(),
            endpoint: "http".into(),
            part: UrlPart::Full,
            prefix: String::new(),
        },
    );
    // Published, so host-side clients reach it too.
    let mut peer = module("peer", Provides::default(), &[]);
    peer.service_specs[0].endpoints[0].host_port = Some(18181);
    let catalog = catalog([function_app(provides, &[]), Arc::new(peer)]);
    let mut selection = Selection::modules(["fn-app", "peer"]);
    plan(&catalog, &selection).unwrap();
    as_function(&mut selection, "fn-app");
    assert_eq!(
        unreachable(plan(&catalog, &selection)),
        (
            "fn-app".into(),
            "peer".into(),
            ReachEdge::Api {
                key: "PEER_URL".into()
            }
        )
    );
}

#[test]
fn a_functions_deployment_can_only_name_another_function() {
    let provides = Provides {
        function_env: BTreeMap::from([(
            "PEER_URL".to_string(),
            "${PEERFN_FUNCTION_URL}/api".to_string(),
        )]),
        ..Provides::default()
    };
    let peer = module(
        "peer",
        Provides {
            function: Some("peerfn".into()),
            ..Provides::default()
        },
        &[],
    );
    let catalog = catalog([function_app(provides, &[]), Arc::new(peer)]);
    let mut selection = Selection::modules(["fn-app", "peer"]);
    as_function(&mut selection, "fn-app");
    assert_eq!(
        unreachable(plan(&catalog, &selection)),
        (
            "fn-app".into(),
            "peer".into(),
            ReachEdge::FunctionEnv {
                var: "PEERFN_FUNCTION_URL".into()
            }
        )
    );
    // On the same branch, it is in reach.
    as_function(&mut selection, "peer");
    let plan = plan(&catalog, &selection).unwrap();
    let slugs: Vec<_> = plan
        .neon_requirements()
        .functions
        .into_iter()
        .map(|f| f.slug)
        .collect();
    assert_eq!(slugs, ["fnapp", "peerfn"]);
}
