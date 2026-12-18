//! The `unity-catalog` module's knobs: what each one renders, and the values it rejects.

use std::collections::BTreeMap;

use olai_stack_topology::{ModuleId, Plan, PlanCtx, PlanError, Selection, baseline_catalog};

fn plan_with(knobs: &[(&str, &str)]) -> Result<Plan, PlanError> {
    plan_on(knobs, false)
}

/// UC with RustFS emulating the AWS hostnames: the `aws_iam_role` path.
fn plan_emulated(knobs: &[(&str, &str)]) -> Result<Plan, PlanError> {
    plan_on(knobs, true)
}

fn plan_on(knobs: &[(&str, &str)], emulate_aws: bool) -> Result<Plan, PlanError> {
    let mut selection = Selection::modules(["unity-catalog-oss"]);
    selection.knob_overrides.insert(
        "unity-catalog-oss".into(),
        knobs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect::<BTreeMap<_, _>>(),
    );
    if emulate_aws {
        selection.knob_overrides.insert(
            "rustfs".into(),
            [("emulate_aws".to_string(), "true".to_string())].into(),
        );
    }
    baseline_catalog().plan(&selection, &PlanCtx::default())
}

/// The rendered files, by path.
fn files(plan: &Plan) -> BTreeMap<String, String> {
    plan.materialize()
        .unwrap()
        .files
        .into_iter()
        .map(|f| (f.path, f.contents))
        .collect()
}

fn service(plan: &Plan) -> serde_yaml::Value {
    let fragment = &files(plan)["modules/unity-catalog-oss/compose.yaml"];
    let yaml: serde_yaml::Value = serde_yaml::from_str(fragment).expect("fragment is YAML");
    yaml["services"]["unitycatalog"].clone()
}

fn rejected_key(err: PlanError) -> String {
    match err {
        PlanError::RejectedKnob { module, key, .. } => {
            assert_eq!(module, ModuleId::from("unity-catalog-oss"));
            key
        }
        other => panic!("expected RejectedKnob, got {other:?}"),
    }
}

#[test]
fn defaults_render_the_postgres_backed_server() {
    let plan = plan_with(&[]).unwrap();
    for id in ["postgres", "rustfs"] {
        assert!(plan.graph.module(&ModuleId::from(id)).is_some(), "{id}");
    }
    let svc = service(&plan);
    assert_eq!(svc["init"], serde_yaml::Value::Bool(true));
    assert!(svc.get("container_name").is_none());
    assert!(svc.get("build").is_none());
    assert_eq!(svc["secrets"].as_sequence().unwrap().len(), 2);
    assert!(files(&plan).contains_key("modules/unity-catalog-oss/secrets/hibernate.properties"));
}

#[test]
fn embedded_metadata_drops_both_stores() {
    let plan = plan_with(&[("embedded_metadata", "true")]).unwrap();
    for id in ["postgres", "rustfs"] {
        assert!(plan.graph.module(&ModuleId::from(id)).is_none(), "{id}");
    }
    assert!(
        plan.graph
            .needs(&ModuleId::from("unity-catalog-oss"))
            .is_empty()
    );
    let svc = service(&plan);
    assert!(svc.get("depends_on").is_none());
    assert!(svc.get("environment").is_none());
    let secrets = svc["secrets"].as_sequence().unwrap();
    assert_eq!(secrets.len(), 1);
    assert_eq!(secrets[0]["source"], "unitycatalog_server_properties");
    let files = files(&plan);
    assert!(!files.contains_key("modules/unity-catalog-oss/secrets/hibernate.properties"));
    let props = &files["modules/unity-catalog-oss/secrets/server.properties"];
    assert!(!props.contains("s3.") && !props.contains("aws."), "{props}");
}

#[test]
fn container_name_build_and_mounts_render() {
    let plan = plan_with(&[
        ("container_name", "unitycatalog"),
        ("build", "image"),
        ("image", "uc-docs:local"),
        (
            "extra_mounts",
            "${UC_DOCS_ROOT:-/tmp/uc-docs}:${UC_DOCS_ROOT:-/tmp/uc-docs} ; ./conf:/conf:ro",
        ),
        ("embedded_metadata", "true"),
    ])
    .unwrap();
    let svc = service(&plan);
    assert_eq!(svc["container_name"], "unitycatalog");
    assert_eq!(svc["build"]["context"], "./image");
    assert_eq!(svc["pull_policy"], "build");
    assert_eq!(svc["image"], "uc-docs:local");
    let volumes: Vec<&str> = svc["volumes"]
        .as_sequence()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(
        volumes,
        [
            "${UC_DOCS_ROOT:-/tmp/uc-docs}:${UC_DOCS_ROOT:-/tmp/uc-docs}",
            "./conf:/conf:ro"
        ]
    );
}

