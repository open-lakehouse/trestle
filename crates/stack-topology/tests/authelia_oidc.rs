//! Authelia as the stack's OpenID Connect provider: the gateway signs browsers in with it (code
//! flow, JWT access tokens), routes its pages, and reaches its issuer at the gateway's own secure
//! origin, which services in the stack resolve to the gateway too.

use olai_stack_topology::{
    FeatureChoice, MaterializedOutput, ModuleId, Plan, PlanCtx, PlatformFeature, Selection,
    baseline_catalog,
};
use serde_yaml::Value;

const ORIGIN: &str = "https://demo.localhost:9080";
const ISSUER: &str = "https://demo.localhost:9080/authelia";

fn plan_with(modules: &[&str], policy: Option<&str>) -> Plan {
    let mut selection = Selection::modules(modules.iter().copied());
    selection.platform.set(
        PlatformFeature::Identity,
        Some(FeatureChoice::Provider(ModuleId::from("authelia"))),
    );
    if let Some(policy) = policy {
        selection.platform.set(
            PlatformFeature::Policy,
            Some(FeatureChoice::Provider(ModuleId::from(policy))),
        );
    }
    baseline_catalog()
        .plan(
            &selection,
            &PlanCtx {
                env_name: "demo".into(),
                ..PlanCtx::default()
            },
        )
        .expect("plan should succeed")
}

fn file<'a>(out: &'a MaterializedOutput, path: &str) -> &'a str {
    out.files
        .iter()
        .find(|f| f.path == path)
        .map(|f| f.contents.as_str())
        .unwrap_or_else(|| panic!("expected {path}"))
}

fn yaml(out: &MaterializedOutput, path: &str) -> Value {
    serde_yaml::from_str(file(out, path)).unwrap_or_else(|e| panic!("{path}: {e}"))
}

/// The shared listener's HTTP connection manager.
fn shared(envoy: &Value) -> &Value {
    &envoy["static_resources"]["listeners"][0]["filter_chains"][0]["filters"][0]["typed_config"]
}

fn filter<'a>(hcm: &'a Value, name: &str) -> &'a Value {
    hcm["http_filters"]
        .as_sequence()
        .unwrap()
        .iter()
        .find(|f| f["name"].as_str() == Some(name))
        .unwrap_or_else(|| panic!("no {name} filter"))
}

#[test]
fn the_gateway_signs_in_with_authelia_over_openid_connect() {
    let plan = plan_with(&["mlflow"], None);
    assert!(plan.gateway.auth.is_none(), "no forward-auth");
    let jwt = plan.gateway.jwt.as_ref().expect("OIDC sign-in");
    assert_eq!(jwt.provider.as_str(), "authelia");
    assert_eq!(jwt.issuer, ISSUER);
    assert_eq!(jwt.jwks_uri, format!("{ISSUER}/jwks.json"));
    assert_eq!(
        jwt.authorization_endpoint,
        format!("{ISSUER}/api/oidc/authorization")
    );
    assert_eq!(jwt.token_endpoint, format!("{ISSUER}/api/oidc/token"));
    assert_eq!(jwt.client_id, "trestle-gateway");
    assert_eq!(jwt.audiences, [ORIGIN]);
    assert_eq!(
        jwt.scopes,
        ["openid", "profile", "email", "groups", "trestle"]
    );
    let portal = jwt.portal.as_ref().expect("Authelia runs in the stack");
    assert_eq!(
        (portal.prefix.as_str(), portal.cluster.as_str()),
        ("/authelia", "authelia")
    );
    // The user, from the token's claims; groups comma-joined (a list claim would be base64).
    let headers: Vec<(&str, &str)> = jwt
        .claim_headers
        .iter()
        .map(|(h, c)| (h.as_str(), c.as_str()))
        .collect();
    assert_eq!(
        headers,
        [
            ("Remote-User", "preferred_username"),
            ("Remote-Email", "email"),
            ("Remote-Name", "name"),
            ("Remote-Groups", "groups_csv"),
        ]
    );

    // The token endpoint and JWKS are fetched over the gateway's own listener, on the secure
    // origin's name, verified against its local CA.
    let cluster = plan
        .gateway
        .clusters
        .iter()
        .find(|c| c.name == jwt.token_cluster)
        .unwrap();
    assert_eq!((cluster.host.as_str(), cluster.port), ("127.0.0.1", 10000));
    assert_eq!(cluster.tls.as_deref(), Some("demo.localhost"));
    assert_eq!(cluster.trusted_ca.as_deref(), Some("/certs/ca.pem"));
    assert_eq!(jwt.jwks_cluster, jwt.token_cluster);

    // Services verify the same tokens: the issuer, and the trust to reach it.
    let oidc = plan.stack_facts.gateway_oidc.as_ref().unwrap();
    assert_eq!(oidc.issuer, ISSUER);
    assert_eq!(oidc.redirect_uris, [format!("{ORIGIN}/oauth2/callback")]);
    assert_eq!(oidc.signing_alg.as_deref(), Some("RS256"));
    assert_eq!(oidc.users_config.as_deref(), Some("authelia_users"));
    let service = oidc.service_client.as_ref().unwrap();
    assert_eq!(
        (service.client_id.as_str(), service.secret_var.as_str()),
        ("trestle-service", "OIDC_SERVICE_CLIENT_SECRET")
    );
    assert_eq!(oidc.tls_trust.as_ref().unwrap().ca_pem, "/certs/ca.pem");
}

