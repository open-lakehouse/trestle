use std::sync::Arc;

use olai_stack_runtime::FakeEngine;
use serde_json::Value;

use super::*;
use crate::testing::{FIXTURE_RELEASE, FIXTURE_REPOSITORY, offline_releases, release_fixture};

/// A host over a fresh store under a temp dir, fetching the fixture release.
pub(crate) fn temp_host() -> (tempfile::TempDir, Host) {
    let dir = tempfile::tempdir().unwrap();
    let host = host_at(dir.path());
    (dir, host)
}

pub(crate) fn host_at(home: &Path) -> Host {
    let store = open_store(Some(home)).unwrap();
    Host::builder(store, Arc::new(FakeEngine::default()))
        .releases(Arc::new(release_fixture()))
        .build()
}

fn modules(selection: &Value) -> Vec<String> {
    selection["modules"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m.as_str().unwrap().to_owned())
        .collect()
}

/// [`Host::set_selection`] at the draft's current version.
async fn set_selection(host: &Host, id: &str, selection: Json) -> Result<u64> {
    let expected = host.store().environment(&env_id(id))?.draft_version;
    host.set_selection(id, selection, expected).await
}

#[test]
fn a_new_workspace_has_a_baseline_environment() {
    let (_dir, host) = temp_host();
    assert!(host.workspaces().unwrap().is_empty());
    let ws = host.create_workspace("local", false, "dev").unwrap();
    assert_eq!(host.workspaces().unwrap(), vec![ws.clone()]);

    let snapshot = host.workspace_snapshot(&ws.id).unwrap();
    assert_eq!(snapshot.name, "local");
    assert_eq!(snapshot.environments.len(), 1);
    let dev = &snapshot.environments[0];
    assert_eq!((dev.name.as_str(), dev.head), ("dev", None));
    assert_eq!(
        dev.selection,
        selection_json(&baseline_selection()),
        "the draft starts on the baseline, like `trestle env create`"
    );
}

#[tokio::test]
async fn duplicates_and_bad_names_are_typed_errors() {
    let (_dir, host) = temp_host();
    let ws = host.create_workspace("local", false, "dev").unwrap();
    assert!(matches!(
        host.create_environment(&ws.id, "dev", None).await,
        Err(Error::Duplicate { .. })
    ));
    assert!(matches!(
        host.create_environment(&ws.id, "not a name!", None).await,
        Err(Error::Invalid { .. })
    ));
    assert!(matches!(
        host.workspace_snapshot("no-such-id"),
        Err(Error::NotFound { .. })
    ));
}

#[tokio::test]
async fn selection_edits_commit_as_revisions() {
    let (_dir, host) = temp_host();
    let ws = host.create_workspace("local", false, "dev").unwrap();
    let dev = host
        .workspace_snapshot(&ws.id)
        .unwrap()
        .environments
        .remove(0);

    let first = host.commit(&dev.id, None).await.unwrap();
    assert_eq!(first.number, 1);
    assert!(
        first.manifest_toml.contains("[selection]"),
        "{}",
        first.manifest_toml
    );
    assert_eq!(
        host.commit(&dev.id, None).await,
        Err(Error::NoChanges { head: 1 }),
        "an unchanged draft doesn't commit"
    );

    // Drop a module the baseline selects, as the editor would.
    let mut selection = dev.selection.0.clone();
    let dropped = modules(&selection).pop().unwrap();
    selection["modules"]
        .as_array_mut()
        .unwrap()
        .retain(|m| m.as_str() != Some(&dropped));
    set_selection(&host, &dev.id, Json(selection.clone()))
        .await
        .unwrap();
    assert_eq!(
        host.workspace_snapshot(&ws.id).unwrap().environments[0]
            .selection
            .0,
        selection
    );

    let second = host.commit(&dev.id, None).await.unwrap();
    assert_eq!(second.number, 2);
    assert!(!modules(&second.selection.0).contains(&dropped));
    assert_eq!(
        host.workspace_snapshot(&ws.id).unwrap().environments[0].head,
        Some(2)
    );

    let numbers: Vec<u32> = host
        .revisions(&dev.id)
        .unwrap()
        .iter()
        .map(|r| r.number)
        .collect();
    assert_eq!(numbers, [2, 1], "newest first");
    assert_eq!(host.revision(&dev.id, 1).unwrap(), Some(first));
    assert_eq!(host.revision(&dev.id, 9).unwrap(), None);
}