#[test]
fn extra_mounts_join_the_trust_volume() {
    // RustFS answers the AWS hostnames over TLS, so UC mounts the gateway's CA.
    let plan = plan_emulated(&[("extra_mounts", "./data:/data")]).unwrap();
    let svc = service(&plan);
    let volumes = svc["volumes"].as_sequence().unwrap();
    assert_eq!(volumes.len(), 2, "{volumes:?}");
    assert_eq!(volumes[1], "./data:/data");
    // An S3-compatible store needs no CA.
    let svc = service(&plan_with(&[("extra_mounts", "./data:/data")]).unwrap());
    assert_eq!(
        svc["volumes"],
        serde_yaml::to_value(["./data:/data"]).unwrap()
    );
}

#[test]
fn invalid_knob_values_are_rejected() {
    for (key, value) in [
        ("container_name", "-leading-dash"),
        ("container_name", "has space"),
        ("extra_mounts", "./a:/a;;./b:/b"),
        ("extra_mounts", "no-target"),
        ("extra_mounts", "\"./a\":/a"),
        ("build", "../outside"),
        ("build", "/abs/path"),
        ("build", "./dot-prefixed"),
        ("build", " "),
        ("embedded_metadata", "sometimes"),
        ("master_role_arn", "uc-master"),
        ("master_role_arn", "arn:aws:iam::1:user/someone"),
        ("writable_mounts", "/data"),
    ] {
        let err = plan_with(&[(key, value)]).unwrap_err();
        let got = match err {
            PlanError::InvalidKnobValue { key, .. } => key,
            other => rejected_key(other),
        };
        assert_eq!(got, key, "{key} = {value:?}");
    }
}

fn compose(plan: &Plan) -> serde_yaml::Value {
    serde_yaml::from_str(&files(plan)["modules/unity-catalog-oss/compose.yaml"]).unwrap()
}

const STORAGE: &str = "modules/unity-catalog-oss/secrets/storage.txt";

fn entries(storage: &str) -> Vec<&str> {
    storage.lines().filter(|l| !l.starts_with('#')).collect()
}

#[test]
fn storage_is_registered_as_s3_compatible_by_default() {
    // RustFS is reached at its own endpoint, so UC registers its keys and role, with the
    // location at that endpoint, path-style: vends come from RustFS's own STS.
    let plan = plan_with(&[("default_catalog", "main")]).unwrap();
    let rendered = compose(&plan);
    let init = &rendered["services"]["unitycatalog-storage"];
    assert_eq!(init["image"], "python:3.15-alpine");
    assert_eq!(init["secrets"][0]["source"], "unitycatalog_storage");
    let files = files(&plan);
    assert!(!files.contains_key("modules/unity-catalog-oss/storage.txt"));
    assert_eq!(
        entries(&files[STORAGE]),
        [
            "location unity s3://unity unity_storage s3_compatible \
             http://s3.lakehouse.localhost:9100 arn:aws:iam::000000000000:role/local-storage \
             rustfs-root rustfs-root-secret",
            "catalog main",
        ]
    );
    let script = &files["modules/unity-catalog-oss/bootstrap_storage.py"];
    assert!(script.contains("\"path_style_access\": True"), "{script}");
    // No AWS identity: the store's keys are sealed under the credential encryption key,
    // which the server reads from the environment.
    let props = &files["modules/unity-catalog-oss/secrets/server.properties"];
    assert!(!props.contains("aws."), "{props}");
    let uc = &rendered["services"]["unitycatalog"];
    assert!(uc["environment"]["UC_SERVER_CREDENTIAL_ENCRYPTION_KEY"].is_null());
    assert!(
        uc["environment"]
            .as_mapping()
            .unwrap()
            .contains_key("UC_SERVER_CREDENTIAL_ENCRYPTION_KEY")
    );
    // The image's own entrypoint and command run (one that drops to its user, say): the
    // server refuses to store the keys without the key, and the registration names it.
    assert!(uc.get("entrypoint").is_none(), "{uc:?}");
    assert!(uc.get("command").is_none(), "{uc:?}");
    assert!(
        script.contains("Set it before starting the stack (see README.md)"),
        "{script}"
    );
    // Registration never sees the key.
    assert!(init.get("environment").is_none(), "{init:?}");
    let secret = plan
        .declared_secrets()
        .into_iter()
        .find(|s| s.name == "UC_SERVER_CREDENTIAL_ENCRYPTION_KEY")
        .expect("the key is declared");
    assert!(secret.required && secret.minted, "{secret:?}");
}