#[test]
fn envoy_routes_authelias_pages_without_signing_them_in() {
    let plan = plan_with(&["mlflow"], Some("opa"));
    let out = plan.materialize().unwrap();
    let envoy = yaml(&out, "modules/envoy/envoy.yaml");
    let hcm = shared(&envoy);

    // The portal route is first, with the token check and the policy check off.
    let portal = &hcm["route_config"]["virtual_hosts"][0]["routes"][0];
    assert_eq!(portal["match"]["prefix"].as_str(), Some("/authelia"));
    assert_eq!(portal["route"]["cluster"].as_str(), Some("authelia"));
    for name in [
        "envoy.filters.http.jwt_authn",
        "envoy.filters.http.ext_authz.policy",
    ] {
        assert_eq!(
            portal["typed_per_filter_config"][name]["disabled"].as_bool(),
            Some(true),
            "{name}"
        );
    }
    // The code flow lets the portal through (it is the sign-in), and asks for the scopes.
    let oauth2 = &filter(hcm, "envoy.filters.http.oauth2")["typed_config"]["config"];
    let through: Vec<&str> = oauth2["pass_through_matcher"]
        .as_sequence()
        .unwrap()
        .iter()
        .map(|m| m["name"].as_str().unwrap())
        .collect();
    assert_eq!(through, ["authorization", ":path"]);
    assert_eq!(
        oauth2["pass_through_matcher"][1]["string_match"]["prefix"].as_str(),
        Some("/authelia/")
    );
    assert_eq!(oauth2["auth_scopes"].as_sequence().unwrap().len(), 5);
    let jwt_authn =
        &filter(hcm, "envoy.filters.http.jwt_authn")["typed_config"]["providers"]["oidc"];
    assert_eq!(jwt_authn["issuer"].as_str(), Some(ISSUER));
    // The keys come through this very listener: it can't wait for them to start.
    assert_eq!(
        jwt_authn["remote_jwks"]["async_fetch"]["fast_listener"].as_bool(),
        Some(true)
    );

    // In-network callers reach the secure origin at the host's port too.
    let listener = &envoy["static_resources"]["listeners"][0];
    assert_eq!(
        listener["additional_addresses"][0]["address"]["socket_address"]["port_value"].as_u64(),
        Some(9080)
    );
    let issuer = envoy["static_resources"]["clusters"]
        .as_sequence()
        .unwrap()
        .iter()
        .find(|c| c["name"].as_str() == Some("oidc_issuer"))
        .unwrap();
    assert_eq!(issuer["type"].as_str(), Some("STATIC"));
    assert_eq!(
        issuer["transport_socket"]["typed_config"]["common_tls_context"]["validation_context"]
            ["trusted_ca"]["filename"]
            .as_str(),
        Some("/certs/ca.pem")
    );

    // The gateway holds the origin's name in the network and waits for Authelia.
    let fragment = yaml(&out, "modules/envoy/compose.yaml");
    let gateway = &fragment["services"]["envoy"];
    let aliases: Vec<&str> = gateway["networks"]["default"]["aliases"]
        .as_sequence()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap())
        .collect();
    assert!(aliases.contains(&"demo.localhost"), "{aliases:?}");
    assert_eq!(
        gateway["depends_on"]["authelia"]["condition"].as_str(),
        Some("service_healthy")
    );
    let env = gateway["environment"].as_mapping().unwrap();
    for var in ["OIDC_GATEWAY_CLIENT_SECRET", "OIDC_COOKIE_KEY"] {
        assert!(env.contains_key(var), "{var}");
    }
}

