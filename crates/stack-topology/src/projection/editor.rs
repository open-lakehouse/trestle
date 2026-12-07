//! The environment editor's planner: `catalog`, `plan` and `bundle` on the editor's JSON.
//!
//! Every front end that plans for `@open-lakehouse/env-editor` goes through these functions:
//! the browser's wasm planner (`stack-topology-wasm`) and a native host (`olai-stack-host`'s
//! `planner`, behind a desktop app's commands). So for the same input the editor gets the
//! same plan whichever planner it talks to. The inputs are the editor's JSON (a `Selection`,
//! a `PlanContext`, a credentials map); the outputs are the projection's DTOs, which each
//! front end serializes as JSON (the wasm planner JSON-compatibly, so a map is an object and
//! `None` is `null` there too).
//!
//! A selection stored before a module was renamed still plans ([`migrate_selection`]).
//!
//! Neither front end's release lookup is here: an environment on Neon plans from its
//! release's manifest, which a host fetches and puts into the [`PlanCtx`] before it plans.
//!
//! [`migrate_selection`]: crate::migrate_selection

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::Value;

use super::{
    BundleDto, CatalogDto, PlanResultDto, bundle_result_in, catalog_dto, plan_result_for_manifest,
    plan_result_in,
};
use crate::{EnvManifest, LocalCredentials, PlanCtx, Selection, TargetId, baseline_catalog};

/// Why the editor's planner refused: input that isn't what the editor sends, or the
/// planner's own error (unknown, conflicting or cyclic modules, …), whose message the editor
/// shows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, thiserror::Error)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum EditorError {
    /// The input doesn't parse as what it should be.
    #[error("{message}")]
    Input { message: String },
    /// The planner refused the input.
    #[error("{message}")]
    Plan { message: String },
}

type Result<T> = std::result::Result<T, EditorError>;

fn input<T: serde::de::DeserializeOwned>(what: &str, value: Value) -> Result<T> {
    serde_json::from_value(value).map_err(|e| EditorError::Input {
        message: format!("invalid {what}: {e}"),
    })
}

fn plan_error(e: impl std::fmt::Display) -> EditorError {
    EditorError::Plan {
        message: e.to_string(),
    }
}

/// Parse `text` as JSON, for a front end that receives the editor's input as a string.
pub fn json(what: &str, text: &str) -> Result<Value> {
    serde_json::from_str(text).map_err(|e| EditorError::Input {
        message: format!("invalid {what}: {e}"),
    })
}

/// The editor's `Selection`, migrated ([`migrate_selection`](crate::migrate_selection)).
pub fn selection(value: Value) -> Result<Selection> {
    let mut selection: Selection = input("selection", value)?;
    crate::migrate_selection(&mut selection);
    Ok(selection)
}

/// The environment context: `context` (a JSON `PlanCtx`; omitted fields keep their
/// defaults), with `target`, if given, as its deploy target.
pub fn context(context: Option<Value>, target: Option<&str>) -> Result<PlanCtx> {
    let mut ctx: PlanCtx = match context {
        Some(value) => input("context", value)?,
        None => PlanCtx::default(),
    };
    if let Some(target) = target {
        ctx.target = TargetId::from(target);
    }
    Ok(ctx)
}

/// Fresh values for the in-stack credentials, keyed by the catalog's `local_credentials`
/// keys (`{}` keeps the development defaults).
pub fn credentials(values: BTreeMap<String, String>) -> Result<LocalCredentials> {
    LocalCredentials::from_map(values).map_err(plan_error)
}

/// The selectable catalog (`CatalogDto`).
pub fn catalog() -> CatalogDto {
    catalog_dto()
}

/// Plan `selection` in `ctx` (`PlanResult`).
pub fn plan(selection: &Selection, ctx: &PlanCtx) -> Result<PlanResultDto> {
    plan_result_in(selection, ctx).map_err(plan_error)
}

