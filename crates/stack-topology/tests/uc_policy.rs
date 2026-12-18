//! The open-source Unity Catalog server with a policy engine: with identity and policy on, it
//! authorizes its callers, signing them in with the identity provider's tokens and asking the
//! engine (OPA's decision API) about each privilege check.

use std::path::Path;

use olai_stack_topology::projection::export::{ExportMeta, Generator, plan_export};
use olai_stack_topology::{
    DistributionManifest, EnvManifest, FeatureChoice, HostedConnection, HostedResource,
    HostedVendor, IntegrationState, MaterializedOutput, ModuleId, Plan, PlatformFeature,
    RELEASE_MANIFEST_FILE, Secrets, Selection, baseline_catalog,
};

mod support;

const ISSUER: &str = "https://ep-example-123456.neonauth.eu-central-1.aws.neon.tech/neondb/auth";

/// The `neon-hybrid` scenario with the Java Unity Catalog server, in the stack, in place of
/// mangrove's function, and `policy` filled by `policy`.
fn on_neon(policy: &str) -> EnvManifest {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/scenarios/neon-hybrid");
    let mut manifest =
        EnvManifest::from_toml(&std::fs::read_to_string(dir.join("env.toml")).unwrap()).unwrap();
    let secrets: Secrets = std::fs::read_to_string(dir.join("secrets.env"))
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .collect();
    manifest.context.secrets = Some(secrets);
    let release = std::fs::read_to_string(dir.join(RELEASE_MANIFEST_FILE)).unwrap();
    manifest.context.release_manifest = Some(DistributionManifest::from_json(&release).unwrap());
    let selection = &mut manifest.selection;
    for module in &mut selection.modules {
        if module.as_str() == "unity-catalog-rs" {
            *module = ModuleId::from("unity-catalog-oss");
        }
    }
    selection.modules.retain(|m| m.as_str() != "olai-pdp");
    selection.hosted.remove(&ModuleId::from("unity-catalog-rs"));
    selection.hosted.remove(&ModuleId::from("olai-pdp"));
    selection.platform.set(
        PlatformFeature::Policy,
        Some(FeatureChoice::Provider(ModuleId::from(policy))),
    );
    manifest
}

fn plan(manifest: &EnvManifest) -> Plan {
    manifest.plan(&baseline_catalog()).unwrap()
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
    &out.files
        .iter()
        .find(|f| f.path == path)
        .unwrap_or_else(|| panic!("no {path}"))
        .contents
}

const SERVER_PROPERTIES: &str = "modules/unity-catalog-oss/secrets/server.properties";
const COMPOSE: &str = "modules/unity-catalog-oss/compose.yaml";

