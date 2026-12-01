//! The `#[wasm_bindgen]` surface consumed by `@open-lakehouse/stack-wasm`.
//!
//! Thin wrappers over the projection in [`dto`](crate::dto): deserialize JSON in, run the
//! planner, serialize the DTO out. The logic and its tests live in `olai_stack_topology`; this
//! file is `wasm32`-only glue, so native `cargo test`/`clippy` never pull the wasm toolchain.

use olai_stack_topology::{PlanCtx, Selection, TargetId};
use wasm_bindgen::prelude::*;

use crate::dto;

/// Install a panic hook that logs readable Rust panics to the browser console. Called once by the
/// JS wrapper right after the module initializes.
#[wasm_bindgen]
pub fn init() {
    console_error_panic_hook::set_once();
}

/// The selectable catalog, as a JS object (see `CatalogDto` in the TS types).
///
/// Returns the baseline catalog projected for the picker: every module with its metadata, knobs,
/// requires/conflicts, and provided capability, plus a default selection.
#[wasm_bindgen]
pub fn catalog() -> Result<JsValue, JsValue> {
    let dto = dto::catalog_dto();
    serde_wasm_bindgen::to_value(&dto).map_err(|e| JsValue::from_str(&e.to_string()))
}

/// The environment context: `context_json` (a JSON `PlanCtx`, any field omitted keeps its
/// default; the defaults when absent), with `target` (if given) as its deploy target.
fn plan_ctx(context_json: Option<&str>, target: Option<String>) -> Result<PlanCtx, JsValue> {
    let mut ctx: PlanCtx = match context_json {
        Some(json) => serde_json::from_str(json)
            .map_err(|e| JsValue::from_str(&format!("invalid context JSON: {e}")))?,
        None => PlanCtx::default(),
    };
    if let Some(target) = target {
        ctx.target = TargetId::from(target.as_str());
    }
    Ok(ctx)
}

/// Plan a selection and return the projected result as a JS object (see `PlanResult` in the TS
/// types).
///
/// `selection_json` is a JSON-serialized `Selection` (`{ modules, capabilities, knob_overrides,
/// extra_resources }`); `target` is a deploy-target id from the catalog's `targets` (Docker
/// Compose when omitted); `context_json`, when given, is the environment's JSON `PlanCtx` (env
/// name, ports, project, mesh — a workspace member's). A deserialization failure or a
/// [`PlanError`](olai_stack_topology::PlanError) (unknown/conflicting/cyclic modules, prefix
/// collisions, …) is returned as a rejected `Err` carrying the message string, which the JS
/// wrapper surfaces to the UI.
#[wasm_bindgen]
pub fn plan(
    selection_json: &str,
    target: Option<String>,
    context_json: Option<String>,
) -> Result<JsValue, JsValue> {
    let mut selection: Selection = serde_json::from_str(selection_json)
        .map_err(|e| JsValue::from_str(&format!("invalid selection JSON: {e}")))?;
    // A selection stored before a module was renamed (e.g. a browser draft) still plans.
    olai_stack_topology::migrate_selection(&mut selection);
    let ctx = plan_ctx(context_json.as_deref(), target)?;
    let result =
        dto::plan_result_in(&selection, &ctx).map_err(|e| JsValue::from_str(&e.to_string()))?;
    serde_wasm_bindgen::to_value(&result).map_err(|e| JsValue::from_str(&e.to_string()))
}

/// Plan a saved environment manifest (`env.toml` text) with its whole context — gateway ports,
/// provider preferences, env name — and return the projected result as [`plan`] does. Older
/// manifest versions are migrated on read.
#[wasm_bindgen(js_name = planManifest)]
pub fn plan_manifest(manifest_toml: &str) -> Result<JsValue, JsValue> {
    let manifest = olai_stack_topology::EnvManifest::from_toml(manifest_toml)
        .map_err(|e| JsValue::from_str(&format!("invalid environment manifest: {e}")))?;
    let catalog = olai_stack_topology::baseline_catalog();
    let result = dto::plan_result_for_manifest(&manifest, &catalog)
        .map_err(|e| JsValue::from_str(&e.to_string()))?;
    serde_wasm_bindgen::to_value(&result).map_err(|e| JsValue::from_str(&e.to_string()))
}

/// Plan a selection as [`plan`] does and return every file of the rendered environment —
/// credential-bearing ones included — as a JS object (see `Bundle` in the TS types), for the
/// editor to package as a download.
///
/// `credentials_json` is a JSON object of fresh values for the in-stack credentials, keyed by
/// the catalog's `local_credentials` keys (`{}` keeps the development defaults);
/// `context_json` is the environment context as for [`plan`], recorded in the bundle's
/// `env.toml`. With a `neon_release` and its `release_manifest` (which the host fetches), the
/// bundle holds the Neon Functions' deploy repository under `neon/`, and `neon-manifest.json`
/// beside `env.toml`. A refused value or a plan error is returned as a rejected `Err` carrying the
/// message string.
#[wasm_bindgen]
pub fn bundle(
    selection_json: &str,
    target: Option<String>,
    credentials_json: &str,
    context_json: Option<String>,
) -> Result<JsValue, JsValue> {
    let mut selection: Selection = serde_json::from_str(selection_json)
        .map_err(|e| JsValue::from_str(&format!("invalid selection JSON: {e}")))?;
    // A selection stored before a module was renamed (e.g. a browser draft) still plans.
    olai_stack_topology::migrate_selection(&mut selection);
    let values: std::collections::BTreeMap<String, String> = serde_json::from_str(credentials_json)
        .map_err(|e| JsValue::from_str(&format!("invalid credentials JSON: {e}")))?;
    let credentials = olai_stack_topology::LocalCredentials::from_map(values)
        .map_err(|e| JsValue::from_str(&e.to_string()))?;
    let ctx = plan_ctx(context_json.as_deref(), target)?;
    let result = dto::bundle_result_in(&selection, ctx, &credentials)
        .map_err(|e| JsValue::from_str(&e.to_string()))?;
    serde_wasm_bindgen::to_value(&result).map_err(|e| JsValue::from_str(&e.to_string()))
}
