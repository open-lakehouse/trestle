//! The buffa models (`crate::models`) and REST client (`crate::codegen`) of
//! `proto/example_edge_cases.proto`. The crate compiling is the main assertion; the tests drive
//! the list pagination against a local server.

pub mod models {
    include!(concat!(env!("OUT_DIR"), "/models/_include.rs"));

    // The client addresses the models as `crate::models::{service}::{version}`.
    pub use example::edge;
}

/// The generated client, mounted at `crate::codegen` as the client assumes.
pub mod codegen {
    include!(concat!(env!("OUT_DIR"), "/client/mod.rs"));
}

/// Context type of the (unused) server config.
pub struct Context;

#[cfg(test)]
mod tests;
