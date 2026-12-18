//! Neon Auth as the identity provider (#509): an environment that runs partly on Neon signs
//! users in with its branch's Neon Auth. The gateway runs the OAuth code flow, verifies every
//! request's JWT and forwards it, so a service behind it calls a Neon Function as the same user.

use std::path::{Path, PathBuf};

use olai_stack_topology::{
    DistributionManifest, EnvManifest, FeatureChoice, HostedConnection, HostedResource,
    HostedVendor, IntegrationState, MaterializedOutput, ModuleId, Plan, PlanCtx, PlanError,
    PlatformFeature, RELEASE_MANIFEST_FILE, Secrets, Selection, baseline_catalog,
};

const ISSUER: &str = "https://ep-example-123456.neonauth.eu-central-1.aws.neon.tech/neondb/auth";
const UC_AUDIENCE: &str = "https://unitycatalog.luminescent-lakehouse.dev";
const HEADWATERS_AUDIENCE: &str = "https://headwaters.luminescent-lakehouse.dev";

fn scenario_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/scenarios/neon-hybrid")
}

/// The `neon-hybrid` scenario (`identity = "neon-auth"`, `policy = "olai-pdp"`), with its
/// release manifest and, when `with_secrets`, its placeholder secrets.
fn scenario(with_secrets: bool) -> EnvManifest {
    let dir = scenario_dir();
    let mut manifest =
        EnvManifest::from_toml(&std::fs::read_to_string(dir.join("env.toml")).unwrap()).unwrap();
    if with_secrets {
        let secrets: Secrets = std::fs::read_to_string(dir.join("secrets.env"))
            .unwrap()
            .lines()
            .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
            .filter_map(|l| l.split_once('='))
            .collect();
        manifest.context.secrets = Some(secrets);
    }
    let release = std::fs::read_to_string(dir.join(RELEASE_MANIFEST_FILE)).unwrap();
    manifest.context.release_manifest = Some(DistributionManifest::from_json(&release).unwrap());
    manifest
}

fn with_identity(mut manifest: EnvManifest, choice: Option<FeatureChoice>) -> EnvManifest {
    manifest
        .selection
        .platform
        .set(PlatformFeature::Identity, choice);
    manifest
}

fn plan(manifest: &EnvManifest) -> Result<Plan, PlanError> {
    manifest.plan(&baseline_catalog())
}

fn file<'a>(out: &'a MaterializedOutput, path: &str) -> &'a str {
    &out.files
        .iter()
        .find(|f| f.path == path)
        .unwrap_or_else(|| panic!("no {path}"))
        .contents
}

fn yaml(text: &str) -> serde_yaml::Value {
    serde_yaml::from_str(text).unwrap()
}

/// The shared listener's HTTP filters, by name, in order.
fn http_filters(envoy: &serde_yaml::Value) -> Vec<serde_yaml::Value> {
    envoy["static_resources"]["listeners"][0]["filter_chains"][0]["filters"][0]["typed_config"]
        ["http_filters"]
        .as_sequence()
        .unwrap()
        .clone()
}

fn filter<'a>(filters: &'a [serde_yaml::Value], name: &str) -> &'a serde_yaml::Value {
    filters
        .iter()
        .find(|f| f["name"] == name)
        .unwrap_or_else(|| panic!("no {name} filter"))
}

fn identity_provider(plan: &Plan) -> Option<String> {
    plan.integrations
        .iter()
        .find(|i| i.module.as_str() == "envoy" && i.feature == PlatformFeature::Identity)
        .filter(|i| matches!(i.state, IntegrationState::Active { .. }))
        .map(|i| i.provider.to_string())
}

