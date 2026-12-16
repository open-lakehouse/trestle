//! The NAPI bindings of `proto/example_edge_cases.proto` (`crate::codegen`, generated into `gen/`
//! by `build.rs`) over the client crate `node_e2e_edge_cases_client`. The crate compiling is the
//! assertion.

#![allow(clippy::deprecated_cfg_attr)]

// rustfmt leaves the bindings alone: before a build there is no file to read, and they're
// generated code. As a `cfg_attr`, since a plain `#[rustfmt::skip]` on the module makes rustc
// expand the `#[napi] impl`s before their structs, which napi-derive rejects (hence the
// crate-level allowance of clippy's `deprecated_cfg_attr` too).
#[cfg_attr(rustfmt, rustfmt::skip)]
#[path = "../gen/mod.rs"]
pub mod codegen;

#[path = "../../../error.rs"]
pub mod error;

/// The client error `crate::error` converts.
pub(crate) type ClientError = node_e2e_edge_cases_client::error::Error;
