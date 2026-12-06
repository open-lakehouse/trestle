//! `Plan::gateway_listener_origin`: where each vantage reaches each gateway listener.

use olai_stack_topology::{
    Plan, PlanCtx, PlatformFeature, Selection, SiteId, Vantage, baseline_catalog,
};

fn plan(selection: &Selection) -> Plan {
    baseline_catalog()
        .plan(selection, &PlanCtx::default())
        .unwrap()
}

/// The shared listener and the dedicated one (RustFS's S3 endpoint) of `plan`.
fn listeners(plan: &Plan) -> (u16, u16) {
    let shared = plan.gateway.listeners[0].host_port;
    let dedicated = plan.gateway.listeners[1..]
        .iter()
        .find(|l| l.routes.iter().any(|r| r.cluster.contains("rustfs")))
        .unwrap_or_else(|| panic!("no RustFS listener: {:?}", plan.gateway.listeners))
        .host_port;
    (shared, dedicated)
}

#[test]
fn each_vantage_reaches_each_listener() {
    let p = plan(&Selection::modules(["unity-catalog-oss", "rustfs"]));
    let (shared, dedicated) = listeners(&p);
    let ctx = PlanCtx::default();

    assert_eq!(
        p.gateway_listener_origin(&Vantage::Host, shared),
        p.gateway_url()
    );
    assert_eq!(
        p.gateway_listener_origin(&Vantage::Host, shared).as_deref(),
        Some(format!("http://localhost:{}", ctx.gateway_host_port).as_str())
    );
    assert_eq!(
        p.gateway_listener_origin(&Vantage::Host, dedicated),
        Some(format!("http://localhost:{dedicated}"))
    );

    let internal = |port: u16| {
        p.gateway
            .listeners
            .iter()
            .find(|l| l.host_port == port)
            .unwrap()
            .internal_port
    };
    assert_eq!(
        p.gateway_listener_origin(&Vantage::Container, shared),
        Some(format!("http://envoy:{}", internal(shared)))
    );
    assert_eq!(
        p.gateway_listener_origin(&Vantage::Container, dedicated),
        Some(format!("http://envoy:{}", internal(dedicated)))
    );

    // A remote caller never reaches the gateway, and no listener publishes port 1.
    let remote = Vantage::Remote {
        site: SiteId {
            cloud: "neon".into(),
            name: None,
        },
    };
    assert_eq!(p.gateway_listener_origin(&remote, shared), None);
    assert_eq!(p.gateway_listener_origin(&Vantage::Host, 1), None);
}

#[test]
fn under_sign_in_the_shared_listener_is_secure() {
    let p = plan(
        &Selection::modules(["unity-catalog-oss", "rustfs"])
            .with_feature(PlatformFeature::Identity),
    );
    let (shared, _) = listeners(&p);
    let host = p.gateway_listener_origin(&Vantage::Host, shared).unwrap();
    assert!(host.starts_with("https://"), "{host}");
    assert_eq!(Some(host), p.gateway_url());
    let container = p
        .gateway_listener_origin(&Vantage::Container, shared)
        .unwrap();
    assert!(container.starts_with("http://"), "{container}");
}

#[test]
fn without_a_gateway_there_is_no_listener() {
    let mut selection = Selection::modules(["unity-catalog-oss", "rustfs"]);
    selection.gateway.enabled = false;
    let p = plan(&selection);
    assert_eq!(p.gateway_listener_origin(&Vantage::Host, 9080), None);
}