#[test]
fn neon_hybrid_signs_in_with_neon_auth_and_no_authelia() {
    let plan = plan(&scenario(true)).unwrap();
    assert!(plan.graph.module(&ModuleId::from("neon-auth")).is_some());
    assert!(plan.graph.module(&ModuleId::from("authelia")).is_none());
    assert!(plan.gateway.auth.is_none(), "no forward-auth");
    let jwt = plan.gateway.jwt.as_ref().expect("OIDC sign-in");
    assert_eq!(jwt.issuer, ISSUER);
    assert_eq!(jwt.jwks_uri, format!("{ISSUER}/.well-known/jwks.json"));
    assert_eq!(
        jwt.authorization_endpoint,
        format!("{ISSUER}/oauth2/authorize")
    );
    assert_eq!(jwt.token_endpoint, format!("{ISSUER}/oauth2/token"));
    assert_eq!(jwt.client_id, "placeholder-client-id");
    // The functions' OAuth resources, from the release manifest.
    assert_eq!(jwt.audiences, [HEADWATERS_AUDIENCE, UC_AUDIENCE]);
    assert_eq!(identity_provider(&plan).as_deref(), Some("neon-auth"));

    // Policy is `olai-pdp`, the function Unity Catalog asks; the gateway has no policy engine
    // it can call (olai-pdp serves no ext_authz), so its policy integration stays off.
    assert!(plan.gateway.policy.is_none());
    let uc_policy = plan
        .integrations
        .iter()
        .find(|i| i.module.as_str() == "unity-catalog-rs" && i.feature == PlatformFeature::Policy)
        .unwrap();
    assert!(
        matches!(uc_policy.state, IntegrationState::Active { .. }),
        "{uc_policy:?}"
    );

    // Binding the branch supplies its Neon Auth's URLs.
    let req = plan.neon_requirements();
    for var in ["NEON_AUTH_BASE_URL", "NEON_AUTH_JWKS_URL"] {
        assert!(req.vars.iter().any(|v| v == var), "{:?}", req.vars);
    }
    assert!(!req.vars.iter().any(|v| v == "NEON_AUTH_CLIENT_ID"));

    let oidc = plan.stack_facts.gateway_oidc.as_ref().unwrap();
    assert_eq!(oidc.origin, "https://neon-hybrid.localhost:9080");
    assert_eq!(
        oidc.redirect_uri,
        "https://neon-hybrid.localhost:9080/oauth2/callback"
    );
    assert_eq!(oidc.client_name, "trestle-neon-hybrid");
    assert_eq!(oidc.client_id_var.as_deref(), Some("NEON_AUTH_CLIENT_ID"));
}

