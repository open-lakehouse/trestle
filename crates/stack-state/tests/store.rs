//! The store's records, revisions, leases and schema guard.

use std::collections::BTreeSet;

mod common;

use common::{Harness, draft};
use olai_stack_state::{
    Desired, Error, SCHEMA_VERSION, SecretRef, SourceBinding, Store, VarScope, VarSet, VarValue,
};
use olai_stack_topology::{EnvManifest, MAX_SLOT, PlanCtx, Selection};

fn drafts_commit_to_numbered_revisions(h: &Harness) {
    let store = h.store();
    let ws = store.create_workspace("demo", true).unwrap();
    let env = store
        .create_environment(&ws.id, "dev", draft(&["unity-catalog-oss"]))
        .unwrap();
    assert_eq!(env.head, None);
    assert_eq!(env.draft.manifest.context.env_name, "dev");

    let r1 = store.commit_draft(&env.id).unwrap();
    assert_eq!(r1.number(), 1);

    let next = draft(&["unity-catalog-oss", "mlflow"]);
    store.update_draft(&env.id, &next).unwrap();
    store
        .modify_vars(&VarScope::Draft(env.id.clone()), |vars| {
            vars.set("LOG_LEVEL", VarValue::Literal("debug".into()));
            Ok::<_, Error>(())
        })
        .unwrap();
    let r2 = store.commit_draft(&env.id).unwrap();
    assert_eq!(r2.number(), 2);
    assert_ne!(r1.digest(), r2.digest());

    // Revision 1 is as it was committed; the draft and head moved on.
    assert_eq!(store.revision(&env.id, 1).unwrap(), r1);
    assert_eq!(r1.manifest().selection.modules.len(), 1);
    assert_eq!(store.environment(&env.id).unwrap().head, Some(2));
    assert_eq!(store.revisions(&env.id).unwrap().len(), 2);

    // The same content digests the same.
    store.update_draft(&env.id, &next).unwrap();
    assert_eq!(store.commit_draft(&env.id).unwrap().digest(), r2.digest());
}

fn a_revision_cant_be_updated_even_bypassing_the_api(h: &Harness) {
    let store = h.store();
    let ws = store.create_workspace("demo", false).unwrap();
    let env = store.create_environment(&ws.id, "dev", draft(&[])).unwrap();
    store.commit_draft(&env.id).unwrap();

    let err = h
        .raw("UPDATE revision SET manifest = 'tampered'")
        .unwrap_err();
    assert!(err.contains("revisions are immutable"), "{err}");
}

fn names_are_validated_and_unique(h: &Harness) {
    let store = h.store();
    assert!(matches!(
        store.create_workspace("Demo", false),
        Err(Error::InvalidName(_))
    ));
    let ws = store.create_workspace("demo", false).unwrap();
    assert!(matches!(
        store.create_workspace("demo", false),
        Err(Error::Duplicate {
            kind: "workspace",
            ..
        })
    ));
    store.create_environment(&ws.id, "dev", draft(&[])).unwrap();
    assert!(matches!(
        store.create_environment(&ws.id, "dev", draft(&[])),
        Err(Error::Duplicate {
            kind: "environment",
            ..
        })
    ));
    // Another workspace may reuse the name.
    let other = store.create_workspace("other", false).unwrap();
    store
        .create_environment(&other.id, "dev", draft(&[]))
        .unwrap();
}

fn vars_hold_literals_and_secret_references(h: &Harness) {
    let store = h.store();
    let ws = store.create_workspace("demo", false).unwrap();
    let mut vars = VarSet::new();
    vars.set("REGION", VarValue::Literal("eu-west-1".into()));
    vars.set(
        "PG_PASSWORD",
        VarValue::Secret(SecretRef {
            provider: "keychain".into(),
            key: "demo/pg".into(),
        }),
    );
    store.set_workspace_vars(&ws.id, &vars).unwrap();
    assert_eq!(store.workspace("demo").unwrap().unwrap().vars, vars);
    // Debug never prints a value.
    let debug = format!("{vars:?}");
    assert!(!debug.contains("eu-west-1"), "{debug}");
}

