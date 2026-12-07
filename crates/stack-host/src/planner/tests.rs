use std::sync::Arc;

use serde_json::{Value, json};

use super::*;
use crate::state::tests::temp_host;
use crate::testing::offline_releases;

fn default_selection() -> Json {
    Json(catalog().0["default_selection"].clone())
}

fn plan_of(selection: Json, context: Option<Value>) -> Value {
    plan(selection, None, context.map(Json), None).unwrap().0
}

#[test]
fn the_catalog_has_modules_and_a_default_selection() {
    let catalog = catalog().0;
    let modules = catalog["modules"].as_array().expect("modules");
    assert!(modules.len() > 5, "{} modules", modules.len());
    assert!(modules.iter().all(|m| m["id"].is_string()));
    assert!(default_selection().0["modules"].is_array());
}

#[test]
fn the_default_selection_plans_into_a_graph_and_files() {
    let plan = plan_of(default_selection(), None);
    assert!(
        plan["graph"]["nodes"]
            .as_array()
            .is_some_and(|n| !n.is_empty()),
        "{plan:#}"
    );
    let files = plan["files"].as_array().expect("files");
    assert!(
        files.iter().any(|f| f["path"] == "compose.yaml"),
        "{:?}",
        files.iter().map(|f| &f["path"]).collect::<Vec<_>>()
    );
}

#[test]
fn the_plan_follows_the_selection() {
    let mut selection = default_selection();
    let all = plan_of(selection.clone(), None);
    let dropped = selection.0["modules"]
        .as_array_mut()
        .unwrap()
        .pop()
        .unwrap();
    let fewer = plan_of(selection, None);
    assert_ne!(all, fewer, "dropping {dropped} changes the plan");
}

#[test]
fn the_context_reaches_the_plan() {
    let a = plan_of(default_selection(), Some(json!({ "env_name": "alpha" })));
    let b = plan_of(default_selection(), Some(json!({ "env_name": "beta" })));
    assert_ne!(a, b);
}

#[test]
fn a_selection_from_before_a_rename_plans_natively_too() {
    // As the wasm planner always did.
    let legacy = plan_of(
        Json(json!({ "modules": ["postgres", "rustfs", "unity-catalog"] })),
        None,
    );
    let current = plan_of(
        Json(json!({ "modules": ["postgres", "rustfs", "unity-catalog-oss"] })),
        None,
    );
    assert_eq!(legacy, current);
}

#[test]
fn bad_input_and_plan_errors_are_typed() {
    assert!(matches!(
        plan(Json(json!({ "modules": 1 })), None, None, None),
        Err(Error::Invalid { .. })
    ));
    assert!(matches!(
        plan(
            Json(json!({ "modules": ["no-such-module"] })),
            None,
            None,
            None
        ),
        Err(Error::Invalid { .. })
    ));
}

fn uc_on_neon() -> Json {
    Json(json!({
        "modules": ["unity-catalog-rs", "olai-pdp"],
        "hosted": {
            "unity-catalog-rs": { "vendor": "neon-function", "connection": { "kind": "function" } },
            "olai-pdp": { "vendor": "neon-function", "connection": { "kind": "function" } },
        }
    }))
}

#[tokio::test]
async fn the_editor_plans_an_environment_on_neon_from_its_release() {
    let (_dir, host) = temp_host();
    // Without a host (and so a release), the function is refused.
    let refused = plan(uc_on_neon(), None, None, None).unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("without authenticating its callers"),
        "{refused}"
    );
    // With it: the default release, fetched.
    host.plan(uc_on_neon(), None, None).await.unwrap();
    host.bundle(uc_on_neon(), None, BTreeMap::new(), None)
        .await
        .unwrap();
    // A workspace member's context finds its draft's release.
    let ws = host.create_workspace("local", false, "dev").unwrap();
    host.create_environment(&ws.id, "lake", Some(uc_on_neon()))
        .await
        .unwrap();
    let context = json!({ "env_name": "lake", "project_name": "local-lake" });
    host.plan(uc_on_neon(), None, Some(Json(context)))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_bundle_on_neon_names_its_release_s_repository() {
    let (_dir, host) = temp_host();
    let bundle = host
        .bundle(uc_on_neon(), None, BTreeMap::new(), None)
        .await
        .unwrap()
        .0;
    let deploy_toml = bundle["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["path"] == "neon/deploy.toml")
        .expect("the deploy repository's deploy.toml");
    assert!(
        deploy_toml["contents"]
            .as_str()
            .unwrap()
            .contains(crate::testing::FIXTURE_REPOSITORY),
        "{deploy_toml}"
    );
}

#[tokio::test]
async fn a_release_that_can_t_be_fetched_is_the_editor_s_error() {
    let (_dir, host) = temp_host();
    let host = host.with_releases(Arc::new(offline_releases()));
    let err = host.plan(uc_on_neon(), None, None).await.unwrap_err();
    let Error::Release { message } = &err else {
        panic!("{err:?}");
    };
    assert!(message.contains("choose another release"), "{message}");
    // A local environment needs no release.
    host.plan(default_selection(), None, None).await.unwrap();
}

#[test]
fn bundles_carry_files() {
    let bundle = bundle(default_selection(), None, BTreeMap::new(), None, None)
        .unwrap()
        .0;
    assert!(
        bundle["files"].as_array().is_some_and(|f| !f.is_empty()),
        "{bundle:#}"
    );
}