#[test]
fn an_emulated_store_is_registered_with_an_iam_role() {
    let plan = plan_emulated(&[("default_catalog", "main")]).unwrap();
    let files = files(&plan);
    assert_eq!(
        entries(&files[STORAGE]),
        [
            "location unity s3://unity unity_storage aws_iam_role \
             arn:aws:iam::000000000000:role/local-storage",
            "catalog main",
        ]
    );
    let props = &files["modules/unity-catalog-oss/secrets/server.properties"];
    assert!(!props.contains("s3."), "{props}");
    assert!(props.contains("aws.accessKey="), "{props}");
    // Nothing S3-compatible to seal, so the server starts without the key.
    assert!(service(&plan).get("entrypoint").is_none());
}

#[test]
fn storage_bootstrap_none_renders_no_storage_helper() {
    let plan = plan_emulated(&[("storage_bootstrap", "none")]).unwrap();
    assert!(
        compose(&plan)["services"]
            .get("unitycatalog-storage")
            .is_none()
    );
    let files = files(&plan);
    assert!(!files.contains_key(STORAGE));
    assert!(!files.contains_key("modules/unity-catalog-oss/bootstrap_storage.py"));
    // The master identity stays: storage credentials created later still vend.
    let props = &files["modules/unity-catalog-oss/secrets/server.properties"];
    assert!(props.contains("aws.masterRoleArn="), "{props}");
    // Unregistered, an S3-compatible store doesn't make the key mandatory to start.
    let plan = plan_with(&[("storage_bootstrap", "none")]).unwrap();
    assert!(service(&plan).get("entrypoint").is_none());
}

#[test]
fn embedded_metadata_renders_no_storage_helper() {
    let plan = plan_with(&[("embedded_metadata", "true")]).unwrap();
    assert!(
        compose(&plan)["services"]
            .get("unitycatalog-storage")
            .is_none()
    );
    assert!(!files(&plan).contains_key(STORAGE));
    // Nothing to seal: no credential encryption key.
    assert!(
        !plan
            .declared_secrets()
            .iter()
            .any(|s| s.name == "UC_SERVER_CREDENTIAL_ENCRYPTION_KEY")
    );
}

#[test]
fn default_catalog_needs_api_registration_and_a_valid_name() {
    for knobs in [
        &[("default_catalog", "main"), ("storage_bootstrap", "none")][..],
        &[("default_catalog", "main"), ("embedded_metadata", "true")],
        &[("default_catalog", "1st")],
        &[("default_catalog", "has-dash")],
    ] {
        let err = plan_with(knobs).unwrap_err();
        assert_eq!(rejected_key(err), "default_catalog", "{knobs:?}");
    }
    let err = plan_with(&[("storage_bootstrap", "properties")]).unwrap_err();
    assert!(matches!(err, PlanError::InvalidKnobValue { .. }), "{err:?}");
}

#[test]
fn master_role_arn_overrides_the_store_role() {
    let props =
        |plan: &Plan| files(plan)["modules/unity-catalog-oss/secrets/server.properties"].clone();
    let default = plan_emulated(&[]).unwrap();
    assert!(
        props(&default).contains("aws.masterRoleArn=arn:aws:iam::000000000000:role/local-storage")
    );
    let custom = plan_emulated(&[(
        "master_role_arn",
        "arn:aws:iam::123456789012:role/uc-master",
    )])
    .unwrap();
    assert!(props(&custom).contains("aws.masterRoleArn=arn:aws:iam::123456789012:role/uc-master"));
}

#[test]
fn bucket_renames_the_object_store_demand() {
    let buckets = |plan: &Plan| plan.provisioned[&ModuleId::from("rustfs")].clone();
    assert_eq!(buckets(&plan_with(&[]).unwrap()), ["unity"]);
    let plan = plan_with(&[("bucket", "uc-docs")]).unwrap();
    assert_eq!(buckets(&plan), ["uc-docs"]);
    let files = files(&plan);
    let init = &files["modules/rustfs/compose.yaml"];
    assert!(
        init.contains("s3://uc-docs") && !init.contains("s3://unity"),
        "{init}"
    );
}

