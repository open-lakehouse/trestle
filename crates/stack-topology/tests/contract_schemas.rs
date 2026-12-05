//! The published contracts: the distribution manifest's and the deploy config's JSON Schemas
//! (`schema/distribution.v1.schema.json`, `schema/deploy-config.v1.schema.json`), generated
//! from their types and checked in for release pipelines to validate against. `BLESS=1`
//! regenerates them.
//!
//! The distribution manifest is also checked against a real release's:
//! luminescent-lakehouse v0.0.8's `manifest.json`, which is the `neon-hybrid` scenario's
//! `neon-manifest.json` (`gh release download v0.0.8 --repo open-lakehouse/luminescent-lakehouse
//! -p manifest.json`; its sha256 is the one that release's `SHA256SUMS` lists).

use std::path::{Path, PathBuf};

use olai_stack_topology::{
    DeployConfig, DistributionManifest, Plan,
    distribution::{StepEnv, StepPhase},
};
use sha2::{Digest, Sha256};

/// v0.0.8's `manifest.json`, as its `SHA256SUMS` lists it.
const V008_SHA256: &str = "b7b851b849b1199b4570ff667a266e84007040426f3e3b6226f57caa0ea14060";

const BASE_ID: &str = "https://github.com/open-lakehouse/trestle/crates/stack-topology/schema";

fn crate_dir() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn v008() -> String {
    let path = crate_dir().join("../../test/scenarios/neon-hybrid/neon-manifest.json");
    std::fs::read_to_string(path).unwrap()
}

/// `value` with every object's keys sorted, so the file doesn't depend on whether
/// `serde_json`'s `preserve_order` happens to be on.
fn sorted(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let sorted: std::collections::BTreeMap<_, _> =
                map.into_iter().map(|(k, v)| (k, sorted(v))).collect();
            serde_json::Value::Object(sorted.into_iter().collect())
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(sorted).collect())
        }
        other => other,
    }
}

/// The schema of `T` as the file `name` holds it: `$id` set, keys sorted, pretty, with a
/// trailing newline.
fn generated<T: schemars::JsonSchema>(name: &str, description: &str) -> String {
    let mut schema = serde_json::to_value(schemars::schema_for!(T)).unwrap();
    let object = schema.as_object_mut().unwrap();
    object.insert("$id".into(), format!("{BASE_ID}/{name}").into());
    object.insert("description".into(), description.into());
    serde_json::to_string_pretty(&sorted(schema)).unwrap() + "\n"
}

fn schemas() -> [(PathBuf, String); 2] {
    [
        (
            crate_dir().join("schema/distribution.v1.schema.json"),
            generated::<DistributionManifest>(
                "distribution.v1.schema.json",
                "A release's manifest.json (olai.distribution, schema 1): what each function \
                 the release ships needs to be deployed, and the release's own deploy steps. \
                 Fields may be added within schema 1, and readers ignore the ones they don't \
                 know; anything a reader could misread bumps `schema`.",
            ),
        ),
        (
            crate_dir().join("schema/deploy-config.v1.schema.json"),
            generated::<DeployConfig>(
                "deploy-config.v1.schema.json",
                "A deploy repository's deploy.toml (schema 1), as JSON: the release it \
                 deploys and how. Strict: unknown keys are errors.",
            ),
        ),
    ]
}

fn validator(path: &Path) -> jsonschema::Validator {
    let schema: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    jsonschema::validator_for(&schema).expect("a valid JSON Schema")
}

fn errors(validator: &jsonschema::Validator, instance: &serde_json::Value) -> Vec<String> {
    validator
        .iter_errors(instance)
        .map(|e| format!("{e} at {}", e.instance_path()))
        .collect()
}

#[test]
fn the_checked_in_schemas_are_the_generated_ones() {
    let bless = std::env::var_os("BLESS").is_some();
    for (path, schema) in schemas() {
        if bless {
            std::fs::write(&path, &schema).unwrap();
            continue;
        }
        let checked_in = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(
            checked_in == schema,
            "{} is stale; regenerate it with `BLESS=1 cargo test -p olai-stack-topology --test \
             contract_schemas`",
            path.display()
        );
    }
}

#[test]
fn v0_0_8s_manifest_parses_round_trips_and_validates() {
    let text = v008();
    assert_eq!(
        hex(&Sha256::digest(text.as_bytes())),
        V008_SHA256,
        "the fixture is not v0.0.8's manifest.json"
    );
    let manifest = DistributionManifest::from_json(&text).unwrap();
    assert_eq!(manifest.version(), "0.0.8");
    assert_eq!(
        manifest
            .functions
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["authz", "headwaters", "unitycatalog", "workgraph"]
    );
    let uc = &manifest.functions["unitycatalog"];
    assert_eq!(uc.database, "unitycatalog");
    assert!(uc.migrate);
    assert!(uc.secrets.iter().any(|s| s == "UC_SERVER_KEK"));
    assert!(uc.env.contains_key("UC_SERVER_CONFIG_YAML"));
    assert!(uc.oauth_resource.is_some());
    assert_eq!(manifest.functions["authz"].oauth_resource, None);
    assert!(manifest.cli.contains_key("aarch64-apple-darwin"));
    assert!(manifest.web.is_some());
    // v0.0.8 is the first with `requires` and `steps`: Unity Catalog needs `authz`, and each
    // function's migrations run before the apply.
    assert_eq!(manifest.functions["unitycatalog"].requires, ["authz"]);
    assert!(manifest.functions["headwaters"].requires.is_empty());
    assert_eq!(
        manifest
            .steps
            .iter()
            .map(|s| s.function.as_str())
            .collect::<Vec<_>>(),
        ["authz", "headwaters", "workgraph", "unitycatalog"]
    );
    assert!(
        manifest
            .steps
            .iter()
            .all(|s| s.phase == StepPhase::Migrate && s.env["DATABASE_URL"] == StepEnv::DirectUrl)
    );

    // Field for field: nothing of it is dropped, and nothing added. The release writes an empty
    // `requires` that the type, for which empty and absent are the same, leaves out.
    let original: serde_json::Value = serde_json::from_str(&text).unwrap();
    let mut written = original.clone();
    for function in written["functions"].as_object_mut().unwrap().values_mut() {
        let function = function.as_object_mut().unwrap();
        if function.get("requires") == Some(&serde_json::json!([])) {
            function.remove("requires");
        }
    }
    assert_eq!(serde_json::to_value(&manifest).unwrap(), written);

    let validator = validator(&crate_dir().join("schema/distribution.v1.schema.json"));
    let errs = errors(&validator, &original);
    assert!(errs.is_empty(), "{errs:#?}");
}