#[tokio::test]
async fn a_rename_alone_is_nothing_to_commit() {
    let (_dir, host) = temp_host();
    let ws = host.create_workspace("local", false, "dev").unwrap();
    let dev = host
        .workspace_snapshot(&ws.id)
        .unwrap()
        .environments
        .remove(0);
    host.commit(&dev.id, None).await.unwrap();
    host.rename_environment(&dev.id, "staging").unwrap();
    assert_eq!(
        host.commit(&dev.id, None).await,
        Err(Error::NoChanges { head: 1 })
    );
}

#[tokio::test]
async fn a_selection_saved_over_a_stale_draft_version_is_refused() {
    let (_dir, host) = temp_host();
    let ws = host.create_workspace("local", false, "dev").unwrap();
    let dev = host
        .workspace_snapshot(&ws.id)
        .unwrap()
        .environments
        .remove(0);
    let mut mine = dev.selection.0.clone();
    let dropped = modules(&mine).pop().unwrap();
    mine["modules"]
        .as_array_mut()
        .unwrap()
        .retain(|m| m.as_str() != Some(&dropped));

    // Someone else (the CLI, a colleague) edits the draft after the editor loaded it.
    let mut theirs = dev.selection.0.clone();
    theirs["modules"].as_array_mut().unwrap().clear();
    let edited = host
        .set_selection(&dev.id, Json(theirs.clone()), dev.draft_version)
        .await
        .unwrap();
    assert_eq!(edited, dev.draft_version + 1);

    assert!(matches!(
        host.set_selection(&dev.id, Json(mine.clone()), dev.draft_version)
            .await,
        Err(Error::Conflict { .. })
    ));
    let now = host
        .workspace_snapshot(&ws.id)
        .unwrap()
        .environments
        .remove(0);
    assert_eq!(now.selection.0, theirs, "their edit is kept");
    assert_eq!(now.draft_version, edited);

    // Reloaded, the edit goes through.
    assert_eq!(
        host.set_selection(&dev.id, Json(mine.clone()), now.draft_version)
            .await
            .unwrap(),
        edited + 1
    );
}

#[tokio::test]
async fn environments_rename_and_commits_keep_their_message() {
    let (_dir, host) = temp_host();
    let ws = host.create_workspace("local", false, "dev").unwrap();
    let dev = host
        .workspace_snapshot(&ws.id)
        .unwrap()
        .environments
        .remove(0);
    host.rename_environment(&dev.id, "staging").unwrap();
    let renamed = host
        .workspace_snapshot(&ws.id)
        .unwrap()
        .environments
        .remove(0);
    assert_eq!(
        (renamed.id.as_str(), renamed.name.as_str()),
        (dev.id.as_str(), "staging")
    );

    let first = host.commit(&dev.id, Some("  first cut\n")).await.unwrap();
    assert_eq!(first.message.as_deref(), Some("first cut"));
    assert!(
        chrono::DateTime::parse_from_rfc3339(&first.created_at).is_ok(),
        "{}",
        first.created_at
    );
    assert_eq!(host.revisions(&dev.id).unwrap()[0].message, first.message);
    assert!(
        first.manifest_toml.contains("env_name = \"staging\""),
        "{}",
        first.manifest_toml
    );
}

/// `modules`, each of `functions` hosted as a Neon Function.
pub(crate) fn hosted_as_functions(modules: &[&str], functions: &[&str]) -> Value {
    let hosted: serde_json::Map<String, Value> = functions
        .iter()
        .map(|m| {
            (
                (*m).to_owned(),
                serde_json::json!({ "vendor": "neon-function", "connection": { "kind": "function" } }),
            )
        })
        .collect();
    serde_json::json!({ "modules": modules, "hosted": hosted })
}

/// The catalog's modules that can run as a Neon Function, and their slugs.
fn function_modules() -> Vec<(String, String)> {
    crate::planner::catalog().0["modules"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| {
            Some((
                m["id"].as_str()?.to_owned(),
                m["function"].as_str()?.to_owned(),
            ))
        })
        .collect()
}

