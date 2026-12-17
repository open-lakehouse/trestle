//! The `minio-aistor` module: MinIO AIStor in place of RustFS, reached as itself, on a license
//! the process that starts the stack passes through.

use std::collections::BTreeMap;

use olai_stack_topology::{
    GatewaySettings, ModuleId, Plan, PlanCtx, PlanError, Selection, Vantage, baseline_catalog,
};

fn selection() -> Selection {
    Selection::modules(["postgres", "minio-aistor", "unity-catalog-oss", "mlflow"])
}

fn ctx() -> PlanCtx {
    PlanCtx {
        env_name: "Demo Env".into(),
        ..PlanCtx::default()
    }
}

fn plan(selection: &Selection) -> Plan {
    baseline_catalog().plan(selection, &ctx()).unwrap()
}

fn files(plan: &Plan) -> BTreeMap<String, String> {
    plan.materialize()
        .unwrap()
        .files
        .into_iter()
        .map(|f| (f.path, f.contents))
        .collect()
}

fn yaml(s: &str) -> serde_yaml::Value {
    serde_yaml::from_str(s).unwrap()
}

#[test]
fn it_replaces_rustfs_and_unity_catalog_vends_from_its_sts() {
    let plan = plan(&selection());
    assert!(plan.graph.module(&ModuleId::from("minio-aistor")).is_some());
    assert!(plan.graph.module(&ModuleId::from("rustfs")).is_none());
    let files = files(&plan);
    let storage: Vec<&str> = files["modules/unity-catalog-oss/secrets/storage.txt"]
        .lines()
        .filter(|l| !l.starts_with('#'))
        .collect();
    // The stack's user, not the root keys: MinIO refuses AssumeRole with those.
    assert_eq!(
        storage,
        ["location unity s3://unity unity_storage s3_compatible \
             http://s3.demo-env.localhost:9100 arn:aws:iam::000000000000:role/local-storage \
             aistor-stack aistor-stack-secret"]
    );
    // Clients get the one shared endpoint, never a key.
    let env = plan.client_env(Vantage::Host);
    assert_eq!(
        env.get("AWS_ENDPOINT_URL_S3"),
        Some("http://s3.demo-env.localhost:9100")
    );
    assert!(env.iter().all(|(_, v)| !v.contains("aistor-stack-secret")));
}

#[test]
fn the_license_is_a_required_secret_passed_through() {
    let plan = plan(&selection());
    let secret = plan
        .declared_secrets()
        .into_iter()
        .find(|s| s.name == "AISTOR_LICENSE")
        .expect("the license is declared");
    assert!(secret.required && !secret.minted, "{secret:?}");
    let files = files(&plan);
    let compose = yaml(&files["modules/minio-aistor/compose.yaml"]);
    let minio = &compose["services"]["minio"];
    // Passed through (no value), and written to the file the server reads as a path.
    assert!(minio["environment"]["AISTOR_LICENSE"].is_null());
    assert!(
        minio["environment"]
            .as_mapping()
            .unwrap()
            .contains_key("AISTOR_LICENSE")
    );
    assert_eq!(minio["environment"]["MINIO_LICENSE"], "/tmp/minio.license");
    let entrypoint = minio["entrypoint"][2].as_str().unwrap();
    assert!(
        entrypoint.contains("printf '%s' \"$$AISTOR_LICENSE\" > \"$$MINIO_LICENSE\""),
        "{entrypoint}"
    );
    assert!(
        entrypoint.contains("AISTOR_LICENSE is not set"),
        "{entrypoint}"
    );
    // The README says where to get it.
    let readme = &files["README.md"];
    assert!(readme.contains("subnet.min.io"), "{readme}");
    assert!(readme.contains("AISTOR_LICENSE"), "{readme}");
}

#[test]
fn the_init_creates_the_buckets_and_a_user_allowed_only_them() {
    let files = files(&plan(&selection()));
    let init = &files["modules/minio-aistor/init.sh"];
    for bucket in ["unity", "mlflow"] {
        assert!(
            init.contains(&format!("mc mb --ignore-existing local/{bucket}\n")),
            "{init}"
        );
        assert!(
            init.contains(&format!(
                "\"arn:aws:s3:::{bucket}\", \"arn:aws:s3:::{bucket}/*\""
            )),
            "{init}"
        );
    }
    assert!(
        init.contains("mc admin user add local \"$AISTOR_ACCESS_KEY\""),
        "{init}"
    );
    let env = &files["modules/minio-aistor/.env/minio.env"];
    assert!(env.contains("MINIO_ROOT_USER=aistor-root\n"), "{env}");
    assert!(env.contains("AISTOR_ACCESS_KEY=aistor-stack\n"), "{env}");
    let compose = yaml(&files["modules/minio-aistor/compose.yaml"]);
    let job = &compose["services"]["minio-aistor-init"];
    assert_eq!(job["environment"]["MINIO_ENDPOINT"], "http://minio:9000");
    assert_eq!(job["entrypoint"], yaml(r#"["sh", "/init.sh"]"#));
}

#[test]
fn a_gatewayless_store_holds_its_shared_name_on_one_port() {
    let selection = Selection {
        gateway: GatewaySettings::DIRECT,
        ..Selection::modules(["minio-aistor", "unity-catalog-oss", "postgres"])
    };
    let files = files(&plan(&selection));
    let compose = yaml(&files["modules/minio-aistor/compose.yaml"]);
    let minio = &compose["services"]["minio"];
    assert_eq!(minio["ports"], yaml(r#"["9000:9000"]"#));
    assert_eq!(
        minio["networks"]["default"]["aliases"],
        yaml(r#"["s3.demo-env.localhost"]"#)
    );
}

#[test]
fn puppygraph_needs_a_store_that_answers_the_aws_hostnames() {
    let mut selection = selection();
    selection.modules.push(ModuleId::from("puppygraph"));
    let err = baseline_catalog().plan(&selection, &ctx()).unwrap_err();
    assert!(matches!(err, PlanError::Resolve(_)), "{err:?}");
    assert!(err.to_string().contains("puppygraph"), "{err}");
}