#[test]
fn the_rendered_gateway_verifies_and_forwards_neon_auth_tokens() {
    let out = plan(&scenario(true)).unwrap().materialize().unwrap();
    let envoy_text = file(&out, "modules/envoy/envoy.yaml");
    assert!(
        !envoy_text.contains("envoy.filters.http.ext_authz"),
        "no ext_authz"
    );
    let envoy = yaml(envoy_text);
    let filters = http_filters(&envoy);
    let names: Vec<&str> = filters
        .iter()
        .map(|f| f["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "envoy.filters.http.header_mutation",
            "envoy.filters.http.oauth2",
            "envoy.filters.http.jwt_authn",
            "envoy.filters.http.router",
        ]
    );

    let stripped: Vec<&str> = filter(&filters, "envoy.filters.http.header_mutation")
        ["typed_config"]["mutations"]["request_mutations"]
        .as_sequence()
        .unwrap()
        .iter()
        .map(|m| m["remove"].as_str().unwrap())
        .collect();
    assert_eq!(
        stripped,
        [
            "Remote-User",
            "Remote-Email",
            "Remote-Name",
            "Remote-Groups"
        ]
    );

    let oauth2 = &filter(&filters, "envoy.filters.http.oauth2")["typed_config"]["config"];
    assert_eq!(oauth2["forward_bearer_token"], true);
    // Neon Auth refuses `client_secret_post`.
    assert_eq!(oauth2["auth_type"], "BASIC_AUTH");
    assert_eq!(
        oauth2["authorization_endpoint"],
        format!("{ISSUER}/oauth2/authorize").as_str()
    );
    assert_eq!(
        oauth2["token_endpoint"]["uri"],
        format!("{ISSUER}/oauth2/token").as_str()
    );
    assert_eq!(oauth2["resources"][1], UC_AUDIENCE);
    assert_eq!(oauth2["credentials"]["client_id"], "placeholder-client-id");
    assert_eq!(
        oauth2["pass_through_matcher"][0]["string_match"]["prefix"],
        "Bearer "
    );

    let provider =
        &filter(&filters, "envoy.filters.http.jwt_authn")["typed_config"]["providers"]["oidc"];
    assert_eq!(provider["issuer"], ISSUER);
    assert_eq!(provider["forward"], true);
    assert_eq!(provider["audiences"][1], UC_AUDIENCE);
    assert_eq!(
        provider["remote_jwks"]["http_uri"]["uri"],
        format!("{ISSUER}/.well-known/jwks.json").as_str()
    );
    assert_eq!(
        provider["claim_to_headers"][0]["header_name"],
        "Remote-User"
    );
    assert_eq!(provider["claim_to_headers"][0]["claim_name"], "sub");

    // The client secret and cookie key come from the gateway's environment, by name.
    let secrets = &envoy["static_resources"]["secrets"];
    assert_eq!(
        secrets[0]["generic_secret"]["secret"]["environment_variable"],
        "NEON_AUTH_CLIENT_SECRET"
    );
    assert_eq!(
        secrets[1]["generic_secret"]["secret"]["environment_variable"],
        "NEON_AUTH_COOKIE_KEY"
    );
    assert!(!envoy_text.contains("placeholder-secret"));
    let compose = yaml(file(&out, "modules/envoy/compose.yaml"));
    let env = &compose["services"]["envoy"]["environment"];
    for var in ["NEON_AUTH_CLIENT_SECRET", "NEON_AUTH_COOKIE_KEY"] {
        assert!(
            env.get(var).is_some_and(serde_yaml::Value::is_null),
            "{env:?}"
        );
    }
    // The issuer's host is a TLS cluster, verified against the system trust store.
    let cluster = envoy["static_resources"]["clusters"]
        .as_sequence()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "oidc_issuer")
        .unwrap();
    assert_eq!(
        cluster["transport_socket"]["typed_config"]["sni"],
        "ep-example-123456.neonauth.eu-central-1.aws.neon.tech"
    );
}

#[test]
fn local_services_take_the_identity_from_the_verified_token() {
    let out = plan(&scenario(true)).unwrap().materialize().unwrap();
    let omnigent = yaml(file(&out, "modules/omnigent/compose.yaml"));
    let env = &omnigent["services"]["omnigent"]["environment"];
    assert_eq!(env["OMNIGENT_AUTH_PROVIDER"], "header");
    // The token carries the user's `sub`, no e-mail.
    assert_eq!(env["OMNIGENT_AUTH_HEADER"], "Remote-User");

    // MLflow passes the caller's token on to the Unity Catalog function.
    let mlflow = yaml(file(&out, "modules/mlflow/compose.yaml"));
    assert_eq!(
        mlflow["services"]["mlflow"]["environment"]["TRESTLE_UC_FORWARD_CALLER_TOKEN"],
        "1"
    );
    let registry = file(
        &out,
        "modules/mlflow/uc-registry/trestle_mlflow_uc_registry.py",
    );
    assert!(registry.contains("def caller_bearer()"), "{registry}");
    assert!(registry.contains("MlflowHostCreds(host=creds.host, token=token)"));
}

