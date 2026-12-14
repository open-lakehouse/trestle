//! The `rustfs` module's client environment and host-side virtual-hosted names.

use std::collections::BTreeMap;

use olai_stack_topology::{
    GatewaySettings, Plan, PlanCtx, Selection, Vantage, baseline_catalog, render_all,
};

fn plan(knobs: &[(&str, &str)], ctx: &PlanCtx) -> Plan {
    plan_in(Selection::modules(["rustfs"]), knobs, ctx)
}

/// [`plan`] without a gateway.
fn plan_direct(knobs: &[(&str, &str)], ctx: &PlanCtx) -> Plan {
    let selection = Selection {
        gateway: GatewaySettings::DIRECT,
        ..Selection::modules(["rustfs"])
    };
    plan_in(selection, knobs, ctx)
}

fn plan_in(mut selection: Selection, knobs: &[(&str, &str)], ctx: &PlanCtx) -> Plan {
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

/// Every rendered file of `plan`, by path.
fn files(plan: &Plan) -> BTreeMap<String, String> {
    plan.materialize()
        .unwrap()
        .files
        .into_iter()
        .map(|f| (f.path, f.contents))
        .collect()
}

fn yaml(text: &str) -> serde_yaml::Value {
    serde_yaml::from_str(text).unwrap()
}

#[test]
fn the_sts_shim_renders_only_when_emulating() {
    for (knobs, emulating) in [(&[][..], false), (&[EMULATE][..], true)] {
        let files = files(&plan(knobs, &PlanCtx::default()));
        assert_eq!(
            files.contains_key("modules/rustfs/sts_shim.py"),
            emulating,
            "{knobs:?}"
        );
        let head = yaml(&files["compose.yaml"]);
        let declared = head
            .get("configs")
            .and_then(|c| c.get("rustfs_sts_shim"))
            .is_some();
        assert_eq!(declared, emulating, "{knobs:?}");
        let rustfs = yaml(&files["modules/rustfs/compose.yaml"]);
        assert_eq!(rustfs["services"].get("sts-shim").is_some(), emulating);
    }
}

#[test]
fn a_gatewayless_store_holds_its_shared_name_on_one_port() {
    let ctx = PlanCtx {
        env_name: "Demo Env".into(),
        ..PlanCtx::default()
    };
    let plan = plan_direct(&[], &ctx);
    let rendered = files(&plan);
    let rustfs = yaml(&rendered["modules/rustfs/compose.yaml"]);
    let service = &rustfs["services"]["rustfs"];
    // Published on the same port inside and out, and listening there.
    assert_eq!(service["ports"], yaml(r#"["9000:9000"]"#));
    assert_eq!(service["environment"]["RUSTFS_ADDRESS"], ":9000");
    assert_eq!(
        service["networks"]["default"]["aliases"],
        yaml(r#"["s3.demo-env.localhost"]"#)
    );
    assert_eq!(server_domains(&plan), "s3.demo-env.localhost:9000");
    assert!(
        service["healthcheck"]["test"][1]
            .as_str()
            .unwrap()
            .contains("http://localhost:9000/")
    );
    let init = rustfs["services"]["rustfs-init"]["entrypoint"][2]
        .as_str()
        .unwrap();
    assert!(
        init.contains("--endpoint-url http://rustfs:9000 "),
        "{init}"
    );
    // The client env names the store as the store does, from the host and the network.
    for from in [Vantage::Host, Vantage::Container] {
        assert_eq!(
            plan.client_env(from.clone()).get("AWS_ENDPOINT_URL_S3"),
            Some("http://s3.demo-env.localhost:9000"),
            "{from:?}"
        );
    }
    assert!(
        rendered["client/host.env"]
            .contains("AWS_ENDPOINT_URL_S3=http://s3.demo-env.localhost:9000"),
        "{}",
        rendered["client/host.env"]
    );

    // A shifted port moves the listener with it.
    let shifted = plan_direct(
        &[],
        &PlanCtx {
            port_offset: 7,
            ..ctx
        },
    );
    let rustfs = yaml(&files(&shifted)["modules/rustfs/compose.yaml"]);
    let service = &rustfs["services"]["rustfs"];
    assert_eq!(service["ports"], yaml(r#"["9007:9007"]"#));
    assert_eq!(service["environment"]["RUSTFS_ADDRESS"], ":9007");
    assert_eq!(service["expose"], yaml(r#"["9007"]"#));
}

#[test]
fn a_gatewayless_emulated_store_keeps_its_own_address() {
    let plan = plan_direct(&[EMULATE], &PlanCtx::default());
    let rustfs = yaml(&files(&plan)["modules/rustfs/compose.yaml"]);
    let service = &rustfs["services"]["rustfs"];
    assert!(service.get("networks").is_none(), "{service:?}");
    assert_eq!(service["environment"]["RUSTFS_ADDRESS"], ":9000");
}

#[test]
fn the_store_listener_names_the_bucket_region_without_emulation() {
    // S3 clients (MLflow's artifact store) read the bucket's region off a HeadBucket 403.
    for knobs in [&[][..], &[EMULATE][..]] {
        let plan = plan(knobs, &PlanCtx::default());
        let envoy = yaml(&render_all(&plan).unwrap().envoy);
        let listener = envoy["static_resources"]["listeners"]
            .as_sequence()
            .unwrap()
            .iter()
            .find(|l| l["name"] == "dedicated_9100")
            .unwrap_or_else(|| panic!("{envoy:?}"));
        let route = &listener["filter_chains"][0]["filters"][0]["typed_config"]["route_config"]["virtual_hosts"]
            [0]["routes"][0];
        let headers = route["response_headers_to_add"].as_sequence().unwrap();
        assert_eq!(headers.len(), 1, "{knobs:?}: {route:?}");
        assert_eq!(headers[0]["header"]["key"], "x-amz-bucket-region");
        assert_eq!(headers[0]["header"]["value"], "us-east-1");
    }
}