#[test]
fn it_asks_opa_about_each_privilege_check() {
    let plan = plan(&on_neon("opa"));
    assert_eq!(
        state(&plan, "unity-catalog-oss", PlatformFeature::Policy),
        IntegrationState::Active {
            protocol: "opa-decision-http".into(),
            endpoint: Some("http://opa:8181/v1/data/uc/authz".into()),
        }
    );
    assert!(matches!(
        state(&plan, "unity-catalog-oss", PlatformFeature::Identity),
        IntegrationState::Active { protocol, .. } if protocol == "oidc-jwt"
    ));

    let out = plan.materialize().unwrap();
    let properties = file(&out, SERVER_PROPERTIES);
    for line in [
        "server.authorization=enable",
        "server.authorization.provider=opa",
        "server.authorization.opa.decision-url=http://opa:8181/v1/data/uc/authz",
    ] {
        assert!(properties.lines().any(|l| l == line), "{properties}");
    }
    assert!(!properties.contains("server.authorization=disable"));

    let compose: serde_yaml::Value = serde_yaml::from_str(file(&out, COMPOSE)).unwrap();
    let services = &compose["services"];
    let env = &services["unitycatalog"]["environment"];
    assert_eq!(env["UC_SERVER_ALLOWED_ISSUERS"].as_str(), Some(ISSUER));
    assert!(
        env["UC_SERVER_AUDIENCES"]
            .as_str()
            .is_some_and(|a| !a.is_empty()),
        "{env:?}"
    );
    // Probed without a token, on the observability port.
    let probe = format!("{:?}", services["unitycatalog"]["healthcheck"]["test"]);
    assert!(probe.contains("8090/readyz"), "{probe}");
    // Storage is registered as the server's admin.
    assert_eq!(
        services["unitycatalog-storage"]["depends_on"]["unitycatalog-admin-token"]["condition"]
            .as_str(),
        Some("service_completed_successfully")
    );
    assert!(compose["volumes"]["unitycatalog-conf"].is_null());
    assert!(
        compose["volumes"]
            .as_mapping()
            .is_some_and(|v| v.contains_key("unitycatalog-conf"))
    );
    let bootstrap = file(&out, "modules/unity-catalog-oss/bootstrap_storage.py");
    assert!(bootstrap.contains("/unitycatalog-conf/admin-token"));

    // The engine's policy for it allows everything until the operator replaces it.
    let policy = out
        .files
        .iter()
        .find(|f| f.path == "policies/uc_authz.rego")
        .unwrap();
    assert!(policy.preserve && policy.contents.contains("default allow := true"));
    let readme = file(&out, "README.md");
    assert!(readme.contains("Add Unity Catalog's users"), "{readme}");
    assert!(
        readme.contains("Write your authorization policies"),
        "{readme}"
    );

    // The export lists the admin-token one-shot with the module's other containers.
    let meta = ExportMeta {
        generator: Generator {
            name: "trestle".into(),
            version: "0.0.0-test".into(),
            revision: None,
        },
        baseline: "olai-stack-topology@test".into(),
    };
    let manifest = on_neon("opa");
    let export = plan_export(&plan, &out, &manifest, &baseline_catalog(), &meta).unwrap();
    let export = serde_json::to_value(&export).unwrap();
    assert!(
        export["containers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "unitycatalog-admin-token"),
        "{:?}",
        export["containers"]
    );
}

#[test]
fn without_a_policy_engine_it_stays_open() {
    // Identity alone would authorize with Unity Catalog's own grants: it needs the engine too.
    let mut manifest = on_neon("opa");
    manifest
        .selection
        .platform
        .set(PlatformFeature::Policy, None);
    let plan = plan(&manifest);
    assert_eq!(
        state(&plan, "unity-catalog-oss", PlatformFeature::Identity),
        IntegrationState::Incompatible {
            reason: "it needs its policy integration on too".into()
        }
    );
    let out = plan.materialize().unwrap();
    assert!(file(&out, SERVER_PROPERTIES).contains("server.authorization=disable"));
    assert!(!file(&out, COMPOSE).contains("unitycatalog-admin-token"));
    assert!(!file(&out, "README.md").contains("Add Unity Catalog's users"));
}

#[test]
fn forward_auth_sign_in_leaves_it_open() {
    // A forward-auth provider asserts identity in the gateway's headers, which Unity Catalog
    // doesn't read: it verifies OpenID Connect tokens itself.
    let selection = Selection::modules(["unity-catalog-oss"])
        .with_feature(PlatformFeature::Identity)
        .with_feature(PlatformFeature::Policy);
    let plan = support::forward_auth_catalog()
        .plan(&selection, &Default::default())
        .unwrap();
    let IntegrationState::Incompatible { reason } =
        state(&plan, "unity-catalog-oss", PlatformFeature::Identity)
    else {
        panic!("identity should be incompatible");
    };
    assert!(
        reason.contains("`authelia` doesn't serve oidc-jwt"),
        "{reason}"
    );
    assert!(
        reason.contains("verifies the identity provider's"),
        "{reason}"
    );
    assert!(matches!(
        state(&plan, "unity-catalog-oss", PlatformFeature::Policy),
        IntegrationState::Incompatible { .. }
    ));
    // The gateway still asks OPA about every request.
    assert!(plan.gateway.policy.is_some());
    let out = plan.materialize().unwrap();
    assert!(file(&out, SERVER_PROPERTIES).contains("server.authorization=disable"));
}

#[test]
fn it_asks_olai_pdp_on_its_trusted_listener() {
    let plan = plan(&on_neon("olai-pdp"));
    assert_eq!(
        state(&plan, "unity-catalog-oss", PlatformFeature::Policy),
        IntegrationState::Active {
            protocol: "opa-decision-http".into(),
            endpoint: Some("http://olai-pdp:8181/v1/data/uc/authz".into()),
        }
    );
    let out = plan.materialize().unwrap();
    assert!(file(&out, SERVER_PROPERTIES).lines().any(
        |l| l == "server.authorization.opa.decision-url=http://olai-pdp:8181/v1/data/uc/authz"
    ));
    let policy = out
        .files
        .iter()
        .find(|f| f.path == "policies/olai-pdp-uc.cedar")
        .unwrap();
    assert!(
        policy.preserve
            && policy
                .contents
                .contains("UnityCatalogOpa::Action::\"SELECT\"")
    );
    assert!(file(&out, "README.md").contains("Write the decision point's policies"));
}

#[test]
fn a_hosted_decision_point_has_no_trusted_listener() {
    // As a function its URL is public: there is no network to trust, and Unity Catalog's Java
    // server sends no credential.
    let mut manifest = on_neon("olai-pdp");
    manifest.selection.modules.push(ModuleId::from("olai-pdp"));
    manifest.selection.hosted.insert(
        ModuleId::from("olai-pdp"),
        HostedResource {
            cloud: None,
            site: None,
            vendor: Some(HostedVendor::NeonFunction),
            connection: HostedConnection::Function { url: None },
        },
    );
    let plan = plan(&manifest);
    assert_eq!(
        state(&plan, "unity-catalog-oss", PlatformFeature::Policy),
        IntegrationState::Incompatible {
            reason: "`olai-pdp` serves opa-decision-http only in the stack, and it is hosted"
                .into()
        }
    );
    let out = plan.materialize().unwrap();
    assert!(file(&out, SERVER_PROPERTIES).contains("server.authorization=disable"));
}

/// Unity Catalog (OSS) with Authelia for identity and `policy` as its engine, in a local stack.
fn with_authelia(policy: &str) -> Plan {
    let selection = Selection::modules(["postgres", "rustfs", "unity-catalog-oss"])
        .with_feature(PlatformFeature::Identity)
        .with_feature(PlatformFeature::Policy);
    let mut selection = selection;
    selection.platform.set(
        PlatformFeature::Policy,
        Some(FeatureChoice::Provider(ModuleId::from(policy))),
    );
    baseline_catalog()
        .plan(
            &selection,
            &olai_stack_topology::PlanCtx {
                env_name: "local".into(),
                ..Default::default()
            },
        )
        .unwrap()
}

#[test]
fn authelia_makes_it_authorize_in_a_local_stack() {
    for policy in ["opa", "olai-pdp"] {
        let plan = with_authelia(policy);
        assert!(
            matches!(
                state(&plan, "unity-catalog-oss", PlatformFeature::Identity),
                IntegrationState::Active { .. }
            ),
            "{policy}"
        );
        let out = plan.materialize().unwrap();
        assert!(file(&out, SERVER_PROPERTIES).contains("server.authorization=enable"));
        let compose = file(&out, COMPOSE);
        // Authelia's issuer, on the gateway's secure origin: the same URL in the network as on
        // the host, so the server fetches its keys where browsers sign in.
        for line in [
            r#"UC_SERVER_ALLOWED_ISSUERS: "https://local.localhost:9080/authelia""#,
            r#"UC_SERVER_ALLOWED_JWKS_URIS: "https://local.localhost:9080/authelia/jwks.json""#,
            r#"UC_SERVER_AUDIENCES: "https://local.localhost:9080""#,
        ] {
            assert!(compose.contains(line), "{line} in {compose}");
        }
        // It trusts the gateway's CA, and resolves the `*.localhost` origin through the JDK.
        assert!(
            compose.contains("-Djavax.net.ssl.trustStore=/certs/truststore.p12"),
            "{compose}"
        );
        assert!(
            compose.contains("-Dcom.linecorp.armeria.useJdkDnsResolver=true"),
            "{compose}"
        );
        assert!(compose.contains("gateway-certs:/certs:ro"), "{compose}");
        // Authelia's users, and its service client, are added to Unity Catalog as its admin.
        assert!(compose.contains("unitycatalog-admin-token:"), "{compose}");
        assert!(compose.contains("unitycatalog-users:"), "{compose}");
        assert!(compose.contains("source: authelia_users"), "{compose}");
        let users = file(&out, "modules/unity-catalog-oss/bootstrap_users.py");
        assert!(
            users.contains(r#""trestle-service@clients.invalid""#),
            "{users}"
        );
        assert!(users.contains("scim2/Users"), "{users}");
        // The deployment step says so, and how a script signs in as the service client.
        let readme = file(&out, "README.md");
        assert!(
            readme.contains("the `unitycatalog-users` one-shot\nadds them"),
            "{readme}"
        );
        assert!(
            readme.contains("https://local.localhost:9080/authelia/api/oidc/token"),
            "{readme}"
        );
    }
}

#[test]
fn without_storage_it_still_adds_the_users() {
    let selection = Selection::modules(["unity-catalog-oss"])
        .with_feature(PlatformFeature::Identity)
        .with_feature(PlatformFeature::Policy);
    let mut selection = selection;
    selection.knob_overrides.insert(
        ModuleId::from("unity-catalog-oss"),
        [("embedded_metadata".to_string(), "true".to_string())].into(),
    );
    let plan = baseline_catalog()
        .plan(&selection, &Default::default())
        .unwrap();
    let out = plan.materialize().unwrap();
    let compose = file(&out, COMPOSE);
    // The admin token is for the users alone: there is no storage to register.
    assert!(compose.contains("unitycatalog-admin-token:"), "{compose}");
    assert!(compose.contains("unitycatalog-users:"), "{compose}");
    assert!(!compose.contains("unitycatalog-storage:"), "{compose}");
}
