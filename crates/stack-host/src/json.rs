//! [`Json`]: a JSON value passed through as is (an editor's `Selection`, a planner DTO).

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A JSON value passed through as is: an editor's `Selection`, a planner DTO. With the
/// `specta` feature it is typed `unknown` in generated TypeScript, where a UI narrows it to
/// its own types (specta can't export `serde_json::Value` itself: its numbers may be `i64`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(transparent)]
pub struct Json(
    #[cfg_attr(feature = "specta", specta(type = specta_typescript::Unknown))] pub Value,
);

impl From<Value> for Json {
    fn from(value: Value) -> Self {
        Json(value)
    }
}

impl From<Json> for Value {
    fn from(json: Json) -> Self {
        json.0
    }
}
