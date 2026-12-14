//! The `rustfs` module's client environment and host-side virtual-hosted names.

use std::collections::BTreeMap;

use olai_stack_topology::{Plan, PlanCtx, Selection, Vantage, baseline_catalog};

fn plan(knobs: &[(&str, &str)], ctx: &PlanCtx) -> Plan {
    let mut selection = Selection::modules(["rustfs"]);
    selection.knob_overrides.insert(
        "rustfs".into(),
        knobs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect::<BTreeMap<_, _>>(),
    );
    selection
        .extra_resources
        .push(olai_stack_topology::ExtraResource {
            resource: "object_store".into(),
            name: "lake".into(),
            provider: None,
        });
    baseline_catalog().plan(&selection, ctx).unwrap()
}

fn server_domains(plan: &Plan) -> String {
    let out = plan.materialize().unwrap();
    let fragment = &out
        .files
        .iter()
        .find(|f| f.path == "modules/rustfs/compose.yaml")
        .unwrap()
        .contents;
    let yaml: serde_yaml::Value = serde_yaml::from_str(fragment).unwrap();
    yaml["services"]["rustfs"]["environment"]["RUSTFS_SERVER_DOMAINS"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn generic_endpoint_env_is_opt_in() {
    let off = plan(&[], &PlanCtx::default());
    let env = off.client_env(Vantage::Host);
    assert!(env.get("AWS_ENDPOINT_URL_S3").is_some());
    assert_eq!(env.get("AWS_ENDPOINT_URL"), None);
    assert_eq!(env.get("AWS_ALLOW_HTTP"), None);

    let on = plan(&[("generic_endpoint_env", "true")], &PlanCtx::default());
    let env = on.client_env(Vantage::Host);
    assert_eq!(env.get("AWS_ENDPOINT_URL"), env.get("AWS_ENDPOINT_URL_S3"));
    assert_eq!(env.get("AWS_ALLOW_HTTP"), Some("true"));
}

const EMULATE: (&str, &str) = ("emulate_aws", "true");

#[test]
fn the_dedicated_s3_listener_is_a_server_domain() {
    // Auto-allocated from the listener base by default…
    let label = PlanCtx::default().host_label().to_string();
    assert_eq!(
        server_domains(&plan(&[], &PlanCtx::default())),
        format!("s3.{label}.localhost:9100")
    );
    assert_eq!(
        server_domains(&plan(&[EMULATE], &PlanCtx::default())),
        "s3.us-east-1.amazonaws.com,s3.amazonaws.com,localhost:9100"
    );
    // …or the recipe's explicit port, which the gateway publishes on both sides.
    let ctx = PlanCtx {
        dedicated_listener_ports: vec![9000],
        ..PlanCtx::default()
    };
    let plan = plan(&[EMULATE], &ctx);
    assert_eq!(
        server_domains(&plan),
        "s3.us-east-1.amazonaws.com,s3.amazonaws.com,localhost:9000"
    );
    assert_eq!(
        plan.client_env(Vantage::Host).get("AWS_ENDPOINT_URL_S3"),
        Some("http://localhost:9000")
    );
}

#[test]
fn an_s3_compatible_store_has_one_endpoint_for_the_host_and_the_network() {
    let ctx = PlanCtx {
        env_name: "Demo Env".into(),
        ..PlanCtx::default()
    };
    let plan = plan(&[], &ctx);
    // No AWS emulation: no TLS listener, no CA, no STS shim.
    assert!(plan.gateway.tls.is_none());
    let out = plan.materialize().unwrap();
    let fragment = |path: &str| -> serde_yaml::Value {
        let file = out.files.iter().find(|f| f.path == path).unwrap();
        serde_yaml::from_str(&file.contents).unwrap()
    };
    let rustfs = fragment("modules/rustfs/compose.yaml");
    assert!(rustfs["services"].get("sts-shim").is_none(), "{rustfs:?}");
    assert!(!plan.services[&"rustfs".into()].is_empty());
    // The store is addressed at `s3.<label>.localhost:<port>`, which the gateway answers
    // in-network.
    assert_eq!(plan.gateway.aliases, ["s3.demo-env.localhost"]);
    let envoy = fragment("modules/envoy/compose.yaml");
    assert_eq!(
        envoy["services"]["envoy"]["networks"]["default"]["aliases"],
        serde_yaml::to_value(["s3.demo-env.localhost"]).unwrap()
    );
    // RustFS reads the shared endpoint as path-style, not as a bucket named `s3.demo-env`.
    assert_eq!(server_domains(&plan), "s3.demo-env.localhost:9100");
}

#[test]
fn emulated_s3_hosts_name_the_bucket_region() {
    let plan = plan(&[EMULATE], &PlanCtx::default());
    let tls = plan
        .gateway
        .tls
        .as_ref()
        .expect("RustFS emulates the AWS hostnames");
    let s3 = tls
        .virtual_hosts
        .iter()
        .find(|v| v.cluster == "rustfs")
        .unwrap();
    assert_eq!(s3.response_headers["x-amz-bucket-region"], "us-east-1");
    let sts = tls
        .virtual_hosts
        .iter()
        .find(|v| v.cluster == "sts-shim")
        .unwrap();
    assert!(sts.response_headers.is_empty());

    let envoy: serde_yaml::Value =
        serde_yaml::from_str(&olai_stack_topology::render_all(&plan).unwrap().envoy).unwrap();
    let listener = envoy["static_resources"]["listeners"]
        .as_sequence()
        .unwrap()
        .iter()
        .find(|l| l["name"] == "emulated_tls")
        .unwrap();
    let vhost = &listener["filter_chains"][0]["filters"][0]["typed_config"]["route_config"]
        ["virtual_hosts"]
        .as_sequence()
        .unwrap()
        .iter()
        .find(|v| v["name"] == "rustfs")
        .unwrap()
        .clone();
    assert_eq!(
        vhost["response_headers_to_add"][0]["header"]["key"],
        "x-amz-bucket-region"
    );
}