#[tokio::test]
async fn every_module_an_editor_hosts_as_a_function_plans_from_its_release() {
    // trestle refuses a Neon Function that doesn't authenticate its callers unless a
    // release's manifest says how it does (#525): every module an editor offers to host as
    // one plans from the pinned release, and those that authenticate their callers
    // themselves (olai-pdp's token) plan without one too.
    let (_dir, host) = temp_host();
    let ws = host.create_workspace("local", false, "dev").unwrap();
    let functions = function_modules();
    for wanted in ["unity-catalog-rs", "headwaters", "olai-pdp"] {
        assert!(
            functions.iter().any(|(m, _)| m == wanted),
            "{wanted} in {functions:?}"
        );
    }
    for (module, slug) in &functions {
        // The release's `unitycatalog` requires its `authz`.
        let mut hosted = vec![module.as_str()];
        if slug == "unitycatalog" {
            hosted.push("olai-pdp");
        }
        let selection = hosted_as_functions(&hosted, &hosted);
        let unreleased = Draft::new(EnvManifest::new(
            serde_json::from_value(selection.clone()).unwrap(),
            PlanCtx::default(),
        ));
        match (module.as_str(), validate(&unreleased)) {
            ("olai-pdp", result) => assert!(result.is_ok(), "{result:?}"),
            (_, Err(Error::Invalid { message })) => assert!(
                message.contains("without authenticating its callers"),
                "{module}: {message}"
            ),
            (_, other) => panic!("{module} plans without a release: {other:?}"),
        }
        let env = host
            .create_environment(&ws.id, &format!("fn-{slug}"), Some(selection.into()))
            .await
            .unwrap_or_else(|e| panic!("{module}: {e}"));
        assert_eq!(
            env.release,
            Some(ReleaseInfo {
                version: FIXTURE_RELEASE.into(),
                repository: FIXTURE_REPOSITORY.into(),
                fetched: true,
            }),
            "{module}"
        );
        host.commit(&env.id, None).await.unwrap();
    }
}

#[tokio::test]
async fn identity_on_neon_signs_in_with_neon_auth_from_the_release() {
    // On Neon, identity defaults to the branch's Neon Auth (#514), whose audiences are the
    // release's functions'.
    let (_dir, host) = temp_host();
    let ws = host.create_workspace("local", false, "dev").unwrap();
    let mut selection = hosted_as_functions(&["headwaters"], &["headwaters"]);
    selection["platform"] = serde_json::json!({ "identity": true });
    let env = host
        .create_environment(&ws.id, "signed", Some(selection.into()))
        .await
        .unwrap();
    let draft = host.store().environment(&env_id(&env.id)).unwrap().draft;
    let plan = catalog_for(&draft.modules)
        .unwrap()
        .plan(&draft.manifest.selection, &draft.plan_ctx().unwrap())
        .unwrap();
    assert!(
        plan.graph
            .nodes
            .iter()
            .any(|m| m.id().as_str() == "neon-auth"),
        "{:?}",
        plan.graph
    );
}

#[tokio::test]
async fn a_neon_environment_whose_release_can_t_be_fetched_says_so() {
    let (_dir, host) = temp_host();
    let host = host.with_releases(Arc::new(offline_releases()));
    let ws = host.create_workspace("local", false, "dev").unwrap();
    let selection = hosted_as_functions(&["headwaters"], &["headwaters"]);
    let err = host
        .create_environment(&ws.id, "offline", Some(selection.clone().into()))
        .await
        .unwrap_err();
    let Error::Release { message } = &err else {
        panic!("{err:?}");
    };
    assert!(
        message.contains(&format!("couldn't fetch release v{FIXTURE_RELEASE}")),
        "{message}"
    );
    // An edit is saved, pinned, and the commit says why it doesn't plan.
    let dev = host
        .workspace_snapshot(&ws.id)
        .unwrap()
        .environments
        .remove(0);
    set_selection(&host, &dev.id, selection.into())
        .await
        .unwrap();
    let read = host
        .workspace_snapshot(&ws.id)
        .unwrap()
        .environments
        .remove(0);
    assert_eq!(
        read.release.map(|r| (r.version, r.fetched)),
        Some((FIXTURE_RELEASE.into(), false))
    );
    assert!(matches!(
        host.commit(&dev.id, None).await,
        Err(Error::Release { .. })
    ));
}

