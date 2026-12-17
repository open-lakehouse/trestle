//! The `vast` hosted object store: a VAST Data cluster's S3-compatible DataStore, brought with
//! its endpoint and keys, behind Unity Catalog.

use olai_stack_topology::projection::{CLIENTS_NODE_ID, TopologyEdgeDto, graph_dto};
use olai_stack_topology::{
    HostedConnection, HostedResource, HostedVendor, MaterializedOutput, ModuleId, Plan, PlanCtx,
    PlanError, Secrets, Selection, Vantage, baseline_catalog,
};

fn selection() -> Selection {
    Selection::modules(["envoy", "postgres", "vast", "unity-catalog-oss", "mlflow"])
}

fn secrets(endpoint: &str) -> Secrets {
    [
        ("VAST_S3_ENDPOINT", endpoint),
        ("VAST_S3_ACCESS_KEY_ID", "vast-key"),
        ("VAST_S3_SECRET_ACCESS_KEY", "vast-secret"),
    ]
    .into_iter()
    .collect()
}

fn plan(selection: &Selection, secrets: Option<Secrets>) -> Result<Plan, PlanError> {
    baseline_catalog().plan(
        selection,
        &PlanCtx {
            env_name: "lake".into(),
            secrets,
            ..PlanCtx::default()
        },
    )
}

/// `selection` with the `vast` store configured with `role_arn`.
fn with_role(endpoint: &str, role_arn: &str) -> Selection {
    let mut selection = selection();
    selection.hosted.insert(
        ModuleId::from("vast"),
        HostedResource {
            cloud: None,
            site: None,
            vendor: Some(HostedVendor::Vast),
            connection: HostedConnection::S3 {
                region: "us-east-1".into(),
                endpoint: Some(endpoint.into()),
                bucket: "{name}".into(),
                access_key_id: "${VAST_S3_ACCESS_KEY_ID}".into(),
                secret_access_key: "${VAST_S3_SECRET_ACCESS_KEY}".into(),
                role_arn: Some(role_arn.into()),
            },
        },
    );
    selection
}

fn file<'a>(out: &'a MaterializedOutput, path: &str) -> &'a str {
    out.files
        .iter()
        .find(|f| f.path == path)
        .map(|f| f.contents.as_str())
        .unwrap_or_else(|| panic!("expected {path}"))
}

fn storage_lines(out: &MaterializedOutput) -> Vec<&str> {
    file(out, "modules/unity-catalog-oss/secrets/storage.txt")
        .lines()
        .filter(|l| !l.starts_with('#'))
        .collect()
}

#[test]
fn an_unconfigured_store_reads_the_vast_variables() {
    let err = plan(&selection(), Some(Secrets::default())).unwrap_err();
    let PlanError::UnresolvedSecrets { vars } = err else {
        panic!("expected UnresolvedSecrets, got {err:?}");
    };
    for var in [
        "VAST_S3_ENDPOINT",
        "VAST_S3_ACCESS_KEY_ID",
        "VAST_S3_SECRET_ACCESS_KEY",
    ] {
        assert!(vars.iter().any(|v| v == var), "{var} in {vars:?}");
    }
    // It replaces the in-stack store.
    let plan = plan(&selection(), Some(secrets("https://vip.vast.example.com"))).unwrap();
    assert!(plan.graph.module(&ModuleId::from("vast")).is_some());
    assert!(plan.graph.module(&ModuleId::from("rustfs")).is_none());
}

#[test]
fn without_a_role_unity_catalog_registers_the_keys_at_the_endpoint() {
    let out = plan(&selection(), Some(secrets("http://vip.vast.example.com/")))
        .unwrap()
        .materialize()
        .unwrap();
    assert_eq!(
        storage_lines(&out),
        [
            "location unity s3://unity unity_storage s3_keys http://vip.vast.example.com \
          vast-key vast-secret"
        ]
    );
    let props = file(&out, "modules/unity-catalog-oss/secrets/server.properties");
    assert!(!props.contains("aws."), "{props}");
}

#[test]
fn with_a_role_unity_catalog_vends_from_vasts_sts() {
    let selection = with_role(
        "https://vip.vast.example.com",
        "arn:aws:iam::123456789012:role/uc",
    );
    let out = plan(&selection, Some(secrets("unused")))
        .unwrap()
        .materialize()
        .unwrap();
    assert_eq!(
        storage_lines(&out),
        [
            "location unity s3://unity unity_storage s3_compatible https://vip.vast.example.com \
          arn:aws:iam::123456789012:role/uc vast-key vast-secret"
        ]
    );
}