#[test]
fn writable_mounts_open_their_paths_before_the_server_starts() {
    let mount = "${UC_DOCS_ROOT:-/tmp/uc-docs}:${UC_DOCS_ROOT:-/tmp/uc-docs}";
    let plan = plan_with(&[
        ("extra_mounts", mount),
        ("writable_mounts", "${UC_DOCS_ROOT:-/tmp/uc-docs}"),
    ])
    .unwrap();
    let rendered = compose(&plan);
    let helper = &rendered["services"]["unitycatalog-mounts"];
    assert_eq!(helper["user"], "root");
    assert_eq!(
        helper["entrypoint"],
        serde_yaml::to_value(["chmod", "0777", "${UC_DOCS_ROOT:-/tmp/uc-docs}"]).unwrap()
    );
    assert_eq!(helper["volumes"][0], mount);
    assert_eq!(
        rendered["services"]["unitycatalog"]["depends_on"]["unitycatalog-mounts"]["condition"],
        "service_completed_successfully"
    );

    let unset = compose(&plan_with(&[("extra_mounts", mount)]).unwrap());
    assert!(unset["services"].get("unitycatalog-mounts").is_none());
}

#[test]
fn writable_mounts_need_mounts_and_absolute_paths() {
    let mount = "./data:/data";
    for value in ["data", "\"/data\""] {
        let err = plan_with(&[("extra_mounts", mount), ("writable_mounts", value)]).unwrap_err();
        assert_eq!(rejected_key(err), "writable_mounts", "{value:?}");
    }
}

#[test]
fn the_schema_step_runs_only_with_a_relational_db() {
    // UC 0.8 starts only on a database at its schema version: the one-shot upgrades it first.
    let rendered = compose(&plan_with(&[]).unwrap());
    let schema = &rendered["services"]["unitycatalog-schema"];
    assert_eq!(
        schema["command"],
        serde_yaml::to_value(["./bin/start-uc-server", "--upgrade-schema"]).unwrap()
    );
    assert_eq!(
        rendered["services"]["unitycatalog"]["depends_on"]["unitycatalog-schema"]["condition"],
        "service_completed_successfully"
    );

    // The embedded H2 file is the image's own; there is no schema step to wait for.
    let embedded = compose(&plan_with(&[("embedded_metadata", "true")]).unwrap());
    assert!(embedded["services"].get("unitycatalog-schema").is_none());
    assert!(
        embedded["services"]["unitycatalog"]
            .get("depends_on")
            .is_none()
    );
}

#[test]
fn a_build_context_builds_the_schema_step_image_too() {
    let rendered = compose(&plan_with(&[("build", "uc"), ("image", "uc-local:dev")]).unwrap());
    let schema = &rendered["services"]["unitycatalog-schema"];
    assert_eq!(schema["image"], "uc-local:dev");
    assert_eq!(schema["build"]["context"], "./uc");
}

#[test]
fn the_helper_inventory_matches_the_rendered_services() {
    let mount = "./data:/data";
    for knobs in [
        vec![],
        vec![("embedded_metadata", "true")],
        vec![("storage_bootstrap", "none")],
        vec![("extra_mounts", mount), ("writable_mounts", "/data")],
        vec![
            ("embedded_metadata", "true"),
            ("extra_mounts", mount),
            ("writable_mounts", "/data"),
        ],
    ] {
        let plan = plan_with(&knobs).unwrap();
        let id = ModuleId::from("unity-catalog-oss");
        let module = plan.graph.module(&id).unwrap();
        let binding = &plan.bindings[&id];
        let mut helpers: Vec<String> = module
            .helpers_with(&binding.knobs, &binding.integrations, &binding.stack)
            .iter()
            .map(|h| h.name.clone())
            .collect();
        helpers.sort();
        let rendered = compose(&plan);
        let mut services: Vec<String> = rendered["services"]
            .as_mapping()
            .unwrap()
            .keys()
            .filter_map(|k| k.as_str())
            .filter(|name| *name != "unitycatalog")
            .map(String::from)
            .collect();
        services.sort();
        assert_eq!(helpers, services, "{knobs:?}");
    }
}