#[tokio::test]
async fn without_a_default_release_an_environment_on_neon_must_be_pinned() {
    let (_dir, host) = temp_host();
    let host = host.with_releases(Arc::new(crate::release::Releases::new(
        crate::release::ReleaseDefaults::default(),
        |_, _| unreachable!("nothing is pinned, so nothing is fetched"),
    )));
    let ws = host.create_workspace("local", false, "dev").unwrap();
    let selection = hosted_as_functions(&["headwaters"], &["headwaters"]);
    let err = host
        .create_environment(&ws.id, "unpinned", Some(selection.into()))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, Error::Invalid { message } if message.contains("without authenticating its callers")),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_draft_is_pinned_to_another_release_only_once_it_is_fetched() {
    let (_dir, host) = temp_host();
    let ws = host.create_workspace("local", false, "dev").unwrap();
    let selection = hosted_as_functions(&["headwaters"], &["headwaters"]);
    let env = host
        .create_environment(&ws.id, "pinned", Some(selection.into()))
        .await
        .unwrap();
    // The fixture holds v0.0.8 only.
    let err = host.set_release(&env.id, "0.0.7").await.unwrap_err();
    assert!(matches!(err, Error::Release { .. }), "{err:?}");
    let set = host.set_release(&env.id, "v0.0.8").await.unwrap();
    assert_eq!(set.release.unwrap().version, "0.0.8");
}

#[tokio::test]
async fn a_release_manifest_from_a_file_pins_its_version() {
    let (_dir, host) = temp_host();
    let ws = host.create_workspace("local", false, "dev").unwrap();
    let selection = hosted_as_functions(&["headwaters"], &["headwaters"]);
    let env = host
        .create_environment(&ws.id, "from-file", Some(selection.into()))
        .await
        .unwrap();
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/release-v0.0.8/manifest.json"
    ))
    .unwrap();
    let set = host.set_release_manifest(&env.id, text).unwrap();
    assert_eq!(set.release.unwrap().version, FIXTURE_RELEASE);
    assert!(matches!(
        host.set_release_manifest(&env.id, "{}".into()),
        Err(Error::Invalid { .. })
    ));
}

#[tokio::test]
async fn a_new_release_manifest_is_a_change_to_commit() {
    let (_dir, host) = temp_host();
    let ws = host.create_workspace("local", false, "dev").unwrap();
    let selection = hosted_as_functions(&["headwaters"], &["headwaters"]);
    let env = host
        .create_environment(&ws.id, "rel", Some(selection.into()))
        .await
        .unwrap();
    host.commit(&env.id, None).await.unwrap();
    let id = env_id(&env.id);
    let mut draft = host.store().environment(&id).unwrap().draft;
    let text = draft.release_manifest.take().unwrap();
    // The same release, another manifest text (as a re-fetch keeping fields).
    draft.release_manifest = Some(format!("{text}\n"));
    host.store().update_draft(&id, &draft).unwrap();
    assert_eq!(host.commit(&env.id, None).await.unwrap().number, 2);
    let revision = host.store().revision(&id, 2).unwrap();
    assert!(revision.release_manifest().is_some());
}

#[test]
fn a_draft_with_gateway_sign_in_reads_as_the_identity_feature() {
    // A draft stored before platform features (manifest version 6) asked the gateway for
    // sign-in; it reads as the identity feature, which an editor's Platform section shows.
    let (_dir, host) = temp_host();
    let ws = host.create_workspace("local", false, "dev").unwrap();
    let dev = host
        .workspace_snapshot(&ws.id)
        .unwrap()
        .environments
        .remove(0);
    let id = env_id(&dev.id);
    let mut draft = host.store().environment(&id).unwrap().draft;
    let toml = draft.manifest.to_toml().unwrap();
    let version = format!("version = {}", draft.manifest.version);
    assert!(toml.contains(&version), "{toml}");
    let legacy = format!(
        "{}\n[selection.gateway]\nauth = true\n",
        toml.replace(&version, "version = 6")
    );
    draft.manifest = EnvManifest::from_toml(&legacy).unwrap();
    host.store().update_draft(&id, &draft).unwrap();
    let read = host
        .workspace_snapshot(&ws.id)
        .unwrap()
        .environments
        .remove(0);
    assert_eq!(
        read.selection.0["platform"]["identity"],
        Value::Bool(true),
        "{:?}",
        read.selection
    );
}

#[tokio::test]
async fn a_draft_that_does_not_plan_does_not_commit() {
    let (_dir, host) = temp_host();
    let ws = host.create_workspace("local", false, "dev").unwrap();
    let dev = host
        .workspace_snapshot(&ws.id)
        .unwrap()
        .environments
        .remove(0);
    let mut selection = dev.selection.0.clone();
    selection["modules"] = serde_json::json!(["no-such-module"]);
    set_selection(&host, &dev.id, Json(selection))
        .await
        .unwrap();
    assert!(matches!(
        host.commit(&dev.id, None).await,
        Err(Error::Invalid { .. })
    ));
    assert!(matches!(
        set_selection(&host, &dev.id, Json(serde_json::json!({ "modules": 7 }))).await,
        Err(Error::Invalid { .. })
    ));
}