#[test]
fn a_role_needs_an_https_endpoint() {
    let selection = with_role(
        "http://vip.vast.example.com",
        "arn:aws:iam::123456789012:role/uc",
    );
    let err = plan(&selection, Some(secrets("unused"))).unwrap_err();
    let PlanError::InvalidHosted { module, reason } = err else {
        panic!("expected InvalidHosted, got {err:?}");
    };
    assert_eq!(module, ModuleId::from("vast"));
    assert!(reason.contains("HTTPS"), "{reason}");

    // An endpoint reference is checked once it resolves.
    let selection = with_role("${VAST_S3_ENDPOINT}", "arn:aws:iam::123456789012:role/uc");
    assert!(matches!(
        plan(&selection, Some(secrets("http://vip.vast.example.com"))),
        Err(PlanError::InvalidHosted { .. })
    ));
    assert!(plan(&selection, Some(secrets("https://vip.vast.example.com"))).is_ok());
    // A preview, without secrets, can't tell.
    assert!(plan(&selection, None).is_ok());
}

#[test]
fn the_deploy_step_creates_the_buckets_at_the_endpoint() {
    let out = plan(&selection(), Some(secrets("https://vip.vast.example.com")))
        .unwrap()
        .materialize()
        .unwrap();
    let step = out
        .deploy
        .iter()
        .find(|s| s.module.as_ref().is_some_and(|m| m.as_str() == "vast"))
        .expect("the vast step");
    assert_eq!(step.title, "Create the buckets");
    assert!(
        step.instructions.contains("path-style"),
        "{}",
        step.instructions
    );
    assert!(
        step.instructions.contains("`static_key_vending`"),
        "{}",
        step.instructions
    );
    let script = &step.script.as_ref().expect("a script").contents;
    assert!(
        script.contains("--endpoint-url \"${VAST_S3_ENDPOINT}\""),
        "{script}"
    );
    // Without credentials of its own, the CLI creates them with the stack's key; no IAM user,
    // which is Amazon's.
    assert!(
        script.contains("export AWS_ACCESS_KEY_ID=\"${VAST_S3_ACCESS_KEY_ID}\""),
        "{script}"
    );
    assert!(!script.contains("aws iam"), "{script}");
}

/// The `Access` edges into `to`, as `(port, protocol)`.
fn access_to(plan: &Plan, to: &str) -> Vec<(u16, Option<String>)> {
    graph_dto(plan)
        .edges
        .into_iter()
        .filter_map(|e| match e {
            TopologyEdgeDto::Access {
                from,
                to: t,
                host_port,
                protocol,
                ..
            } if from == CLIENTS_NODE_ID && t == to => Some((host_port, protocol)),
            _ => None,
        })
        .collect()
}

#[test]
fn clients_reach_the_store_directly() {
    let plan = plan(&selection(), Some(secrets("https://vip.vast.example.com"))).unwrap();
    // Straight to the cluster, past the gateway: the vended credentials are signed for its host.
    assert_eq!(access_to(&plan, "vast"), [(443, Some("S3".into()))]);
    assert!(!access_to(&plan, "envoy").is_empty());
    for vantage in [Vantage::Host, Vantage::Container] {
        let env = plan.client_env(vantage);
        assert_eq!(
            env.get("AWS_ENDPOINT_URL_S3"),
            Some("https://vip.vast.example.com")
        );
        // Coordinates only, never the keys.
        assert!(
            env.iter()
                .all(|(_, v)| !v.contains("vast-key") && !v.contains("vast-secret"))
        );
    }
}

#[test]
fn an_endpoint_on_another_port_is_reached_there() {
    let plan = plan(
        &selection(),
        Some(secrets("https://vip.vast.example.com:8443")),
    )
    .unwrap();
    assert_eq!(access_to(&plan, "vast"), [(8443, Some("S3".into()))]);
}

#[test]
fn a_preview_draws_the_edge_but_writes_no_unresolved_endpoint() {
    let plan = plan(&selection(), None).unwrap();
    assert_eq!(access_to(&plan, "vast"), [(443, Some("S3".into()))]);
    assert_eq!(
        plan.client_env(Vantage::Host).get("AWS_ENDPOINT_URL_S3"),
        None
    );
}
