//! `[context] local_secrets = "inline"`: credential-bearing files render as ordinary files.

use std::collections::BTreeMap;

use olai_stack_topology::{
    HostedConnection, HostedResource, HostedVendor, LocalSecrets, MaterializedOutput, ModuleId,
    PlanCtx, PlanError, Secrets, Selection, TargetId, baseline_catalog,
};

fn ctx(local_secrets: LocalSecrets) -> PlanCtx {
    PlanCtx {
        local_secrets,
        ..PlanCtx::default()
    }
}

#[test]
fn separate_marks_credentials_sensitive_and_ignores_them() {
    let plan = baseline_catalog()
        .plan(
            &Selection::modules(["unity-catalog-oss"]),
            &ctx(LocalSecrets::Separate),
        )
        .unwrap();
    let out = plan.materialize().unwrap();
    let props = out
        .files
        .iter()
        .find(|f| f.path == "modules/unity-catalog-oss/secrets/server.properties")
        .unwrap();
    assert!(props.sensitive);
    let gitignore = &out
        .files
        .iter()
        .find(|f| f.path == ".gitignore")
        .unwrap()
        .contents;
    assert!(gitignore.contains("modules/*/secrets/"), "{gitignore}");
}

#[test]
fn inline_renders_every_file_as_ordinary() {
    let plan = baseline_catalog()
        .plan(
            &Selection::modules(["unity-catalog-oss"]),
            &ctx(LocalSecrets::Inline),
        )
        .unwrap();
    let out = plan.materialize().unwrap();
    let sensitive: Vec<&str> = out
        .files
        .iter()
        .filter(|f| f.sensitive)
        .map(|f| f.path.as_str())
        .collect();
    assert!(sensitive.is_empty(), "{sensitive:?}");
    for path in [
        ".env",
        "modules/unity-catalog-oss/secrets/server.properties",
        "modules/unity-catalog-oss/secrets/hibernate.properties",
    ] {
        assert!(out.files.iter().any(|f| f.path == path), "{path}");
    }
    let gitignore = &out
        .files
        .iter()
        .find(|f| f.path == ".gitignore")
        .unwrap()
        .contents;
    assert_eq!(gitignore, ".data/\n");
    // Compose still mounts the properties as secrets, from the same paths.
    let compose = &out
        .files
        .iter()
        .find(|f| f.path == "compose.yaml")
        .unwrap()
        .contents;
    assert!(
        compose.contains("file: ./modules/unity-catalog-oss/secrets/server.properties"),
        "{compose}"
    );
}

#[test]
fn inline_is_refused_with_hosted_modules_on_kubernetes() {
    let selection = Selection::modules(["unity-catalog-oss", "aws-s3"]);
    let err = baseline_catalog()
        .plan(
            &selection,
            &PlanCtx {
                target: TargetId::kubernetes(),
                ..ctx(LocalSecrets::Inline)
            },
        )
        .unwrap_err();
    assert_eq!(
        err,
        PlanError::InlineSecretsWithHosted {
            modules: vec![ModuleId::from("aws-s3")],
        }
    );
}

#[test]
fn local_secrets_round_trips_and_defaults_to_separate() {
    let inline: PlanCtx = toml::from_str("local_secrets = \"inline\"").unwrap();
    assert_eq!(inline.local_secrets, LocalSecrets::Inline);
    let default: PlanCtx = toml::from_str("").unwrap();
    assert_eq!(default.local_secrets, LocalSecrets::Separate);
    assert!(!toml::to_string(&default).unwrap().contains("local_secrets"));
}

/// Unity Catalog on a hosted S3-compatible store, registering it itself (`api`) or not (`none`),
/// planned with the store's secrets.
fn hosted_inline(storage_bootstrap: &str) -> MaterializedOutput {
    let mut selection = Selection::modules(["unity-catalog-oss", "postgres", "vast"]);
    selection.hosted.insert(
        ModuleId::from("vast"),
        HostedResource {
            cloud: None,
            site: None,
            vendor: Some(HostedVendor::Vast),
            connection: HostedConnection::S3 {
                region: "us-east-1".into(),
                endpoint: Some("https://vast.example.com".into()),
                bucket: "{name}".into(),
                access_key_id: "${VAST_S3_ACCESS_KEY_ID}".into(),
                secret_access_key: "${VAST_S3_SECRET_ACCESS_KEY}".into(),
                role_arn: None,
            },
        },
    );
    selection.knob_overrides.insert(
        ModuleId::from("unity-catalog-oss"),
        BTreeMap::from([("storage_bootstrap".into(), storage_bootstrap.into())]),
    );
    let secrets: Secrets = [
        ("VAST_S3_ACCESS_KEY_ID", "vast-key-id"),
        ("VAST_S3_SECRET_ACCESS_KEY", "vast-secret-key"),
    ]
    .into_iter()
    .collect();
    baseline_catalog()
        .plan(
            &selection,
            &PlanCtx {
                secrets: Some(secrets),
                ..ctx(LocalSecrets::Inline)
            },
        )
        .unwrap()
        .materialize()
        .unwrap()
}

fn gitignore(out: &MaterializedOutput) -> &str {
    out.files
        .iter()
        .find(|f| f.path == ".gitignore")
        .map(|f| f.contents.as_str())
        .unwrap()
}

#[test]
fn inline_with_hosted_secrets_no_file_holds_ships_every_file() {
    let out = hosted_inline("none");
    let sensitive: Vec<_> = out
        .files
        .iter()
        .filter(|f| f.sensitive)
        .map(|f| &f.path)
        .collect();
    assert!(sensitive.is_empty(), "{sensitive:?}");
    assert!(
        out.files
            .iter()
            .all(|f| !f.contents.contains("vast-secret-key"))
    );
    // The stack's own credentials ship; the hosted ones stay in `secrets.env`.
    assert!(
        out.files
            .iter()
            .any(|f| f.path == "modules/postgres/secrets/postgres_password")
    );
    assert_eq!(gitignore(&out), ".data/\nsecrets.env\n");
}

#[test]
fn inline_keeps_a_file_holding_a_hosted_secret_sensitive_and_ignored() {
    let out = hosted_inline("api");
    let holding: Vec<_> = out
        .files
        .iter()
        .filter(|f| f.contents.contains("vast-secret-key"))
        .collect();
    assert!(!holding.is_empty(), "UC registers the store with its keys");
    for file in &holding {
        assert!(file.sensitive, "{} holds the secret", file.path);
        assert!(
            gitignore(&out).lines().any(|l| l == file.path),
            "{} not in\n{}",
            file.path,
            gitignore(&out)
        );
    }
    let postgres = out
        .files
        .iter()
        .find(|f| f.path == "modules/postgres/secrets/postgres_password")
        .unwrap();
    assert!(!postgres.sensitive);
}