#[test]
fn authelia_serves_the_clients_with_no_secret_in_the_render() {
    let plan = plan_with(&["mlflow"], None);
    let out = plan.materialize().unwrap();
    let config = file(&out, "modules/authelia/configuration.yml");
    // Every double-brace action is Authelia's own (its `template` filter), reading the
    // environment or the keys volume when it starts.
    assert!(
        config.contains(r#"hmac_secret: '{{ env "OIDC_HMAC_SECRET" }}'"#),
        "{config}"
    );
    assert!(
        config.contains(r#"{{ secret "/keys/oidc.pem" | mindent 10 "|" | msquote }}"#),
        "{config}"
    );
    assert!(!config.contains("$plaintext$"), "{config}");
    let doc: Value = serde_yaml::from_str(config).unwrap();
    let clients = doc["identity_providers"]["oidc"]["clients"]
        .as_sequence()
        .unwrap();
    let gateway = &clients[0];
    assert_eq!(gateway["client_id"].as_str(), Some("trestle-gateway"));
    assert_eq!(
        gateway["client_secret"].as_str(),
        Some(r#"{{ secret "/keys/trestle-gateway.digest" }}"#)
    );
    assert_eq!(
        gateway["redirect_uris"][0].as_str(),
        Some("https://demo.localhost:9080/oauth2/callback")
    );
    assert_eq!(
        gateway["access_token_signed_response_alg"].as_str(),
        Some("RS256")
    );
    assert_eq!(gateway["audience"][0].as_str(), Some(ORIGIN));
    assert_eq!(gateway["consent_mode"].as_str(), Some("implicit"));
    let service = &clients[1];
    assert_eq!(service["client_id"].as_str(), Some("trestle-service"));
    assert_eq!(
        service["grant_types"][0].as_str(),
        Some("client_credentials")
    );
    assert_eq!(
        service["access_token_signed_response_alg"].as_str(),
        Some("RS256")
    );
    assert!(
        doc["definitions"]["user_attributes"]["groups_csv"]["expression"]
            .as_str()
            .is_some()
    );

    // Authelia reads the signing key and the clients' digests from the volume `authelia-keys`
    // fills on every `up`; only the HMAC key comes in its environment.
    let fragment = yaml(&out, "modules/authelia/compose.yaml");
    let authelia = &fragment["services"]["authelia"];
    let env = authelia["environment"].as_mapping().unwrap();
    assert_eq!(
        env.get("X_AUTHELIA_CONFIG_FILTERS").and_then(Value::as_str),
        Some("template")
    );
    assert!(env.contains_key("OIDC_HMAC_SECRET"));
    assert!(!env.contains_key("OIDC_GATEWAY_CLIENT_SECRET"));
    assert_eq!(
        authelia["depends_on"]["authelia-keys"]["condition"].as_str(),
        Some("service_completed_successfully")
    );
    let keys = &fragment["services"]["authelia-keys"];
    let script = keys["entrypoint"][2].as_str().unwrap();
    assert!(
        script.contains("authelia crypto pair rsa generate"),
        "{script}"
    );
    assert!(
        script.contains(r#"digest "$$OIDC_GATEWAY_CLIENT_SECRET" > /keys/trestle-gateway.digest"#),
        "{script}"
    );
    assert!(
        script.contains(r#"digest "$$OIDC_SERVICE_CLIENT_SECRET" > /keys/trestle-service.digest"#),
        "{script}"
    );

    // Every secret is declared, and minted once per environment.
    let declared = plan.declared_secrets();
    for var in [
        "OIDC_HMAC_SECRET",
        "OIDC_GATEWAY_CLIENT_SECRET",
        "OIDC_SERVICE_CLIENT_SECRET",
        "OIDC_COOKIE_KEY",
    ] {
        let secret = declared
            .iter()
            .find(|s| s.name == var)
            .unwrap_or_else(|| panic!("{var} is declared"));
        assert!(secret.minted, "{var} is minted");
    }
}

#[test]
fn a_gated_dedicated_listener_is_a_callback_too() {
    // Rivers' UI is on its own listener behind the sign-in: it returns there.
    let plan = plan_with(&["rivers"], None);
    let rivers = plan
        .gateway
        .listeners
        .iter()
        .skip(1)
        .find(|l| l.gated)
        .expect("a gated dedicated listener");
    let oidc = plan.stack_facts.gateway_oidc.as_ref().unwrap();
    assert_eq!(
        oidc.redirect_uris,
        [
            format!("{ORIGIN}/oauth2/callback"),
            format!(
                "https://demo.localhost:{}/oauth2/callback",
                rivers.host_port
            ),
        ]
    );
    let out = plan.materialize().unwrap();
    let config = file(&out, "modules/authelia/configuration.yml");
    assert!(
        config.contains(&format!(
            "- https://demo.localhost:{}/oauth2/callback",
            rivers.host_port
        )),
        "{config}"
    );
}

#[test]
fn the_decision_point_takes_the_identity_the_gateway_verified() {
    // Its token check takes EdDSA only, so with Authelia's RS256 tokens it reads the identity
    // headers the gateway set from the token it verified.
    let plan = plan_with(&["mlflow"], Some("olai-pdp"));
    let out = plan.materialize().unwrap();
    let pdp = yaml(&out, "modules/olai-pdp/compose.yaml");
    let env = pdp["services"]["olai-pdp"]["environment"]
        .as_mapping()
        .unwrap();
    assert!(!env.contains_key("PDP_EXT_AUTHZ_JWT_ISSUER"));
    assert_eq!(
        env.get("PDP_UNRESOLVED_PRINCIPALS").and_then(Value::as_str),
        Some("user")
    );
}

#[test]
fn omnigent_keeps_the_email_the_token_carries() {
    let plan = plan_with(&["mlflow", "omnigent"], None);
    let out = plan.materialize().unwrap();
    let fragment = file(&out, "modules/omnigent/compose.yaml");
    assert!(
        fragment.contains("OMNIGENT_AUTH_HEADER: Remote-Email"),
        "{fragment}"
    );
}