fn instances_lease_host_wide_slots(h: &Harness) {
    let store = h.store();
    let mut instances = Vec::new();
    for ws_name in ["alpha", "beta"] {
        let ws = store.create_workspace(ws_name, false).unwrap();
        let env = store.create_environment(&ws.id, "dev", draft(&[])).unwrap();
        let rev = store.commit_draft(&env.id).unwrap();
        instances.push(store.create_instance(&env.id, rev.number()).unwrap());
    }
    // Both workspaces have a `dev`; they still get different slots.
    let a = store.lease_slot(&instances[0].id).unwrap();
    let b = store.lease_slot(&instances[1].id).unwrap();
    assert_eq!((a.slot, b.slot), (0, 1));
    // Leasing again returns the held slot.
    assert_eq!(store.lease_slot(&instances[0].id).unwrap(), a);
    assert_eq!(store.instance(&instances[1].id).unwrap().slot, Some(1));

    // A released slot is handed out again, lowest first.
    store.release_slot(&instances[0].id).unwrap();
    assert_eq!(store.instance(&instances[0].id).unwrap().slot, None);
    let env = instances[0].environment.clone();
    let third = store.create_instance(&env, 1).unwrap();
    assert_eq!(store.lease_slot(&third.id).unwrap().slot, 0);

    // Deleting an instance frees its slot.
    store.delete_instance(&instances[1].id).unwrap();
    assert!(store.leases().unwrap().iter().all(|l| l.slot != 1));

    store.set_desired(&third.id, Desired::Running).unwrap();
    assert_eq!(store.instance(&third.id).unwrap().desired, Desired::Running);
}

fn an_instance_needs_an_existing_revision(h: &Harness) {
    let store = h.store();
    let ws = store.create_workspace("demo", false).unwrap();
    let env = store.create_environment(&ws.id, "dev", draft(&[])).unwrap();
    assert!(matches!(
        store.create_instance(&env.id, 1),
        Err(Error::NotFound {
            kind: "revision",
            ..
        })
    ));
}