#[test]
fn a_draft_edit_that_does_not_plan_is_not_written() {
    let (_dir, host) = temp_host();
    let ws = host.create_workspace("local", false, "dev").unwrap();
    let dev = host
        .workspace_snapshot(&ws.id)
        .unwrap()
        .environments
        .remove(0);
    let err = host
        .modify_draft(&dev.id, |draft| {
            draft.manifest.add_module("no-such-module");
            Ok(())
        })
        .unwrap_err();
    assert!(matches!(err, Error::Invalid { .. }), "{err:?}");
    let now = host
        .workspace_snapshot(&ws.id)
        .unwrap()
        .environments
        .remove(0);
    assert_eq!(now.draft_version, dev.draft_version);
}

#[tokio::test]
async fn deleting_an_environment() {
    let (_dir, host) = temp_host();
    let ws = host.create_workspace("local", false, "dev").unwrap();
    let staging = host
        .create_environment(&ws.id, "staging", None)
        .await
        .unwrap();
    host.delete_environment(&staging.id).unwrap();
    let names: Vec<String> = host
        .workspace_snapshot(&ws.id)
        .unwrap()
        .environments
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(names, ["dev"]);
}

#[tokio::test]
async fn another_process_writing_is_seen() {
    let (dir, host) = temp_host();
    let ws = host.create_workspace("local", false, "dev").unwrap();
    let mut changes = Box::pin(host.state_changes(Duration::from_millis(20)).unwrap());

    // A second connection to the same file, as the CLI would be.
    let cli = host_at(dir.path());
    cli.create_environment(&ws.id, "staging", None)
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(5), changes.next())
        .await
        .expect("a change within 5s")
        .expect("the stream is still open");
    let names: Vec<String> = host
        .workspace_snapshot(&ws.id)
        .unwrap()
        .environments
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(names, ["dev", "staging"]);
}

#[tokio::test]
async fn a_workspace_round_trips_through_its_directory() {
    let (_dir, host) = temp_host();
    let ws = host.create_workspace("local", false, "dev").unwrap();
    let dev = host
        .workspace_snapshot(&ws.id)
        .unwrap()
        .environments
        .remove(0);
    host.commit(&dev.id, None).await.unwrap();

    let out = tempfile::tempdir().unwrap();
    let written = host.export_workspace(&ws.id, out.path()).unwrap();
    assert_eq!(written, out.path().join("local"));
    assert!(written.join(WORKSPACE_FILE).is_file());
    assert!(written.join("dev").join(ENV_FILE).is_file());
    assert!(
        matches!(
            host.export_workspace(&ws.id, out.path()),
            Err(Error::Duplicate { .. })
        ),
        "an export never writes over a directory"
    );

    // The same name is taken in this store: import into another one.
    let (_other_dir, other) = temp_host();
    let Imported::Workspace { workspace } = other.import(&written, None, None).await.unwrap()
    else {
        panic!("a workspace directory imports as a workspace");
    };
    assert_eq!(
        (workspace.name.as_str(), workspace.environments),
        ("local", 1)
    );
    let imported = other
        .workspace_snapshot(&workspace.id)
        .unwrap()
        .environments
        .remove(0);
    assert_eq!(imported.head, Some(1));
    assert_eq!(imported.selection, dev.selection);

    assert!(matches!(
        host.import(&written, None, None).await,
        Err(Error::Duplicate { .. })
    ));
    assert_eq!(host.workspaces().unwrap().len(), 1, "nothing left behind");
}