#[test]
fn the_branch_trusts_the_gateway_and_registers_its_client() {
    let out = plan(&scenario(true)).unwrap().materialize().unwrap();
    let config = olai_stack_topology::DeployConfig::parse(file(&out, "neon/deploy.toml")).unwrap();
    assert_eq!(
        config.auth.trusted_domains,
        ["https://neon-hybrid.localhost:9080"]
    );
    let step = out
        .deploy
        .iter()
        .find(|s| s.module.as_ref().is_some_and(|m| m.as_str() == "neon-auth"))
        .expect("the neon-auth deploy step");
    assert_eq!(step.title, "Register the gateway with Neon Auth");
    let script = &step.script.as_ref().unwrap().body;
    assert!(
        script.contains("--type confidential --skip-consent"),
        "{script}"
    );
    assert!(
        script.contains("redirect='https://neon-hybrid.localhost:9080/oauth2/callback'"),
        "{script}"
    );
    assert!(script.contains(&format!("'{UC_AUDIENCE}'")), "{script}");
    assert!(
        script.contains("save_secret 'NEON_AUTH_CLIENT_SECRET'"),
        "{script}"
    );
    // Adding a domain the branch trusts already fails, so it's listed first.
    assert!(script.contains("auth domain list"), "{script}");
    // It runs after the release deploy, which configures the OAuth server.
    let order = |owner: &str| {
        out.deploy
            .iter()
            .position(|s| s.script.as_ref().is_some_and(|x| x.path.contains(owner)))
            .unwrap()
    };
    assert!(order("neon-deploy") < order("neon-auth-client"));
}

#[test]
fn unresolved_neon_auth_urls_keep_the_gateway_from_starting() {
    // Rendered without the branch's secrets: the issuer stays a reference, and Compose refuses
    // the gateway until a render resolves it.
    let out = plan(&scenario(false)).unwrap().materialize().unwrap();
    let envoy = file(&out, "modules/envoy/envoy.yaml");
    assert!(
        envoy.contains("issuer: \"${NEON_AUTH_BASE_URL}\""),
        "{envoy}"
    );
    assert!(envoy.contains("uri: \"${NEON_AUTH_JWKS_URL}\""), "{envoy}");
    assert!(envoy.contains("address: ${NEON_AUTH_BASE_URL}"), "{envoy}");
    let compose = file(&out, "modules/envoy/compose.yaml");
    assert!(compose.contains("TRESTLE_GATEWAY_RENDERED"), "{compose}");
    assert!(compose.contains("NEON_AUTH_BASE_URL"), "{compose}");
    // The client id too, which is no cluster's host.
    assert!(
        compose.contains("NEON_AUTH_BASE_URL and NEON_AUTH_CLIENT_ID and NEON_AUTH_JWKS_URL"),
        "{compose}"
    );
}

#[test]
fn identity_on_by_default_is_neon_auth_on_neon_and_authelia_elsewhere() {
    let on_neon = plan(&with_identity(scenario(true), Some(FeatureChoice::Default))).unwrap();
    assert_eq!(identity_provider(&on_neon).as_deref(), Some("neon-auth"));

    // Local only: Authelia, signing in over OpenID Connect from inside the stack.
    let local = baseline_catalog()
        .plan(
            &Selection::modules(["mlflow"]).with_feature(PlatformFeature::Identity),
            &PlanCtx::default(),
        )
        .unwrap();
    assert_eq!(identity_provider(&local).as_deref(), Some("authelia"));
    let jwt = local
        .gateway
        .jwt
        .as_ref()
        .expect("Authelia signs in over OIDC");
    assert_eq!(jwt.provider.as_str(), "authelia");
    assert!(jwt.portal.is_some() && local.gateway.auth.is_none());

    // A Neon bucket alone makes it a Neon environment too.
    let mut storage_only = Selection::modules(["mlflow", "neon-storage"]);
    storage_only
        .platform
        .set(PlatformFeature::Identity, Some(FeatureChoice::Default));
    let err = baseline_catalog()
        .plan(&storage_only, &PlanCtx::default())
        .unwrap_err();
    assert!(
        matches!(&err, PlanError::AuthProviderMisconfigured { module, .. } if module.as_str() == "neon-auth"),
        "{err:?}"
    );
}