fn concurrent_leases_never_share_a_slot_and_run_out_cleanly(h: &Harness) {
    let store = h.store();
    let ws = store.create_workspace("demo", false).unwrap();
    let env = store.create_environment(&ws.id, "dev", draft(&[])).unwrap();
    store.commit_draft(&env.id).unwrap();
    let total = usize::from(MAX_SLOT) + 1 + 8;
    let ids: Vec<_> = (0..total)
        .map(|_| store.create_instance(&env.id, 1).unwrap().id)
        .collect();

    // Eight threads, each on its own connection, race for slots.
    let chunks: Vec<Vec<_>> = ids.chunks(total.div_ceil(8)).map(<[_]>::to_vec).collect();
    let results: Vec<_> = std::thread::scope(|scope| {
        let handles: Vec<_> = chunks
            .into_iter()
            .map(|chunk| {
                scope.spawn(move || {
                    let store = h.store();
                    chunk
                        .iter()
                        .map(|id| store.lease_slot(id))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|t| t.join().unwrap())
            .collect()
    });
    let slots: Vec<u16> = results
        .iter()
        .filter_map(|r| r.as_ref().ok().map(|l| l.slot))
        .collect();
    let distinct: BTreeSet<u16> = slots.iter().copied().collect();
    assert_eq!(slots.len(), usize::from(MAX_SLOT) + 1);
    assert_eq!(distinct.len(), slots.len(), "a slot was leased twice");
    let exhausted = results
        .iter()
        .filter(|r| matches!(r, Err(Error::SlotsExhausted)))
        .count();
    assert_eq!(exhausted, 8);
}

#[test]
fn a_newer_schema_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    drop(Store::open(&path).unwrap());
    let raw = rusqlite::Connection::open(&path).unwrap();
    raw.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
        .unwrap();
    drop(raw);
    assert!(matches!(
        Store::open(&path),
        Err(Error::UnsupportedVersion { found, supported })
            if found == SCHEMA_VERSION + 1 && supported == SCHEMA_VERSION
    ));
}

fn reopening_keeps_the_data(h: &Harness) {
    let store = h.store();
    store.create_workspace("demo", false).unwrap();
    drop(store);
    assert_eq!(h.store().workspaces().unwrap().len(), 1);
}

#[test]
fn trestle_home_overrides_the_data_dir() {
    // Only this test touches the variable in this binary.
    let dir = tempfile::tempdir().unwrap();
    // SAFETY: no other thread in this test binary reads or writes TRESTLE_HOME.
    unsafe { std::env::set_var("TRESTLE_HOME", dir.path()) };
    assert_eq!(olai_stack_state::trestle_home().unwrap(), dir.path());
    let store = Store::open_default().unwrap();
    assert_eq!(store.path(), dir.path().join("state.db"));
    unsafe { std::env::remove_var("TRESTLE_HOME") };
}

fn source_bindings_and_workspace_source_config_round_trip(h: &Harness) {
    let store = h.store();
    let ws = store.create_workspace("demo", false).unwrap();
    assert!(ws.sources.is_empty());
    let config = serde_json::json!({"project_id": "p-1"});
    store
        .set_workspace_source(&ws.id, "neon", Some(config.clone()))
        .unwrap();
    assert_eq!(
        store.workspace("demo").unwrap().unwrap().sources["neon"],
        config
    );
    store.set_workspace_source(&ws.id, "neon", None).unwrap();
    assert!(store.workspace("demo").unwrap().unwrap().sources.is_empty());

    let env = store.create_environment(&ws.id, "dev", draft(&[])).unwrap();
    store.commit_draft(&env.id).unwrap();
    let instance = store.create_instance(&env.id, 1).unwrap();
    let bindings = [
        SourceBinding::new("user"),
        SourceBinding::new("neon").with_config(serde_json::json!({"branch": "br-1"})),
    ];
    store.set_sources(&instance.id, &bindings).unwrap();
    assert_eq!(store.instance(&instance.id).unwrap().sources, bindings);

    let missing = olai_stack_state::WorkspaceId("nope".into());
    assert!(matches!(
        store.set_workspace_source(&missing, "neon", None),
        Err(Error::NotFound { .. })
    ));
}

fn vars_change_in_place_per_scope(h: &Harness) {
    let store = h.store();
    let ws = store.create_workspace("demo", false).unwrap();
    let env = store.create_environment(&ws.id, "dev", draft(&[])).unwrap();
    for (scope, key) in [
        (VarScope::Workspace(ws.id.clone()), "WS"),
        (VarScope::Environment(env.id.clone()), "ENV"),
        (VarScope::Draft(env.id.clone()), "DRAFT"),
        (VarScope::Local(env.id.clone()), "LOCAL"),
    ] {
        store
            .modify_vars(&scope, |vars| {
                vars.set(key, VarValue::Literal("1".into()));
                vars.set("GONE", VarValue::Literal("x".into()));
                Ok::<_, Error>(())
            })
            .unwrap();
        let written = store
            .modify_vars(&scope, |vars| {
                assert!(vars.remove("GONE").is_some());
                Ok::<_, Error>(())
            })
            .unwrap();
        assert_eq!(written.0.keys().collect::<Vec<_>>(), [key]);
    }
    assert!(
        store
            .workspace("demo")
            .unwrap()
            .unwrap()
            .vars
            .get("WS")
            .is_some()
    );
    let env = store.environment(&env.id).unwrap();
    assert!(env.vars.get("ENV").is_some());
    assert!(env.draft.vars.get("DRAFT").is_some());
    // This machine's own vars are kept apart from every shared set.
    assert_eq!(
        store
            .local_vars(&env.id)
            .unwrap()
            .0
            .keys()
            .collect::<Vec<_>>(),
        ["LOCAL"]
    );
    assert!(env.vars.get("LOCAL").is_none() && env.draft.vars.get("LOCAL").is_none());
    // The draft's vars go into the next revision; the environment's don't.
    let r1 = store.commit_draft(&env.id).unwrap();
    assert!(r1.vars().get("DRAFT").is_some() && r1.vars().get("ENV").is_none());
    assert!(r1.vars().get("LOCAL").is_none());

    // Local vars need the environment, and go with it.
    let missing = VarScope::Local(olai_stack_state::EnvironmentId("nope".into()));
    assert!(matches!(
        store.modify_vars(&missing, |_| Ok::<_, Error>(())),
        Err(Error::NotFound { .. })
    ));

    // A failing change writes nothing.
    let scope = VarScope::Workspace(ws.id.clone());
    let failed = store.modify_vars(&scope, |vars| {
        vars.0.clear();
        Err(Error::Export("no".into()))
    });
    assert!(failed.is_err());
    assert!(
        store
            .workspace("demo")
            .unwrap()
            .unwrap()
            .vars
            .get("WS")
            .is_some()
    );
    store.delete_environment(&env.id).unwrap();
    assert!(store.local_vars(&env.id).unwrap().is_empty());
}

/// Sets the draft var `FEATURE=on`, as `trestle var set --draft` does.
fn set_feature(store: &Store, env: &olai_stack_state::EnvironmentId) {
    store
        .modify_vars(&VarScope::Draft(env.clone()), |vars| {
            vars.set("FEATURE", VarValue::Literal("on".into()));
            Ok::<_, Error>(())
        })
        .unwrap();
}

fn update_draft_if_keeps_a_draft_var_set_since_the_read(h: &Harness) {
    let store = h.store();
    let ws = store.create_workspace("demo", false).unwrap();
    let env = store.create_environment(&ws.id, "dev", draft(&[])).unwrap();

    // An editor reads the draft (no vars) ...
    let read = store.environment(&env.id).unwrap();
    assert!(read.draft.vars.is_empty());
    // ... someone sets a draft var, which leaves the draft's version ...
    set_feature(&store, &env.id);
    assert_eq!(
        store.environment(&env.id).unwrap().draft_version,
        read.draft_version
    );
    // ... and the editor writes its stale draft with a new selection: it is accepted, the
    // selection lands, and the var is kept.
    let mut stale = read.draft.clone();
    stale.manifest.add_module("mlflow");
    let version = store
        .update_draft_if(&env.id, &stale, read.draft_version)
        .unwrap();
    let after = store.environment(&env.id).unwrap();
    assert_eq!(after.draft_version, version);
    assert_eq!(after.draft.manifest.selection.modules.len(), 1);
    assert_eq!(
        after.draft.vars.get("FEATURE"),
        Some(&VarValue::Literal("on".into()))
    );

    // Vars handed in with the draft are ignored, not written.
    let mut with_vars = after.draft.clone();
    with_vars.vars.remove("FEATURE");
    with_vars.vars.set("OTHER", VarValue::Literal("x".into()));
    store.update_draft_if(&env.id, &with_vars, version).unwrap();
    let after = store.environment(&env.id).unwrap();
    assert!(after.draft.vars.get("FEATURE").is_some());
    assert!(after.draft.vars.get("OTHER").is_none());
    // And the next revision carries the kept var.
    let r1 = store.commit_draft(&env.id).unwrap();
    assert!(r1.vars().get("FEATURE").is_some());
}

fn update_draft_keeps_the_stored_draft_vars(h: &Harness) {
    let store = h.store();
    let ws = store.create_workspace("demo", false).unwrap();
    let env = store.create_environment(&ws.id, "dev", draft(&[])).unwrap();

    let read = store.environment(&env.id).unwrap();
    set_feature(&store, &env.id);
    let mut stale = read.draft.clone();
    stale.manifest.add_module("mlflow");
    stale.vars.set("OTHER", VarValue::Literal("x".into()));
    store.update_draft(&env.id, &stale).unwrap();

    let after = store.environment(&env.id).unwrap();
    assert_eq!(after.draft_version, read.draft_version + 1);
    assert_eq!(after.draft.manifest.selection.modules.len(), 1);
    assert_eq!(after.draft.manifest.context.env_name, "dev");
    assert_eq!(
        after.draft.vars.get("FEATURE"),
        Some(&VarValue::Literal("on".into()))
    );
    assert!(after.draft.vars.get("OTHER").is_none());

    // A missing environment is still reported.
    let missing = olai_stack_state::EnvironmentId("nope".into());
    assert!(matches!(
        store.update_draft(&missing, &stale),
        Err(Error::NotFound { .. })
    ));
}

fn modify_draft_keeps_the_name_and_concurrent_edits(h: &Harness) {
    let store = h.store();
    let ws = store.create_workspace("demo", false).unwrap();
    let env = store.create_environment(&ws.id, "dev", draft(&[])).unwrap();
    let written = store
        .modify_draft(&env.id, |d| {
            d.manifest.context.env_name = "renamed".into();
            d.manifest.add_module("mlflow");
            Ok::<_, Error>(())
        })
        .unwrap();
    assert_eq!(written.manifest.context.env_name, "dev");
    assert_eq!(store.environment(&env.id).unwrap().draft, written);

    // Two writers each adding vars never lose the other's.
    std::thread::scope(|scope| {
        for who in ["a", "b"] {
            let id = env.id.clone();
            scope.spawn(move || {
                let store = h.store();
                for n in 0..25 {
                    store
                        .modify_draft(&id, |d| {
                            d.vars
                                .set(format!("{who}{n}"), VarValue::Literal(n.to_string()));
                            Ok::<_, Error>(())
                        })
                        .unwrap();
                }
            });
        }
    });
    let env = store.environment(&env.id).unwrap();
    assert_eq!(env.draft.vars.0.len(), 50);
    // Every edit counted.
    assert_eq!(env.draft_version, 51);
}

fn deleting_an_environment_removes_its_revisions_instances_and_leases(h: &Harness) {
    let store = h.store();
    let ws = store.create_workspace("demo", false).unwrap();
    let dev = store.create_environment(&ws.id, "dev", draft(&[])).unwrap();
    let prod = store
        .create_environment(&ws.id, "prod", draft(&[]))
        .unwrap();
    for env in [&dev, &prod] {
        store.commit_draft(&env.id).unwrap();
        let i = store.create_instance(&env.id, 1).unwrap();
        store.lease_slot(&i.id).unwrap();
    }
    assert_eq!(store.instances_of(&dev.id).unwrap().len(), 1);

    store.delete_environment(&dev.id).unwrap();
    assert!(matches!(
        store.environment(&dev.id),
        Err(Error::NotFound { .. })
    ));
    assert!(store.instances_of(&dev.id).unwrap().is_empty());
    assert_eq!(store.instances().unwrap().len(), 1);
    assert_eq!(store.leases().unwrap().len(), 1);
    assert!(matches!(
        store.delete_environment(&dev.id),
        Err(Error::NotFound { .. })
    ));
}

fn renaming_an_environment_keeps_its_id_revisions_and_vars(h: &Harness) {
    let store = h.store();
    let ws = store.create_workspace("demo", false).unwrap();
    let env = store
        .create_environment(&ws.id, "dev", draft(&["unity-catalog-oss"]))
        .unwrap();
    let mut vars = VarSet::new();
    vars.set("LOG", VarValue::Literal("info".into()));
    store.set_environment_vars(&env.id, &vars).unwrap();
    let r1 = store.commit_draft(&env.id).unwrap();

    store.rename_environment(&env.id, "staging").unwrap();
    let renamed = store.environment(&env.id).unwrap();
    assert_eq!(renamed.name, "staging");
    assert_eq!(renamed.vars, vars);
    assert_eq!(renamed.head, Some(1));
    // The draft follows the new name; the revision keeps the name it was committed with.
    assert_eq!(renamed.draft.manifest.context.env_name, "staging");
    assert_eq!(store.revision(&env.id, 1).unwrap(), r1);
    assert_eq!(r1.manifest().context.env_name, "dev");
    assert_eq!(store.environments(&ws.id).unwrap()[0].id, env.id);

    // A no-op, an invalid name, a taken name and an unknown environment.
    store.rename_environment(&env.id, "staging").unwrap();
    assert!(matches!(
        store.rename_environment(&env.id, "Bad_Name"),
        Err(Error::InvalidName(_))
    ));
    store
        .create_environment(&ws.id, "prod", draft(&[]))
        .unwrap();
    assert!(matches!(
        store.rename_environment(&env.id, "prod"),
        Err(Error::Duplicate {
            kind: "environment",
            ..
        })
    ));
    assert_eq!(store.environment(&env.id).unwrap().name, "staging");
    store.delete_environment(&env.id).unwrap();
    assert!(matches!(
        store.rename_environment(&env.id, "other"),
        Err(Error::NotFound {
            kind: "environment",
            ..
        })
    ));
}

fn renaming_a_workspace_keeps_its_id_and_environments(h: &Harness) {
    let store = h.store();
    let ws = store.create_workspace("demo", true).unwrap();
    let env = store.create_environment(&ws.id, "dev", draft(&[])).unwrap();
    store.commit_draft(&env.id).unwrap();

    store.rename_workspace(&ws.id, "lab").unwrap();
    assert!(store.workspace("demo").unwrap().is_none());
    let renamed = store.workspace("lab").unwrap().unwrap();
    assert_eq!((renamed.id.clone(), renamed.mesh), (ws.id.clone(), true));
    assert_eq!(store.environments(&ws.id).unwrap()[0].id, env.id);
    assert_eq!(store.revisions(&env.id).unwrap().len(), 1);

    // The old name is free again.
    store.create_workspace("demo", false).unwrap();
    assert!(matches!(
        store.rename_workspace(&ws.id, "demo"),
        Err(Error::Duplicate {
            kind: "workspace",
            ..
        })
    ));
    assert!(matches!(
        store.rename_workspace(&ws.id, "-x"),
        Err(Error::InvalidName(_))
    ));
    store.rename_workspace(&ws.id, "lab").unwrap();
}

fn the_mesh_can_be_switched(h: &Harness) {
    let store = h.store();
    let ws = store.create_workspace("demo", false).unwrap();
    store.set_mesh(&ws.id, true).unwrap();
    assert!(store.workspace_by_id(&ws.id).unwrap().mesh);
    store.set_mesh(&ws.id, true).unwrap();
    store.set_mesh(&ws.id, false).unwrap();
    assert!(!store.workspace_by_id(&ws.id).unwrap().mesh);
    store.delete_workspace(&ws.id).unwrap();
    assert!(matches!(
        store.set_mesh(&ws.id, true),
        Err(Error::NotFound {
            kind: "workspace",
            ..
        })
    ));
}

fn renames_and_mesh_changes_wait_until_no_instance_is_left(h: &Harness) {
    let store = h.store();
    let ws = store.create_workspace("demo", false).unwrap();
    let dev = store.create_environment(&ws.id, "dev", draft(&[])).unwrap();
    let prod = store
        .create_environment(&ws.id, "prod", draft(&[]))
        .unwrap();
    store.commit_draft(&dev.id).unwrap();
    // Stopped counts: its volumes are still named after the environment.
    let instance = store.create_instance(&dev.id, 1).unwrap();
    assert_eq!(instance.desired, Desired::Stopped);

    let has = |r: Result<(), Error>, kind: &str, name: &str| match r {
        Err(Error::HasInstances {
            kind: k,
            name: n,
            instances: 1,
        }) => assert_eq!((k, n.as_str()), (kind, name)),
        other => panic!("expected HasInstances, got {other:?}"),
    };
    has(store.rename_environment(&dev.id, "x"), "environment", "dev");
    has(store.rename_workspace(&ws.id, "x"), "workspace", "demo");
    has(store.set_mesh(&ws.id, true), "workspace", "demo");
    // An environment without instances of its own is free to go, and so are no-ops.
    store.rename_environment(&prod.id, "live").unwrap();
    store.rename_workspace(&ws.id, "demo").unwrap();
    store.set_mesh(&ws.id, false).unwrap();
    let err = store.rename_environment(&dev.id, "x").unwrap_err();
    assert_eq!(
        err.to_string(),
        "environment `dev` has 1 instance: remove it first"
    );

    store.delete_instance(&instance.id).unwrap();
    store.rename_environment(&dev.id, "x").unwrap();
    store.rename_workspace(&ws.id, "y").unwrap();
    store.set_mesh(&ws.id, true).unwrap();
}

fn a_commit_records_its_message_and_time(h: &Harness) {
    let store = h.store();
    let ws = store.create_workspace("demo", false).unwrap();
    let env = store.create_environment(&ws.id, "dev", draft(&[])).unwrap();
    let before = std::time::SystemTime::now() - std::time::Duration::from_secs(1);

    let r1 = store
        .commit_draft_with(&env.id, Some("  first cut \n"))
        .unwrap();
    assert_eq!(r1.message(), Some("first cut"));
    assert!(r1.created_at() >= before && r1.created_at() <= std::time::SystemTime::now());
    assert_eq!(store.revision(&env.id, 1).unwrap(), r1);

    // A blank message is none, and the message isn't part of the digest.
    let r2 = store.commit_draft_with(&env.id, Some("  ")).unwrap();
    assert_eq!(r2.message(), None);
    assert_eq!(r2.digest(), r1.digest());
    assert_eq!(store.commit_draft(&env.id).unwrap().message(), None);
    let messages: Vec<_> = store
        .revisions(&env.id)
        .unwrap()
        .iter()
        .map(|r| r.message().map(str::to_owned))
        .collect();
    assert_eq!(messages, [Some("first cut".to_owned()), None, None]);
}

#[test]
fn a_version_1_store_migrates_and_keeps_its_revisions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let raw = rusqlite::Connection::open(&path).unwrap();
    raw.execute_batch(include_str!("../migrations/0001_init.sql"))
        .unwrap();
    raw.pragma_update(None, "user_version", 1).unwrap();
    let manifest = EnvManifest::new(
        Selection::modules(["unity-catalog-oss"]),
        PlanCtx::default(),
    )
    .to_toml()
    .unwrap();
    raw.execute_batch(&format!(
        "INSERT INTO workspace (id, name, mesh, created_at) VALUES ('w', 'demo', 0, 0);
         INSERT INTO environment (id, workspace_id, name, draft, created_at, head)
             VALUES ('e', 'w', 'dev', '{manifest}', 0, 1);
         INSERT INTO revision (environment_id, number, manifest, modules, vars, digest, created_at)
             VALUES ('e', 1, '{manifest}', '{{}}', '{{}}', 'd', 1700000000);
         INSERT INTO instance (id, environment_id, revision, desired, created_at)
             VALUES ('i', 'e', 1, 'running', 0);
         INSERT INTO slot_lease (slot, instance_id, leased_at) VALUES (3, 'i', 0);"
    ))
    .unwrap();
    drop(raw);

    let store = Store::open(&path).unwrap();
    // Rebuilding the instance table kept the instance and its lease.
    let instance = store
        .instance(&olai_stack_state::InstanceId("i".into()))
        .unwrap();
    assert_eq!(
        (instance.slot, instance.desired, instance.store),
        (Some(3), Desired::Running, None)
    );
    assert_eq!(store.leases().unwrap().len(), 1);
    assert_eq!(
        store
            .environment(&instance.environment)
            .unwrap()
            .draft_version,
        0
    );
    let env = store.workspace("demo").unwrap().unwrap();
    let env = &store.environments(&env.id).unwrap()[0];
    let r1 = store.revision(&env.id, 1).unwrap();
    assert_eq!(r1.message(), None);
    // Nor a release manifest, and its digest is as it was.
    assert_eq!(r1.release_manifest_json(), None);
    assert_eq!(r1.digest(), "d");
    assert_eq!(
        r1.created_at(),
        std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000)
    );
    assert_eq!(
        store
            .commit_draft_with(&env.id, Some("after the upgrade"))
            .unwrap()
            .message(),
        Some("after the upgrade")
    );
}

