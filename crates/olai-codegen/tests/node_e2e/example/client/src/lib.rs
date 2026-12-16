//! The buffa models (`crate::models`) and the REST client (`crate::codegen`) of the main fixture
//! `proto/example.bin` (the goldens'), mounted as a client crate mounts them, for the bindings of
//! the node crate.

// The generated code addresses the models as `node_e2e_example_client::models::…`, here too.
extern crate self as node_e2e_example_client;

pub mod models {
    include!(concat!(env!("OUT_DIR"), "/models/_include.rs"));

    pub use example::{catalog, schemas, tags};
}

pub mod codegen {
    include!(concat!(env!("OUT_DIR"), "/client/mod.rs"));
}

// The bindings import the clients from the crate root.
pub use codegen::*;

/// Context type of the (unused) server config.
pub struct Context;