/// Every file of the environment `selection` plans into in `ctx`, credential-bearing ones
/// included, with `credentials` for its local services (`Bundle`).
pub fn bundle(
    selection: &Selection,
    ctx: PlanCtx,
    credentials: &LocalCredentials,
) -> Result<BundleDto> {
    bundle_result_in(selection, ctx, credentials).map_err(plan_error)
}

/// Plan a saved environment manifest (`env.toml` text) with its whole context, as
/// [`plan`] plans. Older manifest versions are migrated on read.
pub fn plan_manifest(manifest_toml: &str) -> Result<PlanResultDto> {
    let manifest = EnvManifest::from_toml(manifest_toml).map_err(|e| EditorError::Input {
        message: format!("invalid environment manifest: {e}"),
    })?;
    plan_result_for_manifest(&manifest, &baseline_catalog()).map_err(plan_error)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn default_selection() -> Value {
        serde_json::to_value(catalog().default_selection).unwrap()
    }

    fn plan_of(selection: Value, context: Option<Value>) -> Value {
        let selection = super::selection(selection).unwrap();
        let ctx = super::context(context, None).unwrap();
        serde_json::to_value(plan(&selection, &ctx).unwrap()).unwrap()
    }

    #[test]
    fn the_catalog_has_modules_and_a_default_selection() {
        let catalog = serde_json::to_value(catalog()).unwrap();
        let modules = catalog["modules"].as_array().expect("modules");
        assert!(modules.len() > 5, "{} modules", modules.len());
        assert!(modules.iter().all(|m| m["id"].is_string()));
        assert!(catalog["default_selection"]["modules"].is_array());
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
    fn the_plan_follows_the_selection_and_the_context() {
        let mut selection = default_selection();
        let all = plan_of(selection.clone(), None);
        let dropped = selection["modules"].as_array_mut().unwrap().pop().unwrap();
        assert_ne!(all, plan_of(selection, None), "dropping {dropped}");
        let a = plan_of(default_selection(), Some(json!({ "env_name": "alpha" })));
        let b = plan_of(default_selection(), Some(json!({ "env_name": "beta" })));
        assert_ne!(a, b);
    }

    #[test]
    fn a_target_overrides_the_context_s() {
        let ctx = context(Some(json!({ "env_name": "a" })), Some("kubernetes")).unwrap();
        assert_eq!(ctx.target, TargetId::from("kubernetes"));
        assert_eq!(ctx.env_name, "a");
    }

    #[test]
    fn bad_input_and_plan_errors_are_typed() {
        assert!(matches!(
            selection(json!({ "modules": 1 })),
            Err(EditorError::Input { .. })
        ));
        assert!(matches!(
            context(Some(json!({ "env_name": 7 })), None),
            Err(EditorError::Input { .. })
        ));
        assert!(matches!(
            json("selection", "{"),
            Err(EditorError::Input { .. })
        ));
        let unknown = selection(json!({ "modules": ["no-such-module"] })).unwrap();
        assert!(matches!(
            plan(&unknown, &PlanCtx::default()),
            Err(EditorError::Plan { .. })
        ));
        assert!(matches!(
            plan_manifest("not = [toml"),
            Err(EditorError::Input { .. })
        ));
    }

    #[test]
    fn errors_serialize_with_their_kind() {
        let e = EditorError::Input {
            message: "m".into(),
        };
        assert_eq!(
            serde_json::to_value(&e).unwrap(),
            json!({ "kind": "input", "message": "m" })
        );
    }

    #[test]
    fn a_selection_made_before_a_rename_plans_under_the_new_id() {
        let migrated = selection(json!({ "modules": ["unity-catalog"] })).unwrap();
        assert_eq!(
            migrated.modules,
            vec![crate::ModuleId::from("unity-catalog-oss")]
        );
    }

    #[test]
    fn bundles_carry_files() {
        let selection = selection(default_selection()).unwrap();
        let creds = credentials(BTreeMap::new()).unwrap();
        let bundle = bundle(&selection, PlanCtx::default(), &creds).unwrap();
        assert!(!bundle.files.is_empty());
    }
}