#[test]
fn an_explicit_identity_provider_wins_on_neon() {
    let authelia = plan(&with_identity(
        scenario(true),
        Some(FeatureChoice::Provider(ModuleId::from("authelia"))),
    ))
    .unwrap();
    assert_eq!(identity_provider(&authelia).as_deref(), Some("authelia"));
    // Authelia's issuer is on the gateway, not the branch's Neon Auth.
    let oidc = authelia
        .stack_facts
        .gateway_oidc
        .as_ref()
        .expect("OIDC sign-in");
    assert_eq!(oidc.provider.as_str(), "authelia");
    assert!(oidc.issuer.ends_with("/authelia"), "{}", oidc.issuer);
    assert!(oidc.tls_trust.is_some() && authelia.gateway.auth.is_none());
}

#[test]
fn an_environment_has_one_identity_provider() {
    // Listing one provider while selecting another is refused. (Listing Authelia in a pre-v7
    // manifest is its legacy way to turn sign-in on, which a selected provider overrides.)
    let mut both = with_identity(
        scenario(true),
        Some(FeatureChoice::Provider(ModuleId::from("authelia"))),
    );
    both.selection.modules.push(ModuleId::from("neon-auth"));
    let err = plan(&both).unwrap_err();
    let PlanError::ConflictingRoleProviders { role, providers } = &err else {
        panic!("{err:?}");
    };
    assert_eq!(role, "auth");
    assert_eq!(
        providers,
        &[ModuleId::from("authelia"), ModuleId::from("neon-auth")]
    );

    // Listing it alone turns its feature on, even where the feature is on by default.
    for choice in [None, Some(FeatureChoice::Default)] {
        let mut listed = with_identity(scenario(true), choice);
        listed.selection.modules.push(ModuleId::from("neon-auth"));
        assert_eq!(
            identity_provider(&plan(&listed).unwrap()).as_deref(),
            Some("neon-auth")
        );
    }
}

#[test]
fn without_audiences_neon_auth_is_refused() {
    // The release's functions declare no OAuth resource, so there is no audience to check.
    let mut manifest = scenario(true);
    for function in manifest
        .context
        .release_manifest
        .as_mut()
        .unwrap()
        .functions
        .values_mut()
    {
        function.oauth_resource = None;
    }
    let err = plan(&manifest).unwrap_err();
    let PlanError::AuthProviderMisconfigured { module, reason } = &err else {
        panic!("{err:?}");
    };
    assert_eq!(module.as_str(), "neon-auth");
    assert!(reason.contains("oauthResource"), "{reason}");
}

#[test]
fn policy_without_identity_leaves_the_gateway_unchecked() {
    // The decision point still serves the services that ask it; the gateway has no sign-in
    // to decide on, so it doesn't ask.
    let plan = plan(&with_identity(scenario(true), None)).unwrap();
    assert!(plan.gateway.jwt.is_none() && plan.gateway.policy.is_none());
    assert!(
        !plan
            .integrations
            .iter()
            .any(|i| i.module.as_str() == "envoy" && i.is_active())
    );
}

#[test]
fn neon_auth_needs_no_hosted_resource() {
    // It runs nothing: no fragment, no compose include, no service.
    let plan = plan(&scenario(true)).unwrap();
    assert!(plan.services[&ModuleId::from("neon-auth")].is_empty());
    let out = plan.materialize().unwrap();
    assert!(
        out.files
            .iter()
            .all(|f| !f.path.starts_with("modules/neon-auth/"))
    );
    assert!(!file(&out, "compose.yaml").contains("neon-auth"));
    // Hosting it like a resource is refused: it is not a hosted provider.
    let mut hosted = scenario(true);
    hosted.selection.hosted.insert(
        ModuleId::from("neon-auth"),
        HostedResource {
            cloud: None,
            site: None,
            vendor: Some(HostedVendor::Neon),
            connection: HostedConnection::Function { url: None },
        },
    );
    assert!(matches!(plan_err(&hosted), PlanError::InvalidHosted { .. }));
}

fn plan_err(manifest: &EnvManifest) -> PlanError {
    plan(manifest).unwrap_err()
}
