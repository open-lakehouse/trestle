//! The wasm half of the planner parity test: the wasm bindings, run on the cases of
//! `fixtures/editor.json`, give the editor exactly what the native planner gave
//! (`tests/editor_fixture.rs` records it).
//!
//! The outputs are compared after `JSON.stringify`, as the editor would see them: a JS `Map`
//! (which stringifies as `{}`), an `undefined` (dropped) or a BigInt (which throws) all fail.
//!
//! `just test-stack-wasm` runs it under node:
//! `CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUNNER=wasm-bindgen-test-runner cargo test -p
//! stack-topology-wasm --target wasm32-unknown-unknown`.
#![cfg(target_arch = "wasm32")]

use serde_json::Value;
use stack_topology_wasm::bindings;
use wasm_bindgen::JsValue;
use wasm_bindgen_test::wasm_bindgen_test;

const FIXTURE: &str = include_str!("fixtures/editor.json");

fn text(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::to_owned)
        .or_else(|| (!v.is_null()).then(|| v.to_string()))
}

fn call(call: &str, args: &Value) -> Result<JsValue, JsValue> {
    let selection = || args["selection"].to_string();
    let target = || args["target"].as_str().map(str::to_owned);
    let context = || args.get("context").and_then(text);
    match call {
        "catalog" => bindings::catalog(),
        "plan" => bindings::plan(&selection(), target(), context()),
        "bundle" => bindings::bundle(
            &selection(),
            target(),
            &args["credentials"].to_string(),
            context(),
        ),
        "planManifest" => bindings::plan_manifest(args["manifest"].as_str().unwrap()),
        other => panic!("no call {other}"),
    }
}

#[wasm_bindgen_test]
fn the_wasm_planner_gives_what_the_native_planner_gave() {
    let doc: Value = serde_json::from_str(FIXTURE).unwrap();
    let cases = doc["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let got = call(case["call"].as_str().unwrap(), &case["args"]);
        match (got, case.get("output"), case.get("error")) {
            (Ok(value), Some(expected), None) => {
                let json = js_sys::JSON::stringify(&value)
                    .unwrap_or_else(|e| panic!("{name}: doesn't stringify: {e:?}"));
                let got: Value = serde_json::from_str(&String::from(json)).unwrap();
                assert!(
                    &got == expected,
                    "{name}: the wasm planner's output differs"
                );
            }
            (Err(message), None, Some(expected)) => {
                assert_eq!(
                    message.as_string().as_ref(),
                    expected.as_str().map(str::to_owned).as_ref(),
                    "{name}"
                );
            }
            (got, _, _) => panic!("{name}: got {got:?}"),
        }
    }
}