#[tokio::test]
async fn an_exported_revision_imports_as_an_environment() {
    let (_dir, host) = temp_host();
    let ws = host.create_workspace("local", false, "dev").unwrap();
    let dev = host
        .workspace_snapshot(&ws.id)
        .unwrap()
        .environments
        .remove(0);
    assert!(matches!(
        host.export_revision(&dev.id, 1, Path::new("/")),
        Err(Error::NotFound { .. })
    ));
    host.commit(&dev.id, None).await.unwrap();

    let out = tempfile::tempdir().unwrap();
    let written = host.export_revision(&dev.id, 1, out.path()).unwrap();
    assert_eq!(written, out.path().join("dev-r1"));

    let Imported::Environment { environment, .. } = host
        .import(&written, Some(&ws.id), Some("copy"))
        .await
        .unwrap()
    else {
        panic!("an environment directory imports as an environment");
    };
    assert_eq!(
        (environment.name.as_str(), environment.head),
        ("copy", Some(1))
    );
    assert_eq!(environment.selection, dev.selection);

    // Named after the directory without a name.
    let Imported::Environment { environment, .. } =
        host.import(&written, Some(&ws.id), None).await.unwrap()
    else {
        panic!("an environment");
    };
    assert_eq!(environment.name, "dev-r1");
    assert!(matches!(
        host.import(&written, Some(&ws.id), None).await,
        Err(Error::Duplicate { .. })
    ));
    assert!(matches!(
        host.import(&written, None, None).await,
        Err(Error::Invalid { .. })
    ));
}

#[tokio::test]
async fn a_directory_without_a_manifest_is_refused() {
    let (_dir, host) = temp_host();
    let empty = tempfile::tempdir().unwrap();
    assert!(matches!(
        host.import(empty.path(), None, None).await,
        Err(Error::Invalid { .. })
    ));
    assert!(host.workspaces().unwrap().is_empty());
}

/// `value`'s shape: every key kept, every value replaced by its JSON type (an array by its
/// first element's shape), and an editor's opaque JSON (`selection`) by `"json"`.
pub(crate) fn shape(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| {
                    let v = if k == "selection" {
                        Value::String("json".into())
                    } else {
                        shape(v)
                    };
                    (k.clone(), v)
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.first().map(shape).into_iter().collect()),
        Value::String(_) => Value::String("string".into()),
        Value::Number(_) => Value::String("number".into()),
        Value::Bool(_) => Value::String("boolean".into()),
        Value::Null => Value::String("null".into()),
    }
}

/// The serde shapes of the editor's DTOs and errors, which a front end's TypeScript types
/// (generated with specta, or hand-kept) rely on: `tests/fixtures/editor-contract.json`.
/// `BLESS=1 cargo test -p olai-stack-host --lib editor_contract` regenerates it.
#[tokio::test]
async fn the_editor_contract_keeps_its_shapes() {
    let (_dir, host) = temp_host();
    let ws = host.create_workspace("local", false, "dev").unwrap();
    let selection = hosted_as_functions(&["headwaters"], &["headwaters"]);
    let lake = host
        .create_environment(&ws.id, "lake", Some(selection.into()))
        .await
        .unwrap();
    let revision = host.commit(&lake.id, Some("first")).await.unwrap();
    let export = tempfile::tempdir().unwrap();
    let exported = host.export_revision(&lake.id, 1, export.path()).unwrap();
    let imported = host
        .import(&exported, Some(&ws.id), Some("copy"))
        .await
        .unwrap();
    let errors: Vec<Value> = [
        Error::NotFound {
            message: "m".into(),
        },
        Error::Duplicate {
            message: "m".into(),
        },
        Error::Invalid {
            message: "m".into(),
        },
        Error::NoChanges { head: 1 },
        Error::Conflict {
            message: "m".into(),
        },
        Error::Store {
            message: "m".into(),
        },
        Error::Release {
            message: "m".into(),
        },
    ]
    .iter()
    .map(|e| serde_json::to_value(e).unwrap())
    .collect();
    let doc = serde_json::json!({
        "$comment": "Generated by crates/stack-host/src/state/tests.rs (BLESS=1 to regenerate): the serde shapes of the editor's DTOs.",
        "WorkspaceInfo": shape(&serde_json::to_value(host.workspaces().unwrap().remove(0)).unwrap()),
        "WorkspaceSnapshot": shape(&serde_json::to_value(host.workspace_snapshot(&ws.id).unwrap()).unwrap()),
        "EnvironmentDraft": shape(&serde_json::to_value(&lake).unwrap()),
        "RevisionInfo": shape(&serde_json::to_value(&revision).unwrap()),
        "Imported": shape(&serde_json::to_value(&imported).unwrap()),
        "errors": errors,
    });
    let text = serde_json::to_string_pretty(&doc).unwrap() + "\n";
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/editor-contract.json");
    if std::env::var_os("BLESS").is_some() {
        std::fs::write(&path, &text).unwrap();
        return;
    }
    let recorded = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(
        recorded == text,
        "{} is stale: BLESS=1 cargo test -p olai-stack-host --lib editor_contract\n{text}",
        path.display()
    );
}
