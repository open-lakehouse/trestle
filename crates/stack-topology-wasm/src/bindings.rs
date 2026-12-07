//! The `#[wasm_bindgen]` surface consumed by `@open-lakehouse/stack-wasm`.
//!
//! Thin wrappers over the environment editor's planner,
//! [`olai_stack_topology::projection::editor`], which a native host plans through too: parse
//! the JSON strings in, plan, and serialize the DTO out JSON-compatibly (a map is a plain
//! object, `None` is `null`), so the editor gets the same values from either planner. The
//! parity test (`tests/parity.rs`) checks that against what the native planner gives. This
//! file is `wasm32`-only glue, so native `cargo test`/`clippy` never pull the wasm toolchain.

use olai_stack_topology::projection::editor::{self, EditorError};
use serde::Serialize;
use wasm_bindgen::prelude::*;

/// Install a panic hook that logs readable Rust panics to the browser console. Called once by the
/// JS wrapper right after the module initializes.
#[wasm_bindgen]
pub fn init() {
    console_error_panic_hook::set_once();
}

/// `value` as a JS value, as `JSON.parse` of its `serde_json` text would give it.
fn to_js(value: &impl Serialize) -> Result<JsValue, JsValue> {
    value
        .serialize(&serde_wasm_bindgen::Serializer::json_compatible())
        .map_err(|e| JsValue::from_str(&e.to_string()))
}

/// The rejection the JS wrapper surfaces to the UI: the error's message.
fn reject(e: EditorError) -> JsValue {
    JsValue::from_str(&e.to_string())
}

/// The selectable catalog, as a JS object (see `CatalogDto` in the TS types).
///
/// Returns the baseline catalog projected for the picker: every module with its metadata, knobs,
/// requires/conflicts, and provided capability, plus a default selection.
#[wasm_bindgen]
pub fn catalog() -> Result<JsValue, JsValue> {
    to_js(&editor::catalog())
}

/// Plan a selection and return the projected result as a JS object (see `PlanResult` in the TS
/// types).
///
/// `selection_json` is a JSON-serialized `Selection` (`{ modules, capabilities, knob_overrides,
/// extra_resources }`); a selection stored before a module was renamed still plans. `target` is
/// a deploy-target id from the catalog's `targets` (Docker Compose when omitted);
/// `context_json`, when given, is the environment's JSON `PlanCtx` (env name, ports, project,
/// mesh — a workspace member's). Bad input or a planner error (unknown/conflicting/cyclic
/// modules, prefix collisions, …) is returned as a rejected `Err` carrying the message string,
/// which the JS wrapper surfaces to the UI.
#[wasm_bindgen]
pub fn plan(
    selection_json: &str,
    target: Option<String>,
    context_json: Option<String>,
) -> Result<JsValue, JsValue> {
    let result = (|| {
        let selection = editor::selection(editor::json("selection", selection_json)?)?;
        let context = context_json
            .as_deref()
            .map(|c| editor::json("context", c))
            .transpose()?;
        let ctx = editor::context(context, target.as_deref())?;
        editor::plan(&selection, &ctx)
    })()
    .map_err(reject)?;
    to_js(&result)
}

/// Plan a saved environment manifest (`env.toml` text) with its whole context — gateway ports,
/// provider preferences, env name — and return the projected result as [`plan`] does. Older
/// manifest versions are migrated on read.
#[wasm_bindgen(js_name = planManifest)]
pub fn plan_manifest(manifest_toml: &str) -> Result<JsValue, JsValue> {
    to_js(&editor::plan_manifest(manifest_toml).map_err(reject)?)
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
    let result = (|| {
        let selection = editor::selection(editor::json("selection", selection_json)?)?;
        let values = serde_json::from_value(editor::json("credentials", credentials_json)?)
            .map_err(|e| EditorError::Input {
                message: format!("invalid credentials: {e}"),
            })?;
        let credentials = editor::credentials(values)?;
        let context = context_json
            .as_deref()
            .map(|c| editor::json("context", c))
            .transpose()?;
        let ctx = editor::context(context, target.as_deref())?;
        editor::bundle(&selection, ctx, &credentials)
    })()
    .map_err(reject)?;
    to_js(&result)
}
