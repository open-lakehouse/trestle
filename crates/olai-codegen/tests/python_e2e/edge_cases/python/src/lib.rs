//! The PyO3 bindings of `proto/example_edge_cases.proto` (`crate::codegen`, generated into `OUT_DIR` by
//! `build.rs`) over the client crate `python_e2e_edge_cases_client`. The crate compiling is the assertion.
//!
//! Mounted through an `include!`d `#[path]` module, which rustfmt doesn't follow: `cargo fmt`
//! works before a build and leaves the generated code alone.

// Empty in its unit-test build: that binary would link the bindings, so libpython (see
// ../../README.md). `cargo clippy --all-targets` checks the lib itself.
#![cfg(not(test))]

include!(concat!(env!("OUT_DIR"), "/python_mod.rs"));
