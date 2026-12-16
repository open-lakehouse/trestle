//! The NAPI bindings of `proto/example_edge_cases.proto` (`crate::codegen`, generated into
//! `gen/` by `build.rs`) over the client crate `node_e2e_client`. The crate compiling is the
//! assertion.

#[path = "../gen/mod.rs"]
pub mod codegen;

pub mod error;