const RELEASE: &str = r#"{"schema": 1, "version": "0.0.7", "commit": "abc",
    "functions": {"unitycatalog": {"asset": {"name": "unitycatalog.zip", "size": 1,
    "sha256": "0000000000000000000000000000000000000000000000000000000000000000"},
    "database": "unitycatalog", "migrate": true, "secrets": ["UC_SERVER_KEK"]}},
    "future": {"kept": true}}"#;

fn the_release_manifest_rides_with_its_revision(h: &Harness) {
    let store = h.store();
    let ws = store.create_workspace("demo", false).unwrap();
    let env = store
        .create_environment(&ws.id, "dev", draft(&["unity-catalog-oss"]))
        .unwrap();
    let without = store.commit_draft(&env.id).unwrap();
    assert_eq!(without.release_manifest(), None);
    assert_eq!(without.plan_ctx().release_manifest, None);

    let mut pinned = draft(&["unity-catalog-oss"]);
    pinned.release_manifest = Some(RELEASE.into());
    store.update_draft(&env.id, &pinned).unwrap();
    assert_eq!(
        store
            .environment(&env.id)
            .unwrap()
            .draft
            .release_manifest
            .as_deref(),
        Some(RELEASE)
    );
    let with = store.commit_draft(&env.id).unwrap();
    // Stored as the release wrote it, fields the planner ignores included, and planned with.
    assert_eq!(with.release_manifest_json(), Some(RELEASE));
    assert_eq!(with.release_manifest().unwrap().version, "0.0.7");
    assert_eq!(
        with.plan_ctx().release_manifest.unwrap().functions["unitycatalog"].secrets,
        ["UC_SERVER_KEK"]
    );
    assert_eq!(store.revision(&env.id, 2).unwrap(), with);
    // Part of the digest: the same env.toml with a release manifest is other content.
    assert_ne!(with.digest(), without.digest());

    // A draft whose release manifest isn't one is refused, and the draft kept.
    let mut broken = pinned.clone();
    broken.release_manifest = Some(r#"{"schema": 2}"#.into());
    assert!(matches!(
        store.update_draft(&env.id, &broken),
        Err(Error::ReleaseManifest(_))
    ));
    assert!(matches!(
        store.create_environment(&ws.id, "other", broken),
        Err(Error::ReleaseManifest(_))
    ));
    assert_eq!(
        store
            .environment(&env.id)
            .unwrap()
            .draft
            .release_manifest
            .as_deref(),
        Some(RELEASE)
    );
}

fn modify_environment_edits_draft_and_vars_and_commits_in_one_go(h: &Harness) {
    let store = h.store();
    let ws = store.create_workspace("demo", false).unwrap();
    let env = store.create_environment(&ws.id, "dev", draft(&[])).unwrap();
    let r1 = store.commit_draft(&env.id).unwrap();

    // Without a commit: the draft and the vars change together, the head stays.
    let ((), committed) = store
        .modify_environment(&env.id, |edit| {
            assert_eq!(edit.head(), Some(&r1));
            edit.draft.manifest.context.env_name = "renamed".into();
            edit.draft.manifest.add_module("mlflow");
            edit.draft.vars.set("A", VarValue::Literal("1".into()));
            edit.vars.set("B", VarValue::Literal("2".into()));
            Ok::<_, Error>(())
        })
        .unwrap();
    assert_eq!(committed, None);
    let after = store.environment(&env.id).unwrap();
    assert_eq!(after.draft.manifest.context.env_name, "dev");
    assert_eq!(
        after.draft.vars.get("A"),
        Some(&VarValue::Literal("1".into()))
    );
    assert_eq!(after.vars.get("B"), Some(&VarValue::Literal("2".into())));
    assert_eq!(after.head, Some(1));
    assert_eq!(after.draft_version, env.draft_version + 1);

    // An edit that changes nothing keeps the draft's version.
    store
        .modify_environment(&env.id, |_| Ok::<_, Error>(()))
        .unwrap();
    assert_eq!(
        store.environment(&env.id).unwrap().draft_version,
        after.draft_version
    );

    // With a commit: the revision carries the edit made in the same transaction.
    let (n, committed) = store
        .modify_environment(&env.id, |edit| {
            edit.draft.vars.set("C", VarValue::Literal("3".into()));
            edit.vars.remove("B");
            edit.commit(Some("  both at once "));
            Ok::<_, Error>(7)
        })
        .unwrap();
    assert_eq!(n, 7);
    let r2 = committed.expect("committed");
    assert_eq!(r2.number(), 2);
    assert_eq!(r2.message(), Some("both at once"));
    assert_eq!(r2.vars().get("C"), Some(&VarValue::Literal("3".into())));
    assert_eq!(r2.manifest().selection.modules.len(), 1);
    let after = store.environment(&env.id).unwrap();
    assert_eq!(after.head, Some(2));
    assert!(after.vars.get("B").is_none());
    assert_eq!(store.revision(&env.id, 2).unwrap(), r2);

    // A failing edit writes nothing, its commit included.
    let failed = store.modify_environment(&env.id, |edit| {
        edit.draft.vars.set("D", VarValue::Literal("4".into()));
        edit.vars.set("E", VarValue::Literal("5".into()));
        edit.commit(None);
        Err::<(), _>(Error::InvalidName("no".into()))
    });
    assert!(failed.is_err());
    let unchanged = store.environment(&env.id).unwrap();
    assert_eq!(unchanged, after);
    assert_eq!(store.revisions(&env.id).unwrap().len(), 2);
}

on_both!(
    the_release_manifest_rides_with_its_revision,
    drafts_commit_to_numbered_revisions,
    names_are_validated_and_unique,
    vars_hold_literals_and_secret_references,
    instances_lease_host_wide_slots,
    an_instance_needs_an_existing_revision,
    source_bindings_and_workspace_source_config_round_trip,
    vars_change_in_place_per_scope,
    deleting_an_environment_removes_its_revisions_instances_and_leases,
    renaming_an_environment_keeps_its_id_revisions_and_vars,
    renaming_a_workspace_keeps_its_id_and_environments,
    the_mesh_can_be_switched,
    renames_and_mesh_changes_wait_until_no_instance_is_left,
    a_commit_records_its_message_and_time,
    a_revision_cant_be_updated_even_bypassing_the_api,
    concurrent_leases_never_share_a_slot_and_run_out_cleanly,
    reopening_keeps_the_data,
    modify_draft_keeps_the_name_and_concurrent_edits,
    modify_environment_edits_draft_and_vars_and_commits_in_one_go,
    update_draft_if_keeps_a_draft_var_set_since_the_read,
    update_draft_keeps_the_stored_draft_vars,
);
