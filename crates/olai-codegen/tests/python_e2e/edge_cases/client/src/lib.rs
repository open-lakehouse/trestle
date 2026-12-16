//! The models (`crate::models`, with the PyO3 wrappers under the `python` feature) and the
//! REST client (`crate::codegen`) of `proto/example_edge_cases.proto`, mounted as a client crate mounts them, for the
//! bindings of the python crate.

// Empty in its unit-test build: that binary would link the PyO3 wrappers, so libpython (see
// ../../README.md). `cargo clippy --all-targets` checks the lib itself.
#![cfg(not(test))]

// The generated code addresses the models as `python_e2e_edge_cases_client::models::…`, here too.
extern crate self as python_e2e_edge_cases_client;

pub mod models {
    include!(concat!(env!("OUT_DIR"), "/models_mod.rs"));

    pub use _gen::*;
}

pub mod codegen {
    include!(concat!(env!("OUT_DIR"), "/client/mod.rs"));
}

// The bindings import the clients and the error module from the crate root.
pub use codegen::*;

/// Context type of the (unused) server config.
pub struct Context;