#[test]
fn the_distribution_schema_checks_steps_and_requires() {
    let validator = validator(&crate_dir().join("schema/distribution.v1.schema.json"));
    let mut value: serde_json::Value = serde_json::from_str(&v008()).unwrap();
    value["functions"]["unitycatalog"]["requires"] = serde_json::json!(["authz"]);
    value["functions"]["unitycatalog"]["schemas"] = serde_json::json!(["authz", "unity_catalog"]);
    value["functions"]["unitycatalog"]["optionalSecrets"] =
        serde_json::json!({"NEON_API_KEY": "credential vending"});
    value["steps"] = serde_json::json!([
        {"phase": "migrate", "function": "authz", "argv": ["migrate", "authz"],
         "env": {"DATABASE_URL": "direct-url"}, "schemas": ["authz"]},
        {"phase": "post-apply", "function": "unitycatalog", "argv": ["admin", "seed"]},
    ]);
    let errs = errors(&validator, &value);
    assert!(errs.is_empty(), "{errs:#?}");
    let manifest = DistributionManifest::from_json(&value.to_string()).unwrap();
    assert_eq!(manifest.steps[0].phase, StepPhase::Migrate);
    assert_eq!(manifest.steps[0].env["DATABASE_URL"], StepEnv::DirectUrl);
    assert_eq!(manifest.steps[1].phase, StepPhase::PostApply);
    assert_eq!(manifest.steps[0].schemas, ["authz"]);
    let uc = &manifest.functions["unitycatalog"];
    assert_eq!(uc.optional_secrets["NEON_API_KEY"], "credential vending");

    // An unknown field is fine, as for the reader.
    value["later"] = true.into();
    assert!(errors(&validator, &value).is_empty());

    let bad = |edit: &dyn Fn(&mut serde_json::Value)| {
        let mut v = value.clone();
        edit(&mut v);
        !errors(&validator, &v).is_empty()
    };
    assert!(bad(&|v| v["schema"] = 2.into()));
    assert!(bad(&|v| v["steps"][0]["phase"] = "later".into()));
    assert!(bad(
        &|v| v["steps"][0]["env"]["DATABASE_URL"] = "pooled".into()
    ));
    assert!(bad(&|v| v["steps"][0]["argv"] = serde_json::json!([])));
    assert!(bad(
        &|v| v["steps"][0]["schemas"] = serde_json::json!(["Authz"])
    ));
    assert!(bad(
        &|v| v["functions"]["unitycatalog"]["schemas"] = serde_json::json!(["1x"])
    ));
    assert!(bad(
        &|v| v["functions"]["authz"]["asset"]["sha256"] = "x".into()
    ));
    assert!(bad(&|v| {
        let f = v["functions"]["authz"].clone();
        v["functions"]["Not-A-Slug"] = f;
    }));
    assert!(bad(&|v| {
        v["functions"]["authz"]
            .as_object_mut()
            .unwrap()
            .remove("database");
    }));
}

#[test]
fn the_rendered_deploy_toml_validates_against_the_deploy_config_schema() {
    let validator = validator(&crate_dir().join("schema/deploy-config.v1.schema.json"));
    let manifest = olai_stack_topology::EnvManifest::from_toml(
        &std::fs::read_to_string(crate_dir().join("../../test/scenarios/neon-hybrid/env.toml"))
            .unwrap(),
    )
    .unwrap();
    let mut manifest = manifest;
    manifest.context.release_manifest = Some(DistributionManifest::from_json(&v008()).unwrap());
    let plan: Plan = manifest
        .plan(&olai_stack_topology::baseline_catalog())
        .unwrap();
    let mut config = plan.stack_facts.neon_deploy.unwrap().deploy_config();
    config.function.insert(
        "unitycatalog".into(),
        olai_stack_topology::deploy_config::FunctionSettings {
            oauth_resource: Some("https://uc.example.com".into()),
            env: [("AUTHZ_URL".to_owned(), "${AUTHZ_FUNCTION_URL}".to_owned())].into(),
            optional_secrets: vec!["NEON_API_KEY".into()],
        },
    );
    let instance = serde_json::to_value(&config).unwrap();
    let errs = errors(&validator, &instance);
    assert!(errs.is_empty(), "{errs:#?}");

    let mut unknown = instance.clone();
    unknown["branches"][1]["authz_reset"] = "legacy".into();
    assert!(!errors(&validator, &unknown).is_empty());
    let mut missing = instance;
    missing.as_object_mut().unwrap().remove("web");
    assert!(!errors(&validator, &missing).is_empty());
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
