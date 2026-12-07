//! Browser/WASM bindings for the [`olai_stack_topology`] planner.
//!
//! Exposes three functions to JS — `catalog` (the selectable module catalog), `plan` (plan a
//! selection → graph + services + gateway + rendered artifacts), and `bundle` (every file of the rendered environment, for a
//! download) — for the `@open-lakehouse/env-editor` component. The planner is pure and
//! `wasm32`-clean (disk I/O is feature-gated out of `olai-stack-topology`), so the whole
//! catalog → plan → render pipeline runs in the browser.
//!
//! The projection itself (planner types → `#[derive(Serialize)]` DTOs) and the editor's
//! planner on JSON input ([`olai_stack_topology::projection::editor`]) live in
//! `olai-stack-topology`, so a native host and the browser share one implementation. [`dto`]
//! re-exports the projection under the path this crate has always exposed. `bindings` holds
//! the thin `#[wasm_bindgen]` JSON-in / JsValue-out wrappers, compiled only on `wasm32` so
//! native builds never need the wasm-bindgen toolchain. They serialize JSON-compatibly, and a
//! parity test (`tests/parity.rs`, under node) checks they give what the native planner gives
//! (`tests/editor_fixture.rs` records it).

/// The serializable projection (re-exported from [`olai_stack_topology::projection`]).
pub mod dto {
    pub use olai_stack_topology::projection::*;
}

#[cfg(target_arch = "wasm32")]
pub mod bindings;
